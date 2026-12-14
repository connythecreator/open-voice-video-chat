# Local patch to libp2p-noise 0.47.0

This is the upstream `libp2p-noise` 0.47.0 crate, vendored so the workspace can
use snow's pure-Rust crypto resolver on native targets. Upstream selects
`snow/ring-resolver`, which brings `ring` and its C toolchain into the libp2p
control plane.

Changes from upstream:

* `Cargo.toml`: the native `snow` dependency is built with only the
  `default-resolver`, `use-sha2`, `use-chacha20poly1305`, and `use-curve25519`
  features instead of `ring-resolver`. `use-curve25519` is required by snow's
  `default-resolver` compile guard and resolves to `curve25519-dalek 5.1`, not
  the vulnerable 4.1.3. The custom resolver below still handles X25519 DH with
  `x25519-dalek`. No `ring`, `aws-lc`, or C toolchain is enabled on native.
* `src/protocol.rs`: `Resolver` delegates to `snow::resolvers::DefaultResolver`
  for hash and cipher selection on every target. Upstream used `RingResolver`
  on native and `DefaultResolver` on wasm.

The Noise protocol and wire format are unchanged
(`Noise_XX_25519_ChaChaPoly_SHA256` with the libp2p identity payload), so
interop is preserved. Rebase this patch whenever the workspace moves to a newer
`libp2p-noise`. The upstream source is MIT licensed.

Source: crates.io `libp2p-noise` 0.47.0
(`sha256 7895a7bf90479291bff16ffddca81f539fc59d62c17b3cce17620cf75abaa6fd`),
with `Cargo.lock`, `Cargo.toml.orig`, and `.cargo_vcs_info.json` omitted.
