//! Read-only radio queries for title 1.0.2.1. Called only on the script thread.
use std::sync::Mutex;
use std::time::{Duration, Instant};

use pengvin_mod::{Host, hooks::Natives};

use crate::station::{STATION_KEY, STOCK_UNLOCKED, speakers};

type Entity = [u64; 2];
const SPEAKER_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Default)]
struct SpeakerScan {
    checked: Option<Instant>,
    /// Loudest custom speaker as `(position, level percent)`.
    best: Option<([f32; 3], u8)>,
}

pub struct Receiver {
    host: Host,
    api: Natives,
    player: u64,
    vehicle: u64,
    seated: u64,
    radio: u64,
    retuning: u64,
    station: u64,
    index: u64,
    local_power: u64,
    entity_power: u64,
    player_station: u64,
    entity_station: u64,
    exists: u64,
    object: u64,
    coords: u64,
    heading: u64,
    speakers: Mutex<SpeakerScan>,
    paused: u64,
    frame_time: u64,
    /// Last vehicle the player sat in, so spatial audio can keep sourcing
    /// from the car after the player steps out (engine still running).
    last_vehicle: Mutex<Option<Entity>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Disabled,
    WaitingForPlayer,
    Paused,
    Personal {
        local_on: bool,
        player_station: u32,
        ped_on: bool,
        ped_station: u32,
        retuning: bool,
    },
    Speaker(u8),
    Failed(&'static str),
    Car {
        has_radio: bool,
        retuning: bool,
        station: u32,
        index: u32,
        local_on: bool,
        car_on: bool,
    },
    /// On foot next to the last vehicle, whose radio is still powered.
    /// The car keeps playing (and keeps sourcing spatial audio) until
    /// its power or station changes, instead of dropping to the
    /// personal receiver the moment the player steps out.
    UnseatedCar {
        powered: bool,
        station: u32,
        retuning: bool,
    },
}

impl State {
    pub fn can_show_wheel(self) -> bool {
        matches!(
            self,
            Self::Car { .. } | Self::Personal { .. } | Self::UnseatedCar { .. } | Self::Speaker(_)
        )
    }

    /// A stock (non-NaVIdrome) station is powered and tuned in, so the APU
    /// tap is hearing the game's own songs. Used to learn the level of
    /// GTA radio stations for normalization.
    pub fn stock_station(self) -> bool {
        let is_stock = |station: u32, on: bool| on && station != 0 && station != STATION_KEY;
        match self {
            Self::Car {
                retuning: false,
                station,
                local_on,
                car_on,
                ..
            } => is_stock(station, local_on || car_on),
            Self::Personal {
                local_on,
                player_station,
                ped_on,
                ped_station,
                retuning: false,
            } => is_stock(player_station, local_on) || is_stock(ped_station, ped_on),
            Self::UnseatedCar {
                powered,
                station,
                retuning: false,
            } => is_stock(station, powered),
            _ => false,
        }
    }

    pub fn gain(self) -> f32 {
        match self {
            Self::Speaker(percent) => f32::from(percent) / 100.0,
            _ => 1.0,
        }
    }

    pub fn selected(self) -> bool {
        match self {
            Self::Car {
                has_radio: true,
                retuning: false,
                station: STATION_KEY,
                // Appended after whatever stations are already unlocked, so
                // the slot is `STATION_KEY`'s own index, not a fixed 22.
                index,
                car_on: true,
                ..
            } => index >= STOCK_UNLOCKED as u32,
            // Each power flag belongs to its own station query. The player's
            // remembered vehicle index is irrelevant to a personal receiver.
            Self::Personal {
                local_on,
                player_station,
                ped_on,
                ped_station,
                retuning: false,
            } => {
                (local_on && player_station == STATION_KEY)
                    || (ped_on && ped_station == STATION_KEY)
            }
            Self::Speaker(1..) => true,
            Self::UnseatedCar {
                powered,
                station,
                retuning: false,
            } => powered && station == STATION_KEY,
            _ => false,
        }
    }
}

impl Receiver {
    pub fn resolve(host: Host) -> Result<Self, String> {
        let api = host.natives();
        let find = |name| {
            api.resolve(name)
                .filter(|&id| api.exists(id))
                .ok_or_else(|| format!("Missing game function {name}"))
        };
        Ok(Self {
            host,
            api,
            player: find("PLAYER::PLAYER_PED_ID")?,
            vehicle: find("PED::GET_VEHICLE_PED_IS_USING")?,
            seated: find("PED::IS_PED_SITTING_IN_ANY_VEHICLE")?,
            radio: find("AUDIO::DOES_PLAYER_VEH_HAVE_RADIO")?,
            retuning: find("AUDIO::IS_RADIO_RETUNING")?,
            station: find("AUDIO::GET_RADIO_STATION_NAME")?,
            index: find("AUDIO::GET_PLAYER_RADIO_STATION_INDEX")?,
            local_power: find("AUDIO::_GET_LOCAL_PLAYER_RADIO_IS_ON")?,
            entity_power: find("AUDIO::_GET_ENTITY_RADIO_IS_ON")?,
            player_station: find("AUDIO::_GET_PLAYER_RADIO_STATION_HASH")?,
            entity_station: find("AUDIO::_GET_ENTITY_RADIO_STATION")?,
            exists: find("ENTITY::DOES_ENTITY_EXIST")?,
            object: find("ENTITY::IS_ENTITY_AN_OBJECT")?,
            speakers: Mutex::default(),
            coords: find("ENTITY::GET_ENTITY_COORDS")?,
            heading: find("ENTITY::GET_ENTITY_HEADING")?,
            paused: find("MISC::_GET_PAUSE_STATE_FLAGS")?,
            frame_time: find("MISC::GET_FRAME_TIME")?,
            last_vehicle: Mutex::new(None),
        })
    }

