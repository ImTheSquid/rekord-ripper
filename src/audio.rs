//! Reading an audio file's properties with ffprobe.
//!
//! Rekordbox stores sample rate, bit depth and length on the track row, so a
//! hand-created row needs them from somewhere. ffprobe is already a dependency of
//! the fingerprint path, so this adds no new requirement.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};

use crate::acquire::types::AudioFormat;
use crate::proc;

/// ffprobe is fast, but a corrupt file can make it work hard.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq)]
pub struct AudioInfo {
    pub duration_secs: f64,
    pub sample_rate: Option<i64>,
    /// Bits per sample. Absent for lossy formats, which is why it is optional
    /// rather than defaulted to 16.
    pub bit_depth: Option<i64>,
    pub channels: Option<i64>,
    /// Container bitrate in bits per second.
    pub bit_rate: Option<i64>,
    pub codec: Option<String>,
    pub file_size: u64,
    /// Embedded metadata. Rekordbox reads these when you drag a file in, so a
    /// hand-created row that ignored them would be worse than the manual path.
    pub tags: Tags,
}

/// The tags worth putting on a track row.
///
/// Tag keys vary by container — FLAC/Vorbis uses uppercase, MP4 lowercase — so
/// lookups are case-insensitive.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub genre: Option<String>,
    pub comment: Option<String>,
    pub year: Option<i64>,
    pub track_no: Option<i64>,
    pub disc_no: Option<i64>,
}

impl AudioInfo {
    /// Whole seconds, as rekordbox stores `Length`.
    pub fn length_secs(&self) -> i64 {
        self.duration_secs.round() as i64
    }

    /// `djmdContent.FileType`, from the codec where possible and the extension
    /// otherwise.
    pub fn rekordbox_file_type(&self, path: &Path) -> Option<i64> {
        // Codec first: an extension can lie, a decoded stream cannot.
        let from_codec = match self.codec.as_deref() {
            Some("flac") => Some(5),
            Some("pcm_s16be" | "pcm_s24be" | "pcm_s16le" | "pcm_s24le") => {
                // AIFF is big-endian PCM, WAV little-endian; the container
                // decides, so fall through to the extension for these.
                None
            }
            Some("mp3") => Some(1),
            Some("aac") => Some(4),
            Some("alac") => Some(6),
            _ => None,
        };
        if from_codec.is_some() {
            return from_codec;
        }
        path.extension()
            .and_then(|e| e.to_str())
            .and_then(|e| e.parse::<AudioFormat>().ok())
            .and_then(|f| f.rekordbox_file_type())
    }
}

/// Probe `path` with a single ffprobe call.
pub fn probe(path: &Path) -> Result<AudioInfo> {
    if !path.exists() {
        bail!("no such audio file: {}", path.display());
    }
    let file_size = std::fs::metadata(path)?.len();

    let mut cmd = proc::capture("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "a:0",
        "-show_entries",
        "stream=codec_name,sample_rate,channels,bits_per_raw_sample,bit_rate",
        "-show_entries",
        "format=duration,bit_rate",
        "-show_entries",
        "format_tags=title,artist,album,album_artist,albumartist,genre,comment,description,date,year,originaldate,track,tracknumber,disc,discnumber",
        "-of",
        "default=noprint_wrappers=1",
    ])
    .arg(path);

    let out = proc::run_with_deadline(cmd, Instant::now() + PROBE_TIMEOUT)?;
    if !out.status.success() {
        bail!(
            "ffprobe failed on {}: {}",
            path.display(),
            proc::stderr_tail(&out.stderr)
        );
    }

    let text = String::from_utf8_lossy(&out.stdout);
    parse_probe(&text, file_size)
        .ok_or_else(|| anyhow!("ffprobe gave no usable stream info for {}", path.display()))
}

