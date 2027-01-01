//! Pick tracks out of the library with the filter language.

use anyhow::{Result, bail};

use crate::db::MasterDb;
use crate::library::load_rows;
use crate::query::Query;

/// One matched track, with the little the callers need.
pub struct Hit {
    pub id: String,
    pub title: String,
    pub artist: String,
}

/// Track ids matching `query`, in library order.
///
/// Refuses an unbounded result rather than trimming to `max` quietly. Every
/// track here becomes a fan-out across every backend, so the difference between
/// 25 and 2500 is the difference between a minute and a rate limit — that is a
/// decision to hand back, not to make silently.
pub fn hits(db: &MasterDb, query: &str, max: usize) -> Result<Vec<Hit>> {
    let parsed = Query::parse(query);
    if parsed.is_empty() {
        bail!("--match needs a query that actually filters something");
    }

    let rows = load_rows(db)?;
    let matched: Vec<Hit> = rows
        .iter()
        .filter(|r| parsed.matches(r.fields()))
        .map(|r| Hit {
            id: r.id.clone(),
            title: r.title.clone(),
            artist: r.artist.clone(),
        })
        .collect();

    if matched.is_empty() {
        bail!("--match {query:?} matched no tracks");
    }
    if matched.len() > max {
        bail!(
            "--match {query:?} matched {} tracks (max {max}); narrow query or raise --match-max",
            matched.len()
        );
    }
    Ok(matched)
}

/// The tracks `query` names: listed track IDs when every word is one,
/// otherwise every match of the filter. With `within`, only those tracks are
/// searched, and the result keeps their order.
pub fn pick(db: &MasterDb, query: &str, within: Option<&[String]>) -> Result<Vec<Hit>> {
    let rows = load_rows(db)?;
    let words: Vec<&str> = query.split_whitespace().collect();
    if words.is_empty() {
        bail!("provide a search query or track IDs");
    }
    let hit = |r: &crate::library::TrackRow| Hit {
        id: r.id.clone(),
        title: r.title.clone(),
        artist: r.artist.clone(),
    };
    let by_id: std::collections::HashMap<&str, &crate::library::TrackRow> =
        rows.iter().map(|r| (r.id.as_str(), r)).collect();
    let pool: Vec<&crate::library::TrackRow> = match within {
        Some(ids) => ids
            .iter()
            .filter_map(|id| by_id.get(id.as_str()).copied())
            .collect(),
        None => rows.iter().collect(),
    };

    if words.iter().all(|w| w.bytes().all(|b| b.is_ascii_digit())) {
        let mut out = Vec::new();
        for w in words {
            match pool.iter().find(|r| r.id == w) {
                Some(r) => out.push(hit(r)),
                None if within.is_some() => bail!("track {w} is not in that playlist"),
                None => bail!("no track has ID {w}"),
            }
        }
        return Ok(out);
    }

    let parsed = Query::parse(query);
    if parsed.is_empty() {
        bail!("{query:?} does not filter anything");
    }
    let matched: Vec<Hit> = pool
        .into_iter()
        .filter(|r| parsed.matches(r.fields()))
        .map(hit)
        .collect();
    if matched.is_empty() {
        bail!("{query:?} matched no tracks");
    }
    Ok(matched)
}
