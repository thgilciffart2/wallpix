use crate::cache::{atomic, xdg};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::PathBuf};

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
                && self.zoom >= 1.,
            "expected normalized center and zoom >= 1"
        );
        Ok(self)
    }
    pub fn rect(self, [w, h]: Size, [dw, dh]: Size) -> Result<Rect> {
        self.check()?;
        let (w, h) = (w as f64, h as f64);
        let ratio = dw as f64 / dh as f64;
        let cw = w.min(h * ratio) / self.zoom;
        let ch = h.min(w / ratio) / self.zoom;
        let x = (self.center[0] * w - cw / 2.).clamp(0., w - cw);
        let y = (self.center[1] * h - ch / 2.).clamp(0., h - ch);
        Ok([x, y, cw, ch])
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
        Ok(xdg("STATE", ".local/state")?.join("genoma/wallpaper_crops.json"))
    }
    pub fn load() -> Result<Self> {
        match fs::read(Self::file()?) {
            Ok(data) => Ok(serde_json::from_slice(&data).context("invalid crop store")?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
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
    pub fn update(key: &str, targets: &[(String, Size)], crop: Option<Crop>) -> Result<()> {
        use rustix::fs::{FlockOperation, flock};
        let file = Self::file()?;
        fs::create_dir_all(file.parent().unwrap())?;
        let lock = fs::File::options()
            .create(true)
            .append(true)
            .open(file.with_extension("lock"))?;
        flock(&lock, FlockOperation::LockExclusive)?;
        let mut store = Self::load()?;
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
        atomic(&file, &[&serde_json::to_vec_pretty(&store)?])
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
        assert!(Crop { zoom: 0.9, ..c }.check().is_err());
        assert!(
            Crop {
                center: [0., 1.1],
                ..c
            }
            .check()
            .is_err()
        );
    }
}
