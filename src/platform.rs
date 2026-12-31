//! Centralized cross-platform and Windows path/filesystem/process safety helpers.
//!
//! Every crate in the workspace (`rekord-ripper`, `rekord-ripper-discovery`, and
//! the Windows/macOS desktop apps) should route untrusted filenames, verbatim
//! `\\?\` prefixes, extended-length (> `MAX_PATH`) Win32 paths, cross-OS path
//! errors, path normalization/comparison, and hidden console spawning through
//! this module so Windows edge cases are solved once in one place.

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

const MAX_COMPONENT_BYTES: usize = 240;

fn replace_forbidden_chars(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect()
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// True when `name` would be treated as a Windows reserved DOS device name
/// (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`), including
/// case-insensitive variants, trailing spaces before `.`, and dotted extensions.
pub fn is_windows_reserved_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    matches!(
        base.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Neutralize a Windows reserved DOS device name by inserting `_` before any
/// `.` (or at the end), leaving non-reserved names untouched.
pub fn escape_windows_reserved(s: &str) -> String {
    if !is_windows_reserved_name(s) {
        return s.to_string();
    }
    match s.split_once('.') {
        Some((head, tail)) => format!("{head}_.{tail}"),
        None => format!("{s}_"),
    }
}

/// Sanitize a single directory name component so it is valid on both macOS/Unix
/// and Windows: replaces forbidden characters (`/\:*?"<>|` and control chars),
/// strips leading/trailing dots and spaces, caps UTF-8 byte length, and escapes
/// Windows reserved device names.
pub fn sanitize_dir_name(s: &str) -> Option<String> {
    let cleaned = replace_forbidden_chars(s);
    let trimmed = cleaned.trim_matches(|c: char| c.is_whitespace() || c == '.');
    let capped = truncate_utf8_bytes(trimmed, MAX_COMPONENT_BYTES)
        .trim_end_matches(|c: char| c.is_whitespace() || c == '.');
    if capped.is_empty() {
        return None;
    }
    let escaped = escape_windows_reserved(capped);
    let final_str = truncate_utf8_bytes(&escaped, MAX_COMPONENT_BYTES)
        .trim_end_matches(|c: char| c.is_whitespace() || c == '.');
    (!final_str.is_empty()).then(|| final_str.to_string())
}

/// Sanitize a single filename component (preserving a short ASCII extension
/// when present) so it is valid on both macOS/Unix and Windows.
pub fn sanitize_file_name(s: &str) -> Option<String> {
    if let Some((stem, ext)) = s.rsplit_once('.')
        && !ext.is_empty()
        && ext.len() <= 16
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        let cleaned = replace_forbidden_chars(stem);
        let trimmed = cleaned.trim_start_matches(|c: char| c.is_whitespace() || c == '.');
        let max_stem = MAX_COMPONENT_BYTES - 1 - ext.len();
        let capped = truncate_utf8_bytes(trimmed, max_stem);
        if capped.trim().is_empty() {
            return None;
        }
        let escaped = escape_windows_reserved(capped);
        let final_stem = truncate_utf8_bytes(&escaped, max_stem);
        if final_stem.trim().is_empty() {
            return None;
        }
        return Some(format!("{final_stem}.{ext}"));
    }
    sanitize_dir_name(s)
}

/// Sanitize an untrusted artist/title component for use inside a constructed
/// filename, falling back to `"untitled"` when nothing usable remains.
pub fn sanitize_component(s: &str) -> String {
    let cleaned = replace_forbidden_chars(s);
    let out = cleaned.trim_matches(|c: char| c.is_whitespace() || c == '.');
    if out.is_empty() {
        "untitled".to_string()
    } else {
        out.to_string()
    }
}

/// Join a sanitized directory name onto `root`, returning `None` if `name`
/// cannot produce a safe cross-platform directory component.
pub fn safe_join_dir(root: &Path, name: &str) -> Option<PathBuf> {
    sanitize_dir_name(name).map(|clean| root.join(clean))
}

/// Join a sanitized file name onto `root`, returning `None` if `name` cannot
/// produce a safe cross-platform file component.
pub fn safe_join_file(root: &Path, name: &str) -> Option<PathBuf> {
    sanitize_file_name(name).map(|clean| root.join(clean))
}

/// Strip a Windows `\\?\` or `\\?\UNC\` verbatim path prefix from a string.
pub fn strip_verbatim_str(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.to_owned()
    }
}

/// Strip the Windows `\\?\` verbatim prefix that `std::fs::canonicalize` adds
/// so paths compare cleanly against user-selected `C:\...` / `D:\...` folders
/// and work with Win32 Shell APIs (`SHFileOperationW`, `ILCreateFromPathW`).
pub fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if s.starts_with(r"\\?\") {
            return PathBuf::from(strip_verbatim_str(&s));
        }
    }
    path
}

