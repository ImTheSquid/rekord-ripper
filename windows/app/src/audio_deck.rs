//! Sample-accurate pure-Rust DJ deck audio engine for Windows.
//!
//! Port of `macos/app/Sources/RekordRipper/AudioDeckController.swift` using
//! `symphonia` (decoding), `rubato` (resampling), `rtrb` (lock-free audio ring
//! buffer), and `cpal` (WASAPI shared-mode output).
//!
//! Track playback, phase-locked woodblock metronome synthesis, and the
//! critically-damped physical vinyl/CDJ scrub servo all run inside one unified
//! real-time audio callback, guaranteeing sample-exact synchronization.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rekord_ripper::phaseit::decoder::DecodedBeat;
use rubato::{FftFixedInOut, Resampler};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

/// Lock-protected playback clock snapshot sampled by off-main-thread D3D11
/// waveform render threads at monitor refresh rate (60–144 Hz).
#[derive(Debug, Clone)]
pub struct DisplayClockState {
    pub is_playing: bool,
    pub duration_sec: f64,
    pub playhead_sec: f64,
    pub cue_sec: f64,
    pub smooth_origin_host: Option<Instant>,
    pub smooth_origin_track_sec: f64,
}

impl Default for DisplayClockState {
    fn default() -> Self {
        Self {
            is_playing: false,
            duration_sec: 0.0,
            playhead_sec: 0.0,
            cue_sec: 0.0,
            smooth_origin_host: None,
            smooth_origin_track_sec: 0.0,
        }
    }
}

/// Shared lock-free-friendly clock handle handed to D3D11 render threads.
#[derive(Clone, Default)]
pub struct DisplayClock {
    inner: Arc<Mutex<DisplayClockState>>,
}

impl DisplayClock {
    pub fn playhead_sec(&self) -> f64 {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !st.is_playing {
            return st.playhead_sec;
        }
        let Some(origin) = st.smooth_origin_host else {
            return st.playhead_sec;
        };
        let pos = st.smooth_origin_track_sec + origin.elapsed().as_secs_f64();
        pos.clamp(0.0, st.duration_sec.max(0.0))
    }

    pub fn cue_sec(&self) -> f64 {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).cue_sec
    }

    pub fn is_playing(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_playing
    }

    fn update(&self, f: impl FnOnce(&mut DisplayClockState)) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut st);
    }
}

/// Phase-locked synthesized woodblock metronome (accented 1950 Hz click on Bar 1,
/// softer 1180 Hz click on beats 2..N) with a sidechain ducking compressor
/// envelope so clicks cut cleanly through loud masters without permanently
/// attenuating the track between beats.
#[derive(Debug, Clone)]
pub struct MetronomeSynth {
    pub enabled: bool,
    pub volume: f32,
    pub sample_rate: f64,
    pub beats: Vec<(f64, bool)>,
    pub last_triggered_index: isize,
    click_phase: f64,
    click_freq: f64,
    click_samples_remaining: usize,
    click_total_samples: usize,
    click_gain: f32,
    /// Sidechain ducker gain multiplier applied to the track audio `(0.0, 1.0]`.
    duck_gain: f32,
    /// Target track gain while the ducker hold window is active.
    duck_target: f32,
    /// Remaining samples to hold the ducker compressed before releasing.
    duck_hold_samples: usize,
}

/// Transparent soft-knee bus limiter: bit-exact linear up to `0.90`, then a
/// C¹-continuous `tanh` knee approaching `0.995` so track + click sums never
/// hard-clip.
#[inline]
fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.90;
    const HEADROOM: f32 = 0.095;
    let ax = x.abs();
    if ax <= KNEE {
        x
    } else {
        let over = (ax - KNEE) / HEADROOM;
        x.signum() * (KNEE + HEADROOM * over.tanh())
    }
}

impl MetronomeSynth {
    const DUCK_ATTACK_SEC: f64 = 0.0008;
    const DUCK_RELEASE_SEC: f64 = 0.055;
    const DUCK_HOLD_DOWNBEAT_SEC: f64 = 0.026;
    const DUCK_HOLD_BEAT_SEC: f64 = 0.020;

    pub fn new(sample_rate: f64) -> Self {
        Self {
            enabled: false,
            volume: 0.85,
            sample_rate: sample_rate.max(1.0),
            beats: Vec::new(),
            last_triggered_index: -1,
            click_phase: 0.0,
            click_freq: 1180.0,
            click_samples_remaining: 0,
            click_total_samples: 1,
            click_gain: 0.0,
            duck_gain: 1.0,
            duck_target: 1.0,
            duck_hold_samples: 0,
        }
    }

    pub fn reset_trigger(&mut self) {
        self.last_triggered_index = -1;
        self.click_samples_remaining = 0;
        self.duck_hold_samples = 0;
        self.duck_gain = 1.0;
        self.duck_target = 1.0;
    }

    /// Synthesize `count` mono click samples for the track interval `[start_sec, start_sec + count / sr)`.
    #[allow(dead_code)]
    pub fn render_block(&mut self, start_sec: f64, is_playing: bool, out: &mut [f32]) {
        self.render_block_with_duck(start_sec, is_playing, out, None);
    }

    /// Synthesize `count` mono click samples and optional per-sample track
    /// sidechain ducking gain multipliers (`(0.0, 1.0]`).
    pub fn render_block_with_duck(
        &mut self,
        start_sec: f64,
        is_playing: bool,
        out: &mut [f32],
        mut duck_out: Option<&mut [f32]>,
    ) {
        if !is_playing {
            self.click_samples_remaining = 0;
            self.duck_hold_samples = 0;
            self.duck_gain = 1.0;
            self.duck_target = 1.0;
            out.fill(0.0);
            if let Some(d) = duck_out.as_deref_mut() {
                d.fill(1.0);
            }
            return;
        }
        let count = out.len();
        let sr = self.sample_rate.max(1.0);
        let dt = 1.0 / sr;
        let end_sec = start_sec + (count as f64) * dt;
        let attack_coeff = (1.0 - (-1.0 / (Self::DUCK_ATTACK_SEC * sr).max(1.0)).exp()) as f32;
        let release_coeff = (1.0 - (-1.0 / (Self::DUCK_RELEASE_SEC * sr).max(1.0)).exp()) as f32;

        let mut trigger_idx: Option<usize> = None;
        let mut trigger_downbeat = false;

        if self.enabled && !self.beats.is_empty() && end_sec >= 0.0 {
            let idx = self.beats.partition_point(|&(t, _)| t < start_sec);
            if idx < self.beats.len() && (idx as isize) != self.last_triggered_index {
                let (b_sec, is_downbeat) = self.beats[idx];
                if b_sec < end_sec {
                    let off = ((b_sec - start_sec) * sr).round() as isize;
                    trigger_idx = Some(off.clamp(0, (count.saturating_sub(1)) as isize) as usize);
                    trigger_downbeat = is_downbeat;
                    self.last_triggered_index = idx as isize;
                }
            }
        }

        for (i, sample) in out.iter_mut().enumerate() {
            if trigger_idx == Some(i) {
                self.click_freq = if trigger_downbeat { 1950.0 } else { 1180.0 };
                let dur_sec = if trigger_downbeat { 0.032 } else { 0.024 };
                self.click_total_samples = ((dur_sec * sr) as usize).max(1);
                self.click_samples_remaining = self.click_total_samples;
                self.click_phase = 0.0;
                self.click_gain = self.volume * if trigger_downbeat { 1.55 } else { 1.05 };

                // Sidechain compressor keyed by each beat tick (~6.5 dB normal, ~8.2 dB downbeat at default 0.85 volume).
                let depth =
                    (self.volume * if trigger_downbeat { 0.72 } else { 0.62 }).clamp(0.0, 0.80);
                if depth > 0.001 {
                    let hold_sec = if trigger_downbeat {
                        Self::DUCK_HOLD_DOWNBEAT_SEC
                    } else {
                        Self::DUCK_HOLD_BEAT_SEC
                    };
                    self.duck_target = 1.0 - depth;
                    self.duck_hold_samples = ((hold_sec * sr) as usize).max(1);
                }
            }
            if self.click_samples_remaining > 0 {
                let elapsed = (self.click_total_samples - self.click_samples_remaining) as f64;
                let progress = elapsed / (self.click_total_samples as f64);
                let attack = (elapsed / (0.0008 * sr).max(1.0)).min(1.0);
                let decay = (-6.2 * progress).exp();
                let transient = if elapsed < 0.0018 * sr {
                    0.45 * (3.5 * self.click_phase).sin()
                } else {
                    0.0
                };
                let tone = 0.62 * self.click_phase.sin()
                    + 0.28 * (2.0 * self.click_phase).sin()
                    + 0.14 * (3.0 * self.click_phase).sin()
                    + transient;
                let raw = (tone * attack * decay) as f32 * self.click_gain;
                *sample = raw.tanh() * 0.96;
                self.click_phase += 2.0 * std::f64::consts::PI * self.click_freq * dt;
                self.click_samples_remaining -= 1;
            } else {
                *sample = 0.0;
            }

            if self.enabled && self.duck_hold_samples > 0 {
                self.duck_gain += (self.duck_target - self.duck_gain) * attack_coeff;
                self.duck_hold_samples -= 1;
            } else {
                self.duck_hold_samples = 0;
                if (1.0 - self.duck_gain).abs() > 1e-5 {
                    self.duck_gain += (1.0 - self.duck_gain) * release_coeff;
                } else {
                    self.duck_gain = 1.0;
                }
            }
            if let Some(d) = duck_out.as_deref_mut() {
                if i < d.len() {
                    d[i] = self.duck_gain;
                }
            }
        }
    }
}

