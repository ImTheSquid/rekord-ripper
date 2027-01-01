//! The rekordbox library, loaded once into rows anything can filter.
//!
//! Not TUI-specific, though the TUI is its heaviest user: `dump` and
//! `shop --match` want the same rows, and a second loader would be a second set
//! of answers to the same question.

use anyhow::Result;
use rusqlite::Row;

use crate::analysis::normalize_title;
use crate::db::MasterDb;
use crate::query::Fields;

/// A single row in the cached track list. Built once per load; recomputed only
/// after a successful apply batch.
#[derive(Clone, Debug)]
pub struct TrackRow {
    pub id: String,
    pub title: String,
    /// Rekordbox "Mix Name" (`djmdContent.Subtitle`), e.g. `"VIP"`, `"Extended Mix"`.
    pub mix_name: String,
    pub artist: String,
    pub bpm: Option<i64>,
    pub length: Option<i64>,
    pub cue_count: i64,
    pub analysed: i64,
    pub file_type: Option<i64>,
    pub uuid: String,
    /// Musical key as rekordbox names it ("Am", "8A"), empty when unanalysed.
    pub key: String,
    /// Cover art, share-relative (`/PIONEER/Artwork/…`); resolve it with
    /// `MasterDb::resolve_analysis_path`.
    pub artwork: Option<String>,
    pub origin: crate::format::Origin,
    /// Whether a local file is really on this machine; `None` when that cannot
    /// be checked — see `crate::presence`.
    pub present: Option<bool>,

    // Derived once at load — keeps the filter hot path branch-free:
    pub norm_title: String,
    pub locked: bool,
    pub is_unlocked_cueless_audio: bool,
    /// Lowercased `"{title} {artist}"` for substring search.
    pub search_blob: String,
    /// Lowercased folder-qualified playlist paths this track is in, one per
    /// line (`"jack night/jn4"`). Joined rather than kept as a list so a `p:`
    /// term stays one substring test per row, like `search_blob`.
    pub playlist_blob: String,
    /// Space-padded keywords for `is:` / `has:` / `type:`.
    pub tags: String,
}

pub(crate) const AUDIO_FILE_TYPES: &[i64] = &[0, 1, 4, 5, 6, 11, 12];

/// The `djmdContent` columns a row is built from.
///
/// A struct rather than eight positional arguments: at the call site those were
/// eight `r.get(…)` calls in a row, where transposing `bpm` and `length` would
/// have compiled and been wrong. Naming them also lets a test fixture set the
/// two fields it cares about and default the rest.
#[derive(Default)]
pub(crate) struct RowInput {
    pub id: String,
    pub title: Option<String>,
    pub mix_name: Option<String>,
    pub artist: Option<String>,
    pub bpm: Option<i64>,
    pub length: Option<i64>,
    pub analysed: Option<i64>,
    pub file_type: Option<i64>,
    pub cue_count: i64,
}

/// Combine a track's `Title` with its Rekordbox Mix Name (`Subtitle`) for
/// searching and matching, avoiding duplication if the title already contains it.
pub fn combine_title_and_mix(title: &str, mix_name: Option<&str>) -> String {
    let title = title.trim();
    let mix = mix_name.map(str::trim).unwrap_or("");
    if mix.is_empty() {
        return title.to_owned();
    }
    if title.is_empty() {
        return mix.to_owned();
    }
    let clean_mix = mix
        .trim_matches(|c| matches!(c, '(' | ')' | '[' | ']'))
        .trim();
    if !clean_mix.is_empty() && title.to_lowercase().contains(&clean_mix.to_lowercase()) {
        return title.to_owned();
    }
    if mix.starts_with('(') || mix.starts_with('[') {
        format!("{title} {mix}")
    } else {
        format!("{title} ({mix})")
    }
}

impl TrackRow {
    /// `pub(crate)` for the sake of test fixtures in the modules that filter
    /// these rows; `load_rows` is the only caller that matters.
    pub(crate) fn from_db(input: RowInput) -> Self {
        let RowInput {
            id,
            title,
            mix_name,
            artist,
            bpm,
            length,
            analysed,
            file_type,
            cue_count,
        } = input;
        let title = title.unwrap_or_default();
        let mix_name = mix_name.unwrap_or_default();
        let artist = artist.unwrap_or_default();
        let norm_title = normalize_title(&title);
        let analysed = analysed.unwrap_or(0);
        let locked = analysed & 0x80 != 0;
        let is_audio = file_type
            .map(|ft| AUDIO_FILE_TYPES.contains(&ft))
            .unwrap_or(false);
        let is_unlocked_cueless_audio = !locked && cue_count == 0 && is_audio;
        let combined_title = combine_title_and_mix(&title, Some(&mix_name));
        let search_blob = crate::query::text_blob(&combined_title, &artist);
        Self {
            id,
            title,
            mix_name,
            artist,
            bpm,
            length,
            cue_count,
            analysed,
            file_type,
            uuid: String::new(),
            key: String::new(),
            artwork: None,
            origin: crate::format::Origin::default(),
            present: None,
            norm_title,
            locked,
            is_unlocked_cueless_audio,
            search_blob,
            playlist_blob: String::new(),
            tags: String::new(),
        }
    }

    /// Title with Rekordbox Mix Name (`Subtitle`) appended when present and not
    /// already part of the title — used for store/Soulseek/cover searches.
    pub fn search_title(&self) -> String {
        combine_title_and_mix(&self.title, Some(&self.mix_name))
    }