    /// The game's own radio volume, mirroring the native category scaling
    /// (`radio * 0.01 * master`, both sliders 0..10) from the cached
    /// settings the title publishes. `None` when the values look wrong.
    pub fn radio_volume(&self) -> Option<f32> {
        let base = self.host.title_base();
        let mut buf = [0u8; 4];
        let mut read = |offset: usize| -> Option<u32> {
            self.host
                .memory()
                .read(base + offset, &mut buf)
                .then_some(u32::from_le_bytes(buf))
        };
        let radio = read(0x9f15e98)?;
        let master = read(0x9f15eac)?;
        // Divide by 100 so 6 × 10 lands on exactly 0.6.
        (radio <= 10 && master <= 10).then_some((radio as f32 * master as f32) / 100.0)
    }

    pub fn sample(&self) -> State {
        self.read().unwrap_or_else(State::Failed)
    }

    // SAFETY: Only read() and its helpers invoke natives, after checking the
    // script thread. These scalar queries take no arguments and return one cell.
    fn scalar(&self, id: u64, name: &'static str) -> Result<u32, &'static str> {
        unsafe { self.api.call::<1>(id, &[]) }
            .map(|[v]| v as u32)
            .ok_or(name)
    }

    // Entity handles occupy two cells. Pass false for optional third arguments.
    fn powered(&self, [lo, hi]: Entity) -> Option<bool> {
        unsafe { self.api.call::<1>(self.entity_power, &[lo, hi, 0]) }.map(|[v]| v as u8 != 0)
    }

    fn station_of(&self, entity: Entity) -> Option<u32> {
        unsafe { self.api.call::<1>(self.entity_station, &entity) }.map(|[v]| v as u32)
    }

    fn position(&self, [lo, hi]: Entity) -> Option<[f32; 3]> {
        let [xy, z] = unsafe { self.api.call::<2>(self.coords, &[lo, hi, 0]) }?;
        Some([xy as u32, (xy >> 32) as u32, z as u32].map(f32::from_bits))
    }

    fn speaker_scan(&self, ped: Entity) -> Option<([f32; 3], u8)> {
        // Keep entity calls bounded even at high frame rates. Never cache the
        // player's own receiver, pause state, or vehicle power.
        let mut scan = self.speakers.lock().ok()?;
        if scan
            .checked
            .is_some_and(|at| at.elapsed() < SPEAKER_INTERVAL)
        {
            return scan.best;
        }
        scan.checked = Some(Instant::now());
        let listener = std::cell::LazyCell::new(|| self.position(ped));
        scan.best = speakers::handles()
            .into_iter()
            .filter(|&entity| self.is_custom_speaker(entity))
            .filter_map(|entity| {
                let [x, y, z] = (*listener)?;
                let pos = self.position(entity)?;
                let level = speaker_gain((pos[0] - x).hypot(pos[1] - y).hypot(pos[2] - z))?;
                Some((pos, level))
            })
            .max_by_key(|(_, level)| *level);
        scan.best
    }

    fn speaker_level(&self, ped: Entity) -> Option<u8> {
        self.speaker_scan(ped).map(|(_, level)| level)
    }

    /// `(listener position, source position, listener yaw)` for spatial
    /// playback: the player hears the vehicle radio from the car (or the
    /// loudest world speaker), otherwise from their own position.
    pub fn listener_source(&self) -> Option<([f32; 3], [f32; 3], f32)> {
        if !self.api.on_script_thread() {
            return None;
        }
        let ped = unsafe { self.api.call::<2>(self.player, &[]) }?;
        if ped == [0; 2] {
            return None;
        }
        let listener = self.position(ped)?;
        let heading = unsafe { self.api.call::<1>(self.heading, &ped) }?[0];
        // GTA heading is degrees clockwise from north (-Y, +X east); the
        // spatial mixer takes yaw with forward +Y at 0, hence +180°.
        let yaw = f32::from_bits(heading as u32).to_radians() + std::f32::consts::PI;
        let seated = unsafe { self.api.call::<1>(self.seated, &ped) }?[0] & 255 != 0;
        let source = if seated {
            let vehicle = unsafe { self.api.call::<2>(self.vehicle, &[ped[0], ped[1], 0]) }?;
            if let Ok(mut last) = self.last_vehicle.lock() {
                *last = (vehicle != [0; 2]).then_some(vehicle);
            }
            if vehicle != [0; 2] {
                self.position(vehicle).unwrap_or(listener)
            } else {
                listener
            }
        } else if let Some(vehicle) = self.last_vehicle.lock().ok().and_then(|last| *last) {
            let (powered, station) = (self.powered(vehicle), self.station_of(vehicle));
            if powered == Some(true) && station == Some(STATION_KEY) {
                // Still attached to the car after stepping out: fade as
                // the player walks away instead of snapping to their own
                // position.
                self.position(vehicle).unwrap_or(listener)
            } else {
                // Only forget the car once a native definitively reports
                // it off or retuned; a transient query failure must not
                // drop the handle (and the fade) for a tick.
                if (powered == Some(false) || station.is_some_and(|s| s != STATION_KEY))
                    && let Ok(mut last) = self.last_vehicle.lock()
                {
                    *last = None;
                }
                self.speaker_scan(ped)
                    .map(|(pos, _)| pos)
                    .unwrap_or(listener)
            }
        } else {
            self.speaker_scan(ped)
                .map(|(pos, _)| pos)
                .unwrap_or(listener)
        };
        Some((listener, source, yaw))
    }

    fn is_custom_speaker(&self, entity: Entity) -> bool {
        // Both object predicates accept the two handle cells and return a boolean.
        let check = |id| unsafe { self.api.call::<1>(id, &entity) }.is_some_and(|[v]| v as u8 != 0);
        check(self.exists)
            && check(self.object)
            && self.powered(entity) == Some(true)
            && self.station_of(entity) == Some(STATION_KEY)
    }

    fn read(&self) -> Result<State, &'static str> {
        if !self.api.on_script_thread() {
            return Err("script thread");
        }
        // Pause menus can keep rendering with a positive frame time.
        if self.scalar(self.paused, "pause state")? as u8 != 0 {
            return Ok(State::Paused);
        }
        let dt = f32::from_bits(self.scalar(self.frame_time, "frame time")?);
        if !dt.is_finite() || dt <= 0.0 {
            return Ok(State::Paused);
        }
        // SAFETY: PLAYER_PED_ID returns a two-cell handle, which the seated query takes intact.
        let ped = unsafe { self.api.call::<2>(self.player, &[]) }.ok_or("player")?;
        if ped == [0; 2] {
            return Ok(State::WaitingForPlayer);
        }
        let [seated] = unsafe { self.api.call::<1>(self.seated, &ped) }.ok_or("seated")?;
        if seated as u8 != 0 && self.scalar(self.radio, "vehicle radio")? as u8 != 0 {
            self.vehicle_state(ped)
        } else {
            // A bicycle has no receiver of its own.
            self.personal_or_speaker(ped)
        }
    }

