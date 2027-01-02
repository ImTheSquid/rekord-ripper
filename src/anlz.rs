//! Rekordbox ANLZ binary container (`PMAI`) and beat-grid (`PQTZ`) parser,
//! round-trip serializer, and read-only training-data exporter.
//!
//! Layout follows Deep Symmetry's `rekordbox_anlz.ksy` specification:
//! - Everything inside `ANLZ0000.{DAT,EXT,2EX,3EX}` is big-endian.
//! - File header starts with `PMAI`, `len_header: u32`, `len_file: u32`.
//! - Sections start at `len_header`; each begins with `fourcc: [u8; 4]`,
//!   `len_header: u32`, `len_tag: u32`.
//! - `PQTZ` holds `unknown1: u32`, `unknown2: u32`, `num_beats: u32` in its
//!   24-byte header, followed by `num_beats` 8-byte `(beat_number: u16,
//!   tempo_x100: u16, time_ms: u32)` entries.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::Row;
use serde::{Deserialize, Serialize};

use crate::analysis::{CueMark, cue_marks};
use crate::db::MasterDb;
use crate::format::{TrackFacts, file_type_name, origin, track_tags};
use crate::presence;
use crate::query::{Fields, Query, text_blob};

const PMAI_MAGIC: &[u8; 4] = b"PMAI";
const PPTH_FOURCC: &[u8; 4] = b"PPTH";
const PVBR_FOURCC: &[u8; 4] = b"PVBR";
const PQTZ_FOURCC: &[u8; 4] = b"PQTZ";
const PWAV_FOURCC: &[u8; 4] = b"PWAV";
const PWV2_FOURCC: &[u8; 4] = b"PWV2";
const PWV3_FOURCC: &[u8; 4] = b"PWV3";
const PWV4_FOURCC: &[u8; 4] = b"PWV4";
const PWV5_FOURCC: &[u8; 4] = b"PWV5";
const PWV6_FOURCC: &[u8; 4] = b"PWV6";
const PWV7_FOURCC: &[u8; 4] = b"PWV7";
const PWVC_FOURCC: &[u8; 4] = b"PWVC";
const PCOB_FOURCC: &[u8; 4] = b"PCOB";
const PCO2_FOURCC: &[u8; 4] = b"PCO2";
const PQTZ_HEADER_LEN: u32 = 24;
const PQTZ_UNKNOWN2_DEFAULT: u32 = 0x0008_0000;
const PWAV_COLS: usize = 400;
const PWV2_COLS: usize = 100;
const OVERVIEW_1200_COLS: usize = 1200;
const DETAIL_FPS_U16: u16 = 150;
/// Standard 28-byte Rekordbox `PMAI` file header (`len_file` patched on serialize).
const PMAI_DEFAULT_HEADER: [u8; 28] = [
    b'P', b'M', b'A', b'I', 0x00, 0x00, 0x00, 0x1c, // len_header = 28
    0x00, 0x00, 0x00, 0x1c, // len_file (updated by to_bytes)
    0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// One beat entry inside a Rekordbox `PQTZ` beat-grid section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeatEntry {
    /// 1-based position within the measure (typically 1..=4; 1 = red downbeat).
    pub beat_number: u16,
    /// Instantaneous tempo in BPM * 100 (e.g., 12800 = 128.00 BPM).
    pub tempo_x100: u16,
    /// Beat timestamp in milliseconds from the beginning of the audio file.
    pub time_ms: u32,
}

/// One raw tagged section inside an ANLZ file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnlzSection {
    pub fourcc: [u8; 4],
    /// Complete raw section bytes including its 12-byte envelope.
    pub raw: Vec<u8>,
}

/// Lossless in-memory representation of a Rekordbox `ANLZ0000.*` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnlzFile {
    /// Raw `PMAI` file header (`0..len_header`).
    pub header: Vec<u8>,
    pub sections: Vec<AnlzSection>,
}

/// Summary statistics characterizing whether a beat grid is constant or dynamic.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GridStats {
    pub num_beats: usize,
    pub is_constant_bpm: bool,
    pub median_bpm: f64,
    pub bpm_min: f64,
    pub bpm_max: f64,
    pub bpm_std: f64,
    pub num_tempo_changes: usize,
    pub rms_phase_residual_ms: f64,
    pub max_phase_residual_ms: f64,
    pub has_downbeats: bool,
}

impl AnlzFile {
    /// Parse an ANLZ file from raw bytes.
    pub fn parse(data: &[u8]) -> Result<Self> {
        if data.len() < 12 {
            bail!("ANLZ file too short ({} bytes)", data.len());
        }
        if &data[0..4] != PMAI_MAGIC {
            bail!(
                "invalid ANLZ magic {:?}, expected {:?}",
                &data[0..4],
                PMAI_MAGIC
            );
        }
        let len_header = read_u32_be(data, 4)? as usize;
        let len_file = read_u32_be(data, 8)? as usize;
        if len_header < 12 || len_header > data.len() {
            bail!(
                "invalid PMAI len_header={len_header} for file of {} bytes",
                data.len()
            );
        }
        let end = len_file.min(data.len());
        let header = data[..len_header].to_vec();

        let mut sections = Vec::new();
        let mut pos = len_header;
        while pos + 12 <= end {
            let mut fourcc = [0u8; 4];
            fourcc.copy_from_slice(&data[pos..pos + 4]);
            let sec_header_len = read_u32_be(data, pos + 4)? as usize;
            let sec_tag_len = read_u32_be(data, pos + 8)? as usize;
            if sec_tag_len < 12 || sec_tag_len < sec_header_len || pos + sec_tag_len > end {
                bail!(
                    "corrupt ANLZ section {:?} at offset {pos}: len_header={sec_header_len}, len_tag={sec_tag_len}, end={end}",
                    String::from_utf8_lossy(&fourcc)
                );
            }
            sections.push(AnlzSection {
                fourcc,
                raw: data[pos..pos + sec_tag_len].to_vec(),
            });
            pos += sec_tag_len;
        }

        Ok(Self { header, sections })
    }

    pub fn open(path: &Path) -> Result<Self> {
        let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
        Self::parse(&bytes)
    }

    /// Extract the `PQTZ` beat grid, if present.
    pub fn beat_grid(&self) -> Result<Option<Vec<BeatEntry>>> {
        let Some(sec) = self.sections.iter().find(|s| &s.fourcc == PQTZ_FOURCC) else {
            return Ok(None);
        };
        Ok(Some(parse_pqtz_section(&sec.raw)?))
    }

    /// Replace (or append) the `PQTZ` beat-grid section in-place while leaving
    /// every other section (`PWAV`, `PWV2`, `PCOB`, `PPTH`, etc.) untouched.
    pub fn replace_pqtz(&mut self, beats: &[BeatEntry]) {
        let new_sec = AnlzSection {
            fourcc: *PQTZ_FOURCC,
            raw: serialize_pqtz_section(beats),
        };
        if let Some(existing) = self.sections.iter_mut().find(|s| &s.fourcc == PQTZ_FOURCC) {
            *existing = new_sec;
        } else {
            self.sections.push(new_sec);
        }
    }

    /// Check whether this container has at least one section with `fourcc`.
    pub fn has_section(&self, fourcc: &[u8; 4]) -> bool {
        self.sections.iter().any(|s| &s.fourcc == fourcc)
    }

    /// Replace (or prepend) `PPTH` when `audio_path` is non-empty so relocated
    /// tracks do not retain stale file paths inside ANLZ headers.
    pub fn ensure_ppth(&mut self, audio_path: &str) {
        if audio_path.is_empty() {
            return;
        }
        let sec = AnlzSection {
            fourcc: *PPTH_FOURCC,
            raw: serialize_ppth_section(audio_path),
        };
        if let Some(existing) = self.sections.iter_mut().find(|s| &s.fourcc == PPTH_FOURCC) {
            *existing = sec;
        } else {
            self.sections.insert(0, sec);
        }
    }

    /// Remove every section matching `fourcc` (e.g. `b"PQT2"` from `.EXT`).
    /// Returns true if at least one section was removed.
    pub fn remove_section(&mut self, fourcc: &[u8; 4]) -> bool {
        let before = self.sections.len();
        self.sections.retain(|s| &s.fourcc != fourcc);
        self.sections.len() != before
    }