/// Critically-damped physical vinyl/CDJ stylus scrub servo (`f_n = 45 Hz`,
/// `zeta = 1.0`) with a 1-pole DC blocker so a stationary stylus outputs 0.0.
#[derive(Debug, Clone)]
pub struct ScrubServo {
    pub samples: Arc<Vec<f32>>,
    pub pcm_sample_rate: f64,
    pub output_sample_rate: f64,
    pub is_scrubbing: bool,
    pub target_sec: f64,
    pub pos: f64,
    pub vel: f64,
    pub dc_prev_in: f32,
    pub dc_prev_out: f32,
    pub volume: f32,
}

impl ScrubServo {
    pub fn new(output_sample_rate: f64) -> Self {
        Self {
            samples: Arc::new(Vec::new()),
            pcm_sample_rate: 22050.0,
            output_sample_rate: output_sample_rate.max(1.0),
            is_scrubbing: false,
            target_sec: 0.0,
            pos: 0.0,
            vel: 0.0,
            dc_prev_in: 0.0,
            dc_prev_out: 0.0,
            volume: 0.9,
        }
    }

    pub fn clear(&mut self) {
        self.is_scrubbing = false;
        self.samples = Arc::new(Vec::new());
        self.pos = 0.0;
        self.vel = 0.0;
        self.dc_prev_in = 0.0;
        self.dc_prev_out = 0.0;
    }

    pub fn render_block(&mut self, out: &mut [f32]) {
        let n = self.samples.len();
        let out_sr = self.output_sample_rate.max(1.0);
        let max_pos = n.saturating_sub(2) as f64;
        let target_pos = (self.target_sec * self.pcm_sample_rate).clamp(0.0, max_pos);

        if n < 2 || (!self.is_scrubbing && self.vel.abs() <= 1.0 && self.dc_prev_out.abs() <= 1e-4)
        {
            out.fill(0.0);
            self.vel = 0.0;
            self.dc_prev_in = 0.0;
            self.dc_prev_out = 0.0;
            return;
        }

        let dt = 1.0 / out_sr;
        let omega = 2.0 * std::f64::consts::PI * 45.0;
        let k = omega * omega;
        let c = 2.0 * omega;
        let max_vel = 16.0 * self.pcm_sample_rate;
        let min_audible_vel = 0.015 * self.pcm_sample_rate;
        let full_gain_vel = 0.14 * self.pcm_sample_rate;
        let dc_r: f32 = 0.992;

        let mut pos = self.pos;
        let mut vel = self.vel;
        let mut dc_in = self.dc_prev_in;
        let mut dc_out = self.dc_prev_out;

        let max_lag = 0.40 * self.pcm_sample_rate;
        let leap_err = target_pos - pos;
        if leap_err.abs() > max_lag {
            let keep_offset = 0.12 * self.pcm_sample_rate;
            pos = target_pos
                - if leap_err > 0.0 {
                    keep_offset
                } else {
                    -keep_offset
                };
            pos = pos.clamp(0.0, max_pos);
        }

        let buf = self.samples.as_slice();
        for sample in out.iter_mut() {
            let err = target_pos - pos;
            let acc = k * err - c * vel;
            vel = (vel + acc * dt).clamp(-max_vel, max_vel);
            pos += vel * dt;
            if pos < 0.0 {
                pos = 0.0;
                vel = 0.0;
            } else if pos > max_pos {
                pos = max_pos;
                vel = 0.0;
            }

            let speed = vel.abs();
            let gain = if speed <= min_audible_vel {
                0.0
            } else if speed >= full_gain_vel {
                self.volume
            } else {
                let t = ((speed - min_audible_vel) / (full_gain_vel - min_audible_vel)) as f32;
                self.volume * t
            };

            let idx = (pos as usize).min(n - 2);
            let frac = (pos - idx as f64) as f32;
            let raw = (buf[idx] + (buf[idx + 1] - buf[idx]) * frac) * gain;
            let y = raw - dc_in + dc_r * dc_out;
            dc_in = raw;
            dc_out = y;
            *sample = y;
        }

        self.pos = pos;
        self.vel = vel;
        self.dc_prev_in = dc_in;
        self.dc_prev_out = dc_out;
    }
}

/// Single stereo audio frame stamped with its exact decoded track timestamp.
///
/// Carrying `t_sec` alongside every PCM frame through the lock-free ring buffer
/// guarantees zero L/R split-pop races and zero dead-reckoning drift between the
/// audio hitting WASAPI, the woodblock metronome, and the visual playhead.
#[derive(Clone, Copy, Default)]
struct StereoFrame {
    l: f32,
    r: f32,
    t_sec: f64,
}

#[derive(Clone, Copy)]
struct AudioCbDiag {
    cb_idx: u64,
    cb_frames: usize,
    popped_frames: usize,
    slots_before: usize,
    cpal_ts_delta_ms: f64,
    first_t: f64,
    clock_t: f64,
    err_ms: f64,
}

fn diag_log_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("TEMP").map(PathBuf::from))?;
    Some(base.join("rekord-ripper").join("audio-diag.log"))
}

pub(crate) fn write_diag_line(line: &str) {
    static START: OnceLock<Instant> = OnceLock::new();
    static INIT: OnceLock<Option<PathBuf>> = OnceLock::new();
    let Some(path) = INIT.get_or_init(|| {
        if std::env::var_os("REKORD_RIPPER_AUDIO_DEBUG").is_none() {
            return None;
        }
        let p = diag_log_path()?;
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = File::create(&p);
        Some(p)
    }) else {
        return;
    };
    let elapsed = START.get_or_init(Instant::now).elapsed().as_secs_f64();
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "[+{elapsed:8.3}s] {line}");
    }
}

