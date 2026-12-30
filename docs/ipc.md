# wallpix IPC Protocol

`wallpix daemon` exposes a persistent Unix domain socket speaking newline-delimited JSON (JSON-lines). It is designed for CLI control as well as status bars, launchers, and wallpaper pickers (Waybar, AGS, Quickshell, Rofi, Genoma, custom scripts).

## Transport & Security

- **Socket path**: `$XDG_RUNTIME_DIR/wallpix/$WAYLAND_DISPLAY.sock`
  - Defaults to `wayland-0` when `WAYLAND_DISPLAY` is unset.
  - If `WAYLAND_DISPLAY` contains `/`, the basename is `<blake3-hex(WAYLAND_DISPLAY)>.sock`.
  - A sibling `<name>.lock` file holds an exclusive `flock` to prevent multiple daemons per Wayland display.
- **Permissions**: Runtime directory is `0700` (verified owned by the daemon UID); socket is `0600`.
- **Peer authentication**: Every accepted connection is checked with `SO_PEERCRED`; connections whose peer UID does not match the daemon UID are closed immediately.

## Framing & Envelope

- Each request is a single UTF-8 JSON object terminated by `\n`.
- Maximum request line length is **65,536 bytes** (64 KiB). Oversized lines terminate the connection.
- Each response or pushed event is a single JSON object terminated by `\n`.
- Connections are persistent and support pipelining multiple requests.

### Request envelope

```json
{"op": "<operation>", "id": "<optional any JSON>", ...}
```

- `op` (string, required): Operation name.
- `id` (any JSON value, optional): If present and non-null, echoed verbatim on the corresponding response. Also used as the `target` of `cancel`.

### Response envelope

Success:
```json
{"ok": true, "id": 1, ...}
```

Error:
```json
{"ok": false, "id": 1, "error": "human-readable message"}
```

Asynchronous worker operations (`set`, `prepare`, `prewarm`, `thumb`, `edit_begin`, `edit_render`, `crop_get`, `crop_set`, `crop_delete`) also include:
- `generation` (uint64): Monotonically increasing job sequence number.
- `ms` (float64): Elapsed wall-clock time in milliseconds.

## Shared Types

### Output

```json
{
  "name": "eDP-1",
  "width": 2560,
  "height": 1600,
  "logical": [1707, 1067],
  "scale": 1.5,
  "aspect": "16:10"
}
```

`width` and `height` are physical buffer pixels computed from logical layer-surface size and preferred fractional scale (`wp-fractional-scale-v1`, falling back to integer `wl_output.scale`).

### Crop

```json
{
  "center": [0.5, 0.5],
  "zoom": 1.0,
  "enabled": true
}
```

- `center`: `[cx, cy]`, each in `[0.0, 1.0]`.
- `zoom`: Finite float in `[0.05, 32.0]`. Values `>= 1.0` zoom in over full-bleed cover; values `< 1.0` zoom out (clamped at fit zoom) with remaining margins filled by `color`.
- `enabled`: When `false`, the saved crop is ignored unless overridden explicitly.

### Render Options

Flattened directly into the request object for `set`, `prepare`, `prewarm`, `thumb`, and `edit_render`:

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `mode` | string | `"fill"` | `"fill"`, `"fit"`, `"stretch"`, `"center"`, or `"tile"`. |
| `color` | string | `"#000000"` | Background/letterbox hex colour (`#RRGGBB`). |
| `use_crops` | bool | `true` | Apply saved crop from `crops.json` when no explicit crop or `rect` is given. |
| `crop` | `Crop` \| null | `null` | Explicit crop object. Mutually exclusive with `center`/`zoom` and `rect`. |
| `center` | `[f64, f64]` \| null | `null` | Shorthand for explicit crop center (`zoom` defaults to `1.0`). |
| `zoom` | `f64` \| null | `null` | Shorthand for explicit crop zoom (`center` defaults to `[0.5, 0.5]`). |
| `rect` | `[f64, f64, f64, f64]` \| null | `null` | Explicit source pixel rectangle `[x, y, w, h]`. Mutually exclusive with crop fields. |

