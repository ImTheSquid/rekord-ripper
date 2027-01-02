//! Safe Rekordbox batch beat-grid analysis & write-back (`ANLZ0000.DAT` + `master.db`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use rusqlite::{Row, params};
use serde::Serialize;
use uuid::Uuid;

use crate::analysis::derive_anlz_path;
use crate::anlz::{AnlzFile, BeatEntry};
use crate::db::{MasterDb, now_db_string};
use crate::format::{TrackFacts, origin, track_tags};
use crate::paths;
use crate::phaseit::audio::decode_to_mono_22k;
use crate::phaseit::decoder::{DecodeMode, DecodedGrid};
use crate::phaseit::model::{AnalysisOutput, PhaseItEngine};
use crate::phaseit::waveform::{
    MixerGain, compute_mixer_gain_from_mono, compute_waveform_from_mono,
};
use crate::presence;
use crate::query::{Fields, Query, text_blob};

/// Standard Rekordbox `djmdContent.Analysed` bits (`0x01` grid/preview, `0x08`
/// `.EXT` color waveforms, `0x20` `.2EX` 3-band waveforms, `0x40` extended)
/// matching tracks ready for Rekordbox USB export.
pub const ANALYSED_COMPLETE_BITS: i64 = 0x69;

/// True when any required Rekordbox analysis file or waveform section (`.DAT`
/// `PWAV`/`PWV2`, `.EXT` `PWV3`/`PWV4`/`PWV5`, `.2EX` `PWV6`/`PWV7`) is missing.
pub fn anlz_needs_waveforms(dat_path: &Path) -> bool {
    let dat_ok = dat_path.exists() && AnlzFile::open(dat_path).is_ok_and(|a| a.has_dat_waveforms());
    if !dat_ok {
        return true;
    }
    let ext_path = dat_path.with_extension("EXT");
    let ext_ok =
        ext_path.exists() && AnlzFile::open(&ext_path).is_ok_and(|a| a.has_ext_waveforms());
    if !ext_ok {
        return true;
    }
    let two_ex_path = dat_path.with_extension("2EX");
    let two_ex_ok =
        two_ex_path.exists() && AnlzFile::open(&two_ex_path).is_ok_and(|a| a.has_2ex_waveforms());
    !two_ex_ok
}

/// Run PhaseIt on `audio_path` and—whenever `.DAT`/`.EXT`/`.2EX` waveforms are
/// missing—also compute 150 FPS 3-band waveforms and `djmdMixerParam` gain from
/// the same decoded mono buffer so we never decode the audio file twice.
pub fn analyze_for_anlz(
    engine: &mut PhaseItEngine,
    audio_path: &Path,
    target_anlz_abs: &Path,
    mode: DecodeMode,
) -> Result<(AnalysisOutput, Option<Vec<u8>>, Option<MixerGain>)> {
    if anlz_needs_waveforms(target_anlz_abs) {
        let mono = decode_to_mono_22k(audio_path)?;
        let out = engine.analyze_mono(&mono, mode)?;
        let wf = compute_waveform_from_mono(&mono);
        let gain = compute_mixer_gain_from_mono(&mono);
        Ok((out, Some(wf.detail), Some(gain)))
    } else {
        let out = engine.analyze_file(audio_path, mode)?;
        Ok((out, None, None))
    }
}

/// Selection options for library-mode `rekord-ripper analyze`.
pub struct SelectOpts {
    pub query: Option<String>,
    pub include_locked: bool,
    pub limit: Option<usize>,
    pub cloud_roots: Vec<PathBuf>,
}

/// Candidate track loaded from `master.db` for PhaseIt analysis.
#[derive(Debug, Clone)]
pub struct TrackCandidate {
    pub id: String,
    pub uuid: String,
    pub title: String,
    pub artist: String,
    pub audio_path: PathBuf,
    pub db_folder_path: String,
    pub old_bpm_x100: Option<i64>,
    pub old_analysed: i64,
    pub old_anlz_rel: Option<String>,
    pub is_locked: bool,
}

