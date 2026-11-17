# Local patch to str0m-rust-crypto 0.7.0

This is the upstream `str0m-rust-crypto` 0.7.0 crate, vendored so the workspace
can remove the native `aws-lc-sys` and CMake dependency that `dimpl`'s `rcgen`
feature brings in for DTLS certificate generation.

Changes from upstream:

* `Cargo.toml`: the `dimpl` dependency keeps the `rust-crypto` feature but drops
  `rcgen`. That removes `dimpl -> rcgen -> aws-lc-rs -> aws-lc-sys -> cmake`.
* `src/dtls.rs`: `generate_certificate` returns `None`. The workspace generates a
  self-signed P-256 certificate with `rcgen` (no crypto backend) plus a
  `p256`/`ecdsa` `SigningKey`, and passes it through
  `RtcConfig::set_dtls_cert`.

The DTLS protocol, SRTP keying and RustCrypto media primitives are unchanged.
Only certificate provisioning moves out of this crate. Rebase the patch when the
workspace moves to a newer `str0m-rust-crypto`. The upstream source is MIT or
Apache-2.0 licensed.

Source: crates.io `str0m-rust-crypto` 0.7.0.