    /// True if this `ANLZ0000.DAT` contains the preview waveforms (`PWAV` and
    /// `PWV2`) Rekordbox and Pioneer CDJ/XDJ players expect for USB export.
    pub fn has_dat_waveforms(&self) -> bool {
        self.has_section(PWAV_FOURCC) && self.has_section(PWV2_FOURCC)
    }

    /// True if this `ANLZ0000.EXT` contains color/detail waveforms (`PWV3`,
    /// `PWV4`, and `PWV5`).
    pub fn has_ext_waveforms(&self) -> bool {
        self.has_section(PWV3_FOURCC)
            && self.has_section(PWV4_FOURCC)
            && self.has_section(PWV5_FOURCC)
    }

    /// True if this `ANLZ0000.2EX` contains 3-band waveforms (`PWV6` and `PWV7`).
    pub fn has_2ex_waveforms(&self) -> bool {
        self.has_section(PWV6_FOURCC) && self.has_section(PWV7_FOURCC)
    }

    /// Backfill any missing standard `.DAT` sections (`PVBR`, `PWAV`, `PWV2`,
    /// empty `PCOB` hot/memory lists) while preserving existing sections.
    pub fn ensure_dat_sections(&mut self, audio_path: &str, detail_3band: &[u8]) {
        self.ensure_ppth(audio_path);
        if !self.has_section(PVBR_FOURCC) {
            let insert_at = usize::from(self.has_section(PPTH_FOURCC));
            self.sections.insert(
                insert_at,
                AnlzSection {
                    fourcc: *PVBR_FOURCC,
                    raw: serialize_pvbr_section(),
                },
            );
        }
        if !self.has_section(PWAV_FOURCC) {
            self.sections.push(AnlzSection {
                fourcc: *PWAV_FOURCC,
                raw: serialize_pwav_section(detail_3band),
            });
        }
        if !self.has_section(PWV2_FOURCC) {
            self.sections.push(AnlzSection {
                fourcc: *PWV2_FOURCC,
                raw: serialize_pwv2_section(detail_3band),
            });
        }
        if !self.has_section(PCOB_FOURCC) {
            self.sections.push(AnlzSection {
                fourcc: *PCOB_FOURCC,
                raw: serialize_empty_pcob_section(1),
            });
            self.sections.push(AnlzSection {
                fourcc: *PCOB_FOURCC,
                raw: serialize_empty_pcob_section(0),
            });
        }
    }

    /// Backfill any missing standard `.EXT` sections (`PWV3`, `PCOB`, `PCO2`,
    /// `PWV5`, `PWV4`) while preserving existing cues/phrases/waveforms.
    pub fn ensure_ext_sections(&mut self, audio_path: &str, detail_3band: &[u8]) {
        self.ensure_ppth(audio_path);
        if !self.has_section(PWV3_FOURCC) {
            self.sections.push(AnlzSection {
                fourcc: *PWV3_FOURCC,
                raw: serialize_pwv3_section(detail_3band),
            });
        }
        if !self.has_section(PCOB_FOURCC) {
            self.sections.push(AnlzSection {
                fourcc: *PCOB_FOURCC,
                raw: serialize_empty_pcob_section(1),
            });
            self.sections.push(AnlzSection {
                fourcc: *PCOB_FOURCC,
                raw: serialize_empty_pcob_section(0),
            });
        }
        if !self.has_section(PCO2_FOURCC) {
            self.sections.push(AnlzSection {
                fourcc: *PCO2_FOURCC,
                raw: serialize_empty_pco2_section(1),
            });
            self.sections.push(AnlzSection {
                fourcc: *PCO2_FOURCC,
                raw: serialize_empty_pco2_section(0),
            });
        }
        if !self.has_section(PWV5_FOURCC) {
            self.sections.push(AnlzSection {
                fourcc: *PWV5_FOURCC,
                raw: serialize_pwv5_section(detail_3band),
            });
        }
        if !self.has_section(PWV4_FOURCC) {
            self.sections.push(AnlzSection {
                fourcc: *PWV4_FOURCC,
                raw: serialize_pwv4_section(detail_3band),
            });
        }
    }

    /// Backfill any missing standard `.2EX` sections (`PWV7`, `PWV6`, `PWVC`)
    /// while preserving any existing sections (such as `PVDI`).
    pub fn ensure_2ex_sections(&mut self, audio_path: &str, detail_3band: &[u8]) {
        self.ensure_ppth(audio_path);
        if !self.has_section(PWV7_FOURCC) {
            self.sections.push(AnlzSection {
                fourcc: *PWV7_FOURCC,
                raw: serialize_pwv7_section(detail_3band),
            });
        }
        if !self.has_section(PWV6_FOURCC) {
            self.sections.push(AnlzSection {
                fourcc: *PWV6_FOURCC,
                raw: serialize_pwv6_section(detail_3band),
            });
        }
        if !self.has_section(PWVC_FOURCC) {
            self.sections.push(AnlzSection {
                fourcc: *PWVC_FOURCC,
                raw: serialize_pwvc_section(),
            });
        }
    }

    /// Parse Rekordbox `PWV7` 3-band detail waveform (`ANLZ0000.2EX`).
    ///
    /// Returns `(entries_per_sec, interleaved_low_mid_high_bytes)` scaled from
    /// Pioneer's 7-bit (`0..=127`) `(low, mid, high)` triplets into `0..=255`.
    pub fn pwv7_detail_3band(&self) -> Option<(f32, Vec<u8>)> {
        let sec = self.sections.iter().find(|s| &s.fourcc == b"PWV7")?;
        let raw = &sec.raw;
        if raw.len() < 24 {
            return None;
        }
        let len_header = read_u32_be(raw, 4).ok()? as usize;
        let len_entry = read_u32_be(raw, 12).ok()? as usize;
        let len_entries = read_u32_be(raw, 16).ok()? as usize;
        let fps = read_u16_be(raw, 20).ok().filter(|&v| v > 0).unwrap_or(150) as f32;
        if len_entry < 3 || len_header + len_entries * len_entry > raw.len() {
            return None;
        }
        let scale7 = |v: u8| -> u8 { ((v.min(127) as u16 * 255 + 63) / 127) as u8 };
        let mut out = Vec::with_capacity(len_entries * 3);
        let mut off = len_header;
        for _ in 0..len_entries {
            // Pioneer PWV7 stores 7-bit (0..=127) bytes in (low, mid, high) order.
            out.push(scale7(raw[off]));
            out.push(scale7(raw[off + 1]));
            out.push(scale7(raw[off + 2]));
            off += len_entry;
        }
        Some((fps, out))
    }

    /// Parse Rekordbox `PWV6` 3-band overview waveform (`ANLZ0000.2EX`).
    ///
    /// Returns interleaved `[low, mid, high]` bytes (typically 1,200 columns),
    /// normalized cleanly to `0..=255`.
    pub fn pwv6_overview_3band(&self) -> Option<Vec<u8>> {
        let sec = self.sections.iter().find(|s| &s.fourcc == b"PWV6")?;
        let raw = &sec.raw;
        if raw.len() < 20 {
            return None;
        }
        let len_header = read_u32_be(raw, 4).ok()? as usize;
        let len_entry = read_u32_be(raw, 12).ok()? as usize;
        let len_entries = read_u32_be(raw, 16).ok()? as usize;
        if len_entry < 3 || len_header + len_entries * len_entry > raw.len() {
            return None;
        }
        // PWV6 uses 7-bit amplitudes (typically peaking ~55..95); normalize gently
        // against max(track_peak, 64) so quiet tracks stay honest while loud tracks fill the strip.
        let mut peak = 64u8;
        let mut off = len_header;
        for _ in 0..len_entries {
            peak = peak.max(raw[off]).max(raw[off + 1]).max(raw[off + 2]);
            off += len_entry;
        }
        let denom = peak.max(1) as u16;
        let scale = |v: u8| -> u8 { ((v.min(peak) as u16 * 255 + denom / 2) / denom) as u8 };

        let mut out = Vec::with_capacity(len_entries * 3);
        let mut off = len_header;
        for _ in 0..len_entries {
            out.push(scale(raw[off]));
            out.push(scale(raw[off + 1]));
            out.push(scale(raw[off + 2]));
            off += len_entry;
        }
        Some(out)
    }

