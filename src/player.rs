//! The playback worker owns the playlist, decoder and PengVIn stream.
//! Tracks are downloaded from Navidrome into a local cache on first play,
//! so decoding, seeking and artwork behave exactly as with local files.
mod playlist;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use pengvin_mod::{Host, LogLevel};
use symphonia::core::errors::Error;

use crate::decode::Song;
use crate::mix::RATE;
use crate::navidrome::{self, Client, Track};
use crate::{receiver::State, station::wheel};
use playlist::Playlist;

pub const TICK_TIMEOUT: Duration = Duration::from_millis(350);

// PengVIn's HUD atlas substitutes '?' for missing glyphs. Fold common Latin
// accents once per track so the toast and the measured wheel text agree.
fn hud_title(text: &str) -> String {
    let mut title = String::with_capacity(text.len());
    for ch in text.chars() {
        let fallback = match ch {
            'À'..='Å' => 'A',
            'à'..='å' => 'a',
            'Ç' => 'C',
            'ç' => 'c',
            'È'..='Ë' => 'E',
            'è'..='ë' => 'e',
            'Ì'..='Ï' => 'I',
            'ì'..='ï' => 'i',
            'Ñ' => 'N',
            'ñ' => 'n',
            'Ò'..='Ö' | 'Ø' => 'O',
            'ò'..='ö' | 'ø' => 'o',
            'Ù'..='Ü' => 'U',
            'ù'..='ü' => 'u',
            'Ý' | 'Ÿ' => 'Y',
            'ý' | 'ÿ' => 'y',
            '‘' | '’' | 'ʼ' => '\'',
            // Some filesystems store accents separately from their base letter.
            '\u{0300}'..='\u{036f}' if title.ends_with(|c: char| c.is_ascii_alphabetic()) => {
                continue;
            }
            _ => ch,
        };
        title.push(fallback);
    }
    title
}

#[test]
fn hud_title_handles_precomposed_and_decomposed_accents() {
    assert_eq!(hud_title("L’été à Liège"), "L'ete a Liege");
    assert_eq!(hud_title("L'e\u{301}te\u{301} à Liège"), "L'ete a Liege");
    assert_eq!(hud_title("ÉÈ · Don't – 山"), "EE · Don't – 山");
}

pub enum Event {
    Library(Vec<Track>),
    Warning(String),
    Tick {
        time: Instant,
        state: State,
        speed: f64,
        volume: i64,
        notifications: bool,
    },
    Next,
    Previous,
    Stop,
}

// A decoder and its stream have the same lifetime. Dropping this pair also
// clears the progress bar on skips, errors and shutdown.
struct Playback {
    host: Host,
    handle: u32,
    song: Song,
    title: Arc<str>,
    first_write: bool,
    track_id: String,
    duration: Option<f64>,
    started_epoch: u64,
    scrobbled: bool,
}

impl Drop for Playback {
    fn drop(&mut self) {
        wheel::set_progress(None);
        let audio = self.host.audio();
        audio.stream_flush(self.handle);
        audio.stream_close(self.handle);
    }
}

// A malformed file can panic inside a codec. Discard its decoder on either error path.
fn decode<T>(operation: impl FnOnce() -> Result<T, Error>) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(operation))
        .map_err(|_| "decoder panic".to_owned())?
        .map_err(|e| e.to_string())
}

impl Playback {
    /// Returns true only after both the decoder and the host queue have drained.
    fn pump(&mut self, speed: f64) -> Result<bool, String> {
        const TARGET_FRAMES: usize = RATE as usize / 12;
        const MAX_WRITES: usize = 32;

        let audio = self.host.audio();
        if self.song.speed() != speed {
            let queued = audio.stream_queued(self.handle);
            audio.stream_flush(self.handle);
            self.song.change_speed(speed, queued);
        }
        for i in 0..MAX_WRITES {
            let queued = audio.stream_queued(self.handle);
            if i == 0 {
                let mut progress = self.song.progress(queued);
                if progress.duration.is_none() {
                    progress.duration = self.duration;
                }
                wheel::set_progress(Some((progress, Arc::clone(&self.title))));
            }
            if queued >= TARGET_FRAMES {
                break;
            }
            if !decode(|| self.song.refill())? {
                // Hold at the beginning until rewind is released.
                return Ok(speed > 0.0 && queued == 0);
            }
            // The queue counts frames, but writes accept individual interleaved samples.
            let written = audio.stream_write(self.handle, self.song.samples());
            if self.first_write {
                self.host.log(
                    LogLevel::Info,
                    &format!("First stream write accepted {written} samples"),
                );
                self.first_write = false;
            }
            if written == 0 {
                break;
            }
            self.song.advance(written);
        }
        Ok(false)
    }

