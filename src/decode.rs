//! Decode incrementally into the stereo mix used by PengVIn.
mod transport;

use std::fs::File;
use std::io::ErrorKind;
use std::path::Path;

use symphonia::core::{
    audio::{Channels, SampleBuffer, SignalSpec},
    codecs::{CodecParameters, Decoder},
    errors::Error,
    formats::{FormatReader, SeekMode, SeekTo},
    io::MediaSourceStream,
    probe::{Hint, ProbeResult},
};

use crate::mix::{Converter, RATE};
use transport::{HISTORY, Transport};

pub const MAX_COVER_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
pub struct Progress {
    pub elapsed: f64,
    pub duration: Option<f64>,
}

pub struct Song {
    reader: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    id: u32,
    pub spec: SignalSpec,
    buffer: SampleBuffer<f32>,
    mix: Option<Converter>,
    stereo: Vec<f32>,
    transport: Transport,
    ended: bool,
    duration: Option<f64>,
    /// Normalization gain applied at open (1.0 when disabled or unmeasured).
    pub normalize_gain: f32,
}

pub fn probe(path: &Path) -> Result<ProbeResult, Error> {
    use symphonia::core::meta::{Limit, MetadataOptions};
    let stream = MediaSourceStream::new(Box::new(File::open(path)?), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let options = MetadataOptions {
        limit_visual_bytes: Limit::Maximum(MAX_COVER_BYTES),
        ..Default::default()
    };
    symphonia::default::get_probe().format(&hint, stream, &Default::default(), &options)
}

fn track_duration(params: &CodecParameters) -> Option<f64> {
    let frames = params.n_frames? as f64;
    let seconds = if let Some(base) = params.time_base {
        frames * f64::from(base.numer) / f64::from(base.denom)
    } else {
        frames / f64::from(params.sample_rate?)
    };
    (seconds.is_finite() && seconds > 0.).then_some(seconds)
}

/// Gain that brings a track's gated RMS to `target`, capped so quiet
/// tracks do not clip and loud ones are not crushed. `rms` is in the
/// source domain; the target is the learned level of the GTA radio
/// stations (see `loudness`). The peak ceiling is above the transport's
/// soft-clip knee (0.90), so a lone transient is compressed instead of
/// dragging the whole track down to protect it.
pub fn normalize_gain(rms: f64, peak: f32, target: f32) -> f32 {
    if !(rms.is_finite() && rms > 0.0) || peak <= 0.0 {
        return 1.0;
    }
    let mut gain = (target as f64 / rms) as f32;
    gain = gain.clamp(0.5, 6.0);
    if peak * gain > 1.25 {
        gain = 1.25 / peak;
    }
    gain
}

/// Windows for the gated RMS, in source frames per second of audio:
/// 100 ms windows, as in the EBU R128 gating scheme (simplified: no
/// frequency weighting, and the gates below are fixed rather than
/// iterative).
const WINDOW_FRAMES_PER_SEC: usize = 10;

/// Pool the RMS of windows above both gates: an absolute floor so true
/// silence and room tone do not count, and a relative gate 20 dB below
/// the loudest window so quiet intros and verses do not dilute the
/// level the listener actually perceives. Falls back to the plain pooled
/// RMS when no window passes (an unusually quiet track).
fn gated_rms(windows: &[f64], total_sum_sq: f64, total_count: usize) -> f64 {
    let plain = (total_sum_sq / total_count as f64).sqrt();
    let loudest = windows.iter().copied().fold(0.0f64, f64::max);
    if loudest <= 0.0 {
        return plain;
    }
    let relative_gate = loudest / 10.0;
    let mut kept = windows
        .iter()
        .copied()
        .filter(|&rms| rms >= 0.01 && rms >= relative_gate)
        .map(|rms| rms * rms);
    let mut sum_sq = 0.0f64;
    let mut count = 0usize;
    for energy in &mut kept {
        sum_sq += energy;
        count += 1;
    }
    if count > 0 {
        // Windows are equal length (except the last partial one), so the
        // mean of window energies is the pooled RMS of the kept windows.
        (sum_sq / count as f64).sqrt()
    } else {
        plain
    }
}

/// Decode a cached file once, discarding audio, to measure its gated RMS
/// and peak. Returns `None` on any probe/decode failure; callers fall
/// back to unity.
fn decode_level(path: &Path) -> Option<(f64, f32)> {
    let mut reader = probe(path).ok()?.format;
    let track = reader.default_track()?;
    let id = track.id;
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &Default::default())
        .ok()?;
    let mut sum_sq = 0.0f64;
    let mut count = 0usize;
    let mut peak = 0.0f32;
    let mut windows: Vec<f64> = Vec::new();
    let mut window_sum_sq = 0.0f64;
    let mut window_count = 0usize;
    let mut window_frames = 0usize; // source frames in the open window
    let mut buffer: Option<SampleBuffer<f32>> = None;
    let flush_window =
        |sum_sq: &mut f64, n: &mut usize, frames: &mut usize, windows: &mut Vec<f64>| {
            if *n > 0 {
                windows.push((*sum_sq / *n as f64).sqrt());
            }
            *sum_sq = 0.0;
            *n = 0;
            *frames = 0;
        };
    loop {
        let packet = match reader.next_packet() {
            Err(Error::IoError(e)) if e.kind() == ErrorKind::UnexpectedEof => break,
            other => other.ok()?,
        };
        if packet.track_id() != id {
            continue;
        }
        let audio = decoder.decode(&packet).ok()?;
        if audio.frames() == 0 {
            continue;
        }
        let spec = *audio.spec();
        let window_len = (spec.rate as usize / WINDOW_FRAMES_PER_SEC).max(1);
        if buffer
            .as_ref()
            .is_none_or(|b| b.capacity() < audio.frames() * spec.channels.count())
        {
            buffer = Some(SampleBuffer::new(audio.capacity() as u64, spec));
        }
        let buffer = buffer.as_mut().unwrap();
        buffer.copy_interleaved_ref(audio);
        let channels = spec.channels.count();
        for frame in buffer.samples().chunks_exact(channels) {
            for &sample in frame {
                let value = f64::from(sample);
                sum_sq += value * value;
                window_sum_sq += value * value;
                count += 1;
                window_count += 1;
                peak = peak.max(sample.abs());
            }
            window_frames += 1;
            if window_frames >= window_len {
                flush_window(
                    &mut window_sum_sq,
                    &mut window_count,
                    &mut window_frames,
                    &mut windows,
                );
            }
        }
    }
    flush_window(
        &mut window_sum_sq,
        &mut window_count,
        &mut window_frames,
        &mut windows,
    );
    (count > 0).then_some((gated_rms(&windows, sum_sq, count), peak))
}