    /// Parse Rekordbox `PWV5` RGB color detail waveform (`ANLZ0000.EXT`).
    ///
    /// Returns `(entries_per_sec, interleaved_low_mid_high_bytes)` approximated
    /// from Pioneer's packed `(R:3, G:3, B:3, Height:5)` 16-bit columns.
    pub fn pwv5_detail_color(&self) -> Option<(f32, Vec<u8>)> {
        let sec = self.sections.iter().find(|s| &s.fourcc == b"PWV5")?;
        let raw = &sec.raw;
        if raw.len() < 24 {
            return None;
        }
        let len_header = read_u32_be(raw, 4).ok()? as usize;
        let len_entry = read_u32_be(raw, 12).ok()? as usize;
        let len_entries = read_u32_be(raw, 16).ok()? as usize;
        let fps = read_u16_be(raw, 20).ok().filter(|&v| v > 0).unwrap_or(150) as f32;
        if len_entry < 2 || len_header + len_entries * len_entry > raw.len() {
            return None;
        }
        let mut out = Vec::with_capacity(len_entries * 3);
        let mut off = len_header;
        for _ in 0..len_entries {
            let v = read_u16_be(raw, off).ok()?;
            let r = ((v >> 13) & 0x07) as f32 / 7.0;
            let g = ((v >> 10) & 0x07) as f32 / 7.0;
            let b = ((v >> 7) & 0x07) as f32 / 7.0;
            let h = ((v >> 2) & 0x1f) as f32 / 31.0;
            // In Rekordbox RGB waveforms: Red=low/bass, Green=mid, Blue=high.
            out.push((r * h * 255.0).round().clamp(0.0, 255.0) as u8);
            out.push((g * h * 255.0).round().clamp(0.0, 255.0) as u8);
            out.push((b * h * 255.0).round().clamp(0.0, 255.0) as u8);
            off += len_entry;
        }
        Some((fps, out))
    }

    /// Parse Rekordbox `PWV4` RGB color overview waveform (`ANLZ0000.EXT`).
    pub fn pwv4_overview_color(&self) -> Option<Vec<u8>> {
        let sec = self.sections.iter().find(|s| &s.fourcc == b"PWV4")?;
        let raw = &sec.raw;
        if raw.len() < 24 {
            return None;
        }
        let len_header = read_u32_be(raw, 4).ok()? as usize;
        let len_entry = read_u32_be(raw, 12).ok()? as usize;
        let len_entries = read_u32_be(raw, 16).ok()? as usize;
        if len_entry < 6 || len_header + len_entries * len_entry > raw.len() {
            return None;
        }
        let mut out = Vec::with_capacity(len_entries * 3);
        let mut off = len_header;
        for _ in 0..len_entries {
            // Bytes 3, 4, 5 carry bass/mid/high luminance peaks in PWV4.
            let low = raw[off + 3];
            let mid = raw[off + 4];
            let high = raw[off + 5];
            out.push(low);
            out.push(mid);
            out.push(high);
            off += len_entry;
        }
        Some(out)
    }

    /// Construct a complete Rekordbox `ANLZ0000.DAT` (`PPTH`, `PVBR`, `PQTZ`,
    /// `PWAV`, `PWV2`, and empty hot/memory `PCOB` sections).
    pub fn new_dat(audio_path: &str, beats: &[BeatEntry], detail_3band: &[u8]) -> Self {
        Self {
            header: PMAI_DEFAULT_HEADER.to_vec(),
            sections: vec![
                AnlzSection {
                    fourcc: *PPTH_FOURCC,
                    raw: serialize_ppth_section(audio_path),
                },
                AnlzSection {
                    fourcc: *PVBR_FOURCC,
                    raw: serialize_pvbr_section(),
                },
                AnlzSection {
                    fourcc: *PQTZ_FOURCC,
                    raw: serialize_pqtz_section(beats),
                },
                AnlzSection {
                    fourcc: *PWAV_FOURCC,
                    raw: serialize_pwav_section(detail_3band),
                },
                AnlzSection {
                    fourcc: *PWV2_FOURCC,
                    raw: serialize_pwv2_section(detail_3band),
                },
                AnlzSection {
                    fourcc: *PCOB_FOURCC,
                    raw: serialize_empty_pcob_section(1),
                },
                AnlzSection {
                    fourcc: *PCOB_FOURCC,
                    raw: serialize_empty_pcob_section(0),
                },
            ],
        }
    }

    /// Construct a complete Rekordbox `ANLZ0000.EXT` (`PPTH`, `PWV3`, empty
    /// `PCOB`/`PCO2` cue lists, `PWV5` color detail, and `PWV4` color overview).
    pub fn new_ext(audio_path: &str, detail_3band: &[u8]) -> Self {
        Self {
            header: PMAI_DEFAULT_HEADER.to_vec(),
            sections: vec![
                AnlzSection {
                    fourcc: *PPTH_FOURCC,
                    raw: serialize_ppth_section(audio_path),
                },
                AnlzSection {
                    fourcc: *PWV3_FOURCC,
                    raw: serialize_pwv3_section(detail_3band),
                },
                AnlzSection {
                    fourcc: *PCOB_FOURCC,
                    raw: serialize_empty_pcob_section(1),
                },
                AnlzSection {
                    fourcc: *PCOB_FOURCC,
                    raw: serialize_empty_pcob_section(0),
                },
                AnlzSection {
                    fourcc: *PCO2_FOURCC,
                    raw: serialize_empty_pco2_section(1),
                },
                AnlzSection {
                    fourcc: *PCO2_FOURCC,
                    raw: serialize_empty_pco2_section(0),
                },
                AnlzSection {
                    fourcc: *PWV5_FOURCC,
                    raw: serialize_pwv5_section(detail_3band),
                },
                AnlzSection {
                    fourcc: *PWV4_FOURCC,
                    raw: serialize_pwv4_section(detail_3band),
                },
            ],
        }
    }

    /// Construct a complete Rekordbox `ANLZ0000.2EX` (`PPTH`, `PWV7` 3-band
    /// detail, `PWV6` 3-band overview, and `PWVC` scaling header).
    pub fn new_2ex(audio_path: &str, detail_3band: &[u8]) -> Self {
        Self {
            header: PMAI_DEFAULT_HEADER.to_vec(),
            sections: vec![
                AnlzSection {
                    fourcc: *PPTH_FOURCC,
                    raw: serialize_ppth_section(audio_path),
                },
                AnlzSection {
                    fourcc: *PWV7_FOURCC,
                    raw: serialize_pwv7_section(detail_3band),
                },
                AnlzSection {
                    fourcc: *PWV6_FOURCC,
                    raw: serialize_pwv6_section(detail_3band),
                },
                AnlzSection {
                    fourcc: *PWVC_FOURCC,
                    raw: serialize_pwvc_section(),
                },
            ],
        }
    }

    /// Construct a minimal valid Rekordbox `ANLZ0000.DAT` containing `PPTH` and
    /// `PQTZ` sections (fallback only when local audio is unavailable to build
    /// waveform sections).
    pub fn new_minimal(audio_path: &str, beats: &[BeatEntry]) -> Self {
        let ppth = AnlzSection {
            fourcc: *PPTH_FOURCC,
            raw: serialize_ppth_section(audio_path),
        };
        let pqtz = AnlzSection {
            fourcc: *PQTZ_FOURCC,
            raw: serialize_pqtz_section(beats),
        };
        Self {
            header: PMAI_DEFAULT_HEADER.to_vec(),
            sections: vec![ppth, pqtz],
        }
    }

    /// Re-serialize the ANLZ container, updating `PMAI.len_file`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let total_len: usize =
            self.header.len() + self.sections.iter().map(|s| s.raw.len()).sum::<usize>();
        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&self.header);
        if out.len() >= 12 {
            out[8..12].copy_from_slice(&(total_len as u32).to_be_bytes());
        }
        for sec in &self.sections {
            out.extend_from_slice(&sec.raw);
        }
        out
    }

    /// Write this ANLZ container atomically to `path` via a sibling temp file
    /// and rename, creating parent directories if needed.
    pub fn write_atomic(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let bytes = self.to_bytes();
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("ANLZ0000.DAT");
        let tmp_path = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
        {
            let mut f = File::create(&tmp_path)
                .with_context(|| format!("create temp {}", tmp_path.display()))?;
            f.write_all(&bytes)
                .with_context(|| format!("write temp {}", tmp_path.display()))?;
            f.sync_all()
                .with_context(|| format!("sync temp {}", tmp_path.display()))?;
        }
        fs::rename(&tmp_path, path).with_context(|| {
            let _ = fs::remove_file(&tmp_path);
            format!("rename {} -> {}", tmp_path.display(), path.display())
        })?;
        Ok(())
    }
}

