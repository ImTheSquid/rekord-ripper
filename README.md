# Rekord Ripper

A Rekordbox library preparation suite for macOS, Windows, and the command line — analyze
and edit beat grids with [PhaseIt v1.0](https://github.com/Alluja-LLC/PhaseIt),
manage Hot Cues and Memory Cues, fetch or transfer cover art, organize
playlists, copy analysis between tracks, and upgrade streams or lossy rips to
lossless copies.

![Rekord Ripper for macOS](docs/macos-app.png)

## Highlights

- **Beat Grid & Cue Deck (PhaseIt v1.0):** 120 Hz GPU 3-band waveform (Metal on
  macOS, Direct3D 11 on Windows), Pioneer CDJ `CUE` behavior, physical scrub
  audio, sidechain-ducked metronome, `Whole Track` / `From Here` grid editing,
  `Original / PhaseIt` A/B comparison, Quantize (`Q`), Beat Jump (`←`/`→` ±1
  beat, `Shift+←`/`→` ±8 beats), Hot Cues `A–H` (`1–8`), Memory Cues, and
  auto-save with persistent per-track Undo/Redo (`⌘Z`/`⇧⌘Z` or `Ctrl+Z`/`Ctrl+Shift+Z`).
- **Cover Art:** Search Bandcamp, SoundCloud, or local files with visual review,
  or copy/paste and transfer cover art between tracks (updates Rekordbox's cache
  and embeds into FLAC/MP3/M4A/AIFF).
- **Upgrades & Discovery:** Shop Bandcamp, SoundCloud, and Soulseek (`slskd`)
  for lossless copies, auto-import downloads, and verify alignment with an audio
  fingerprint gate before transferring cues and beat grids.
- **Playlists & Library Prep:** Drag-to-reorder playlists and folders, bulk
  Analysis Lock (`Lock` / `Unlock`), player compatibility conversion (`compat`),
  and pre-gig file integrity checks (`check`).
- **Safe by Default:** Refuses to write while Rekordbox is running, takes a
  single pre-session `master.db` backup on the first edit, and patches
  `ANLZ0000.DAT` atomically.

## Installation

### macOS App

Download the latest signed and notarized release from
[GitHub Releases](https://github.com/Alluja-LLC/rekord-ripper/releases/latest)
(Apple Silicon, macOS 14+, automatic updates via Sparkle), or build from source:

```bash
scripts/build-macos-app.sh
open "target/macos/Rekord Ripper.app"
```

### Windows App

Download `RekordRipper-win-x64-Setup.exe` (or `win-arm64` for Windows on ARM)
from [GitHub Releases](https://github.com/Alluja-LLC/rekord-ripper/releases/latest)
for automatic delta & full updates via Velopack (or grab the `-Portable.zip`
build), or build from source on Windows 11:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\build-windows-app.ps1 -PackVelopack
```

### CLI & Terminal UI

```bash
cargo install rekord-ripper
```

Shopping, downloading, cover-art embedding, and Discovery require `yt-dlp` and
`ffmpeg` on your `PATH`:

```bash
brew install yt-dlp ffmpeg
```

## Documentation

| Guide | Covers |
| --- | --- |
| [macOS App & Discovery](docs/macos-app.md) | Beat Grid & Cue Deck, sidebar/table/inspector, Discovery, Settings, building & notarizing |
| [Beat-Grid Analysis (PhaseIt)](docs/phaseit.md) | `analyze` & `export-grids` CLI, ONNX model, decoding modes, ANLZ patching |
| [CLI, TUI & Search Syntax](docs/cli-and-search.md) | `tui`, `cp`, `auto`, `dump`, query language (`is:`, `bpm:`, `p:`), `playlist`, `relink` |
| [Acquisition Backends & Config](docs/acquisition.md) | `shop` / `buy` / `fetch` / `pending`, SoundCloud & Soulseek setup, fingerprint gate, `config.toml` |
| [Library Maintenance](docs/library-maintenance.md) | Direct `import`, `artwork` backfill, CDJ `compat` levels, Cloud Library Sync, pre-gig `check` |

## Acknowledgments

- [PhaseIt](https://github.com/Alluja-LLC/PhaseIt) (Apache-2.0) — neural beat-grid analysis model and PLL decoder.
- [FizzyApple12/dj-tools](https://github.com/FizzyApple12/dj-tools) (MIT) — 3-band Rekordbox waveform shading and overview played-region dimming adapted into the macOS Metal renderer.

See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for full license texts.