/// Shared real-time audio engine state touched by the WASAPI callback.
struct RealtimeState {
    is_playing: bool,
    volume: f32,
    output_sample_rate: f64,
    /// Current playback track time in seconds, tracked directly from decoded `StereoFrame.t_sec`.
    track_pos_sec: f64,
    duration_sec: f64,
    eof_reached: bool,
    metronome: MetronomeSynth,
    scrub: ScrubServo,
    /// Timestamped stereo frame ring buffer consumer fed by the decoder thread.
    consumer: Option<rtrb::Consumer<StereoFrame>>,
    /// Scratch buffers reused across audio callbacks (zero allocations).
    frame_buf: Vec<StereoFrame>,
    metro_buf: Vec<f32>,
    duck_buf: Vec<f32>,
    scrub_buf: Vec<f32>,
    diag_cb_count: u64,
    diag_tx: Option<std::sync::mpsc::SyncSender<AudioCbDiag>>,
}

enum DecodeCmd {
    Load {
        path: PathBuf,
        start_sec: f64,
        output_sr: u32,
        producer: rtrb::Producer<StereoFrame>,
        generation: u64,
    },
    Stop,
}

/// Complete deck controller owning WASAPI playback, `symphonia` decoding,
/// metronome, vinyl scrub synthesis, and CDJ `CUE` state machine.
pub struct AudioDeck {
    display_clock: DisplayClock,
    rt: Arc<Mutex<RealtimeState>>,
    _stream: Option<cpal::Stream>,
    output_sr: u32,
    decode_tx: std::sync::mpsc::Sender<DecodeCmd>,
    _decode_thread: JoinHandle<()>,
    scrub_cancel: Arc<AtomicBool>,
    load_gen: Arc<AtomicU64>,
    loaded_path: Option<PathBuf>,
    duration_sec: f64,
    is_playing: bool,
    is_cue_previewing: bool,
    is_scrubbing: bool,
    was_playing_before_scrub: bool,
    audio_error: Option<String>,
    scrub_listeners: Vec<Arc<dyn Fn() + Send + Sync>>,
}

impl AudioDeck {
    pub fn new() -> Self {
        let display_clock = DisplayClock::default();
        let (stream, output_sr, audio_error, rt) = Self::init_audio_output(display_clock.clone());
        let (decode_tx, decode_rx) = std::sync::mpsc::channel::<DecodeCmd>();
        let load_gen = Arc::new(AtomicU64::new(0));
        let gen_for_thread = Arc::clone(&load_gen);
        let rt_for_thread = Arc::clone(&rt);
        let clock_for_thread = display_clock.clone();
        let decode_thread = thread::Builder::new()
            .name("rekord-ripper-audio-decode".into())
            .spawn(move || decoder_loop(decode_rx, gen_for_thread, rt_for_thread, clock_for_thread))
            .expect("spawn audio decoder thread");

        Self {
            display_clock,
            rt,
            _stream: stream,
            output_sr,
            decode_tx,
            _decode_thread: decode_thread,
            scrub_cancel: Arc::new(AtomicBool::new(false)),
            load_gen,
            loaded_path: None,
            duration_sec: 0.0,
            is_playing: false,
            is_cue_previewing: false,
            is_scrubbing: false,
            was_playing_before_scrub: false,
            audio_error,
            scrub_listeners: Vec::new(),
        }
    }

    fn init_audio_output(
        display_clock: DisplayClock,
    ) -> (
        Option<cpal::Stream>,
        u32,
        Option<String>,
        Arc<Mutex<RealtimeState>>,
    ) {
        let host = cpal::default_host();
        let Some(device) = host.default_output_device() else {
            let rt = Arc::new(Mutex::new(Self::default_rt(48_000.0)));
            return (
                None,
                48_000,
                Some("No audio output device found.".into()),
                rt,
            );
        };
        let default_cfg = match device.default_output_config() {
            Ok(c) => c,
            Err(e) => {
                let rt = Arc::new(Mutex::new(Self::default_rt(48_000.0)));
                return (
                    None,
                    48_000,
                    Some(format!("Audio device configuration failed: {e}")),
                    rt,
                );
            }
        };
        let (diag_tx, diag_rx) = std::sync::mpsc::sync_channel::<AudioCbDiag>(32);
        let _ = thread::Builder::new()
            .name("rekord-ripper-audio-diag".into())
            .spawn(move || {
                while let Ok(d) = diag_rx.recv() {
                    write_diag_line(&format!(
                        "cb #{}: frames={} popped={} rtrb_slots={} cpal_ts_delta={:.1}ms frame_t={:.4}s clock_t={:.4}s err={:+.1}ms",
                        d.cb_idx,
                        d.cb_frames,
                        d.popped_frames,
                        d.slots_before,
                        d.cpal_ts_delta_ms,
                        d.first_t,
                        d.clock_t,
                        d.err_ms
                    ));
                }
            });

        let sr = default_cfg.sample_rate().0;
        let channels = default_cfg.channels() as usize;
        write_diag_line(&format!(
            "stream init: device={:?} sr={}Hz channels={} format={:?}",
            device.name().unwrap_or_else(|_| "unknown".into()),
            sr,
            channels,
            default_cfg.sample_format()
        ));
        let config = cpal::StreamConfig {
            channels: default_cfg.channels(),
            sample_rate: default_cfg.sample_rate(),
            buffer_size: cpal::BufferSize::Default,
        };

        let mut rt_state = Self::default_rt(sr as f64);
        rt_state.diag_tx = Some(diag_tx);
        let rt = Arc::new(Mutex::new(rt_state));
        let rt_cb = Arc::clone(&rt);
        let clock_cb = display_clock;

        let stream_res = device.build_output_stream(
            &config,
            move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                // Note: in `cpal 0.15` WASAPI, `playback - callback` is `frames_available / sr`
                // (free ring buffer space, NOT queued hardware delay). Record for diagnostics only;
                // never subtract it from the playhead!
                let cpal_ts_delta_ms = info
                    .timestamp()
                    .playback
                    .duration_since(&info.timestamp().callback)
                    .map(|d| d.as_secs_f64() * 1000.0)
                    .unwrap_or(0.0);
                audio_callback(data, channels, cpal_ts_delta_ms, &rt_cb, &clock_cb);
            },
            |err| {
                eprintln!("WASAPI audio stream error: {err}");
            },
            None,
        );

