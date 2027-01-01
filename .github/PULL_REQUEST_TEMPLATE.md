## Approved Issue

<!-- REQUIRED: Link the maintainer-approved issue (e.g. "Closes #123"). PRs without an approved issue will be closed without review. -->

Closes #

## Summary

<!-- What changed and why? -->

## Real Library & Device Testing

<!-- Be specific and honest. If you did not have access to an OS, Rekordbox version, or hardware, write "Not tested" so it can be verified before merge. -->

- **OS & version:**
- **Rekordbox version:**
- **Real library copy (`REKORDBOX_DIR`):** <!-- What you ran and what you verified after opening the copy in Rekordbox -->
- **Hardware / USB / Audio / GPU tested:** <!-- CDJ/XDJ model, USB export, audio output, display scaling, or N/A -->

## AI Usage

<!-- Did you use AI to generate or edit code in this PR? If so, confirm you read, simplified, and verified every line. -->

## Checklist

- [ ] Read [CONTRIBUTORS.md](../CONTRIBUTORS.md)
- [ ] Diff is small, focused on one concern, and readable top-to-bottom
- [ ] Formatted (`cargo fmt` for Rust, `swift format format -i -r -p macos/app/Sources/RekordRipper` for Swift) with no unrelated formatting churn
- [ ] Lints and tests pass (`cargo test`, `swiftlint lint --strict` if touching Swift)
- [ ] Docs updated if CLI flags, config, or user-visible behavior changed
