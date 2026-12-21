//! PengVIn settings, track actions and ordered controller shortcuts.
use std::sync::Mutex;
use std::time::Instant;

use pengvin_mod::actions::{ActionId, KeyChord, PadChord};
use pengvin_mod::config::ConfigId;
use pengvin_mod::input::{MOD_CTRL, PAD_B, PAD_DPAD_LEFT, PAD_X, Pad, VK_LEFT, VK_RIGHT};
use pengvin_mod::{Host, LogLevel};

use std::sync::atomic::Ordering;

use crate::navidrome::Source;
use crate::{
    Radio,
    player::{Event, TICK_TIMEOUT},
};

pub struct Settings {
    pub enabled: ConfigId,
    pub dynamic_volume: ConfigId,
    pub notifications: ConfigId,
    pub shortcuts: ConfigId,
    pub normalize: ConfigId,
    pub continuous: ConfigId,
    pub spatial: ConfigId,
    hotkeys: Mutex<[Hotkey; 2]>,
}

struct Hotkey {
    id: ActionId,
    label: &'static str,
    binding: Option<(KeyChord, PadChord)>,
}

impl Hotkey {
    fn new(host: Host, id: ActionId, label: &'static str) -> Self {
        Self {
            id,
            label,
            binding: host.actions_ext().get_binding(id),
        }
    }

    fn notify_change(&mut self, host: Host) {
        let actions = host.actions_ext();
        let Some(current) = actions.get_binding(self.id) else {
            return;
        };
        if self
            .binding
            .replace(current)
            .is_some_and(|last| last != current)
            && let Some(display) = actions.format_binding(self.id)
        {
            host.toast(&format!("NaVIdrome · {} — {display}", self.label), 2200);
        }
    }
}

