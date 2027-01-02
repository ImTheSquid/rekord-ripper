//! Combine independent discoveries and files. Only a strong, unambiguous
//! match can remove an outstanding request.
use crate::{
    catalog::{self, Entry, Local},
    discovery::{Meta, Offer},
    inbox::{Inbox, Item},
};
use anyhow::{Context, Result};
use rusqlite::params;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct Request {
    pub item: Item,
    pub meta: Option<Meta>,
    pub offer: Option<Offer>,
    pub checked: i64,
    pub custom: Option<String>,
    pub manual: Option<String>,
}
impl Request {
    // Some releases put the guest in the artist tag instead of the title.
    // Preserve both names and any version text outside the final credit.
    pub fn credited_track(&self) -> Option<(String, String)> {
        use std::sync::LazyLock;
        static GUEST: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(
                r"(?i)^(.+?)\s+[\[(](?:w/\s*|(?:with|feat\.?|ft\.?)\s+)([^()\[\]]+)[\])]$",
            )
            .unwrap()
        });
        let m = self.meta.as_ref()?;
        if self.custom.is_some() || m.count != 0 || m.artist.trim().is_empty() {
            return None;
        }
        let parts = GUEST.captures(m.title.trim())?;
        let guest = parts[2].trim();
        let artist = m.artist.trim();
        if norm(guest).is_empty() || norm(&parts[1]).contains(&norm(artist)) {
            return None;
        }
        let credit = if norm(artist).ends_with(&norm(guest)) {
            artist.to_owned()
        } else {
            format!("{artist} {guest}")
        };
        Some((credit, parts[1].trim().to_owned()))
    }
    pub fn title(&self) -> String {
        self.custom
            .as_ref()
            .or_else(|| {
                self.meta
                    .as_ref()
                    .map(|m| &m.title)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(&self.item.title)
            .clone()
    }
    pub fn label(&self) -> String {
        let title = self.title();
        if let Some(m) = &self.meta
            && !m.artist.is_empty()
            && self.custom.is_none()
            && !norm(&title).contains(&norm(&m.artist))
        {
            return format!("{} — {title}", m.artist);
        }
        title
    }
    pub fn artist_link(&self) -> Option<&str> {
        self.meta
            .as_ref()
            .and_then(|m| m.buy.as_deref())
            .or_else(|| {
                let u = url::Url::parse(&self.item.url).ok()?;
                let h = u.host_str()?;
                (h.ends_with(".bandcamp.com")
                    || h == "hypeddit.com"
                    || h.ends_with(".hypeddit.com")
                    || h == "bandcamp.com"
                    || h == "beatport.com"
                    || h.ends_with(".beatport.com"))
                .then_some(self.item.url.as_str())
            })
    }
    pub fn buy_link(&self) -> Option<&str> {
        self.artist_link()
            .or_else(|| self.offer.as_ref()?.url.as_deref())
    }
    pub fn sc_free_download(&self) -> bool {
        crate::shop::direct_sc(self) && self.meta.as_ref().is_some_and(|m| m.sc_free_download)
    }
    pub fn loading_metadata(&self) -> bool {
        self.custom.is_none()
            && self.meta.is_none()
            && self.offer.is_none()
            && (!self.item.liked || !self.item.url.contains("soundcloud.com/"))
    }
    /// Cleaned `(title, artist)` fallback for importing an untagged file that
    /// matched this discovery request.
    pub fn fallback_metadata(&self) -> crate::filing::Fallback {
        let non_empty = |s: &str| {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        if let Some(m) = &self.meta {
            let artist = non_empty(&m.artist).or_else(|| non_empty(&m.uploader));
            if m.count > 0 {
                // Album request: `m.title` is the album name, not a track title.
                return crate::filing::Fallback {
                    title: None,
                    artist,
                };
            }
            if is_unstructured_url(&self.item.url) {
                let (title, artist) =
                    rekord_ripper::audio::parse_unstructured_metadata(artist.as_deref(), &m.title);
                return crate::filing::Fallback { title, artist };
            }
            return crate::filing::Fallback {
                title: non_empty(&m.title),
                artist,
            };
        }

        let raw = self.custom.as_deref().unwrap_or(&self.item.title).trim();
        if raw.is_empty()
            || raw.starts_with("SoundCloud track ")
            || raw.starts_with("SoundCloud set ")
        {
            return crate::filing::Fallback::default();
        }
        let (title, artist) = rekord_ripper::audio::parse_unstructured_metadata(None, raw);
        crate::filing::Fallback { title, artist }
    }
}

fn is_unstructured_url(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    ["soundcloud.com", "youtube.com", "youtu.be"]
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

pub fn requests(db: &Inbox) -> Result<Vec<Request>> {
    let mut stmt = db.0.prepare(
        "SELECT id,meta,offer,coalesce(checked,0),override_title,manual_path FROM details",
    )?;
    let mut meta = HashMap::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let m: Option<Meta> = row
            .get::<_, Option<String>>(1)?
            .map(|s| serde_json::from_str(&s))
            .transpose()?;
        let o: Option<Offer> = row
            .get::<_, Option<String>>(2)?
            .map(|s| serde_json::from_str(&s))
            .transpose()?;
        meta.insert(
            row.get::<_, i64>(0)?,
            (
                m,
                o,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ),
        );
    }
    Ok(db
        .items()?
        .into_iter()
        .map(|item| {
            let (meta, offer, checked, custom, manual) = meta.remove(&item.id).unwrap_or_default();
            Request {
                item,
                meta,
                offer,
                checked,
                custom,
                manual,
            }
        })
        .collect())
}

fn forget(db: &Inbox, id: i64) -> Result<()> {
    db.0.execute("DELETE FROM match_memory WHERE id=?1", [id])?;
    db.0.execute("DELETE FROM rejected_matches WHERE id=?1", [id])?;
    Ok(())
}
pub fn edit(db: &Inbox, id: i64, title: &str) -> Result<()> {
    let tx = db.writer()?;
    forget(db, id)?;
    db.0.execute("INSERT INTO details(id,override_title) VALUES(?1,?2) ON CONFLICT(id)
       DO UPDATE SET override_title=excluded.override_title,offer=NULL,checked=NULL,manual_path=NULL",
       params![id,(!title.trim().is_empty()).then_some(title.trim())])?;
    tx.commit()?;
    Ok(())
}
fn digest(p: &std::path::Path, stamp: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    if crate::filing::stamp(p).ok()? != stamp {
        return None;
    }
    let mut hash = Sha256::new();
    std::io::copy(&mut std::fs::File::open(p).ok()?, &mut hash).ok()?;
    (crate::filing::stamp(p).ok()? == stamp).then(|| format!("{:x}", hash.finalize()))
}
pub fn bind(db: &Inbox, id: i64, hit: Option<&Entry>) -> Result<()> {
    let tx = db.writer()?;
    let path = hit.and_then(|f| f.file.path.to_str());
    if let Some(f) = hit {
        anyhow::ensure!(path.is_some() && crate::filing::stamp(&f.file.path)?==f.stamp &&
            db.0.query_row("SELECT EXISTS(SELECT 1 FROM inventory WHERE path=?1 AND stamp=?2 AND active=1)",params![path,f.stamp],|r|r.get::<_,bool>(0))?,
            "File changed. Rescan before matching");
    }
    forget(db, id)?;
    db.0.execute("INSERT INTO details(id,manual_path) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET manual_path=excluded.manual_path",params![id,path])?;
    if let Some(f) = hit {
        save_match(db, id, f, true, None)?;
        // Associating a track explicitly un-excludes it (including >15 min items)
        // so it moves immediately into Filed or Downloaded.
        db.0.execute(
            "INSERT OR REPLACE INTO exclusions(key,excluded) VALUES(?1,0)",
            [format!("id:{id}")],
        )?;
    } else {
        // Let an obsolete saved download be proposed again after clearing its match.
        db.0.execute("DELETE FROM batch WHERE id=?1 AND state='saved'", [id])?;
    }
    tx.commit()?;
    Ok(())
}
struct Memory {
    path: PathBuf,
    stamp: String,
    track: Option<String>,
    digest: Option<String>,
}
impl Memory {
    fn matches(&self, file: &Entry) -> bool {
        if self.stamp == file.stamp {
            return true;
        }
        // Legacy stamps have no persistent volume ID. Require the same path
        // and unchanged inode, size, and timestamp, plus the same Rekordbox
        // track ID when one was previously recorded.
        self.path == file.file.path
            && self
                .track
                .as_ref()
                .is_none_or(|track| file.file.track.as_ref() == Some(track))
            && crate::platform::legacy_file_stamp_matches(&self.stamp, &file.stamp)
    }
}
fn save_match(
    db: &Inbox,
    id: i64,
    f: &Entry,
    manual: bool,
    existing_digest: Option<&str>,
) -> Result<()> {
    let path = f.file.path.to_str().context("Invalid audio path")?;
    // Hash only confirmed bindings. Stamp checks handle moves on the same volume,
    // and existing digests already cover unchanged files across stamp upgrades.
    let hash = if manual {
        existing_digest
            .map(str::to_owned)
            .or_else(|| digest(&f.file.path, &f.stamp))
    } else {
        None
    };
    db.0.execute(
        "INSERT OR REPLACE INTO match_memory(id,path,stamp,track,digest) VALUES(?1,?2,?3,?4,?5)",
        params![id, path, f.stamp, f.file.track, hash],
    )?;
    if manual {
        db.0.execute(
            "UPDATE details SET manual_path=?1 WHERE id=?2 AND manual_path<>?1",
            params![path, id],
        )?;
    }
    Ok(())
}
#[derive(Clone)]
pub struct Hint {
    pub reason: &'static str,
    pub candidate: Option<Entry>,
}
impl Hint {
    pub fn describe(&self) -> String {
        match &self.candidate {
            Some(f) => format!("{} · {}", self.reason, f.file.path.display()),
            None => self.reason.into(),
        }
    }
}
pub fn dismiss(db: &Inbox, row: &Row) -> Result<()> {
    let id = row.request.as_ref().context("No request")?.item.id;
    let h = row.hint.as_ref().context("No suggestion")?;
    let tx = db.writer()?;
    if let Some(f) = &h.candidate {
        db.0.execute(
            "INSERT OR IGNORE INTO rejected_matches VALUES(?1,?2)",
            params![id, f.stamp],
        )?;
    }
    db.0.execute("UPDATE details SET manual_path=NULL WHERE id=?1", [id])?;
    db.0.execute("DELETE FROM match_memory WHERE id=?1", [id])?;
    // Let an obsolete successful job be proposed again, never automatically requeue it.
    db.0.execute("DELETE FROM batch WHERE id=?1 AND state='saved'", [id])?;
    tx.commit()?;
    Ok(())
}

// Only discard a whitespace-separated hashtag tail. A version hashtag
// (including a compound like #ClubRemix) is meaningful.
fn promotional(s: &str) -> Option<String> {
    let mut base = s.trim();
    let mut stripped = false;
    while let Some((prefix, word)) = base.rsplit_once(char::is_whitespace) {
        let Some(tag) = word.strip_prefix('#') else {
            break;
        };
        if tag.is_empty()
            || !tag.chars().all(|c| c.is_alphanumeric() || c == '_')
            || [
                "mix",
                "edit",
                "bootleg",
                "flip",
                "version",
                "dub",
                "vip",
                "instrumental",
                "live",
                "remaster",
                "acapella",
                "spedup",
                "slowed",
                "rework",
                "extended",
                "demo",
            ]
            .iter()
            .any(|v| norm(tag).contains(v))
        {
            return None;
        }
        base = prefix.trim_end();
        stripped = true;
    }
    (stripped && title(base).chars().count() >= 4).then(|| title(base))
}

pub fn norm(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}
pub(crate) fn title(s: &str) -> String {
    let s = s
        .split_once(" -- ")
        .filter(|(date, _)| {
            date.split('.').count() == 3 && date.chars().all(|c| c.is_ascii_digit() || c == '.')
        })
        .map_or(s, |(_, rest)| rest);
    let lower = s
        .to_lowercase()
        .replace("you're ", "you are ")
        .replace("you’re ", "you are ");
    let mut result = norm(lower.split(" (out now").next().unwrap_or(""));
    for suffix in ["freedownload", "freedl"] {
        if let Some(t) = result.strip_suffix(suffix) {
            result = t.into();
        }
    }
    result
}
// Only split explicit artist credits. Keep every mix/version word intact.
pub(crate) fn split_credit(s: &str) -> Option<(String, String)> {
    [" - ", " – ", " — "]
        .iter()
        .find_map(|sep| s.split_once(sep))
        .map(|(a, t)| (norm(a), title(t)))
}

/// Strip a leading track number (`"01 "`, `"02. "`, `"12 - "`) from a Bandcamp
/// track segment inside a 3-part filename like `"Artist - Album - 01 Title"`.
pub(crate) fn strip_track_number(s: &str) -> Option<&str> {
    let trimmed = s.trim_start();
    let digits_end = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if !(1..=3).contains(&digits_end) {
        return None;
    }
    let rest = &trimmed[digits_end..];
    let after = rest
        .strip_prefix(". ")
        .or_else(|| rest.strip_prefix(" - "))
        .or_else(|| rest.strip_prefix(' '))?;
    let after = after.trim_start();
    (!after.is_empty()).then_some(after)
}

/// Parse Bandcamp's `"Artist - Album - 01 Title"` or standard `"Artist - Title"`
/// from an untagged audio filename stem (common for WAV downloads).
pub(crate) fn parse_untagged_filename(stem: &str) -> Option<(String, String, String)> {
    for sep in [" - ", " – ", " — "] {
        let parts: Vec<&str> = stem.split(sep).collect();
        if parts.len() >= 3
            && let Some(track_title) = strip_track_number(parts[2..].join(sep).as_str())
        {
            let a = norm(parts[0]);
            let alb = norm(parts[1]);
            let t = title(track_title);
            if !a.is_empty() && !t.is_empty() {
                return Some((a, t, alb));
            }
        }
    }
    let (a, t) = split_credit(stem)?;
    (!a.is_empty() && !t.is_empty()).then_some((a, t, String::new()))
}

/// Strip trailing studio/mastering/encoding words (e.g. `FIN`, `FINAL`,
/// `MASTER`, `320k`, `24bit`, `v2`) from a filename segment without ever
/// stripping mix/version markers (`remix`, `rmx`, `vip`, `edit`, `dub`, etc.).
fn is_bounce_token(tok: &str) -> bool {
    let lower = tok.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "fin"
            | "final"
            | "master"
            | "mastered"
            | "mstr"
            | "premaster"
            | "unmastered"
            | "mixdown"
            | "bounce"
            | "wav"
            | "mp3"
            | "flac"
            | "aiff"
            | "aif"
            | "m4a"
            | "320"
            | "320k"
            | "320kbps"
            | "256k"
            | "256kbps"
            | "192k"
            | "192kbps"
            | "128k"
            | "128kbps"
            | "16bit"
            | "24bit"
            | "32bit"
            | "44k"
            | "441"
            | "44100"
            | "48k"
            | "48000"
    ) || (lower.starts_with('v') && lower.len() == 2 && lower.as_bytes()[1].is_ascii_digit())
}

fn strip_master_suffix(s: &str) -> String {
    let mut cur = s.trim();
    loop {
        let trimmed = cur.trim_end_matches([' ', '_', '-', '.', ')', ']']);
        let Some((head, tail)) = trimmed.rsplit_once([' ', '_', '-', '.', '(', '[']) else {
            break;
        };
        if !head.trim().is_empty() && is_bounce_token(tail) {
            cur = head.trim_end_matches([' ', '_', '-', '.', '(', '[']);
        } else {
            break;
        }
    }
    title(cur)
}

/// Clean a producer bounce filename stem (e.g. `warpmode170_320k`,
/// `Trap Queen 175bpm`, `Track_174_master`) down to its normalized base title.
/// Returns `None` when nothing was stripped or the result is too short.
fn clean_bounce_stem(stem: &str) -> Option<String> {
    let orig = title(stem);
    let mut cur = stem.trim();
    let mut stripped_meta = false;

    loop {
        let trimmed = cur.trim_end_matches([' ', '_', '-', '.']);
        // Strip trailing parenthesized/bracketed BPM or bounce tags, e.g. `(170)` or `[320k]`.
        if let Some((open, _close)) = [('(', ')'), ('[', ']')]
            .into_iter()
            .find(|(_, c)| trimmed.ends_with(*c))
            && let Some(pos) = trimmed.rfind(open)
        {
            let inner = trimmed[pos + 1..trimmed.len() - 1].trim();
            let head = trimmed[..pos].trim_end();
            let bpm_inner = inner
                .to_ascii_lowercase()
                .strip_suffix("bpm")
                .unwrap_or(inner)
                .trim()
                .parse::<u16>()
                .ok()
                .is_some_and(|n| (50..=300).contains(&n));
            let bounce_inner = !inner.is_empty()
                && inner
                    .split([' ', '_', '-', '.'])
                    .filter(|t| !t.is_empty())
                    .all(is_bounce_token);
            if !head.is_empty() && (bpm_inner || bounce_inner) {
                cur = head;
                stripped_meta = true;
                continue;
            }
        }
        // Strip trailing separated bounce/encoding token or `<bpm>bpm` or `_<bpm>`.
        if let Some(sep_idx) = trimmed.rfind([' ', '_', '-', '.']) {
            let sep = trimmed.as_bytes()[sep_idx] as char;
            let head = &trimmed[..sep_idx];
            let tail = &trimmed[sep_idx + 1..];
            if !head.trim().is_empty() && !tail.is_empty() {
                let tail_lower = tail.to_ascii_lowercase();
                let explicit_bpm = tail_lower
                    .strip_suffix("bpm")
                    .and_then(|d| d.trim().parse::<u16>().ok())
                    .is_some_and(|n| (50..=300).contains(&n));
                let sep_bpm = (sep == '_' || stripped_meta)
                    && tail
                        .parse::<u16>()
                        .ok()
                        .is_some_and(|n| (50..=300).contains(&n));
                if is_bounce_token(tail) || explicit_bpm || sep_bpm {
                    cur = head;
                    stripped_meta = true;
                    continue;
                }
            }
        }
        // Strip a BPM glued directly onto a word (e.g. `warpmode170` after stripping `_320k`,
        // or `warpmode170bpm`), requiring a 4+ letter alphabetic prefix.
        let lower = trimmed.to_ascii_lowercase();
        let (body, had_bpm_word) = match lower.strip_suffix("bpm") {
            Some(rest) => (&trimmed[..rest.len()], true),
            None => (trimmed, false),
        };
        if had_bpm_word || stripped_meta {
            let digit_start = body.trim_end_matches(|c: char| c.is_ascii_digit()).len();
            let digits = &body[digit_start..];
            let prefix = &body[..digit_start];
            if (2..=3).contains(&digits.len())
                && digits
                    .parse::<u16>()
                    .ok()
                    .is_some_and(|n| (50..=300).contains(&n))
                && prefix.len() >= 4
                && prefix
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_ascii_alphabetic())
            {
                cur = prefix;
                stripped_meta = true;
                continue;
            }
        }
        break;
    }

    let cleaned = title(cur);
    (stripped_meta && cleaned.len() >= 3 && cleaned != orig).then_some(cleaned)
}

