use crate::{
    archive, bandcamp,
    batch::{self, Pick, Plan},
    cart,
    catalog::{self, Watch},
    config::{self, Settings},
    downloads::Downloads,
    inbox::{Inbox, Link},
    offers::{self, Choice},
    peer_album,
    queue::{self, Group},
    session, sources, state_dir,
    transfers::Scheduler,
};
use anyhow::{Context, Result, anyhow, ensure};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::AtomicI64, mpsc},
    thread,
    time::{Duration, Instant},
};

const LIVE: &str = "discovery_live";
const PREFS: &str = "discovery_settings";
const DB: &str = "library.sqlite";
#[cfg(target_os = "macos")]
const LEGACY: &str = "Library/Application Support/Magpie";

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum BatchEdit {
    Source { source: String, target: Option<i64> },
    Offer { target: i64, option: usize },
    Amount { target: i64, amount: String },
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    SetLive {
        enabled: bool,
    },
    SaveSettings {
        profile: String,
        #[serde(default)]
        soundcloud_playlist: String,
        #[serde(default)]
        link_inbox: String,
        singles: String,
        albums: String,
        downloads: String,
        playlist: String,
    },
    Sync {
        older: bool,
    },
    SyncAll,
    ScanDownloads,
    Add {
        #[serde(alias = "url", deserialize_with = "music_links")]
        links: Vec<Link>,
    },
    Inspect {
        id: i64,
    },
    RefreshOffers {
        id: i64,
    },
    RefreshAllOffers,
    Album {
        id: i64,
        option: usize,
    },
    Batch {
        ids: Vec<i64>,
        token: String,
        edit: Option<BatchEdit>,
    },
    Approve {
        token: String,
    },
    Manual {
        id: i64,
    },
    Retry {
        id: i64,
    },
    Cancel {
        id: i64,
    },
    Pause,
    AddToCart {
        items: Vec<cart::Item>,
    },
    StopCart,
    Exclude {
        key: String,
    },
    ReviewFile {
        key: String,
    },
    ReviewArchive {
        path: String,
        keep: bool,
    },
    Match {
        id: i64,
        path: String,
    },
    SearchLocal {
        id: Option<i64>,
        #[serde(default)]
        query: String,
    },
    Edit {
        id: i64,
        title: String,
    },
    SearchSoulseek {
        id: i64,
        query: String,
    },
    DismissMatch {
        key: String,
    },
}

// Validate before enqueueing so the editor can show errors without losing the paste.
fn music_links<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Vec<Link>, D::Error> {
    use serde::de::Error;

    Link::parse_lines(&String::deserialize(input)?).map_err(D::Error::custom)
}

enum Command {
    Action(Action),
    Stop(mpsc::SyncSender<()>),
}

pub struct Discovery {
    commands: mpsc::Sender<Command>,
    snapshot: Arc<Mutex<String>>,
}

impl Discovery {
    pub fn start() -> Self {
        let (commands, receiver) = mpsc::channel();
        let snapshot = Arc::new(Mutex::new("{}".into()));
        let output = snapshot.clone();
        if let Err(error) = thread::Builder::new()
            .name("discovery".into())
            .spawn(move || {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run(receiver, &output)
                })) {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => publish(&output, json!({ "status": format!("{e:#}") })),
                    Err(payload) => {
                        let msg = payload
                            .downcast_ref::<&str>()
                            .copied()
                            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                            .unwrap_or("unexpected panic");
                        publish(&output, json!({ "status": format!("Discovery error: {msg}") }));
                    }
                }
            })
        {
            publish(&snapshot, json!({ "status": error.to_string() }));
        }
        Self { commands, snapshot }
    }

    pub fn command(&self, input: &str) -> Result<()> {
        self.commands
            .send(Command::Action(serde_json::from_str(input)?))
            .map_err(|_| anyhow!("Discovery stopped. Reopen Rekord Ripper."))
    }

    pub fn stop(&self) {
        let (done, acknowledgement) = mpsc::sync_channel(0);
        if self.commands.send(Command::Stop(done)).is_ok() {
            let _ = acknowledgement.recv_timeout(Duration::from_millis(1500));
        }
    }

    pub fn snapshot(&self) -> String {
        self.snapshot.lock().unwrap().clone()
    }
}

fn publish(output: &Mutex<String>, snapshot: Value) {
    *output.lock().unwrap() = snapshot.to_string();
}

struct Review {
    token: String,
    plan: Plan,
    items: Vec<Value>,
    price_error: bool,
    price_error_detail: Option<String>,
    cart_items: Vec<cart::Item>,
}

impl Review {
    fn build(
        token: String,
        entries: &[batch::Entry],
        prices: &batch::Prices,
        selected: &HashSet<i64>,
        price_error: bool,
        price_error_detail: Option<String>,
    ) -> Self {
        let plan = Plan::selected(entries, prices, selected);
        let covered = plan.covered.iter().copied().collect::<HashSet<_>>();
        let included = plan
            .work
            .iter()
            .map(batch::Entry::id)
            .chain(plan.retries.iter().map(|item| item.id))
            .collect::<HashSet<_>>();
        let items = entries.iter().filter(|e| selected.contains(&e.id()))
            .map(|e| {
                let is_covered = e.covered() || covered.contains(&e.id());
                let show_price = included.contains(&e.id()) || e.page();
                json!({
                    "id":e.id(), "title":e.req.label(), "provider":e.provider(),
                    "sources":e.providers(), "offer":e.pick.choice.as_ref().map(|c| &c.label),
                    "price":if show_price { batch::price_label(&e.pick, prices) } else { String::new() },
                    "covered":is_covered, "included":included.contains(&e.id()),
                    "approved":e.page(), "editable":e.editable() && !is_covered, "state":e.state,
                    "offer_warning": e.req.offer.as_ref().and_then(|o| o.warning_summary()),
                    "page": e.page().then(|| e.pick.choice.as_ref().and_then(|c| c.url.as_deref())).flatten(),
                    "open_url": e.pick.choice.as_ref().and_then(|c| c.url.as_deref()),
                    "sc_cookies_hint": e.provider() == Some("SC Free DL") && e.pick.fetch().is_none()
                })
            }).collect();
        let cart_items = plan
            .work
            .iter()
            .filter_map(|entry| cart::Item::from_entry(entry, prices))
            .chain(plan.retries.iter().cloned())
            .collect();
        Self {
            token,
            plan,
            items,
            price_error,
            price_error_detail,
            cart_items,
        }
    }

    fn ready(&self) -> bool {
        (!self.plan.work.is_empty() || !self.plan.retries.is_empty()) && !self.price_error
    }

    // The approved items and their original prices stay fixed. The display-only
    // conversion may finish after the first snapshot reaches the review sheet.
    fn snapshot<'a>(&self, load_rates: impl FnOnce() -> Option<&'a bandcamp::Rates>) -> Value {
        let plan = &self.plan;
        let total = if plan.totals.is_empty() && plan.unknown == 0 {
            String::new()
        } else {
            plan.usd_total(plan.needs_fx().then(load_rates).flatten())
        };
        json!({
            "token": self.token, "summary": plan.summary(), "total": total,
            "cart_count":self.cart_items.len(), "approval_count": plan.work.len(), "ready": self.ready(), "price_error": self.price_error, "price_error_detail": self.price_error_detail, "items": self.items,
        })
    }
}

struct Engine {
    home: PathBuf,
    db: Inbox,
    configured: bool,
    live: bool,
    scheduler: Scheduler,
    legacy_lock: Option<File>,
    watch: Watch,
    link_watch: sources::LinkWatch,
    downloads: Downloads,
    status: String,
    error_seq: u64,
    error: Option<(u64, String)>,
    sync_issues: Vec<String>,
    library_status: String,
    library_error: Option<String>,
    cart: cart::Worker,
    inspected: Option<i64>,
    offers: Vec<Choice>,
    local_search: Option<(i64, String, Vec<queue::LocalMatch>)>,
    local_library_cache: Option<(u64, Instant, Vec<catalog::Local>)>,
    plan: Option<Review>,
    plan_selected: HashSet<i64>,
    review_error: Option<Value>,
    lookup: Option<thread::JoinHandle<Result<String>>>,
    soulseek_search: Option<(
        i64,
        String,
        thread::JoinHandle<Result<crate::discovery::Offer>>,
    )>,
    source_sync: Option<thread::JoinHandle<Result<(String, Vec<String>)>>>,
    sync_pending: bool,
    settings_error: String,
    priority: Arc<AtomicI64>,
    scan_at: Instant,
    next_lookup: Instant,
}

