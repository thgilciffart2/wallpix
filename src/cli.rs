use crate::{
    cache,
    crop::{self, Crop, Store},
    daemon, decode, ipc,
    render::{self, Mode, Options},
};
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum CompletionShell {
    Bash,
    Zsh,
    Fish,
}
impl From<CompletionShell> for Shell {
    fn from(s: CompletionShell) -> Self {
        match s {
            CompletionShell::Bash => Self::Bash,
            CompletionShell::Zsh => Self::Zsh,
            CompletionShell::Fish => Self::Fish,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Run the wallpaper daemon
    Daemon {
        /// Restore the last saved wallpaper/colour state on startup and hotplug
        #[arg(long)]
        restore: bool,
    },
    /// Set wallpaper on target output(s)
    Set(Wallpaper),
    /// Render and stage wallpaper for instant commit
    Prepare(Wallpaper),
    /// Pre-populate disk cache without changing the screen
    Prewarm(Wallpaper),
    /// Present a previously prepared wallpaper token
    Commit {
        token: String,
        #[arg(long)]
        json: bool,
    },
    /// Clear target output(s) to a solid colour
    Clear {
        #[arg(long, default_value = "#000000")]
        color: String,
        #[arg(long, default_value = "all")]
        output: String,
        #[arg(long)]
        json: bool,
    },
    /// Fill target output(s) with a solid #RRGGBB colour
    Color {
        color: String,
        #[arg(long, default_value = "all")]
        output: String,
        #[arg(long)]
        json: bool,
    },
    /// Reload and apply saved session state on the running daemon
    Restore {
        #[arg(long, default_value = "all")]
        output: String,
        #[arg(long)]
        json: bool,
    },
    /// Pick and apply a random wallpaper from a directory
    Random {
        dir: PathBuf,
        #[arg(long)]
        recursive: bool,
        #[arg(long, default_value = "all")]
        output: String,
        #[arg(long, default_value = "fill")]
        mode: Mode,
        #[arg(long, default_value = "#000000")]
        color: String,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        use_crops: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show currently applied wallpapers
    Get {
        #[arg(long)]
        json: bool,
    },
    /// List configured Wayland outputs
    Outputs {
        #[arg(long)]
        json: bool,
    },
    /// Inspect, set, reset, or delete saved image crops
    Crop {
        path: PathBuf,
        #[arg(long, default_value = "all")]
        output: String,
        #[arg(long,value_parser=pair,conflicts_with_all=["reset","delete"])]
        center: Option<[f64; 2]>,
        #[arg(
            long,
            requires = "center",
            default_value_if("center", clap::builder::ArgPredicate::IsPresent, "1")
        )]
        zoom: Option<f64>,
        #[arg(long, conflicts_with = "delete")]
        reset: bool,
        #[arg(long)]
        delete: bool,
        #[arg(long)]
        json: bool,
    },
    /// Render a wallpaper offline to an image file
    Render {
        #[command(flatten)]
        wallpaper: Wallpaper,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        width: u32,
        #[arg(long)]
        height: u32,
    },
    /// Inspect image metadata and BLAKE3 digest
    Inspect {
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Inspect or prune the disk frame/thumbnail cache
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
    /// Check decoder libraries and daemon output health
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Generate shell completions to stdout
    Completions { shell: CompletionShell },
}

#[derive(Subcommand)]
enum CacheAction {
    Stats {
        #[arg(long)]
        json: bool,
    },
    Prune {
        #[arg(long)]
        json: bool,
    },
}

fn parse<const N: usize>(s: &str) -> Result<[f64; N], String> {
    let values = s
        .split(',')
        .map(|v| v.parse::<f64>().map_err(|_| "invalid number".to_owned()))
        .collect::<Result<Vec<_>, _>>()?;
    values
        .try_into()
        .map_err(|_| format!("expected {N} comma-separated numbers"))
}
fn pair(s: &str) -> Result<[f64; 2], String> {
    parse(s)
}
fn rect(s: &str) -> Result<[f64; 4], String> {
    parse(s)
}
fn crop_arg(s: &str) -> Result<[f64; 3], String> {
    parse(s)
}

#[derive(Args)]
struct Wallpaper {
    path: PathBuf,
    #[arg(long, default_value = "all")]
    output: String,
    #[arg(long, default_value = "fill")]
    mode: Mode,
    #[arg(long, default_value = "#000000")]
    color: String,
    #[arg(long,default_value_t=true,action=clap::ArgAction::Set)]
    use_crops: bool,
    #[arg(long,value_parser=pair)]
    center: Option<[f64; 2]>,
    #[arg(long)]
    zoom: Option<f64>,
    #[arg(long,value_parser=rect,value_name="X,Y,W,H")]
    rect: Option<[f64; 4]>,
    #[arg(long,value_parser=crop_arg,value_name="CX,CY,ZOOM")]
    crop: Option<[f64; 3]>,
    #[arg(long)]
    json: bool,
}
impl Wallpaper {
    fn options(&self) -> Result<Options> {
        let options = Options {
            mode: self.mode,
            color: self.color.clone(),
            use_crops: self.use_crops,
            center: self.center,
            zoom: self.zoom,
            rect: self.rect,
            crop: self.crop.map(|[x, y, zoom]| Crop {
                center: [x, y],
                zoom,
                enabled: true,
            }),
        };
        options.explicit()?;
        options.background()?;
        Ok(options)
    }
    fn send(self, op: &str) -> Result<()> {
        let mut req = serde_json::to_value(self.options()?)?;
        let canonical = self.path.canonicalize()?;
        req["op"] = json!(op);
        req["output"] = json!(self.output);
        req["path"] = json!(&canonical);
        let reply = ipc::call(&req)?;
        if self.json {
            println!("{reply}");
        } else if op == "prepare" {
            println!("{}", reply["token"].as_str().unwrap_or_default());
        } else {
            println!("{}", format_set(op, &canonical, &reply));
        }
        Ok(())
    }
}

fn save(out: &Path, [w, h]: [u32; 2], mut data: Vec<u8>) -> Result<()> {
    let ext = out
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();
    if ext == "bmp" {
        return cache::bmp(out, [w, h], &data);
    }
    let format = match ext.as_str() {
        "png" => image::ImageFormat::Png,
        "webp" => image::ImageFormat::WebP,
        _ => bail!("use a .bmp, .png or .webp output"),
    };
    for p in data.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    image::save_buffer_with_format(out, &data, w, h, image::ColorType::Rgba8, format)?;
    Ok(())
}

fn is_supported_image(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "heic" | "heif" | "avif" | "jpg" | "jpeg" | "png" | "webp"
        )
    })
}

