//! Elasticity-gated RTS Kalman Phase-Locked Loop (PLL), 27-state Multi-Meter
//! Viterbi HMM & Coherent Phasor Decoder.
//!
//! Faithful 1:1 Rust port of `PhaseIt/src/phaseit/decode/pll_grid.py`.

use std::f64::consts::PI;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::anlz::BeatEntry;
use crate::phaseit::audio::FPS;

pub const MIN_BPM: f64 = 40.0;
pub const MAX_BPM: f64 = 240.0;
pub const METER_CLASSES: [u16; 6] = [2, 3, 4, 5, 6, 7];

/// Grid decoding regime mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DecodeMode {
    /// Automatically choose constant, piecewise-constant (at anchors), or elastic
    /// RTS Kalman PLL per segment based on model coherence and elasticity.
    #[default]
    Auto,
    /// Force a single constant-BPM grid across the entire track.
    Constant,
    /// Force elasticity-gated RTS Kalman PLL tracking across every segment.
    Elastic,
}

impl std::fmt::Display for DecodeMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Constant => f.write_str("constant"),
            Self::Elastic => f.write_str("elastic"),
        }
    }
}

/// Decoded beat entry with exact sub-millisecond timestamp and full meter index.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DecodedBeat {
    /// 1-based position within the bar (`1..=M`, where `1` = downbeat).
    pub beat_number: u16,
    /// Instantaneous tempo in BPM * 100 (e.g. `12800` = 128.00 BPM).
    pub tempo_x100: u16,
    /// Beat timestamp rounded to integer milliseconds (Rekordbox `PQTZ`).
    pub time_ms: u32,
    /// Exact sub-millisecond float seconds.
    pub time_sec: f64,
}

/// Complete decoded beat-grid output for a track.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecodedGrid {
    pub beats: Vec<DecodedBeat>,
    /// `"constant"`, `"piecewise"`, or `"elastic"`.
    pub regime: String,
    pub anchors_sec: Vec<f64>,
    pub segment_regimes: Vec<String>,
    pub median_bpm: f64,
    pub phrase_offset_beats: usize,
    pub dominant_meter: u16,
}

impl DecodedGrid {
    /// Convert to Rekordbox `PQTZ` entries.
    ///
    /// Preserves exact `1..=M` bar numbering for 2/4, 3/4, and 4/4, and clamps
    /// beats `> 4` in 5/4, 6/8, and 7/8 to `4` so Pioneer CDJ / Rekordbox
    /// 4-beat bar counters never index out of bounds while retaining exact red
    /// downbeats (`beat_number == 1`) on every bar boundary.
    pub fn to_pqtz_beats(&self) -> Vec<BeatEntry> {
        self.beats
            .iter()
            .map(|b| BeatEntry {
                beat_number: b.beat_number.clamp(1, 4),
                tempo_x100: b.tempo_x100,
                time_ms: b.time_ms,
            })
            .collect()
    }

    pub fn median_bpm_x100(&self) -> i64 {
        (self.median_bpm * 100.0).round() as i64
    }
}

/// Per-frame model outputs (probabilities already activated from logits).
pub struct PhaseItHeads<'a> {
    /// `[cos, sin]` flat `(2, T)`: `cos = &phase_beat[0..T]`, `sin = &phase_beat[T..2*T]`.
    pub phase_beat: &'a [f32],
    pub phase_bar: &'a [f32],
    pub phase_phrase: &'a [f32],
    pub log_tempo: &'a [f32],
    pub anchor_prob: &'a [f32],
    pub elasticity: &'a [f32],
    pub beat_prob: Option<&'a [f32]>,
    pub downbeat_prob: Option<&'a [f32]>,
    /// Flat `(7, T)` softmax probabilities over `[2, 3, 4, 5, 6, 7, other]`.
    pub meter_prob: Option<&'a [f32]>,
    pub n_frames: usize,
}

#[derive(Debug, Clone, Copy)]
struct C64 {
    re: f64,
    im: f64,
}

impl C64 {
    #[inline]
    fn new(re: f64, im: f64) -> Self {
        Self { re, im }
    }

    #[inline]
    fn from_polar(angle: f64) -> Self {
        let (s, c) = angle.sin_cos();
        Self { re: c, im: s }
    }

    #[inline]
    fn abs(self) -> f64 {
        self.re.hypot(self.im)
    }

    #[inline]
    fn arg(self) -> f64 {
        self.im.atan2(self.re)
    }

    #[inline]
    fn scale(self, s: f64) -> Self {
        Self {
            re: self.re * s,
            im: self.im * s,
        }
    }

    #[inline]
    fn conj(self) -> Self {
        Self {
            re: self.re,
            im: -self.im,
        }
    }

    #[inline]
    fn mul(self, rhs: Self) -> Self {
        Self {
            re: self.re * rhs.re - self.im * rhs.im,
            im: self.re * rhs.im + self.im * rhs.re,
        }
    }

    #[inline]
    fn add(self, rhs: Self) -> Self {
        Self {
            re: self.re + rhs.re,
            im: self.im + rhs.im,
        }
    }
}

#[inline]
fn wrap_cycles(x: f64) -> f64 {
    (x + 0.5).rem_euclid(1.0) - 0.5
}

fn weighted_median(values: &[f64], weights: &[f64]) -> f64 {
    if values.is_empty() {
        return 2.0;
    }
    let mut pairs: Vec<(f64, f64)> = values
        .iter()
        .zip(weights.iter())
        .map(|(&v, &w)| (v, w.max(0.0)))
        .collect();
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let w_sum: f64 = pairs.iter().map(|p| p.1).sum();
    if w_sum < 1e-8 {
        return median_sorted_values(&pairs.iter().map(|p| p.0).collect::<Vec<_>>());
    }
    let target = 0.5 * w_sum;
    let mut acc = 0.0;
    for &(v, w) in &pairs {
        acc += w;
        if acc >= target {
            return v;
        }
    }
    pairs.last().map(|p| p.0).unwrap_or(2.0)
}

fn median_sorted_values(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        0.5 * (sorted[n / 2 - 1] + sorted[n / 2])
    }
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let pos = (p / 100.0) * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    let frac = pos - lo as f64;
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}

/// 1D maximum filter matching `scipy.ndimage.maximum_filter1d(..., mode="nearest")`.
fn maximum_filter1d_nearest(sig: &[f64], size: usize) -> Vec<f64> {
    let n = sig.len();
    if n == 0 || size <= 1 {
        return sig.to_vec();
    }
    // SciPy origin=0 places window at [i - size/2 .. i - size/2 + size - 1]
    let left = (size / 2) as isize;
    let right = size as isize - 1 - left;
    let mut out = vec![0.0f64; n];
    for (i, slot) in out.iter_mut().enumerate() {
        let mut best = f64::NEG_INFINITY;
        for d in -left..=right {
            let idx = (i as isize + d).clamp(0, n as isize - 1) as usize;
            if sig[idx] > best {
                best = sig[idx];
            }
        }
        *slot = best;
    }
    out
}

