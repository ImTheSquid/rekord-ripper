//! Sample-accurate pure-Rust DJ deck audio engine for Windows.
//!
//! Port of `macos/app/Sources/RekordRipper/AudioDeckController.swift` using
//! `symphonia` (decoding), `rubato` (resampling), `rtrb` (lock-free audio ring
//! buffer), and `cpal` (WASAPI shared-mode output).
//!
//! Track playback, phase-locked woodblock metronome synthesis, and the
//! critically-damped physical vinyl/CDJ scrub servo all run inside one unified
//! real-time audio callback, guaranteeing sample-exact synchronization.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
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
/// softer 1180 Hz click on beats 2..N).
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
}

impl MetronomeSynth {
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
        }
    }

    pub fn reset_trigger(&mut self) {
        self.last_triggered_index = -1;
        self.click_samples_remaining = 0;
    }

    /// Synthesize `count` mono click samples for the track interval `[start_sec, start_sec + count / sr)`.
    pub fn render_block(&mut self, start_sec: f64, is_playing: bool, out: &mut [f32]) {
        if !is_playing {
            self.click_samples_remaining = 0;
            out.fill(0.0);
            return;
        }
        let count = out.len();
        let sr = self.sample_rate.max(1.0);
        let dt = 1.0 / sr;
        let end_sec = start_sec + (count as f64) * dt;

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

        if n < 2
            || (!self.is_scrubbing
                && self.vel.abs() <= 1.0
                && self.dc_prev_out.abs() <= 1e-4)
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
            pos = target_pos - if leap_err > 0.0 { keep_offset } else { -keep_offset };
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

/// Shared real-time audio engine state touched by the WASAPI callback.
struct RealtimeState {
    is_playing: bool,
    volume: f32,
    output_sample_rate: f64,
    /// Current playback track time in seconds, advanced sample-by-sample.
    track_pos_sec: f64,
    duration_sec: f64,
    eof_reached: bool,
    metronome: MetronomeSynth,
    scrub: ScrubServo,
    /// Interleaved stereo `f32` ring buffer consumer fed by the decoder thread.
    consumer: Option<rtrb::Consumer<f32>>,
    /// Scratch mono buffers reused across audio callbacks (zero allocations).
    metro_buf: Vec<f32>,
    scrub_buf: Vec<f32>,
}

enum DecodeCmd {
    Load {
        path: PathBuf,
        start_sec: f64,
        output_sr: u32,
        producer: rtrb::Producer<f32>,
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
            return (None, 48_000, Some("No audio output device found.".into()), rt);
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
        let sr = default_cfg.sample_rate().0;
        let channels = default_cfg.channels() as usize;
        let config = cpal::StreamConfig {
            channels: default_cfg.channels(),
            sample_rate: default_cfg.sample_rate(),
            buffer_size: cpal::BufferSize::Default,
        };

        let rt = Arc::new(Mutex::new(Self::default_rt(sr as f64)));
        let rt_cb = Arc::clone(&rt);
        let clock_cb = display_clock;

        let stream_res = device.build_output_stream(
            &config,
            move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                let hw_latency_sec = info
                    .timestamp()
                    .playback
                    .duration_since(&info.timestamp().callback)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0)
                    .clamp(0.0, 0.5);
                audio_callback(data, channels, hw_latency_sec, &rt_cb, &clock_cb);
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
            metro_buf: Vec::with_capacity(4096),
            scrub_buf: Vec::with_capacity(4096),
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
            self.rt.lock().unwrap_or_else(|e| e.into_inner()).duration_sec = probed_dur;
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
                    if cancel.load(Ordering::Acquire) || load_gen_ref.load(Ordering::Acquire) != generation {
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
        {
            let mut rt = self.rt.lock().unwrap_or_else(|e| e.into_inner());
            rt.track_pos_sec = clamped;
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
        self.start_playback_at(start);
    }

    pub fn pause(&mut self) {
        if !self.is_playing {
            return;
        }
        let pos = self.playhead_sec();
        self.is_playing = false;
        self.is_cue_previewing = false;
        self.load_gen.fetch_add(1, Ordering::AcqRel);
        let _ = self.decode_tx.send(DecodeCmd::Stop);
        {
            let mut rt = self.rt.lock().unwrap_or_else(|e| e.into_inner());
            rt.is_playing = false;
            rt.track_pos_sec = pos;
            rt.consumer = None;
            rt.metronome.reset_trigger();
        }
        self.display_clock.update(|st| {
            st.is_playing = false;
            st.playhead_sec = pos;
            st.smooth_origin_host = None;
        });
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
            {
                let mut rt = self.rt.lock().unwrap_or_else(|e| e.into_inner());
                rt.track_pos_sec = clamped;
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
        // ~1.5 seconds of stereo float32 ring buffer at output sample rate.
        let cap_samples = (self.output_sr as usize) * 2 * 3 / 2;
        let (producer, consumer) = rtrb::RingBuffer::<f32>::new(cap_samples.max(8192));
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
    hw_latency_sec: f64,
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
    if rt.scrub_buf.len() < frames {
        rt.scrub_buf.resize(frames, 0.0);
    }

    let start_sec = rt.track_pos_sec;
    let is_playing = rt.is_playing;
    let has_audio_ready =
        is_playing && rt.consumer.as_ref().is_some_and(|c| c.slots() >= 2);
    let sr = rt.output_sample_rate.max(1.0);
    let duck = if rt.metronome.enabled {
        1.0 - 0.28 * rt.metronome.volume
    } else {
        1.0
    };
    let track_gain = rt.volume * duck;

    // Synthesize metronome + scrub in reusable scratch buffers (zero heap allocs).
    let (metro_ptr, scrub_ptr) = {
        let mut metro = std::mem::take(&mut rt.metro_buf);
        let mut scrub = std::mem::take(&mut rt.scrub_buf);
        rt.metronome
            .render_block(start_sec, has_audio_ready, &mut metro[..frames]);
        rt.scrub.render_block(&mut scrub[..frames]);
        rt.metro_buf = metro;
        rt.scrub_buf = scrub;
        (rt.metro_buf.as_ptr(), rt.scrub_buf.as_ptr())
    };

    let mut advanced_frames = 0usize;
    let mut hit_eof = false;

    for f in 0..frames {
        let (mut l, mut r) = (0.0f32, 0.0f32);
        if is_playing {
            if let Some(cons) = rt.consumer.as_mut() {
                if let (Ok(sl), Ok(sr_samp)) = (cons.pop(), cons.pop()) {
                    l = sl * track_gain;
                    r = sr_samp * track_gain;
                    advanced_frames += 1;
                } else if cons.is_abandoned() {
                    hit_eof = true;
                }
            }
        }
        // SAFETY: `metro_buf` and `scrub_buf` are owned by `rt` and have length >= `frames`.
        let m = unsafe { *metro_ptr.add(f) };
        let s = unsafe { *scrub_ptr.add(f) };
        let out_l = (l + m + s).clamp(-1.0, 1.0);
        let out_r = (r + m + s).clamp(-1.0, 1.0);

        let base = f * channels;
        out[base] = out_l;
        if channels >= 2 {
            out[base + 1] = out_r;
            for ch in 2..channels {
                out[base + ch] = 0.5 * (out_l + out_r);
            }
        }
    }

    if is_playing {
        if advanced_frames > 0 {
            rt.track_pos_sec = (start_sec + (advanced_frames as f64) / sr)
                .min(rt.duration_sec.max(start_sec + 1.0));
            // Anchor the visual playhead to what is actually leaving the speakers right now
            // (`start_sec - hw_latency_sec`), compensating for WASAPI / Bluetooth / DAC latency.
            let audible_pos = (start_sec - hw_latency_sec).max(0.0);
            let now = Instant::now();
            clock.update(|st| {
                if !st.is_playing {
                    return;
                }
                if let Some(prev) = st.smooth_origin_host {
                    let predicted = st.smooth_origin_track_sec + prev.elapsed().as_secs_f64();
                    let err = audible_pos - predicted;
                    if err.abs() > 0.08 {
                        st.smooth_origin_host = Some(now);
                        st.smooth_origin_track_sec = audible_pos;
                    } else {
                        st.smooth_origin_track_sec += err * 0.015;
                    }
                } else {
                    st.smooth_origin_host = Some(now);
                    st.smooth_origin_track_sec = audible_pos;
                }
                st.playhead_sec = audible_pos;
            });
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
    Ok((format, decoder, track_id, sample_rate, channels, duration_sec))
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
        let buf = sample_buf.get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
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

        let Ok((mut format, mut decoder, track_id, header_sr, _in_ch, _dur)) =
            open_symphonia(&path)
        else {
            continue;
        };
        let time_base = format
            .tracks()
            .iter()
            .find(|t| t.id == track_id)
            .and_then(|t| t.codec_params.time_base);

        if start_sec > 0.01 {
            let secs = start_sec.trunc() as u64;
            let frac = start_sec.fract();
            let _ = format.seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: Time::new(secs, frac),
                    track_id: Some(track_id),
                },
            );
            decoder.reset();
        }

        let mut resampler: Option<FftFixedInOut<f32>> = None;
        let mut resampler_init = false;
        let mut skip_rs_out_frames = 0usize;
        let mut skip_in_frames = 0usize;
        let mut synced_first_packet = false;
        let mut in_left: Vec<f32> = Vec::new();
        let mut in_right: Vec<f32> = Vec::new();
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
                    let pkt_sec = if let Some(tb) = time_base {
                        let t = tb.calc_time(pkt_ts);
                        t.seconds as f64 + t.frac
                    } else {
                        pkt_ts as f64 / (actual_sr.max(1) as f64)
                    };
                    if start_sec > pkt_sec {
                        skip_in_frames = ((start_sec - pkt_sec) * actual_sr as f64).round() as usize;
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

            if let Some(rs) = resampler.as_mut() {
                for f in start_frame..n_frames {
                    let l = samples[f * ch];
                    let r = if ch >= 2 { samples[f * ch + 1] } else { l };
                    in_left.push(l);
                    in_right.push(r);
                }
                let needed = rs.input_frames_next();
                while in_left.len() >= needed {
                    let chunk_l: Vec<f32> = in_left.drain(..needed).collect();
                    let chunk_r: Vec<f32> = in_right.drain(..needed).collect();
                    if let Ok(out_ch) = rs.process(&[chunk_l, chunk_r], None) {
                        let trim = skip_rs_out_frames.min(out_ch[0].len());
                        skip_rs_out_frames -= trim;
                        if trim < out_ch[0].len()
                            && !push_stereo(
                                &mut producer,
                                &out_ch[0][trim..],
                                &out_ch[1][trim..],
                                generation,
                                &load_gen,
                                &rx,
                                &mut active,
                            )
                        {
                            break 'decode;
                        }
                    }
                }
            } else {
                let rem = n_frames - start_frame;
                let mut left = Vec::with_capacity(rem);
                let mut right = Vec::with_capacity(rem);
                for f in start_frame..n_frames {
                    let l = samples[f * ch];
                    let r = if ch >= 2 { samples[f * ch + 1] } else { l };
                    left.push(l);
                    right.push(r);
                }
                if !push_stereo(
                    &mut producer,
                    &left,
                    &right,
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

fn push_stereo(
    producer: &mut rtrb::Producer<f32>,
    left: &[f32],
    right: &[f32],
    generation: u64,
    load_gen: &AtomicU64,
    rx: &std::sync::mpsc::Receiver<DecodeCmd>,
    active: &mut Option<DecodeCmd>,
) -> bool {
    let mut i = 0usize;
    let n = left.len().min(right.len());
    while i < n {
        if load_gen.load(Ordering::Acquire) != generation {
            return false;
        }
        if let Ok(next_cmd) = rx.try_recv() {
            *active = Some(next_cmd);
            return false;
        }
        let avail_frames = producer.slots() / 2;
        if avail_frames == 0 {
            thread::sleep(Duration::from_millis(4));
            continue;
        }
        let take = avail_frames.min(n - i);
        for k in 0..take {
            let _ = producer.push(left[i + k]);
            let _ = producer.push(right[i + k]);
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
}
