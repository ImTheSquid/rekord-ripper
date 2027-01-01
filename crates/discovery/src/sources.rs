use crate::inbox::{Inbox, Link};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use url::Url;

pub const BATCH: usize = 50;

#[derive(Deserialize)]
struct Entry {
    id: String,
    title: String,
    url: String,
}

pub fn plain(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn parse_likes(data: &[u8]) -> Result<Vec<Link>> {
    std::str::from_utf8(data)?
        .lines()
        .map(|line| {
            let entry: Entry = serde_json::from_str(line).context("invalid yt-dlp entry")?;
            let mut link = Link::parse(&entry.url)?;
            let url = Url::parse(&link.url)?;
            ensure!(
                url.host_str() == Some("soundcloud.com") && !entry.id.is_empty(),
                "invalid SoundCloud result"
            );
            let kind = if url.path_segments().and_then(|mut s| s.nth(1)) == Some("sets") {
                "set"
            } else {
                "track"
            };
            link.soundcloud_id = Some(format!("{kind}:{}", entry.id));
            link.title = plain(&entry.title);
            Ok(link)
        })
        .collect()
}

fn parse_playlist(data: &[u8]) -> Result<Vec<Link>> {
    #[derive(Deserialize)]
    struct Track {
        id: String,
        url: String,
        title: Option<String>,
    }
    let mut seen = HashSet::new();
    let mut links = Vec::new();
    for line in std::str::from_utf8(data)?.lines() {
        let track: Track =
            serde_json::from_str(line).context("invalid SoundCloud playlist entry")?;
        let mut link = Link::parse(&track.url)?;
        let id = track.id;
        ensure!(
            !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit())
                && (link.url.starts_with("https://soundcloud.com/")
                    || link.url == format!("https://api-v2.soundcloud.com/tracks/{id}")),
            "invalid SoundCloud playlist track"
        );
        if seen.insert(id.clone()) {
            link.soundcloud_id = Some(format!("track:{id}"));
            link.title = track
                .title
                .map(|s| plain(&s))
                .unwrap_or_else(|| format!("SoundCloud track {id}"));
            links.push(link);
        }
    }
    Ok(links)
}

fn soundcloud_client() -> Result<(
    rekord_ripper::acquire::soundcloud::SoundCloud,
    Option<String>,
)> {
    let cfg = rekord_ripper::config::Config::load(&rekord_ripper::paths::config_path(None)?)?;
    let oauth = (!cfg.soundcloud.cookies_file.trim().is_empty())
        .then(|| crate::discovery::soundcloud_oauth_from_jar(cfg.soundcloud.cookies_file.trim()))
        .flatten();
    Ok((
        rekord_ripper::acquire::soundcloud::SoundCloud::from_config(&cfg.soundcloud),
        oauth,
    ))
}

fn fetch(
    url: &str,
    end: Option<usize>,
    parse: fn(&[u8]) -> Result<Vec<Link>>,
) -> Result<(Vec<Link>, Option<String>)> {
    let pages = tempfile::tempdir()?;
    let (sc, oauth) = soundcloud_client()?;
    let mut cmd = sc.command([
        "--ignore-config",
        "--flat-playlist",
        "--skip-download",
        "--dump-json",
        "--socket-timeout",
        "10",
        "--retries",
        "1",
    ])?;
    cmd.current_dir(pages.path()).arg("--write-pages");
    if let Some(n) = end {
        cmd.arg("--playlist-end").arg(n.to_string());
    }
    let out = cmd
        .arg("--")
        .arg(url)
        .output()
        .context("cannot run yt-dlp. Is it on PATH?")?;
    sc.check_cookies(&out.stderr)?;
    ensure!(
        out.status.success(),
        "{}",
        plain(
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .last()
                .unwrap_or("yt-dlp failed")
        )
    );
    let mut links = parse(&out.stdout)?;
    let title = crate::discovery::playlist_title(pages.path());
    crate::discovery::attach_pages(pages.path(), &mut links)?;
    crate::discovery::hydrate_tracks(pages.path(), &mut links, oauth.as_deref())?;
    Ok((links, title))
}

