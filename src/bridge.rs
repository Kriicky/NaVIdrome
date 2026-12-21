//! Talks to Navidrome through the `navidrome-bridge` helper program when
//! PengVIn's programs API is available, and directly over HTTP otherwise
//! (e.g. the mock host in the smoke test, which has no network isolation).
//!
//! The helper runs on the host, before the title cuts its network to
//! loopback-only, so it is the only route to Tailscale from inside the game.
//! All workers share one `Arc<Mutex<Bridge>>`: requests are serialized,
//! which is fine for a 60s poll, sequential downloads and cover fetches.

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::io::FromRawFd;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use pengvin_mod::{Host, LogLevel};

use crate::backend::{BackendClient, Server};
use crate::bridge_protocol::read_response;
use crate::navidrome::{self, Config, Source, Track};

enum Inner {
    Helper {
        request: File,
        response: BufReader<File>,
    },
    Direct(Server),
}

pub struct Bridge {
    inner: Inner,
    scrobble: bool,
}

impl Bridge {
    /// Start the helper program with `network = true`, or fall back to
    /// direct HTTP (with a warning) when the programs API cannot start it.
    pub fn start(host: Host, config: Config, helper: &Path, config_path: &Path) -> Self {
        let scrobble = config.scrobble;
        let started = Self::start_helper(host, helper, config_path);
        match started {
            Ok(mut bridge) => {
                bridge.scrobble = scrobble;
                bridge
            }
            Err(error) => {
                host.log(
                    LogLevel::Warn,
                    &format!(
                        "navidrome-bridge helper unavailable ({error}); \
                         falling back to direct HTTP"
                    ),
                );
                Self {
                    inner: Inner::Direct(Server::new(config)),
                    scrobble,
                }
            }
        }
    }

    fn start_helper(host: Host, helper: &Path, config_path: &Path) -> Result<Self, String> {
        // A request pipe: the write end is lent to the helper as its stdin,
        // the read end stays here as the mod's request handle.
        let mut fds = [0; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(format!("pipe2 failed: {}", std::io::Error::last_os_error()));
        }
        let (read_fd, write_fd) =
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let input = unsafe { BorrowedFd::borrow_raw(read_fd.as_raw_fd()) };
        let started = host.programs().start(
            &[
                helper.to_str().ok_or("Helper path is not valid UTF-8")?,
                config_path
                    .to_str()
                    .ok_or("Config path is not valid UTF-8")?,
            ],
            Some(input),
            0,
            true,
        );
        // The helper keeps its own copy of the read end as stdin; ours is
        // no longer needed once started.
        drop(read_fd);
        match started {
            Ok(started) => {
                // Forward the helper's status lines into the mod log.
                let log_host = host;
                std::thread::Builder::new()
                    .name("navidrome-bridge-log".into())
                    .spawn(move || {
                        for line in BufReader::new(started.errors).lines().map_while(Result::ok) {
                            log_host.log(LogLevel::Info, &format!("bridge: {line}"));
                        }
                    })
                    .ok();
                Ok(Self {
                    // The mod keeps the write end of the request pipe; the
                    // helper reads requests from its stdin (the read end).
                    inner: Inner::Helper {
                        request: File::from(write_fd),
                        response: BufReader::new(started.output),
                    },
                    scrobble: false,
                })
            }
            Err(error) => {
                drop(write_fd);
                Err(format!("programs.start failed: {error}"))
            }
        }
    }

