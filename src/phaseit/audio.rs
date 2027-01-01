//! Pure-Rust audio decoding (`symphonia`), resampling (`rubato`), loudness
//! normalization, and exact 2-channel 50 FPS Slaney log-mel spectrogram extraction
//! matching `PhaseIt/src/phaseit/data/features.py` (parity r = 0.9997 vs librosa).

use std::f64::consts::PI;
use std::fs::File;
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use rubato::{FftFixedIn, Resampler};
use rustfft::{FftPlanner, num_complex::Complex};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

pub const SAMPLE_RATE: usize = 22050;
pub const FPS: usize = 50;
pub const HOP_LENGTH: usize = 441; // exact 50 FPS (20.0 ms hop)
pub const N_MELS: usize = 128;
pub const N_FFT_HARM: usize = 2048;
pub const N_FFT_PERC: usize = 256;
pub const FMIN_HZ: f64 = 30.0;
pub const FMAX_HZ: f64 = 11000.0;
pub const TARGET_RMS_DB: f64 = -14.0;

/// Extracted dual-resolution 50 FPS log-mel spectrogram in C-contiguous
/// `(1, 2, 128, n_frames)` layout ready for PhaseIt ONNX inference.
#[derive(Debug, Clone)]
pub struct MelSpectrogram {
    /// Flat float32 buffer of length `2 * N_MELS * n_frames`.
    pub data: Vec<f32>,
    /// Number of 50 FPS time frames (`T`).
    pub n_frames: usize,
    /// Decoded audio duration in seconds.
    pub duration_sec: f64,
}

struct MelBasisCache {
    harm_fb: Vec<Vec<(usize, f32)>>,
    perc_fb: Vec<Vec<(usize, f32)>>,
    hann_harm: Vec<f32>,
    hann_perc: Vec<f32>,
}

static MEL_CACHE: OnceLock<MelBasisCache> = OnceLock::new();

fn mel_cache() -> &'static MelBasisCache {
    MEL_CACHE.get_or_init(|| MelBasisCache {
        harm_fb: build_slaney_mel_filterbank(SAMPLE_RATE, N_FFT_HARM, N_MELS, FMIN_HZ, FMAX_HZ),
        perc_fb: build_slaney_mel_filterbank(SAMPLE_RATE, N_FFT_PERC, N_MELS, FMIN_HZ, FMAX_HZ),
        hann_harm: periodic_hann(N_FFT_HARM),
        hann_perc: periodic_hann(N_FFT_PERC),
    })
}

/// Periodic Hann window matching `scipy.signal.get_window('hann', n_fft, fftbins=True)`.
fn periodic_hann(n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| (0.5 * (1.0 - (2.0 * PI * i as f64 / n as f64).cos())) as f32)
        .collect()
}

/// Slaney Hz -> Mel conversion identical to `librosa.hz_to_mel(..., htk=False)`.
fn hz_to_mel_slaney(f: f64) -> f64 {
    let f_min = 0.0;
    let f_sp = 200.0 / 3.0;
    let min_log_hz = 1000.0;
    let min_log_mel = (min_log_hz - f_min) / f_sp;
    let logstep = (6.4f64).ln() / 27.0;
    if f >= min_log_hz {
        min_log_mel + (f / min_log_hz).ln() / logstep
    } else {
        (f - f_min) / f_sp
    }
}

/// Slaney Mel -> Hz conversion identical to `librosa.mel_to_hz(..., htk=False)`.
fn mel_to_hz_slaney(m: f64) -> f64 {
    let f_min = 0.0;
    let f_sp = 200.0 / 3.0;
    let min_log_hz = 1000.0;
    let min_log_mel = (min_log_hz - f_min) / f_sp;
    let logstep = (6.4f64).ln() / 27.0;
    if m >= min_log_mel {
        min_log_hz * (logstep * (m - min_log_mel)).exp()
    } else {
        f_min + f_sp * m
    }
}

