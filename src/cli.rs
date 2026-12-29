use crate::{
    cache,
    crop::{self, Crop, Store},
    daemon, decode, ipc,
    render::{self, Mode, Options},
};
use anyhow::{Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    Daemon,
    Set(Wallpaper),
    Prepare(Wallpaper),
    Prewarm(Wallpaper),
    Commit {
        token: String,
        #[arg(long)]
        json: bool,
    },
    Get {
        #[arg(long)]
        json: bool,
    },
    Outputs {
        #[arg(long)]
        json: bool,
    },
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
    Inspect {
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
    Doctor,
}
#[derive(Subcommand)]
enum CacheAction {
    Stats,
    Prune,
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
        req["op"] = json!(op);
        req["output"] = json!(self.output);
        req["path"] = json!(self.path.canonicalize()?);
        let reply = ipc::call(&req)?;
        if op == "prepare" && !self.json {
            println!("{}", reply["token"].as_str().unwrap_or_default());
        } else if self.json {
            println!("{reply}");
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
fn print(value: Value, json: bool) -> Result<()> {
    if json {
        println!("{value}");
    } else {
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(())
}
pub fn run() -> Result<()> {
    match Cli::parse().command {
        Command::Daemon => daemon::run(),
        Command::Set(args) => args.send("set"),
        Command::Prepare(args) => args.send("prepare"),
        Command::Prewarm(args) => args.send("prewarm"),
        Command::Commit { token, json } => {
            print(ipc::call(&json!({"op":"commit","token":token}))?, json)
        }
        Command::Get { json } => print(ipc::call(&json!({"op":"get"}))?, json),
        Command::Outputs { json } => print(ipc::call(&json!({"op":"outputs"}))?, json),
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
            print(
                ipc::call(
                    &json!({"op":op,"path":path.canonicalize()?,"output":output,"center":center,"zoom":zoom,"enabled":!reset}),
                )?,
                json,
            )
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
            print(info, json)
        }
        Command::Cache { action } => {
            print(cache::stats(matches!(action, CacheAction::Prune))?, false)
        }
        Command::Doctor => {
            let [a, b, c] = libheif_rs::LibHeif::new().version();
            println!("libheif {a}.{b}.{c}");
            println!("Little CMS {}", lcms2::version());
            let outputs = ipc::call(&json!({"op":"outputs"}))?;
            print(outputs.clone(), false)?;
            ensure!(
                outputs["outputs"].as_array().is_some_and(|a| !a.is_empty()),
                "no configured outputs"
            );
            Ok(())
        }
    }
}