/// Serialize a Rekordbox `PPTH` path section (UTF-16BE null-terminated string).
pub fn serialize_ppth_section(audio_path: &str) -> Vec<u8> {
    let mut path_bytes = Vec::with_capacity((audio_path.len() + 1) * 2);
    for unit in audio_path.encode_utf16() {
        path_bytes.extend_from_slice(&unit.to_be_bytes());
    }
    path_bytes.extend_from_slice(&0u16.to_be_bytes());
    let len_header = 16u32;
    let len_path = path_bytes.len() as u32;
    let len_tag = len_header + len_path;
    let mut buf = Vec::with_capacity(len_tag as usize);
    buf.extend_from_slice(PPTH_FOURCC);
    buf.extend_from_slice(&len_header.to_be_bytes());
    buf.extend_from_slice(&len_tag.to_be_bytes());
    buf.extend_from_slice(&len_path.to_be_bytes());
    buf.extend_from_slice(&path_bytes);
    buf
}

/// Parse a raw `PQTZ` section buffer into its beat entries.
pub fn parse_pqtz_section(raw: &[u8]) -> Result<Vec<BeatEntry>> {
    if raw.len() < PQTZ_HEADER_LEN as usize {
        bail!("PQTZ section too short ({} bytes)", raw.len());
    }
    if &raw[0..4] != PQTZ_FOURCC {
        bail!("expected PQTZ fourcc, got {:?}", &raw[0..4]);
    }
    let len_header = read_u32_be(raw, 4)? as usize;
    let len_tag = read_u32_be(raw, 8)? as usize;
    if len_header < PQTZ_HEADER_LEN as usize || len_header > raw.len() || len_tag > raw.len() {
        bail!(
            "invalid PQTZ header/tag lengths: len_header={len_header}, len_tag={len_tag}, raw={}",
            raw.len()
        );
    }
    let num_beats = read_u32_be(raw, 20)? as usize;
    let needed = len_header
        .checked_add(
            num_beats
                .checked_mul(8)
                .ok_or_else(|| anyhow!("PQTZ beat count overflow"))?,
        )
        .ok_or_else(|| anyhow!("PQTZ byte length overflow"))?;
    if needed > len_tag {
        bail!("PQTZ claims {num_beats} beats ({needed} bytes) but len_tag={len_tag}");
    }

    let mut beats = Vec::with_capacity(num_beats);
    let mut off = len_header;
    for _ in 0..num_beats {
        let beat_number = read_u16_be(raw, off)?;
        let tempo_x100 = read_u16_be(raw, off + 2)?;
        let time_ms = read_u32_be(raw, off + 4)?;
        beats.push(BeatEntry {
            beat_number,
            tempo_x100,
            time_ms,
        });
        off += 8;
    }
    Ok(beats)
}

/// Serialize beat entries into a complete big-endian `PQTZ` section.
pub fn serialize_pqtz_section(beats: &[BeatEntry]) -> Vec<u8> {
    let len_tag = PQTZ_HEADER_LEN + (beats.len() as u32) * 8;
    let mut buf = Vec::with_capacity(len_tag as usize);
    buf.extend_from_slice(PQTZ_FOURCC);
    buf.extend_from_slice(&PQTZ_HEADER_LEN.to_be_bytes());
    buf.extend_from_slice(&len_tag.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(&PQTZ_UNKNOWN2_DEFAULT.to_be_bytes());
    buf.extend_from_slice(&(beats.len() as u32).to_be_bytes());
    for b in beats {
        buf.extend_from_slice(&b.beat_number.to_be_bytes());
        buf.extend_from_slice(&b.tempo_x100.to_be_bytes());
        buf.extend_from_slice(&b.time_ms.to_be_bytes());
    }
    buf
}

/// Resample interleaved `[low, mid, high]` (`0..=255`) 150 FPS detail columns to
/// an exact fixed width (`400`, `100`, or `1200`), max-pooling when shrinking
/// and nearest-neighbor stretching for very short tracks.
fn resample_3band_columns(detail: &[u8], target_cols: usize) -> Vec<[u8; 3]> {
    let cols = detail.len() / 3;
    if cols == 0 || target_cols == 0 {
        return vec![[0, 0, 0]; target_cols];
    }
    let mut out = Vec::with_capacity(target_cols);
    if cols <= target_cols {
        for i in 0..target_cols {
            let src = (i * cols) / target_cols;
            let off = src * 3;
            out.push([detail[off], detail[off + 1], detail[off + 2]]);
        }
        return out;
    }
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
        out.push([l, m, h]);
    }
    out
}

#[inline]
fn encode_mono_blue_column(low: u8, mid: u8, high: u8) -> u8 {
    let amp = low.max(mid).max(high);
    let height = ((amp as u16 * 31 + 127) / 255).min(31) as u8;
    let total = low as u32 + mid as u32 + high as u32;
    let whiteness = if total == 0 {
        7
    } else {
        (((mid as u32 + 2 * high as u32) * 7) / (2 * total)).min(7) as u8
    };
    (whiteness << 5) | (height & 0x1f)
}

/// Serialize a Rekordbox `PVBR` VBR index tag (all zeros for lossless/CBR).
pub fn serialize_pvbr_section() -> Vec<u8> {
    let len_header = 16u32;
    let len_tag = 1620u32;
    let mut buf = vec![0u8; len_tag as usize];
    buf[0..4].copy_from_slice(PVBR_FOURCC);
    buf[4..8].copy_from_slice(&len_header.to_be_bytes());
    buf[8..12].copy_from_slice(&len_tag.to_be_bytes());
    buf
}

/// Serialize a Rekordbox `PWAV` 400-column monochrome preview waveform (`.DAT`).
pub fn serialize_pwav_section(detail_3band: &[u8]) -> Vec<u8> {
    let cols = resample_3band_columns(detail_3band, PWAV_COLS);
    let len_header = 20u32;
    let len_tag = len_header + PWAV_COLS as u32;
    let mut buf = Vec::with_capacity(len_tag as usize);
    buf.extend_from_slice(PWAV_FOURCC);
    buf.extend_from_slice(&len_header.to_be_bytes());
    buf.extend_from_slice(&len_tag.to_be_bytes());
    buf.extend_from_slice(&(PWAV_COLS as u32).to_be_bytes());
    buf.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    for [l, m, h] in cols {
        buf.push(encode_mono_blue_column(l, m, h));
    }
    buf
}

/// Serialize a Rekordbox `PWV2` 100-column tiny preview waveform (`.DAT`).
pub fn serialize_pwv2_section(detail_3band: &[u8]) -> Vec<u8> {
    let cols = resample_3band_columns(detail_3band, PWV2_COLS);
    let len_header = 20u32;
    let len_tag = len_header + PWV2_COLS as u32;
    let mut buf = Vec::with_capacity(len_tag as usize);
    buf.extend_from_slice(PWV2_FOURCC);
    buf.extend_from_slice(&len_header.to_be_bytes());
    buf.extend_from_slice(&len_tag.to_be_bytes());
    buf.extend_from_slice(&(PWV2_COLS as u32).to_be_bytes());
    buf.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    for [l, m, h] in cols {
        let amp = l.max(m).max(h);
        buf.push(((amp as u16 * 15 + 127) / 255).min(15) as u8);
    }
    buf
}