impl Settings {
    pub fn register(
        host: Host,
        radio: &Radio,
        playlists: &[(String, String)],
        toml_source: &Source,
    ) -> Result<Self, String> {
        let cfg = host.config();
        let options = source_options(playlists);
        let default = default_source_index(toml_source, playlists);
        let user = std::ptr::from_ref(radio) as usize;
        let source = cfg
            .register_choice(
                "source",
                "Playlist",
                "Which Navidrome source to play. Playlists are listed by name and                  resolved on every poll, so renames and edits sync without a                  restart. New playlists appear after a restart.",
                &options.iter().map(String::as_str).collect::<Vec<_>>(),
                default,
                Some(source_change),
                user,
            )
            .unwrap_or_else(|| {
                // Older hosts may not implement choices; keep playing the
                // toml source instead of failing registration.
                host.log(
                    LogLevel::Warn,
                    "Source picker unavailable; using the navidrome.toml source",
                );
                0
            });
        // The host persists the choice between sessions; a saved pick wins
        // over the toml default, so apply it now (the poll thread has
        // already fetched the toml source once).
        if source != 0 && cfg.get_choice(source) != default {
            apply_source(radio, cfg.get_choice(source));
        }
        let enabled = cfg
            .register_bool(
                "enabled",
                "Play Navidrome music",
                "Play when tuned to NaVIdrome.",
                true,
                None,
                0,
            )
            .ok_or("Could not register playback setting")?;
        // No volume slider here: with per-track normalization the level
        // follows the game's own radio volume (radio slider × master).
        let notifications = cfg
            .register_bool(
                "gameplay_notifications",
                "Gameplay notifications",
                "Show song and empty-folder notifications. Settings confirmations always appear.",
                true,
                None,
                0,
            )
            .ok_or("Could not register gameplay notifications")?;
        let shortcuts = cfg
            .register_bool(
                "dpad_shortcuts",
                "D-pad Left shortcuts",
                concat!(
                    "Hold D-pad Left and tap X for previous or B for next. ",
                    "Hold RT to fast-forward or LT to rewind (2–10×)."
                ),
                true,
                None,
                0,
            )
            .ok_or("Could not register controller setting")?;
        let normalize = cfg
            .register_bool(
                "normalize",
                "Normalize volume",
                "Measure each track when it starts and level it to the GTA radio \
                 stations' level (learned while a stock station plays), so a \
                 quiet recording and a loud one sit at the same volume.",
                true,
                None,
                0,
            )
            .ok_or("Could not register normalization setting")?;
        let dynamic_volume = cfg
            .register_bool(
                "dynamic_volume",
                "Dynamic volume",
                "Dip the music slightly while characters are speaking or on the \
                 phone, so dialogue stays clear.",
                true,
                None,
                0,
            )
            .ok_or("Could not register dynamic volume setting")?;
        let continuous = cfg
            .register_bool(
                "continuous_playback",
                "Keep playing when tuned away",
                "Keep advancing through the queue while another station is tuned \
                 in (silently), so tuning back in lands on a different song.",
                true,
                None,
                0,
            )
            .ok_or("Could not register continuous playback setting")?;
        let spatial = cfg
            .register_bool(
                "spatial_audio",
                "Spatial audio",
                "Play through the game's 3D mixer from the car's or speaker's \
                 position instead of flat stereo. Experimental.",
                false,
                None,
                0,
            )
            .ok_or("Could not register spatial audio setting")?;
        // Manual refresh: the poll thread already wakes on this flag, so a
        // press refetches the queue now instead of waiting out poll_secs.
        // Hosts without button support keep the periodic poll only.
        let _ = cfg.register_button(
            "refresh_playlist",
            "Refresh playlist now",
            "Fetch the current source again immediately, instead of waiting \
             for the next poll.",
            refresh_button,
            user,
        );

        // The SDK pins Radio before calling register, so the callbacks can
        // borrow its fields until shutdown.
        let next = host
            .actions()
            .action("next_track", "Next song")
            .default_key(KeyChord::new(VK_RIGHT, MOD_CTRL))
            .default_pad(PadChord::UNBOUND)
            .on_trigger(next_song, user)
            .ok_or("Could not register next song")?;
        let previous = host
            .actions()
            .action("previous_track", "Previous song")
            .default_key(KeyChord::new(VK_LEFT, MOD_CTRL))
            .default_pad(PadChord::UNBOUND)
            .on_trigger(previous_song, user)
            .ok_or("Could not register previous song")?;
        Ok(Self {
            enabled,
            dynamic_volume,
            notifications,
            shortcuts,
            normalize,
            continuous,
            spatial,
            hotkeys: Mutex::new([
                Hotkey::new(host, next, "Next song"),
                Hotkey::new(host, previous, "Previous song"),
            ]),
        })
    }

    pub fn notify_changes(&self, host: Host) {
        if let Ok(mut hotkeys) = self.hotkeys.try_lock() {
            for hotkey in hotkeys.iter_mut() {
                hotkey.notify_change(host);
            }
        }
    }
}

#[derive(Default)]
pub struct Controls {
    last_enabled: Option<Instant>,
    pads: [Buttons; 8], // PengVIn MAX_PAD_SLOTS
}

#[derive(Default)]
struct Buttons {
    last: u32,
    consumed: u32,
    left: Trigger,
    right: Trigger,
    speed: Option<(Instant, f64)>,
}

#[derive(Default)]
struct Trigger {
    down: bool,
    captured: bool,
}

impl Trigger {
    fn sample(&mut self, pressure: &mut f32, armed: bool) -> Option<f64> {
        const DEAD_ZONE: f32 = 0.05;
        let pressed = *pressure >= DEAD_ZONE;
        // Don't steal throttle or brake if it was already down when Left was pressed.
        self.captured = armed && pressed && (!self.down || self.captured);
        self.down = pressed;
        if !self.captured {
            return None;
        }
        let depth = (pressure.min(1.0) - DEAD_ZONE) / (1.0 - DEAD_ZONE);
        *pressure = 0.0;
        Some(2.0 + 8.0 * f64::from(depth))
    }
}