fn collect_images(dir: &Path, recursive: bool) -> Result<Vec<PathBuf>> {
    let mut stack = vec![dir.to_path_buf()];
    let mut found = Vec::new();
    while let Some(cur) = stack.pop() {
        for entry in fs::read_dir(&cur).with_context(|| format!("read {}", cur.display()))? {
            let entry = entry?;
            let path = entry.path();
            let ft = entry.file_type()?;
            if ft.is_dir() {
                if recursive {
                    stack.push(path);
                }
            } else if (ft.is_file()
                || (ft.is_symlink() && fs::metadata(&path).is_ok_and(|m| m.is_file())))
                && is_supported_image(&path)
                && let Ok(canon) = path.canonicalize()
            {
                found.push(canon);
            }
        }
    }
    found.sort();
    found.dedup();
    Ok(found)
}

fn os_random_u64() -> Result<u64> {
    let mut buf = [0u8; 8];
    fs::File::open("/dev/urandom")
        .context("open /dev/urandom")?
        .read_exact(&mut buf)?;
    Ok(u64::from_ne_bytes(buf))
}

fn uniform_index(len: usize, mut next_u64: impl FnMut() -> Result<u64>) -> Result<usize> {
    ensure!(len > 0, "empty candidate list");
    let n = len as u64;
    let zone = u64::MAX - (u64::MAX % n);
    loop {
        let r = next_u64()?;
        if r < zone {
            return Ok((r % n) as usize);
        }
    }
}

fn select_random<'a>(
    candidates: &'a [PathBuf],
    active: &BTreeSet<PathBuf>,
    next_u64: impl FnMut() -> Result<u64>,
) -> Result<&'a PathBuf> {
    ensure!(!candidates.is_empty(), "no supported images found");
    let pool: Vec<&PathBuf> = if candidates.len() >= 2 {
        let filtered: Vec<&PathBuf> = candidates.iter().filter(|p| !active.contains(*p)).collect();
        if filtered.is_empty() {
            candidates.iter().collect()
        } else {
            filtered
        }
    } else {
        candidates.iter().collect()
    };
    let idx = uniform_index(pool.len(), next_u64)?;
    Ok(pool[idx])
}

