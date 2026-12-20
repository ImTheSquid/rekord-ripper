//! Local discovery and filing workflows adapted from Magpie (bed5583).
mod acquire;
mod archive;
mod backups;
mod bandcamp;
mod batch;
mod cart;
mod catalog;
mod config;
mod discovery;
mod downloads;
mod filing;
mod inbox;
mod library;
mod meter;
mod offers;
mod peer_album;
mod queue;
mod remote;
mod session;
mod shop;
mod sources;
mod transfers;

use std::{
    path::{Path, PathBuf},
    process::Command,
};

fn state_dir(home: &Path) -> PathBuf {
    home.join("Library/Application Support/rekord-ripper/discovery")
}

fn cli() -> Command {
    let bundled = std::env::current_exe().ok().and_then(|path| {
        let cli = path.parent()?.parent()?.join("Helpers/rekord-ripper");
        cli.is_file().then_some(cli)
    });
    Command::new(bundled.unwrap_or_else(|| "rekord-ripper".into()))
}

mod engine;
pub use engine::Discovery;

static LIBRARY_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
static LIBRARY_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Serialize Discovery's library writes with the app's existing session.
pub fn library_gate() -> std::sync::MutexGuard<'static, ()> {
    LIBRARY_GATE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn library_revision() -> u64 {
    LIBRARY_REVISION.load(std::sync::atomic::Ordering::Acquire)
}

fn library_changed() {
    LIBRARY_REVISION.fetch_add(1, std::sync::atomic::Ordering::Release);
}