/// Parse ffprobe's `key=value` output. Split out so it can be tested without a
/// subprocess.
fn parse_probe(text: &str, file_size: u64) -> Option<AudioInfo> {
    let mut duration = None;
    let mut sample_rate = None;
    let mut bit_depth = None;
    let mut channels = None;
    let mut stream_bit_rate = None;
    let mut format_bit_rate = None;
    let mut codec = None;
    let mut raw_tags: Vec<(String, String)> = Vec::new();

    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        // ffprobe writes a literal "N/A" for absent values.
        if v.is_empty() || v == "N/A" {
            continue;
        }
        // Tags arrive as `TAG:NAME=value`, with case varying by container.
        if let Some(name) = k.trim().strip_prefix("TAG:") {
            raw_tags.push((name.to_ascii_lowercase(), v.to_string()));
            continue;
        }
        match k.trim() {
            "duration" => duration = v.parse::<f64>().ok(),
            "sample_rate" => sample_rate = v.parse::<i64>().ok(),
            "bits_per_raw_sample" => bit_depth = v.parse::<i64>().ok(),
            "channels" => channels = v.parse::<i64>().ok(),
            "codec_name" => codec = Some(v.to_string()),
            // The stream line comes first, so the first bit_rate is the stream's
            // and any later one belongs to the format.
            "bit_rate" => {
                if stream_bit_rate.is_none() {
                    stream_bit_rate = v.parse::<i64>().ok();
                } else {
                    format_bit_rate = v.parse::<i64>().ok();
                }
            }
            _ => {}
        }
    }

    Some(AudioInfo {
        duration_secs: duration?,
        sample_rate,
        bit_depth,
        channels,
        bit_rate: stream_bit_rate.or(format_bit_rate),
        codec,
        file_size,
        tags: build_tags(&raw_tags),
    })
}

fn build_tags(raw: &[(String, String)]) -> Tags {
    let get = |names: &[&str]| -> Option<String> {
        names.iter().find_map(|want| {
            raw.iter()
                .find(|(k, _)| k == want)
                .map(|(_, v)| v.trim().to_string())
                .filter(|v| !v.is_empty())
        })
    };
    // "1/12" is a common track-number form, so take the part before the slash.
    let number = |names: &[&str]| -> Option<i64> {
        get(names).and_then(|v| {
            v.split(['/', '-'])
                .next()
                .and_then(|n| n.trim().parse::<i64>().ok())
        })
    };

    Tags {
        title: get(&["title"]),
        artist: get(&["artist"]),
        album: get(&["album"]),
        album_artist: get(&["album_artist", "albumartist"]),
        genre: get(&["genre"]),
        comment: get(&["comment", "description"]),
        year: number(&["date", "year", "originaldate"]),
        track_no: number(&["track", "tracknumber"]),
        disc_no: number(&["disc", "discnumber"]),
    }
}