    /// Whether the audio is lossless. `None` for a stream, or a file rekordbox
    /// cannot open.
    pub fn lossless(&self) -> Option<bool> {
        match self.origin {
            crate::format::Origin::Stream => None,
            _ => crate::format::lossless(self.file_type),
        }
    }

    /// The haystacks the filter language searches.
    pub fn fields(&self) -> Fields<'_> {
        Fields {
            text: &self.search_blob,
            playlists: &self.playlist_blob,
            tags: &self.tags,
            bpm: self.bpm,
            length: self.length,
        }
    }

    /// A row with just an identity and a title, for tests that only care about
    /// which rows a rule picks.
    #[cfg(test)]
    pub(crate) fn stub(id: &str, title: &str) -> Self {
        Self::from_db(RowInput {
            id: id.to_string(),
            title: Some(title.to_string()),
            ..Default::default()
        })
    }

    #[cfg(test)]
    pub(crate) fn with_playlists(mut self, paths: &[&str]) -> Self {
        self.playlist_blob = paths.join("\n").to_lowercase();
        self
    }

    #[cfg(test)]
    pub(crate) fn with_tags(mut self, tags: &[&str]) -> Self {
        self.tags = format!(" {} ", tags.join(" "));
        self
    }
}

/// Re-issue the full track-list query. ~3600 rows, sub-100ms.
pub fn load_rows(db: &MasterDb) -> Result<Vec<TrackRow>> {
    let has_subtitle = table_has_column(&db.conn, "djmdContent", "Subtitle");
    let subtitle_col = if has_subtitle {
        "c.Subtitle"
    } else {
        "NULL AS Subtitle"
    };
    let sql = format!(
        "SELECT c.ID, c.Title, {subtitle_col}, c.BPM, c.Length, c.Analysed, c.FileType,
                c.FolderPath, c.OrgFolderPath, c.ServiceID, c.UUID, c.ImagePath, a.Name AS Artist,
                k.ScaleName AS KeyName,
                (SELECT COUNT(*) FROM djmdCue
                  WHERE ContentID = c.ID
                    AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)) AS cue_count
         FROM djmdContent c
         LEFT JOIN djmdArtist a ON a.ID = c.ArtistID
         LEFT JOIN djmdKey k ON k.ID = c.KeyID
         WHERE c.rb_local_deleted = 0 OR c.rb_local_deleted IS NULL
         ORDER BY c.Title COLLATE NOCASE"
    );

    let cloud_root = crate::paths::cloud_sync_root();
    let mut stmt = db.conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r: &Row<'_>| {
        let mut row = TrackRow::from_db(RowInput {
            id: r.get("ID")?,
            title: r.get("Title")?,
            mix_name: r.get("Subtitle")?,
            artist: r.get("Artist")?,
            bpm: r.get("BPM")?,
            length: r.get("Length")?,
            analysed: r.get("Analysed")?,
            file_type: r.get("FileType")?,
            cue_count: r.get("cue_count")?,
        });
        let path = r.get::<_, Option<String>>("FolderPath")?;
        let org_path = r.get::<_, Option<String>>("OrgFolderPath")?;
        let path = path.as_deref();
        let origin = crate::format::origin(row.file_type, path, r.get("ServiceID")?);
        let present = crate::presence::check_with_cloud(
            origin,
            path,
            org_path.as_deref(),
            cloud_root.as_deref(),
        );
        row.tags = crate::format::track_tags(crate::format::TrackFacts {
            origin,
            file_type: row.file_type,
            cue_count: row.cue_count,
            locked: row.locked,
            present,
        });
        row.origin = origin;
        row.present = present;
        row.uuid = r.get::<_, Option<String>>("UUID")?.unwrap_or_default();
        row.key = r.get::<_, Option<String>>("KeyName")?.unwrap_or_default();
        row.artwork = r
            .get::<_, Option<String>>("ImagePath")?
            .filter(|p| !p.is_empty());
        Ok(row)
    })?;
    let mut out = rows.collect::<rusqlite::Result<Vec<_>>>()?;

    // A rekordbox version without the playlist tables costs `p:` filtering, not
    // the track list.
    let mut playlists = crate::playlists::blobs_by_track(db).unwrap_or_default();
    for row in &mut out {
        row.playlist_blob = playlists.remove(&row.id).unwrap_or_default();
    }
    Ok(out)
}

pub(crate) fn table_has_column(conn: &rusqlite::Connection, table: &str, column: &str) -> bool {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return false;
    };
    let Ok(mut rows) = stmt.query([]) else {
        return false;
    };
    while let Ok(Some(row)) = rows.next() {
        if let Ok(name) = row.get::<_, String>(1)
            && name.eq_ignore_ascii_case(column)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combine_title_and_mix_appends_without_duplicating() {
        assert_eq!(combine_title_and_mix("Archangel", None), "Archangel");
        assert_eq!(combine_title_and_mix("Archangel", Some("")), "Archangel");
        assert_eq!(
            combine_title_and_mix("Archangel", Some("VIP")),
            "Archangel (VIP)"
        );
        assert_eq!(
            combine_title_and_mix("Archangel", Some("(Extended Mix)")),
            "Archangel (Extended Mix)"
        );
        assert_eq!(
            combine_title_and_mix("Archangel (VIP)", Some("VIP")),
            "Archangel (VIP)"
        );
        assert_eq!(
            combine_title_and_mix("Archangel (Skream Remix)", Some("skream remix")),
            "Archangel (Skream Remix)"
        );
    }
}