    fn request(&mut self, line: &str) -> Result<Vec<u8>, String> {
        match &mut self.inner {
            Inner::Helper { request, response } => {
                request
                    .write_all(line.as_bytes())
                    .and_then(|()| request.write_all(b"\n"))
                    .and_then(|()| request.flush())
                    .map_err(|e| format!("Writing bridge request: {e}"))?;
                read_response(response)
            }
            Inner::Direct(client) => match line.split_whitespace().next() {
                Some("PING") => Ok(client.ping()?.into_bytes()),
                Some("SOURCE") => {
                    // Rest of the line, so names with spaces survive.
                    let spec = line.split_once(' ').map_or("", |(_, rest)| rest.trim());
                    let source = Source::parse(spec)?;
                    Ok(client.source_xml_for(&source)?.into_bytes())
                }
                Some("PLAYLISTS") => {
                    let text = client.playlists_xml()?;
                    Ok(text.into_bytes())
                }
                Some("TRACK") => {
                    let id = line.split_whitespace().nth(1).unwrap_or_default();
                    client.fetch_track_bytes(id)
                }
                Some("COVER") => {
                    let id = line.split_whitespace().nth(1).unwrap_or_default();
                    client.cover_art(id)
                }
                Some("NOWPLAYING") => {
                    let mut parts = line.split_whitespace();
                    let _ = parts.next();
                    let id = parts.next().unwrap_or_default();
                    let epoch: u64 = parts.next().unwrap_or("0").parse().unwrap_or(0);
                    client.now_playing_id(id, epoch)?;
                    Ok(Vec::new())
                }
                Some("SCROBBLE") => {
                    let mut parts = line.split_whitespace();
                    let _ = parts.next();
                    let id = parts.next().unwrap_or_default();
                    let epoch: u64 = parts.next().unwrap_or("0").parse().unwrap_or(0);
                    client.scrobble_id(id, epoch)?;
                    Ok(Vec::new())
                }
                _ => Err(format!("Unknown bridge request: {line}")),
            },
        }
    }

    pub fn ping(&mut self) -> Result<String, String> {
        Ok(String::from_utf8_lossy(&self.request("PING")?).into_owned())
    }

    pub fn fetch_source(&mut self, source: &Source) -> Result<Vec<Track>, String> {
        let xml = String::from_utf8_lossy(&self.request(&format!("SOURCE {}", source.to_spec()))?)
            .into_owned();
        // An empty playlist is valid; an empty "all" library is not.
        Ok(navidrome::parse_tracks(&xml))
    }

    pub fn playlists(&mut self) -> Result<Vec<(String, String)>, String> {
        let xml = String::from_utf8_lossy(&self.request("PLAYLISTS")?).into_owned();
        Ok(navidrome::parse_playlists(&xml))
    }

    pub fn track_bytes(&mut self, id: &str) -> Result<Vec<u8>, String> {
        self.request(&format!("TRACK {id}"))
    }

    pub fn cover_bytes(&mut self, id: &str) -> Result<Vec<u8>, String> {
        self.request(&format!("COVER {id}"))
    }

    pub fn now_playing(&mut self, track: &Track) {
        if !self.scrobble {
            return;
        }
        let _ = self.request(&format!(
            "NOWPLAYING {} {}",
            track.id,
            navidrome::epoch_seconds()
        ));
    }

    pub fn scrobble(&mut self, track_id: &str, started_epoch: u64) {
        if !self.scrobble {
            return;
        }
        let _ = self.request(&format!("SCROBBLE {track_id} {started_epoch}"));
    }
}

/// Download (or reuse the cache for) a track's original-format audio.
pub fn ensure_cached(
    bridge: &mut Bridge,
    track: &Track,
    cache_dir: &Path,
) -> Result<PathBuf, String> {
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
    let bytes = bridge.track_bytes(&track.id)?;
    if bytes.is_empty() {
        return Err(format!(
            "stream.view for track {} returned no audio",
            track.id
        ));
    }
    let staged = target.with_extension(format!("{suffix}.part"));
    std::fs::write(&staged, &bytes)
        .map_err(|e| format!("Cannot write cache file {}: {e}", staged.display()))?;
    std::fs::rename(&staged, &target)
        .map_err(|e| format!("Cannot publish cache file {}: {e}", target.display()))?;
    Ok(target)
}

pub type Shared = std::sync::Arc<Mutex<Bridge>>;

impl Bridge {
    pub fn shared(self) -> Shared {
        std::sync::Arc::new(Mutex::new(self))
    }
}
