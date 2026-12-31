pub mod acquire;
pub mod analysis;
pub mod anlz;
pub mod artwork;
pub mod audio;
pub mod cancel;
pub mod check;
pub mod compat;
pub mod config;
pub mod db;
pub mod dump;
pub mod fingerprint;
pub mod flac;
pub mod format;
pub mod import;
pub mod library;
pub mod paths;
pub mod pending;
pub mod phaseit;
pub mod platform;
pub mod playlist_edit;
pub mod playlist_xml;
pub mod playlists;
pub(crate) mod presence;
pub(crate) mod proc;

/// Prepare a media helper with the same configured tools and search path as
/// the bundled app, including when Finder launched it.
pub fn media_command(program: &str) -> std::process::Command {
    proc::capture(program)
}
pub mod query;
pub mod relink;
pub mod relocate;
pub mod select;
pub mod session;
pub mod settings;
pub mod transfer;
pub mod tui;