pub fn sync_playlist(db: &mut Inbox, url: &str) -> Result<String> {
    let (links, title) = fetch(&crate::config::playlist_url(url)?, None, parse_playlist)?;
    if let Some(title) = &title {
        db.0.execute(
            "INSERT OR REPLACE INTO settings(key,value) VALUES('soundcloud_playlist_title',?1)",
            [title],
        )?;
    }
    let added = db.save_playlist(&links)?;
    let label = title.as_deref().unwrap_or("Playlist");
    Ok(format!("{label} · {} checked · {added} new", links.len()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LikeMode {
    Recent,
    Older,
    #[cfg(test)]
    Latest(usize),
    All,
}

pub struct LikeReport {
    pub saved: usize,
    pub added: usize,
    pub checked: usize,
    pub exhausted: bool,
}

impl LikeReport {
    pub fn summary(&self) -> String {
        format!(
            "{} saved · {} checked · {} new",
            self.saved, self.checked, self.added
        )
    }
}

pub fn sync_likes(db: &mut Inbox, profile: &str, mode: LikeMode) -> Result<LikeReport> {
    let known = db.known_likes()?;
    let needs_meta = mode == LikeMode::Recent
        && db.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM inbox JOIN like_order USING(soundcloud_id)
             LEFT JOIN details USING(id) WHERE meta IS NULL)",
            [],
            |r| r.get::<_, bool>(0),
        )?;
    let minimum = if needs_meta { known.len() } else { 0 };
    let url = format!("https://soundcloud.com/{profile}/likes");
    let (links, exhausted) = collect_likes(&known, mode, minimum, |end| {
        fetch(&url, end, parse_likes).map(|(links, _)| links)
    })?;
    db.save(&links)?;
    let saved = db.known_likes()?.len();
    Ok(LikeReport {
        saved,
        added: saved.saturating_sub(known.len()),
        checked: links.len(),
        exhausted,
    })
}

// Read a complete newest-first prefix so changes to the live list between
// requests can't shift offsets or put a backfilled page above newer likes.
fn collect_likes(
    known: &HashSet<String>,
    mode: LikeMode,
    minimum: usize,
    mut read: impl FnMut(Option<usize>) -> Result<Vec<Link>>,
) -> Result<(Vec<Link>, bool)> {
    let mut end = match mode {
        LikeMode::All => return Ok((read(None)?, true)),
        #[cfg(test)]
        LikeMode::Latest(n) => {
            let links = read(Some(n))?;
            let exhausted = links.len() < n;
            return Ok((links, exhausted));
        }
        LikeMode::Recent => BATCH.max(minimum),
        LikeMode::Older => known
            .len()
            .checked_add(BATCH + 1)
            .context("too many likes")?,
    };
    loop {
        let mut batch = read(Some(end))?;
        let exhausted = batch.len() < end;
        if mode == LikeMode::Older {
            // Count unique unsaved IDs, not offsets. A removed like or a
            // repeated result shouldn't consume one of the 50 slots.
            let mut unseen = HashSet::new();
            if let Some(extra) = batch.iter().position(|link| {
                link.soundcloud_id.as_ref().is_some_and(|id| {
                    !known.contains(id) && unseen.insert(id) && unseen.len() > BATCH
                })
            }) {
                batch.truncate(extra);
                return Ok((batch, false));
            }
        } else if known.is_empty()
            || batch.iter().any(|link| {
                link.soundcloud_id
                    .as_ref()
                    .is_some_and(|id| known.contains(id))
            })
        {
            return Ok((batch, exhausted));
        }
        if exhausted {
            return Ok((batch, true));
        }
        end = end.checked_mul(2).context("too many likes")?;
    }
}

fn text_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = vec![];
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_file()
            && !entry.file_name().as_encoded_bytes().starts_with(b".")
            && path
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("txt"))
        {
            files.push((entry.metadata()?.modified()?, path));
        }
    }
    files.sort_unstable();
    Ok(files.into_iter().map(|(_, path)| path).collect())
}

