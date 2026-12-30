//! Every filesystem location this tool reads or writes, resolved in one place.
//!
//! Two roots: rekordbox's own app dir (which we only ever read from, plus the
//! ANLZ copies `apply_plan` makes under `share/`), and our own data dir, which
//! is where backups, config, and scratch live. Both come from raw env vars —
//! same style as the rest of the crate, and it keeps the dependency list short.

use std::env::var;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};

/// Rekordbox's application directory, containing `master.db` and `share/`.
///
/// `REKORDBOX_DIR` overrides it, in the same spirit as `REKORDBOX_KEY`. That
/// makes the write paths testable against a copy of the database instead of the
/// real library — which matters most for row insertion, the one operation that
/// adds tracks.
pub fn rekordbox_app_dir() -> Result<PathBuf> {
    if let Ok(dir) = var("REKORDBOX_DIR") {
        let dir = dir.trim();
        if !dir.is_empty() {
            return Ok(PathBuf::from(dir));
        }
    }
    default_rekordbox_app_dir()
}

fn default_rekordbox_app_dir() -> Result<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        var("APPDATA")
            .map(|appdata| PathBuf::from(appdata).join("Pioneer/rekordbox"))
            .map_err(|_| anyhow!("APPDATA env var not found"))
    }
    #[cfg(target_os = "macos")]
    {
        var("HOME")
            .map(|home| PathBuf::from(home).join("Library/Pioneer/rekordbox"))
            .map_err(|_| anyhow!("HOME env var not found"))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    compile_error!("Rekordbox only runs on macOS and Windows.");
}

/// Our own data directory. Not created here — each caller creates what it needs.
///
/// Windows uses `LOCALAPPDATA` rather than roaming `APPDATA` deliberately: this
/// holds machine-local backups and a full-account Bandcamp credential, neither
/// of which should follow a user between machines.
pub fn data_dir() -> Result<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        var("LOCALAPPDATA")
            .map(|d| PathBuf::from(d).join("rekord-ripper"))
            .map_err(|_| anyhow!("LOCALAPPDATA env var not found"))
    }
    #[cfg(target_os = "macos")]
    {
        var("HOME")
            .map(|h| PathBuf::from(h).join("Library/Application Support/rekord-ripper"))
            .map_err(|_| anyhow!("HOME env var not found"))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    compile_error!("Rekordbox only runs on macOS and Windows.");
}

/// Timestamped copies of `master.db`, written before every mutating run.
pub fn backup_dir() -> Result<PathBuf> {
    Ok(data_dir()?.join("backups"))
}

/// `config.toml`, honouring `--config` then `REKORD_RIPPER_CONFIG` then the default.
///
/// Mirrors the override precedence `resolve_key` already uses for `REKORDBOX_KEY`.
pub fn config_path(override_path: Option<&std::path::Path>) -> Result<PathBuf> {
    if let Some(p) = override_path {
        return Ok(p.to_path_buf());
    }
    if let Ok(p) = var("REKORD_RIPPER_CONFIG") {
        let p = p.trim();
        if !p.is_empty() {
            return Ok(PathBuf::from(p));
        }
    }
    Ok(data_dir()?.join("config.toml"))
}

/// The Bandcamp identity cookie, kept out of `config.toml` so the config can be
/// shared or pasted without leaking a credential.
pub fn credentials_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("credentials.toml"))
}

/// Where acquired files land by default.
///
/// One stable directory, not one per track: rekordbox has no auto-import, so the
/// user drags this folder in by hand and that should cost one drag per batch.
pub fn default_download_dir() -> Result<PathBuf> {
    Ok(data_dir()?.join("incoming"))
}

/// Parent of the per-run scratch directories used for throwaway rips.
///
/// Deliberately not `/tmp`: macOS purges it mid-run, and a predictable path
/// matters when an error message has to name the file.
pub fn scratch_root() -> Result<PathBuf> {
    Ok(data_dir()?.join("scratch"))
}

/// Pending old→new pairings awaiting a rekordbox import.
pub fn pending_db_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("pending.sqlite"))
}

/// Cached fingerprints, keyed on path + size + mtime + window + preset.
pub fn fingerprint_cache_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("fpcache.sqlite"))
}

/// The folder Cloud Library Sync keeps its files in, which a cloud row's
/// `/contents_…` `FolderPath` is relative to. `None` when sync is not set up.
///
/// Checks both Rekordbox 7 and Rekordbox 6 settings files for Dropbox and
/// Google Drive Cloud Library Sync roots. That settings file also holds cloud
/// tokens, so only the sharing-path key is read.
pub fn cloud_sync_root() -> Option<PathBuf> {
    for settings_path in rekordbox_settings_paths() {
        let Ok(text) = std::fs::read_to_string(&settings_path) else {
            continue;
        };
        if let Some(root) = cloud_sharing_root(&text) {
            return Some(root);
        }
    }
    None
}

fn rekordbox_settings_paths() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    let Some(base) = var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join("Library/Application Support"))
    else {
        return Vec::new();
    };
    #[cfg(target_os = "windows")]
    let Some(base) = var("APPDATA").ok().map(PathBuf::from) else {
        return Vec::new();
    };
    vec![
        base.join("Pioneer/rekordbox7/rekordbox3.settings"),
        base.join("Pioneer/rekordbox6/rekordbox3.settings"),
    ]
}