fn active_paths(state: &Value, output: &str) -> BTreeSet<PathBuf> {
    let mut paths = BTreeSet::new();
    let Some(current) = state["current"].as_object() else {
        return paths;
    };
    for (name, entry) in current {
        if (output == "all" || output == name)
            && let Some(p) = entry["path"].as_str()
        {
            paths.insert(PathBuf::from(p));
        }
    }
    paths
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MIB {
        format!("{:.1} KiB", b / KIB)
    } else if b < GIB {
        format!("{:.1} MiB", b / MIB)
    } else {
        format!("{:.1} GiB", b / GIB)
    }
}

fn format_outputs(value: &Value) -> String {
    let Some(outputs) = value["outputs"].as_array() else {
        return "No configured outputs".into();
    };
    if outputs.is_empty() {
        return "No configured outputs".into();
    }
    let rows: Vec<_> = outputs
        .iter()
        .map(|o| {
            let name = o["name"].as_str().unwrap_or("?").to_owned();
            let res = format!(
                "{}x{}",
                o["width"].as_u64().unwrap_or(0),
                o["height"].as_u64().unwrap_or(0)
            );
            let lw = o["logical"][0].as_u64().unwrap_or(0);
            let lh = o["logical"][1].as_u64().unwrap_or(0);
            let logical = format!("{lw}x{lh}");
            let scale = o["scale"].as_f64().unwrap_or(1.0);
            let aspect = o["aspect"].as_str().unwrap_or("").to_owned();
            (name, res, logical, scale, aspect)
        })
        .collect();
    let nw = rows.iter().map(|r| r.0.len()).max().unwrap_or(0);
    let rw = rows.iter().map(|r| r.1.len()).max().unwrap_or(0);
    let lw = rows.iter().map(|r| r.2.len()).max().unwrap_or(0);
    let mut out = String::new();
    for (i, (name, res, logical, scale, aspect)) in rows.into_iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let _ = write!(
            out,
            "{name:<nw$}  {res:<rw$}  logical {logical:<lw$}  scale {scale:.2}x  {aspect}"
        );
    }
    out
}

fn format_get(value: &Value) -> String {
    let outputs = value["outputs"].as_array();
    let current = value["current"].as_object();
    let mut rows: Vec<(String, String, String)> = Vec::new();
    let mut seen = BTreeSet::new();

    let describe = |entry: &Value| -> String {
        if let Some(path) = entry["path"].as_str() {
            let mode = entry["mode"].as_str().unwrap_or("fill");
            let mut s = format!("{mode}  {path}");
            if let Some(c) = entry["crop"].as_object() {
                let cx = c.get("center").and_then(|v| v[0].as_f64()).unwrap_or(0.5);
                let cy = c.get("center").and_then(|v| v[1].as_f64()).unwrap_or(0.5);
                let zoom = c.get("zoom").and_then(Value::as_f64).unwrap_or(1.0);
                let _ = write!(s, "  [crop {cx:.2},{cy:.2} {zoom:.2}x]");
            }
            s
        } else if let Some(color) = entry["color"].as_str() {
            format!("color  {color}")
        } else {
            "(none)".into()
        }
    };

    if let Some(outputs) = outputs {
        for o in outputs {
            let name = o["name"].as_str().unwrap_or("?").to_owned();
            let res = format!(
                "{}x{}",
                o["width"].as_u64().unwrap_or(0),
                o["height"].as_u64().unwrap_or(0)
            );
            let desc = current
                .and_then(|m| m.get(&name))
                .map(describe)
                .unwrap_or_else(|| "(none)".into());
            seen.insert(name.clone());
            rows.push((name, res, desc));
        }
    }
    if let Some(current) = current {
        for (name, entry) in current {
            if seen.contains(name) {
                continue;
            }
            let res = format!(
                "{}x{}",
                entry["width"].as_u64().unwrap_or(0),
                entry["height"].as_u64().unwrap_or(0)
            );
            rows.push((name.clone(), res, describe(entry)));
        }
    }
    if rows.is_empty() {
        return "No configured outputs".into();
    }
    let nw = rows.iter().map(|r| r.0.len()).max().unwrap_or(0);
    let rw = rows.iter().map(|r| r.1.len()).max().unwrap_or(0);
    let mut out = String::new();
    for (i, (name, res, desc)) in rows.into_iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let _ = write!(out, "{name:<nw$}  {res:<rw$}  {desc}");
    }
    out
}

