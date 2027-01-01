//! Enrich discoveries independently of the local library and terminal.
use crate::{
    inbox::{Inbox, Link},
    sources::plain,
};
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, fs, path::Path};
use url::Url;

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    pub title: String,
    pub artist: String,
    pub uploader: String,
    pub seconds: i64,
    pub buy: Option<String>,
    pub count: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sc_free_download: bool,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct Offer {
    pub url: Option<String>,
    pub text: String,
    #[serde(default)]
    pub hits: Vec<crate::shop::Hit>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub warning: String,
    #[serde(default)]
    pub backend_errors: Vec<String>,
}

impl Offer {
    pub fn warning_summary(&self) -> Option<String> {
        if !self.backend_errors.is_empty() {
            Some(self.backend_errors.join(" · "))
        } else if !self.warning.trim().is_empty() {
            Some(self.warning.trim().to_owned())
        } else {
            None
        }
    }
}

fn field(v: &Value, k: &str) -> String {
    plain(v[k].as_str().unwrap_or_default()).trim().to_owned()
}

pub fn web(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    (matches!(url.scheme(), "https" | "http")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.to_string())
}

fn soundcloud(r: &Value) -> Meta {
    let uploader = field(&r["user"], "username");
    let artist = field(&r["publisher_metadata"], "artist");
    let count = r["track_count"].as_u64().unwrap_or(0) as usize;
    let sc_free_download = count == 0
        && r["downloadable"].as_bool() == Some(true)
        && r["has_downloads_left"].as_bool() != Some(false);
    Meta {
        title: field(r, "title"),
        artist: if artist.is_empty() {
            uploader.clone()
        } else {
            artist
        },
        uploader,
        seconds: r["full_duration"]
            .as_u64()
            .or_else(|| r["duration"].as_u64())
            .unwrap_or(0)
            .div_ceil(1000) as i64,
        buy: web(&field(r, "purchase_url")),
        count,
        sc_free_download,
    }
}

// The flat yt-dlp listing omits purchase_url and artist. Reuse the public
// response yt-dlp already fetched. The temporary pages never enter SQLite.
pub fn attach_pages(dir: &Path, links: &mut [Link]) -> Result<()> {
    let mut by_id = HashMap::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if !path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .contains("api-v2.soundcloud.com")
        {
            continue;
        }
        let Ok(v) = serde_json::from_reader::<_, Value>(fs::File::open(path)?) else {
            continue;
        };
        // Set pages contain tracks directly. ID-only entries need the usual metadata lookup.
        for track in v["tracks"].as_array().into_iter().flatten() {
            if let Some(id) = track["id"].as_u64()
                && track["title"].is_string()
            {
                by_id.insert(format!("track:{id}"), soundcloud(track));
            }
        }
        for e in v["collection"].as_array().into_iter().flatten() {
            for (k, prefix) in [("track", "track"), ("playlist", "set")] {
                if let Some(id) = e[k]["id"].as_u64() {
                    by_id.insert(format!("{prefix}:{id}"), soundcloud(&e[k]));
                }
            }
        }
    }
    for link in links {
        link.meta = link.soundcloud_id.as_ref().and_then(|k| by_id.remove(k));
        if let Some(meta) = &link.meta
            && !meta.title.is_empty()
        {
            link.title.clone_from(&meta.title);
        }
    }
    Ok(())
}

/// Extract the SoundCloud playlist title from the `api-v2.soundcloud.com`
/// response yt-dlp already dumped while reading the playlist.
pub fn playlist_title(dir: &Path) -> Option<String> {
    for entry in fs::read_dir(dir).ok()? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if !path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .contains("api-v2.soundcloud.com")
        {
            continue;
        }
        let Ok(v) = serde_json::from_reader::<_, Value>(fs::File::open(path).ok()?) else {
            continue;
        };
        if v["tracks"].is_array() {
            let title = field(&v, "title");
            if !title.is_empty() {
                return Some(title);
            }
        }
    }
    None
}