fn read_links(path: &Path) -> Result<Vec<Link>> {
    use std::io::Read;
    let mut file = crate::platform::open_nofollow_file(path)?;
    let mut text = String::new();
    file.read_to_string(&mut text)
        .context("Expected UTF-8 text")?;
    Link::parse_lines(&text)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn shortcuts(dir: &Path) -> Result<(Vec<Link>, Vec<String>)> {
    if !dir.try_exists()? {
        return Ok((vec![], vec![]));
    }
    let mut links = vec![];
    let mut issues = vec![];
    for path in text_files(dir)?.into_iter().rev() {
        match read_links(&path) {
            Ok(batch) => links.extend(batch),
            Err(err) => issues.push(format!("{}: {err}", plain(&path.display().to_string()))),
        }
    }
    Ok((links, issues))
}

/// Only an explicitly configured Live inbox consumes its files. A successful
/// SQLite commit makes retries safe if Trash fails or the app is interrupted.
#[derive(Default)]
pub struct LinkWatch {
    seen: HashSet<(PathBuf, String)>,
    cleanup_after: HashMap<(PathBuf, String), Instant>,
}

#[derive(Default)]
pub struct LinkScan {
    pub added: usize,
    pub issues: Vec<String>,
}

impl LinkWatch {
    pub fn check(&mut self, db: &mut Inbox, dir: &Path) -> Result<LinkScan> {
        self.check_with(db, dir, crate::platform::move_to_trash)
    }

    fn check_with(
        &mut self,
        db: &mut Inbox,
        dir: &Path,
        mut trash: impl FnMut(&Path) -> Result<()>,
    ) -> Result<LinkScan> {
        use crate::filing::stamp;

        ensure!(
            crate::platform::same_canonical_path(dir)?,
            "Check the music URL inbox folder"
        );
        let previous = std::mem::take(&mut self.seen);
        let mut scan = LinkScan::default();
        for path in text_files(dir)? {
            let result = (|| -> Result<()> {
                let key = (path.clone(), stamp(&path)?);
                let stable = previous.contains(&key);
                self.seen.insert(key.clone());
                if !stable {
                    return Ok(());
                }
                if let Some(retry_at) = self.cleanup_after.get(&key) {
                    if Instant::now() < *retry_at {
                        return Ok(());
                    }
                } else {
                    let links = read_links(&path)?;
                    ensure!(stamp(&path)? == key.1, "File is still changing");
                    scan.added += db.save(&links)?;
                }
                ensure!(
                    stamp(&path)? == key.1 && crate::platform::same_canonical_path(dir)?,
                    "File changed after import"
                );
                match trash(&path) {
                    Ok(()) => {
                        self.seen.remove(&key);
                        self.cleanup_after.remove(&key);
                    }
                    Err(error) => {
                        scan.issues.push(format!(
                            "Links saved. Left {} in the inbox because cleanup could not move it to Trash: {error:#}",
                            plain(&path.display().to_string())
                        ));
                        self.cleanup_after
                            .insert(key, Instant::now() + Duration::from_secs(300));
                    }
                }
                Ok(())
            })();
            if let Err(e) = result {
                scan.issues
                    .push(format!("{}: {e:#}", plain(&path.display().to_string())));
            }
        }
        self.cleanup_after.retain(|key, _| self.seen.contains(key));
        Ok(scan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn link_watch_waits_and_only_consumes_complete_text_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().canonicalize()?;
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        let mut watch = LinkWatch::default();
        let input = dir.join("links.TXT");
        let bad = dir.join("invalid.txt");
        let trash = dir.join("trash");
        fs::create_dir(&trash)?;
        let url = "https://example.org/one";
        fs::write(&input, url)?;
        fs::write(&bad, "https://example.org/not-saved\nbad line")?;
        fs::write(dir.join("more.csv"), url)?;
        fs::write(dir.join(".hidden.txt"), url)?;
        fs::write(trash.join("nested.txt"), url)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&input, dir.join("alias.txt"))?;
        let consume = |p: &Path| -> Result<()> {
            assert_eq!(p, input);
            fs::rename(p, trash.join("links.TXT"))?;
            Ok(())
        };
        assert_eq!(watch.check_with(&mut db, &dir, consume)?.added, 0);
        fs::write(
            &input,
            format!("\u{feff}{url}\r\n\nhttps://example.org/two\r{url}"),
        )?;
        let scan = watch.check_with(&mut db, &dir, consume)?;
        assert!(scan.issues.iter().any(|issue| issue.contains("line 2")));
        assert!(db.items()?.is_empty() && input.exists());
        let scan = watch.check_with(&mut db, &dir, consume)?;
        assert_eq!(scan.added, 2);
        assert!(!scan.issues.is_empty());
        assert!(!input.exists() && trash.join("links.TXT").exists());
        assert!(bad.exists() && dir.join(".hidden.txt").exists());
        #[cfg(unix)]
        assert!(dir.join("alias.txt").is_symlink());
        let rows = db.items()?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].url, url);
        assert_eq!(rows[1].url, "https://example.org/two");
        Ok(())
    }

    #[test]
    fn link_watch_retries_failed_saves_and_trash_without_duplicates() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().canonicalize()?;
        let db_path = dir.join("test.sqlite");
        let mut db = Inbox::init(Connection::open(&db_path)?)?;
        let mut watch = LinkWatch::default();
        let input = dir.join("links.txt");
        fs::write(
            &input,
            "https://example.org/first\nhttps://example.org/last",
        )?;
        watch.check_with(&mut db, &dir, |_| panic!("too early"))?;
        db.0.execute_batch(
            "CREATE TRIGGER fail BEFORE INSERT ON inbox WHEN NEW.url LIKE '%first'
                            BEGIN SELECT RAISE(ABORT,'save failed'); END;",
        )?;
        assert!(
            watch
                .check_with(&mut db, &dir, |_| panic!("save failed"))?
                .issues
                .len()
                == 1
        );
        assert!(db.items()?.is_empty() && input.exists());
        db.0.execute_batch("DROP TRIGGER fail")?;
        let scan = watch.check_with(&mut db, &dir, |_| anyhow::bail!("Trash unavailable"))?;
        assert_eq!(scan.added, 2);
        assert!(scan.issues[0].starts_with("Links saved."));
        let scan = watch.check_with(&mut db, &dir, |_| panic!("cleanup must back off"))?;
        assert_eq!(scan.added, 0);
        assert!(scan.issues.is_empty());
        drop(db);
        let mut db = Inbox::init(Connection::open(db_path)?)?;
        assert_eq!(db.items()?.len(), 2);
        assert!(input.exists());
        let mut restarted = LinkWatch::default();
        restarted.check_with(&mut db, &dir, |_| panic!("too early"))?;
        assert_eq!(
            restarted
                .check_with(&mut db, &dir, |path| {
                    fs::rename(path, dir.join("trashed"))?;
                    Ok(())
                })?
                .added,
            0
        );
        assert_eq!(db.items()?.len(), 2);
        assert!(!input.exists());
        Ok(())
    }

    #[test]
    fn link_watch_imports_changed_files_while_old_cleanup_is_backing_off() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().canonicalize()?;
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        let mut watch = LinkWatch::default();
        let input = dir.join("links.txt");
        fs::write(&input, "https://example.org/first")?;
        watch.check_with(&mut db, &dir, |_| panic!("file must settle"))?;
        let saved = watch.check_with(&mut db, &dir, |_| anyhow::bail!("Permission denied"))?;
        assert_eq!(saved.added, 1);
        assert_eq!(saved.issues.len(), 1);
        assert!(
            watch
                .check_with(&mut db, &dir, |_| panic!("cleanup must back off"))?
                .issues
                .is_empty()
        );
        fs::write(&input, "https://example.org/second-link")?;
        watch.check_with(&mut db, &dir, |_| panic!("changed file must settle"))?;
        let saved = watch.check_with(&mut db, &dir, |path| {
            fs::rename(path, dir.join("trashed"))?;
            Ok(())
        })?;
        assert_eq!(saved.added, 1);
        assert!(saved.issues.is_empty());
        assert_eq!(db.items()?.len(), 2);
        assert!(!input.exists());
        Ok(())
    }

    #[test]
    fn playlist_settings_accept_public_sets_and_old_config() -> Result<()> {
        use crate::config::{Settings, playlist_url};
        let settings: Settings = serde_json::from_str(
            r#"{"singles":"dj","albums":"albums","downloads":"dl","soundcloud":"name"}"#,
        )?;
        assert!(settings.soundcloud_playlist.is_none());
        let set = playlist_url("https://m.soundcloud.com/dj/sets/new-music/?si=123#tracks")?;
        assert_eq!(set, "https://soundcloud.com/dj/sets/new-music");
        let secret = playlist_url("https://soundcloud.com/dj/sets/private-mix/s-AbC123/?si=1")?;
        assert_eq!(
            secret,
            "https://soundcloud.com/dj/sets/private-mix/s-AbC123"
        );
        for bad in [
            "https://soundcloud.com/name/track",
            "https://soundcloud.com/name/sets/mix/secret",
            "https://soundcloud.com/name/sets/mix/s-",
            "https://example.org/a/sets/b",
            "https://me@soundcloud.com/a/sets/b",
        ] {
            assert!(playlist_url(bad).is_err());
        }
        Ok(())
    }

    #[test]
    fn soundcloud_client_passes_configured_yt_dlp_cookies_and_extra_args() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let jar = dir.path().join("cookies.txt");
        fs::write(
            &jar,
            ".soundcloud.com\tTRUE\t/\tTRUE\t0\toauth_token\tabc\n",
        )?;
        let cfg = rekord_ripper::config::SoundCloud {
            yt_dlp_path: "/opt/homebrew/bin/yt-dlp".into(),
            cookies_file: jar.to_string_lossy().into_owned(),
            extra_args: vec!["--force-ipv4".into()],
            ..Default::default()
        };
        let sc = rekord_ripper::acquire::soundcloud::SoundCloud::from_config(&cfg);
        let cmd = sc.command(["--flat-playlist"])?;
        assert_eq!(cmd.get_program(), "/opt/homebrew/bin/yt-dlp");
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "--flat-playlist",
                "--cookies",
                jar.to_string_lossy().as_ref(),
                "--force-ipv4"
            ]
        );
        Ok(())
    }

    #[test]
    fn playlist_tracks_merge_without_becoming_likes() -> Result<()> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        let likes =
            parse_likes(br#"{"id":"2","url":"https://soundcloud.com/a/two","title":"Two"}"#)?;
        db.save(&likes)?;
        let dir = tempfile::tempdir()?;
        fs::write(
            dir.path().join("api-v2.soundcloud.com.playlist"),
            r#"{"tracks":[
            {"id":1,"title":"One","user":{"username":"Performer"},"full_duration":45000},
            {"id":2},{"id":3}]}"#,
        )?;
        let mut tracks = parse_playlist(
            br#"{"id":"1","url":"https://soundcloud.com/a/one"}
{"id":"2","url":"https://api-v2.soundcloud.com/tracks/2"}
{"id":"3","url":"https://api-v2.soundcloud.com/tracks/3"}
{"id":"1","url":"https://soundcloud.com/a/one"}"#,
        )?;
        crate::discovery::attach_pages(dir.path(), &mut tracks)?;
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].meta.as_ref().unwrap().artist, "Performer");
        assert!(tracks[2].meta.is_none());
        assert_eq!(db.save_playlist(&tracks)?, 2);
        assert_eq!(db.save_playlist(&tracks)?, 0);
        assert_eq!(db.known_likes()?.len(), 1);
        let items = db.items()?;
        assert_eq!(items[0].source(), "Playlist");
        assert_eq!(items[0].title, "One");
        assert_eq!(items[2].url, likes[0].url);
        assert_eq!(items[2].source(), "Playlist · Likes");
        let later =
            parse_likes(br#"{"id":"3","url":"https://soundcloud.com/a/three","title":"Three"}"#)?;
        assert_eq!(db.save(&later)?, 0);
        assert_eq!(db.known_likes()?.len(), 2);
        assert_eq!(db.items()?[1].url, later[0].url);
        assert!(parse_playlist(br#"{"id":"4","url":"https://example.org/a"}"#).is_err());
        Ok(())
    }

    #[test]
    fn first_sync_then_find_overlap_then_backfill() -> Result<()> {
        let mut calls = Vec::new();
        let mut read = |end: Option<usize>| -> Result<Vec<Link>> {
            calls.push(end);
            Ok((0..end.unwrap_or(125))
                .map(|n| Link {
                    meta: None,
                    url: format!("https://soundcloud.com/a/{n}"),
                    soundcloud_id: Some(format!("track:{n}")),
                    title: n.to_string(),
                })
                .collect())
        };
        let first = collect_likes(&HashSet::new(), LikeMode::Recent, 0, &mut read)?.0;
        assert_eq!(first.len(), 50);
        let known = HashSet::from(["track:67".to_string()]);
        assert_eq!(
            collect_likes(&known, LikeMode::Recent, 0, &mut read)?
                .0
                .len(),
            100
        );
        assert_eq!(
            collect_likes(&known, LikeMode::All, 0, &mut read)?.0.len(),
            125
        );
        assert_eq!(
            collect_likes(&known, LikeMode::Latest(100), 0, &mut read)?
                .0
                .len(),
            100
        );
        assert_eq!(
            collect_likes(&known, LikeMode::Latest(10), 0, &mut read)?
                .0
                .len(),
            10
        );
        assert_eq!(
            calls,
            [Some(50), Some(50), Some(100), None, Some(100), Some(10)]
        );
        Ok(())
    }

    #[test]
    fn older_likes_page_by_unsaved_id_and_stop_at_the_end() -> Result<()> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        let read = |end: Option<usize>| -> Result<Vec<Link>> {
            // The saved like 0 disappeared, 51 appeared twice and 1 is new.
            std::iter::once(51)
                .chain(1..=120)
                .take(end.unwrap())
                .map(|n| {
                    let mut link = Link::parse(&format!("https://soundcloud.com/a/{n}"))?;
                    link.soundcloud_id = Some(format!("track:{n}"));
                    link.title = n.to_string();
                    Ok(link)
                })
                .collect()
        };
        let mut known: HashSet<_> = std::iter::once(0)
            .chain(2..=50)
            .map(|n| format!("track:{n}"))
            .collect();
        let (page, exhausted) = collect_likes(&known, LikeMode::Older, 0, read)?;
        assert!(!exhausted);
        assert_eq!(page.last().unwrap().title, "99");
        db.save(&page)?;
        known.extend(db.known_likes()?);
        assert_eq!(known.len(), 100);

        let (page, exhausted) = collect_likes(&known, LikeMode::Older, 0, read)?;
        assert!(exhausted);
        assert_eq!(db.save(&page)?, 21);
        let items = db.items()?;
        assert_eq!(items[0].title, "51");
        assert_eq!(items.last().unwrap().title, "120");
        let (again, exhausted) = collect_likes(&db.known_likes()?, LikeMode::Older, 0, read)?;
        assert!(exhausted);
        assert_eq!(db.save(&again)?, 0);
        Ok(())
    }

    #[test]
    fn backfill_keeps_newest_first() -> Result<()> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        let likes = parse_likes(
            br#"{"id":"42","title":"New","url":"https://soundcloud.com/a/b"}
{"id":"41","title":"Older","url":"https://soundcloud.com/a/c"}"#,
        )?;
        db.save(&likes[..1])?;
        assert_eq!(db.save(&likes)?, 1);
        assert_eq!(db.save(&likes)?, 0);
        db.save(&likes[..1])?;
        let items = db.items()?;
        assert_eq!(items[0].title, "New");
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].title, "Older");
        Ok(())
    }

    #[test]
    fn shortcut_and_like_merge_across_restarts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("inbox.sqlite");
        fs::write(
            dir.path().join("a.txt"),
            "https://soundcloud.com/a/b?si=123&utm_source=share\n",
        )?;
        fs::write(dir.path().join("b.txt"), "https://soundcloud.com/a/b")?;
        fs::write(dir.path().join("bad.txt"), "file:///tmp/private")?;
        let (links, issues) = shortcuts(dir.path())?;
        assert_eq!(links.len(), 2);
        assert_eq!(issues.len(), 1);
        let mut db = Inbox::init(Connection::open(&path)?)?;
        assert_eq!(db.save(&links)?, 1);
        drop(db);
        let mut db = Inbox::init(Connection::open(&path)?)?;
        let likes =
            parse_likes(br#"{"id":"42","title":"Test","url":"https://soundcloud.com/a/b"}"#)?;
        assert_eq!(db.save(&likes)?, 0);
        assert_eq!(db.save(&links)?, 0);
        assert_eq!(db.items()?.len(), 1);
        let item = db.items()?.remove(0);
        assert_eq!(item.source(), "Both");
        assert_eq!(item.title, "Test");
        Ok(())
    }

    #[test]
    fn distinct_apple_tracks_on_same_album() -> Result<()> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        let entries = [
            Link::parse("https://music.apple.com/a?i=1")?,
            Link::parse("https://music.apple.com/a?i=2")?,
        ];
        assert_eq!(db.save(&entries)?, 2);
        assert_eq!(db.items()?[0].url, entries[0].url);
        Ok(())
    }

    #[test]
    fn malformed_batch_fails_before_import() {
        assert!(parse_likes(b"{}").is_err());
        assert!(Link::parse("javascript:alert(1)").is_err());
        assert!(Link::parse("https://password@example.com").is_err());
    }

    #[test]
    fn renamed_track_and_playlist_do_not_collide() -> Result<()> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        let batch = parse_likes(
            br#"{"id":"42","title":"Song","url":"https://soundcloud.com/a/b"}
{"id":"42","title":"Set","url":"https://soundcloud.com/a/sets/b"}"#,
        )?;
        assert_eq!(db.save(&batch)?, 2);
        let update =
            parse_likes(br#"{"id":"42","title":"Changed","url":"https://soundcloud.com/a/c"}"#)?;
        assert_eq!(db.save(&update)?, 0);
        assert_eq!(db.items()?[0].title, "Changed");
        Ok(())
    }
}
