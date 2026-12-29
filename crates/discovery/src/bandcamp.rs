//! Read public release credits rather than inferring the artist from the
//! storefront. A label can host releases by many different artists.
use crate::{
    discovery::{Meta, web},
    sources::plain,
};
use anyhow::{Context, Result, ensure};
use regex::Regex;
use rekord_ripper::acquire::http;
use serde_json::Value;
use std::{
    collections::HashMap,
    io::Read,
    sync::{Once, OnceLock},
    time::Duration,
};
use ureq::Agent;
use url::Url;

pub fn release_url(raw: &str) -> Option<Url> {
    let mut u = Url::parse(&web(raw)?).ok()?;
    let host = u.host_str()?;
    if !(host == "bandcamp.com" || host.ends_with(".bandcamp.com")) || u.port().is_some() {
        return None;
    }
    let mut segments = u.path_segments()?;
    if !matches!(segments.next(), Some("album" | "track")) || segments.next()?.is_empty() {
        return None;
    }
    u.set_scheme("https").ok()?;
    u.set_query(None);
    u.set_fragment(None);
    Some(u)
}

fn fetch_bounded(url: &str, timeout_secs: u64, max_bytes: usize) -> Result<String> {
    let agent: Agent = Agent::config_builder()
        .max_redirects(5)
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .user_agent(http::USER_AGENT)
        .build()
        .into();
    let resp = agent
        .get(url)
        .call()
        .context("Bandcamp unavailable · try opening the track")?;
    let mut buf = Vec::new();
    resp.into_body()
        .into_reader()
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .context("Bandcamp unavailable · try opening the track")?;
    ensure!(buf.len() <= max_bytes, "Response exceeded size limit");
    Ok(String::from_utf8(buf)?)
}

fn page(url: &Url) -> Result<String> {
    fetch_bounded(url.as_str(), 10, 5_000_000)
}

pub fn track_page(raw: &str) -> Result<(Url, String)> {
    let url = release_url(raw)
        .filter(|u| u.path().starts_with("/track/"))
        .context("Choose a Bandcamp track")?;
    let html = page(&url)?;
    Ok((url, html))
}

fn name(entity: &Value) -> String {
    plain(entity["name"].as_str().unwrap_or_default())
        .trim()
        .to_owned()
}

fn credit(artist: &Value) -> String {
    match artist {
        Value::Array(artists) => artists
            .iter()
            .map(name)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
        _ => name(artist),
    }
}

fn duration(value: &str) -> Option<i64> {
    // Bandcamp uses P00H05M26S as well as the ISO PT5M26S form.
    let pattern = Regex::new(r"^PT?(?:(\d+)H)?(?:(\d+)M)?(?:(\d+(?:\.\d+)?)S)?$").ok()?;
    let parts = pattern.captures(value)?;
    let part = |i| {
        parts
            .get(i)
            .map_or(Some(0.), |v| v.as_str().parse::<f64>().ok())
    };
    Some((part(1)? * 3600. + part(2)? * 60. + part(3)?).ceil() as i64)
}

fn track_count(v: &Value) -> usize {
    [&v["numTracks"], &v["track"]["numberOfItems"]]
        .into_iter()
        .find_map(|n| {
            n.as_u64()
                .or_else(|| n.as_str()?.parse().ok())
                .filter(|&n| n > 0)
        })
        .map_or_else(
            || v["track"]["itemListElement"].as_array().map_or(0, Vec::len),
            |n| n as usize,
        )
}

fn parse(html: &str, album: bool, raw: &str) -> Option<Meta> {
    let scripts = Regex::new(
        r#"(?is)<script\b[^>]*\s+type\s*=\s*["']application/ld\+json["'][^>]*>(.*?)</script\s*>"#,
    )
    .ok()?;
    let expected = if album {
        "MusicAlbum"
    } else {
        "MusicRecording"
    };
    for script in scripts.captures_iter(html) {
        let Ok(data) = serde_json::from_str::<Value>(script[1].trim()) else {
            continue;
        };
        let entities = data
            .as_array()
            .or_else(|| data["@graph"].as_array())
            .map_or(std::slice::from_ref(&data), Vec::as_slice);
        for entity in entities {
            if entity["@type"] != expected {
                continue;
            }
            let title = name(entity);
            let artist = credit(&entity["byArtist"]);
            if title.is_empty() || artist.is_empty() {
                continue;
            }
            let count = if album { track_count(entity) } else { 0 };
            let seconds = if album {
                0
            } else {
                entity["duration"]
                    .as_str()
                    .and_then(duration)
                    .unwrap_or_default()
            };
            return Some(Meta {
                title,
                artist,
                count,
                seconds,
                buy: web(raw),
                ..Default::default()
            });
        }
    }
    None
}