/// 1D uniform moving average matching `scipy.ndimage.uniform_filter1d(..., mode="nearest")`.
fn uniform_filter1d_nearest(sig: &[f64], size: usize) -> Vec<f64> {
    let n = sig.len();
    if n == 0 || size <= 1 {
        return sig.to_vec();
    }
    let left = (size / 2) as isize;
    let right = size as isize - 1 - left;
    let inv = 1.0 / size as f64;
    let mut out = vec![0.0f64; n];
    for (i, slot) in out.iter_mut().enumerate() {
        let mut sum = 0.0;
        for d in -left..=right {
            let idx = (i as isize + d).clamp(0, n as isize - 1) as usize;
            sum += sig[idx];
        }
        *slot = sum * inv;
    }
    out
}

/// Peak finder matching `scipy.signal.find_peaks(x, height=min_height, distance=min_dist)`.
fn find_peaks(x: &[f32], min_height: f64, min_dist: usize) -> Vec<usize> {
    let n = x.len();
    if n < 3 {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    let mut i = 1usize;
    while i < n - 1 {
        if x[i - 1] < x[i] {
            let mut i_ahead = i + 1;
            while i_ahead < n - 1 && x[i_ahead] == x[i] {
                i_ahead += 1;
            }
            if x[i_ahead] < x[i] {
                let mid = (i + i_ahead - 1) / 2;
                if (x[mid] as f64) >= min_height {
                    candidates.push(mid);
                }
            }
            i = i_ahead;
        } else {
            i += 1;
        }
    }
    if min_dist <= 1 || candidates.len() <= 1 {
        return candidates;
    }

    // SciPy distance pruning: keep tallest peaks first, suppress neighbors within < min_dist.
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|&a, &b| {
        x[candidates[b]]
            .total_cmp(&x[candidates[a]])
            .then_with(|| a.cmp(&b))
    });
    let mut keep = vec![true; candidates.len()];
    for &idx in &order {
        if !keep[idx] {
            continue;
        }
        let pos = candidates[idx];
        let mut j = idx;
        while j > 0 {
            j -= 1;
            if pos - candidates[j] < min_dist {
                keep[j] = false;
            } else {
                break;
            }
        }
        let mut j = idx + 1;
        while j < candidates.len() {
            if candidates[j] - pos < min_dist {
                keep[j] = false;
            } else {
                break;
            }
            j += 1;
        }
    }

    candidates
        .into_iter()
        .zip(keep)
        .filter_map(|(p, k)| k.then_some(p))
        .collect()
}

fn sample_signal_local_max(sig: &[f32], times_sec: &[f64], fps: usize, radius: usize) -> Vec<f64> {
    if times_sec.is_empty() || sig.is_empty() {
        return Vec::new();
    }
    let n = sig.len() as isize;
    let mut out = Vec::with_capacity(times_sec.len());
    for &t in times_sec {
        let c = (t * fps as f64).round() as isize;
        let c_clamped = c.clamp(0, n - 1) as usize;
        let mut best = sig[c_clamped] as f64;
        for d in 1..=(radius as isize) {
            let l = (c - d).clamp(0, n - 1) as usize;
            let r = (c + d).clamp(0, n - 1) as usize;
            best = best.max(sig[l] as f64).max(sig[r] as f64);
        }
        out.push(best);
    }
    out
}

/// Bounded 1D Brent minimization matching `scipy.optimize.minimize_scalar(..., method="bounded")`.
fn brent_minimize_bounded<F: Fn(f64) -> f64>(mut a: f64, mut b: f64, f: F, xatol: f64) -> f64 {
    if a > b {
        std::mem::swap(&mut a, &mut b);
    }
    let cg = 0.5 * (3.0 - 5.0_f64.sqrt()); // ~0.381966
    let mut x = a + cg * (b - a);
    let mut w = x;
    let mut v = x;
    let mut fx = f(x);
    let mut fw = fx;
    let mut fv = fx;
    let mut d: f64 = 0.0;
    let mut e: f64 = 0.0;
    let sqrt_eps = f64::EPSILON.sqrt();

    for _ in 0..500 {
        let xm = 0.5 * (a + b);
        let tol1 = sqrt_eps * x.abs() + xatol / 3.0;
        let tol2 = 2.0 * tol1;
        if (x - xm).abs() <= tol2 - 0.5 * (b - a) {
            break;
        }
        let mut use_golden = true;
        if e.abs() > tol1 {
            let r = (x - w) * (fx - fv);
            let mut q = (x - v) * (fx - fw);
            let mut p = (x - v) * q - (x - w) * r;
            q = 2.0 * (q - r);
            if q > 0.0 {
                p = -p;
            } else {
                q = -q;
            }
            let etemp = e;
            e = d;
            if p.abs() < (0.5 * q * etemp).abs() && p > q * (a - x) && p < q * (b - x) {
                d = p / q;
                let u = x + d;
                if (u - a) < tol2 || (b - u) < tol2 {
                    d = if xm >= x { tol1 } else { -tol1 };
                }
                use_golden = false;
            }
        }
        if use_golden {
            e = if x >= xm { a - x } else { b - x };
            d = cg * e;
        }
        let u = if d.abs() >= tol1 {
            x + d
        } else if d > 0.0 {
            x + tol1
        } else {
            x - tol1
        };
        let fu = f(u);
        if fu <= fx {
            if u >= x {
                a = x;
            } else {
                b = x;
            }
            v = w;
            fv = fw;
            w = x;
            fw = fx;
            x = u;
            fx = fu;
        } else {
            if u < x {
                a = u;
            } else {
                b = u;
            }
            if fu <= fw || w == x {
                v = w;
                fv = fw;
                w = u;
                fw = fu;
            } else if fu <= fv || v == x || v == w {
                v = u;
                fv = fu;
            }
        }
    }
    x
}

