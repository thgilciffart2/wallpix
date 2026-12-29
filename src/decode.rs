use crate::{
    colour::{self, Pixel},
    crop::{Size, validate},
};
use anyhow::{Context, Result, ensure};
use image::{DynamicImage, ImageDecoder, ImageReader, metadata::Orientation};
use libheif_rs::{ColorSpace, DecodingOptions, HeifContext, LibHeif, RgbChroma};
use serde::Serialize;
use std::{io::Cursor, sync::OnceLock};

#[derive(Serialize)]
pub struct Info {
    pub width: u32,
    pub height: u32,
    pub bits: u8,
    pub icc: bool,
    pub nclx: Option<(u16, u16)>,
    pub thumbnails: usize,
    pub embedded: bool,
    pub orientation: u8,
}
pub struct Source {
    pub info: Info,
    pub rgba: Option<Vec<u8>>,
    pixels: OnceLock<Vec<Pixel>>,
}
impl Source {
    pub fn size(&self) -> Size {
        [self.info.width, self.info.height]
    }
    pub fn pixels(&self) -> &[Pixel] {
        self.pixels.get_or_init(|| {
            self.rgba
                .as_ref()
                .unwrap()
                .as_chunks::<4>()
                .0
                .iter()
                .map(colour::srgb8)
                .collect()
        })
    }
    fn new(info: Info, icc: Option<Vec<u8>>, image: DynamicImage, premult: bool) -> Result<Self> {
        let tags = info.nclx.unwrap_or((2, 2));
        if info.bits <= 8 && icc.is_none() && colour::is_srgb(tags) && !premult {
            return Ok(Self {
                info,
                rgba: Some(image.into_rgba8().into_raw()),
                pixels: OnceLock::new(),
            });
        }
        let samples = image.into_rgba32f().into_raw();
        let mut pixels: Vec<Pixel> = bytemuck::allocation::try_cast_vec(samples)
            .unwrap_or_else(|(_, v)| bytemuck::cast_slice(&v).to_vec());
        if premult {
            for p in &mut pixels {
                let a = p[3];
                if a > 0. {
                    for v in &mut p[..3] {
                        *v /= a;
                    }
                }
            }
        }
        colour::convert(&mut pixels, icc.as_deref(), tags)?;
        Ok(Self {
            info,
            rgba: None,
            pixels: OnceLock::from(pixels),
        })
    }
}

pub fn decode(data: &[u8], thumb: bool) -> Result<Source> {
    if data.get(4..8) == Some(b"ftyp") {
        return heif(data, thumb);
    }
    let mut decoder = ImageReader::new(Cursor::new(data))
        .with_guessed_format()?
        .into_decoder()?;
    let (w, h) = decoder.dimensions();
    validate([w, h])?;
    let icc = decoder.icc_profile()?;
    let orientation = decoder
        .exif_metadata()?
        .and_then(|mut bytes| {
            if bytes.starts_with(b"Exif\0\0") {
                bytes.drain(..6);
            }
            let exif = exif::Reader::new().read_raw(bytes).ok()?;
            exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?
                .value
                .get_uint(0)
        })
        .unwrap_or(1) as u8;
    let mut image = DynamicImage::from_decoder(decoder)?;
    if let Some(transform) = Orientation::from_exif(orientation) {
        image.apply_orientation(transform);
    }
    let bits = (image.color().bits_per_pixel() / image.color().channel_count() as u16) as u8;
    Source::new(
        Info {
            width: image.width(),
            height: image.height(),
            bits,
            icc: icc.is_some(),
            orientation,
            nclx: None,
            thumbnails: 0,
            embedded: false,
        },
        icc,
        image,
        false,
    )
}

