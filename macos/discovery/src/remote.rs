//! Browse one peer directory or cancel only the exact single-file batch that rekord-ripper fetch uses.
//! Never clear a user's general slskd queue or remove a completed file.
use anyhow::{Context, Result, ensure};
use rekord_ripper::{
    acquire::{
        BackendError,
        soulseek::api::{Batch, Client, Transfer},
    },
    config::{Config, Credentials},
    paths,
};
use std::{thread, time::Duration};
use uuid::Uuid;

pub fn directory(
    user: &str,
    folder: &str,
) -> Result<rekord_ripper::acquire::soulseek::api::PeerDirectory> {
    Ok(client(Duration::from_secs(15))?.peer_directory(user, folder)?)
}

fn client(budget: Duration) -> Result<Client> {
    let cfg = Config::load(&paths::config_path(None)?)?;
    let (key, _) = Credentials::load(&paths::credentials_path()?)?
        .soulseek_api_key()?
        .context("No slskd key")?;
    ensure!(!cfg.soulseek.url.is_empty(), "No slskd URL");
    Ok(Client::new(&cfg.soulseek.url, key.expose(), budget))
}

// Pinned to rekord-ripper 2.1.0's acquire::soulseek::batch_id. The suffix
// skips spent batches that slskd remembers after a file was collected.
fn batch_id(user: &str, path: &str, n: u8) -> String {
    let namespace = Uuid::from_u128(0x8f2b4c1d_6e37_4a9c_b851_0d7a3fc69214);
    let mut name = format!("{user}\u{1f}{path}");
    if n > 0 {
        name.push_str(&format!("\u{1f}{n}"));
    }
    Uuid::new_v5(&namespace, name.as_bytes()).to_string()
}

fn exact(batch: Batch, id: &str, target: &str) -> Result<Option<Transfer>> {
    let (user, path) = crate::acquire::peer_file(target).context("Invalid peer")?;
    ensure!(
        batch.id.eq_ignore_ascii_case(id) && batch.transfers.len() <= 1,
        "Unexpected slskd batch"
    );
    let Some(t) = batch.transfers.into_iter().next() else {
        return Ok(None);
    };
    ensure!(
        t.username == user
            && t.filename == path
            && !t.id.is_empty()
            && target.starts_with(&format!("soulseek:{}:", t.size)),
        "Different slskd transfer"
    );
    Ok(Some(t))
}

