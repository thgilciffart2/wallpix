use crate::cache::{atomic, xdg};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Crop {
    pub center: [f64; 2],
    pub zoom: f64,
    pub enabled: bool,
}
impl Default for Crop {
    fn default() -> Self {
        Self {
            center: [0.5, 0.5],
            zoom: 1.,
            enabled: true,
        }
    }
}

pub type Rect = [f64; 4];
pub type Size = [u32; 2];

pub fn validate([w, h]: Size) -> Result<()> {
    ensure!(
        w > 0 && h > 0 && w <= 65535 && h <= 65535 && u64::from(w) * u64::from(h) <= 100_000_000,
        "invalid or excessive image dimensions"
    );
    Ok(())
}

pub fn aspect([w, h]: Size) -> String {
    let (mut a, mut b) = (w, h);
    while b != 0 {
        (a, b) = (b, a % b)
    }
    format!("{}:{}", w / a, h / a)
}

impl Crop {
    pub fn check(self) -> Result<Self> {
        ensure!(
            self.center.iter().all(|x| (0.0..=1.).contains(x))
                && self.zoom.is_finite()
                && (0.05..=32.).contains(&self.zoom),
            "expected normalized center and zoom in 0.05..=32"
        );
        Ok(self)
    }

    /// Minimum zoom where the entire source image fits inside `[dw, dh]`
    /// (<= 1.0; equals 1.0 when aspect ratios match).
    #[cfg(test)]
    pub fn fit_zoom([w, h]: Size, [dw, dh]: Size) -> f64 {
        let (w, h) = (w as f64, h as f64);
        let ratio = dw as f64 / dh as f64;
        let cover_w = w.min(h * ratio);
        let cover_h = h.min(w / ratio);
        (cover_w / w).min(cover_h / h)
    }

    /// Computes `(source_rect, [dst_x, dst_y, dst_w, dst_h])`.
    /// Supports both zoom >= 1.0 (full-bleed cover/zoomed-in) and
    /// fit_zoom <= zoom < 1.0 (zoomed-out with background bars).
    pub fn layout(self, [w, h]: Size, [dw, dh]: Size) -> Result<(Rect, [u32; 4])> {
        self.check()?;
        let (sw, sh) = (w as f64, h as f64);
        let (ow, oh) = (dw as f64, dh as f64);
        let ratio = ow / oh;
        let cover_w = sw.min(sh * ratio);
        let cover_h = sh.min(sw / ratio);
        let min_zoom = (cover_w / sw).min(cover_h / sh);
        let z = self.zoom.max(min_zoom);
        let vw = cover_w / z;
        let vh = cover_h / z;
        let vx = if vw <= sw {
            (self.center[0] * sw - vw / 2.).clamp(0., sw - vw)
        } else {
            (sw - vw) / 2.
        };
        let vy = if vh <= sh {
            (self.center[1] * sh - vh / 2.).clamp(0., sh - vh)
        } else {
            (sh - vh) / 2.
        };
        let sx0 = vx.max(0.);
        let sy0 = vy.max(0.);
        let sx1 = (vx + vw).min(sw);
        let sy1 = (vy + vh).min(sh);
        let dx0 = (((sx0 - vx) / vw) * ow).round().clamp(0., ow) as u32;
        let dy0 = (((sy0 - vy) / vh) * oh).round().clamp(0., oh) as u32;
        let dx1 = (((sx1 - vx) / vw) * ow).round().clamp(0., ow) as u32;
        let dy1 = (((sy1 - vy) / vh) * oh).round().clamp(0., oh) as u32;
        Ok((
            [sx0, sy0, (sx1 - sx0).max(1e-6), (sy1 - sy0).max(1e-6)],
            [
                dx0,
                dy0,
                dx1.saturating_sub(dx0).max(1),
                dy1.saturating_sub(dy0).max(1),
            ],
        ))
    }

