# Configuration

The plugin reads a YAML configuration file. The CLI option `-c` / `--config`
selects the path; the default is `config.yaml`.

The `config.yaml` shipped in the repository and packaged in the `.sdPlugin`
folder is:

```yaml
brightness: 100
display_mode: 0 # 0 = status, 1 = clock, 2 = clear
```

## Fields

| Field | Type | Default | Validation | Description |
|-------|------|---------|------------|-------------|
| `brightness` | integer (u8) | `100` | clamped to `<= 100` | Device screen brightness in percent, applied at startup and via OpenDeck's brightness event. |
| `display_mode` | integer (u8) | `0` | `0`, `1`, or `2`; anything else falls back to `0` with a warning | What the wide status tile shows: `0` = PC stats (status), `1` = clock, `2` = clear/blank. Changed at runtime by the **Screen Switch** action and persisted via `save()`. |
| `label_style` | mapping | `{}` | – | Arbitrary JSON/YAML object serialized to JSON and sent to the device as `OutSetLabelStyle` (`0x000b`) at startup. |
| `stats_interval_ms` | integer (u64) | `1000` | clamped to `200..=60000` | How often CPU/memory/GPU usage are sampled. Values below 200 ms are clamped because `tokio::time::interval` panics on a zero period and `sysinfo` needs roughly that much time between CPU refreshes for a meaningful delta. |

Missing fields fall back to their defaults (`#[serde(default)]`).
`filepath` is an internal field, skipped in serialization.

Typed values are parsed leniently before `validate()`: out-of-range integers
are repaired/clamped rather than failing the whole file, a non-mapping
`label_style` logs a warning and becomes `{}`, and an empty or comment-only
YAML document loads as the defaults. Valid sibling fields are preserved.
`validate()` converts brightness to `<= 100`, `display_mode` to `0..=2`
(otherwise status), and `stats_interval_ms` to `200..=60000`.

## Path resolution

`Config::resolve_path` handles relative paths as follows:

1. An absolute path is used as-is.
2. If the path exists next to the current executable (the plugin folder),
   that location is used.
3. Otherwise, if the path does not exist relative to the current working
   directory either, the executable-folder candidate is returned anyway, so
   the first save (e.g. after cycling the display mode) lands next to the
   plugin rather than in an unpredictable working directory chosen by
   OpenDeck on Windows.
4. Otherwise the CWD-relative path is used.

## Load and save behaviour

- `Config::load` resolves the path, reads the file, parses YAML, runs
  `validate()` to clamp/repair values, and records the resolved path in
  `filepath`.
- In plugin mode or standalone `--daemon` mode, a missing or invalid config
  file is not fatal: a warning is logged, defaults are used, and `filepath`
  is still set to the resolved location so later saves succeed. Outside those
  modes a load failure is an error.
- `Config::save` serializes to YAML and writes only when `filepath` is set,
  creating parent directories if needed. The Screen Switch action triggers a
  save after each mode change.

## Display modes and the Screen Switch action

The daemon cycles `display_mode` in the order:

```text
status (0) -> clock (1) -> clear (2) -> status (0)
```

Each cycle:

1. updates `config.display_mode` and saves the config;
2. records the new frame in `last_window` and sends it to all devices
   immediately, then schedules a second send 60 ms later on the event loop
   (the firmware renders one frame behind) without blocking input, keep-alive
   or flushes;
3. the repeat re-sends the same frame so the keep-alive does not interleave an
   older one.

The mode sent to the device is the `mode` field of the small-window payload
(see [protocol.md](protocol.md#small-status-window)).