fn read(api: &Client, id: &str, target: &str) -> Result<Option<Transfer>> {
    match api.batch(id) {
        Ok(b) => exact(b, id, target),
        Err(BackendError::Http { status: 404, .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

// true means the exact active transfer was cancelled and is no longer live.
// A race with completion, missing batch or ambiguous response never authorizes
// a second transfer. Leave the fetcher attached in those cases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Manual,
    Queued(Option<u64>),
    Stalled,
}

pub fn stop(target: &str, reason: Stop) -> Result<bool> {
    let api = client(Duration::from_secs(4))?;
    stop_with(
        target,
        reason,
        |id| read(&api, id, target),
        |user, id| api.cancel_download(user, id),
        thread::sleep,
    )
}

fn stop_with(
    target: &str,
    reason: Stop,
    mut lookup: impl FnMut(&str) -> Result<Option<Transfer>>,
    cancel: impl Fn(&str, &str) -> bool,
    wait: impl Fn(Duration),
) -> Result<bool> {
    let (user, path) = crate::acquire::peer_file(target).context("Invalid peer")?;
    for n in 0..4 {
        let id = batch_id(user, path, n);
        let Some(t) = lookup(&id)? else {
            continue;
        };
        if t.state.is_terminal() {
            continue;
        }
        // The queue timer is based on the CLI log. Check the current position
        // again so a stale log cannot cancel an active or advancing download.
        if let Stop::Queued(position) = reason
            && (!t.state.is_queued() || t.state.in_progress() || t.place_in_queue != position)
        {
            return Ok(false);
        }
        if reason == Stop::Stalled || (matches!(reason, Stop::Queued(_)) && t.bytes_transferred > 0)
        {
            // Stderr rounds to tenths of a MiB. Double-check exact bytes
            // before abandoning even a very slow peer.
            wait(Duration::from_secs(5));
            let Some(now) = lookup(&id)? else {
                return Ok(false);
            };
            if now.id != t.id
                || now.state.is_terminal()
                || now.bytes_transferred != t.bytes_transferred
                || now.state != t.state
                || now.place_in_queue != t.place_in_queue
            {
                return Ok(false);
            }
        }
        ensure!(cancel(user, &t.id), "slskd rejected cancellation");
        for _ in 0..3 {
            match lookup(&id)? {
                None => return Ok(true),
                Some(check) if check.id == t.id && check.state.is_terminal() => {
                    return Ok(!check.state.succeeded());
                }
                _ => wait(Duration::from_millis(300)),
            }
        }
        anyhow::bail!("slskd still reports an active transfer")
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stalled_peer_requires_no_progress_and_a_confirmed_stop() -> Result<()> {
        let target = "soulseek:42:0:peer:f.flac";
        let t: Transfer = serde_json::from_value(serde_json::json!({
            "id":"abc","username":"peer","filename":"f.flac","size":42,"state":"InProgress"
        }))?;
        let mut advancing = t.clone();
        advancing.bytes_transferred = 1;
        let mut samples = [t.clone(), advancing].into_iter();
        assert!(!stop_with(
            target,
            Stop::Stalled,
            |_| Ok(samples.next()),
            |_, _| panic!("cancelled moving transfer"),
            |_| {}
        )?);
        let mut samples = [t.clone(), t.clone()].into_iter();
        assert!(stop_with(
            target,
            Stop::Stalled,
            |_| Ok(samples.next()),
            |user, id| user == "peer" && id == "abc",
            |_| {}
        )?);
        assert!(
            stop_with(
                target,
                Stop::Stalled,
                |_| Ok(Some(t.clone())),
                |_, _| true,
                |_| {}
            )
            .is_err()
        );
        assert!(
            stop_with(
                target,
                Stop::Manual,
                |_| Ok(Some(t.clone())),
                |_, _| false,
                |_| {}
            )
            .is_err()
        );
        let mut completed = t;
        completed.state.0 = "Completed, Succeeded".into();
        assert!(!stop_with(
            target,
            Stop::Manual,
            |_| Ok(Some(completed.clone())),
            |_, _| panic!("cancelled completed transfer"),
            |_| {}
        )?);
        Ok(())
    }

    #[test]
    fn queue_timeout_checks_live_position_and_confirms_cancellation() -> Result<()> {
        let target = "soulseek:42:0:peer:f.flac";
        let queued: Transfer = serde_json::from_value(serde_json::json!({
            "id":"abc","username":"peer","filename":"f.flac","size":42,"state":"Queued, Remotely","placeInQueue":678
        }))?;
        let reason = Stop::Queued(Some(678));
        let mut done = queued.clone();
        done.state.0 = "Completed, Cancelled".into();
        let mut samples = [queued.clone(), done].into_iter();
        assert!(stop_with(
            target,
            reason,
            |_| Ok(samples.next()),
            |u, id| u == "peer" && id == "abc",
            |_| {}
        )?);
        for (state, position) in [
            ("Queued, Remotely", Some(677)),
            ("Queued", None),
            ("InProgress", Some(678)),
            ("Initializing", None),
        ] {
            let mut now = queued.clone();
            now.state.0 = state.into();
            now.place_in_queue = position;
            assert!(!stop_with(
                target,
                reason,
                |_| Ok(Some(now.clone())),
                |_, _| panic!("cancelled moving download"),
                |_| {}
            )?);
        }
        Ok(())
    }
    #[test]
    fn only_the_expected_transfer_can_be_stopped() -> Result<()> {
        let id = batch_id("peer", "f.flac", 0);
        let batch: Batch = serde_json::from_value(serde_json::json!({"id":id,"transfers":[
            {"id":"abc","username":"peer","filename":"f.flac","size":42,"state":"InProgress"}
        ]}))?;
        let target = "soulseek:42:0:peer:f.flac";
        assert!(exact(batch.clone(), &id, target)?.is_some());
        assert!(exact(batch.clone(), &batch_id("peer", "f.flac", 1), target).is_err());
        for bad in [
            "soulseek:43:0:peer:f.flac",
            "soulseek:42:0:peer2:f.flac",
            "soulseek:42:0:peer:x/f.flac",
        ] {
            assert!(exact(batch.clone(), &id, bad).is_err())
        }
        let mut many = batch;
        many.transfers.push(many.transfers[0].clone());
        assert!(exact(many, &id, target).is_err());
        Ok(())
    }
}
