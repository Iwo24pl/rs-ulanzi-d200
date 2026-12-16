# Device protocol

Reference for the HID wire protocol used by the Ulanzi D200 / D200H as
implemented in `src/device.rs`. All facts here are derived from the source and
the in-repo tests; undocumented device behaviour (firmware quirks) is marked as
such.

## Identification

| Property | Value |
|----------|-------|
| Vendor ID | `0x2207` |
| Product ID | `0x0019` |
| HID usage page | `0x000c` |
| Contents of button report | up to 14 buttons, indices `0..=13` |
| Icon grid | 5 columns × 3 rows = 15 cells; the wide button covers cells `3_2` and `4_2` |
| Icon size sent to device | 196 × 196 PNG |

The D200H exposes the same HID interface (plus additional Genesys Logic USB
hubs that the driver ignores).

## Packet framing

All host → device packets are exactly **1024 bytes**:

```text
offset  size  field
0       2     header = 7c 7c
2       2     command id, big-endian u16
4       4     total payload length, little-endian u32
8       ...   payload...
...           zero padding to 1024 bytes
```

- `MAX_COMMAND_PAYLOAD` = `PACKET_SIZE - 8` = **1016 bytes**.
- Single commands (`send_command`) reject payloads longer than 1016 bytes.
- Multi-packet transfers (`send_file`) split the data as follows:
  - Packet 0: header with `total_length = data.len()` and the first
    `min(len, 1016)` bytes of data.
  - Packets 1..N: raw 1024-byte continuation chunks of the remaining data,
    zero-padded at the end. Continuation packets carry **no header**.
  - A single 1024-byte packet is sent if the data fits within 1016 bytes.
- **Windows**: `async-hid` does not add the HID Report-ID byte on write, so
  every packet is prefixed with `0x00` (the D200 uses Report-ID 0) making each
  output report 1025 bytes. `async-hid` strips the report ID on read. Linux
  hidraw writes need no prefix.
- The writer mutex is held for the whole multi-packet transfer so no command
  can interleave with continuation chunks.

## Command IDs (`CommandProtocol`)