/// Canonicalize `path` and strip any Windows `\\?\` verbatim prefix.
pub fn canonicalize_clean(path: &Path) -> io::Result<PathBuf> {
    Ok(strip_verbatim(fs::canonicalize(path)?))
}

/// Canonicalize `path` and strip any Windows `\\?\` verbatim prefix, falling
/// back to stripping the verbatim prefix from `path` as-is if canonicalization
/// fails.
pub fn canonicalize_or_clean(path: &Path) -> PathBuf {
    canonicalize_clean(path).unwrap_or_else(|_| strip_verbatim(path.to_path_buf()))
}

/// Encode UTF-16 units of an absolute Windows path with the `\\?\` (or
/// `\\?\UNC\`) extended-length prefix and trailing NUL so raw Win32 APIs like
/// `MoveFileExW` work on paths exceeding `MAX_PATH` (260 chars).
pub fn encode_win_extended_units(units: &[u16]) -> Vec<u16> {
    const BS: u16 = b'\\' as u16;
    const SL: u16 = b'/' as u16;
    const Q: u16 = b'?' as u16;
    const DOT: u16 = b'.' as u16;

    // Already verbatim (`\\?\...`) or device (`\\.\...`): pass through as-is.
    if units.len() >= 4
        && units[0] == BS
        && units[1] == BS
        && (units[2] == Q || units[2] == DOT)
        && units[3] == BS
    {
        let mut out = Vec::with_capacity(units.len() + 1);
        out.extend_from_slice(units);
        out.push(0);
        return out;
    }

    let mut out = Vec::with_capacity(units.len() + 9);
    if units.len() >= 2 && (units[0] == BS || units[0] == SL) && (units[1] == BS || units[1] == SL)
    {
        // UNC path `\\server\share\...` -> `\\?\UNC\server\share\...`
        out.extend(r"\\?\UNC\".encode_utf16());
        out.extend(units[2..].iter().map(|&u| if u == SL { BS } else { u }));
    } else {
        // Drive path `C:\...` -> `\\?\C:\...`
        out.extend(r"\\?\".encode_utf16());
        out.extend(units.iter().map(|&u| if u == SL { BS } else { u }));
    }
    out.push(0);
    out
}

/// Convert `path` into a NUL-terminated extended-length (`\\?\`) UTF-16 buffer
/// suitable for raw Win32 file APIs.
#[cfg(windows)]
pub fn win_extended_path_wide(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;

    let abs = std::path::absolute(path)?;
    let units: Vec<u16> = abs.as_os_str().encode_wide().collect();
    Ok(encode_win_extended_units(&units))
}

/// True when `p` looks like an absolute local filesystem path for the current
/// OS (drive-letter path on Windows, leading `/` on Unix) and not a Rekordbox
/// Cloud Sync virtual `/contents_` path.
pub fn is_native_local_path(p: &str) -> bool {
    if p.is_empty() || p.starts_with("/contents_") {
        return false;
    }
    if cfg!(windows) {
        p.len() >= 3 && p.as_bytes()[1] == b':' && matches!(p.as_bytes()[2], b'/' | b'\\')
    } else {
        p.starts_with('/')
    }
}

/// Convert forward-slashed paths (such as Rekordbox `FolderPath` entries) into
/// native OS path separators.
pub fn normalize_native_path(p: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(p.replace('/', "\\"))
    } else {
        PathBuf::from(p)
    }
}

/// Compare two path strings for equality, normalizing slash direction and
/// ignoring ASCII case on Windows.
pub fn paths_match_str(a: &str, b: &str) -> bool {
    let a = a.replace('\\', "/");
    let b = b.replace('\\', "/");
    if cfg!(windows) {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

/// True when `path` is already its own canonical (non-symlink) path.
/// Handles Windows `\\?\` prefixes and drive-letter casing cleanly.
pub fn same_canonical_path(path: &Path) -> io::Result<bool> {
    let canon = canonicalize_clean(path)?;
    let clean = strip_verbatim(path.to_path_buf());
    #[cfg(windows)]
    {
        let a = canon.to_string_lossy().replace('/', "\\");
        let b = clean.to_string_lossy().replace('/', "\\");
        let a = a.trim_end_matches('\\');
        let b = b.trim_end_matches('\\');
        Ok(a.eq_ignore_ascii_case(b))
    }
    #[cfg(not(windows))]
    {
        Ok(canon == clean)
    }
}

/// True when `path` is inside (or equal to) `root`, normalizing canonical forms
/// and Windows case-insensitivity.
pub fn path_within(path: &Path, root: &Path) -> bool {
    let p = canonicalize_or_clean(path);
    let r = canonicalize_or_clean(root);
    #[cfg(windows)]
    {
        let ps = PathBuf::from(p.to_string_lossy().replace('/', "\\").to_lowercase());
        let rs = PathBuf::from(r.to_string_lossy().replace('/', "\\").to_lowercase());
        ps.starts_with(&rs)
    }
    #[cfg(not(windows))]
    {
        p.starts_with(&r)
    }
}

/// True when an I/O error means a path cannot exist on this host (missing file
/// or directory, invalid syntax from another OS, >`MAX_PATH`, offline drive, or
/// invalid drive/network path).
pub fn is_unresolvable_path_error(e: &io::Error) -> bool {
    if matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::InvalidInput
    ) {
        return true;
    }
    #[cfg(windows)]
    {
        // 3 ERROR_PATH_NOT_FOUND, 15 ERROR_INVALID_DRIVE, 21 ERROR_NOT_READY,
        // 53 ERROR_BAD_NETPATH, 67 ERROR_BAD_NET_NAME, 123 ERROR_INVALID_NAME,
        // 161 ERROR_BAD_PATHNAME, 206 ERROR_FILENAME_EXCED_RANGE.
        matches!(
            e.raw_os_error(),
            Some(3 | 15 | 21 | 53 | 67 | 123 | 161 | 206)
        )
    }
    #[cfg(not(windows))]
    {
        // EINVAL (22), ENAMETOOLONG (36 on Linux, 63 on macOS).
        matches!(e.raw_os_error(), Some(22 | 36 | 63))
    }
}

/// Suppress console window flashes when spawning child processes from a Windows
/// GUI application (`CREATE_NO_WINDOW`). No-op on non-Windows platforms.
pub fn hide_console_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_wide(units: &[u16]) -> String {
        assert_eq!(units.last(), Some(&0));
        String::from_utf16(&units[..units.len() - 1]).unwrap()
    }

    #[test]
    fn sanitize_dir_and_file_names_handle_windows_invalid_chars_and_reserved_names() {
        assert_eq!(
            sanitize_dir_name("Zoey808 - WHOISZOEY?").as_deref(),
            Some("Zoey808 - WHOISZOEY_")
        );
        assert_eq!(sanitize_dir_name("Album. .").as_deref(), Some("Album"));
        assert_eq!(sanitize_dir_name("CON").as_deref(), Some("CON_"));
        assert_eq!(
            sanitize_dir_name("nul.extra").as_deref(),
            Some("nul_.extra")
        );
        assert_eq!(sanitize_dir_name("..."), None);

        assert_eq!(
            sanitize_file_name("01 - Zoey808 - OSCILLATOR.flac").as_deref(),
            Some("01 - Zoey808 - OSCILLATOR.flac")
        );
        assert_eq!(
            sanitize_file_name("05 - Zoey808 - WHO?.flac").as_deref(),
            Some("05 - Zoey808 - WHO_.flac")
        );
        assert_eq!(
            sanitize_file_name("01 - Wait....flac").as_deref(),
            Some("01 - Wait....flac")
        );
        assert_eq!(sanitize_file_name("CON.flac").as_deref(), Some("CON_.flac"));
        assert_eq!(
            sanitize_file_name("CON.extra.flac").as_deref(),
            Some("CON_.extra.flac")
        );
        assert_eq!(sanitize_file_name("....flac"), None);
    }

    #[test]
    fn strip_verbatim_str_handles_drive_unc_and_plain_paths() {
        assert_eq!(
            strip_verbatim_str(r"\\?\C:\Users\Jack\Music"),
            r"C:\Users\Jack\Music"
        );
        assert_eq!(
            strip_verbatim_str(r"\\?\UNC\nas\music\Track.wav"),
            r"\\nas\music\Track.wav"
        );
        assert_eq!(
            strip_verbatim_str(r"C:\Users\Jack\Music"),
            r"C:\Users\Jack\Music"
        );
    }

    #[test]
    fn encode_win_extended_units_prefixes_drive_unc_and_keeps_verbatim() {
        let drive: Vec<u16> = r"C:\Users\dj/Music\track.flac".encode_utf16().collect();
        assert_eq!(
            decode_wide(&encode_win_extended_units(&drive)),
            r"\\?\C:\Users\dj\Music\track.flac"
        );

        let unc: Vec<u16> = r"\\nas\music/set\track.wav".encode_utf16().collect();
        assert_eq!(
            decode_wide(&encode_win_extended_units(&unc)),
            r"\\?\UNC\nas\music\set\track.wav"
        );

        let verbatim: Vec<u16> = r"\\?\C:\Already\Verbatim.flac".encode_utf16().collect();
        assert_eq!(
            decode_wide(&encode_win_extended_units(&verbatim)),
            r"\\?\C:\Already\Verbatim.flac"
        );
    }
}