impl Buttons {
    // Like desktop-radio's `skips`: Left is tested on the current reading,
    // so a chord arriving in a single poll still registers. A trigger
    // already down before Left was pressed is never captured.
    fn sample(&mut self, pad: &mut Pad, active: bool) -> Option<Event> {
        let down = pad.buttons;
        let last = std::mem::replace(&mut self.last, down);
        let armed = active && down & PAD_DPAD_LEFT != 0;
        let left = self.left.sample(&mut pad.left_trigger, armed);
        let right = self.right.sample(&mut pad.right_trigger, armed);
        self.speed = match (left, right) {
            (Some(rate), None) => Some((Instant::now(), -rate)),
            (None, Some(rate)) => Some((Instant::now(), rate)),
            _ => None,
        };

        self.consumed &= down;
        if !armed {
            return None;
        }
        let pressed = down & !last & (PAD_X | PAD_B);
        self.consumed |= pressed;
        match pressed {
            PAD_X => Some(Event::Previous),
            PAD_B => Some(Event::Next),
            _ => None,
        }
    }
}

impl Controls {
    pub fn tick(&mut self, enabled: bool, time: Instant) -> f64 {
        self.last_enabled = enabled.then_some(time);
        let mut speed = None;
        for pad in &mut self.pads {
            if !enabled
                || pad
                    .speed
                    .is_some_and(|(t, _)| time.duration_since(t) >= TICK_TIMEOUT)
            {
                pad.speed = None;
                pad.left.captured = false;
                pad.right.captured = false;
            }
            speed = speed.or(pad.speed);
        }
        speed.map_or(1.0, |(_, rate)| rate)
    }

    pub fn sample(&mut self, slot: u32, pad: &mut Pad) -> (u32, Option<Event>) {
        let active = self
            .last_enabled
            .is_some_and(|t| t.elapsed() < TICK_TIMEOUT);
        let Some(buttons) = self.pads.get_mut(slot as usize) else {
            return (0, None);
        };
        let event = buttons.sample(pad, active);
        (buttons.consumed, event)
    }
}

/// Dropdown entries for the Mod Menu source picker: the toml source, then
/// every playlist by name, then the built-in sources.
pub fn source_options(playlists: &[(String, String)]) -> Vec<String> {
    let mut options = vec!["From navidrome.toml".to_owned()];
    options.extend(
        playlists
            .iter()
            .map(|(_, name)| format!("Playlist: {name}")),
    );
    options.extend(["Starred".into(), "Random".into(), "All".into()]);
    options
}

/// Index into [`source_options`] matching a toml `source`, if any.
pub fn default_source_index(source: &Source, playlists: &[(String, String)]) -> u32 {
    match source {
        Source::Playlist(id) => playlists
            .iter()
            .position(|(pid, _)| pid == id)
            .map_or(0, |pos| pos as u32 + 1),
        Source::PlaylistName(name) => playlists
            .iter()
            .position(|(_, n)| n == name)
            .map_or(0, |pos| pos as u32 + 1),
        Source::Starred => playlists.len() as u32 + 1,
        Source::Random => playlists.len() as u32 + 2,
        Source::All => playlists.len() as u32 + 3,
        Source::Genre(_) => 0, // Only expressible in navidrome.toml.
    }
}

/// Resolve a picker index back to a source; `None` means "use navidrome.toml".
pub fn source_for_index(index: u32, playlists: &[(String, String)]) -> Option<Source> {
    match index {
        0 => None,
        n if n <= playlists.len() as u32 => playlists
            .get((n - 1) as usize)
            .map(|(_, name)| Source::PlaylistName(name.clone())),
        n if n == playlists.len() as u32 + 1 => Some(Source::Starred),
        n if n == playlists.len() as u32 + 2 => Some(Source::Random),
        n if n == playlists.len() as u32 + 3 => Some(Source::All),
        _ => None,
    }
}

