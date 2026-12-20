//! Poll the Navidrome source on a separate thread so a slow Tailscale
//! round-trip never blocks a game tick or audio. A changed queue is only
//! published when the track list actually differs from the last one.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{
    Arc, Mutex,
    mpsc::{Receiver, RecvTimeoutError, Sender},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::bridge::Shared;
use crate::navidrome::{Config, Source, Track};
use crate::player::Event;

/// The Mod Menu source selection: `None` means "use the `source` from
/// navidrome.toml". Set by the settings callback, read on every poll.
pub type Selection = Arc<Mutex<Option<Source>>>;
/// Set by the settings callback so the next poll fetches immediately
/// instead of waiting out `poll_secs`.
pub type Refresh = Arc<AtomicBool>;

/// Order-insensitive queue signature: a reshuffled playlist or a server
/// reordering must not count as a changed queue.
fn signature(tracks: &[Track]) -> Vec<(String, Option<u32>)> {
    let mut keys: Vec<_> = tracks.iter().map(|t| (t.id.clone(), t.duration)).collect();
    keys.sort();
    keys
}

/// Fisher-Yates shuffle with a xorshift64* generator seeded from the clock.
/// No new crates: this is a one-off queue order, not crypto.
fn shuffle(tracks: &mut [Track]) {
    let mut state = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0x9e37_79b9_7f4a_7c15, |d| d.as_nanos() as u64)
        | 1;
    let mut next = move || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };
    for i in (1..tracks.len()).rev() {
        let j = (next() % (i as u64 + 1)) as usize;
        tracks.swap(i, j);
    }
}

fn effective_source(config: &Config, selection: &Selection) -> Source {
    selection
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_else(|| config.source.clone())
}

/// Fetch the selected source, then wait `poll_secs` before refetching.
/// Random reshuffles only every 20 polls so the queue does not change
/// under a playing track.
pub fn watch(
    config: Config,
    selection: Selection,
    refresh: Refresh,
    bridge: Shared,
    events: Sender<Event>,
    stop: Receiver<()>,
) {
    let mut published: Option<Vec<(String, Option<u32>)>> = None;
    let mut failed = false;
    let mut fetched_once = false;
    loop {
        let source = effective_source(&config, &selection);
        let fetched = bridge.lock().map(|mut bridge| bridge.fetch_source(&source));
        match fetched {
            Ok(Ok(mut tracks)) => {
                fetched_once = true;
                failed = false;
                let sig = signature(&tracks);
                if published.as_ref() != Some(&sig) {
                    published = Some(sig);
                    // Playlists play shuffled by default; the set-based
                    // signature above keeps polls from reshuffling mid-play.
                    if config.shuffle
                        && matches!(source, Source::Playlist(_) | Source::PlaylistName(_))
                    {
                        shuffle(&mut tracks);
                    }
                    if events.send(Event::Library(tracks)).is_err() {
                        break;
                    }
                }
            }
            Ok(Err(err)) => {
                if !failed {
                    let _ = events.send(Event::Warning(format!(
                        "Cannot fetch Navidrome source: {err}"
                    )));
                }
                failed = true;
            }
            Err(_) => {
                if !failed {
                    let _ = events.send(Event::Warning("Navidrome bridge lock poisoned".into()));
                }
                failed = true;
            }
        }
        let wait = if matches!(source, Source::Random) && fetched_once {
            config.poll_secs.saturating_mul(20)
        } else {
            config.poll_secs
        };
        // Wait in 1s slices so a selection change or shutdown wakes us
        // promptly without polling the server more often than `wait`.
        let mut elapsed = 0u64;
        let mut interrupted = false;
        while elapsed < wait {
            if refresh.swap(false, Ordering::Relaxed) {
                break;
            }
            if stop.recv_timeout(Duration::from_secs(1)) != Err(RecvTimeoutError::Timeout) {
                interrupted = true;
                break;
            }
            elapsed += 1;
        }
        if interrupted {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            artist: String::new(),
            album: String::new(),
            album_id: None,
            cover_art: None,
            duration: Some(60),
            suffix: "mp3".into(),
        }
    }

    #[test]
    fn shuffle_is_a_permutation() {
        let mut tracks: Vec<_> = (0..20).map(|i| track(&format!("t{i}"))).collect();
        shuffle(&mut tracks);
        let mut ids: Vec<_> = tracks
            .iter()
            .map(|t| t.id.trim_start_matches('t').parse::<u32>().unwrap())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, (0..20).collect::<Vec<_>>());
    }

    #[test]
    fn signature_ignores_order() {
        let a = vec![track("a"), track("b"), track("c")];
        let b = vec![track("c"), track("a"), track("b")];
        assert_eq!(signature(&a), signature(&b));
        assert_ne!(signature(&a), signature(&[track("a"), track("b")]));
    }
}
