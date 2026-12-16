# Architecture

This document describes how the Ulanzi D200 OpenDeck plugin is put together:
the modules, the tasks, the state they share, and the lifecycle of a device
from connect to shutdown.

Related documents:

- [protocol.md](protocol.md) – HID packet format, commands, icon ZIP format
- [configuration.md](configuration.md) – `config.yaml` fields and resolution
- [../README.md](../README.md) – user-facing overview and installation
- [../AGENTS.md](../AGENTS.md) – contributor / coding-agent guide

## High-level view

The binary is a single Rust executable (`rs-ulanzi-d200`) that can run in two
modes:

| Mode | Trigger | Plugin IPC |
|------|---------|------------|
| Plugin mode | `--pluginUUID <uuid>` (passed by OpenDeck) | `openaction` runtime, WebSocket to OpenDeck |
| Standalone daemon | `--daemon` | none (device runs, keys are not forwarded anywhere) |

A `--daemon --websocket` invocation only logs a warning: the upstream
standalone WebSocket *server* mode is not implemented in this fork.

```text
                 +------------------------------+
  OpenDeck  <--->|  openaction runtime (WS)     |
                 |  openaction_client.rs        |
                 |  action.rs (Screen Switch)   |
                 +--------------+---------------+
                                | BridgeEvent (mpsc, cap 100)
  CLI args   -----> main.rs ----+-----> UlanziDaemon (daemon.rs)
  config.yaml -> config.rs               |  ^
                                         |  | HardwareEvent (mpsc, cap 100)
                     +-------------------+  |
                     v                      |
          UlanziDevice (device.rs)      main.rs forwarder:
          - writer: tokio Mutex            key_down / key_up / register_device
          - reader task -> device_input_tx
                     |
                     v
               HID (async-hid)
             VID 0x2207 PID 0x0019
             usage page 0x000c
```

## Source map

| File | Responsibility |
|------|----------------|
| `src/main.rs` | Entry point. Parses CLI arguments (including Stream Deck single-dash aliases), loads config, sets up plugin mode (OpenAction runtime, bridge, action, outbound forwarder) or daemon mode, and runs the daemon. Defines the `tlog!` macro. |
| `src/daemon.rs` | `UlanziDaemon`: owns the connected devices, debounces/runs flushes, keeps the small status window updated, polls system metrics, forwards button events, applies plugin commands, handles display-mode cycling. |
| `src/device.rs` | `UlanziDevice`: HID discovery/connection, packet framing, command encoding, report parsing, image resize/PNG encoding, icon ZIP/manifest construction, incremental vs. full layout sync, device ID generation. |
| `src/config.rs` | `Config` struct (YAML), path resolution, validation/clamping, save/load, display-mode constants. |
| `src/openaction_client.rs` | `GlobalEventHandler` implementation bridging OpenDeck events (`SetImage`, `ClearImage`, `SetBrightness`, connect/disconnect, `plugin_ready`) into `BridgeEvent`s and re-registering devices. |
| `src/action.rs` | `CycleStatusWindow` action (`…cycle`): sends a cycle command to the daemon on key-up. Its test pins the action UUID to the manifest. |
| `src/system_monitor.rs` | CPU/memory via `sysinfo`, GPU load via NVML (NVIDIA, feature `nvidia`) or sysfs (AMD/Intel on Linux). |
| `src/trace.rs` | Always-on diagnostic trace file in the OS temp directory (`rs-ulanzi-d200-trace.log`). |
| `src/manifest.json` | OpenAction plugin manifest (name, version, action UUID, `CodePaths`, plugin UUID, device namespace). |
| `src/assets/` | Plugin and action icons packaged into the `.sdPlugin` folder. |
| `examples/hidcap.rs` | Manual diagnostic: capture raw HID input reports to `hidcap.log` for N seconds. |
| `examples/swprobe.rs` | Manual diagnostic: cycle small-window payload variants to `swprobe.log`. |
| `pack.sh` / `pack.ps1` | Build + package a `.sdPlugin` zip (Linux shell / Windows PowerShell). |
| `40-opendeck-ulanzi.rules` | Linux udev rule granting user access to the D200. |

