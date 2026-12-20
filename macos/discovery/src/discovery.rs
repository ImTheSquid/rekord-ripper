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
        count: r["track_count"].as_u64().unwrap_or(0) as usize,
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
        "Enter a search title with e"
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
        "No Bandcamp credit · press e to enter artist and title"
    );
    Ok(meta)
}

fn extract(raw: &str, sc: bool, store: bool) -> Result<Meta> {
    let pages = tempfile::tempdir()?;
    let mut cmd = rekord_ripper::media_command("yt-dlp");
    if sc {
        cmd.arg("--write-pages").current_dir(pages.path());
    }
    let result = cmd
        .args([
            "--ignore-config",
            "--no-cache-dir",
            "--dump-single-json",
            "--skip-download",
            "--flat-playlist",
            "--no-playlist",
            "--retries",
            "1",
            "--socket-timeout",
            "10",
            "--",
            raw,
        ])
        .output()?;
    ensure!(
        result.status.success(),
        "Could not read metadata. Press e to enter a title"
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
        count: v["entries"].as_array().map_or(0, Vec::len),
        buy: if store { web(raw) } else { None },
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
    }
}