    fn personal_or_speaker(&self, ped: Entity) -> Result<State, &'static str> {
        let retuning = self.scalar(self.retuning, "retuning")? as u8 != 0;
        let personal = State::Personal {
            retuning,
            local_on: self.scalar(self.local_power, "local power")? as u8 != 0,
            player_station: self.scalar(self.player_station, "player station")?,
            ped_on: self.powered(ped).ok_or("headphone power")?,
            ped_station: self.station_of(ped).ok_or("headphone station")?,
        };
        if retuning || personal.selected() {
            return Ok(personal);
        }
        // Still attached to the car stepped out of: keep its radio
        // selected (and spatial-sourced) while it stays powered.
        if let Some(vehicle) = self.last_vehicle.lock().ok().and_then(|last| *last)
            && self.powered(vehicle) == Some(true)
            && let Some(station) = self.station_of(vehicle)
        {
            return Ok(State::UnseatedCar {
                powered: true,
                station,
                retuning: false,
            });
        }
        Ok(self.speaker_level(ped).map_or(personal, State::Speaker))
    }

    fn vehicle_state(&self, [lo, hi]: Entity) -> Result<State, &'static str> {
        // SAFETY: Pass the ped and false, and reserve both vehicle result cells.
        let vehicle = unsafe { self.api.call::<2>(self.vehicle, &[lo, hi, 0]) }.ok_or("vehicle")?;
        if vehicle == [0; 2] {
            return Err("empty seated vehicle");
        }
        // Remember the car even when spatial audio is off, so enabling
        // it later (or stepping out) still knows where the radio is.
        if let Ok(mut last) = self.last_vehicle.lock() {
            *last = Some(vehicle);
        }
        let car_on = self.powered(vehicle).ok_or("car power")?;
        let index = self.scalar(self.index, "index")?;
        // Off can retain the custom station's index. Always check vehicle power too.
        // Appended stations sit beyond the stock unlocked count, so query any
        // plausible slot rather than assuming a fixed index.
        let station = if index < 256 {
            // SAFETY: The station query takes one valid index and returns a key.
            unsafe { self.api.call::<1>(self.station, &[u64::from(index)]) }
                .ok_or("station name")?[0] as u32
        } else {
            0
        };
        Ok(State::Car {
            has_radio: true,
            retuning: self.scalar(self.retuning, "retuning")? as u8 != 0,
            station,
            index,
            local_on: self.scalar(self.local_power, "local power")? as u8 != 0,
            car_on,
        })
    }
}