## Startup sequence (`main.rs`)

1. Arguments are preprocessed so Stream Deck style flags (`-port`,
   `-pluginUUID`, `-registerEvent`, `-info`) become the clap long options.
2. `env_logger` is initialised with `--log-level` (default `info`), then
   `trace::init()` truncates/opens the trace file.
3. `Config::load` resolves and reads the YAML file. If loading fails:
   - in plugin or daemon mode, a warning is logged and defaults are used, with
     `filepath` still set to the resolved location so later saves (mode
     cycling) persist;
   - otherwise the error is fatal.
4. A `cycle` channel (capacity 1) connects the action to the daemon.
5. If `--pluginUUID` is present, plugin mode is set up:
   - `OpenActionBridge` is installed as the global event handler;
   - `openaction::run` is spawned with reconstructed Stream Deck-style
     arguments (`-port`, `-pluginUUID`, `-registerEvent`, `-info`);
   - `CycleStatusWindow` is registered as an action;
   - a forwarder task consumes `HardwareEvent`s and calls
     `device_plugin::key_down`, `key_up`, or `register_device`. Device IDs are
     remembered via `KnownDevices` so `plugin_ready` can re-register devices
     whose initial `register_device` happened before the WebSocket was ready.
6. In plugin or daemon mode, `UlanziDaemon::new(...).await?.run().await?` runs.
   In plugin mode it is raced against the OpenAction runtime task; whichever
   ends first shuts the driver down.
7. With neither `--daemon` nor `--pluginUUID`, the process logs usage and
   exits successfully.

## Daemon (`daemon.rs`)

`UlanziDaemon::new` tries to connect the first available device and stores it
in `devices: HashMap<String, UlanziDevice>` (keyed by the `e9-…` device ID). A
missing device at startup is only a warning; there is no hot-plug loop.

`run` performs initial device setup for every connected device:

1. `clear_all_images()` – sends an empty full layout so the device starts
   clean.
2. `set_brightness(config.brightness)` and `set_label_style(config.label_style)`.
3. Sends the initial small-window frame with the current local time.
4. Emits `HardwareEvent::DeviceConnected`.
5. `take_reader()` hands the HID input stream to a spawned reader task.

Any plugin commands already queued are then drained and applied, followed by
a flush.

### Main event loop

The loop is a `tokio::select!` over:

| Arm | Trigger | Action |
|-----|---------|--------|
| shutdown | SIGINT/SIGTERM (Unix) or Ctrl-C (Windows) | break |
| plugin commands | `BridgeEvent` from `plugin_cmd_rx` | drain all pending commands, apply each, `schedule_flush()` |
| flush deadline | debounced deadline | `perform_flush()` |
| keep-alive | every 100 ms | send small-window frame to all devices only if it changed |
| device input | `(device_id, ButtonEvent)` from reader tasks | `handle_device_event()` |
| system monitor | every `config.stats_interval_ms` | refresh CPU/mem/GPU usage |
| cycle command | `()` on `cycle_rx` | `cycle_small_window()` |

### Flush scheduling

Plugin image updates are staged in memory and sent by a debounced flush:

- `DEBOUNCE_DELAY` = 50 ms after the last plugin command;
- `MIN_FLUSH_INTERVAL` = 150 ms between flushes (lets the firmware finish
  applying the previous transfer before the next starts);
- `FLUSH_TIMEOUT` = 15 s for a whole flush pass;
- on failure or timeout, the device keeps its dirty set and the flush is
  retried after `FLUSH_RETRY_DELAY` = 500 ms.

A successful flush that actually transferred data clears `last_window`, forcing
the keep-alive to re-send the status frame within 100 ms because a repaint can
clobber the small window.

### Small status window

