use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

use rekord_ripper::acquire;
use rekord_ripper::analysis::{self, CopyOpts};
use rekord_ripper::anlz::{self, ExportGridsOpts};
use rekord_ripper::config::{Config, Credentials};
use rekord_ripper::db::{self, MasterDb, SafetyOpts};
use rekord_ripper::dump;
use rekord_ripper::paths;
use rekord_ripper::phaseit;
use rekord_ripper::query;
use rekord_ripper::tui;

#[derive(Parser)]
#[command(name = "rekord-ripper", version, about = "Rekordbox analysis utility")]
struct Cli {
    /// Bypass the "rekordbox is running" hard refuse on any mutating command.
    #[arg(
        long = "i-know-rekordbox-is-open-and-may-corrupt-my-data",
        global = true
    )]
    bypass_rekordbox_check: bool,

    /// Path to config.toml. Overrides REKORD_RIPPER_CONFIG and the default
    /// location.
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum PlaylistCmd {
    /// Add the tracks QUERY picks, skipping any already in the playlist.
    Add {
        playlist: String,
        /// Insert at this 1-based position instead of at the end.
        #[arg(long)]
        at: Option<usize>,
        #[command(flatten)]
        write: WriteArgs,
        #[arg(required = true)]
        query: Vec<String>,
    },
    /// Remove the tracks QUERY picks from the playlist.
    Remove {
        playlist: String,
        #[command(flatten)]
        write: WriteArgs,
        #[arg(required = true)]
        query: Vec<String>,
    },
    /// Move the tracks QUERY picks to a 1-based position, keeping their order.
    Move {
        playlist: String,
        #[arg(long)]
        to: usize,
        #[command(flatten)]
        write: WriteArgs,
        #[arg(required = true)]
        query: Vec<String>,
    },
    /// Create an empty playlist.
    Create {
        name: String,
        /// The folder to create it in. Top level when omitted.
        #[arg(long = "in")]
        folder: Option<String>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Delete a playlist. Its tracks stay in the library.
    Delete {
        playlist: String,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Reverse the most recent playlist edit made here, then the one before.
    Undo {
        #[command(flatten)]
        write: WriteArgs,
    },
}

#[derive(clap::Args)]
struct WriteArgs {
    /// Actually write to master.db. Without this, prints the change.
    #[arg(long)]
    apply: bool,
    /// Skip the confirmation prompt.
    #[arg(short = 'y', long)]
    yes: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Dump analysis state for tracks (all tracks if no query).
    ///
    /// Numeric queries match djmdContent.ID. Text queries support:
    /// words (AND), "phrases", -exclude, OR, p:playlist,
    /// is:local/cloud/stream/present/missing/lossy/lossless/locked,
    /// has:cues, type:mp3/m4a/flac/aiff/wav, bpm:, and len:.
    ///
    /// Put queries starting with `-` after `--`:
    ///   rekord-ripper dump --limit 5 -- p:"jack night" is:stream -remix
    Dump {
        /// Track ID, or a search. Omit to dump everything.
        query: Vec<String>,
        /// Maximum number of tracks to print. Defaults to 10 when searching;
        /// unlimited when listing all (no query).
        #[arg(short, long)]
        limit: Option<u32>,
    },

    /// Copy analysis (cues, beat grid, BPM, key, mixer params) from one track
    /// onto one or more destinations.
    Cp {
        /// Source track ID — the analyzed track to read from.
        src: String,
        /// Destination track IDs — receive a copy of `src`'s analysis.
        #[arg(required = true)]
        dst: Vec<String>,
        /// Overwrite cues on destinations that already have some.
        #[arg(long)]
        replace: bool,
        /// After copying, set bit 7 of djmdContent.Analysed on each destination
        /// so rekordbox won't re-analyze and lose your copied state.
        #[arg(long)]
        lock: bool,
        /// Print the plan without applying it.
        #[arg(long)]
        dry_run: bool,
    },

    /// Interactive two-column TUI. Source on the left, destinations on the
    /// right, with search bars, multi-select, fuzzy-match-from-source toggle,
    /// and an auto-mode filter for unanalyzed destinations.
    Tui,

    /// Batch-match unanalyzed (or unlocked) tracks to a similar analyzed source
    /// by normalized title + artist + duration, then copy. Default = dry-run;
    /// pass --apply to write.
    Auto {
        /// Maximum number of matched plans to consider.
        #[arg(short, long)]
        limit: Option<u32>,
        /// Actually apply matched plans. Without this, prints proposals only.
        #[arg(long)]
        apply: bool,
        /// Overwrite cues on destinations that already have some.
        #[arg(long)]
        replace: bool,
        /// Set the lock bit on destinations after copy.
        #[arg(long)]
        lock: bool,
        /// Tolerance on track length difference (in integer seconds).
        #[arg(long, default_value_t = 1)]
        duration_tol_secs: i64,
        /// Allow destinations that already have cues (still gated by --replace).
        #[arg(long)]
        include_cued: bool,
    },

    /// Search all enabled backends and display comparable offers.
    ///
    /// Prices are grouped by currency without conversion.
    Shop {
        /// Free-text query. Omit when using --track-id.
        query: Vec<String>,
        /// Build query from a rekordbox track ID (repeatable).
        #[arg(long, value_name = "ID", conflicts_with = "query")]
        track_id: Vec<String>,
        /// Shop for library tracks matching a search query (e.g. 'p:"jn next" is:stream').
        #[arg(long = "match", value_name = "QUERY", conflicts_with = "query")]
        match_query: Option<String>,
        /// Maximum tracks --match may queue.
        #[arg(long, value_name = "N", default_value_t = 25)]
        match_max: usize,
        /// Restrict to these backends. Repeatable; defaults to all enabled.
        #[arg(long, value_name = "BACKEND")]
        backend: Vec<acquire::BackendId>,
        /// Raw hits requested per backend.
        #[arg(long)]
        limit: Option<usize>,
        /// Top offers per backend to price-probe. 0 skips probing.
        #[arg(long, value_name = "N")]
        enrich: Option<usize>,
        /// Primary sort axis.
        #[arg(long, value_enum, default_value_t)]
        sort: acquire::shop::SortMode,
        /// Show only offers priced in this ISO currency code (e.g. GBP).
        #[arg(long, value_name = "CODE")]
        currency: Option<String>,
        /// Hide offers with no lossless format.
        #[arg(long)]
        lossless_only: bool,
        /// Machine-readable output, for scripting.
        #[arg(long)]
        json: bool,
        /// Treat any backend failure as fatal instead of degrading to a partial
        /// table.
        #[arg(long)]
        strict: bool,
    },

    /// Open an offer's purchase page in your browser.
    Buy {
        /// Search terms.
        query: Vec<String>,
        /// Build the query from a track already in your library.
        #[arg(long, value_name = "ID", conflicts_with = "query")]
        track_id: Option<String>,
        /// Buy this exact offer, skipping the search. The scriptable form.
        #[arg(long, value_name = "REF")]
        offer: Option<acquire::ItemRef>,
        /// Auto-pick the top-ranked offer from this backend.
        #[arg(long, value_name = "BACKEND")]
        from: Option<acquire::BackendId>,
        /// Auto-pick this printed row. NOT stable between runs — use --offer in
        /// scripts.
        #[arg(long, value_name = "N")]
        pick: Option<usize>,
        /// Print the purchase URL instead of launching a browser.
        #[arg(long)]
        print_url: bool,
        /// Raw hits requested per backend.
        #[arg(long)]
        limit: Option<usize>,
        /// Top offers per backend to price-probe.
        #[arg(long, value_name = "N")]
        enrich: Option<usize>,
        /// Skip the confirmation prompt.
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// Download a free track, or one you already own, and optionally queue its
    /// analysis transfer.
    Fetch {
        /// A backend URL or an item ref.
        target: Option<String>,
        /// The offer to fetch, instead of a URL.
        #[arg(long, value_name = "REF")]
        offer: Option<acquire::ItemRef>,
        /// Where to put it. Defaults to the configured download directory.
        #[arg(long, value_name = "DIR")]
        out: Option<PathBuf>,
        /// Queue an analysis transfer from this track onto the downloaded file,
        /// to run once rekordbox has imported it.
        #[arg(long, value_name = "ID")]
        src_track_id: Option<String>,
        /// Override the configured format preference for this run.
        #[arg(long, value_name = "LIST", value_delimiter = ',')]
        format: Option<Vec<acquire::AudioFormat>>,
        /// Overwrite an existing file of the same name.
        #[arg(long)]
        overwrite: bool,
        /// Set the lock bit on the destination after the transfer.
        #[arg(long)]
        lock: bool,
        /// SoundCloud only: require the artist-enabled original download and never
        /// fall back to a lossy stream rip.
        #[arg(long)]
        original_only: bool,
    },

    /// Inspect and apply queued analysis transfers.
    Pending {
        /// Just list what is queued, without checking imports or fingerprinting.
        #[arg(long, conflicts_with_all = ["apply", "clear"])]
        list: bool,
        /// Apply the transfers whose files have been imported and which pass the
        /// fingerprint gate. Without this, prints proposals only.
        #[arg(long)]
        apply: bool,
        /// Create rekordbox rows for unimported downloads (requires import.insert_content_rows = true).
        #[arg(long, conflicts_with_all = ["list", "clear"])]
        import: bool,
        /// Skip confirmation prompts.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Transfer without fingerprint verification (records entry as UNVERIFIED).
        #[arg(long, conflicts_with_all = ["list", "clear", "clear_all"])]
        force: bool,
        /// Forget a queued transfer.
        #[arg(long, value_name = "ID")]
        clear: Option<i64>,
        /// Forget every queued transfer. The downloaded files are left alone.
        #[arg(long, conflicts_with_all = ["list", "apply", "import", "clear"])]
        clear_all: bool,
    },

    /// Create rekordbox track rows for audio files.
    ///
    /// Default = dry-run. Requires import.insert_content_rows = true in config.toml.
    Import {
        /// Audio files to add.
        files: Vec<PathBuf>,
        /// Override the track title. Only valid with a single file.
        #[arg(long)]
        title: Option<String>,
        /// Override the artist. Only valid with a single file.
        #[arg(long)]
        artist: Option<String>,
        /// Copy this track's analysis onto the imported file, gated on a
        /// fingerprint match. Only valid with a single file.
        #[arg(long, value_name = "ID")]
        src_track_id: Option<String>,
        /// Set the lock bit on the imported track after the transfer.
        #[arg(long)]
        lock: bool,
        /// Actually write to master.db. Without this, prints what it would do.
        #[arg(long)]
        apply: bool,
        /// Skip the confirmation prompt.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Remove a row this tool inserted, by marking it deleted the way
        /// rekordbox does so the removal syncs.
        #[arg(long, value_name = "ID", conflicts_with_all = ["files", "src_track_id"])]
        undo: Option<String>,
    },

    /// Re-derive djmdContent.FileType from audio files and fix mismatches.
    /// Default = dry-run.
    Repair {
        /// Actually write to master.db. Without this, prints what it would do.
        #[arg(long)]
        apply: bool,
        /// Skip the confirmation prompt.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Only correct rows rekordbox cannot play, leaving mislabelled but
        /// working rows alone.
        #[arg(long)]
        unplayable_only: bool,
    },

    /// Backfill cover art from embedded tags, sidecars, or (--from-sources) backends.
    /// Default = dry-run.
    Artwork {
        /// Actually write to master.db. Without this, prints what it would do.
        #[arg(long)]
        apply: bool,
        /// Skip confirmation prompts (skips matches needing review).
        #[arg(short = 'y', long)]
        yes: bool,
        /// Search enabled backends for missing cover art and embed it.
        #[arg(long)]
        from_sources: bool,
        /// Max tracks to search (default 50).
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Filter tracks using library query syntax.
        #[arg(long, value_name = "QUERY")]
        r#match: Option<String>,
        /// Minimum match confidence to show (0-100).
        #[arg(long, value_name = "N", default_value_t = 55)]
        min_score: u8,
        /// Minimum confidence for automatic bulk apply (0-100).
        #[arg(long, value_name = "N", default_value_t = STRONG_MATCH)]
        auto_score: u8,
    },

    /// Convert incompatible local tracks for a target player and repoint rekordbox rows.
    /// Default = dry-run.
    Compat {
        /// The level to convert for. Defaults to `default_level` under [compat].
        #[arg(long, value_name = "NAME")]
        level: Option<String>,
        /// List the built-in and configured levels, then stop.
        #[arg(long, conflicts_with_all = ["level", "undo"])]
        levels: bool,
        /// Only consider tracks matching this library query, in the same syntax
        /// as `dump`.
        #[arg(long, value_name = "QUERY")]
        r#match: Option<String>,
        /// Convert at most this many tracks.
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Re-encode incompatible lossy files as 320k MP3.
        #[arg(long)]
        allow_lossy: bool,
        /// Convert Cloud Library Sync rows too. The converted file is written
        /// into the sync folder beside the original, so Dropbox uploads it and
        /// every synced device gets the repointed row.
        #[arg(long)]
        include_cloud: bool,
        /// Files probed and converted at once. Defaults to half the cores.
        #[arg(long, value_name = "N")]
        jobs: Option<usize>,
        /// Actually convert and write to master.db. Without this, prints what it
        /// would do.
        #[arg(long)]
        apply: bool,
        /// Skip the confirmation prompt.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Point a converted track back at its original file.
        #[arg(long, value_name = "ID", conflicts_with_all = ["level", "match", "allow_lossy", "include_cloud", "limit"])]
        undo: Option<String>,
    },

    /// Check audio files for corruption, player compatibility, and missing FLAC seek tables.
    /// Default = dry-run.
    Check {
        /// The level to check playability against. Defaults to `default_level`
        /// under [compat]; with neither, playability is not checked.
        #[arg(long, value_name = "NAME")]
        level: Option<String>,
        /// Only check tracks matching this library query, in the same syntax
        /// as `dump`.
        #[arg(long, value_name = "QUERY", conflicts_with = "path")]
        r#match: Option<String>,
        /// Check Cloud Library Sync rows too, through the sync folder.
        #[arg(long, conflicts_with = "path")]
        include_cloud: bool,
        /// Check every audio file under this folder instead of the library,
        /// e.g. a USB stick's Contents. Repeatable.
        #[arg(long, value_name = "DIR")]
        path: Vec<PathBuf>,
        /// Files checked at once. Defaults to half the cores.
        #[arg(long, value_name = "N")]
        jobs: Option<usize>,
        /// Add the missing seek tables. Without this, only reports.
        #[arg(long)]
        apply: bool,
        /// Skip the confirmation prompt.
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// Swap playlist entries from streaming tracks to matching local files.
    /// Default = dry-run.
    Relink {
        /// Actually write to master.db. Without this, prints the pairs.
        #[arg(long)]
        apply: bool,
        /// Skip the confirmation prompt.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Point the entries of the most recent relink back at their streams.
        #[arg(long)]
        undo: bool,
    },

    /// Add tracks to a rekordbox playlist, remove or reorder them, or create
    /// a playlist. Default = dry-run.
    ///
    /// PLAYLIST is the playlist's ID, its path (`"gigs/warmup"`), or its name
    /// when no other playlist shares it. QUERY is the search `dump` takes, or
    /// track IDs. Put a query with a leading `-` after `--`.
    Playlist {
        #[command(subcommand)]
        cmd: PlaylistCmd,
    },

    /// Compare two audio files by fingerprint and print diagnostic metrics.
    Fp {
        /// First audio file.
        a: PathBuf,
        /// Second audio file.
        b: PathBuf,
        /// Seconds of audio to fingerprint from the start of each file. Both
        /// sides always use the same window.
        #[arg(long, value_name = "N")]
        secs: Option<u32>,
    },

    /// Analyze tracks with PhaseIt v1.0 (whole-song metrical phase-field beat
    /// grid model) and optionally write Rekordbox PQTZ beat grids back to
    /// `ANLZ0000.DAT` and `master.db`. Default = dry-run.
    ///
    /// Pass `--file <AUDIO>` to analyze a standalone file without touching
    /// Rekordbox, or pass a library track ID / search query (same syntax as
    /// `dump`). Already-locked tracks (`Analysed & 0x80 != 0`) are skipped by
    /// default unless `--include-locked` is passed.
    Analyze {
        /// Track ID or library search query (same syntax as `dump`).
        #[arg(conflicts_with = "file")]
        query: Vec<String>,
        /// Analyze a standalone audio file directly (does not open master.db).
        #[arg(long, value_name = "PATH", conflicts_with_all = ["query", "apply", "lock", "include_locked", "limit"])]
        file: Option<PathBuf>,
        /// Optional path to write full JSON output (beats + metadata).
        #[arg(short, long, value_name = "PATH")]
        out: Option<PathBuf>,
        /// Beat-grid decoding mode: auto, constant, or elastic.
        #[arg(long, value_enum, default_value_t = phaseit::decoder::DecodeMode::Auto)]
        mode: phaseit::decoder::DecodeMode,
        /// Explicit path to a PhaseIt ONNX model (defaults to auto-cached PhaseIt v1.0.0).
        #[arg(long, value_name = "PATH")]
        model: Option<PathBuf>,
        /// Use Apple CoreML execution provider on macOS (default uses multi-threaded CPU).
        #[arg(long)]
        coreml: bool,
        /// CPU core budget (`0` = half available cores).
        #[arg(short = 'j', long, value_name = "N")]
        threads: Option<usize>,
        /// Actually write PQTZ beat grids to ANLZ0000.DAT and master.db.
        #[arg(long)]
        apply: bool,
        /// Skip the confirmation prompt when applying.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Set bit 7 (0x80) of djmdContent.Analysed after writing so Rekordbox
        /// won't overwrite your PhaseIt grid.
        #[arg(long)]
        lock: bool,
        /// Allow overwriting tracks that already have the Rekordbox lock bit set.
        #[arg(long)]
        include_locked: bool,
        /// Maximum number of library tracks to analyze.
        #[arg(short, long, value_name = "N")]
        limit: Option<usize>,
        /// Extra Cloud Library Sync root(s) used to resolve `/contents_*` paths
        /// (repeatable; Rekordbox's configured Dropbox sync folder is checked automatically).
        #[arg(long = "cloud-root", value_name = "DIR")]
        cloud_roots: Vec<PathBuf>,
        /// Print machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },

    /// Export Rekordbox PQTZ beat grids and djmdCue markers as JSONL for ML
    /// training (read-only). Defaults to locked tracks (`Analysed & 0x80 != 0`)
    /// with present local audio files.
    ExportGrids {
        /// Destination JSONL path (defaults to stdout when omitted or `-`).
        #[arg(short, long, value_name = "PATH")]
        out: Option<PathBuf>,
        /// Include unlocked tracks as well as locked tracks.
        #[arg(long)]
        include_unlocked: bool,
        /// Optional search filter using the same query language as `dump`.
        #[arg(short, long, value_name = "QUERY")]
        query: Option<String>,
        /// Maximum number of tracks to export.
        #[arg(short, long, value_name = "N")]
        limit: Option<usize>,
        /// Source identifier stored on each exported row (e.g. `rekordbox:jack`).
        #[arg(long, default_value = "rekordbox")]
        source: String,
        /// Optional Dropbox / Rekordbox Cloud Sync root(s) used to resolve
        /// `/contents_*` paths (repeatable).
        #[arg(long = "cloud-root", value_name = "DIR")]
        cloud_roots: Vec<PathBuf>,
    },

    /// Report enabled acquisition backends, credential status, and required tools.
    Backends,

    /// Show where config.toml lives, or write a commented starter file.
    Config {
        /// Write a starter config.toml, with every value at its default.
        #[arg(long)]
        init: bool,
        /// Overwrite an existing config.toml.
        #[arg(long, requires = "init")]
        force: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let safety = SafetyOpts {
        bypass_rekordbox_check: cli.bypass_rekordbox_check,
    };
    let config_path = paths::config_path(cli.config.as_deref())?;

    // Open master.db only for commands that actually read it, so a missing or
    // broken rekordbox install cannot stop you running `backends` to find out why.
    let mut db = match needs_database(&cli.cmd) {
        true => Some(MasterDb::open()?),
        false => None,
    };

    match cli.cmd {
        Cmd::Backends => {
            let cfg = Config::load(&config_path)?;
            let creds = Credentials::load(&paths::credentials_path()?)?;
            acquire::report::run(&cfg, &creds, &config_path)?
        }
        Cmd::Config { init, force } => run_config(&config_path, init, force)?,
        Cmd::Repair {
            apply,
            yes,
            unplayable_only,
        } => run_repair(
            db.as_mut().expect("repair needs the db"),
            safety,
            apply,
            yes,
            unplayable_only,
        )?,
        Cmd::Artwork {
            apply,
            yes,
            from_sources,
            limit,
            r#match,
            min_score,
            auto_score,
        } => {
            let cfg = Config::load(&config_path)?;
            let creds = Credentials::load(&paths::credentials_path()?)?;
            run_artwork(
                db.as_mut().expect("artwork needs the db"),
                &cfg,
                &creds,
                safety,
                ArtworkArgs {
                    apply,
                    yes,
                    from_sources,
                    limit,
                    match_query: r#match,
                    min_score,
                    auto_score,
                },
            )?
        }
        Cmd::Import {
            files,
            title,
            artist,
            src_track_id,
            lock,
            apply,
            yes,
            undo,
        } => {
            let cfg = Config::load(&config_path)?;
            run_import(
                db.as_mut().expect("import needs the db"),
                &cfg,
                safety,
                ImportArgs {
                    files,
                    title,
                    artist,
                    src_track_id,
                    lock,
                    apply,
                    yes,
                    undo,
                },
            )?
        }
        Cmd::Compat {
            level,
            levels,
            r#match,
            limit,
            allow_lossy,
            include_cloud,
            jobs,
            apply,
            yes,
            undo,
        } => {
            let cfg = Config::load(&config_path)?;
            if levels {
                list_levels(&cfg)?;
            } else {
                let db = db.as_mut().expect("compat needs the db");
                match undo {
                    Some(id) => undo_compat(db, safety, &id, apply, yes)?,
                    None => run_compat(
                        db,
                        &cfg,
                        safety,
                        CompatArgs {
                            level,
                            match_query: r#match,
                            limit,
                            allow_lossy,
                            include_cloud,
                            jobs,
                            apply,
                            yes,
                        },
                    )?,
                }
            }
        }
        Cmd::Check {
            level,
            r#match,
            include_cloud,
            path,
            jobs,
            apply,
            yes,
        } => {
            let cfg = Config::load(&config_path)?;
            run_check(
                db.as_ref(),
                &cfg,
                CheckArgs {
                    level,
                    match_query: r#match,
                    include_cloud,
                    paths: path,
                    jobs,
                    apply,
                    yes,
                },
            )?
        }
        Cmd::Relink { apply, yes, undo } => run_relink(
            db.as_mut().expect("relink needs the db"),
            safety,
            apply,
            yes,
            undo,
        )?,
        Cmd::Playlist { cmd } => {
            run_playlist(db.as_mut().expect("playlist needs the db"), safety, cmd)?
        }
        Cmd::Fp { a, b, secs } => {
            let cfg = Config::load(&config_path)?;
            run_fp(&a, &b, secs.unwrap_or(cfg.fingerprint.window_secs), &cfg)?
        }
        Cmd::Buy {
            query,
            track_id,
            offer,
            from,
            pick,
            print_url,
            limit,
            enrich,
            yes,
        } => {
            let cfg = Config::load(&config_path)?;
            let creds = Credentials::load(&paths::credentials_path()?)?;
            acquire::cmd::buy(
                db.as_ref(),
                &cfg,
                &creds,
                acquire::cmd::BuyArgs {
                    query: query.join(" "),
                    track_id,
                    selector: acquire::pick::Selector {
                        offer,
                        from,
                        row: pick,
                    },
                    print_url,
                    limit,
                    enrich,
                    yes,
                },
            )?
        }
        Cmd::Fetch {
            target,
            offer,
            out,
            src_track_id,
            format,
            overwrite,
            lock,
            original_only,
        } => {
            let cfg = Config::load(&config_path)?;
            let creds = Credentials::load(&paths::credentials_path()?)?;
            acquire::cmd::fetch(
                db.as_ref(),
                &cfg,
                &creds,
                acquire::cmd::FetchArgs {
                    target,
                    offer,
                    out,
                    src_track_id,
                    format_pref: format,
                    overwrite,
                    lock,
                    original_only,
                },
            )?
        }
        Cmd::Pending {
            list,
            apply,
            import,
            yes,
            force,
            clear,
            clear_all,
        } => {
            let cfg = Config::load(&config_path)?;
            let action = match (clear, clear_all, list) {
                (Some(id), _, _) => acquire::cmd::PendingAction::Clear { id },
                (None, true, _) => acquire::cmd::PendingAction::ClearAll { yes },
                (None, false, true) => acquire::cmd::PendingAction::List,
                (None, false, false) => acquire::cmd::PendingAction::Apply {
                    dry_run: !apply,
                    import,
                    yes,
                    force,
                },
            };
            acquire::cmd::pending(
                db.as_mut().expect("pending needs the db"),
                &cfg,
                safety,
                action,
            )?
        }
        Cmd::Shop {
            query,
            track_id,
            match_query,
            match_max,
            backend,
            limit,
            enrich,
            sort,
            currency,
            lossless_only,
            json,
            strict,
        } => {
            let cfg = Config::load(&config_path)?;
            let creds = Credentials::load(&paths::credentials_path()?)?;
            run_shop(
                db.as_ref(),
                &cfg,
                &creds,
                ShopArgs {
                    query: query.join(" "),
                    track_id,
                    match_query,
                    match_max,
                    backend,
                    limit,
                    enrich,
                    sort,
                    currency,
                    lossless_only,
                    json,
                    strict,
                },
            )?
        }
        Cmd::Analyze {
            query,
            file,
            out,
            mode,
            model,
            coreml,
            threads,
            apply,
            yes,
            lock,
            include_locked,
            limit,
            cloud_roots,
            json,
        } => run_analyze(
            db.as_mut(),
            safety,
            AnalyzeArgs {
                query,
                file,
                out,
                mode,
                model,
                coreml,
                threads,
                apply,
                yes,
                lock,
                include_locked,
                limit,
                cloud_roots,
                json,
            },
        )?,
        Cmd::ExportGrids {
            out,
            include_unlocked,
            query,
            limit,
            source,
            cloud_roots,
        } => {
            let summary = anlz::export_grids(
                db.as_ref().expect("export-grids needs the db"),
                &ExportGridsOpts {
                    out,
                    query,
                    locked_only: !include_unlocked,
                    limit,
                    source_label: source,
                    cloud_roots,
                },
            )?;
            eprintln!(
                "exported {} tracks ({} constant BPM, {} dynamic, {} with cues) — skipped: {} unlocked, {} no local file, {} no ANLZ, {} no PQTZ, {} parse error",
                summary.exported,
                summary.constant_bpm,
                summary.dynamic_bpm,
                summary.with_cues,
                summary.skipped_unlocked,
                summary.skipped_no_local_file,
                summary.skipped_no_anlz,
                summary.skipped_no_pqtz,
                summary.skipped_parse_error,
            );
        }
        Cmd::Dump { query, limit } => {
            let query = query::join_argv(&query);
            dump::run(
                db.as_ref().expect("dump needs the db"),
                Some(query.trim()).filter(|q| !q.is_empty()),
                limit,
            )?
        }
        Cmd::Tui => tui::run(db.take().expect("tui needs the db"), safety)?,
        Cmd::Cp {
            src,
            dst,
            replace,
            lock,
            dry_run,
        } => run_cp(
            db.as_mut().expect("cp needs the db"),
            &src,
            &dst,
            CopyOpts { replace, lock },
            dry_run,
            safety,
        )?,
        Cmd::Auto {
            limit,
            apply,
            replace,
            lock,
            duration_tol_secs,
            include_cued,
        } => run_auto(
            db.as_mut().expect("auto needs the db"),
            AutoArgs {
                limit,
                apply,
                opts: CopyOpts { replace, lock },
                duration_tol_secs,
                include_cued,
                safety,
            },
        )?,
    }
    Ok(())
}

struct ImportArgs {
    files: Vec<PathBuf>,
    title: Option<String>,
    artist: Option<String>,
    src_track_id: Option<String>,
    lock: bool,
    apply: bool,
    yes: bool,
    undo: Option<String>,
}

fn run_import(db: &mut MasterDb, cfg: &Config, safety: SafetyOpts, args: ImportArgs) -> Result<()> {
    use owo_colors::OwoColorize;
    use rekord_ripper::{audio, import};

    if let Some(id) = &args.undo {
        return undo_import(db, cfg, safety, id, args.apply, args.yes);
    }
    if args.files.is_empty() {
        anyhow::bail!("at least one audio file is required");
    }
    let single = args.files.len() == 1;
    if !single && (args.title.is_some() || args.artist.is_some() || args.src_track_id.is_some()) {
        anyhow::bail!("--title, --artist, and --src-track-id require a single file");
    }

    // Gate 1: the config opt-in. Checked before anything is probed so a user who
    // has not opted in gets told, not a wall of output.
    if args.apply && !cfg.import.insert_content_rows {
        anyhow::bail!(
            "direct import is disabled; set insert_content_rows = true under [import] in {}",
            paths::config_path(None)?.display()
        );
    }

    let mut planned = Vec::new();
    for path in &args.files {
        let info = audio::probe(path)?;
        let new = import::plan_insert(
            db,
            path,
            &info,
            args.title.as_deref(),
            args.artist.as_deref(),
        )?;
        println!("{}", import::render(&new));
        println!(
            "  {:<18} {}",
            "AnalysisDataPath",
            format!("{} (after the transfer)", import::anlz_path_for(&new)).dimmed()
        );
        println!();
        planned.push(new);
    }
    // Several files by the same new artist mint one artist row between them,
    // not one each — planning happens before any of it is inserted.
    import::dedupe_lookups(&mut planned);

    if !args.apply {
        eprintln!(
            "{} plan for {} file(s). Dry-run; pass --apply to write.",
            "ok:".green(),
            planned.len()
        );
        return Ok(());
    }

    // Gate 2: an explicit yes, having seen the rows.
    if !args.yes && !confirm_stdin(&format!("insert {} row(s) into master.db?", planned.len()))? {
        println!("cancelled.");
        return Ok(());
    }

    // Gate 3: the same refusal and backup discipline as cp and auto.
    db::safety_preflight(safety)?;
    let backup = db.backup()?;
    eprintln!("backed up to: {}", backup.display());

    for new in &planned {
        let mut note = rekord_ripper::import::insert(db, new)?;
        note.backup = Some(backup.to_string_lossy().into_owned());
        let note_path = note.write_beside(&backup)?;
        eprintln!("{} track {} — {}", "inserted:".green(), new.id, new.title);
        eprintln!(
            "  undo with: {}",
            format!("rekord-ripper import --undo {} --apply", new.id).bold()
        );
        eprintln!("  {}", format!("note: {}", note_path.display()).dimmed());
    }

    // The payoff: the row exists now, so the transfer can run immediately
    // instead of waiting for a manual drag.
    if let (Some(src_id), Some(new)) = (&args.src_track_id, planned.first()) {
        transfer_onto_import(db, cfg, safety, src_id, new, args.lock)?;
    }
    Ok(())
}

fn run_repair(
    db: &mut MasterDb,
    safety: SafetyOpts,
    apply: bool,
    yes: bool,
    unplayable_only: bool,
) -> Result<()> {
    use owo_colors::OwoColorize;
    use rekord_ripper::import::{self, file_type_name};

    eprintln!("probing every local and synced cloud track …");
    let mut fixes = import::scan_file_types(db)?;
    if unplayable_only {
        fixes.retain(|f| f.unplayable);
    }
    if fixes.is_empty() {
        eprintln!("{} every FileType matches its file.", "ok:".green());
        return Ok(());
    }

    let broken = fixes.iter().filter(|f| f.unplayable).count();
    for fix in &fixes {
        let arrow = format!(
            "{} -> {}",
            file_type_name(fix.current),
            file_type_name(Some(fix.correct))
        );
        let name = std::path::Path::new(&fix.path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| fix.path.clone());
        if fix.unplayable {
            println!("  {} {:<28} {}", "unplayable".red(), arrow, name);
        } else {
            println!("  {} {:<28} {}", "mislabelled".yellow(), arrow, name);
        }
    }
    println!();
    eprintln!(
        "{} row(s) to correct, {broken} of them unplayable today.",
        fixes.len()
    );

    if !apply {
        eprintln!("Dry-run; pass --apply to write.");
        return Ok(());
    }
    if !yes && !confirm_stdin(&format!("correct {} row(s) in master.db?", fixes.len()))? {
        println!("cancelled.");
        return Ok(());
    }

    db::safety_preflight(safety)?;
    let backup = db.backup()?;
    eprintln!("backed up to: {}", backup.display());
    let n = import::apply_file_type_fixes(db, &fixes)?;
    eprintln!("{} corrected {n} row(s).", "ok:".green());
    eprintln!("rekordbox must be restarted to re-read them.");
    Ok(())
}

struct ArtworkArgs {
    apply: bool,
    yes: bool,
    from_sources: bool,
    limit: Option<usize>,
    match_query: Option<String>,
    min_score: u8,
    auto_score: u8,
}

/// Backends whose search results carry a cover URL, so a source backfill has
/// something to use without a second request.
///
/// Soulseek is deliberately absent: its art sits in the peer's folder and needs
/// a transfer, which is `[soulseek] fetch_folder_image`'s job at download time.
const ART_CAPABLE_BACKENDS: [acquire::BackendId; 2] =
    [acquire::BackendId::Bandcamp, acquire::BackendId::SoundCloud];

/// Tracks a source search will look for before it stops, unless `--limit` says
/// otherwise. One search per track, so this is a network-cost guard.
const DEFAULT_SEARCH_LIMIT: usize = 50;

/// A match strong enough to apply without being looked at.
///
/// `shop::similarity` gives 70 for an exact title, +20 for the artist and +10
/// for a duration within two seconds — so this needs the title to match exactly
/// *and* one of the other two to agree. Anything less goes to the manual pass.
const STRONG_MATCH: u8 = 80;

/// One track's proposed cover, waiting to be applied or reviewed.
struct CoverProposal {
    gap: rekord_ripper::import::ArtworkGap,
    /// How the offer described itself, for the review line.
    offer: String,
    backend: acquire::BackendId,
    score: u8,
    url: String,
}

/// Backfill cover art onto local rows that have none.
fn run_artwork(
    db: &mut MasterDb,
    cfg: &Config,
    creds: &Credentials,
    safety: SafetyOpts,
    args: ArtworkArgs,
) -> Result<()> {
    use owo_colors::OwoColorize;
    use rekord_ripper::import;

    eprintln!("looking for cover art on every local track without any …");
    let scan = import::scan_artwork(db)?;

    for fix in &scan.local {
        println!(
            "  {:<10} {}",
            fix.source.to_string().cyan(),
            base(&fix.path)
        );
    }
    if !scan.local.is_empty() {
        eprintln!(
            "{} row(s) can be given the cover already in their file.",
            scan.local.len()
        );
    }

    // Searching a source is the only way to fix the rest, and it is opt-in
    // because it is a request per track and a guess at the end of it.
    let mut strong: Vec<CoverProposal> = Vec::new();
    let mut weak: Vec<CoverProposal> = Vec::new();
    if args.from_sources && !scan.gaps.is_empty() {
        let (found, searched) = search_for_covers(db, cfg, creds, &scan.gaps, &args)?;
        for p in found {
            if p.score >= args.auto_score {
                strong.push(p);
            } else {
                weak.push(p);
            }
        }
        if searched > 0 {
            eprintln!(
                "searched {searched} track(s): {} strong, {} to review, {} unmatched.",
                strong.len(),
                weak.len(),
                searched - strong.len() - weak.len()
            );
        }
    } else if !scan.gaps.is_empty() {
        eprintln!(
            "{} local row(s) have no embedded cover. Pass {} to search backends.",
            scan.gaps.len(),
            "--from-sources".bold()
        );
    }

    let absent_note = || {
        if scan.absent > 0 {
            eprintln!(
                "note: {} additional row(s) lack cover art, but their files are not on disk.",
                scan.absent
            );
        }
    };

    if scan.local.is_empty() && strong.is_empty() && weak.is_empty() {
        eprintln!("{} nothing to do.", "ok:".green());
        absent_note();
        return Ok(());
    }

    for p in &strong {
        println!(
            "  {:<10} {}  {} {}",
            "source".green(),
            base(&p.gap.path),
            format!("{}%", p.score).bold(),
            format!("[{} {}]", p.backend, p.offer).dimmed()
        );
    }
    for p in &weak {
        println!(
            "  {:<10} {}  {} {}",
            "review".yellow(),
            base(&p.gap.path),
            format!("{}%", p.score).bold(),
            format!("[{} {}]", p.backend, p.offer).dimmed()
        );
    }
    println!();

    absent_note();

    if !args.apply {
        if !strong.is_empty() || !weak.is_empty() {
            note_stale_exports();
        }
        eprintln!("Dry-run; pass --apply to write.");
        return Ok(());
    }

    // The manual pass runs before anything is written, so a review that is
    // abandoned half way leaves the database untouched.
    let mut accepted = strong;
    if !weak.is_empty() {
        if args.yes {
            eprintln!(
                "skipping {} match(es) requiring review (--yes). Re-run without -y to review.",
                weak.len()
            );
        } else {
            accepted.extend(review_covers(weak)?);
        }
    }

    let total = scan.local.len() + accepted.len();
    if total == 0 {
        eprintln!("{} nothing accepted.", "ok:".green());
        return Ok(());
    }
    if !args.yes && !confirm_stdin(&format!("add art to {total} row(s) in master.db?"))? {
        println!("cancelled.");
        return Ok(());
    }

    db::safety_preflight(safety)?;
    let backup = db.backup()?;
    eprintln!("backed up to: {}", backup.display());

    let mut n = import::apply_artwork_fixes(db, &scan.local)?;
    let mut rewritten = Vec::new();
    if !accepted.is_empty() {
        // Downloaded first, so a network failure costs no database write.
        let staged = download_covers(&accepted, cfg)?;
        let (rows, ids) = import::apply_source_covers(db, &staged)?;
        n += rows;
        rewritten = accepted
            .iter()
            .filter(|p| ids.contains(&p.gap.content_id))
            .map(|p| {
                format!(
                    "{} — {}",
                    p.gap.artist.as_deref().unwrap_or("?"),
                    p.gap.title
                )
            })
            .collect();
    }
    eprintln!("{} updated {n} row(s).", "ok:".green());
    eprintln!("Restart rekordbox to reload changes.");
    warn_stale_exports(&rewritten);
    Ok(())
}

/// Rekordbox exports a changed file to a stick as a second copy and keeps the
/// first, so the player lists the track twice and the old copy still loads.
fn warn_stale_exports(tracks: &[String]) {
    use owo_colors::OwoColorize;
    if tracks.is_empty() {
        return;
    }
    eprintln!(
        "{} {} file(s) modified. Delete these tracks from existing USB sticks in rekordbox \
         before re-exporting to avoid duplicates:",
        "warning:".yellow().bold(),
        tracks.len()
    );
    for t in tracks {
        eprintln!("  {t}");
    }
}

/// The dry-run form of [`warn_stale_exports`].
fn note_stale_exports() {
    eprintln!(
        "note: modified files must be deleted from existing USB sticks in rekordbox \
         before re-exporting to avoid duplicates."
    );
}

fn base(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

/// Search the enabled backends for a cover for each gap.
///
/// Returns the best candidate per track that actually has an artwork URL, plus
/// how many tracks were searched.
fn search_for_covers(
    db: &MasterDb,
    cfg: &Config,
    creds: &Credentials,
    gaps: &[rekord_ripper::import::ArtworkGap],
    args: &ArtworkArgs,
) -> Result<(Vec<CoverProposal>, usize)> {
    use rekord_ripper::acquire::shop;

    let mut wanted: Vec<&rekord_ripper::import::ArtworkGap> = Vec::new();
    // `--match` narrows to a subset, which is how you try this on ten tracks
    // before turning it loose on the library.
    if let Some(q) = &args.match_query {
        // Uncapped on purpose. `shop --match` caps because every hit becomes a
        // backend fan-out you did not ask for; here the query is only a filter
        // over tracks that are already missing art, and `--limit` is what bounds
        // the searching. Capping twice is what made `--limit 30` do nothing.
        let hits = rekord_ripper::select::hits(db, q, usize::MAX)?;
        let ids: std::collections::HashSet<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        wanted.extend(gaps.iter().filter(|g| ids.contains(g.content_id.as_str())));
        if wanted.is_empty() {
            // Deliberately not "none are missing cover art" — most of a synced
            // library is streaming rows and files that live on another machine,
            // and claiming those already have covers would be a lie.
            eprintln!(
                "{} track(s) match {q:?}, but none of them are local files on \
                 this machine without a cover — nothing to search for.",
                hits.len()
            );
            return Ok((Vec::new(), 0));
        }
        eprintln!(
            "{q:?} matches {} track(s), {} of them without cover art.",
            hits.len(),
            wanted.len()
        );
    } else {
        wanted.extend(gaps.iter());
    }

    // Embedding rewrites the file, which is exactly what `pending`'s
    // size-and-mtime guard treats as "no longer the file this pairing was
    // reasoned about" — so a track waiting on a transfer is left alone.
    let queued = queued_paths().unwrap_or_default();
    let before = wanted.len();
    wanted.retain(|g| !queued.contains(&g.path));
    if wanted.len() != before {
        eprintln!(
            "skipping {} track(s) with a queued analysis transfer; applying art \
             now would expire the pairing.",
            before - wanted.len()
        );
    }

    // Bounded by default: one search per track is real network work, and an
    // unbounded first run across a whole library is nobody's intent.
    let limit = args.limit.unwrap_or(DEFAULT_SEARCH_LIMIT);
    if wanted.len() > limit {
        eprintln!(
            "searching the first {limit} of {}; raise with --limit N.",
            wanted.len()
        );
        wanted.truncate(limit);
    }
    if wanted.is_empty() {
        return Ok((Vec::new(), 0));
    }

    let reg = acquire::Registry::from_config(cfg, creds);
    if reg.is_empty() {
        anyhow::bail!("no acquisition backends are enabled; nothing to search");
    }
    let specs: Vec<shop::QuerySpec> = wanted
        .iter()
        .map(|g| shop::QuerySpec {
            label: format!("{} — {}", g.artist.as_deref().unwrap_or("?"), g.title),
            src_id: Some(g.content_id.clone()),
            query: acquire::SearchQuery {
                title: g.title.clone(),
                artist: g.artist.clone(),
                duration_secs: g.duration_secs,
                limit: cfg.search.limit,
                ..Default::default()
            },
        })
        .collect();

    let opts = shop::SearchOpts {
        // Nothing here buys anything, so price and format probing is wasted
        // work — the search results already carry the artwork URL.
        enrich_top_n: 0,
        // Only the backends whose *search* can hand back a cover. Soulseek's art
        // is a queued transfer per track, so including it would add its whole
        // search window to every single track for nothing — twenty seconds
        // apiece across a few hundred tracks. `fetch_folder_image` is how
        // Soulseek art gets in, at download time.
        only: ART_CAPABLE_BACKENDS.to_vec(),
        ..Default::default()
    };
    let groups = shop::search_many(&reg, &specs, &opts, |i, total, label| {
        if i < total {
            eprint!("\r  searching {}/{total}: {label:<48.48}", i + 1);
        } else {
            eprintln!("\r  searched {total} track(s).{:<48}", "");
        }
    });

    let by_id: std::collections::HashMap<&str, &rekord_ripper::import::ArtworkGap> =
        wanted.iter().map(|g| (g.content_id.as_str(), *g)).collect();

    let mut out = Vec::new();
    for g in groups {
        let Some(gap) = g.src_id.as_deref().and_then(|id| by_id.get(id)) else {
            continue;
        };
        // Best-scoring offer that actually has art to give.
        let Some(best) = g
            .outcome
            .offers
            .iter()
            .filter(|r| r.offer.artwork_url.is_some())
            .max_by_key(|r| r.match_score)
        else {
            continue;
        };
        if best.match_score < args.min_score {
            continue;
        }
        out.push(CoverProposal {
            gap: (*gap).clone(),
            offer: format!("{} — {}", best.offer.artist, best.offer.title),
            backend: best.offer.backend(),
            score: best.match_score,
            url: best.offer.artwork_url.clone().unwrap_or_default(),
        });
    }
    Ok((out, specs.len()))
}

/// Files with a pending analysis transfer still open.
fn queued_paths() -> Result<std::collections::HashSet<String>> {
    let store = rekord_ripper::pending::PendingStore::open()?;
    Ok(store
        .all()?
        .into_iter()
        .filter(|e| !e.state.is_terminal())
        .map(|e| e.acquired_path.to_string_lossy().into_owned())
        .collect())
}

/// Walk the uncertain matches, drawing each cover in the terminal.
fn review_covers(weak: Vec<CoverProposal>) -> Result<Vec<CoverProposal>> {
    use owo_colors::OwoColorize;
    use rekord_ripper::artwork;

    let inline = artwork::inline_image_support();
    if inline == artwork::InlineImages::None {
        eprintln!(
            "note: this terminal has no inline-image support, so the covers \
             below can only be described. Open the URL to see one."
        );
    }

    collect_reviews(weak, |i, total, p| {
        println!();
        println!(
            "{} {}",
            format!("[{}/{total}]", i + 1).bold(),
            base(&p.gap.path)
        );
        println!(
            "  your track   {} — {}",
            p.gap.artist.as_deref().unwrap_or("?"),
            p.gap.title
        );
        println!(
            "  {} matched   {}  {}",
            p.backend,
            p.offer,
            format!("{}% confidence", p.score).yellow()
        );

        // Fetched only to look at. The real download happens after the review,
        // so abandoning it half way costs nothing but these previews.
        let mut drawn = false;
        if inline != artwork::InlineImages::None
            && let Ok(dir) = rekord_ripper::paths::scratch_root()
        {
            let file = artwork::ScratchFile(dir.join(format!("preview-{}.jpg", p.gap.content_id)));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            if acquire::download_cover(&p.url, &file.0, deadline).is_ok() {
                drawn = artwork::show_inline(&file.0, 24);
            }
        }
        if !drawn {
            println!("  {}", p.url.dimmed());
        }
        review_choice()
    })
}

/// Walk the proposals, asking `ask` about each, and collect what was accepted.
///
/// Split from the drawing and prompting so the answer handling can be tested —
/// "all" has to take the whole remainder, and getting that wrong silently drops
/// covers the user said yes to.
fn collect_reviews(
    weak: Vec<CoverProposal>,
    mut ask: impl FnMut(usize, usize, &CoverProposal) -> Result<Review>,
) -> Result<Vec<CoverProposal>> {
    let mut kept = Vec::new();
    let total = weak.len();
    // An explicit iterator, so answering "all" can hand the remainder straight
    // to `kept` instead of dropping it on the way out of the loop.
    let mut rest = weak.into_iter().enumerate();
    while let Some((i, p)) = rest.next() {
        match ask(i, total, &p)? {
            Review::Yes => kept.push(p),
            Review::No => {}
            Review::AllRemaining => {
                kept.push(p);
                let n = rest.len();
                kept.extend(rest.by_ref().map(|(_, p)| p));
                eprintln!("note: accepting this and the remaining {n}.");
                break;
            }
            Review::Quit => {
                eprintln!(
                    "stopping the review; keeping the {} accepted so far.",
                    kept.len()
                );
                return Ok(kept);
            }
        }
    }
    Ok(kept)
}

enum Review {
    Yes,
    No,
    AllRemaining,
    Quit,
}

fn review_choice() -> Result<Review> {
    use std::io::Write;
    loop {
        print!("  use this cover? [y]es / [n]o / [a]ll / [q]uit: ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line)? == 0 {
            return Ok(Review::Quit); // stdin closed
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => return Ok(Review::Yes),
            "n" | "no" | "" => return Ok(Review::No),
            "a" | "all" => return Ok(Review::AllRemaining),
            "q" | "quit" => return Ok(Review::Quit),
            _ => println!("  answer y, n, a or q."),
        }
    }
}

/// Fetch every accepted cover, dropping the ones that will not download.
fn download_covers(
    accepted: &[CoverProposal],
    cfg: &Config,
) -> Result<Vec<rekord_ripper::import::SourceCover>> {
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs(cfg.search.timeout_secs.max(10));
    let mut out = Vec::new();
    for p in accepted {
        let dest =
            rekord_ripper::paths::scratch_root()?.join(format!("cover-{}.jpg", p.gap.content_id));
        if let Err(e) = acquire::download_cover(&p.url, &dest, deadline) {
            eprintln!("warning: no cover for {}: {e}", base(&p.gap.path));
            continue;
        }
        out.push(rekord_ripper::import::SourceCover {
            content_id: p.gap.content_id.clone(),
            uuid: p.gap.uuid.clone(),
            audio: std::path::PathBuf::from(&p.gap.path),
            image: dest,
        });
    }
    Ok(out)
}

/// Fingerprint-gate and apply an analysis transfer onto a freshly imported row.
fn transfer_onto_import(
    db: &mut MasterDb,
    cfg: &Config,
    safety: SafetyOpts,
    src_id: &str,
    new: &rekord_ripper::import::NewContent,
    lock: bool,
) -> Result<()> {
    use owo_colors::OwoColorize;
    use rekord_ripper::transfer;

    let src = analysis::load_track(db, src_id)?;
    let dst_path = std::path::Path::new(&new.folder_path);

    eprintln!();
    eprintln!("checking the fingerprint before transferring …");
    // BPM is NULL on a fresh row, so only duration evidence is available.
    let outcome = transfer::gate(&src, dst_path, Some(new.length), None, cfg)?;
    if !outcome.verdict.is_accept() {
        eprintln!("{} {}", "fp REJECT".red(), outcome.verdict.summary());
        eprintln!("Imported track, but skipped analysis copy. Use `cp` to copy manually.");
        // Non-zero: the import succeeded, the transfer did not.
        std::process::exit(2);
    }

    let plan = analysis::build_plan(
        db,
        src_id,
        &new.id,
        &CopyOpts {
            // A brand-new row has no cues, so there is nothing to replace.
            replace: false,
            lock,
        },
    )?;
    println!("{}", transfer::report(&plan, &outcome.verdict));

    db::safety_preflight(safety)?;
    let backup = analysis::apply_plan(db, &plan)?;
    eprintln!("backed up to: {}", backup.display());
    eprintln!("applied: {} → {}", plan.src.id, plan.dst.id);
    Ok(())
}

fn undo_import(
    db: &mut MasterDb,
    _cfg: &Config,
    safety: SafetyOpts,
    id: &str,
    apply: bool,
    yes: bool,
) -> Result<()> {
    use owo_colors::OwoColorize;

    let track = analysis::load_track(db, id)?;
    println!(
        "would mark track {id} deleted: {} — {}",
        track.artist.as_deref().unwrap_or("?"),
        track.title.as_deref().unwrap_or("?")
    );
    println!(
        "  {}",
        "sets rb_local_deleted = 1 with a fresh USN, so the removal syncs to your \
         other devices rather than leaving them a row for a file they lack."
            .dimmed()
    );
    if !apply {
        eprintln!("dry-run; pass --apply to write.");
        return Ok(());
    }
    if !yes && !confirm_stdin(&format!("mark track {id} deleted?"))? {
        println!("cancelled.");
        return Ok(());
    }

    db::safety_preflight(safety)?;
    let backup = db.backup()?;
    eprintln!("backed up to: {}", backup.display());
    rekord_ripper::import::tombstone(db, id, Some(&track.uuid))?;
    eprintln!("{} track {id} marked deleted.", "ok:".green());
    Ok(())
}

struct CheckArgs {
    level: Option<String>,
    match_query: Option<String>,
    include_cloud: bool,
    paths: Vec<PathBuf>,
    jobs: Option<usize>,
    apply: bool,
    yes: bool,
}

fn run_check(db: Option<&MasterDb>, cfg: &Config, args: CheckArgs) -> Result<()> {
    use owo_colors::OwoColorize;
    use rekord_ripper::check::{self, Target};
    use rekord_ripper::compat::{self, SkipReason};
    use rekord_ripper::flac::{self, SeekPlan};

    let level = match args
        .level
        .as_deref()
        .or(cfg.compat.default_level.as_deref())
    {
        Some(name) => Some(compat::resolve_level(&cfg.compat, Some(name))?),
        None => None,
    };
    let jobs = args.jobs.unwrap_or_else(compat::default_jobs).max(1);
    let from_library = args.paths.is_empty();

    let targets: Vec<Target> = if from_library {
        let db = db.expect("check needs the db");
        let only = match &args.match_query {
            Some(q) => Some(
                rekord_ripper::select::hits(db, q, usize::MAX)?
                    .into_iter()
                    .map(|h| h.id)
                    .collect::<std::collections::HashSet<_>>(),
            ),
            None => None,
        };
        let cloud_root = args.include_cloud.then(paths::cloud_sync_root).flatten();
        let lib =
            compat::library_files(db, only.as_ref(), args.include_cloud, cloud_root.as_deref())?;
        let mut groups: std::collections::BTreeMap<SkipReason, usize> = Default::default();
        for s in &lib.skipped {
            *groups.entry(s.reason).or_default() += 1;
        }
        for (reason, n) in groups {
            let why = match reason {
                SkipReason::Cloud => {
                    "Cloud Library Sync rows; pass --include-cloud to check them too"
                }
                r => r.describe(),
            };
            eprintln!("{n} skipped: {why}");
        }
        if lib.streams > 0 {
            eprintln!("{} streaming row(s) have no file to check.", lib.streams);
        }
        lib.files
            .into_iter()
            .map(|f| Target {
                label: f.label,
                path: f.on_disk,
                track_id: Some(f.id),
            })
            .collect()
    } else {
        check::files_under(&args.paths)?
    };

    match &level {
        Some(l) => eprintln!(
            "reading {} file(s) in full, and against {} ({l}) …",
            targets.len(),
            l.name.bold()
        ),
        None => eprintln!(
            "reading {} file(s) in full; pass --level to check playability too …",
            targets.len()
        ),
    }
    let live = std::io::IsTerminal::is_terminal(&std::io::stderr());
    let findings = check::inspect_all(&targets, level.as_ref(), jobs, |done, total| {
        if live {
            eprint!("\r  checked {done}/{total}");
            if done == total {
                eprintln!();
            }
        }
    });

    let name = |t: &Target| match &t.track_id {
        Some(id) => format!("{}  [{id}]", t.label),
        None => t.label.clone(),
    };
    let pairs: Vec<(&Target, &check::Finding)> = targets.iter().zip(&findings).collect();
    let damaged: Vec<_> = pairs.iter().filter(|(_, f)| f.damage.is_some()).collect();
    let unplayable: Vec<_> = pairs
        .iter()
        .filter(|(_, f)| f.unplayable.is_some())
        .collect();
    let errors: Vec<_> = pairs.iter().filter(|(_, f)| f.error.is_some()).collect();
    let fixes: Vec<(&Target, &flac::Block, &flac::Stamp)> = pairs
        .iter()
        .filter_map(|(t, f)| match &f.seek {
            Some(SeekPlan::Add(b, s)) => Some((*t, b, s)),
            _ => None,
        })
        .collect();
    let no_room: Vec<_> = pairs
        .iter()
        .filter_map(|(t, f)| match f.seek {
            Some(SeekPlan::NoRoom { needed, spare }) => Some((*t, needed, spare)),
            _ => None,
        })
        .collect();

    if !damaged.is_empty() {
        println!(
            "{} {} damaged. A player drops into an emergency loop or stops at the damage; replace {}:",
            "error:".red(),
            damaged.len(),
            if from_library {
                "them, e.g. with `shop --track-id ID`"
            } else {
                "them in the library and export again"
            }
        );
        for (t, f) in &damaged {
            println!(
                "  {}  {}",
                name(t),
                f.damage.as_deref().unwrap_or_default().dimmed()
            );
        }
        println!();
    }
    if let Some(l) = &level
        && !unplayable.is_empty()
    {
        println!(
            "{} {} not playable on {}; `compat --level {}` converts them:",
            "error:".red(),
            unplayable.len(),
            l.name,
            l.name
        );
        for (t, f) in &unplayable {
            let fmt = f.unplayable.map(|s| s.to_string()).unwrap_or_default();
            println!("  {:<14} {}", fmt, name(t));
        }
        println!();
    }
    if !fixes.is_empty() {
        println!(
            "{} {} FLAC(s) have no seek table, so a player scans the file to reach a cue:",
            "warning:".yellow(),
            fixes.len()
        );
        for (t, _, _) in fixes.iter().take(SKIPS_SHOWN * 2) {
            println!("  {}", name(t));
        }
        if fixes.len() > SKIPS_SHOWN * 2 {
            println!("  … and {} more", fixes.len() - SKIPS_SHOWN * 2);
        }
        println!();
    }
    if !no_room.is_empty() {
        println!(
            "{} {} FLAC(s) have no seek table and too little padding to add one without changing the file's size; left alone:",
            "warning:".yellow(),
            no_room.len()
        );
        for (t, needed, spare) in &no_room {
            println!(
                "  {}  {}",
                name(t),
                format!("needs {needed} bytes, has {spare}").dimmed()
            );
        }
        println!();
    }
    if !errors.is_empty() {
        eprintln!("{} could not be fully checked:", errors.len());
        for (t, f) in &errors {
            eprintln!(
                "  {}  {}",
                name(t),
                f.error.as_deref().unwrap_or_default().dimmed()
            );
        }
    }
    let flagged = pairs
        .iter()
        .filter(|(_, f)| {
            f.damage.is_some()
                || f.unplayable.is_some()
                || f.error.is_some()
                || matches!(f.seek, Some(SeekPlan::Add(..) | SeekPlan::NoRoom { .. }))
        })
        .count();
    eprintln!(
        "{} of {} file(s) have nothing wrong.",
        targets.len() - flagged,
        targets.len()
    );

    if fixes.is_empty() {
        return Ok(());
    }
    if !args.apply {
        eprintln!(
            "Dry-run; pass --apply to add the {} seek table(s).",
            fixes.len()
        );
        return Ok(());
    }
    if !args.yes
        && !confirm_stdin(&format!(
            "add seek tables to {} file(s), in place?",
            fixes.len()
        ))?
    {
        println!("cancelled.");
        return Ok(());
    }
    let (mut ok, mut failed) = (0usize, 0usize);
    for (t, table, stamp) in &fixes {
        match flac::add_seek_table(&t.path, table, stamp) {
            Ok(()) => ok += 1,
            Err(e) => {
                failed += 1;
                eprintln!("{} {}: {e:#}", "failed:".red(), name(t));
            }
        }
    }
    eprintln!(
        "{} added {ok} seek table(s); {failed} failed.",
        "ok:".green()
    );
    if from_library && ok > 0 {
        eprintln!(
            "A USB stick exported before this still holds the old copies. They are the same \
             files, so `check --path <stick>/Contents --apply` fixes them there without an export."
        );
    }
    Ok(())
}

struct CompatArgs {
    level: Option<String>,
    match_query: Option<String>,
    limit: Option<usize>,
    allow_lossy: bool,
    include_cloud: bool,
    jobs: Option<usize>,
    apply: bool,
    yes: bool,
}

/// Skipped tracks listed per reason before the rest are only counted.
const SKIPS_SHOWN: usize = 5;

fn list_levels(cfg: &Config) -> Result<()> {
    use owo_colors::OwoColorize;
    for l in rekord_ripper::compat::levels(&cfg.compat)? {
        let default = cfg.compat.default_level.as_deref() == Some(l.name.as_str());
        println!(
            "{:<10} {}{}",
            l.name.bold(),
            l,
            if default { " (default)" } else { "" }
        );
        println!("{:<10} {}", "", l.about.dimmed());
    }
    Ok(())
}

fn run_compat(db: &mut MasterDb, cfg: &Config, safety: SafetyOpts, args: CompatArgs) -> Result<()> {
    use owo_colors::OwoColorize;
    use rekord_ripper::compat::{self, SkipReason, Skipped};

    let level = compat::resolve_level(&cfg.compat, args.level.as_deref())?;
    compat::preflight(args.allow_lossy)?;
    let only = match &args.match_query {
        Some(q) => Some(
            rekord_ripper::select::hits(db, q, usize::MAX)?
                .into_iter()
                .map(|h| h.id)
                .collect::<std::collections::HashSet<_>>(),
        ),
        None => None,
    };
    // A transfer queued against a file would expire once that file's row moves.
    let queued = queued_paths().unwrap_or_default();
    let jobs = args.jobs.unwrap_or_else(compat::default_jobs).max(1);

    let cloud_root = args.include_cloud.then(paths::cloud_sync_root).flatten();
    if let Some(root) = &cloud_root {
        eprintln!(
            "cloud rows convert inside {}; Dropbox uploads each new file, and every \
             synced device gets the repointed row.",
            root.display()
        );
    }

    eprintln!("checking tracks against {} ({level}) …", level.name.bold());
    let opts = compat::ScanOpts {
        only: only.as_ref(),
        allow_lossy: args.allow_lossy,
        include_cloud: args.include_cloud,
        cloud_root: cloud_root.as_deref(),
        queued: &queued,
        jobs,
    };
    // A redirected log would get one `\r` line per file.
    let live = std::io::IsTerminal::is_terminal(&std::io::stderr());
    let scan = compat::scan(db, &level, &opts, |done, total| {
        if live {
            eprint!("\r  probed {done}/{total}");
            if done == total {
                eprintln!();
            }
        }
    })?;

    let mut plans = scan.planned;
    for p in &plans {
        println!(
            "  {:<14} → {:<18} {}{}",
            p.source.to_string(),
            p.target.to_string(),
            p.label,
            if p.cloud { "  (cloud)" } else { "" }
        );
        println!(
            "  {:<14}   {}",
            "",
            base(&p.target_path.to_string_lossy()).dimmed()
        );
    }
    if !plans.is_empty() {
        println!();
    }

    let mut groups: std::collections::BTreeMap<SkipReason, Vec<&Skipped>> = Default::default();
    for s in &scan.skipped {
        groups.entry(s.reason).or_default().push(s);
    }
    for (reason, items) in &groups {
        eprintln!("{} skipped: {}", items.len(), reason.describe());
        for s in items.iter().take(SKIPS_SHOWN) {
            let detail = s
                .detail
                .as_deref()
                .map(|d| format!(" ({d})"))
                .unwrap_or_default();
            eprintln!("    {}{}", s.label, detail.dimmed());
        }
        if items.len() > SKIPS_SHOWN {
            eprintln!("    … and {} more", items.len() - SKIPS_SHOWN);
        }
    }
    if scan.streams > 0 {
        eprintln!("{} streaming row(s) have no file to convert.", scan.streams);
    }

    eprintln!("{} track(s) already play on {}.", scan.fits, level.name);
    if plans.is_empty() {
        eprintln!("{} nothing to convert.", "ok:".green());
        return Ok(());
    }
    let bytes: u64 = plans.iter().map(|p| p.estimated_bytes()).sum();
    eprintln!(
        "{} to convert, adding about {} beside the originals.",
        plans.len(),
        human_bytes(bytes)
    );
    if let Some(n) = args.limit
        && plans.len() > n
    {
        eprintln!(
            "converting the first {n} of {}; raise with --limit N.",
            plans.len()
        );
        plans.truncate(n);
    }

    if !args.apply {
        note_stale_exports();
        eprintln!("Dry-run; pass --apply to convert and write.");
        return Ok(());
    }
    if !args.yes
        && !confirm_stdin(&format!(
            "convert {} file(s) and repoint their rows in master.db?",
            plans.len()
        ))?
    {
        println!("cancelled.");
        return Ok(());
    }

    db::safety_preflight(safety)?;
    let backup = db.backup()?;
    eprintln!("backed up to: {}", backup.display());

    let total = plans.len();
    let (mut ok, mut failed) = (0usize, 0usize);
    let mut converted_labels = Vec::new();
    let outcome = compat::convert_all(&plans, jobs, |plan, result| {
        let converted = match result {
            Ok(c) => c,
            Err(e) => {
                failed += 1;
                eprintln!("{} {}: {e:#}", "failed:".red(), plan.label);
                return Ok(());
            }
        };
        // Conversion takes a while, and rekordbox may have been opened since.
        if let Err(e) = db::safety_preflight(safety) {
            let _ = std::fs::remove_file(&plan.target_path);
            return Err(e);
        }
        match compat::repoint(db, plan, &converted, &level.name, &backup) {
            Ok(_) => {
                ok += 1;
                converted_labels.push(plan.label.clone());
                eprintln!(
                    "{} [{}/{total}] {} → {}  {}  {}",
                    "ok:".green(),
                    ok + failed,
                    plan.source,
                    plan.target,
                    plan.label,
                    format!(
                        "track {}, lag {:+.2} ms",
                        plan.content_id, converted.alignment.lag_ms
                    )
                    .dimmed()
                );
            }
            Err(e) => {
                failed += 1;
                let _ = std::fs::remove_file(&plan.target_path);
                eprintln!("{} {}: {e:#}", "failed:".red(), plan.label);
            }
        }
        Ok(())
    });

    eprintln!("converted {ok}/{total}; {failed} failed.");
    if ok > 0 {
        eprintln!(
            "Originals kept. Undo with {}.",
            "rekord-ripper compat --undo <ID> --apply".bold()
        );
        eprintln!("Restart rekordbox to reload changes.");
        warn_stale_exports(&converted_labels);
    }
    outcome?;
    if failed > 0 {
        anyhow::bail!("{failed} conversion(s) failed");
    }
    Ok(())
}

fn human_bytes(b: u64) -> String {
    match b {
        b if b >= 1_000_000_000 => format!("{:.1} GB", b as f64 / 1e9),
        b => format!("{:.0} MB", b as f64 / 1e6),
    }
}

fn undo_compat(
    db: &mut MasterDb,
    safety: SafetyOpts,
    id: &str,
    apply: bool,
    yes: bool,
) -> Result<()> {
    use owo_colors::OwoColorize;
    use rekord_ripper::compat;

    let (note_path, note) = compat::find_note(&paths::backup_dir()?, id)?;
    println!(
        "track {id} was converted for {} at {}",
        note.level, note.converted_at
    );
    println!("  now     {}", note.converted_path);
    println!("  back to {}", note.original_path);
    println!("  {}", format!("note: {}", note_path.display()).dimmed());
    if !apply {
        eprintln!("Dry-run; pass --apply to write.");
        return Ok(());
    }
    if !yes && !confirm_stdin(&format!("point track {id} back at its original?"))? {
        println!("cancelled.");
        return Ok(());
    }

    db::safety_preflight(safety)?;
    let backup = db.backup()?;
    eprintln!("backed up to: {}", backup.display());
    compat::undo(db, &note)?;
    eprintln!("{} track {id} points at its original again.", "ok:".green());
    eprintln!(
        "the converted file is still at {}; delete it if you no longer want it.",
        note.converted_path
    );
    Ok(())
}

fn run_relink(
    db: &mut MasterDb,
    safety: SafetyOpts,
    apply: bool,
    yes: bool,
    undo: bool,
) -> Result<()> {
    use owo_colors::OwoColorize;
    use rekord_ripper::relink;

    if undo {
        let (note_path, note) = relink::latest_note(&paths::backup_dir()?)?;
        println!(
            "would point {} playlist entries back at their streams ({}).",
            note.swaps.len(),
            note.relinked_at
        );
        println!("  {}", format!("note: {}", note_path.display()).dimmed());
        if !apply {
            eprintln!("Dry-run; pass --apply to write.");
            return Ok(());
        }
        if !yes && !confirm_stdin("undo the most recent relink?")? {
            println!("cancelled.");
            return Ok(());
        }
        db::safety_preflight(safety)?;
        let backup = db.backup()?;
        eprintln!("backed up to: {}", backup.display());
        let n = relink::undo(db, &note)?;
        eprintln!(
            "{} {n} entries point at their streams again.",
            "ok:".green()
        );
        return Ok(());
    }

    let plan = relink::plan(db)?;
    for p in &plan.pairs {
        println!("  {}", p.label);
        println!(
            "    {} → {}  {}",
            p.stream_id,
            p.file_id,
            base(&p.file_path).dimmed()
        );
        if !p.entries.is_empty() {
            let names: Vec<&str> = p.entries.iter().map(|e| e.playlist.as_str()).collect();
            println!("    swaps in: {}", names.join(", "));
        }
        if !p.already.is_empty() {
            println!(
                "    {} {}",
                "left alone, already holds the file:".yellow(),
                p.already.join(", ")
            );
        }
    }
    for (label, n) in &plan.ambiguous {
        eprintln!("skipped {label}: {n} matching files (ambiguous).");
    }
    let total: usize = plan.pairs.iter().map(|p| p.entries.len()).sum();
    let left: usize = plan.pairs.iter().map(|p| p.already.len()).sum();
    eprintln!(
        "{} stream(s) with a downloaded copy: {total} playlist entries to swap, {left} \
         left for you to remove.",
        plan.pairs.len()
    );
    if total == 0 {
        eprintln!("{} nothing to swap.", "ok:".green());
        return Ok(());
    }
    if !apply {
        eprintln!("Dry-run; pass --apply to write.");
        return Ok(());
    }
    if !yes && !confirm_stdin(&format!("swap {total} playlist entries in master.db?"))? {
        println!("cancelled.");
        return Ok(());
    }
    db::safety_preflight(safety)?;
    let backup = db.backup()?;
    eprintln!("backed up to: {}", backup.display());
    relink::apply(db, &plan, &backup)?;
    eprintln!("{} swapped {total} playlist entries.", "ok:".green());
    eprintln!(
        "undo with {}. rekordbox must be restarted to re-read them.",
        "rekord-ripper relink --undo --apply".bold()
    );
    Ok(())
}

fn run_playlist(db: &mut MasterDb, safety: SafetyOpts, cmd: PlaylistCmd) -> Result<()> {
    use owo_colors::OwoColorize;
    use rekord_ripper::playlist_edit::{self as edit, Dest, Edit};
    use rekord_ripper::{playlists, select};

    // A playlist that holds tracks; folders and smart lists are refused by
    // the edit itself, with the path in the message.
    let target = |db: &MasterDb, spec: &str| playlists::resolve(db, spec).map(|n| n.id);
    let pick =
        |db: &MasterDb, query: &[String], within: Option<&[String]>| -> Result<Vec<String>> {
            Ok(select::pick(db, &query::join_argv(query), within)?
                .into_iter()
                .map(|h| h.id)
                .collect())
        };

    let (edit, write) = match cmd {
        PlaylistCmd::Undo { write } => {
            let (note_path, note) = edit::latest_note(&paths::backup_dir()?)?;
            println!("undoing: {} ({})", note.summary, note.edited_at);
            println!("  {}", format!("note: {}", note_path.display()).dimmed());
            let inverse = note.inverse.clone();
            let plan = edit::plan(db, &inverse)?;
            return finish(db, safety, &inverse, &plan, write, Some((note_path, note)));
        }
        PlaylistCmd::Add {
            playlist,
            at,
            write,
            query,
        } => {
            let id = target(db, &playlist)?;
            let tracks = pick(db, &query, None)?;
            let before = match at {
                Some(n) => playlists::members(db, &id)?
                    .get(n.saturating_sub(1))
                    .cloned(),
                None => None,
            };
            (
                Edit::Insert {
                    playlist: id,
                    tracks,
                    before,
                },
                write,
            )
        }
        PlaylistCmd::Remove {
            playlist,
            write,
            query,
        } => {
            let id = target(db, &playlist)?;
            let tracks = pick(db, &query, Some(&playlists::members(db, &id)?))?;
            (
                Edit::Remove {
                    playlist: id,
                    tracks,
                },
                write,
            )
        }
        PlaylistCmd::Move {
            playlist,
            to,
            write,
            query,
        } => {
            let id = target(db, &playlist)?;
            let tracks = pick(db, &query, Some(&playlists::members(db, &id)?))?;
            (
                edit::plan_move(db, &id, &tracks, Dest::Index(to.saturating_sub(1)))?,
                write,
            )
        }
        PlaylistCmd::Delete { playlist, write } => (
            Edit::Discard {
                playlist: target(db, &playlist)?,
                uuid: None,
            },
            write,
        ),
        PlaylistCmd::Create {
            name,
            folder,
            write,
        } => {
            let parent = match folder {
                Some(f) => Some(target(db, &f)?),
                None => None,
            };
            (Edit::Create { name, parent }, write)
        }
    };
    let plan = edit::plan(db, &edit)?;
    return finish(db, safety, &edit, &plan, write, None);

    fn finish(
        db: &mut MasterDb,
        safety: SafetyOpts,
        edit: &Edit,
        plan: &edit::Plan,
        write: WriteArgs,
        undoing: Option<(PathBuf, edit::Note)>,
    ) -> Result<()> {
        for line in &plan.lines {
            println!("{line}");
        }
        if plan.is_noop() {
            eprintln!("{} {}", "ok:".green(), plan.summary);
            return Ok(());
        }
        if !write.apply {
            eprintln!("{}. Dry-run; pass --apply to write.", plan.summary);
            return Ok(());
        }
        if !write.yes && !confirm_stdin("write this to master.db?")? {
            println!("cancelled.");
            return Ok(());
        }
        db::safety_preflight(safety)?;
        let backup = db.backup()?;
        eprintln!("backed up to: {}", backup.display());
        let applied = edit::apply(db, edit)?;
        eprintln!("{} {}", "ok:".green(), applied.summary);
        if let Some(why) = &applied.xml_failed {
            eprintln!(
                "{} master.db is written, but {} is not: {why}",
                "warning:".yellow(),
                rekord_ripper::playlist_xml::FILE
            );
        }
        match undoing {
            Some((path, note)) => edit::mark_undone(&path, note)?,
            None => {
                edit::write_note(&backup, &applied)?;
                eprintln!(
                    "undo with {}.",
                    "rekord-ripper playlist undo --apply".bold()
                );
            }
        }
        Ok(())
    }
}

struct AnalyzeArgs {
    query: Vec<String>,
    file: Option<PathBuf>,
    out: Option<PathBuf>,
    mode: phaseit::decoder::DecodeMode,
    model: Option<PathBuf>,
    coreml: bool,
    threads: Option<usize>,
    apply: bool,
    yes: bool,
    lock: bool,
    include_locked: bool,
    limit: Option<usize>,
    cloud_roots: Vec<PathBuf>,
    json: bool,
}

fn run_analyze(db: Option<&mut MasterDb>, safety: SafetyOpts, args: AnalyzeArgs) -> Result<()> {
    use owo_colors::OwoColorize;
    use phaseit::model::{PhaseItEngine, ensure_model};
    use phaseit::writeback::{SelectOpts, apply_plans, plan_track, select_tracks};
    use std::time::Instant;

    // Standalone audio-file mode (no master.db needed).
    if let Some(audio_path) = &args.file {
        if !audio_path.exists() {
            anyhow::bail!("audio file not found: {}", audio_path.display());
        }
        let model_path = ensure_model(args.model.as_deref())?;
        let intra = phaseit::model::resolve_threads(args.threads.unwrap_or(0));
        let mut engine = PhaseItEngine::load_with_threads(&model_path, args.coreml, intra)?;

        let t0 = Instant::now();
        let output = engine.analyze_file(audio_path, args.mode)?;
        let elapsed = t0.elapsed().as_secs_f64();

        if let Some(out_path) = &args.out {
            if let Some(parent) = out_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(out_path, serde_json::to_string_pretty(&output)?)?;
            eprintln!("wrote analysis JSON to {}", out_path.display());
        }

        if args.json {
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            let g = &output.grid;
            println!("{} {}", "phaseit".cyan().bold(), audio_path.display());
            println!("  {:<12} {:.2} BPM", "BPM".dimmed(), g.median_bpm);
            println!("  {:<12} {}", "Regime".dimmed(), g.regime);
            println!("  {:<12} {}/4", "Meter".dimmed(), g.dominant_meter);
            println!("  {:<12} {}", "Beats".dimmed(), g.beats.len());
            if !g.anchors_sec.is_empty() {
                let anchors: Vec<String> =
                    g.anchors_sec.iter().map(|a| format!("{a:.2}s")).collect();
                println!("  {:<12} {}", "Anchors".dimmed(), anchors.join(", "));
            }
            println!(
                "  {:<12} {:.1}s ({:.2}s elapsed)",
                "Duration".dimmed(),
                output.duration_sec,
                elapsed
            );
            if !g.beats.is_empty() {
                println!("  {}", "First beats:".dimmed());
                for b in g.beats.iter().take(8) {
                    let marker = if b.beat_number == 1 { " [bar 1]" } else { "" };
                    println!(
                        "    {:>7.3}s  beat {}  {:>6.2} BPM{}",
                        b.time_sec,
                        b.beat_number,
                        b.tempo_x100 as f64 / 100.0,
                        marker.red()
                    );
                }
            }
        }
        return Ok(());
    }

    // Library mode (reads master.db, optionally writes ANLZ0000.DAT + master.db).
    let db = db.expect("library analyze needs master.db");
    let joined_query = query::join_argv(&args.query);
    let query_opt = Some(joined_query.trim())
        .filter(|q| !q.is_empty())
        .map(str::to_owned);

    let sel = select_tracks(
        db,
        &SelectOpts {
            query: query_opt,
            include_locked: args.include_locked,
            limit: args.limit,
            cloud_roots: args.cloud_roots,
        },
    )?;

    if sel.candidates.is_empty() {
        eprintln!(
            "no tracks to analyze (skipped: {} locked, {} missing local file).",
            sel.skipped_locked, sel.skipped_no_local_file
        );
        if sel.skipped_locked > 0 && !args.include_locked {
            eprintln!("hint: pass --include-locked to re-analyze locked tracks.");
        }
        return Ok(());
    }

    eprintln!(
        "analyzing {} track(s) with PhaseIt (mode={}) — skipped: {} locked, {} no local file",
        sel.candidates.len(),
        args.mode,
        sel.skipped_locked,
        sel.skipped_no_local_file
    );

    let model_path = ensure_model(args.model.as_deref())?;
    let intra = phaseit::model::resolve_threads(args.threads.unwrap_or(0));
    let mut engine = PhaseItEngine::load_with_threads(&model_path, args.coreml, intra)?;

    let mut plans = Vec::with_capacity(sel.candidates.len());
    let mut failures = Vec::new();
    let total = sel.candidates.len();
    for (idx, track) in sel.candidates.iter().enumerate() {
        let t0 = Instant::now();
        eprint!(
            "\r  [{}/{}] {} — {} ...",
            idx + 1,
            total,
            track.artist,
            track.title
        );
        let _ = std::io::Write::flush(&mut std::io::stderr());
        match plan_track(db, &mut engine, track, args.mode, args.lock) {
            Ok(plan) => {
                let dt = t0.elapsed().as_secs_f64();
                eprintln!(
                    " {:.2} BPM ({}, {}/4, {:.2}s)",
                    plan.new_bpm, plan.regime, plan.dominant_meter, dt
                );
                plans.push(plan);
            }
            Err(e) => {
                eprintln!(" FAILED: {e}");
                failures.push((track.id.clone(), track.title.clone(), e.to_string()));
            }
        }
    }

    if let Some(out_path) = &args.out {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(out_path, serde_json::to_string_pretty(&plans)?)?;
        eprintln!("wrote batch report JSON to {}", out_path.display());
    }

    if args.json {
        println!("{}", serde_json::to_string_pretty(&plans)?);
    } else {
        println!();
        for p in &plans {
            let old_bpm_str = p
                .old_bpm
                .map(|b| format!("{b:>6.2}"))
                .unwrap_or_else(|| "     -".into());
            let action = if p.anlz_exists { "patch" } else { "create" };
            let lock_tag = if args.lock { " [lock]" } else { "" };
            println!(
                "  {}  \"{}\" — {}",
                p.track_id.cyan().bold(),
                p.title,
                p.artist.dimmed()
            );
            println!(
                "    BPM: {} → {:>6.2}   regime: {:<9} meter: {}/4   beats: {:<4} anchors: {}   ANLZ: {}{}",
                old_bpm_str.dimmed(),
                p.new_bpm,
                p.regime,
                p.dominant_meter,
                p.num_beats,
                p.anchors_sec.len(),
                action,
                lock_tag.yellow()
            );
        }
        if !failures.is_empty() {
            println!();
            for (id, title, err) in &failures {
                eprintln!("  {} {} ({}): {}", "error:".red(), id, title, err);
            }
        }
    }

    if plans.is_empty() {
        anyhow::bail!("all {} track(s) failed analysis", failures.len());
    }

    if !args.apply {
        eprintln!(
            "\n{} planned {} track(s). Dry-run; pass --apply to write ANLZ0000.DAT and master.db.",
            "ok:".green(),
            plans.len()
        );
        return Ok(());
    }

    if !args.yes
        && !confirm_stdin(&format!(
            "write PhaseIt beat grids for {} track(s) to ANLZ0000.DAT and master.db?",
            plans.len()
        ))?
    {
        println!("cancelled.");
        return Ok(());
    }

    db::safety_preflight(safety)?;
    let backup = apply_plans(db, &plans)?;
    eprintln!("backed up master.db to: {}", backup.display());
    eprintln!(
        "{} wrote PhaseIt beat grids for {} track(s){}.",
        "done:".green().bold(),
        plans.len(),
        if args.lock { " (locked)" } else { "" }
    );
    Ok(())
}

fn confirm_stdin(question: &str) -> Result<bool> {
    use std::io::{BufRead, Write};
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        anyhow::bail!("not a terminal — pass --yes to confirm non-interactively");
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn run_fp(a: &std::path::Path, b: &std::path::Path, secs: u32, cfg: &Config) -> Result<()> {
    use rekord_ripper::fingerprint as fp;

    let t = fp::Thresholds {
        score_max: cfg.fingerprint.score_max,
        coverage_min: cfg.fingerprint.coverage_min,
        shift_items_max: cfg.fingerprint.shift_items_max,
        speed_ratio_tol: cfg.fingerprint.speed_ratio_tol,
    };

    eprintln!("fingerprinting {} ...", a.display());
    let fa = fp::fingerprint_file(a, secs)?;
    eprintln!("fingerprinting {} ...", b.display());
    let fb = fp::fingerprint_file(b, secs)?;

    // ffprobe durations are the cheap, independent speed check — much finer than
    // the whole-second Length rekordbox stores.
    let durations = match (fp::probe_duration_secs(a), fp::probe_duration_secs(b)) {
        (Ok(x), Ok(y)) => {
            println!("ffprobe    A {x:.3}s   B {y:.3}s   ratio {:.5}", x / y);
            Some((x, y))
        }
        _ => {
            eprintln!("warning: ffprobe gave no duration; the speed check is skipped");
            None
        }
    };

    print!("{}", fp::debug_report(&fa, &fb)?);

    let speed = fp::SpeedEvidence {
        durations,
        bpms: None,
    };
    let verdict = fp::compare(&fa, &fb, speed, &t)?;
    println!();
    println!(
        "thresholds score_max {:.2}  coverage_min {:.2}  shift_items_max {}  speed_tol {:.4}",
        t.score_max, t.coverage_min, t.shift_items_max, t.speed_ratio_tol
    );
    println!(
        "VERDICT    {}  {}",
        if verdict.is_accept() {
            "ACCEPT"
        } else {
            "REJECT"
        },
        verdict.summary()
    );
    if !verdict.is_accept() {
        // Non-zero so a calibration script can tell the outcomes apart.
        std::process::exit(2);
    }
    Ok(())
}

/// True when this command reads `master.db`.
fn needs_database(cmd: &Cmd) -> bool {
    match cmd {
        Cmd::Backends | Cmd::Config { .. } | Cmd::Fp { .. } => false,
        Cmd::Analyze { file, .. } => file.is_none(),
        Cmd::Compat { levels, .. } => !levels,
        Cmd::Check { path, .. } => path.is_empty(),
        // Only needed to seed the query from an existing track.
        Cmd::Shop {
            track_id,
            match_query,
            ..
        } => !track_id.is_empty() || match_query.is_some(),
        Cmd::Buy { track_id, .. } => track_id.is_some(),
        // Only needed to queue a transfer against an existing track.
        Cmd::Fetch { src_track_id, .. } => src_track_id.is_some(),
        Cmd::Dump { .. }
        | Cmd::ExportGrids { .. }
        | Cmd::Tui
        | Cmd::Cp { .. }
        | Cmd::Auto { .. }
        | Cmd::Pending { .. }
        | Cmd::Import { .. }
        | Cmd::Artwork { .. }
        | Cmd::Relink { .. }
        | Cmd::Playlist { .. }
        | Cmd::Repair { .. } => true,
    }
}

struct ShopArgs {
    query: String,
    track_id: Vec<String>,
    match_query: Option<String>,
    match_max: usize,
    backend: Vec<acquire::BackendId>,
    limit: Option<usize>,
    enrich: Option<usize>,
    sort: acquire::shop::SortMode,
    currency: Option<String>,
    lossless_only: bool,
    json: bool,
    strict: bool,
}

fn run_shop(
    db: Option<&MasterDb>,
    cfg: &Config,
    creds: &Credentials,
    args: ShopArgs,
) -> Result<()> {
    use acquire::shop;

    let limit = args.limit.unwrap_or(cfg.search.limit);

    // `--match` is just a way of naming track ids, so it resolves to some and
    // then takes the same path — one spec builder, one set of labels.
    let mut track_ids = args.track_id.clone();
    if let Some(q) = &args.match_query {
        let db = db.ok_or_else(|| anyhow::anyhow!("--match needs the rekordbox database"))?;
        let hits = rekord_ripper::select::hits(db, q, args.match_max)?;
        eprintln!("--match {q:?} selected {} track(s):", hits.len());
        for h in &hits {
            let artist = if h.artist.is_empty() { "?" } else { &h.artist };
            eprintln!("  {} — {}", artist, h.title);
        }
        track_ids.extend(hits.into_iter().map(|h| h.id));
    }

    // Seed from a local track when asked, so you don't retype what rekordbox
    // already knows.
    // One spec per thing to look for. A single search is one spec, so bulk needs
    // no separate code path here either.
    let mut specs: Vec<shop::QuerySpec> = Vec::new();
    if !track_ids.is_empty() {
        let db = db.ok_or_else(|| anyhow::anyhow!("--track-id needs the rekordbox database"))?;
        for id in &track_ids {
            let t = analysis::load_track(db, id)?;
            let Some(title) = t.title.clone().filter(|s| !s.trim().is_empty()) else {
                eprintln!("skipping track {id}: no title to search for");
                continue;
            };
            specs.push(shop::QuerySpec {
                label: format!("{} — {title}", t.artist.as_deref().unwrap_or("?")),
                src_id: Some(id.clone()),
                query: acquire::SearchQuery {
                    title,
                    artist: t.artist.clone(),
                    duration_secs: t.length,
                    limit,
                    ..Default::default()
                },
            });
        }
        if specs.is_empty() {
            anyhow::bail!("none of the given tracks had a title to search for");
        }
    } else if args.query.trim().is_empty() {
        anyhow::bail!("provide a search query or --track-id");
    } else {
        let text = args.query.trim();
        specs.push(shop::QuerySpec {
            label: text.to_string(),
            src_id: None,
            query: acquire::SearchQuery::from_text(text, limit),
        });
    }

    // A price threshold across currencies is not computable here, so refuse it
    // rather than silently comparing incomparable numbers.
    if let Some(c) = &args.currency
        && c.trim().len() != 3
    {
        anyhow::bail!("--currency takes a 3-letter ISO code, e.g. GBP");
    }

    let reg = acquire::Registry::from_config(cfg, creds);
    if reg.is_empty() {
        anyhow::bail!("no backends enabled — check {}", "config.toml");
    }

    let opts = shop::SearchOpts {
        timeout: std::time::Duration::from_secs(cfg.search.timeout_secs.max(1)),
        enrich_top_n: args.enrich.unwrap_or(cfg.search.enrich_top_n),
        only: args.backend,
        lossless_only: args.lossless_only,
        currency: args.currency,
        sort: args.sort,
    };

    let multi = specs.len() > 1;
    let groups = shop::search_many(&reg, &specs, &opts, |done, total, label| {
        if label.is_empty() {
            return;
        }
        if total > 1 {
            eprintln!("[{}/{total}] {label}", done + 1);
        } else {
            eprintln!("searching for: {label}");
        }
    });

    if args.json {
        println!("{}", shop_json_groups(&groups)?);
    } else {
        for g in &groups {
            if multi {
                println!();
                println!("for: {}", g.label);
            }
            print!("{}", acquire::render::table(&g.outcome));
        }
    }

    if args.strict {
        for g in &groups {
            if let Some(first) = g.outcome.failures().next() {
                anyhow::bail!(
                    "{} failed and --strict was given: {}",
                    first.backend,
                    first.error.as_ref().expect("failures() filters on error")
                );
            }
        }
    }
    if !groups.is_empty() && groups.iter().all(|g| g.outcome.total_failure()) {
        anyhow::bail!("every backend failed — see the errors above");
    }
    Ok(())
}

/// Machine-readable grouped outcome, so a bulk run is scriptable.
fn shop_json_groups(groups: &[acquire::shop::GroupOutcome]) -> Result<String> {
    let mut out = Vec::new();
    for g in groups {
        let mut v: serde_json::Value = serde_json::from_str(&shop_json(&g.outcome)?)?;
        if let Some(obj) = v.as_object_mut() {
            obj.insert("label".into(), serde_json::json!(g.label));
            obj.insert("src_track_id".into(), serde_json::json!(g.src_id));
        }
        out.push(v);
    }
    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "groups": out,
        "currency_note": "prices are in each seller's own currency and are never converted",
    }))?)
}

/// Machine-readable outcome, for scripting and tests.
fn shop_json(out: &acquire::shop::SearchOutcome) -> Result<String> {
    let offers: Vec<serde_json::Value> = out
        .offers
        .iter()
        .map(|r| {
            serde_json::json!({
                "row": r.row,
                "match_score": r.match_score,
                "backend": r.offer.backend().as_str(),
                "item_ref": r.offer.item_ref.to_string(),
                "kind": r.offer.kind.to_string(),
                "artist": r.offer.artist,
                "title": r.offer.title,
                "album": r.offer.album,
                "url": r.offer.url,
                "duration_secs": r.offer.duration_secs,
                "cost_class": r.offer.cost_class().to_string(),
                "price": acquire::render::price_cell(&r.offer),
                "formats": r.offer.formats.as_ref().map(|fs| {
                    fs.iter().map(|f| f.to_string()).collect::<Vec<_>>()
                }),
                "has_lossless": r.offer.has_lossless(),
                "artist_original": r.offer.artist_original,
                "ownership": acquire::render::ownership_cell(&r.offer),
                "requires_purchase": r.offer.requires_purchase(),
                "enrich_error": r.offer.enrich_error,
            })
        })
        .collect();

    let backends: Vec<serde_json::Value> = out
        .per_backend
        .iter()
        .map(|r| {
            serde_json::json!({
                "backend": r.backend.as_str(),
                "elapsed_ms": r.elapsed.as_millis(),
                "raw_hits": r.raw_hits,
                "enriched": r.enriched,
                "enrich_errors": r.enrich_errors,
                "error": r.error.as_ref().map(|e| e.to_string()),
            })
        })
        .collect();

    let cheapest: Vec<serde_json::Value> = acquire::shop::cheapest_per_currency(&out.offers)
        .into_iter()
        .map(|(p, b)| {
            serde_json::json!({
                "amount_minor": p.amount_minor,
                "currency": p.currency,
                "backend": b.as_str(),
            })
        })
        .collect();

    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "offers": offers,
        "backends": backends,
        "cheapest_per_currency": cheapest,
        // Stated in the output itself so a consumer cannot mistake the list
        // above for a single ranked-by-price answer.
        "currency_note": "prices are in each seller's own currency and are never converted",
    }))?)
}

