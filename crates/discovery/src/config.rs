//! One immutable settings snapshot per invocation, shared by the UI and workers.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    path::{Component, Path, PathBuf},
    sync::RwLock,
};

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub soundcloud: Option<String>,
    pub soundcloud_playlist: Option<String>,
    pub link_inbox: Option<PathBuf>,
    pub singles: PathBuf,
    pub albums: PathBuf,
    pub downloads: PathBuf,
    pub playlist_prefix: Option<String>,
    pub ssh_host: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            soundcloud: None,
            soundcloud_playlist: None,
            link_inbox: None,
            singles: PathBuf::from("Documents").join("dj"),
            albums: PathBuf::from("Documents").join("albums"),
            downloads: PathBuf::from("Downloads"),
            playlist_prefix: None,
            ssh_host: None,
        }
    }
}

static SETTINGS: RwLock<Option<Settings>> = RwLock::new(None);
pub fn get() -> Settings {
    SETTINGS.read().unwrap().clone().unwrap_or_default()
}
pub fn set(settings: Settings) {
    *SETTINGS.write().unwrap() = Some(settings);
}

impl Settings {
    pub fn roots(&self, home: &Path) -> [PathBuf; 2] {
        [home.join(&self.singles), home.join(&self.albums)]
    }

    pub fn folders(&self, home: &Path) -> [PathBuf; 3] {
        let [dj, albums] = self.roots(home);
        [dj, albums, home.join(&self.downloads)]
    }

    pub(crate) fn validate(&self, home: &Path) -> Result<()> {
        if let Some(name) = &self.soundcloud {
            ensure!(
                profile(name)? == *name,
                "Expected a SoundCloud profile name"
            );
        }
        if let Some(url) = &self.soundcloud_playlist {
            ensure!(
                playlist_url(url)? == *url,
                "Expected a SoundCloud playlist URL"
            );
        }
        if let Some(prefix) = &self.playlist_prefix {
            validate_prefix(prefix)?;
        }
        if let Some(dir) = &self.link_inbox {
            check_path(dir)?;
            let in_trash = dir.starts_with(home.join(".Trash"))
                || dir
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .contains("$recycle.bin");
            ensure!(
                dir != home
                    && !in_trash
                    && !overlap(dir, &crate::state_dir(home))
                    && !overlap(dir, &home.join("Library/Application Support/Magpie")),
                "Choose a dedicated music URL inbox folder"
            );
        }
        let folders = self.folders(home);
        for (i, p) in folders.iter().enumerate() {
            check_path(p)?;
            for other in &folders[..i] {
                ensure!(
                    !overlap(p, other),
                    "Choose separate folders. {} overlaps {}",
                    display_path(home, p),
                    display_path(home, other)
                );
            }
            ensure!(
                !overlap(p, &home.join("Library/Application Support/Magpie"))
                    && !overlap(p, &crate::state_dir(home)),
                "Choose a folder outside the apps’ data directories"
            );
        }
        Ok(())
    }
}

// macOS can expose a temporary home under /var and resolve it to /private/var.
fn display_path(home: &Path, path: &Path) -> String {
    let relative = path
        .strip_prefix(home)
        .ok()
        .or_else(|| path.strip_prefix(crate::platform::canonicalize_clean(home).ok()?).ok());
    match relative {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

// A folder that setup will create inherits its nearest existing parent's drive.
fn overlap(a: &Path, b: &Path) -> bool {
    // Most Mac volumes are case-insensitive, including for folders yet to be created.
    let a = PathBuf::from(a.to_string_lossy().to_lowercase());
    let b = PathBuf::from(b.to_string_lossy().to_lowercase());
    a.starts_with(&b) || b.starts_with(a)
}

fn check_path(p: &Path) -> Result<()> {
    ensure!(
        p.is_absolute()
            && p.file_name().is_some()
            && !p.components().any(|c| c == Component::ParentDir)
            && !p.to_string_lossy().chars().any(char::is_control),
        "Enter a folder like ~/Music/Tracks or /Volumes/Music/Tracks"
    );
    Ok(())
}

pub(crate) fn profile(input: &str) -> Result<String> {
    let slug = input
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('/');
    let slug = [
        "https://soundcloud.com/",
        "https://www.soundcloud.com/",
        "soundcloud.com/",
    ]
    .iter()
    .find_map(|prefix| slug.strip_prefix(prefix))
    .map(|s| s.strip_suffix("/likes").unwrap_or(s))
    .unwrap_or_else(|| slug.strip_prefix('@').unwrap_or(slug));
    ensure!(
        slug.bytes().any(|b| b.is_ascii_alphanumeric())
            && slug
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
        "Enter a profile name, @handle or SoundCloud profile URL"
    );
    Ok(slug.into())
}

pub(crate) fn link_inbox(input: &str, home: &Path) -> Result<Option<PathBuf>> {
    if input.is_empty() {
        return Ok(None);
    }
    let stripped = input
        .strip_prefix("~/")
        .or_else(|| input.strip_prefix("~\\"))
        .unwrap_or(input);
    let path = home.join(stripped);
    check_path(&path)?;
    ensure!(path.is_dir(), "Choose an existing music URL inbox folder");
    Ok(Some(crate::platform::canonicalize_clean(&path)?))
}

pub(crate) fn playlist_url(input: &str) -> Result<String> {
    const HELP: &str =
        "Enter a playlist URL like https://soundcloud.com/artist/sets/playlist";
    let url = url::Url::parse(input).map_err(|_| anyhow::anyhow!(HELP))?;
    let path = url.path().trim_end_matches('/');
    let parts = path.trim_start_matches('/').split('/').collect::<Vec<_>>();
    let valid_path = matches!(parts.as_slice(), [_, "sets", _])
        || matches!(parts.as_slice(), [_, "sets", _, secret] if secret.starts_with("s-") && secret.len() > 2);
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && matches!(
                url.host_str(),
                Some("soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com")
            )
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && !path.starts_with("//")
            && valid_path
            && parts.iter().all(|p| !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))),
        "{HELP}"
    );
    Ok(format!("https://soundcloud.com{path}"))
}

fn validate_prefix(s: &str) -> Result<()> {
    ensure!(
        s.split('/').all(|part| !part.trim().is_empty()) && !s.chars().any(char::is_control),
        "Use a playlist name such as All or a path such as DJ/All"
    );
    Ok(())
}
