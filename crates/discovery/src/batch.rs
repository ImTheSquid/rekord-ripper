//! A proposal can change as searches finish. A saved or approved pick is pinned
//! to its exact source. No search result can approve work or clear a skip.
use crate::{
    acquire::{Job, Selection},
    bandcamp::{self, Release},
    cart,
    inbox::Inbox,
    offers::{Choice, choices},
    queue::{self, Group, Request},
    shop,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
};

pub type Prices = HashMap<String, Release>;

#[derive(Default, Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Pick {
    pub choice: Option<Choice>,
    pub track: Option<Choice>,
    pub amount: Option<u64>,
    pub currency: String,
}
impl Pick {
    pub fn new(choice: Choice) -> Self {
        Self {
            choice: Some(choice),
            ..Default::default()
        }
    }
    pub fn prefer_album(&mut self, prices: &Prices) {
        if let Some(url) = self.bc()
            && let Some(album) = prices.get(&url).and_then(|r| r.album.as_deref())
        {
            let mut choice =
                Pick::new(Choice::page("BC album", "Containing Bandcamp album", album));
            choice.track = self.choice.clone();
            *self = choice;
        }
    }
    pub fn key(&self) -> String {
        let Some(c) = &self.choice else {
            return String::new();
        };
        bandcamp::canonical(c.key()).unwrap_or_else(|| c.key().to_owned())
    }
    pub fn fetch(&self) -> Option<&Selection> {
        self.choice.as_ref()?.fetch.as_ref()
    }
    pub fn album(&self) -> Option<&crate::peer_album::Album> {
        self.fetch()?.album.as_ref()
    }
    // slskd can advertise a different bitrate for the same lossless file in
    // search and folder listings. Peer and path determine transfer identity.
    pub fn coverage(&self) -> HashSet<String> {
        let track_key = |target: &str| match crate::acquire::peer_file(target) {
            Some((user, path)) => format!("peer:{user}:{path}"),
            None => target.to_owned(),
        };
        if let Some(a) = self.album() {
            let mut keys = HashSet::from([format!("folder:{}", a.folder.to_lowercase())]);
            keys.extend(a.tracks.iter().map(|t| track_key(&t.target)));
            keys
        } else {
            HashSet::from([track_key(&self.key())])
        }
    }
    pub fn bc(&self) -> Option<String> {
        bandcamp::canonical(self.choice.as_ref()?.url.as_deref()?)
    }
    pub fn price(&self, prices: &Prices) -> Option<(String, u64)> {
        let r = prices.get(&self.bc()?)?;
        let min = r.cents?;
        let n = self.amount.unwrap_or_else(|| {
            if min == 0 && r.nyp {
                r.dollar
                    .unwrap_or(if r.currency == "USD" { 100 } else { 0 })
            } else {
                min
            }
        });
        if min == 0 && !r.nyp && n > 0 {
            return None;
        }
        if n < min || (self.amount.is_some() && self.currency != r.currency) {
            return None;
        }
        Some((r.currency.clone(), n))
    }
}

pub fn propose(req: &Request) -> (Pick, &'static str) {
    propose_with_sc_auth(req, crate::offers::soundcloud_cookies_configured())
}

pub(crate) fn propose_with_sc_auth(req: &Request, sc_cookies: bool) -> (Pick, &'static str) {
    let options = crate::offers::choices_with_sc_auth(req, sc_cookies);
    let Some(c) = options.first() else {
        return (Pick::default(), "review");
    };
    let state = if req.sc_free_download() && c.source == "SC Free DL" {
        "pick"
    } else if req.artist_link().is_some() && (c.url.is_some() || c.source == "Direct audio") {
        "pick"
    } else if let Some(hit) = req.offer.as_ref().and_then(|o| o.hits.first())
        && (hit.backend == "bandcamp"
            || hit.backend == "soulseek"
            || (hit.backend == "soundcloud" && hit.artist_original))
        && (hit.url == c.key() || hit.item_ref == c.key())
    {
        let seconds = req.meta.as_ref().map_or(0, |m| m.seconds);
        let exact = (queue::norm(&hit.name()) == queue::norm(&shop::query(req))
            && (req.credited_track().is_none()
                || (seconds > 0 && hit.duration_secs.is_some_and(|d| d > 0))))
            || (hit.backend == "bandcamp"
                && seconds > 0
                && hit.duration_secs.is_some_and(|s| s > 0)
                && queue::norm(&hit.title) == queue::norm(&req.title())
                && req.meta.as_ref().is_some_and(|m| {
                    let artist = queue::norm(m.artist.split(" (@").next().unwrap_or_default());
                    artist.len() >= 4 && queue::norm(&hit.artist).contains(&artist)
                }));
        let album = req.meta.as_ref().is_some_and(|m| m.count > 0);
        if exact
            && !hit.mismatch(seconds)
            && album == (hit.kind == "album")
            && (hit.backend == "bandcamp"
                || (seconds > 0 && hit.duration_secs.is_some_and(|d| d > 0)))
        {
            "pick"
        } else {
            "review"
        }
    } else {
        let fallback = options.into_iter().find(|o| o.fetch.is_some());
        return (
            Pick {
                choice: fallback,
                ..Default::default()
            },
            "review",
        );
    };
    (Pick::new(c.clone()), state)
}