/// Serialize an empty Rekordbox `PCOB` cue list (`cue_type`: `1` = hot, `0` = memory).
pub fn serialize_empty_pcob_section(cue_type: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(24);
    buf.extend_from_slice(PCOB_FOURCC);
    buf.extend_from_slice(&24u32.to_be_bytes());
    buf.extend_from_slice(&24u32.to_be_bytes());
    buf.extend_from_slice(&cue_type.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(&0xffff_ffffu32.to_be_bytes());
    buf
}

/// Serialize an empty Rekordbox `PCO2` extended cue list (`cue_type`: `1` = hot, `0` = memory).
pub fn serialize_empty_pco2_section(cue_type: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(20);
    buf.extend_from_slice(PCO2_FOURCC);
    buf.extend_from_slice(&20u32.to_be_bytes());
    buf.extend_from_slice(&20u32.to_be_bytes());
    buf.extend_from_slice(&cue_type.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf
}

/// Serialize a Rekordbox `PWV3` 150 FPS monochrome detail waveform (`.EXT`).
pub fn serialize_pwv3_section(detail_3band: &[u8]) -> Vec<u8> {
    let n = detail_3band.len() / 3;
    let len_header = 24u32;
    let len_tag = len_header + n as u32;
    let mut buf = Vec::with_capacity(len_tag as usize);
    buf.extend_from_slice(PWV3_FOURCC);
    buf.extend_from_slice(&len_header.to_be_bytes());
    buf.extend_from_slice(&len_tag.to_be_bytes());
    buf.extend_from_slice(&1u32.to_be_bytes());
    buf.extend_from_slice(&(n as u32).to_be_bytes());
    buf.extend_from_slice(&DETAIL_FPS_U16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    for &[l, m, h] in detail_3band.as_chunks::<3>().0 {
        buf.push(encode_mono_blue_column(l, m, h));
    }
    buf
}

/// Serialize a Rekordbox `PWV5` 150 FPS RGB color detail waveform (`.EXT`).
pub fn serialize_pwv5_section(detail_3band: &[u8]) -> Vec<u8> {
    let n = detail_3band.len() / 3;
    let len_header = 24u32;
    let len_tag = len_header + (n * 2) as u32;
    let mut buf = Vec::with_capacity(len_tag as usize);
    buf.extend_from_slice(PWV5_FOURCC);
    buf.extend_from_slice(&len_header.to_be_bytes());
    buf.extend_from_slice(&len_tag.to_be_bytes());
    buf.extend_from_slice(&2u32.to_be_bytes());
    buf.extend_from_slice(&(n as u32).to_be_bytes());
    buf.extend_from_slice(&DETAIL_FPS_U16.to_be_bytes());
    // Standard Rekordbox PWV5 trailing header flags observed across formats.
    buf.extend_from_slice(&0x0305u16.to_be_bytes());
    for &[l, m, h] in detail_3band.as_chunks::<3>().0 {
        let max_b = l.max(m).max(h);
        let packed = if max_b == 0 {
            // Exact Rekordbox silence sentinel: r=0, g=0, b=7, height=0.
            0x0380u16
        } else {
            let height = ((max_b as u16 * 31 + 127) / 255).min(31);
            let max_u = max_b as u16;
            let r = ((l as u16 * 7 + max_u / 2) / max_u).min(7);
            let g = ((m as u16 * 7 + max_u / 2) / max_u).min(7);
            let b = ((h as u16 * 7 + max_u / 2) / max_u).min(7);
            (r << 13) | (g << 10) | (b << 7) | (height << 2)
        };
        buf.extend_from_slice(&packed.to_be_bytes());
    }
    buf
}

/// Serialize a Rekordbox `PWV4` 1,200-column RGB color preview waveform (`.EXT`).
pub fn serialize_pwv4_section(detail_3band: &[u8]) -> Vec<u8> {
    let cols = resample_3band_columns(detail_3band, OVERVIEW_1200_COLS);
    let len_header = 24u32;
    let len_tag = len_header + (OVERVIEW_1200_COLS * 6) as u32;
    let mut buf = Vec::with_capacity(len_tag as usize);
    buf.extend_from_slice(PWV4_FOURCC);
    buf.extend_from_slice(&len_header.to_be_bytes());
    buf.extend_from_slice(&len_tag.to_be_bytes());
    buf.extend_from_slice(&6u32.to_be_bytes());
    buf.extend_from_slice(&(OVERVIEW_1200_COLS as u32).to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes());
    for [l, m, h] in cols {
        let l7 = ((l as u16 * 127 + 127) / 255).min(127) as u8;
        let m7 = ((m as u16 * 127 + 127) / 255).min(127) as u8;
        let h7 = ((h as u16 * 127 + 127) / 255).min(127) as u8;
        let d0 = l7.max(m7).max(h7);
        let d1 = if d0 == 0 { 0 } else { 255 - d0 };
        let d2 = l7.max(m7);
        buf.extend_from_slice(&[d0, d1, d2, l7, m7, h7]);
    }
    buf
}

/// Serialize a Rekordbox `PWV7` 150 FPS 3-band detail waveform (`.2EX`).
pub fn serialize_pwv7_section(detail_3band: &[u8]) -> Vec<u8> {
    let n = detail_3band.len() / 3;
    let len_header = 24u32;
    let len_tag = len_header + (n * 3) as u32;
    let mut buf = Vec::with_capacity(len_tag as usize);
    buf.extend_from_slice(PWV7_FOURCC);
    buf.extend_from_slice(&len_header.to_be_bytes());
    buf.extend_from_slice(&len_tag.to_be_bytes());
    buf.extend_from_slice(&3u32.to_be_bytes());
    buf.extend_from_slice(&(n as u32).to_be_bytes());
    buf.extend_from_slice(&DETAIL_FPS_U16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    for &[l, m, h] in detail_3band.as_chunks::<3>().0 {
        buf.push(((l as u16 * 127 + 127) / 255).min(127) as u8);
        buf.push(((m as u16 * 127 + 127) / 255).min(127) as u8);
        buf.push(((h as u16 * 127 + 127) / 255).min(127) as u8);
    }
    buf
}

/// Serialize a Rekordbox `PWV6` 1,200-column 3-band overview waveform (`.2EX`).
pub fn serialize_pwv6_section(detail_3band: &[u8]) -> Vec<u8> {
    let cols = resample_3band_columns(detail_3band, OVERVIEW_1200_COLS);
    let len_header = 20u32;
    let len_tag = len_header + (OVERVIEW_1200_COLS * 3) as u32;
    let mut buf = Vec::with_capacity(len_tag as usize);
    buf.extend_from_slice(PWV6_FOURCC);
    buf.extend_from_slice(&len_header.to_be_bytes());
    buf.extend_from_slice(&len_tag.to_be_bytes());
    buf.extend_from_slice(&3u32.to_be_bytes());
    buf.extend_from_slice(&(OVERVIEW_1200_COLS as u32).to_be_bytes());
    // Match Rekordbox's typical PWV6 7-bit overview dynamic range (~0..=80)
    // so CDJ-3000 and Rekordbox overview strips are not over-saturated.
    for [l, m, h] in cols {
        buf.push(((l as u16 * 80 + 127) / 255).min(127) as u8);
        buf.push(((m as u16 * 80 + 127) / 255).min(127) as u8);
        buf.push(((h as u16 * 80 + 127) / 255).min(127) as u8);
    }
    buf
}

/// Serialize a Rekordbox `PWVC` 3-band scaling tag (`.2EX`).
pub fn serialize_pwvc_section() -> Vec<u8> {
    let mut buf = Vec::with_capacity(20);
    buf.extend_from_slice(PWVC_FOURCC);
    buf.extend_from_slice(&14u32.to_be_bytes());
    buf.extend_from_slice(&20u32.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    for scale in [100u16, 100u16, 100u16] {
        buf.extend_from_slice(&scale.to_be_bytes());
    }
    buf
}

impl GridStats {
    pub fn from_beats(beats: &[BeatEntry]) -> Self {
        if beats.is_empty() {
            return Self {
                num_beats: 0,
                is_constant_bpm: false,
                median_bpm: 0.0,
                bpm_min: 0.0,
                bpm_max: 0.0,
                bpm_std: 0.0,
                num_tempo_changes: 0,
                rms_phase_residual_ms: 0.0,
                max_phase_residual_ms: 0.0,
                has_downbeats: false,
            };
        }

        let mut bpms: Vec<f64> = beats.iter().map(|b| b.tempo_x100 as f64 / 100.0).collect();
        let mean_bpm = bpms.iter().sum::<f64>() / bpms.len() as f64;
        let var_bpm = bpms.iter().map(|x| (x - mean_bpm).powi(2)).sum::<f64>() / bpms.len() as f64;
        let bpm_std = var_bpm.sqrt();

        let num_tempo_changes = beats
            .windows(2)
            .filter(|w| w[0].tempo_x100.abs_diff(w[1].tempo_x100) > 5)
            .count();

        bpms.sort_by(|a, b| a.total_cmp(b));
        let median_bpm = bpms[bpms.len() / 2];
        let bpm_min = bpms[0];
        let bpm_max = *bpms.last().unwrap();

        // Linear fit t_k = a + b * k to measure global deviation from a single
        // constant-BPM grid.
        let (rms_phase_residual_ms, max_phase_residual_ms) = if beats.len() >= 2 {
            let n = beats.len() as f64;
            let mean_k = (n - 1.0) / 2.0;
            let mean_t = beats.iter().map(|b| b.time_ms as f64).sum::<f64>() / n;
            let mut num = 0.0;
            let mut den = 0.0;
            for (i, b) in beats.iter().enumerate() {
                let dk = i as f64 - mean_k;
                let dt = b.time_ms as f64 - mean_t;
                num += dk * dt;
                den += dk * dk;
            }
            let slope = if den > 0.0 { num / den } else { 0.0 };
            let intercept = mean_t - slope * mean_k;
            let mut sq_sum = 0.0;
            let mut max_err = 0.0f64;
            for (i, b) in beats.iter().enumerate() {
                let pred = intercept + slope * i as f64;
                let err = (b.time_ms as f64 - pred).abs();
                sq_sum += err * err;
                if err > max_err {
                    max_err = err;
                }
            }
            ((sq_sum / n).sqrt(), max_err)
        } else {
            (0.0, 0.0)
        };

        let has_downbeats = beats.iter().any(|b| b.beat_number == 1);
        let is_constant_bpm = num_tempo_changes == 0 && max_phase_residual_ms <= 15.0;

        Self {
            num_beats: beats.len(),
            is_constant_bpm,
            median_bpm,
            bpm_min,
            bpm_max,
            bpm_std,
            num_tempo_changes,
            rms_phase_residual_ms,
            max_phase_residual_ms,
            has_downbeats,
        }
    }
}

fn read_u16_be(buf: &[u8], off: usize) -> Result<u16> {
    let bytes: [u8; 2] = buf
        .get(off..off + 2)
        .ok_or_else(|| anyhow!("unexpected EOF reading u16 at {off}"))?
        .try_into()?;
    Ok(u16::from_be_bytes(bytes))
}

fn read_u32_be(buf: &[u8], off: usize) -> Result<u32> {
    let bytes: [u8; 4] = buf
        .get(off..off + 4)
        .ok_or_else(|| anyhow!("unexpected EOF reading u32 at {off}"))?
        .try_into()?;
    Ok(u32::from_be_bytes(bytes))
}

// ----------------------------------------------------------------------------
// Read-only Rekordbox training-data exporter (`rekord-ripper export-grids`)
// ----------------------------------------------------------------------------

pub struct ExportGridsOpts {
    pub out: Option<PathBuf>,
    pub query: Option<String>,
    pub locked_only: bool,
    pub limit: Option<usize>,
    pub source_label: String,
    pub cloud_roots: Vec<PathBuf>,
}

#[derive(Debug, Default)]
pub struct ExportSummary {
    pub exported: usize,
    pub constant_bpm: usize,
    pub dynamic_bpm: usize,
    pub with_cues: usize,
    pub skipped_unlocked: usize,
    pub skipped_no_local_file: usize,
    pub skipped_no_anlz: usize,
    pub skipped_no_pqtz: usize,
    pub skipped_parse_error: usize,
}

#[derive(Debug, Serialize)]
struct ExportedCue {
    ms: i64,
    end_ms: Option<i64>,
    kind: i64,
    is_hot: bool,
}

impl From<CueMark> for ExportedCue {
    fn from(c: CueMark) -> Self {
        Self {
            ms: c.ms,
            end_ms: c.end_ms,
            kind: c.kind,
            is_hot: c.hot(),
        }
    }
}

#[derive(Debug, Serialize)]
struct ExportedTrack {
    source: String,
    track_id: String,
    uuid: String,
    title: Option<String>,
    artist: Option<String>,
    genre: Option<String>,
    audio_path: String,
    file_type: Option<i64>,
    file_type_name: String,
    length_secs: Option<i64>,
    bpm_x100: Option<i64>,
    is_locked: bool,
    anlz_path: String,
    grid_stats: GridStats,
    beats: Vec<BeatEntry>,
    cues: Vec<ExportedCue>,
}

struct DbTrackRow {
    id: String,
    uuid: String,
    title: Option<String>,
    artist: Option<String>,
    genre: Option<String>,
    folder_path: Option<String>,
    org_folder_path: Option<String>,
    file_type: Option<i64>,
    service_id: Option<i64>,
    bpm: Option<i64>,
    length: Option<i64>,
    analysed: Option<i64>,
    analysis_data_path: Option<String>,
    cue_count: i64,
}

impl DbTrackRow {
    fn from_row(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("ID")?,
            uuid: r.get("UUID")?,
            title: r.get("Title")?,
            artist: r.get("ArtistName")?,
            genre: r.get("GenreName")?,
            folder_path: r.get("FolderPath")?,
            org_folder_path: r.get("OrgFolderPath")?,
            file_type: r.get("FileType")?,
            service_id: r.get("ServiceID")?,
            bpm: r.get("BPM")?,
            length: r.get("Length")?,
            analysed: r.get("Analysed")?,
            analysis_data_path: r.get("AnalysisDataPath")?,
            cue_count: r.get("cue_count")?,
        })
    }

    fn is_locked(&self) -> bool {
        self.analysed.unwrap_or(0) & 0x80 != 0
    }

    fn resolve_audio_path(&self, cloud_roots: &[PathBuf]) -> Option<String> {
        let candidates = [self.folder_path.as_deref(), self.org_folder_path.as_deref()];
        for p in candidates.into_iter().flatten() {
            if (p.starts_with('/') || p.contains(":\\") || p.contains(":/"))
                && Path::new(p).exists()
            {
                return Some(p.to_owned());
            }
        }
        for root in cloud_roots {
            for p in candidates.into_iter().flatten() {
                let rel = p.trim_start_matches('/');
                if rel.is_empty() {
                    continue;
                }
                let joined = root.join(rel);
                if joined.exists() {
                    return Some(joined.to_string_lossy().into_owned());
                }
            }
        }
        None
    }

    fn tags(&self) -> String {
        let path = self.folder_path.as_deref();
        let org = origin(self.file_type, path, self.service_id);
        track_tags(TrackFacts {
            origin: org,
            file_type: self.file_type,
            cue_count: self.cue_count,
            locked: self.is_locked(),
            present: presence::check(org, path),
        })
    }
}

/// Export Rekordbox beat grids (`PQTZ`) and cues (`djmdCue`) as JSONL.
pub fn export_grids(db: &MasterDb, opts: &ExportGridsOpts) -> Result<ExportSummary> {
    let parsed_query = opts.query.as_deref().map(Query::parse);
    let playlists = match &parsed_query {
        Some(q) if q.touches_playlists() => {
            crate::playlists::blobs_by_track(db).unwrap_or_default()
        }
        _ => HashMap::new(),
    };

    let sql = "
        SELECT c.ID, c.UUID, c.Title, c.FolderPath, c.OrgFolderPath,
               c.FileType, c.ServiceID, c.BPM, c.Length, c.Analysed,
               c.AnalysisDataPath, a.Name AS ArtistName, g.Name AS GenreName,
               (SELECT COUNT(*) FROM djmdCue
                 WHERE ContentID = c.ID
                   AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)) AS cue_count
        FROM djmdContent c
        LEFT JOIN djmdArtist a ON a.ID = c.ArtistID
        LEFT JOIN djmdGenre g ON g.ID = c.GenreID
        WHERE (c.rb_local_deleted = 0 OR c.rb_local_deleted IS NULL)
        ORDER BY c.ID";

    let mut stmt = db.conn.prepare(sql)?;
    let rows = stmt.query_map([], DbTrackRow::from_row)?;

    let mut writer: Box<dyn Write> = match &opts.out {
        Some(path) if path.as_os_str() != "-" => {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            Box::new(BufWriter::new(
                File::create(path).with_context(|| format!("create {}", path.display()))?,
            ))
        }
        _ => Box::new(BufWriter::new(std::io::stdout().lock())),
    };

    let mut summary = ExportSummary::default();
    for row in rows {
        if let Some(lim) = opts.limit
            && summary.exported >= lim
        {
            break;
        }
        let t = row.map_err(|e| anyhow!("query failed: {e}"))?;

        if let Some(q) = &parsed_query {
            let text = text_blob(
                t.title.as_deref().unwrap_or_default(),
                t.artist.as_deref().unwrap_or_default(),
            );
            let tags = t.tags();
            let fields = Fields {
                text: &text,
                playlists: playlists.get(&t.id).map(String::as_str).unwrap_or_default(),
                tags: &tags,
                bpm: t.bpm,
                length: t.length,
            };
            if !q.matches(fields) {
                continue;
            }
        }

        let is_locked = t.is_locked();
        if opts.locked_only && !is_locked {
            summary.skipped_unlocked += 1;
            continue;
        }

        let Some(audio_path) = t.resolve_audio_path(&opts.cloud_roots) else {
            summary.skipped_no_local_file += 1;
            continue;
        };

        let Some(rel_anlz) = t.analysis_data_path.as_deref().filter(|s| !s.is_empty()) else {
            summary.skipped_no_anlz += 1;
            continue;
        };
        let abs_anlz = db.resolve_analysis_path(rel_anlz);
        if !abs_anlz.exists() {
            summary.skipped_no_anlz += 1;
            continue;
        }

        let parsed = match AnlzFile::open(&abs_anlz) {
            Ok(a) => a,
            Err(_) => {
                summary.skipped_parse_error += 1;
                continue;
            }
        };
        let beats = match parsed.beat_grid() {
            Ok(Some(b)) if !b.is_empty() => b,
            Ok(_) => {
                summary.skipped_no_pqtz += 1;
                continue;
            }
            Err(_) => {
                summary.skipped_parse_error += 1;
                continue;
            }
        };

        let stats = GridStats::from_beats(&beats);
        let cues: Vec<ExportedCue> = cue_marks(db, &t.id)?
            .into_iter()
            .map(ExportedCue::from)
            .collect();

        if stats.is_constant_bpm {
            summary.constant_bpm += 1;
        } else {
            summary.dynamic_bpm += 1;
        }
        if !cues.is_empty() {
            summary.with_cues += 1;
        }

        let rec = ExportedTrack {
            source: opts.source_label.clone(),
            track_id: t.id,
            uuid: t.uuid,
            title: t.title,
            artist: t.artist,
            genre: t.genre,
            audio_path,
            file_type: t.file_type,
            file_type_name: file_type_name(t.file_type).to_string(),
            length_secs: t.length,
            bpm_x100: t.bpm,
            is_locked,
            anlz_path: abs_anlz.display().to_string(),
            grid_stats: stats,
            beats,
            cues,
        };
        serde_json::to_writer(&mut writer, &rec)?;
        writeln!(writer)?;
        summary.exported += 1;
    }

    writer.flush()?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_synthetic_anlz(beats: &[BeatEntry]) -> Vec<u8> {
        // Minimal 28-byte PMAI header + a dummy PPTH section + PQTZ + dummy PWAV
        let mut ppth = Vec::new();
        ppth.extend_from_slice(b"PPTH");
        ppth.extend_from_slice(&16u32.to_be_bytes()); // len_header
        ppth.extend_from_slice(&20u32.to_be_bytes()); // len_tag
        ppth.extend_from_slice(&4u32.to_be_bytes()); // len_path
        ppth.extend_from_slice(b"test");

        let pqtz = serialize_pqtz_section(beats);

        let mut pwav = Vec::new();
        pwav.extend_from_slice(b"PWAV");
        pwav.extend_from_slice(&20u32.to_be_bytes());
        pwav.extend_from_slice(&24u32.to_be_bytes());
        pwav.extend_from_slice(&[0u8; 12]);

        let total = 28 + ppth.len() + pqtz.len() + pwav.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(PMAI_MAGIC);
        out.extend_from_slice(&28u32.to_be_bytes());
        out.extend_from_slice(&(total as u32).to_be_bytes());
        out.extend_from_slice(&[0u8; 16]);
        out.extend_from_slice(&ppth);
        out.extend_from_slice(&pqtz);
        out.extend_from_slice(&pwav);
        out
    }

    #[test]
    fn parses_constant_pqtz_and_round_trips_losslessly() {
        // 120.00 BPM -> 500 ms per beat
        let beats: Vec<BeatEntry> = (0..16)
            .map(|i| BeatEntry {
                beat_number: (i % 4 + 1) as u16,
                tempo_x100: 12000,
                time_ms: 100 + i * 500,
            })
            .collect();
        let raw = make_synthetic_anlz(&beats);
        let parsed = AnlzFile::parse(&raw).unwrap();
        assert_eq!(parsed.sections.len(), 3);
        assert_eq!(&parsed.sections[0].fourcc, b"PPTH");
        assert_eq!(&parsed.sections[1].fourcc, b"PQTZ");
        assert_eq!(&parsed.sections[2].fourcc, b"PWAV");

        let got = parsed.beat_grid().unwrap().unwrap();
        assert_eq!(got, beats);
        assert_eq!(parsed.to_bytes(), raw);

        let stats = GridStats::from_beats(&got);
        assert!(stats.is_constant_bpm);
        assert_eq!(stats.num_beats, 16);
        assert!((stats.median_bpm - 120.0).abs() < 1e-6);
        assert_eq!(stats.num_tempo_changes, 0);
        assert!(stats.max_phase_residual_ms < 1e-6);
        assert!(stats.has_downbeats);
    }

    #[test]
    fn detects_dynamic_tempo_shift_and_replaces_pqtz_preserving_other_tags() {
        let mut beats = Vec::new();
        let mut t = 200u32;
        for i in 0..8 {
            beats.push(BeatEntry {
                beat_number: (i % 4 + 1) as u16,
                tempo_x100: 12000,
                time_ms: t,
            });
            t += 500;
        }
        for i in 0..8 {
            beats.push(BeatEntry {
                beat_number: (i % 4 + 1) as u16,
                tempo_x100: 13000,
                time_ms: t,
            });
            t += 462;
        }

        let raw = make_synthetic_anlz(&beats);
        let mut anlz = AnlzFile::parse(&raw).unwrap();
        let stats = GridStats::from_beats(&anlz.beat_grid().unwrap().unwrap());
        assert!(!stats.is_constant_bpm);
        assert_eq!(stats.num_tempo_changes, 1);
        assert!((stats.bpm_min - 120.0).abs() < 1e-6);
        assert!((stats.bpm_max - 130.0).abs() < 1e-6);

        let replacement = vec![
            BeatEntry {
                beat_number: 1,
                tempo_x100: 12800,
                time_ms: 50,
            },
            BeatEntry {
                beat_number: 2,
                tempo_x100: 12800,
                time_ms: 519,
            },
        ];
        anlz.replace_pqtz(&replacement);
        let reparsed = AnlzFile::parse(&anlz.to_bytes()).unwrap();
        assert_eq!(reparsed.sections.len(), 3);
        assert_eq!(&reparsed.sections[0].fourcc, b"PPTH");
        assert_eq!(&reparsed.sections[2].fourcc, b"PWAV");
        assert_eq!(reparsed.beat_grid().unwrap().unwrap(), replacement);
    }

    #[test]
    fn constructs_minimal_anlz_and_writes_atomically() {
        let beats = vec![
            BeatEntry {
                beat_number: 1,
                tempo_x100: 12400,
                time_ms: 120,
            },
            BeatEntry {
                beat_number: 2,
                tempo_x100: 12400,
                time_ms: 604,
            },
            BeatEntry {
                beat_number: 3,
                tempo_x100: 12400,
                time_ms: 1088,
            },
        ];
        let anlz = AnlzFile::new_minimal("/Users/dj/Music/test.flac", &beats);
        let bytes = anlz.to_bytes();
        // Verify real Rekordbox PQTZ unknown2 constant (0x0008_0000)
        let pqtz = anlz.sections.iter().find(|s| &s.fourcc == b"PQTZ").unwrap();
        assert_eq!(read_u32_be(&pqtz.raw, 16).unwrap(), 0x0008_0000);

        let dir =
            std::env::temp_dir().join(format!("rekord_ripper_anlz_test_{}", std::process::id()));
        let path = dir.join("ANLZ0000.DAT");
        anlz.write_atomic(&path).unwrap();
        let loaded = AnlzFile::open(&path).unwrap();
        assert_eq!(loaded.to_bytes(), bytes);
        assert_eq!(loaded.sections.len(), 2);
        assert_eq!(&loaded.sections[0].fourcc, b"PPTH");
        assert_eq!(&loaded.sections[1].fourcc, b"PQTZ");
        assert_eq!(loaded.beat_grid().unwrap().unwrap(), beats);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn removes_pqt2_and_parses_pwv7_pwv6_waveforms() {
        let mut pqt2 = Vec::new();
        pqt2.extend_from_slice(b"PQT2");
        pqt2.extend_from_slice(&16u32.to_be_bytes());
        pqt2.extend_from_slice(&20u32.to_be_bytes());
        pqt2.extend_from_slice(&[0u8; 8]);

        let mut pwv7 = Vec::new();
        pwv7.extend_from_slice(b"PWV7");
        pwv7.extend_from_slice(&24u32.to_be_bytes());
        pwv7.extend_from_slice(&30u32.to_be_bytes()); // 24 + 2*3
        pwv7.extend_from_slice(&3u32.to_be_bytes()); // len_entry
        pwv7.extend_from_slice(&2u32.to_be_bytes()); // len_entries
        pwv7.extend_from_slice(&150u16.to_be_bytes()); // fps
        pwv7.extend_from_slice(&0u16.to_be_bytes());
        // 7-bit (low, mid, high) triplets
        pwv7.extend_from_slice(&[127, 64, 0, 0, 127, 64]);

        let mut pwv6 = Vec::new();
        pwv6.extend_from_slice(b"PWV6");
        pwv6.extend_from_slice(&20u32.to_be_bytes());
        pwv6.extend_from_slice(&23u32.to_be_bytes()); // 20 + 1*3
        pwv6.extend_from_slice(&3u32.to_be_bytes());
        pwv6.extend_from_slice(&1u32.to_be_bytes());
        pwv6.extend_from_slice(&[64, 32, 16]);

        let total = 28 + pqt2.len() + pwv7.len() + pwv6.len();
        let mut raw = Vec::with_capacity(total);
        raw.extend_from_slice(&PMAI_DEFAULT_HEADER);
        raw[8..12].copy_from_slice(&(total as u32).to_be_bytes());
        raw.extend_from_slice(&pqt2);
        raw.extend_from_slice(&pwv7);
        raw.extend_from_slice(&pwv6);

        let mut anlz = AnlzFile::parse(&raw).unwrap();
        assert_eq!(
            anlz.pwv7_detail_3band(),
            Some((150.0, vec![255, 129, 0, 0, 255, 129]))
        );
        assert_eq!(anlz.pwv6_overview_3band(), Some(vec![255, 128, 64]));
        assert!(anlz.remove_section(b"PQT2"));
        assert!(!anlz.remove_section(b"PQT2"));
        let reparsed = AnlzFile::parse(&anlz.to_bytes()).unwrap();
        assert_eq!(reparsed.sections.len(), 2);
        assert_eq!(&reparsed.sections[0].fourcc, b"PWV7");
        assert_eq!(&reparsed.sections[1].fourcc, b"PWV6");
    }

    #[test]
    fn rejects_truncated_or_non_pmai_buffers() {
        assert!(AnlzFile::parse(b"NOPE00000000").is_err());
        assert!(AnlzFile::parse(b"PMAI").is_err());

        // Claim 10 beats in a 24-byte tag
        let mut bad = Vec::new();
        bad.extend_from_slice(PQTZ_FOURCC);
        bad.extend_from_slice(&24u32.to_be_bytes());
        bad.extend_from_slice(&24u32.to_be_bytes());
        bad.extend_from_slice(&0u32.to_be_bytes());
        bad.extend_from_slice(&0u32.to_be_bytes());
        bad.extend_from_slice(&10u32.to_be_bytes());
        assert!(parse_pqtz_section(&bad).is_err());
    }

    #[test]
    fn generates_complete_dat_ext_2ex_and_round_trips_waveforms() {
        let beats = vec![
            BeatEntry {
                beat_number: 1,
                tempo_x100: 16000,
                time_ms: 95,
            },
            BeatEntry {
                beat_number: 2,
                tempo_x100: 16000,
                time_ms: 470,
            },
        ];
        // Test both normal (>1200 frames) and very short (<100 frames) tracks.
        for n_frames in [1500usize, 45usize] {
            let mut detail = Vec::with_capacity(n_frames * 3);
            for i in 0..n_frames {
                if i == 0 {
                    detail.extend_from_slice(&[0, 0, 0]);
                } else {
                    detail.extend_from_slice(&[
                        ((i * 13) % 256) as u8,
                        ((i * 7) % 256) as u8,
                        ((i * 3) % 256) as u8,
                    ]);
                }
            }

            let dat = AnlzFile::parse(
                &AnlzFile::new_dat("/Users/dj/Music/track.flac", &beats, &detail).to_bytes(),
            )
            .unwrap();
            let dat_fourccs: Vec<&[u8; 4]> = dat.sections.iter().map(|s| &s.fourcc).collect();
            assert_eq!(
                dat_fourccs,
                vec![
                    b"PPTH", b"PVBR", b"PQTZ", b"PWAV", b"PWV2", b"PCOB", b"PCOB"
                ]
            );
            assert!(dat.has_dat_waveforms());
            assert_eq!(dat.sections[1].raw.len(), 1620);
            assert_eq!(dat.sections[3].raw.len(), 420);
            assert_eq!(dat.sections[4].raw.len(), 120);
            assert_eq!(dat.beat_grid().unwrap().unwrap(), beats);

            let ext = AnlzFile::parse(
                &AnlzFile::new_ext("/Users/dj/Music/track.flac", &detail).to_bytes(),
            )
            .unwrap();
            let ext_fourccs: Vec<&[u8; 4]> = ext.sections.iter().map(|s| &s.fourcc).collect();
            assert_eq!(
                ext_fourccs,
                vec![
                    b"PPTH", b"PWV3", b"PCOB", b"PCOB", b"PCO2", b"PCO2", b"PWV5", b"PWV4"
                ]
            );
            assert!(ext.has_ext_waveforms());
            assert_eq!(ext.sections[1].raw.len(), 24 + n_frames);
            assert_eq!(ext.sections[6].raw.len(), 24 + n_frames * 2);
            assert_eq!(ext.sections[7].raw.len(), 7224);
            let (fps5, wf5) = ext.pwv5_detail_color().unwrap();
            assert_eq!(fps5, 150.0);
            assert_eq!(wf5.len(), n_frames * 3);
            assert_eq!(ext.pwv4_overview_color().unwrap().len(), 1200 * 3);

            let two_ex = AnlzFile::parse(
                &AnlzFile::new_2ex("/Users/dj/Music/track.flac", &detail).to_bytes(),
            )
            .unwrap();
            let two_ex_fourccs: Vec<&[u8; 4]> = two_ex.sections.iter().map(|s| &s.fourcc).collect();
            assert_eq!(two_ex_fourccs, vec![b"PPTH", b"PWV7", b"PWV6", b"PWVC"]);
            assert!(two_ex.has_2ex_waveforms());
            assert_eq!(two_ex.sections[1].raw.len(), 24 + n_frames * 3);
            assert_eq!(two_ex.sections[2].raw.len(), 3620);
            assert_eq!(two_ex.sections[3].raw.len(), 20);
            let (fps7, wf7) = two_ex.pwv7_detail_3band().unwrap();
            assert_eq!(fps7, 150.0);
            assert_eq!(wf7.len(), n_frames * 3);
            assert_eq!(two_ex.pwv6_overview_3band().unwrap().len(), 1200 * 3);
        }

        // Healing a bare new_minimal .DAT adds missing sections and refreshes PPTH.
        let mut minimal = AnlzFile::new_minimal("/old/Downloads/song.flac", &beats);
        assert!(!minimal.has_dat_waveforms());
        minimal.ensure_dat_sections("/Users/dj/Music/song.flac", &[120, 80, 40]);
        let healed = AnlzFile::parse(&minimal.to_bytes()).unwrap();
        assert!(healed.has_dat_waveforms());
        assert!(healed.has_section(b"PVBR"));
        assert!(healed.has_section(b"PCOB"));
        assert_eq!(healed.beat_grid().unwrap().unwrap(), beats);
    }
}