        match stream_res {
            Ok(stream) => {
                if let Err(e) = stream.play() {
                    return (
                        None,
                        sr,
                        Some(format!("Failed to start audio stream: {e}")),
                        rt,
                    );
                }
                (Some(stream), sr, None, rt)
            }
            Err(e) => (
                None,
                sr,
                Some(format!("Failed to open audio stream: {e}")),
                rt,
            ),
        }
    }

    fn default_rt(sr: f64) -> RealtimeState {
        RealtimeState {
            is_playing: false,
            volume: 0.9,
            output_sample_rate: sr,
            track_pos_sec: 0.0,
            duration_sec: 0.0,
            eof_reached: false,
            metronome: MetronomeSynth::new(sr),
            scrub: ScrubServo::new(sr),
            consumer: None,
            frame_buf: Vec::with_capacity(4096),
            metro_buf: Vec::with_capacity(4096),
            duck_buf: Vec::with_capacity(4096),
            scrub_buf: Vec::with_capacity(4096),
            diag_cb_count: 0,
            diag_tx: None,
        }
    }

    pub fn display_clock(&self) -> DisplayClock {
        self.display_clock.clone()
    }

    pub fn add_scrub_listener(&mut self, listener: Arc<dyn Fn() + Send + Sync>) {
        self.scrub_listeners.push(listener);
    }

    fn notify_scrub_listeners(&self) {
        for f in &self.scrub_listeners {
            f();
        }
    }

    pub fn is_playing(&self) -> bool {
        self.is_playing && self.display_clock.is_playing()
    }

    #[allow(dead_code)]
    pub fn is_cue_previewing(&self) -> bool {
        self.is_cue_previewing
    }

    pub fn playhead_sec(&self) -> f64 {
        self.display_clock.playhead_sec()
    }

    pub fn duration_sec(&self) -> f64 {
        self.duration_sec
    }

    #[allow(dead_code)]
    pub fn cue_sec(&self) -> f64 {
        self.display_clock.cue_sec()
    }

    #[allow(dead_code)]
    pub fn audio_error(&self) -> Option<&str> {
        self.audio_error.as_deref()
    }

    #[allow(dead_code)]
    pub fn set_volume(&mut self, volume: f32) {
        let v = volume.clamp(0.0, 1.0);
        let mut rt = self.rt.lock().unwrap_or_else(|e| e.into_inner());
        rt.volume = v;
        rt.scrub.volume = v;
    }

    pub fn set_metronome_enabled(&mut self, enabled: bool) {
        let mut rt = self.rt.lock().unwrap_or_else(|e| e.into_inner());
        rt.metronome.enabled = enabled;
        rt.metronome.last_triggered_index = -1;
    }

    pub fn set_metronome_volume(&mut self, volume: f32) {
        let mut rt = self.rt.lock().unwrap_or_else(|e| e.into_inner());
        rt.metronome.volume = volume.clamp(0.0, 1.0);
    }

    pub fn update_beats(&mut self, beats: &[DecodedBeat]) {
        let mapped: Vec<(f64, bool)> = beats
            .iter()
            .map(|b| (b.time_sec, b.beat_number == 1))
            .collect();
        let mut rt = self.rt.lock().unwrap_or_else(|e| e.into_inner());
        rt.metronome.beats = mapped;
        rt.metronome.last_triggered_index = -1;
    }

    pub fn load(&mut self, path: Option<&Path>, duration_hint: f64) {
        if self.loaded_path.as_deref() == path && path.is_some() {
            if self.duration_sec <= 0.0 {
                self.duration_sec = duration_hint;
            }
            return;
        }
        self.stop();
        self.scrub_cancel.store(true, Ordering::Release);
        let generation = self.load_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.decode_tx.send(DecodeCmd::Stop);

        self.loaded_path = path.map(Path::to_path_buf);
        self.duration_sec = duration_hint.max(0.0);
        self.audio_error = None;

        {
            let mut rt = self.rt.lock().unwrap_or_else(|e| e.into_inner());
            rt.is_playing = false;
            rt.track_pos_sec = 0.0;
            rt.duration_sec = self.duration_sec;
            rt.eof_reached = false;
            rt.consumer = None;
            rt.metronome.reset_trigger();
            rt.scrub.clear();
        }
        self.display_clock.update(|st| {
            st.is_playing = false;
            st.duration_sec = self.duration_sec;
            st.playhead_sec = 0.0;
            st.cue_sec = 0.0;
            st.smooth_origin_host = None;
            st.smooth_origin_track_sec = 0.0;
        });
        self.notify_scrub_listeners();

        let Some(path) = path else { return };
        if !path.is_file() {
            self.audio_error = Some("Audio file not found on disk.".into());
            return;
        }

        if let Ok(probed_dur) = probe_duration(path)
            && probed_dur > 0.0
        {
            self.duration_sec = probed_dur;
            self.rt
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .duration_sec = probed_dur;
            self.display_clock.update(|st| st.duration_sec = probed_dur);
        }

        // Background decode of compact ~22–24 kHz mono scrub PCM.
        let cancel = Arc::new(AtomicBool::new(false));
        self.scrub_cancel = Arc::clone(&cancel);
        let rt_ref = Arc::clone(&self.rt);
        let load_gen_ref = Arc::clone(&self.load_gen);
        let clock_ref = self.display_clock.clone();
        let path_owned = path.to_path_buf();
        let _ = thread::Builder::new()
            .name("rekord-ripper-scrub-decode".into())
            .spawn(move || {
                if let Ok((pcm, eff_sr)) = decode_scrub_mono(&path_owned, &cancel) {
                    if cancel.load(Ordering::Acquire)
                        || load_gen_ref.load(Ordering::Acquire) != generation
                    {
                        return;
                    }
                    let cur_sec = clock_ref.playhead_sec();
                    let mut rt = rt_ref.lock().unwrap_or_else(|e| e.into_inner());
                    let max_pos = pcm.len().saturating_sub(2) as f64;
                    rt.scrub.pcm_sample_rate = eff_sr;
                    rt.scrub.pos = (cur_sec * eff_sr).clamp(0.0, max_pos);
                    rt.scrub.vel = 0.0;
                    rt.scrub.samples = Arc::new(pcm);
                }
            });
    }

    pub fn begin_scrub(&mut self, sec: f64) {
        let clamped = sec.clamp(0.0, self.duration_sec.max(0.0));
        self.is_scrubbing = true;
        self.was_playing_before_scrub = self.is_playing();
        if self.was_playing_before_scrub {
            self.pause();
        }
        let mut rt = self.rt.lock().unwrap_or_else(|e| e.into_inner());
        let max_pos = rt.scrub.samples.len().saturating_sub(2) as f64;
        rt.scrub.target_sec = clamped;
        rt.scrub.pos = (clamped * rt.scrub.pcm_sample_rate).clamp(0.0, max_pos);
        rt.scrub.vel = 0.0;
        rt.scrub.dc_prev_in = 0.0;
        rt.scrub.dc_prev_out = 0.0;
        rt.scrub.is_scrubbing = true;
    }

    pub fn update_scrub(&mut self, sec: f64) {
        let clamped = sec.clamp(0.0, self.duration_sec.max(0.0));
        self.load_gen.fetch_add(1, Ordering::AcqRel);
        let _ = self.decode_tx.send(DecodeCmd::Stop);
        {
            let mut rt = self.rt.lock().unwrap_or_else(|e| e.into_inner());
            rt.track_pos_sec = clamped;
            rt.consumer = None;
            rt.scrub.target_sec = clamped;
            rt.scrub.is_scrubbing = true;
            rt.metronome.reset_trigger();
        }
        self.display_clock.update(|st| {
            st.playhead_sec = clamped;
            st.smooth_origin_host = Some(Instant::now());
            st.smooth_origin_track_sec = clamped;
        });
        self.notify_scrub_listeners();
    }

    pub fn end_scrub(&mut self) {
        if !self.is_scrubbing {
            return;
        }
        self.is_scrubbing = false;
        self.rt
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .scrub
            .is_scrubbing = false;
        let resume = self.was_playing_before_scrub;
        self.was_playing_before_scrub = false;
        if resume {
            self.play();
        }
    }

    pub fn toggle_play(&mut self) {
        // Pioneer CDJ latch: pressing PLAY while holding CUE keeps playing seamlessly.
        if self.is_cue_previewing {
            self.is_cue_previewing = false;
            return;
        }
        if self.is_playing() {
            self.pause();
        } else {
            self.play();
        }
    }

    pub fn play(&mut self) {
        if self.is_cue_previewing {
            self.is_cue_previewing = false;
            return;
        }
        let cur = self.playhead_sec();
        let start = if cur >= self.duration_sec - 0.05 {
            0.0
        } else {
            cur
        };

        // Fast path: if the decoder & ring buffer are already parked hot at `start`
        // from a prior `pause()`, resume in place with zero file reopen / seek / resampler reset.
        let can_resume_hot = {
            let mut rt = self.rt.lock().unwrap_or_else(|e| e.into_inner());
            let ready = !rt.eof_reached
                && rt.consumer.as_ref().is_some_and(|c| c.slots() > 0)
                && (rt.track_pos_sec - start).abs() < 0.025;
            if ready {
                rt.is_playing = true;
                rt.diag_cb_count = 0;
                rt.metronome.reset_trigger();
            }
            ready
        };
        if can_resume_hot {
            self.is_playing = true;
            self.display_clock.update(|st| {
                st.is_playing = true;
                st.playhead_sec = start;
                st.smooth_origin_host = None;
                st.smooth_origin_track_sec = start;
            });
            write_diag_line(&format!("resume-hot: start={start:.4}s"));
            self.notify_scrub_listeners();
            return;
        }

        self.start_playback_at(start);
    }

    pub fn pause(&mut self) {
        if !self.is_playing {
            return;
        }
        self.is_playing = false;
        self.is_cue_previewing = false;
        // Keep the decoder thread & ring buffer parked hot so the next `play()` resumes
        // on the exact next sample with zero file reopen, seek, or resampler teardown.
        let pos = {
            let mut rt = self.rt.lock().unwrap_or_else(|e| e.into_inner());
            rt.is_playing = false;
            rt.metronome.reset_trigger();
            rt.track_pos_sec
        };
        self.display_clock.update(|st| {
            st.is_playing = false;
            st.playhead_sec = pos;
            st.smooth_origin_host = None;
            st.smooth_origin_track_sec = pos;
        });
        write_diag_line(&format!("pause-hot: pos={pos:.4}s"));
        self.notify_scrub_listeners();
    }

    pub fn stop(&mut self) {
        self.is_scrubbing = false;
        self.was_playing_before_scrub = false;
        self.is_cue_previewing = false;
        self.is_playing = false;
        self.load_gen.fetch_add(1, Ordering::AcqRel);
        let _ = self.decode_tx.send(DecodeCmd::Stop);
        {
            let mut rt = self.rt.lock().unwrap_or_else(|e| e.into_inner());
            rt.is_playing = false;
            rt.consumer = None;
            rt.scrub.is_scrubbing = false;
            rt.metronome.reset_trigger();
        }
        self.display_clock.update(|st| {
            st.is_playing = false;
            st.smooth_origin_host = None;
        });
        self.notify_scrub_listeners();
    }

    pub fn seek(&mut self, sec: f64) {
        let clamped = sec.clamp(0.0, self.duration_sec.max(0.0));
        if self.is_playing() {
            self.start_playback_at(clamped);
        } else {
            self.load_gen.fetch_add(1, Ordering::AcqRel);
            let _ = self.decode_tx.send(DecodeCmd::Stop);
            {
                let mut rt = self.rt.lock().unwrap_or_else(|e| e.into_inner());
                rt.track_pos_sec = clamped;
                rt.consumer = None;
                rt.metronome.reset_trigger();
            }
            self.display_clock.update(|st| {
                st.playhead_sec = clamped;
                st.smooth_origin_host = None;
                st.smooth_origin_track_sec = clamped;
            });
            self.notify_scrub_listeners();
        }
    }

    /// Pioneer CDJ CUE press-down:
    /// - Playing → pause and jump back to `cue_sec`.
    /// - Paused away from `cue_sec` → set `cue_sec` to playhead.
    /// - Paused at `cue_sec` → temporary hold-to-play preview.
    pub fn cue_press_down(&mut self) {
        if self.loaded_path.is_none() {
            return;
        }
        if self.is_playing() {
            if self.is_cue_previewing {
                return;
            }
            let cue = self.cue_sec();
            self.pause();
            self.seek(cue);
        } else {
            let ph = self.playhead_sec();
            let cue = self.cue_sec();
            if (ph - cue).abs() > 0.015 {
                self.set_cue(Some(ph));
            } else {
                self.is_cue_previewing = true;
                self.start_playback_at(cue);
            }
        }
    }

    /// Pioneer CDJ CUE release: stops temporary cue preview and snaps back to `cue_sec`.
    pub fn cue_press_up(&mut self) {
        if !self.is_cue_previewing {
            return;
        }
        let cue = self.cue_sec();
        self.is_cue_previewing = false;
        self.pause();
        self.seek(cue);
    }

    pub fn set_cue(&mut self, sec: Option<f64>) {
        let target = sec
            .unwrap_or_else(|| self.playhead_sec())
            .clamp(0.0, self.duration_sec.max(0.0));
        self.display_clock.update(|st| st.cue_sec = target);
        self.notify_scrub_listeners();
    }

    pub fn jump_and_play(&mut self, sec: f64) {
        if self.loaded_path.is_none() {
            return;
        }
        self.is_cue_previewing = false;
        let clamped = sec.clamp(0.0, self.duration_sec.max(0.0));
        self.start_playback_at(clamped);
    }

    fn start_playback_at(&mut self, from_sec: f64) {
        let Some(path) = self.loaded_path.clone() else {
            return;
        };
        let clamped = from_sec.clamp(0.0, (self.duration_sec - 0.01).max(0.0));
        // ~0.25 seconds of timestamped stereo frames at output sample rate.
        let cap_frames = ((self.output_sr as usize) / 4).max(4096);
        let (producer, consumer) = rtrb::RingBuffer::<StereoFrame>::new(cap_frames);
        let generation = self.load_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.decode_tx.send(DecodeCmd::Load {
            path,
            start_sec: clamped,
            output_sr: self.output_sr,
            producer,
            generation,
        });

        {
            let mut rt = self.rt.lock().unwrap_or_else(|e| e.into_inner());
            rt.track_pos_sec = clamped;
            rt.eof_reached = false;
            rt.consumer = Some(consumer);
            rt.is_playing = true;
            rt.diag_cb_count = 0;
            rt.metronome.reset_trigger();
        }
        self.is_playing = true;
        // Wait for the first real audio frame in `audio_callback` before anchoring
        // `smooth_origin_host`, so file-open / seek latency never races the playhead ahead.
        self.display_clock.update(|st| {
            st.is_playing = true;
            st.playhead_sec = clamped;
            st.smooth_origin_host = None;
            st.smooth_origin_track_sec = clamped;
        });
        self.notify_scrub_listeners();
    }
}

