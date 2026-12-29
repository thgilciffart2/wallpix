use crate::crop::Size;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File, FileTimes},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};
use tempfile::NamedTempFile;

pub fn xdg(kind: &str, fallback: &str) -> Result<PathBuf> {
    if let Some(dir) = env::var_os(format!("XDG_{kind}_HOME"))
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Ok(dir);
    }
    Ok(PathBuf::from(env::var_os("HOME").context("missing HOME")?).join(fallback))
}

pub fn atomic(path: &Path, chunks: &[&[u8]]) -> Result<()> {
    let parent = path.parent().context("missing parent")?;
    fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    for chunk in chunks {
        tmp.write_all(chunk)?;
    }
    tmp.persist(path)?;
    Ok(())
}

#[derive(Clone, Copy)]
pub enum Kind {
    Frames,
    Thumbs,
}
impl Kind {
    fn dir(self) -> Result<PathBuf> {
        let name = match self {
            Self::Frames => "frames",
            Self::Thumbs => "thumbs",
        };
        Ok(xdg("CACHE", ".cache")?.join("wallpix/v1").join(name))
    }
    fn path(self, key: &str) -> Result<PathBuf> {
        Ok(self.dir()?.join(format!("{key}.raw")))
    }
    pub fn bmp_path(self, key: &str) -> Result<PathBuf> {
        Ok(self.dir()?.join(format!("{key}.bmp")))
    }
    pub fn read(self, key: &str, [w, h]: Size) -> Option<Vec<u8>> {
        let f = File::open(self.path(key).ok()?).ok()?;
        let len = w as usize * h as usize * 4;
        if f.metadata().ok()?.len() != len as u64 + 32 {
            return None;
        }
        let mut digest = [0; 32];
        let mut data = vec![0; len];
        let mut reader = &f;
        reader.read_exact(&mut digest).ok()?;
        reader.read_exact(&mut data).ok()?;
        if blake3::hash(&data).as_bytes() != &digest {
            return None;
        }
        let _ = f.set_times(FileTimes::new().set_modified(SystemTime::now()));
        Some(data)
    }
    pub fn has_bmp(self, key: &str, [w, h]: Size) -> Option<PathBuf> {
        let p = self.bmp_path(key).ok()?;
        let f = File::open(&p).ok()?;
        let expected = w as u64 * h as u64 * 4 + 54;
        if f.metadata().ok()?.len() != expected {
            return None;
        }
        let _ = f.set_times(FileTimes::new().set_modified(SystemTime::now()));
        Some(p)
    }
    pub fn write_bmp(self, key: &str, size: Size, data: &[u8]) -> Result<PathBuf> {
        let p = self.bmp_path(key)?;
        bmp(&p, size, data)?;
        let _ = self.stats(true);
        Ok(p)
    }
    pub fn write(self, key: &str, data: &[u8]) -> Result<()> {
        atomic(&self.path(key)?, &[blake3::hash(data).as_bytes(), data])?;
        self.stats(true)?;
        Ok(())
    }
    fn stats(self, prune: bool) -> Result<Value> {
        let budget: u64 = match self {
            Self::Frames => 1024,
            Self::Thumbs => 128,
        } << 20;
        let mut files = Vec::new();
        let mut bytes = 0;
        let dir = self.dir()?;
        if dir.exists() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let ext = entry.path().extension().and_then(|s| s.to_str()).map(str::to_owned);
                if !matches!(ext.as_deref(), Some("raw" | "bmp")) {
                    continue;
                }
                let Ok(m) = entry.metadata() else { continue };
                bytes += m.len();
                files.push((m.modified()?, entry.path(), m.len()));
            }
        }
        let mut count = files.len();
        if prune && bytes > budget {
            files.sort_unstable();
            for (_, p, len) in files {
                if bytes <= budget {
                    break;
                }
                match fs::remove_file(p) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                    _ => {
                        bytes -= len;
                        count -= 1;
                    }
                }
            }
        }
        Ok(json!({"bytes":bytes,"files":count,"budget":budget}))
    }
}
pub fn stats(prune: bool) -> Result<Value> {
    Ok(json!({"frames":Kind::Frames.stats(prune)?,"thumbs":Kind::Thumbs.stats(prune)?}))
}

// The frame is little-endian XRGB8888, also the BMP pixel layout.
pub fn bmp(path: &Path, [w, h]: Size, data: &[u8]) -> Result<()> {
    ensure!(data.len() == w as usize * h as usize * 4, "invalid frame");
    let mut header = [0u8; 54];
    header[0..2].copy_from_slice(b"BM");
    for (offset, value) in [
        (2, data.len() as u32 + 54),
        (10, 54),
        (14, 40),
        (18, w),
        (22, h.wrapping_neg()),
        (26, 1 | (32 << 16)),
        (34, data.len() as u32),
    ] {
        header[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    atomic(path, &[&header, data])
}