/// Strip trailing `[...]` / `(...)` remix or tag brackets to obtain the base title
/// (e.g. `"WARPmode [tetra rmx]"` -> `"warpmode"`).
fn base_title(s: &str) -> Option<String> {
    let full = title(s);
    let mut cur = s.trim();
    loop {
        let trimmed = cur.trim_end();
        let Some((open, _)) = [('(', ')'), ('[', ']')]
            .into_iter()
            .find(|(_, c)| trimmed.ends_with(*c))
        else {
            break;
        };
        let Some(pos) = trimmed.rfind(open) else {
            break;
        };
        let head = trimmed[..pos].trim_end();
        if head.is_empty() {
            break;
        }
        cur = head;
    }
    let base = title(cur);
    (base.len() >= 5 && base != full).then_some(base)
}

fn split_credit_clean(s: &str) -> Option<(String, String)> {
    [" - ", " – ", " — "]
        .iter()
        .find_map(|sep| s.split_once(sep))
        .map(|(a, t)| (strip_master_suffix(a), strip_master_suffix(t)))
        .filter(|(a, t)| !a.is_empty() && !t.is_empty())
}

fn untagged_tempo_title(stem: &str) -> Option<String> {
    use std::sync::LazyLock;
    static BPM: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)^(.+?)\s+[(\[]?(\d{2,3})\s*bpm[)\]]?$").unwrap());
    let parts = BPM.captures(stem.trim())?;
    let bpm = parts[2].parse::<u16>().ok()?;
    (50..=300).contains(&bpm).then(|| title(&parts[1]))
}

