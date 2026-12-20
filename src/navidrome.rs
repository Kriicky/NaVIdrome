//! Subsonic API client for Navidrome (OpenSubsonic, API 1.16.1 on the
//! server this was built against).
//!
//! Authentication uses the salted token scheme: `p = md5(password + salt)`.
//! The plain password never leaves the mod. An optional `token` replaces the
//! password for servers that use token-only auth.
//!
//! Audio is fetched with `stream.view` in its original format and cached to
//! a local file, so the existing Symphonia decoder (and its rewind seek)
//! works unchanged.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::http;

pub const API_VERSION: &str = "1.16.1";
pub const CLIENT: &str = "NaVIdrome";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Playlist(String),     // by ID
    PlaylistName(String), // resolved by name on every poll
    Starred,
    Random,
    Genre(String),
    All,
}

impl Source {
    pub fn parse(value: &str) -> Result<Self, String> {
        let value = value.trim();
        match value {
            "starred" => Ok(Self::Starred),
            "random" => Ok(Self::Random),
            "all" => Ok(Self::All),
            _ if value.starts_with("playlist:") => {
                let id = value.trim_start_matches("playlist:").trim();
                if id.is_empty() {
                    return Err("source \"playlist:\" needs a playlist ID".into());
                }
                Ok(Self::Playlist(id.to_owned()))
            }
            _ if value.starts_with("playlist-name:") => {
                let name = value.trim_start_matches("playlist-name:").trim();
                if name.is_empty() {
                    return Err("source \"playlist-name:\" needs a playlist name".into());
                }
                Ok(Self::PlaylistName(name.to_owned()))
            }
            _ if value.starts_with("genre:") => {
                let name = value.trim_start_matches("genre:").trim();
                if name.is_empty() {
                    return Err("source \"genre:\" needs a genre name".into());
                }
                Ok(Self::Genre(name.to_owned()))
            }
            _ => Err(format!(
                "Unknown source {value:?}: use starred, random, all, \
                 playlist:<id>, playlist-name:<name> or genre:<name>"
            )),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub server: String,
    pub username: String,
    pub password: Option<String>,
    pub token: Option<String>,
    pub source: Source,
    pub poll_secs: u64,
    pub random_size: usize,
    pub scrobble: bool,
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        value[1..value.len() - 1].to_owned()
    } else {
        value.to_owned()
    }
}

/// Minimal `key = "value"` parser for navidrome.toml. Unknown keys are an
/// error so a typo cannot silently fall back to a default.
pub fn parse_config(text: &str) -> Result<Config, String> {
    let mut server = "http://192.168.1.10:4533".to_owned();
    let mut username: Option<String> = None;
    let mut password: Option<String> = None;
    let mut token: Option<String> = None;
    let mut source = Source::Starred;
    let mut poll_secs: u64 = 60;
    let mut random_size: usize = 50;
    let mut scrobble = true;
    for (line_no, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!(
                "navidrome.toml line {}: expected key = value",
                line_no + 1
            ));
        };
        let key = key.trim();
        // Strip an inline comment, but not a '#' inside a quoted value.
        let mut value = value.trim();
        let mut in_quote = false;
        for (i, ch) in value.char_indices() {
            match ch {
                '"' | '\'' => in_quote = !in_quote,
                '#' if !in_quote => {
                    value = value[..i].trim_end();
                    break;
                }
                _ => {}
            }
        }
        let value = unquote(value);
        match key {
            "server" => server = value,
            "username" => username = Some(value),
            "password" => password = Some(value),
            "token" => token = Some(value),
            "source" => source = Source::parse(&value)?,
            "poll_secs" => {
                poll_secs = value
                    .parse()
                    .map_err(|_| format!("poll_secs must be a number, got {value:?}"))?;
                if poll_secs == 0 {
                    return Err("poll_secs must be at least 1".into());
                }
            }
            "random_size" => {
                random_size = value
                    .parse()
                    .map_err(|_| format!("random_size must be a number, got {value:?}"))?;
                if random_size == 0 {
                    return Err("random_size must be at least 1".into());
                }
            }
            "scrobble" => {
                scrobble = match value.as_str() {
                    "true" => true,
                    "false" => false,
                    _ => return Err(format!("scrobble must be true or false, got {value:?}")),
                };
            }
            other => {
                return Err(format!(
                    "navidrome.toml line {}: unknown key {other:?} (known: server, username, \
                     password, token, source, poll_secs, random_size, scrobble)",
                    line_no + 1
                ));
            }
        }
    }
    while server.ends_with('/') {
        server.pop();
    }
    if server.is_empty() {
        return Err("server must not be empty".into());
    }
    let Some(username) = username.filter(|u| !u.is_empty()) else {
        return Err("navidrome.toml is missing username".into());
    };
    let password = password.filter(|p| !p.is_empty());
    let token = token.filter(|t| !t.is_empty());
    if password.is_none() && token.is_none() {
        return Err("navidrome.toml needs either password or token".into());
    }
    Ok(Config {
        server,
        username,
        password,
        token,
        source,
        poll_secs,
        random_size,
        scrobble,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_id: Option<String>,
    pub cover_art: Option<String>,
    pub duration: Option<u32>,
    pub suffix: String,
}

impl Track {
    pub fn display_title(&self) -> String {
        if self.title.is_empty() {
            self.id.clone()
        } else if self.artist.is_empty() {
            self.title.clone()
        } else {
            format!("{} – {}", self.artist, self.title)
        }
    }
}

/// Salted MD5 (`s` + `p`) is the standard Subsonic form, but some servers
/// (including the 0.65.0 instance this was built against) reject it while
/// accepting a plain `p`. The mod negotiates once at startup.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AuthMode {
    Salted,
    Plain,
}