impl Default for AudioDeck {
    fn default() -> Self {
        Self::new()
    }
}

fn audio_callback(
    out: &mut [f32],
    channels: usize,
    cpal_ts_delta_ms: f64,
    rt_lock: &Mutex<RealtimeState>,
    clock: &DisplayClock,
) {
    let channels = channels.max(1);
    let frames = out.len() / channels;
    if frames == 0 {
        return;
    }

    let Ok(mut rt) = rt_lock.try_lock() else {
        out.fill(0.0);
        return;
    };

    if rt.metro_buf.len() < frames {
        rt.metro_buf.resize(frames, 0.0);
    }
    if rt.duck_buf.len() < frames {
        rt.duck_buf.resize(frames, 1.0);
    }
    if rt.scrub_buf.len() < frames {
        rt.scrub_buf.resize(frames, 0.0);
    }

    let is_playing = rt.is_playing;
    let sr = rt.output_sample_rate.max(1.0);
    let base_volume = rt.volume;

    // Pop up to `frames` timestamped stereo frames first so metronome + DisplayClock
    // lock directly onto the exact `t_sec` of the audio leaving this callback.
    let mut frame_buf = std::mem::take(&mut rt.frame_buf);
    frame_buf.clear();
    if frame_buf.capacity() < frames {
        frame_buf.reserve(frames - frame_buf.capacity());
    }
    let mut hit_eof = false;
    let mut slots_before = 0usize;
    if is_playing {
        if let Some(cons) = rt.consumer.as_mut() {
            slots_before = cons.slots();
            for _ in 0..frames {
                if let Ok(fr) = cons.pop() {
                    frame_buf.push(fr);
                } else {
                    if cons.is_abandoned() {
                        hit_eof = true;
                    }
                    break;
                }
            }
        }
    }

    let has_audio = is_playing && !frame_buf.is_empty();
    let block_start_sec = if has_audio {
        frame_buf[0].t_sec
    } else {
        rt.track_pos_sec
    };

    // Synthesize metronome + sidechain ducking envelope + scrub in reusable scratch buffers (zero heap allocs).
    let (metro_ptr, duck_ptr, scrub_ptr) = {
        let mut metro = std::mem::take(&mut rt.metro_buf);
        let mut duck = std::mem::take(&mut rt.duck_buf);
        let mut scrub = std::mem::take(&mut rt.scrub_buf);
        rt.metronome.render_block_with_duck(
            block_start_sec,
            has_audio,
            &mut metro[..frames],
            Some(&mut duck[..frames]),
        );
        rt.scrub.render_block(&mut scrub[..frames]);
        rt.metro_buf = metro;
        rt.duck_buf = duck;
        rt.scrub_buf = scrub;
        (
            rt.metro_buf.as_ptr(),
            rt.duck_buf.as_ptr(),
            rt.scrub_buf.as_ptr(),
        )
    };

    let popped = frame_buf.len();
    for f in 0..frames {
        // SAFETY: `metro_buf`, `duck_buf`, and `scrub_buf` are owned by `rt` and have length >= `frames`.
        let m = unsafe { *metro_ptr.add(f) };
        let duck = unsafe { *duck_ptr.add(f) };
        let s = unsafe { *scrub_ptr.add(f) };
        let (l, r) = if f < popped {
            let fr = frame_buf[f];
            let gain = base_volume * duck;
            (fr.l * gain, fr.r * gain)
        } else {
            (0.0, 0.0)
        };
        let out_l = soft_limit(l + m + s);
        let out_r = soft_limit(r + m + s);

        let base = f * channels;
        out[base] = out_l;
        if channels >= 2 {
            out[base + 1] = out_r;
            for ch in 2..channels {
                out[base + ch] = 0.0;
            }
        }
    }

    if is_playing {
        if let Some(last) = frame_buf.last() {
            let block_end_sec = (last.t_sec + 1.0 / sr).min(rt.duration_sec.max(last.t_sec + 1.0));
            rt.track_pos_sec = block_end_sec;

            let now = Instant::now();
            let mut diag_err_ms = 0.0;
            let mut diag_clock_t = block_start_sec;
            clock.update(|st| {
                if !st.is_playing {
                    return;
                }
                if let Some(prev) = st.smooth_origin_host {
                    let predicted = st.smooth_origin_track_sec + prev.elapsed().as_secs_f64();
                    let err = block_start_sec - predicted;
                    diag_err_ms = err * 1000.0;
                    if err.abs() > 0.035 {
                        st.smooth_origin_host = Some(now);
                        st.smooth_origin_track_sec = block_start_sec;
                    } else {
                        st.smooth_origin_track_sec += err * 0.12;
                    }
                    diag_clock_t = st.smooth_origin_track_sec
                        + st.smooth_origin_host
                            .map(|o| o.elapsed().as_secs_f64())
                            .unwrap_or(0.0);
                } else {
                    st.smooth_origin_host = Some(now);
                    st.smooth_origin_track_sec = block_start_sec;
                    diag_clock_t = block_start_sec;
                }
                st.playhead_sec = block_start_sec;
            });

            rt.diag_cb_count += 1;
            let cb_idx = rt.diag_cb_count;
            if cb_idx == 1 || cb_idx == 5 || cb_idx % 200 == 0 {
                if let Some(tx) = rt.diag_tx.as_ref() {
                    let _ = tx.try_send(AudioCbDiag {
                        cb_idx,
                        cb_frames: frames,
                        popped_frames: popped,
                        slots_before,
                        cpal_ts_delta_ms,
                        first_t: block_start_sec,
                        clock_t: diag_clock_t,
                        err_ms: diag_err_ms,
                    });
                }
            }
        }
        if hit_eof {
            rt.is_playing = false;
            rt.eof_reached = true;
            rt.consumer = None;
            let dur = rt.duration_sec;
            clock.update(|st| {
                st.is_playing = false;
                st.playhead_sec = dur;
                st.smooth_origin_host = None;
            });
        }
    }

    rt.frame_buf = frame_buf;
}

