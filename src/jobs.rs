use crate::{
    cache::{self, Kind},
    crop::{self, Crop, Size, Store},
    decode::{self, Source},
    ipc::{self, Request},
    output::Output,
    render,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Instant,
};
use tempfile::TempPath;

type Task = Box<dyn FnOnce() + Send>;

#[derive(Default)]
pub struct Queue {
    // 0 = set/edit_render/crop, 1 = prepare/edit_begin, 2 = thumb/prewarm
    tasks: Mutex<[VecDeque<Task>; 3]>,
    ready: Condvar,
}

impl Queue {
    pub fn start() -> Arc<Self> {
        let pool = Arc::new(Self::default());
        // 2 dedicated interactive workers (priorities 0..=1) so `set` / `edit_begin`
        // NEVER stall behind a burst of background gallery thumbnails or prewarms.
        for interactive_only in [true, false, false] {
            let pool = pool.clone();
            thread::spawn(move || {
                loop {
                    let task = {
                        let mut tasks = pool.tasks.lock().unwrap();
                        loop {
                            let max_p = if interactive_only { 2 } else { 3 };
                            if let Some(job) =
                                tasks[..max_p].iter_mut().find_map(|q| q.pop_front())
                            {
                                break job;
                            }
                            tasks = pool.ready.wait(tasks).unwrap();
                        }
                    };
                    task();
                }
            });
        }
        pool
    }
    pub fn submit(&self, priority: usize, job: impl FnOnce() + Send + 'static) {
        self.tasks.lock().unwrap()[priority].push_back(Box::new(job));
        self.ready.notify_all();
    }
}

#[derive(Clone, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
}
impl FileStamp {
    fn of(path: &Path) -> Result<Self> {
        let m = fs::metadata(path).context("stat wallpaper")?;
        Ok(Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
        })
    }
}

struct HotFrame {
    data: Arc<Vec<u8>>,
    touched: Instant,
}

type Cell = OnceLock<Result<Source, String>>;
#[derive(Clone)]
pub struct Pin {
    pub path: String,
    pub digest: String,
    cell: Arc<Cell>,
}
impl Pin {
    fn source(&self) -> Result<&Source> {
        self.cell
            .get()
            .context("no decoded source")?
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{e}"))
    }
}

#[derive(Default)]
pub struct Decodes {
    cells: Mutex<HashMap<(String, bool), Weak<Cell>>>,
    stamps: Mutex<HashMap<PathBuf, (FileStamp, String)>>,
    hot: Mutex<HashMap<String, HotFrame>>,
}

impl Decodes {
    fn digest_for(&self, path: &Path) -> Result<(String, Option<Vec<u8>>)> {
        let stamp = FileStamp::of(path)?;
        if let Some((prev, digest)) = self.stamps.lock().unwrap().get(path)
            && *prev == stamp
        {
            return Ok((digest.clone(), None));
        }
        let bytes = fs::read(path).context("read wallpaper")?;
        let digest = blake3::hash(&bytes).to_hex().to_string();
        let mut map = self.stamps.lock().unwrap();
        if map.len() > 2048 {
            map.clear();
        }
        map.insert(path.to_path_buf(), (stamp, digest.clone()));
        Ok((digest, Some(bytes)))
    }

    fn hot_get(&self, key: &str, expected_len: usize) -> Option<Arc<Vec<u8>>> {
        let mut map = self.hot.lock().unwrap();
        let entry = map.get_mut(key)?;
        if entry.data.len() != expected_len {
            return None;
        }
        entry.touched = Instant::now();
        Some(entry.data.clone())
    }

    fn hot_put(&self, key: String, data: Arc<Vec<u8>>) {
        const MAX_FRAMES: usize = 8;
        const MAX_BYTES: usize = 128 << 20;
        let mut map = self.hot.lock().unwrap();
        map.insert(
            key.clone(),
            HotFrame {
                data,
                touched: Instant::now(),
            },
        );
        while map.len() > MAX_FRAMES
            || map.values().map(|v| v.data.len()).sum::<usize>() > MAX_BYTES
        {
            let Some(oldest) = map
                .iter()
                .filter(|(k, _)| **k != key)
                .min_by_key(|(_, v)| v.touched)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            map.remove(&oldest);
        }
    }

    fn load(
        &self,
        path: &str,
        digest: &str,
        bytes: &mut Option<Vec<u8>>,
        thumb: bool,
    ) -> Result<Pin> {
        let cell = {
            let mut map = self.cells.lock().unwrap();
            map.retain(|_, v| v.strong_count() > 0);
            let entry = map.entry((digest.into(), thumb)).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let c = Arc::new(Cell::new());
                *entry = Arc::downgrade(&c);
                c
            })
        };
        if cell.get().is_none() {
            let buf = match bytes.as_ref() {
                Some(b) => b,
                None => {
                    *bytes = Some(fs::read(path).context("read wallpaper")?);
                    bytes.as_ref().unwrap()
                }
            };
            cell.get_or_init(|| decode::decode(buf, thumb).map_err(|e| format!("{e:#}")));
        }
        let pin = Pin {
            path: path.into(),
            digest: digest.into(),
            cell,
        };
        pin.source()?;
        Ok(pin)
    }
}

