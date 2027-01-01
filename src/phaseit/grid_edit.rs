//! Rekordbox Export-mode beat-grid editing primitives.
//!
//! Pure, deterministic transformations over `Vec<DecodedBeat>` + anchor
//! timestamps so the macOS Grid Deck gets exact Rekordbox muscle memory
//! (Whole Track vs From Current Position, Set 1st Beat Here, phase shift,
//! beat shift, BPM expand/shrink, ×2 / ÷2, and anchor splitting) with
//! lossless undo/redo and monotonic timestamp guarantees.

use serde::{Deserialize, Serialize};

use crate::phaseit::decoder::{DecodedBeat, MAX_BPM, MIN_BPM};

/// Rekordbox's iconic scope switch: edit the whole track or only from the
/// current playhead position onward (creating an anchor split).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditScope {
    #[default]
    WholeTrack,
    FromPosition,
}

/// One atomic grid edit operation invoked from the Deck toolbar or shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum GridEditOp {
    /// Red `1` button: move the grid so a downbeat (`beat_number = 1`) sits
    /// directly at `playhead_ms` and re-cycle `1..=meter` across `scope`
    /// (matches Rekordbox's "Set the first beat of the bar to the current position").
    SetFirstBeatHere {
        playhead_ms: f64,
        meter: u16,
        scope: EditScope,
    },
    /// Shift beat timestamps by `delta_ms` (`<`/`>` = ±1 ms, `<<`/`>>` = ±10 ms).
    ShiftMs {
        delta_ms: f64,
        playhead_ms: f64,
        scope: EditScope,
    },
    /// Shift phase by ±1 beat interval (`direction` = -1 or +1).
    ShiftBeat {
        direction: i32,
        playhead_ms: f64,
        scope: EditScope,
    },
    /// Set or micro-adjust BPM (`±0.01`, `±0.1`, or typed BPM) pivoted around
    /// `pivot_ms` (or first beat in `WholeTrack` mode).
    AdjustBpm {
        target_bpm: f64,
        pivot_ms: f64,
        scope: EditScope,
    },
    /// Scale tempo by a multiplicative factor (`2.0` = ×2, `0.5` = ÷2).
    ScaleTempo {
        factor: f64,
        pivot_ms: f64,
        scope: EditScope,
    },
    /// Insert or remove a dynamic split anchor at the beat nearest `playhead_ms`.
    ToggleAnchor { playhead_ms: f64 },
}