fn coherent_phasor_fit(
    times: &[f64],
    u1: &[C64],
    weights: &[f64],
    omega_init: f64,
    bpm_min: f64,
    bpm_max: f64,
) -> (f64, f64, f64, f64) {
    let w_sum: f64 = weights.iter().sum();
    if w_sum < 1e-6 || times.len() < 4 {
        return (omega_init, 0.0, 0.0, 999.0);
    }

    let t0 = times[0];
    let t_rel: Vec<f64> = times.iter().map(|&t| t - t0).collect();
    let w_u1: Vec<C64> = u1
        .iter()
        .zip(weights.iter())
        .map(|(&u, &w)| u.scale(w))
        .collect();

    let lo = (bpm_min / 60.0).max(omega_init * 0.94);
    let hi = (bpm_max / 60.0).min(omega_init * 1.06);

    let dur = (t_rel[t_rel.len() - 1] - t_rel[0]).max(1.0);
    let step = (0.12 / dur).min(0.005);
    let n_grid = ((((hi - lo) / step).ceil() as usize) + 1).clamp(41, 4001);

    let eval_sum = |om: f64| -> C64 {
        let k = -2.0 * PI * om;
        let mut s_re = 0.0;
        let mut s_im = 0.0;
        for (&wu, &tr) in w_u1.iter().zip(t_rel.iter()) {
            let (si, co) = (k * tr).sin_cos();
            s_re += wu.re * co - wu.im * si;
            s_im += wu.re * si + wu.im * co;
        }
        C64::new(s_re, s_im)
    };

    let mut best_r = -1.0;
    let mut best_omega = omega_init;
    for g in 0..n_grid {
        let om = if n_grid > 1 {
            lo + (hi - lo) * (g as f64) / ((n_grid - 1) as f64)
        } else {
            lo
        };
        let r = eval_sum(om).abs() / w_sum;
        if r > best_r {
            best_r = r;
            best_omega = om;
        }
    }

    let fine_half = (2.0 * (hi - lo) / (n_grid - 1).max(1) as f64).max(1e-4);
    let omega_opt = brent_minimize_bounded(
        lo.max(best_omega - fine_half),
        hi.min(best_omega + fine_half),
        |om| -(eval_sum(om).abs() / w_sum),
        1e-7,
    );
    let s_opt = eval_sum(omega_opt);
    let coherence = s_opt.abs() / w_sum;
    let phi0_rel = s_opt.arg() / (2.0 * PI);
    let phi0_abs = (phi0_rel - omega_opt * t0).rem_euclid(1.0);

    let mut err_ms: Vec<f64> = Vec::new();
    for ((&t, &u), &w) in times.iter().zip(u1.iter()).zip(weights.iter()) {
        if w >= 0.35 {
            let pred_cycles = omega_opt * t + phi0_abs;
            let obs_cycles = u.arg() / (2.0 * PI);
            let e = (wrap_cycles(obs_cycles - pred_cycles) / omega_opt).abs() * 1000.0;
            err_ms.push(e);
        }
    }
    let rms_err_ms = if err_ms.len() >= 4 {
        err_ms.sort_by(|a, b| a.total_cmp(b));
        let p95 = percentile_sorted(&err_ms, 95.0);
        let mut sq = 0.0;
        let mut cnt = 0usize;
        for &e in &err_ms {
            if e <= p95 {
                sq += e * e;
                cnt += 1;
            }
        }
        if cnt > 0 {
            (sq / cnt as f64).sqrt()
        } else {
            (err_ms.iter().map(|&e| e * e).sum::<f64>() / err_ms.len() as f64).sqrt()
        }
    } else {
        999.0
    };

    (omega_opt, phi0_abs, coherence, rms_err_ms)
}

fn disambiguate_constant_octave(
    seg_t: &[f64],
    omega_opt: f64,
    phi0_abs: f64,
    beat_prob_full: Option<&[f32]>,
    fps: usize,
    bpm_min: f64,
    bpm_max: f64,
) -> (f64, f64) {
    let Some(bp) = beat_prob_full else {
        return (omega_opt, phi0_abs);
    };
    if seg_t.len() < 2 * fps {
        return (omega_opt, phi0_abs);
    }
    let t_start = seg_t[0];
    let t_end = seg_t[seg_t.len() - 1];
    let k0 = (omega_opt * t_start + phi0_abs - 1e-9).ceil() as i64;
    let k1 = (omega_opt * t_end + phi0_abs + 1e-9).floor() as i64;
    if k1 - k0 < 8 {
        return (omega_opt, phi0_abs);
    }
    let beat_ts: Vec<f64> = (k0..=k1)
        .map(|k| (k as f64 - phi0_abs) / omega_opt)
        .collect();
    let on_scores = sample_signal_local_max(bp, &beat_ts, fps, 1);

    // Check 0.5x (double-time error)
    let half_om = 0.5 * omega_opt;
    if half_om >= bpm_min / 60.0 && on_scores.len() >= 12 {
        let mut even_sum = 0.0;
        let mut even_cnt = 0usize;
        let mut odd_sum = 0.0;
        let mut odd_cnt = 0usize;
        for (idx, &v) in on_scores.iter().enumerate() {
            if idx % 2 == 0 {
                even_sum += v;
                even_cnt += 1;
            } else {
                odd_sum += v;
                odd_cnt += 1;
            }
        }
        let even_m = even_sum / even_cnt.max(1) as f64;
        let odd_m = odd_sum / odd_cnt.max(1) as f64;
        let hi_m = even_m.max(odd_m);
        let lo_m = even_m.min(odd_m);
        if hi_m >= 0.25 && lo_m < 0.25 * hi_m {
            let anchor_t = if even_m >= odd_m {
                beat_ts[0]
            } else {
                beat_ts[1]
            };
            let new_phi0 = (-half_om * anchor_t).rem_euclid(1.0);
            return (half_om, new_phi0);
        }
    }

    // Check 2.0x (half-time error)
    let dbl_om = 2.0 * omega_opt;
    if dbl_om <= bpm_max / 60.0 && beat_ts.len() >= 8 {
        let mid_ts: Vec<f64> = beat_ts[..beat_ts.len() - 1]
            .iter()
            .map(|&t| t + 0.5 / omega_opt)
            .collect();
        let mid_scores = sample_signal_local_max(bp, &mid_ts, fps, 1);
        let on_mean = on_scores.iter().sum::<f64>() / on_scores.len() as f64;
        let mid_mean = mid_scores.iter().sum::<f64>() / mid_scores.len() as f64;
        if (1.0 / dbl_om) >= 0.25 && mid_mean >= 0.30 && mid_mean >= 0.72 * on_mean.max(1e-6) {
            let new_phi0 = (2.0 * phi0_abs).rem_euclid(1.0);
            return (dbl_om, new_phi0);
        }
    }

    (omega_opt, phi0_abs)
}