pub fn metadata(raw: &str) -> Option<Meta> {
    let url = release_url(raw)?;
    parse(&page(&url).ok()?, url.path().starts_with("/album/"), raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    const ALBUM: &str = "https://label.bandcamp.com/album/shortcircuit?from=fan";

    #[test]
    fn credit_is_the_artist_even_when_a_label_hosts_the_album() {
        let html = r#"<script type="application/ld+json">malformed</script>
        <script type="application/ld+json">
          {"@type":"MusicAlbum","name":"Shortcircuit","byArtist":{"name":"Kelbin"},
           "publisher":{"name":"Label"},"numTracks":2}
        </script>"#;
        let meta = parse(html, true, ALBUM).unwrap();
        assert_eq!(meta.artist, "Kelbin");
        assert_eq!(meta.title, "Shortcircuit");
        assert_eq!(meta.count, 2);
        assert_eq!(meta.buy.as_deref(), Some(ALBUM));
        assert_eq!(
            release_url(ALBUM).unwrap().as_str(),
            "https://label.bandcamp.com/album/shortcircuit"
        );
    }

    #[test]
    fn track_keeps_credits_and_runtime() {
        let html = r#"<script data-x='1' type='application/ld+json'>{"@graph":[
          {"@type":"MusicAlbum","name":"Other","byArtist":{"name":"Label"}},
          {"@type":"MusicRecording","name":"Club Mix","byArtist":[{"name":"One"},{"name":"Two"}],"duration":"P00H05M26S"}
        ]}</script>"#;
        let track = parse(html, false, "https://label.bandcamp.com/track/club-mix").unwrap();
        assert_eq!(track.artist, "One, Two");
        assert_eq!(track.title, "Club Mix");
        assert_eq!((track.seconds, track.count), (326, 0));
        assert_eq!(duration("PT15M0.1S"), Some(901));
    }

    #[test]
    fn no_credit_or_wrong_store_does_not_guess() {
        let html = r#"<script type="application/ld+json">{"@type":"MusicAlbum","name":"Album","publisher":{"name":"Label"}}</script>"#;
        assert!(parse(html, true, ALBUM).is_none());
        for raw in [
            "https://evilbandcamp.com/album/x",
            "https://example.org/track/x",
            "https://bandcamp.com/search",
            "file:///album/abc",
        ] {
            assert!(release_url(raw).is_none());
        }
        assert_eq!(
            track_count(&serde_json::json!({"track":{"numberOfItems":"3"}})),
            3
        );
    }
}

// Only the digital product at this exact release URL can set the cart amount.
// Physical editions and related albums can have their own offers on the same page.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Release {
    pub title: String,
    pub artist: String,
    pub count: usize,
    pub album: Option<String>,
    pub tracks: Vec<String>,
    #[serde(default)]
    pub singles: Vec<(String, String)>,
    #[serde(default)]
    pub dollar: Option<u64>,
    pub currency: String,
    pub cents: Option<u64>,
    #[serde(default)]
    pub nyp: bool,
}

pub fn canonical(raw: &str) -> Option<String> {
    let u = release_url(raw)?;
    let slug = u.path().trim_end_matches('/').split('/').next_back()?;
    if u.path().trim_end_matches('/').matches('/').count() != 2 || slug.is_empty() {
        return None;
    }
    Some(u.as_str().trim_end_matches('/').to_owned())
}

