//! Helper program run on the host (outside the title's loopback-only
//! network namespace) by the NaVIdrome mod via PengVIn's programs API.
//!
//! Usage: navidrome-bridge <path to navidrome.toml>
//!
//! Reads one request line per call from stdin and answers with a framed
//! response on stdout; status lines go to stderr. See bridge_protocol.rs.
#![allow(dead_code)]

#[path = "../backend.rs"]
mod backend;
#[path = "../bridge_protocol.rs"]
mod bridge_protocol;
#[path = "../http.rs"]
mod http;
#[path = "../jellyfin.rs"]
mod jellyfin;
#[path = "../json.rs"]
mod json;
#[path = "../md5.rs"]
mod md5;
#[path = "../navidrome.rs"]
mod navidrome;
#[path = "../plex.rs"]
mod plex;

use std::io::{BufRead, BufReader};

use backend::{BackendClient, Server};
use navidrome::{Backend, Config};

fn negotiate(config: Config) -> Server {
    // Jellyfin and Plex authenticate per-request, so a ping is enough to
    // confirm reachability; only Subsonic needs the salted/plain dance.
    if config.backend != Backend::Navidrome {
        let server = Server::new(config.clone());
        match server.ping() {
            Ok(version) => eprintln!(
                "navidrome-bridge: connected to {} ({} server {version})",
                config.server,
                config.backend.name()
            ),
            Err(error) => eprintln!(
                "navidrome-bridge: could not reach {} ({}: {error})",
                config.server,
                config.backend.name()
            ),
        }
        return server;
    }
    let client = navidrome::Client::new(config.clone());
    match client.ping() {
        Ok(version) => {
            eprintln!(
                "navidrome-bridge: connected to {} (server {version}, salted MD5 auth)",
                config.server
            );
            Server::Navidrome(client)
        }
        Err(salted_error) => {
            let plain = navidrome::Client::new(config.clone()).with_plain_auth();
            match plain.ping() {
                Ok(version) => {
                    eprintln!(
                        "navidrome-bridge: salted MD5 auth rejected ({salted_error}); \
                         using plain password auth"
                    );
                    eprintln!(
                        "navidrome-bridge: connected to {} (server {version}, plain auth)",
                        config.server
                    );
                    Server::Navidrome(plain)
                }
                Err(plain_error) => {
                    eprintln!(
                        "navidrome-bridge: could not reach {} (salted: {salted_error}; \
                         plain: {plain_error})",
                        config.server
                    );
                    // Keep trying on each request; the server may come back.
                    Server::Navidrome(client)
                }
            }
        }
    }
}

fn handle(client: &Server, request: &str) -> Result<Vec<u8>, String> {
    let mut parts = request.split_whitespace();
    match parts.next() {
        Some("PING") => Ok(client.ping()?.into_bytes()),
        Some("SOURCE") => {
            // The spec is the rest of the line: playlist names may contain
            // spaces, and `parts` would split them.
            let spec = request
                .split_once(' ')
                .map(|(_, rest)| rest.trim())
                .filter(|rest| !rest.is_empty())
                .ok_or("SOURCE needs a source spec")?;
            let source = navidrome::Source::parse(spec)?;
            Ok(client.source_xml_for(&source)?.into_bytes())
        }
        Some("PLAYLISTS") => {
            let text = client.playlists_xml()?;
            Ok(text.into_bytes())
        }
        Some("TRACK") => {
            let id = parts.next().ok_or("TRACK needs a track ID")?;
            client.fetch_track_bytes(id)
        }
        Some("COVER") => {
            let id = parts.next().ok_or("COVER needs a cover ID")?;
            client.cover_art(id)
        }
        Some("NOWPLAYING") => {
            let id = parts.next().ok_or("NOWPLAYING needs a track ID")?;
            let epoch: u64 = parts
                .next()
                .ok_or("NOWPLAYING needs an epoch")?
                .parse()
                .map_err(|_| "NOWPLAYING epoch must be a number".to_owned())?;
            client.now_playing_id(id, epoch)?;
            Ok(Vec::new())
        }
        Some("SCROBBLE") => {
            let id = parts.next().ok_or("SCROBBLE needs a track ID")?;
            let epoch: u64 = parts
                .next()
                .ok_or("SCROBBLE needs an epoch")?
                .parse()
                .map_err(|_| "SCROBBLE epoch must be a number".to_owned())?;
            client.scrobble_id(id, epoch)?;
            Ok(Vec::new())
        }
        _ => Err(format!("Unknown bridge request: {request}")),
    }
}

fn main() {
    let Some(config_path) = std::env::args().nth(1) else {
        eprintln!("usage: navidrome-bridge <navidrome.toml>");
        std::process::exit(2);
    };
    let text = match std::fs::read_to_string(&config_path) {
        Ok(text) => text,
        Err(e) => {
            eprintln!("navidrome-bridge: cannot read {config_path}: {e}");
            std::process::exit(2);
        }
    };
    let config = match navidrome::parse_config(&text) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("navidrome-bridge: {config_path}: {e}");
            std::process::exit(2);
        }
    };
    let client = negotiate(config);
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut writer = std::io::BufWriter::new(stdout.lock());
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break, // mod closed the request pipe
            Ok(_) => {
                let request = line.trim().to_owned();
                if request.is_empty() {
                    continue;
                }
                let (ok, body) = match handle(&client, &request) {
                    Ok(body) => (true, body),
                    Err(error) => (false, error.into_bytes()),
                };
                if bridge_protocol::write_response(&mut writer, ok, &body).is_err() {
                    break;
                }
            }
            Err(e) => {
                eprintln!("navidrome-bridge: reading requests: {e}");
                break;
            }
        }
    }
}