pub struct Client {
    config: Config,
    salts: AtomicU64,
    auth_mode: AuthMode,
}

impl Clone for Client {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            salts: AtomicU64::new(0),
            auth_mode: self.auth_mode,
        }
    }
}

impl Client {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            salts: AtomicU64::new(1),
            auth_mode: AuthMode::Salted,
        }
    }

    /// Same config, but send the password as a plain `p` with no salt.
    pub fn with_plain_auth(mut self) -> Self {
        self.auth_mode = AuthMode::Plain;
        self
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    fn salt(&self) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let counter = self.salts.fetch_add(1, Ordering::Relaxed);
        format!("{:016x}", now ^ counter.wrapping_mul(0x9e37_79b9_7f4a_7c15))
    }

    fn auth_params(&self) -> Vec<(String, String)> {
        let mut params = vec![
            ("u".into(), self.config.username.clone()),
            ("v".into(), API_VERSION.into()),
            ("c".into(), CLIENT.into()),
            ("f".into(), "xml".into()),
        ];
        if let Some(token) = &self.config.token {
            params.push(("s".into(), self.salt()));
            params.push(("t".into(), token.clone()));
        } else if let Some(password) = &self.config.password {
            match self.auth_mode {
                AuthMode::Salted => {
                    let salt = self.salt();
                    params.push(("s".into(), salt.clone()));
                    params.push((
                        "p".into(),
                        crate::md5::hex_digest(&format!("{password}{salt}")),
                    ));
                }
                AuthMode::Plain => params.push(("p".into(), password.clone())),
            }
        }
        params
    }

    fn url(&self, endpoint: &str, extra: &[(String, String)]) -> String {
        let mut params = self.auth_params();
        params.extend(extra.iter().cloned());
        format!(
            "{}/rest/{endpoint}?{}",
            self.config.server,
            http::query(&params)
        )
    }

    fn get_xml(&self, endpoint: &str, extra: &[(String, String)]) -> Result<String, String> {
        let response = http::get(&self.url(endpoint, extra), REQUEST_TIMEOUT)?;
        if response.status != 200 {
            return Err(format!(
                "{endpoint}: HTTP {} from {}",
                response.status, self.config.server
            ));
        }
        let text = String::from_utf8_lossy(&response.body).into_owned();
        if let Some(attrs) = element_attrs(&text, "subsonic-response")
            && get_attr(&attrs, "status").is_some_and(|s| s == "failed")
        {
            let error = element_attrs(&text, "error").unwrap_or_default();
            return Err(format!(
                "{endpoint}: server error {}: {}",
                get_attr(&error, "code").unwrap_or("?"),
                get_attr(&error, "message").unwrap_or("unknown")
            ));
        }
        Ok(text)
    }

    pub fn ping(&self) -> Result<String, String> {
        let text = self.get_xml("ping.view", &[])?;
        Ok(element_attrs(&text, "subsonic-response")
            .and_then(|attrs| get_attr(&attrs, "serverVersion").map(str::to_owned))
            .unwrap_or_else(|| "unknown".into()))
    }

    pub fn fetch_source(&self) -> Result<Vec<Track>, String> {
        match &self.config.source {
            Source::Playlist(id) => self.get_playlist(id),
            Source::PlaylistName(name) => {
                let playlists = self.get_playlists()?;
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
                self.get_playlist(&found.0)
            }
            Source::Starred => {
                let text = self.get_xml("getStarred.view", &[])?;
                Ok(parse_tracks(&text))
            }
            Source::Random => {
                let text = self.get_xml(
                    "getRandomSongs.view",
                    &[("size".into(), self.config.random_size.to_string())],
                )?;
                Ok(parse_tracks(&text))
            }
            Source::Genre(name) => {
                let text = self.get_xml(
                    "getSongsByGenre.view",
                    &[
                        ("genre".into(), name.clone()),
                        ("size".into(), self.config.random_size.to_string()),
                    ],
                )?;
                Ok(parse_tracks(&text))
            }
            Source::All => self.fetch_all(),
        }
    }

    fn get_playlists(&self) -> Result<Vec<(String, String)>, String> {
        let text = self.get_xml("getPlaylists.view", &[])?;
        Ok(parse_playlists(&text))
    }

    fn get_playlist(&self, id: &str) -> Result<Vec<Track>, String> {
        let text = self.get_xml("getPlaylist.view", &[("id".into(), id.into())])?;
        // An empty playlist is a valid state (the player announces it), not an error.
        Ok(parse_tracks(&text))
    }

    fn fetch_all(&self) -> Result<Vec<Track>, String> {
        const PAGE: usize = 100;
        const MAX_ALBUMS: usize = 200;
        let mut tracks = Vec::new();
        let mut offset = 0usize;
        loop {
            let text = self.get_xml(
                "getAlbumList2.view",
                &[
                    ("type".into(), "alphabeticalByName".into()),
                    ("size".into(), PAGE.to_string()),
                    ("offset".into(), offset.to_string()),
                ],
            )?;
            let albums = parse_album_ids(&text);
            if albums.is_empty() {
                break;
            }
            for album_id in &albums {
                let text = self.get_xml("getAlbum.view", &[("id".into(), album_id.clone())])?;
                tracks.extend(parse_tracks(&text));
            }
            offset += albums.len();
            if albums.len() < PAGE || offset >= MAX_ALBUMS {
                break;
            }
        }
        if tracks.is_empty() {
            return Err("Library returned no playable tracks".into());
        }
        Ok(tracks)
    }

    /// Download (or reuse the cache for) a track's original-format audio.
    pub fn download_track(&self, track: &Track, cache_dir: &Path) -> Result<PathBuf, String> {
        std::fs::create_dir_all(cache_dir)
            .map_err(|e| format!("Cannot create cache {}: {e}", cache_dir.display()))?;
        let key: String = track
            .id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let suffix = if track.suffix.is_empty() {
            "bin".to_owned()
        } else {
            track.suffix.to_ascii_lowercase()
        };
        let target = cache_dir.join(format!("{key}.{suffix}"));
        if let Ok(meta) = std::fs::metadata(&target)
            && meta.len() > 0
        {
            return Ok(target);
        }
        let response = http::get(
            &self.url("stream.view", &[("id".into(), track.id.clone())]),
            REQUEST_TIMEOUT,
        )?;
        if response.status != 200 {
            return Err(format!(
                "stream.view for track {}: HTTP {}",
                track.id, response.status
            ));
        }
        if response.body.is_empty() {
            return Err(format!(
                "stream.view for track {} returned no audio",
                track.id
            ));
        }
        let staged = target.with_extension(format!("{suffix}.part"));
        std::fs::write(&staged, &response.body)
            .map_err(|e| format!("Cannot write cache file {}: {e}", staged.display()))?;
        std::fs::rename(&staged, &target)
            .map_err(|e| format!("Cannot publish cache file {}: {e}", target.display()))?;
        Ok(target)
    }

    pub fn cover_art(&self, id: &str) -> Result<Vec<u8>, String> {
        let response = http::get(
            &self.url(
                "getCoverArt.view",
                &[("id".into(), id.into()), ("size".into(), "256".into())],
            ),
            REQUEST_TIMEOUT,
        )?;
        if response.status != 200 {
            return Err(format!("getCoverArt for {id}: HTTP {}", response.status));
        }
        if response.body.is_empty() {
            return Err(format!("getCoverArt for {id} returned no image"));
        }
        Ok(response.body)
    }

    pub fn now_playing(&self, track: &Track) -> Result<(), String> {
        let now = epoch_seconds();
        let _ = self.get_xml(
            "nowPlaying.view",
            &[
                ("id".into(), track.id.clone()),
                ("time".into(), now.to_string()),
            ],
        )?;
        Ok(())
    }

    pub fn scrobble(&self, track: &Track, started_epoch: u64) -> Result<(), String> {
        let _ = self.get_xml(
            "scrobble.view",
            &[
                ("id".into(), track.id.clone()),
                ("time".into(), started_epoch.to_string()),
                ("submission".into(), "true".into()),
            ],
        )?;
        Ok(())
    }
}

