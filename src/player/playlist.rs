//! Server-ordered playback with wraparound and per-track failure tracking.
//! The cursor is an index into the current queue; replacing the queue keeps
//! pointing at the same track (by ID) or at the same position, so the next
//! search starts where the old queue left off.
use std::collections::HashSet;

use crate::navidrome::Track;

type Key = (String, Option<u32>);

fn key(track: &Track) -> Key {
    (track.id.clone(), track.duration)
}

#[derive(Default)]
pub(super) struct Playlist {
    tracks: Vec<Track>,
    failed: HashSet<Key>,
    cursor: Option<usize>,
    pub(super) backwards: bool,
}

impl Playlist {
    pub(super) fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.tracks.len()
    }

    pub(super) fn current(&self) -> Option<&Track> {
        self.cursor.and_then(|i| self.tracks.get(i))
    }

    pub(super) fn advance(&mut self) -> Option<Track> {
        let index = self.next()?;
        self.cursor = Some(index);
        Some(self.tracks[index].clone())
    }

    /// The track `advance` would play next, without moving the cursor.
    pub(super) fn advance_peek(&self) -> Option<Track> {
        self.next().map(|index| self.tracks[index].clone())
    }

    pub(super) fn reject_current(&mut self) -> Track {
        let track = self
            .cursor
            .and_then(|i| self.tracks.get(i))
            .cloned()
            .unwrap_or_else(Self::default_track);
        self.failed.insert(key(&track));
        track
    }

    fn default_track() -> Track {
        Track {
            id: String::new(),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            album_id: None,
            cover_art: None,
            duration: None,
            suffix: String::new(),
        }
    }

    /// Returns true when the currently playing track changed, so the player
    /// drops its decoder and starts from the new queue.
    pub(super) fn replace(&mut self, tracks: Vec<Track>) -> bool {
        let before = self.current().map(key);
        self.failed.retain(|k| tracks.iter().any(|t| &key(t) == k));
        let old_cursor = self.cursor;
        self.tracks = tracks;
        if let Some(ref before) = before
            && let Some(new_index) = self.tracks.iter().position(|t| key(t) == *before)
        {
            self.cursor = Some(new_index);
            return false;
        }
        // Keep the same position (clamped) for the next search, as with the
        // old path-ordered cursor.
        self.cursor = old_cursor.map(|i| i.min(self.tracks.len().saturating_sub(1)));
        self.cursor = if self.tracks.is_empty() {
            None
        } else {
            self.cursor
        };
        self.current().map(key) != before
    }

    fn next(&self) -> Option<usize> {
        if self.tracks.is_empty() || self.tracks.iter().all(|t| self.failed.contains(&key(t))) {
            return None;
        }
        let start = match self.cursor {
            Some(c) => {
                if self.backwards {
                    (c + self.tracks.len() - 1) % self.tracks.len()
                } else {
                    (c + 1) % self.tracks.len()
                }
            }
            None => {
                if self.backwards {
                    self.tracks.len() - 1
                } else {
                    0
                }
            }
        };
        for step in 0..self.tracks.len() {
            let index = if self.backwards {
                (start + self.tracks.len() - step) % self.tracks.len()
            } else {
                (start + step) % self.tracks.len()
            };
            if !self.failed.contains(&key(&self.tracks[index])) {
                return Some(index);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str, duration: u32) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            artist: String::new(),
            album: String::new(),
            album_id: None,
            cover_art: None,
            duration: Some(duration),
            suffix: "mp3".into(),
        }
    }

    #[test]
    fn both_directions_wrap_past_failed_tracks() {
        let mut list = Playlist::default();
        list.replace(vec![track("a", 1), track("b", 2), track("c", 3)]);
        assert_eq!(list.advance().map(|t| t.id), Some("a".into()));
        assert_eq!(list.advance().map(|t| t.id), Some("b".into()));
        list.reject_current();
        assert_eq!(list.advance().map(|t| t.id), Some("c".into()));
        assert_eq!(list.advance().map(|t| t.id), Some("a".into()));
        list.backwards = true;
        assert_eq!(list.advance().map(|t| t.id), Some("c".into()));
        assert_eq!(list.advance().map(|t| t.id), Some("a".into()));
    }

    #[test]
    fn identical_rescan_keeps_failures_but_replacement_can_play() {
        let mut list = Playlist::default();
        list.replace(vec![track("track", 1)]);
        list.advance().unwrap();
        list.reject_current();
        assert!(!list.replace(vec![track("track", 1)]));
        assert!(list.next().is_none());
        assert!(list.replace(vec![track("track", 2)]));
        assert_eq!(list.next().unwrap(), 0);
    }

    #[test]
    fn removing_current_track_keeps_its_place_in_queue() {
        let mut list = Playlist::default();
        list.replace(vec![track("b", 2)]);
        list.advance().unwrap();
        assert!(list.replace(vec![track("a", 1), track("c", 3)]));
        assert_eq!(list.next().unwrap(), 1);
    }

    #[test]
    fn empty_queue_has_no_next() {
        let mut list = Playlist::default();
        assert!(list.is_empty());
        assert!(list.next().is_none());
        assert!(list.advance().is_none());
    }
}
