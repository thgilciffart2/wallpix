use anyhow::{Result, bail};
use lcms2::{
    CIExyY, CIExyYTRIPLE, ColorSpaceSignature, Flags, Intent, PixelFormat, Profile, ToneCurve,
    Transform,
};

pub type Pixel = [f32; 4];

pub fn linear(v: f32) -> f32 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}
pub fn encode(x: f32) -> u8 {
    let v = if x <= 0.0031308 {
        12.92 * x
    } else {
        1.055 * x.powf(1. / 2.4) - 0.055
    };
    (255. * v + 0.5) as u8
}
pub fn srgb8(p: &[u8; 4]) -> Pixel {
    use std::sync::LazyLock;
    static LUT: LazyLock<[f32; 256]> =
        LazyLock::new(|| std::array::from_fn(|i| linear(i as f32 / 255.)));
    let a = p[3] as f32 / 255.;
    [
        LUT[p[0] as usize] * a,
        LUT[p[1] as usize] * a,
        LUT[p[2] as usize] * a,
        a,
    ]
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
        for p in pixels.iter_mut() {
            for c in &mut p[..3] {
                *c = linear(*c);
            }
        }
    } else {
        let input = match icc {
            Some(data) => Profile::new_icc(data)?,
            None => nclx(tags)?,
        };
        let output = rgb(1, &ToneCurve::new(1.))?;
        let fmt = PixelFormat::RGBA_FLT;
        if input.color_space() == ColorSpaceSignature::GrayData {
            let t = Transform::<f32, [f32; 3]>::new(
                &input,
                PixelFormat::GRAY_FLT,
                &output,
                PixelFormat::RGB_FLT,
                Intent::RelativeColorimetric,
            )?;
            for chunk in pixels.chunks_mut(8192) {
                let gray: Vec<_> = chunk.iter().map(|p| p[0]).collect();
                let mut result = vec![[0.; 3]; gray.len()];
                t.transform_pixels(&gray, &mut result);
                for (p, rgb) in chunk.iter_mut().zip(result) {
                    p[..3].copy_from_slice(&rgb);
                }
            }
        } else {
            let t = Transform::<Pixel, Pixel>::new_flags(
                &input,
                fmt,
                &output,
                fmt,
                Intent::RelativeColorimetric,
                Flags::COPY_ALPHA | Flags::NO_OPTIMIZE,
            )?;
            t.transform_in_place(pixels);
        }
    }
    for p in pixels {
        let a = p[3];
        for c in &mut p[..3] {
            *c *= a;
        }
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
    }
}