    fn elapsed(&self) -> f64 {
        self.song.progress(0).elapsed
    }

    /// Subsonic scrobble threshold: half the track, or four minutes, whichever
    /// comes first. Unknown durations scrobble on natural completion only.
    fn scrobble_due(&self) -> bool {
        self.duration
            .is_some_and(|d| self.elapsed() >= (d / 2.0).min(240.0))
    }
}

struct Player {
    host: Host,
    client: Client,
    cache_dir: PathBuf,
    covers: Sender<Option<Track>>,
    playlist: Playlist,
    playback: Option<Playback>,
    preview: Option<(String, Option<String>)>,
    previous: Option<State>,
    last_selected: Option<Instant>,
    playing: bool,
    speed: f64,
    gain: f32,
    notifications: bool,
    retry: Option<Instant>,
}

impl Player {
    fn event(&mut self, event: Event) {
        match event {
            Event::Library(tracks) => {
                let count = tracks.len();
                if self.playlist.replace(tracks) {
                    self.maybe_scrobble();
                    self.playback = None;
                }
                self.update_art();
                self.host.log(
                    LogLevel::Info,
                    &format!("Navidrome queue contains {count} track(s)"),
                );
            }
            Event::Warning(msg) => self.host.log(LogLevel::Warn, &msg),
            Event::Tick {
                time,
                state,
                speed,
                volume,
                notifications,
            } => {
                self.speed = speed;
                self.tick(time, state, volume, notifications);
            }
            Event::Next | Event::Previous if self.playing => {
                self.playlist.backwards = matches!(event, Event::Previous);
                self.maybe_scrobble();
                self.playback = None;
            }
            Event::Next | Event::Previous | Event::Stop => (),
        }
    }

    fn tick(&mut self, time: Instant, state: State, volume: i64, notifications: bool) {
        self.notifications = notifications;
        // Walking past a speaker changes its gain almost every tick.
        let still_on_speaker = matches!(
            (self.previous, state),
            (Some(State::Speaker(_)), State::Speaker(_))
        );
        if self.previous != Some(state) && !still_on_speaker {
            self.host.log(
                LogLevel::Info,
                &format!("Radio state {state:?}, volume {volume}%"),
            );
        }
        self.previous = Some(state);
        self.last_selected = state.selected().then_some(time);
        let speed_gain = if self.speed == 1.0 { 1.0 } else { 0.15 };
        let gain = volume.clamp(0, 100) as f32 / 100.0 * state.gain() * speed_gain;
        if self.gain != gain
            && let Some(track) = &self.playback
        {
            self.host.audio().stream_set_volume(track.handle, gain);
        }
        self.gain = gain;
    }

    fn maybe_scrobble(&mut self) {
        if !self.client.config().scrobble {
            return;
        }
        let Some(track) = &self.playback else { return };
        if track.scrobbled || !track.scrobble_due() {
            return;
        }
        let (id, started) = (track.track_id.clone(), track.started_epoch);
        let Some(track) = &mut self.playback else {
            return;
        };
        if let Err(error) = self.client.scrobble(
            &Track {
                id: id.clone(),
                title: String::new(),
                artist: String::new(),
                album: String::new(),
                album_id: None,
                cover_art: None,
                duration: None,
                suffix: String::new(),
            },
            started,
        ) {
            self.host.log(
                LogLevel::Warn,
                &format!("Scrobble for {id} failed: {error}"),
            );
        } else {
            track.scrobbled = true;
            self.host.log(LogLevel::Info, &format!("Scrobbled {id}"));
        }
    }

    fn reject(&mut self, error: &str) {
        self.playback = None;
        let track = self.playlist.reject_current();
        self.host.log(
            LogLevel::Warn,
            &format!("Skipping {}: {error}", track.display_title()),
        );
        self.update_art();
    }

    fn update_art(&mut self) {
        let track = if self.playback.is_some() {
            self.playlist.current().cloned()
        } else {
            self.playlist.advance_peek()
        };
        let key = track.as_ref().map(|t| (t.id.clone(), t.cover_art.clone()));
        if key == self.preview {
            return;
        }
        self.preview = key;
        let _ = self.covers.send(track);
    }

