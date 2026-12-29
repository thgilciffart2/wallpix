# wallpix

Colour-managed Wayland wallpaper daemon and CLI (`wlr-layer-shell`).

Decodes HEIC/HEIF, JPEG, PNG, and WebP once through `libheif` and Little CMS 2, resamples in linear light with Lanczos3 at physical output resolution (`wp-fractional-scale` + `wp-viewporter`), and caches lossless rendered frames so repeat switches take milliseconds.

## Features

- Single-decode pipeline for HEIC/HEIF (8/10/12/16-bit, orientation, clean aperture, NCLX/ICC), JPEG, PNG, and WebP
- Linear-light floating-point Lanczos3 scaling (`fill`, `fit`, `stretch`, `center`, `tile`) with exact identity fast path
- Per-aspect (`3:2`, `16:9`, etc.) and per-output normalized crop persistence (`$XDG_STATE_HOME/genoma/wallpaper_crops.json`)
- Lossless BLAKE3-keyed frame and thumbnail cache (`$XDG_CACHE_HOME/wallpix/v1/`) with LRU pruning
- Persistent Unix JSON-lines IPC (`$XDG_RUNTIME_DIR/wallpix/$WAYLAND_DISPLAY.sock`) with prepare/commit tokens and live edit sessions

## Usage

Start the daemon once in your Wayland compositor config:

```sh
wallpix daemon
```

Common commands:

```sh
wallpix set /path/to/wallpaper.heic
wallpix set /path/to/wallpaper.heic --mode fill --output eDP-1
wallpix crop /path/to/wallpaper.heic --center 0.45,0.52 --zoom 1.3
wallpix prewarm /path/to/wallpaper.heic
wallpix outputs --json
wallpix get --json
wallpix cache stats
wallpix cache prune
wallpix doctor
```

## Build

Requires `wayland`, `libheif` (with HEVC decoder such as `libde265`), and `lcms2`.

```sh
cargo build --release --locked
cargo test --release --locked
```

## License

MIT
