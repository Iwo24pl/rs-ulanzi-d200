# Fork releases (Iwo24pl/rs-ulanzi-d200)

## 0.4.0
* HID reliability: every output report write is now bounded by a 5 s timeout, so a stalled device can no longer freeze startup, keep-alive, brightness changes, flushes or shutdown. Startup installs SIGINT/SIGTERM/Ctrl-C handling before device setup (and no longer treats a failed Ctrl-C registration as a shutdown request).
* Failed flushes still attempt every device instead of skipping the rest, and a pending 500 ms retry is no longer shortened by later plugin commands; flushes are no longer cancelled mid-write by a whole-pass timeout.
* Disconnected devices are handled: a reader task error/EOF removes the device from the active set, clears its button state, emits a disconnect event and unregisters it from OpenDeck. Button dedup is now per device and button, orphan releases without a prior press are dropped, and outbound key events never block the HID loop if OpenDeck stalls.
* Plugin mode exits nonzero when the `openaction` runtime fails instead of appearing to shut down cleanly.
* Icon staging no longer loses updates staged while a flush transfer is in flight (per-button revisions), and page switches no longer re-decode unchanged images (source fingerprint pre-check).
* Small-window fixes: the startup frame is recorded in `last_window` (no immediate duplicate), failed keep-alive writes are retried on the next tick, the startup full layout counts toward the flush rate limit, and cycling the display mode no longer blocks the event loop for 60 ms.
* Config parsing is lenient: out-of-range `brightness`/`display_mode`/`stats_interval_ms` values, a non-mapping `label_style`, and empty/comment-only YAML files no longer discard valid fields (values are clamped/repaired on load). `stats_interval_ms` minimum raised to 200 ms to match `sysinfo`'s CPU refresh interval, and the first CPU sample is no longer stale.
* Trace log retries opening in append mode after a transient startup failure; `swprobe` only sends the Windows `0x00` report-ID prefix on Windows; `pack.sh` error messages fixed.

## 0.3.0
* **Breaking:** the plugin id is now `io.github.Iwo24pl.rs-ulanzi-d200` (was `com.iwo24pl.rs-ulanzi-d200`). This covers the manifest `PluginUUID`, the action UUID (`… .cycle`), the `.sdPlugin` folder, the release zip and the icon asset.
* OpenDeck treats the renamed plugin as a new plugin: after installing the update, remove the old `com.iwo24pl.rs-ulanzi-d200` entry and re-add the Screen Switch action. The binary name, device namespace (`e9`) and configuration format are unchanged.

## 0.2.0
* Icon updates now use the device's native incremental protocol: the full layout is sent once per connect (`0x0001`), then only the buttons that changed are pushed (`0x000d`). A page switch no longer re-uploads all 14 icons, and the flush throttle dropped from 500 ms to 150 ms.
* Removed the random padding, `sentinel.txt`, shuffled order and 1000-retry byte-offset workaround. The device accepts the clean configuration ZIP used by the official app (`Images/` + `manifest.json`).
* Icon decoding/resizing/PNG encoding and ZIP building now run off the async runtime, so the clock and key presses stay responsive during uploads.
* The wide button now writes the same icon to both of its grid cells (`3_2` and `4_2`), matching the official app; OpenDeck's 15th grid cell no longer logs an error on every page change.
* Changes are tracked per device and per button: an unchanged image, a clear of an already-empty cell or a command for an unknown device no longer triggers a redraw.
* Crash fix: `stats_interval_ms: 0` no longer panics at startup. Config values are validated/clamped on load (stats interval 100 ms–60 s, brightness ≤ 100, display mode 0–2), and a config that failed to load can now be saved again.
* Device IDs no longer contain `Debug`-formatted platform paths (quotes/backslashes) when the serial number is unavailable; such paths are hashed instead.
* Fixed `pack.ps1` failing on a second run, the `-info` fallback (`{}` could never deserialize), and stale README release instructions.
* CI now runs `cargo fmt --check`, `cargo clippy -D warnings` and `cargo test` before building a release.
* Dropped unused direct dependencies (`rand`, `byteorder`, `url`, `tokio-tungstenite`).

## 0.1.2
* Single merged release package: Windows (`.exe`) and Linux (binary) builds shipped in one zip, selected per platform via the manifest `CodePaths`
* Flush timeout raised 2s → 15s and pending images are retried instead of dropped — fixes blank button grid after startup and page switches that only appeared after a key press on slower (Linux hidraw) links
* Fixed "half page" icons on page changes: raised `min_flush_interval` 20ms → 500ms so the device has time to fully apply one icon ZIP before the next flush begins. OpenDeck bursts `SetImage` commands faster than the D200 firmware can write icons to flash; flushes arriving while a previous transfer was still being applied caused mixed old/new icon state. Pressing a button worked because it triggered a fresh re-send when the device was idle.

## 0.1.0
* Official 7-field small-window payload (`mode|cpu|mem|time|gpu|24H|`) — fixes the clock text rendering too high on the wide screen
* Skip the icon ZIP upload when no image changed — no full display redraw on every button press (device is much smoother now)
* Re-send the mode-change frame immediately after cycling — shortens the flash of the previous display when switching modes
* Suppress duplicate button press/release HID reports (phantom re-triggers)
* Always-on diagnostic trace: `%TEMP%\rs-ulanzi-d200-trace.log` (every raw report, forwarded key, action and outgoing frame)
* Startup small-window frame now carries the real time instead of empty data
* New `hidcap` (raw HID capture) and `swprobe` (small-window payload probe) examples

## 0.0.4
* OpenAction manifest spec alignment: `Version` key (replaces `MinimumVersion`), `CodePaths` platform triples, `Category`

## 0.0.3
* Plugin ID `com.iwo24pl.rs-ulanzi-d200`, binary `rs-ulanzi-d200`
* GitHub Actions builds for Windows and Linux, attached to releases automatically

## 0.0.2
* Send status-display frames only when content changes (fixes flicker)
* Renamed to `com.iwo24pl.rs-d200-windows` / `Ulanzi D200 Windows` (superseded by 0.0.3 naming)

## 0.0.1
* Initial Windows port: Win32 HID Report-ID prefix, `CodePathWin`, `pack.ps1`
* Re-register device on `plugin_ready` (fixes "no device connected" race)
* Config resolution relative to executable; Linux-only sysfs gating

# 0.6.5
* Saving status window state from previous sessions #14
* Remove remaining code from stand alone daemon
* Cleaning config.yaml
* Stability/Security updates on rust and libraries

# 0.6.4
* Change reverse domain to com.glmagalhaes.ulanzi.d200, added the supported device that was missing
* This name will be final for automatic updates in the future
* Launched on OpenDeck's OpenAction Marketplace #10

# 0.6.3
* Support for GPU load in status window #8
* Better organization in code
* Change in plugin namming, internal and external #11

# 0.6.2
 * Mapped all the possible screens that the status window has
 * Added an action to witch cycle what's shown on status window

# 0.6.1
 * Improved algorithm circumventing the hardware bug adding a lot more entropy
 * Removed blinking caused by the device recieving too many packets too fast
 * Reduced the number of packages sent to the device

# 0.6.0
 * Improved on how to circumvent the hardware bug
 * Added an icon to the packaged version of the plug-in
 * Updated info to show that It also works with Ulanzi D200(H)
 * Added a shell script to package the plug-in correctly

# 0.5.0
 * Circumvented a known bug in the hardware crash depending on the values in certain zip positions
 * Reduced racing conditions when sending data to device