fn format_crop(value: &Value) -> String {
    let Some(crops) = value["crops"].as_array() else {
        return "No crops".into();
    };
    if crops.is_empty() {
        return "No crops".into();
    }
    let rows: Vec<_> = crops
        .iter()
        .map(|item| {
            let output = item["output"].as_str().unwrap_or("?").to_owned();
            let aspect = item["aspect"].as_str().unwrap_or("").to_owned();
            let detail = if let Some(c) = item["crop"].as_object() {
                let cx = c.get("center").and_then(|v| v[0].as_f64()).unwrap_or(0.5);
                let cy = c.get("center").and_then(|v| v[1].as_f64()).unwrap_or(0.5);
                let zoom = c.get("zoom").and_then(Value::as_f64).unwrap_or(1.0);
                let state = if c.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
                    "enabled"
                } else {
                    "disabled"
                };
                format!("center={cx:.3},{cy:.3}  zoom={zoom:.2}x  {state}")
            } else {
                "(none)".into()
            };
            (output, aspect, detail)
        })
        .collect();
    let nw = rows.iter().map(|r| r.0.len()).max().unwrap_or(0);
    let aw = rows.iter().map(|r| r.1.len()).max().unwrap_or(0);
    let mut out = String::new();
    for (i, (output, aspect, detail)) in rows.into_iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let _ = write!(out, "{output:<nw$}  {aspect:<aw$}  {detail}");
    }
    out
}

fn format_inspect(value: &Value) -> String {
    let w = value["width"].as_u64().unwrap_or(0) as u32;
    let h = value["height"].as_u64().unwrap_or(0) as u32;
    let aspect = if w > 0 && h > 0 {
        format!(" ({})", crop::aspect([w, h]))
    } else {
        String::new()
    };
    let bits = value["bits"].as_u64().unwrap_or(0);
    let icc = if value["icc"].as_bool().unwrap_or(false) {
        "yes"
    } else {
        "no"
    };
    let nclx = match value["nclx"].as_array() {
        Some(a) if a.len() == 2 => format!("{},{}", a[0], a[1]),
        _ => "none".into(),
    };
    let orientation = value["orientation"].as_u64().unwrap_or(1);
    let thumbnails = value["thumbnails"].as_u64().unwrap_or(0);
    let digest = value["digest"].as_str().unwrap_or("");
    format!(
        "Dimensions:   {w}x{h}{aspect}\nBit depth:    {bits}-bit\nColour:       ICC={icc}  NCLX={nclx}\nOrientation:  {orientation}\nThumbnails:   {thumbnails}\nDigest:       {digest}"
    )
}

fn format_cache(value: &Value, pruned: bool) -> String {
    let bucket = |label: &str, v: &Value| -> String {
        let bytes = v["bytes"].as_u64().unwrap_or(0);
        let budget = v["budget"].as_u64().unwrap_or(0);
        let files = v["files"].as_u64().unwrap_or(0);
        let unit = if files == 1 { "file" } else { "files" };
        format!(
            "{label:<8} {} / {} ({files} {unit})",
            format_bytes(bytes),
            format_bytes(budget)
        )
    };
    let mut out = String::new();
    if pruned {
        out.push_str("Cache pruned:\n");
    }
    let _ = write!(
        out,
        "{}\n{}",
        bucket("Frames:", &value["frames"]),
        bucket("Thumbs:", &value["thumbs"])
    );
    out
}

fn format_doctor(libheif: &str, lcms2: u32, outputs: &Value) -> String {
    let count = outputs["outputs"].as_array().map_or(0, Vec::len);
    let unit = if count == 1 { "output" } else { "outputs" };
    let mut out = format!(
        "libheif:     {libheif}\nLittle CMS:  {lcms2}\nDaemon:      connected ({count} {unit})"
    );
    if count > 0 {
        for line in format_outputs(outputs).lines() {
            let _ = write!(out, "\n  {line}");
        }
    }
    out
}