When an active crop or `rect` is present, rendering uses `fill` geometry.

### Frame Descriptor

Returned in the `frames` array of render operations:

```json
{
  "output": "eDP-1",
  "width": 2560,
  "height": 1600,
  "cache_hit": true,
  "crop": {"center": [0.5, 0.5], "zoom": 1.2, "enabled": true},
  "preview": "/run/user/1000/wallpix/preview-abc123.bmp"
}
```

### Snapshot (`outputs` + `current`)

Returned by `get`, `subscribe`, `commit`, and state-change events:

```json
{
  "outputs": [ /* Output[] */ ],
  "current": {
    "eDP-1": {
      "path": "/home/user/Pictures/wall.heic",
      "digest": "6f8a...",
      "mode": "fill",
      "color": "#000000",
      "crop": null,
      "rect": null,
      "width": 2560,
      "height": 1600
    }
  }
}
```

Cleared/solid-colour outputs report the active `color` and output dimensions with no image `path` (or `null`/empty `path`).

### Source Info

Returned in `edit_begin`:

```json
{
  "width": 4032,
  "height": 3024,
  "bits": 10,
  "icc": true,
  "nclx": [12, 13],
  "thumbnails": 1,
  "embedded": false,
  "orientation": 1
}
```

---

## Operations Reference

All file `path` parameters must be **absolute paths**. `output` defaults to `"all"` unless specified.

### Query & Events

#### `get`

Return current outputs and active wallpaper state.

Request:
```json
{"op": "get", "id": 1}
```
Response:
```json
{"ok": true, "id": 1, "outputs": [...], "current": {...}}
```

#### `outputs`

List currently configured Wayland outputs.

Request:
```json
{"op": "outputs", "id": 2}
```
Response:
```json
{"ok": true, "id": 2, "outputs": [...]}
```

#### `subscribe`

Register this connection to receive live state-change events. Immediately replies with a current snapshot.

Request:
```json
{"op": "subscribe", "id": 3}
```
Response:
```json
{"ok": true, "id": 3, "outputs": [...], "current": {...}}
```

Subsequent push events on the same connection have the form:
```json
{"event": "changed", "outputs": [...], "current": {...}}
{"event": "outputs", "outputs": [...], "current": {...}}
```

- `"changed"`: Emitted after a wallpaper or solid colour is presented (`set`, `commit`, `clear`, `restore`).
- `"outputs"`: Emitted on monitor hotplug, unplug, resolution change, or scale change.

Use a dedicated connection for `subscribe` so asynchronous events do not interleave with request/reply traffic. The daemon keeps a bounded send queue (128 messages) per subscriber and drops unresponsive subscribers.

---

### Wallpaper Control

#### `set`

Decode/render (or load from cache) an image and immediately present it on matching outputs. Supersedes any older in-flight `set` targeting overlapping outputs. Persists the updated state to `$XDG_STATE_HOME/wallpix/state.json`.

Request:
```json
{
  "op": "set",
  "id": 10,
  "path": "/home/user/Pictures/wall.heic",
  "output": "all",
  "mode": "fill",
  "color": "#000000",
  "use_crops": true
}
```
Response:
```json
{
  "ok": true,
  "id": 10,
  "digest": "6f8a...",
  "frames": [{"output": "eDP-1", "width": 2560, "height": 1600, "cache_hit": true, "crop": null, "preview": null}],
  "generation": 4,
  "ms": 3.4
}
```

#### `clear`

Replace matching outputs with a solid colour (default `"#000000"`) and persist the cleared state.

Request:
```json
{"op": "clear", "id": 11, "output": "all", "color": "#181a20"}
```
Response:
```json
{"ok": true, "id": 11, "outputs": [...], "current": {...}}
```