#[derive(Debug, Default)]
pub struct SelectionReport {
    pub candidates: Vec<TrackCandidate>,
    pub skipped_locked: usize,
    pub skipped_no_local_file: usize,
}

/// Planned write-back for one analyzed track.
#[derive(Debug, Clone, Serialize)]
pub struct TrackAnalysisPlan {
    pub track_id: String,
    pub uuid: String,
    pub title: String,
    pub artist: String,
    pub audio_path: String,
    pub old_bpm: Option<f64>,
    pub new_bpm: f64,
    pub new_bpm_x100: i64,
    pub regime: String,
    pub dominant_meter: u16,
    pub num_beats: usize,
    pub anchors_sec: Vec<f64>,
    pub target_anlz_rel: String,
    pub target_anlz_abs: PathBuf,
    pub anlz_exists: bool,
    pub old_analysed: i64,
    pub new_analysed: i64,
    pub db_folder_path: String,
    #[serde(skip)]
    pub pqtz_beats: Vec<BeatEntry>,
    #[serde(skip)]
    pub grid: DecodedGrid,
    /// Precomputed 150 FPS 3-band waveform detail (`[low, mid, high]` bytes)
    /// used to generate missing `.DAT`/`.EXT`/`.2EX` sections without re-decoding.
    #[serde(skip)]
    pub waveform_detail: Option<Vec<u8>>,
    /// Precomputed Rekordbox auto-gain/peak values for `djmdMixerParam`.
    #[serde(skip)]
    pub mixer_gain: Option<MixerGain>,
}

struct DbTrackRow {
    id: String,
    uuid: String,
    title: Option<String>,
    artist: Option<String>,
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

