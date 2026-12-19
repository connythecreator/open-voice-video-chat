# Known issues

## Network map omits the local device

`the_network_map_matches_the_design` in `crates/ovvc-gui/tests/render.rs` is
ignored because the rendered map does not include the "this device" label.
The ignored test is the reproduction.