fn open_symphonia(
    path: &Path,
) -> Result<(
    Box<dyn symphonia::core::formats::FormatReader>,
    Box<dyn symphonia::core::codecs::Decoder>,
    u32,
    u32,
    usize,
    f64,
)> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions {
                enable_gapless: true,
                ..Default::default()
            },
            &MetadataOptions::default(),
        )
        .with_context(|| format!("probing {}", path.display()))?;
    let format = probed.format;
    let track = format
        .default_track()
        .ok_or_else(|| anyhow!("no default audio track in {}", path.display()))?;
    let track_id = track.id;
    let params = &track.codec_params;
    let sample_rate = params.sample_rate.unwrap_or(44_100);
    let channels = params.channels.map(|c| c.count()).unwrap_or(2).max(1);
    let duration_sec = params
        .n_frames
        .map(|n| n as f64 / sample_rate as f64)
        .unwrap_or(0.0);
    let decoder = symphonia::default::get_codecs()
        .make(params, &DecoderOptions::default())
        .with_context(|| format!("creating decoder for {}", path.display()))?;
    Ok((
        format,
        decoder,
        track_id,
        sample_rate,
        channels,
        duration_sec,
    ))
}

fn probe_duration(path: &Path) -> Result<f64> {
    let (_, _, _, _, _, dur) = open_symphonia(path)?;
    Ok(dur)
}

fn decode_scrub_mono(path: &Path, cancel: &AtomicBool) -> Result<(Vec<f32>, f64)> {
    let (mut format, mut decoder, track_id, sr, channels, dur) = open_symphonia(path)?;
    let stride_step = ((sr as f64 / 24_000.0).floor() as usize).max(1);
    let eff_sr = sr as f64 / stride_step as f64;
    let max_samples = (20.0 * 60.0 * eff_sr) as usize;
    let est = if dur > 0.0 {
        ((dur * eff_sr) as usize).min(max_samples)
    } else {
        0
    };
    let mut mono = Vec::with_capacity(est);
    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    let inv_ch = 1.0 / (channels as f32);

    while !cancel.load(Ordering::Acquire) && mono.len() < max_samples {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(_) => break,
        };
        let spec = *decoded.spec();
        let ch = spec.channels.count().max(1);
        let buf =
            sample_buf.get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
        if buf.capacity() < decoded.frames() * ch {
            *buf = SampleBuffer::new(decoded.capacity() as u64, spec);
        }
        buf.copy_interleaved_ref(decoded);
        let samples = buf.samples();
        let n_frames = samples.len() / ch;
        let mut f = 0usize;
        while f < n_frames && mono.len() < max_samples {
            let mut sum = 0.0f32;
            for c in 0..ch {
                sum += samples[f * ch + c];
            }
            mono.push(sum * inv_ch);
            f += stride_step;
        }
    }
    Ok((mono, eff_sr))
}

