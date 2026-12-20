//! Poll the Navidrome source on a separate thread so a slow Tailscale
//! round-trip never blocks a game tick or audio. A changed queue is only
//! published when the track list actually differs from the last one.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{
    Arc, Mutex,
    mpsc::{Receiver, RecvTimeoutError, Sender},
};
use std::time::Duration;

use crate::bridge::Shared;
use crate::navidrome::{Config, Source, Track};
use crate::player::Event;

/// The Mod Menu source selection: `None` means "use the `source` from
/// navidrome.toml". Set by the settings callback, read on every poll.
pub type Selection = Arc<Mutex<Option<Source>>>;
/// Set by the settings callback so the next poll fetches immediately
/// instead of waiting out `poll_secs`.
pub type Refresh = Arc<AtomicBool>;

fn signature(tracks: &[Track]) -> Vec<(String, Option<u32>)> {
    tracks.iter().map(|t| (t.id.clone(), t.duration)).collect()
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
            Ok(Ok(tracks)) => {
                fetched_once = true;
                failed = false;
                let sig = signature(&tracks);
                if published.as_ref() != Some(&sig) {
                    published = Some(sig);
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