/// Apply one edit operation, returning the updated `(beats, anchors_sec)`.
pub fn apply_edit(
    beats: &[DecodedBeat],
    anchors_sec: &[f64],
    op: GridEditOp,
) -> (Vec<DecodedBeat>, Vec<f64>) {
    if beats.is_empty() {
        return (Vec::new(), anchors_sec.to_vec());
    }
    let mut out = beats.to_vec();
    let mut anchors = anchors_sec.to_vec();

    match op {
        GridEditOp::SetFirstBeatHere {
            playhead_ms,
            meter,
            scope,
        } => {
            let m = meter.clamp(2, 7) as isize;
            let target_sec = (playhead_ms / 1000.0).max(0.0);
            let idx = nearest_beat_index(&out, target_sec);
            let delta_sec = target_sec - out[idx].time_sec;

            match scope {
                EditScope::WholeTrack => {
                    // 1. Shift the entire grid so beat `idx` lands directly on `target_sec`.
                    for (i, b) in out.iter_mut().enumerate() {
                        b.time_sec += delta_sec;
                        let rel = (i as isize - idx as isize).rem_euclid(m) as u16;
                        b.beat_number = rel + 1;
                    }
                    // 2. Drop beats that shifted before t = 0 rather than clamping & piling up at 0.
                    out.retain(|b| b.time_sec >= 0.0);
                    // 3. Backfill leading beats down to >= 0 if shifting right opened a gap at the start.
                    if let Some(&first) = out.first() {
                        let ibi = 60.0 / local_bpm(&out, 0);
                        let mut prepend = Vec::new();
                        let mut t = first.time_sec - ibi;
                        let mut bn = first.beat_number as isize;
                        while t >= 0.0 && ibi > 0.1 {
                            bn = (bn - 2).rem_euclid(m) + 1;
                            prepend.push(DecodedBeat {
                                beat_number: bn as u16,
                                tempo_x100: first.tempo_x100,
                                time_ms: (t * 1000.0).round() as u32,
                                time_sec: t,
                            });
                            t -= ibi;
                        }
                        if !prepend.is_empty() {
                            prepend.reverse();
                            prepend.extend(out);
                            out = prepend;
                        }
                    }
                    normalize_beats(&mut out);
                }
                EditScope::FromPosition => {
                    // Preserve earlier beats strictly before `target_sec`, then snap the
                    // grid from `target_sec` onward so a Bar-1 downbeat starts right here.
                    let mut prefix: Vec<DecodedBeat> = out[..idx]
                        .iter()
                        .copied()
                        .filter(|b| b.time_sec < target_sec - 0.15)
                        .collect();
                    let mut tail: Vec<DecodedBeat> = out[idx..].to_vec();
                    for (j, b) in tail.iter_mut().enumerate() {
                        b.time_sec = (b.time_sec + delta_sec).max(0.0);
                        b.beat_number = ((j as isize).rem_euclid(m) as u16) + 1;
                    }
                    if !prefix.is_empty() {
                        record_anchor(&mut anchors, target_sec);
                    }
                    prefix.extend(tail);
                    out = prefix;
                    normalize_beats(&mut out);
                }
            }
        }
        GridEditOp::ShiftMs {
            delta_ms,
            playhead_ms,
            scope,
        } => {
            let delta_sec = delta_ms / 1000.0;
            let start = scope_start_index(&out, playhead_ms / 1000.0, scope);
            if scope == EditScope::FromPosition && start > 0 {
                record_anchor(&mut anchors, (out[start].time_sec + delta_sec).max(0.0));
            }
            for b in out.iter_mut().skip(start) {
                b.time_sec += delta_sec;
            }
            out.retain(|b| b.time_sec >= 0.0);
            normalize_beats(&mut out);
        }
        GridEditOp::ShiftBeat {
            direction,
            playhead_ms,
            scope,
        } => {
            if direction == 0 {
                return (out, anchors);
            }
            let idx = nearest_beat_index(&out, playhead_ms / 1000.0);
            let bpm = (out[idx].tempo_x100 as f64 / 100.0).clamp(MIN_BPM, MAX_BPM);
            let ibi_sec = 60.0 / bpm;
            let delta_sec = ibi_sec * (direction as f64);
            let start = scope_start_index(&out, playhead_ms / 1000.0, scope);
            if scope == EditScope::FromPosition && start > 0 {
                record_anchor(&mut anchors, (out[start].time_sec + delta_sec).max(0.0));
            }
            for b in out.iter_mut().skip(start) {
                b.time_sec += delta_sec;
            }
            out.retain(|b| b.time_sec >= 0.0);
            normalize_beats(&mut out);
        }
        GridEditOp::AdjustBpm {
            target_bpm,
            pivot_ms,
            scope,
        } => {
            let target = target_bpm.clamp(MIN_BPM, MAX_BPM);
            let pivot_idx = match scope {
                EditScope::WholeTrack => nearest_beat_index(&out, pivot_ms / 1000.0),
                EditScope::FromPosition => scope_start_index(&out, pivot_ms / 1000.0, scope),
            };
            let current_bpm = local_bpm(&out, pivot_idx);
            if current_bpm > 1e-3 {
                let ratio = current_bpm / target; // new_dt = old_dt * (old_bpm / new_bpm)
                let pivot_t = out[pivot_idx].time_sec;
                let start = match scope {
                    EditScope::WholeTrack => 0,
                    EditScope::FromPosition => {
                        if pivot_idx > 0 {
                            record_anchor(&mut anchors, pivot_t);
                        }
                        pivot_idx
                    }
                };
                for b in out.iter_mut().skip(start) {
                    b.time_sec = (pivot_t + (b.time_sec - pivot_t) * ratio).max(0.0);
                }
                normalize_beats(&mut out);
            }
        }
        GridEditOp::ScaleTempo {
            factor,
            pivot_ms,
            scope,
        } => {
            if !(0.25..=4.0).contains(&factor) {
                return (out, anchors);
            }
            let start = scope_start_index(&out, pivot_ms / 1000.0, scope);
            if scope == EditScope::FromPosition && start > 0 {
                record_anchor(&mut anchors, out[start].time_sec);
            }
            let prefix = out[..start].to_vec();
            let tail = &out[start..];
            if tail.len() < 2 {
                return (out, anchors);
            }

            let mut rebuilt = prefix;
            if (factor - 2.0).abs() < 1e-3 {
                // Double BPM: insert a midpoint beat between every adjacent pair.
                let meter = infer_meter(tail);
                let first_bn = tail[0].beat_number;
                let mut seq = Vec::with_capacity(tail.len() * 2);
                for w in tail.windows(2) {
                    seq.push(w[0].time_sec);
                    seq.push(0.5 * (w[0].time_sec + w[1].time_sec));
                }
                seq.push(tail.last().unwrap().time_sec);
                for (i, t) in seq.into_iter().enumerate() {
                    let bn = (((first_bn as usize - 1) + i) % meter as usize) as u16 + 1;
                    rebuilt.push(DecodedBeat {
                        beat_number: bn,
                        tempo_x100: 12000,
                        time_ms: (t * 1000.0).round() as u32,
                        time_sec: t,
                    });
                }
            } else if (factor - 0.5).abs() < 1e-3 {
                // Halve BPM: keep every second beat anchored on downbeats if possible.
                let first_db = tail.iter().position(|b| b.beat_number == 1).unwrap_or(0);
                let parity = first_db % 2;
                let meter = infer_meter(tail);
                let mut kept = Vec::with_capacity(tail.len() / 2 + 1);
                for (i, b) in tail.iter().enumerate() {
                    if i % 2 == parity {
                        kept.push(*b);
                    }
                }
                if !kept.is_empty() {
                    let db_pos = kept.iter().position(|b| b.beat_number == 1).unwrap_or(0);
                    for (i, b) in kept.iter_mut().enumerate() {
                        let rel = (i as isize - db_pos as isize).rem_euclid(meter as isize) as u16;
                        b.beat_number = rel + 1;
                    }
                    rebuilt.extend(kept);
                }
            } else {
                // Generic scale around start beat.
                let pivot_t = tail[0].time_sec;
                let ratio = 1.0 / factor;
                for b in tail {
                    let mut nb = *b;
                    nb.time_sec = (pivot_t + (b.time_sec - pivot_t) * ratio).max(0.0);
                    rebuilt.push(nb);
                }
            }
            out = rebuilt;
            normalize_beats(&mut out);
        }
        GridEditOp::ToggleAnchor { playhead_ms } => {
            let t = out[nearest_beat_index(&out, playhead_ms / 1000.0)].time_sec;
            if let Some(pos) = anchors.iter().position(|&a| (a - t).abs() <= 0.35) {
                anchors.remove(pos);
            } else {
                record_anchor(&mut anchors, t);
            }
        }
    }

    anchors.sort_by(|a, b| a.total_cmp(b));
    anchors.dedup_by(|a, b| (*a - *b).abs() < 0.25);
    (out, anchors)
}