#[allow(clippy::too_many_arguments)]
fn rts_kalman_pll(
    times: &[f64],
    u1: &[C64],
    weights: &[f64],
    omega_obs: &[f64],
    elasticity: &[f32],
    dt: f64,
    bpm_min: f64,
    bpm_max: f64,
) -> (Vec<f64>, Vec<f64>) {
    let n = times.len();
    let om_min = bpm_min / 60.0;
    let om_max = bpm_max / 60.0;
    let om_init = weighted_median(omega_obs, weights).clamp(om_min, om_max);

    let i0 = weights.iter().position(|&w| w >= 0.3).unwrap_or(0);
    let phi_at_i0 = (u1[i0].arg() / (2.0 * PI)).rem_euclid(1.0);
    let phi_init = phi_at_i0 - om_init * (times[i0] - times[0]);

    let mut x_filt = vec![[0.0f64; 2]; n];
    let mut p_filt = vec![[[0.0f64; 2]; 2]; n];
    let mut x_pred = vec![[0.0f64; 2]; n];
    let mut p_pred = vec![[[0.0f64; 2]; 2]; n];

    let mut x = [phi_init, om_init];
    let mut p = [[0.25, 0.0], [0.0, 0.05]];

    let q_om_min = 2.0e-7;
    let q_om_max = 1.8e-4;

    for k in 0..n {
        if k > 0 {
            x = [x[0] + dt * x[1], x[1].clamp(om_min, om_max)];
            let el = (elasticity[k] as f64).clamp(0.0, 1.0);
            let q_om = q_om_min + (q_om_max - q_om_min) * (0.03 + 0.97 * el * el);
            // F * P * F^T + Q, where F = [[1, dt], [0, 1]]
            let p00 = p[0][0] + dt * (p[1][0] + p[0][1]) + dt * dt * p[1][1] + 1.0e-6;
            let p01 = p[0][1] + dt * p[1][1];
            let p10 = p[1][0] + dt * p[1][1];
            let p11 = p[1][1] + q_om;
            p = [[p00, p01], [p10, p11]];
        }
        x_pred[k] = x;
        p_pred[k] = p;

        let w_k = weights[k];
        if w_k > 0.15 {
            let r_phi = (0.04 / w_k.max(0.15)).powi(2);
            let r_om = (0.12 / w_k.max(0.15)).powi(2);
            let obs_angle = u1[k].arg() / (2.0 * PI);
            let y0 = wrap_cycles(obs_angle - x[0]);
            let y1 = omega_obs[k].clamp(om_min, om_max) - x[1];

            let s00 = p[0][0] + r_phi;
            let s01 = p[0][1];
            let s10 = p[1][0];
            let s11 = p[1][1] + r_om;
            let det = s00 * s11 - s01 * s10;
            if det > 1e-18 {
                let inv_det = 1.0 / det;
                let si00 = s11 * inv_det;
                let si01 = -s01 * inv_det;
                let si10 = -s10 * inv_det;
                let si11 = s00 * inv_det;

                let k00 = p[0][0] * si00 + p[0][1] * si10;
                let k01 = p[0][0] * si01 + p[0][1] * si11;
                let k10 = p[1][0] * si00 + p[1][1] * si10;
                let k11 = p[1][0] * si01 + p[1][1] * si11;

                x[0] += k00 * y0 + k01 * y1;
                x[1] = (x[1] + k10 * y0 + k11 * y1).clamp(om_min, om_max);

                let i00 = 1.0 - k00;
                let i01 = -k01;
                let i10 = -k10;
                let i11 = 1.0 - k11;
                p = [
                    [i00 * p[0][0] + i01 * p[1][0], i00 * p[0][1] + i01 * p[1][1]],
                    [i10 * p[0][0] + i11 * p[1][0], i10 * p[0][1] + i11 * p[1][1]],
                ];
            }
        }

        x_filt[k] = x;
        p_filt[k] = p;
    }

    // Backward RTS smoothing pass
    let mut x_smooth = x_filt.clone();
    for k in (0..n.saturating_sub(1)).rev() {
        let pn = p_pred[k + 1];
        let det = pn[0][0] * pn[1][1] - pn[0][1] * pn[1][0];
        if det > 1e-18 {
            let inv_det = 1.0 / det;
            let in00 = pn[1][1] * inv_det;
            let in01 = -pn[0][1] * inv_det;
            let in10 = -pn[1][0] * inv_det;
            let in11 = pn[0][0] * inv_det;

            // PF * F^T, where F^T = [[1, 0], [dt, 1]]
            let pf = p_filt[k];
            let a00 = pf[0][0] + dt * pf[0][1];
            let a01 = pf[0][1];
            let a10 = pf[1][0] + dt * pf[1][1];
            let a11 = pf[1][1];

            let g00 = a00 * in00 + a01 * in10;
            let g01 = a00 * in01 + a01 * in11;
            let g10 = a10 * in00 + a11 * in10;
            let g11 = a10 * in01 + a11 * in11;

            let d0 = x_smooth[k + 1][0] - x_pred[k + 1][0];
            let d1 = x_smooth[k + 1][1] - x_pred[k + 1][1];
            x_smooth[k][0] = x_filt[k][0] + g00 * d0 + g01 * d1;
            x_smooth[k][1] = (x_filt[k][1] + g10 * d0 + g11 * d1).clamp(om_min, om_max);
        }
    }

    let phis = x_smooth.iter().map(|v| v[0]).collect();
    let oms = x_smooth.iter().map(|v| v[1]).collect();
    (phis, oms)
}

