use crate::{
    buffer::FrameData,
    cache::{self, Kind, RAW_HEADER_LEN},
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
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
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
        // 1 dedicated interactive worker (priorities 0..=1) + 1 general worker (0..=2)
        // so `set` / `edit_begin` / `edit_render` never stall behind gallery thumbnails
        // while keeping thread/arena overhead minimal.
        for interactive_only in [true, false] {
            let pool = pool.clone();
            thread::spawn(move || {
                loop {
                    let task = {
                        let mut tasks = pool.tasks.lock().unwrap();
                        loop {
                            let max_p = if interactive_only { 2 } else { 3 };
                            if let Some(job) = tasks[..max_p].iter_mut().find_map(|q| q.pop_front())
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

/// Serializes heavy cold decodes (+ renders) to 1 at a time so concurrent 12 MP HEIC
/// decodes cannot multiply peak RSS or thrash CPU cores. Interactive jobs jump ahead
/// of queued background jobs (`thumb` / `prewarm`).
#[derive(Default)]
struct DecodeGate {
    state: Mutex<DecodeGateState>,
    cv: Condvar,
}

#[derive(Default)]
struct DecodeGateState {
    busy: bool,
    interactive_waiters: usize,
}

struct DecodeGuard<'a>(&'a DecodeGate);

impl Drop for DecodeGuard<'_> {
    fn drop(&mut self) {
        let mut s = self.0.state.lock().unwrap();
        s.busy = false;
        self.0.cv.notify_all();
    }
}

impl DecodeGate {
    fn lock(&self, interactive: bool) -> DecodeGuard<'_> {
        let mut s = self.state.lock().unwrap();
        if interactive {
            s.interactive_waiters += 1;
            while s.busy {
                s = self.cv.wait(s).unwrap();
            }
            s.interactive_waiters -= 1;
            s.busy = true;
        } else {
            while s.busy || s.interactive_waiters > 0 {
                s = self.cv.wait(s).unwrap();
            }
            s.busy = true;
        }
        DecodeGuard(self)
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

struct WriteJob {
    kind: Kind,
    key: String,
    data: Arc<Vec<u8>>,
}

pub struct Decodes {
    cells: Mutex<HashMap<(String, bool), Weak<Cell>>>,
    stamps: Mutex<HashMap<PathBuf, (FileStamp, String)>>,
    decode_gate: DecodeGate,
    writer: SyncSender<WriteJob>,
}

impl Default for Decodes {
    fn default() -> Self {
        Self::new()
    }
}

impl Decodes {
    pub fn new() -> Self {
        // Single persistent bounded background cache writer (max 2 pending frames)
        // instead of spawning unbounded OS threads per render.
        let (tx, rx) = mpsc::sync_channel::<WriteJob>(2);
        thread::spawn(move || {
            for job in rx {
                let _ = job.kind.write(&job.key, &job.data);
                drop(job);
            }
        });
        Self {
            cells: Mutex::new(HashMap::new()),
            stamps: Mutex::new(HashMap::new()),
            decode_gate: DecodeGate::default(),
            writer: tx,
        }
    }

    fn write_bg(&self, kind: Kind, key: String, data: Arc<Vec<u8>>) {
        let _ = self.writer.try_send(WriteJob { kind, key, data });
    }

    fn digest_for(&self, path: &Path) -> Result<(String, Option<Vec<u8>>)> {
        let stamp = FileStamp::of(path)?;
        if let Some((prev, digest)) = self.stamps.lock().unwrap().get(path)
            && *prev == stamp
        {
            return Ok((digest.clone(), None));
        }
        let bytes = fs::read(path).context("read wallpaper")?;
        let mut hasher = blake3::Hasher::new();
        hasher.update_rayon(&bytes);
        let digest = hasher.finalize().to_hex().to_string();
        let mut map = self.stamps.lock().unwrap();
        if map.len() > 2048 {
            map.clear();
        }
        map.insert(path.to_path_buf(), (stamp, digest.clone()));
        Ok((digest, Some(bytes)))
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
        // Release compressed source bytes immediately after decode.
        *bytes = None;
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
    pub data: FrameData,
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

fn preview_from_raw(size: Size, raw: &File) -> Result<TempPath> {
    let path = tempfile::Builder::new()
        .prefix("preview-")
        .suffix(".bmp")
        .tempfile_in(ipc::runtime()?)?
        .into_temp_path();
    cache::bmp_from_raw(&path, size, raw)?;
    Ok(path)
}

fn cached_frame_data(file: File, writable: bool, [w, h]: Size) -> Result<FrameData> {
    let pool_size = i32::try_from(w as usize * h as usize * 4 + RAW_HEADER_LEN)?;
    Ok(FrameData::File {
        file,
        offset: RAW_HEADER_LEN as i32,
        pool_size,
        writable,
    })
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
    let interactive = !matches!(op, "thumb" | "prewarm");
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
        let _gate = pool.decode_gate.lock(true);
        check()?;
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
                .or_else(|| {
                    cached_bmp
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned())
                })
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
                data: FrameData::Empty,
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
        product.result["crops"] = Value::Array(
            targets
                .iter()
                .map(|(name, size)| {
                    json!({"output":name,"aspect":crop::aspect(*size),"crop":store.get(&digest,name,*size)})
                })
                .collect(),
        );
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
                    data: FrameData::Empty,
                    hit: true,
                    preview: None,
                    persistent_preview: Some(p),
                    crop: explicit.or(saved),
                });
                continue;
            }
            let _gate = pool.decode_gate.lock(false);
            check()?;
            if let Some(p) = Kind::Thumbs.has_bmp(&key, size) {
                product.frames.push(Frame {
                    output,
                    data: FrameData::Empty,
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
                data: FrameData::Empty,
                hit: false,
                preview: None,
                persistent_preview: Some(bmp_path),
                crop: explicit.or(saved),
            });
            continue;
        }

        // Fast zero-heap path for warm disk cache hits: verify BLAKE3 streaming and
        // pass the cache file fd directly to wl_shm (zero daemon RSS, zero copy).
        if !edit && let Some((file, writable)) = kind.open_verified(&key, size) {
            let bmp = if op == "prepare" && req.preview.unwrap_or(true) {
                Some(preview_from_raw(size, &file)?)
            } else {
                None
            };
            let data = if op == "prewarm" {
                FrameData::Empty
            } else {
                cached_frame_data(file, writable, size)?
            };
            product.frames.push(Frame {
                output,
                data,
                hit: true,
                preview: bmp,
                persistent_preview: None,
                crop: explicit.or(saved),
            });
            continue;
        }

        // Cold render path: serialize heavy decode + render (skip gate for `edit_render`
        // since its source is already decoded and pinned).
        let _gate = if edit {
            None
        } else {
            Some(pool.decode_gate.lock(interactive))
        };
        check()?;
        if !edit && let Some((file, writable)) = kind.open_verified(&key, size) {
            let bmp = if op == "prepare" && req.preview.unwrap_or(true) {
                Some(preview_from_raw(size, &file)?)
            } else {
                None
            };
            let data = if op == "prewarm" {
                FrameData::Empty
            } else {
                cached_frame_data(file, writable, size)?
            };
            product.frames.push(Frame {
                output,
                data,
                hit: true,
                preview: bmp,
                persistent_preview: None,
                crop: explicit.or(saved),
            });
            continue;
        }
        if pin.is_none() {
            pin = Some(pool.load(&req.path, &digest, &mut bytes, false)?);
        }
        check()?;
        let rendered = render::render(pin.as_ref().unwrap().source()?, size, &req.options, saved)?;
        check()?;
        let bmp = if edit || (op == "prepare" && req.preview.unwrap_or(true)) {
            Some(preview(size, &rendered)?)
        } else {
            None
        };
        let data = match op {
            "edit_render" => FrameData::Empty,
            "prewarm" => {
                kind.write(&key, &rendered)?;
                FrameData::Empty
            }
            "prepare" => match kind.write_and_open(&key, &rendered) {
                Ok((file, writable)) => cached_frame_data(file, writable, size)?,
                Err(_) => FrameData::Owned(Arc::new(rendered)),
            },
            _ => {
                let arc = Arc::new(rendered);
                pool.write_bg(kind, key, arc.clone());
                FrameData::Owned(arc)
            }
        };
        product.frames.push(Frame {
            output,
            data,
            hit: false,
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
