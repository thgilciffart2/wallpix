use anyhow::{Result, bail};
use lcms2::{
    CIExyY, CIExyYTRIPLE, ColorSpaceSignature, DisallowCache, Flags, GlobalContext, Intent,
    PixelFormat, Profile, ToneCurve, Transform,
};
use rayon::prelude::*;
use std::sync::LazyLock;

pub type Pixel = [f32; 4];

pub fn linear(v: f32) -> f32 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
pub fn encode_ref(x: f32) -> u8 {
    if x <= 0.0 {
        return 0;
    }
    if x >= 1.0 {
        return 255;
    }
    let v = if x <= 0.0031308 {
        12.92 * x
    } else {
        1.055 * x.powf(1. / 2.4) - 0.055
    };
    (255. * v + 0.5) as u8
}

// Bit-exact IEEE-754 float-bit LUT for linear-sRGB -> 8-bit sRGB (zero powf calls).
const ENC_SHIFT: u32 = 13;
const ENC_BASE: u32 = 0x3b4d0000 >> ENC_SHIFT;
const ENC_LEN: usize = ((0x3f800000 >> ENC_SHIFT) - ENC_BASE + 1) as usize;

struct EncodeTables {
    lut: Box<[u8; ENC_LEN]>,
    thresh: [f32; 255],
}

static ENCODE_TABLES: LazyLock<EncodeTables> = LazyLock::new(|| {
    let mut thresh = [0.0f32; 255];
    for (k, slot) in thresh.iter_mut().enumerate() {
        // Exact smallest f32 for which encode_ref(x) >= k + 1.
        let target = (k + 1) as u8;
        let mut x = linear((k as f32 + 0.5) / 255.0);
        while x > 0.0 && encode_ref(f32::from_bits(x.to_bits() - 1)) >= target {
            x = f32::from_bits(x.to_bits() - 1);
        }
        while encode_ref(x) < target {
            x = f32::from_bits(x.to_bits() + 1);
        }
        *slot = x;
    }
    let mut lut = vec![0u8; ENC_LEN].into_boxed_slice();
    for (i, slot) in lut.iter_mut().enumerate() {
        let bits = (ENC_BASE + i as u32) << ENC_SHIFT;
        *slot = encode_ref(f32::from_bits(bits));
    }
    EncodeTables {
        lut: lut.try_into().unwrap(),
        thresh,
    }
});

#[inline]
pub fn encode(x: f32) -> u8 {
    if x <= 0.0 {
        return 0;
    }
    if x >= 1.0 {
        return 255;
    }
    if x <= 0.0031308 {
        return (255.0 * (12.92 * x) + 0.5) as u8;
    }
    let tables = &*ENCODE_TABLES;
    let idx = ((x.to_bits() >> ENC_SHIFT) - ENC_BASE) as usize;
    let c = tables.lut[idx];
    if c < 255 && x >= tables.thresh[c as usize] {
        c + 1
    } else {
        c
    }
}

static SRGB_LUT: LazyLock<[f32; 256]> =
    LazyLock::new(|| std::array::from_fn(|i| linear(i as f32 / 255.)));

#[inline]
pub fn srgb8(p: &[u8; 4]) -> Pixel {
    let lut = &*SRGB_LUT;
    let a = p[3];
    if a == 255 {
        [
            lut[p[0] as usize],
            lut[p[1] as usize],
            lut[p[2] as usize],
            1.0,
        ]
    } else {
        let af = a as f32 * (1.0 / 255.0);
        [
            lut[p[0] as usize] * af,
            lut[p[1] as usize] * af,
            lut[p[2] as usize] * af,
            af,
        ]
    }
}

/// Exact additive 3x256 matrix-shaper LUT for 8-bit ICC/NCLX profiles
/// (Display P3, sRGB, AdobeRGB, Rec.2020, Gray, etc.).
/// Verified against lcms2 NO_OPTIMIZE to < 1e-5 before activation.
#[derive(Clone)]
pub struct MatrixLut {
    black: [f32; 3],
    r: [[f32; 3]; 256],
    g: [[f32; 3]; 256],
    b: [[f32; 3]; 256],
    is_srgb: bool,
}