fn interp_1d(x: f64, xp: &[f64], fp: &[f64]) -> f64 {
    debug_assert_eq!(xp.len(), fp.len());
    if xp.is_empty() {
        return 0.0;
    }
    if x <= xp[0] {
        return fp[0];
    }
    let last = xp.len() - 1;
    if x >= xp[last] {
        return fp[last];
    }
    // Binary search for first index with xp[idx] >= x
    let mut lo = 0usize;
    let mut hi = last;
    while lo < hi {
        let mid = (lo + hi) / 2;
        if xp[mid] < x {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let i1 = lo;
    let i0 = i1.saturating_sub(1);
    let dx = xp[i1] - xp[i0];
    if dx.abs() < 1e-12 {
        fp[i1]
    } else {
        let t = (x - xp[i0]) / dx;
        fp[i0] * (1.0 - t) + fp[i1] * t
    }
}

fn extract_integer_crossings(times: &[f64], phi: &[f64], omega: &[f64]) -> (Vec<f64>, Vec<f64>) {
    if times.len() < 2 {
        return (Vec::new(), Vec::new());
    }
    let mut phi_mono = Vec::with_capacity(phi.len());
    let mut cur = f64::NEG_INFINITY;
    for &p in phi {
        if p > cur {
            cur = p;
        }
        phi_mono.push(cur);
    }
    let k_start = (phi_mono[0] - 1e-9).ceil() as i64;
    let k_end = (phi_mono[phi_mono.len() - 1] + 1e-9).floor() as i64;
    if k_end < k_start {
        return (Vec::new(), Vec::new());
    }
    let mut beat_times = Vec::with_capacity((k_end - k_start + 1) as usize);
    let mut beat_omegas = Vec::with_capacity((k_end - k_start + 1) as usize);
    for k in k_start..=k_end {
        let bt = interp_1d(k as f64, &phi_mono, times);
        let bo = interp_1d(bt, times, omega);
        beat_times.push(bt);
        beat_omegas.push(bo);
    }
    (beat_times, beat_omegas)
}

fn viterbi_bar_numbers(z4_b: &[C64], meter: usize, transition_penalty: f64) -> Vec<u16> {
    let n = z4_b.len();
    if n == 0 {
        return Vec::new();
    }
    let angles: Vec<C64> = (0..meter)
        .map(|s| C64::from_polar(-2.0 * PI * (s as f64) / (meter as f64)))
        .collect();

    let emit_row = |k: usize| -> Vec<f64> {
        let z = z4_b[k];
        let norm = z.abs().max(1e-4);
        let zu = z.scale(1.0 / norm);
        angles.iter().map(|&a| zu.mul(a).re).collect()
    };

    let mut dp = vec![vec![-1e18_f64; meter]; n];
    let mut back = vec![vec![0usize; meter]; n];
    dp[0] = emit_row(0);

    for k in 1..n {
        let em = emit_row(k);
        for s_cur in 0..meter {
            let mut best_val = -1e18_f64;
            let mut best_prev = 0usize;
            for (s_prev, &prev_score) in dp[k - 1].iter().enumerate() {
                let pen = if (s_prev + 1) % meter == s_cur {
                    0.0
                } else {
                    -transition_penalty
                };
                let val = prev_score + pen;
                if val > best_val {
                    best_val = val;
                    best_prev = s_prev;
                }
            }
            back[k][s_cur] = best_prev;
            dp[k][s_cur] = best_val + em[s_cur];
        }
    }

    let mut states = vec![0usize; n];
    let mut best_last = 0usize;
    let mut best_val = -1e18_f64;
    for (s, &score) in dp[n - 1].iter().enumerate() {
        if score > best_val {
            best_val = score;
            best_last = s;
        }
    }
    states[n - 1] = best_last;
    for k in (0..n - 1).rev() {
        states[k] = back[k + 1][states[k + 1]];
    }
    states.into_iter().map(|s| (s + 1) as u16).collect()
}

/// 27-state `(M, s)` Viterbi HMM for arbitrary & time-varying meters `M in 2..=7`.
fn viterbi_multi_meter_bar_numbers(
    z_bar_b: &[C64],
    meter_prob_b: &[[f64; 6]],
    downbeat_prob_b: Option<&[f64]>,
) -> (Vec<u16>, Vec<u16>) {
    let n = z_bar_b.len();
    if n == 0 {
        return (Vec::new(), Vec::new());
    }
    const METER_WEIGHT: f64 = 0.65;
    const DOWNBEAT_WEIGHT: f64 = 0.35;
    const METER_SWITCH_PENALTY: f64 = 3.2;
    const SPLICE_PENALTY: f64 = 6.0;

    let mut state_m = Vec::with_capacity(27);
    let mut state_s = Vec::with_capacity(27);
    let mut state_cls = Vec::with_capacity(27);
    for (cls_idx, &m) in METER_CLASSES.iter().enumerate() {
        for s in 0..m {
            state_m.push(m);
            state_s.push(s);
            state_cls.push(cls_idx);
        }
    }
    let n_states = state_m.len(); // 27
    let phase_ref: Vec<C64> = (0..n_states)
        .map(|i| C64::from_polar(-2.0 * PI * (state_s[i] as f64) / (state_m[i] as f64)))
        .collect();

    let mut trans = vec![vec![-SPLICE_PENALTY; n_states]; n_states];
    for i in 0..n_states {
        let (mi, si) = (state_m[i], state_s[i]);
        for j in 0..n_states {
            let (mj, sj) = (state_m[j], state_s[j]);
            if mi == mj && sj == (si + 1) % mi {
                trans[i][j] = 0.0;
            } else if si == mi - 1 && sj == 0 && mi != mj {
                trans[i][j] = -METER_SWITCH_PENALTY;
            }
        }
    }

    let emit_row = |k: usize| -> Vec<f64> {
        let z = z_bar_b[k];
        let zu = z.scale(1.0 / z.abs().max(1e-4));
        let mut p_m = [0.0f64; 6];
        let mut p_sum = 0.0;
        for c in 0..6 {
            let v = meter_prob_b[k][c].clamp(1e-4, 1.0);
            p_m[c] = v;
            p_sum += v;
        }
        let inv_p = 1.0 / p_sum.max(1e-6);
        for v in &mut p_m {
            *v = (*v * inv_p).ln();
        }
        let db = downbeat_prob_b.map(|arr| arr[k]).unwrap_or(0.0);

        (0..n_states)
            .map(|st| {
                let mut e = zu.mul(phase_ref[st]).re + METER_WEIGHT * p_m[state_cls[st]];
                if downbeat_prob_b.is_some() && state_s[st] == 0 {
                    e += DOWNBEAT_WEIGHT * db;
                }
                e
            })
            .collect()
    };

    let mut dp = vec![vec![-1e18_f64; n_states]; n];
    let mut back = vec![vec![0usize; n_states]; n];
    dp[0] = emit_row(0);

    for k in 1..n {
        let em = emit_row(k);
        for j in 0..n_states {
            let mut best_val = -1e18_f64;
            let mut best_prev = 0usize;
            for i in 0..n_states {
                let val = dp[k - 1][i] + trans[i][j];
                if val > best_val {
                    best_val = val;
                    best_prev = i;
                }
            }
            back[k][j] = best_prev;
            dp[k][j] = best_val + em[j];
        }
    }

    let mut path = vec![0usize; n];
    let mut best_last = 0usize;
    let mut best_val = -1e18_f64;
    for (st, &score) in dp[n - 1].iter().enumerate() {
        if score > best_val {
            best_val = score;
            best_last = st;
        }
    }
    path[n - 1] = best_last;
    for k in (0..n - 1).rev() {
        path[k] = back[k + 1][path[k + 1]];
    }

    let beat_numbers = path.iter().map(|&st| state_s[st] + 1).collect();
    let meters = path.iter().map(|&st| state_m[st]).collect();
    (beat_numbers, meters)
}

fn mode_u16(values: &[u16], default: u16) -> u16 {
    if values.is_empty() {
        return default;
    }
    let mut counts = [0usize; 16];
    for &v in values {
        if (v as usize) < counts.len() {
            counts[v as usize] += 1;
        }
    }
    let mut best_v = default;
    let mut best_c = 0usize;
    for (v, &c) in counts.iter().enumerate() {
        if c > best_c {
            best_c = c;
            best_v = v as u16;
        }
    }
    best_v
}

#[allow(clippy::too_many_arguments)]
fn align_bar_and_phrase(
    beat_times: &[f64],
    z4_full: &[C64],
    z16_full: &[C64],
    fps: usize,
    allow_splice_flips: bool,
    meter_prob_full: Option<&[f32]>,
    downbeat_prob_full: Option<&[f32]>,
    t_len: usize,
) -> (Vec<u16>, usize, u16) {
    let n = beat_times.len();
    if n == 0 {
        return (Vec::new(), 0, 4);
    }

    let max_coord = (t_len as f64 - 1.0001).max(0.0);
    let mut idx0 = Vec::with_capacity(n);
    let mut idx1 = Vec::with_capacity(n);
    let mut frac = Vec::with_capacity(n);
    let mut z4_b = Vec::with_capacity(n);
    let mut z16_b = Vec::with_capacity(n);

    for &t in beat_times {
        let fc = (t * fps as f64).clamp(0.0, max_coord);
        let i0 = fc.floor() as usize;
        let i1 = (i0 + 1).min(t_len - 1);
        let fr = fc - i0 as f64;
        idx0.push(i0);
        idx1.push(i1);
        frac.push(fr);
        z4_b.push(z4_full[i0].scale(1.0 - fr).add(z4_full[i1].scale(fr)));
        z16_b.push(z16_full[i0].scale(1.0 - fr).add(z16_full[i1].scale(fr)));
    }

    let mut dom_meter: u16 = 4;
    let beat_numbers: Vec<u16>;
    let best_psi: usize;

    if let Some(mp_flat) = meter_prob_full
        && mp_flat.len() >= METER_CLASSES.len() * t_len
    {
        let mut mp_b = vec![[0.0f64; 6]; n];
        let mut mean_mp = [0.0f64; 6];
        for c in 0..6 {
            let row = &mp_flat[c * t_len..(c + 1) * t_len];
            let mut sum = 0.0;
            for k in 0..n {
                let v = (1.0 - frac[k]) * (row[idx0[k]] as f64) + frac[k] * (row[idx1[k]] as f64);
                mp_b[k][c] = v;
                sum += v;
            }
            mean_mp[c] = sum / n as f64;
        }
        let mut top_cls = 2usize; // default 4/4
        let mut top_conf = -1.0f64;
        for (c, &m) in mean_mp.iter().enumerate() {
            if m > top_conf {
                top_conf = m;
                top_cls = c;
            }
        }
        dom_meter = METER_CLASSES[top_cls];

        let db_b = downbeat_prob_full.map(|db| sample_signal_local_max(db, beat_times, fps, 1));

        if (!allow_splice_flips) && top_conf >= 0.72 {
            let m_usize = dom_meter as usize;
            let mut psi_opt = 0usize;
            let mut best_score = -1e18_f64;
            for psi in 0..m_usize {
                let mut score = 0.0;
                for k in 0..n {
                    let target =
                        C64::from_polar(2.0 * PI * ((k + psi) as f64) / (dom_meter as f64));
                    score += z4_b[k].mul(target.conj()).re;
                    if let Some(ref db) = db_b
                        && (k + psi) % m_usize == 0
                    {
                        score += 0.35 * db[k];
                    }
                }
                if score > best_score {
                    best_score = score;
                    psi_opt = psi;
                }
            }
            best_psi = psi_opt;
            beat_numbers = (0..n)
                .map(|k| (((k + best_psi) % m_usize) + 1) as u16)
                .collect();
        } else {
            let (bn, decoded_meters) =
                viterbi_multi_meter_bar_numbers(&z4_b, &mp_b, db_b.as_deref());
            dom_meter = mode_u16(&decoded_meters, dom_meter);
            best_psi = ((bn[0] - 1) as usize) % (dom_meter as usize);
            beat_numbers = bn;
        }
    } else if allow_splice_flips {
        beat_numbers = viterbi_bar_numbers(&z4_b, 4, 5.5);
        best_psi = ((beat_numbers[0] - 1) as usize) % 4;
    } else {
        let mut psi_opt = 0usize;
        let mut best_score = -1e18_f64;
        for psi in 0..4 {
            let mut score = 0.0;
            for (k, &z4) in z4_b.iter().enumerate() {
                let target = C64::from_polar(0.5 * PI * ((k + psi) as f64));
                score += z4.mul(target.conj()).re;
            }
            if score > best_score {
                best_score = score;
                psi_opt = psi;
            }
        }
        best_psi = psi_opt;
        beat_numbers = (0..n).map(|k| (((k + best_psi) % 4) + 1) as u16).collect();
    }

    // Phrase-1 alignment among the 4 possible bar offsets (0, M, 2M, 3M beats)
    let mut best_p16 = 0usize;
    let mut best_p16_score = -1e18_f64;
    let phrase_len = (4 * dom_meter) as f64;
    for bar_idx in 0..4 {
        let beat_shift = bar_idx * (dom_meter as usize);
        let mut score = 0.0;
        for (k, &z16) in z16_b.iter().enumerate() {
            let target16 =
                C64::from_polar(2.0 * PI * ((k + best_psi + beat_shift) as f64) / phrase_len);
            score += z16.mul(target16.conj()).re;
        }
        if score > best_p16_score {
            best_p16_score = score;
            best_p16 = beat_shift;
        }
    }

    (beat_numbers, best_p16, dom_meter)
}

fn rhythmic_activity_weights(z1: &[C64], beat_prob: Option<&[f32]>, fps: usize) -> Vec<f64> {
    let mag: Vec<f64> = z1.iter().map(|z| z.abs().clamp(0.0, 1.0)).collect();
    let Some(bp) = beat_prob else {
        return mag;
    };
    let bp_f64: Vec<f64> = bp.iter().map(|&v| v as f64).collect();
    let win = ((1.5 * fps as f64).round() as usize).max(5);
    let env = maximum_filter1d_nearest(&bp_f64, win);
    let env = uniform_filter1d_nearest(&env, (fps / 2).max(3));
    mag.iter()
        .zip(env.iter())
        .map(|(&m, &e)| m * (e / 0.45).clamp(0.05, 1.0))
        .collect()
}

/// Decode PhaseIt oscillator & DJ-grid heads into a clean Rekordbox-compatible beat grid.
pub fn decode_phaseit_grid(heads: &PhaseItHeads<'_>, mode: DecodeMode) -> DecodedGrid {
    let t_len = heads.n_frames;
    let fps = FPS;
    if t_len == 0 {
        return DecodedGrid {
            beats: Vec::new(),
            regime: "constant".into(),
            anchors_sec: Vec::new(),
            segment_regimes: Vec::new(),
            median_bpm: 120.0,
            phrase_offset_beats: 0,
            dominant_meter: 4,
        };
    }

    let times: Vec<f64> = (0..t_len).map(|i| i as f64 / fps as f64).collect();
    let z1: Vec<C64> = (0..t_len)
        .map(|i| {
            C64::new(
                heads.phase_beat[i] as f64,
                heads.phase_beat[t_len + i] as f64,
            )
        })
        .collect();
    let z4: Vec<C64> = (0..t_len)
        .map(|i| C64::new(heads.phase_bar[i] as f64, heads.phase_bar[t_len + i] as f64))
        .collect();
    let z16: Vec<C64> = (0..t_len)
        .map(|i| {
            C64::new(
                heads.phase_phrase[i] as f64,
                heads.phase_phrase[t_len + i] as f64,
            )
        })
        .collect();

    let weights = rhythmic_activity_weights(&z1, heads.beat_prob, fps);
    let u1: Vec<C64> = z1
        .iter()
        .map(|&z| z.scale(1.0 / z.abs().max(1e-6)))
        .collect();
    let om_min = MIN_BPM / 60.0;
    let om_max = MAX_BPM / 60.0;
    let omega_obs: Vec<f64> = heads
        .log_tempo
        .iter()
        .map(|&lt| (lt as f64).exp().clamp(om_min, om_max))
        .collect();

    // 1. Anchor segmentation
    let mut anchors_frames = Vec::new();
    if mode != DecodeMode::Constant && t_len > 6 * fps {
        let peaks = find_peaks(heads.anchor_prob, 0.45, 4 * fps);
        let margin = 2 * fps;
        for p in peaks {
            if p >= margin && p <= t_len - margin {
                anchors_frames.push(p);
            }
        }
    }

    let mut bounds = Vec::with_capacity(anchors_frames.len() + 2);
    bounds.push(0usize);
    bounds.extend_from_slice(&anchors_frames);
    bounds.push(t_len);

    let mut all_beats: Vec<DecodedBeat> = Vec::new();
    let mut seg_regimes: Vec<String> = Vec::new();
    let mut seg_meters: Vec<u16> = Vec::new();
    let mut phrase_offset = 0usize;

    for seg_i in 0..(bounds.len() - 1) {
        let s = bounds[seg_i];
        let e = bounds[seg_i + 1];
        if e - s < fps {
            continue;
        }

        let seg_t = &times[s..e];
        let seg_u1 = &u1[s..e];
        let seg_w = &weights[s..e];
        let seg_om = &omega_obs[s..e];
        let seg_el = &heads.elasticity[s..e];

        let om_init = weighted_median(seg_om, seg_w);
        let (mut om_opt, mut phi0_abs, coherence, rms_err_ms) =
            coherent_phasor_fit(seg_t, seg_u1, seg_w, om_init, MIN_BPM, MAX_BPM);
        let mean_el = seg_el.iter().map(|&v| v as f64).sum::<f64>() / seg_el.len().max(1) as f64;

        let use_constant = mode == DecodeMode::Constant
            || (mode == DecodeMode::Auto
                && mean_el < 0.62
                && coherence >= 0.72
                && rms_err_ms <= 16.0);

        let (mut b_times, mut b_oms) = if use_constant {
            if heads.beat_prob.is_some() {
                let (o2, p2) = disambiguate_constant_octave(
                    seg_t,
                    om_opt,
                    phi0_abs,
                    heads.beat_prob,
                    fps,
                    MIN_BPM,
                    MAX_BPM,
                );
                om_opt = o2;
                phi0_abs = p2;
            }
            seg_regimes.push("constant".into());
            let phi_seg: Vec<f64> = seg_t.iter().map(|&t| om_opt * t + phi0_abs).collect();
            let om_seg = vec![om_opt; seg_t.len()];
            extract_integer_crossings(seg_t, &phi_seg, &om_seg)
        } else {
            seg_regimes.push("elastic".into());
            let (phi_s, om_s) = rts_kalman_pll(
                seg_t,
                seg_u1,
                seg_w,
                seg_om,
                seg_el,
                1.0 / fps as f64,
                MIN_BPM,
                MAX_BPM,
            );
            extract_integer_crossings(seg_t, &phi_s, &om_s)
        };

        if b_times.is_empty() {
            continue;
        }

        // Deduplicate seam beats closer than 200 ms to the previous segment's final beat
        if let Some(prev) = all_beats.last() {
            let min_t = prev.time_sec + 0.20;
            let mut kt = Vec::with_capacity(b_times.len());
            let mut ko = Vec::with_capacity(b_oms.len());
            for (&bt, &bo) in b_times.iter().zip(b_oms.iter()) {
                if bt >= min_t {
                    kt.push(bt);
                    ko.push(bo);
                }
            }
            b_times = kt;
            b_oms = ko;
            if b_times.is_empty() {
                continue;
            }
        }

        let (b_nums, p16, seg_m) = align_bar_and_phrase(
            &b_times,
            &z4,
            &z16,
            fps,
            !use_constant,
            heads.meter_prob,
            heads.downbeat_prob,
            t_len,
        );
        seg_meters.push(seg_m);
        if seg_i == 0 {
            phrase_offset = p16;
        }

        for ((&t_s, &om_b), bn) in b_times.iter().zip(b_oms.iter()).zip(b_nums) {
            let bpm_x100 = (om_b * 60.0 * 100.0).round().clamp(1.0, u16::MAX as f64) as u16;
            let time_ms = (t_s * 1000.0).round().max(0.0) as u32;
            all_beats.push(DecodedBeat {
                beat_number: bn,
                tempo_x100: bpm_x100,
                time_ms,
                time_sec: t_s,
            });
        }
    }

    let overall_regime = if seg_regimes.len() <= 1 {
        seg_regimes
            .first()
            .cloned()
            .unwrap_or_else(|| "constant".into())
    } else if seg_regimes.iter().all(|r| r == "constant") {
        "piecewise".into()
    } else {
        "elastic".into()
    };

    let median_bpm = if all_beats.is_empty() {
        120.0
    } else {
        let mut bpms: Vec<f64> = all_beats
            .iter()
            .map(|b| b.tempo_x100 as f64 / 100.0)
            .collect();
        bpms.sort_by(|a, b| a.total_cmp(b));
        median_sorted_values(&bpms)
    };

    let dominant_meter = mode_u16(&seg_meters, 4);

    DecodedGrid {
        beats: all_beats,
        regime: overall_regime,
        anchors_sec: anchors_frames
            .into_iter()
            .map(|f| f as f64 / fps as f64)
            .collect(),
        segment_regimes: seg_regimes,
        median_bpm,
        phrase_offset_beats: phrase_offset,
        dominant_meter,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SynthHeads {
        pb: Vec<f32>,
        pbar: Vec<f32>,
        pphr: Vec<f32>,
        lt: Vec<f32>,
        anchor: Vec<f32>,
        elast: Vec<f32>,
        bp: Vec<f32>,
        db: Vec<f32>,
        mp: Vec<f32>,
        t_len: usize,
    }

    fn synth_constant_heads(duration_sec: f64, bpm: f64, meter: u16, t0_sec: f64) -> SynthHeads {
        let t_len = (duration_sec * FPS as f64).round() as usize;
        let omega = bpm / 60.0;
        let mut pb = vec![0.0f32; 2 * t_len];
        let mut pbar = vec![0.0f32; 2 * t_len];
        let mut pphr = vec![0.0f32; 2 * t_len];
        let mut lt = vec![0.0f32; t_len];
        let anchor = vec![0.0f32; t_len];
        let elast = vec![0.05f32; t_len];
        let mut bp = vec![0.0f32; t_len];
        let mut db = vec![0.0f32; t_len];
        let mut mp = vec![0.01f32; 7 * t_len];

        let cls = METER_CLASSES.iter().position(|&m| m == meter).unwrap_or(2);
        for i in 0..t_len {
            let t = i as f64 / FPS as f64;
            let phi = omega * (t - t0_sec);
            let phi_bar = phi / (meter as f64);
            let phi_phr = phi / (4.0 * meter as f64);

            pb[i] = (2.0 * PI * phi).cos() as f32;
            pb[t_len + i] = (2.0 * PI * phi).sin() as f32;
            pbar[i] = (2.0 * PI * phi_bar).cos() as f32;
            pbar[t_len + i] = (2.0 * PI * phi_bar).sin() as f32;
            pphr[i] = (2.0 * PI * phi_phr).cos() as f32;
            pphr[t_len + i] = (2.0 * PI * phi_phr).sin() as f32;
            lt[i] = omega.ln() as f32;

            let d_beat = wrap_cycles(phi).abs();
            bp[i] = (-0.5 * (d_beat / 0.06).powi(2)).exp() as f32;
            let d_bar = wrap_cycles(phi_bar).abs();
            db[i] = (-0.5 * (d_bar / (0.06 / meter as f64)).powi(2)).exp() as f32;
            mp[cls * t_len + i] = 0.94;
        }
        SynthHeads {
            pb,
            pbar,
            pphr,
            lt,
            anchor,
            elast,
            bp,
            db,
            mp,
            t_len,
        }
    }

    #[test]
    fn decodes_constant_4_4_and_3_4_and_5_4_with_sub_ms_accuracy() {
        for &(bpm, meter) in &[(128.0, 4u16), (96.0, 3u16), (110.0, 5u16)] {
            let s = synth_constant_heads(24.0, bpm, meter, 0.37);
            let heads = PhaseItHeads {
                phase_beat: &s.pb,
                phase_bar: &s.pbar,
                phase_phrase: &s.pphr,
                log_tempo: &s.lt,
                anchor_prob: &s.anchor,
                elasticity: &s.elast,
                beat_prob: Some(&s.bp),
                downbeat_prob: Some(&s.db),
                meter_prob: Some(&s.mp),
                n_frames: s.t_len,
            };
            let grid = decode_phaseit_grid(&heads, DecodeMode::Auto);
            assert_eq!(grid.regime, "constant");
            assert_eq!(grid.dominant_meter, meter);
            assert!(
                (grid.median_bpm - bpm).abs() < 0.05,
                "expected {bpm} BPM, got {}",
                grid.median_bpm
            );
            // Downbeat 1 should land on t0 = 0.37 s (within 2 ms)
            let first_db = grid.beats.iter().find(|b| b.beat_number == 1).unwrap();
            assert!(
                (first_db.time_sec - 0.37).abs() < 0.002,
                "meter={meter}: expected first downbeat near 0.37s, got {:.4}s",
                first_db.time_sec
            );
            // PQTZ conversion keeps beat_number in 1..=4 with exact downbeats
            let pqtz = grid.to_pqtz_beats();
            assert!(pqtz.iter().all(|b| (1..=4).contains(&b.beat_number)));
            assert_eq!(
                pqtz.iter().filter(|b| b.beat_number == 1).count(),
                grid.beats.iter().filter(|b| b.beat_number == 1).count()
            );
        }
    }

    #[test]
    fn decodes_piecewise_tempo_jump_at_anchor() {
        let dur = 30.0;
        let t_len = (dur * FPS as f64).round() as usize;
        let split_f = 15 * FPS;
        let mut pb = vec![0.0f32; 2 * t_len];
        let mut pbar = vec![0.0f32; 2 * t_len];
        let mut pphr = vec![0.0f32; 2 * t_len];
        let mut lt = vec![0.0f32; t_len];
        let mut anchor = vec![0.0f32; t_len];
        let elast = vec![0.05f32; t_len];
        let mut bp = vec![0.0f32; t_len];
        let mut db = vec![0.0f32; t_len];
        let mut mp = vec![0.01f32; 7 * t_len];

        anchor[split_f] = 0.92;
        anchor[split_f - 1] = 0.5;
        anchor[split_f + 1] = 0.5;

        for i in 0..t_len {
            let t = i as f64 / FPS as f64;
            let (omega, phi) = if i < split_f {
                let om = 120.0 / 60.0;
                (om, om * t)
            } else {
                let om = 140.0 / 60.0;
                (om, 30.0 + om * (t - 15.0))
            };
            pb[i] = (2.0 * PI * phi).cos() as f32;
            pb[t_len + i] = (2.0 * PI * phi).sin() as f32;
            pbar[i] = (2.0 * PI * phi / 4.0).cos() as f32;
            pbar[t_len + i] = (2.0 * PI * phi / 4.0).sin() as f32;
            pphr[i] = (2.0 * PI * phi / 16.0).cos() as f32;
            pphr[t_len + i] = (2.0 * PI * phi / 16.0).sin() as f32;
            lt[i] = omega.ln() as f32;
            bp[i] = (-0.5 * (wrap_cycles(phi) / 0.06).powi(2)).exp() as f32;
            db[i] = (-0.5 * (wrap_cycles(phi / 4.0) / 0.015).powi(2)).exp() as f32;
            mp[2 * t_len + i] = 0.94;
        }

        let heads = PhaseItHeads {
            phase_beat: &pb,
            phase_bar: &pbar,
            phase_phrase: &pphr,
            log_tempo: &lt,
            anchor_prob: &anchor,
            elasticity: &elast,
            beat_prob: Some(&bp),
            downbeat_prob: Some(&db),
            meter_prob: Some(&mp),
            n_frames: t_len,
        };
        let grid = decode_phaseit_grid(&heads, DecodeMode::Auto);
        assert_eq!(grid.regime, "piecewise");
        assert_eq!(grid.anchors_sec.len(), 1);
        assert!((grid.anchors_sec[0] - 15.0).abs() < 0.05);
        let first_bpm = grid.beats.first().unwrap().tempo_x100 as f64 / 100.0;
        let last_bpm = grid.beats.last().unwrap().tempo_x100 as f64 / 100.0;
        assert!((first_bpm - 120.0).abs() < 0.2, "got {first_bpm}");
        assert!((last_bpm - 140.0).abs() < 0.2, "got {last_bpm}");
    }

    #[test]
    fn rts_kalman_pll_tracks_smooth_live_tempo_ramp() {
        let dur = 20.0;
        let t_len = (dur * FPS as f64).round() as usize;
        let mut pb = vec![0.0f32; 2 * t_len];
        let mut pbar = vec![0.0f32; 2 * t_len];
        let mut pphr = vec![0.0f32; 2 * t_len];
        let mut lt = vec![0.0f32; t_len];
        let anchor = vec![0.0f32; t_len];
        let elast = vec![0.85f32; t_len];
        let mut bp = vec![0.0f32; t_len];
        let mut db = vec![0.0f32; t_len];
        let mut mp = vec![0.01f32; 7 * t_len];

        // Smooth linear BPM ramp from 100 -> 130 BPM over 20 s
        let om0 = 100.0 / 60.0;
        let slope = (30.0 / 60.0) / dur;
        for i in 0..t_len {
            let t = i as f64 / FPS as f64;
            let om = om0 + slope * t;
            let phi = om0 * t + 0.5 * slope * t * t;
            pb[i] = (2.0 * PI * phi).cos() as f32;
            pb[t_len + i] = (2.0 * PI * phi).sin() as f32;
            pbar[i] = (2.0 * PI * phi / 4.0).cos() as f32;
            pbar[t_len + i] = (2.0 * PI * phi / 4.0).sin() as f32;
            pphr[i] = (2.0 * PI * phi / 16.0).cos() as f32;
            pphr[t_len + i] = (2.0 * PI * phi / 16.0).sin() as f32;
            lt[i] = om.ln() as f32;
            bp[i] = (-0.5 * (wrap_cycles(phi) / 0.06).powi(2)).exp() as f32;
            db[i] = (-0.5 * (wrap_cycles(phi / 4.0) / 0.015).powi(2)).exp() as f32;
            mp[2 * t_len + i] = 0.94;
        }

        let heads = PhaseItHeads {
            phase_beat: &pb,
            phase_bar: &pbar,
            phase_phrase: &pphr,
            log_tempo: &lt,
            anchor_prob: &anchor,
            elasticity: &elast,
            beat_prob: Some(&bp),
            downbeat_prob: Some(&db),
            meter_prob: Some(&mp),
            n_frames: t_len,
        };
        let grid = decode_phaseit_grid(&heads, DecodeMode::Auto);
        assert_eq!(grid.regime, "elastic");
        let early = grid.beats[2].tempo_x100 as f64 / 100.0;
        let late = grid.beats[grid.beats.len() - 3].tempo_x100 as f64 / 100.0;
        assert!(early < 108.0 && late > 122.0, "early={early}, late={late}");
    }
}
