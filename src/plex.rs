//! Plex Media Server client.
//!
//! Plex speaks JSON when asked (`Accept: application/json`), so responses
//! are translated into the same Subsonic-like XML the Navidrome client
//! produces. Auth is a single `X-Plex-Token` (the `token` config key) —
//! Plex has no username/password API. Audio is fetched from the first
//! `Media` part's `key`, the original file. Scrobbling uses the timeline
//! and `/:/scrobble` endpoints, at the usual 50% / 4-minute threshold.

use std::sync::Mutex;
use std::time::Duration;

use crate::http;
use crate::json::{self, Value};
use crate::navidrome::{Config, Source};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const PAGE: usize = 200;
const MAX_ALL: usize = 5000;

pub struct Client {
    config: Config,
    /// First music (`type = "artist"`) library section key, resolved once.
    music_section: Mutex<Option<String>>,
}

impl Client {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            music_section: Mutex::new(None),
        }
    }

    fn token(&self) -> Result<&str, String> {
        self.config
            .token
            .as_deref()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| "plex backend needs a token (your X-Plex-Token)".to_owned())
    }

    fn headers(&self) -> Result<Vec<(String, String)>, String> {
        Ok(vec![
            ("Accept".into(), "application/json".into()),
            ("X-Plex-Token".into(), self.token()?.to_owned()),
            (
                "X-Plex-Client-Identifier".into(),
                "navidrome-pengvin".into(),
            ),
            ("X-Plex-Product".into(), "NaVIdrome".into()),
        ])
    }

    fn url(&self, path: &str, extra: &[(String, String)]) -> String {
        if extra.is_empty() {
            format!("{}{path}", self.config.server)
        } else {
            format!("{}{path}?", self.config.server) + &http::query(extra)
        }
    }

    fn get_json(&self, path: &str, extra: &[(String, String)]) -> Result<Value, String> {
        let url = self.url(path, extra);
        let response = http::get_with(&url, &self.headers()?, REQUEST_TIMEOUT)?;
        if response.status != 200 {
            return Err(format!("GET {path}: HTTP {}", response.status));
        }
        json::parse(&String::from_utf8_lossy(&response.body))
    }

    fn get_bytes(&self, path: &str) -> Result<Vec<u8>, String> {
        let url = self.url(path, &[]);
        let response = http::get_with(&url, &self.headers()?, REQUEST_TIMEOUT)?;
        if response.status != 200 {
            return Err(format!("GET {path}: HTTP {}", response.status));
        }
        Ok(response.body)
    }

    fn put(&self, path: &str, extra: &[(String, String)]) -> Result<(), String> {
        let url = self.url(path, extra);
        let response = http::send("PUT", &url, &self.headers()?, None, REQUEST_TIMEOUT)?;
        if !(200..300).contains(&response.status) {
            return Err(format!("PUT {path}: HTTP {}", response.status));
        }
        Ok(())
    }

    fn music_section(&self) -> Result<String, String> {
        if let Some(key) = self.music_section.lock().ok().and_then(|g| g.clone()) {
            return Ok(key);
        }
        let sections = self.get_json("/library/sections", &[])?;
        let key = sections
            .get("MediaContainer")
            .and_then(|c| c.get("Directory"))
            .and_then(Value::as_array)
            .and_then(|dirs| {
                dirs.iter()
                    .find(|d| d.get("type").and_then(Value::as_str) == Some("artist"))
            })
            .and_then(|d| d.get("key"))
            .and_then(Value::as_str)
            .ok_or("Plex server has no music library (section type \"artist\")")?
            .to_owned();
        if let Ok(mut guard) = self.music_section.lock() {
            *guard = Some(key.clone());
        }
        Ok(key)
    }

    pub fn ping(&self) -> Result<String, String> {
        let identity = self.get_json("/identity", &[])?;
        let container = identity.get("MediaContainer").unwrap_or(&identity);
        let name = container
            .get("friendlyName")
            .and_then(Value::as_str)
            .unwrap_or("Plex");
        let version = container
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        Ok(format!("{name} {version}"))
    }

    /// Fetch `Metadata` arrays page by page until `totalSize` is covered.
    fn fetch_metadata_paged(
        &self,
        path: &str,
        extra: &[(String, String)],
        cap: usize,
    ) -> Result<Vec<Value>, String> {
        let mut items = Vec::new();
        let mut start = 0usize;
        loop {
            let mut headers = self.headers()?;
            headers.push(("X-Plex-Container-Start".into(), start.to_string()));
            headers.push(("X-Plex-Container-Size".into(), PAGE.to_string()));
            let response = http::get_with(&self.url(path, extra), &headers, REQUEST_TIMEOUT)?;
            if response.status != 200 {
                return Err(format!("GET {path}: HTTP {}", response.status));
            }
            let container = json::parse(&String::from_utf8_lossy(&response.body))?
                .get("MediaContainer")
                .cloned()
                .unwrap_or(Value::Null);
            let total = container.get("totalSize").and_then(Value::as_u64);
            let page: Vec<Value> = container
                .get("Metadata")
                .and_then(Value::as_array)
                .map(|items| items.to_vec())
                .unwrap_or_default();
            let got = page.len();
            items.extend(page);
            if got == 0 || items.len() >= cap || total.is_some_and(|t| items.len() >= t as usize) {
                break;
            }
            start += got;
        }
        Ok(items)
    }

    fn section_tracks(&self, extra: &[(String, String)], cap: usize) -> Result<String, String> {
        let section = self.music_section()?;
        let mut params = vec![("type".into(), "10".into())];
        params.extend(extra.iter().cloned());
        Ok(items_to_xml(&self.fetch_metadata_paged(
            &format!("/library/sections/{section}/all"),
            &params,
            cap,
        )?))
    }

    pub fn playlists(&self) -> Result<Vec<(String, String)>, String> {
        let result = self.get_json("/playlists", &[("playlistType".into(), "audio".into())])?;
        Ok(result
            .get("MediaContainer")
            .and_then(|c| c.get("Metadata"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some((
                            item.get("ratingKey").and_then(Value::as_str)?.to_owned(),
                            item.get("title")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    pub fn playlists_xml(&self) -> Result<String, String> {
        Ok(playlists_to_xml(&self.playlists()?))
    }

    fn find_playlist(&self, name: &str) -> Result<String, String> {
        let playlists = self.playlists()?;
        let found = playlists
            .iter()
            .find(|(_, n)| n == name)
            .or_else(|| playlists.iter().find(|(_, n)| n.eq_ignore_ascii_case(name)))
            .ok_or_else(|| {
                format!(
                    "No playlist named {name:?}. Available: {}",
                    playlists
                        .iter()
                        .map(|(id, n)| format!("{n} ({id})"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
        Ok(found.0.clone())
    }

    pub fn source_xml_for(&self, source: &Source) -> Result<String, String> {
        match source {
            Source::Playlist(id) => Ok(items_to_xml(&self.fetch_metadata_paged(
                &format!("/playlists/{id}/items"),
                &[("type".into(), "10".into())],
                MAX_ALL,
            )?)),
            Source::PlaylistName(name) => {
                let id = self.find_playlist(name)?;
                self.source_xml_for(&Source::Playlist(id))
            }
            Source::Starred => self.section_tracks(&[("loved".into(), "1".into())], MAX_ALL),
            Source::Random => {
                // A single page: random order, capped at random_size.
                let section = self.music_section()?;
                let mut headers = self.headers()?;
                headers.push(("X-Plex-Container-Start".into(), "0".into()));
                headers.push((
                    "X-Plex-Container-Size".into(),
                    self.config.random_size.to_string(),
                ));
                let response = http::get_with(
                    &self.url(
                        &format!("/library/sections/{section}/all"),
                        &[
                            ("type".into(), "10".into()),
                            ("sort".into(), "random".into()),
                        ],
                    ),
                    &headers,
                    REQUEST_TIMEOUT,
                )?;
                if response.status != 200 {
                    return Err(format!("GET random: HTTP {}", response.status));
                }
                let container = json::parse(&String::from_utf8_lossy(&response.body))?
                    .get("MediaContainer")
                    .cloned()
                    .unwrap_or(Value::Null);
                Ok(items_to_xml(
                    container
                        .get("Metadata")
                        .and_then(Value::as_array)
                        .map(|items| items.to_vec())
                        .unwrap_or_default()
                        .as_slice(),
                ))
            }
            Source::Genre(name) => {
                // Genre filters take a tag id, not a name: resolve it
                // through the section's genre menu first.
                let section = self.music_section()?;
                let genres = self.get_json(&format!("/library/sections/{section}/genre"), &[])?;
                let genre = genres
                    .get("MediaContainer")
                    .and_then(|c| c.get("Directory"))
                    .and_then(Value::as_array)
                    .and_then(|dirs| {
                        dirs.iter()
                            .find(|d| d.get("title").and_then(Value::as_str) == Some(name.as_str()))
                    })
                    .ok_or_else(|| format!("No genre named {name:?} in the Plex music library"))?;
                let fast_key = genre
                    .get("fastKey")
                    .and_then(Value::as_str)
                    .ok_or("Plex genre entry has no fastKey")?;
                // fastKey is "/library/sections/{key}/all?genre={id}"; fetch
                // that URL directly, adding the track type filter.
                let path = format!("{fast_key}&type=10");
                Ok(items_to_xml(&self.fetch_metadata_paged(
                    &path,
                    &[],
                    self.config.random_size,
                )?))
            }
            Source::All => self.section_tracks(&[], MAX_ALL),
        }
    }

    pub fn fetch_track_bytes(&self, id: &str) -> Result<Vec<u8>, String> {
        let metadata = self.get_json(&format!("/library/metadata/{id}"), &[])?;
        let part_key = metadata
            .get("MediaContainer")
            .and_then(|c| c.get("Metadata"))
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(|item| {
                item.get("Media")
                    .and_then(Value::as_array)
                    .and_then(|media| media.first())
                    .and_then(|media| media.get("Part"))
                    .and_then(Value::as_array)
                    .and_then(|parts| parts.first())
                    .and_then(|part| part.get("key"))
                    .and_then(Value::as_str)
            })
            .ok_or_else(|| format!("No media part for track {id}"))?;
        let bytes = self.get_bytes(part_key)?;
        if bytes.is_empty() {
            return Err(format!("Part for track {id} returned no audio"));
        }
        Ok(bytes)
    }

    pub fn cover_art(&self, id: &str) -> Result<Vec<u8>, String> {
        let bytes = self.get_bytes(id)?;
        if bytes.is_empty() {
            return Err(format!("Cover art for {id} returned no image"));
        }
        Ok(bytes)
    }

    pub fn now_playing_id(&self, id: &str, _epoch: u64) -> Result<(), String> {
        self.put(
            "/:/timeline",
            &[
                ("ratingKey".into(), id.into()),
                ("identifier".into(), "com.plexapp.plugins.library".into()),
                ("state".into(), "playing".into()),
                ("progress".into(), "0".into()),
            ],
        )
    }

    pub fn scrobble_id(&self, id: &str, _started_epoch: u64) -> Result<(), String> {
        self.put(
            "/:/scrobble",
            &[
                ("key".into(), id.into()),
                ("identifier".into(), "com.plexapp.plugins.library".into()),
            ],
        )
    }
}

/// Translate Plex `Metadata` track entries into `<child>` XML. Pure, so it
/// is unit-tested without a server.
pub fn items_to_xml(items: &[Value]) -> String {
    let mut out = String::from("<subsonic-response status=\"ok\">");
    for item in items {
        let Some(id) = item.get("ratingKey").and_then(Value::as_str) else {
            continue;
        };
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let artist = item
            .get("grandparentTitle")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let album = item
            .get("parentTitle")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let album_id = item.get("parentRatingKey").and_then(Value::as_str);
        let cover = item
            .get("thumb")
            .and_then(Value::as_str)
            .or_else(|| item.get("grandparentThumb").and_then(Value::as_str))
            .or_else(|| item.get("parentThumb").and_then(Value::as_str));
        let duration = item
            .get("duration")
            .and_then(Value::as_u64)
            .map(|ms| (ms / 1000) as u32);
        let suffix = item
            .get("Media")
            .and_then(Value::as_array)
            .and_then(|media| media.first())
            .and_then(|media| media.get("container"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        out.push_str(&format!(
            "<child id=\"{}\" title=\"{}\" artist=\"{}\" album=\"{}\" albumId=\"{}\" \
             coverArt=\"{}\" duration=\"{}\" suffix=\"{}\"/>",
            json::escape_attr(id),
            json::escape_attr(title),
            json::escape_attr(artist),
            json::escape_attr(album),
            json::escape_attr(album_id.unwrap_or_default()),
            json::escape_attr(cover.unwrap_or_default()),
            duration.map(|d| d.to_string()).unwrap_or_default(),
            json::escape_attr(&suffix),
        ));
    }
    out.push_str("</subsonic-response>");
    out
}

fn playlists_to_xml(playlists: &[(String, String)]) -> String {
    let mut out = String::from("<subsonic-response status=\"ok\"><playlists>");
    for (id, name) in playlists {
        out.push_str(&format!(
            "<playlist id=\"{}\" name=\"{}\"/>",
            json::escape_attr(id),
            json::escape_attr(name)
        ));
    }
    out.push_str("</playlists></subsonic-response>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::navidrome::parse_tracks;

    #[test]
    fn items_translate_to_tracks() {
        let container = json::parse(
            r#"{"MediaContainer":{"Metadata":[
                {"ratingKey":"123","title":"L'ete","grandparentTitle":"Demo Artist",
                 "parentTitle":"Songs","parentRatingKey":"55","duration":125400,
                 "thumb":"/library/metadata/123/thumb",
                 "Media":[{"container":"FLAC","Part":[{"key":"/library/parts/1.flac"}]}]},
                {"ratingKey":"124","title":"Second","grandparentTitle":"Demo Artist",
                 "parentTitle":"Songs","parentRatingKey":"55","duration":90000,
                 "grandparentThumb":"/library/metadata/55/thumb",
                 "Media":[{"container":"mp3","Part":[{"key":"/library/parts/2.mp3"}]}]}
            ]}}"#,
        )
        .unwrap();
        let metadata = container
            .get("MediaContainer")
            .and_then(|c| c.get("Metadata"))
            .and_then(Value::as_array)
            .unwrap()
            .to_vec();
        let tracks = parse_tracks(&items_to_xml(&metadata));
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].id, "123");
        assert_eq!(tracks[0].duration, Some(125));
        assert_eq!(tracks[0].suffix, "flac");
        assert_eq!(
            tracks[0].cover_art.as_deref(),
            Some("/library/metadata/123/thumb")
        );
        assert_eq!(tracks[0].album_id.as_deref(), Some("55"));
        assert_eq!(
            tracks[1].cover_art.as_deref(),
            Some("/library/metadata/55/thumb")
        );
    }

    #[test]
    fn playlists_translate() {
        let xml = playlists_to_xml(&[("42".into(), "Road Trip".into())]);
        assert!(xml.contains(r#"<playlist id="42" name="Road Trip"/>"#));
    }
}
