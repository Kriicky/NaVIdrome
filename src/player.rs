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

use crate::bridge::{self, Shared};
use crate::decode::Song;
use crate::mix::RATE;
use crate::navidrome::{self, Track};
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
        /// The game's own radio volume (radio slider × master), 0..1.
        radio_volume: f32,
        dynamic: bool,
        notifications: bool,
        continuous: bool,
        spatial: bool,
        normalize: bool,
        /// `(listener position, source position, listener yaw)` when spatial
        /// audio is enabled; `None` otherwise.
        source: Option<([f32; 3], [f32; 3], f32)>,
    },
    Next,
    Previous,
    Stop,
}

// A decoder and its stream have the same lifetime. Dropping this pair also
// clears the progress bar on skips, errors and shutdown.
/// Spatial chunks are submitted in half-second blocks; the mixer starts a
/// voice as soon as it is handed one, so chunks are gated on the previous
/// voice finishing instead of being scheduled ahead.
const SPATIAL_CHUNK: usize = RATE as usize / 2;

struct Playback {
    host: Host,
    /// `None` in spatial mode, where `voices` carries the output instead.
    handle: Option<u32>,
    spatial: bool,
    voices: Vec<u32>,
    pending: Vec<f32>,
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
        if let Some(handle) = self.handle {
            audio.stream_flush(handle);
            audio.stream_close(handle);
        }
        for voice in self.voices.drain(..) {
            audio.spatial_stop_voice(voice);
        }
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

