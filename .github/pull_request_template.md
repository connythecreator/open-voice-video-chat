## Summary

Describe the change and the user-facing outcome.

## Checks

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets --locked -- -D warnings`
- [ ] `OVVC_NET_ALLOW_LOCAL=1 cargo test --workspace --locked -- --test-threads=1`
- [ ] `CHANGELOG.md` has an entry under `[Unreleased]` (or the change is not user-visible)
- [ ] No secrets, local paths, screenshots or personal data were added

## Verification

What was actually run, and on which platform? For a media change, name the
real-device or multi-daemon check. For a GUI change, note whether it was
verified on a real display.

## Notes

Anything reviewers should know: migrations, wire-format changes, known limits
or follow-ups.