#[derive(Clone)]
pub struct Entry {
    pub req: Request,
    pub pick: Pick,
    pub state: String,
    pub note: String,
}
pub(crate) fn signature(r: &Request) -> String {
    if r.sc_free_download() {
        serde_json::json!([
            r.item.url,
            r.label(),
            r.manual,
            r.artist_link(),
            r.meta.as_ref().map(|m| (m.seconds, m.count)),
            true
        ])
        .to_string()
    } else {
        serde_json::json!([
            r.item.url,
            r.label(),
            r.manual,
            r.artist_link(),
            r.meta.as_ref().map(|m| (m.seconds, m.count))
        ])
        .to_string()
    }
}
impl Entry {
    pub fn id(&self) -> i64 {
        self.req.item.id
    }
    pub fn save(&self, db: &Inbox) -> Result<()> {
        db.0.execute(
            "INSERT INTO batch(id,signature,pick,state,note) VALUES(?1,?2,?3,?4,?5)
            ON CONFLICT(id) DO UPDATE SET signature=excluded.signature,pick=excluded.pick,
            state=excluded.state,note=excluded.note,updated=CASE WHEN batch.state IN ('browser','opened') AND excluded.state='opened' THEN batch.updated ELSE unixepoch() END",
            params![
                self.id(),
                signature(&self.req),
                serde_json::to_string(&self.pick)?,
                self.state,
                self.note
            ],
        )?;
        Ok(())
    }
    pub fn set(&mut self, db: &Inbox, state: &str, note: &str) -> Result<()> {
        self.state = state.into();
        self.note = note.into();
        self.save(db)
    }
    pub fn locked(&self) -> bool {
        matches!(self.state.as_str(), "running" | "queued" | "saved")
    }
    pub fn page(&self) -> bool {
        matches!(self.state.as_str(), "browser" | "opened")
    }
    pub fn provider(&self) -> Option<&'static str> {
        self.pick.choice.as_ref()?.provider()
    }
    pub fn editable(&self) -> bool {
        self.page() || matches!(self.state.as_str(), "pick" | "review" | "failed")
    }
    pub fn providers(&self) -> Vec<&'static str> {
        if !self.editable() {
            return vec![];
        }
        let mut sources = choices(&self.req)
            .iter()
            .filter_map(Choice::provider)
            .chain(self.provider())
            .collect::<Vec<_>>();
        sources.sort_unstable();
        sources.dedup();
        sources
    }
    pub fn change(&mut self, db: &Inbox, pick: Pick) -> Result<()> {
        ensure!(
            !self.locked(),
            "Cancel the transfer before changing source."
        );
        // Keep unchanged approvals and their download timestamps intact.
        // A different source, release or amount requires a new approval.
        if self.page() && self.pick == pick {
            return Ok(());
        }
        self.pick = pick;
        if self.state == "skip" {
            self.set(db, "skip", "Manual only")
        } else {
            self.set(db, "pick", "")
        }
    }
    pub fn skip(&mut self, db: &Inbox) -> Result<()> {
        ensure!(self.state != "saved", "Already saved · awaiting scan");
        self.set(db, "skip", "Manual only")
    }
    pub fn toggle(&mut self, db: &Inbox) -> Result<()> {
        ensure!(self.state != "saved", "Already saved · awaiting scan");
        if self.state == "skip" || self.state == "review" || self.state == "failed" {
            ensure!(self.pick.choice.is_some(), "Choose a source first");
            self.set(db, "pick", "")
        } else {
            self.skip(db)
        }
    }
}

/// Pin the best ranked matching offer. Preserve an existing exact selection
/// from that provider, including any album choice and custom payment amount.
pub fn set_source(db: &Inbox, ids: &HashSet<i64>, source: &str) -> Result<usize> {
    let tx = db.writer()?;
    let mut matched = 0;
    for mut entry in entries(db)?
        .into_iter()
        .filter(|e| ids.contains(&e.id()) && e.editable())
    {
        let pick = if entry.provider() == Some(source) {
            entry.pick.clone()
        } else {
            let Some(choice) = choices(&entry.req)
                .into_iter()
                .find(|c| c.provider() == Some(source))
            else {
                continue;
            };
            Pick::new(choice)
        };
        entry.change(db, pick)?;
        matched += 1;
    }
    ensure!(matched > 0, "No offers for that source.");
    tx.commit()?;
    Ok(matched)
}

pub fn entries(db: &Inbox) -> Result<Vec<Entry>> {
    Ok(entries_with_review(db)?.0)
}

