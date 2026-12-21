//! Navidrome music for the PengVIn radio.
//!
//! The script tick checks the station and receiver, then sends playback events.
//! Separate workers poll the Subsonic API, play audio and fetch covers. Only
//! the overlay uploads artwork or draws the wheel.
mod artwork;
mod backend;
mod bridge;
mod bridge_protocol;
mod controls;
mod decode;
mod http;
mod jellyfin;
mod json;
mod library;
mod loudness;
mod md5;
mod mix;
mod navidrome;
mod player;
mod plex;
mod receiver;
mod station;

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};

use pengvin_mod::input::Pad;
use pengvin_mod::{Host, LogLevel, NativeMod, declare_mod};

use controls::{Controls, Settings};
use library::{Refresh, Selection};
use player::Event;
use receiver::Receiver;

struct Radio {
    host: Host,
    station: station::Station,
    receiver: Receiver,
    settings: OnceLock<Settings>,
    controls: Mutex<Controls>,
    events: mpsc::Sender<Event>,
    stop_scan: mpsc::Sender<()>,
    workers: Vec<JoinHandle<()>>,
    /// Playlists fetched at startup, for the Mod Menu source dropdown.
    playlists: Vec<(String, String)>,
    /// The `source` from navidrome.toml, used as the picker's default.
    toml_source: navidrome::Source,
    /// Mod Menu source selection; `None` means use navidrome.toml.
    selection: Selection,
    /// Set when the selection changes, to fetch the new source promptly.
    refresh: Refresh,
    /// APU PCM tap handle, for stock-station level learning and ducking.
    tap: Option<u64>,
}

impl Radio {
    // Record each worker immediately so Drop joins it even if a later spawn fails.
    fn spawn(&mut self, name: &str, run: impl FnOnce() + Send + 'static) -> Result<(), String> {
        let worker = thread::Builder::new()
            .name(name.into())
            .spawn(run)
            .map_err(|e| format!("Cannot start {name}: {e}"))?;
        self.workers.push(worker);
        Ok(())
    }
}

impl NativeMod for Radio {
    const HAS_GAMEPAD_LISTENER: bool = true;
    const HAS_OVERLAY: bool = true;

    fn init(host: Host) -> Result<Self, String> {
        if host.title_timestamp() != 1794606036 || host.title_image_size() != 0x0b06d000 {
            return Err("NaVIdrome requires title build 1.0.2.1".into());
        }
        let receiver = Receiver::resolve(host)?;
        let package = Path::new(host.mod_dir()).to_owned();
        let config_path = package.join("navidrome.toml");
        let text = std::fs::read_to_string(&config_path).map_err(|_| {
            format!(
                "Missing {} — copy navidrome.example.toml to navidrome.toml and fill in your \
                 Navidrome server, username and password",
                config_path.display()
            )
        })?;
        let config = navidrome::parse_config(&text)
            .map_err(|e| format!("{}: {e}", config_path.display()))?;
        // The helper program runs on the host (outside the title's
        // loopback-only network namespace) and negotiates salted/plain
        // auth itself. Fall back to direct HTTP if it cannot start.
        let mut bridge = bridge::Bridge::start(
            host,
            config.clone(),
            &package.join("navidrome-bridge"),
            &config_path,
        );
        match bridge.ping() {
            Ok(version) => host.log(
                LogLevel::Info,
                &format!(
                    "NaVIdrome {} connected to {} (server {version})",
                    env!("CARGO_PKG_VERSION"),
                    config.server
                ),
            ),
            Err(error) => host.log(
                LogLevel::Warn,
                &format!(
                    "NaVIdrome could not reach {} at startup ({error}); \
                     retrying in the background",
                    config.server
                ),
            ),
        }
        let playlists = match bridge.playlists() {
            Ok(playlists) => {
                host.log(
                    LogLevel::Info,
                    &format!(
                        "NaVIdrome found {} playlist(s) for the Mod Menu source picker",
                        playlists.len()
                    ),
                );
                playlists
            }
            Err(error) => {
                host.log(
                    LogLevel::Warn,
                    &format!("Could not list playlists for the source picker ({error})"),
                );
                Vec::new()
            }
        };
        let selection: Selection = Arc::new(Mutex::new(None));
        let refresh: Refresh = Arc::new(AtomicBool::new(false));
        let bridge = bridge.shared();
        let data_dir = host.data_dir();
        let cache_dir = if data_dir.is_empty() {
            package.join("cache")
        } else {
            Path::new(data_dir).join("navidrome-cache")
        };
        std::fs::create_dir_all(&cache_dir)
            .map_err(|e| format!("Cannot create cache {}: {e}", cache_dir.display()))?;
        host.log(
            LogLevel::Info,
            &format!(
                "NaVIdrome {} caching downloads in {}",
                env!("CARGO_PKG_VERSION"),
                cache_dir.display()
            ),
        );
        let (events, rx) = mpsc::channel();
        let (stop_scan, stop) = mpsc::channel();
        let tap = host.audio().register_apu_tap(loudness::tap, 0).or_else(|| {
            host.log(
                LogLevel::Warn,
                "APU PCM tap unavailable; normalization uses the fallback level",
            );
            None
        });
        let mut radio = Self {
            host,
            station: station::Station::new(host)?,
            receiver,
            settings: OnceLock::new(),
            controls: Mutex::default(),
            events,
            stop_scan,
            workers: vec![],
            playlists,
            toml_source: config.source.clone(),
            selection: selection.clone(),
            refresh: refresh.clone(),
            tap,
        };
        let tx = radio.events.clone();
        let (covers, requests) = mpsc::channel();

        let poll_bridge = bridge.clone();
        radio.spawn("navidrome-poll", move || {
            library::watch(config, selection, refresh, poll_bridge, tx, stop)
        })?;
        let player_bridge = bridge.clone();
        radio.spawn("navidrome", move || {
            player::run(host, rx, covers, player_bridge, cache_dir)
        })?;
        radio.spawn("navidrome-cover", move || {
            artwork::run(host, requests, bridge)
        })?;
        Ok(radio)
    }