pub fn epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// --- Minimal XML attribute scanning (Subsonic entries are attributes) ---

fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let Some(semi) = rest[pos..].find(';') else {
            out.push_str(&rest[pos..]);
            return out;
        };
        let entity = &rest[pos + 1..pos + semi];
        let decoded = match entity {
            "amp" => Some("&".to_owned()),
            "lt" => Some("<".to_owned()),
            "gt" => Some(">".to_owned()),
            "quot" => Some("\"".to_owned()),
            "apos" => Some("'".to_owned()),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string())
            }
            _ if entity.starts_with('#') => entity[1..]
                .parse::<u32>()
                .ok()
                .and_then(char::from_u32)
                .map(|c| c.to_string()),
            _ => None,
        };
        match decoded {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[pos..=pos + semi]),
        }
        rest = &rest[pos + semi + 1..];
    }
    out.push_str(rest);
    out
}

/// Parse `name="value"` pairs from a `<tag ...>` opening tag slice.
fn parse_attrs(tag: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    // Skip the tag itself ("<child" / "<entry"), then scan name="value" pairs.
    let mut rest = match tag.find(|c: char| c.is_whitespace()) {
        Some(i) => &tag[i + 1..],
        None => return attrs,
    };
    while let Some(eq) = rest.find('=') {
        let name = rest[..eq].trim().to_owned();
        let after = &rest[eq + 1..];
        let Some(quote) = after.chars().next() else {
            break;
        };
        if quote != '"' && quote != '\'' {
            break;
        }
        let Some(end) = after[1..].find(quote) else {
            break;
        };
        if !name.is_empty() {
            attrs.push((name, unescape(&after[1..1 + end])));
        }
        rest = &after[1 + end + 1..];
    }
    attrs
}

