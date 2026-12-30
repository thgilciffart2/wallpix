use crate::{
    colour::{self, MatrixLut, Pixel},
    crop::{Size, validate},
};
use anyhow::{Context, Result, ensure};
use image::{DynamicImage, ImageDecoder, ImageReader, metadata::Orientation};
use libheif_rs::{ColorSpace, CompressionFormat, DecodingOptions, HeifContext, LibHeif, RgbChroma};
use rayon::prelude::*;
use std::{
    io::Cursor,
    sync::{LazyLock, OnceLock},
};

#[derive(serde::Serialize)]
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
    pub lut: Option<MatrixLut>,
    pub srgb: bool,
    pixels: OnceLock<Vec<Pixel>>,
}

impl Source {
    pub fn size(&self) -> Size {
        [self.info.width, self.info.height]
    }

    pub fn pixels(&self) -> &[Pixel] {
        self.pixels.get_or_init(|| {
            let bytes = self.rgba.as_ref().unwrap();
            let chunks = bytes.as_chunks::<4>().0;
            if let Some(lut) = &self.lut {
                chunks.par_iter().map(|p| lut.pixel(p)).collect()
            } else {
                chunks.par_iter().map(colour::srgb8).collect()
            }
        })
    }

    /// Linearizes ONLY the requested source sub-rectangle `[x0..x0+rw, y0..y0+rh]`
    /// into `out` as linear-light premultiplied `Pixel`s, reusing `out`'s allocation
    /// and avoiding converting untouched parts of large (12 MP+) images.
    pub fn extract_region_into(
        &self,
        x0: u32,
        y0: u32,
        rw: u32,
        rh: u32,
        parallel: bool,
        out: &mut Vec<Pixel>,
    ) {
        let sw = self.info.width as usize;
        let x0 = x0 as usize;
        let y0 = y0 as usize;
        let rw = rw as usize;
        let rh = rh as usize;
        let total = rw * rh;
        out.clear();
        out.resize(total, [0.0f32; 4]);
        if let Some(bytes) = &self.rgba {
            let lut = self.lut.as_ref();
            let row_stride = sw * 4;
            let row_off = x0 * 4;
            let row_len = rw * 4;
            let convert_row = |(j, dst_row): (usize, &mut [Pixel])| {
                let start = (y0 + j) * row_stride + row_off;
                let src_row = bytes[start..start + row_len].as_chunks::<4>().0;
                if let Some(lut) = lut {
                    for (d, s) in dst_row.iter_mut().zip(src_row) {
                        *d = lut.pixel(s);
                    }
                } else {
                    for (d, s) in dst_row.iter_mut().zip(src_row) {
                        *d = colour::srgb8(s);
                    }
                }
            };
            if parallel && total >= 65_536 {
                out.par_chunks_exact_mut(rw)
                    .enumerate()
                    .for_each(convert_row);
            } else {
                out.chunks_exact_mut(rw).enumerate().for_each(convert_row);
            }
        } else {
            let pixels = self.pixels();
            for (j, dst_row) in out.chunks_exact_mut(rw).enumerate() {
                let start = (y0 + j) * sw + x0;
                dst_row.copy_from_slice(&pixels[start..start + rw]);
            }
        }
    }

    fn from_rgba8(info: Info, icc: Option<Vec<u8>>, rgba: Vec<u8>, premult: bool) -> Result<Self> {
        let tags = info.nclx.unwrap_or((2, 2));
        let is_srgb = icc.is_none() && colour::is_srgb(tags);
        if !premult {
            if is_srgb {
                return Ok(Self {
                    info,
                    rgba: Some(rgba),
                    lut: None,
                    srgb: true,
                    pixels: OnceLock::new(),
                });
            }
            if let Some(lut) = MatrixLut::try_from_profile(icc.as_deref(), tags)? {
                return Ok(Self {
                    info,
                    rgba: Some(rgba),
                    lut: Some(lut),
                    srgb: false,
                    pixels: OnceLock::new(),
                });
            }
        }
        // Fallback for premultiplied alpha or non-matrix 3D-CLUT ICC profiles:
        // convert to f32 in parallel and run parallel lcms2.
        let mut pixels: Vec<Pixel> = rgba
            .as_chunks::<4>()
            .0
            .par_iter()
            .map(|p| {
                let mut px = [
                    p[0] as f32 * (1.0 / 255.0),
                    p[1] as f32 * (1.0 / 255.0),
                    p[2] as f32 * (1.0 / 255.0),
                    p[3] as f32 * (1.0 / 255.0),
                ];
                if premult && px[3] > 0.0 {
                    let inv = 1.0 / px[3];
                    px[0] *= inv;
                    px[1] *= inv;
                    px[2] *= inv;
                }
                px
            })
            .collect();
        drop(rgba);
        colour::convert(&mut pixels, icc.as_deref(), tags)?;
        Ok(Self {
            info,
            rgba: None,
            lut: None,
            srgb: false,
            pixels: OnceLock::from(pixels),
        })
    }