fn legacy_lock(home: &Path) -> Result<Option<File>> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = home;
        return Ok(None);
    }
    #[cfg(target_os = "macos")]
    {
        let dir = home.join(LEGACY);
        if !dir.is_dir() {
            return Ok(None);
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("session.lock"))?;
        file.try_lock()
            .context("Close the other instance before enabling Live.")?;
        Ok(Some(file))
    }
}

fn run(commands: mpsc::Receiver<Command>, output: &Mutex<String>) -> Result<()> {
    let home = crate::platform::user_home()?;
    let dir = state_dir(&home);
    fs::create_dir_all(&dir)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("session.lock"))?;
    lock.try_lock()
        .context("Discovery is already open in another process.")?;
    let db = Inbox::init(Connection::open(dir.join(DB))?)?;
    let config = catalog::setting(&db, PREFS)?;
    let configured = config.is_some();
    if let Some(settings) = config {
        config::set(serde_json::from_str(&settings)?);
    }
    let scheduler = Scheduler::new(&db, true)?;
    let mut engine = Engine {
        home,
        db,
        configured,
        live: false,
        scheduler,
        legacy_lock: None,
        watch: Watch::default(),
        link_watch: sources::LinkWatch::default(),
        downloads: Downloads::default(),
        cart: cart::Worker::default(),
        status: String::new(),
        error_seq: 0,
        error: None,
        sync_issues: Vec::new(),
        library_status: String::new(),
        library_error: None,
        inspected: None,
        offers: Vec::new(),
        local_search: None,
        local_library_cache: None,
        plan: None,
        plan_selected: HashSet::new(),
        review_error: None,
        lookup: None,
        soulseek_search: None,
        source_sync: None,
        sync_pending: false,
        settings_error: String::new(),
        priority: Arc::new(AtomicI64::new(0)),
        scan_at: Instant::now(),
        next_lookup: Instant::now(),
    };
    if configured {
        if catalog::setting(&engine.db, LIVE)?.as_deref() == Some("1")
            && let Err(e) = engine.set_live(true)
        {
            engine.record_sync_issue(format!("Live paused · {e:#}"));
        }
        engine.start_sync(sources::LikeMode::Recent);
    }
    let mut last_publish = Instant::now();
    publish(output, engine.view()?);
    loop {
        let mut changed = false;
        let first = match commands.recv_timeout(Duration::from_millis(250)) {
            Ok(cmd) => Some(cmd),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        };
        let mut next = first;
        while let Some(cmd) = next {
            match cmd {
                Command::Stop(done) => {
                    drop(engine);
                    let _ = done.send(());
                    return Ok(());
                }
                Command::Action(action) => {
                    let saving = matches!(action, Action::SaveSettings { .. });
                    let enabling_live = matches!(action, Action::SetLive { enabled: true });
                    let review_token = match &action {
                        Action::Batch { token, .. } => Some(token.clone()),
                        Action::Inspect { .. } | Action::Album { .. } => {
                            engine.review_error = None;
                            engine.plan.as_ref().map(|review| review.token.clone())
                        }
                        _ => None,
                    };
                    match engine.handle(action) {
                        Ok(note) => {
                            if saving {
                                engine.settings_error.clear();
                                engine.error = None;
                                engine.library_error = None;
                            }
                            if enabling_live {
                                engine.error = None;
                                engine.library_error = None;
                            }
                            if let Some(note) = note {
                                engine.status = note;
                            }
                        }
                        Err(e) => {
                            let message = format!("{e:#}");
                            engine.record_error(message.clone());
                            if let Some(token) = review_token {
                                engine.review_error =
                                    Some(json!({"token":token,"message":message}));
                            }
                            if saving {
                                engine.settings_error = message;
                            }
                        }
                    }
                    changed = true;
                }
            }
            next = commands.try_recv().ok();
        }
        engine.tick();
        if changed || last_publish.elapsed() >= Duration::from_secs(1) {
            match engine.view() {
                Ok(view) => publish(output, view),
                Err(e) => publish(output, json!({"status": format!("{e:#}")})),
            }
            last_publish = Instant::now();
        }
    }
}

impl Engine {
    fn record_sync_issue(&mut self, message: String) {
        if self.sync_issues.contains(&message) {
            return;
        }
        self.sync_issues.push(message);
        if self.sync_issues.len() > 50 {
            self.sync_issues.remove(0);
        }
    }

    fn record_error(&mut self, message: String) {
        self.error_seq += 1;
        self.status.clone_from(&message);
        self.error = Some((self.error_seq, message));
    }

    fn set_live(&mut self, enabled: bool) -> Result<()> {
        if enabled == self.live {
            return Ok(());
        }
        if enabled {
            ensure!(self.configured, "Set up Discovery first.");
            let lock = legacy_lock(&self.home)?;
            let settings = config::get();
            settings.validate(&self.home)?;
            for path in settings.folders(&self.home) {
                fs::create_dir_all(&path)
                    .with_context(|| format!("Creating folder {}", path.display()))?;
                ensure!(
                    crate::platform::same_canonical_path(&path)
                        .with_context(|| format!("Checking folder {}", path.display()))?,
                    "Check folder {}",
                    path.display()
                );
            }
            // Establish the review backlog before enabling automatic imports.
            catalog::scan(&mut self.db, &self.home)?;
            self.scheduler = Scheduler::new(&self.db, false)?;
            self.legacy_lock = lock;
        } else {
            self.cart.cancel();
            self.scheduler = Scheduler::new(&self.db, true)?;
            self.legacy_lock = None;
        }
        write_setting(&self.db, LIVE, if enabled { "1" } else { "0" })?;
        self.live = enabled;
        self.watch = Watch::default();
        self.link_watch = sources::LinkWatch::default();
        self.scan_at = Instant::now();
        Ok(())
    }

    fn start_sync(&mut self, mode: sources::LikeMode) {
        if self.source_sync.is_some() {
            self.sync_pending |= mode == sources::LikeMode::Recent;
            return;
        }
        let settings = config::get();
        let playlist = settings
            .soundcloud_playlist
            .filter(|_| mode == sources::LikeMode::Recent);
        if settings.soundcloud.is_none() && playlist.is_none() {
            return;
        }
        let db = state_dir(&self.home).join(DB);
        self.source_sync = Some(thread::spawn(move || {
            let mut db = Inbox::init(Connection::open(db)?)?;
            let mut notes = Vec::new();
            let mut errors = Vec::new();
            if let Some(profile) = settings.soundcloud {
                match sources::sync_likes(&mut db, &profile, mode) {
                    Ok(report) => {
                        let tail = if report.exhausted {
                            " · End of public likes"
                        } else {
                            ""
                        };
                        notes.push(format!("Likes · {}{tail}", report.summary()));
                    }
                    Err(e) => {
                        let msg = format!("Likes · {e:#}");
                        errors.push(msg);
                    }
                }
            }
            if let Some(url) = playlist {
                match sources::sync_playlist(&mut db, &url) {
                    Ok(summary) => notes.push(summary),
                    Err(e) => {
                        let msg = format!("Playlist · {e:#}");
                        errors.push(msg);
                    }
                }
            }
            Ok((notes.join(" · "), errors))
        }));
    }

