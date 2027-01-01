//! Interactive Cover Art Fetch & Visual Review session logic.
//!
//! Mirrors the CLI's `rekord-ripper artwork --from-sources` workflow on the
//! background worker so the macOS UI can search Bandcamp & SoundCloud without
//! stalling the UI, present actual cover thumbnails for visual review, and
//! atomically install + embed accepted covers into `master.db` and the audio
//! files (with `master.db` backup and Rekordbox-running safety gate).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::acquire::BackendId;
use crate::format::Origin;
use crate::import::{ArtworkFix, ArtworkSource, SourceCover};

use super::Session;
use super::worker::{CoverDownloadItem, CoverDownloadPayload, CoverSearchSpec, Job, JobKind};

/// Backends whose search results include cover URLs directly without a second
/// download request (matches CLI `ART_CAPABLE_BACKENDS`).
pub const ART_CAPABLE_BACKENDS: [BackendId; 2] = [BackendId::Bandcamp, BackendId::SoundCloud];

/// Score threshold at or above which a batch match is auto-selected for review.
pub const STRONG_COVER_SCORE: u8 = 80;

/// Minimum score kept for batch search proposals (single-track search shows all
/// artwork-bearing offers so the user can pick manually).
pub const BATCH_MIN_COVER_SCORE: u8 = 45;

/// Network-cost guard for a single library-wide missing-cover scan.
pub const MAX_BATCH_COVER_SEARCH: usize = 100;

/// One backend candidate cover for a track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverCandidate {
    pub url: String,
    pub offer_title: String,
    pub offer_artist: String,
    pub backend: String,
    pub score: u8,
}

/// One track in the Cover Review sheet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverProposalItem {
    pub content_id: String,
    pub uuid: String,
    pub path: String,
    pub title: String,
    pub artist: String,
    /// `"embedded"` or `"sidecar"` when the file on disk already holds art.
    pub local_source: Option<String>,
    /// Existing Rekordbox cached artwork path on disk (for before/after context).
    pub current_artwork: Option<String>,
    /// Up to 6 top unique artwork candidates from Bandcamp / SoundCloud.
    pub candidates: Vec<CoverCandidate>,
    /// Default selection index: `-1` = local embedded/sidecar, `0..N` = candidate, `None` = skip.
    pub default_selection: Option<i32>,
}

/// Completed cover search payload awaiting user review in the UI.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverReviewPayload {
    pub tracks: Vec<CoverProposalItem>,
    pub skipped_absent: usize,
    pub skipped_queued: usize,
    pub skipped_has_cover: usize,
    pub truncated: usize,
    pub single_track: bool,
    pub revision: u64,
}

/// Live status for cover searching or downloading/applying.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverStatus {
    /// `"idle"`, `"searching"`, `"applying"`, `"failed"`.
    pub kind: String,
    pub text: String,
    pub done: usize,
    pub total: usize,
}

