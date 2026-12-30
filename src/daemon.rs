use crate::{
    buffer::FrameData,
    crop,
    ipc::{self, Replies, Request, reply},
    jobs::{self, Decodes, Product, Queue},
    output::{Display, Output},
    render::{self, Options},
    state::{Entry, State},
};
use anyhow::{Context, Result, bail, ensure};
use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    os::fd::OwnedFd,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
    },
    time::{Duration, Instant},
};
use wayland_client::{Connection, QueueHandle};

enum Event {
    Client(Box<Request>, Replies),
    Complete(u64, Result<Product>),
}
#[derive(Clone)]
struct Bus {
    tx: Sender<Event>,
    wake: Arc<OwnedFd>,
}
impl Bus {
    fn send(&self, event: Event) {
        if self.tx.send(event).is_ok() {
            let _ = rustix::io::write(&self.wake, &1u64.to_ne_bytes());
        }
    }
}
struct Pending {
    req: Request,
    tx: Replies,
    stop: Arc<AtomicBool>,
    outputs: Vec<Output>,
    start: Instant,
    persist: bool,
    restore_batch: Option<u64>,
}
struct RestoreBatch {
    id: Value,
    tx: Replies,
    remaining: usize,
    restored: Vec<String>,
    skipped: Vec<Value>,
}
struct Held {
    req: Request,
    product: Product,
    touched: Instant,
}
struct App {
    bus: Bus,
    pool: Arc<Queue>,
    decodes: Arc<Decodes>,
    outputs: Vec<Output>,
    current: BTreeMap<String, Value>,
    settings: HashMap<String, Entry>,
    subscribers: Vec<Replies>,
    generation: u64,
    pending: BTreeMap<u64, Pending>,
    restores: BTreeMap<u64, RestoreBatch>,
    held: BTreeMap<String, Held>,
}
fn set_request(output: String, path: String, options: Options) -> Request {
    Request {
        op: "set".into(),
        id: Value::Null,
        path,
        output,
        token: String::new(),
        target: Value::Null,
        width: None,
        height: None,
        enabled: None,
        preview: None,
        options,
    }
}
struct Screen<'a> {
    display: &'a Display,
    q: &'a QueueHandle<Display>,
    conn: &'a Connection,
}
impl App {
    fn snapshot(&self) -> Value {
        json!({"outputs":self.outputs,"current":self.current})
    }
    fn notify(&mut self, event: &str) {
        let mut v = self.snapshot();
        v["event"] = json!(event);
        self.subscribers.retain(|tx| tx.try_send(v.clone()).is_ok());
    }
    fn refresh(&mut self, outputs: Vec<Output>, screen: &Screen) {
        if outputs == self.outputs {
            return;
        }
        let old = std::mem::replace(&mut self.outputs, outputs.clone());
        self.current.retain(|name, _| {
            self.outputs
                .iter()
                .any(|o| &o.name == name && old.contains(o))
        });
        self.notify("outputs");
        for o in outputs {
            if !old.contains(&o)
                && let Some(entry) = self
                    .settings
                    .get(&o.name)
                    .or_else(|| self.settings.get("all"))
                    .cloned()
            {
                match entry {
                    Entry::Set { path, options } => {
                        if Path::new(&path).is_file() {
                            let req = set_request(o.name, path, options);
                            let _ = self.submit(req, mpsc::sync_channel(1).0, false, None);
                        } else {
                            eprintln!("wallpix: skipping missing wallpaper for {}: {path}", o.name);
                        }
                    }
                    Entry::Clear { color } => {
                        if let Err(e) = self.apply_clear(screen, &o.name, &color, false) {
                            eprintln!("wallpix: failed to restore color for {}: {e:#}", o.name);
                        }
                    }
                }
            }
        }
    }
    fn expire(&mut self) {
        self.held.retain(|_, h| {
            h.touched.elapsed()
                < Duration::from_secs(if h.product.pin.is_some() { 180 } else { 30 })
        });
    }
    fn hold(&mut self, key: String, held: Held) {
        // Keep only 1 active edit_begin Pin at a time so decoded 12 MP sources never stack.
        if held.product.pin.is_some() {
            let stale: Vec<String> = self
                .held
                .iter()
                .filter(|(_, v)| v.product.pin.is_some())
                .map(|(k, _)| k.clone())
                .collect();
            for old in stale {
                self.held.remove(&old);
                for p in self.pending.values().filter(|p| p.req.token == old) {
                    p.stop.store(true, Ordering::Relaxed);
                }
            }
        }
        // Drop stale previous `prepare` tokens targeting the same or overlapping outputs.
        if held.req.op == "prepare" {
            let new_outputs: Vec<&Output> = held.product.frames.iter().map(|f| &f.output).collect();
            self.held.retain(|_, v| {
                if v.req.op != "prepare" {
                    return true;
                }
                !(v.req.output == held.req.output
                    || v.product
                        .frames
                        .iter()
                        .any(|f| new_outputs.contains(&&f.output)))
            });
        }
        self.held.insert(key.clone(), held);
        // Enforce strict per-category caps:
        // - at most 2 prepared tokens (<= 32 MB total fallback heap; 0 MB when file-backed)
        // - at most 4 edit_render temp previews
        // - at most 8 held entries overall
        loop {
            let prepare_count = self.held.values().filter(|v| v.req.op == "prepare").count();
            let prepare_bytes: usize = self
                .held
                .values()
                .filter(|v| v.req.op == "prepare")
                .map(|v| {
                    v.product
                        .frames
                        .iter()
                        .map(|f| f.data.heap_bytes())
                        .sum::<usize>()
                })
                .sum();
            if prepare_count > 2 || prepare_bytes > (32 << 20) {
                let Some(oldest) = self
                    .held
                    .iter()
                    .filter(|(k, v)| **k != key && v.req.op == "prepare")
                    .min_by_key(|(_, v)| v.touched)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.held.remove(&oldest);
                continue;
            }
            let edit_render_count = self
                .held
                .values()
                .filter(|v| v.req.op == "edit_render")
                .count();
            if edit_render_count > 4 {
                let Some(oldest) = self
                    .held
                    .iter()
                    .filter(|(k, v)| **k != key && v.req.op == "edit_render")
                    .min_by_key(|(_, v)| v.touched)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.held.remove(&oldest);
                continue;
            }
            if self.held.len() > 8 {
                let Some(oldest) = self
                    .held
                    .iter()
                    .filter(|(k, _)| **k != key)
                    .min_by_key(|(_, v)| v.touched)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.held.remove(&oldest);
                continue;
            }
            break;
        }
    }
    fn supersede(&self, outputs: &[Output]) {
        for p in self.pending.values() {
            if p.req.op == "set" && p.outputs.iter().any(|o| outputs.contains(o)) {
                p.stop.store(true, Ordering::Relaxed);
            }
        }
    }
    fn record_setting(&mut self, output: &str, entry: Entry) {
        if output == "all" {
            self.settings.clear();
            self.settings.insert("all".into(), entry.clone());
        } else {
            self.settings.insert(output.into(), entry.clone());
        }
        if let Err(e) = State::record(output, entry) {
            eprintln!("wallpix: failed to save state: {e:#}");
        }
    }
    fn apply_clear(
        &mut self,
        screen: &Screen,
        target: &str,
        color: &str,
        persist: bool,
    ) -> Result<Vec<String>> {
        let rgb = render::parse_color(color)?;
        let outputs: Vec<_> = self
            .outputs
            .iter()
            .filter(|o| target == "all" || target == o.name)
            .cloned()
            .collect();
        ensure!(!outputs.is_empty(), "no matching output");
        self.supersede(&outputs);
        for o in &outputs {
            crop::validate(o.size())?;
            screen.display.attach(screen.q, o, &FrameData::Solid(rgb))?;
        }
        screen.conn.flush()?;
        if persist {
            self.record_setting(
                target,
                Entry::Clear {
                    color: color.to_owned(),
                },
            );
        }
        let mut names = Vec::with_capacity(outputs.len());
        for o in &outputs {
            self.current.insert(
                o.name.clone(),
                json!({
                    "color": color,
                    "width": o.width,
                    "height": o.height,
                }),
            );
            names.push(o.name.clone());
        }
        self.notify("changed");
        Ok(names)
    }
    fn present(
        &mut self,
        screen: &Screen,
        req: &Request,
        product: &Product,
        persist: bool,
    ) -> Result<()> {
        ensure!(
            product
                .frames
                .iter()
                .all(|f| self.outputs.contains(&f.output)),
            "outputs changed, prepare again"
        );
        for f in &product.frames {
            screen.display.attach(screen.q, &f.output, &f.data)?;
        }
        screen.conn.flush()?;
        if persist {
            self.record_setting(
                &req.output,
                Entry::Set {
                    path: req.path.clone(),
                    options: req.options.clone(),
                },
            );
        }
        for f in &product.frames {
            let name = &f.output.name;
            self.current.insert(name.clone(),json!({"path":req.path,"digest":product.result["digest"],"mode":req.options.mode,
                "color":req.options.color,"crop":f.crop,"rect":req.options.rect,"width":f.output.width,"height":f.output.height}));
        }
        self.notify("changed");
        Ok(())
    }
    fn handle(&mut self, req: Request, tx: &Replies, screen: &Screen) -> Result<Option<Value>> {
        let result = match req.op.as_str() {
            "get" => self.snapshot(),
            "outputs" => json!({"outputs":self.outputs}),
            "subscribe" => {
                self.subscribers.push(tx.clone());
                self.snapshot()
            }
            "release" | "edit_cancel" => {
                if req.op == "release" && req.token.starts_with("cached-") {
                    return Ok(Some(json!({})));
                }
                let held = self.held.get(&req.token).context("unknown token")?;
                ensure!(
                    req.op != "edit_cancel" || held.product.pin.is_some(),
                    "not an edit"
                );
                self.held.remove(&req.token);
                for p in self.pending.values().filter(|p| p.req.token == req.token) {
                    p.stop.store(true, Ordering::Relaxed);
                }
                json!({})
            }
            "cancel" => {
                ensure!(!req.target.is_null(), "target request id required");
                let mut count = 0;
                for p in self.pending.values().filter(|p| p.req.id == req.target) {
                    p.stop.store(true, Ordering::Relaxed);
                    count += 1;
                }
                json!({"cancelled":count})
            }
            "commit" => {
                ensure!(
                    self.held
                        .get(&req.token)
                        .is_some_and(|h| h.req.op == "prepare"),
                    "unknown prepared token"
                );
                let held = self.held.remove(&req.token).unwrap();
                let outputs: Vec<_> = held
                    .product
                    .frames
                    .iter()
                    .map(|f| f.output.clone())
                    .collect();
                self.supersede(&outputs);
                self.present(screen, &held.req, &held.product, true)?;
                self.snapshot()
            }
            "clear" => {
                let cleared = self.apply_clear(screen, &req.output, &req.options.color, true)?;
                let mut snap = self.snapshot();
                snap["color"] = json!(req.options.color);
                snap["cleared"] = json!(cleared);
                snap
            }
            "restore" => {
                let state = State::load()?;
                let outputs: Vec<_> = self
                    .outputs
                    .iter()
                    .filter(|o| req.output == "all" || req.output == o.name)
                    .cloned()
                    .collect();
                ensure!(!outputs.is_empty(), "no matching output");
                if req.output == "all" {
                    self.settings = state.outputs.clone().into_iter().collect();
                } else if let Some(entry) = state.entry_for(&req.output) {
                    self.settings.insert(req.output.clone(), entry.clone());
                }
                self.generation += 1;
                let batch_id = self.generation;
                let mut batch = RestoreBatch {
                    id: req.id.clone(),
                    tx: tx.clone(),
                    remaining: 0,
                    restored: Vec::new(),
                    skipped: Vec::new(),
                };
                for o in outputs {
                    let Some(entry) = state.entry_for(&o.name).cloned() else {
                        continue;
                    };
                    match entry {
                        Entry::Clear { color } => {
                            match self.apply_clear(screen, &o.name, &color, false) {
                                Ok(_) => batch.restored.push(o.name),
                                Err(e) => batch
                                    .skipped
                                    .push(json!({"output": o.name, "error": format!("{e:#}")})),
                            }
                        }
                        Entry::Set { path, options } => {
                            if !Path::new(&path).is_file() {
                                batch.skipped.push(json!({
                                    "output": o.name,
                                    "path": path,
                                    "error": "file not found",
                                }));
                                continue;
                            }
                            let sub = set_request(o.name.clone(), path.clone(), options);
                            match self.submit(sub, mpsc::sync_channel(1).0, false, Some(batch_id)) {
                                Ok(()) => batch.remaining += 1,
                                Err(e) => batch.skipped.push(json!({
                                    "output": o.name,
                                    "path": path,
                                    "error": format!("{e:#}"),
                                })),
                            }
                        }
                    }
                }
                if batch.remaining == 0 {
                    let mut snap = self.snapshot();
                    snap["restored"] = json!(batch.restored);
                    snap["skipped"] = json!(batch.skipped);
                    snap
                } else {
                    self.restores.insert(batch_id, batch);
                    return Ok(None);
                }
            }
            "set" | "prepare" | "prewarm" | "thumb" | "edit_begin" | "edit_render" | "crop_get"
            | "crop_set" | "crop_delete" => {
                self.submit(req, tx.clone(), true, None)?;
                return Ok(None);
            }
            _ => bail!("unknown operation"),
        };
        Ok(Some(result))
    }
    fn submit(
        &mut self,
        mut req: Request,
        tx: Replies,
        persist: bool,
        restore_batch: Option<u64>,
    ) -> Result<()> {
        ensure!(self.pending.len() < 128, "queue full");
        let mut pin = None;
        if req.op == "edit_render" {
            let held = self
                .held
                .get_mut(&req.token)
                .context("unknown edit token")?;
            let source = held.product.pin.clone().context("not an edit")?;
            req.path = source.path.clone();
            held.touched = Instant::now();
            pin = Some(source);
            for p in self
                .pending
                .values()
                .filter(|p| p.req.token == req.token && p.req.op == "edit_render")
            {
                p.stop.store(true, Ordering::Relaxed);
            }
        }
        let outputs: Vec<_> = self
            .outputs
            .iter()
            .filter(|o| req.output == "all" || req.output == o.name)
            .cloned()
            .collect();
        if req.op == "set" {
            self.supersede(&outputs);
        }
        let priority = match req.op.as_str() {
            "prewarm" | "thumb" => 2,
            "prepare" | "edit_begin" => 1,
            _ => 0,
        };
        self.generation += 1;
        let generation = self.generation;
        let stop = Arc::new(AtomicBool::new(false));
        self.pending.insert(
            generation,
            Pending {
                req: req.clone(),
                tx,
                stop: stop.clone(),
                outputs: outputs.clone(),
                start: Instant::now(),
                persist,
                restore_batch,
            },
        );
        let decodes = self.decodes.clone();
        let bus = self.bus.clone();
        self.pool.submit(priority, move || {
            let result =
                std::panic::catch_unwind(|| jobs::run(&req, outputs, &decodes, pin, &stop))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("worker failed")));
            bus.send(Event::Complete(generation, result));
        });
        Ok(())
    }
    fn finish(
        &mut self,
        generation: u64,
        p: &Pending,
        product: Result<Product>,
        screen: &Screen,
    ) -> Result<Value> {
        ensure!(!p.stop.load(Ordering::Relaxed), "cancelled");
        let mut product = product?;
        let mut result = product.result.clone();
        match p.req.op.as_str() {
            "set" => self.present(screen, &p.req, &product, p.persist)?,
            "prepare" | "edit_begin" | "thumb" | "edit_render" => {
                if p.req.op != "prepare" {
                    for f in &mut product.frames {
                        f.data = FrameData::Empty;
                    }
                }
                let needs_hold = product.pin.is_some()
                    || p.req.op == "prepare"
                    || product.frames.iter().any(|f| f.preview.is_some());
                if needs_hold {
                    let token = format!("{}-{generation}", std::process::id());
                    result["token"] = json!(token);
                    self.hold(
                        token,
                        Held {
                            req: p.req.clone(),
                            product,
                            touched: Instant::now(),
                        },
                    );
                } else {
                    result["token"] = json!(format!("cached-{generation}"));
                }
            }
            _ => (),
        }
        result["generation"] = json!(generation);
        result["ms"] = json!(p.start.elapsed().as_secs_f64() * 1000.);
        Ok(result)
    }
    fn process(&mut self, event: Event, screen: &Screen) {
        match event {
            Event::Client(req, tx) => {
                let id = req.id.clone();
                match self.handle(*req, &tx, screen) {
                    Ok(None) => (),
                    Ok(Some(v)) => reply(&tx, &id, Ok(v)),
                    Err(e) => reply(&tx, &id, Err(e)),
                }
            }
            Event::Complete(g, result) => {
                if let Some(p) = self.pending.remove(&g) {
                    let result = self.finish(g, &p, result, screen);
                    if let Some(bid) = p.restore_batch {
                        let done = if let Some(batch) = self.restores.get_mut(&bid) {
                            match result {
                                Ok(_) => batch.restored.push(p.req.output.clone()),
                                Err(e) => batch.skipped.push(json!({
                                    "output": p.req.output,
                                    "path": p.req.path,
                                    "error": format!("{e:#}"),
                                })),
                            }
                            batch.remaining -= 1;
                            batch.remaining == 0
                        } else {
                            false
                        };
                        if done && let Some(batch) = self.restores.remove(&bid) {
                            let mut snap = self.snapshot();
                            snap["restored"] = json!(batch.restored);
                            snap["skipped"] = json!(batch.skipped);
                            reply(&batch.tx, &batch.id, Ok(snap));
                        }
                    } else {
                        reply(&p.tx, &p.req.id, result);
                    }
                }
            }
        }
    }
}