fn decoder_loop(
    rx: std::sync::mpsc::Receiver<DecodeCmd>,
    load_gen: Arc<AtomicU64>,
    rt_lock: Arc<Mutex<RealtimeState>>,
    display_clock: DisplayClock,
) {
    let mut active: Option<DecodeCmd> = None;
    loop {
        let cmd = match active.take() {
            Some(c) => c,
            None => match rx.recv() {
                Ok(c) => c,
                Err(_) => return,
            },
        };
        let DecodeCmd::Load {
            path,
            start_sec,
            output_sr,
            mut producer,
            generation,
        } = cmd
        else {
            continue;
        };

        let Ok((mut format, mut decoder, track_id, header_sr, in_ch, probed_dur)) =
            open_symphonia(&path)
        else {
            continue;
        };
        let track_meta = format.tracks().iter().find(|t| t.id == track_id);
        let time_base = track_meta.and_then(|t| t.codec_params.time_base);
        let codec_delay = track_meta.and_then(|t| t.codec_params.delay).unwrap_or(0);

        let seek_info = if start_sec > 0.01 {
            let secs = start_sec.trunc() as u64;
            let frac = start_sec.fract();
            let res = format.seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: Time::new(secs, frac),
                    track_id: Some(track_id),
                },
            );
            decoder.reset();
            match res {
                Ok(s) => format!("ok(req={} act={})", s.required_ts, s.actual_ts),
                Err(e) => format!("err({e})"),
            }
        } else {
            "none(start)".into()
        };

        let mut resampler: Option<FftFixedInOut<f32>> = None;
        let mut resampler_init = false;
        let mut skip_rs_out_frames = 0usize;
        let mut rs_origin_sec: Option<f64> = None;
        let mut rs_in_frames_fed: u64 = 0;
        let mut rs_out_frames_emitted: u64 = 0;
        let mut skip_in_frames = 0usize;
        let mut synced_first_packet = false;
        let mut in_left: Vec<f32> = Vec::new();
        let mut in_right: Vec<f32> = Vec::new();
        let mut out_frames_scratch: Vec<StereoFrame> = Vec::with_capacity(2048);
        let mut sample_buf: Option<SampleBuffer<f32>> = None;

        'decode: while load_gen.load(Ordering::Acquire) == generation {
            if let Ok(next_cmd) = rx.try_recv() {
                active = Some(next_cmd);
                break 'decode;
            }
            let packet = match format.next_packet() {
                Ok(p) => p,
                Err(_) => break 'decode,
            };
            if packet.track_id() != track_id {
                continue;
            }
            let pkt_ts = packet.ts();
            let decoded = match decoder.decode(&packet) {
                Ok(d) => d,
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(_) => break 'decode,
            };
            let spec = *decoded.spec();
            let ch = spec.channels.count().max(1);
            let actual_sr = if spec.rate > 0 { spec.rate } else { header_sr };
            let pkt_sec = if let Some(tb) = time_base {
                let t = tb.calc_time(pkt_ts);
                t.seconds as f64 + t.frac
            } else {
                pkt_ts as f64 / (actual_sr.max(1) as f64)
            };

            if !resampler_init {
                resampler_init = true;
                if actual_sr != output_sr {
                    if let Ok(rs) =
                        FftFixedInOut::<f32>::new(actual_sr as usize, output_sr as usize, 1024, 2)
                    {
                        skip_rs_out_frames = rs.output_delay();
                        resampler = Some(rs);
                    }
                }
            }

            if !synced_first_packet {
                synced_first_packet = true;
                if start_sec > 0.01 {
                    if start_sec > pkt_sec {
                        skip_in_frames =
                            ((start_sec - pkt_sec) * actual_sr as f64).round() as usize;
                    } else if pkt_sec - start_sec > 0.005 {
                        // Coarse seek landed ahead of target; lock playback clock to actual audio.
                        if load_gen.load(Ordering::Acquire) == generation {
                            if let Ok(mut rt) = rt_lock.lock() {
                                rt.track_pos_sec = pkt_sec;
                                rt.metronome.reset_trigger();
                            }
                            display_clock.update(|st| {
                                st.playhead_sec = pkt_sec;
                                st.smooth_origin_track_sec = pkt_sec;
                                st.smooth_origin_host = None;
                            });
                        }
                    }
                }
                write_diag_line(&format!(
                    "load: file={:?} start={:.4}s dur={:.2}s hdr_sr={} actual_sr={} out_sr={} in_ch={} delay={} tb={:?} seek={} first_pkt_ts={} first_pkt_sec={:.4}s skip_in={} rs_delay={}",
                    path.file_name().and_then(|s| s.to_str()).unwrap_or("?"),
                    start_sec,
                    probed_dur,
                    header_sr,
                    actual_sr,
                    output_sr,
                    in_ch,
                    codec_delay,
                    time_base,
                    seek_info,
                    pkt_ts,
                    pkt_sec,
                    skip_in_frames,
                    skip_rs_out_frames
                ));
            }

            let buf = sample_buf
                .get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
            if buf.capacity() < decoded.frames() * ch {
                *buf = SampleBuffer::new(decoded.capacity() as u64, spec);
            }
            buf.copy_interleaved_ref(decoded);
            let samples = buf.samples();
            let n_frames = samples.len() / ch;

            let start_frame = if skip_in_frames > 0 {
                let take = skip_in_frames.min(n_frames);
                skip_in_frames -= take;
                take
            } else {
                0
            };
            if start_frame >= n_frames {
                continue;
            }

            let first_frame_sec = pkt_sec + (start_frame as f64) / (actual_sr.max(1) as f64);

            if let Some(rs) = resampler.as_mut() {
                if let Some(origin) = rs_origin_sec {
                    let expected_in_sec =
                        origin + (rs_in_frames_fed as f64) / (actual_sr.max(1) as f64);
                    let jump = first_frame_sec - expected_in_sec;
                    if jump.abs() > 0.015 {
                        rs_origin_sec = Some(origin + jump);
                    }
                } else {
                    rs_origin_sec = Some(first_frame_sec);
                }

                for f in start_frame..n_frames {
                    let l = samples[f * ch];
                    let r = if ch >= 2 { samples[f * ch + 1] } else { l };
                    in_left.push(l);
                    in_right.push(r);
                }
                rs_in_frames_fed += (n_frames - start_frame) as u64;

                let origin = rs_origin_sec.unwrap_or(first_frame_sec);
                let out_sr_f = output_sr.max(1) as f64;
                let needed = rs.input_frames_next();
                while in_left.len() >= needed {
                    let chunk_l: Vec<f32> = in_left.drain(..needed).collect();
                    let chunk_r: Vec<f32> = in_right.drain(..needed).collect();
                    if let Ok(out_ch) = rs.process(&[chunk_l, chunk_r], None) {
                        let trim = skip_rs_out_frames.min(out_ch[0].len());
                        skip_rs_out_frames -= trim;
                        if trim < out_ch[0].len() {
                            out_frames_scratch.clear();
                            for k in trim..out_ch[0].len() {
                                let t_sec = origin + (rs_out_frames_emitted as f64) / out_sr_f;
                                rs_out_frames_emitted += 1;
                                out_frames_scratch.push(StereoFrame {
                                    l: out_ch[0][k],
                                    r: out_ch[1][k],
                                    t_sec,
                                });
                            }
                            if !push_frames(
                                &mut producer,
                                &out_frames_scratch,
                                generation,
                                &load_gen,
                                &rx,
                                &mut active,
                            ) {
                                break 'decode;
                            }
                        }
                    }
                }
            } else {
                let sr_f = actual_sr.max(1) as f64;
                out_frames_scratch.clear();
                for f in start_frame..n_frames {
                    let l = samples[f * ch];
                    let r = if ch >= 2 { samples[f * ch + 1] } else { l };
                    out_frames_scratch.push(StereoFrame {
                        l,
                        r,
                        t_sec: pkt_sec + (f as f64) / sr_f,
                    });
                }
                if !push_frames(
                    &mut producer,
                    &out_frames_scratch,
                    generation,
                    &load_gen,
                    &rx,
                    &mut active,
                ) {
                    break 'decode;
                }
            }
        }
    }
}