fn apply_source(radio: &Radio, index: u32) {
    let Some(mut selection) = radio.selection.lock().ok() else {
        return;
    };
    *selection = source_for_index(index, &radio.playlists);
    drop(selection);
    radio.refresh.store(true, Ordering::Relaxed);
    let label = source_options(&radio.playlists)
        .get(index as usize)
        .cloned()
        .unwrap_or_else(|| format!("index {index}"));
    radio
        .host
        .log(LogLevel::Info, &format!("NaVIdrome source set to {label}"));
}

unsafe extern "C" fn refresh_button(user: usize, _: ConfigId) {
    // SAFETY: PengVIn keeps the registered Radio at a stable address through shutdown.
    let radio = unsafe { &*(user as *const Radio) };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        radio.refresh.store(true, Ordering::Relaxed);
        radio.host.log(
            LogLevel::Info,
            "NaVIdrome manual playlist refresh requested",
        );
    }));
}

unsafe extern "C" fn source_change(user: usize, _: ConfigId, index: u32) {
    // SAFETY: PengVIn keeps the registered Radio at a stable address through shutdown.
    let radio = unsafe { &*(user as *const Radio) };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        apply_source(radio, index);
    }));
}

unsafe extern "C" fn next_song(user: usize, _: ActionId) {
    unsafe { change_song(user, Event::Next) }
}

unsafe extern "C" fn previous_song(user: usize, _: ActionId) {
    unsafe { change_song(user, Event::Previous) }
}