    fn tick(&mut self) {
        if let Some(err) = self.cart.take_error() {
            self.record_sync_issue(format!("Bandcamp · {err}"));
        }
        if let Some(result) = take_finished(&mut self.lookup) {
            match result {
                Ok(note) => {
                    if !note.is_empty() {
                        if let Err(e) = self.merge_offers() {
                            self.record_sync_issue(format!("Offers · {e:#}"));
                        }
                    }
                }
                Err(e) => self.record_sync_issue(format!("Offers · {e:#}")),
            }
            self.next_lookup = Instant::now() + Duration::from_secs(3);
        }
        if self
            .soulseek_search
            .as_ref()
            .is_some_and(|(_, _, h)| h.is_finished())
        {
            let (id, query, handle) = self.soulseek_search.take().unwrap();
            match handle
                .join()
                .unwrap_or_else(|_| Err(anyhow!("Soulseek search stopped.")))
            {
                Ok(slsk_offer) => {
                    if let Err(e) = self.apply_soulseek_offer(id, &query, slsk_offer) {
                        self.record_sync_issue(format!("Soulseek · {e:#}"));
                    }
                }
                Err(e) => self.record_sync_issue(format!("Soulseek · {e:#}")),
            }
        }
        if let Some(result) = take_finished(&mut self.source_sync) {
            match result {
                Ok((summary, errors)) => {
                    self.status = if summary.is_empty() {
                        String::new()
                    } else {
                        format!("SoundCloud · {summary}")
                    };
                    if !errors.is_empty() {
                        self.record_sync_issue(format!("SoundCloud · {}", errors.join(" · ")));
                    }
                }
                Err(e) => self.record_sync_issue(format!("SoundCloud · {e:#}")),
            }
            if std::mem::take(&mut self.sync_pending) {
                self.start_sync(sources::LikeMode::Recent);
            }
        }
        if !self.configured {
            return;
        }
        if self.lookup.is_none() && Instant::now() >= self.next_lookup {
            let path = state_dir(&self.home).join(DB);
            let priority = self.priority.clone();
            self.lookup = Some(thread::spawn(move || {
                let db = Inbox::init(Connection::open(path)?)?;
                Ok(session::next_lookup(&db, &priority)?.unwrap_or_default())
            }));
        }
        let (note, error) = self.scheduler.poll(&self.db, &self.home);
        if let Some(err) = error {
            self.record_sync_issue(err);
        } else if let Some(note) = note {
            self.status = note;
        }
        if Instant::now() >= self.scan_at {
            self.scan_at = Instant::now() + Duration::from_secs(5);
            match self.scan() {
                Ok(()) => self.library_error = None,
                Err(e) => {
                    let msg = format!("{e:#}");
                    self.record_sync_issue(format!("Library sync · {msg}"));
                }
            }
        }
    }

    fn scan(&mut self) -> Result<()> {
        let inbox = config::get().link_inbox;
        #[cfg(target_os = "macos")]
        {
            let shortcuts = self
                .home
                .join("Library/Mobile Documents/com~apple~CloudDocs/Shortcuts/Magpie");
            if inbox.as_deref() != Some(shortcuts.as_path())
                && let Err(e) = session::ingest(&mut self.db, &shortcuts)
            {
                self.record_sync_issue(format!("Shortcuts · {e:#}"));
            }
        }
        if self.live
            && let Some(dir) = inbox
        {
            match self.link_watch.check(&mut self.db, &dir) {
                Ok(scan) => {
                    if scan.added > 0 {
                        self.status = format!("Music URL inbox · {} links saved", scan.added);
                        self.next_lookup = Instant::now();
                    }
                    for issue in scan.issues {
                        self.record_sync_issue(issue);
                    }
                }
                Err(e) => self.record_sync_issue(format!("Music URL inbox · {e:#}")),
            }
        }
        let writable = self.live && filing_ready();
        self.library_status = self.watch.run(&mut self.db, &self.home, writable)?;
        if !self.live {
            return Ok(());
        }
        let moved = self
            .downloads
            .check(&self.home, &self.db, &self.watch.linked)?;
        if moved > 0 {
            self.library_status = self.watch.run(&mut self.db, &self.home, writable)?;
        }
        if !writable {
            self.library_status = "Waiting for Rekordbox to close before filing".into();
            return Ok(());
        }
        archive::cleanup(&self.home, &self.db)?;
        Ok(())
    }

    fn ensure_local_library_cache(&mut self, force_refresh: bool) {
        let rev = crate::library_revision();
        let stale = force_refresh
            || match &self.local_library_cache {
                Some((cached_rev, at, _)) => {
                    *cached_rev != rev || at.elapsed() > Duration::from_secs(15)
                }
                None => true,
            };
        if stale {
            let locals = crate::library::all_local_tracks().unwrap_or_default();
            self.local_library_cache = Some((rev, Instant::now(), locals));
        }
    }

    fn local_library_slice(&self) -> &[catalog::Local] {
        self.local_library_cache
            .as_ref()
            .map(|(_, _, v)| v.as_slice())
            .unwrap_or(&[])
    }