/// Write `title` and/or `artist` into `path` when the file is missing those
/// tags. Existing embedded tags are preserved, audio streams and cover art are
/// copied untouched, and FLAC seek tables stay intact.
///
/// Returns `Ok(true)` if the file was updated, `Ok(false)` if it already had
/// the requested tags or uses a container we do not rewrite.
pub fn write_missing_tags(path: &Path, title: Option<&str>, artist: Option<&str>) -> Result<bool> {
    let title = title.map(str::trim).filter(|s| !s.is_empty());
    let artist = artist.map(str::trim).filter(|s| !s.is_empty());
    if title.is_none() && artist.is_none() {
        return Ok(false);
    }

    let info = probe(path)?;
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    if info.tags.title.is_none()
        && let Some(t) = title
    {
        pairs.push(("title", t));
    }
    if info.tags.artist.is_none()
        && info.tags.album_artist.is_none()
        && let Some(a) = artist
    {
        pairs.push(("artist", a));
    }
    if pairs.is_empty() {
        return Ok(false);
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if ext == "flac" {
        crate::flac::set_tags(path, &pairs)?;
        return Ok(true);
    }
    if !matches!(
        ext.as_str(),
        "mp3" | "m4a" | "mp4" | "aiff" | "aif" | "aiffc" | "wav" | "wave"
    ) {
        return Ok(false);
    }

    let staged = staged_tag_sibling(path, &ext)?;
    let mut cmd = proc::capture("ffmpeg");
    cmd.args(["-v", "error", "-nostdin", "-y", "-i"])
        .arg(path)
        .args(["-map", "0:a", "-map", "0:v?", "-c", "copy"]);
    match ext.as_str() {
        "mp3" => {
            cmd.args(["-id3v2_version", "3"]);
        }
        "aiff" | "aif" | "aiffc" => {
            cmd.args(["-write_id3v2", "1"]);
        }
        _ => {}
    }
    for (k, v) in &pairs {
        cmd.arg("-metadata").arg(format!("{k}={v}"));
    }
    cmd.arg(&staged);

    let out = proc::run_with_deadline(cmd, Instant::now() + PROBE_TIMEOUT).inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })?;
    if !out.status.success() || std::fs::metadata(&staged).map(|m| m.len()).unwrap_or(0) == 0 {
        let _ = std::fs::remove_file(&staged);
        bail!(
            "writing tags to {}: {}",
            path.display(),
            proc::stderr_tail(&out.stderr)
        );
    }
    std::fs::rename(&staged, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })?;
    Ok(true)
}

fn staged_tag_sibling(audio: &Path, ext: &str) -> Result<PathBuf> {
    let stem = audio
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow!("{} has no filename", audio.display()))?;
    let parent = audio.parent().unwrap_or(Path::new("."));
    let stem: String = stem.chars().take(120).collect();
    Ok(parent.join(format!(".rr-tag-{stem}.{ext}")))
}

/// Clean promotional tails and split `"Artist - Title"` from unstructured
/// sources like SoundCloud or YouTube. Returns `(title, artist)`.
///
/// Only splits when the left side looks like an artist (not a date or track
/// number) and the right side is not a bare version/mix suffix like
/// `"Extended Mix"` or `"Dudda Bootleg"`.
pub fn parse_unstructured_metadata(
    artist: Option<&str>,
    raw_title: &str,
) -> (Option<String>, Option<String>) {
    let cleaned = strip_promo_tail(raw_title);
    let fallback_artist = artist
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if cleaned.is_empty() {
        return (None, fallback_artist);
    }

    if let Some((left, right)) = split_artist_title(&cleaned) {
        return (Some(right.to_string()), Some(left.to_string()));
    }
    (Some(cleaned), fallback_artist)
}

/// Best-effort `(title, artist)` parsed from an untagged file's stem.
///
/// Handles both `"Artist - Title"` and yt-dlp's `"Uploader - Artist - Title"`
/// shape (when the SoundCloud title already carried an `"Artist - Title"`
/// credit) without splitting bare `"Title - Extended Mix"` suffixes or track
/// number prefixes like `"01 - Intro"`.
pub fn parse_filename_metadata(path: &Path) -> (Option<String>, Option<String>) {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return (None, None);
    };
    let cleaned = strip_promo_tail(stem);
    if cleaned.is_empty() {
        return (None, None);
    }

    if let Some((first, rest)) = first_dash_split(&cleaned) {
        // Track number prefix (`01 - Artist - Title`) or yt-dlp's
        // `Uploader - Artist - Title`: if the remainder itself is a clean
        // `Artist - Title` pair, take that inner pair.
        if let Some((mid, tail)) = split_artist_title(rest) {
            return (Some(tail.to_string()), Some(mid.to_string()));
        }
        if !is_non_artist_prefix(first) && !is_version_suffix(rest) {
            return (Some(rest.to_string()), Some(first.to_string()));
        }
    }
    (Some(cleaned), None)
}

