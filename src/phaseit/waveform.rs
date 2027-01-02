//! 3-band RGB waveform loader and pure-Rust fallback extractor for the Beat Grid Deck.
//!
//! Fast path (< 2 ms): reads Pioneer Rekordbox's existing `PWV7`/`PWV6` 3-band
//! waveforms from `ANLZ0000.2EX` (or `PWV5`/`PWV4` from `ANLZ0000.EXT`).
//! Fallback (~150–300 ms): decodes the audio in pure Rust and computes a 150 FPS
//! 3-band (low 20–250 Hz, mid 250–2500 Hz, high 2500–11000 Hz) RGB waveform.

use std::f64::consts::PI;
use std::path::Path;

use anyhow::{Result, bail};
use rustfft::{FftPlanner, num_complex::Complex};

use crate::anlz::AnlzFile;
use crate::phaseit::audio::{SAMPLE_RATE, decode_to_mono_22k};

pub const DETAIL_FPS: f32 = 150.0;
pub const OVERVIEW_COLS: usize = 4096;

/// Auto-gain and peak values matching Rekordbox's `djmdMixerParam` table,
/// where each IEEE-754 `f32` is stored split across high/low `u16` columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MixerGain {
    pub gain_high: i64,
    pub gain_low: i64,
    pub peak_high: i64,
    pub peak_low: i64,
}

impl MixerGain {
    fn split_f32(v: f32) -> (i64, i64) {
        let bits = v.to_bits();
        (((bits >> 16) & 0xffff) as i64, (bits & 0xffff) as i64)
    }

    pub fn from_linear(gain: f32, peak: f32) -> Self {
        let (gain_high, gain_low) = Self::split_f32(gain);
        let (peak_high, peak_low) = Self::split_f32(peak);
        Self {
            gain_high,
            gain_low,
            peak_high,
            peak_low,
        }
    }
}

/// Compute Rekordbox-compatible auto-gain and peak amplitude from decoded mono PCM.
pub fn compute_mixer_gain_from_mono(mono: &[f32]) -> MixerGain {
    if mono.is_empty() {
        return MixerGain::from_linear(1.0, 1.0);
    }
    let peak = mono
        .iter()
        .fold(0.0f32, |acc, &x| acc.max(x.abs()))
        .clamp(1e-6, 1.0);
    // Gate out silence (>45 dB below peak) before measuring active RMS, targeting
    // -14 dBFS RMS to stay in Rekordbox's typical auto-gain range (~0.4..2.0).
    let thresh = peak * 10.0f32.powf(-45.0 / 20.0);
    let mut sq_sum = 0.0f64;
    let mut active = 0usize;
    for &x in mono {
        if x.abs() >= thresh {
            sq_sum += (x as f64) * (x as f64);
            active += 1;
        }
    }
    let rms = if active > 0 {
        (sq_sum / active as f64).sqrt()
    } else {
        peak as f64
    };
    let target_rms = 10.0f64.powf(-14.0 / 20.0);
    let gain = (target_rms / rms.max(1e-6)).clamp(0.125, 4.0) as f32;
    MixerGain::from_linear(gain, peak)
}

/// 3-band RGB waveform data ready for SwiftUI/CoreGraphics rendering.
#[derive(Debug, Clone)]
pub struct Waveform3Band {
    /// Detail column rate in columns per second (typically 150.0).
    pub fps: f32,
    /// Track duration in seconds.
    pub duration_sec: f64,
    /// Interleaved `[low, mid, high]` bytes (`0..=255`), length = `3 * detail_cols`.
    pub detail: Vec<u8>,
    /// Interleaved `[low, mid, high]` bytes (`0..=255`), length = `3 * overview_cols`.
    pub overview: Vec<u8>,
}