    fn handle(&mut self, action: Action) -> Result<Option<String>> {
        match action {
            Action::SetLive { enabled } => {
                self.set_live(enabled)?;
                return Ok(Some(if enabled { "Live" } else { "Preview" }.into()));
            }
            Action::SaveSettings {
                profile,
                soundcloud_playlist,
                link_inbox,
                singles,
                albums,
                downloads,
                playlist,
            } => {
                ensure!(!self.live, "Switch to Preview before changing settings.");
                let clean_folder = |raw: &str| -> PathBuf {
                    let s = raw.trim();
                    let s = s
                        .strip_prefix("~/")
                        .or_else(|| s.strip_prefix("~\\"))
                        .unwrap_or(s);
                    let trimmed = s.trim_end_matches(['/', '\\']);
                    // Preserve drive root like "D:\" if user typed "D:\"
                    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
                        PathBuf::from(format!("{trimmed}\\"))
                    } else if trimmed.is_empty() && s.starts_with('/') {
                        PathBuf::from("/")
                    } else {
                        PathBuf::from(trimmed)
                    }
                };
                let settings = Settings {
                    soundcloud: (!profile.trim().is_empty())
                        .then(|| config::profile(profile.trim()))
                        .transpose()?,
                    soundcloud_playlist: (!soundcloud_playlist.trim().is_empty())
                        .then(|| config::playlist_url(soundcloud_playlist.trim()))
                        .transpose()?,
                    link_inbox: config::link_inbox(link_inbox.trim(), &self.home)?,
                    singles: clean_folder(&singles),
                    albums: clean_folder(&albums),
                    downloads: clean_folder(&downloads),
                    playlist_prefix: (!playlist.trim().is_empty())
                        .then(|| format!("{} ", playlist.trim())),
                    ssh_host: None,
                };
                self.save_settings(settings)?;
                return Ok(Some("Discovery settings saved.".into()));
            }
            Action::Sync { older } => {
                ensure!(self.configured, "Set up Discovery first.");
                self.start_sync(if older {
                    sources::LikeMode::Older
                } else {
                    sources::LikeMode::Recent
                });
                self.scan_at = Instant::now();
            }
            Action::SyncAll => {
                ensure!(self.configured, "Set up Discovery first.");
                self.start_sync(sources::LikeMode::All);
            }
            Action::ScanDownloads => {
                ensure!(self.configured, "Set up Discovery first.");
                ensure!(self.live, "Enable Live mode to scan Browser downloads.");
                let writable = self.live && filing_ready();
                let (moved, summary) =
                    self.downloads
                        .scan_now(&self.home, &self.db, &self.watch.linked)?;
                if moved > 0 {
                    self.library_status = self.watch.run(&mut self.db, &self.home, writable)?;
                }
                return Ok(Some(summary));
            }
            Action::Add { links } => {
                let added = self.db.save(&links)?;
                self.next_lookup = Instant::now();
                return Ok(Some(format!(
                    "Added {added} · Already saved {}",
                    links.len() - added
                )));
            }
            Action::Inspect { id } => {
                self.inspected = Some(id);
                self.offers.clear();
                self.update_offers()?;
            }
            Action::RefreshOffers { id } => {
                self.db.0.execute(
                    "UPDATE details SET offer=NULL,checked=NULL WHERE id=?1",
                    [id],
                )?;
                self.update_offers()?;
                self.priority
                    .store(id, std::sync::atomic::Ordering::Relaxed);
                self.next_lookup = Instant::now();
            }
            Action::RefreshAllOffers => {
                self.db
                    .0
                    .execute("UPDATE details SET offer=NULL,checked=NULL", [])?;
                self.offers.clear();
                self.update_offers()?;
                self.next_lookup = Instant::now();
                return Ok(Some("Refreshing offers for all wanted tracks…".into()));
            }
            Action::Album { id, option } => {
                let choice = self.choice(id, option)?;
                let album = if choice.soulseek() {
                    peer_album::lookup(choice)?
                } else {
                    let url =
                        bandcamp::canonical(choice.key()).context("Choose a release first.")?;
                    let request = self.request(id)?;
                    let price = batch::lookup(&url, &request)?;
                    let album = if url.contains("/album/") {
                        url
                    } else {
                        match price.album {
                            Some(album) => album,
                            None => crate::shop::album(&url)?,
                        }
                    };
                    self.cache_quote(&album, &request)?;
                    Choice::page("BC album", "Full release", &album)
                };
                if let Some(known) = self
                    .offers
                    .iter_mut()
                    .find(|c| c.key() == album.key() && c.source == album.source)
                {
                    *known = album;
                } else {
                    self.offers.push(album);
                }
            }
            Action::Batch { ids, token, edit } => {
                self.review_error = None;
                let selected = ids.into_iter().collect::<HashSet<_>>();
                if let Some(edit) = edit {
                    self.edit_batch(&selected, edit)?;
                }
                self.plan_selected = selected.clone();
                self.plan = Some(self.review(token, &selected)?);
            }
            Action::Approve { token } => {
                ensure!(
                    self.plan
                        .as_ref()
                        .is_some_and(|r| r.token == token && r.ready()),
                    "Review the current batch first."
                );
                let review = self.plan.take().unwrap();
                ensure!(
                    review.cart_items.is_empty() || !self.cart.busy(),
                    "Wait for the current Bandcamp cart update."
                );
                let covered_siblings = review.plan.approve(&self.db, !self.live)?;
                if !review.cart_items.is_empty() {
                    self.cart.start(&self.db, review.cart_items)?;
                }
                return Ok(Some(if review.plan.work.is_empty() {
                    "Already approved.".into()
                } else if covered_siblings > 0 {
                    format!(
                        "Approved · {covered_siblings} related album {} covered.",
                        if covered_siblings == 1 { "item" } else { "items" }
                    )
                } else {
                    "Approved.".into()
                }));
            }
            Action::Manual { id } => {
                let mut entry = self.entry(id)?;
                ensure!(
                    !entry.locked() && !entry.page() && !entry.covered(),
                    "Cancel the running or approved transfer before changing its mode."
                );
                entry.toggle(&self.db)?;
                self.plan = None;
            }
            Action::Retry { id } => {
                return Ok(Some(self.scheduler.retry(&self.db, &self.entry(id)?)?));
            }
            Action::Cancel { id } => {
                return Ok(Some(self.scheduler.cancel(&self.db, &HashSet::from([id]))?));
            }
            Action::Pause => return Ok(Some(self.scheduler.toggle_pause(&mut self.db)?)),
            Action::AddToCart { items } => {
                ensure!(self.live, "Enable Live to add releases to Bandcamp.");
                let approved = cart::approved(&self.db)?;
                ensure!(
                    !items.is_empty() && items.iter().all(|item| approved.contains(item)),
                    "Approvals changed. Review the cart again."
                );
                self.cart.start(&self.db, items)?;
            }
            Action::StopCart => self.cart.cancel(),
            Action::Exclude { key } => {
                let row = self.row(&key)?;
                let excluding = row.group != Group::Excluded;
                row.toggle_excluded(&self.db)?;
                if excluding
                    && let Some(req) = &row.request
                {
                    let is_browser_album = self
                        .db
                        .0
                        .query_row(
                            "SELECT state FROM batch WHERE id=?1",
                            [req.item.id],
                            |r| r.get::<_, String>(0),
                        )
                        .ok()
                        .is_some_and(|s| matches!(s.as_str(), "browser" | "opened"));
                    if is_browser_album {
                        batch::release_covered(
                            &self.db,
                            req.item.id,
                            "Album excluded · review again",
                        )?;
                    }
                }
            }
            Action::ReviewFile { key } => {
                ensure!(self.live, "Enable Live to approve filing.");
                let row = self.row(&key)?;
                ensure!(row.hint.is_none(), "Review the candidate match first.");
                let file = row.local.context("File unavailable.")?;
                ensure!(
                    !file.file.moved && !file.file.filed,
                    "This needs relocation or is already filed."
                );
                catalog::decide(&self.db, &file, "approved")?;
                self.scan_at = Instant::now();
            }
            Action::ReviewArchive { path, keep } => {
                ensure!(self.live || keep, "Enable Live to approve archive cleanup.");
                let tx = self.db.writer()?;
                if !keep {
                    tx.execute(
                        "INSERT OR IGNORE INTO pending_zip_cleanup
                         SELECT source,stamp,files FROM archive_review WHERE source=?1",
                        [&path],
                    )?;
                }
                let removed = tx.execute("DELETE FROM archive_review WHERE source=?1", [&path])?;
                ensure!(removed == 1, "Archive has already been reviewed.");
                tx.commit()?;
                self.scan_at = Instant::now();
            }
            Action::Match { id, path } => {
                let raw = path.trim().trim_matches('"').trim_matches('\'').trim();
                let files = catalog::inventory(&self.db)?;
                let synthesized: Option<catalog::Entry>;
                let selected = if raw.is_empty() {
                    None
                } else if let Some(exact) = files
                    .iter()
                    .find(|f| f.file.path == Path::new(raw))
                {
                    Some(exact)
                } else {
                    let matched: Vec<_> = files
                        .iter()
                        .filter(|f| f.file.path.to_string_lossy().contains(raw))
                        .collect();
                    if matched.len() == 1 {
                        Some(matched[0])
                    } else {
                        // Allow matching any live local track in Rekordbox `master.db`,
                        // or directly importing an arbitrary audio file from disk (e.g. a
                        // manual browser download override) into Singles for auto-filing.
                        self.ensure_local_library_cache(false);
                        let lib_locals = self.local_library_slice();
                        let norm_target = raw.replace('\\', "/");
                        let exact_lib = lib_locals.iter().find(|l| {
                            let lp = l.path.to_string_lossy().replace('\\', "/");
                            if cfg!(windows) {
                                lp.eq_ignore_ascii_case(&norm_target)
                            } else {
                                lp == norm_target
                            }
                        });
                        let lib_choice = match exact_lib {
                            Some(l) => Some(l.clone()),
                            None => {
                                let needle = norm_target.to_lowercase();
                                let lib_matched: Vec<_> = lib_locals
                                    .iter()
                                    .filter(|l| {
                                        l.path
                                            .to_string_lossy()
                                            .replace('\\', "/")
                                            .to_lowercase()
                                            .contains(&needle)
                                    })
                                    .collect();
                                (lib_matched.len() == 1).then(|| lib_matched[0].clone())
                            }
                        };
                        if let Some(mut file) = lib_choice {
                            if !file.path.is_file()
                                && let Some(tid) = file.track.as_deref()
                                && let Ok(Some(resolved)) =
                                    crate::library::resolve_track_file_on_disk(tid)
                            {
                                file.path = resolved;
                            }
                            let stamp = crate::filing::stamp(&file.path).with_context(|| {
                                format!("Audio file not found on disk: {}", file.path.display())
                            })?;
                            let entry = catalog::Entry {
                                file,
                                stamp,
                                decision: "filed".into(),
                                error: None,
                            };
                            catalog::upsert_library_entry(&self.db, &entry)?;
                            synthesized = Some(entry);
                            synthesized.as_ref()
                        } else if Path::new(raw).is_file() {
                            let src = crate::platform::canonicalize_clean(Path::new(raw))
                                .unwrap_or_else(|_| PathBuf::from(raw));
                            let mut local = catalog::Local::probe(&src).with_context(|| {
                                format!("Could not read audio file: {}", src.display())
                            })?;
                            let settings = config::get();
                            let in_watched = settings
                                .roots(&self.home)
                                .iter()
                                .any(|root| crate::platform::path_within(&src, root));
                            if !in_watched {
                                let singles = self.home.join(&settings.singles);
                                fs::create_dir_all(&singles)?;
                                let dest = unique_dest_path(&singles, &src)?;
                                if crate::platform::rename_exclusive(&src, &dest).is_err() {
                                    fs::copy(&src, &dest).with_context(|| {
                                        format!(
                                            "Could not copy {} into {}",
                                            src.display(),
                                            singles.display()
                                        )
                                    })?;
                                }
                                local.path = dest;
                            }
                            let stamp = crate::filing::stamp(&local.path)?;
                            let entry = catalog::Entry {
                                file: local,
                                stamp,
                                decision: "auto".into(),
                                error: None,
                            };
                            catalog::upsert_entry(&self.db, &entry)?;
                            synthesized = Some(entry);
                            synthesized.as_ref()
                        } else {
                            anyhow::bail!(
                                "No matching local track or audio file found for \"{raw}\"."
                            );
                        }
                    }
                };
                queue::bind(&self.db, id, selected)?;
                if selected.is_some() {
                    let _ = self.scheduler.cancel(&self.db, &HashSet::from([id]));
                    self.db.0.execute(
                        "UPDATE batch SET state='saved', note='Saved · manual file', updated=unixepoch()
                         WHERE id=?1 AND state IN ('browser','opened','pick','review','failed','queued','running','covered')",
                        [id],
                    )?;
                    self.scan_at = Instant::now();
                }
                self.local_search = None;
            }
            Action::SearchLocal { id, query } => {
                self.local_search = match id {
                    Some(id) => {
                        let force = self.local_search.is_none() && query.is_empty();
                        self.ensure_local_library_cache(force);
                        let hits = queue::search_local_with_library(
                            &self.db,
                            id,
                            &query,
                            60,
                            self.local_library_slice(),
                        )?;
                        Some((id, query.clone(), hits))
                    }
                    None => {
                        self.local_library_cache = None;
                        None
                    }
                };
            }
            Action::Edit { id, title } => {
                queue::edit(&self.db, id, title.trim())?;
                self.priority
                    .store(id, std::sync::atomic::Ordering::Relaxed);
                self.next_lookup = Instant::now();
            }
            Action::SearchSoulseek { id, query } => {
                let clean = query.trim().to_owned();
                ensure!(!clean.is_empty(), "Enter a Soulseek search query.");
                ensure!(
                    self.soulseek_search.is_none(),
                    "Wait for the current Soulseek search to finish."
                );
                let req = self.request(id)?;
                let seconds = req.meta.as_ref().map_or(0, |m| m.seconds);
                let q_thread = clean.clone();
                self.soulseek_search = Some((
                    id,
                    clean.clone(),
                    thread::spawn(move || crate::shop::search_soulseek(&q_thread, seconds)),
                ));
                return Ok(Some(format!("Searching Soulseek for “{clean}”…")));
            }
            Action::DismissMatch { key } => queue::dismiss(&self.db, &self.row(&key)?)?,
        }
        Ok(None)
    }

    fn edit_batch(&self, selected: &HashSet<i64>, edit: BatchEdit) -> Result<()> {
        if self.cart.busy() {
            let target = match &edit {
                BatchEdit::Source { target, .. } => *target,
                BatchEdit::Offer { target, .. } | BatchEdit::Amount { target, .. } => Some(*target),
            };
            ensure!(
                !batch::entries(&self.db)?.iter().any(|entry| {
                    entry.page()
                        && selected.contains(&entry.id())
                        && target.is_none_or(|id| id == entry.id())
                }),
                "Wait for the Bandcamp cart update to finish."
            );
        }
        match edit {
            BatchEdit::Source { source, target } => {
                if let Some(id) = target {
                    ensure!(selected.contains(&id), "Track is outside this batch.");
                    batch::set_source(&self.db, &HashSet::from([id]), &source)?;
                } else {
                    batch::set_source(&self.db, selected, &source)?;
                }
            }
            BatchEdit::Offer { target: id, option } => {
                ensure!(selected.contains(&id), "Track is outside this batch.");
                let choice = self.choice(id, option)?;
                ensure!(
                    !choice.is_search(),
                    "Open the search to choose a specific release."
                );
                let mut entry = self.entry(id)?;
                if let Some(url) = bandcamp::canonical(choice.key()) {
                    self.cache_quote(&url, &entry.req)?;
                }
                let mut pick = Pick::new(choice);
                if pick.album().is_some() || pick.bc().is_some_and(|url| url.contains("/album/")) {
                    pick.track = entry.pick.choice.clone().filter(|c| {
                        c.fetch.as_ref().is_some_and(|f| f.album.is_none())
                            || c.key().contains("/track/")
                    });
                }
                entry.change(&self.db, pick)?;
            }
            BatchEdit::Amount { target: id, amount } => {
                ensure!(selected.contains(&id), "Track is outside this batch.");
                let mut entry = self.entry(id)?;
                let url = entry
                    .pick
                    .bc()
                    .context("Select a Bandcamp release first.")?;
                self.cache_quote(&url, &entry.req)?;
                let prices = batch::prices(&self.db)?;
                let quote = prices.get(&url).context("Check price on Bandcamp.")?;
                ensure!(
                    quote.cents.is_some() && !quote.currency.is_empty(),
                    "Check price on Bandcamp."
                );
                let mut pick = entry.pick.clone();
                let cents = bandcamp::amount(&amount)
                    .context("Enter an amount in the listing currency.")?;
                ensure!(
                    cents >= quote.cents.unwrap_or_default(),
                    "Enter at least the listed minimum."
                );
                pick.amount = Some(cents);
                pick.currency = quote.currency.clone();
                entry.change(&self.db, pick)?;
            }
        }
        Ok(())
    }

    fn review(&self, token: String, selected: &HashSet<i64>) -> Result<Review> {
        // A track quote can suggest its parent release. Price that album too.
        // Keep the source menus usable even if a store fails to return a quote.
        let mut failed = HashSet::new();
        let mut failure_notes: Vec<String> = Vec::new();
        let cached = batch::prices(&self.db)?;
        let mut fetched_any = false;
        for _ in 0..2 {
            for entry in batch::entries(&self.db)?
                .iter()
                .filter(|e| selected.contains(&e.id()) && (e.state == "pick" || e.page()))
            {
                if let Some(url) = entry.pick.bc()
                    && (!entry.page() || !cached.contains_key(&url))
                    && !failed.contains(&url)
                {
                    if fetched_any && !cached.contains_key(&url) {
                        thread::sleep(Duration::from_millis(120));
                    }
                    match self.cache_quote(&url, &entry.req) {
                        Ok(did_fetch) => {
                            if did_fetch {
                                fetched_any = true;
                            }
                        }
                        Err(e) => {
                            fetched_any = true;
                            failure_notes.push(format!("{} ({e:#})", entry.req.label()));
                            failed.insert(url);
                        }
                    }
                }
            }
        }
        let price_error_detail = if failure_notes.is_empty() {
            None
        } else {
            let shown: Vec<&str> = failure_notes.iter().take(2).map(String::as_str).collect();
            let extra = if failure_notes.len() > 2 {
                format!(" (+{} more)", failure_notes.len() - 2)
            } else {
                String::new()
            };
            Some(format!(
                "Bandcamp price check failed: {}{extra}",
                shown.join("; ")
            ))
        };
        let entries = batch::entries(&self.db)?;
        let prices = batch::prices(&self.db)?;
        Ok(Review::build(
            token,
            &entries,
            &prices,
            selected,
            !failed.is_empty(),
            price_error_detail,
        ))
    }

    fn save_settings(&mut self, settings: Settings) -> Result<()> {
        settings.validate(&self.home)?;
        if let Some(prefix) = settings.playlist_prefix.as_deref() {
            let db =
                rekord_ripper::db::MasterDb::open().context("opening the Rekordbox library")?;
            crate::filing::latest(&db, prefix)?;
        }
        let tx = self.db.writer()?;
        write_setting(&self.db, PREFS, &serde_json::to_string(&settings)?)?;
        let previous = config::get();
        if previous.soundcloud_playlist != settings.soundcloud_playlist {
            self.db.0.execute(
                "DELETE FROM settings WHERE key='soundcloud_playlist_title'",
                [],
            )?;
        }
        tx.commit()?;
        let sources_changed = previous.soundcloud != settings.soundcloud
            || previous.soundcloud_playlist != settings.soundcloud_playlist;
        config::set(settings);
        self.configured = true;
        self.scan_at = Instant::now();
        if sources_changed {
            self.start_sync(sources::LikeMode::Recent);
        }
        Ok(())
    }

    fn row(&self, key: &str) -> Result<queue::Row> {
        queue::snapshot(&self.db)?
            .into_iter()
            .find(|r| r.key() == key)
            .context("Item no longer available.")
    }
    fn request(&self, id: i64) -> Result<queue::Request> {
        queue::requests(&self.db)?
            .into_iter()
            .find(|r| r.item.id == id)
            .context("Discovery changed.")
    }
    fn entry(&self, id: i64) -> Result<batch::Entry> {
        batch::entries(&self.db)?
            .into_iter()
            .find(|r| r.id() == id)
            .context("Review this item before selecting an offer.")
    }
    fn update_offers(&mut self) -> Result<()> {
        self.offers = self
            .inspected
            .map(|id| self.request(id))
            .transpose()?
            .map(|r| offers::choices(&r))
            .unwrap_or_default();
        Ok(())
    }
    fn merge_offers(&mut self) -> Result<()> {
        let Some(id) = self.inspected else {
            return Ok(());
        };
        for choice in offers::choices(&self.request(id)?) {
            if !self
                .offers
                .iter()
                .any(|c| c.key() == choice.key() && c.source == choice.source)
            {
                self.offers.push(choice);
            }
        }
        Ok(())
    }

    fn choice(&self, id: i64, option: usize) -> Result<Choice> {
        ensure!(self.inspected == Some(id), "Open the item’s offers first.");
        self.offers
            .get(option)
            .cloned()
            .context("Offer changed. Select it again.")
    }
    fn apply_soulseek_offer(
        &mut self,
        id: i64,
        query: &str,
        slsk_offer: crate::discovery::Offer,
    ) -> Result<()> {
        let req = self.request(id)?;
        let slsk_hits: Vec<_> = slsk_offer
            .hits
            .into_iter()
            .filter(|h| h.backend == "soulseek")
            .collect();
        let found = slsk_hits.len();
        let mut merged = req.offer.clone().unwrap_or_default();
        if merged.query.is_none() {
            merged.query = Some(crate::shop::query(&req));
        }
        merged.hits.retain(|h| h.backend != "soulseek");
        merged.hits.extend(slsk_hits);
        merged
            .backend_errors
            .retain(|e| !e.to_ascii_lowercase().contains("soulseek"));
        merged.backend_errors.extend(slsk_offer.backend_errors);
        if merged.backend_errors.is_empty() {
            if merged.warning.to_ascii_lowercase().contains("soulseek") {
                merged.warning.clear();
            }
        } else {
            merged.warning = merged.backend_errors.join(", ");
        }
        let summary = ["Bandcamp", "Soulseek", "SoundCloud"]
            .iter()
            .filter_map(|b| {
                let n = merged
                    .hits
                    .iter()
                    .filter(|h| h.backend == b.to_ascii_lowercase())
                    .count();
                (n > 0).then(|| format!("{n} {b}"))
            })
            .collect::<Vec<_>>()
            .join(" · ");
        if !summary.is_empty() {
            merged.text = summary;
        }
        crate::discovery::store_offer(&self.db, id, &merged)?;
        if self.inspected == Some(id) {
            self.update_offers()?;
        }
        if let Some(existing) = self.plan.as_ref()
            && self.plan_selected.contains(&id)
        {
            let token = existing.token.clone();
            let entries = batch::entries(&self.db)?;
            let prices = batch::prices(&self.db)?;
            self.plan = Some(Review::build(
                token,
                &entries,
                &prices,
                &self.plan_selected,
                existing.price_error,
                existing.price_error_detail.clone(),
            ));
        }
        self.status = if found > 0 {
            format!("Soulseek “{query}” · {found} offer(s) added")
        } else if let Some(err) = merged.warning_summary() {
            format!("Soulseek “{query}” · {err}")
        } else {
            format!("Soulseek “{query}” · no matching files found")
        };
        Ok(())
    }

    fn cache_quote(&self, url: &str, req: &queue::Request) -> Result<bool> {
        // Approval uses the same cached price the user was shown.
        if self.db.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM releases WHERE url=?1 AND checked > unixepoch()-900)",
            [url],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(false);
        }
        let release = batch::lookup(url, req)?;
        self.db.0.execute(
            "INSERT INTO releases(url,info,checked) VALUES (?1,?2,unixepoch())
             ON CONFLICT(url) DO UPDATE SET info=excluded.info,checked=excluded.checked",
            params![url, serde_json::to_string(&release)?],
        )?;
        Ok(true)
    }
    fn view(&self) -> Result<Value> {
        let archives = self
            .db
            .0
            .prepare("SELECT source FROM archive_review ORDER BY source")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let prices = batch::prices(&self.db)?;
        let batch_entries = batch::entries(&self.db)?;
        let covered_notes: std::collections::HashMap<i64, String> = batch_entries
            .iter()
            .filter(|e| e.covered())
            .map(|e| (e.id(), e.note.clone()))
            .collect();
        let jobs = batch_entries
            .into_iter()
            .map(|e| {
                let mut note = if e.page() && e.note == "o open · n next browser page" {
                    "Waiting for download".into()
                } else {
                    e.note.clone()
                };
                if let Some(job) = self.scheduler.live(e.id()) {
                    note = format!("{} · {}", job.label(), job.status());
                }
                json!({"id": e.id(), "name": e.req.label(), "state": e.state, "note": note,
                   "cart_item":if e.page() { cart::Item::from_entry(&e, &prices) } else { None },
                   "offer": e.pick.choice.as_ref().map(|c| c.label.as_str()),
                   "price": batch::price_label(&e.pick, &prices),
                   "url": e.pick.choice.as_ref().and_then(|c| c.url.as_deref())})
            })
            .collect::<Vec<_>>();
        let rows = queue::snapshot(&self.db)?.iter().map(|r| {
            let covered_note = (r.group == Group::Need && r.hint.is_none())
                .then(|| r.request.as_ref().and_then(|q| covered_notes.get(&q.item.id)))
                .flatten();
            let status = if covered_note.is_some() {
                "In Album"
            } else {
                r.status()
            };
            let detail = r
                .hint
                .as_ref()
                .map(|h| h.describe())
                .or_else(|| r.local.as_ref().and_then(|f| f.error.clone()))
                .or_else(|| covered_note.cloned());
            json!({
                "key": r.key(), "title": r.label(), "status": status,
                "id": r.request.as_ref().map(|q| q.item.id),
                "source":r.request.as_ref().map(|q| q.item.source()),
                "url": r.request.as_ref().map(|q| &q.item.url),
                "group": match r.group { Group::Need => "Wanted", Group::Downloaded => "Downloaded",
                                         Group::Filed => "Filed", Group::Excluded => "Excluded" },
                "detail": detail,
                "path": r.local.as_ref().map(|f| &f.file.path),
                "track_id": r.local.as_ref().and_then(|f| f.file.track.as_deref()),
                "local_title": r.local.as_ref().map(|f| f.file.label()),
                "candidate_path": r.hint.as_ref().and_then(|h| h.candidate.as_ref()).map(|f| &f.file.path),
                "candidate_title": r.hint.as_ref().and_then(|h| h.candidate.as_ref()).map(|f| f.file.label()),
                "has_match": r.hint.is_some(),
                "loading": r.request.as_ref().is_some_and(queue::Request::loading_metadata),
                "offer_warning": r.request.as_ref().and_then(|q| q.offer.as_ref()).and_then(|o| o.warning_summary()),
            })
        }).collect::<Vec<_>>();
        let offers = self.offers.iter().enumerate().map(|(index, c)| {
            let release = bandcamp::canonical(c.key()).and_then(|url| prices.get(&url));
            let tracklist = c.fetch.as_ref().and_then(|f| f.album.as_ref()).map(|a| a.tracks.iter().map(|t| t.name.clone()).collect::<Vec<_>>())
                .or_else(|| release.map(|r| r.singles.iter().map(|(name, _)| name.clone()).collect()));
            let release_detail = release.map(|r| {
                let price = r.cents.map(|n| batch::money(&r.currency, n)).unwrap_or_else(|| "Check price on Bandcamp".into());
                if r.count > 0 { format!("{} tracks · {price}", r.count) } else { price }
            });
            json!({"index":index, "source":c.source, "label":c.label, "detail":release_detail.as_deref().unwrap_or(&c.detail), "url":c.url,
                "peer":c.fetch.as_ref().and_then(|f| f.album.as_ref().map(|a| a.summary(&f.format)).or_else(|| f.peer_info())),
                "can_album":c.soulseek() || bandcamp::canonical(c.key()).is_some(),
                "can_choose":!c.is_search(), "tracklist":tracklist.unwrap_or_default()})
        }).collect::<Vec<_>>();
        let (cart_status, cart_busy, cart_completed) = self.cart.snapshot();
        Ok(json!({
            "configured":self.configured, "live":self.live, "paused":self.scheduler.paused(),
            "syncing": self.source_sync.is_some(),
            "searching_soulseek_id": self.soulseek_search.as_ref().map(|(id, _, _)| *id),
            "status":self.status, "library_status":self.library_status, "settings_error":self.settings_error,
            "error": self.error.as_ref().map(|(id, message)| json!({"id": id, "message": message})),
            "library_error": self.library_error,
            "sync_issues": self.sync_issues,
            "downloads":self.scheduler.summary(), "settings":config::get(),
            "soundcloud_playlist_title": catalog::setting(&self.db, "soundcloud_playlist_title")?,
            "cart_status":cart_status, "cart_busy":cart_busy, "cart_completed":cart_completed,
            "rows":rows, "jobs":jobs, "offers":offers, "inspected":self.inspected, "archives":archives,
            "local_search": self.local_search.as_ref().map(|(id, query, matches)| json!({
                "id": id, "query": query, "matches": matches
            })),
            "plan":self.plan.as_ref().map(|r| r.snapshot(bandcamp::Rates::for_display)), "review_error":self.review_error,
        }))
    }
}