fn load_saved_settings() -> HashMap<String, Entry> {
    match State::load() {
        Ok(state) => state
            .outputs
            .into_iter()
            .filter(|(name, entry)| match entry {
                Entry::Set { path, options } => {
                    if !Path::new(path).is_file() {
                        eprintln!("wallpix: skipping missing state image for {name}: {path}");
                        return false;
                    }
                    if let Err(e) = options.explicit().and_then(|_| options.background()) {
                        eprintln!("wallpix: skipping invalid state options for {name}: {e:#}");
                        return false;
                    }
                    true
                }
                Entry::Clear { color } => {
                    if let Err(e) = render::parse_color(color) {
                        eprintln!("wallpix: skipping invalid state color for {name}: {e:#}");
                        return false;
                    }
                    true
                }
            })
            .collect(),
        Err(e) => {
            eprintln!("wallpix: failed to load saved state: {e:#}");
            HashMap::new()
        }
    }
}

pub fn run(restore: bool) -> Result<()> {
    let (_guard, listener) = ipc::bind()?;
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<Display>();
    let q = queue.handle();
    conn.display().get_registry(&q, ());
    let mut display = Display::default();
    queue.roundtrip(&mut display)?;
    display.init(&q)?;
    queue.roundtrip(&mut display)?;
    let (tx, rx) = mpsc::channel();
    let wake = Arc::new(eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?);
    let bus = Bus {
        tx,
        wake: wake.clone(),
    };
    let settings = if restore {
        load_saved_settings()
    } else {
        HashMap::new()
    };
    let mut app = App {
        bus: bus.clone(),
        pool: Queue::start(),
        decodes: Arc::default(),
        outputs: vec![],
        current: BTreeMap::new(),
        settings,
        subscribers: vec![],
        generation: 0,
        pending: BTreeMap::new(),
        restores: BTreeMap::new(),
        held: BTreeMap::new(),
    };
    ipc::serve(listener, move |req, tx| {
        bus.send(Event::Client(Box::new(req), tx))
    });
    let mut reclaim = false;
    loop {
        queue.dispatch_pending(&mut display)?;
        display.init(&q)?;
        let outputs = display.outputs();
        let held = app.held.len();
        app.expire();
        let screen = Screen {
            display: &display,
            q: &q,
            conn: &conn,
        };
        app.refresh(outputs, &screen);
        for event in rx.try_iter() {
            reclaim |= matches!(event, Event::Complete(..));
            app.process(event, &screen);
        }
        reclaim |= held > app.held.len();
        if reclaim && app.pending.is_empty() {
            // glibc keeps large decoder allocations in worker arenas across jobs.
            // SAFETY: malloc_trim is thread safe and takes no pointers.
            #[cfg(target_env = "gnu")]
            unsafe {
                libc::malloc_trim(0);
            }
            reclaim = false;
        }
        conn.flush()?;
        let Some(read) = queue.prepare_read() else {
            continue;
        };
        let mut fds = [
            PollFd::new(&conn, PollFlags::IN),
            PollFd::new(&wake, PollFlags::IN),
        ];
        let timeout = Timespec {
            tv_sec: 10,
            tv_nsec: 0,
        };
        match poll(
            &mut fds,
            if app.held.is_empty() {
                None
            } else {
                Some(&timeout)
            },
        ) {
            Err(rustix::io::Errno::INTR) => continue,
            result => {
                result?;
            }
        }
        if !fds[0].revents().is_empty() {
            read.read()?;
        }
        if !fds[1].revents().is_empty() {
            let _ = rustix::io::read(&wake, &mut [0u8; 8]);
        }
    }
}