#### `restore`

Re-apply the last persisted wallpaper state from `$XDG_STATE_HOME/wallpix/state.json` for `output` (default `"all"`).

Request:
```json
{"op": "restore", "id": 12, "output": "all"}
```
Response:
```json
{"ok": true, "id": 12, "outputs": [...], "current": {...}}
```

---

### Two-Phase Staging, Prewarming & Thumbnails

#### `prepare`

Render or load frames for matching outputs without changing the displayed wallpaper, returning a `token` that can later be applied atomically with `commit`.

Fields: `path`, optional `output`, optional `preview` (bool, default `true` — writes a temporary 32-bit top-down BMP preview in `$XDG_RUNTIME_DIR/wallpix/`), plus Render Options.

Request:
```json
{"op": "prepare", "id": 20, "path": "/home/user/Pictures/next.heic", "output": "all", "preview": true}
```
Response:
```json
{
  "ok": true,
  "id": 20,
  "digest": "9c2e...",
  "token": "12345-7",
  "preview": "/run/user/1000/wallpix/preview-xyz.bmp",
  "frames": [{"output": "eDP-1", "width": 2560, "height": 1600, "cache_hit": false, "crop": null, "preview": "/run/user/1000/wallpix/preview-xyz.bmp"}],
  "generation": 7,
  "ms": 48.2
}
```

Staged `prepare` tokens expire after **30 seconds** of inactivity, are replaced if another `prepare` targets overlapping outputs, and are capped at 2 concurrent held tokens (<= 32 MiB fallback heap; 0 heap when file-backed). Temporary preview BMPs are deleted automatically when the token is committed, released, evicted, or expired.

#### `commit`

Present a previously prepared `token` immediately and release its staged resources. Fails with `"outputs changed, prepare again"` if output geometry changed since `prepare`.

Request:
```json
{"op": "commit", "id": 21, "token": "12345-7"}
```
Response:
```json
{"ok": true, "id": 21, "outputs": [...], "current": {...}}
```

#### `prewarm`

Populate the on-disk frame cache (`$XDG_CACHE_HOME/wallpix/v1/frames/`) for matching outputs at background priority (priority 2) without changing the screen or holding a token.

Request:
```json
{"op": "prewarm", "id": 22, "path": "/home/user/Pictures/next.heic", "output": "all"}
```
Response:
```json
{
  "ok": true,
  "id": 22,
  "digest": "9c2e...",
  "frames": [{"output": "eDP-1", "width": 2560, "height": 1600, "cache_hit": false, "crop": null, "preview": null}],
  "generation": 8,
  "ms": 41.0
}
```

#### `thumb`

Render a persistent cached BMP thumbnail in `$XDG_CACHE_HOME/wallpix/v1/thumbs/` at background priority (priority 2). Uses embedded HEIF thumbnails when available.

Fields: `path`, optional `width` (default `320`), optional `height` (default `180`), optional `output` (used for saved-crop lookup), plus Render Options.

Request:
```json
{"op": "thumb", "id": 23, "path": "/home/user/Pictures/wall.heic", "width": 320, "height": 180}
```
Response:
```json
{
  "ok": true,
  "id": 23,
  "digest": "6f8a...",
  "token": "cached-9",
  "preview": "/home/user/.cache/wallpix/v1/thumbs/<key>.bmp",
  "frames": [{"output": "all", "width": 320, "height": 180, "cache_hit": true, "crop": null, "preview": "/home/user/.cache/wallpix/v1/thumbs/<key>.bmp"}],
  "generation": 9,
  "ms": 0.4
}
```

#### `release`

Release a held token (`prepare`, `edit_render`, etc.) early and delete any associated temporary preview files. Safe no-op for `cached-*` tokens returned by `thumb`.

Request:
```json
{"op": "release", "id": 24, "token": "12345-7"}
```
Response:
```json
{"ok": true, "id": 24}
```

