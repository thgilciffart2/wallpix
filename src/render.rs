use crate::{
    colour::{self, Pixel},
    crop::{self, Crop, Rect, Size},
    decode::Source,
};
use anyhow::{Result, ensure};
use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq, Debug, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Fill,
    Fit,
    Stretch,
    Center,
    Tile,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    pub mode: Mode,
    pub color: String,
    pub use_crops: bool,
    pub crop: Option<Crop>,
    pub rect: Option<Rect>,
    pub center: Option<[f64; 2]>,
    pub zoom: Option<f64>,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            mode: Mode::Fill,
            color: "#000000".into(),
            use_crops: true,
            crop: None,
            rect: None,
            center: None,
            zoom: None,
        }
    }
}
impl Options {
    pub fn explicit(&self) -> Result<Option<Crop>> {
        let mut c = self.crop;
        if self.center.is_some() || self.zoom.is_some() {
            ensure!(c.is_none(), "choose crop or center/zoom");
            c = Some(Crop {
                center: self.center.unwrap_or([0.5; 2]),
                zoom: self.zoom.unwrap_or(1.),
                enabled: true,
            });
        }
        ensure!(self.rect.is_none() || c.is_none(), "choose rect or crop");
        c.map(Crop::check).transpose()
    }
    pub fn background(&self) -> Result<[u8; 3]> {
        parse_color(&self.color)
    }
}

pub fn parse_color(color: &str) -> Result<[u8; 3]> {
    ensure!(
        color.len() == 7
            && color.starts_with('#')
            && color[1..].bytes().all(|b| b.is_ascii_hexdigit()),
        "color must be #RRGGBB"
    );
    let [_, r, g, b] = u32::from_str_radix(&color[1..], 16)?.to_be_bytes();
    Ok([r, g, b])
}

#[cfg(test)]
pub fn solid(size: Size, color: [u8; 3]) -> Result<Vec<u8>> {
    crop::validate(size)?;
    let [w, h] = size;
    let mut out = vec![0u8; w as usize * h as usize * 4];
    fill_bg(&mut out, [color[2], color[1], color[0], 255]);
    Ok(out)
}

#[inline]
fn composite([r, g, b, a]: Pixel, bg: [f32; 3]) -> [u8; 4] {
    if a >= 1.0 - 1e-6 {
        return [colour::encode(b), colour::encode(g), colour::encode(r), 255];
    }
    let inv = 1. - a.clamp(0., 1.);
    [
        colour::encode(b + bg[2] * inv),
        colour::encode(g + bg[1] * inv),
        colour::encode(r + bg[0] * inv),
        255,
    ]
}

fn fill_bg(out: &mut [u8], bg_px: [u8; 4]) {
    let bg_u32 = u32::from_ne_bytes(bg_px);
    if bg_u32 == 0 {
        out.fill(0);
        return;
    }
    out.par_chunks_mut(65536).for_each(|chunk| {
        for p in chunk.as_chunks_mut::<4>().0 {
            *p = bg_px;
        }
    });
}

