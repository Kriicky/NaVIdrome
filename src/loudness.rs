//! Game-audio loudness from the host's APU PCM taps.
//!
//! The tap fires on the title's own Opus decodes only — stock radio songs,
//! dialogue, phone calls, ambience — never on our own `stream_write`s.
//! While a stock station is selected, buffers above a quiet threshold feed
//! a decaying energy pool that learns the level of GTA radio stations,
//! which then becomes the normalization target for Navidrome tracks. A
//! fast EMA of all game audio drives dynamic ducking when dialogue or a
//! phone call is audible while our station plays.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// Normalization target before any stock station has been heard.
pub const FALLBACK_TARGET: f32 = 0.15;
/// Seconds of music-level audio needed before the learned target is trusted.
const TRUST_AFTER_SECS: f32 = 3.0;
/// Buffers quieter than this are ambience/silence, not music. Kept above
/// engine rumble and room tone so they do not drag the learned reference
/// down over a long session.
const MUSIC_FLOOR: f32 = 0.04;
/// Recent game-audio RMS above which we duck (dialogue/phone territory).
/// Normal gameplay ambience/engine sits around 0.09-0.15, so the threshold
/// must clear that or the music stays ducked almost all the time.
const DUCK_ON: f32 = 0.15;
/// Ducked level as a fraction of the computed gain.
const DUCK_LEVEL: f32 = 0.55;
/// GTA APU decodes are 48 kHz; only used to gate how much audio we have
/// heard, so an approximation is fine.
const ASSUMED_RATE: f32 = 48_000.0;
/// Half-life of the learned reference: old stations fade out as new ones
/// are heard, instead of being averaged in forever.
const REFERENCE_HALF_LIFE_SECS: f32 = 30.0;
/// Sanity bounds for the learned target. Stock radio sits well inside
/// these; the clamp only guards against pathological first buffers.
const REFERENCE_MIN: f32 = 0.05;
const REFERENCE_MAX: f32 = 0.35;

struct Stats {
    /// Decayed sum of squared samples heard while a stock station played,
    /// so the reference is the pooled RMS of what was heard, not the mean
    /// of per-buffer RMS values (which over-weights short quiet buffers).
    reference_energy: f64,
    /// Decayed sample count matching `reference_energy`.
    reference_count: f64,
    reference_seconds: f32,
    recent: f32,
    duck: f32,
}

static STATS: Mutex<Stats> = Mutex::new(Stats {
    reference_energy: 0.0,
    reference_count: 0.0,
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
    if s.reference_seconds >= TRUST_AFTER_SECS && s.reference_count > 0.0 {
        let pooled = (s.reference_energy / s.reference_count).sqrt() as f32;
        return pooled.clamp(REFERENCE_MIN, REFERENCE_MAX);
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

/// `(recent game-audio RMS, current duck factor)` for diagnostics.
pub fn debug_state() -> (f32, f32) {
    let s = stats();
    (s.recent, s.duck)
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
        // Decay by elapsed time, not by buffer, so the effective memory
        // does not depend on the Opus packet size the host happens to use.
        let seconds = frame_count as f32 / ASSUMED_RATE;
        let decay = 0.5f32.powf(seconds / REFERENCE_HALF_LIFE_SECS);
        let decay = f64::from(decay);
        s.reference_energy = s.reference_energy * decay + sum;
        s.reference_count = s.reference_count * decay + count as f64;
        s.reference_seconds = (s.reference_seconds + seconds).min(3600.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // All tests share the global STATS, so serialize them.
    static TAP_LOCK: Mutex<()> = Mutex::new(());

    fn reset() {
        let mut s = stats();
        s.reference_energy = 0.0;
        s.reference_count = 0.0;
        s.reference_seconds = 0.0;
        s.recent = 0.0;
        s.duck = 1.0;
        MEASURING.store(false, Ordering::Relaxed);
    }

    /// Feed `frames` stereo frames of constant amplitude `rms` through the
    /// tap, as the host would deliver one Opus packet.
    fn feed(rms: f32, frames: usize) {
        let mut buffer = vec![rms; frames * 2];
        unsafe { tap(0, 1, 2, buffer.as_mut_ptr(), frames) };
    }

    #[test]
    fn fallback_until_enough_music_heard() {
        let _guard = TAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset();
        assert_eq!(reference_target(), FALLBACK_TARGET);
        MEASURING.store(true, Ordering::Relaxed);
        // 1.5 s of music: measured, but not yet trusted.
        feed(0.22, 48_000);
        feed(0.22, 24_000);
        assert_eq!(reference_target(), FALLBACK_TARGET);
        feed(0.22, 72_000);
        assert!((reference_target() - 0.22).abs() < 1e-5);
    }

    #[test]
    fn reference_pools_energy_instead_of_averaging_buffer_rms() {
        let _guard = TAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset();
        MEASURING.store(true, Ordering::Relaxed);
        // Half the time at 0.1, half at 0.3: pooled RMS is about
        // 0.226 (energy-weighted, slightly favouring the later loud
        // half through the decay), not the mean 0.2.
        feed(0.1, 96_000);
        feed(0.3, 96_000);
        let decay = 0.5f64.powf(2.0 / REFERENCE_HALF_LIFE_SECS as f64);
        let expected = ((0.01 * 192_000.0 * decay + 0.09 * 192_000.0)
            / (192_000.0 * decay + 192_000.0))
            .sqrt() as f32;
        assert!((reference_target() - expected).abs() < 1e-5);
    }

    #[test]
    fn quiet_buffers_do_not_count_and_old_reference_fades() {
        let _guard = TAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset();
        MEASURING.store(true, Ordering::Relaxed);
        // Below MUSIC_FLOOR: ambience, not music, so no trust is earned.
        feed(0.01, 96_000);
        assert_eq!(reference_target(), FALLBACK_TARGET);
        // Establish a loud reference, then one 30 s buffer (one half-life)
        // of quiet music: the old energy is halved before the new audio
        // is pooled in, so the target drops well below the old level.
        feed(0.3, 48_000 * 4);
        assert!((reference_target() - 0.3).abs() < 1e-5);
        feed(0.1, 48_000 * 30);
        // Old: 0.09 * 384_000 samples, decayed by 0.5. New: 0.01 * 2_880_000.
        let pooled: f64 = (0.09 * 384_000.0 * 0.5 + 0.01 * 2_880_000.0) / (192_000.0 + 2_880_000.0);
        assert!((reference_target() - pooled.sqrt() as f32).abs() < 1e-5);
    }

    #[test]
    fn duck_engages_and_releases() {
        let _guard = TAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        let _guard = TAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset();
        stats().recent = 0.3;
        assert_eq!(duck_factor(false), 1.0);
    }
}
