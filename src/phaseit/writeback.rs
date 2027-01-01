//! Safe Rekordbox batch beat-grid analysis & write-back (`ANLZ0000.DAT` + `master.db`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use rusqlite::{Row, params};
use serde::Serialize;

use crate::analysis::derive_anlz_path;
use crate::anlz::{AnlzFile, BeatEntry};
use crate::db::{MasterDb, now_db_string};
use crate::format::{TrackFacts, origin, track_tags};
use crate::paths;
use crate::phaseit::decoder::{DecodeMode, DecodedGrid};
use crate::phaseit::model::PhaseItEngine;
use crate::presence;
use crate::query::{Fields, Query, text_blob};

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
    let out = engine.analyze_file(&track.audio_path, mode)?;
    if out.grid.beats.is_empty() {
        bail!(
            "PhaseIt produced 0 beats for track {} ({})",
            track.id,
            track.title
        );
    }

    let target_anlz_rel = track
        .old_anlz_rel
        .clone()
        .unwrap_or_else(|| derive_anlz_path(&track.uuid));
    let target_anlz_abs = db.resolve_analysis_path(&target_anlz_rel);
    let anlz_exists = target_anlz_abs.exists();

    let mut new_analysed = track.old_analysed | 0x01;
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

    // 1. Prepare all ANLZ containers in memory before mutating the database.
    let mut prepared_anlz: Vec<(PathBuf, AnlzFile)> = Vec::with_capacity(plans.len() * 2);
    for plan in plans {
        let anlz = if plan.target_anlz_abs.exists() {
            let mut existing = AnlzFile::open(&plan.target_anlz_abs)?;
            existing.replace_pqtz(&plan.pqtz_beats);
            existing
        } else {
            AnlzFile::new_minimal(&plan.db_folder_path, &plan.pqtz_beats)
        };
        prepared_anlz.push((plan.target_anlz_abs.clone(), anlz));

        // Rekordbox 6/7 may read stale PQT2 from ANLZ0000.EXT over PQTZ in .DAT.
        // Strip PQT2 from .EXT while keeping waveforms, cues, and phrases intact.
        let ext_path = plan.target_anlz_abs.with_extension("EXT");
        if ext_path.exists()
            && let Ok(mut ext) = AnlzFile::open(&ext_path)
            && ext.remove_section(b"PQT2")
        {
            prepared_anlz.push((ext_path, ext));
        }
    }

    // 2. Backup before any DB mutation when requested.
    let backup_path = if take_backup {
        Some(db.backup()?)
    } else {
        None
    };

    // 3. Single atomic SQLite transaction for all tracks in the batch.
    let tx = db.conn.transaction()?;
    let start_usn: i64 = tx.query_row(
        "SELECT int_1 FROM agentRegistry WHERE registry_id = 'localUpdateCount'",
        [],
        |r| r.get(0),
    )?;
    let mut usn = start_usn;
    let now = now_db_string();

    for plan in plans {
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
                plan.new_analysed,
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
        old_bpm: Option<i64>,
        old_analysed: Option<i64>,
        old_anlz_rel: Option<String>,
    }

    let row = db
        .conn
        .query_row(
            "SELECT c.UUID, c.Title, a.Name, c.FolderPath, c.BPM, c.Analysed, c.AnalysisDataPath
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
                    old_bpm: r.get(4)?,
                    old_analysed: r.get(5)?,
                    old_anlz_rel: r.get(6)?,
                })
            },
        )
        .map_err(|e| anyhow!("track {track_id}: {e}"))?;

    let ManualRow {
        uuid,
        title,
        artist,
        folder_path,
        old_bpm,
        old_analysed,
        old_anlz_rel,
    } = row;
    let target_anlz_rel = old_anlz_rel
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| derive_anlz_path(&uuid));
    let target_anlz_abs = db.resolve_analysis_path(&target_anlz_rel);
    let anlz_exists = target_anlz_abs.exists();

    let stats = crate::anlz::GridStats::from_beats(beats);
    let new_bpm = stats.median_bpm;
    let new_bpm_x100 = (new_bpm * 100.0).round() as i64;
    let old_a = old_analysed.unwrap_or(0);
    let new_analysed = match lock {
        Some(true) => (old_a | 0x01) | 0x80,
        Some(false) => (old_a | 0x01) & !0x80,
        None => old_a | 0x01,
    };

    let plan = TrackAnalysisPlan {
        track_id: track_id.to_string(),
        uuid,
        title: title.unwrap_or_else(|| "?".into()),
        artist: artist.unwrap_or_else(|| "?".into()),
        audio_path: folder_path.clone().unwrap_or_default(),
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
    };
    apply_plans_with_backup(db, &[plan], take_backup)
}