fn client_id_from_pages(dir: &Path) -> Option<String> {
    for entry in fs::read_dir(dir).ok()? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.contains("api-v2.soundcloud.com") {
            continue;
        }
        if let Some((_, rest)) = name.split_once("client_id=") {
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if id.len() >= 8 {
                return Some(id);
            }
        }
    }
    None
}

pub fn soundcloud_oauth_from_jar(path: &str) -> Option<String> {
    let expanded = rekord_ripper::paths::expand_tilde(path).ok()?;
    let raw = fs::read_to_string(expanded).ok()?;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = trimmed.split('\t').collect();
        if cols.len() >= 7
            && cols[0].trim_start_matches('.').ends_with("soundcloud.com")
            && cols[5] == "oauth_token"
            && !cols[6].is_empty()
        {
            return Some(cols[6].to_owned());
        }
    }
    None
}

fn apply_hydrated_tracks(links: &mut [Link], tracks: &[Value]) {
    let mut by_id = HashMap::new();
    for track in tracks {
        if let Some(id) = track["id"].as_u64()
            && track["title"].is_string()
        {
            let permalink = track["permalink_url"]
                .as_str()
                .and_then(|u| Link::parse(u).ok())
                .map(|l| l.url)
                .filter(|u| u.starts_with("https://soundcloud.com/"));
            by_id.insert(format!("track:{id}"), (soundcloud(track), permalink));
        }
    }
    for link in links {
        let Some(key) = link.soundcloud_id.as_deref() else {
            continue;
        };
        if let Some((meta, permalink)) = by_id.remove(key) {
            if let Some(url) = permalink {
                link.url = url;
            }
            if !meta.title.is_empty() {
                link.title.clone_from(&meta.title);
            }
            link.meta = Some(meta);
        }
    }
}

/// Hydrate ID-only SoundCloud playlist stubs in batches of 50 using the
/// `client_id` yt-dlp just used, so tracks have real titles, permalinks, and
/// metadata immediately after sync instead of crawling one-by-one.
pub fn hydrate_tracks(dir: &Path, links: &mut [Link], oauth_token: Option<&str>) -> Result<()> {
    let missing: Vec<String> = links
        .iter()
        .filter(|l| l.meta.is_none())
        .filter_map(|l| l.soundcloud_id.as_deref()?.strip_prefix("track:"))
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        .map(str::to_owned)
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let Some(client_id) = client_id_from_pages(dir) else {
        return Ok(());
    };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(15)))
        .user_agent(rekord_ripper::acquire::http::USER_AGENT)
        .build()
        .into();
    let mut fetched = Vec::new();
    for chunk in missing.chunks(50) {
        let ids = chunk.join(",");
        let url = format!("https://api-v2.soundcloud.com/tracks?ids={ids}&client_id={client_id}");
        let mut req = agent.get(&url);
        if let Some(token) = oauth_token {
            req = req.header("Authorization", &format!("OAuth {token}"));
        }
        let mut resp = req
            .call()
            .context("Failed to fetch SoundCloud playlist track metadata")?;
        let batch: Vec<Value> = resp
            .body_mut()
            .read_json()
            .context("Invalid SoundCloud track batch response")?;
        fetched.extend(batch);
    }
    apply_hydrated_tracks(links, &fetched);
    Ok(())
}

fn apple(url: &Url) -> Result<Meta> {
    let id = url
        .query_pairs()
        .find(|(k, _)| k == "i")
        .map(|(_, v)| v.into_owned())
        .or_else(|| url.path_segments()?.next_back().map(String::from))
        .context("No Apple Music ID")?;
    ensure!(
        !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()),
        "Invalid Apple Music ID"
    );
    let country = url
        .path_segments()
        .and_then(|mut p| p.next())
        .filter(|v| v.len() == 2 && v.bytes().all(|b| b.is_ascii_alphabetic()))
        .unwrap_or("us");
    let res = rekord_ripper::media_command("curl")
        .args([
            "-q",
            "-fsS",
            "--max-time",
            "12",
            &format!("https://itunes.apple.com/lookup?id={id}&country={country}"),
        ])
        .output()?;
    ensure!(res.status.success(), "Apple Music lookup failed");
    let v: Value = serde_json::from_slice(&res.stdout)?;
    let r = &v["results"][0];
    let t = field(r, "trackName");
    Ok(Meta {
        title: if t.is_empty() {
            field(r, "collectionName")
        } else {
            t
        },
        artist: field(r, "artistName"),
        seconds: r["trackTimeMillis"].as_u64().unwrap_or(0).div_ceil(1000) as i64,
        count: if r["trackId"].is_null() {
            r["trackCount"].as_u64().unwrap_or(0) as usize
        } else {
            0
        },
        ..Default::default()
    })
}