impl MatrixLut {
    pub fn srgb() -> Self {
        let lut = &*SRGB_LUT;
        let mut r = [[0.0; 3]; 256];
        let mut g = [[0.0; 3]; 256];
        let mut b = [[0.0; 3]; 256];
        for i in 0..256 {
            r[i][0] = lut[i];
            g[i][1] = lut[i];
            b[i][2] = lut[i];
        }
        Self {
            black: [0.0; 3],
            r,
            g,
            b,
            is_srgb: true,
        }
    }

    pub fn try_from_profile(icc: Option<&[u8]>, tags: (u16, u16)) -> Result<Option<Self>> {
        if icc.is_none() && is_srgb(tags) {
            return Ok(Some(Self::srgb()));
        }
        let input = match icc {
            Some(data) => Profile::new_icc(data)?,
            None => nclx(tags)?,
        };
        let output = rgb(1, &ToneCurve::new(1.))?;
        if input.color_space() == ColorSpaceSignature::GrayData {
            let t = Transform::<f32, [f32; 3]>::new(
                &input,
                PixelFormat::GRAY_FLT,
                &output,
                PixelFormat::RGB_FLT,
                Intent::RelativeColorimetric,
            )?;
            let ramp: Vec<f32> = (0..256).map(|i| i as f32 / 255.0).collect();
            let mut out = vec![[0.0f32; 3]; 256];
            t.transform_pixels(&ramp, &mut out);
            let mut r = [[0.0; 3]; 256];
            r.copy_from_slice(&out);
            return Ok(Some(Self {
                black: [0.0; 3],
                r,
                g: [[0.0; 3]; 256],
                b: [[0.0; 3]; 256],
                is_srgb: false,
            }));
        }
        if input.color_space() != ColorSpaceSignature::RgbData {
            return Ok(None);
        }
        let t = Transform::<Pixel, Pixel>::new_flags(
            &input,
            PixelFormat::RGBA_FLT,
            &output,
            PixelFormat::RGBA_FLT,
            Intent::RelativeColorimetric,
            Flags::COPY_ALPHA | Flags::NO_OPTIMIZE,
        )?;
        let mut basis = vec![[0.0f32; 4]; 1 + 256 * 3];
        basis[0] = [0.0, 0.0, 0.0, 1.0];
        for i in 0..256 {
            let v = i as f32 / 255.0;
            basis[1 + i] = [v, 0.0, 0.0, 1.0];
            basis[1 + 256 + i] = [0.0, v, 0.0, 1.0];
            basis[1 + 512 + i] = [0.0, 0.0, v, 1.0];
        }
        t.transform_in_place(&mut basis);
        let black = [basis[0][0], basis[0][1], basis[0][2]];
        let mut r = [[0.0; 3]; 256];
        let mut g = [[0.0; 3]; 256];
        let mut b = [[0.0; 3]; 256];
        for i in 0..256 {
            for c in 0..3 {
                r[i][c] = basis[1 + i][c] - black[c];
                g[i][c] = basis[1 + 256 + i][c] - black[c];
                b[i][c] = basis[1 + 512 + i][c] - black[c];
            }
        }
        // Verify exact additivity against lcms2 NO_OPTIMIZE across a 27-point interior cube.
        let pts = [37usize, 128, 219];
        let mut probe = Vec::with_capacity(27);
        for &ri in &pts {
            for &gi in &pts {
                for &bi in &pts {
                    probe.push([ri as f32 / 255.0, gi as f32 / 255.0, bi as f32 / 255.0, 1.0]);
                }
            }
        }
        t.transform_in_place(&mut probe);
        let mut idx = 0;
        for &ri in &pts {
            for &gi in &pts {
                for &bi in &pts {
                    let actual = probe[idx];
                    idx += 1;
                    for c in 0..3 {
                        let pred = black[c] + r[ri][c] + g[gi][c] + b[bi][c];
                        if (actual[c] - pred).abs() > 1e-5 {
                            return Ok(None);
                        }
                    }
                }
            }
        }
        Ok(Some(Self {
            black,
            r,
            g,
            b,
            is_srgb: false,
        }))
    }

