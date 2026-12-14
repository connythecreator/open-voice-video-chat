# scripts/

This directory holds only the release and packaging scripts that CI and the
release process actually invoke:

| Script                    | Used by                                             |
| ------------------------- | --------------------------------------------------- |
| `check-version-pins.sh`   | `.github/workflows/release.yml` release gate         |
| `build-appimage.sh`       | `.github/workflows/release.yml` AppImage job         |
| `sign-release.sh`         | Maintainer signing of release artifacts              |
| `build-musl.sh`           | Static musl CLI build for release/manual packaging   |
| `build-musl-gui.sh`       | Static musl GUI build for release/manual packaging   |

Everything else — end-to-end harnesses, physical two-machine runs, GUI/UI
driver scripts, audio and DBus probes, design and brand-asset generation, and
maintainer convenience wrappers — lives outside the public repository. Those
tools are maintainer-only, change frequently, and depend on local machines,
session buses and display servers, so they are not part of the supported
public tree.

Test coverage is in the standard Rust locations (`crates/*/tests` and inline
`#[cfg(test)]` modules); there are no test-runner scripts here. If you are a
maintainer and need one of the local tools, see the maintainer-local archive
outside this repository.