fn unique_dest_path(dir: &Path, src: &Path) -> Result<PathBuf> {
    let name = src.file_name().context("Invalid audio filename")?;
    let candidate = dir.join(name);
    if !candidate.try_exists()? {
        return Ok(candidate);
    }
    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("track");
    let ext = src.extension().and_then(|s| s.to_str());
    for n in 1..=999 {
        let numbered = match ext {
            Some(ext) if !ext.is_empty() => format!("{stem} ({n}).{ext}"),
            _ => format!("{stem} ({n})"),
        };
        let next = dir.join(numbered);
        if !next.try_exists()? {
            return Ok(next);
        }
    }
    anyhow::bail!("Could not pick a unique filename in {}", dir.display())
}

fn filing_ready() -> bool {
    crate::filing::guard().is_ok()
}

fn write_setting(db: &Inbox, key: &str, value: &str) -> Result<()> {
    db.0.execute(
        "INSERT OR REPLACE INTO settings(key,value) VALUES (?1,?2)",
        params![key, value],
    )?;
    Ok(())
}
fn take_finished<T>(job: &mut Option<thread::JoinHandle<Result<T>>>) -> Option<Result<T>> {
    if !job.as_ref().is_some_and(thread::JoinHandle::is_finished) {
        return None;
    }
    Some(
        job.take()
            .unwrap()
            .join()
            .unwrap_or_else(|_| Err(anyhow!("Worker stopped."))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_approved_releases_stay_visible_and_retry_without_new_approvals() -> Result<()> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        db.save(&[
            Link::parse("https://soundcloud.com/artist/one")?,
            Link::parse("https://artist.bandcamp.com/album/two")?,
            Link::parse("https://artist.bandcamp.com/album/other")?,
        ])?;
        let mut selected = HashSet::new();
        let mut first = 0;
        for mut entry in batch::entries(&db)? {
            let is_track = entry.req.item.url.ends_with("/one");
            let url = if is_track {
                first = entry.id();
                "https://artist.bandcamp.com/track/one"
            } else {
                &entry.req.item.url
            };
            if !url.ends_with("/other") {
                selected.insert(entry.id());
            }
            let price = bandcamp::Release {
                currency: if is_track { "GBP" } else { "USD" }.into(),
                cents: Some(if is_track { 1500 } else { 100 }),
                ..Default::default()
            };
            db.0.execute(
                "INSERT INTO releases(url,info) VALUES(?1,?2)",
                params![url, serde_json::to_string(&price)?],
            )?;
            entry.pick = Pick::new(Choice::page("Bandcamp", "Release", url));
            entry.set(&db, if is_track { "opened" } else { "browser" }, "Waiting")?;
        }
        let prices = batch::prices(&db)?;
        let review = Review::build(
            "test".into(),
            &batch::entries(&db)?,
            &prices,
            &selected,
            false,
            None,
        );
        let rates = bandcamp::Rates::parse(
            "<Cube currency='USD' rate='1.2'/><Cube currency='GBP' rate='1'/>",
        );
        let view = review.snapshot(|| Some(&rates));
        assert_eq!(view["cart_count"], 2);
        assert_eq!(view["approval_count"], 0);
        assert_eq!(view["total"], "Bandcamp total ≈ $19.00 USD");
        assert_eq!(view["ready"], true);
        assert_eq!(review.items.len(), 2);
        assert!(
            review
                .items
                .iter()
                .all(|row| row["approved"] == true && row["included"] == true)
        );
        assert!(review.plan.approve(&db, true).is_err());
        review.plan.approve(&db, false)?;
        assert!(
            batch::entries(&db)?
                .iter()
                .all(|e| e.page() && e.note == "Waiting")
        );

        // Only the track has a SoundCloud alternative. Its old approval must
        // become stale, while the album retains its approval and price.
        assert_eq!(batch::set_source(&db, &selected, "SoundCloud")?, 1);
        assert!(review.plan.approve(&db, false).is_err());
        let changed = Review::build(
            "edited".into(),
            &batch::entries(&db)?,
            &prices,
            &selected,
            false,
            None,
        );
        assert_eq!(changed.plan.work.len(), 1);
        assert_eq!(changed.plan.work[0].id(), first);
        assert_eq!(changed.cart_items.len(), 1);
        assert!(selected.contains(&changed.cart_items[0].id));
        changed.plan.approve(&db, false)?;
        assert_eq!(
            batch::entries(&db)?
                .iter()
                .find(|e| e.id() == first)
                .unwrap()
                .state,
            "queued"
        );
        Ok(())
    }

    #[test]
    fn open_review_updates_only_the_estimate_when_rates_finish() {
        let mut review = Review {
            token: "review".into(),
            plan: Plan::default(),
            items: vec![json!({"id": 12, "price": "EUR 10.00"})],
            price_error: false,
            price_error_detail: None,
            cart_items: vec![],
        };
        review.plan.totals.insert("EUR".into(), 1000);
        let mut expected = review.snapshot(|| None);
        assert!(expected["total"].as_str().unwrap().contains("fetching"));

        let rates = bandcamp::Rates::parse("<Cube currency='USD' rate='1.20'/>");
        expected["total"] = json!("Bandcamp total ≈ $12.00 USD");
        assert_eq!(review.snapshot(|| Some(&rates)), expected);

        let unavailable = bandcamp::Rates::default();
        let failed = review.snapshot(|| Some(&unavailable));
        assert!(failed["total"].as_str().unwrap().contains("unavailable"));

        review.plan.totals.clear();
        review.plan.totals.insert("USD".into(), 1000);
        let usd = review.snapshot(|| panic!("USD needs no exchange rate"));
        assert_eq!(usd["total"], "Bandcamp total $10.00 USD");
    }

    #[test]
    fn review_sheet_distinguishes_row_and_batch_edits() -> Result<()> {
        for target in [None, Some(12_i64)] {
            let mut edit = json!({"kind": "source", "source": "Bandcamp"});
            if let Some(id) = target {
                edit["target"] = json!(id);
            }
            let action: Action = serde_json::from_value(json!({
                "action": "batch", "ids": [11, 12], "token": "review", "edit": edit
            }))?;
            let Action::Batch {
                edit:
                    Some(BatchEdit::Source {
                        source,
                        target: parsed,
                    }),
                ..
            } = action
            else {
                panic!("expected a source edit")
            };
            assert_eq!(source, "Bandcamp");
            assert_eq!(parsed, target);
        }
        Ok(())
    }

    #[test]
    fn paste_validates_before_queueing_and_saves_in_order() -> Result<()> {
        let (commands, receiver) = mpsc::channel();
        let discovery = Discovery {
            commands,
            snapshot: Default::default(),
        };
        let add =
            |links: &str| discovery.command(&json!({"action":"add","links":links}).to_string());
        for invalid in [
            "file:///tmp/music",
            "no URL",
            "https://a.co https://b.co",
            "https://me@example.org",
        ] {
            let error = add(&format!("https://a.co/a\n\n{invalid}")).unwrap_err();
            assert!(error.to_string().contains("line 3"));
        }
        assert!(add("  \n ").is_err());
        assert!(receiver.try_recv().is_err());

        add(
            " https://soundcloud.com/a/b?si=x \r\n\nhttps://example.org/c\nhttps://soundcloud.com/a/b",
        )?;
        let Command::Action(Action::Add { links }) = receiver.try_recv()? else {
            panic!()
        };
        assert_eq!(links.len(), 2);
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        assert_eq!(db.save(&links)?, 2);
        assert_eq!(db.save(&links)?, 0);
        assert_eq!(db.items()?[0].url, "https://soundcloud.com/a/b");
        discovery.command(r#"{"action":"add","url":"https://example.org/c"}"#)?;
        Ok(())
    }

    #[test]
    fn preview_does_not_promote_incomplete_transfers() -> Result<()> {
        let db = Inbox::init(Connection::open_in_memory()?)?;
        db.0.execute(
            "INSERT INTO batch(id,signature,pick,state) VALUES (1,'example','{}','running')",
            [],
        )?;
        let mut scheduler = Scheduler::new(&db, true)?;
        assert!(scheduler.tick(&db, Path::new("/unused")).is_none());
        assert_eq!(
            db.0.query_row("SELECT state FROM batch", [], |r| r.get::<_, String>(0))?,
            "running"
        );
        Ok(())
    }

    #[test]
    fn engine_separates_sync_history_from_command_errors() -> Result<()> {
        let db = Inbox::init(Connection::open_in_memory()?)?;
        let scheduler = Scheduler::new(&db, true)?;
        let mut engine = Engine {
            home: PathBuf::from("/unused"),
            db,
            configured: false,
            live: false,
            scheduler,
            legacy_lock: None,
            watch: Watch::default(),
            link_watch: sources::LinkWatch::default(),
            downloads: Downloads::default(),
            cart: cart::Worker::default(),
            status: String::new(),
            error_seq: 0,
            error: None,
            sync_issues: Vec::new(),
            library_status: String::new(),
            library_error: None,
            inspected: None,
            offers: Vec::new(),
            local_search: None,
            local_library_cache: None,
            plan: None,
            plan_selected: HashSet::new(),
            review_error: None,
            lookup: None,
            soulseek_search: None,
            source_sync: None,
            sync_pending: false,
            settings_error: String::new(),
            priority: Arc::new(AtomicI64::new(0)),
            scan_at: Instant::now(),
            next_lookup: Instant::now(),
        };
        assert!(engine.view()?["error"].is_null());
        let err = engine.handle(Action::SetLive { enabled: true }).unwrap_err();
        engine.record_error(format!("{err:#}"));
        let first = engine.view()?;
        assert_eq!(first["error"]["id"], 1);
        assert_eq!(first["error"]["message"], "Set up Discovery first.");
        engine.record_error("Set up Discovery first.".into());
        let second = engine.view()?;
        assert_eq!(second["error"]["id"], 2);
        assert_eq!(second["error"]["message"], "Set up Discovery first.");
        engine.error = None;
        engine.status = "Links saved".into();
        engine.record_sync_issue("Could not clean up inbox text file".into());
        engine.record_sync_issue("Could not clean up inbox text file".into());
        let quiet = engine.view()?;
        assert!(quiet["error"].is_null());
        assert_eq!(quiet["status"], "Links saved");
        assert_eq!(quiet["sync_issues"].as_array().unwrap().len(), 1);
        for index in 0..60 {
            engine.record_sync_issue(format!("Background issue {index}"));
        }
        assert_eq!(engine.sync_issues.len(), 50);
        Ok(())
    }

    #[test]
    fn manual_match_imports_arbitrary_audio_file_into_singles_and_clears_waiting_job() -> Result<()>
    {
        let home = tempfile::tempdir()?;
        let singles = home.path().join("Documents").join("dj");
        let outside = home.path().join("Desktop");
        fs::create_dir_all(&singles)?;
        fs::create_dir_all(&outside)?;

        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        let mut link = Link::parse("https://soundcloud.com/artist/manual-override")?;
        link.meta = Some(crate::discovery::Meta {
            artist: "Artist".into(),
            uploader: "Artist".into(),
            title: "Manual Override".into(),
            seconds: 2,
            ..Default::default()
        });
        db.save(&[link])?;
        let mut entry = batch::entries(&db)?.remove(0);
        let id = entry.id();
        entry.pick = Pick::new(Choice::page(
            "Bandcamp",
            "Artist — Manual Override",
            "https://artist.bandcamp.com/track/manual-override",
        ));
        entry.set(&db, "browser", "Waiting for download")?;

        let src_wav = outside.join("override_bounce.wav");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=2",
                "-c:a",
                "pcm_s24le",
            ])
            .arg(&src_wav)
            .status()?;
        assert!(status.success());

        let scheduler = Scheduler::new(&db, true)?;
        let mut engine = Engine {
            home: home.path().to_path_buf(),
            db,
            configured: true,
            live: false,
            scheduler,
            legacy_lock: None,
            watch: Watch::default(),
            link_watch: sources::LinkWatch::default(),
            downloads: Downloads::default(),
            cart: cart::Worker::default(),
            status: String::new(),
            error_seq: 0,
            error: None,
            sync_issues: Vec::new(),
            library_status: String::new(),
            library_error: None,
            inspected: None,
            offers: Vec::new(),
            local_search: None,
            local_library_cache: Some((0, Instant::now(), Vec::new())),
            plan: None,
            plan_selected: HashSet::new(),
            review_error: None,
            lookup: None,
            soulseek_search: None,
            source_sync: None,
            sync_pending: false,
            settings_error: String::new(),
            priority: Arc::new(AtomicI64::new(0)),
            scan_at: Instant::now(),
            next_lookup: Instant::now(),
        };

        // Pass quoted path just like a user copying a path from Explorer/Finder.
        engine.handle(Action::Match {
            id,
            path: format!("\"{}\"", src_wav.display()),
        })?;

        let dest_wav = singles.join("override_bounce.wav");
        assert!(dest_wav.is_file(), "expected audio file moved into Singles");
        let inv = catalog::inventory(&engine.db)?;
        assert_eq!(inv.len(), 1);
        assert_eq!(inv[0].decision, "auto");
        let rows = queue::snapshot(&engine.db)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].group, Group::Downloaded);
        let state: String = engine
            .db
            .0
            .query_row("SELECT state FROM batch WHERE id=?1", [id], |r| r.get(0))?;
        assert_eq!(state, "saved");
        Ok(())
    }
}