fn push_frames(
    producer: &mut rtrb::Producer<StereoFrame>,
    frames: &[StereoFrame],
    generation: u64,
    load_gen: &AtomicU64,
    rx: &std::sync::mpsc::Receiver<DecodeCmd>,
    active: &mut Option<DecodeCmd>,
) -> bool {
    let mut i = 0usize;
    let n = frames.len();
    while i < n {
        if load_gen.load(Ordering::Acquire) != generation {
            return false;
        }
        if let Ok(next_cmd) = rx.try_recv() {
            *active = Some(next_cmd);
            return false;
        }
        let avail = producer.slots();
        if avail == 0 {
            thread::sleep(Duration::from_millis(4));
            continue;
        }
        let take = avail.min(n - i);
        for k in 0..take {
            let _ = producer.push(frames[i + k]);
        }
        i += take;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metronome_fires_accented_click_on_downbeat_and_stays_silent_when_paused() {
        let mut m = MetronomeSynth::new(48_000.0);
        m.enabled = true;
        m.beats = vec![(0.0, true), (0.5, false)];

        let mut buf = vec![0.0f32; 512];
        m.render_block(0.0, false, &mut buf);
        assert!(buf.iter().all(|&s| s == 0.0), "silent while paused");

        m.render_block(0.0, true, &mut buf);
        let peak = buf.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(peak > 0.3, "expected audible click peak, got {peak}");
    }

    #[test]
    fn metronome_ducker_compresses_on_beat_and_recovers_cleanly() {
        let sr = 48_000.0;
        let mut m = MetronomeSynth::new(sr);
        m.enabled = true;
        m.volume = 0.85;
        m.beats = vec![(0.02, true), (0.50, false)];

        let mut click = vec![0.0f32; 512];
        let mut duck = vec![1.0f32; 512];

        // Before first beat (0.00..0.01s): no ducking yet.
        m.render_block_with_duck(0.0, true, &mut click, Some(&mut duck));
        assert!(duck.iter().all(|&g| (g - 1.0).abs() < 1e-5));

        // Across downbeat at 0.02s: track ducks cleanly without harsh step clicks.
        let mut downbeat_min = 1.0f32;
        let mut max_step = 0.0f32;
        let mut prev = 1.0f32;
        for blk in 1..6 {
            let t = (blk * 512) as f64 / sr;
            m.render_block_with_duck(t, true, &mut click, Some(&mut duck));
            for &g in &duck {
                downbeat_min = downbeat_min.min(g);
                max_step = max_step.max((g - prev).abs());
                prev = g;
            }
        }
        assert!(
            downbeat_min < 0.45 && downbeat_min > 0.30,
            "expected ~8 dB downbeat duck, got min gain {downbeat_min}"
        );
        assert!(
            max_step < 0.05,
            "expected smooth attack/release without step pops, got step {max_step}"
        );

        // Advance ~250 ms after downbeat (before next beat at 0.50s): should recover > 0.97.
        for blk in 6..28 {
            let t = (blk * 512) as f64 / sr;
            m.render_block_with_duck(t, true, &mut click, Some(&mut duck));
        }
        let recovered = *duck.last().unwrap();
        assert!(
            recovered > 0.97,
            "expected smooth recovery before next beat, got {recovered}"
        );

        // Across normal beat at 0.50s: slightly lighter duck than downbeat.
        let mut beat_min = 1.0f32;
        for blk in 46..52 {
            let t = (blk * 512) as f64 / sr;
            m.render_block_with_duck(t, true, &mut click, Some(&mut duck));
            for &g in &duck {
                beat_min = beat_min.min(g);
            }
        }
        assert!(
            beat_min < 0.55 && beat_min > downbeat_min,
            "expected lighter normal-beat duck ({beat_min}) than downbeat ({downbeat_min})"
        );

        // Soft limiter stays linear <= 0.90 and never clips past 1.0.
        assert!((soft_limit(0.85) - 0.85).abs() < 1e-6);
        assert!((soft_limit(-0.85) + 0.85).abs() < 1e-6);
        assert!(soft_limit(10.0) < 1.0 && soft_limit(10.0) > 0.99);
        assert!(soft_limit(-10.0) > -1.0 && soft_limit(-10.0) < -0.99);
    }

    #[test]
    fn scrub_servo_tracks_movement_and_settles_to_silence_when_stationary() {
        let sr = 48_000.0;
        let pcm_sr = 22_050.0;
        let sine: Vec<f32> = (0..44_100)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / (pcm_sr as f32)).sin())
            .collect();
        let mut s = ScrubServo::new(sr);
        s.samples = Arc::new(sine);
        s.pcm_sample_rate = pcm_sr;
        s.is_scrubbing = true;
        s.target_sec = 0.5;
        s.pos = 0.0;

        let mut buf = vec![0.0f32; 512];
        s.render_block(&mut buf);
        let moving_peak = buf.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
        assert!(
            moving_peak > 0.05,
            "expected audible scrub during movement, got {moving_peak}"
        );

        // Hold target still for 1 second; stylus should settle to true silence.
        for _ in 0..100 {
            s.render_block(&mut buf);
        }
        let settled_peak = buf.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
        assert!(
            settled_peak < 1e-3,
            "stationary stylus must output silence, got {settled_peak}"
        );
    }

    #[test]
    fn resampler_impulse_preserves_exact_timestamp() {
        for &(in_sr, out_sr) in &[
            (44_100usize, 48_000usize),
            (44_100, 96_000),
            (48_000, 44_100),
        ] {
            let mut rs = FftFixedInOut::<f32>::new(in_sr, out_sr, 1024, 2).unwrap();
            let mut skip = rs.output_delay();
            let origin_sec = 19.47;
            let impulse_offset_sec = 0.500;
            let impulse_in_idx = (impulse_offset_sec * in_sr as f64).round() as usize;
            let total_in = in_sr; // 1.0 second of input
            let mut in_l = vec![0.0f32; total_in];
            in_l[impulse_in_idx] = 1.0;
            let in_r = in_l.clone();

            let needed = rs.input_frames_next();
            let mut pos = 0usize;
            let mut out_idx = 0u64;
            let mut peak_val = 0.0f32;
            let mut peak_t = 0.0f64;

            while pos + needed <= total_in {
                let out = rs
                    .process(
                        &[
                            in_l[pos..pos + needed].to_vec(),
                            in_r[pos..pos + needed].to_vec(),
                        ],
                        None,
                    )
                    .unwrap();
                pos += needed;
                let trim = skip.min(out[0].len());
                skip -= trim;
                for &v in &out[0][trim..] {
                    let t = origin_sec + (out_idx as f64) / (out_sr as f64);
                    if v.abs() > peak_val {
                        peak_val = v.abs();
                        peak_t = t;
                    }
                    out_idx += 1;
                }
            }
            let expected_t = origin_sec + impulse_offset_sec;
            let err_ms = (peak_t - expected_t).abs() * 1000.0;
            assert!(
                peak_val > 0.5 && err_ms < 2.0,
                "{in_sr}->{out_sr}: peak={peak_val:.3} at {peak_t:.5}s, expected {expected_t:.5}s (err={err_ms:.2}ms)"
            );
        }
    }
}