fn find_elements<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let mut found = Vec::new();
    let mut search_from = 0;
    let needle = format!("<{tag}");
    while let Some(pos) = xml[search_from..].find(&needle) {
        let start = search_from + pos;
        let after_name = start + needle.len();
        // Only match the tag itself, not e.g. <childfoo>.
        if xml[after_name..].starts_with(|c: char| c.is_alphanumeric() || c == '_' || c == '-') {
            search_from = after_name;
            continue;
        }
        let Some(end) = xml[after_name..].find('>') else {
            break;
        };
        found.push(&xml[start..after_name + end]);
        search_from = after_name + end + 1;
    }
    found
}

fn element_attrs(xml: &str, tag: &str) -> Option<Vec<(String, String)>> {
    find_elements(xml, tag).into_iter().next().map(parse_attrs)
}

fn get_attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn track_from_attrs(attrs: &[(String, String)]) -> Option<Track> {
    if get_attr(attrs, "isDir").is_some_and(|v| v == "true") {
        return None;
    }
    let id = get_attr(attrs, "id")?.to_owned();
    Some(Track {
        title: get_attr(attrs, "title").unwrap_or_default().to_owned(),
        artist: get_attr(attrs, "artist").unwrap_or_default().to_owned(),
        album: get_attr(attrs, "album").unwrap_or_default().to_owned(),
        album_id: get_attr(attrs, "albumId").map(str::to_owned),
        cover_art: get_attr(attrs, "coverArt").map(str::to_owned),
        duration: get_attr(attrs, "duration").and_then(|v| v.parse().ok()),
        suffix: get_attr(attrs, "suffix").unwrap_or_default().to_owned(),
        id,
    })
}