/// Sparse Slaney-normalized triangular mel filterbank matching `librosa.filters.mel`.
fn build_slaney_mel_filterbank(
    sr: usize,
    n_fft: usize,
    n_mels: usize,
    fmin: f64,
    fmax: f64,
) -> Vec<Vec<(usize, f32)>> {
    let n_bins = n_fft / 2 + 1;
    let fft_freqs: Vec<f64> = (0..n_bins)
        .map(|k| k as f64 * (sr as f64) / (n_fft as f64))
        .collect();

    let mel_min = hz_to_mel_slaney(fmin);
    let mel_max = hz_to_mel_slaney(fmax);
    let mel_pts: Vec<f64> = (0..(n_mels + 2))
        .map(|i| mel_to_hz_slaney(mel_min + (mel_max - mel_min) * i as f64 / (n_mels + 1) as f64))
        .collect();

    let mut bank = Vec::with_capacity(n_mels);
    for m in 0..n_mels {
        let f_left = mel_pts[m];
        let f_center = mel_pts[m + 1];
        let f_right = mel_pts[m + 2];
        let enorm = 2.0 / (f_right - f_left);
        let mut weights = Vec::new();
        for (k, &f) in fft_freqs.iter().enumerate() {
            let lower = (f - f_left) / (f_center - f_left);
            let upper = (f_right - f) / (f_right - f_center);
            let w = lower.min(upper).max(0.0) * enorm;
            if w > 0.0 {
                weights.push((k, w as f32));
            }
        }
        bank.push(weights);
    }
    bank
}

/// Decode any supported audio file in pure Rust to mono `f32` at `22,050 Hz`.
pub fn decode_to_mono_22k(path: &Path) -> Result<Vec<f32>> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .with_context(|| format!("probe audio {}", path.display()))?;

    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow!("no audio stream in {}", path.display()))?;
    let track_id = track.id;
    let src_sr = track
        .codec_params
        .sample_rate
        .ok_or_else(|| anyhow!("unknown sample rate in {}", path.display()))?
        as usize;
    // Trim codec priming samples (e.g. LAME/Xing MP3 encoder delay) so timestamps match ffmpeg.
    let delay_samples = track.codec_params.delay.unwrap_or(0) as usize;
    let padding_samples = track.codec_params.padding.unwrap_or(0) as usize;

    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .with_context(|| format!("init decoder for {}", path.display()))?;

    let mut mono = Vec::<f32>::new();
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(e) => {
                if !mono.is_empty() {
                    break;
                }
                return Err(anyhow!("decode packet error: {e}"));
            }
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::IoError(_)) => break,
            Err(e) => return Err(anyhow!("decode error: {e}")),
        };
        let spec = *decoded.spec();
        let channels = spec.channels.count().max(1);
        let frames = decoded.frames();
        let need_len = frames * channels;

        let buf = match &mut sample_buf {
            Some(b) if b.capacity() >= need_len => b,
            slot => {
                *slot = Some(SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
                slot.as_mut().unwrap()
            }
        };
        buf.copy_interleaved_ref(decoded);
        let samples = buf.samples();
        mono.reserve(frames);
        if channels == 1 {
            mono.extend_from_slice(&samples[..frames]);
        } else {
            let inv = 1.0 / channels as f32;
            for chunk in samples[..need_len].chunks_exact(channels) {
                let sum: f32 = chunk.iter().copied().sum();
                mono.push(sum * inv);
            }
        }
    }

    if mono.is_empty() {
        bail!("decoded 0 samples from {}", path.display());
    }
    if delay_samples > 0 && delay_samples < mono.len() {
        mono.drain(..delay_samples);
    }
    if padding_samples > 0 && padding_samples < mono.len() {
        let new_len = mono.len() - padding_samples;
        mono.truncate(new_len);
    }
    if src_sr == SAMPLE_RATE {
        return Ok(mono);
    }

    resample_mono(&mono, src_sr, SAMPLE_RATE)
}

fn resample_mono(input: &[f32], src_sr: usize, dst_sr: usize) -> Result<Vec<f32>> {
    let chunk_size = 4096usize;
    let mut resampler = FftFixedIn::<f32>::new(src_sr, dst_sr, chunk_size, 2, 1)?;
    let expected_out = ((input.len() as f64) * (dst_sr as f64) / (src_sr as f64)).round() as usize;
    let mut out = Vec::with_capacity(expected_out + 2048);

    let mut pos = 0usize;
    while pos < input.len() {
        let end = (pos + chunk_size).min(input.len());
        let mut frame = vec![0.0f32; chunk_size];
        frame[..end - pos].copy_from_slice(&input[pos..end]);
        let waves = resampler.process(&[frame], None)?;
        out.extend_from_slice(&waves[0]);
        pos += chunk_size;
    }
    // Trim rubato's fixed FFT delay so timestamps stay aligned to t=0.
    let delay = resampler.output_delay();
    if delay < out.len() {
        let end = (delay + expected_out).min(out.len());
        Ok(out[delay..end].to_vec())
    } else {
        Ok(out)
    }
}

