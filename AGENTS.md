# Agent Guidelines

Read [CONTRIBUTORS.md](CONTRIBUTORS.md) before making changes. Every PR is reviewed with both AI and human eyes, so code must be plain, minimal, and easy to read top-to-bottom.

## Non-Negotiable Rules

- **Approved issue required before any PR.** Do not open a PR unless a maintainer has approved an issue for the change; unsolicited PRs are closed without review.
- **Keep diffs tight and readable.** Solve only the requested task. No drive-by refactors, speculative abstractions, unused helpers, or comments that restate what the code already says. Comment *why*, not *what*.
- **No async runtime in Rust core.** `rekord-ripper` and `crates/discovery` are intentionally blocking—do not add `tokio` or async runtimes.
- **Keep dependencies lean.** Do not add crates unless strictly necessary; any new crate in `Cargo.toml` needs an inline comment justifying why it is there.
- **Preserve Rekordbox safety invariants:**
  - Never allow mutating writes while Rekordbox is running.
  - Keep the pre-session `master.db` backup path intact.
  - Keep `ANLZ` and file writebacks atomic (temp file + rename).
  - Never write or log credentials/cookies into `config.toml` or error output.
- **Cross-platform discipline.** Core Rust crates target both macOS and Windows. Watch `src/paths.rs`, Windows `MAX_PATH`/illegal filename characters, Unicode, and `#[cfg]` boundaries.
- **Do not hand-edit generated Swift FFI code** under `macos/app/Sources/RekordRipperBridge`.
- **Be honest about testing.** Never claim real Rekordbox library or hardware testing occurred unless it actually did. Explicitly call out what still needs verification on a real library, OS, or CDJ/XDJ.

## Required Checks Before Finishing

### Rust

```bash
cargo fmt --all
cargo fmt --manifest-path windows/app/Cargo.toml
cargo clippy -p rekord-ripper -p rekord-ripper-discovery --all-targets --locked -- -D warnings
cargo test -p rekord-ripper --locked
cargo test -p rekord-ripper-discovery --locked
```

On Windows, also run `cargo test` inside `windows/app`.

### Swift (`macos/app`)

```bash
swift format format -i -r -p macos/app/Sources/RekordRipper
swiftlint lint --strict
```

Ensure zero compiler, Swift 6 strict-concurrency, or SwiftLint warnings.
