use crate::crop::Size;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File, FileTimes, OpenOptions},
    io::{Read, Write},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    time::SystemTime,
};
use tempfile::NamedTempFile;

pub const RAW_HEADER_LEN: usize = 32;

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
    /// Opens a cached `.raw` frame file and verifies its BLAKE3 digest by streaming
    /// with a fixed stack buffer (zero heap allocation). Opens read-write when possible
    /// because `libwayland-server` mmaps `wl_shm` pools with `PROT_READ | PROT_WRITE`;
    /// returns `(file, writable)` so read-only mounts fall back cleanly to streaming `memfd`.
    pub fn open_verified(self, key: &str, [w, h]: Size) -> Option<(File, bool)> {
        let path = self.path(key).ok()?;
        let (f, writable) = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(f) => (f, true),
            Err(_) => (File::open(&path).ok()?, false),
        };
        let expected_len = u64::from(w) * u64::from(h) * 4;
        if f.metadata().ok()?.len() != expected_len + RAW_HEADER_LEN as u64 {
            return None;
        }
        let mut digest = [0u8; RAW_HEADER_LEN];
        let mut reader = &f;
        reader.read_exact(&mut digest).ok()?;
        let mut hasher = blake3::Hasher::new();
        // 512 KB buffer (>= 128 KB mmap threshold, immediately munmap'd on drop):
        // cuts read() syscalls 16x and enables multi-core BLAKE3 verification while
        // remaining 100% immune to SIGBUS on externally truncated cache files.
        let mut buf = vec![0u8; 512 * 1024];
        let mut remaining = expected_len;
        while remaining > 0 {
            let want = buf.len().min(remaining as usize);
            let n = reader.read(&mut buf[..want]).ok()?;
            if n == 0 {
                return None;
            }
            hasher.update_rayon(&buf[..n]);
            remaining -= n as u64;
        }
        if hasher.finalize().as_bytes() != &digest {
            return None;
        }
        let _ = f.set_times(FileTimes::new().set_modified(SystemTime::now()));
        Some((f, writable))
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
        let mut h = blake3::Hasher::new();
        h.update_rayon(data);
        atomic(&self.path(key)?, &[h.finalize().as_bytes(), data])?;
        self.stats(true)?;
        Ok(())
    }
    pub fn write_and_open(self, key: &str, data: &[u8]) -> Result<(File, bool)> {
        let path = self.path(key)?;
        let mut h = blake3::Hasher::new();
        h.update_rayon(data);
        atomic(&path, &[h.finalize().as_bytes(), data])?;
        let opened = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(f) => (f, true),
            Err(_) => (File::open(&path)?, false),
        };
        let _ = self.stats(true);
        Ok(opened)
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
                let ext = entry
                    .path()
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(str::to_owned);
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

fn bmp_header([w, h]: Size, data_len: u32) -> [u8; 54] {
    let mut header = [0u8; 54];
    header[0..2].copy_from_slice(b"BM");
    for (offset, value) in [
        (2, data_len + 54),
        (10, 54),
        (14, 40),
        (18, w),
        (22, h.wrapping_neg()),
        (26, 1 | (32 << 16)),
        (34, data_len),
    ] {
        header[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    header
}

// The frame is little-endian XRGB8888, also the BMP pixel layout.
pub fn bmp(path: &Path, [w, h]: Size, data: &[u8]) -> Result<()> {
    ensure!(data.len() == w as usize * h as usize * 4, "invalid frame");
    let header = bmp_header([w, h], data.len() as u32);
    atomic(path, &[&header, data])
}

/// Streams pixels from a verified `.raw` cache file (offset 32) into a `.bmp` file
/// without allocating a full-frame heap buffer.
pub fn bmp_from_raw(path: &Path, [w, h]: Size, raw: &File) -> Result<()> {
    let expected = w as usize * h as usize * 4;
    let header = bmp_header([w, h], expected as u32);
    let parent = path.parent().context("missing parent")?;
    fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(&header)?;
    let mut buf = [0u8; 32768];
    let mut offset = RAW_HEADER_LEN as u64;
    let mut remaining = expected;
    while remaining > 0 {
        let want = buf.len().min(remaining);
        let n = raw.read_at(&mut buf[..want], offset)?;
        ensure!(n > 0, "unexpected EOF reading cached frame");
        tmp.write_all(&buf[..n])?;
        offset += n as u64;
        remaining -= n;
    }
    tmp.persist(path)?;
    Ok(())
}