    #[inline]
    pub fn pixel(&self, p: &[u8; 4]) -> Pixel {
        if self.is_srgb {
            return srgb8(p);
        }
        let rr = self.r[p[0] as usize];
        let gg = self.g[p[1] as usize];
        let bb = self.b[p[2] as usize];
        let r0 = self.black[0] + rr[0] + gg[0] + bb[0];
        let g0 = self.black[1] + rr[1] + gg[1] + bb[1];
        let b0 = self.black[2] + rr[2] + gg[2] + bb[2];
        let a = p[3];
        if a == 255 {
            [r0, g0, b0, 1.0]
        } else {
            let af = a as f32 * (1.0 / 255.0);
            [r0 * af, g0 * af, b0 * af, af]
        }
    }
}

pub fn is_srgb((prim, trc): (u16, u16)) -> bool {
    matches!(prim, 1 | 2) && matches!(trc, 2 | 13)
}

fn xy(x: f64, y: f64) -> CIExyY {
    CIExyY { x, y, Y: 1. }
}
fn rgb(prim: u16, curve: &ToneCurve) -> Result<Profile> {
    let (r, g, b) = match prim {
        1 | 2 => (xy(0.64, 0.33), xy(0.30, 0.60), xy(0.15, 0.06)),
        5 => (xy(0.64, 0.33), xy(0.29, 0.60), xy(0.15, 0.06)),
        6 | 7 => (xy(0.63, 0.34), xy(0.31, 0.595), xy(0.155, 0.07)),
        9 => (xy(0.708, 0.292), xy(0.17, 0.797), xy(0.131, 0.046)),
        11 | 12 => (xy(0.68, 0.32), xy(0.265, 0.69), xy(0.15, 0.06)),
        _ => bail!("unsupported NCLX primaries {prim}"),
    };
    let white = if prim == 11 {
        xy(0.314, 0.351)
    } else {
        xy(0.3127, 0.329)
    };
    Ok(Profile::new_rgb(
        &white,
        &CIExyYTRIPLE {
            Red: r,
            Green: g,
            Blue: b,
        },
        &[curve; 3],
    )?)
}
fn nclx((prim, trc): (u16, u16)) -> Result<Profile> {
    let curve = match trc {
        2 | 13 => {
            ToneCurve::new_parametric(4, &[2.4, 1. / 1.055, 0.055 / 1.055, 1. / 12.92, 0.04045])?
        }
        1 | 6 | 14 | 15 => {
            let (a, b) = if trc == 15 {
                (1.0993, 0.0181)
            } else {
                (1.099, 0.018)
            };
            ToneCurve::new_parametric(4, &[1. / 0.45, 1. / a, (a - 1.) / a, 1. / 4.5, 4.5 * b])?
        }
        4 => ToneCurve::new(2.2),
        5 => ToneCurve::new(2.8),
        8 => ToneCurve::new(1.),
        // Normalize PQ to 203 nit diffuse white and HLG to 75% signal.
        16 | 18 => {
            let table: Vec<_> = (0..=16384)
                .map(|i| {
                    let v = i as f64 / 16384.;
                    let l = if trc == 16 {
                        let p = v.powf(32. / 2523.);
                        ((p - 0.8359375).max(0.) / (18.8515625 - 18.6875 * p)).powf(16384. / 2610.)
                            * 10000.
                            / 203.
                    } else {
                        let e = if v <= 0.5 {
                            v * v / 3.
                        } else {
                            (((v - 0.55991073) / 0.17883277).exp() + 0.28466892) / 12.
                        };
                        e.powf(1.2) * 1000. / 203.
                    };
                    l as f32
                })
                .collect();
            ToneCurve::new_tabulated_float(&table)
        }
        _ => bail!("unsupported NCLX transfer {trc}"),
    };
    rgb(prim, &curve)
}

