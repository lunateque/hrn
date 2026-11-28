## Summary

<!-- Briefly describe what changed and why. -->

## Verification

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo xtask check` (layer boundaries, `deps.allow`, module feature isolation)
- [ ] `cargo clippy --workspace --all-targets --all-features -- -D warnings`
- [ ] `cargo test --workspace --all-features`
