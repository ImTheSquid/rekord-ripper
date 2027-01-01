//! Session state for PhaseIt beat-grid analysis (both batch ReviewSheet runs
//! and the interactive Beat Grid Deck).

use std::path::{Path, PathBuf};

use rusqlite::params;

use crate::analysis::{EditableCue, derive_anlz_path, editable_cues, save_track_cues_with_backup};
use crate::anlz::BeatEntry;
use crate::paths;
use crate::phaseit::decoder::{DecodeMode, DecodedBeat, DecodedGrid};
use crate::phaseit::waveform::Waveform3Band;
use crate::phaseit::writeback::{
    TrackAnalysisPlan, apply_manual_grid_with_backup, apply_plans_with_backup,
};

use super::confirm::{Batch, ConfirmKind};
use super::worker::{
    BatchAnalyzedPayload, BatchTrackSpec, DeckAnalyzedPayload, DeckLoadedPayload, PhaseItJob,
};
use super::{NoticeAction, Session};

#[derive(Debug, Default, Clone)]
pub enum AnalyzeState {
    #[default]
    Idle,
    Downloading {
        pct: usize,
        text: String,
    },
    Running {
        done: usize,
        total: usize,
        text: String,
    },
    Failed(String),
}

/// Completed PhaseIt batch awaiting confirmation in `ReviewSheet`.
#[derive(Clone)]
pub struct AnalyzeBatch {
    pub plans: Vec<TrackAnalysisPlan>,
    pub failures: Vec<(String, String)>,
    pub skipped_locked: usize,
    pub skipped_no_file: usize,
    pub lock: bool,
}

/// Interactive Beat Grid Deck state for one loaded track.
#[derive(Default)]
pub struct DeckState {
    pub generation: u64,
    pub revision: u64,
    pub track_id: Option<String>,
    pub audio_path: Option<PathBuf>,
    pub duration_sec: f64,
    pub waveform: Option<Waveform3Band>,
    pub existing_beats: Vec<DecodedBeat>,
    pub existing_cues: Vec<EditableCue>,
    pub staged_grid: Option<DecodedGrid>,
    pub loading: bool,
    pub phaseit_busy: bool,
    pub error: Option<String>,
}