pub fn shared(raw: &str) -> Result<Meta> {
    let url = Url::parse(raw)?;
    let host = url.host_str().unwrap_or("");
    if host == "music.apple.com" {
        return apple(&url);
    }
    let provider = |d: &str| host == d || host.ends_with(&format!(".{d}"));
    let bc = provider("bandcamp.com");
    let sc = provider("soundcloud.com");
    ensure!(
        bc || sc || provider("youtube.com") || provider("youtu.be") || provider("beatport.com"),
        "Unsupported URL; edit search title"
    );
    if bc && let Some(mut meta) = crate::bandcamp::metadata(raw) {
        // Supplement missing timing or track count without replacing the credit.
        let album = url.path().starts_with("/album/");
        if ((album && meta.count == 0) || (!album && meta.seconds == 0))
            && let Ok(extra) = extract(raw, false, true)
        {
            if album {
                meta.count = extra.count;
            } else {
                meta.seconds = extra.seconds;
            }
        }
        return Ok(meta);
    }
    let meta = extract(raw, sc, bc || provider("beatport.com"))?;
    ensure!(
        crate::bandcamp::release_url(raw).is_none() || !meta.artist.is_empty(),
        "Missing Bandcamp credit; edit search title"
    );
    Ok(meta)
}

fn extract(raw: &str, sc: bool, store: bool) -> Result<Meta> {
    let pages = tempfile::tempdir()?;
    let cfg = rekord_ripper::config::Config::load(&rekord_ripper::paths::config_path(None)?)?;
    let base_args = [
        "--ignore-config",
        "--dump-single-json",
        "--skip-download",
        "--flat-playlist",
        "--no-playlist",
        "--retries",
        "1",
        "--socket-timeout",
        "10",
    ];
    let sc_client =
        sc.then(|| rekord_ripper::acquire::soundcloud::SoundCloud::from_config(&cfg.soundcloud));
    let mut cmd = if let Some(client) = &sc_client {
        let mut cmd = client.command(base_args)?;
        cmd.arg("--write-pages").current_dir(pages.path());
        cmd
    } else {
        let yt_dlp = if cfg.soundcloud.yt_dlp_path.trim().is_empty() {
            "yt-dlp"
        } else {
            cfg.soundcloud.yt_dlp_path.trim()
        };
        let mut cmd = rekord_ripper::media_command(yt_dlp);
        cmd.args(base_args);
        cmd
    };
    let result = cmd.args(["--", raw]).output()?;
    if let Some(client) = &sc_client {
        client.check_cookies(&result.stderr)?;
    }
    ensure!(
        result.status.success(),
        "Metadata lookup failed; edit search title"
    );
    let v: Value = serde_json::from_slice(&result.stdout)?;
    if sc {
        for entry in fs::read_dir(pages.path())? {
            let p = entry?.path();
            if !p.to_string_lossy().contains("api-v2.soundcloud.com") {
                continue;
            }
            if let Ok(r) = serde_json::from_reader::<_, Value>(fs::File::open(p)?)
                && r["id"].is_number()
                && r["id"].as_u64() == field(&v, "id").parse::<u64>().ok()
                && !r["title"].is_null()
            {
                return Ok(soundcloud(&r));
            }
        }
    }
    let track = field(&v, "track");
    let artist = field(&v, "artist");
    let uploader = field(&v, "uploader");
    let count = v["entries"].as_array().map_or(0, Vec::len);
    let sc_free_download = sc
        && count == 0
        && (v["formats"].as_array().is_some_and(|fs| {
            fs.iter()
                .any(|f| f["format_id"].as_str() == Some("download"))
        }) || (v["downloadable"].as_bool() == Some(true)
            && v["has_downloads_left"].as_bool() != Some(false)));
    Ok(Meta {
        title: if track.is_empty() {
            field(&v, "title")
        } else {
            track
        },
        artist: if artist.is_empty() {
            uploader.clone()
        } else {
            artist
        },
        uploader,
        seconds: v["duration"].as_f64().unwrap_or(0.).ceil() as i64,
        count,
        buy: if store { web(raw) } else { None },
        sc_free_download,
    })
}