    #[cfg(test)]
    pub fn rect(self, src: Size, dst: Size) -> Result<Rect> {
        Ok(self.layout(src, dst)?.0)
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Entries {
    aspects: BTreeMap<String, Crop>,
    outputs: BTreeMap<String, BTreeMap<String, Crop>>,
}
#[derive(Default, Serialize, Deserialize)]
pub struct Store(BTreeMap<String, Entries>);

impl Store {
    fn file() -> Result<PathBuf> {
        Ok(xdg("STATE", ".local/state")?.join("wallpix/crops.json"))
    }
    fn legacy_file() -> Result<PathBuf> {
        Ok(xdg("STATE", ".local/state")?.join("genoma/wallpaper_crops.json"))
    }
    fn load_from(primary: &Path, legacy: &Path) -> Result<Self> {
        match fs::read(primary) {
            Ok(data) => Ok(serde_json::from_slice(&data).context("invalid crop store")?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match fs::read(legacy) {
                Ok(data) => Ok(serde_json::from_slice(&data).context("invalid crop store")?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
                Err(e) => Err(e.into()),
            },
            Err(e) => Err(e.into()),
        }
    }
    pub fn load() -> Result<Self> {
        Self::load_from(&Self::file()?, &Self::legacy_file()?)
    }
    pub fn get(&self, key: &str, name: &str, size: Size) -> Option<Crop> {
        let entries = self.0.get(key)?;
        let a = aspect(size);
        entries
            .outputs
            .get(name)
            .and_then(|map| map.get(&a))
            .or_else(|| entries.aspects.get(&a))
            .copied()
    }
    fn update_at(
        primary: &Path,
        legacy: &Path,
        key: &str,
        targets: &[(String, Size)],
        crop: Option<Crop>,
    ) -> Result<()> {
        use rustix::fs::{FlockOperation, flock};
        fs::create_dir_all(primary.parent().context("missing parent")?)?;
        let lock = fs::File::options()
            .create(true)
            .append(true)
            .open(primary.with_extension("lock"))?;
        flock(&lock, FlockOperation::LockExclusive)?;
        let mut store = Self::load_from(primary, legacy)?;
        for (name, size) in targets {
            let e = store.0.entry(key.into()).or_default();
            let map = if name == "all" {
                &mut e.aspects
            } else {
                e.outputs.entry(name.clone()).or_default()
            };
            if let Some(c) = crop {
                map.insert(aspect(*size), c.check()?);
            } else {
                map.remove(&aspect(*size));
            }
            e.outputs.retain(|_, v| !v.is_empty());
            if e.outputs.is_empty() && e.aspects.is_empty() {
                store.0.remove(key);
            }
        }
        atomic(primary, &[&serde_json::to_vec_pretty(&store)?])
    }
    pub fn update(key: &str, targets: &[(String, Size)], crop: Option<Crop>) -> Result<()> {
        Self::update_at(&Self::file()?, &Self::legacy_file()?, key, targets, crop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn geometry() {
        assert_eq!(aspect([3840, 2160]), "16:9");
        assert_eq!(aspect([3000, 2000]), "3:2");
        assert_eq!(
            Crop::default().rect([7, 4], [1, 1]).unwrap(),
            [1.5, 0., 4., 4.]
        );
        let c = Crop {
            center: [1., 0.],
            zoom: 2.,
            enabled: true,
        };
        assert_eq!(c.rect([7, 4], [1, 1]).unwrap(), [5., 0., 2., 2.]);
        // Zoom out on 3:4 portrait photo in 3:2 landscape screen -> fit_zoom = 0.5
        assert!((Crop::fit_zoom([3000, 4000], [1500, 1000]) - 0.5).abs() < 1e-9);
        let (sr, dr) = Crop {
            center: [0.5, 0.5],
            zoom: 0.5,
            enabled: true,
        }
        .layout([3000, 4000], [1500, 1000])
        .unwrap();
        assert_eq!(sr, [0., 0., 3000., 4000.]);
        assert_eq!(dr, [375, 0, 750, 1000]);
        assert!(Crop { zoom: 0.01, ..c }.check().is_err());
        assert!(
            Crop {
                center: [0., 1.1],
                ..c
            }
            .check()
            .is_err()
        );
    }

    #[test]
    fn legacy_fallback_and_migration() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("wallpix/crops.json");
        let legacy = dir.path().join("genoma/wallpaper_crops.json");
        let existing = Crop {
            center: [0.25, 0.75],
            zoom: 1.5,
            enabled: true,
        };
        let mut legacy_store = Store::default();
        legacy_store
            .0
            .entry("img-a".into())
            .or_default()
            .aspects
            .insert("16:9".into(), existing);
        atomic(
            &legacy,
            &[&serde_json::to_vec_pretty(&legacy_store).unwrap()],
        )
        .unwrap();

        // Loads transparently from legacy path when wallpix/crops.json is absent.
        let loaded = Store::load_from(&primary, &legacy).unwrap();
        assert_eq!(loaded.get("img-a", "DP-1", [1920, 1080]), Some(existing));
        assert!(!primary.exists());

        // Next update writes to wallpix/crops.json while preserving legacy crops.
        let added = Crop {
            center: [0.5, 0.5],
            zoom: 2.0,
            enabled: true,
        };
        Store::update_at(
            &primary,
            &legacy,
            "img-b",
            &[("DP-1".into(), [1920, 1080])],
            Some(added),
        )
        .unwrap();
        assert!(primary.exists());
        let migrated = Store::load_from(&primary, &legacy).unwrap();
        assert_eq!(migrated.get("img-a", "DP-1", [1920, 1080]), Some(existing));
        assert_eq!(migrated.get("img-b", "DP-1", [1920, 1080]), Some(added));

        // Primary takes precedence over legacy once written.
        Store::update_at(
            &primary,
            &legacy,
            "img-a",
            &[("all".into(), [1920, 1080])],
            None,
        )
        .unwrap();
        let after_delete = Store::load_from(&primary, &legacy).unwrap();
        assert_eq!(after_delete.get("img-a", "DP-1", [1920, 1080]), None);
        assert_eq!(after_delete.get("img-b", "DP-1", [1920, 1080]), Some(added));
    }
}