pub fn entries_with_review(db: &Inbox) -> Result<(Vec<Entry>, usize)> {
    let mut review = 0;
    let mut stmt =
        db.0.prepare("SELECT signature,pick,state,note FROM batch WHERE id=?1")?;
    let mut entries = Vec::new();
    let cached = prices(db)?;
    for row in queue::snapshot(db)?
        .into_iter()
        .filter(|r| r.group == Group::Need)
    {
        let Some(req) = row.request else { continue };
        let saved = stmt
            .query_row([req.item.id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .optional()?;
        // Keep submitted jobs visible, but resolve local matches before new bulk picks.
        if row.hint.is_some()
            && !saved.as_ref().is_some_and(|x| {
                matches!(x.2.as_str(), "queued" | "running" | "browser" | "opened")
            })
        {
            review += 1;
            continue;
        }
        let (mut pick, state, note) = match saved {
            Some((sig, json, state, note))
                if sig == signature(&req) || matches!(state.as_str(), "queued" | "running") =>
            {
                let mut saved: Pick = serde_json::from_str(&json)?;
                if matches!(state.as_str(), "pick" | "review" | "failed" | "skip")
                    && let Some(c) = saved.choice.as_ref()
                    && c.source == "SC Free DL"
                {
                    let key = c.key().to_owned();
                    if let Some(fresh) = choices(&req)
                        .into_iter()
                        .find(|cand| cand.source == "SC Free DL" && cand.key() == key)
                    {
                        saved.choice = Some(fresh);
                    }
                }
                if matches!(state.as_str(), "pick" | "review" | "failed" | "skip")
                    && let Some(s) = saved.choice.as_mut().and_then(|c| c.fetch.as_mut())
                {
                    s.refresh_backups(&req);
                }
                // Older versions pinned search actions like real releases.
                // Never turn such a pin into an approved transfer.
                if saved.choice.as_ref().is_some_and(Choice::is_search) {
                    let (mut p, _) = propose(&req);
                    p.prefer_album(&cached);
                    if state == "skip" {
                        (p, state, note)
                    } else {
                        (p, "review".into(), "Review source to include".into())
                    }
                } else {
                    (saved, state, note)
                }
            }
            Some((_, _, state, _)) if state == "skip" => (
                propose(&req).0,
                state,
                "Manual only".into(),
            ),
            Some(_) => (
                propose(&req).0,
                "review".into(),
                "Discovery changed · check the source".into(),
            ),
            None => {
                let (mut p, s) = propose(&req);
                p.prefer_album(&cached);
                (p, s.into(), String::new())
            }
        };
        if state == "skip" && pick.choice.is_none() {
            pick = propose(&req).0;
        }
        if pick.track.is_none()
            && let Some(album) = pick.bc().filter(|u| u.contains("/album/"))
            && let Some(release) = cached.get(&album)
            && req.meta.as_ref().is_none_or(|m| m.count == 0)
        {
            let title = queue::norm(&req.title());
            let matches = release
                .singles
                .iter()
                .filter(|(t, _)| {
                    queue::norm(t) == title || queue::norm(t) == queue::norm(&req.label())
                })
                .collect::<Vec<_>>();
            if let [(t, url)] = matches.as_slice() {
                pick.track = Some(Choice::page("BC track", t, url));
            } else if let Some(o) = &req.offer
                && let Some(h) = o.hits.iter().find(|h| {
                    h.backend == "bandcamp"
                        && h.kind == "track"
                        && release.tracks.contains(&h.url)
                        && !h.mismatch(req.meta.as_ref().map_or(0, |m| m.seconds))
                        && (queue::norm(&h.title) == title
                            || queue::norm(&h.title) == queue::norm(&req.label()))
                })
            {
                pick.track = Some(Choice::page("BC track", &h.title, &h.url));
            }
        }
        entries.push(Entry {
            req,
            pick,
            state,
            note,
        });
    }
    Ok((entries, review))
}

pub fn skipped(db: &Inbox, id: i64) -> Result<bool> {
    Ok(db.0.query_row(
        "SELECT EXISTS(SELECT 1 FROM batch WHERE id=?1 AND state='skip')",
        [id],
        |r| r.get(0),
    )?)
}
pub fn finish(db: &Inbox, id: i64, state: &str, note: &str) -> Result<()> {
    crate::inbox::retry_busy(|| {
        db.0.execute(
            "UPDATE batch SET state=?2,note=?3 WHERE id=?1 AND state IN ('running','queued')",
            params![id, state, note],
        )
    })?;
    Ok(())
}

// The cursor lives alongside the immutable approval. Re-approving a Pick
// serializes it afresh and starts with the user's preferred peer.
pub fn record_attempt(db: &Inbox, id: i64, attempt: usize) -> Result<()> {
    ensure!(
        crate::inbox::retry_busy(|| db.0.execute(
            "UPDATE batch SET state='running',pick=json_set(pick,'$.attempt',?2)
         WHERE id=?1 AND state IN ('running','queued')",
            params![id, attempt as i64]
        ))? == 1,
        "Approval revoked"
    );
    Ok(())
}

pub fn resume_pick(json: &str) -> Result<(Selection, usize)> {
    let p: Pick = serde_json::from_str(json)?;
    let mut selection = p.fetch().context("Missing fetch target")?.clone();
    let attempt = serde_json::from_str::<serde_json::Value>(json)?["attempt"]
        .as_u64()
        .unwrap_or(1)
        .max(1) as usize;
    ensure!(
        attempt <= selection.backups.len() + 1 && attempt <= 4,
        "Invalid transfer cursor"
    );
    if attempt > 1 {
        selection.target = selection.backups.drain(..attempt - 1).next_back().unwrap();
        ensure!(
            crate::acquire::peer_file(&selection.target).is_some(),
            "Invalid backup"
        );
    }
    Ok((selection, attempt))
}

pub fn next(
    db: &Inbox,
    home: &Path,
    peer: bool,
    command: crate::acquire::FetchCommand,
) -> Result<Option<Job>> {
    let next =
        db.0.query_row(
            "SELECT id,signature,pick FROM batch WHERE state='queued'
         AND (COALESCE(json_extract(pick,'$.choice.fetch.target'),'') LIKE 'soulseek:%')=?1
         ORDER BY json_extract(pick,'$.attempt') IS NULL,updated,id LIMIT 1",
            [peer],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((id, sig, json)) = next else {
        return Ok(None);
    };
    let start = || -> Result<Job> {
        let r = queue::requests(db)?
            .into_iter()
            .find(|r| r.item.id == id)
            .context("Discovery removed")?;
        ensure!(sig == signature(&r), "Discovery changed · review again");
        let (selection, attempt) = resume_pick(&json)?;
        record_attempt(db, id, attempt)?;
        let mut job = Job::launch(db, home, &r, selection, command)?;
        job.batch = true;
        job.attempt = attempt;
        Ok(job)
    };
    match start() {
        Ok(job) => Ok(Some(job)),
        Err(e) => {
            finish(db, id, "failed", &format!("{e:#}"))?;
            Err(e)
        }
    }
}

pub fn prices(db: &Inbox) -> Result<Prices> {
    let mut stmt =
        db.0.prepare("SELECT url,info FROM releases WHERE checked > unixepoch()-86400")?;
    let mut p = Prices::new();
    for r in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (url, json) = r?;
        p.insert(url, serde_json::from_str(&json)?);
    }
    Ok(p)
}
pub fn money(cur: &str, n: u64) -> String {
    format!("{cur} {}.{:02}", n / 100, n % 100)
}
pub fn price_label(p: &Pick, prices: &Prices) -> String {
    if p.choice.as_ref().is_some_and(|c| c.source == "SC Free DL") {
        return "Free".into();
    }
    match p.price(prices) {
        Some((_, 0)) if prices.get(&p.key()).is_some_and(|r| r.nyp) => "Name your price".into(),
        Some((_, 0)) => "Free".into(),
        Some((cur, n)) => money(&cur, n),
        None if p.amount.is_some() => "Check price".into(),
        None if p.bc().is_some() => "?".into(),
        _ => String::new(),
    }
}

#[derive(Default)]
pub struct Plan {
    pub work: Vec<Entry>,
    pub retries: Vec<cart::Item>,
    pub covered: Vec<i64>,
    pub pages: usize,
    pub totals: BTreeMap<String, u64>,
    pub unknown: usize,
}
impl Plan {
    pub fn new(rows: &[Entry], prices: &Prices) -> Self {
        let mut plan = Self::default();
        let mut reserved = HashSet::new();
        let mut tracks = HashSet::new();
        // Reserve existing approvals and album contents before considering singles.
        let mut ordered = rows
            .iter()
            .filter(|r| r.page() || r.locked() || r.state == "pick")
            .collect::<Vec<_>>();
        ordered.sort_by_key(|e| {
            (
                e.state == "pick",
                e.pick.album().is_none() && !e.pick.key().contains("/album/"),
            )
        });
        for e in ordered {
            let key = e.pick.key();
            if key.is_empty() {
                continue;
            }
            let coverage = e.pick.coverage();
            let covered = tracks.contains(&key) || !reserved.is_disjoint(&coverage);
            if !covered {
                reserved.extend(coverage);
            }
            if let Some(r) = prices.get(&key) {
                tracks.extend(r.tracks.iter().cloned());
                if let Some(single) = e
                    .pick
                    .track
                    .as_ref()
                    .and_then(|t| bandcamp::canonical(t.key()))
                {
                    tracks.insert(single);
                }
            }
            if e.state != "pick" {
                continue;
            }
            if covered {
                plan.covered.push(e.id());
                continue;
            }
            if e.pick.fetch().is_none() {
                plan.pages += 1;
                if e.pick.bc().is_some() {
                    if let Some((cur, n)) = e.pick.price(prices) {
                        *plan.totals.entry(cur).or_default() += n
                    } else {
                        plan.unknown += 1
                    }
                }
            }
            plan.work.push(e.clone())
        }
        plan
    }
    pub fn selected(rows: &[Entry], prices: &Prices, ids: &HashSet<i64>) -> Self {
        let relevant = rows
            .iter()
            .filter(|entry| entry.state != "pick" || ids.contains(&entry.id()))
            .cloned()
            .collect::<Vec<_>>();
        let mut plan = Self::new(&relevant, prices);
        // Approved pages still reserve their tracks, but a selected Bandcamp
        // page can be sent to the cart again without re-approving it.
        let mut seen = HashSet::new();
        for item in rows
            .iter()
            .filter(|e| e.page() && ids.contains(&e.id()))
            .filter_map(|e| cart::Item::from_entry(e, prices))
        {
            if seen.insert(item.url.clone()) {
                *plan.totals.entry(item.currency.clone()).or_default() += item.cents;
                plan.retries.push(item);
            }
        }
        plan
    }

    pub fn summary(&self) -> String {
        let mut parts = vec![];
        if !self.work.is_empty() {
            parts.push(format!("{} to approve", self.work.len()));
        }
        if !self.retries.is_empty() {
            parts.push(format!("{} already approved", self.retries.len()));
        }
        if !self.covered.is_empty() {
            parts.push(format!("{} overlaps", self.covered.len()));
        }
        parts.join(" · ")
    }
    pub fn needs_fx(&self) -> bool {
        self.totals.iter().any(|(cur, n)| cur != "USD" && *n != 0)
    }
    pub fn usd_total(&self, rates: Option<&bandcamp::Rates>) -> String {
        if self.unknown > 0 && self.totals.is_empty() {
            return format!("Bandcamp total pending · {} unpriced", self.unknown);
        }
        let mut cents = 0.0;
        for (cur, &n) in &self.totals {
            if cur == "USD" || n == 0 {
                cents += n as f64;
                continue;
            }
            let Some(rates) = rates else {
                return "Bandcamp total · fetching USD rates…".into();
            };
            let Some(rate) = rates.per_usd(cur) else {
                return format!("Bandcamp USD total unavailable · missing {cur} rate");
            };
            cents += n as f64 / rate;
        }
        // Round once across all currencies, never per release.
        let cents = cents.round() as u64;
        let approx = if self.needs_fx() { "≈ " } else { "" };
        let value = format!("{approx}${}.{:02} USD", cents / 100, cents % 100);
        if self.unknown > 0 {
            format!("Bandcamp subtotal {value} · {} unpriced", self.unknown)
        } else {
            format!("Bandcamp total {value}")
        }
    }
    #[cfg(test)]
    pub fn only_bandcamp(&mut self) {
        self.work.retain(|e| e.pick.bc().is_some());
        self.pages = self.work.len();
    }
    pub fn approve(&self, db: &Inbox, preview: bool) -> Result<()> {
        ensure!(!preview, "Preview · queue disabled");
        ensure!(
            !self.work.is_empty() || !self.retries.is_empty(),
            "No selections to approve"
        );
        let tx = db.writer()?;
        let current = entries(db)?;
        let selected: HashSet<_> = self
            .work
            .iter()
            .map(Entry::id)
            .chain(self.retries.iter().map(|item| item.id))
            .chain(self.covered.iter().copied())
            .collect();
        let proposed = Plan::selected(&current, &prices(db)?, &selected);
        ensure!(
            proposed.retries == self.retries,
            "Approvals changed · review again"
        );
        ensure!(
            proposed.totals == self.totals && proposed.unknown == self.unknown,
            "Prices changed · review again"
        );
        for mut e in self.work.clone() {
            ensure!(
                proposed.work.iter().any(|n| n.id() == e.id()
                    && n.pick == e.pick
                    && signature(&n.req) == signature(&e.req)),
                "Plan changed · review again"
            );
            if e.pick.fetch().is_some() {
                e.set(db, "queued", "")?;
            } else {
                let url = e
                    .pick
                    .choice
                    .as_ref()
                    .and_then(|c| c.url.as_ref())
                    .context("Missing browser URL")?;
                tx.execute(
                    "INSERT OR IGNORE INTO shortlist(url,label) VALUES(?1,?2)",
                    params![url, e.req.label()],
                )?;
                let note = if e.provider() == Some("SC Free DL") {
                    "Open page to download · set SoundCloud cookies in Settings to auto-download"
                } else {
                    "Waiting for download"
                };
                e.set(db, "browser", note)?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
pub fn reset_candidates(rows: &[Entry]) -> BTreeMap<i64, String> {
    rows.iter()
        .filter(|e| e.page())
        .filter_map(|e| Some((e.id(), e.pick.bc()?)))
        .collect()
}

/// Reset only approvals still in Wanted. Keep the stored pick (including
/// explicit amounts and the alternate track), bookmarks and other jobs intact.
#[cfg(test)]
pub fn reset_bandcamp(
    db: &Inbox,
    preview: bool,
    expected: Option<&BTreeMap<i64, String>>,
) -> Result<usize> {
    ensure!(!preview, "Preview only · reopen live to reset approvals");
    let tx = db.writer()?;
    let targets = reset_candidates(&entries(db)?);
    ensure!(
        expected.is_none_or(|before| before == &targets),
        "Bandcamp batch changed · review again"
    );
    for id in targets.keys() {
        let changed = tx.execute(
            "UPDATE batch SET state='pick', note='', updated=unixepoch()
             WHERE id=?1 AND state IN ('browser','opened')",
            [id],
        )?;
        ensure!(changed == 1, "Bandcamp batch changed · review again");
    }
    tx.commit()?;
    Ok(targets.len())
}

// A standalone single may also be on an EP. Only consider another listing
// on the same artist storefront with matching credit, title and runtime.
pub fn lookup(url: &str, req: &Request) -> Result<Release> {
    let mut info = bandcamp::quote(url)?;
    if url.contains("/track/")
        && info.album.is_none()
        && let Some(offer) = &req.offer
    {
        let original = url::Url::parse(url)?;
        for hit in offer
            .hits
            .iter()
            .filter(|h| {
                h.backend == "bandcamp"
                    && h.kind == "track"
                    && queue::norm(&h.title) == queue::norm(&info.title)
                    && queue::norm(&h.artist) == queue::norm(&info.artist)
                    && h.duration_secs.is_some_and(|v| {
                        v > 0
                            && req
                                .meta
                                .as_ref()
                                .is_some_and(|m| m.seconds > 0 && m.seconds.abs_diff(v) <= 2)
                    })
                    && bandcamp::canonical(&h.url).as_deref() != Some(url)
                    && url::Url::parse(&h.url).is_ok_and(|u| u.origin() == original.origin())
            })
            .take(2)
        {
            if let Ok(other) = bandcamp::quote(&hit.url)
                && other.album.is_some()
            {
                info.album = other.album;
                break;
            }
        }
    }
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        discovery::{Meta, Offer, store_offer},
        inbox::Link,
        shop::Hit,
    };
    use rusqlite::Connection;
    const ALBUM: &str = "https://label.bandcamp.com/album/album";
    const SINGLE: &str = "https://label.bandcamp.com/track/single";

    #[test]
    fn usd_estimate_converts_currency_totals_and_rounds_once() {
        let rates = bandcamp::Rates::parse(
            "<Cube currency='USD' rate='1.0704'/><Cube currency='GBP' rate='0.83885'/><Cube currency='SEK' rate='11.3685'/>",
        );
        let mut p = Plan::default();
        p.totals.insert("USD".into(), 2079);
        p.totals.insert("JPY".into(), 0);
        assert_eq!(p.usd_total(None), "Bandcamp total $20.79 USD");
        p.totals.insert("GBP".into(), 1833);
        p.totals.insert("EUR".into(), 893);
        p.totals.insert("SEK".into(), 1057);
        assert!(p.usd_total(None).contains("fetching"));
        assert_eq!(p.usd_total(Some(&rates)), "Bandcamp total ≈ $54.73 USD");
        p.unknown = 1;
        assert_eq!(
            p.usd_total(Some(&rates)),
            "Bandcamp subtotal ≈ $54.73 USD · 1 unpriced"
        );
        p.totals.insert("JPY".into(), 100);
        assert!(p.usd_total(Some(&rates)).contains("unavailable"));
        p.totals.clear();
        assert!(!p.usd_total(None).contains('$'));
    }

    #[test]
    fn guest_credit_search_recovers_a_pinned_search_without_approval() -> Result<()> {
        use crate::{
            catalog::Local,
            queue::{Key, Query},
        };
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        let mut link = Link::parse("https://soundcloud.com/frostchildren/i-will-kill-you-6")?;
        link.meta = Some(Meta {
            title: "i will kill you. (w/ Olswel)".into(),
            artist: "Frost Children".into(),
            seconds: 168,
            ..Default::default()
        });
        db.save(&[link])?;
        let mut e = entries(&db)?.remove(0);
        let mut req = e.req.clone();
        assert_eq!(shop::query(&req), "Frost Children Olswel i will kill you");
        let search = choices(&req).into_iter().find(Choice::is_search).unwrap();
        assert_eq!(
            search.key(),
            "https://bandcamp.com/search?q=Frost+Children+Olswel+i+will+kill+you"
        );
        e.change(&db, Pick::new(search))?;
        let file = Local {
            artist: "Frost Children, Olswel".into(),
            title: "i will kill you.".into(),
            seconds: 168,
            ..Default::default()
        };
        let q = Query::new(&req);
        assert!(q.matches_download(&Key::new(&file)));
        assert!(!q.matches_download(&Key::new(&Local {
            seconds: 210,
            ..file.clone()
        })));
        assert!(!q.matches_download(&Key::new(&Local {
            artist: "Frost Children".into(),
            ..file.clone()
        })));
        let offer = Offer {
            hits: vec![Hit {
                backend: "bandcamp".into(),
                kind: "track".into(),
                title: file.title,
                artist: file.artist,
                duration_secs: Some(168),
                url: SINGLE.into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        store_offer(&db, e.id(), &offer)?;
        req.offer = Some(offer);
        assert_eq!(propose(&req).1, "pick");
        let track = Release {
            album: Some(ALBUM.into()),
            ..Default::default()
        };
        db.0.execute(
            "INSERT INTO releases(url,info) VALUES(?1,?2)",
            params![SINGLE, serde_json::to_string(&track)?],
        )?;
        let recovered = entries(&db)?.remove(0);
        assert_eq!(recovered.pick.key(), ALBUM);
        assert_eq!(recovered.state, "review");
        assert!(Plan::new(&[recovered], &prices(&db)?).work.is_empty());
        e.skip(&db)?;
        assert_eq!(entries(&db)?[0].state, "skip");
        req.meta.as_mut().unwrap().title = "Song (Club Mix) [feat. Guest]".into();
        assert_eq!(shop::query(&req), "Frost Children Guest Song (Club Mix)");
        req.custom = Some("My Title (w/ Guest)".into());
        assert_eq!(shop::query(&req), "My Title (w/ Guest)");
        Ok(())
    }

    fn fixture() -> Result<Inbox> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        let mut track = Link::parse("https://soundcloud.com/example/song")?;
        track.meta = Some(Meta {
            title: "Song".into(),
            artist: "Artist".into(),
            seconds: 123,
            ..Default::default()
        });
        db.save(&[Link::parse(ALBUM)?, Link::parse(SINGLE)?, track])?;
        let id = queue::requests(&db)?
            .into_iter()
            .find(|r| r.title() == "Song")
            .unwrap()
            .item
            .id;
        store_offer(
            &db,
            id,
            &Offer {
                hits: vec![Hit {
                    backend: "soulseek".into(),
                    item_ref: "soulseek:1:0:user:song.flac".into(),
                    formats: Some(vec!["FLAC".into()]),
                    artist: "Artist".into(),
                    title: "Song".into(),
                    duration_secs: Some(124),
                    kind: "track".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )?;
        let release = Release {
            tracks: vec![SINGLE.into()],
            currency: "USD".into(),
            cents: Some(250),
            ..Default::default()
        };
        db.0.execute(
            "INSERT INTO releases(url,info) VALUES(?1,?2)",
            params![ALBUM, serde_json::to_string(&release)?],
        )?;
        Ok(db)
    }
    #[test]
    fn bulk_and_single_source_changes_are_scoped_and_require_fresh_review() -> Result<()> {
        let mut db = fixture()?;
        db.save(&[Link::parse("https://soundcloud.com/example/other")?])?;
        let before = entries(&db)?;
        let song = before
            .iter()
            .find(|e| e.provider() == Some("Soulseek"))
            .unwrap();
        let other = before
            .iter()
            .find(|e| e.req.item.url.ends_with("/other"))
            .unwrap();
        assert_eq!(song.providers(), ["Soulseek", "SoundCloud"]);
        assert_eq!(other.providers(), ["SoundCloud"]);
        let previous = Plan::selected(&before, &prices(&db)?, &HashSet::from([song.id()]));
        assert_eq!(previous.work.len(), 1);
        let all = before.iter().map(Entry::id).collect();
        assert_eq!(set_source(&db, &all, "SoundCloud")?, 2);
        assert!(previous.approve(&db, false).is_err());
        assert_eq!(set_source(&db, &HashSet::from([song.id()]), "Soulseek")?, 1);
        assert!(set_source(&db, &HashSet::from([other.id()]), "Bandcamp").is_err());
        for e in entries(&db)? {
            if e.id() == song.id() {
                assert_eq!(e.pick, song.pick);
            } else if e.id() == other.id() {
                assert_eq!(e.provider(), Some("SoundCloud"));
                assert_eq!(e.state, "pick");
            } else {
                assert_eq!(e.provider(), Some("Bandcamp"));
            }
            assert!(!e.locked() && !e.page());
        }
        Ok(())
    }

    #[test]
    fn source_changes_preserve_pinned_prices_and_skip_active_jobs() -> Result<()> {
        let db = fixture()?;
        let mut rows = entries(&db)?;
        let album = rows.iter_mut().find(|e| e.pick.key() == ALBUM).unwrap();
        album.pick.amount = Some(350);
        album.pick.currency = "USD".into();
        album.save(&db)?;
        let id = album.id();
        let selected = HashSet::from([id]);
        set_source(&db, &selected, "Bandcamp")?;
        assert_eq!(
            entries(&db)?.iter().find(|e| e.id() == id).unwrap().pick,
            album.pick
        );
        for state in ["browser", "opened"] {
            album.set(&db, state, "Waiting")?;
            assert_eq!(set_source(&db, &selected, "Bandcamp")?, 1);
            let unchanged = entries(&db)?.into_iter().find(|e| e.id() == id).unwrap();
            assert_eq!(unchanged.state, state);
            assert_eq!(unchanged.note, "Waiting");
            assert_eq!(unchanged.pick, album.pick);
        }
        for state in ["skip", "queued", "running", "saved"] {
            album.set(&db, state, "")?;
            assert!(set_source(&db, &selected, "Bandcamp").is_err());
            assert_eq!(
                entries(&db)?.iter().find(|e| e.id() == id).unwrap().state,
                state
            );
        }
        Ok(())
    }

    #[test]
    fn filed_remix_leaves_only_the_outstanding_approval() -> Result<()> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        let mut link = Link::parse("https://soundcloud.com/kavari/la")?;
        link.meta = Some(Meta {
            artist: "Boy Harsher".into(),
            uploader: "KAVARI".into(),
            title: "LA (KAVARI KETADRONE SLEEP MIX)".into(),
            seconds: 506,
            buy: Some(ALBUM.into()),
            ..Default::default()
        });
        db.save(&[link, Link::parse(SINGLE)?])?;
        for mut e in entries(&db)? {
            e.set(&db, "browser", "")?;
        }
        assert_eq!(reset_candidates(&entries(&db)?).len(), 2);
        let file = crate::catalog::Local {
            path: "/albums/32.flac".into(),
            artist: "KAVARI".into(),
            title: "BOY HARSHER - LA (KAVARI KETADRONE SLEEP MIX)".into(),
            seconds: 505,
            filed: true,
            ..Default::default()
        };
        db.0.execute("INSERT INTO inventory(path,stamp,info,decision) VALUES('/albums/32.flac','stamp',?1,'complete')",[serde_json::to_string(&file)?])?;
        assert!(
            queue::snapshot(&db)?
                .iter()
                .any(|row| row.request.is_some() && row.group == Group::Filed)
        );
        assert_eq!(
            reset_candidates(&entries(&db)?)
                .into_values()
                .collect::<Vec<_>>(),
            [SINGLE]
        );
        Ok(())
    }
    #[test]
    fn album_by_default_bandcamp_only_and_reversible_toggle() -> Result<()> {
        let db = fixture()?;
        let t = Release {
            album: Some(ALBUM.into()),
            currency: "USD".into(),
            cents: Some(100),
            ..Default::default()
        };
        db.0.execute(
            "INSERT INTO releases(url,info) VALUES(?1,?2)",
            params![SINGLE, serde_json::to_string(&t)?],
        )?;
        let p = prices(&db)?;
        let mut rows = entries(&db)?;
        let e = rows.iter_mut().find(|e| e.req.item.url == SINGLE).unwrap();
        assert_eq!(e.pick.key(), ALBUM);
        assert_eq!(e.pick.price(&p), Some(("USD".into(), 250)));
        crate::batch::switch_release(e, &db, &p)?;
        assert_eq!(e.pick.key(), SINGLE);
        assert_eq!(e.pick.price(&p), Some(("USD".into(), 100)));
        let mut rows = entries(&db)?;
        let e = rows.iter_mut().find(|e| e.req.item.url == SINGLE).unwrap();
        assert_eq!(e.pick.key(), SINGLE);
        crate::batch::switch_release(e, &db, &p)?;
        assert_eq!(e.pick.key(), ALBUM);
        let mut plan = Plan::new(&entries(&db)?, &p);
        plan.only_bandcamp();
        assert_eq!(plan.work.len(), 1);
        plan.approve(&db, false)?;
        assert!(!entries(&db)?.iter().any(|e| e.locked()));
        Ok(())
    }
    #[test]
    fn preview_confirmation_overlap_and_cart() -> Result<()> {
        let db = fixture()?;
        let prices = prices(&db)?;
        let rows = entries(&db)?;
        let plan = Plan::new(&rows, &prices);
        assert_eq!((plan.work.len(), plan.pages, plan.covered.len()), (2, 1, 1));
        assert_eq!(plan.totals["USD"], 250);
        assert_eq!(plan.usd_total(None), "Bandcamp total $2.50 USD");
        assert!(plan.approve(&db, true).is_err());
        assert!(crate::cart::approved(&db)?.is_empty());
        plan.approve(&db, false)?;
        assert!(plan.approve(&db, false).is_err());
        let rows = entries(&db)?;
        assert_eq!(rows.iter().filter(|r| r.state == "queued").count(), 1);
        assert!(Plan::new(&rows, &prices).work.is_empty());
        let data = serde_json::to_value(crate::cart::approved(&db)?)?;
        assert_eq!(data.as_array().unwrap().len(), 1);
        assert_eq!(data[0]["url"], ALBUM);
        assert_eq!(data[0]["cents"], 250);
        assert_eq!(
            db.0.query_row("SELECT count(*) FROM shortlist", [], |r| r.get::<_, i64>(0))?,
            1
        );
        Ok(())
    }
    #[test]
    fn reset_revokes_only_outstanding_bandcamp_approvals() -> Result<()> {
        let db = fixture()?;
        let mut rows = entries(&db)?;
        let album = rows.iter_mut().find(|e| e.req.item.url == ALBUM).unwrap();
        album.pick.currency = "USD".into();
        album.pick.amount = Some(450);
        album.set(&db, "opened", "Waiting for download")?;
        let pick = album.pick.clone();
        let single = rows.iter_mut().find(|e| e.req.item.url == SINGLE).unwrap();
        single.set(&db, "browser", "Open page")?;
        let other = rows.iter_mut().find(|e| e.req.title() == "Song").unwrap();
        other.pick = Pick::new(Choice::page(
            "Artist link",
            "Song",
            "https://example.com/gate",
        ));
        other.set(&db, "browser", "Keep")?;
        let targets = reset_candidates(&rows);
        assert_eq!(targets.len(), 2);
        assert!(reset_bandcamp(&db, true, None).is_err());
        assert!(reset_bandcamp(&db, false, Some(&BTreeMap::new())).is_err());
        assert_eq!(reset_candidates(&entries(&db)?), targets);
        assert_eq!(reset_bandcamp(&db, false, Some(&targets))?, 2);
        assert_eq!(reset_bandcamp(&db, false, None)?, 0);
        let after = entries(&db)?;
        for e in &after {
            if targets.contains_key(&e.id()) {
                assert_eq!(e.state, "pick");
                assert!(e.note.is_empty());
            } else {
                assert_eq!(e.state, "browser");
                assert_eq!(e.note, "Keep");
            }
        }
        assert_eq!(
            after.iter().find(|e| e.req.item.url == ALBUM).unwrap().pick,
            pick
        );
        let p = prices(&db)?;
        assert!(crate::cart::approved(&db)?.is_empty());
        let mut plan = Plan::new(&after, &p);
        plan.only_bandcamp();
        assert_eq!(plan.totals["USD"], 450);
        plan.approve(&db, false)?;
        let data = serde_json::to_value(crate::cart::approved(&db)?)?;
        assert_eq!(data[0]["cents"], 450);
        Ok(())
    }
    #[test]
    fn reset_keeps_manual_skips_and_queued_fetches() -> Result<()> {
        let db = fixture()?;
        let mut rows = entries(&db)?;
        rows.iter_mut()
            .find(|e| e.req.item.url == SINGLE)
            .unwrap()
            .skip(&db)?;
        Plan::new(&rows, &prices(&db)?).approve(&db, false)?;
        assert_eq!(reset_bandcamp(&db, false, None)?, 1);
        let rows = entries(&db)?;
        assert!(
            rows.iter()
                .any(|e| e.state == "skip" && e.req.item.url == SINGLE)
        );
        assert!(
            rows.iter()
                .any(|e| e.state == "queued" && e.req.title() == "Song")
        );
        Ok(())
    }
    #[test]
    fn skip_revokes_current_plan_and_survives_edit_refresh_and_resume() -> Result<()> {
        let db = fixture()?;
        let mut rows = entries(&db)?;
        let prices = prices(&db)?;
        let plan = Plan::new(&rows, &prices);
        let e = rows.iter_mut().find(|e| e.pick.fetch().is_some()).unwrap();
        e.skip(&db)?;
        assert!(plan.approve(&db, false).is_err());
        assert!(entries(&db)?.iter().all(|r| !r.page()));
        let alt = choices(&e.req)
            .into_iter()
            .find(|c| c.source == "SC fallback")
            .unwrap();
        e.change(&db, Pick::new(alt))?;
        assert!(skipped(&db, e.id())?);
        queue::edit(&db, e.id(), "Better title")?;
        crate::transfers::Scheduler::new(&db, false)?;
        let mut latest = entries(&db)?;
        let item = latest.iter_mut().find(|r| r.id() == e.id()).unwrap();
        assert_eq!(item.state, "skip");
        item.toggle(&db)?;
        assert!(!skipped(&db, e.id())?);
        Ok(())
    }
    #[test]
    fn prevent_stale_queued_work_without_running_a_command() -> Result<()> {
        let db = fixture()?;
        let p = prices(&db)?;
        Plan::new(&entries(&db)?, &p).approve(&db, false)?;
        crate::transfers::Scheduler::new(&db, false)?;
        let mut rows = entries(&db)?;
        let song = rows.iter_mut().find(|e| e.pick.fetch().is_some()).unwrap();
        assert_eq!(song.state, "queued");
        let id = song.id();
        let peer = song.pick.key().starts_with("soulseek:");
        let home = tempfile::tempdir()?;
        let mut job = None;
        assert!(Job::tick(&mut job, &db, home.path(), true).is_none());
        queue::edit(&db, id, "New title")?;
        assert!(next(&db, home.path(), peer, |_, _| panic!("stale fetch")).is_err());
        assert!(!home.path().join("Library").exists());
        assert!(next(&db, home.path(), peer, |_, _| panic!("stale fetch"))?.is_none());
        Ok(())
    }
    #[test]
    fn direct_links_and_mismatches_require_the_right_route() -> Result<()> {
        let db = fixture()?;
        let mut r = entries(&db)?
            .into_iter()
            .find(|e| e.pick.fetch().is_some())
            .unwrap()
            .req;
        r.offer.as_mut().unwrap().hits[0].duration_secs = Some(240);
        assert_eq!(propose(&r).1, "review");
        for url in [
            "https://hypeddit.com/album",
            "https://127.0.0.1/music.wav",
            "https://example.org/download.zip",
            "http://example.org/file.mp3",
        ] {
            r.meta.as_mut().unwrap().buy = Some(url.into());
            assert!(propose(&r).0.fetch().is_none())
        }
        r.meta.as_mut().unwrap().buy = Some("https://artist.example.org/files/track.flac".into());
        assert!(propose(&r).0.fetch().is_some());
        Ok(())
    }

    #[test]
    fn soundcloud_free_download_is_prioritized_and_strictly_original_only() -> Result<()> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        let mut link = Link::parse("https://soundcloud.com/artist/free-track")?;
        link.soundcloud_id = Some("track:42".into());
        link.meta = Some(crate::discovery::Meta {
            title: "Free Track".into(),
            artist: "Artist".into(),
            uploader: "Artist".into(),
            seconds: 210,
            buy: Some("https://artist.bandcamp.com/track/free-track".into()),
            count: 0,
            sc_free_download: true,
        });
        db.save(&[link])?;
        let mut req = queue::requests(&db)?.pop().unwrap();
        req.offer = Some(crate::discovery::Offer {
            url: Some("https://artist.bandcamp.com/track/free-track".into()),
            text: "1 Bandcamp · 1 Soulseek".into(),
            hits: vec![
                crate::shop::Hit {
                    backend: "bandcamp".into(),
                    url: "https://artist.bandcamp.com/track/free-track".into(),
                    kind: "track".into(),
                    artist: "Artist".into(),
                    title: "Free Track".into(),
                    duration_secs: Some(210),
                    price: "$2 USD".into(),
                    ..Default::default()
                },
                crate::shop::Hit {
                    backend: "soulseek".into(),
                    item_ref: "soulseek:100:1411:peer:Artist - Free Track.flac".into(),
                    kind: "track".into(),
                    artist: "Artist".into(),
                    title: "Free Track".into(),
                    formats: Some(vec!["FLAC".into()]),
                    duration_secs: Some(210),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });

        // Without SoundCloud cookies: prioritized #1, opens page in browser, suggests cookies.
        let (pick_no_auth, state_no_auth) = propose_with_sc_auth(&req, false);
        assert_eq!(state_no_auth, "pick");
        let c_no_auth = pick_no_auth.choice.as_ref().unwrap();
        assert_eq!(c_no_auth.source, "SC Free DL");
        assert_eq!(c_no_auth.provider(), Some("SC Free DL"));
        assert_eq!(
            c_no_auth.url.as_deref(),
            Some("https://soundcloud.com/artist/free-track")
        );
        assert!(c_no_auth.fetch.is_none());
        assert!(c_no_auth.label.contains("cookies"));
        assert_eq!(price_label(&pick_no_auth, &Prices::new()), "Free");

        // With SoundCloud cookies: prioritized #1, auto-fetches with --original-only, still has page URL.
        let (pick_auth, state_auth) = propose_with_sc_auth(&req, true);
        assert_eq!(state_auth, "pick");
        let c_auth = pick_auth.choice.as_ref().unwrap();
        assert_eq!(c_auth.source, "SC Free DL");
        assert_eq!(
            c_auth.url.as_deref(),
            Some("https://soundcloud.com/artist/free-track")
        );
        let sel = c_auth.fetch.as_ref().unwrap();
        assert_eq!(sel.format, "original");
        let cmd = sel.command(std::path::Path::new("/tmp/out"))?;
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"--original-only".to_owned()), "got {args:?}");

        // Meanwhile SC fallback remains available without --original-only.
        let fallback = crate::offers::choices_with_sc_auth(&req, true)
            .into_iter()
            .find(|c| c.source == "SC fallback")
            .unwrap();
        let fb_cmd = fallback
            .fetch
            .as_ref()
            .unwrap()
            .command(std::path::Path::new("/tmp/out"))?;
        let fb_args: Vec<_> = fb_cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!fb_args.contains(&"--original-only".to_owned()));

        // Approving without cookies creates a browser approval with the cookie hint note.
        let rows = entries(&db)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].provider(), Some("SC Free DL"));
        Plan::new(&rows, &Prices::new()).approve(&db, false)?;
        let approved = entries(&db)?;
        assert_eq!(approved[0].state, "browser");
        assert!(approved[0].note.contains("cookies"));
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn switch_release(e: &mut Entry, db: &Inbox, prices: &Prices) -> Result<()> {
    if let Some(track) = e.pick.track.clone() {
        return e.change(db, Pick::new(track));
    }
    let link = e
        .pick
        .bc()
        .filter(|v| v.contains("/track/"))
        .context("Select a Bandcamp track first")?;
    let url = prices
        .get(&link)
        .context("Looking up the release · try again shortly")?
        .album
        .as_ref()
        .context("No containing release found · check in browser")?;
    let mut p = Pick::new(Choice::page(
        "BC album",
        &format!("Containing album for {}", e.req.label()),
        url,
    ));
    p.track = e.pick.choice.clone();
    e.change(db, p)
}