pub fn convert(pixels: &mut [Pixel], icc: Option<&[u8]>, tags: (u16, u16)) -> Result<()> {
    if icc.is_none() && is_srgb(tags) {
        pixels.par_chunks_mut(16384).for_each(|chunk| {
            for p in chunk {
                let a = p[3];
                for c in &mut p[..3] {
                    *c = linear(*c) * a;
                }
            }
        });
        return Ok(());
    }
    let input = match icc {
        Some(data) => Profile::new_icc(data)?,
        None => nclx(tags)?,
    };
    let output = rgb(1, &ToneCurve::new(1.))?;
    if input.color_space() == ColorSpaceSignature::GrayData {
        let t = Transform::<f32, [f32; 3], GlobalContext, DisallowCache>::new_flags_context(
            GlobalContext::new(),
            &input,
            PixelFormat::GRAY_FLT,
            &output,
            PixelFormat::RGB_FLT,
            Intent::RelativeColorimetric,
            Flags::NO_CACHE,
        )?;
        pixels.par_chunks_mut(8192).for_each(|chunk| {
            let gray: Vec<_> = chunk.iter().map(|p| p[0]).collect();
            let mut result = vec![[0.; 3]; gray.len()];
            t.transform_pixels(&gray, &mut result);
            for (p, rgb) in chunk.iter_mut().zip(result) {
                let a = p[3];
                p[0] = rgb[0] * a;
                p[1] = rgb[1] * a;
                p[2] = rgb[2] * a;
            }
        });
    } else {
        let t = Transform::<Pixel, Pixel, GlobalContext, DisallowCache>::new_flags_context(
            GlobalContext::new(),
            &input,
            PixelFormat::RGBA_FLT,
            &output,
            PixelFormat::RGBA_FLT,
            Intent::RelativeColorimetric,
            Flags::NO_CACHE | Flags::COPY_ALPHA | Flags::NO_OPTIMIZE,
        )?;
        pixels.par_chunks_mut(16384).for_each(|chunk| {
            t.transform_in_place(chunk);
            for p in chunk {
                let a = p[3];
                for c in &mut p[..3] {
                    *c *= a;
                }
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_codes_round_trip() {
        for i in 0..=255 {
            assert_eq!(encode(linear(i as f32 / 255.)), i);
        }
    }
    #[test]
    fn fast_encode_bit_exact() {
        // Test every threshold +/- 4 ULP and 100k evenly spaced samples across [0, 1].
        let tables = &*ENCODE_TABLES;
        for &th in &tables.thresh {
            let b = th.to_bits();
            for d in -4i32..=4i32 {
                let x = f32::from_bits(b.wrapping_add_signed(d));
                assert_eq!(
                    encode(x),
                    encode_ref(x),
                    "mismatch at {x} (bits={:#x})",
                    x.to_bits()
                );
            }
        }
        for i in 0..=100_000 {
            let x = i as f32 / 100_000.0;
            assert_eq!(encode(x), encode_ref(x), "mismatch at {x}");
        }
        assert_eq!(encode(-0.5), 0);
        assert_eq!(encode(1.5), 255);
    }
    #[test]
    fn icc_wins() {
        let mut p = [[0.5, 0.5, 0.5, 0.5]];
        convert(&mut p, Some(&Profile::new_srgb().icc().unwrap()), (9, 8)).unwrap();
        assert!((p[0][0] - linear(0.5) * 0.5).abs() < 0.0001);
        assert_eq!(p[0][3], 0.5);
    }
    #[test]
    fn display_p3() {
        let mut p = [[1., 0., 0., 1.]];
        convert(&mut p, None, (12, 13)).unwrap();
        assert!(p[0][0] > 1.2 && p[0][1] < 0.);
        let lut = MatrixLut::try_from_profile(None, (12, 13))
            .unwrap()
            .expect("Display P3 must activate MatrixLut");
        let fast = lut.pixel(&[255, 0, 0, 255]);
        for c in 0..4 {
            assert!((fast[c] - p[0][c]).abs() < 1e-5, "{fast:?} vs {:?}", p[0]);
        }
    }
}