    fn announce(&self, title: &str) {
        if self.notifications {
            self.host.toast(&format!("NaVIdrome · {title}"), 3000);
        }
    }

    fn start(&mut self) {
        if self.retry.is_some_and(|t| t > Instant::now()) {
            return;
        }
        let Some(track) = self.playlist.advance() else {
            return;
        };
        let path = match self.client.download_track(&track, &self.cache_dir) {
            Ok(path) => path,
            Err(error) => return self.reject(&format!("download failed: {error}")),
        };
        let song = match decode(|| Song::open(&path)) {
            Ok(song) => song,
            Err(error) => return self.reject(&error),
        };
        let Some(handle) = self.host.audio().stream_open(RATE, 2, self.gain) else {
            self.host.log(
                LogLevel::Warn,
                "Cannot open PengVIn audio stream, retrying in 5s",
            );
            self.retry = Some(Instant::now() + Duration::from_secs(5));
            return;
        };
        let title: Arc<str> = hud_title(&track.display_title()).into();
        let spec = song.spec;
        let started_epoch = navidrome::epoch_seconds();
        self.playback = Some(Playback {
            host: self.host,
            handle,
            song,
            title: Arc::clone(&title),
            first_write: true,
            track_id: track.id.clone(),
            duration: track.duration.map(f64::from),
            started_epoch,
            scrobbled: false,
        });
        self.retry = None;
        self.host.log(
            LogLevel::Info,
            &format!(
                "Stream opened, {} Hz / {} channel(s) to {RATE} Hz stereo, gain {:.2} ({})",
                spec.rate,
                spec.channels.count(),
                self.gain,
                path.display()
            ),
        );
        if self.client.config().scrobble
            && let Err(error) = self.client.now_playing(&track)
        {
            self.host
                .log(LogLevel::Warn, &format!("nowPlaying failed: {error}"));
        }
        // Keep searching backwards through bad files, then resume normal play.
        self.playlist.backwards = false;
        self.update_art();
        self.announce(&title);
    }

    fn sync_pause(&mut self) {
        // Some pause screens suspend ticks entirely.
        let play = self
            .last_selected
            .is_some_and(|t| t.elapsed() < TICK_TIMEOUT);
        if self.playing == play {
            return;
        }
        self.playing = play;
        self.host.log(
            LogLevel::Info,
            if play {
                "Playback requested"
            } else {
                "Playback paused"
            },
        );
        if let Some(track) = &self.playback {
            self.host.audio().stream_set_paused(track.handle, !play);
            if !play {
                wheel::set_progress(None);
            }
        }
        if play && self.playlist.is_empty() {
            self.announce("No tracks in source");
        }
    }

    fn pump(&mut self) {
        self.sync_pause();
        if !self.playing {
            return;
        }
        if self.playback.is_none() {
            self.start();
        }
        let Some(track) = &mut self.playback else {
            return;
        };
        match track.pump(self.speed) {
            Ok(true) => {
                // Natural completion always scrobbles when a duration is known;
                // a track with no duration is left unscrobbled.
                if self.client.config().scrobble && !track.scrobbled && track.duration.is_some() {
                    let (id, started) = (track.track_id.clone(), track.started_epoch);
                    track.scrobbled = true;
                    let _ = self.client.scrobble(
                        &Track {
                            id,
                            title: String::new(),
                            artist: String::new(),
                            album: String::new(),
                            album_id: None,
                            cover_art: None,
                            duration: None,
                            suffix: String::new(),
                        },
                        started,
                    );
                }
                self.playback = None;
            }
            Ok(false) => (),
            Err(error) => self.reject(&error),
        }
    }
}

pub fn run(
    host: Host,
    events: Receiver<Event>,
    covers: Sender<Option<Track>>,
    client: Client,
    cache_dir: PathBuf,
) {
    let mut player = Player {
        host,
        client,
        cache_dir,
        covers,
        playlist: Playlist::default(),
        playback: None,
        preview: None,
        previous: None,
        last_selected: None,
        playing: false,
        speed: 1.0,
        gain: 0.0,
        notifications: true,
        retry: None,
    };
    loop {
        let delay = if player.playing { 5 } else { 100 };
        match events.recv_timeout(Duration::from_millis(delay)) {
            Ok(Event::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(event) => player.event(event),
            Err(RecvTimeoutError::Timeout) => (),
        }
        player.pump();
    }
}