    fn resolve_audio_path(&self, cloud_roots: &[PathBuf]) -> Option<PathBuf> {
        let candidates = [self.folder_path.as_deref(), self.org_folder_path.as_deref()];
        for p in candidates.into_iter().flatten() {
            if (p.starts_with('/') || p.contains(":\\") || p.contains(":/"))
                && Path::new(p).exists()
            {
                return Some(PathBuf::from(p));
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
                    return Some(joined);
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

/// Select library tracks matching `opts.query` (numeric ID or search query).
pub fn select_tracks(db: &MasterDb, opts: &SelectOpts) -> Result<SelectionReport> {
    let mut cloud_roots = opts.cloud_roots.clone();
    if let Some(auto_cloud) = paths::cloud_sync_root()
        && !cloud_roots.contains(&auto_cloud)
    {
        cloud_roots.push(auto_cloud);
    }

    let trimmed_query = opts
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Exact numeric ID shortcut (same UX as `rekord-ripper dump <ID>`)
    let exact_id: Option<&str> = trimmed_query.filter(|q| q.chars().all(|c| c.is_ascii_digit()));
    let parsed_query = match (exact_id, trimmed_query) {
        (None, Some(q)) => Some(Query::parse(q)),
        _ => None,
    };
    let playlists = match &parsed_query {
        Some(q) if q.touches_playlists() => {
            crate::playlists::blobs_by_track(db).unwrap_or_default()
        }
        _ => HashMap::new(),
    };

    let sql = "
        SELECT c.ID, c.UUID, c.Title, c.FolderPath, c.OrgFolderPath,
               c.FileType, c.ServiceID, c.BPM, c.Length, c.Analysed,
               c.AnalysisDataPath, a.Name AS ArtistName,
               (SELECT COUNT(*) FROM djmdCue
                 WHERE ContentID = c.ID
                   AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)) AS cue_count
        FROM djmdContent c
        LEFT JOIN djmdArtist a ON a.ID = c.ArtistID
        WHERE (c.rb_local_deleted = 0 OR c.rb_local_deleted IS NULL)
        ORDER BY c.ID";

    let mut stmt = db.conn.prepare(sql)?;
    let rows = stmt.query_map([], DbTrackRow::from_row)?;

    let mut report = SelectionReport::default();
    for row in rows {
        if let Some(lim) = opts.limit
            && report.candidates.len() >= lim
        {
            break;
        }
        let t = row.map_err(|e| anyhow!("query failed: {e}"))?;

        if let Some(id) = exact_id {
            if t.id != id {
                continue;
            }
        } else if let Some(q) = &parsed_query {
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
        if is_locked && !opts.include_locked {
            report.skipped_locked += 1;
            continue;
        }

        let Some(audio_path) = t.resolve_audio_path(&cloud_roots) else {
            report.skipped_no_local_file += 1;
            continue;
        };

        let db_folder_path = t
            .folder_path
            .clone()
            .unwrap_or_else(|| audio_path.to_string_lossy().into_owned());

        report.candidates.push(TrackCandidate {
            id: t.id,
            uuid: t.uuid,
            title: t.title.unwrap_or_else(|| "?".into()),
            artist: t.artist.unwrap_or_else(|| "?".into()),
            audio_path,
            db_folder_path,
            old_bpm_x100: t.bpm,
            old_analysed: t.analysed.unwrap_or(0),
            old_anlz_rel: t.analysis_data_path.filter(|s| !s.is_empty()),
            is_locked,
        });
    }

    Ok(report)
}

/// Analyze one library candidate with PhaseIt and build its write-back plan.
pub fn plan_track(
    db: &MasterDb,
    engine: &mut PhaseItEngine,
    track: &TrackCandidate,
    mode: DecodeMode,
    lock: bool,
) -> Result<TrackAnalysisPlan> {
    let target_anlz_rel = track
        .old_anlz_rel
        .clone()
        .unwrap_or_else(|| derive_anlz_path(&track.uuid));
    let target_anlz_abs = db.resolve_analysis_path(&target_anlz_rel);
    let anlz_exists = target_anlz_abs.exists();

    let (out, waveform_detail, mixer_gain) =
        analyze_for_anlz(engine, &track.audio_path, &target_anlz_abs, mode)?;
    if out.grid.beats.is_empty() {
        bail!(
            "PhaseIt produced 0 beats for track {} ({})",
            track.id,
            track.title
        );
    }

    let mut new_analysed = track.old_analysed | ANALYSED_COMPLETE_BITS;
    if lock {
        new_analysed |= 0x80;
    }

    let pqtz_beats = out.grid.to_pqtz_beats();
    let new_bpm = out.grid.median_bpm;
    let new_bpm_x100 = out.grid.median_bpm_x100();

    Ok(TrackAnalysisPlan {
        track_id: track.id.clone(),
        uuid: track.uuid.clone(),
        title: track.title.clone(),
        artist: track.artist.clone(),
        audio_path: track.audio_path.display().to_string(),
        old_bpm: track.old_bpm_x100.map(|v| v as f64 / 100.0),
        new_bpm,
        new_bpm_x100,
        regime: out.grid.regime.clone(),
        dominant_meter: out.grid.dominant_meter,
        num_beats: pqtz_beats.len(),
        anchors_sec: out.grid.anchors_sec.clone(),
        target_anlz_rel,
        target_anlz_abs,
        anlz_exists,
        old_analysed: track.old_analysed,
        new_analysed,
        db_folder_path: track.db_folder_path.clone(),
        pqtz_beats,
        grid: out.grid,
        waveform_detail,
        mixer_gain,
    })
}

/// Apply a batch of PhaseIt beat-grid plans safely to `master.db` and `ANLZ0000.DAT`.
///
/// Guarantees:
/// 1. Parses and validates every existing `ANLZ0000.DAT` (and strips any stale
///    `PQT2` from sibling `ANLZ0000.EXT`) BEFORE touching `master.db`.
/// 2. Takes a single timestamped backup of `master.db` before any mutation.
/// 3. Commits all `djmdContent` + `agentRegistry.localUpdateCount` updates in one
///    SQLite transaction.
/// 4. Writes each updated `ANLZ0000.DAT` / `ANLZ0000.EXT` atomically via sibling
///    temp file + rename.
pub fn apply_plans(db: &mut MasterDb, plans: &[TrackAnalysisPlan]) -> Result<PathBuf> {
    apply_plans_with_backup(db, plans, true)?.ok_or_else(|| anyhow!("expected backup path"))
}

/// Apply beat-grid plans, optionally skipping `db.backup()` when the caller
/// already holds a session-level backup of `master.db`.
pub fn apply_plans_with_backup(
    db: &mut MasterDb,
    plans: &[TrackAnalysisPlan],
    take_backup: bool,
) -> Result<Option<PathBuf>> {
    if plans.is_empty() {
        bail!("no tracks to apply");
    }

    // 1. Prepare all ANLZ containers (.DAT, .EXT, .2EX) in memory before mutating
    // the database. If any required waveform section is missing (e.g. a track never
    // analyzed by Rekordbox or previously written as a bare minimal .DAT), generate
    // full Pioneer-compatible waveforms and auto-gain from the local audio file.
    let mut prepared_anlz: Vec<(PathBuf, AnlzFile)> = Vec::with_capacity(plans.len() * 3);
    let mut resolved_analysed: Vec<i64> = Vec::with_capacity(plans.len());
    let mut resolved_mixer_gains: Vec<Option<MixerGain>> = Vec::with_capacity(plans.len());

    for plan in plans {
        let need_waveforms = anlz_needs_waveforms(&plan.target_anlz_abs);
        let mut computed_detail: Option<Vec<u8>> = None;
        let mut mixer_gain = plan.mixer_gain;

        if need_waveforms && plan.waveform_detail.is_none() {
            let audio_path = Path::new(&plan.audio_path);
            if audio_path.is_file() {
                let mono = decode_to_mono_22k(audio_path)?;
                computed_detail = Some(compute_waveform_from_mono(&mono).detail);
                if mixer_gain.is_none() {
                    mixer_gain = Some(compute_mixer_gain_from_mono(&mono));
                }
            }
        }
        let detail = plan
            .waveform_detail
            .as_deref()
            .or(computed_detail.as_deref());

        let dat_anlz = if plan.target_anlz_abs.exists() {
            let mut existing = AnlzFile::open(&plan.target_anlz_abs)?;
            existing.replace_pqtz(&plan.pqtz_beats);
            existing.ensure_ppth(&plan.db_folder_path);
            if !existing.has_dat_waveforms()
                && let Some(d) = detail
            {
                existing.ensure_dat_sections(&plan.db_folder_path, d);
            }
            existing
        } else if let Some(d) = detail {
            AnlzFile::new_dat(&plan.db_folder_path, &plan.pqtz_beats, d)
        } else {
            AnlzFile::new_minimal(&plan.db_folder_path, &plan.pqtz_beats)
        };
        let has_dat_wf = dat_anlz.has_dat_waveforms();
        prepared_anlz.push((plan.target_anlz_abs.clone(), dat_anlz));

        // Rekordbox 6/7 may read stale PQT2 from ANLZ0000.EXT over PQTZ in .DAT.
        // Strip PQT2 while keeping existing cues/phrases/waveforms intact, and
        // generate or backfill .EXT waveforms whenever they are missing.
        let ext_path = plan.target_anlz_abs.with_extension("EXT");
        let mut has_ext_wf = false;
        if ext_path.exists()
            && let Ok(mut ext) = AnlzFile::open(&ext_path)
        {
            let mut dirty = ext.remove_section(b"PQT2");
            if !ext.has_ext_waveforms()
                && let Some(d) = detail
            {
                ext.ensure_ext_sections(&plan.db_folder_path, d);
                dirty = true;
            }
            has_ext_wf = ext.has_ext_waveforms();
            if dirty {
                prepared_anlz.push((ext_path, ext));
            }
        } else if let Some(d) = detail {
            has_ext_wf = true;
            prepared_anlz.push((ext_path, AnlzFile::new_ext(&plan.db_folder_path, d)));
        }

        // Generate or backfill ANLZ0000.2EX (PWV7/PWV6/PWVC 3-band waveforms).
        let two_ex_path = plan.target_anlz_abs.with_extension("2EX");
        let mut has_2ex_wf = false;
        if two_ex_path.exists()
            && let Ok(mut two_ex) = AnlzFile::open(&two_ex_path)
        {
            if !two_ex.has_2ex_waveforms()
                && let Some(d) = detail
            {
                two_ex.ensure_2ex_sections(&plan.db_folder_path, d);
                has_2ex_wf = two_ex.has_2ex_waveforms();
                prepared_anlz.push((two_ex_path, two_ex));
            } else {
                has_2ex_wf = two_ex.has_2ex_waveforms();
            }
        } else if let Some(d) = detail {
            has_2ex_wf = true;
            prepared_anlz.push((two_ex_path, AnlzFile::new_2ex(&plan.db_folder_path, d)));
        }

        let complete_anlz = has_dat_wf && has_ext_wf && has_2ex_wf;
        let effective_analysed = if complete_anlz {
            plan.new_analysed | ANALYSED_COMPLETE_BITS
        } else {
            // Never lock or claim full analysis when waveform files could not be
            // generated; Rekordbox USB export stalls on locked waveform-less tracks.
            (plan.old_analysed | 0x01) & !0x80
        };
        resolved_analysed.push(effective_analysed);
        resolved_mixer_gains.push(mixer_gain);
    }

    // 2. Backup before any DB mutation when requested.
    let backup_path = if take_backup {
        Some(db.backup()?)
    } else {
        None
    };

    // 3. Single atomic SQLite transaction for all tracks in the batch.
    let tx = db.conn.transaction()?;
    let has_mixer_table: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='djmdMixerParam')",
        [],
        |r| r.get(0),
    )?;
    let start_usn: i64 = tx.query_row(
        "SELECT int_1 FROM agentRegistry WHERE registry_id = 'localUpdateCount'",
        [],
        |r| r.get(0),
    )?;
    let mut usn = start_usn;
    let now = now_db_string();

    for (idx, plan) in plans.iter().enumerate() {
        let live: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM djmdContent WHERE ID = ?1 AND UUID = ?2
                             AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL))",
            params![plan.track_id, plan.uuid],
            |r| r.get(0),
        )?;
        if !live {
            bail!(
                "track {} ({}) was deleted or replaced before write-back",
                plan.track_id,
                plan.title
            );
        }

