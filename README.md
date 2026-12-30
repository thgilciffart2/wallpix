# wallpix

Colour-managed Wayland wallpaper daemon and CLI (`wlr-layer-shell`).

`wallpix` decodes HEIC/HEIF, AVIF, JPEG, PNG, and WebP once, converts pixels to linear light through Little CMS 2, resamples with Lanczos3 at exact physical output resolution (`wp-fractional-scale-v1` + `wp-viewporter`), and presents verified on-disk cache frames directly over file-backed `wl_shm`.

- **Formats**: HEIC/HEIF (8/10/12/16-bit, orientation, clean aperture, NCLX/ICC), AVIF (via `libheif`), JPEG, PNG, WebP.
- **Compositors**: Any Wayland compositor implementing `wlr-layer-shell` (Sway, Hyprland, Niri, River, MangoWM, Wayfire, etc.).
- **Memory & latency**: Zero-copy file-backed `wl_shm` buffers (~12 MB idle RSS) and BLAKE3-keyed lossless frame caching for millisecond warm switches.
- **State & crops**: Persists per-output wallpaper state (`--restore`) and normalized per-aspect/per-output crops.
- **Scriptable IPC**: Persistent Unix JSON-lines socket for bars, launchers, and wallpaper pickers (see [docs/ipc.md](docs/ipc.md)).

## Quick Start

Start the daemon once per Wayland session with `--restore` to automatically re-apply the last saved wallpaper state:

**Hyprland** (`hyprland.conf`):
```ini
exec-once = wallpix daemon --restore
```

**Sway** (`config`):
```sway
exec wallpix daemon --restore
```

**Niri** (`config.kdl`):
```kdl
spawn-at-startup "wallpix" "daemon" "--restore"
```

**River** (`init`):
```sh
riverctl spawn "wallpix daemon --restore"
```

**MangoWM** (`config.conf`):
```ini
exec-once=wallpix daemon --restore
```

**systemd user service**:

Install [`packaging/systemd/wallpix.service`](packaging/systemd/wallpix.service) to `~/.config/systemd/user/wallpix.service` (or `/usr/lib/systemd/user/wallpix.service`) and enable it:

```sh
systemctl --user enable --now wallpix.service
```

## CLI Usage

### Set, Random, Colour, Clear, Restore

```sh
# Set a wallpaper on all outputs (default mode: fill)
wallpix set ~/Pictures/wall.heic

# Target a specific output and scaling mode (fill | fit | stretch | center | tile)
wallpix set ~/Pictures/wall.avif --output eDP-1 --mode fit --color '#101218'

# One-off crop override (ignore or override saved crops)
wallpix set ~/Pictures/wall.heic --center 0.45,0.52 --zoom 1.3
wallpix set ~/Pictures/wall.heic --crop 0.45,0.52,1.3
wallpix set ~/Pictures/wall.heic --rect 200,100,2560,1440
wallpix set ~/Pictures/wall.heic --use-crops false

# Pick a random supported image from a directory
wallpix random ~/Pictures/Wallpapers --recursive
wallpix random ~/Pictures/Wallpapers --output DP-1 --mode fill

# Set a solid colour or clear to black (or a custom #RRGGBB)
wallpix color '#181a20'
wallpix clear --output DP-1 --color '#000000'

# Re-apply saved wallpaper state from state.json
wallpix restore
wallpix restore --output eDP-1
```

### Persistent Crops

Crops are keyed by image BLAKE3 digest and stored per aspect ratio (for `--output all`) or per output name + aspect ratio. Zoom `< 1.0` zooms out down to fit with background bars filled by `--color`.

```sh
# Save a normalized crop (center in [0, 1], zoom in [0.05, 32])
wallpix crop ~/Pictures/wall.heic --center 0.42,0.50 --zoom 1.25
wallpix crop ~/Pictures/wall.heic --output DP-1 --center 0.50,0.35 --zoom 1.4

# Read saved crop
wallpix crop ~/Pictures/wall.heic --json

# Disable crop for this output/aspect, or delete the entry
wallpix crop ~/Pictures/wall.heic --output DP-1 --reset
wallpix crop ~/Pictures/wall.heic --output DP-1 --delete
```

### Two-Phase Switch & Prewarm