impl Song {
    pub fn open(path: &Path, normalize: bool, target: f32) -> Result<Self, Error> {
        let reader = probe(path)?.format;
        let track = reader
            .default_track()
            .ok_or(Error::Unsupported("no default track"))?;
        let id = track.id;
        let duration = track_duration(&track.codec_params);
        let decoder =
            symphonia::default::get_codecs().make(&track.codec_params, &Default::default())?;
        // The first nonempty packet supplies the actual channel layout and rate.
        let spec = SignalSpec::new(0, Channels::FRONT_LEFT);
        let mut song = Self {
            reader,
            decoder,
            id,
            spec,
            buffer: SampleBuffer::new(0, spec),
            mix: None,
            stereo: Vec::new(),
            transport: Transport::new(),
            ended: false,
            duration,
            normalize_gain: 1.0,
        };
        if !song.refill()? {
            return Err(Error::DecodeError("empty track"));
        }
        // Measure before any more frames are appended, so the whole track
        // (including the first refill) plays at the normalized level.
        // `refill` above only buffered the first chunk; rewind it by
        // re-decoding from the start with the gain applied.
        if normalize && let Some((rms, peak)) = decode_level(path) {
            song.normalize_gain = normalize_gain(rms, peak, target);
            song.transport.set_gain(song.normalize_gain);
            // The initial refill already buffered the opening chunk at unity
            // gain; rewind so the whole track re-decodes at the measured level.
            song.seek_back(0)?;
        }
        Ok(song)
    }

    pub fn samples(&self) -> &[f32] {
        self.transport.samples()
    }

    pub fn advance(&mut self, written: usize) {
        self.transport.advance(written);
    }

    pub fn speed(&self) -> f64 {
        self.transport.speed
    }

    pub fn change_speed(&mut self, speed: f64, queued_frames: usize) {
        self.transport.change_speed(speed, queued_frames);
    }

    pub fn progress(&self, queued_frames: usize) -> Progress {
        Progress {
            elapsed: self.transport.position(queued_frames) / f64::from(RATE),
            duration: self.duration,
        }
    }

