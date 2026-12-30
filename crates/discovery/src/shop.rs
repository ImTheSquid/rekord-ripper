//! Reviewable, version-aware offers from Rekord Ripper's grouped JSON.
use crate::{
    discovery::{Offer, web},
    queue::{Request, norm},
    sources::plain,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::process::{Command, Stdio};
use url::Url;

pub const PREFERRED_FORMATS: [&str; 4] = ["FLAC", "WAV", "AIFF", "MP3-320"];

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Hit {
    pub backend: String,
    pub item_ref: String,
    pub url: String,
    pub kind: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub formats: Option<Vec<String>>,
    pub price: String,
    pub duration_secs: Option<i64>,
    pub match_score: u8,
    #[serde(default)]
    pub artist_original: bool,
}

#[derive(Deserialize)]
struct Outcome {
    groups: Vec<Group>,
}
#[derive(Deserialize)]
struct Group {
    offers: Vec<Hit>,
    backends: Vec<Backend>,
}
#[derive(Deserialize)]
struct Backend {
    backend: String,
    error: Option<String>,
}

pub fn length(s: i64) -> String {
    if s > 0 {
        format!("{}:{:02}", s / 60, s % 60)
    } else {
        "—".into()
    }
}

pub fn domain(raw: &str, suffix: &str) -> bool {
    Url::parse(raw).ok().is_some_and(|u| {
        u.host_str()
            .is_some_and(|h| h == suffix || h.ends_with(&format!(".{suffix}")))
    })
}

pub fn direct_sc(r: &Request) -> bool {
    domain(&r.item.url, "soundcloud.com")
        && !r.item.url.contains("/sets/")
        && r.meta.as_ref().is_none_or(|m| m.count == 0)
}

pub fn query(r: &Request) -> String {
    if let Some((credit, title)) = r.credited_track() {
        return plain(&format!("{credit} {}", title.trim_end_matches('.')));
    }
    original_query(r)
}

fn original_query(r: &Request) -> String {
    let mut q = plain(&r.label());
    if r.custom.is_none() {
        for end in [
            "[free dl]",
            "(free dl)",
            "[free download]",
            "(free download)",
            "free download",
            "free dl",
        ] {
            if q.trim_end().to_ascii_lowercase().ends_with(end) {
                q.truncate(q.trim_end().len() - end.len());
                break;
            }
        }
    }
    q.replace(['—', '–'], " ")
        .split_whitespace()
        .filter(|s| *s != "-")
        .collect::<Vec<_>>()
        .join(" ")
}

impl Hit {
    pub fn format(&self) -> &str {
        self.formats
            .as_deref()
            .and_then(|f| f.first())
            .map_or("", String::as_str)
    }
    fn quality(&self) -> usize {
        PREFERRED_FORMATS
            .iter()
            .position(|&fmt| fmt == self.format())
            .unwrap_or(PREFERRED_FORMATS.len())
    }
    fn valid(&self) -> bool {
        !self.title.trim().is_empty()
            && match self.backend.as_str() {
                "bandcamp" => {
                    web(&self.url).is_some() && matches!(self.kind.as_str(), "track" | "album")
                }
                "soulseek" => {
                    self.kind == "track"
                        && PREFERRED_FORMATS.contains(&self.format())
                        && self.item_ref.starts_with("soulseek:")
                        && !self.item_ref.contains('\0')
                }
                "soundcloud" => {
                    self.kind == "track"
                        && self
                            .item_ref
                            .strip_prefix("soundcloud:track/")
                            .is_some_and(|id| id.parse::<u64>().is_ok())
                }
                _ => false,
            }
    }
    pub fn mismatch(&self, seconds: i64) -> bool {
        seconds > 0
            && self.kind != "album"
            && self
                .duration_secs
                .is_some_and(|s| s > 0 && s.abs_diff(seconds) > 4)
    }
    pub fn name(&self) -> String {
        if self.artist.is_empty() {
            plain(&self.title)
        } else {
            plain(&format!("{} — {}", self.artist, self.title))
        }
    }
    pub fn details(&self) -> String {
        let mut parts = vec![self.name()];
        if let Some(album) = &self.album
            && !album.is_empty()
        {
            parts.push(plain(album))
        }
        if let Some(s) = self.duration_secs
            && s > 0
        {
            parts.push(length(s))
        }
        if self.backend == "bandcamp" {
            parts.push(plain(&self.price))
        }
        parts.join("  ·  ")
    }
}

fn group(bytes: &[u8]) -> Result<Group> {
    let mut groups = serde_json::from_slice::<Outcome>(bytes)?.groups;
    ensure!(groups.len() == 1, "Expected one result group");
    Ok(groups.pop().unwrap())
}

fn rank(group: Group, q: &str, seconds: i64) -> Offer {
    let Group {
        mut offers,
        backends,
    } = group;
    let warning = backends
        .iter()
        .filter(|b| b.error.is_some())
        .map(|b| format!("{} unavailable", plain(&b.backend)))
        .collect::<Vec<_>>()
        .join(", ");
    let backend_errors = backends
        .iter()
        .filter_map(|b| {
            let err = plain(b.error.as_deref()?);
            let err = err.trim();
            if err.is_empty() {
                None
            } else {
                Some(err.to_owned())
            }
        })
        .collect::<Vec<_>>();
    let key = norm(q);
    let mut seen = std::collections::HashSet::new();
    offers.retain(|h| {
        h.valid()
            && seen.insert(if h.backend == "bandcamp" {
                h.url.clone()
            } else {
                h.item_ref.clone()
            })
    });
    offers.sort_by_key(|h| {
        let exact = norm(&h.name()) == key || norm(&h.title) == key;
        let provider = match h.backend.as_str() {
            "soundcloud" if h.artist_original => 0,
            "bandcamp" => 1,
            "soulseek" => 2,
            _ => 3,
        };
        (
            provider,
            h.mismatch(seconds),
            !exact,
            if provider == 2 { h.quality() } else { 0 },
            std::cmp::Reverse(h.match_score),
        )
    });
    let mut counts = [0; 3];
    offers.retain(|h| {
        let i = match h.backend.as_str() {
            "bandcamp" => 0,
            "soulseek" => 1,
            _ => 2,
        };
        counts[i] += 1;
        counts[i] <= [8, 16, 4][i]
    });
    let url = offers
        .iter()
        .find(|h| h.backend == "bandcamp")
        .map(|h| h.url.clone());
    let text = ["Bandcamp", "Soulseek", "SoundCloud"]
        .iter()
        .filter_map(|b| {
            let n = offers
                .iter()
                .filter(|h| h.backend == b.to_ascii_lowercase())
                .count();
            (n > 0).then(|| format!("{n} {b}"))
        })
        .collect::<Vec<_>>()
        .join(" · ");
    Offer {
        url,
        hits: offers,
        query: Some(q.into()),
        warning,
        backend_errors,
        text: if text.is_empty() {
            "No ranked offers · Enter for alternatives".into()
        } else {
            text
        },
    }
}

fn run_shop(mut cmd: Command, query: &str) -> Result<Group> {
    let out = cmd
        .args(["--limit", "24", "--enrich", "3", "--", query])
        .stdin(Stdio::null())
        .output()?;
    group(&out.stdout).context("Could not read shop results · check rekord-ripper backends")
}

pub fn search(r: &Request) -> Result<Offer> {
    let q = query(r);
    let original = original_query(r);
    let mut cmd = crate::cli();
    cmd.args([
        "shop",
        "--json",
        "--backend",
        "bandcamp",
        "--backend",
        "soulseek",
    ]);
    if !direct_sc(r) && r.meta.as_ref().is_none_or(|m| m.count == 0) {
        cmd.args(["--backend", "soundcloud"]);
    }
    let mut results = run_shop(cmd, &original)?;
    if original != q
        && !results
            .offers
            .iter()
            .any(|h| h.backend == "bandcamp" && h.valid())
    {
        // Retry only the missing store. Keep the other backends' original results.
        let mut retry = crate::cli();
        retry.args(["shop", "--json", "--backend", "bandcamp"]);
        results.backends.retain(|b| b.backend != "bandcamp");
        match run_shop(retry, &q) {
            Ok(extra) => {
                results
                    .offers
                    .extend(extra.offers.into_iter().filter(|h| h.backend == "bandcamp"));
                results.backends.extend(extra.backends);
            }
            Err(e) => results.backends.push(Backend {
                backend: "bandcamp".into(),
                error: Some(e.to_string()),
            }),
        }
    }
    Ok(rank(results, &q, r.meta.as_ref().map_or(0, |m| m.seconds)))
}

/// Search Soulseek directly with an alternate user-supplied query.
pub fn search_soulseek(query: &str, seconds: i64) -> Result<Offer> {
    let clean = plain(query);
    let clean = clean.trim();
    ensure!(!clean.is_empty(), "Enter a Soulseek search query.");
    let mut cmd = crate::cli();
    cmd.args(["shop", "--json", "--backend", "soulseek"]);
    let results = run_shop(cmd, clean)?;
    Ok(rank(results, clean, seconds))
}

pub fn store_search(base: &str, key: &str, q: &str) -> String {
    let mut url = Url::parse(base).expect("static store search URL");
    url.query_pairs_mut().append_pair(key, q);
    url.to_string()
}

fn release_link(track: &Url, html: &str) -> Result<String> {
    let re = regex::Regex::new(
        r#"(?i)(?:id="buyAlbumLink"[^>]*href="(/album/[\w-]+)"|href="(/album/[\w-]+)"[^>]*>\s*<span class="fromAlbum")"#,
    )?;
    let c = re
        .captures(html)
        .context("No linked release found · open the track to check")?;
    Ok(track
        .join(c.get(1).or_else(|| c.get(2)).unwrap().as_str())?
        .to_string())
}

pub fn album(raw: &str) -> Result<String> {
    let (u, html) = crate::bandcamp::track_page(raw)?;
    release_link(&u, &html)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn version_then_quality_and_partial_failures() -> Result<()> {
        let hit = |title: &str, fmt: &str, len: i64| {
            json!({
                "kind":"track","artist":"Artist","backend":"soulseek","duration_secs":len,
                "title":title,"item_ref":format!("soulseek:123:0:user:{title}.{fmt}"),"formats":[fmt]
            })
        };
        let json = json!({"groups":[{
            "offers":[hit("Title (edit)","FLAC",151),hit("Title","MP3-320",180),
                hit("Title","MP3-256",180),hit("Title","AIFF",180),hit("Title","WAV",180),hit("Title","FLAC",180),
                hit("Title","FLAC",180),hit("Title","MP3-V0",180),
                {"backend":"bandcamp","kind":"track","title":"Title","artist":"Artist","url":"https://artist.bandcamp.com/track/title","formats":null,"price":"2 EUR"},
                {"backend":"bandcamp","kind":"track","title":"No","url":"file:///etc/passwd"},
                {"backend":"soundcloud","kind":"track","title":"No","item_ref":"other:foo"}],
            "backends":[{"backend":"soundcloud","error":"timeout"}]
        }]});
        let o = rank(group(&serde_json::to_vec(&json)?)?, "Artist Title", 180);
        assert_eq!(
            o.url.as_deref(),
            Some("https://artist.bandcamp.com/track/title")
        );
        assert_eq!(
            o.hits.iter().map(Hit::format).collect::<Vec<_>>(),
            ["", "FLAC", "WAV", "AIFF", "MP3-320", "FLAC"]
        );
        assert!(o.hits.last().unwrap().mismatch(180));
        assert_eq!(o.warning, "soundcloud unavailable");
        Ok(())
    }

    #[test]
    fn album_uses_only_a_related_link_on_the_same_store() -> Result<()> {
        let url = Url::parse("https://music.bandcamp.com/track/test")?;
        for html in [
            r#"<a id="buyAlbumLink" href="/album/my-ep">"#,
            r#"<a href="/album/my-ep"><span class="fromAlbum">My EP</span>"#,
        ] {
            assert_eq!(
                release_link(&url, html)?,
                "https://music.bandcamp.com/album/my-ep"
            );
        }
        assert!(release_link(&url, r#"<a href="/album/recommended">Other</a>"#).is_err());
        assert!(
            release_link(
                &url,
                r#"<a id="buyAlbumLink" href="//other.example/album/bad">"#
            )
            .is_err()
        );
        assert!(!domain("https://wrongbandcamp.com/track/a", "bandcamp.com"));
        Ok(())
    }

    #[test]
    fn old_cache_decodes_and_store_queries_are_escaped() -> Result<()> {
        let o: Offer = serde_json::from_str(r#"{"url":null,"text":"No offer"}"#)?;
        assert_eq!(o.query, None);
        let url = store_search("https://www.amazon.com/s?i=digital-music", "k", "A+B & Me");
        assert_eq!(
            url,
            "https://www.amazon.com/s?i=digital-music&k=A%2BB+%26+Me"
        );
        Ok(())
    }
}