#### `cancel`

Best-effort cancellation of queued or running jobs matching `target` (compared against the original request's `id`).

Request:
```json
{"op": "cancel", "id": 25, "target": 23}
```
Response:
```json
{"ok": true, "id": 25, "cancelled": 1}
```

---

### Interactive Crop Editing

#### `edit_begin`

Decode an image once and pin the decoded source in daemon memory for fast repeated crop previews. Only one edit session is pinned at a time (starting a new one drops the previous pin). Idle TTL is **180 seconds**, refreshed on every `edit_render`.

Fields: `path`, optional `preview` (bool, default `false` — when `true`, generates or reuses a cached proxy BMP scaled to at most `width` pixels on the longest edge), optional `width` (proxy max dimension, clamped to `256..=4096`, default `2048`).

Request:
```json
{"op": "edit_begin", "id": 30, "path": "/home/user/Pictures/wall.heic", "preview": true, "width": 2048}
```
Response:
```json
{
  "ok": true,
  "id": 30,
  "digest": "6f8a...",
  "token": "12345-12",
  "source": {"width": 4032, "height": 3024, "bits": 10, "icc": true, "nclx": [12, 13], "thumbnails": 1, "embedded": false, "orientation": 1},
  "proxy": "/home/user/.cache/wallpix/v1/thumbs/<proxy-key>.bmp",
  "proxy_size": [2048, 1536],
  "generation": 12,
  "ms": 62.5
}
```

#### `edit_render`

Render a crop preview directly from a pinned `edit_begin` session without re-decoding or blocking behind the decode gate. Automatically cancels older in-flight `edit_render` jobs for the same edit token.

Fields: `token` (from `edit_begin`), optional `width` (default `960`), optional `height` (default `540`), optional `output`, plus Render Options (`center`, `zoom`, `crop`, `rect`, `color`, etc.).

Request:
```json
{
  "op": "edit_render",
  "id": 31,
  "token": "12345-12",
  "width": 960,
  "height": 600,
  "center": [0.42, 0.50],
  "zoom": 1.35
}
```
Response:
```json
{
  "ok": true,
  "id": 31,
  "digest": "6f8a...",
  "token": "12345-13",
  "preview": "/run/user/1000/wallpix/preview-edit.bmp",
  "frames": [{"output": "all", "width": 960, "height": 600, "cache_hit": false, "crop": {"center": [0.42, 0.50], "zoom": 1.35, "enabled": true}, "preview": "/run/user/1000/wallpix/preview-edit.bmp"}],
  "generation": 13,
  "ms": 6.1
}
```

Up to 4 temporary `edit_render` previews are retained concurrently (oldest evicted first). Call `release` with the returned preview `token` when done displaying it.

#### `edit_cancel`

End an `edit_begin` session, drop its pinned decoded source, and cancel any pending `edit_render` jobs for it.

Request:
```json
{"op": "edit_cancel", "id": 32, "token": "12345-12"}
```
Response:
```json
{"ok": true, "id": 32}
```

---

### Crop Store Management

Persistent crops live in `$XDG_STATE_HOME/wallpix/crops.json` (with automatic fallback to `$XDG_STATE_HOME/genoma/wallpaper_crops.json` if present). Lookups check per-output `(output_name, aspect)` first, then shared `aspect` (`"all"`).

#### `crop_get`

Query stored crops for `path` across `output` (default `"all"`).

Request:
```json
{"op": "crop_get", "id": 40, "path": "/home/user/Pictures/wall.heic", "output": "eDP-1"}
```
Response:
```json
{
  "ok": true,
  "id": 40,
  "digest": "6f8a...",
  "crops": [{"output": "eDP-1", "aspect": "16:10", "crop": {"center": [0.42, 0.50], "zoom": 1.35, "enabled": true}}],
  "generation": 14,
  "ms": 0.9
}
```

#### `crop_set`

Save or update a crop for `path` on `output` (`"all"` writes to the per-aspect map; a specific output name writes to the per-output override map). Accepts `center` + `zoom` or `crop`, plus optional `enabled` (bool, default `true`).

Request:
```json
{
  "op": "crop_set",
  "id": 41,
  "path": "/home/user/Pictures/wall.heic",
  "output": "eDP-1",
  "center": [0.42, 0.50],
  "zoom": 1.35,
  "enabled": true
}
```
Response:
```json
{
  "ok": true,
  "id": 41,
  "digest": "6f8a...",
  "crops": [{"output": "eDP-1", "aspect": "16:10", "crop": {"center": [0.42, 0.50], "zoom": 1.35, "enabled": true}}],
  "generation": 15,
  "ms": 1.2
}
```

#### `crop_delete`

Delete the stored crop entry for `path` on `output` (for an output override, subsequent lookups fall back to the shared aspect entry if one exists).

Request:
```json
{"op": "crop_delete", "id": 42, "path": "/home/user/Pictures/wall.heic", "output": "eDP-1"}
```
Response:
```json
{
  "ok": true,
  "id": 42,
  "digest": "6f8a...",
  "crops": [{"output": "eDP-1", "aspect": "16:10", "crop": null}],
  "generation": 16,
  "ms": 1.1
}
```

---

## Integration Workflows

### 1. Wallpaper Picker with Instant Commit (`prepare` -> `commit` / `release`)

Suitable for Rofi, Quickshell, AGS, Genoma, or custom pickers that preview a selection before applying it:

1. When the user highlights an item, call `prepare` (`"preview": true` if the UI wants a pixel-accurate rendered BMP; `"preview": false` if only staging for Wayland).
2. Display the returned `preview` BMP if needed.
3. On confirm, call `commit` with the `token`. The Wayland surface attaches immediately without re-decoding.
4. On dismiss or selection change without confirming, call `release` with the unused `token` (note: a subsequent `prepare` for the same output also evicts the prior staged token automatically).

### 2. Interactive Crop Editor (`edit_begin` -> `edit_render` -> `crop_set` + `set` -> `edit_cancel`)

Suitable for GUI crop dialogs in Quickshell, AGS, GTK/Qt apps, or Genoma:

1. Open the editor and call `edit_begin` with `"preview": true` (and optional `"width": 2048`).
   - Use the returned `proxy` BMP + `source` dimensions to drive smooth 60/120 Hz local canvas pan/zoom without round-tripping per pointer motion.
   - Or, for exact linear-light Lanczos3 previews while dragging/settling, call `edit_render` with the edit `token`, target aspect `width`/`height`, and updated `center`/`zoom`; release prior preview tokens with `release`.
2. When the user clicks Save:
   - Call `crop_set` with the final `center`/`zoom` (and `output`).
   - Call `set` to apply the new crop live.
3. Always call `edit_cancel` when closing the editor so the pinned decoded source is freed immediately rather than waiting for the 180 s idle timeout.

### 3. Gallery Grids & Status Bars (`thumb`, `prewarm`, `subscribe`, `cancel`)

- **Gallery grids**: Request visible thumbnails with `thumb` (`width`/`height` matching grid cell pixels). If the user scrolls rapidly, send `cancel` with `"target": <id>` for off-screen requests. Because `thumb` and `prewarm` run at priority 2, clicking a wallpaper to `set` preempts thumbnail generation.
- **Status bars (Waybar, AGS, Quickshell)**: Open a dedicated connection, send `{"op": "subscribe"}`, and update widgets from each `changed` / `outputs` line.

### Quick Shell Test

```sh
sock="${XDG_RUNTIME_DIR}/wallpix/${WAYLAND_DISPLAY:-wayland-0}.sock"
printf '{"op":"get","id":1}\n' | socat - "UNIX-CONNECT:${sock}"
```