fn first_dash_split(s: &str) -> Option<(&str, &str)> {
    const SEPS: [&str; 3] = [" - ", " – ", " — "];
    SEPS.iter()
        .filter_map(|sep| s.find(sep).map(|idx| (idx, *sep)))
        .min_by_key(|(idx, _)| *idx)
        .and_then(|(idx, sep)| {
            let left = s[..idx].trim();
            let right = s[idx + sep.len()..].trim();
            (!left.is_empty() && !right.is_empty()).then_some((left, right))
        })
}

fn split_artist_title(s: &str) -> Option<(&str, &str)> {
    let (left, right) = first_dash_split(s)?;
    if is_non_artist_prefix(left) || is_version_suffix(right) {
        return None;
    }
    Some((left, right))
}

fn is_non_artist_prefix(left: &str) -> bool {
    let s = left.trim();
    if s.is_empty() {
        return true;
    }
    // Bare track numbers ("01", "2", "01.") or dates ("2024.05.12", "2024-05-12").
    s.bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'/' | b' '))
}

fn is_version_suffix(right: &str) -> bool {
    let r = right.trim();
    if r.is_empty() {
        return true;
    }
    // An inner separator means `"Title - Version"` (e.g. `"Overly - Dudda Bootleg"`),
    // and parentheses/brackets mean `"Title (Remix)"` — both are real titles, not
    // bare version suffixes.
    if first_dash_split(r).is_some() || r.contains(['(', ')', '[', ']']) {
        return false;
    }
    let words: Vec<String> = r
        .split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric())
                .to_ascii_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() || words.len() > 4 {
        return false;
    }
    const VERSION_WORDS: &[&str] = &[
        "mix",
        "remix",
        "edit",
        "bootleg",
        "flip",
        "rework",
        "dub",
        "vip",
        "version",
        "instrumental",
        "acapella",
        "accapella",
        "remaster",
        "remastered",
        "live",
        "demo",
        "extended",
        "slowed",
        "reverb",
        "spedup",
        "acoustic",
        "single",
        "ep",
        "lp",
        "preview",
        "teaser",
        "clip",
        "cut",
        "master",
        "unmastered",
        "clean",
        "dirty",
        "explicit",
        "intro",
        "outro",
    ];
    let last = words.last().unwrap().as_str();
    if VERSION_WORDS.contains(&last) {
        return true;
    }
    if words.len() >= 2 {
        let pair = (words[words.len() - 2].as_str(), last);
        if matches!(
            pair,
            ("sped", "up")
                | ("free", "dl")
                | ("free", "download")
                | ("out", "now")
                | ("radio", "edit")
                | ("club", "mix")
                | ("extended", "mix")
                | ("original", "mix")
        ) {
            return true;
        }
    }
    false
}

/// Remove trailing promotional `#hashtags` and `[FREE DL]` / `(OUT NOW...)`
/// markers without touching version tags like `#ClubRemix` or `(Edit)`.
fn strip_promo_tail(raw: &str) -> String {
    let mut s = raw.trim();
    loop {
        let before = s;
        s = strip_trailing_promo_hashtags(s);
        s = strip_trailing_promo_bracket(s);
        s = strip_trailing_promo_dash(s);
        if s == before {
            break;
        }
    }
    s.to_string()
}

fn strip_trailing_promo_hashtags(mut s: &str) -> &str {
    const KEEP_VERSION: &[&str] = &[
        "mix",
        "remix",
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
    ];
    while let Some((prefix, word)) = s.rsplit_once(char::is_whitespace) {
        let Some(tag) = word.strip_prefix('#') else {
            break;
        };
        let norm: String = tag
            .to_ascii_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect();
        if tag.is_empty()
            || !tag.chars().all(|c| c.is_alphanumeric() || c == '_')
            || KEEP_VERSION.iter().any(|v| norm.contains(v))
        {
            break;
        }
        let next = prefix.trim_end();
        if next.is_empty() {
            break;
        }
        s = next;
    }
    s
}

