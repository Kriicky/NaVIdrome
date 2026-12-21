//! Game-audio loudness from the host's APU PCM taps.
//!
//! The tap fires on the title's own Opus decodes only — stock radio songs,
//! dialogue, phone calls, ambience — never on our own `stream_write`s.
//! While a stock station is selected, buffers above a quiet threshold feed
//! a slow EMA that learns the level of GTA radio stations, which then
//! becomes the normalization target for Navidrome tracks. A fast EMA of
//! all game audio drives dynamic ducking when dialogue or a phone call is
//! audible while our station plays.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// Normalization target before any stock station has been heard.
pub const FALLBACK_TARGET: f32 = 0.15;
/// Seconds of music-level audio needed before the learned target is trusted.
const TRUST_AFTER_SECS: f32 = 3.0;
/// Buffers quieter than this are ambience/silence, not music.
const MUSIC_FLOOR: f32 = 0.02;
/// Recent game-audio RMS above which we duck (dialogue/phone territory).
const DUCK_ON: f32 = 0.075;
/// Ducked level as a fraction of the computed gain.
const DUCK_LEVEL: f32 = 0.55;
/// GTA APU decodes are 48 kHz; only used to gate how much audio we have
/// heard, so an approximation is fine.
const ASSUMED_RATE: f32 = 48_000.0;

struct Stats {
    reference: Option<f32>,
    reference_seconds: f32,
    recent: f32,
    duck: f32,
}

static STATS: Mutex<Stats> = Mutex::new(Stats {
    reference: None,
    reference_seconds: 0.0,
    recent: 0.0,
    duck: 1.0,
});
static MEASURING: AtomicBool = AtomicBool::new(false);

fn stats() -> std::sync::MutexGuard<'static, Stats> {
    STATS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the tap should treat buffers as stock-station music.
pub fn set_measuring(on: bool) {
    MEASURING.store(on, Ordering::Relaxed);
}

/// The RMS target tracks should be normalized to: the learned level of
/// GTA radio stations once enough of them have been heard, else the
/// fallback.
pub fn reference_target() -> f32 {
    let s = stats();
    if s.reference_seconds >= TRUST_AFTER_SECS
        && let Some(reference) = s.reference
    {
        return reference;
    }
    FALLBACK_TARGET
}

/// Smoothed duck factor for dynamic volume: drops toward `DUCK_LEVEL`
/// while game audio is loud (dialogue/phone), eases back to 1.0 after.
/// Call once per tick.
pub fn duck_factor(dynamic: bool) -> f32 {
    if !dynamic {
        return 1.0;
    }
    let mut s = stats();
    let target = if s.recent > DUCK_ON { DUCK_LEVEL } else { 1.0 };
    let step = if target < s.duck { -0.08 } else { 0.03 };
    s.duck = (s.duck + step).clamp(DUCK_LEVEL, 1.0);
    // Snap to the target once close so the factor settles exactly.
    if (target - s.duck).abs() < f32::abs(step) {
        s.duck = target;
    }
    s.duck
}

/// APU tap entry point. `samples` holds `frame_count * channels`
/// interleaved f32 samples; the second argument is the stream id.
pub unsafe extern "C" fn tap(
    _user: usize,
    _stream_id: u32,
    channels: u16,
    samples: *mut f32,
    frame_count: usize,
) {
    if channels == 0 || frame_count == 0 || samples.is_null() {
        return;
    }
    let count = frame_count * channels as usize;
    // SAFETY: the host guarantees the buffer holds `count` aligned samples.
    let pcm = unsafe { std::slice::from_raw_parts(samples, count) };
    let sum: f64 = pcm.iter().map(|s| f64::from(*s) * f64::from(*s)).sum();
    let rms = (sum / count as f64).sqrt() as f32;
    let mut s = stats();
    s.recent += (rms - s.recent) * 0.25;
    if MEASURING.load(Ordering::Relaxed) && rms > MUSIC_FLOOR {
        s.reference = Some(match s.reference {
            Some(reference) => reference + (rms - reference) * 0.02,
            None => rms,
        });
        s.reference_seconds += frame_count as f32 / ASSUMED_RATE;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset() {
        let mut s = stats();
        s.reference = None;
        s.reference_seconds = 0.0;
        s.recent = 0.0;
        s.duck = 1.0;
        MEASURING.store(false, Ordering::Relaxed);
    }

    #[test]
    fn fallback_until_enough_music_heard() {
        reset();
        assert_eq!(reference_target(), FALLBACK_TARGET);
        {
            let mut s = stats();
            s.reference = Some(0.22);
            s.reference_seconds = 1.0;
        }
        assert_eq!(reference_target(), FALLBACK_TARGET);
        stats().reference_seconds = TRUST_AFTER_SECS;
        assert!((reference_target() - 0.22).abs() < 1e-6);
    }

    #[test]
    fn duck_engages_and_releases() {
        reset();
        assert_eq!(duck_factor(true), 1.0);
        stats().recent = 0.2;
        for _ in 0..20 {
            duck_factor(true);
        }
        assert!((duck_factor(true) - DUCK_LEVEL).abs() < 1e-6);
        stats().recent = 0.01;
        for _ in 0..40 {
            duck_factor(true);
        }
        assert_eq!(duck_factor(true), 1.0);
    }

    #[test]
    fn duck_disabled_stays_at_unity() {
        reset();
        stats().recent = 0.3;
        assert_eq!(duck_factor(false), 1.0);
    }
}