    fn register(&self, host: Host) -> Result<(), String> {
        self.settings
            .set(Settings::register(
                host,
                self,
                &self.playlists,
                &self.toml_source,
            )?)
            .map_err(|_| "Already registered")?;
        self.station.stage()
    }

    fn on_gamepad(&self, slot: u32, connected: bool, pad: &mut Pad) -> u32 {
        let Ok(mut controls) = self.controls.lock() else {
            return 0;
        };
        if !connected {
            controls.sample(slot, &mut Pad::default());
            return 0;
        }
        let (consumed, event) = controls.sample(slot, pad);
        if let Some(event) = event {
            let _ = self.events.send(event);
        }
        consumed
    }

    fn overlay(&self, surface: &pengvin_mod::overlay::Overlay) {
        // The host draws notifications after overlays, even when gameplay ticks stop.
        if let Some(settings) = self.settings.get() {
            settings.notify_changes(self.host);
        }
        station::wheel::draw(surface);
    }

    fn tick(&self, _: u32, _: f64, ready: bool) {
        let Some(settings) = self.settings.get() else {
            return;
        };
        let config = self.host.config();
        let active = ready && self.station.active();
        let state = if !config.get_bool(settings.enabled) {
            receiver::State::Disabled
        } else if !active {
            receiver::State::WaitingForPlayer
        } else {
            self.receiver.sample()
        };
        station::wheel::report(self.host);
        station::wheel::set_open(active && state.can_show_wheel() && self.station.wheel_open());
        let time = std::time::Instant::now();
        let shortcuts = state.selected() && config.get_bool(settings.shortcuts);
        let speed = self
            .controls
            .lock()
            .map_or(1.0, |mut controls| controls.tick(shortcuts, time));
        let spatial = config.get_bool(settings.spatial);
        loudness::set_measuring(state.stock_station());
        let _ = self.events.send(Event::Tick {
            time,
            state,
            speed,
            radio_volume: self.receiver.radio_volume().unwrap_or(0.6),
            notifications: config.get_bool(settings.notifications),
            continuous: config.get_bool(settings.continuous),
            spatial,
            dynamic: config.get_bool(settings.dynamic_volume),
            normalize: config.get_bool(settings.normalize),
            // Only pay for the position queries when spatial audio runs.
            source: spatial.then(|| self.receiver.listener_source()).flatten(),
        });
    }
}

// The SDK drops the instance both on failed registration and during shutdown.
// Join before returning so no thread retains a stale Host.
impl Drop for Radio {
    fn drop(&mut self) {
        if let Some(tap) = self.tap.take() {
            let _ = self.host.audio().unregister_apu_tap(tap);
        }
        let _ = self.stop_scan.send(());
        let _ = self.events.send(Event::Stop);
        for worker in self.workers.drain(..) {
            if worker.join().is_err() {
                self.host.log(LogLevel::Error, "Radio worker failed");
            }
        }
    }
}

declare_mod!(Radio);