pub struct Frame {
    pub output: Output,
    pub data: Arc<Vec<u8>>,
    pub crop: Option<Crop>,
    pub hit: bool,
    pub preview: Option<TempPath>,
    pub persistent_preview: Option<PathBuf>,
}
impl Frame {
    pub fn preview_path(&self) -> Option<String> {
        self.preview
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| {
                self.persistent_preview
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
            })
    }
    pub fn describe(&self) -> Value {
        json!({"output":self.output.name,"width":self.output.width,"height":self.output.height,
            "cache_hit":self.hit,"crop":self.crop,"preview":self.preview_path()})
    }
}
pub struct Product {
    pub result: Value,
    pub frames: Vec<Frame>,
    pub pin: Option<Pin>,
}

fn preview(size: Size, data: &[u8]) -> Result<TempPath> {
    let path = tempfile::Builder::new()
        .prefix("preview-")
        .suffix(".bmp")
        .tempfile_in(ipc::runtime()?)?
        .into_temp_path();
    cache::bmp(&path, size, data)?;
    Ok(path)
}

fn preview_output(req: &Request) -> Result<Output> {
    let thumb = req.op == "thumb";
    let width = req.width.unwrap_or(if thumb { 320 } else { 960 });
    let height = req.height.unwrap_or(if thumb { 180 } else { 540 });
    crop::validate([width, height])?;
    Ok(Output {
        id: 0,
        name: req.output.clone(),
        width,
        height,
        logical: [width, height],
        scale: 1.,
        aspect: crop::aspect([width, height]),
    })
}

