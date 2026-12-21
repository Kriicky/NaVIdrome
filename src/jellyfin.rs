//! Jellyfin API client.
//!
//! Jellyfin speaks JSON, so responses are translated into the same
//! Subsonic-like XML the Navidrome client produces (`<child>` / `<entry>` /
//! `<playlist>` elements), and the rest of the mod never sees the difference.
//!
//! Auth: `username` + `password` via `POST /Users/AuthenticateByName`, or an
//! API key in `token`. The client identity (and token, once known) rides in
//! the standard `Authorization: MediaBrowser …` header: Jellyfin 12
//! disables the legacy `X-Emby-*` headers by default, and the new form is
//! accepted by 10.11.11+ too. Both are sent, for older servers. Audio is
//! fetched with
//! `/Items/{id}/Download`, the original file. Scrobbling reports
//! `POST /Sessions/Playing` on start and `POST /Sessions/Playing/Progress`
//! at the usual 50% / 4-minute threshold.

use std::sync::Mutex;
use std::time::Duration;

use crate::http;
use crate::json::{self, Value};
use crate::navidrome::{self, Config, Source};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const PAGE: usize = 500;
const MAX_ALL: usize = 5000;
const FIELDS: &str = "PrimaryImageItemId,ParentPrimaryImageItemId,MediaSources";

pub struct Client {
    config: Config,
    /// Resolved `(access_token, user_id)`; filled on first use.
    session: Mutex<Option<(String, String)>>,
}

