//! The session lock gives one live dispatcher ownership of the SQLite queue.
//! Keep every approval durable. Dropping this dispatcher stops only local work.
use crate::{
    acquire::{FetchCommand, Job, Selection},
    batch::{self, Pick},
    catalog,
    inbox::Inbox,
    queue::Request,
    remote,
};
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    thread::{self, JoinHandle},
};

const LIMIT: usize = 3;
const PAUSED: &str = "downloads_paused";

pub struct Scheduler {
    command: FetchCommand,
    cancel_peer: fn(&str, remote::Stop) -> Result<bool>,
    slots: [Option<Job>; 2 * LIMIT],
    preview: bool,
    paused: bool,
    waiting: i64,
    saved: HashSet<i64>,
    stopping: HashMap<i64, JoinHandle<Result<bool>>>,
}

fn recover(db: &Inbox) -> Result<()> {
    // Older versions also left running rows, without an attempt field.
    db.0.execute(
        "UPDATE batch SET state='queued',note='Interrupted · resuming approved source',
        pick=json_set(pick,'$.attempt',coalesce(json_extract(pick,'$.attempt'),1))
        WHERE state='running'",
        [],
    )?;
    Ok(())
}

impl Scheduler {
    pub fn new(db: &Inbox, preview: bool) -> Result<Self> {
        let paused = catalog::setting(db, PAUSED)?.as_deref() == Some("1");
        if !preview {
            let tx = db.writer()?;
            recover(db)?;
            tx.commit()?;
        }
        Ok(Self {
            command: Selection::command,
            cancel_peer: remote::stop,
            slots: Default::default(),
            preview,
            paused,
            waiting: 0,
            saved: HashSet::new(),
            stopping: HashMap::new(),
        })
    }
    pub fn live(&self, id: i64) -> Option<&Job> {
        self.slots.iter().flatten().find(|j| j.id() == id)
    }
    pub fn paused(&self) -> bool {
        self.paused
    }
    pub fn summary(&self) -> String {
        if self.preview {
            return "Preview · downloads disabled".into();
        }
        let count = |slots: &[Option<Job>]| slots.iter().flatten().count();
        let mut s = if self.paused {
            format!("Paused · {} waiting", self.waiting)
        } else {
            format!(
                "SC/direct {}/{LIMIT} · Soulseek {}/{LIMIT} · {} waiting · {} saved",
                count(&self.slots[..LIMIT]),
                count(&self.slots[LIMIT..]),
                self.waiting,
                self.saved.len()
            )
        };
        if !self.stopping.is_empty() {
            s += &format!(" · stopping {} on slskd", self.stopping.len())
        }
        s
    }
    #[cfg(test)]
    pub fn tick(&mut self, db: &Inbox, home: &Path) -> Option<String> {
        let (note, error) = self.poll(db, home);
        error.or(note)
    }
    pub fn poll(&mut self, db: &Inbox, home: &Path) -> (Option<String>, Option<String>) {
        if self.preview {
            return (None, None);
        }
        match self.advance(db, home) {
            Ok(outcome) => outcome,
            Err(e) => (None, Some(format!("Downloads · {e:#}"))),
        }
    }
    fn advance(&mut self, db: &Inbox, home: &Path) -> Result<(Option<String>, Option<String>)> {
        let mut message = None;
        let mut error = None;
        let finished: Vec<_> = self
            .stopping
            .iter()
            .filter(|(_, w)| w.is_finished())
            .map(|(&id, _)| id)
            .collect();
        for id in finished {
            let result = self.stopping.remove(&id).unwrap().join();
            let note = match result {
                Ok(Ok(true)) => "Stopped on slskd",
                _ => {
                    error = Some("Stopped locally; check slskd".to_string());
                    "Remote stop unconfirmed; check slskd"
                }
            };
            db.0.execute(
                "UPDATE batch SET note=?2 WHERE id=?1 AND state IN ('skip','queued')",
                params![id, note],
            )?;
        }
        for slot in &mut self.slots {
            let Some(id) = slot.as_ref().map(Job::id) else {
                continue;
            };
            if let Some(msg) = Job::tick(slot, db, home, false) {
                if slot.is_none() {
                    let state: Option<String> = db
                        .0
                        .query_row("SELECT state FROM batch WHERE id=?1", [id], |r| r.get(0))
                        .ok();
                    if state.as_deref() == Some("saved") {
                        self.saved.insert(id);
                    } else if state.as_deref() == Some("failed") {
                        error = Some(format!("Download failed · {msg}"));
                    }
                }
                message = Some(msg);
            }
        }
        if !self.paused {
            for (peer, lane) in self.slots.chunks_mut(LIMIT).enumerate() {
                // Avoid reattaching while a previous cancellation is in flight.
                if peer == 1 && !self.stopping.is_empty() {
                    continue;
                }
                for slot in lane.iter_mut().filter(|s| s.is_none()) {
                    match batch::next(db, home, peer == 1, self.command) {
                        Ok(Some(job)) => {
                            *slot = Some(job);
                            message.get_or_insert_with(String::new);
                        }
                        Ok(None) => break,
                        Err(e) => {
                            error = Some(format!("Fetch · {e:#}"));
                            break;
                        }
                    }
                }
            }
        }
        self.waiting =
            db.0.query_row("SELECT count(*) FROM batch WHERE state='queued'", [], |r| {
                r.get(0)
            })?;
        Ok((message, error))
    }
    pub fn retry(&self, db: &Inbox, prior: &batch::Entry) -> Result<String> {
        self.approve_one(db, &prior.req, prior.pick.clone(), true)
    }
    fn approve_one(&self, db: &Inbox, r: &Request, pick: Pick, retry: bool) -> Result<String> {
        ensure!(
            !self.preview && pick.fetch().is_some(),
            "Downloads disabled"
        );
        let tx = db.writer()?;
        let mut rows = batch::entries(db)?;
        let current_prices = batch::prices(db)?;
        let coverage = pick.coverage();
        ensure!(
            !rows
                .iter()
                .any(|e| e.locked() && !e.pick.coverage().is_disjoint(&coverage)),
            "Already queued or saved"
        );
        let idx = rows
            .iter()
            .position(|e| e.id() == r.item.id)
            .context("Already acquired or no longer wanted")?;
        ensure!(
            !rows.iter().any(|other| {
                other.id() != r.item.id
                    && (other.locked() || other.page())
                    && batch::album_covers(other, &rows[idx], &current_prices)
            }),
            "Already covered by an approved album"
        );
        let e = &mut rows[idx];
        ensure!(
            batch::signature(&e.req) == batch::signature(r),
            "Discovery changed · review again"
        );
        ensure!(!e.covered(), "Already covered by an approved album");
        if retry {
            ensure!(
                matches!(e.state.as_str(), "skip" | "failed") && e.pick == pick,
                "Selection changed · review again"
            );
        } else {
            ensure!(
                !e.locked() && e.state != "skip" && !e.page(),
                "Already approved or manual only"
            );
        }
        e.pick = pick;
        e.pick.covered_by = None;
        e.set(db, "queued", "")?;
        if e.pick.is_album() {
            batch::cover_album_siblings(db, &[e.clone()], &current_prices)?;
        }
        tx.commit()?;
        Ok(if self.paused { "Queued (paused)" } else { "Queued" }.into())
    }
    pub fn toggle_pause(&mut self, db: &Inbox) -> Result<String> {
        ensure!(!self.preview, "Preview · queue disabled");
        let tx = db.writer()?;
        let pause = !self.paused;
        db.0.execute(
            "INSERT OR REPLACE INTO settings(key,value) VALUES(?1,?2)",
            params![PAUSED, if pause { "1" } else { "0" }],
        )?;
        if pause {
            recover(db)?;
            db.0.execute(
                "UPDATE batch SET note='Paused' WHERE state='queued'",
                [],
            )?;
        } else {
            db.0.execute("UPDATE batch SET note='' WHERE state='queued'", [])?;
        }
        tx.commit()?;
        self.paused = pause;
        if pause {
            self.stop_local(&HashSet::from_iter(
                self.slots.iter().flatten().map(Job::id),
            ));
        }
        Ok(if pause {
            "Downloads paused"
        } else {
            "Downloads resumed"
        }
        .into())
    }

