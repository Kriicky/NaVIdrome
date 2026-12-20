//! Poll the Navidrome source on a separate thread so a slow Tailscale
//! round-trip never blocks a game tick or audio. A changed queue is only
//! published when the track list actually differs from the last one.
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use crate::navidrome::{Client, Config, Source};
use crate::player::Event;

fn signature(tracks: &[crate::navidrome::Track]) -> Vec<(String, Option<u32>)> {
    tracks.iter().map(|t| (t.id.clone(), t.duration)).collect()
}

/// Fetch the configured source, then wait `poll_secs` before refetching.
/// Random reshuffles only every 20 polls so the queue does not change
/// under a playing track.
pub fn watch(config: Config, events: Sender<Event>, stop: Receiver<()>) {
    let client = Client::new(config.clone());
    let mut published: Option<Vec<(String, Option<u32>)>> = None;
    let mut failed = false;
    let mut fetched_once = false;
    loop {
        match client.fetch_source() {
            Ok(tracks) => {
                fetched_once = true;
                if !failed {
                    // First success only: ping failures are already logged by lib.
                }
                failed = false;
                let sig = signature(&tracks);
                if published.as_ref() != Some(&sig) {
                    published = Some(sig);
                    if events.send(Event::Library(tracks)).is_err() {
                        break;
                    }
                }
            }
            Err(err) => {
                if !failed {
                    let _ = events.send(Event::Warning(err));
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