unsafe fn change_song(user: usize, event: Event) {
    // SAFETY: PengVIn keeps the registered Radio at a stable address through shutdown.
    let radio = unsafe { &*(user as *const Radio) };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = radio.events.send(event);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_picker_round_trips_playlists_and_builtins() {
        let playlists = vec![
            ("id1".to_owned(), "Road Trip".to_owned()),
            ("id2".to_owned(), "Evening Mix".to_owned()),
        ];
        assert_eq!(
            source_options(&playlists),
            [
                "From navidrome.toml",
                "Playlist: Road Trip",
                "Playlist: Evening Mix",
                "Starred",
                "Random",
                "All",
            ]
        );
        assert_eq!(
            default_source_index(&Source::Playlist("id2".into()), &playlists),
            2
        );
        assert_eq!(
            default_source_index(&Source::PlaylistName("Road Trip".into()), &playlists),
            1
        );
        assert_eq!(default_source_index(&Source::Starred, &playlists), 3);
        assert_eq!(default_source_index(&Source::All, &playlists), 5);
        assert_eq!(
            default_source_index(&Source::Genre("Rock".into()), &playlists),
            0
        );
        assert_eq!(
            source_for_index(1, &playlists),
            Some(Source::PlaylistName("Road Trip".into()))
        );
        assert_eq!(source_for_index(3, &playlists), Some(Source::Starred));
        assert_eq!(source_for_index(0, &playlists), None);
        assert_eq!(source_for_index(99, &playlists), None);
    }

    #[test]
    fn shortcut_fires_once_per_tap_and_releases_consumed() {
        let mut buttons = Buttons::default();
        let mut chord = Pad {
            buttons: PAD_DPAD_LEFT | PAD_X,
            ..Pad::default()
        };
        let mut left = Pad {
            buttons: PAD_DPAD_LEFT,
            ..Pad::default()
        };
        buttons.sample(&mut left, true);
        assert!(matches!(
            buttons.sample(&mut chord, true),
            Some(Event::Previous)
        ));
        assert!(buttons.sample(&mut chord, true).is_none());
        assert_eq!(buttons.consumed, PAD_X);
        buttons.sample(&mut left, true);
        assert_eq!(buttons.consumed, 0);
        chord.buttons = PAD_DPAD_LEFT | PAD_B;
        assert!(matches!(
            buttons.sample(&mut chord, true),
            Some(Event::Next)
        ));
    }

    #[test]
    fn shortcut_chord_in_a_single_poll_registers() {
        // desktop-radio semantics: Left is tested on the current reading,
        // so pressing Left and X together still fires.
        let mut buttons = Buttons::default();
        let mut chord = Pad {
            buttons: PAD_DPAD_LEFT | PAD_X,
            ..Pad::default()
        };
        assert!(matches!(
            buttons.sample(&mut chord, true),
            Some(Event::Previous)
        ));
        assert_eq!(buttons.consumed, PAD_X);
    }

    #[test]
    fn pads_are_independent_and_stale_ticks_disable_shortcuts() {
        let mut controls = Controls::default();
        controls.tick(true, Instant::now());
        let mut pad = Pad {
            buttons: PAD_DPAD_LEFT,
            ..Pad::default()
        };
        controls.sample(0, &mut pad);
        controls.sample(1, &mut pad);
        pad.buttons |= PAD_B;
        assert!(matches!(controls.sample(1, &mut pad).1, Some(Event::Next)));
        assert!(controls.sample(8, &mut pad).1.is_none());
        controls.tick(true, Instant::now() - TICK_TIMEOUT);
        assert!(controls.sample(0, &mut pad).1.is_none());
        assert_eq!(controls.sample(0, &mut Pad::default()).0, 0);
    }

    fn pull(controls: &mut Controls, buttons: u32, lt: f32, rt: f32) -> (f64, f32, f32) {
        let mut pad = Pad {
            buttons,
            left_trigger: lt,
            right_trigger: rt,
            ..Pad::default()
        };
        controls.sample(0, &mut pad);
        let speed = controls.tick(true, Instant::now());
        (speed, pad.left_trigger, pad.right_trigger)
    }

    #[test]
    fn trigger_pressure_controls_direction_and_release() {
        let mut controls = Controls::default();
        let left = PAD_DPAD_LEFT;
        pull(&mut controls, left, 0., 0.);
        assert_eq!(pull(&mut controls, left, 0., 0.02), (1., 0., 0.02));
        assert_eq!(pull(&mut controls, left, 0., 0.05), (2., 0., 0.));
        assert!((pull(&mut controls, left, 0., 0.525).0 - 6.).abs() < 0.001);
        assert_eq!(pull(&mut controls, left, 0., 1.), (10., 0., 0.));
        assert_eq!(pull(&mut controls, left, 1., 1.), (1., 0., 0.));
        assert_eq!(pull(&mut controls, left, 1., 0.), (-10., 0., 0.));
        assert_eq!(pull(&mut controls, left, 0.05, 0.), (-2., 0., 0.));
        assert_eq!(pull(&mut controls, left, 0., 0.), (1., 0., 0.));
        assert_eq!(pull(&mut controls, left, 0., 1.).0, 10.);
        assert_eq!(pull(&mut controls, 0, 0., 1.), (1., 0., 1.));
    }

    #[test]
    fn driving_inputs_pass_through_and_stale_or_disabled_shortcuts_reset_speed() {
        let mut controls = Controls::default();
        let left = PAD_DPAD_LEFT;
        pull(&mut controls, 0, 0., 1.);
        for _ in 0..2 {
            assert_eq!(pull(&mut controls, left, 0., 1.), (1., 0., 1.));
        }
        pull(&mut controls, left, 0., 0.);
        assert_eq!(pull(&mut controls, left, 0., 1.).0, 10.);
        assert_eq!(controls.tick(true, Instant::now() + TICK_TIMEOUT), 1.);
        pull(&mut controls, left, 0., 0.);
        assert_eq!(pull(&mut controls, left, 1., 0.).0, -10.);
        assert_eq!(controls.tick(false, Instant::now()), 1.);
        assert_eq!(pull(&mut controls, left, 1., 0.), (1., 1., 0.));
    }
}