/// Load a 3-band RGB waveform from Rekordbox's existing ANLZ files when
/// available, or compute one from the audio file in pure Rust.
pub fn load_or_compute_waveform(
    anlz_dat_path: Option<&Path>,
    audio_path: Option<&Path>,
    length_secs: Option<i64>,
) -> Result<Waveform3Band> {
    // 1. Fast path: sibling ANLZ0000.2EX (PWV7 + PWV6) or ANLZ0000.EXT (PWV5 + PWV4).
    if let Some(dat) = anlz_dat_path {
        let two_ex = dat.with_extension("2EX");
        if two_ex.exists()
            && let Ok(anlz) = AnlzFile::open(&two_ex)
            && let Some((fps, detail)) = anlz.pwv7_detail_3band()
            && !detail.is_empty()
        {
            let cols = detail.len() / 3;
            let dur = (cols as f64 / fps as f64).max(length_secs.unwrap_or(0) as f64);
            let overview = downsample_overview(&detail, OVERVIEW_COLS);
            return Ok(Waveform3Band {
                fps,
                duration_sec: dur,
                detail,
                overview,
            });
        }

        let ext = dat.with_extension("EXT");
        if ext.exists()
            && let Ok(anlz) = AnlzFile::open(&ext)
            && let Some((fps, detail)) = anlz.pwv5_detail_color()
            && !detail.is_empty()
        {
            let cols = detail.len() / 3;
            let dur = (cols as f64 / fps as f64).max(length_secs.unwrap_or(0) as f64);
            let overview = downsample_overview(&detail, OVERVIEW_COLS);
            return Ok(Waveform3Band {
                fps,
                duration_sec: dur,
                detail,
                overview,
            });
        }
    }

    // 2. Fallback: decode audio and compute 150 FPS 3-band FFT waveform.
    let Some(audio) = audio_path else {
        bail!("no ANLZ waveform and no local audio file available");
    };
    let mono = decode_to_mono_22k(audio)?;
    Ok(compute_waveform_from_mono(&mono))
}

/// Compute a 150 FPS 3-band RGB waveform directly from 22,050 Hz mono PCM.
pub fn compute_waveform_from_mono(mono: &[f32]) -> Waveform3Band {
    let duration_sec = mono.len() as f64 / SAMPLE_RATE as f64;
    let n_fft = 512usize;
    let hop = 147usize; // 22050 / 147 = exact 150.0 FPS
    let n_frames = if mono.is_empty() {
        0
    } else {
        1 + mono.len() / hop
    };
    if n_frames == 0 {
        return Waveform3Band {
            fps: DETAIL_FPS,
            duration_sec: 0.0,
            detail: Vec::new(),
            overview: Vec::new(),
        };
    }

    let window: Vec<f32> = (0..n_fft)
        .map(|i| (0.5 * (1.0 - (2.0 * PI * i as f64 / n_fft as f64).cos())) as f32)
        .collect();
    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(n_fft);
    let mut buf = vec![Complex::new(0.0f32, 0.0f32); n_fft];

    let hz_per_bin = SAMPLE_RATE as f32 / n_fft as f32; // ~43.07 Hz
    let low_end = ((250.0 / hz_per_bin).round() as usize).clamp(1, n_fft / 2);
    let mid_end = ((2500.0 / hz_per_bin).round() as usize).clamp(low_end + 1, n_fft / 2);
    let high_end = n_fft / 2;

    let mut raw_l = vec![0.0f32; n_frames];
    let mut raw_m = vec![0.0f32; n_frames];
    let mut raw_h = vec![0.0f32; n_frames];
    let mut peak_l = 1e-6f32;
    let mut peak_m = 1e-6f32;
    let mut peak_h = 1e-6f32;

    let half = n_fft / 2;
    for f in 0..n_frames {
        let center = f * hop;
        for j in 0..n_fft {
            let idx = (center + j).saturating_sub(half);
            let s = if center + j >= half && idx < mono.len() {
                mono[idx]
            } else {
                0.0
            };
            buf[j] = Complex::new(s * window[j], 0.0);
        }
        fft.process(&mut buf);

        let band_rms = |range: std::ops::Range<usize>, b: &[Complex<f32>]| -> f32 {
            let mut sum = 0.0f32;
            let count = range.len().max(1) as f32;
            for c in &b[range] {
                sum += c.re * c.re + c.im * c.im;
            }
            (sum / count).sqrt()
        };

        let l = band_rms(1..low_end, &buf);
        let m = band_rms(low_end..mid_end, &buf);
        let h = band_rms(mid_end..high_end, &buf);
        raw_l[f] = l;
        raw_m[f] = m;
        raw_h[f] = h;
        peak_l = peak_l.max(l);
        peak_m = peak_m.max(m);
        peak_h = peak_h.max(h);
    }

    // Perceptual gamma compression so quiet details stay readable without clipping drops.
    let encode = |v: f32, peak: f32| -> u8 {
        let norm = (v / peak).clamp(0.0, 1.0);
        (norm.powf(0.58) * 255.0).round().clamp(0.0, 255.0) as u8
    };

    let mut detail = Vec::with_capacity(n_frames * 3);
    for f in 0..n_frames {
        detail.push(encode(raw_l[f], peak_l));
        detail.push(encode(raw_m[f], peak_m));
        detail.push(encode(raw_h[f], peak_h));
    }
    let overview = downsample_overview(&detail, OVERVIEW_COLS);

    Waveform3Band {
        fps: DETAIL_FPS,
        duration_sec,
        detail,
        overview,
    }
}