fn strip_trailing_promo_bracket(s: &str) -> &str {
    let Some((open, close)) = [('(', ')'), ('[', ']'), ('*', '*')]
        .into_iter()
        .find(|(_, c)| s.ends_with(*c))
    else {
        return s;
    };
    let inner_end = s.len() - close.len_utf8();
    let Some(open_idx) = s[..inner_end].rfind(open) else {
        return s;
    };
    let inner = s[open_idx + open.len_utf8()..inner_end]
        .trim()
        .to_ascii_lowercase();
    let is_promo = matches!(
        inner.as_str(),
        "free dl"
            | "free download"
            | "freedl"
            | "dl in bio"
            | "free dl in bio"
            | "link in bio"
            | "out now"
    ) || inner.starts_with("out now ")
        || inner.starts_with("free dl ")
        || inner.starts_with("free download ");
    if !is_promo {
        return s;
    }
    let next = s[..open_idx].trim_end();
    if next.is_empty() { s } else { next }
}

fn strip_trailing_promo_dash(s: &str) -> &str {
    for sep in [" - ", " – ", " — "] {
        if let Some((prefix, suffix)) = s.rsplit_once(sep) {
            let lower = suffix.trim().to_ascii_lowercase();
            let is_promo = matches!(
                lower.as_str(),
                "free dl" | "free download" | "freedl" | "out now"
            ) || lower.starts_with("out now ");
            if is_promo && !prefix.trim().is_empty() {
                return prefix.trim_end();
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLAC: &str = "\
codec_name=flac
sample_rate=44100
channels=2
bits_per_raw_sample=16
bit_rate=N/A
duration=310.588231
bit_rate=1064321
";

    const MP3: &str = "\
codec_name=mp3
sample_rate=44100
channels=2
bits_per_raw_sample=N/A
bit_rate=128000
duration=265.102
bit_rate=128000
";

    #[test]
    fn parses_a_lossless_stream() {
        let i = parse_probe(FLAC, 41_330_706).unwrap();
        assert_eq!(i.codec.as_deref(), Some("flac"));
        assert_eq!(i.sample_rate, Some(44100));
        assert_eq!(i.bit_depth, Some(16));
        assert_eq!(i.channels, Some(2));
        assert_eq!(i.length_secs(), 311);
        assert_eq!(i.file_size, 41_330_706);
        // The stream had no bitrate, so the format's is used.
        assert_eq!(i.bit_rate, Some(1_064_321));
    }

    #[test]
    fn a_lossy_stream_has_no_bit_depth() {
        // Defaulting this to 16 would write a wrong value onto the track row.
        let i = parse_probe(MP3, 4_242_000).unwrap();
        assert_eq!(i.bit_depth, None);
        assert_eq!(i.bit_rate, Some(128_000));
        assert_eq!(i.length_secs(), 265);
    }

    #[test]
    fn na_and_blank_values_are_treated_as_absent() {
        let i = parse_probe("duration=100\nsample_rate=N/A\nchannels=\n", 1).unwrap();
        assert_eq!(i.sample_rate, None);
        assert_eq!(i.channels, None);
    }

    #[test]
    fn no_duration_means_not_usable_audio() {
        // This is what an HTML page saved as .flac looks like to ffprobe.
        assert!(parse_probe("codec_name=flac\nsample_rate=0\n", 1).is_none());
        assert!(parse_probe("", 1).is_none());
    }

    #[test]
    fn file_type_comes_from_the_codec_not_the_extension() {
        let i = parse_probe(FLAC, 1).unwrap();
        // Even mislabelled, a flac stream is FileType 5.
        assert_eq!(
            i.rekordbox_file_type(Path::new("/x/mislabelled.mp3")),
            Some(5)
        );
    }

    #[test]
    fn pcm_falls_back_to_the_extension_because_the_container_decides() {
        // AIFF and WAV are both PCM; only the container distinguishes them.
        let pcm = parse_probe("codec_name=pcm_s16be\nduration=10\n", 1).unwrap();
        assert_eq!(pcm.rekordbox_file_type(Path::new("/x/a.aiff")), Some(12));
        assert_eq!(pcm.rekordbox_file_type(Path::new("/x/a.wav")), Some(11));
    }

    #[test]
    fn mp3_is_file_type_one_because_zero_is_unplayable() {
        // The mapping was off by a row: mp3 was written as 0, which rekordbox
        // shows as "Unknown Format" and refuses to play.
        let mp3 = parse_probe("codec_name=mp3\nduration=10\n", 1).unwrap();
        assert_eq!(mp3.rekordbox_file_type(Path::new("/x/a.mp3")), Some(1));
        let aac = parse_probe("codec_name=aac\nduration=10\n", 1).unwrap();
        assert_eq!(aac.rekordbox_file_type(Path::new("/x/a.m4a")), Some(4));
        // Same container, different code: a real library holds 209 AAC rows
        // at 4 and its one ALAC row, written by rekordbox, at 6.
        let alac = parse_probe("codec_name=alac\nduration=10\n", 1).unwrap();
        assert_eq!(alac.rekordbox_file_type(Path::new("/x/a.m4a")), Some(6));
    }

    #[test]
    fn an_unreadable_codec_and_extension_yield_no_file_type() {
        let i = parse_probe("codec_name=vorbis\nduration=10\n", 1).unwrap();
        // Rekordbox cannot open ogg, so there is no FileType to assign.
        assert_eq!(i.rekordbox_file_type(Path::new("/x/a.ogg")), None);
    }

    #[test]
    fn probing_a_missing_file_errors_rather_than_panicking() {
        assert!(probe(Path::new("/nonexistent/x.flac")).is_err());
    }

    #[test]
    fn unstructured_metadata_splits_artist_title_and_cleans_promo_tails() {
        assert_eq!(
            parse_unstructured_metadata(Some("dudda"), "playboi carti - overly (dudda bootleg)"),
            (
                Some("overly (dudda bootleg)".into()),
                Some("playboi carti".into())
            )
        );
        assert_eq!(
            parse_unstructured_metadata(
                Some("fortheinternet"),
                "leroy - snare of a lifetime (fortheinternet edit)"
            ),
            (
                Some("snare of a lifetime (fortheinternet edit)".into()),
                Some("leroy".into())
            )
        );
        assert_eq!(
            parse_unstructured_metadata(Some("DJ COOLBOY"), "guide me"),
            (Some("guide me".into()), Some("DJ COOLBOY".into()))
        );
        assert_eq!(
            parse_unstructured_metadata(
                Some("deskrat"),
                r#"" pillow fight " x @des #jerseyclub #club"#
            ),
            (
                Some(r#"" pillow fight " x @des"#.into()),
                Some("deskrat".into())
            )
        );
        assert_eq!(
            parse_unstructured_metadata(
                Some("Ghosty"),
                "Loski - Money And Beef (Ghosty Edit) [FREE DL]"
            ),
            (
                Some("Money And Beef (Ghosty Edit)".into()),
                Some("Loski".into())
            )
        );
        // Version hashtag stays put; version suffix after a dash is not split as title.
        assert_eq!(
            parse_unstructured_metadata(Some("DJ"), "Track Name #ClubRemix"),
            (Some("Track Name #ClubRemix".into()), Some("DJ".into()))
        );
        assert_eq!(
            parse_unstructured_metadata(Some("DJ COOLBOY"), "Guide Me - Extended Mix"),
            (
                Some("Guide Me - Extended Mix".into()),
                Some("DJ COOLBOY".into())
            )
        );
        assert_eq!(
            parse_unstructured_metadata(Some("dudda"), "Overly - Dudda Bootleg"),
            (Some("Overly - Dudda Bootleg".into()), Some("dudda".into()))
        );
        // Three-part "Artist - Title - Version" still splits artist from "Title - Version".
        assert_eq!(
            parse_unstructured_metadata(Some("dudda"), "Playboi Carti - Overly - Dudda Bootleg"),
            (
                Some("Overly - Dudda Bootleg".into()),
                Some("Playboi Carti".into())
            )
        );
        // Date prefix is not treated as an artist.
        assert_eq!(
            parse_unstructured_metadata(Some("DJ"), "2024.05.12 - Untitled"),
            (Some("2024.05.12 - Untitled".into()), Some("DJ".into()))
        );
    }

    #[test]
    fn filename_metadata_handles_artist_title_and_uploader_artist_title() {
        assert_eq!(
            parse_filename_metadata(Path::new(
                "/music/dudda - playboi carti - overly (dudda bootleg).mp3"
            )),
            (
                Some("overly (dudda bootleg)".into()),
                Some("playboi carti".into())
            )
        );
        assert_eq!(
            parse_filename_metadata(Path::new("/music/DJ COOLBOY - guide me.wav")),
            (Some("guide me".into()), Some("DJ COOLBOY".into()))
        );
        assert_eq!(
            parse_filename_metadata(Path::new("/music/01 - Burial - Archangel.flac")),
            (Some("Archangel".into()), Some("Burial".into()))
        );
        assert_eq!(
            parse_filename_metadata(Path::new("/music/01 - Intro.wav")),
            (Some("01 - Intro".into()), None)
        );
        assert_eq!(
            parse_filename_metadata(Path::new("/music/Guide Me - Extended Mix.wav")),
            (Some("Guide Me - Extended Mix".into()), None)
        );
        assert_eq!(
            parse_filename_metadata(Path::new(
                "/music/Playboi Carti - Overly - Dudda Bootleg.wav"
            )),
            (
                Some("Overly - Dudda Bootleg".into()),
                Some("Playboi Carti".into())
            )
        );
    }

    #[test]
    fn write_missing_tags_fills_gaps_without_overwriting_existing_tags_or_cover() {
        let dir = std::env::temp_dir().join(format!("rr-tags-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let make = |name: &str, extra: &[&str]| -> Option<PathBuf> {
            let out = dir.join(name);
            let mut cmd = proc::capture("ffmpeg");
            cmd.args([
                "-v",
                "error",
                "-nostdin",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=1",
            ])
            .args(extra)
            .arg(&out);
            proc::run_with_deadline(cmd, Instant::now() + PROBE_TIMEOUT)
                .is_ok_and(|o| o.status.success())
                .then_some(out)
        };

        for name in ["a.mp3", "a.m4a", "a.aiff", "a.wav", "a.flac"] {
            let Some(p) = make(name, &[]) else {
                let _ = std::fs::remove_dir_all(&dir);
                return; // no ffmpeg here
            };
            assert!(
                write_missing_tags(&p, Some("overly (dudda bootleg)"), Some("playboi carti"))
                    .unwrap()
            );
            let info = probe(&p).unwrap();
            assert_eq!(
                info.tags.title.as_deref(),
                Some("overly (dudda bootleg)"),
                "{name}"
            );
            assert_eq!(info.tags.artist.as_deref(), Some("playboi carti"), "{name}");

            // Calling again with different values leaves existing tags alone.
            assert!(!write_missing_tags(&p, Some("Other"), Some("Other")).unwrap());
            let after = probe(&p).unwrap();
            assert_eq!(after.tags.title.as_deref(), Some("overly (dudda bootleg)"));
            assert_eq!(after.tags.artist.as_deref(), Some("playboi carti"));
        }

        // Partial tags: keep the file's title and fill only the missing artist.
        if let Some(partial) = make("partial.mp3", &["-metadata", "title=Original Title"]) {
            assert!(
                write_missing_tags(&partial, Some("Fallback Title"), Some("Fallback Artist"))
                    .unwrap()
            );
            let info = probe(&partial).unwrap();
            assert_eq!(info.tags.title.as_deref(), Some("Original Title"));
            assert_eq!(info.tags.artist.as_deref(), Some("Fallback Artist"));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