fn heif(data: &[u8], thumb: bool) -> Result<Source> {
    let lib = LibHeif::new();
    let ctx = HeifContext::read_from_bytes(data)?;
    let primary = ctx.primary_image_handle()?;
    let thumbnails = primary.number_of_thumbnails();
    let decode_handle = |handle: &libheif_rs::ImageHandle, embedded: bool| -> Result<Source> {
        validate([handle.width(), handle.height()])?;
        let mut options = DecodingOptions::new().context("libheif options")?;
        // Apply irot, imir and clap once, before mapping any crop coordinates.
        options.set_ignore_transformations(false);
        options.set_convert_hdr_to_8bit(false);
        options.set_output_image_nclx_profile_passthrough(true);
        let high = handle.luma_bits_per_pixel() > 8;
        let chroma = if high {
            RgbChroma::HdrRgbaLe
        } else {
            RgbChroma::Rgba
        };
        let img = lib.decode(handle, ColorSpace::Rgb(chroma), Some(options))?;
        let icc = handle
            .color_profile_raw()
            .or_else(|| img.color_profile_raw())
            .or_else(|| primary.color_profile_raw())
            .map(|p| p.data);
        let nclx = handle
            .color_profile_nclx()
            .or_else(|| img.color_profile_nclx())
            .or_else(|| primary.color_profile_nclx())
            .map(|p| {
                (
                    p.color_primaries() as u16,
                    p.transfer_characteristics() as u16,
                )
            });
        let p = img.planes().interleaved.context("no RGBA plane")?;
        let (w, h, bits) = (p.width, p.height, p.bits_per_pixel);
        validate([w, h])?;
        let info = Info {
            width: w,
            height: h,
            bits,
            icc: icc.is_some(),
            nclx,
            thumbnails,
            embedded,
            orientation: 1,
        };
        let rows = p.data.chunks_exact(p.stride).take(h as usize);
        let image = if high {
            ensure!((9..=16).contains(&bits), "invalid HEIF depth {bits}");
            let max = ((1u32 << bits) - 1) as f32;
            let samples = rows
                .flat_map(|row| {
                    row[..w as usize * 8]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|v| u16::from_le_bytes([v[0], v[1]]) as f32 / max)
                })
                .collect();
            DynamicImage::ImageRgba32F(
                image::Rgba32FImage::from_raw(w, h, samples).context("short HEIF plane")?,
            )
        } else {
            let samples = rows
                .flat_map(|row| row[..w as usize * 4].iter().copied())
                .collect();
            DynamicImage::ImageRgba8(
                image::RgbaImage::from_raw(w, h, samples).context("short HEIF plane")?,
            )
        };
        Source::new(
            info,
            icc,
            image,
            img.is_premultiplied_alpha() || handle.is_premultiplied_alpha(),
        )
    };
    if thumb && thumbnails > 0 {
        let mut ids = vec![0; thumbnails];
        let count = primary.thumbnail_ids(&mut ids);
        if let Some(t) = ids[..count]
            .iter()
            .filter_map(|&id| primary.thumbnail(id).ok())
            .max_by_key(|t| t.width())
            && let Ok(source) = decode_handle(&t, true)
        {
            return Ok(source);
        }
    }
    decode_handle(&primary, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    #[test]
    fn exif_orientation() {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode(&[128; 18], 3, 2, image::ExtendedColorType::Rgb8)
            .unwrap();
        let mut app1=b"\xff\xe1\0\x22Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec();
        for orientation in 1..=8 {
            let mut fixture = jpeg.clone();
            app1[28] = orientation;
            fixture.splice(2..2, app1.clone());
            let src = decode(&fixture, false).unwrap();
            assert_eq!(src.info.orientation, orientation);
            assert_eq!(src.size(), if orientation >= 5 { [2, 3] } else { [3, 2] });
        }
    }
    #[test]
    fn real_heif() {
        if !Command::new("heif-enc")
            .arg("--list-encoders")
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("x265"))
        {
            eprintln!("no x265 encoder");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("source.png");
        let heic = dir.path().join("source.heic");
        for depth in [8, 10, 12] {
            if depth == 8 {
                image::RgbImage::from_pixel(256, 128, image::Rgb([120, 100, 80]))
                    .save(&png)
                    .unwrap();
            } else {
                image::ImageBuffer::from_pixel(256, 128, image::Rgb([30000u16, 25000, 20000]))
                    .save(&png)
                    .unwrap();
            }
            let mut enc = Command::new("heif-enc");
            if depth != 8 {
                enc.args(["-b", &depth.to_string()]);
            }
            let result = enc
                .args(["-t", "64"])
                .arg(&png)
                .arg("-o")
                .arg(&heic)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            let bytes = std::fs::read(&heic).unwrap();
            let src = decode(&bytes, false).unwrap();
            assert_eq!(src.size(), [256, 128]);
            assert_eq!(src.info.bits, depth);
            let p = src.pixels()[0];
            assert!(
                (0.10..0.28).contains(&p[0]) && p[0] > p[1] && p[1] > p[2] && p[3] == 1.,
                "{p:?}"
            );
            let thumb = decode(&bytes, true).unwrap();
            assert!(thumb.info.embedded);
            assert_eq!(thumb.size(), [64, 32]);
        }
    }
}
