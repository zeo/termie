## What this changes

A short summary of the change and why. Link any issue it closes.

## Checklist

- [ ] `cargo test` passes
- [ ] `cargo clippy --all-targets` is clean (the main crate, and the example plugins if you touched them)
- [ ] Terminal and rendering changes have a golden scenario or unit test. If rendering was meant to change, the snapshots are regenerated (`$env:BLESS=1; cargo test golden`) and the diff reviewed
- [ ] Commit summaries are lowercase and imperative, with no type prefix (see CONTRIBUTING.md)