```sh
# Decode/render ahead of time into cache without changing the screen
wallpix prewarm ~/Pictures/next.heic

# Stage a frame and commit it atomically
token=$(wallpix prepare ~/Pictures/next.heic)
wallpix commit "$token"
```

### Inspection, Offline Render, Cache, Completions & Doctor

```sh
# Query daemon state and connected outputs (add --json for compact output)
wallpix get --json
wallpix outputs --json

# Inspect image dimensions, bit depth, ICC/NCLX colour tags, orientation, digest
wallpix inspect ~/Pictures/wall.heic --json

# Render offline to .bmp, .png, or .webp without a running daemon
wallpix render ~/Pictures/wall.heic --out /tmp/preview.png --width 2560 --height 1440

# Inspect or LRU-prune the frame/thumbnail cache
wallpix cache stats --json
wallpix cache prune --json

# Generate shell completions (bash | zsh | fish)
wallpix completions bash > ~/.local/share/bash-completion/completions/wallpix
wallpix completions zsh  > ~/.local/share/zsh/site-functions/_wallpix
wallpix completions fish > ~/.config/fish/completions/wallpix.fish

# Verify libheif, Little CMS, daemon connection, and active outputs
wallpix doctor
wallpix doctor --json
```

## Paths

| Purpose | Path |
| --- | --- |
| IPC socket | `$XDG_RUNTIME_DIR/wallpix/$WAYLAND_DISPLAY.sock` (`0600`, `SO_PEERCRED` UID check; BLAKE3-hashed if `WAYLAND_DISPLAY` contains `/`) |
| Saved wallpaper state | `$XDG_STATE_HOME/wallpix/state.json` |
| Persistent crops | `$XDG_STATE_HOME/wallpix/crops.json` (auto-falls back to legacy `$XDG_STATE_HOME/genoma/wallpaper_crops.json` if present) |
| Frame & thumbnail cache | `$XDG_CACHE_HOME/wallpix/v1/{frames,thumbs}/` (1 GiB frames / 128 MiB thumbs LRU) |

If `XDG_STATE_HOME` or `XDG_CACHE_HOME` is unset, standard `~/.local/state` and `~/.cache` defaults apply.

## Architecture & IPC

1. **Single decode**: Images are identified by BLAKE3 digest (cached via device/inode/size/mtime stat) and decoded once (`libheif` for HEIC/HEIF/AVIF with `irot`/`imir`/`clap` applied; `image` + EXIF orientation for JPEG/PNG/WebP).
2. **Colour management**: Embedded ICC profiles take precedence over NCLX tags. 8-bit matrix-shaper profiles (sRGB, Display P3, AdobeRGB, Rec.2020, Gray) use an additive 3x256 LUT verified against Little CMS 2; high-bit-depth (10/12/16-bit) and 3D-CLUT profiles convert via Little CMS 2 in linear floating-point RGBA.
3. **Linear-light resampling**: Banded multi-threaded Lanczos3 resampling operates in linear premultiplied light, with an exact passthrough fast path for native-resolution opaque sRGB images.
4. **Zero-copy presentation**: Rendered XRGB8888 frames are written atomically with a 32-byte BLAKE3 integrity header. On warm hits, the verified file descriptor is passed straight to `wl_shm` without allocating a frame buffer on the daemon heap (falling back to streaming `memfd` on read-only mounts).
5. **Scheduling**: Interactive requests (`set`, `edit_render`, `crop_*`, `prepare`, `edit_begin`) run ahead of background `thumb`/`prewarm` work, while a decode gate serializes cold multi-megapixel decodes to keep peak memory bounded.

For building pickers, bars, or shell integrations on top of the Unix socket, see [docs/ipc.md](docs/ipc.md).

## Dependencies & Build

### Runtime dependencies

- `wayland`
- `libheif` (with an HEVC decoder such as `libde265` or FFmpeg for HEIC, and `dav1d` or `libaom` for AVIF)
- `lcms2`

### Build from source

Requires Rust (edition 2024) and `pkgconf`:

```sh
cargo build --release --locked
cargo test --release --locked
install -Dm755 target/release/wallpix /usr/local/bin/wallpix
```

### Arch Linux

A standalone `PKGBUILD` is provided at [`packaging/arch/PKGBUILD`](packaging/arch/PKGBUILD).

## License

[MIT](LICENSE)