pub fn amount(raw: &str) -> Option<u64> {
    let (whole, part) = raw.trim().split_once('.').unwrap_or((raw.trim(), ""));
    if whole.is_empty()
        || part.len() > 2
        || !whole
            .bytes()
            .chain(part.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    format!("{whole}{part:0<2}")
        .parse()
        .ok()
        .filter(|n| *n <= 99_999_999)
}

pub fn quote(raw: &str) -> Result<Release> {
    let url = release_url(raw).context("Invalid Bandcamp link")?;
    let mut r = parse_quote(&page(&url)?, raw)?;
    if r.cents == Some(0) && r.nyp {
        r.dollar = one_dollar(&r.currency)
    }
    Ok(r)
}

/// ECB rates are quoted in units of each currency per euro. Share the
/// unrounded values between the batch estimate and name-your-price defaults.
#[derive(Default)]
pub struct Rates(HashMap<String, f64>);
static RATES: OnceLock<Rates> = OnceLock::new();

impl Rates {
    pub(crate) fn parse(xml: &str) -> Self {
        let re = Regex::new(r#"currency=["']([A-Z]{3})["']\s+rate=["']([0-9.]+)["']"#).unwrap();
        let mut rates = HashMap::from([("EUR".into(), 1.0)]);
        for row in re.captures_iter(xml) {
            if let Ok(n) = row[2].parse::<f64>()
                && n.is_finite()
                && n > 0.0
            {
                rates.insert(row[1].to_string(), n);
            }
        }
        Self(rates)
    }
    fn load() -> &'static Self {
        RATES.get_or_init(|| {
            match fetch_bounded(
                "https://www.ecb.europa.eu/stats/eurofxref/eurofxref-daily.xml",
                6,
                50_000,
            ) {
                Ok(xml) => Self::parse(&xml),
                Err(_) => Self::default(),
            }
        })
    }
    /// Never wait for the network on the terminal drawing thread.
    pub fn for_display() -> Option<&'static Self> {
        static START: Once = Once::new();
        if RATES.get().is_none() {
            START.call_once(|| {
                std::thread::spawn(Self::load);
            });
        }
        RATES.get()
    }
    pub fn per_usd(&self, currency: &str) -> Option<f64> {
        Some(self.0.get(currency)? / self.0.get("USD")?)
    }
}
fn one_dollar(cur: &str) -> Option<u64> {
    if cur == "USD" {
        return Some(100);
    }
    let n = Rates::load().per_usd(cur)?;
    Some(if cur == "JPY" {
        n.round() as u64 * 100
    } else {
        (n * 100.).round() as u64
    })
}
fn parse_quote(html: &str, raw: &str) -> Result<Release> {
    let url = canonical(raw).context("Not a release")?;
    let re = Regex::new(
        r#"(?is)<script\b[^>]*\s+type\s*=\s*["']application/ld\+json["'][^>]*>(.*?)</script\s*>"#,
    )?;
    for script in re.captures_iter(html) {
        let Ok(data) = serde_json::from_str::<Value>(script[1].trim()) else {
            continue;
        };
        for d in data
            .as_array()
            .or_else(|| data["@graph"].as_array())
            .map_or(std::slice::from_ref(&data), Vec::as_slice)
        {
            let link = |v: &Value| canonical(v["@id"].as_str()?);
            if link(d).as_ref() != Some(&url) {
                continue;
            }
            let album = d["@type"] == "MusicAlbum";
            if !album && d["@type"] != "MusicRecording" {
                continue;
            }
            let root = if album { d } else { &d["inAlbum"] };
            let mut info = Release {
                title: name(d),
                nyp: html.contains("name your price</span>"),
                artist: credit(&d["byArtist"]),
                count: if album { track_count(d) } else { 0 },
                album: link(root).filter(|u| {
                    !album
                        && u.contains("/album/")
                        && Url::parse(u).ok().map(|u| u.origin())
                            == Url::parse(&url).ok().map(|u| u.origin())
                }),
                singles: d["track"]["itemListElement"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|i| Some((name(&i["item"]), link(&i["item"])?)))
                    .collect(),
                tracks: d["track"]["itemListElement"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|i| link(&i["item"]))
                    .collect(),
                ..Default::default()
            };
            for product in root["albumRelease"].as_array().into_iter().flatten() {
                if product["@id"].as_str().is_none_or(|s| s.contains('#'))
                    || link(product).as_ref() != Some(&url)
                    || product["musicReleaseFormat"] != "DigitalFormat"
                {
                    continue;
                }
                let offer = &product["offers"];
                if offer["availability"]
                    .as_str()
                    .is_some_and(|s| s.ends_with("OutOfStock"))
                {
                    continue;
                }
                let currency = offer["priceCurrency"].as_str().unwrap_or_default();
                if currency.len() == 3 && currency.bytes().all(|b| b.is_ascii_uppercase()) {
                    info.currency = currency.into();
                    let price = &offer["price"];
                    info.cents = amount(price.as_str().unwrap_or(&price.to_string()));
                    break;
                }
            }
            return Ok(info);
        }
    }
    anyhow::bail!("No matching release data")
}

#[cfg(test)]
mod prices {
    use super::*;
    #[test]
    fn matching_digital_price_and_parent_only() -> Result<()> {
        let html = r#"<script type="application/ld+json">{"@type":"MusicRecording","@id":"https://a.bandcamp.com/track/x","name":"X","inAlbum":{"@id":"https://a.bandcamp.com/album/y","albumRelease":[{"@id":"https://a.bandcamp.com/album/y","musicReleaseFormat":"DigitalFormat","offers":{"price":10,"priceCurrency":"EUR"}},{"@id":"https://a.bandcamp.com/track/x","musicReleaseFormat":"DigitalFormat","offers":{"price":1.29,"priceCurrency":"USD"}},{"@id":"https://a.bandcamp.com/track/x#b999","musicReleaseFormat":"DigitalFormat","offers":{"price":45,"priceCurrency":"GBP"}}]}}</script>"#;
        let r = parse_quote(html, "https://a.bandcamp.com/track/x?foo=1")?;
        assert_eq!(r.cents, Some(129));
        assert_eq!(r.currency, "USD");
        assert_eq!(r.album.as_deref(), Some("https://a.bandcamp.com/album/y"));
        assert_eq!(amount("2.5"), Some(250));
        assert_eq!(amount("-1"), None);
        assert_eq!(amount("2.999"), None);
        Ok(())
    }
}
