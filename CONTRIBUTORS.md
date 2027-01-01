# Contributing to Rekord Ripper

Thanks for wanting to contribute to Rekord Ripper.

This tool writes directly to Rekordbox libraries (`master.db`, `ANLZ` files, playlists, cues, beat grids, and audio tags), so the bar for merging changes is high—especially around **readability**, **style**, and **testing on real libraries and real hardware**.

---

## Approved Issue Required

**Do not open a pull request without an approved issue first.**

Before writing code or opening a PR, open an issue describing the bug or proposed change and wait for maintainer approval. Unsolicited PRs—including drive-by refactors and unrequested features—will be closed without review.

---

## How PRs Are Reviewed

**Every PR is reviewed with both AI and my own eyes, so your code HAS to be readable.**

If I cannot read your diff top-to-bottom and immediately verify what it does and why it is safe, I will ask for a rewrite or close it.

- **Write for a human reviewer first.** Clear structure, obvious control flow, and honest naming beat cleverness every time.
- **AI-assisted code is welcome, AI slop is not.** If you use an AI coding tool, you are still 100% responsible for every line in the diff. Unedited dumps, bloated abstractions, defensive boilerplate for impossible states, and comments that narrate obvious code will be rejected.
- **Keep PRs small and focused.** One approved issue, one well-scoped PR. Do not mix unrelated refactors, renames, or formatting sweeps into a functional change.

---

## Code Style (Strict)

Style is enforced strictly because consistency is what makes a multi-platform codebase fast to read and safe to review.

### Formatting & Warnings