impl Client {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            session: Mutex::new(None),
        }
    }

    fn ensure_session(&self) -> Result<(String, String), String> {
        if let Some(session) = self.session.lock().ok().and_then(|g| g.clone()) {
            return Ok(session);
        }
        let session = if let Some(token) = &self.config.token {
            // An API key may be scoped to a user; resolve the first user
            // best-effort, since many endpoints accept a missing userId.
            let user_id = self
                .get_json_with_token(&format!("{}/Users", self.config.server), token)
                .ok()
                .and_then(|v| {
                    v.get("Items")
                        .and_then(Value::as_array)
                        .and_then(|items| items.first())
                        .and_then(|u| u.get("Id"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            (token.clone(), user_id)
        } else {
            let password = self
                .config
                .password
                .as_deref()
                .ok_or("jellyfin backend needs either password or token")?;
            let body = format!(
                "{{\"Username\":\"{}\",\"Pw\":\"{}\",\"RememberMe\":false}}",
                json::escape_json(&self.config.username),
                json::escape_json(password)
            );
            let response = self.post_json(
                &format!("{}/Users/AuthenticateByName", self.config.server),
                &identity_headers(None),
                &body,
            )?;
            let access = response
                .get("AccessToken")
                .and_then(Value::as_str)
                .ok_or("Jellyfin login response has no AccessToken")?
                .to_owned();
            let user_id = response
                .get("User")
                .and_then(|u| u.get("Id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            (access, user_id)
        };
        if let Ok(mut guard) = self.session.lock() {
            *guard = Some(session.clone());
        }
        Ok(session)
    }

    fn auth_headers(&self) -> Result<Vec<(String, String)>, String> {
        let (token, _) = self.ensure_session()?;
        Ok(identity_headers(Some(&token)))
    }

    fn get_json_with_token(&self, url: &str, token: &str) -> Result<Value, String> {
        let response = http::get_with(url, &identity_headers(Some(token)), REQUEST_TIMEOUT)?;
        if response.status != 200 {
            return Err(format!("GET {url}: HTTP {}", response.status));
        }
        json::parse(&String::from_utf8_lossy(&response.body))
    }

    fn get_json(&self, path: &str, extra: &[(String, String)]) -> Result<Value, String> {
        let headers = self.auth_headers()?;
        let url = if extra.is_empty() {
            format!("{}{path}", self.config.server)
        } else {
            format!("{}{path}?", self.config.server) + &http::query(extra)
        };
        let response = http::get_with(&url, &headers, REQUEST_TIMEOUT)?;
        if response.status != 200 {
            return Err(format!("GET {path}: HTTP {}", response.status));
        }
        json::parse(&String::from_utf8_lossy(&response.body))
    }

    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &str,
    ) -> Result<Value, String> {
        let mut all: Vec<(String, String)> = headers.to_vec();
        all.push(("Content-Type".into(), "application/json".into()));
        let response = http::send("POST", url, &all, Some(body.as_bytes()), REQUEST_TIMEOUT)?;
        if !(200..300).contains(&response.status) {
            let snippet = String::from_utf8_lossy(&response.body);
            let snippet = snippet.chars().take(200).collect::<String>();
            return Err(format!(
                "POST {url}: HTTP {}: {}",
                response.status,
                snippet.trim()
            ));
        }
        if response.body.is_empty() {
            return Ok(Value::Null);
        }
        json::parse(&String::from_utf8_lossy(&response.body))
    }

    fn post(&self, path: &str, body: &str) -> Result<(), String> {
        let headers = self.auth_headers()?;
        let mut all = headers;
        all.push(("Content-Type".into(), "application/json".into()));
        let response = http::send(
            "POST",
            &format!("{}{path}", self.config.server),
            &all,
            Some(body.as_bytes()),
            REQUEST_TIMEOUT,
        )?;
        if !(200..300).contains(&response.status) {
            return Err(format!("POST {path}: HTTP {}", response.status));
        }
        Ok(())
    }

    pub fn ping(&self) -> Result<String, String> {
        let info = self.get_json("/System/Info", &[])?;
        let name = info
            .get("ServerName")
            .and_then(Value::as_str)
            .unwrap_or("Jellyfin");
        let version = info
            .get("Version")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        Ok(format!("{name} {version}"))
    }

    fn user_params(&self, extra: &[(String, String)]) -> Result<Vec<(String, String)>, String> {
        let (_, user_id) = self.ensure_session()?;
        let mut params = Vec::new();
        if !user_id.is_empty() {
            params.push(("userId".into(), user_id));
        }
        params.extend(extra.iter().cloned());
        Ok(params)
    }

    fn base_item_params(&self) -> Result<Vec<(String, String)>, String> {
        self.user_params(&[("Fields".into(), FIELDS.into())])
    }

    fn playlist_items(&self, playlist_id: &str) -> Result<String, String> {
        let items = self.fetch_paged(
            &format!("/Playlists/{playlist_id}/Items"),
            &self.base_item_params()?,
            PAGE,
            MAX_ALL,
        )?;
        Ok(items_to_xml(&items))
    }

    fn fetch_paged(
        &self,
        path: &str,
        params: &[(String, String)],
        page_size: usize,
        cap: usize,
    ) -> Result<Vec<Value>, String> {
        let mut items = Vec::new();
        let mut start = 0usize;
        loop {
            let mut page_params = params.to_vec();
            page_params.push(("StartIndex".into(), start.to_string()));
            page_params.push(("Limit".into(), page_size.to_string()));
            let result = self.get_json(path, &page_params)?;
            let total = result.get("TotalRecordCount").and_then(Value::as_u64);
            let page: Vec<Value> = result
                .get("Items")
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

    pub fn playlists(&self) -> Result<Vec<(String, String)>, String> {
        let result = self.get_json("/Playlists", &self.user_params(&[])?)?;
        Ok(result
            .get("Items")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some((
                            item.get("Id").and_then(Value::as_str)?.to_owned(),
                            item.get("Name")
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

    pub fn source_xml_for(&self, source: &Source) -> Result<String, String> {
        match source {
            Source::Playlist(id) => self.playlist_items(id),
            Source::PlaylistName(name) => self.playlist_items(&self.find_playlist(name)?),
            Source::Starred => {
                let mut params = self.base_item_params()?;
                params.push(("IncludeItemTypes".into(), "Audio".into()));
                params.push(("Recursive".into(), "true".into()));
                params.push(("Filters".into(), "IsFavorite".into()));
                Ok(items_to_xml(
                    &self.fetch_paged("/Items", &params, PAGE, MAX_ALL)?,
                ))
            }
            Source::Random => {
                let mut params = self.base_item_params()?;
                params.push(("IncludeItemTypes".into(), "Audio".into()));
                params.push(("Recursive".into(), "true".into()));
                params.push(("SortBy".into(), "Random".into()));
                params.push(("SortOrder".into(), "Ascending".into()));
                params.push(("Limit".into(), self.config.random_size.to_string()));
                let result = self.get_json("/Items", &params)?;
                Ok(items_to_xml(
                    result
                        .get("Items")
                        .and_then(Value::as_array)
                        .map(|items| items.to_vec())
                        .unwrap_or_default()
                        .as_slice(),
                ))
            }
            Source::Genre(name) => {
                let mut params = self.base_item_params()?;
                params.push(("IncludeItemTypes".into(), "Audio".into()));
                params.push(("Recursive".into(), "true".into()));
                params.push(("Genres".into(), name.clone()));
                params.push(("Limit".into(), self.config.random_size.to_string()));
                let result = self.get_json("/Items", &params)?;
                Ok(items_to_xml(
                    result
                        .get("Items")
                        .and_then(Value::as_array)
                        .map(|items| items.to_vec())
                        .unwrap_or_default()
                        .as_slice(),
                ))
            }
            Source::All => {
                let mut params = self.base_item_params()?;
                params.push(("IncludeItemTypes".into(), "Audio".into()));
                params.push(("Recursive".into(), "true".into()));
                Ok(items_to_xml(
                    &self.fetch_paged("/Items", &params, PAGE, MAX_ALL)?,
                ))
            }
        }
    }

    pub fn fetch_track_bytes(&self, id: &str) -> Result<Vec<u8>, String> {
        let headers = self.auth_headers()?;
        let response = http::get_with(
            &format!("{}/Items/{id}/Download", self.config.server),
            &headers,
            REQUEST_TIMEOUT,
        )?;
        if response.status != 200 {
            return Err(format!("Download for track {id}: HTTP {}", response.status));
        }
        if response.body.is_empty() {
            return Err(format!("Download for track {id} returned no audio"));
        }
        Ok(response.body)
    }

    pub fn cover_art(&self, id: &str) -> Result<Vec<u8>, String> {
        let headers = self.auth_headers()?;
        let response = http::get_with(
            &format!("{}/Items/{id}/Images/Primary?width=256", self.config.server),
            &headers,
            REQUEST_TIMEOUT,
        )?;
        if response.status != 200 {
            return Err(format!("Primary image for {id}: HTTP {}", response.status));
        }
        if response.body.is_empty() {
            return Err(format!("Primary image for {id} returned no image"));
        }
        Ok(response.body)
    }

    pub fn now_playing_id(&self, id: &str, _epoch: u64) -> Result<(), String> {
        let body = format!(
            "{{\"ItemId\":\"{}\",\"CanSeek\":true,\"IsPaused\":false,\"PlayMethod\":\"DirectStream\"}}",
            json::escape_json(id)
        );
        self.post("/Sessions/Playing", &body)
    }

    pub fn scrobble_id(&self, id: &str, started_epoch: u64) -> Result<(), String> {
        // Jellyfin counts a play from progress reports; send the position
        // reached at the 50% / 4-minute threshold (ticks = 100 ns).
        let elapsed = navidrome::epoch_seconds().saturating_sub(started_epoch);
        let body = format!(
            "{{\"ItemId\":\"{}\",\"PositionTicks\":{},\"IsPaused\":false}}",
            json::escape_json(id),
            elapsed.saturating_mul(10_000_000)
        );
        self.post("/Sessions/Playing/Progress", &body)
    }
}

/// Client identity as a `MediaBrowser` authorization value, with `Token`
/// appended when one is known. Sent as both the standard `Authorization`
/// header (required since Jellyfin 12) and the legacy `X-Emby-Authorization`.
fn identity_headers(token: Option<&str>) -> Vec<(String, String)> {
    let mut value = format!(
        "MediaBrowser Client=\"NaVIdrome\", Device=\"PengVIn\", \
         DeviceId=\"navidrome-pengvin\", Version=\"{}\"",
        env!("CARGO_PKG_VERSION")
    );
    if let Some(token) = token {
        value.push_str(&format!(", Token=\"{token}\""));
    }
    vec![
        ("Authorization".into(), value.clone()),
        ("X-Emby-Authorization".into(), value),
    ]
}

/// Translate Jellyfin `BaseItemDto`s into `<child>` XML the shared parser
/// understands. Pure, so it is unit-tested without a server.
pub fn items_to_xml(items: &[Value]) -> String {
    let mut out = String::from("<subsonic-response status=\"ok\">");
    for item in items {
        let Some(id) = item.get("Id").and_then(Value::as_str) else {
            continue;
        };
        let title = item.get("Name").and_then(Value::as_str).unwrap_or_default();
        let artist = string_array(item, "Artists")
            .into_iter()
            .chain(string_array(item, "AlbumArtists"))
            .collect::<Vec<_>>();
        let artist = artist.first().cloned().unwrap_or_default();
        let album = item
            .get("Album")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let album_id = item.get("AlbumId").and_then(Value::as_str);
        let cover = item
            .get("PrimaryImageItemId")
            .and_then(Value::as_str)
            .or_else(|| item.get("ParentPrimaryImageItemId").and_then(Value::as_str))
            .unwrap_or(id);
        let duration = item
            .get("RunTimeTicks")
            .and_then(Value::as_u64)
            .map(|ticks| (ticks / 10_000_000) as u32);
        let suffix = item
            .get("MediaSources")
            .and_then(Value::as_array)
            .and_then(|sources| sources.first())
            .and_then(|source| source.get("Container"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        out.push_str(&format!(
            "<child id=\"{}\" title=\"{}\" artist=\"{}\" album=\"{}\" albumId=\"{}\" \
             coverArt=\"{}\" duration=\"{}\" suffix=\"{}\"/>",
            json::escape_attr(id),
            json::escape_attr(title),
            json::escape_attr(&artist),
            json::escape_attr(album),
            json::escape_attr(album_id.unwrap_or_default()),
            json::escape_attr(cover),
            duration.map(|d| d.to_string()).unwrap_or_default(),
            json::escape_attr(&suffix),
        ));
    }
    out.push_str("</subsonic-response>");
    out
}

fn string_array(item: &Value, key: &str) -> Vec<String> {
    item.get(key)
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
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
        let items = json::parse(
            r#"[
                {"Id":"jf-1","Name":"L'été","Album":"Songs","AlbumId":"alb-1",
                 "Artists":["Demo Artist"],"AlbumArtists":["Demo Artist"],
                 "RunTimeTicks":1250000000,"PrimaryImageItemId":"cover-1",
                 "MediaSources":[{"Container":"FLAC"}]},
                {"Id":"jf-2","Name":"Second","Album":"Songs","AlbumId":"alb-1",
                 "RunTimeTicks":900000000,
                 "MediaSources":[{"Container":"mp3"}]}
            ]"#,
        )
        .unwrap();
        let tracks = parse_tracks(&items_to_xml(items.as_array().unwrap()));
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].id, "jf-1");
        assert_eq!(tracks[0].title, "L'été");
        assert_eq!(tracks[0].artist, "Demo Artist");
        assert_eq!(tracks[0].duration, Some(125));
        assert_eq!(tracks[0].suffix, "flac");
        assert_eq!(tracks[0].cover_art.as_deref(), Some("cover-1"));
        assert_eq!(tracks[1].cover_art.as_deref(), Some("jf-2"));
    }

    #[test]
    fn identity_headers_carry_client_and_optional_token() {
        let login = identity_headers(None);
        assert_eq!(login.len(), 2);
        assert_eq!(login[0].0, "Authorization");
        assert_eq!(login[1].0, "X-Emby-Authorization");
        assert!(login[0].1.starts_with("MediaBrowser Client=\"NaVIdrome\""));
        assert!(login[0].1.contains("Device=\"PengVIn\""));
        assert!(login[0].1.contains("DeviceId=\"navidrome-pengvin\""));
        assert!(!login[0].1.contains("Token="));
        let authed = identity_headers(Some("abc123"));
        assert!(authed[0].1.ends_with(", Token=\"abc123\""));
        assert_eq!(authed[0].1, authed[1].1);
    }

    #[test]
    fn playlists_translate() {
        let xml = playlists_to_xml(&[("42".into(), "Road Trip".into())]);
        assert!(xml.contains(r#"<playlist id="42" name="Road Trip"/>"#));
    }
}
