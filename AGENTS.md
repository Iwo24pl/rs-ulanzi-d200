# AGENTS.md

Guide for coding agents and contributors working in this repository.

## Project

`rs-ulanzi-d200` is an unofficial OpenDeck plugin (`openaction` crate 2.6.0)
that adds support for the **Ulanzi D200 / D200H** USB macro pad (HID
VID `0x2207`, PID `0x0019`, usage page `0x000c`). It is a Rust 2024-edition
binary running on tokio, with Windows and Linux support (macOS is unsupported).

This is the `Iwo24pl/rs-ulanzi-d200` fork with Windows support, on top of
`glmagalhaes/rs-ulanzi-d200`. Keep fork-specific fixes intact; see
[Fork-specific behaviour](#fork-specific-behaviour-dont-regress) below.

### Documentation

Read these before making non-trivial changes:

- [docs/architecture.md](docs/architecture.md) – modules, tasks, event loop,
  startup/shutdown, data flow
- [docs/protocol.md](docs/protocol.md) – HID packet format, commands, small
  window payload, icon ZIP/manifest format, timing quirks
- [docs/configuration.md](docs/configuration.md) – `config.yaml` fields,
  validation, path resolution
- [README.md](README.md) – user-facing overview, installation, known issues

Keep these documents in sync with code changes (wire format, config fields,
CLI flags, packaging, CI).

## Layout

```text
src/main.rs               entry point, CLI, plugin/daemon wiring, tlog! macro
src/daemon.rs             UlanziDaemon: device set, event loop, flush, keep-alive
src/device.rs             UlanziDevice: HID I/O, packet framing, image + ZIP pipeline
src/config.rs             Config YAML: resolve, validate, load, save
src/openaction_client.rs  GlobalEventHandler -> BridgeEvent channel
src/action.rs             CycleStatusWindow action (Screen Switch)
src/system_monitor.rs     CPU/RAM/GPU metrics (sysinfo, NVML, Linux sysfs)
src/trace.rs              always-on trace log in the temp directory
src/manifest.json         OpenDeck plugin manifest
src/assets/               plugin and action icons
examples/                 manual hardware diagnostics (hidcap, swprobe)
pack.sh / pack.ps1        build + package .sdPlugin zip (Linux / Windows)
40-opendeck-ulanzi.rules  Linux udev rule for non-root HID access
docs/                     architecture, protocol, configuration
.github/workflows/        GitHub Actions CI + release
.gitlab-ci.yml            upstream GitLab Linux CI (kept)
CHANGELOG.md              fork releases (newest first) followed by upstream history
```

## Commands

These mirror the CI `check` job in `.github/workflows/build.yml`:

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

Packaging (each script builds the binary itself and writes a zip with
`io.github.Iwo24pl.rs-ulanzi-d200.sdPlugin/` at the zip root):

```sh
sh pack.sh release                     # Linux -> io.github.Iwo24pl.rs-ulanzi-d200-linux.zip
sh pack.sh debug                       # -> rs-ulanzi-d200-debug.zip
powershell -ExecutionPolicy Bypass -File ./pack.ps1 release   # Windows -> ...-windows.zip
```

Optional: `cargo build --no-default-features` builds without the `nvidia`
feature (no NVML dependency; GPU load then falls back to Linux sysfs only).

Hardware examples (need a physical device, manual use only):

```sh
cargo run --example hidcap -- 60       # logs raw HID input reports to <temp>/hidcap.log
cargo run --example swprobe -- 5       # cycles small-window payload formats to <temp>/swprobe.log
```

There is no Rust toolchain assumed to be present in every environment; if
`cargo` is unavailable, make only comment/documentation changes you can verify
by inspection and say so.

## Code conventions

- Async runtime is tokio; `async-hid` for HID, `openaction` for the OpenDeck
  WebSocket runtime (its `async_trait`/`register_action`/`GlobalEventHandler`
  APIs). Keep the `openaction` major version pinned unless intentionally
  migrating.
- Errors use `anyhow` (`Result`, `anyhow!`, `.with_context`). Log through the
  `log` crate (`info!`, `debug!`, `warn!`, `error!`); use `tlog!` (defined in
  `main.rs`, backed by `trace.rs`) only for the always-on diagnostic trace.
- CPU-heavy work (image decode/resize/PNG encode, ZIP build) must run in
  `tokio::task::spawn_blocking`, never directly on the async runtime.
- `std::sync::Mutex` use goes through `lock_unpoisoned` in `device.rs`.
- Many existing user-facing strings contain non-ASCII characters
  (non-breaking hyphens, arrows, middle dots) and box-drawing comments. Match
  surrounding style in edits; do not reformat unrelated code.
- Tests live in `#[cfg(test)] mod tests` in `device.rs`, `daemon.rs`,
  `config.rs`, and `action.rs`. They are hardware-free: pure packet/ZIP/ID
  builders and handler tests with fake channels. Do **not** add tests that
  require a real device or rely on the trace file. Add a test when changing
  framing, manifest construction, image handling, config validation, event
  dedup, or flush scheduling.
- New config fields need `#[serde(default = ...)]`, validation in
  `Config::validate`, defaults in `Config::default`, a test, and an entry in
  `docs/configuration.md`.
- For user-visible changes, add a bullet under the appropriate release section
  at the top of `CHANGELOG.md` (fork releases first).

## Fork-specific behaviour (don't regress)

- **Windows support**: `#[cfg(windows)]` output reports are prefixed with a
  `0x00` HID Report-ID byte; `output_report()` is a no-op on other platforms.
  The manifest has `CodePathWin`/`CodePathLin` and `CodePaths` triples; one
  release zip contains both binaries.
- **Device re-registration**: `main.rs` remembers device IDs in `KnownDevices`;
  `OpenActionBridge::plugin_ready` re-registers them. The initial
  `register_device` before the WebSocket is ready is silently dropped by
  `openaction`, which used to leave OpenDeck stuck on "no device connected".
  Do not remove the `plugin_ready` re-registration.
- **No full re-upload on page switch**: first flush sends the full layout
  (`OutSetButtons 0x0001`), later flushes send only dirty buttons
  (`OutSetButtonIcon 0x000d`). `dirty` is cleared per button only after a
  successful transfer; failed flushes retry after 500 ms.
- **No workaround junk in the ZIP**: clean `Images/` + `manifest.json` only
  (tests assert there is no `dummy.txt` / `sentinel.txt`). Do not reintroduce
  random padding or shuffled order.
- **Wide button**: index 13 maps to grid keys `3_2` and `4_2` with the same
  icon; OpenDeck's 15th cell (index 14) is ignored with a debug log, not an
  error.
- **Per-device / per-button change tracking**: unchanged images, clearing an
  empty cell, or commands for an unknown device must not mark anything dirty.
- **Small-window hygiene**: payload is `mode|cpu|mem|time|gpu|24H|`; identical
  frames are skipped by the keep-alive; `last_window` is only updated when a
  frame was actually accepted by a device; a successful flush clears
  `last_window` to re-send the status frame; mode cycles send twice with a
  60 ms gap (the second send is scheduled on the event loop, never slept on
  while holding `&mut self`).
- **Startup robustness**: config load failure in plugin/daemon mode falls back
  to defaults but keeps the resolved `filepath`; `display_mode`/brightness/
  `stats_interval_ms` are repaired in `validate()` (stats interval clamps to
  200 ms–60 s); out-of-range YAML integers, non-mapping `label_style` and empty
  files no longer discard valid sibling fields; device IDs sanitize serials and
  hash the fallback path instead of embedding `Debug` output.
- **Bounded HID writes / non-blocking loop**: every output report write is
  wrapped in `WRITE_TIMEOUT` (5 s) in `device.rs`; key/connect outbound events
  use `try_send`; failed flush retries are protected from earlier deadlines by
  `schedule_flush`; shutdown signals are installed before initial device setup.
- **Device lifecycle**: a reader task that ends sends `ReaderEnded`; the daemon
  removes the device, clears its per-device button dedup state and emits
  `DeviceDisconnected` (forwarder calls `unregister_device` and forgets the ID).
- **Config resolution**: relative `config.yaml` prefers the executable
  directory before the CWD so saves work under OpenDeck on Windows.
- **Diagnostics**: `trace::init()` and `tlog!` are always on; the trace file is
  truncated at startup. Keep key protocol events logged there when changing
  the daemon or device layer.

## Coupled identifiers and versions

These must stay in sync (a test in `src/action.rs` enforces part of it):

- Plugin ID `io.github.Iwo24pl.rs-ulanzi-d200` in `src/manifest.json`
  (`PluginUUID`) and the action UUID prefix.
- Action UUID `io.github.Iwo24pl.rs-ulanzi-d200` + `.cycle` in
  `action.rs` and `manifest.json` `Actions[0].UUID`.
- Package folder `io.github.Iwo24pl.rs-ulanzi-d200.sdPlugin` in `pack.sh`,
  `pack.ps1`, and CI merge paths (`build.yml`).
- Zip artifact names in `pack.sh`, `pack.ps1`, `.gitlab-ci.yml`, and
  `.github/workflows/build.yml`.
- Device namespace `e9` in `DEVICE_NAMESPACE` (`device.rs`) and
  `DeviceNamespace` (`manifest.json`).
- Version in `Cargo.toml` and `src/manifest.json` `Version` (currently
  `0.4.0`); bump both together and update the icon asset name in
  `manifest.json` if the plugin ID ever changes again.
- Binary names `rs-ulanzi-d200.exe` / `rs-ulanzi-d200` in manifest `CodePaths`,
  `CodePathWin`, `CodePathLin`, and the pack scripts.

## Gotchas

- `openaction::run` takes Stream Deck-style single-dash flags; `main.rs`
  rewrites `-port`, `-pluginUUID`, `-registerEvent`, `-info` to double-dash
  before clap parses them.
- `--daemon --websocket` is intentionally unsupported (logs a warning and
  starts no bridge channels); OpenDeck plugin mode requires `--pluginUUID`.
- In non-plugin daemon mode `hw_event_tx` is `None`, so key events are read and
  deduplicated but discarded.
- Only the first device is connected at startup; there is no hot-plug loop.
- `.gitattributes` pins `*.sh` to LF endings so Linux/WSL `sh` can run
  `pack.sh`; keep shell scripts LF even on Windows checkouts.
- Every emitted file change is complete; do not commit `*.zip` artifacts
  (ignored via `.gitignore`).
- Do not use code fences in Rust doc comments unless marked `text`; `cargo
  test` runs doctests.
