//! Bandcamp's web cart, scoped to approved digital releases. No checkout,
//! subscription changes, cart edits or automatic retries after a POST.
use crate::{
    batch::{self, Entry, Prices},
    inbox::Inbox,
};
use anyhow::{Context, Result, anyhow, ensure};
use rekord_ripper::{
    acquire::{blob, http},
    config::Credentials,
    paths,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use ureq::{Agent, Cookie};
use url::Url;

const ACCOUNT: &str = "https://bandcamp.com/api/fan/2/collection_summary";
const LOGIN: &str = "Check Bandcamp identity cookie in Settings → Sources.";
const CART_COOKIE: &str = "Set cart_client_id in Settings → Sources.";
const CART_CHANGED: &str = "Update cart_client_id in Settings → Sources.";
const CHECK: &str = "Could not confirm cart addition. Check Bandcamp.";
const CHANGED: &str = "Bandcamp listing changed.";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub(crate) id: i64,
    pub(crate) url: String,
    pub(crate) currency: String,
    pub(crate) cents: u64,
    minimum: u64,
}

impl Item {
    pub fn from_entry(e: &Entry, prices: &Prices) -> Option<Self> {
        let url = e.pick.bc()?;
        let minimum = prices.get(&url)?.cents?;
        let (currency, cents) = e.pick.price(prices)?;
        if !(1..=99_999_999).contains(&cents)
            || cents < minimum
            || currency.len() != 3
            || !currency.bytes().all(|b| b.is_ascii_uppercase())
            || release_url(&url).is_none()
        {
            return None;
        }
        Some(Self {
            id: e.id(),
            url,
            currency,
            cents,
            minimum,
        })
    }
}

fn release_url(raw: &str) -> Option<Url> {
    let url = crate::bandcamp::release_url(raw)?;
    let host = url.host_str()?.strip_suffix(".bandcamp.com")?;
    let slug = url.path().rsplit('/').next()?;
    (url.as_str() == raw
        && url.username().is_empty()
        && url.password().is_none()
        && !host.is_empty()
        && !host.contains('.')
        && url.path().matches('/').count() == 2
        && !slug.is_empty()
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
    .then_some(url)
}

pub fn approved(db: &Inbox) -> Result<Vec<Item>> {
    let prices = batch::prices(db)?;
    Ok(batch::entries(db)?
        .iter()
        .filter(|e| e.page())
        .filter_map(|e| Item::from_entry(e, &prices))
        .collect())
}

fn client(identity: &str, cart: &str) -> Result<Agent> {
    let agent: Agent = Agent::config_builder()
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(15)))
        .user_agent(http::USER_AGENT)
        .build()
        .into();
    let uri = ureq::http::Uri::from_static(ACCOUNT);
    for (name, value, hint) in [
        ("identity", identity, LOGIN),
        ("cart_client_id", cart, CART_COOKIE),
    ] {
        ensure!(
            !value.is_empty()
                && value
                    .bytes()
                    .all(|b| b.is_ascii_graphic() && !matches!(b, b';' | b',')),
            hint
        );
        let cookie = Cookie::parse(
            format!("{name}={value}; Domain=bandcamp.com; Path=/; Secure; HttpOnly"),
            &uri,
        )
        .map_err(|_| anyhow!(hint))?;
        ensure!(cookie.value() == value, hint);
        agent
            .cookie_jar_lock()
            .insert(cookie, &uri)
            .map_err(|_| anyhow!(hint))?;
    }
    Ok(agent)
}

// A valid identity can still point at an empty, unrelated cart. Never fall
// back to a replacement cookie issued to this app's temporary HTTP session.
fn check_cart(agent: &Agent, expected: &str) -> Result<()> {
    let jar = agent.cookie_jar_lock();
    let mut carts = jar
        .iter()
        .filter(|cookie| cookie.name() == "cart_client_id");
    ensure!(
        carts.next().is_some_and(|c| c.value() == expected) && carts.next().is_none(),
        CART_CHANGED
    );
    Ok(())
}