        if has_mixer_table && let Some(mp) = resolved_mixer_gains[idx] {
            let has_row: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM djmdMixerParam
                                WHERE ContentID = ?1
                                  AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL))",
                params![plan.track_id],
                |r| r.get(0),
            )?;
            if !has_row {
                usn += 1;
                let id = Uuid::new_v4().to_string();
                let uuid = Uuid::new_v4().to_string();
                tx.execute(
                    "INSERT INTO djmdMixerParam
                        (ID, ContentID, GainHigh, GainLow, PeakHigh, PeakLow, UUID,
                         rb_data_status, rb_local_data_status, rb_local_deleted, rb_local_synced,
                         rb_local_usn, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 256, 0, 0, 0, ?8, ?9, ?9)",
                    params![
                        id,
                        plan.track_id,
                        mp.gain_high,
                        mp.gain_low,
                        mp.peak_high,
                        mp.peak_low,
                        uuid,
                        usn,
                        now,
                    ],
                )?;
            }
        }

        usn += 1;
        tx.execute(
            "UPDATE djmdContent SET
                BPM = ?1,
                Analysed = ?2,
                AnalysisDataPath = ?3,
                AnalysisUpdated = COALESCE(CAST(CAST(AnalysisUpdated AS INTEGER) + 1 AS TEXT), '1'),
                rb_local_usn = ?4,
                rb_local_synced = 0,
                updated_at = ?5
             WHERE ID = ?6",
            params![
                plan.new_bpm_x100,
                resolved_analysed[idx],
                plan.target_anlz_rel,
                usn,
                now,
                plan.track_id,
            ],
        )?;
    }

    let updated = tx.execute(
        "UPDATE agentRegistry SET int_1 = ?1, updated_at = ?2
         WHERE registry_id = 'localUpdateCount'",
        params![usn, now],
    )?;
    if updated != 1 {
        bail!("agentRegistry localUpdateCount missing or updated {updated} rows");
    }

    tx.commit()?;

    // 4. Atomically write ANLZ files after DB commit succeeds.
    for (abs_path, anlz) in &prepared_anlz {
        anlz.write_atomic(abs_path)?;
    }

    Ok(backup_path)
}