        let Some(handle) = self.handle else {
            return Err("stream playback without a handle".into());
        };
        let audio = self.host.audio();
        if self.song.speed() != speed {
            let queued = audio.stream_queued(handle);
            audio.stream_flush(handle);
            self.song.change_speed(speed, queued);
        }
        for i in 0..MAX_WRITES {
            let queued = audio.stream_queued(handle);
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
            let written = audio.stream_write(handle, self.song.samples());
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

    fn idle(&self) -> bool {
        self.voices
            .iter()
            .all(|&voice| !self.host.audio().spatial_is_playing(voice))
    }

    fn submit_spatial(&mut self, source: [f32; 3], gain: f32) -> Result<(), String> {
        let voice = self.host.audio().spatial_play_at(
            &self.pending,
            RATE,
            2,
            source[0],
            source[1],
            source[2],
            // Match the world-speaker fade range so cars and stereos
            // disappear at the same distance.
            2.0,
            40.0,
            gain,
        );
        match voice {
            Some(voice) => {
                self.voices = vec![voice];
                self.pending.clear();
                Ok(())
            }
            None => Err("spatial mixer rejected the chunk".into()),
        }
    }

    /// Spatial counterpart of [`Self::pump`]: decode into a half-second
    /// buffer, then hand it to the mixer once the previous voice has
    /// finished. Returns true only when the decoder and every voice drained.
    fn pump_spatial(
        &mut self,
        speed: f64,
        source: Option<[f32; 3]>,
        gain: f32,
    ) -> Result<bool, String> {
        if self.song.speed() != speed {
            for voice in self.voices.drain(..) {
                self.host.audio().spatial_stop_voice(voice);
            }
            // Keep decoded-but-unsubmitted frames: the cursor already passed
            // them, so dropping them would skip audio.
            self.song.change_speed(speed, 0);
        }
        let mut progress = self.song.progress(0);
        if progress.duration.is_none() {
            progress.duration = self.duration;
        }
        wheel::set_progress(Some((progress, Arc::clone(&self.title))));
        let mut ended = false;
        while self.pending.len() / 2 < SPATIAL_CHUNK {
            if !decode(|| self.song.refill())? {
                ended = true;
                break;
            }
            let samples = self.song.samples();
            if samples.is_empty() {
                break;
            }
            self.pending.extend_from_slice(samples);
            self.song.advance(samples.len());
        }
        if !self.pending.is_empty()
            && (self.pending.len() / 2 >= SPATIAL_CHUNK || ended)
            && self.idle()
            && let Some(source) = source
        {
            self.submit_spatial(source, gain)?;
        }
        Ok(ended && self.pending.is_empty() && self.idle())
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
    bridge: Shared,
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
    continuous: bool,
    spatial: bool,
    normalize: bool,
    dynamic: bool,
    source: Option<([f32; 3], [f32; 3], f32)>,
    retry: Option<Instant>,
    last_level_log: Option<Instant>,
    /// Whether any Tick has arrived yet. The pump loop runs before the
    /// first script tick, so without this the first track would lock
    /// into flat stereo before spatial/source state is known.
    first_tick_seen: bool,
    first_start_wait: Option<Instant>,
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
                radio_volume,
                dynamic,
                notifications,
                continuous,
                spatial,
                normalize,
                source,
            } => {
                self.first_tick_seen = true;
                self.speed = speed;
                self.continuous = continuous;
                self.spatial = spatial;
                self.normalize = normalize;
                self.dynamic = dynamic;
                self.source = source;
                self.tick(time, state, radio_volume, notifications);
            }
            Event::Next | Event::Previous if self.playing => {
                self.playlist.backwards = matches!(event, Event::Previous);
                self.maybe_scrobble();
                self.playback = None;
            }
            Event::Next | Event::Previous | Event::Stop => (),
        }
    }

    fn tick(&mut self, time: Instant, state: State, radio_volume: f32, notifications: bool) {
        self.notifications = notifications;
        // Walking past a speaker changes its gain almost every tick.
        let still_on_speaker = matches!(
            (self.previous, state),
            (Some(State::Speaker(_)), State::Speaker(_))
        );
        if self.previous != Some(state) && !still_on_speaker {
            self.host.log(
                LogLevel::Info,
                &format!("Radio state {state:?}, radio volume {radio_volume:.2}"),
            );
        }
        self.previous = Some(state);
        let selected = state.selected();
        self.last_selected = selected.then_some(time);
        let speed_gain = if self.speed == 1.0 { 1.0 } else { 0.15 };
        // Continuous playback advances silently while tuned away.
        let presence = if self.continuous && !selected {
            0.0
        } else {
            1.0
        };
        let duck = crate::loudness::duck_factor(self.dynamic);
        let gain = radio_volume.clamp(0.0, 1.0) * state.gain() * speed_gain * presence * duck;
        if let Some((listener, source_pos, yaw)) = self.source {
            let audio = self.host.audio();
            audio.spatial_set_listener(listener[0], listener[1], listener[2], yaw);
            // Keep the currently playing chunk attached to the car or
            // speaker instead of leaving it at the submission position.
            // Lowpass distant voices like air absorption: full bandwidth
            // at the 2 m reference, down to ~1.2 kHz at the 40 m cutoff.
            if let Some(track) = &self.playback {
                let dist = (source_pos[0] - listener[0]).hypot(source_pos[1] - listener[1])
                    .hypot(source_pos[2] - listener[2]);
                let cutoff = if dist <= 2.0 {
                    16_000.0
                } else if dist >= 40.0 {
                    1_200.0
                } else {
                    16_000.0 * (1_200.0f32 / 16_000.0).powf((dist - 2.0) / 38.0)
                };
                for &voice in &track.voices {
                    audio.spatial_move_voice(voice, source_pos[0], source_pos[1], source_pos[2]);
                    audio.spatial_set_filter(voice, cutoff);
                }
            }
        }
        if self.gain != gain
            && let Some(track) = &self.playback
        {
            let audio = self.host.audio();
            if let Some(handle) = track.handle {
                audio.stream_set_volume(handle, gain);
            }
            for &voice in &track.voices {
                audio.spatial_set_volume(voice, gain);
            }
        }
        self.gain = gain;
        // Throttled level diagnostics so a fading session can be traced:
        // the normalization target, the duck factor and the raw game-audio
        // level that drives it.
        let log_level = self
            .last_level_log
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(30));
        if log_level {
            self.last_level_log = Some(time);
            let (recent, duck) = crate::loudness::debug_state();
            self.host.log(
                LogLevel::Info,
                &format!(
                    "level: target {:.3} duck {:.2} recent {:.3} gain {:.2} radio {:.2}",
                    crate::loudness::reference_target(),
                    duck,
                    recent,
                    gain,
                    radio_volume.clamp(0.0, 1.0),
                ),
            );
        }
    }

    fn maybe_scrobble(&mut self) {
        let Some(track) = &self.playback else { return };
        if track.scrobbled || !track.scrobble_due() {
            return;
        }
        let (id, started) = (track.track_id.clone(), track.started_epoch);
        if let Ok(mut bridge) = self.bridge.lock() {
            bridge.scrobble(&id, started);
        }
        if let Some(track) = &mut self.playback {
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
        // Before the first tick, spatial/source state is still the
        // defaults; wait briefly for it instead of locking the first
        // track into flat stereo. Fall back after a second so a
        // missing source never blocks playback outright.
        if !self.first_tick_seen {
            let waiting = self
                .first_start_wait
                .get_or_insert_with(Instant::now)
                .elapsed()
                < Duration::from_secs(1);
            if waiting {
                return;
            }
            self.first_start_wait = None;
        }
        let Some(track) = self.playlist.advance() else {
            return;
        };
        // Resolve the owned result before borrowing `self` again for reject().
        let cached: Result<PathBuf, String> = self
            .bridge
            .lock()
            .map_err(|_| "bridge lock poisoned".to_owned())
            .and_then(|mut bridge| bridge::ensure_cached(&mut bridge, &track, &self.cache_dir));
        let path = match cached {
            Ok(path) => path,
            Err(error) => return self.reject(&error),
        };
        let song =
            match decode(|| Song::open(&path, self.normalize, crate::loudness::reference_target()))
            {
                Ok(song) => song,
                Err(error) => return self.reject(&error),
            };
        let spatial = self.spatial && self.source.is_some();
        if self.spatial && !spatial {
            self.host.log(
                LogLevel::Warn,
                "Spatial audio enabled but no source position available; \
                 starting flat stereo",
            );
        }
        let handle = if spatial {
            None
        } else {
            match self.host.audio().stream_open(RATE, 2, self.gain) {
                Some(handle) => Some(handle),
                None => {
                    self.host.log(
                        LogLevel::Warn,
                        "Cannot open PengVIn audio stream, retrying in 5s",
                    );
                    self.retry = Some(Instant::now() + Duration::from_secs(5));
                    return;
                }
            }
        };
        let title: Arc<str> = hud_title(&track.display_title()).into();
        let spec = song.spec;
        let normalize_gain = song.normalize_gain;
        let target = crate::loudness::reference_target();
        let normalize = self.normalize;
        let dynamic = self.dynamic;
        let started_epoch = navidrome::epoch_seconds();
        self.playback = Some(Playback {
            host: self.host,
            handle,
            spatial,
            voices: Vec::new(),
            pending: Vec::new(),
            song,
            title: Arc::clone(&title),
            first_write: true,
            track_id: track.id.clone(),
            duration: track.duration.map(f64::from),
            started_epoch,
            scrobbled: false,
        });
        self.retry = None;
        self.first_start_wait = None;
        self.host.log(
            LogLevel::Info,
            &format!(
                "{}, {} Hz / {} channel(s) to {RATE} Hz stereo, gain {:.2} ({})",
                if spatial {
                    "Spatial playback"
                } else {
                    "Stream opened"
                },
                spec.rate,
                spec.channels.count(),
                self.gain,
                path.display()
            ),
        );
        if normalize {
            self.host.log(
                LogLevel::Info,
                &format!(
                    "normalized to target {:.3} with gain {:.2} (normalize={}, dynamic={})",
                    target, normalize_gain, normalize, dynamic,
                ),
            );
        }
        if let Ok(mut bridge) = self.bridge.lock() {
            bridge.now_playing(&track);
        }
        // Keep searching backwards through bad files, then resume normal play.
        self.playlist.backwards = false;
        self.update_art();
        self.announce(&title);
    }

    fn sync_pause(&mut self) {
        // Some pause screens suspend ticks entirely. Continuous playback
        // keeps advancing (silently, via the gain) even when tuned away.
        let play = self.continuous
            || self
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
        if let Some(track) = &mut self.playback {
            let audio = self.host.audio();
            if let Some(handle) = track.handle {
                audio.stream_set_paused(handle, !play);
            }
            if track.spatial {
                // Stop the audible chunk but keep decoded-but-unsubmitted
                // frames: the cursor already passed them.
                for &voice in &track.voices {
                    audio.spatial_stop_voice(voice);
                }
                track.voices.clear();
            }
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
        let source = self.source.map(|(_, source, _)| source);
        let result = if track.spatial {
            track.pump_spatial(self.speed, source, self.gain)
        } else {
            track.pump(self.speed)
        };
        match result {
            Ok(true) => {
                // Natural completion always scrobbles when a duration is known;
                // a track with no duration is left unscrobbled.
                if !track.scrobbled && track.duration.is_some() {
                    let (id, started) = (track.track_id.clone(), track.started_epoch);
                    track.scrobbled = true;
                    if let Ok(mut bridge) = self.bridge.lock() {
                        bridge.scrobble(&id, started);
                    }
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
    bridge: Shared,
    cache_dir: PathBuf,
) {
    let mut player = Player {
        host,
        bridge,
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
        continuous: true,
        spatial: false,
        normalize: true,
        dynamic: true,
        source: None,
        retry: None,
        last_level_log: None,
        first_tick_seen: false,
        first_start_wait: None,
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