/// Active-region `-14 dB` RMS normalization identical to `features.py::normalize_waveform`.
pub fn normalize_waveform(audio: &[f32]) -> Vec<f32> {
    if audio.is_empty() {
        return Vec::new();
    }
    let peak = audio.iter().fold(0.0f32, |acc, &x| acc.max(x.abs()));
    if peak < 1e-6 {
        return vec![0.0f32; audio.len()];
    }
    let thresh = peak * 10.0f32.powf(-45.0 / 20.0);
    let mut sq_sum = 0.0f64;
    let mut active_cnt = 0usize;
    for &x in audio {
        if x.abs() >= thresh {
            sq_sum += (x as f64) * (x as f64);
            active_cnt += 1;
        }
    }
    let rms = if active_cnt > 0 {
        (sq_sum / active_cnt as f64).sqrt()
    } else {
        peak as f64
    };
    let target_rms = 10.0f64.powf(TARGET_RMS_DB / 20.0);
    let gain = (target_rms / rms.max(1e-6)).min(30.0) as f32;

    audio
        .iter()
        .map(|&x| {
            let y = x * gain;
            let a = y.abs();
            if a > 0.98 {
                y.signum() * (0.98 + 0.02 * ((a - 0.98) / 0.02).tanh())
            } else {
                y
            }
        })
        .collect()
}

/// Reflect-padded STFT magnitude (`power=1.0`, `center=True`) projected through Slaney mel bank.
fn stft_mel_channel(
    signal: &[f32],
    n_fft: usize,
    hop: usize,
    window: &[f32],
    mel_bank: &[Vec<(usize, f32)>],
) -> (Vec<f32>, usize) {
    let pad = n_fft / 2;
    let padded_len = signal.len() + 2 * pad;
    let n_frames = if padded_len >= n_fft {
        1 + (padded_len - n_fft) / hop
    } else {
        1
    };

    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(n_fft);
    let mut buf = vec![Complex::new(0.0f32, 0.0f32); n_fft];
    let n_bins = n_fft / 2 + 1;
    let mut mag = vec![0.0f32; n_bins];
    let n_mels = mel_bank.len();
    let mut out = vec![0.0f32; n_mels * n_frames];

    let sig_len = signal.len() as isize;
    let reflect_idx = |idx: isize| -> usize {
        if sig_len <= 1 {
            return 0;
        }
        let mut i = idx;
        while i < 0 || i >= sig_len {
            if i < 0 {
                i = -i;
            }
            if i >= sig_len {
                i = 2 * sig_len - 2 - i;
            }
        }
        i as usize
    };

    for f in 0..n_frames {
        let start = (f * hop) as isize - pad as isize;
        for j in 0..n_fft {
            let s = signal[reflect_idx(start + j as isize)];
            buf[j] = Complex::new(s * window[j], 0.0);
        }
        fft.process(&mut buf);
        for k in 0..n_bins {
            let c = buf[k];
            mag[k] = (c.re * c.re + c.im * c.im).sqrt();
        }
        for (m, weights) in mel_bank.iter().enumerate() {
            let mut acc = 0.0f32;
            for &(k, w) in weights {
                acc += w * mag[k];
            }
            out[m * n_frames + f] = (1.0 + 1000.0 * acc.max(0.0)).ln();
        }
    }

    (out, n_frames)
}

/// Extract exact 2-channel 50 FPS float32 log-mel spectrogram `(2, 128, T)` from an audio file.
pub fn extract_multires_mel(path: &Path) -> Result<MelSpectrogram> {
    let mono = decode_to_mono_22k(path)?;
    Ok(extract_multires_mel_from_mono(&mono))
}

/// Extract exact 2-channel 50 FPS float32 log-mel spectrogram `(2, 128, T)` from 22,050 Hz mono PCM.
pub fn extract_multires_mel_from_mono(mono: &[f32]) -> MelSpectrogram {
    let duration_sec = mono.len() as f64 / SAMPLE_RATE as f64;
    let mut norm = normalize_waveform(mono);
    if norm.len() < N_FFT_HARM {
        norm.resize(N_FFT_HARM, 0.0);
    }
    let cache = mel_cache();
    let (ch0, t0) = stft_mel_channel(
        &norm,
        N_FFT_HARM,
        HOP_LENGTH,
        &cache.hann_harm,
        &cache.harm_fb,
    );
    let (ch1, t1) = stft_mel_channel(
        &norm,
        N_FFT_PERC,
        HOP_LENGTH,
        &cache.hann_perc,
        &cache.perc_fb,
    );
    let t_min = t0.min(t1);

    let mut data = Vec::with_capacity(2 * N_MELS * t_min);
    for m in 0..N_MELS {
        data.extend_from_slice(&ch0[m * t0..m * t0 + t_min]);
    }
    for m in 0..N_MELS {
        data.extend_from_slice(&ch1[m * t1..m * t1 + t_min]);
    }

    MelSpectrogram {
        data,
        n_frames: t_min,
        duration_sec,
    }
}