- **Rust (edition 2024):** Always run `cargo fmt` before pushing. Do not hand-format around rustfmt, and do not reformat untouched files.
- **Warnings:** Keep `cargo clippy` and `cargo test` warning-free across every crate you touch.
- **Swift (`macos/app`, Swift 6 mode):**
  - Format with Swift 6's built-in `swift format` using [.swift-format](.swift-format):
    ```bash
    swift format format -i -r -p macos/app/Sources/RekordRipper
    ```
  - Lint with [SwiftLint](https://github.com/realm/SwiftLint) (`brew install swiftlint`) using [.swiftlint.yml](.swiftlint.yml):
    ```bash
    swiftlint lint --strict
    ```
  - Zero new compiler, strict-concurrency, or SwiftLint warnings. Do not hand-edit generated FFI code in `RekordRipperBridge`.

### Readability & Structure

- **Prefer plain, linear control flow.** Use early returns (`let ... else`, guard clauses, `?`) instead of deeply nested `if`/`match` pyramids.
- **Small, single-purpose functions.** If a function needs section-header comments to explain its phases, split it into well-named helpers.
- **Name things precisely.** Avoid vague names (`data`, `info`, `helper`, `manager`, `process`, `handle_thing`). Names should make units, ownership, and side effects obvious (e.g., `ms` vs `samples`, `beat_idx` vs `frame_idx`, `rel_path` vs `abs_path`).
- **Comment *why*, never *what*.** Match the existing style in the codebase (see `src/paths.rs` and `Cargo.toml`): document invariants, Rekordbox quirks, platform edge cases, and non-obvious trade-offs. Delete comments that just restate the next line of code.
- **No dead code or speculative abstractions.** Do not add traits, generic wrappers, config knobs, or `#[allow(dead_code)]` "for future use." Solve the problem in front of you cleanly.
- **Respect error context.** Propagate errors with clear, user-actionable context (`anyhow::Context` or typed errors via `thiserror`). Never silently swallow errors on file, database, or audio write paths, and avoid `.unwrap()` / `.expect()` outside tests unless the invariant is locally guaranteed and documented.

### Architecture & Safety Invariants

- **Blocking by design:** `rekord-ripper` and `crates/discovery` are intentionally synchronous. Do not introduce `tokio` or an async runtime into the Rust core.
- **Keep dependencies lean:** Do not add crates lightly. Any new dependency in `Cargo.toml` must be justified in the PR and documented with an inline comment in `Cargo.toml` explaining why it is needed.
- **Preserve Rekordbox safety invariants:**
  - Never allow mutating writes while Rekordbox is running.
  - Keep the pre-session `master.db` backup path intact.
  - Keep `ANLZ` and file writebacks atomic (write temp + rename, never truncate in place).
  - Never log or write credentials/cookies into `config.toml` or error output.
- **Cross-platform discipline (macOS + Windows):** Changes in core crates must work on both macOS and Windows. Watch path handling (`src/paths.rs`), Windows `MAX_PATH` / illegal filename characters, case sensitivity, Unicode, and `#[cfg]` boundaries.

---

## Testing: Real Libraries & Real Devices

Passing unit tests is the **minimum baseline**, not proof that a change is safe to ship. Rekordbox databases, `ANLZ` binaries, audio decoders, and Pioneer/AlphaTheta hardware have real-world quirks that synthetic unit tests will not catch.

### 1. Automated Tests

Run the test suite for every affected crate before opening a PR:

```bash
cargo test -p rekord-ripper --locked
cargo test -p rekord-ripper-discovery --locked
```

- **Windows app (`windows/app`):** Run `cargo test` inside `windows/app` and verify the app builds cleanly.
- **macOS app (`macos/`):** Build the app with `scripts/build-macos-app.sh` when touching `macos/bridge` or `macos/app`.
- Add targeted unit/regression tests for any bug you fix or parser/format/edge case you touch.

### 2. Real Rekordbox Library Testing (Required for Library/DB/UI Changes)

Any change touching `master.db`, playlists, cues, beat grids, artwork, imports, relinking/relocating, analysis lock, or library UI **must** be tested against a **real Rekordbox library**—not just mock rows or empty fixtures.

Always test against a **copy** of a real library using `REKORDBOX_DIR`:

```bash
# CLI example
REKORDBOX_DIR=/path/to/rekordbox-copy cargo run -- check

# macOS app example
REKORDBOX_DIR=/path/to/rekordbox-copy "target/macos/Rekord Ripper.app/Contents/MacOS/RekordRipper"
```

After running your changes:

1. Open the modified copy in **real Rekordbox** (note the exact Rekordbox version).
2. Verify tracks load, play, and display expected beat grids, Hot Cues, Memory Cues, waveforms, artwork, playlists, and Analysis Lock state—with no missing-file prompts, database errors, or unexpected re-analysis.
3. Test realistic edge cases where relevant: large libraries, nested playlist folders, Unicode titles/paths, missing files, and multiple formats (FLAC, WAV, AIFF, MP3, M4A).

### 3. Real Device & Hardware Testing (Strongly Expected)

Unit tests and even desktop Rekordbox do not guarantee standalone player compatibility.

- **Pioneer DJ / AlphaTheta hardware (CDJs, XDJs, Opus Quad, etc.):** If your PR touches `ANLZ` patching, beat grids, Hot/Memory cues, waveforms, artwork embedding/caching, `compat` conversion, or path/export formatting, **export the modified tracks to a real USB drive and test them on real hardware** whenever you have access to it. Verify waveforms, beat grids, cues, quantize/beat-jump, artwork, and playback on the deck itself.
- **Real OS & Audio/GPU hardware:** If your PR touches the macOS Metal renderer, Windows Direct3D 11 renderer, WASAPI / CoreAudio playback, scrubbing, metronome, or UI layout, test interactively on a real machine (real audio output, Retina/HiDPI scaling, display refresh, keyboard shortcuts)—not just "it compiles."
- **Be 100% honest about what you tested:** In your PR description, list the exact **OS, Rekordbox version, and hardware/devices** you tested on. If you do not have access to Windows, macOS, or specific CDJ/XDJ hardware, say so explicitly so it gets real-device verification before merge. Never imply hardware or OS testing happened if it didn't.

---

## Repository Layout

| Path | What lives here |
| --- | --- |
| `src/` | Core Rust library, CLI, TUI, Rekordbox DB/ANLZ/PhaseIt/acquisition engines |
| `crates/discovery/` | Discovery backend crate |
| `macos/bridge/` | Rust FFI bridge (`swift-bridge`) for the macOS app |
| `macos/app/` | Native macOS Swift 6 / SwiftUI / Metal app |
| `windows/app/` | Native Windows Rust / WinUI 3 / Direct3D 11 / WASAPI app |
| `docs/` | User and developer guides |
| `scripts/` | Build and release packaging scripts |

---

## Pull Request Checklist

Before opening or marking a PR ready for review, verify:

- [ ] Links to a maintainer-approved issue (`Closes #...`)
- [ ] Diff is small, focused, and readable top-to-bottom by a human
- [ ] Every line (including any AI-assisted code) is understood, minimal, and free of bloat
- [ ] `cargo fmt` and (if touching Swift) `swift format` applied cleanly with no unrelated formatting changes
- [ ] No new compiler, `clippy`, or `swiftlint --strict` warnings
- [ ] Automated tests pass and new tests cover the fix/behavior
- [ ] Tested against a **real Rekordbox library** (via `REKORDBOX_DIR`) and verified in Rekordbox
- [ ] Tested on **real devices / hardware / OS** where applicable, with exact versions/models (and any untested platforms/devices) listed in the PR description
- [ ] Relevant docs in `docs/` or `README.md` updated if CLI flags, config, or behavior changed

---

## Licensing

Rekord Ripper is dual-licensed under `MIT OR Apache-2.0`. By submitting a pull request, you agree that your contribution is licensed under the same terms.