fn get(agent: &Agent, url: &str) -> Result<String> {
    let mut response = agent
        .get(url)
        .header("Cache-Control", "no-cache")
        .call()
        .map_err(|_| anyhow!("Could not reach Bandcamp."))?;
    ensure!(response.status().is_success(), LOGIN);
    response
        .body_mut()
        .with_config()
        .limit(8_000_000)
        .read_to_string()
        .map_err(|_| anyhow!(CHECK))
}

fn account(agent: &Agent) -> Result<u64> {
    let body: Value = serde_json::from_str(&get(agent, ACCOUNT)?).map_err(|_| anyhow!(LOGIN))?;
    ensure!(body["error"] != true, LOGIN);
    body["fan_id"]
        .as_u64()
        .or_else(|| body["collection_summary"]["fan_id"].as_u64())
        .filter(|id| *id > 0)
        .context(LOGIN)
}

struct Listing {
    kind: String,
    id: u64,
    band: u64,
    cart: Value,
    client: String,
    owned: bool,
}

impl Listing {
    fn parse(html: &str, item: &Item) -> Result<Self> {
        let data = |name| blob::attr_json(html, name).map_err(|_| anyhow!(CHANGED));
        ensure!(data("data-fan")?["logged_in"] == true, LOGIN);
        let release = data("data-tralbum")?;
        let current = &release["current"];
        let kind = if item.url.contains("/album/") {
            "album"
        } else {
            "track"
        };
        ensure!(
            release["url"] == item.url
                && current["type"] == kind
                && current["download_pref"] == 2
                && current["licensed_item_id"].is_null()
                && release["tralbum_subscriber_only"] != true,
            CHANGED
        );
        let id = current["id"].as_u64().filter(|n| *n > 0).context(CHANGED)?;
        let band = data("data-band")?["id"]
            .as_u64()
            .filter(|n| *n > 0)
            .context(CHANGED)?;
        ensure!(release["id"] == id && current["band_id"] == band, CHANGED);
        let price = if current["is_set_price"] == true {
            &current["set_price"]
        } else {
            &current["minimum_price"]
        };
        let minimum = price
            .as_f64()
            .filter(|n| *n >= 0.)
            .map(|n| (n * 100.).round() as u64);
        ensure!(
            minimum == Some(item.minimum)
                && blob::attr_value(html, "data-band-currency").as_ref() == Some(&item.currency),
            "Bandcamp price or currency changed."
        );
        let cart = data("data-cart")?;
        // Treat an unknown cart format as unreadable, never as an empty cart.
        ensure!(cart.is_object(), CHECK);
        if let Some(rows) = cart["items"].as_array() {
            ensure!(
                rows.iter()
                    .all(|row| row["item_type"].is_string() && item_id(row).is_some()),
                CHECK
            );
        } else {
            ensure!(
                cart["items"].is_null()
                    && cart["currency"].is_string()
                    && cart["sync_num"].is_null(),
                CHECK
            );
        }
        let client = blob::attr_json(html, "data-client-id-and-key")
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        Ok(Self {
            kind: kind[..1].to_owned(),
            id,
            band,
            cart,
            client,
            owned: release["is_purchased"] == true,
        })
    }

    fn present(&self) -> bool {
        self.cart["items"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["item_type"] == self.kind && item_id(row) == Some(self.id))
        })
    }

    fn form(&self, item: &Item, fan: u64) -> Result<Vec<(&'static str, String)>> {
        ensure!(
            !self.present() && !self.owned,
            "Already in cart or collection."
        );
        let count = self.cart["items"].as_array().map_or(0, Vec::len);
        let sync = if count == 0 {
            1
        } else {
            self.cart["sync_num"].as_u64().context(CHECK)?
        };
        let nonce = || {
            format!(
                "0.{}",
                uuid::Uuid::new_v4().as_u128() % 10_000_000_000_000_000
            )
        };
        Ok(vec![
            ("req", "add".into()),
            ("local_id", nonce()),
            ("req_id", nonce()),
            ("item_type", self.kind.clone()),
            ("item_id", self.id.to_string()),
            (
                "unit_price",
                format!("{}.{:02}", item.cents / 100, item.cents % 100),
            ),
            ("quantity", "1".into()),
            ("band_id", self.band.to_string()),
            ("cart_length", (count + 1).to_string()),
            ("fan_id", fan.to_string()),
            ("client_id", self.client.clone()),
            ("sync_num", sync.to_string()),
        ])
    }
}

