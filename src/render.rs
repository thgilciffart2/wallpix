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

#[derive(Clone, Debug, Serialize, Deserialize)]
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
        ensure!(
            self.color.len() == 7
                && self.color.starts_with('#')
                && self.color[1..].bytes().all(|b| b.is_ascii_hexdigit()),
            "color must be #RRGGBB"
        );
        let [_, r, g, b] = u32::from_str_radix(&self.color[1..], 16)?.to_be_bytes();
        Ok([r, g, b])
    }
}

fn composite([r, g, b, a]: Pixel, bg: [f32; 3]) -> [u8; 4] {
    let inv = 1. - a.clamp(0., 1.);
    [
        colour::encode(b + bg[2] * inv),
        colour::encode(g + bg[1] * inv),
        colour::encode(r + bg[0] * inv),
        255,
    ]
}

pub fn render(src: &Source, size: Size, opt: &Options, saved: Option<Crop>) -> Result<Vec<u8>> {
    crop::validate(size)?;
    let [w, h] = size;
    let [sw, sh] = src.size();
    let color = opt.background()?;
    let bg = color.map(|v| colour::linear(v as f32 / 255.));
    let explicit = opt.explicit()?;
    let mode = if explicit.is_some() || opt.rect.is_some() {
        Mode::Fill
    } else {
        opt.mode
    };
    let full = [0., 0., sw as f64, sh as f64];
    let mut dst = size;
    let rect = match mode {
        Mode::Fill => {
            let c = explicit
                .or(saved.filter(|c| opt.use_crops && c.enabled))
                .unwrap_or_default();
            opt.rect.unwrap_or(c.rect(src.size(), size)?)
        }
        Mode::Fit => {
            let ratio = (w as f64 / sw as f64).min(h as f64 / sh as f64);
            dst = [
                (sw as f64 * ratio).round().max(1.) as u32,
                (sh as f64 * ratio).round().max(1.) as u32,
            ];
            full
        }
        Mode::Center => {
            dst = [sw.min(w), sh.min(h)];
            [
                ((sw - dst[0]) / 2) as f64,
                ((sh - dst[1]) / 2) as f64,
                dst[0] as f64,
                dst[1] as f64,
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
    if src.size() == size
        && rect == full
        && let Some(bytes) = &src.rgba
        && bytes.as_chunks::<4>().0.iter().all(|p| p[3] == 255)
    {
        let mut data = bytes.clone();
        for p in data.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
        }
        return Ok(data);
    }
    let [dw, dh] = dst;
    let mut out = [color[2], color[1], color[0], 255].repeat(w as usize * h as usize);
    let pixels = src.pixels();
    if mode == Mode::Tile {
        for (j, row) in out.chunks_exact_mut(w as usize * 4).enumerate() {
            for (i, p) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                p.copy_from_slice(&composite(
                    pixels[(j % sh as usize) * sw as usize + i % sw as usize],
                    bg,
                ));
            }
        }
        return Ok(out);
    }
    let input = ImageRef::new(sw, sh, bytemuck::cast_slice(pixels), PixelType::F32x4)?;
    let mut scaled = vec![[0f32; 4]; dw as usize * dh as usize];
    let mut output = Image::from_slice_u8(
        dw,
        dh,
        bytemuck::cast_slice_mut(&mut scaled),
        PixelType::F32x4,
    )?;
    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
        .use_alpha(false)
        .crop(x, y, rw.min(sw as f64 - x), rh.min(sh as f64 - y));
    Resizer::new().resize(&input, &mut output, &options)?;
    for (j, row) in scaled.chunks_exact(dw as usize).enumerate() {
        let start = ((j + ((h - dh) / 2) as usize) * w as usize + ((w - dw) / 2) as usize) * 4;
        for (p, &s) in out[start..].as_chunks_mut::<4>().0.iter_mut().zip(row) {
            p.copy_from_slice(&composite(s, bg));
        }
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
}
