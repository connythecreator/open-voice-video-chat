# Local patch to libp2p-swarm 0.48.0

This is the upstream `libp2p-swarm` 0.48.0 crate, vendored only to relax one
wasm-only dependency pin that conflicts with the GUI stack.

Changes from upstream:

* `Cargo.toml`: the `cfg(target_family = "wasm")`
  `wasm-bindgen-futures` dependency is `0.4.80` instead of the exact
  `=0.4.58`. Upstream's exact pin selects `js-sys =0.3.85`, while
  `eframe 0.37` requires `js-sys ^0.3.103`; Cargo cannot unify those two
  semver-compatible requirements. The 0.4.x line is semver-compatible, and this
  workspace does not build for wasm, so the native artifact is unchanged.

No Rust source is modified. Rebase or drop this patch when `libp2p-swarm`
releases with a newer wasm-bindgen-futures pin. The upstream source is MIT
licensed.

Source: crates.io `libp2p-swarm` 0.48.0
(`sha256 57ccbe1baeaef036ffde4b265871e11c64d29464036bba635378f356bcdca854`),
with `Cargo.lock`, `Cargo.toml.orig`, and `.cargo_vcs_info.json` omitted.