fn record_anchor(anchors: &mut Vec<f64>, sec: f64) {
    if !anchors.iter().any(|&a| (a - sec).abs() < 0.25) {
        anchors.push(sec.max(0.0));
    }
}

fn nearest_beat_index(beats: &[DecodedBeat], sec: f64) -> usize {
    beats
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            (a.time_sec - sec)
                .abs()
                .total_cmp(&(b.time_sec - sec).abs())
        })
        .map(|(i, _)| i)
        .unwrap_or(0)
}

fn scope_start_index(beats: &[DecodedBeat], sec: f64, scope: EditScope) -> usize {
    match scope {
        EditScope::WholeTrack => 0,
        EditScope::FromPosition => nearest_beat_index(beats, sec),
    }
}

fn local_bpm(beats: &[DecodedBeat], idx: usize) -> f64 {
    if beats.len() >= 2 {
        let dt = if idx + 1 < beats.len() {
            beats[idx + 1].time_sec - beats[idx].time_sec
        } else {
            beats[idx].time_sec - beats[idx - 1].time_sec
        };
        if dt > 0.1 {
            return (60.0 / dt).clamp(MIN_BPM, MAX_BPM);
        }
    }
    (beats[idx].tempo_x100 as f64 / 100.0).clamp(MIN_BPM, MAX_BPM)
}

fn infer_meter(beats: &[DecodedBeat]) -> u16 {
    let max_bn = beats.iter().map(|b| b.beat_number).max().unwrap_or(4);
    max_bn.clamp(2, 7)
}

/// Sort strictly monotonically, drop near-duplicate collisions (< 150 ms),
/// and recompute exact `tempo_x100` and `time_ms` from adjacent intervals.
pub fn normalize_beats(beats: &mut Vec<DecodedBeat>) {
    beats.sort_by(|a, b| a.time_sec.total_cmp(&b.time_sec));
    let mut clean: Vec<DecodedBeat> = Vec::with_capacity(beats.len());
    for b in beats.drain(..) {
        if let Some(prev) = clean.last()
            && b.time_sec - prev.time_sec < 0.15
        {
            continue;
        }
        clean.push(b);
    }

    let n = clean.len();
    for i in 0..n {
        let dt = if i + 1 < n {
            clean[i + 1].time_sec - clean[i].time_sec
        } else if i > 0 {
            clean[i].time_sec - clean[i - 1].time_sec
        } else {
            0.5
        };
        let bpm = if dt > 1e-4 {
            (60.0 / dt).clamp(MIN_BPM, MAX_BPM)
        } else {
            120.0
        };
        clean[i].tempo_x100 = (bpm * 100.0).round().clamp(1.0, u16::MAX as f64) as u16;
        clean[i].time_ms = (clean[i].time_sec * 1000.0).round().max(0.0) as u32;
    }
    *beats = clean;
}

