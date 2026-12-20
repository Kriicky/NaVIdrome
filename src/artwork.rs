//! Fetch, shrink and publish cover art off the script, overlay and audio threads.
use std::io::Cursor;
use std::sync::mpsc::Receiver;

use image::{ImageFormat, ImageReader, imageops::FilterType};
use pengvin_mod::{Host, LogLevel};

use crate::bridge::Shared;
use crate::navidrome::Track;
use crate::station::wheel;

pub const MAX_COVER_BYTES: usize = 16 * 1024 * 1024;

fn thumbnail(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() > MAX_COVER_BYTES {
        return None;
    }
    let mut reader = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    let picture = reader.decode().ok()?;
    let mut png = Cursor::new(Vec::new());
    picture
        .resize_to_fill(256, 256, FilterType::Triangle)
        .write_to(&mut png, ImageFormat::Png)
        .ok()?;
    Some(png.into_inner())
}

fn cover(bridge: &mut Shared, track: &Track) -> Option<Vec<u8>> {
    // Prefer the track's own cover, falling back to its album's.
    let id = track.cover_art.as_deref().or(track.album_id.as_deref())?;
    bridge
        .lock()
        .ok()?
        .cover_bytes(id)
        .ok()
        .and_then(|data| thumbnail(&data))
}

pub fn run(host: Host, requests: Receiver<Option<Track>>, mut bridge: Shared) {
    while let Ok(track) = requests.recv() {
        // Leave the previous cover on screen until the replacement is ready.
        let bytes = latest_cover(track, &requests, |track| cover(&mut bridge, track));
        let message = if bytes.is_empty() {
            "No usable cover, using MOD logo"
        } else {
            "Cover art ready for NaVIdrome"
        };
        wheel::publish(bytes);
        host.log(LogLevel::Info, message);
    }
}

fn latest_cover(
    mut track: Option<Track>,
    requests: &Receiver<Option<Track>>,
    mut load: impl FnMut(&Track) -> Option<Vec<u8>> + std::panic::RefUnwindSafe,
) -> Vec<u8> {
    loop {
        for latest in requests.try_iter() {
            track = latest;
        }
        let bytes = track.as_ref().and_then(|track| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| load(track)))
                .ok()
                .flatten()
        });
        // A skip during decoding supersedes even a failed or missing cover.
        match requests.try_recv() {
            Ok(newer) => track = newer,
            Err(_) => return bytes.unwrap_or_default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_during_decode_discards_intermediate_results() {
        let (send, requests) = std::sync::mpsc::channel();
        let mk = |id: &str| Track {
            id: id.into(),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            album_id: None,
            cover_art: None,
            duration: None,
            suffix: String::new(),
        };
        let bytes = latest_cover(Some(mk("first")), &requests, |track| {
            if track.id == "first" {
                send.send(Some(mk("skipped"))).unwrap();
                return Some(vec![1]);
            }
            if track.id == "skipped" {
                send.send(Some(mk("latest"))).unwrap();
                return None;
            }
            Some(vec![2])
        });
        assert_eq!(bytes, [2]);
    }

    #[test]
    fn missing_cover_or_empty_playlist_clears_previous_art() {
        let (_send, requests) = std::sync::mpsc::channel();
        let track = Track {
            id: "no-art".into(),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            album_id: None,
            cover_art: None,
            duration: None,
            suffix: String::new(),
        };
        assert!(latest_cover(Some(track), &requests, |_| None).is_empty());
        assert!(latest_cover(None, &requests, |_| Some(vec![1])).is_empty());
    }

    #[test]
    fn broken_art_is_ignored() {
        assert!(thumbnail(b"not an image").is_none());
    }
}