/// Save a single edited or previewed beat grid from the Beat Grid Deck safely
/// into `ANLZ0000.DAT` (stripping stale `PQT2` from `.EXT`) and `master.db`.
pub fn apply_manual_grid(
    db: &mut MasterDb,
    track_id: &str,
    beats: &[BeatEntry],
    lock: bool,
) -> Result<PathBuf> {
    apply_manual_grid_with_backup(db, track_id, beats, Some(lock), true)?
        .ok_or_else(|| anyhow!("expected backup path"))
}

/// Save a single beat grid with optional lock override (`None` preserves the
/// track's existing Analysis Lock bit) and optional `master.db` backup.
pub fn apply_manual_grid_with_backup(
    db: &mut MasterDb,
    track_id: &str,
    beats: &[BeatEntry],
    lock: Option<bool>,
    take_backup: bool,
) -> Result<Option<PathBuf>> {
    if beats.is_empty() {
        bail!("cannot save an empty beat grid");
    }
    struct ManualRow {
        uuid: String,
        title: Option<String>,
        artist: Option<String>,
        folder_path: Option<String>,
        org_folder_path: Option<String>,
        old_bpm: Option<i64>,
        old_analysed: Option<i64>,
        old_anlz_rel: Option<String>,
    }

    let row = db
        .conn
        .query_row(
            "SELECT c.UUID, c.Title, a.Name, c.FolderPath, c.OrgFolderPath,
                    c.BPM, c.Analysed, c.AnalysisDataPath
             FROM djmdContent c
             LEFT JOIN djmdArtist a ON a.ID = c.ArtistID
             WHERE c.ID = ?1 AND (c.rb_local_deleted = 0 OR c.rb_local_deleted IS NULL)",
            params![track_id],
            |r| {
                Ok(ManualRow {
                    uuid: r.get(0)?,
                    title: r.get(1)?,
                    artist: r.get(2)?,
                    folder_path: r.get(3)?,
                    org_folder_path: r.get(4)?,
                    old_bpm: r.get(5)?,
                    old_analysed: r.get(6)?,
                    old_anlz_rel: r.get(7)?,
                })
            },
        )
        .map_err(|e| anyhow!("track {track_id}: {e}"))?;

    let ManualRow {
        uuid,
        title,
        artist,
        folder_path,
        org_folder_path,
        old_bpm,
        old_analysed,
        old_anlz_rel,
    } = row;
    let target_anlz_rel = old_anlz_rel
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| derive_anlz_path(&uuid));
    let target_anlz_abs = db.resolve_analysis_path(&target_anlz_rel);
    let anlz_exists = target_anlz_abs.exists();

    let mut cloud_roots = Vec::new();
    if let Some(root) = paths::cloud_sync_root() {
        cloud_roots.push(root);
    }
    let resolved_audio = [folder_path.as_deref(), org_folder_path.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|p| {
            if (p.starts_with('/') || p.contains(":\\") || p.contains(":/"))
                && Path::new(p).exists()
            {
                return Some(p.to_owned());
            }
            for root in &cloud_roots {
                let rel = p.trim_start_matches('/');
                if !rel.is_empty() {
                    let joined = root.join(rel);
                    if joined.exists() {
                        return Some(joined.to_string_lossy().into_owned());
                    }
                }
            }
            None
        })
        .or_else(|| folder_path.clone())
        .unwrap_or_default();

    let stats = crate::anlz::GridStats::from_beats(beats);
    let new_bpm = stats.median_bpm;
    let new_bpm_x100 = (new_bpm * 100.0).round() as i64;
    let old_a = old_analysed.unwrap_or(0);
    let new_analysed = match lock {
        Some(true) => (old_a | ANALYSED_COMPLETE_BITS) | 0x80,
        Some(false) => (old_a | ANALYSED_COMPLETE_BITS) & !0x80,
        None => old_a | ANALYSED_COMPLETE_BITS,
    };

    let plan = TrackAnalysisPlan {
        track_id: track_id.to_string(),
        uuid,
        title: title.unwrap_or_else(|| "?".into()),
        artist: artist.unwrap_or_else(|| "?".into()),
        audio_path: resolved_audio,
        old_bpm: old_bpm.map(|v| v as f64 / 100.0),
        new_bpm,
        new_bpm_x100,
        regime: if stats.is_constant_bpm {
            "constant".into()
        } else {
            "elastic".into()
        },
        dominant_meter: 4,
        num_beats: beats.len(),
        anchors_sec: Vec::new(),
        target_anlz_rel,
        target_anlz_abs,
        anlz_exists,
        old_analysed: old_a,
        new_analysed,
        db_folder_path: folder_path.unwrap_or_default(),
        pqtz_beats: beats.to_vec(),
        grid: DecodedGrid {
            beats: Vec::new(),
            regime: String::new(),
            anchors_sec: Vec::new(),
            segment_regimes: Vec::new(),
            median_bpm: new_bpm,
            phrase_offset_beats: 0,
            dominant_meter: 4,
        },
        waveform_detail: None,
        mixer_gain: None,
    };
    apply_plans_with_backup(db, &[plan], take_backup)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::fs;
    use std::io::Write;

    fn write_test_wav(path: &Path) {
        let sr = 22050u32;
        let samples = sr; // 1 second
        let data_bytes = samples * 2;
        let mut f = fs::File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&(36 + data_bytes).to_le_bytes()).unwrap();
        f.write_all(b"WAVEfmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
        f.write_all(&1u16.to_le_bytes()).unwrap(); // mono
        f.write_all(&sr.to_le_bytes()).unwrap();
        f.write_all(&(sr * 2).to_le_bytes()).unwrap();
        f.write_all(&2u16.to_le_bytes()).unwrap();
        f.write_all(&16u16.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_bytes.to_le_bytes()).unwrap();
        for i in 0..samples {
            let t = i as f32 / sr as f32;
            let v = (0.6 * (2.0 * std::f32::consts::PI * 120.0 * t).sin() * 32767.0) as i16;
            f.write_all(&v.to_le_bytes()).unwrap();
        }
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "rr_writeback_{label}_{}_{}",
                std::process::id(),
                Uuid::new_v4()
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_test_db(
        root: &Path,
        audio_path: &Path,
        analysed: i64,
        anlz_rel: Option<&str>,
    ) -> MasterDb {
        let db_path = root.join("master.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE djmdArtist (ID TEXT PRIMARY KEY, Name TEXT);
             CREATE TABLE djmdContent (
                 ID TEXT PRIMARY KEY, UUID TEXT, Title TEXT, ArtistID TEXT,
                 FolderPath TEXT, OrgFolderPath TEXT, BPM INTEGER, Analysed INTEGER,
                 AnalysisDataPath TEXT, AnalysisUpdated TEXT,
                 rb_local_deleted INTEGER, rb_local_usn INTEGER,
                 rb_local_synced INTEGER, updated_at TEXT
             );
             CREATE TABLE djmdMixerParam (
                 ID TEXT PRIMARY KEY, ContentID TEXT,
                 GainHigh INTEGER, GainLow INTEGER, PeakHigh INTEGER, PeakLow INTEGER,
                 UUID TEXT, rb_data_status INTEGER, rb_local_data_status INTEGER,
                 rb_local_deleted INTEGER, rb_local_synced INTEGER,
                 rb_local_usn INTEGER, created_at TEXT, updated_at TEXT
             );
             CREATE TABLE agentRegistry (
                 registry_id TEXT PRIMARY KEY, int_1 INTEGER, updated_at TEXT
             );
             INSERT INTO agentRegistry VALUES ('localUpdateCount', 10, '');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO djmdContent
                (ID, UUID, Title, FolderPath, BPM, Analysed, AnalysisDataPath, rb_local_deleted)
             VALUES ('42', '8ee071a4-c5ed-4112-a267-c395731d6778', 'teenage homeswitcher', ?1, 0, ?2, ?3, 0)",
            params![audio_path.to_str().unwrap(), analysed, anlz_rel],
        )
        .unwrap();
        MasterDb {
            conn,
            app_dir: root.to_path_buf(),
        }
    }

    fn sample_beats() -> Vec<BeatEntry> {
        vec![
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
        ]
    }

    #[test]
    fn apply_manual_grid_generates_complete_anlz_and_mixer_param_for_unanalyzed_track() {
        let dir = TempDir::new("unanalyzed");
        let audio = dir.path().join("track.wav");
        write_test_wav(&audio);
        let mut db = make_test_db(dir.path(), &audio, 0, None);

        apply_manual_grid_with_backup(&mut db, "42", &sample_beats(), Some(true), false).unwrap();

        let (analysed, anlz_rel): (i64, String) = db
            .conn
            .query_row(
                "SELECT Analysed, AnalysisDataPath FROM djmdContent WHERE ID='42'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(analysed, ANALYSED_COMPLETE_BITS | 0x80);

        let dat_path = db.resolve_analysis_path(&anlz_rel);
        assert!(!anlz_needs_waveforms(&dat_path));
        assert!(AnlzFile::open(&dat_path).unwrap().has_dat_waveforms());
        assert!(
            AnlzFile::open(&dat_path.with_extension("EXT"))
                .unwrap()
                .has_ext_waveforms()
        );
        assert!(
            AnlzFile::open(&dat_path.with_extension("2EX"))
                .unwrap()
                .has_2ex_waveforms()
        );

        let mp_count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM djmdMixerParam WHERE ContentID='42'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mp_count, 1);
    }

    #[test]
    fn apply_manual_grid_heals_bare_minimal_dat_and_missing_ext_2ex() {
        let dir = TempDir::new("heal");
        let audio = dir.path().join("moved.wav");
        write_test_wav(&audio);
        let rel = derive_anlz_path("8ee071a4-c5ed-4112-a267-c395731d6778");
        let mut db = make_test_db(dir.path(), &audio, 233, Some(&rel));

        // Reproduce the old bare new_minimal .DAT with a stale PPTH and no .EXT/.2EX.
        let dat_path = db.resolve_analysis_path(&rel);
        AnlzFile::new_minimal("/old/Downloads/track.wav", &sample_beats())
            .write_atomic(&dat_path)
            .unwrap();
        assert!(anlz_needs_waveforms(&dat_path));

        apply_manual_grid_with_backup(&mut db, "42", &sample_beats(), Some(true), false).unwrap();

        assert!(!anlz_needs_waveforms(&dat_path));
        let dat = AnlzFile::open(&dat_path).unwrap();
        assert!(dat.has_dat_waveforms());
        assert!(dat.has_section(b"PVBR"));
        assert!(dat.has_section(b"PCOB"));
        assert!(dat_path.with_extension("EXT").exists());
        assert!(dat_path.with_extension("2EX").exists());
    }

    #[test]
    fn apply_manual_grid_does_not_lock_when_audio_missing_and_waveforms_absent() {
        let dir = TempDir::new("missing");
        let missing = dir.path().join("gone.wav");
        let mut db = make_test_db(dir.path(), &missing, 0, None);

        apply_manual_grid_with_backup(&mut db, "42", &sample_beats(), Some(true), false).unwrap();

        let analysed: i64 = db
            .conn
            .query_row("SELECT Analysed FROM djmdContent WHERE ID='42'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(analysed & 0x80, 0, "must not lock waveform-less track");
        assert_eq!(analysed, 0x01);
    }
}