pub fn run(
    req: &Request,
    mut outputs: Vec<Output>,
    pool: &Decodes,
    mut pin: Option<Pin>,
    stop: &AtomicBool,
) -> Result<Product> {
    let check = || {
        ensure!(!stop.load(Ordering::Relaxed), "cancelled");
        Ok::<_, anyhow::Error>(())
    };
    check()?;
    let op = req.op.as_str();
    let thumb = op == "thumb";
    let edit = op == "edit_render";
    let mut bytes: Option<Vec<u8>> = None;
    let digest = if let Some(p) = &pin {
        p.digest.clone()
    } else {
        let p = Path::new(&req.path);
        ensure!(p.is_absolute(), "absolute path required");
        let (d, b) = pool.digest_for(p)?;
        bytes = b;
        d
    };
    let mut product = Product {
        result: json!({"digest":digest}),
        frames: vec![],
        pin: None,
    };
    if op == "edit_begin" {
        let pin = pool.load(&req.path, &digest, &mut bytes, false)?;
        let src = pin.source()?;
        product.result["source"] = json!(src.info);
        if req.preview.unwrap_or(false) {
            let max_dim = req.width.unwrap_or(2048).clamp(256, 4096);
            let [sw, sh] = src.size();
            let scale = (max_dim as f64 / sw.max(sh) as f64).min(1.);
            let pw = ((sw as f64 * scale).round() as u32).max(1);
            let ph = ((sh as f64 * scale).round() as u32).max(1);
            let proxy_key = blake3::hash(&serde_json::to_vec(&("v2-proxy", &digest, pw, ph))?)
                .to_hex()
                .to_string();
            let (temp_bmp, cached_bmp) = if let Some(p) = Kind::Thumbs.has_bmp(&proxy_key, [pw, ph])
            {
                (None, Some(p))
            } else {
                let opt = render::Options {
                    mode: render::Mode::Stretch,
                    use_crops: false,
                    ..Default::default()
                };
                let data = render::render(src, [pw, ph], &opt, None)?;
                let bmp_path = Kind::Thumbs.write_bmp(&proxy_key, [pw, ph], &data).ok();
                if bmp_path.is_some() {
                    (None, bmp_path)
                } else {
                    (Some(preview([pw, ph], &data)?), None)
                }
            };
            let proxy_str = temp_bmp
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .or_else(|| cached_bmp.as_ref().map(|p| p.to_string_lossy().into_owned()))
                .unwrap_or_default();
            product.result["proxy"] = json!(proxy_str);
            product.result["proxy_size"] = json!([pw, ph]);
            product.frames.push(Frame {
                output: Output {
                    id: 0,
                    name: "proxy".into(),
                    width: pw,
                    height: ph,
                    logical: [pw, ph],
                    scale: 1.,
                    aspect: crop::aspect([pw, ph]),
                },
                data: Arc::new(Vec::new()),
                crop: None,
                hit: cached_bmp.is_some(),
                preview: temp_bmp,
                persistent_preview: cached_bmp,
            });
        }
        product.pin = Some(pin);
        return Ok(product);
    }
    if thumb || edit {
        outputs = vec![preview_output(req)?];
    }
    ensure!(!outputs.is_empty(), "no matching output");
    let targets: Vec<_> = outputs
        .iter()
        .map(|o| {
            (
                if req.output == "all" {
                    "all".into()
                } else {
                    o.name.clone()
                },
                o.size(),
            )
        })
        .collect();
    let explicit = req.options.explicit()?;
    if op == "crop_set" || op == "crop_delete" {
        let crop = if op == "crop_set" {
            let mut c = explicit.unwrap_or_default();
            c.enabled = req.enabled.unwrap_or(c.enabled);
            Some(c)
        } else {
            None
        };
        check()?;
        Store::update(&digest, &targets, crop)?;
    }
    let store = Store::load()?;
    if op.starts_with("crop_") {
        product.result["crops"]=Value::Array(targets.iter().map(|(name,size)|json!({"output":name,"aspect":crop::aspect(*size),"crop":store.get(&digest,name,*size)})).collect());
        return Ok(product);
    }
    let kind = if thumb { Kind::Thumbs } else { Kind::Frames };
    for output in outputs {
        check()?;
        let size = output.size();
        crop::validate(size)?;
        let saved = if req.options.use_crops && explicit.is_none() && req.options.rect.is_none() {
            store.get(&digest, &output.name, size).filter(|c| c.enabled)
        } else {
            None
        };
        let hash = blake3::hash(&serde_json::to_vec(&(
            "v1",
            &digest,
            size,
            &req.options,
            saved,
            thumb,
        ))?);
        let key = hash.to_hex().to_string();

        // Fast persistent BMP path for thumbnails: zero temp files, zero leaks, <0.2 ms warm hit.
        if thumb {
            if let Some(p) = Kind::Thumbs.has_bmp(&key, size) {
                product.frames.push(Frame {
                    output,
                    data: Arc::new(Vec::new()),
                    hit: true,
                    preview: None,
                    persistent_preview: Some(p),
                    crop: explicit.or(saved),
                });
                continue;
            }
            if pin.is_none() {
                pin = Some(pool.load(&req.path, &digest, &mut bytes, true)?);
            }
            check()?;
            let data = render::render(pin.as_ref().unwrap().source()?, size, &req.options, saved)?;
            check()?;
            let bmp_path = Kind::Thumbs.write_bmp(&key, size, &data)?;
            product.frames.push(Frame {
                output,
                data: Arc::new(Vec::new()),
                hit: false,
                preview: None,
                persistent_preview: Some(bmp_path),
                crop: explicit.or(saved),
            });
            continue;
        }

        let expected_len = size[0] as usize * size[1] as usize * 4;
        // For `prewarm`, always verify on-disk integrity (supports self-healing corrupt cache files).
        let ram_hit = if !edit && op != "prewarm" {
            pool.hot_get(&key, expected_len)
        } else {
            None
        };
        let (data, hit) = if let Some(ram) = ram_hit {
            (ram, true)
        } else if !edit && let Some(disk) = kind.read(&key, size) {
            let arc = Arc::new(disk);
            pool.hot_put(key.clone(), arc.clone());
            (arc, true)
        } else {
            if pin.is_none() {
                pin = Some(pool.load(&req.path, &digest, &mut bytes, false)?);
            }
            check()?;
            let rendered =
                Arc::new(render::render(pin.as_ref().unwrap().source()?, size, &req.options, saved)?);
            check()?;
            if !edit {
                pool.hot_put(key.clone(), rendered.clone());
                if op == "prewarm" {
                    kind.write(&key, &rendered)?;
                } else {
                    // Persist to SSD off the interactive critical path.
                    let bg_key = key.clone();
                    let bg_data = rendered.clone();
                    thread::spawn(move || {
                        let _ = kind.write(&bg_key, &bg_data);
                    });
                }
            }
            (rendered, false)
        };
        let bmp = if edit || (op == "prepare" && req.preview.unwrap_or(true)) {
            Some(preview(size, &data)?)
        } else {
            None
        };
        product.frames.push(Frame {
            output,
            data,
            hit,
            preview: bmp,
            persistent_preview: None,
            crop: explicit.or(saved),
        });
    }
    product.result["frames"] = Value::Array(product.frames.iter().map(Frame::describe).collect());
    if let Some(p) = product.frames.first().and_then(Frame::preview_path) {
        product.result["preview"] = json!(p);
    }
    Ok(product)
}