    #[cfg(test)]
    pub fn outstanding(db: &Inbox) -> Result<HashSet<i64>> {
        let mut stmt =
            db.0.prepare("SELECT id FROM batch WHERE state IN ('queued','running')")?;
        Ok(stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn cancel(&mut self, db: &Inbox, ids: &HashSet<i64>) -> Result<String> {
        ensure!(!self.preview, "Enable Live to cancel");
        let tx = db.writer()?;
        let mut stopped = HashSet::new();
        let mut pending = Vec::new();
        for id in ids {
            // A job may have finished while the confirmation was open.
            let count = tx.execute(
                "UPDATE batch SET state='skip',note='Cancelled'
                WHERE id=?1 AND state IN ('queued','running')",
                [id],
            )?;
            if count == 0 {
                continue;
            }
            stopped.insert(*id);
            batch::release_covered(db, *id, "Album cancelled · review again")?;
            if !self.paused && self.live(*id).is_none() && !self.stopping.contains_key(id) {
                let json: String =
                    tx.query_row("SELECT pick FROM batch WHERE id=?1", [id], |r| r.get(0))?;
                if serde_json::from_str::<serde_json::Value>(&json)?["attempt"].is_number()
                    && let Ok((s, _)) = batch::resume_pick(&json)
                    && s.target.starts_with("soulseek:")
                {
                    if s.album.is_some() {
                        let pick: serde_json::Value = serde_json::from_str(&json)?;
                        if let Some(target) = pick["album_active"].as_str()
                            && s.album
                                .iter()
                                .any(|a| a.tracks.iter().any(|t| t.target == target))
                        {
                            pending.push((*id, target.to_owned()));
                        }
                    } else {
                        pending.push((*id, s.target));
                    }
                }
            }
        }
        tx.commit()?;
        self.stop_local(&stopped);
        for (id, target) in pending {
            self.stop_remote(id, target)
        }
        Ok(format!("{} cancelled", stopped.len()))
    }
    fn stop_remote(&mut self, id: i64, target: String) {
        let cancel = self.cancel_peer;
        self.stopping.insert(
            id,
            thread::spawn(move || cancel(&target, remote::Stop::Manual)),
        );
    }
    fn stop_local(&mut self, ids: &HashSet<i64>) {
        for i in 0..self.slots.len() {
            if self.slots[i]
                .as_ref()
                .is_some_and(|j| ids.contains(&j.id()))
            {
                let job = self.slots[i].take().unwrap();
                let id = job.id();
                let target = job.target().to_owned();
                drop(job);
                if target.starts_with("soulseek:") {
                    self.stop_remote(id, target)
                }
            }
        }
    }
}
impl Drop for Scheduler {
    fn drop(&mut self) {
        for slot in &mut self.slots {
            *slot = None;
        }
        for (_, worker) in self.stopping.drain() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{inbox::Link, offers::Choice};
    use rusqlite::Connection;
    use std::time::Duration;

    fn mock(db: &Inbox) -> Result<Scheduler> {
        let mut s = Scheduler::new(db, false)?;
        s.command = |_, _| Ok(crate::platform::test_cmd::sleep_60());
        s.cancel_peer = |target, reason| {
            assert_eq!(reason, remote::Stop::Manual);
            assert!(target.starts_with("soulseek:"));
            Ok(true)
        };
        Ok(s)
    }
    fn fixture() -> Result<Inbox> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        for i in 1..=8 {
            let link = Link::parse(&format!("https://soundcloud.com/demo/song-{i}"))?;
            db.save(&[link])?;
        }
        for mut e in batch::entries(&db)? {
            let id = e.id();
            e.pick = Pick::new(Choice {
                source: "Test".into(),
                label: e.req.label(),
                detail: String::new(),
                url: None,
                fetch: Some(Selection {
                    target: if id <= 4 {
                        e.req.item.url.clone()
                    } else {
                        format!("soulseek:42:0:peer{id}:file.wav")
                    },
                    format: "WAV".into(),
                    duration: 1,
                    album: None,
                    backups: if id <= 4 {
                        vec![]
                    } else {
                        vec![format!("soulseek:42:0:spare{id}:file.wav")]
                    },
                }),
            });
            e.set(&db, "queued", "")?;
        }
        Ok(db)
    }
    fn state(db: &Inbox, id: i64) -> Result<String> {
        Ok(db
            .0
            .query_row("SELECT state FROM batch WHERE id=?1", [id], |r| r.get(0))?)
    }
    #[test]
    fn independent_lanes_refill_and_resume_the_right_peer() -> Result<()> {
        let db = fixture()?;
        let home = tempfile::tempdir()?;
        let path = home.path();
        batch::record_attempt(&db, 5, 2)?;
        let mut preview = Scheduler::new(&db, true)?;
        assert!(preview.tick(&db, path).is_none());
        assert!(preview.toggle_pause(&db).is_err());
        assert!(preview.cancel(&db, &Scheduler::outstanding(&db)?).is_err());
        assert_eq!(state(&db, 5)?, "running");
        let mut s = mock(&db)?;
        assert_eq!(state(&db, 5)?, "queued");
        s.advance(&db, path)?;
        assert_eq!(s.waiting, 2);
        for id in [1, 2, 3, 5, 6, 7] {
            assert!(s.live(id).is_some())
        }
        assert!(s.live(5).unwrap().target().contains("spare5"));
        s.cancel(&db, &HashSet::from([1]))?;
        s.advance(&db, path)?;
        assert!(s.live(4).is_some() && s.live(8).is_none());
        assert_eq!(state(&db, 1)?, "skip");
        drop(s);
        let mut s = mock(&db)?;
        s.advance(&db, path)?;
        assert!(s.live(5).unwrap().target().contains("spare5"));
        assert!(s.live(1).is_none());
        s.toggle_pause(&db)?;
        assert!(!s.slots.iter().any(Option::is_some));
        assert_eq!(s.stopping.len(), 3);
        drop(s);
        let mut s = mock(&db)?;
        s.advance(&db, path)?;
        assert!(s.paused() && s.waiting == 7 && s.live(5).is_none());
        s.toggle_pause(&db)?;
        s.advance(&db, path)?;
        assert_eq!(s.slots.iter().flatten().count(), 6);
        assert!(s.live(5).unwrap().target().contains("spare5"));
        Ok(())
    }

    #[test]
    fn cancel_all_is_scoped_and_retry_reapproves_only_one() -> Result<()> {
        let db = fixture()?;
        let mut s = mock(&db)?;
        batch::finish(&db, 1, "browser", "")?;
        batch::finish(&db, 2, "failed", "")?;
        let ids = Scheduler::outstanding(&db)?;
        batch::finish(&db, 3, "saved", "")?;
        s.cancel(&db, &ids)?;
        assert!(s.stopping.is_empty()); // no remote requests for unstarted rows
        assert_eq!(state(&db, 1)?, "browser");
        assert_eq!(state(&db, 2)?, "failed");
        assert_eq!(state(&db, 3)?, "saved");
        let s = mock(&db)?;
        assert!(Scheduler::outstanding(&db)?.is_empty());
        let row = batch::entries(&db)?
            .into_iter()
            .find(|e| e.id() == 4)
            .unwrap();
        s.retry(&db, &row)?;
        assert!(s.retry(&db, &row).is_err());
        assert_eq!(Scheduler::outstanding(&db)?, HashSet::from([4]));
        Ok(())
    }

    #[test]
    fn writer_retries_a_competing_inventory_lock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.sqlite");
        let db = Inbox::init(Connection::open(&path)?)?;
        db.0.busy_timeout(Duration::ZERO)?;
        let other = Connection::open(&path)?;
        other.execute_batch("BEGIN IMMEDIATE")?;
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(35));
            other.execute_batch("COMMIT")
        });
        let tx = db.writer()?;
        tx.execute("INSERT INTO settings VALUES('test','yes')", [])?;
        tx.commit()?;
        worker.join().unwrap()?;
        assert_eq!(catalog::setting(&db, "test")?.as_deref(), Some("yes"));
        Ok(())
    }
}
