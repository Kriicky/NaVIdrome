//! One interface over the three server protocols.
//!
//! Navidrome speaks Subsonic XML natively; Jellyfin and Plex speak JSON, so
//! their clients translate responses into the same Subsonic-like XML
//! (`<child>` / `<entry>` / `<playlist>` elements) that `navidrome::parse_tracks`
//! and `navidrome::parse_playlists` already understand. The bridge protocol,
//! the poll watcher, the player and cover art therefore stay backend-agnostic:
//! a track's `id` and `cover_art` are opaque strings each client interprets.

use crate::navidrome::{self, Backend, Config, Source};

pub trait BackendClient {
    fn ping(&self) -> Result<String, String>;
    fn source_xml_for(&self, source: &Source) -> Result<String, String>;
    fn playlists_xml(&self) -> Result<String, String>;
    fn fetch_track_bytes(&self, id: &str) -> Result<Vec<u8>, String>;
    fn cover_art(&self, id: &str) -> Result<Vec<u8>, String>;
    fn now_playing_id(&self, id: &str, epoch: u64) -> Result<(), String>;
    fn scrobble_id(&self, id: &str, started_epoch: u64) -> Result<(), String>;
}

pub enum Server {
    Navidrome(navidrome::Client),
    Jellyfin(crate::jellyfin::Client),
    Plex(crate::plex::Client),
}

impl Server {
    pub fn new(config: Config) -> Self {
        match config.backend {
            Backend::Navidrome => Self::Navidrome(navidrome::Client::new(config)),
            Backend::Jellyfin => Self::Jellyfin(crate::jellyfin::Client::new(config)),
            Backend::Plex => Self::Plex(crate::plex::Client::new(config)),
        }
    }
}

impl BackendClient for Server {
    fn ping(&self) -> Result<String, String> {
        match self {
            Self::Navidrome(client) => client.ping(),
            Self::Jellyfin(client) => client.ping(),
            Self::Plex(client) => client.ping(),
        }
    }

    fn source_xml_for(&self, source: &Source) -> Result<String, String> {
        match self {
            Self::Navidrome(client) => client.source_xml_for(source),
            Self::Jellyfin(client) => client.source_xml_for(source),
            Self::Plex(client) => client.source_xml_for(source),
        }
    }

    fn playlists_xml(&self) -> Result<String, String> {
        match self {
            Self::Navidrome(client) => client.playlists_xml(),
            Self::Jellyfin(client) => client.playlists_xml(),
            Self::Plex(client) => client.playlists_xml(),
        }
    }

    fn fetch_track_bytes(&self, id: &str) -> Result<Vec<u8>, String> {
        match self {
            Self::Navidrome(client) => client.fetch_track_bytes(id),
            Self::Jellyfin(client) => client.fetch_track_bytes(id),
            Self::Plex(client) => client.fetch_track_bytes(id),
        }
    }

    fn cover_art(&self, id: &str) -> Result<Vec<u8>, String> {
        match self {
            Self::Navidrome(client) => client.cover_art(id),
            Self::Jellyfin(client) => client.cover_art(id),
            Self::Plex(client) => client.cover_art(id),
        }
    }

    fn now_playing_id(&self, id: &str, epoch: u64) -> Result<(), String> {
        match self {
            Self::Navidrome(client) => client.now_playing_id(id, epoch),
            Self::Jellyfin(client) => client.now_playing_id(id, epoch),
            Self::Plex(client) => client.now_playing_id(id, epoch),
        }
    }

    fn scrobble_id(&self, id: &str, started_epoch: u64) -> Result<(), String> {
        match self {
            Self::Navidrome(client) => client.scrobble_id(id, started_epoch),
            Self::Jellyfin(client) => client.scrobble_id(id, started_epoch),
            Self::Plex(client) => client.scrobble_id(id, started_epoch),
        }
    }
}