struct BandScratch {
    resizer: Resizer,
    tile: Vec<Pixel>,
    scaled: Vec<Pixel>,
}
impl BandScratch {
    fn new() -> Self {
        Self {
            resizer: Resizer::new(),
            tile: Vec::new(),
            scaled: Vec::new(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_band(
    src: &Source,
    src_rect: Rect,
    dw: u32,
    dh: u32,
    by0: u32,
    bh: u32,
    out_w: u32,
    dx0: u32,
    bg: [f32; 3],
    parallel_extract: bool,
    scratch: &mut BandScratch,
    out_band: &mut [u8],
) -> Result<()> {
    let [sw, sh] = src.size();
    let [x, y, rw, rh] = src_rect;
    let rw = rw.min(sw as f64 - x);
    let rh = rh.min(sh as f64 - y);
    let band_sy = y + (by0 as f64 / dh as f64) * rh;
    let band_sh = (bh as f64 / dh as f64) * rh;

    // Lanczos3 filter support radius widens proportionally to downscale ratio.
    let halo_x = (3.0 * (rw / dw as f64).max(1.0)).ceil() as u32 + 2;
    let halo_y = (3.0 * (rh / dh as f64).max(1.0)).ceil() as u32 + 2;

    let tx0 = (x.floor() as i64 - halo_x as i64).max(0) as u32;
    let ty0 = (band_sy.floor() as i64 - halo_y as i64).max(0) as u32;
    let tx1 = ((x + rw).ceil() as u32 + halo_x).min(sw);
    let ty1 = ((band_sy + band_sh).ceil() as u32 + halo_y).min(sh);
    let tw = (tx1 - tx0).max(1);
    let th = (ty1 - ty0).max(1);

    src.extract_region_into(tx0, ty0, tw, th, parallel_extract, &mut scratch.tile);
    let input = ImageRef::new(
        tw,
        th,
        bytemuck::cast_slice(&scratch.tile),
        PixelType::F32x4,
    )?;
    scratch.scaled.clear();
    scratch.scaled.resize(dw as usize * bh as usize, [0f32; 4]);
    let mut output = Image::from_slice_u8(
        dw,
        bh,
        bytemuck::cast_slice_mut(&mut scratch.scaled),
        PixelType::F32x4,
    )?;
    let rel_x = (x - tx0 as f64).clamp(0.0, tw as f64);
    let rel_y = (band_sy - ty0 as f64).clamp(0.0, th as f64);
    let rel_w = rw.min(tw as f64 - rel_x);
    let rel_h = band_sh.min(th as f64 - rel_y);
    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
        .use_alpha(false)
        .crop(rel_x, rel_y, rel_w, rel_h);
    scratch.resizer.resize(&input, &mut output, &options)?;

    let out_stride = out_w as usize * 4;
    let x_off = dx0 as usize * 4;
    for (j, row) in scratch.scaled.chunks_exact(dw as usize).enumerate() {
        let dst_row =
            &mut out_band[j * out_stride + x_off..j * out_stride + x_off + dw as usize * 4];
        for (p, &s) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(row) {
            *p = composite(s, bg);
        }
    }
    Ok(())
}

pub fn render(src: &Source, size: Size, opt: &Options, saved: Option<Crop>) -> Result<Vec<u8>> {
    crop::validate(size)?;
    let [w, h] = size;
    let [sw, sh] = src.size();
    let color = opt.background()?;
    let bg = color.map(|v| colour::linear(v as f32 / 255.));
    let explicit = opt.explicit()?;
    let active_crop = explicit.or(saved.filter(|c| opt.use_crops && c.enabled));
    let mode = if active_crop.is_some() || opt.rect.is_some() {
        Mode::Fill
    } else {
        opt.mode
    };
    let full = [0., 0., sw as f64, sh as f64];
    let mut dst_box = [0u32, 0u32, w, h];
    let rect = match mode {
        Mode::Fill => {
            if let Some(r) = opt.rect {
                r
            } else {
                let c = active_crop.unwrap_or_default();
                let (sr, dr) = c.layout(src.size(), size)?;
                dst_box = dr;
                sr
            }
        }
        Mode::Fit => {
            let ratio = (w as f64 / sw as f64).min(h as f64 / sh as f64);
            let dw = (sw as f64 * ratio).round().max(1.) as u32;
            let dh = (sh as f64 * ratio).round().max(1.) as u32;
            dst_box = [(w - dw) / 2, (h - dh) / 2, dw, dh];
            full
        }
        Mode::Center => {
            let dw = sw.min(w);
            let dh = sh.min(h);
            dst_box = [(w - dw) / 2, (h - dh) / 2, dw, dh];
            [
                ((sw - dw) / 2) as f64,
                ((sh - dh) / 2) as f64,
                dw as f64,
                dh as f64,
            ]
        }
        Mode::Stretch | Mode::Tile => full,
    };
    let [x, y, rw, rh] = rect;
    ensure!(
        x >= 0.
            && y >= 0.
            && rw > 0.
            && rh > 0.
            && x + rw <= sw as f64 + 1e-9
            && y + rh <= sh as f64 + 1e-9,
        "rect outside source"
    );
    let [dx0, dy0, dw, dh] = dst_box;

    // Fast identity passthrough for exact-size opaque sRGB images.
    if src.srgb
        && src.size() == size
        && rect == full
        && dst_box == [0, 0, w, h]
        && let Some(bytes) = &src.rgba
        && bytes.as_chunks::<4>().0.iter().all(|p| p[3] == 255)
    {
        let mut data = bytes.clone();
        data.par_chunks_mut(65536).for_each(|chunk| {
            for p in chunk.as_chunks_mut::<4>().0 {
                p.swap(0, 2);
            }
        });
        return Ok(data);
    }

    let bg_px = [color[2], color[1], color[0], 255];
    let mut out = vec![0u8; w as usize * h as usize * 4];
    if mode == Mode::Tile {
        let pixels = src.pixels();
        out.par_chunks_exact_mut(w as usize * 4)
            .enumerate()
            .for_each(|(j, row)| {
                let sy = (j % sh as usize) * sw as usize;
                for (i, p) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    *p = composite(pixels[sy + i % sw as usize], bg);
                }
            });
        return Ok(out);
    }

    if dx0 > 0 || dy0 > 0 || dw < w || dh < h {
        fill_bg(&mut out, bg_px);
    }

    let out_stride = w as usize * 4;
    let active_slice = &mut out[dy0 as usize * out_stride..(dy0 + dh) as usize * out_stride];

    let threads = rayon::current_num_threads();
    let parallel_bands = threads > 1 && dh >= 128 && (dw as usize * dh as usize) >= 120_000;

    if parallel_bands {
        // Use compact 64-row bands and reuse one BandScratch per Rayon thread
        // (immediately dropped when render() returns) to keep peak scratch RAM low
        // and L3 cache hit rate high.
        let rows_per_band = 64usize;
        active_slice
            .par_chunks_mut(rows_per_band * out_stride)
            .enumerate()
            .try_for_each_init(BandScratch::new, |scratch, (idx, band_buf)| {
                let by0 = (idx * rows_per_band) as u32;
                let bh = (band_buf.len() / out_stride) as u32;
                render_band(
                    src, rect, dw, dh, by0, bh, w, dx0, bg, false, scratch, band_buf,
                )
            })?;
    } else if (rw * rh) > 4_000_000.0 && dh >= 64 {
        // Process huge-source thumbnails sequentially in strips so the temporary
        // float tile stays small while still parallelizing linearization per strip.
        let rows_per_band = (dh as usize).div_ceil(4).max(32);
        let mut scratch = BandScratch::new();
        for (idx, band_buf) in active_slice
            .chunks_mut(rows_per_band * out_stride)
            .enumerate()
        {
            let by0 = (idx * rows_per_band) as u32;
            let bh = (band_buf.len() / out_stride) as u32;
            render_band(
                src,
                rect,
                dw,
                dh,
                by0,
                bh,
                w,
                dx0,
                bg,
                true,
                &mut scratch,
                band_buf,
            )?;
        }
    } else {
        let mut scratch = BandScratch::new();
        render_band(
            src,
            rect,
            dw,
            dh,
            0,
            dh,
            w,
            dx0,
            bg,
            true,
            &mut scratch,
            active_slice,
        )?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, RgbaImage};
    fn source(w: u32, h: u32, data: Vec<u8>) -> Source {
        let mut png = std::io::Cursor::new(Vec::new());
        RgbaImage::from_raw(w, h, data)
            .unwrap()
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        crate::decode::decode(png.get_ref(), false).unwrap()
    }
    fn strip() -> Source {
        source(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 255])
    }
    #[test]
    fn identity() {
        let input: Vec<_> = (0..=255).flat_map(|v| [v, 255 - v, v ^ 53, 255]).collect();
        let s = source(16, 16, input.clone());
        let out = render(&s, s.size(), &Options::default(), None).unwrap();
        assert!(s.pixels().len() == 256);
        for (p, v) in input
            .as_chunks::<4>()
            .0
            .iter()
            .zip(out.as_chunks::<4>().0.iter())
        {
            assert_eq!(*v, [p[2], p[1], p[0], 255]);
        }
    }
    #[test]
    fn modes() {
        let s = strip();
        let draw = |mode| {
            render(
                &s,
                [4, 4],
                &Options {
                    mode,
                    ..Default::default()
                },
                None,
            )
            .unwrap()
        };
        let center = draw(Mode::Center);
        assert_eq!(&center[20..28], &[0, 0, 255, 255, 255, 0, 0, 255]);
        assert_eq!(
            center
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[..3] != [0; 3])
                .count(),
            2
        );
        let tile = draw(Mode::Tile);
        assert_eq!(tile, [0, 0, 255, 255, 255, 0, 0, 255].repeat(8));
        let fit = draw(Mode::Fit);
        assert_eq!(&fit[..16], &[0, 0, 0, 255].repeat(4));
        assert_eq!(&fit[48..], &fit[..16]);
        let stretch = draw(Mode::Stretch);
        assert_eq!(&stretch[..16], &stretch[48..]);
        assert_ne!(stretch, fit);
        assert_ne!(draw(Mode::Fill), stretch);
    }
    #[test]
    fn fractional_and_saved() {
        let s = strip();
        let opt = Options::default();
        let blended = render(&s, [1, 1], &opt, None).unwrap();
        assert_eq!(blended, [188, 0, 188, 255]);
        let mut c = Crop {
            center: [0., 0.5],
            ..Crop::default()
        };
        assert_eq!(render(&s, [1, 1], &opt, Some(c)).unwrap(), [0, 0, 255, 255]);
        c.enabled = false;
        assert_eq!(render(&s, [1, 1], &opt, Some(c)).unwrap(), blended);
        let rect = Options {
            rect: Some([1., 0., 1., 1.]),
            ..opt
        };
        assert_eq!(render(&s, [1, 1], &rect, None).unwrap(), [255, 0, 0, 255]);
    }
    #[test]
    fn zoom_out_letterbox() {
        // Portrait 100x200 red image zoomed out to 0.5 in 200x200 -> 100x200 centered with blue bars
        let data = [255u8, 0, 0, 255].repeat(100 * 200);
        let s = source(100, 200, data);
        let opt = Options {
            color: "#0000ff".into(),
            zoom: Some(0.5),
            ..Default::default()
        };
        let out = render(&s, [200, 200], &opt, None).unwrap();
        // Left bar pixel (0, 100) is blue BGRA = [255, 0, 0, 255]
        let left = &out[(100 * 200) * 4..(100 * 200 + 1) * 4];
        assert_eq!(left, &[255, 0, 0, 255]);
        // Center pixel (100, 100) is red BGRA = [0, 0, 255, 255]
        let mid = &out[(100 * 200 + 100) * 4..(100 * 200 + 101) * 4];
        assert_eq!(mid, &[0, 0, 255, 255]);
    }
    #[test]
    fn banded_matches_single_band() {
        let mut data = Vec::with_capacity(800 * 600 * 4);
        for y in 0..600u32 {
            for x in 0..800u32 {
                data.extend_from_slice(&[
                    ((x * 255) / 799) as u8,
                    ((y * 255) / 599) as u8,
                    (((x ^ y) * 3) & 255) as u8,
                    255,
                ]);
            }
        }
        let s = source(800, 600, data);
        let opt = Options::default();
        let multi = render(&s, [640, 360], &opt, None).unwrap();
        let mut single = vec![0u8; 640 * 360 * 4];
        let rect = Crop::default().rect([800, 600], [640, 360]).unwrap();
        let mut scratch = BandScratch::new();
        render_band(
            &s,
            rect,
            640,
            360,
            0,
            360,
            640,
            0,
            [0.0; 3],
            true,
            &mut scratch,
            &mut single,
        )
        .unwrap();
        let max_diff = multi
            .iter()
            .zip(&single)
            .map(|(&a, &b)| a.abs_diff(b))
            .max()
            .unwrap();
        assert!(max_diff <= 1, "max channel diff {max_diff}");
    }
    #[test]
    fn linear_alpha() {
        let src = source(2, 1, vec![255, 0, 0, 255, 0, 255, 0, 0]);
        let opt = Options {
            mode: Mode::Stretch,
            color: "#0000ff".into(),
            ..Default::default()
        };
        assert_eq!(
            render(&src, [1, 1], &opt, None).unwrap(),
            [188, 0, 188, 255]
        );
    }
    #[test]
    fn solid_color_parsing_and_rendering() {
        assert_eq!(parse_color("#000000").unwrap(), [0, 0, 0]);
        assert_eq!(parse_color("#1a2B3c").unwrap(), [0x1a, 0x2b, 0x3c]);
        assert_eq!(parse_color("#FFFFFF").unwrap(), [255, 255, 255]);
        for bad in ["", "#fff", "000000", "#12345g", "#1234567", "red"] {
            assert!(parse_color(bad).is_err(), "expected error for {bad}");
        }
        let frame = solid([3, 2], [0x12, 0x34, 0x56]).unwrap();
        assert_eq!(frame.len(), 3 * 2 * 4);
        assert_eq!(frame, [0x56, 0x34, 0x12, 255].repeat(6));
        assert!(solid([0, 2], [0, 0, 0]).is_err());
    }
}