fn settings_value(settings: &str, key: &str) -> Option<String> {
    let needle = format!(r#"name="{key}""#);
    let line = settings.lines().find(|l| l.contains(&needle))?;
    let val = line.split(r#"val=""#).nth(1)?.split('"').next()?;
    let val = val
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    let trimmed = val.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
fn dropbox_sharing_path(settings: &str) -> Option<String> {
    settings_value(settings, "DropboxSharingPath")
}

fn cloud_sharing_root(settings: &str) -> Option<PathBuf> {
    for key in ["DropboxSharingPath", "GoogleDriveSharingPath"] {
        if let Some(val) = settings_value(settings, key) {
            let p = PathBuf::from(&val);
            let sub = p.join("rekordbox");
            if sub.is_dir() {
                return Some(sub);
            }
            return Some(sub);
        }
    }
    None
}

/// Resolve a Rekordbox track's `FolderPath` / `OrgFolderPath` to an existing
/// file on disk, checking both direct local paths and the Cloud Library Sync
/// root (for `/contents_…` relative cloud paths).
pub fn resolve_audio_path(
    folder_path: Option<&str>,
    org_folder_path: Option<&str>,
    cloud_root: Option<&Path>,
) -> Option<PathBuf> {
    for p in [folder_path, org_folder_path].into_iter().flatten() {
        if (p.starts_with('/') || p.contains(":\\") || p.contains(":/")) && Path::new(p).is_file() {
            return Some(PathBuf::from(p));
        }
    }
    if let Some(root) = cloud_root {
        for p in [folder_path, org_folder_path].into_iter().flatten() {
            let rel = p.trim_start_matches(['/', '\\']);
            if rel.is_empty() {
                continue;
            }
            let joined = root.join(rel);
            if joined.is_file() {
                return Some(joined);
            }
        }
    }
    None
}

/// Expand a leading `~/` only. No shell globbing, no `$VAR` interpolation —
/// a config value should not depend on the shell that happened to write it.
pub fn expand_tilde(s: &str) -> Result<PathBuf> {
    match s.strip_prefix("~/") {
        Some(rest) => {
            let home = var("HOME")
                .or_else(|_| var("USERPROFILE"))
                .map_err(|_| anyhow!("cannot expand '~' — neither HOME nor USERPROFILE is set"))?;
            Ok(PathBuf::from(home).join(rest))
        }
        None => Ok(PathBuf::from(s)),
    }
}

/// Format a local filesystem path the way Rekordbox stores `djmdContent.FolderPath`.
///
/// On Windows, `std::fs::canonicalize` returns verbatim paths (`\\?\C:\Users\…`)
/// with backslashes, whereas Rekordbox stores forward-slashed paths without the
/// verbatim prefix (`C:/Users/…`). On macOS/Unix, returns the lossy path as-is.
pub fn rekordbox_folder_path(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(target_os = "windows")]
    {
        normalize_windows_rekordbox_path(&raw)
    }
    #[cfg(not(target_os = "windows"))]
    {
        raw.into_owned()
    }
}

#[cfg(any(target_os = "windows", test))]
fn normalize_windows_rekordbox_path(raw: &str) -> String {
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!("//{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.to_owned()
    };
    stripped.replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_dir_is_under_data_dir() {
        let (data, backups) = (data_dir().unwrap(), backup_dir().unwrap());
        assert!(backups.starts_with(&data));
        assert_eq!(backups.file_name().unwrap(), "backups");
    }

    #[test]
    fn config_path_prefers_explicit_override() {
        let explicit = PathBuf::from("/tmp/somewhere/else.toml");
        assert_eq!(config_path(Some(&explicit)).unwrap(), explicit);
    }

    #[test]
    fn expand_tilde_leaves_absolute_and_relative_paths_alone() {
        assert_eq!(
            expand_tilde("/abs/path").unwrap(),
            PathBuf::from("/abs/path")
        );
        assert_eq!(expand_tilde("rel/path").unwrap(), PathBuf::from("rel/path"));
        // A bare "~" is not the prefix we expand, and must not be mangled.
        assert_eq!(expand_tilde("~").unwrap(), PathBuf::from("~"));
    }

    #[test]
    fn the_sync_folder_is_read_off_its_own_key_only() {
        // Shape taken from a real rekordbox3.settings; the token lines around
        // it must never be what is returned.
        let settings = r#"  <VALUE name="DropboxTokenType" val="Bearer"/>
  <VALUE name="DropboxSharingPath" val="/Users/x/Library/CloudStorage/Dropbox-Team/A &amp; B"/>
  <VALUE name="DropboxToken" val="secret"/>"#;
        assert_eq!(
            dropbox_sharing_path(settings).as_deref(),
            Some("/Users/x/Library/CloudStorage/Dropbox-Team/A & B")
        );
        assert_eq!(
            dropbox_sharing_path(r#"<VALUE name="DropboxToken" val="secret"/>"#),
            None
        );
        assert_eq!(
            dropbox_sharing_path(r#"<VALUE name="DropboxSharingPath" val=""/>"#),
            None
        );
    }

    #[test]
    fn expand_tilde_expands_home_prefix() {
        let home = var("HOME").or_else(|_| var("USERPROFILE")).unwrap();
        assert_eq!(
            expand_tilde("~/Music/x").unwrap(),
            PathBuf::from(home).join("Music/x")
        );
    }

    #[test]
    fn normalize_windows_rekordbox_path_strips_verbatim_and_uses_forward_slashes() {
        assert_eq!(
            normalize_windows_rekordbox_path(r"\\?\C:\Users\Jack\Music\Track.flac"),
            "C:/Users/Jack/Music/Track.flac"
        );
        assert_eq!(
            normalize_windows_rekordbox_path(r"C:\Users\Jack\Music\Track.flac"),
            "C:/Users/Jack/Music/Track.flac"
        );
        assert_eq!(
            normalize_windows_rekordbox_path(r"\\?\UNC\nas\music\Track.wav"),
            "//nas/music/Track.wav"
        );
    }
}
