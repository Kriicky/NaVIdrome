//! Poll the Navidrome source on a separate thread so a slow Tailscale
//! round-trip never blocks a game tick or audio. A changed queue is only
//! published when the track list actually differs from the last one.
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use crate::bridge::Shared;
use crate::navidrome::{Config, Source, Track};
use crate::player::Event;

fn signature(tracks: &[Track]) -> Vec<(String, Option<u32>)> {
    tracks.iter().map(|t| (t.id.clone(), t.duration)).collect()
}

/// Fetch the configured source, then wait `poll_secs` before refetching.
/// Random reshuffles only every 20 polls so the queue does not change
/// under a playing track.
pub fn watch(config: Config, bridge: Shared, events: Sender<Event>, stop: Receiver<()>) {
    let mut published: Option<Vec<(String, Option<u32>)>> = None;
    let mut failed = false;
    let mut fetched_once = false;
    loop {
        let fetched = bridge.lock().map(|mut bridge| bridge.fetch_source());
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
        let wait = if matches!(config.source, Source::Random) && fetched_once {
            config.poll_secs.saturating_mul(20)
        } else {
            config.poll_secs
        };
        if stop.recv_timeout(Duration::from_secs(wait)) != Err(RecvTimeoutError::Timeout) {
            break;
        }
    }
}