impl CoverStatus {
    pub fn idle() -> Self {
        Self {
            kind: "idle".into(),
            text: String::new(),
            done: 0,
            total: 0,
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(self.kind.as_str(), "searching" | "applying")
    }
}

/// One user-approved cover selection sent back from the macOS Review sheet.
#[derive(Debug, Clone, Deserialize)]
pub struct CoverSelectionInput {
    pub content_id: String,
    /// `"local"`, `"url"`, or `"file"`.
    pub kind: String,
    /// URL (when `kind == "url"`) or local image path (when `kind == "file"`).
    #[serde(default)]
    pub value: String,
}

/// Session-owned cover-art fetch & review state.
pub struct CoverState {
    pub status: CoverStatus,
    pub review: Option<CoverReviewPayload>,
    pub review_revision: u64,
}

impl Default for CoverState {
    fn default() -> Self {
        Self {
            status: CoverStatus::idle(),
            review: None,
            review_revision: 0,
        }
    }
}

impl Session {
    /// Start a background cover-art scan + Bandcamp/SoundCloud search.
    ///
    /// - When `ids` is empty, scans every local track missing artwork in `master.db`.
    /// - When `ids` is non-empty, inspects those selected tracks (allowing
    ///   replacing existing art for single-track requests or when every selected
    ///   track already has art).
    pub fn start_cover_search(&mut self, ids: &[String], include_existing: bool) -> bool {
        if self.covers.status.is_busy() || self.outstanding_of(JobKind::Cover) > 0 {
            self.status.info("A cover-art fetch is already running.");
            return false;
        }
        if self.worker.is_none() {
            self.status.err("Background worker is unavailable.");
            return false;
        }

        let single_track = ids.len() == 1;
        let selected: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let queued_paths: HashSet<String> = self
            .queue
            .entries
            .iter()
            .filter(|e| !e.state.is_terminal())
            .map(|e| e.acquired_path.to_string_lossy().into_owned())
            .collect();

        // Collect candidate local and cloud-synced audio rows.
        let pool: Vec<_> = if selected.is_empty() {
            self.rows
                .iter()
                .filter(|r| r.origin != Origin::Stream)
                .collect()
        } else {
            self.rows
                .iter()
                .filter(|r| selected.contains(r.id.as_str()) && r.origin != Origin::Stream)
                .collect()
        };

        // If the user explicitly selected tracks and ALL of them already have
        // covers, treat it as a cover replacement request rather than a no-op.
        let all_have_cover = !selected.is_empty() && pool.iter().all(|r| r.artwork.is_some());
        let allow_existing = include_existing || single_track || all_have_cover;

        let cloud_root = crate::paths::cloud_sync_root();
        let mut specs: Vec<CoverSearchSpec> = Vec::new();
        let mut skipped_absent = 0usize;
        let mut skipped_queued = 0usize;
        let mut skipped_has_cover = 0usize;

        for r in pool {
            if !allow_existing && r.artwork.is_some() {
                skipped_has_cover += 1;
                continue;
            }
            let paths_row: Option<(Option<String>, Option<String>)> = self
                .db
                .conn
                .query_row(
                    "SELECT FolderPath, OrgFolderPath FROM djmdContent WHERE ID = ?1",
                    [r.id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .ok();
            let Some((folder_path, org_folder_path)) = paths_row else {
                skipped_absent += 1;
                continue;
            };
            let Some(resolved) = resolve_audio_path(
                folder_path.as_deref(),
                org_folder_path.as_deref(),
                cloud_root.as_deref(),
            ) else {
                skipped_absent += 1;
                continue;
            };
            if crate::presence::online_only(&resolved) {
                skipped_absent += 1;
                continue;
            }
            let path = resolved.to_string_lossy().into_owned();
            if queued_paths.contains(&path) {
                skipped_queued += 1;
                continue;
            }
            let title = r.search_title();
            if title.is_empty() && r.artwork.is_some() {
                continue;
            }
            let artist = Some(r.artist.trim().to_string()).filter(|a| !a.is_empty());
            specs.push(CoverSearchSpec {
                content_id: r.id.clone(),
                uuid: r.uuid.clone(),
                path,
                title,
                artist,
                duration_secs: r.length.filter(|&l| l > 0),
                has_rekordbox_art: r.artwork.is_some(),
                current_artwork: r.artwork.as_deref().map(|p| {
                    self.db
                        .resolve_analysis_path(p)
                        .to_string_lossy()
                        .into_owned()
                }),
            });
        }

        if specs.is_empty() {
            if skipped_has_cover > 0 && skipped_absent == 0 && skipped_queued == 0 {
                self.status.ok("All local tracks already have cover art.");
            } else if skipped_absent > 0 {
                self.status
                    .warn("Selected tracks have no local audio file on disk.");
            } else if skipped_queued > 0 {
                self.status.warn(
                    "Selected tracks have queued analysis transfers; finish or clear them first.",
                );
            } else {
                self.status
                    .info("No local tracks available for cover search.");
            }
            return false;
        }

        let mut truncated = 0usize;
        if specs.len() > MAX_BATCH_COVER_SEARCH {
            truncated = specs.len() - MAX_BATCH_COVER_SEARCH;
            specs.truncate(MAX_BATCH_COVER_SEARCH);
        }

        let total = specs.len();
        let job = Job::CoverSearch {
            tracks: specs,
            single_track,
            skipped_absent,
            skipped_queued,
            skipped_has_cover,
            truncated,
            search_limit: self.cfg.search.limit,
        };

        let submitted = self.worker.as_mut().is_some_and(|w| w.submit(job));
        if !submitted {
            self.status.err("Failed to queue cover search.");
            return false;
        }

        self.covers.status = CoverStatus {
            kind: "searching".into(),
            text: if single_track {
                "Searching for cover art…".into()
            } else {
                format!("Searching cover art for {total} track(s)…")
            },
            done: 0,
            total,
        };
        self.status.info(self.covers.status.text.clone());
        true
    }

    /// Download and apply user-selected covers from the Cover Review sheet.
    pub fn apply_cover_selections(&mut self, selections_json: &str) -> bool {
        if !self.preflight() {
            return false;
        }
        let Some(review) = self.covers.review.as_ref() else {
            self.status.warn("No cover review is open.");
            return false;
        };
        let selections: Vec<CoverSelectionInput> = match serde_json::from_str(selections_json) {
            Ok(v) => v,
            Err(e) => {
                self.status
                    .err(format!("Invalid cover selection payload: {e}"));
                return false;
            }
        };
        if selections.is_empty() {
            self.covers.review = None;
            self.covers.review_revision += 1;
            self.covers.status = CoverStatus::idle();
            self.status.info("No covers selected.");
            return false;
        }

        let by_id: HashMap<&str, &CoverProposalItem> = review
            .tracks
            .iter()
            .map(|t| (t.content_id.as_str(), t))
            .collect();

        let mut local_fixes: Vec<ArtworkFix> = Vec::new();
        let mut downloads: Vec<CoverDownloadItem> = Vec::new();
        let mut file_covers: Vec<SourceCover> = Vec::new();

        for sel in selections {
            let Some(item) = by_id.get(sel.content_id.as_str()) else {
                continue;
            };
            match sel.kind.as_str() {
                "local" => {
                    let source = match item.local_source.as_deref() {
                        Some("embedded") => ArtworkSource::Embedded,
                        Some("sidecar") => ArtworkSource::Sidecar,
                        _ => continue,
                    };
                    local_fixes.push(ArtworkFix {
                        content_id: item.content_id.clone(),
                        uuid: item.uuid.clone(),
                        path: item.path.clone(),
                        source,
                    });
                }
                "url" if !sel.value.is_empty() => {
                    downloads.push(CoverDownloadItem {
                        content_id: item.content_id.clone(),
                        uuid: item.uuid.clone(),
                        audio: PathBuf::from(&item.path),
                        url: sel.value,
                        title: item.title.clone(),
                    });
                }
                "file" if !sel.value.is_empty() => {
                    let img = PathBuf::from(&sel.value);
                    if img.is_file() {
                        file_covers.push(SourceCover {
                            content_id: item.content_id.clone(),
                            uuid: item.uuid.clone(),
                            audio: PathBuf::from(&item.path),
                            image: img,
                        });
                    }
                }
                _ => {}
            }
        }

        let total = local_fixes.len() + downloads.len() + file_covers.len();
        if total == 0 {
            self.status.info("No valid covers selected.");
            return false;
        }

        // If nothing needs network download, apply immediately on the session thread.
        if downloads.is_empty() {
            let payload = CoverDownloadPayload {
                local_fixes,
                ready_covers: file_covers,
                failed: Vec::new(),
            };
            self.on_cover_downloaded(payload);
            return true;
        }

        let timeout_secs = self.cfg.search.timeout_secs.max(15);
        let dl_count = downloads.len();
        let job = Job::CoverDownload {
            local_fixes,
            downloads,
            file_covers,
            timeout_secs,
        };
        let submitted = self.worker.as_mut().is_some_and(|w| w.submit(job));
        if !submitted {
            self.status.err("Failed to queue cover downloads.");
            return false;
        }

        self.covers.status = CoverStatus {
            kind: "applying".into(),
            text: format!("Downloading {dl_count} cover(s)…"),
            done: 0,
            total: dl_count,
        };
        self.status.info(self.covers.status.text.clone());
        true
    }

    pub fn cancel_cover_review(&mut self) {
        if self.covers.review.take().is_some() {
            self.covers.review_revision += 1;
        }
        if !self.covers.status.is_busy() {
            self.covers.status = CoverStatus::idle();
        }
    }

    pub(super) fn on_cover_progress(
        &mut self,
        done: usize,
        total: usize,
        label: String,
        applying: bool,
    ) {
        self.covers.status = CoverStatus {
            kind: if applying { "applying" } else { "searching" }.into(),
            text: label,
            done,
            total,
        };
    }

    pub(super) fn on_cover_searched(&mut self, mut payload: CoverReviewPayload) {
        self.covers.status = CoverStatus::idle();
        let has_any = payload
            .tracks
            .iter()
            .any(|t| t.local_source.is_some() || !t.candidates.is_empty());

        if !has_any && !payload.single_track {
            self.status
                .info("No cover art matches found on enabled backends.");
            return;
        }

        self.covers.review_revision += 1;
        payload.revision = self.covers.review_revision;
        let n_found = payload
            .tracks
            .iter()
            .filter(|t| t.local_source.is_some() || !t.candidates.is_empty())
            .count();
        self.covers.review = Some(payload);
        if n_found > 0 {
            self.status
                .ok(format!("Found cover art for {n_found} track(s)."));
        } else {
            self.status
                .info("No online matches found — you can choose a local image file.");
        }
    }

    pub(super) fn on_cover_downloaded(&mut self, payload: CoverDownloadPayload) {
        self.covers.status = CoverStatus::idle();

        if payload.local_fixes.is_empty() && payload.ready_covers.is_empty() {
            let msg = if payload.failed.is_empty() {
                "No covers could be downloaded.".into()
            } else {
                format!("Cover download failed: {}", payload.failed[0])
            };
            self.status.err(msg);
            return;
        }

        if !self.preflight() {
            return;
        }

        let backup = match self.ensure_session_backup() {
            Ok(p) => p,
            Err(e) => {
                self.status.err(format!("master.db backup failed: {e}"));
                return;
            }
        };

        let mut updated = 0usize;
        let mut rewritten_count = 0usize;

        if !payload.local_fixes.is_empty() {
            match crate::import::apply_artwork_fixes(&mut self.db, &payload.local_fixes) {
                Ok(n) => updated += n,
                Err(e) => {
                    self.status.err(format!(
                        "Applying local artwork failed (backup at {}): {e}",
                        backup.display()
                    ));
                    return;
                }
            }
        }

        if !payload.ready_covers.is_empty() {
            match crate::import::apply_source_covers(&mut self.db, &payload.ready_covers) {
                Ok((n, rewritten)) => {
                    updated += n;
                    rewritten_count = rewritten.len();
                }
                Err(e) => {
                    self.status.err(format!(
                        "Applying downloaded covers failed (backup at {}): {e}",
                        backup.display()
                    ));
                    return;
                }
            }
        }

        // Clean up temporary downloaded cover files under scratch_root.
        if let Ok(scratch) = crate::paths::scratch_root() {
            for c in &payload.ready_covers {
                if c.image.starts_with(&scratch) {
                    let _ = std::fs::remove_file(&c.image);
                }
            }
        }

        self.covers.review = None;
        self.covers.review_revision += 1;
        let _ = self.reload_rows();

        let mut msg = format!("Applied cover art to {updated} track(s).");
        if rewritten_count > 0 {
            msg.push_str(&format!(
                " ({rewritten_count} file(s) embedded — re-export from rekordbox if on USB)"
            ));
        }
        if !payload.failed.is_empty() {
            msg.push_str(&format!(" ({} failed to download)", payload.failed.len()));
        }
        self.status.ok(msg);
    }

    /// Copy album art from `src_id` onto every track in `dst_ids`.
    ///
    /// Resolves the highest-quality artwork available on `src_id` (preferring
    /// full-resolution embedded art when newer than or equal to Rekordbox's
    /// cache, falling back to Rekordbox's cached `artwork.jpg` or a folder
    /// sidecar). Installs into Rekordbox's cache for every destination track
    /// (including WAV and streams) and embeds into local containers that support
    /// artwork (FLAC, MP3, M4A, AIFF), updating `master.db` in one transaction.
    pub fn copy_cover_art(&mut self, src_id: &str, dst_ids: &[String]) -> bool {
        if !self.preflight() {
            return false;
        }

        let mut seen = HashSet::new();
        let targets: Vec<String> = dst_ids
            .iter()
            .filter(|id| id.as_str() != src_id && seen.insert((*id).clone()))
            .cloned()
            .collect();
        if targets.is_empty() {
            self.status
                .warn("No destination tracks selected for cover art.");
            return false;
        }

        struct ArtRow {
            uuid: String,
            title: String,
            folder_path: Option<String>,
            org_folder_path: Option<String>,
            image_path: Option<String>,
        }

        let src_row = self.db.conn.query_row(
            "SELECT UUID, COALESCE(Title, ''), FolderPath, OrgFolderPath, ImagePath
             FROM djmdContent
             WHERE ID = ?1 AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)",
            rusqlite::params![src_id],
            |r| {
                Ok(ArtRow {
                    uuid: r.get(0)?,
                    title: r.get(1)?,
                    folder_path: r.get(2)?,
                    org_folder_path: r.get(3)?,
                    image_path: r.get(4)?,
                })
            },
        );
        let Ok(src) = src_row else {
            self.status.err("Source track not found in master.db.");
            return false;
        };

        let cloud_root = crate::paths::cloud_sync_root();
        let src_audio = resolve_audio_path(
            src.folder_path.as_deref(),
            src.org_folder_path.as_deref(),
            cloud_root.as_deref(),
        );
        let src_cached = src.image_path.as_deref().and_then(|rel| {
            if rel.is_empty() {
                return None;
            }
            let exact = self.db.resolve_analysis_path(rel);
            let full = exact.parent().map(|p| p.join("artwork.jpg"));
            if let Some(full) = full
                && full.is_file()
            {
                return Some(full);
            }
            exact.is_file().then_some(exact)
        });

        let mut temp_extracted: Option<PathBuf> = None;
        let prefer_embedded = match (&src_audio, &src_cached) {
            (Some(audio), None) => crate::artwork::container_holds_art(audio),
            (Some(audio), Some(cached)) => {
                if !crate::artwork::container_holds_art(audio) {
                    false
                } else {
                    let audio_m = std::fs::metadata(audio).and_then(|m| m.modified()).ok();
                    let cache_m = std::fs::metadata(cached).and_then(|m| m.modified()).ok();
                    match (audio_m, cache_m) {
                        (Some(a), Some(c)) => a >= c,
                        _ => true,
                    }
                }
            }
            _ => false,
        };

        let mut src_image: Option<PathBuf> = None;
        if prefer_embedded
            && let Some(audio) = &src_audio
            && let Ok(scratch) = crate::paths::scratch_root()
        {
            let out = scratch.join(format!("copy-art-{}.jpg", src.uuid));
            if crate::artwork::extract(audio, &out).unwrap_or(false) && out.is_file() {
                temp_extracted = Some(out.clone());
                src_image = Some(out);
            }
        }
        if src_image.is_none() {
            src_image = src_cached;
        }
        if src_image.is_none()
            && let Some(audio) = &src_audio
        {
            src_image = crate::artwork::sidecar_for(audio);
        }

        let Some(src_image) = src_image else {
            self.status.err("Source track has no cover art to copy.");
            return false;
        };

        let mut covers: Vec<SourceCover> = Vec::with_capacity(targets.len());
        for dst_id in &targets {
            let row = self.db.conn.query_row(
                "SELECT UUID, FolderPath, OrgFolderPath
                 FROM djmdContent
                 WHERE ID = ?1 AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)",
                rusqlite::params![dst_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            );
            let Ok((uuid, folder_path, org_folder_path)) = row else {
                continue;
            };
            let audio = resolve_audio_path(
                folder_path.as_deref(),
                org_folder_path.as_deref(),
                cloud_root.as_deref(),
            )
            .unwrap_or_default();
            covers.push(SourceCover {
                content_id: dst_id.clone(),
                uuid,
                audio,
                image: src_image.clone(),
            });
        }

        if covers.is_empty() {
            if let Some(p) = temp_extracted {
                let _ = std::fs::remove_file(p);
            }
            self.status.warn("No valid destination tracks found.");
            return false;
        }

        let backup = match self.ensure_session_backup() {
            Ok(p) => p,
            Err(e) => {
                if let Some(p) = temp_extracted {
                    let _ = std::fs::remove_file(p);
                }
                self.status.err(format!("master.db backup failed: {e}"));
                return false;
            }
        };

        let result = crate::import::apply_source_covers(&mut self.db, &covers);
        if let Some(p) = temp_extracted {
            let _ = std::fs::remove_file(p);
        }

        match result {
            Ok((updated, rewritten)) => {
                let _ = self.reload_rows();
                let label = if src.title.is_empty() {
                    src_id.to_string()
                } else {
                    src.title
                };
                let mut msg = format!(
                    "Copied cover art from “{label}” to {updated} {}.",
                    if updated == 1 { "track" } else { "tracks" }
                );
                if !rewritten.is_empty() {
                    msg.push_str(&format!(" ({} file(s) embedded)", rewritten.len()));
                }
                self.status.ok(msg);
                true
            }
            Err(e) => {
                self.status.err(format!(
                    "Failed to copy cover art (backup at {}): {e}",
                    backup.display()
                ));
                false
            }
        }
    }
}

fn resolve_audio_path(
    folder_path: Option<&str>,
    org_folder_path: Option<&str>,
    cloud_root: Option<&Path>,
) -> Option<PathBuf> {
    crate::paths::resolve_audio_path(folder_path, org_folder_path, cloud_root)
}
