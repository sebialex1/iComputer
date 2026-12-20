# Launcher preview harness

This desktop-only harness compiles the actual `../src/launcher_ui.rs` and
`../src/launcher/` modules. Only Android's activity, logging and JNI picker
boundary are stubbed. Fixtures are generated in the system temporary directory;
no IPA, Apple binary or machine-specific source path is included.

## Logic tests

```sh
cargo test --offline --locked --manifest-path harness/Cargo.toml
# or, from the Android crate:
cargo test --offline --locked --manifest-path harness/Cargo.toml
```

## Preview PNGs

Run from `crates/wineglass-android`:

```sh
WINEGLASS_OUTPUT_DIR=../../docs/android-port-handoff/agents \
WINEGLASS_COMMIT=preview CARGO_BUILD_JOBS=2 cargo run --offline --locked --manifest-path harness/Cargo.toml
```

The harness requires a working Vulkan adapter and writes 1170x2532 PNGs at
`pixels_per_point = 3` (390x844 logical dp). All filenames use `preview_`: these
are not Android device screenshots. Scripts are performed with real egui pointer
events, and `preview_evidence.log` records emitted host actions and log sizes.
The final page coordinates must be checked after a layout change; these scripts
do not prove Android lifecycle, Vulkan surface creation, JNI or guest audio.