/// Compute the target playhead timestamp in seconds after jumping `delta_beats`
/// (e.g. `-1`, `+1`, `-8`, `+8`) along `beats`.
///
/// - When `snap_to_beat` is `true` (e.g. paused with Quantize enabled), snaps to
///   the nearest beat before applying `delta_beats` so stepping lands cleanly on
///   beat markers.
/// - When `snap_to_beat` is `false` (e.g. during playback), preserves the
///   fractional phase within the current beat so Beat Jump stays locked in groove.
/// - Falls back to `fallback_bpm` (or 120 BPM) if fewer than 2 beats exist.
pub fn compute_beat_jump_sec(
    beats: &[DecodedBeat],
    current_sec: f64,
    duration_sec: f64,
    fallback_bpm: Option<f64>,
    delta_beats: i32,
    snap_to_beat: bool,
) -> f64 {
    let max_sec = duration_sec.max(0.0);
    if delta_beats == 0 {
        return current_sec.clamp(0.0, max_sec);
    }
    if beats.len() < 2 {
        let bpm = fallback_bpm
            .filter(|b| b.is_finite() && *b >= 30.0 && *b <= 300.0)
            .unwrap_or(120.0);
        let period = 60.0 / bpm;
        return (current_sec + delta_beats as f64 * period).clamp(0.0, max_sec);
    }

    let n = beats.len();
    let first_period = (beats[1].time_sec - beats[0].time_sec).max(0.1);
    let last_period = (beats[n - 1].time_sec - beats[n - 2].time_sec).max(0.1);

    // Map `current_sec` to continuous beat index `cur_pos`.
    let cur_pos = if current_sec <= beats[0].time_sec {
        (current_sec - beats[0].time_sec) / first_period
    } else if current_sec >= beats[n - 1].time_sec {
        (n - 1) as f64 + (current_sec - beats[n - 1].time_sec) / last_period
    } else {
        let upper = beats.partition_point(|b| b.time_sec <= current_sec);
        let i = upper.saturating_sub(1).min(n - 2);
        let span = (beats[i + 1].time_sec - beats[i].time_sec).max(0.05);
        i as f64 + (current_sec - beats[i].time_sec) / span
    };

    let base_pos = if snap_to_beat {
        cur_pos.round()
    } else {
        cur_pos
    };
    let target_pos = base_pos + delta_beats as f64;

    // Map continuous beat index `target_pos` back to seconds.
    let target_sec = if target_pos <= 0.0 {
        beats[0].time_sec + target_pos * first_period
    } else if target_pos >= (n - 1) as f64 {
        beats[n - 1].time_sec + (target_pos - (n - 1) as f64) * last_period
    } else {
        let i = (target_pos.floor() as usize).min(n - 2);
        let frac = target_pos - i as f64;
        beats[i].time_sec + frac * (beats[i + 1].time_sec - beats[i].time_sec)
    };
    target_sec.clamp(0.0, max_sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid_120(n: usize) -> Vec<DecodedBeat> {
        (0..n)
            .map(|i| DecodedBeat {
                beat_number: (i % 4 + 1) as u16,
                tempo_x100: 12000,
                time_ms: (i as u32) * 500 + 500,
                time_sec: (i as f64) * 0.5 + 0.5,
            })
            .collect()
    }

    #[test]
    fn set_first_beat_snaps_grid_to_playhead_and_reindexes() {
        let g = grid_120(16);
        // Playhead is at 1.32s (between beat 1.0s and 1.5s -> shifts grid by -0.18s)
        let (whole, anchors) = apply_edit(
            &g,
            &[],
            GridEditOp::SetFirstBeatHere {
                playhead_ms: 1320.0,
                meter: 4,
                scope: EditScope::WholeTrack,
            },
        );
        assert!(anchors.is_empty());
        let at_playhead = whole
            .iter()
            .find(|b| (b.time_sec - 1.32).abs() < 1e-4)
            .expect("Bar 1 should land directly on playhead");
        assert_eq!(at_playhead.beat_number, 1);
        assert_eq!(whole[0].beat_number, 3);
        assert!((whole[0].time_sec - 0.32).abs() < 1e-4);

        // FromPosition keeps earlier beats untouched and snaps Bar 1 to 2.38s
        let (partial, anchors2) = apply_edit(
            &g,
            &[],
            GridEditOp::SetFirstBeatHere {
                playhead_ms: 2380.0,
                meter: 4,
                scope: EditScope::FromPosition,
            },
        );
        assert_eq!(anchors2.len(), 1);
        assert!((anchors2[0] - 2.38).abs() < 1e-4);
        assert_eq!(partial[0].beat_number, 1);
        assert!((partial[0].time_sec - 0.5).abs() < 1e-4);
        let split_beat = partial
            .iter()
            .find(|b| (b.time_sec - 2.38).abs() < 1e-4)
            .expect("split downbeat should sit directly on playhead");
        assert_eq!(split_beat.beat_number, 1);
    }

    #[test]
    fn shift_ms_and_adjust_bpm_preserve_earlier_beats_in_from_position_mode() {
        let g = grid_120(16);
        let (shifted, anchors) = apply_edit(
            &g,
            &[],
            GridEditOp::ShiftMs {
                delta_ms: 25.0,
                playhead_ms: 4500.0, // beat index 8
                scope: EditScope::FromPosition,
            },
        );
        assert_eq!(anchors.len(), 1);
        assert!((shifted[0].time_sec - 0.5).abs() < 1e-6);
        assert!((shifted[7].time_sec - 4.0).abs() < 1e-6);
        assert!((shifted[8].time_sec - 4.525).abs() < 1e-6);

        let (fast, _) = apply_edit(
            &g,
            &[],
            GridEditOp::AdjustBpm {
                target_bpm: 128.0,
                pivot_ms: 500.0,
                scope: EditScope::WholeTrack,
            },
        );
        assert_eq!(fast[0].tempo_x100, 12800);
        assert!((fast[0].time_sec - 0.5).abs() < 1e-6);
    }

    #[test]
    fn double_and_halve_bpm_round_trip() {
        let g = grid_120(16);
        let (dbl, _) = apply_edit(
            &g,
            &[],
            GridEditOp::ScaleTempo {
                factor: 2.0,
                pivot_ms: 500.0,
                scope: EditScope::WholeTrack,
            },
        );
        assert_eq!(dbl.len(), 31);
        assert_eq!(dbl[0].tempo_x100, 24000);

        let (half, _) = apply_edit(
            &dbl,
            &[],
            GridEditOp::ScaleTempo {
                factor: 0.5,
                pivot_ms: 500.0,
                scope: EditScope::WholeTrack,
            },
        );
        assert_eq!(half.len(), 16);
        assert_eq!(half[0].tempo_x100, 12000);
    }

    #[test]
    fn beat_jump_steps_accurately_for_one_and_eight_beats() {
        let g = grid_120(20); // beats at 0.5, 1.0, 1.5, ..., 10.0
        // Paused with snap: jump +1 and +8 from slightly off beat 2 (1.51s -> beat 2)
        let t1 = compute_beat_jump_sec(&g, 1.51, 20.0, Some(120.0), 1, true);
        assert!((t1 - 2.0).abs() < 1e-6, "got {t1}");
        let t8 = compute_beat_jump_sec(&g, 1.51, 20.0, Some(120.0), 8, true);
        assert!((t8 - 5.5).abs() < 1e-6, "got {t8}");
        // Jump -8 clamps to 0.0 when past start
        let t_start = compute_beat_jump_sec(&g, 1.5, 20.0, Some(120.0), -8, true);
        assert!((t_start - 0.0).abs() < 1e-6, "got {t_start}");
        // Playing (snap = false): preserves fractional phase (beat 2.4 -> beat 10.4 = 5.7s)
        let t_phase = compute_beat_jump_sec(&g, 1.7, 20.0, Some(120.0), 8, false);
        assert!((t_phase - 5.7).abs() < 1e-6, "got {t_phase}");
        // No beat grid fallback uses BPM (120 BPM = 0.5s/beat)
        let t_fb = compute_beat_jump_sec(&[], 4.0, 20.0, Some(120.0), -8, false);
        assert!((t_fb - 0.0).abs() < 1e-6, "got {t_fb}");
        let t_fb2 = compute_beat_jump_sec(&[], 4.0, 20.0, Some(120.0), 1, false);
        assert!((t_fb2 - 4.5).abs() < 1e-6, "got {t_fb2}");
    }
}
