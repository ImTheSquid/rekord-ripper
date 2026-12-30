use crate::{
    discovery::{self, Offer},
    inbox::Inbox,
    queue::{self, Group},
    shop, sources,
};
use anyhow::Result;
use rusqlite::params;
use std::{
    path::Path,
    sync::atomic::{AtomicI64, Ordering},
};

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn ingest(db: &mut Inbox, dir: &Path) -> Result<usize> {
    let (links, issues) = sources::shortcuts(dir)?;
    let n = db.save(&links)?;
    if let Some(issue) = issues.first() {
        anyhow::bail!("Shortcuts: {issue}")
    }
    Ok(n)
}

// An old flat Bandcamp album listing can have a title and no artist.
fn missing_credit(r: &queue::Request) -> bool {
    r.meta.as_ref().is_some_and(|m| m.artist.trim().is_empty())
        && crate::bandcamp::release_url(&r.item.url).is_some()
}

fn needs_metadata(r: &queue::Request, now: i64) -> bool {
    if r.custom.is_some() {
        return false;
    }
    if r.meta.is_none() {
        return r.checked <= now - 3600;
    }
    // Retry the old title-only cache immediately. Failed metadata attempts
    // have no query, so they use the regular one-hour retry interval.
    missing_credit(r)
        && (r.checked <= now - 3600 || r.offer.as_ref().is_some_and(|o| o.query.is_some()))
}

// Keep one search in flight. A selected or retried item gets the next turn.
pub(crate) fn next_lookup(db: &Inbox, priority: &AtomicI64) -> Result<Option<String>> {
    let now = chrono::Utc::now().timestamp();
    let rows = queue::snapshot(db)?;
    let mut outstanding = rows
        .iter()
        .filter(|r| r.group == Group::Need && r.hint.is_none())
        .filter_map(|r| r.request.as_ref())
        .collect::<Vec<_>>();
    let first = priority.swap(0, Ordering::Relaxed);
    outstanding.sort_by_key(|r| r.item.id != first);
    for &r in &outstanding {
        if first != 0 && r.item.id != first {
            continue;
        }
        if !needs_metadata(r, now) {
            continue;
        }
        if r.item.liked && r.item.url.contains("soundcloud.com/") {
            continue;
        }
        match discovery::shared(&r.item.url) {
            Ok(m) if !m.title.is_empty() => {
                db.0.execute("INSERT INTO details(id,meta) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET meta=excluded.meta,checked=NULL,offer=NULL",
                    params![r.item.id,serde_json::to_string(&m)?])?;
            }
            _ => discovery::store_offer(
                db,
                r.item.id,
                &Offer {
                    url: None,
                    text: "Press e to enter artist and title".into(),
                    query: None,
                    ..Default::default()
                },
            )?,
        }
        return Ok(Some("Reading shared links".into()));
    }
    for r in outstanding {
        if fresh(r, now)
            || (r.custom.is_none() && ((r.meta.is_none() && !r.item.liked) || missing_credit(r)))
        {
            continue;
        }
        let label = shop::query(r);
        if queue::norm(&label).len() < 2 || r.title().starts_with("http") || label.contains("://") {
            discovery::store_offer(
                db,
                r.item.id,
                &Offer {
                    url: None,
                    text: "Press e to enter artist and title".into(),
                    query: Some(shop::query(r)),
                    ..Default::default()
                },
            )?;
            continue;
        }
        let offer = shop::search(r).unwrap_or_else(|e| Offer {
            warning: format!("{e}"),
            text: "Search failed · r to retry".into(),
            query: Some(label.clone()),
            ..Default::default()
        });
        if queue::requests(db)?
            .iter()
            .any(|x| x.item.id == r.item.id && shop::query(x) == label && x.checked == r.checked)
        {
            discovery::store_offer(db, r.item.id, &offer)?;
        }
        return Ok(Some(format!("Checked {label}")));
    }
    Ok(None)
}

fn fresh(r: &queue::Request, now: i64) -> bool {
    r.offer.as_ref().is_some_and(|o| {
        o.query.as_deref() == Some(&shop::query(r))
            && r.checked > now - if o.warning.is_empty() { 86400 } else { 900 }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{discovery::Meta, inbox::Link};
    use rusqlite::Connection;
    #[test]
    fn incomplete_bandcamp_metadata_retries_without_overriding_edits() -> Result<()> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        let mut link = Link::parse("https://kelbin.bandcamp.com/album/shortcircuit")?;
        link.meta = Some(Meta {
            title: "Shortcircuit".into(),
            count: 2,
            ..Default::default()
        });
        db.save(&[link])?;
        let mut r = queue::requests(&db)?.remove(0);
        let now = chrono::Utc::now().timestamp();
        r.checked = now;
        r.offer = Some(Offer {
            query: Some("Shortcircuit".into()),
            ..Default::default()
        });
        assert!(needs_metadata(&r, now));
        r.custom = Some("Manual query".into());
        assert!(!needs_metadata(&r, now));
        r.custom = None;
        r.offer = Some(Offer::default());
        assert!(!needs_metadata(&r, now));
        assert!(needs_metadata(&r, now + 3601));
        r.meta.as_mut().unwrap().artist = "Kelbin".into();
        assert!(!needs_metadata(&r, now + 3601));
        assert_eq!(shop::query(&r), "Kelbin Shortcircuit");
        Ok(())
    }
}