impl Session {
    pub fn configured_phaseit_mode(&self) -> DecodeMode {
        match self
            .cfg
            .phaseit
            .default_mode
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "constant" => DecodeMode::Constant,
            "elastic" => DecodeMode::Elastic,
            _ => DecodeMode::Auto,
        }
    }

    fn configured_model_path(&self) -> Option<PathBuf> {
        let raw = self.cfg.phaseit.model_path.trim();
        if raw.is_empty() {
            None
        } else {
            paths::expand_tilde(raw).ok()
        }
    }

    /// Resolve local or Cloud Library Sync audio path + ANLZ path for a track ID.
    fn resolve_track_spec(&self, track_id: &str) -> Option<(BatchTrackSpec, bool)> {
        struct SpecRow {
            uuid: String,
            title: Option<String>,
            artist: Option<String>,
            folder_path: Option<String>,
            org_folder_path: Option<String>,
            bpm: Option<i64>,
            analysed: Option<i64>,
            anlz_rel: Option<String>,
        }

        let row = self
            .db
            .conn
            .query_row(
                "SELECT c.UUID, c.Title, a.Name, c.FolderPath, c.OrgFolderPath,
                        c.BPM, c.Analysed, c.AnalysisDataPath
                 FROM djmdContent c
                 LEFT JOIN djmdArtist a ON a.ID = c.ArtistID
                 WHERE c.ID = ?1 AND (c.rb_local_deleted = 0 OR c.rb_local_deleted IS NULL)",
                params![track_id],
                |r| {
                    Ok(SpecRow {
                        uuid: r.get(0)?,
                        title: r.get(1)?,
                        artist: r.get(2)?,
                        folder_path: r.get(3)?,
                        org_folder_path: r.get(4)?,
                        bpm: r.get(5)?,
                        analysed: r.get(6)?,
                        anlz_rel: r.get(7)?,
                    })
                },
            )
            .ok()?;

        let SpecRow {
            uuid,
            title,
            artist,
            folder_path,
            org_folder_path,
            bpm,
            analysed,
            anlz_rel,
        } = row;
        let old_analysed = analysed.unwrap_or(0);
        let is_locked = old_analysed & 0x80 != 0;

        let cloud_root = paths::cloud_sync_root();
        let audio_path = resolve_audio_on_disk(
            folder_path.as_deref(),
            org_folder_path.as_deref(),
            cloud_root.as_deref(),
        )?;

        let target_anlz_rel = anlz_rel
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| derive_anlz_path(&uuid));
        let target_anlz_abs = self.db.resolve_analysis_path(&target_anlz_rel);
        let db_folder_path =
            folder_path.unwrap_or_else(|| audio_path.to_string_lossy().into_owned());

        Some((
            BatchTrackSpec {
                id: track_id.to_string(),
                uuid,
                title: title.unwrap_or_else(|| "?".into()),
                artist: artist.unwrap_or_else(|| "?".into()),
                audio_path,
                db_folder_path,
                old_bpm_x100: bpm,
                old_analysed,
                target_anlz_rel,
                target_anlz_abs,
            },
            is_locked,
        ))
    }

    /// Start background PhaseIt analysis for a set of track IDs.
    ///
    /// When finished, opens [`ConfirmKind::Analyze`] for review before writing.
    pub fn start_analyze_tracks(
        &mut self,
        ids: &[String],
        mode: DecodeMode,
        lock_override: Option<bool>,
        include_locked_override: Option<bool>,
    ) -> bool {
        if ids.is_empty() {
            return false;
        }
        let lock = lock_override.unwrap_or(self.cfg.phaseit.lock_after_analyze);
        let include_locked = include_locked_override.unwrap_or(self.cfg.phaseit.include_locked);

        let mut specs = Vec::new();
        let mut skipped_locked = 0usize;
        let mut skipped_no_file = 0usize;

        for id in ids {
            if let Some((spec, is_locked)) = self.resolve_track_spec(id) {
                if is_locked && !include_locked {
                    skipped_locked += 1;
                    continue;
                }
                specs.push(spec);
            } else {
                skipped_no_file += 1;
            }
        }

        if specs.is_empty() {
            if skipped_locked > 0 && !include_locked {
                self.status.warn(format!(
                    "Skipped {skipped_locked} locked track(s). Enable “Include locked tracks” in Settings → Analysis to re-analyze."
                ));
            } else {
                self.status
                    .warn("No selected tracks have a local audio file on disk.");
            }
            return false;
        }

        let total = specs.len();
        let model_path = self.configured_model_path();
        let threads = self.cfg.phaseit.threads;

        let Some(worker) = self.worker.as_mut() else {
            self.status.err("Background worker is unavailable.");
            return false;
        };
        if !worker.submit_phaseit(PhaseItJob::AnalyzeBatch {
            tracks: specs,
            mode,
            lock,
            skipped_locked,
            skipped_no_file,
            model_path,
            threads,
        }) {
            self.status.err("Failed to queue PhaseIt analysis.");
            return false;
        }

        self.analyze = AnalyzeState::Running {
            done: 0,
            total,
            text: format!("Analyzing {total} track(s) ({mode})…"),
        };
        self.status
            .info(format!("Analyzing {total} track(s) with PhaseIt ({mode})…"));
        true
    }

    /// Pre-download the PhaseIt v1.0 ONNX model from Settings.
    pub fn download_phaseit_model(&mut self) -> bool {
        let model_path = self.configured_model_path();
        let Some(worker) = self.worker.as_mut() else {
            self.status.err("Background worker is unavailable.");
            return false;
        };
        if !worker.submit_phaseit(PhaseItJob::DownloadModel { model_path }) {
            return false;
        }
        self.analyze = AnalyzeState::Downloading {
            pct: 0,
            text: "Downloading PhaseIt v1.0.0…".into(),
        };
        self.status.info("Downloading PhaseIt v1.0.0 model…");
        true
    }

    /// Load a track's 3-band RGB waveform + existing `PQTZ` beat grid into the Deck.
    pub fn deck_load(&mut self, track_id: &str) {
        self.deck.generation += 1;
        let generation = self.deck.generation;
        self.deck.revision += 1;
        self.deck.track_id = Some(track_id.to_string());
        self.deck.loading = true;
        self.deck.phaseit_busy = false;
        self.deck.staged_grid = None;
        self.deck.error = None;

        struct DeckRow {
            folder_path: Option<String>,
            org_folder_path: Option<String>,
            anlz_rel: Option<String>,
            length_secs: Option<i64>,
        }

        let row = self
            .db
            .conn
            .query_row(
                "SELECT FolderPath, OrgFolderPath, AnalysisDataPath, Length
                 FROM djmdContent WHERE ID = ?1",
                params![track_id],
                |r| {
                    Ok(DeckRow {
                        folder_path: r.get(0)?,
                        org_folder_path: r.get(1)?,
                        anlz_rel: r.get(2)?,
                        length_secs: r.get(3)?,
                    })
                },
            )
            .ok();

        let Some(DeckRow {
            folder_path,
            org_folder_path,
            anlz_rel,
            length_secs,
        }) = row
        else {
            self.deck.loading = false;
            self.deck.error = Some("Track not found in master.db".into());
            self.deck.revision += 1;
            return;
        };

        let cloud_root = paths::cloud_sync_root();
        let audio_path = resolve_audio_on_disk(
            folder_path.as_deref(),
            org_folder_path.as_deref(),
            cloud_root.as_deref(),
        );
        let anlz_path = anlz_rel
            .filter(|s| !s.is_empty())
            .map(|rel| self.db.resolve_analysis_path(&rel))
            .filter(|p| p.exists());

        self.deck.audio_path = audio_path.clone();
        self.deck.duration_sec = length_secs.unwrap_or(0) as f64;
        self.deck.waveform = None;
        self.deck.existing_beats.clear();
        self.deck.existing_cues = editable_cues(&self.db, track_id).unwrap_or_default();

        if let Some(worker) = self.worker.as_mut() {
            let _ = worker.submit_phaseit(PhaseItJob::DeckLoad {
                track_id: track_id.to_string(),
                generation,
                anlz_path,
                audio_path,
                length_secs,
            });
        }
    }

    /// Run PhaseIt on the currently loaded Deck track without writing to disk yet.
    pub fn deck_analyze(&mut self, track_id: &str, mode: DecodeMode) -> bool {
        let audio_path = if self.deck.track_id.as_deref() == Some(track_id) {
            self.deck.audio_path.clone()
        } else {
            self.resolve_track_spec(track_id).map(|(s, _)| s.audio_path)
        };
        let Some(audio_path) = audio_path else {
            self.deck.error = Some("No local audio file available to analyze.".into());
            self.deck.revision += 1;
            return false;
        };

        let generation = self.deck.generation;
        let model_path = self.configured_model_path();
        let threads = self.cfg.phaseit.threads;
        let Some(worker) = self.worker.as_mut() else {
            return false;
        };
        if !worker.submit_phaseit(PhaseItJob::DeckAnalyze {
            track_id: track_id.to_string(),
            generation,
            audio_path,
            mode,
            model_path,
            threads,
        }) {
            return false;
        }
        self.deck.phaseit_busy = true;
        self.deck.error = None;
        self.deck.revision += 1;
        true
    }

    /// Save an edited or PhaseIt-analyzed beat grid from the Deck to `ANLZ0000.DAT`
    /// (stripping stale `PQT2` from `.EXT`) and `master.db`.
    pub fn deck_save_grid(
        &mut self,
        track_id: &str,
        beats: &[BeatEntry],
        lock: Option<bool>,
    ) -> bool {
        if !self.preflight() {
            return false;
        }
        if let Err(e) = self.ensure_session_backup() {
            self.status.err(format!("master.db backup failed: {e}"));
            return false;
        }
        match apply_manual_grid_with_backup(&mut self.db, track_id, beats, lock, false) {
            Ok(_) => {
                if self.deck.track_id.as_deref() == Some(track_id) {
                    self.deck.existing_beats = beats
                        .iter()
                        .map(|b| DecodedBeat {
                            beat_number: b.beat_number,
                            tempo_x100: b.tempo_x100,
                            time_ms: b.time_ms,
                            time_sec: b.time_ms as f64 / 1000.0,
                        })
                        .collect();
                    self.deck.staged_grid = None;
                    self.deck.revision += 1;
                }
                let _ = self.reload_rows();
                true
            }
            Err(e) => {
                self.status.err(format!("Failed to save beat grid: {e}"));
                false
            }
        }
    }

    pub(super) fn on_analyze_progress(
        &mut self,
        done: usize,
        total: usize,
        label: String,
        downloading: bool,
    ) {
        if downloading {
            self.analyze = AnalyzeState::Downloading {
                pct: done,
                text: label,
            };
        } else {
            self.analyze = AnalyzeState::Running {
                done,
                total,
                text: label,
            };
        }
    }

    pub(super) fn on_model_downloaded(&mut self, result: Result<PathBuf, String>) {
        match result {
            Ok(path) => {
                self.analyze = AnalyzeState::Idle;
                self.status
                    .ok(format!("PhaseIt v1.0.0 ready at {}.", path.display()));
            }
            Err(why) => {
                self.analyze = AnalyzeState::Failed(why.clone());
                self.status
                    .err(format!("PhaseIt model download failed: {why}"));
            }
        }
    }

    pub(super) fn on_deck_loaded(&mut self, payload: DeckLoadedPayload) {
        if payload.generation != self.deck.generation {
            return;
        }
        self.deck.loading = false;
        self.deck.audio_path = payload.audio_path;
        self.deck.duration_sec = payload.duration_sec;
        self.deck.waveform = payload.waveform;
        self.deck.existing_beats = payload.existing_beats;
        self.deck.error = payload.error;
        self.deck.revision += 1;
    }

    pub(super) fn on_deck_analyzed(&mut self, payload: DeckAnalyzedPayload) {
        if payload.generation != self.deck.generation {
            return;
        }
        self.deck.phaseit_busy = false;
        self.analyze = AnalyzeState::Idle;
        match payload.result {
            Ok(out) => {
                self.deck.staged_grid = Some(out.grid);
                self.deck.error = None;
            }
            Err(why) => {
                self.deck.error = Some(why.clone());
                self.status.err(format!("PhaseIt analysis failed: {why}"));
            }
        }
        self.deck.revision += 1;
    }

    pub(super) fn on_batch_analyzed(&mut self, payload: BatchAnalyzedPayload) {
        self.analyze = AnalyzeState::Idle;
        if payload.plans.is_empty() {
            let reason = payload
                .failures
                .first()
                .map(|(_, e)| e.as_str())
                .unwrap_or("no tracks succeeded");
            self.analyze = AnalyzeState::Failed(reason.to_string());
            self.status
                .err(format!("PhaseIt analysis failed: {reason}"));
            return;
        }

        let n = payload.plans.len();
        self.confirmations.open(Batch::Analyze(AnalyzeBatch {
            plans: payload.plans,
            failures: payload.failures,
            skipped_locked: payload.skipped_locked,
            skipped_no_file: payload.skipped_no_file,
            lock: payload.lock,
        }));
        self.status
            .ok(format!("PhaseIt analyzed {n} track(s). Ready to review."));
        self.status.act(NoticeAction::Review(ConfirmKind::Analyze));
    }

    pub(super) fn apply_analyze_batch_with_lock(&mut self, lock_override: Option<bool>) -> bool {
        if !self.preflight() {
            return false;
        }
        let Some(Batch::Analyze(mut batch)) = self.confirmations.take(ConfirmKind::Analyze) else {
            return false;
        };
        let original_batch = batch.clone();
        if let Some(lock) = lock_override {
            batch.lock = lock;
            for p in &mut batch.plans {
                p.new_analysed = p.old_analysed | 0x01;
                if lock {
                    p.new_analysed |= 0x80;
                }
            }
        }
        if let Err(e) = self.ensure_session_backup() {
            self.confirmations.open(Batch::Analyze(original_batch));
            self.status.err(format!("master.db backup failed: {e}"));
            return false;
        }
        let n = batch.plans.len();
        match apply_plans_with_backup(&mut self.db, &batch.plans, false) {
            Ok(_) => {
                let _ = self.reload_rows();
                // Refresh deck if the currently loaded track was part of the batch.
                if let Some(tid) = self.deck.track_id.clone()
                    && batch.plans.iter().any(|p| p.track_id == tid)
                {
                    self.deck_load(&tid);
                }
                self.status.ok(format!(
                    "Wrote PhaseIt beat grids for {n} track(s){}.",
                    if batch.lock { " [locked]" } else { "" },
                ));
                true
            }
            Err(e) => {
                // Re-open confirmation so the user can retry after fixing the issue.
                self.confirmations.open(Batch::Analyze(original_batch));
                self.status.err(format!("Failed to write beat grids: {e}"));
                false
            }
        }
    }

    /// Save edited Hot Cues & Memory Cues from the Deck to `djmdCue` and `contentCue`.
    pub fn deck_save_cues(&mut self, track_id: &str, cues: &[EditableCue]) -> bool {
        if !self.preflight() {
            return false;
        }
        if let Err(e) = self.ensure_session_backup() {
            self.status.err(format!("master.db backup failed: {e}"));
            return false;
        }
        match save_track_cues_with_backup(&mut self.db, track_id, cues, false) {
            Ok(_) => {
                if self.deck.track_id.as_deref() == Some(track_id) {
                    self.deck.existing_cues = editable_cues(&self.db, track_id).unwrap_or_default();
                    self.deck.revision += 1;
                }
                let _ = self.reload_rows();
                true
            }
            Err(e) => {
                self.status.err(format!("Failed to save cues: {e}"));
                false
            }
        }
    }

    /// Bulk-set or clear rekordbox's Analysis Lock bit (`djmdContent.Analysed & 0x80`)
    /// on the specified track IDs inside one SQLite transaction.
    pub fn set_tracks_locked(&mut self, ids: &[String], locked: bool) -> bool {
        if !self.preflight() {
            return false;
        }
        let wanted: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
        let targets: Vec<(String, i64)> = self
            .rows
            .iter()
            .filter(|r| wanted.contains(r.id.as_str()) && r.locked != locked)
            .map(|r| {
                let next_analysed = if locked {
                    r.analysed | 0x80
                } else {
                    r.analysed & !0x80
                };
                (r.id.clone(), next_analysed)
            })
            .collect();

        if targets.is_empty() {
            self.status.info(if locked {
                "Selected track(s) are already locked."
            } else {
                "Selected track(s) are already unlocked."
            });
            return false;
        }

        if let Err(e) = self.ensure_session_backup() {
            self.status.err(format!("master.db backup failed: {e}"));
            return false;
        }

        let res: anyhow::Result<usize> = (|| {
            let base_usn = self.db.read_local_usn()?;
            let now = crate::db::now_db_string();
            let tx = self.db.conn.unchecked_transaction()?;
            let mut updated = 0usize;
            for (i, (id, next_analysed)) in targets.iter().enumerate() {
                let usn = base_usn + 1 + i as i64;
                let n = tx.execute(
                    "UPDATE djmdContent
                     SET Analysed = ?2, rb_local_synced = 0, rb_local_usn = ?3, updated_at = ?4
                     WHERE ID = ?1",
                    rusqlite::params![id, next_analysed, usn, now],
                )?;
                updated += n;
            }
            self.db.write_local_usn(base_usn + targets.len() as i64)?;
            tx.commit()?;
            Ok(updated)
        })();

        match res {
            Ok(n) => {
                let _ = self.reload_rows();
                let verb = if locked { "Locked" } else { "Unlocked" };
                let noun = if n == 1 { "track" } else { "tracks" };
                self.status.ok(format!("{verb} analysis for {n} {noun}."));
                true
            }
            Err(e) => {
                self.status
                    .err(format!("Failed to update analysis lock: {e}"));
                false
            }
        }
    }
}

fn resolve_audio_on_disk(
    folder_path: Option<&str>,
    org_folder_path: Option<&str>,
    cloud_root: Option<&Path>,
) -> Option<PathBuf> {
    paths::resolve_audio_path(folder_path, org_folder_path, cloud_root)
}