fn speaker_gain(distance: f32) -> Option<u8> {
    if !(0.0..40.0).contains(&distance) {
        return None;
    }
    Some(((40.0 - distance) * 100.0 / 38.0).round().clamp(1.0, 100.0) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personal_power_must_match_its_own_station_and_retuning_mutes_both() {
        let selected = |local_on, ped_on, retuning| {
            State::Personal {
                local_on,
                player_station: STATION_KEY,
                ped_on,
                ped_station: 123,
                retuning,
            }
            .selected()
        };
        assert!(selected(true, false, false));
        assert!(!selected(false, true, false));
        assert!(!selected(true, true, true));
    }

    #[test]
    fn only_a_powered_custom_receiver_can_play() {
        let selected = |station, index, car_on| {
            State::Car {
                station,
                index,
                car_on,
                retuning: false,
                has_radio: true,
                local_on: false,
            }
            .selected()
        };
        let key = STATION_KEY;
        assert!(selected(key, 22, true));
        assert!(!selected(key, 22, false));
        assert!(!selected(123, 22, true));
        assert!(!selected(key, 10, true));
        assert!(!selected(0x077e9145, 255, false));
    }

    #[test]
    fn appended_slot_beyond_22_still_selects() {
        let selected = |station, index, car_on| {
            State::Car {
                station,
                index,
                car_on,
                retuning: false,
                has_radio: true,
                local_on: false,
            }
            .selected()
        };
        // Another mod appended first; ours sits at slot 23.
        assert!(selected(STATION_KEY, 23, true));
        assert!(!selected(STATION_KEY, 21, true));
        assert!(!selected(STATION_KEY, 23, false));
    }

    #[test]
    fn observed_car_retains_station_and_local_flag_through_power_cycle() {
        let states = [false, true, false].map(|car_on| {
            State::Car {
                has_radio: true,
                retuning: false,
                station: 4_013_016_036,
                index: 10,
                local_on: false,
                car_on,
            }
            .selected()
        });
        assert_eq!(states, [false, false, false]);
    }

    #[test]
    fn unseated_car_stays_selected_while_powered() {
        let state = |powered, station, retuning| State::UnseatedCar {
            powered,
            station,
            retuning,
        };
        assert!(state(true, STATION_KEY, false).selected());
        assert!(!state(false, STATION_KEY, false).selected());
        assert!(!state(true, 123, false).selected());
        assert!(!state(true, STATION_KEY, true).selected());
        assert!(state(true, STATION_KEY, false).can_show_wheel());
        // A powered stock station on foot still feeds normalization.
        assert!(state(true, 123, false).stock_station());
        assert!(!state(true, STATION_KEY, false).stock_station());
        assert!(!state(false, 123, false).stock_station());
    }

    #[test]
    fn speakers_fade_to_silence() {
        assert_eq!(speaker_gain(0.0), Some(100));
        assert_eq!(speaker_gain(21.0), Some(50));
        assert_eq!(speaker_gain(40.0), None);
        assert_eq!(speaker_gain(f32::NAN), None);
    }
}