pub fn store_offer(db: &Inbox, id: i64, offer: &Offer) -> Result<()> {
    db.0.execute(
        "INSERT INTO details(id,offer,checked) VALUES(?1,?2,unixepoch())
        ON CONFLICT(id) DO UPDATE SET offer=excluded.offer,checked=excluded.checked",
        params![id, serde_json::to_string(offer)?],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn primary_link_and_full_duration() {
        let m = soundcloud(
            &serde_json::json!({"purchase_url":"https://hypeddit.com/a","duration":30000,"full_duration":159900,"user":{"username":"DJ"}}),
        );
        assert_eq!(m.buy.as_deref(), Some("https://hypeddit.com/a"));
        assert_eq!(m.seconds, 160);
        assert_eq!(
            soundcloud(&serde_json::json!({"duration":900001})).seconds,
            901
        );
        assert!(web("file:///abc").is_none());

        assert!(
            soundcloud(&serde_json::json!({
                "downloadable": true,
                "has_downloads_left": true,
                "duration": 180000
            }))
            .sc_free_download
        );
        assert!(
            !soundcloud(&serde_json::json!({
                "downloadable": true,
                "has_downloads_left": false,
                "duration": 180000
            }))
            .sc_free_download
        );
        assert!(
            !soundcloud(&serde_json::json!({
                "downloadable": true,
                "has_downloads_left": true,
                "track_count": 4
            }))
            .sc_free_download
        );
    }

    #[test]
    fn hydrates_soundcloud_playlist_stubs_from_batch_response() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(
            dir.path().join(
                "user_sets_mix_https_-_api-v2.soundcloud.com_resolveurl=foo_client_id=AbCdEf123456.dump",
            ),
            "{}",
        )?;
        assert_eq!(
            client_id_from_pages(dir.path()).as_deref(),
            Some("AbCdEf123456")
        );
        let jar = dir.path().join("cookies.txt");
        fs::write(
            &jar,
            "# Netscape HTTP Cookie File\n.soundcloud.com\tTRUE\t/\tTRUE\t0\toauth_token\t2-123-abc\n",
        )?;
        assert_eq!(
            soundcloud_oauth_from_jar(jar.to_str().unwrap()).as_deref(),
            Some("2-123-abc")
        );
        let mut links = vec![Link {
            url: "https://api-v2.soundcloud.com/tracks/2014930707".into(),
            title: "SoundCloud track 2014930707".into(),
            soundcloud_id: Some("track:2014930707".into()),
            meta: None,
        }];
        apply_hydrated_tracks(
            &mut links,
            &[serde_json::json!({
                "id": 2014930707_u64,
                "title": "Knoir - ???",
                "permalink_url": "https://soundcloud.com/jumpupsupplier/knoir",
                "full_duration": 180000,
                "user": {"username": "Jump Up Supplier"}
            })],
        );
        assert_eq!(links[0].url, "https://soundcloud.com/jumpupsupplier/knoir");
        assert_eq!(links[0].title, "Knoir - ???");
        let meta = links[0].meta.as_ref().unwrap();
        assert_eq!(meta.artist, "Jump Up Supplier");
        assert_eq!(meta.seconds, 180);

        fs::write(
            dir.path()
                .join("set_https_-_api-v2.soundcloud.com_playlists_1.dump"),
            r#"{"title":"Late Night Finds","tracks":[]}"#,
        )?;
        assert_eq!(
            playlist_title(dir.path()).as_deref(),
            Some("Late Night Finds")
        );
        Ok(())
    }
}