    fn new(info: Info, icc: Option<Vec<u8>>, image: DynamicImage, premult: bool) -> Result<Self> {
        if info.bits <= 8 {
            return Self::from_rgba8(info, icc, image.into_rgba8().into_raw(), premult);
        }
        let tags = info.nclx.unwrap_or((2, 2));
        let samples = image.into_rgba32f().into_raw();
        let mut pixels: Vec<Pixel> = bytemuck::allocation::try_cast_vec(samples)
            .unwrap_or_else(|(_, v)| bytemuck::cast_slice(&v).to_vec());
        if premult {
            pixels.par_iter_mut().for_each(|p| {
                let a = p[3];
                if a > 0. {
                    let inv = 1.0 / a;
                    p[0] *= inv;
                    p[1] *= inv;
                    p[2] *= inv;
                }
            });
        }
        colour::convert(&mut pixels, icc.as_deref(), tags)?;
        Ok(Self {
            info,
            rgba: None,
            lut: None,
            srgb: false,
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

static HAS_FFMPEG_HEVC: LazyLock<bool> = LazyLock::new(|| {
    let lib = LibHeif::new();
    lib.decoder_descriptors(16, Some(CompressionFormat::Hevc))
        .iter()
        .any(|d| d.id() == "ffmpeg")
});

fn decode_threads() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 16) as u32)
        .unwrap_or(4)
}

fn heif(data: &[u8], thumb: bool) -> Result<Source> {
    let lib = LibHeif::new();
    let mut ctx = HeifContext::read_from_bytes(data)?;
    let threads = decode_threads();
    ctx.set_max_decoding_threads(threads);
    let primary = ctx.primary_image_handle()?;
    let thumbnails = primary.number_of_thumbnails();
    let decode_handle = |handle: &libheif_rs::ImageHandle, embedded: bool| -> Result<Source> {
        validate([handle.width(), handle.height()])?;
        let make_opts = |decoder_id: Option<&str>| -> Result<DecodingOptions> {
            let mut options = DecodingOptions::new().context("libheif options")?;
            // Apply irot, imir and clap once, before mapping any crop coordinates.
            options.set_ignore_transformations(false);
            options.set_convert_hdr_to_8bit(false);
            options.set_output_image_nclx_profile_passthrough(true);
            options.set_num_library_threads(threads);
            options.set_num_codec_threads(threads);
            if let Some(id) = decoder_id {
                let _ = options.set_decoder_id(Some(id));
            }
            Ok(options)
        };
        let high = handle.luma_bits_per_pixel() > 8;
        let chroma = if high {
            RgbChroma::HdrRgbaLe
        } else {
            RgbChroma::Rgba
        };
        let img = if *HAS_FFMPEG_HEVC {
            match lib.decode(
                handle,
                ColorSpace::Rgb(chroma),
                Some(make_opts(Some("ffmpeg"))?),
            ) {
                Ok(i) => i,
                Err(_) => lib.decode(handle, ColorSpace::Rgb(chroma), Some(make_opts(None)?))?,
            }
        } else {
            lib.decode(handle, ColorSpace::Rgb(chroma), Some(make_opts(None)?))?
        };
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
        let premult = img.is_premultiplied_alpha() || handle.is_premultiplied_alpha();
        if high {
            ensure!((9..=16).contains(&bits), "invalid HEIF depth {bits}");
            let inv_max = 1.0f32 / ((1u32 << bits) - 1) as f32;
            let row_bytes = w as usize * 8;
            let stride = p.stride;
            let h_usize = h as usize;
            let w_usize = w as usize;
            let mut pixels = vec![[0.0f32; 4]; w_usize * h_usize];
            pixels
                .par_chunks_exact_mut(w_usize)
                .enumerate()
                .for_each(|(y, dst_row)| {
                    let row = &p.data[y * stride..y * stride + row_bytes];
                    for (d, px) in dst_row.iter_mut().zip(row.as_chunks::<8>().0) {
                        let mut r = u16::from_le_bytes([px[0], px[1]]) as f32 * inv_max;
                        let mut g = u16::from_le_bytes([px[2], px[3]]) as f32 * inv_max;
                        let mut b = u16::from_le_bytes([px[4], px[5]]) as f32 * inv_max;
                        let a = u16::from_le_bytes([px[6], px[7]]) as f32 * inv_max;
                        if premult && a > 0.0 {
                            let inv = 1.0 / a;
                            r *= inv;
                            g *= inv;
                            b *= inv;
                        }
                        *d = [r, g, b, a];
                    }
                });
            // Free libheif's decoded image buffer before running colour conversion.
            drop(img);
            let tags = info.nclx.unwrap_or((2, 2));
            colour::convert(&mut pixels, icc.as_deref(), tags)?;
            Ok(Source {
                info,
                rgba: None,
                lut: None,
                srgb: false,
                pixels: OnceLock::from(pixels),
            })
        } else {
            let row_bytes = w as usize * 4;
            let h_usize = h as usize;
            let mut rgba = Vec::with_capacity(row_bytes * h_usize);
            if p.stride == row_bytes {
                rgba.extend_from_slice(&p.data[..row_bytes * h_usize]);
            } else {
                for row in p.data.chunks_exact(p.stride).take(h_usize) {
                    rgba.extend_from_slice(&row[..row_bytes]);
                }
            }
            // Free libheif's decoded image buffer before building Source / colour LUT.
            drop(img);
            Source::from_rgba8(info, icc, rgba, premult)
        }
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