fn item_id(row: &Value) -> Option<u64> {
    row["item_id"]
        .as_u64()
        .or_else(|| row["item_id"].as_str()?.parse().ok())
}

fn add(agent: &Agent, item: &Item, listing: &Listing, fan: u64) -> Result<()> {
    let release = release_url(&item.url).context(CHANGED)?;
    let origin = release.origin().ascii_serialization();
    let mut response = agent
        .post(format!("{origin}/cart/cb"))
        .header("Origin", &origin)
        .header("Referer", &item.url)
        .header("X-Requested-With", "XMLHttpRequest")
        .send_form(listing.form(item, fan)?)
        .map_err(|_| anyhow!(CHECK))?;
    ensure!(response.status().is_success(), CHECK);
    let result: Value = response
        .body_mut()
        .read_json()
        .map_err(|_| anyhow!(CHECK))?;
    ensure!(
        result["req"] == "add" && result["resync"] != true && result["error"] != true,
        CHECK
    );
    Ok(())
}

fn fill(
    items: &[Item],
    guard: impl Fn(&Item) -> Result<()>,
    mut read: impl FnMut(&Item, bool) -> Result<Listing>,
    mut post: impl FnMut(&Item, &Listing) -> Result<()>,
    update: impl Fn(String),
) -> Result<String> {
    let mut seen = HashSet::new();
    let mut owned = 0;
    let mut added = 0;
    for (i, item) in items.iter().enumerate() {
        ensure!(release_url(&item.url).is_some(), CHANGED);
        if !seen.insert(&item.url) {
            continue;
        }
        update(format!("Checking release {} of {}…", i + 1, items.len()));
        guard(item)?;
        let context = || format!("Release {} of {}", i + 1, items.len());
        let listing = read(item, false).with_context(context)?;
        if listing.owned {
            owned += 1;
            continue;
        }
        if listing.present() {
            continue;
        }
        guard(item)?;
        post(item, &listing).with_context(context)?;
        let fresh = read(item, true).with_context(context)?;
        ensure!(fresh.present(), "{} · {CHECK}", context());
        added += 1;
    }
    Ok(format!(
        "{added} added · {} already in cart · {owned} owned",
        seen.len() - added - owned
    ))
}

#[derive(Default)]
pub struct Worker {
    stop: Arc<AtomicBool>,
    message: Arc<Mutex<String>>,
    error: Arc<Mutex<Option<String>>>,
    job: Option<thread::JoinHandle<()>>,
    started: u64,
}