/// Tracks arrive as `<child ...>` (starred / random / album / genre) and as
/// `<entry ...>` (playlists). Both carry the same attributes.
pub fn parse_tracks(xml: &str) -> Vec<Track> {
    let mut tracks = Vec::new();
    for tag in ["child", "entry"] {
        for element in find_elements(xml, tag) {
            if let Some(track) = track_from_attrs(&parse_attrs(element)) {
                tracks.push(track);
            }
        }
    }
    tracks
}

pub fn parse_playlists(xml: &str) -> Vec<(String, String)> {
    find_elements(xml, "playlist")
        .iter()
        .filter_map(|element| {
            let attrs = parse_attrs(element);
            Some((
                get_attr(&attrs, "id")?.to_owned(),
                get_attr(&attrs, "name").unwrap_or_default().to_owned(),
            ))
        })
        .collect()
}

fn parse_album_ids(xml: &str) -> Vec<String> {
    find_elements(xml, "album")
        .iter()
        .filter_map(|element| get_attr(&parse_attrs(element), "id").map(str::to_owned))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAYLIST_XML: &str = r#"<subsonic-response xmlns="http://subsonic.org/restapi" status="ok" version="1.16.1">
  <playlist id="12" name="Road Trip" songCount="2">
    <entry id="101" parent="12" title="L&#39;ete &amp; Liege" album="Songs" artist="Demo Artist" track="1" year="2026" coverArt="ab_101" isDir="false" duration="125" suffix="flac"/>
    <entry id="102" parent="12" title="Second" album="Songs" artist="Demo Artist" coverArt="ab_102" isDir="false" duration="90" suffix="mp3"/>
  </playlist>
</subsonic-response>"#;

    #[test]
    fn parses_playlist_entries_with_entities() {
        let tracks = parse_tracks(PLAYLIST_XML);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].id, "101");
        assert_eq!(tracks[0].title, "L'ete & Liege");
        assert_eq!(tracks[0].duration, Some(125));
        assert_eq!(tracks[0].cover_art.as_deref(), Some("ab_101"));
        assert_eq!(tracks[0].display_title(), "Demo Artist – L'ete & Liege");
    }

    #[test]
    fn parses_child_elements_and_skips_directories() {
        let xml = r#"<subsonic-response status="ok"><starred><child id="9" title="Song" isDir="false" duration="60" suffix="wav"/><child id="10" title="Album" isDir="true"/></starred></subsonic-response>"#;
        let tracks = parse_tracks(xml);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, "9");
    }

    #[test]
    fn parses_playlist_list_and_error_response() {
        let xml = r#"<subsonic-response status="ok"><playlists><playlist id="12" name="Road Trip"/><playlist id="7" name="Chill"/></playlists></subsonic-response>"#;
        assert_eq!(
            parse_playlists(xml),
            vec![
                ("12".to_owned(), "Road Trip".to_owned()),
                ("7".to_owned(), "Chill".to_owned()),
            ]
        );
        let attrs = element_attrs(
            r#"<subsonic-response status="failed"><error code="50" message="Wrong username or password"/></subsonic-response>"#,
            "subsonic-response",
        )
        .unwrap();
        assert_eq!(get_attr(&attrs, "status"), Some("failed"));
    }

    #[test]
    fn config_defaults_and_source_parsing() {
        let config = parse_config("username = \"demo\"\npassword = \"secret\"\n").unwrap();
        assert_eq!(config.server, "http://192.168.1.10:4533");
        assert_eq!(config.source, Source::Starred);
        assert_eq!(config.poll_secs, 60);
        assert!(config.scrobble);
        assert_eq!(
            Source::parse("playlist:42").unwrap(),
            Source::Playlist("42".into())
        );
        assert_eq!(
            Source::parse("playlist-name:Road Trip").unwrap(),
            Source::PlaylistName("Road Trip".into())
        );
        assert_eq!(
            Source::parse("genre:Rock").unwrap(),
            Source::Genre("Rock".into())
        );
        assert!(Source::parse("playlist:").is_err());
        assert!(Source::parse("bogus").is_err());
    }

    #[test]
    fn config_strips_inline_comments_but_not_quoted_hashes() {
        let config = parse_config(
            "username = \"kri#cky\" # the user\npassword = \"secret\" # pw\npoll_secs = 30 # seconds\nrandom_size = 10\nscrobble = false # off\n",
        )
        .unwrap();
        assert_eq!(config.username, "kri#cky");
        assert_eq!(config.poll_secs, 30);
        assert_eq!(config.random_size, 10);
        assert!(!config.scrobble);
    }

    #[test]
    fn config_rejects_unknown_keys_and_missing_auth() {
        assert!(
            parse_config("user = \"x\"\n")
                .unwrap_err()
                .contains("unknown key")
        );
        assert!(
            parse_config("username = \"x\"\n")
                .unwrap_err()
                .contains("password or token")
        );
        let token_only = parse_config("username = \"x\"\ntoken = \"abc\"\n").unwrap();
        assert_eq!(token_only.token.as_deref(), Some("abc"));
    }

    #[test]
    fn auth_params_use_salted_token_or_plain_password() {
        let config = parse_config("username = \"demo\"\npassword = \"secret\"\n").unwrap();
        let salted = Client::new(config.clone()).auth_params();
        assert!(salted.iter().any(|(k, _)| k == "s"));
        let p = salted.iter().find(|(k, _)| k == "p").unwrap().1.clone();
        assert_eq!(p.len(), 32);
        assert!(!salted.iter().any(|(_, v)| v == "secret"));
        let plain = Client::new(config).with_plain_auth().auth_params();
        assert!(!plain.iter().any(|(k, _)| k == "s"));
        assert_eq!(
            plain
                .iter()
                .find(|(k, _)| k == "p")
                .map(|(_, v)| v.as_str()),
            Some("secret")
        );
    }

    #[test]
    fn unescape_handles_numeric_entities() {
        assert_eq!(unescape("&#x41;&#66;&lt;"), "AB<");
        assert_eq!(unescape("&unknown;"), "&unknown;");
    }
}