    // Decode an earlier window forward, then read its frames in reverse. Seek to
    // a packet boundary and account for the actual timestamp returned by the demuxer.
    fn seek_back(&mut self, frame: usize) -> Result<(), Error> {
        let params = &self
            .reader
            .default_track()
            .ok_or(Error::Unsupported("no default track"))?
            .codec_params;
        let base = params
            .time_base
            .unwrap_or_else(|| symphonia::core::units::TimeBase::new(1, self.spec.rate));
        let start = params.start_ts;
        let frames_per_tick = f64::from(RATE) * f64::from(base.numer) / f64::from(base.denom);
        let ts = start + (frame.saturating_sub(HISTORY) as f64 / frames_per_tick) as u64;
        let seek = self.reader.seek(
            SeekMode::Accurate,
            SeekTo::TimeStamp {
                ts,
                track_id: self.id,
            },
        )?;
        let actual =
            (seek.actual_ts.saturating_sub(start) as f64 * frames_per_tick).round() as usize;
        self.transport.reset_window(actual);
        self.decoder.reset();
        if self.mix.is_some() {
            self.mix = Some(Converter::new(self.spec.rate)?);
        }
        self.ended = false;
        Ok(())
    }

    /// Keep unread samples intact across partial host writes.
    pub fn refill(&mut self) -> Result<bool, Error> {
        if !self.samples().is_empty() {
            return Ok(true);
        }
        let needed = self.transport.required();
        if needed.is_empty() {
            return Ok(false);
        }
        if self.transport.needs_seek(needed.start) {
            self.seek_back(needed.start)?;
        }
        while self.transport.end() < needed.end && self.decode_chunk()? {
            self.transport.append(&self.stereo);
        }
        if self.transport.needs_seek(needed.start) {
            return Err(Error::DecodeError("seek missed requested audio"));
        }
        Ok(self.transport.render())
    }

    fn decode_chunk(&mut self) -> Result<bool, Error> {
        if self.ended {
            return Ok(false);
        }
        self.stereo.clear();
        for _ in 0..128 {
            let packet = match self.reader.next_packet() {
                Err(Error::IoError(e)) if e.kind() == ErrorKind::UnexpectedEof => {
                    self.ended = true;
                    if let Some(mix) = &mut self.mix {
                        mix.finish(&mut self.stereo)?;
                    }
                    return Ok(!self.stereo.is_empty());
                }
                result => result?,
            };
            if packet.track_id() != self.id {
                continue;
            }
            let audio = match self.decoder.decode(&packet) {
                Err(Error::DecodeError(_)) => continue,
                result => result?,
            };
            if audio.frames() == 0 {
                continue;
            }
            let spec = *audio.spec();
            if !(1..=2).contains(&spec.channels.count()) || !(8_000..=192_000).contains(&spec.rate)
            {
                return Err(Error::Unsupported("expected mono or stereo at 8–192 kHz"));
            }
            if self.spec.rate != 0 && spec != self.spec {
                return Err(Error::Unsupported("audio format changed mid-track"));
            }
            if self.spec.rate == 0 && spec.rate != RATE {
                self.mix = Some(Converter::new(spec.rate)?);
            }
            self.spec = spec;
            if self.buffer.capacity() < audio.frames() * spec.channels.count() {
                self.buffer = SampleBuffer::new(audio.capacity() as u64, spec);
            }
            self.buffer.copy_interleaved_ref(audio);
            let samples = self.buffer.samples();
            if !samples.iter().all(|s| s.is_finite()) {
                return Err(Error::DecodeError("invalid PCM"));
            }
            let channels = spec.channels.count();
            if let Some(mix) = &mut self.mix {
                mix.push(samples, channels, &mut self.stereo)?;
                if self.stereo.is_empty() {
                    continue;
                }
            } else if channels == 1 {
                self.stereo.extend(samples.iter().flat_map(|&s| [s, s]));
            } else {
                self.stereo.extend_from_slice(samples);
            }
            return Ok(true);
        }
        Err(Error::DecodeError("too many empty or invalid packets"))
    }
}