impl Worker {
    pub fn busy(&self) -> bool {
        self.job.as_ref().is_some_and(|j| !j.is_finished())
    }
    pub fn snapshot(&self) -> (String, bool, u64) {
        // A fast update can finish between UI polls. Count completions even
        // when two consecutive attempts produce exactly the same message.
        let busy = self.busy();
        let completed = self.started - u64::from(busy);
        (self.message.lock().unwrap().clone(), busy, completed)
    }
    pub fn take_error(&self) -> Option<String> {
        self.error.lock().unwrap().take()
    }
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Release);
    }
    pub fn start(&mut self, db: &Inbox, items: Vec<Item>) -> Result<()> {
        ensure!(!self.busy(), "A Bandcamp cart update is already running.");
        let path =
            db.0.path()
                .context("Discovery database unavailable.")?
                .to_owned();
        self.stop = Arc::default();
        let stop = self.stop.clone();
        let message = self.message.clone();
        let error = self.error.clone();
        *message.lock().unwrap() = "Checking Bandcamp sign-in…".into();
        *error.lock().unwrap() = None;
        self.started += 1;
        self.job = Some(thread::spawn(move || {
            let update = |note| *message.lock().unwrap() = note;
            let result = (|| {
                let db = Inbox(rusqlite::Connection::open_with_flags(
                    path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )?);
                let creds =
                    Credentials::load(&paths::credentials_path()?).map_err(|_| anyhow!(LOGIN))?;
                let (identity, _) = creds
                    .bandcamp_identity()
                    .map_err(|_| anyhow!(LOGIN))?
                    .context(LOGIN)?;
                let cart = creds.bandcamp.cart_client_id.expose();
                let agent = client(identity.expose(), cart)?;
                let fan = account(&agent)?;
                check_cart(&agent, cart)?;
                let guard = |item: &Item| {
                    ensure!(
                        !stop.load(Ordering::Acquire),
                        "Stopped. Check Bandcamp cart."
                    );
                    ensure!(
                        approved(&db)?.contains(item),
                        "Approvals changed. Review the remaining releases."
                    );
                    Ok::<_, anyhow::Error>(())
                };
                fill(
                    &items,
                    guard,
                    |item, verify| {
                        // Reopen with only the two browser cookies. Other
                        // cookies from the POST must not mask a lost cart.
                        let reader = if verify {
                            client(identity.expose(), cart)?
                        } else {
                            agent.clone()
                        };
                        let html = get(&reader, &item.url)?;
                        check_cart(&reader, cart)?;
                        Listing::parse(&html, item)
                    },
                    |item, listing| {
                        add(&agent, item, listing, fan)?;
                        check_cart(&agent, cart)
                    },
                    update,
                )
            })();
            match result {
                Ok(msg) => update(msg),
                Err(e) => {
                    let msg = format!("{e:#}");
                    *error.lock().unwrap() = Some(msg.clone());
                    update(msg);
                }
            }
        }));
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cart_completions_survive_missed_polls_and_identical_results() {
        let mut worker = Worker::default();
        assert_eq!(worker.snapshot(), (String::new(), false, 0));
        for attempt in 1..=2 {
            let (finish, wait) = std::sync::mpsc::channel();
            let message = worker.message.clone();
            worker.started += 1;
            worker.job = Some(thread::spawn(move || {
                wait.recv().unwrap();
                *message.lock().unwrap() = "Already in cart".into();
            }));
            if attempt == 1 {
                assert_eq!(worker.snapshot(), (String::new(), true, 0));
            }
            finish.send(()).unwrap();
            worker.job.take().unwrap().join().unwrap();
            let result = ("Already in cart".to_string(), false, attempt);
            assert_eq!(worker.snapshot(), result);
            assert_eq!(worker.snapshot(), result);
        }
    }

    fn item() -> Item {
        Item {
            id: 1,
            url: "https://artist.bandcamp.com/album/test".into(),
            currency: "GBP".into(),
            minimum: 850,
            cents: 925,
        }
    }

    fn page(in_cart: bool, owned: bool) -> String {
        let attr = |v: Value| v.to_string().replace('"', "&quot;");
        let release = json!({"current":{"type":"album","download_pref":2,"band_id":7,
            "minimum_price":8.5,"id":123},"url":item().url,"id":123,"is_purchased":owned});
        let cart = if in_cart {
            json!({"sync_num":2,"items":[{"item_id":123,"item_type":"a"}]})
        } else {
            json!({"currency":"USD","is_default":true})
        };
        format!(
            r#"<script data-fan="{{&quot;logged_in&quot;:true}}" data-band-currency="GBP"
            data-band="{{&quot;id&quot;:7}}" data-tralbum="{}" data-cart="{}"></script>"#,
            attr(release),
            attr(cart)
        )
    }

    #[test]
    fn cart_uses_approved_amount_and_verifies_before_reporting_success() -> Result<()> {
        let mut reads = 0;
        let mut writes = 0;
        let status = fill(
            &[item(), item()],
            |_| Ok(()),
            |i, verify| {
                assert_eq!(verify, reads > 0);
                reads += 1;
                Listing::parse(&page(reads > 1, false), i)
            },
            |i, l| {
                writes += 1;
                let fields = l
                    .form(i, 8)?
                    .into_iter()
                    .collect::<std::collections::HashMap<_, _>>();
                assert_eq!(fields["req"], "add");
                assert_eq!(fields["unit_price"], "9.25");
                assert_eq!(fields["item_type"], "a");
                assert_eq!(fields["item_id"], "123");
                assert_eq!(fields["sync_num"], "1");
                assert_eq!(fields["cart_length"], "1");
                assert!(!fields.contains_key("checkout_now"));
                assert!(!fields.contains_key("notify_me"));
                Ok(())
            },
            |_| {},
        )?;
        assert!(status.starts_with("1 added"));
        assert_eq!((reads, writes), (2, 1));
        Ok(())
    }

    #[test]
    fn never_repeats_uncertain_add_or_mutates_existing_entries() -> Result<()> {
        let mut writes = 0;
        assert!(
            fill(
                &[item()],
                |_| Ok(()),
                |i, _| Listing::parse(&page(false, false), i),
                |_, _| {
                    writes += 1;
                    Ok(())
                },
                |_| {}
            )
            .is_err()
        );
        assert_eq!(writes, 1);
        for (present, owned) in [(true, false), (false, true)] {
            fill(
                &[item()],
                |_| Ok(()),
                |i, _| Listing::parse(&page(present, owned), i),
                |_, _| panic!("already in cart or collection"),
                |_| {},
            )?;
        }
        let calls = std::cell::Cell::new(0);
        assert!(
            fill(
                &[item()],
                |_| {
                    calls.set(calls.get() + 1);
                    ensure!(calls.get() == 1, "approval revoked");
                    Ok(())
                },
                |i, _| Listing::parse(&page(false, false), i),
                |_, _| panic!("revoked"),
                |_| {}
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn browser_cart_is_required_and_must_survive_across_sessions() -> Result<()> {
        assert!(client("identity", "").is_err());
        assert!(client("identity", "bad; cookie=other").is_err());
        for _ in 0..2 {
            let agent = client("identity", "browser-cart")?;
            check_cart(&agent, "browser-cart")?;
            let uri = ureq::http::Uri::from_static(ACCOUNT);
            let cookie = Cookie::parse(
                "cart_client_id=unrelated; Domain=bandcamp.com; Path=/; Secure",
                &uri,
            )?;
            agent.cookie_jar_lock().insert(cookie, &uri)?;
            assert!(check_cart(&agent, "browser-cart").is_err());
            agent
                .cookie_jar_lock()
                .remove("bandcamp.com", "/", "cart_client_id");
            assert!(check_cart(&agent, "browser-cart").is_err());
        }
        Ok(())
    }

    #[test]
    fn rejects_wrong_release_changed_price_and_missing_sign_in() {
        let page = page(false, false);
        for html in [
            page.replace("8.5", "9.5"),
            page.replace("GBP", "USD"),
            page.replace("/album/test", "/album/other"),
            page.replace("logged_in&quot;:true", "logged_in&quot;:false"),
        ] {
            assert!(Listing::parse(&html, &item()).is_err());
        }
        for url in [
            "https://artist.bandcamp.com.evil.test/album/test",
            "https://name@artist.bandcamp.com/album/test",
            "http://artist.bandcamp.com/album/test",
            "https://artist.bandcamp.com/cart/checkout_start",
            "https://artist.bandcamp.com/track/x?a=b",
        ] {
            assert!(release_url(url).is_none());
        }
        assert!(client("abc; other=bad", "cart").is_err());
        assert!(client("abc\r\nother", "cart").is_err());
        let agent = client("example%2Fidentity", "cart").unwrap();
        let cookies = agent.cookie_jar_lock();
        assert_eq!(
            cookies
                .get("bandcamp.com", "/", "identity")
                .unwrap()
                .value(),
            "example%2Fidentity"
        );
    }
}