/// Max-pool an interleaved 3-band detail buffer down to `target_cols` overview columns.
pub fn downsample_overview(detail: &[u8], target_cols: usize) -> Vec<u8> {
    let cols = detail.len() / 3;
    if cols == 0 || target_cols == 0 {
        return Vec::new();
    }
    if cols <= target_cols {
        return detail.to_vec();
    }
    let mut out = Vec::with_capacity(target_cols * 3);
    for i in 0..target_cols {
        let start = (i * cols) / target_cols;
        let end = (((i + 1) * cols) / target_cols).max(start + 1).min(cols);
        let (mut l, mut m, mut h) = (0u8, 0u8, 0u8);
        for c in start..end {
            let off = c * 3;
            l = l.max(detail[off]);
            m = m.max(detail[off + 1]);
            h = h.max(detail[off + 2]);
        }
        out.push(l);
        out.push(m);
        out.push(h);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_3band_waveform_from_synthetic_audio() {
        // 2 seconds: low 80 Hz bass + high 4000 Hz hi-hat
        let n = SAMPLE_RATE * 2;
        let mono: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE as f32;
                0.5 * (2.0 * std::f32::consts::PI * 80.0 * t).sin()
                    + 0.2 * (2.0 * std::f32::consts::PI * 4000.0 * t).sin()
            })
            .collect();
        let wf = compute_waveform_from_mono(&mono);
        assert_eq!(wf.fps, 150.0);
        assert!((wf.duration_sec - 2.0).abs() < 1e-3);
        let cols = wf.detail.len() / 3;
        assert!((295..=305).contains(&cols), "got {cols} cols");
        assert!(wf.detail[30 * 3] > 180, "expected strong low band");
        assert!(wf.detail[30 * 3 + 2] > 150, "expected strong high band");
        assert!(wf.overview.len() <= OVERVIEW_COLS * 3);
    }

    #[test]
    fn computes_rekordbox_mixer_gain_u16_pairs() {
        // Exact 1.0f32 peak encodes as 0x3F80_0000 -> (16256, 0), matching Rekordbox.
        let unit = MixerGain::from_linear(1.0, 1.0);
        assert_eq!((unit.peak_high, unit.peak_low), (16256, 0));

        let n = SAMPLE_RATE;
        let mono: Vec<f32> = (0..n)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / SAMPLE_RATE as f32).sin())
            .collect();
        let mp = compute_mixer_gain_from_mono(&mono);
        let peak = f32::from_bits(((mp.peak_high as u32) << 16) | (mp.peak_low as u32));
        assert!((peak - 1.0).abs() < 1e-3, "expected ~1.0 peak, got {peak}");
        let gain = f32::from_bits(((mp.gain_high as u32) << 16) | (mp.gain_low as u32));
        assert!(
            (0.25..=0.35).contains(&gain),
            "expected ~0.28 gain for 0 dBFS sine targeting -14 dBFS, got {gain}"
        );
    }
}