| Value | Variant | Direction | Payload |
|-------|---------|-----------|---------|
| `0x0001` | `OutSetButtons` | host → device | Full layout ZIP (see [Icon ZIP format](#icon-zip-format)) |
| `0x0006` | `OutSetSmallWindowData` | host → device | ASCII status frame (see [Small status window](#small-status-window)) |
| `0x000a` | `OutSetBrightness` | host → device | ASCII decimal integer, clamped to `0..=100`, e.g. `100` |
| `0x000b` | `OutSetLabelStyle` | host → device | JSON serialization of `config.label_style` |
| `0x000d` | `OutSetButtonIcon` | host → device | ZIP with one grid key (incremental icon update) |
| `0x0101` | `InButton` | device → host | Button event report |
| `0x0102` | `InButton2` | device → host | Button event report (second form) |

### Small status window

`OutSetSmallWindowData` payload format (7 fields, pipe-separated):

```text
mode|cpu|mem|HH:MM:SS|gpu|24H|
```

- `mode`: `0` = PC stats (status), `1` = clock, `2` = clear/blank.
- `cpu`, `mem`, `gpu`: integer percentages `0..=100`.
- time: local 24-hour time `HH:MM:SS`.
- The trailing literal `|24H|` is required: without it the firmware renders
  the clock slightly too high on the wide tile.

The full frame is sent on startup, on every mode cycle, and by a 100 ms
keep-alive tick that skips frames identical to the last one sent (redundant
frames cause visible flicker).

### Button input reports

Device → host input reports are accepted by `UlanziDevice::parse_report` when:

- report length `>= 12`;
- bytes 0–1 are `7c 7c`;
- bytes 2–3 (big-endian u16) are `0x0101` or `0x0102`;
- byte 9 (button index) is `< 14`.

Fields used:

| Byte | Meaning |
|------|---------|
| 2–3 | command (`0x0101` / `0x0102`), BE |
| 8 | state byte (carried on `ButtonEvent.state`, not used for logic) |
| 9 | button index `0..=13` |
| 11 | `0x01` = pressed, anything else = released |

`ButtonEvent` carries `index`, `pressed`, and `state`. The daemon suppresses
consecutive duplicate edges (same `pressed` value twice in a row for a button)
and forwards alternating edges to OpenDeck as `key_down` / `key_up` with the
physical index as the key index. There are no separate key identifiers for the
wide button: it is index 13 and spans OpenDeck grid positions 13 and 14.

## Icon ZIP format

`build_zip` produces a clean archive in the device's native configuration
format (identical in structure to what the official Ulanzi app sends; no
padding, sentinel files, or shuffled entries):

```text
Images/                      (directory entry)
Images/<uuid>.png            (one per button that has an image, deflate)
manifest.json
```

- Each `<uuid>` is a UUID v7 generated when the image for a button is staged
  (it changes whenever the staged PNG bytes change).
- `manifest.json` is a JSON object keyed by grid coordinates `"<col>_<row>"`,
  `col` 0–4, `row` 0–2. For a physical button index `i` (other than the wide
  button) the key is `"{i % 5}_{i / 5}"`; index 13 maps to both `"3_2"` and
  `"4_2"` with the same icon.
- Each value has the shape:

```json
{
  "State": 0,
  "ViewParam": [
    { "Text": "", "Icon": "Images/<uuid>.png" }
  ]
}
```

  A cleared button uses `"Icon": ""` with no PNG file.

### Full layout vs. incremental updates

- **Full layout** (`OutSetButtons`, `0x0001`): sent on the first flush after
  connect (after `clear_all_images`, or when `synced` is false). Contains all
  15 grid keys: `Images/` directory, any icons currently staged, and a
  `manifest.json` with all 15 keys (missing buttons have empty `Icon`).
  Cleared and marked synced only after a successful write.
- **Incremental** (`OutSetButtonIcon`, `0x000d`): after the layout is synced,
  each dirty button index produces a one-entry ZIP (the key or keys for that
  button, with its current icon or empty `Icon` to clear). Dirty markers are
  removed individually only after that button's transfer succeeds.

This matches the official app's behaviour: the layout is uploaded once, then
page changes only push changed buttons. The wide button's two grid cells
always reference the same icon so the firmware composes the wide tile
correctly.

## Image processing

`set_button_image(index, source)` accepts:

- a `data:` URL containing a base64-encoded image (decoded with `data-url`), or
- a filesystem path to an image file (decoded with the `image` crate, JPEG
  feature enabled).

Processing (on a blocking thread):

0. Before decoding, a cheap source fingerprint (FNV-1a of the data URL, or
   path + size + mtime for files) is compared with the last staged source for
   that index; identical page-switch resends skip decode/resize/encode.
1. Decode the source image.
2. Resize into a 196 × 196 square, preserving aspect ratio (Triangle filter;
   scale clamped to at least 1 px per axis). Padding is transparent if the
   source has an alpha channel, otherwise opaque black.
3. Encode as PNG.
4. Compare with the PNG currently staged for that index; if identical, nothing
   changes. If different, store the new PNG with a fresh UUID v7 and mark the
   index dirty.

## Timing and firmware notes

These behaviours are encoded in `src/daemon.rs` and the changelog:

- The firmware needs time to apply an icon ZIP before the next transfer;
  incremental flush spacing is 150 ms (`MIN_FLUSH_INTERVAL`) and bursts of
  plugin commands are debounced for 50 ms. (Upstream needed a 500 ms interval
  with full re-uploads; this fork reduced it once only changed buttons are
  transferred.)
- If an icon transfer fails or times out (each HID output report write is
  bounded at 5 s; there is no whole-flush cancellation that could interrupt a
  write), the dirty markers survive and the flush is retried 500 ms later.
  Later plugin commands never shorten that retry deadline.
- A repaint can overwrite the small status window, so after a flush that
  transferred data the next keep-alive frame is forced within 100 ms.
- The small window renders one frame behind: after a mode cycle the frame is
  sent, then re-sent 60 ms later, so the new mode appears immediately instead
  of flashing the previous mode until the next keep-alive.
- Redundant small-window frames make the display flicker; identical frames are
  never sent twice in a row by the keep-alive.

## Diagnostic examples

- `cargo run --example hidcap -- [seconds]` – opens the device read-only and
  logs every input report (hex plus decoded button fields) to
  `<temp>/hidcap.log`.
- `cargo run --example swprobe -- [seconds-per-variant]` – writes five
  small-window payload variants (`5-field` vs `7-field +24H`, `HH:MM:SS` vs
  `HH:MM`, optional weekday suffix) one after another and logs them to
  `<temp>/swprobe.log`, to visually compare rendering on the device. It
  prefixes the `0x00` Windows report-ID byte only on Windows, matching
  `UlanziDevice::output_report`.

Both examples require a physical device and are for manual diagnosis, not CI.