fn format_set(op: &str, path: &Path, reply: &Value) -> String {
    let verb = if op == "prewarm" { "Prewarmed" } else { "Set" };
    let frames = reply["frames"].as_array();
    let targets = frames
        .map(|list| {
            list.iter()
                .map(|f| {
                    let name = f["output"].as_str().unwrap_or("?");
                    let w = f["width"].as_u64().unwrap_or(0);
                    let h = f["height"].as_u64().unwrap_or(0);
                    format!("{name} ({w}x{h})")
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let all_hit = frames.is_some_and(|list| {
        !list.is_empty()
            && list
                .iter()
                .all(|f| f["cache_hit"].as_bool().unwrap_or(false))
    });
    let ms = reply["ms"].as_f64();
    let mut meta = Vec::new();
    if all_hit {
        meta.push("cached".into());
    }
    if let Some(ms) = ms {
        meta.push(format!("{ms:.1} ms"));
    }
    let suffix = if meta.is_empty() {
        String::new()
    } else {
        format!(" [{}]", meta.join(", "))
    };
    if targets.is_empty() {
        format!("{verb} {}{suffix}", path.display())
    } else {
        format!("{verb} {} on {targets}{suffix}", path.display())
    }
}

fn format_clear(verb: &str, target: &str, color: &str, reply: &Value) -> String {
    let names: Vec<&str> = reply["cleared"]
        .as_array()
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .filter(|v: &Vec<&str>| !v.is_empty())
        .unwrap_or_else(|| {
            reply["outputs"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|o| o["name"].as_str())
                        .filter(|n| target == "all" || *n == target)
                        .collect()
                })
                .unwrap_or_default()
        });
    if names.is_empty() {
        format!("{verb} {target} to {color}")
    } else {
        format!("{verb} {} to {color}", names.join(", "))
    }
}

fn format_restore(reply: &Value) -> String {
    let restored: Vec<&str> = reply["restored"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let skipped = reply["skipped"].as_array();
    let mut lines = Vec::new();
    if restored.is_empty() {
        if skipped.is_none_or(Vec::is_empty) {
            lines.push("Nothing to restore".into());
        }
    } else {
        lines.push(format!("Restored {}", restored.join(", ")));
    }
    if let Some(skipped) = skipped {
        for item in skipped {
            let output = item["output"].as_str().unwrap_or("?");
            let err = item["error"].as_str().unwrap_or("skipped");
            if let Some(path) = item["path"].as_str() {
                lines.push(format!("Skipped {output}: {err} ({path})"));
            } else {
                lines.push(format!("Skipped {output}: {err}"));
            }
        }
    }
    lines.join("\n")
}

pub fn run() -> Result<()> {
    match Cli::parse().command {
        Command::Daemon { restore } => daemon::run(restore),
        Command::Set(args) => args.send("set"),
        Command::Prepare(args) => args.send("prepare"),
        Command::Prewarm(args) => args.send("prewarm"),
        Command::Commit { token, json } => {
            let reply = ipc::call(&json!({"op":"commit","token":token}))?;
            if json {
                println!("{reply}");
            } else {
                println!("{}", format_get(&reply));
            }
            Ok(())
        }
        Command::Clear {
            color,
            output,
            json,
        } => {
            render::parse_color(&color)?;
            let reply = ipc::call(&json!({"op":"clear","output":output,"color":color}))?;
            if json {
                println!("{reply}");
            } else {
                println!("{}", format_clear("Cleared", &output, &color, &reply));
            }
            Ok(())
        }
        Command::Color {
            color,
            output,
            json,
        } => {
            render::parse_color(&color)?;
            let reply = ipc::call(&json!({"op":"clear","output":output,"color":color}))?;
            if json {
                println!("{reply}");
            } else {
                println!("{}", format_clear("Set", &output, &color, &reply));
            }
            Ok(())
        }
        Command::Restore { output, json } => {
            let reply = ipc::call(&json!({"op":"restore","output":output}))?;
            if json {
                println!("{reply}");
            } else {
                println!("{}", format_restore(&reply));
            }
            Ok(())
        }
        Command::Random {
            dir,
            recursive,
            output,
            mode,
            color,
            use_crops,
            json,
        } => {
            let options = Options {
                mode,
                color,
                use_crops,
                ..Default::default()
            };
            options.background()?;
            let candidates = collect_images(&dir, recursive)?;
            ensure!(
                !candidates.is_empty(),
                "no supported images found in {}",
                dir.display()
            );
            let current = ipc::call(&json!({"op":"get"}))?;
            let active = active_paths(&current, &output);
            let chosen = select_random(&candidates, &active, os_random_u64)?.clone();
            let mut req = serde_json::to_value(options)?;
            req["op"] = json!("set");
            req["output"] = json!(output);
            req["path"] = json!(&chosen);
            let mut reply = ipc::call(&req)?;
            if json {
                reply["path"] = json!(&chosen);
                println!("{reply}");
            } else {
                println!("{}", chosen.display());
            }
            Ok(())
        }
        Command::Get { json } => {
            let reply = ipc::call(&json!({"op":"get"}))?;
            if json {
                println!("{reply}");
            } else {
                println!("{}", format_get(&reply));
            }
            Ok(())
        }
        Command::Outputs { json } => {
            let reply = ipc::call(&json!({"op":"outputs"}))?;
            if json {
                println!("{reply}");
            } else {
                println!("{}", format_outputs(&reply));
            }
            Ok(())
        }
        Command::Crop {
            path,
            output,
            center,
            zoom,
            reset,
            delete,
            json,
        } => {
            let op = if delete {
                "crop_delete"
            } else if reset || center.is_some() {
                "crop_set"
            } else {
                "crop_get"
            };
            if let Some(center) = center {
                Crop {
                    center,
                    zoom: zoom.unwrap_or(1.),
                    enabled: true,
                }
                .check()?;
            }
            let reply = ipc::call(
                &json!({"op":op,"path":path.canonicalize()?,"output":output,"center":center,"zoom":zoom,"enabled":!reset}),
            )?;
            if json {
                println!("{reply}");
            } else {
                println!("{}", format_crop(&reply));
            }
            Ok(())
        }
        Command::Render {
            wallpaper: w,
            out,
            width,
            height,
        } => {
            let size = [width, height];
            crop::validate(size)?;
            let opt = w.options()?;
            let bytes = fs::read(&w.path)?;
            let key = blake3::hash(&bytes).to_hex();
            let saved = if opt.use_crops {
                Store::load()?.get(&key, &w.output, size)
            } else {
                None
            };
            let src = decode::decode(&bytes, false)?;
            save(&out, size, render::render(&src, size, &opt, saved)?)
        }
        Command::Inspect { path, json } => {
            let bytes = fs::read(path)?;
            let mut info = serde_json::to_value(decode::decode(&bytes, false)?.info)?;
            info["digest"] = json!(blake3::hash(&bytes).to_hex().to_string());
            if json {
                println!("{info}");
            } else {
                println!("{}", format_inspect(&info));
            }
            Ok(())
        }
        Command::Cache { action } => {
            let (prune, json) = match action {
                CacheAction::Stats { json } => (false, json),
                CacheAction::Prune { json } => (true, json),
            };
            let stats = cache::stats(prune)?;
            if json {
                println!("{stats}");
            } else {
                println!("{}", format_cache(&stats, prune));
            }
            Ok(())
        }
        Command::Doctor { json } => {
            let [a, b, c] = libheif_rs::LibHeif::new().version();
            let libheif = format!("{a}.{b}.{c}");
            let lcms = lcms2::version();
            let outputs = ipc::call(&json!({"op":"outputs"}))?;
            if json {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "libheif": libheif,
                        "lcms2": lcms,
                        "outputs": outputs["outputs"],
                    })
                );
            } else {
                println!("{}", format_doctor(&libheif, lcms, &outputs));
            }
            ensure!(
                outputs["outputs"].as_array().is_some_and(|a| !a.is_empty()),
                "no configured outputs"
            );
            Ok(())
        }
        Command::Completions { shell } => {
            let mut cmd = Cli::command();
            let mut buf = Vec::new();
            clap_complete::generate(Shell::from(shell), &mut cmd, "wallpix", &mut buf);
            if let Err(e) = io::Write::write_all(&mut io::stdout(), &buf)
                && e.kind() != io::ErrorKind::BrokenPipe
            {
                return Err(e.into());
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_discovery_and_exclusion() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sub = root.join("nested");
        fs::create_dir_all(&sub).unwrap();
        for name in ["a.png", "B.JPG", "c.HeIc", "ignore.txt", "ignore.bmp"] {
            fs::write(root.join(name), b"x").unwrap();
        }
        for name in ["d.webp", "e.AVIF", "f.jpeg", "g.heif"] {
            fs::write(sub.join(name), b"x").unwrap();
        }

        let flat = collect_images(root, false).unwrap();
        assert_eq!(flat.len(), 3);
        let deep = collect_images(root, true).unwrap();
        assert_eq!(deep.len(), 7);

        // When 2 candidates exist and 1 is active, exclude the active one.
        let two = vec![PathBuf::from("/a.png"), PathBuf::from("/b.png")];
        let active = BTreeSet::from([PathBuf::from("/a.png")]);
        for seed in 0..8u64 {
            let picked = select_random(&two, &active, || Ok(seed)).unwrap();
            assert_eq!(picked, &PathBuf::from("/b.png"));
        }

        // Single candidate still returns itself even when active.
        let one = vec![PathBuf::from("/a.png")];
        assert_eq!(
            select_random(&one, &active, || Ok(0)).unwrap(),
            &PathBuf::from("/a.png")
        );

        // Rejection sampling skips biased top values and selects uniformly.
        let mut draws = [u64::MAX, 5].into_iter();
        let idx = uniform_index(2, || Ok(draws.next().unwrap())).unwrap();
        assert_eq!(idx, 1);
    }

    #[test]
    fn human_formatters() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(13_002_342), "12.4 MiB");
        assert_eq!(format_bytes(1024 << 20), "1.0 GiB");

        let outputs = json!({
            "outputs": [{
                "name": "DP-1",
                "width": 3840,
                "height": 2160,
                "logical": [1920, 1080],
                "scale": 2.0,
                "aspect": "16:9"
            }]
        });
        let out_txt = format_outputs(&outputs);
        assert!(out_txt.contains("DP-1"));
        assert!(out_txt.contains("3840x2160"));
        assert!(out_txt.contains("scale 2.00x"));
        assert!(out_txt.contains("16:9"));
        assert!(!out_txt.starts_with('{'));

        let get_val = json!({
            "outputs": outputs["outputs"],
            "current": {
                "DP-1": {"color": "#1a1b26", "width": 3840, "height": 2160}
            }
        });
        let get_txt = format_get(&get_val);
        assert!(get_txt.contains("DP-1"));
        assert!(get_txt.contains("color  #1a1b26"));

        let cache_val = json!({
            "frames": {"bytes": 13_002_342, "files": 1, "budget": 1024u64 << 20},
            "thumbs": {"bytes": 0, "files": 0, "budget": 128u64 << 20}
        });
        let cache_txt = format_cache(&cache_val, false);
        assert!(cache_txt.contains("12.4 MiB / 1.0 GiB (1 file)"));
        assert!(cache_txt.contains("0 B / 128.0 MiB (0 files)"));

        let inspect_val = json!({
            "width": 1920,
            "height": 1080,
            "bits": 10,
            "icc": true,
            "nclx": [12, 13],
            "thumbnails": 1,
            "orientation": 1,
            "digest": "abcd1234"
        });
        let inspect_txt = format_inspect(&inspect_val);
        assert!(inspect_txt.contains("1920x1080 (16:9)"));
        assert!(inspect_txt.contains("10-bit"));
        assert!(inspect_txt.contains("ICC=yes  NCLX=12,13"));

        let crop_val = json!({
            "crops": [
                {"output": "all", "aspect": "16:9", "crop": {"center": [0.25, 0.5], "zoom": 2.0, "enabled": true}},
                {"output": "DP-1", "aspect": "16:9", "crop": null}
            ]
        });
        let crop_txt = format_crop(&crop_val);
        assert!(crop_txt.contains("center=0.250,0.500"));
        assert!(crop_txt.contains("zoom=2.00x"));
        assert!(crop_txt.contains("(none)"));

        let restore_txt = format_restore(&json!({
            "restored": ["DP-1"],
            "skipped": [{"output": "HDMI-A-1", "path": "/missing.png", "error": "file not found"}]
        }));
        assert!(restore_txt.contains("Restored DP-1"));
        assert!(restore_txt.contains("Skipped HDMI-A-1: file not found (/missing.png)"));
    }
}
