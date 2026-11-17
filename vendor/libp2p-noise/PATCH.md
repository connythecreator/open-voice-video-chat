# Local patch to libp2p-noise 0.46.1

This is the upstream `libp2p-noise` 0.46.1 crate, vendored so the workspace can
use snow's pure-Rust crypto resolver on native targets. Upstream selects
`snow/ring-resolver`, which brings `ring` and its C toolchain into the libp2p
control plane.

Changes from upstream:

* `Cargo.toml`: the native `snow` dependency uses `default-resolver` instead of
  `ring-resolver`.
* `src/protocol.rs`: `Resolver` delegates to `snow::resolvers::DefaultResolver`
  for hash and cipher selection on every target. Upstream used `RingResolver`
  on native and `DefaultResolver` on wasm.

The Noise protocol and wire format are unchanged
(`Noise_XX_25519_ChaChaPoly_SHA256` with the libp2p identity payload), so
interop is preserved. Rebase this patch whenever the workspace moves to a newer
`libp2p-noise`. The upstream source is MIT licensed.

Source: crates.io `libp2p-noise` 0.46.1.