pub struct Key {
    t: String,
    t_clean: String,
    artist: String,
    has_artist_tag: bool,
    full: String,
    stem: String,
    credit: Option<(String, String)>,
    credit_clean: Option<(String, String)>,
    tempo_title: Option<String>,
    bounce_title: Option<String>,
    bounce_stem: Option<String>,
    album: String,
    album_artist: String,
    seconds: i64,
}
impl Key {
    pub fn new(f: &Local) -> Self {
        let filename = f.stem();
        let stem = title(&filename);
        let (mut t, mut artist, mut album) = (title(&f.title), norm(&f.artist), norm(&f.album));
        let has_artist_tag = !artist.is_empty();
        let mut t_clean = strip_master_suffix(&f.title);
        if t.is_empty()
            && artist.is_empty()
            && let Some((fa, ft, falb)) = parse_untagged_filename(&filename)
        {
            artist = fa;
            t = ft;
            if album.is_empty() {
                album = falb;
            }
        }
        if t_clean.is_empty() {
            t_clean = strip_master_suffix(&filename);
        }
        let tempo_title = if artist.is_empty() && (t.is_empty() || t == stem) {
            untagged_tempo_title(&filename)
        } else {
            None
        };
        let bounce_title = (!f.title.is_empty())
            .then(|| clean_bounce_stem(&f.title))
            .flatten();
        let bounce_stem = if f.title.is_empty() || t == stem {
            clean_bounce_stem(&filename)
        } else {
            None
        };
        Self {
            full: format!("{artist}{t}"),
            t,
            t_clean,
            artist,
            has_artist_tag,
            stem,
            credit: split_credit(&f.title).or_else(|| {
                f.title
                    .is_empty()
                    .then(|| split_credit(&filename))
                    .flatten()
            }),
            credit_clean: split_credit_clean(&f.title).or_else(|| split_credit_clean(&filename)),
            tempo_title,
            bounce_title,
            bounce_stem,
            album,
            album_artist: norm(&f.album_artist),
            seconds: f.seconds,
        }
    }
}
pub struct Query {
    promo: Option<String>,
    t: String,
    base: Option<String>,
    credited: Option<(String, String)>,
    credit: Option<(String, String)>,
    artist: String,
    uploader: String,
    slug: String,
    seconds: i64,
    album: usize,
}
impl Query {
    pub fn new(r: &Request) -> Self {
        let m = r.meta.clone().unwrap_or_default();
        let slug = r
            .item
            .url
            .strip_prefix("https://soundcloud.com/")
            .and_then(|s| s.split('/').next())
            .unwrap_or_default();
        Self {
            promo: r
                .custom
                .is_none()
                .then(|| promotional(&r.title()))
                .flatten(),
            t: title(&r.title()),
            base: base_title(&r.title()),
            credit: split_credit(&r.title()),
            credited: r.credited_track().map(|(a, t)| (norm(&a), title(&t))),
            artist: norm(&m.artist),
            uploader: norm(&m.uploader),
            slug: norm(slug),
            seconds: m.seconds,
            album: m.count,
        }
    }
    pub fn matches(&self, k: &Key) -> bool {
        self.matches_track(k, true)
    }
    pub fn matches_download(&self, k: &Key) -> bool {
        self.matches_track(k, false)
    }
    /// Relaxed match used ONLY in the Browser Downloads watcher for a track the
    /// user explicitly approved to download manually (`browser`/`opened`), where
    /// producers frequently drop remix brackets or append BPM/bitrate suffixes
    /// (e.g. `warpmode170_320k.mp3` for `WARPmode [tetra rmx]`).
    pub fn matches_approved_download(&self, k: &Key) -> bool {
        if self.album > 0
            || self.seconds <= 0
            || k.seconds <= 0
            || self.seconds.abs_diff(k.seconds) > 4
        {
            return false;
        }
        let (credit_left, credit_right) = k
            .credit_clean
            .as_ref()
            .map_or(("", ""), |(l, r)| (l.as_str(), r.as_str()));
        let candidates = [
            k.t.as_str(),
            k.t_clean.as_str(),
            k.stem.as_str(),
            k.bounce_title.as_deref().unwrap_or(""),
            k.bounce_stem.as_deref().unwrap_or(""),
            credit_left,
            credit_right,
        ];
        if self.t.len() >= 5 && candidates.iter().any(|c| *c == self.t) {
            return true;
        }
        if let Some(base) = &self.base
            && base.len() >= 5
            && candidates.contains(&base.as_str())
        {
            return true;
        }
        false
    }
    fn likely(&self, k: &Key) -> bool {
        if self.album > 0
            || self.t.len() < 5
            || k.seconds <= 0
            || self.seconds <= 0
            || self.seconds.abs_diff(k.seconds) > 4
        {
            return false;
        }
        let same_artist =
            !k.artist.is_empty() && (self.artist == k.artist || self.uploader == k.artist);
        let t = self.promo.as_ref().unwrap_or(&self.t);
        let same_title = t == &k.t
            || t == &k.stem
            || t == &k.full
            || k.bounce_stem.as_deref() == Some(t.as_str())
            || k.bounce_title.as_deref() == Some(t.as_str());
        let same_base = self.base.as_deref().is_some_and(|b| {
            b.len() >= 5
                && (k.t == b
                    || k.stem == b
                    || k.bounce_stem.as_deref() == Some(b)
                    || k.bounce_title.as_deref() == Some(b))
        });
        (same_title && (same_artist || t.len() >= 8))
            || same_base
            || (same_artist
                && t.len() >= 7
                && k.t.len() >= 7
                && (k.t.contains(t) || t.contains(&k.t)))
    }
    fn matches_track(&self, k: &Key, allow_duration_only: bool) -> bool {
        if self.t.len() < 3 || self.album > 0 {
            return false;
        }
        let artist_eq = |candidate: &str| {
            !candidate.is_empty()
                && [
                    self.artist.as_str(),
                    self.uploader.as_str(),
                    self.slug.as_str(),
                ]
                .iter()
                .any(|a| {
                    !a.is_empty() && (candidate == *a || (a.len() >= 5 && candidate.contains(a)))
                })
        };
        let artist = artist_eq(&k.artist);
        let duration = self.seconds > 0 && k.seconds > 0;
        if duration
            && self.seconds.abs_diff(k.seconds) <= 2
            && !self.artist.is_empty()
            && self.artist == k.artist
            && self
                .promo
                .as_ref()
                .is_some_and(|t| t == &k.t || t == &k.full)
        {
            return true;
        }
        if duration && self.seconds.abs_diff(k.seconds) > 4 {
            return false;
        }
        if duration
            && self
                .credited
                .as_ref()
                .is_some_and(|(a, t)| a == &k.artist && t == &k.t)
        {
            return true;
        }
        // Normal `Artist - Title [FIN/MASTER/320k]` or reversed `Title - Artist [FIN/MASTER]`
        // producer bounces (e.g. `I GOT 100 - HAVOC FIN.wav` for `HAVOC — I GOT 100`).
        // Never override an explicit conflicting artist tag on the file.
        if (!k.has_artist_tag || artist)
            && let Some((left, right)) = &k.credit_clean
        {
            if (right == &self.t && artist_eq(left)) || (left == &self.t && artist_eq(right)) {
                return true;
            }
            if let Some((req_a, req_t)) = &self.credit
                && ((left == req_t && right == req_a) || (left == req_a && right == req_t))
            {
                return true;
            }
        }
        if duration && self.seconds.abs_diff(k.seconds) <= 2 && self.t.len() >= 12 {
            // Artist-uploaded MP3 with no tags and a tempo appended by the DJ.
            if k.tempo_title.as_ref() == Some(&self.t) {
                return true;
            }
            // Bandcamp often credits the remixer as artist, then puts the
            // original artist before the title. Require both credits.
            if artist
                && k.credit
                    .as_ref()
                    .is_some_and(|(a, t)| !a.is_empty() && a == &self.artist && t == &self.t)
            {
                return true;
            }
            // Conversely a SoundCloud title may include an extra artist.
            // Require the same named remixer in the title AND the artist tag.
            if k.artist == self.artist
                && k.artist.len() >= 4
                && k.t.len() >= 12
                && k.t.contains(&k.artist)
                && self
                    .credit
                    .as_ref()
                    .is_some_and(|(a, t)| !a.is_empty() && t == &k.t)
            {
                return true;
            }
        }
        let direct = self.t == k.t
            || self.t == k.t_clean
            || self.t == k.full
            || self.t == k.stem
            || k.bounce_stem.as_deref() == Some(self.t.as_str())
            || k.bounce_title.as_deref() == Some(self.t.as_str());
        let named = [&self.artist, &self.uploader]
            .iter()
            .any(|a| !a.is_empty() && k.stem == format!("{a}{}", self.t));
        let distinctive = allow_duration_only
            && self.t.len() >= 9
            && duration
            && self.seconds.abs_diff(k.seconds) <= 2;
        named || (direct && (artist || distinctive || (!k.artist.is_empty() && self.t == k.full)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Need,
    Downloaded,
    Filed,
    Excluded,
}
const MAX_SECONDS: i64 = 15 * 60;
#[derive(Clone)]
pub struct Row {
    pub hint: Option<Hint>,
    pub request: Option<Request>,
    pub local: Option<Entry>,
    pub group: Group,
}
impl Row {
    pub fn duration(&self) -> i64 {
        self.request
            .as_ref()
            .and_then(|r| r.meta.as_ref())
            .filter(|m| m.count == 0 && m.seconds > 0)
            .map(|m| m.seconds)
            .or_else(|| self.local.as_ref().map(|f| f.file.seconds))
            .unwrap_or_default()
    }
    pub fn toggle_excluded(&self, db: &Inbox) -> Result<()> {
        db.0.execute(
            "INSERT OR REPLACE INTO exclusions(key,excluded) VALUES(?1,?2)",
            params![self.key(), self.group != Group::Excluded],
        )?;
        Ok(())
    }
    pub fn label(&self) -> String {
        if let Some(r) = &self.request {
            r.label()
        } else {
            self.local.as_ref().unwrap().file.label()
        }
    }
    pub fn key(&self) -> String {
        if let Some(r) = &self.request {
            format!("id:{}", r.item.id)
        } else {
            self.local
                .as_ref()
                .unwrap()
                .file
                .path
                .to_string_lossy()
                .into_owned()
        }
    }
    pub fn status(&self) -> &'static str {
        if self.group == Group::Excluded {
            if self.local.as_ref().is_some_and(|f| f.file.filed) {
                return "In Library";
            }
            if let Some(h) = &self.hint {
                return h.reason;
            }
            return if self.duration() > MAX_SECONDS {
                ">15 min"
            } else {
                "Excluded"
            };
        }
        if let Some(h) = &self.hint {
            return h.reason;
        }
        if let Some(f) = &self.local {
            if f.file.moved {
                "Relocate"
            } else if f.file.filed {
                "Filed"
            } else if f.error.is_some() {
                "Retry"
            } else if f.automatic() {
                "Queued"
            } else {
                "Review"
            }
        } else if let Some(r) = &self.request {
            if r.sc_free_download() {
                "SC Free DL"
            } else if r.artist_link().is_some() {
                "Artist ↗"
            } else if r.buy_link().is_some() {
                "Offer ↗"
            } else if let Some(offer) = &r.offer {
                if offer
                    .hits
                    .iter()
                    .any(|h| h.backend == "soundcloud" && h.artist_original)
                {
                    return "SC Free DL";
                }
                if offer.hits.iter().any(|h| h.backend == "soulseek") {
                    return "Soulseek";
                }
                "Check"
            } else if r.loading_metadata() {
                "Loading…"
            } else {
                "Wanted"
            }
        } else {
            "Wanted"
        }
    }
}

pub fn snapshot(db: &Inbox) -> Result<Vec<Row>> {
    resolve(db, false)
}

// Called inside the same write transaction as the inventory refresh.
// Other callers, including optimistic startup, only read cached evidence.
pub fn remember(db: &Inbox) -> Result<()> {
    resolve(db, true)?;
    Ok(())
}

fn resolve(db: &Inbox, persist: bool) -> Result<Vec<Row>> {
    let files = catalog::inventory(db)?;
    let keys = files.iter().map(|f| Key::new(&f.file)).collect::<Vec<_>>();
    let mut used = HashSet::<PathBuf>::new();
    let mut rows = vec![];
    let history =
        db.0.prepare("SELECT id,path,stamp,track,digest FROM match_memory")?
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    Memory {
                        path: PathBuf::from(r.get::<_, String>(1)?),
                        stamp: r.get(2)?,
                        track: r.get(3)?,
                        digest: r.get(4)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    let mut rejected: HashMap<i64, HashSet<String>> = HashMap::new();
    for pair in
        db.0.prepare("SELECT id,stamp FROM rejected_matches")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
    {
        let (id, stamp) = pair?;
        rejected.entry(id).or_default().insert(stamp);
    }
    for req in requests(db)? {
        let query = Query::new(&req);
        let id = req.item.id;
        let manual = req.manual.is_some();
        let memory = history.get(&id);
        let denied = rejected.get(&id);
        let allowed = |f: &Entry| {
            !denied.is_some_and(|d| {
                d.contains(&f.stamp)
                    || d.iter()
                        .any(|old| crate::platform::legacy_file_stamp_matches(old, &f.stamp))
            })
        };
        let mut hint = None;
        let mut matches = vec![];
        let mut possible = None;
        let mut same_path = None;
        let mut same_track = None;
        for (f, k) in files.iter().zip(&keys) {
            if !allowed(f) {
                continue;
            }
            if let Some(m) = memory {
                if f.file.path == m.path {
                    same_path = Some(f)
                }
                if m.track.is_some() && f.file.track == m.track {
                    same_track = Some(f)
                }
                if m.matches(f) {
                    matches.push(f)
                } else if possible.is_none() && (query.matches(k) || query.likely(k)) {
                    possible = Some(f)
                }
            } else if let Some(path) = &req.manual {
                if f.file.path == Path::new(path) {
                    matches.push(f)
                } else if possible.is_none() && (query.matches(k) || query.likely(k)) {
                    possible = Some(f)
                }
            } else if query.album > 0 {
                if !query.t.is_empty()
                    && query.t == k.album
                    && !query.artist.is_empty()
                    && (k.artist.starts_with(&query.artist) || k.album_artist == query.artist)
                {
                    matches.push(f)
                }
            } else if query.matches(k) {
                matches.push(f)
            } else if possible.is_none() && query.likely(k) {
                possible = Some(f)
            }
        }
        let found = if let Some(m) = memory {
            if matches.is_empty()
                && persist
                && let Some(expected) = &m.digest
            {
                // A copy across volumes has a new inode. Only accept a unique
                // byte-for-byte match, and never hash every file in the library.
                let size = m.stamp.split(':').nth(2);
                if size.is_some() {
                    matches.extend(files.iter().filter(|f| {
                        allowed(f)
                            && f.stamp.split(':').nth(2) == size
                            && digest(&f.file.path, &f.stamp).as_ref() == Some(expected)
                    }));
                }
            }
            let hit = matches
                .iter()
                .copied()
                .find(|f| f.file.path == m.path)
                .or_else(|| {
                    if matches.len() == 1 {
                        Some(matches[0])
                    } else {
                        None
                    }
                });
            if hit.is_none() {
                let candidate = same_path
                    .or(same_track)
                    .or(matches.first().copied())
                    .or(possible);
                hint = Some(Hint {
                    reason: if same_path.is_some() || same_track.is_some() {
                        "Changed"
                    } else if candidate.is_some() {
                        "Possible"
                    } else {
                        "Missing"
                    },
                    candidate: candidate.cloned(),
                });
            }
            hit
        } else if query.album > 0 && !manual {
            let unique: HashSet<_> = matches.iter().map(|v| norm(&v.file.title)).collect();
            (unique.len() == query.album)
                .then(|| {
                    matches
                        .iter()
                        .find(|f| !f.file.filed)
                        .or(matches.first())
                        .copied()
                })
                .flatten()
        } else if matches.len() == 1 {
            Some(matches[0])
        } else {
            if let Some(f) = matches.first().copied().or(possible) {
                hint = Some(Hint {
                    reason: if matches.len() > 1 {
                        "Ambiguous"
                    } else {
                        "Possible"
                    },
                    candidate: Some(f.clone()),
                });
            } else if manual {
                hint = Some(Hint {
                    reason: "Missing",
                    candidate: None,
                })
            }
            None
        };
        if persist
            && let Some(f) = found
            && (manual || query.album == 0)
            && memory.is_none_or(|m| {
                m.path != f.file.path || m.stamp != f.stamp || m.track != f.file.track
            })
        {
            let existing_digest = memory.and_then(|m| m.digest.as_deref());
            save_match(db, id, f, manual, existing_digest)?;
        }
        if let Some(f) = found {
            used.insert(f.file.path.clone());
        }
        let group = match found {
            Some(f) if f.file.filed => Group::Filed,
            Some(_) => Group::Downloaded,
            None => Group::Need,
        };
        rows.push(Row {
            group,
            hint,
            request: Some(req),
            local: found.cloned(),
        });
    }
    for f in files {
        if used.contains(&f.file.path) || f.file.moved {
            continue;
        }
        if f.file.filed && f.decision == "filed" {
            continue;
        }
        let group = if f.file.filed {
            Group::Filed
        } else {
            Group::Downloaded
        };
        rows.push(Row {
            group,
            hint: None,
            request: None,
            local: Some(f),
        });
    }
    let decisions =
        db.0.prepare("SELECT key,excluded FROM exclusions")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    for row in &mut rows {
        let excluded = decisions
            .get(&row.key())
            .copied()
            .or_else(|| {
                row.local
                    .as_ref()
                    .and_then(|f| decisions.get(f.file.path.to_str()?).copied())
            })
            .unwrap_or_else(|| {
                row.duration() > MAX_SECONDS && !row.local.as_ref().is_some_and(|f| f.file.filed)
            });
        if excluded {
            row.group = Group::Excluded;
        }
    }
    Ok(rows)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct LocalMatch {
    pub path: String,
    pub label: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: i64,
    pub filed: bool,
    pub folder: String,
    pub suggested: bool,
}

fn tokens(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 2)
        .map(str::to_owned)
        .collect()
}

fn path_dedup_key(path: &std::path::Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) { s.to_lowercase() } else { s }
}

#[cfg(test)]
pub fn search_local(db: &Inbox, id: i64, query: &str, limit: usize) -> Result<Vec<LocalMatch>> {
    search_local_with_library(db, id, query, limit, &[])
}

pub(crate) fn search_local_with_library(
    db: &Inbox,
    id: i64,
    query: &str,
    limit: usize,
    library_locals: &[Local],
) -> Result<Vec<LocalMatch>> {
    let mut files = catalog::inventory(db)?;
    let mut seen_paths: HashSet<String> =
        files.iter().map(|e| path_dedup_key(&e.file.path)).collect();
    let mut seen_tracks: HashSet<String> =
        files.iter().filter_map(|e| e.file.track.clone()).collect();
    let q_terms: Vec<String> = query.split_whitespace().map(|s| s.to_lowercase()).collect();
    for local in library_locals {
        if local
            .track
            .as_ref()
            .is_some_and(|tid| seen_tracks.contains(tid))
        {
            continue;
        }
        // Fast pre-filter before cloning `Local` when a query is active.
        if !q_terms.is_empty() {
            let Some(path_str) = local.path.to_str() else {
                continue;
            };
            let hay = format!(
                "{} {} {} {}",
                local.title, local.artist, local.album, path_str
            )
            .to_lowercase();
            if !q_terms.iter().all(|term| hay.contains(term)) {
                continue;
            }
        }
        let key = path_dedup_key(&local.path);
        if !seen_paths.insert(key) {
            continue;
        }
        if let Some(tid) = local.track.clone() {
            seen_tracks.insert(tid);
        }
        files.push(Entry {
            file: local.clone(),
            stamp: String::new(),
            decision: "filed".into(),
            error: None,
        });
    }
    let row = snapshot(db)?
        .into_iter()
        .find(|r| r.request.as_ref().is_some_and(|req| req.item.id == id));
    let req = row.as_ref().and_then(|r| r.request.as_ref());
    let candidate_path = row
        .as_ref()
        .and_then(|r| r.hint.as_ref())
        .and_then(|h| h.candidate.as_ref())
        .map(|f| f.file.path.clone());
    let matcher = req.map(Query::new);
    let req_tokens: HashSet<String> = req
        .map(|r| {
            let mut set = HashSet::new();
            set.extend(tokens(&r.title()));
            if let Some(m) = &r.meta {
                set.extend(tokens(&m.artist));
                set.extend(tokens(&m.uploader));
            }
            set
        })
        .unwrap_or_default();
    let req_seconds = row.as_ref().map(Row::duration).unwrap_or_default();
    let q_terms: Vec<String> = query.split_whitespace().map(|s| s.to_lowercase()).collect();

    let mut ranked = Vec::new();
    for entry in files {
        if entry.file.moved {
            continue;
        }
        let Some(path_str) = entry.file.path.to_str() else {
            continue;
        };
        let label = entry.file.label();
        if !q_terms.is_empty() {
            let hay = format!(
                "{} {} {} {}",
                entry.file.title, entry.file.artist, entry.file.album, path_str
            )
            .to_lowercase();
            if !q_terms.iter().all(|term| hay.contains(term)) {
                continue;
            }
        }
        let mut score: i64 = 0;
        let is_candidate = candidate_path.as_ref() == Some(&entry.file.path);
        if is_candidate {
            score += 1000;
        }
        let key = Key::new(&entry.file);
        if let Some(q) = &matcher {
            if q.matches(&key) {
                score += 500;
            } else if q.likely(&key) {
                score += 250;
            }
        }
        if !req_tokens.is_empty() {
            let mut file_tokens = HashSet::new();
            file_tokens.extend(tokens(&entry.file.title));
            file_tokens.extend(tokens(&entry.file.artist));
            file_tokens.extend(tokens(&entry.file.stem()));
            let overlap = req_tokens.intersection(&file_tokens).count() as i64;
            score += overlap * 35;
        }
        if req_seconds > 0 && entry.file.seconds > 0 {
            let diff = req_seconds.abs_diff(entry.file.seconds);
            if diff <= 2 {
                score += 80;
            } else if diff <= 5 {
                score += 40;
            } else if diff <= 15 {
                score += 15;
            }
        }
        if entry.file.filed {
            score += 20;
        }
        let folder = entry
            .file
            .path
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let suggested = is_candidate || score >= 140;
        ranked.push((
            score,
            entry.file.filed,
            label.to_lowercase(),
            LocalMatch {
                path: path_str.to_owned(),
                label,
                title: entry.file.title,
                artist: entry.file.artist,
                album: entry.file.album,
                duration: entry.file.seconds,
                filed: entry.file.filed,
                folder,
                suggested,
            },
        ));
    }
    ranked.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.path.cmp(&b.3.path))
    });
    Ok(ranked
        .into_iter()
        .take(limit)
        .map(|(_, _, _, m)| m)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounce_suffixes_preserve_unicode_boundaries() {
        for stem in [
            "Scissor Krane「TEST3」159BPM",
            "Café170BPM",
            "Track🦀170BPM",
            "Track日本語BPM",
            "170bpm",
        ] {
            assert_eq!(clean_bounce_stem(stem), None, "{stem}");
        }
        for (stem, expected) in [
            ("日本語Track170BPM", "日本語track"),
            ("音楽 FINAL", "音楽"),
            ("warpmode170_320k", "warpmode"),
            ("Trap Queen 175bpm", "trapqueen"),
            ("Track_174_master", "track"),
        ] {
            assert_eq!(clean_bounce_stem(stem).as_deref(), Some(expected), "{stem}");
        }
    }

    #[test]
    fn legacy_deferred_requests_return_to_wanted_and_holds_require_review() -> Result<()> {
        let db = discovery_db()?;
        db.0.execute_batch(
            "ALTER TABLE inbox ADD COLUMN deferred INTEGER NOT NULL DEFAULT 0;
             UPDATE inbox SET deferred=1;",
        )?;
        let local = Local {
            path: "old.flac".into(),
            title: "Unrelated recording".into(),
            ..Default::default()
        };
        db.0.execute(
            "INSERT INTO inventory(path,info,stamp,decision) VALUES('old.flac',?1,'old','held')",
            [serde_json::to_string(&local)?],
        )?;
        let db = Inbox::init(db.0)?;
        let rows = snapshot(&db)?;
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|r| r.request.is_some() && r.group == Group::Need)
        );
        let held = rows.iter().find(|r| r.local.is_some()).unwrap();
        assert_eq!(held.group, Group::Downloaded);
        assert_eq!(held.status(), "Review");
        assert!(!held.local.as_ref().unwrap().automatic());
        Ok(())
    }

    #[test]
    fn exclusions_survive_refresh_and_restore_overrides_the_limit() -> Result<()> {
        let dbfile = tempfile::NamedTempFile::new()?;
        let open = || Inbox::init(rusqlite::Connection::open(dbfile.path())?);
        let mut db = open()?;
        for (name, seconds, count, excluded) in [
            ("unknown", 0, 0, false),
            ("boundary", 900, 0, false),
            ("mix", 901, 0, true),
            ("album", 4200, 12, false),
        ] {
            let mut link = crate::inbox::Link::parse(&format!("https://example.com/{name}"))?;
            link.meta = Some(Meta {
                seconds,
                count,
                title: name.into(),
                ..Default::default()
            });
            db.save(std::slice::from_ref(&link))?;
            let rows = snapshot(&db)?;
            assert_eq!(rows[0].group == Group::Excluded, excluded);
            rows[0].toggle_excluded(&db)?;
            db.save(&[link])?;
            let rows = snapshot(&open()?)?;
            assert_eq!(rows[0].group == Group::Excluded, !excluded);
            assert_eq!(rows[0].group == Group::Need, excluded);
        }
        Ok(())
    }
    #[test]
    fn tempo_and_credit_variants_need_corroborating_evidence() -> Result<()> {
        let mut db = Inbox::init(rusqlite::Connection::open_in_memory()?)?;
        let mut link = crate::inbox::Link::parse("https://soundcloud.com/artist/long-edit")?;
        link.meta = Some(Meta {
            title: "A Distinctive Song (Club Mix)".into(),
            artist: "Original".into(),
            uploader: "Remixer".into(),
            seconds: 128,
            ..Default::default()
        });
        db.save(&[link])?;
        let q = Query::new(&requests(&db)?[0]);
        let mut f = Local {
            path: "A Distinctive Song (Club Mix) 175bpm.mp3".into(),
            seconds: 129,
            ..Default::default()
        };
        assert!(q.matches_download(&Key::new(&f)));
        f.title = f.stem();
        assert!(q.matches(&Key::new(&f)));
        f.artist = "Other".into();
        assert!(!q.matches_download(&Key::new(&f)));
        f.artist.clear();
        f.seconds = 0;
        assert!(!q.matches_download(&Key::new(&f)));
        f.seconds = 132;
        assert!(!q.matches_download(&Key::new(&f)));
        f.seconds = 129;
        f.title = "Original - A Distinctive Song (Club Mix)".into();
        f.artist = "Other".into();
        assert!(!q.matches_download(&Key::new(&f)));
        f.artist = "Remixer".into();
        assert!(q.matches_download(&Key::new(&f)));
        f.title = "Original - A Distinctive Song (Radio Mix)".into();
        assert!(!q.matches_download(&Key::new(&f)));
        Ok(())
    }
    #[test]
    fn versions_and_duration() {
        let mut q = Query {
            promo: None,
            t: "skeleton".into(),
            base: None,
            credited: None,
            credit: None,
            artist: "yola".into(),
            uploader: String::new(),
            slug: String::new(),
            seconds: 220,
            album: 0,
        };
        let mut f = Local {
            title: "Skeleton".into(),
            artist: "Yola".into(),
            seconds: 198,
            ..Default::default()
        };
        assert!(!q.matches(&Key::new(&f)));
        f.seconds = 219;
        assert!(q.matches(&Key::new(&f)));
        q.t = title("Skeleton (A.G. Cook Remix)");
        assert!(!q.matches(&Key::new(&f)));
        f.title = "Skeleton (A G Cook Remix) FREE DL".into();
        assert!(q.matches(&Key::new(&f)));
        assert!(q.matches_download(&Key::new(&f)));
        f.artist = "Someone else".into();
        assert!(!q.matches_download(&Key::new(&f)));
    }

    fn discovery_db() -> Result<Inbox> {
        let mut db = Inbox::init(rusqlite::Connection::open_in_memory()?)?;
        let mut link = crate::inbox::Link::parse("https://soundcloud.com/tiffany/illegal")?;
        link.meta = Some(Meta {
            title: "ILLEGAL GIRL ANTHEM #offthatlala".into(),
            artist: "tiffany".into(),
            seconds: 260,
            ..Default::default()
        });
        db.save(&[link])?;
        Ok(db)
    }
    fn add_file(db: &Inbox, path: &std::path::Path, title: &str) -> Result<()> {
        let f = Local {
            path: path.into(),
            artist: "Tiffany".into(),
            title: title.into(),
            seconds: 259,
            filed: true,
            ..Default::default()
        };
        db.0.execute(
            "INSERT OR REPLACE INTO inventory(path,info,stamp,decision) VALUES(?1,?2,?3,'filed')",
            params![
                path.to_str(),
                serde_json::to_string(&f)?,
                crate::filing::stamp(path)?
            ],
        )?;
        Ok(())
    }
    #[test]
    fn hashtag_requires_exact_artist_close_time_and_same_mix() -> Result<()> {
        let db = discovery_db()?;
        let mut r = requests(&db)?.remove(0);
        let mut f = Local {
            artist: "Tiffany".into(),
            title: "Illegal Girl Anthem".into(),
            seconds: 258,
            ..Default::default()
        };
        let q = Query::new(&r);
        assert!(q.matches_download(&Key::new(&f)));
        f.seconds = 257;
        assert!(!q.matches(&Key::new(&f)));
        f.seconds = 260;
        f.artist = "Tiffany & Another".into();
        assert!(!q.matches(&Key::new(&f)));
        f.artist = "Tiffany".into();
        for suffix in [
            "#remix",
            "#ClubEdit",
            "#VIP #promo",
            "#live",
            "(VIP) #promo",
        ] {
            r.meta.as_mut().unwrap().title = format!("Illegal Girl Anthem {suffix}");
            assert!(!Query::new(&r).matches(&Key::new(&f)));
        }
        Ok(())
    }
    #[test]
    fn confirmed_copy_follows_bytes_but_replacement_needs_consent() -> Result<()> {
        use std::fs;
        let db = discovery_db()?;
        let id = requests(&db)?[0].item.id;
        let dir = tempfile::tempdir()?;
        let p = dir.path().join("unrelated.wav");
        let q = dir.path().join("renamed.wav");
        fs::write(&p, b"one")?;
        add_file(&db, &p, "Different title")?;
        bind(&db, id, Some(&catalog::inventory(&db)?[0]))?;
        fs::copy(&p, &q)?;
        fs::write(&p, b"two-replaced")?;
        add_file(&db, &p, "Different title")?;
        add_file(&db, &q, "New title")?;
        remember(&db)?;
        let row = snapshot(&db)?.remove(0);
        assert_eq!(row.group, Group::Filed);
        assert_eq!(row.request.unwrap().manual.as_deref(), q.to_str());
        fs::write(&q, b"replacement")?;
        add_file(&db, &q, "New title")?;
        remember(&db)?;
        let row = snapshot(&db)?.remove(0);
        assert_eq!(row.status(), "Changed");
        assert!(row.local.is_none());
        assert!(crate::batch::entries(&db)?.is_empty());
        bind(&db, id, row.hint.unwrap().candidate.as_ref())?;
        assert_eq!(snapshot(&db)?[0].group, Group::Filed);
        Ok(())
    }
    #[test]
    fn automatic_match_survives_rename_and_dismissal_sticks() -> Result<()> {
        let db = discovery_db()?;
        let temp = tempfile::tempdir()?;
        let p = temp.path().join("old.wav");
        let q = temp.path().join("new.wav");
        std::fs::write(&p, b"old")?;
        add_file(&db, &p, "Illegal Girl Anthem")?;
        remember(&db)?;
        std::fs::rename(&p, &q)?;
        db.0.execute("UPDATE inventory SET active=0", [])?;
        add_file(&db, &q, "Different spelling")?;
        remember(&db)?;
        assert_eq!(snapshot(&db)?[0].local.as_ref().unwrap().file.path, q);
        std::fs::write(&q, b"new recording")?;
        add_file(&db, &q, "Illegal Girl Anthem")?;
        remember(&db)?;
        let row = snapshot(&db)?.remove(0);
        assert_eq!(row.status(), "Changed");
        dismiss(&db, &row)?;
        remember(&db)?;
        let row = snapshot(&db)?.remove(0);
        assert!(row.hint.is_none() && row.local.is_none());
        assert_eq!(crate::batch::entries(&db)?.len(), 1);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn legacy_match_survives_device_renumbering() -> Result<()> {
        for (filed, manual) in [(true, false), (true, true), (false, false), (false, true)] {
            let db = discovery_db()?;
            let id = requests(&db)?[0].item.id;
            let file = tempfile::NamedTempFile::new()?;
            add_file(&db, file.path(), "Illegal Girl Anthem")?;
            if filed {
                db.0.execute(
                    "UPDATE inventory SET info=json_set(info,'$.track','123')",
                    [],
                )?;
            } else {
                db.0.execute(
                    "UPDATE inventory SET info=json_set(info,'$.filed',json('false'),'$.track',NULL), decision='review'",
                    [],
                )?;
            }
            if manual {
                bind(&db, id, Some(&catalog::inventory(&db)?[0]))?;
            } else {
                remember(&db)?;
            }
            let stamp = catalog::inventory(&db)?[0].stamp.clone();
            let (_, rest) = stamp.split_once(':').unwrap();
            db.0.execute(
                "UPDATE match_memory SET stamp=?1",
                [format!("16777229:{rest}")],
            )?;

            let expected_group = if filed {
                Group::Filed
            } else {
                Group::Downloaded
            };
            assert_eq!(snapshot(&db)?[0].group, expected_group);
            remember(&db)?;
            let saved: String =
                db.0.query_row("SELECT stamp FROM match_memory WHERE id=?1", [id], |row| {
                    row.get(0)
                })?;
            assert_eq!(saved, stamp);
            assert_eq!(requests(&db)?[0].manual.is_some(), manual);
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn legacy_unfiled_match_recovers_when_subsequently_filed() -> Result<()> {
        let db = discovery_db()?;
        let id = requests(&db)?[0].item.id;
        let file = tempfile::NamedTempFile::new()?;
        add_file(&db, file.path(), "Illegal Girl Anthem")?;
        db.0.execute(
            "UPDATE inventory SET info=json_set(info,'$.filed',json('false'),'$.track',NULL), decision='review'",
            [],
        )?;
        remember(&db)?;
        let stamp = catalog::inventory(&db)?[0].stamp.clone();
        let (_, rest) = stamp.split_once(':').unwrap();
        db.0.execute(
            "UPDATE match_memory SET stamp=?1",
            [format!("16777229:{rest}")],
        )?;
        db.0.execute(
            "UPDATE inventory SET info=json_set(info,'$.filed',json('true'),'$.track','123'), decision='filed'",
            [],
        )?;
        assert_eq!(snapshot(&db)?[0].group, Group::Filed);
        remember(&db)?;
        let (saved_stamp, saved_track): (String, Option<String>) = db.0.query_row(
            "SELECT stamp,track FROM match_memory WHERE id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(saved_stamp, stamp);
        assert_eq!(saved_track.as_deref(), Some("123"));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn legacy_match_requires_same_path_track_and_file_metadata() -> Result<()> {
        for changed in [
            "inode",
            "size",
            "mtime",
            "nsec",
            "path",
            "track",
            "track_removed",
        ] {
            let db = discovery_db()?;
            let file = tempfile::NamedTempFile::new()?;
            add_file(&db, file.path(), "Illegal Girl Anthem")?;
            db.0.execute(
                "UPDATE inventory SET info=json_set(info,'$.track','123')",
                [],
            )?;
            remember(&db)?;
            let stamp = catalog::inventory(&db)?[0].stamp.clone();
            let mut parts: Vec<_> = stamp.split(':').map(str::to_owned).collect();
            parts[0] = "16777229".into();
            if let Some(index) = ["inode", "size", "mtime", "nsec"]
                .iter()
                .position(|field| *field == changed)
            {
                parts[index + 1] = (parts[index + 1].parse::<i64>()? + 1).to_string();
            }
            db.0.execute("UPDATE match_memory SET stamp=?1", [parts.join(":")])?;
            match changed {
                "path" => {
                    db.0.execute("UPDATE match_memory SET path='elsewhere.wav'", [])?;
                }
                "track" => {
                    db.0.execute("UPDATE match_memory SET track='456'", [])?;
                }
                "track_removed" => {
                    db.0.execute(
                        "UPDATE inventory SET info=json_set(info,'$.track',NULL)",
                        [],
                    )?;
                }
                _ => {}
            }
            remember(&db)?;
            assert_eq!(snapshot(&db)?[0].group, Group::Need, "{changed}");
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn different_volume_uuid_still_requires_confirmation() -> Result<()> {
        let db = discovery_db()?;
        let file = tempfile::NamedTempFile::new()?;
        add_file(&db, file.path(), "Illegal Girl Anthem")?;
        db.0.execute(
            "UPDATE inventory SET info=json_set(info,'$.track','123')",
            [],
        )?;
        remember(&db)?;
        let stamp = catalog::inventory(&db)?[0].stamp.clone();
        let (_, rest) = stamp.split_once(':').unwrap();
        db.0.execute(
            "UPDATE match_memory SET stamp=?1",
            [format!("{}:{rest}", uuid::Uuid::new_v4())],
        )?;
        remember(&db)?;
        assert_eq!(snapshot(&db)?[0].status(), "Changed");
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn legacy_dismissal_survives_stamp_upgrade() -> Result<()> {
        let db = discovery_db()?;
        let id = requests(&db)?[0].item.id;
        let file = tempfile::NamedTempFile::new()?;
        add_file(&db, file.path(), "Illegal Girl Anthem")?;
        let stamp = catalog::inventory(&db)?[0].stamp.clone();
        let (_, rest) = stamp.split_once(':').unwrap();
        db.0.execute(
            "INSERT INTO rejected_matches(id,stamp) VALUES(?1,?2)",
            params![id, format!("16777229:{rest}")],
        )?;
        remember(&db)?;
        let row = snapshot(&db)?.remove(0);
        assert_eq!(row.group, Group::Need);
        assert!(row.hint.is_none() && row.local.is_none());
        Ok(())
    }
    #[test]
    fn likely_version_does_not_count_as_acquired() -> Result<()> {
        let db = discovery_db()?;
        let f = tempfile::NamedTempFile::new()?;
        add_file(&db, f.path(), "Illegal Girl Anthem (VIP)")?;
        let row = snapshot(&db)?.remove(0);
        assert_eq!(row.status(), "Possible");
        assert_eq!(row.group, Group::Need);
        assert!(crate::batch::entries(&db)?.is_empty());
        Ok(())
    }

    #[test]
    fn manual_match_unexcludes_and_local_search_ranks_candidates_first() -> Result<()> {
        let db = discovery_db()?;
        let id = requests(&db)?[0].item.id;
        // Manually exclude the item first.
        snapshot(&db)?[0].toggle_excluded(&db)?;
        assert_eq!(snapshot(&db)?[0].group, Group::Excluded);

        let f_candidate = tempfile::NamedTempFile::new()?;
        let f_other = tempfile::NamedTempFile::new()?;
        add_file(&db, f_candidate.path(), "Illegal Girl Anthem (VIP)")?;
        add_file(&db, f_other.path(), "Completely Different Track")?;

        // Excluded row still surfaces the Possible candidate status.
        let row = snapshot(&db)?.remove(0);
        assert_eq!(row.group, Group::Excluded);
        assert_eq!(row.status(), "Possible");

        // Local search ranks the candidate ahead of unrelated tracks and supports filtering.
        let ranked = search_local(&db, id, "", 10)?;
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].title, "Illegal Girl Anthem (VIP)");
        assert!(ranked[0].suggested);
        let filtered = search_local(&db, id, "different", 10)?;
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].title, "Completely Different Track");

        // Binding the candidate clears the exclusion and moves it into Filed.
        let candidate = row.hint.unwrap().candidate.unwrap();
        bind(&db, id, Some(&candidate))?;
        let after = snapshot(&db)?.remove(0);
        assert_eq!(after.group, Group::Filed);
        assert_eq!(after.local.as_ref().unwrap().file.path, f_candidate.path());

        // Clearing a match also clears any stale 'saved' batch row so the track can be re-acquired.
        db.0.execute(
            "INSERT INTO batch(id,signature,pick,state) VALUES(?1,'sig','{}','saved')",
            [id],
        )?;
        bind(&db, id, None)?;
        let cleared = snapshot(&db)?.remove(0);
        assert_eq!(cleared.group, Group::Need);
        assert!(cleared.local.is_none());
        let saved_rows: i64 =
            db.0.query_row("SELECT count(*) FROM batch WHERE id=?1", [id], |r| r.get(0))?;
        assert_eq!(saved_rows, 0);
        Ok(())
    }

    #[test]
    fn search_local_includes_rekordbox_library_tracks_outside_watched_folders() -> Result<()> {
        let db = discovery_db()?;
        let id = requests(&db)?[0].item.id;
        let f_lib = tempfile::NamedTempFile::new()?;
        std::fs::write(f_lib.path(), b"audio-bytes")?;

        let lib_track = Local {
            path: f_lib.path().to_path_buf(),
            title: "Illegal Girl Anthem (Extended Mix)".into(),
            artist: "Rory In Early 20s".into(),
            album: String::new(),
            seconds: 185,
            track: Some("rb-999".into()),
            filed: true,
            moved: false,
            ..Default::default()
        };

        let hits =
            search_local_with_library(&db, id, "extended", 10, std::slice::from_ref(&lib_track))?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Illegal Girl Anthem (Extended Mix)");
        assert!(hits[0].filed);

        // Registering and binding that library track moves the request into Filed.
        let entry = Entry {
            stamp: crate::filing::stamp(f_lib.path())?,
            file: lib_track,
            decision: "filed".into(),
            error: None,
        };
        catalog::upsert_library_entry(&db, &entry)?;
        bind(&db, id, Some(&entry))?;
        let after = snapshot(&db)?.remove(0);
        assert_eq!(after.group, Group::Filed);
        assert_eq!(after.local.as_ref().unwrap().file.path, f_lib.path());
        Ok(())
    }
}