fn run_config(path: &std::path::Path, init: bool, force: bool) -> Result<()> {
    if !init {
        println!("{}", path.display());
        if !path.exists() {
            eprintln!("(does not exist — run `rekord-ripper config --init` to create it)");
        }
        return Ok(());
    }

    if path.exists() && !force {
        anyhow::bail!(
            "{} already exists — pass --force to overwrite it",
            path.display()
        );
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = Config::default().to_toml()?;
    std::fs::write(path, &body)?;
    println!("wrote {}", path.display());
    eprintln!(
        "note: secrets go in {} (mode 0600): Bandcamp identity cookie and slskd API key.",
        paths::credentials_path()?.display()
    );
    eprintln!("note: Soulseek requires [soulseek] url pointing to a running slskd instance.");
    Ok(())
}

struct AutoArgs {
    limit: Option<u32>,
    apply: bool,
    opts: CopyOpts,
    duration_tol_secs: i64,
    include_cued: bool,
    safety: SafetyOpts,
}

fn run_auto(db: &mut MasterDb, args: AutoArgs) -> Result<()> {
    let matches = analysis::find_auto_matches(
        db,
        analysis::AutoFilter {
            duration_tol_secs: args.duration_tol_secs,
            include_cued: args.include_cued,
            limit: args.limit,
        },
    )?;

    if matches.is_empty() {
        println!("No matches found.");
        return Ok(());
    }

    let mut plans = Vec::new();
    let mut failed = Vec::new();
    for m in &matches {
        match analysis::build_plan(db, &m.src_id, &m.dst_id, &args.opts) {
            Ok(plan) => plans.push(plan),
            Err(e) => failed.push((m.clone(), e)),
        }
    }

    for plan in &plans {
        println!("{}", plan.render());
    }
    for (m, e) in &failed {
        eprintln!("skip {} ← {}: {e}", m.dst_id, m.src_id);
    }

    if !args.apply {
        eprintln!(
            "{} matched, {} eligible, {} failed validation. Dry-run; pass --apply to write.",
            matches.len(),
            plans.len(),
            failed.len()
        );
        return Ok(());
    }

    db::safety_preflight(args.safety)?;

    for (i, plan) in plans.iter().enumerate() {
        let backup = analysis::apply_plan(db, plan)?;
        if i == 0 {
            eprintln!("backed up to: {}", backup.display());
        }
        eprintln!("applied: {} → {}", plan.src.id, plan.dst.id);
    }
    Ok(())
}

fn run_cp(
    db: &mut MasterDb,
    src: &str,
    dsts: &[String],
    opts: CopyOpts,
    dry_run: bool,
    safety: SafetyOpts,
) -> Result<()> {
    // Build every plan up front; abort the batch if any fails validation.
    let plans = dsts
        .iter()
        .map(|dst| analysis::build_plan(db, src, dst, &opts))
        .collect::<Result<Vec<_>>>()?;

    for plan in &plans {
        println!("{}", plan.render());
    }

    if dry_run {
        eprintln!("dry-run: no changes applied.");
        return Ok(());
    }

    db::safety_preflight(safety)?;

    for (i, plan) in plans.iter().enumerate() {
        let backup = analysis::apply_plan(db, plan)?;
        if i == 0 {
            eprintln!("backed up to: {}", backup.display());
        }
        eprintln!("applied: {} → {}", plan.src.id, plan.dst.id);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proposal(name: &str) -> CoverProposal {
        CoverProposal {
            gap: rekord_ripper::import::ArtworkGap {
                content_id: name.to_string(),
                uuid: format!("aaaaaaaa-0000-0000-0000-{name:0>12}"),
                path: format!("/music/{name}.flac"),
                title: name.to_string(),
                artist: Some("A".into()),
                duration_secs: Some(200),
                file_size: 1,
            },
            offer: format!("A — {name}"),
            backend: acquire::BackendId::Bandcamp,
            score: 60,
            url: format!("https://example.com/{name}.jpg"),
        }
    }

    fn ids(kept: &[CoverProposal]) -> Vec<String> {
        kept.iter().map(|p| p.gap.content_id.clone()).collect()
    }

    #[test]
    fn accepting_and_declining_keeps_only_what_was_accepted() {
        let weak = vec![proposal("1"), proposal("2"), proposal("3")];
        let answers = [Review::Yes, Review::No, Review::Yes];
        let mut n = 0;
        let kept = collect_reviews(weak, |_, _, _| {
            let a = match answers[n] {
                Review::Yes => Review::Yes,
                Review::No => Review::No,
                _ => unreachable!(),
            };
            n += 1;
            Ok(a)
        })
        .unwrap();
        assert_eq!(ids(&kept), ["1", "3"]);
    }

    #[test]
    fn answering_all_takes_the_whole_remainder_rather_than_dropping_it() {
        // The bug this exists for: accepting the current proposal and then
        // leaving the loop discarded every one after it, silently.
        let weak = vec![proposal("1"), proposal("2"), proposal("3"), proposal("4")];
        let mut asked = 0;
        let kept = collect_reviews(weak, |i, _, _| {
            asked += 1;
            Ok(if i == 1 {
                Review::AllRemaining
            } else {
                Review::No
            })
        })
        .unwrap();
        assert_eq!(ids(&kept), ["2", "3", "4"], "3 and 4 must survive");
        assert_eq!(asked, 2, "and must not be asked about");
    }

    #[test]
    fn quitting_keeps_what_was_accepted_before_it_and_asks_no_more() {
        let weak = vec![proposal("1"), proposal("2"), proposal("3")];
        let mut asked = 0;
        let kept = collect_reviews(weak, |i, _, _| {
            asked += 1;
            Ok(if i == 0 { Review::Yes } else { Review::Quit })
        })
        .unwrap();
        assert_eq!(ids(&kept), ["1"]);
        assert_eq!(asked, 2);
    }

    #[test]
    fn a_review_of_nothing_asks_nothing() {
        let kept = collect_reviews(Vec::new(), |_, _, _| unreachable!()).unwrap();
        assert!(kept.is_empty());
    }

    /// An offer as a backend would return it, for scoring against a query.
    fn offer(artist: &str, title: &str, duration: Option<i64>) -> acquire::Offer {
        let mut o = acquire::Offer::new(
            acquire::ItemRef::new(acquire::BackendId::SoundCloud, "track/1"),
            acquire::ItemKind::Track,
            artist,
            title,
            "https://example.com/t",
        );
        o.duration_secs = duration;
        o
    }

    #[test]
    fn a_title_match_alone_lands_in_review_not_in_the_bulk_apply() {
        // The real case: the rekordbox sampler WAV called "NOISE" matched a
        // SoundCloud track also called "NOISE". Title agrees perfectly and
        // nothing else does, which is exactly what must not apply unattended.
        let query = acquire::SearchQuery {
            title: "NOISE".into(),
            artist: None,
            duration_secs: None,
            limit: 10,
            ..Default::default()
        };
        let score = acquire::shop::similarity(&offer("ivri", "NOISE", Some(180)), &query);
        assert!(
            score < STRONG_MATCH,
            "a bare title match scored {score}, which would auto-apply"
        );
        assert!(score > 0, "but it is still worth offering for review");
    }

    #[test]
    fn a_title_and_artist_match_is_strong_enough_to_apply_unattended() {
        let query = acquire::SearchQuery {
            title: "Archangel".into(),
            artist: Some("Burial".into()),
            duration_secs: Some(238),
            limit: 10,
            ..Default::default()
        };
        let score = acquire::shop::similarity(&offer("Burial", "Archangel", Some(238)), &query);
        assert!(
            score >= STRONG_MATCH,
            "an exact artist+title+duration match scored only {score}"
        );
    }
}