The status frame is the tuple `(display_mode, cpu, mem, time, gpu)` where time
is local `HH:MM:SS`. Because the time string changes about once per second, the
frame changes about once per second even though the tick is 100 ms. Unchanged
frames are skipped to avoid firmware flicker.

`cycle_small_window` rotates `status (0) → clock (1) → clear (2) → status`,
saves the config, sends the frame, waits 60 ms and sends it again (the firmware
renders one frame behind, so a single mode-change frame still shows the old
mode until the next one arrives), then records the frame as `last_window`.

### Button events and deduplication

Reader tasks parse HID reports (`UlanziDevice::parse_report`) and forward
`(device_id, ButtonEvent)` on `device_input_tx`. `handle_device_event`
deduplicates per button index: the same edge (press or release) twice in a row
is dropped as a phantom re-trigger. Accepted edges become
`HardwareEvent::KeyDown` / `KeyUp` on `hw_event_tx`.

### Plugin commands

`handle_plugin_command` handles:

- `SetImage { device_id, position, image_base64 }`: ignores positions
  `>= NUM_BUTTONS` (the 15th OpenDeck grid cell that belongs to the wide
  button's second half), requires a known device, then calls
  `UlanziDevice::set_button_image`. Staged only; the flush sends it.
- `ClearImage { device_id, position }`: same position check; removes the
  staged image.
- `SetBrightness { device_id, brightness }`: sends immediately.
- `DeviceConnected` / `DeviceDisconnected`: ignored (device lifecycle is
  driven by startup discovery in this version).

## Device layer (`device.rs`)

See [protocol.md](protocol.md) for wire details. In short:

- **Connection**: enumerate HID devices, pick VID `0x2207`, PID `0x0019`,
  usage page `0x000c`; open it; derive a stable ID (`e9-<serial>` or
  `e9-<fnv1a-hash-of-path>`).
- **Staged images**: `button_images: Mutex<HashMap<usize, ButtonImageData>>`
  (physical button index 0–13 → PNG bytes + UUID v7), `dirty: Mutex<HashSet<usize>>`,
  and `synced: AtomicBool`.
- **Image pipeline**: `set_button_image` decodes a data URL or loads a file,
  resizes to a 196×196 canvas preserving aspect ratio (transparent padding if
  the source has alpha, else black), encodes PNG **on a blocking thread**, and
  stores it only if the PNG bytes differ from the current image. Changed
  buttons are added to `dirty`. `clear_button_image` removes an entry and marks
  it dirty only if something was removed.
- **Synchronisation**:
  - First flush (`synced == false`): build one ZIP with all 14 buttons (15 grid
    keys) and send `OutSetButtons (0x0001)`. On success mark `synced = true`
    and clear `dirty`.
  - Later flushes: for each dirty index (sorted), build a one-button ZIP and
    send `OutSetButtonIcon (0x000d)`. An index is removed from `dirty` only
    after its transfer succeeds.
  - `flush()` returns `Ok(true)` if anything was sent, `Ok(false)` if the device
    was already up to date.
- **Wide button**: physical index 13 maps to grid keys `3_2` and `4_2`
  (`WIDE_BUTTON`), and both carry the same icon. Other buttons map to
  `{index % 5}_{index / 5}`.
- **ZIP builder**: `Images/` directory, `Images/<uuid>.png` per icon, and a
  `manifest.json` mapping each grid key to
  `{"State":0,"ViewParam":[{"Text":"","Icon":"…"}]}` (empty `Icon` to clear).
- **Packet I/O**: all writes go through the device's `tokio::sync::Mutex`
  writer; a multi-packet file transfer holds the lock for the entire transfer.
  On Windows every 1024-byte packet is prefixed with a `0x00` report-ID byte.

## OpenAction / OpenDeck integration

`openaction_client.rs`:

- Constants `DEVICE_NAME = "Ulanzi D200"`, `DEVICE_ROWS = 3`, `DEVICE_COLS = 5`.
- `OpenActionBridge` implements `GlobalEventHandler`:
  - `plugin_ready` re-registers every device in `KnownDevices`;
  - `device_plugin_set_image` maps an image payload to `SetImage` and a missing
    image to `ClearImage`;
  - `device_plugin_set_brightness` forwards brightness;
  - `device_did_connect` / `device_did_disconnect` are logged and forwarded
    (currently ignored by the daemon).
- `OpenActionBridge::register` leaks the bridge (`Box::leak`) to obtain the
  `'static` reference required by `set_global_event_handler`.

`action.rs` implements the `Screen Switch` action with UUID
`io.github.Iwo24pl.rs-ulanzi-d200.cycle`. Its `key_up` sends `()` on the cycle
channel. `will_appear` is a no-op; `CycleStatusWindowSettings { current }` is a
placeholder kept for settings compatibility and is not used.

The action's unit test verifies that the action UUID matches the manifest
plugin UUID and the manifest's action entry.

## Device identity

`UlanziDevice::generate_id(serial, fallback)`:

- serial present and non-empty → `e9-<sanitized>` where sanitization keeps
  ASCII alphanumerics, `_` and `-`, collapses any other run to a single `-`,
  and trims leading/trailing `-`;
- serial missing/empty or sanitizes to nothing →
  `e9-<16 lowercase hex>` = FNV-1a 64-bit hash of the Debug-formatted platform
  device path.

The namespace `e9` matches `DeviceNamespace` in `manifest.json` and
`DEVICE_NAMESPACE` in `device.rs`.

## System monitor (`system_monitor.rs`)

- CPU and memory: `sysinfo` (`global_cpu_usage`, `used_memory / total_memory`),
  rounded down to whole percent.
- GPU: first try NVML (NVIDIA, optional dependency behind default feature
  `nvidia`, uses `nvml.dll` on Windows). If NVML is unavailable or has no
  device, Linux falls back to scanning `/sys/class/drm/cardN`:
  vendor `0x1002` (AMD) or `0x8086` (Intel) → `device/gpu_busy_percent`.
  Windows non-NVIDIA GPUs and other platforms report 0.

## Diagnostics

- `log` macros go to stderr through `env_logger` at `--log-level`
  (`info`, `debug`, `trace`).
- `tlog!` writes timestamped lines (`HH:MM:SS.mmm`) to
  `<temp>/rs-ulanzi-d200-trace.log`, truncated on each start. On Windows this
  is `%TEMP%\rs-ulanzi-d200-trace.log`. It records startup banner, raw HID
  reports, parsed and duplicate button events, forwarded OpenAction events,
  plugin commands, small-window frames, cycles, and flush begin/done/skip/fail.

## Build, packaging, CI

- `cargo build` / `cargo build --release` (release profile: thin LTO, one codegen
  unit, symbols stripped).
- Optional feature `nvidia` (default) enables NVML GPU load.
- Packaging scripts build the binary and assemble
  `io.github.Iwo24pl.rs-ulanzi-d200.sdPlugin/` containing the binary,
  `manifest.json`, `config.yaml`, and `assets/`, then zip it with that folder
  at the zip root. `pack.ps1` is the Windows equivalent of `pack.sh`;
  release zips are `io.github.Iwo24pl.rs-ulanzi-d200-windows.zip` (from
  `pack.ps1`) and `io.github.Iwo24pl.rs-ulanzi-d200-linux.zip` (from
  `pack.sh`); debug zips are `rs-ulanzi-d200-debug.zip`.
- GitHub Actions (`.github/workflows/build.yml`):
  `check` (fmt check, clippy `-D warnings`, tests on ubuntu), `build-linux`,
  `build-windows`, and a `release` job on `v*` tags that merges both platform
  zips into `io.github.Iwo24pl.rs-ulanzi-d200.zip` and attaches it to the
  GitHub release. OpenDeck selects the executable via `CodePaths` in the
  manifest.
- `.gitlab-ci.yml` is retained from upstream for Linux GitLab pipelines using
  `pack.sh`.