#[test]
fn normalize_gain_levels_quiet_and_loud_tracks() {
    // Quiet sine (RMS ~0.07) is boosted; a loud track (RMS ~0.4) is cut.
    assert!((normalize_gain(0.07, 0.1, 0.15) - 2.14).abs() < 0.01);
    assert_eq!(normalize_gain(0.4, 0.9, 0.15), 0.5); // floor clamp
    // Peak ceiling keeps a hot-but-quiet track in soft-clip range
    // instead of clipping, without crushing the whole track.
    assert!((normalize_gain(0.05, 0.95, 0.15) - 1.25 / 0.95).abs() < 1e-6);
    assert!((normalize_gain(0.05, 0.99, 0.15) - 1.25 / 0.99).abs() < 1e-6);
    // A learned target (louder GTA stations) boosts further.
    assert!((normalize_gain(0.07, 0.1, 0.22) - 3.15).abs() < 0.01);
    // Extreme inputs clamp; silence and garbage fall back to unity.
    assert_eq!(normalize_gain(0.001, 0.01, 0.15), 6.0);
    assert_eq!(normalize_gain(0.0, 0.0, 0.15), 1.0);
    assert_eq!(normalize_gain(f64::NAN, 0.5, 0.15), 1.0);
}

#[test]
fn gated_rms_ignores_quiet_sections() {
    // 10 windows: 2 quiet at 0.01, 8 musical at 0.2. Plain pooled RMS
    // would be sqrt((2*0.0001 + 8*0.04)/10) ~= 0.179; the relative gate
    // drops the quiet windows, so the gated level is the musical 0.2.
    let windows = [0.01, 0.01, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2];
    let total_sum_sq = windows.iter().map(|r| r * r).sum::<f64>() * 4800.0;
    let total_count = windows.len() * 4800;
    assert!((gated_rms(&windows, total_sum_sq, total_count) - 0.2).abs() < 1e-12);
    // A window 20 dB below the loudest is gated out, one just above the
    // relative gate is kept (0.021 is 19.6 dB below 0.2, 0.019 is 20.4 dB).
    let windows = [0.2, 0.019, 0.021];
    let total_sum_sq = windows.iter().map(|r| r * r).sum::<f64>() * 4800.0;
    let total_count = windows.len() * 4800;
    let expected = ((0.2f64.powi(2) + 0.021f64.powi(2)) / 2.0).sqrt();
    assert!((gated_rms(&windows, total_sum_sq, total_count) - expected).abs() < 1e-12);
    // Nothing above the absolute floor: fall back to the plain pooled RMS.
    let windows = [0.005, 0.005];
    let total_sum_sq = windows.iter().map(|r| r * r).sum::<f64>() * 4800.0;
    let total_count = windows.len() * 4800;
    assert!((gated_rms(&windows, total_sum_sq, total_count) - 0.005).abs() < 1e-12);
}

#[test]
fn duration_prefers_time_base_then_sample_rate() {
    use symphonia::core::units::TimeBase;

    let mut params = CodecParameters::new();
    params.with_n_frames(96_000);
    assert_eq!(track_duration(&params), None);
    params.with_sample_rate(48_000);
    assert_eq!(track_duration(&params), Some(2.0));
    params.with_time_base(TimeBase::new(1, 24_000));
    assert_eq!(track_duration(&params), Some(4.0));
    params.with_n_frames(0);
    assert_eq!(track_duration(&params), None);
}

#[test]
#[ignore = "set RADIO_TEST_FILE to a local track for a full read-only decode"]
fn local_file() {
    let path = std::env::var_os("RADIO_TEST_FILE").expect("set RADIO_TEST_FILE");
    let mut song = Song::open(Path::new(&path), false, 0.15).unwrap();
    let mut samples = 0;
    let mut peak = 0.0f32;
    while song.refill().unwrap() {
        let n = song.samples().len();
        samples += n;
        for s in song.samples() {
            peak = peak.max(s.abs());
        }
        song.advance(n);
    }
    eprintln!(
        "Decoded {samples} samples, peak {peak:.3}, input {:?}",
        song.spec
    );
    assert!(peak > 0.001 && samples > 0);
}

#[test]
#[ignore = "set RADIO_TEST_FILE to an audio file longer than 10 seconds"]
fn long_track_rewind() {
    let path = std::env::var_os("RADIO_TEST_FILE").expect("set RADIO_TEST_FILE");
    let mut song = Song::open(Path::new(&path), false, 0.15).unwrap();
    song.change_speed(10.0, 0);
    for _ in 0..90 {
        assert!(song.refill().unwrap());
        song.advance(song.samples().len());
    }
    assert_eq!(song.progress(0).elapsed, 9.6);
    song.change_speed(-6.0, 0);
    let mut frames = 0;
    while song.refill().unwrap() {
        frames += song.samples().len() / 2;
        song.advance(song.samples().len());
    }
    assert_eq!(frames, 76800);
    assert_eq!(song.progress(0).elapsed, 0.);
    song.change_speed(1.0, 0);
    assert!(song.refill().unwrap());
    assert_eq!(song.samples().len(), 1024);
}
