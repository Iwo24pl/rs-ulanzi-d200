<p align="center">
  <img src="src/assets/io.github.Iwo24pl.rs-ulanzi-d200.icon.png" alt="Ulanzi D200 plugin icon" width="120" height="120">
</p>

<h1 align="center">Ulanzi D200 Plugin for OpenDeck</h1>

<p align="center">
  An unofficial <a href="https://github.com/nekename/OpenDeck">OpenDeck</a> plugin for the Ulanzi D200 and Ulanzi D200H stream controllers on Windows and Linux.
</p>

<p align="center">
  <a href="https://github.com/Iwo24pl/rs-ulanzi-d200/actions/workflows/build.yml"><img alt="Build status" src="https://github.com/Iwo24pl/rs-ulanzi-d200/actions/workflows/build.yml/badge.svg"></a>
  <a href="https://github.com/Iwo24pl/rs-ulanzi-d200/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/Iwo24pl/rs-ulanzi-d200"></a>
  <a href="LICENSE"><img alt="License: AGPL-3.0" src="https://img.shields.io/badge/license-AGPL--3.0-blue"></a>
</p>

> **About this fork:** maintained by [Iwo24pl](https://github.com/Iwo24pl) at
> [`Iwo24pl/rs-ulanzi-d200`](https://github.com/Iwo24pl/rs-ulanzi-d200). It is
> based on [`glmagalhaes/rs-ulanzi-d200`](https://github.com/glmagalhaes/rs-ulanzi-d200)
> (upstream source on [GitLab](https://gitlab.com/glmagalhaes.mail/rs-ulanzi-d-200-linux)).
> Please report issues with this fork here on GitHub, not upstream.

## Features

- Drives the Ulanzi D200 / D200H button icons and forwards physical key presses to OpenDeck.
- **Native incremental icon updates** – the full layout is sent once per connection, then only changed buttons are transferred (`0x000d`), matching the official Ulanzi app.
- **Screen Switch action** – cycles the wide status button between PC stats (CPU/RAM/GPU), clock, and blank; the selected mode is persisted.
- **Windows and Linux** – both binaries ship in a single release archive, and OpenDeck picks the right one automatically.
- **Built-in diagnostics** – an always-on trace log records HID reports and plugin events for troubleshooting.

## Supported Devices

| Device | USB ID | Notes |
|--------|--------|-------|
| Ulanzi D200 | `2207:0019` | Supported. |
| Ulanzi D200H | `2207:0019` | Identical to the D200, plus two additional Genesys Logic USB hubs (`05e3:0610`) that the plugin ignores. |

## Platform Support

| Platform | Status | Notes |
|----------|--------|-------|
| Windows 10+ | Supported | Added and maintained by this fork. |
| Linux | Supported | Tested with hidraw; a udev rule is included for non-root access. |
| macOS | Not supported | No maintainer currently has a macOS test setup. |

> **Firmware recommendation:** for best compatibility, update the device
> firmware using the official **Ulanzi Studio** application (macOS/Windows).

## Installation

1. Download the latest `io.github.Iwo24pl.rs-ulanzi-d200.zip` from the
   [releases page](https://github.com/Iwo24pl/rs-ulanzi-d200/releases).
2. In OpenDeck, open **Plugins → Install from file** and select the archive.
3. The plugin appears in your plugin list, and the device is registered as a
   5×3 button grid.

### Linux permissions

If the device is not detected on Linux, install the included udev rule so
non-root processes can open the HID device:

```sh
sudo cp 40-opendeck-ulanzi.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules
sudo udevadm trigger
```

### Upgrading from 0.2.0 or earlier

Version 0.3.0 renamed the plugin ID to `io.github.Iwo24pl.rs-ulanzi-d200`.
OpenDeck treats it as a new plugin: remove the old `com.iwo24pl.rs-ulanzi-d200`
entry and re-add the Screen Switch action. The device namespace and
`config.yaml` format are unchanged.

## Usage

### Screen Switch action

Place the **Screen Switch** action on any key and press it to cycle what the
device's built-in wide status display shows:

| Mode | `display_mode` | Display |
|------|----------------|---------|
| PC stats | `0` | CPU, RAM and GPU load |
| Clock | `1` | Current local time |
| Blank | `2` | Empty or the icon of your choice |

The action only changes what is shown in the status area; it does not affect
normal key presses. The selected mode is saved to `config.yaml` and restored
on the next start.

## Configuration

The plugin reads `config.yaml`, which is packaged next to the binary inside the
plugin folder:

```yaml
brightness: 100
display_mode: 0 # 0 = status, 1 = clock, 2 = clear
```

Optional fields:

| Field | Default | Description |
|-------|---------|-------------|
| `brightness` | `100` | Screen brightness in percent (`0`–`100`). |
| `display_mode` | `0` | Status display mode: `0` stats, `1` clock, `2` blank. |
| `label_style` | `{}` | YAML map sent to the device as JSON label styling. |
| `stats_interval_ms` | `1000` | CPU/RAM/GPU sampling period in milliseconds (clamped to `100`–`60000`). |

Invalid values are clamped or reset to defaults on load; missing fields use
their defaults. See [docs/configuration.md](docs/configuration.md) for details.

## Documentation

- [docs/architecture.md](docs/architecture.md) – module overview, event loop, data flow
- [docs/protocol.md](docs/protocol.md) – HID packet format, commands, icon ZIP/manifest format
- [docs/configuration.md](docs/configuration.md) – full `config.yaml` reference
- [AGENTS.md](AGENTS.md) – contributor and coding-agent guide

## Building from Source

Requirements: a Rust toolchain with Rust 2024 edition support (Rust 1.85+),
Cargo, and for release packaging on Linux the `zip` command-line utility
(Windows packaging uses built-in .NET compression).

### Checks

These match the CI `check` job:

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
```

### Packaging

Both scripts build the binary and produce a zip whose root contains the
`io.github.Iwo24pl.rs-ulanzi-d200.sdPlugin/` folder (binary, `manifest.json`,
`config.yaml`, `assets/`):

```sh
# Linux
sh pack.sh release        # -> io.github.Iwo24pl.rs-ulanzi-d200-linux.zip
sh pack.sh debug          # -> rs-ulanzi-d200-debug.zip

# Windows
powershell -ExecutionPolicy Bypass -File ./pack.ps1 release   # -> io.github.Iwo24pl.rs-ulanzi-d200-windows.zip
powershell -ExecutionPolicy Bypass -File ./pack.ps1 debug
```

The `nvidia` feature (enabled by default) provides GPU load via NVML. Build
without it via `cargo build --release --no-default-features`; GPU stats then
fall back to Linux sysfs for AMD/Intel cards.

### Releases

Pushing a `v*` tag triggers GitHub Actions to run the checks, build the Windows
and Linux packages, merge them into a single
`io.github.Iwo24pl.rs-ulanzi-d200.zip`, and attach it to the GitHub release.

## Known Issues and Troubleshooting

### Wide button does not register presses

Older firmware may not report the wide button correctly. Update the firmware
using **Ulanzi Studio** (macOS/Windows); this is the only official update
method from Ulanzi.

### Stretched icon on the wide button

OpenDeck models the device as a rectangular grid of independent square cells
(5×3), while the Ulanzi D200 has a wide button spanning two columns. Since
OpenDeck renders one square icon per cell, an icon assigned to the wide button
can appear horizontally stretched. The plugin writes the same icon to both
cells (`3_2` and `4_2`) so the firmware composes the wide tile correctly.

### Extra empty grid cell

Because OpenDeck's grid is always rectangular, the plugin registers 5 columns ×
3 rows = 15 cells for 14 physical controls. The bottom-right cell (row 3,
column 5) has no physical key: it is non-functional and can be left empty or
used to store a spare action.

### Device not detected

- **Linux:** install the included udev rule (see [Linux permissions](#linux-permissions)).
- **Both platforms:** check the trace log `rs-ulanzi-d200-trace.log` in the
  system temporary directory (`%TEMP%\rs-ulanzi-d200-trace.log` on Windows).
  It records raw HID reports, button events, plugin commands, and flush
  activity.

## Differences from Upstream

This fork builds on `glmagalhaes/rs-ulanzi-d200` and adds:

- Windows support (`CodePathWin`, Win32 HID Report-ID handling, `pack.ps1`,
  and a single merged Windows/Linux release archive).
- Device re-registration on `plugin_ready`, fixing the "no device connected"
  startup race.
- Status-display frames sent only when their content changes, reducing flicker.
- Native incremental icon protocol (`0x000d`): full layout once per connect,
  then only changed buttons, with clean `Images/` + `manifest.json` archives.
- Runtime hardening: per-device/per-button change tracking, config validation
  and clamping, hashed fallback device IDs, and image processing moved off the
  async runtime.
- Always-on diagnostic trace log and hardware probe examples (`hidcap`,
  `swprobe`).
- GitHub Actions builds for Windows and Linux on every version tag.

Custom hardware probes are available for manual debugging:

```sh
cargo run --example hidcap -- 60    # capture raw HID input reports
cargo run --example swprobe -- 5    # compare small-window payload formats
```

## Contributing

Contributions are welcome. Please:

1. Fork this repository and create a branch for your change.
2. Run `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`,
   and `cargo test`.
3. Open a pull request describing the change and, if relevant, the device and
   firmware version you tested with.

See [AGENTS.md](AGENTS.md) for architecture notes, coding conventions, and the
invariants that must be preserved. Unit tests are hardware-free; do not add
tests that require a physical device.

## Credits and License

Originally created by [glmagalhaes](https://github.com/glmagalhaes) and
contributors (`mquest`, `mtesseract`); maintained as a fork by
[Iwo24pl](https://github.com/Iwo24pl).

Licensed under the GNU Affero General Public License v3.0. See
[LICENSE](LICENSE) for the full text.
