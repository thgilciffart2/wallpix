use crate::render::Options;
use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{FlockOperation, flock},
    net::sockopt::socket_peercred,
    process::getuid,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    sync::mpsc::{self, SyncSender},
    thread,
};

fn all() -> String {
    "all".into()
}
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct Request {
    pub op: String,
    #[serde(default)]
    pub id: Value,
    #[serde(default)]
    pub path: String,
    #[serde(default = "all")]
    pub output: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub target: Value,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub preview: Option<bool>,
    #[serde(flatten)]
    pub options: Options,
}

pub fn runtime() -> Result<PathBuf> {
    let base = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").context("missing XDG_RUNTIME_DIR")?);
    ensure!(base.is_absolute(), "expected absolute XDG_RUNTIME_DIR");
    Ok(base.join("wallpix"))
}
pub fn socket() -> Result<PathBuf> {
    let display = env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
    let key = if display.contains('/') {
        blake3::hash(display.as_bytes()).to_hex().to_string()
    } else {
        display
    };
    Ok(runtime()?.join(format!("{key}.sock")))
}
pub struct Guard {
    _lock: File,
    path: PathBuf,
}
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
pub fn bind() -> Result<(Guard, UnixListener)> {
    let dir = runtime()?;
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&dir)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    let m = dir.symlink_metadata()?;
    ensure!(
        m.is_dir() && m.uid() == getuid().as_raw(),
        "unsafe runtime directory"
    );
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let path = socket()?;
    let lock = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path.with_extension("lock"))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive).context("wallpix already running")?;
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    Ok((Guard { _lock: lock, path }, listener))
}

pub type Replies = SyncSender<Value>;
pub fn reply(tx: &Replies, id: &Value, result: Result<Value>) {
    let mut response = match result {
        Ok(mut v) => {
            v["ok"] = json!(true);
            v
        }
        Err(e) => json!({"ok":false,"error":format!("{e:#}")}),
    };
    if !id.is_null() {
        response["id"] = id.clone();
    }
    let _ = tx.try_send(response);
}

pub fn serve(listener: UnixListener, send: impl Fn(Request, Replies) + Send + Clone + 'static) {
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if !socket_peercred(&stream).is_ok_and(|p| p.uid == getuid()) {
                continue;
            }
            let send = send.clone();
            thread::spawn(move || {
                let Ok(mut writer) = stream.try_clone() else {
                    return;
                };
                let (tx, rx) = mpsc::sync_channel::<Value>(128);
                thread::spawn(move || {
                    for v in rx {
                        if writeln!(writer, "{v}").is_err() {
                            break;
                        }
                    }
                });
                let mut reader = BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    if !matches!(
                        reader.by_ref().take(65537).read_line(&mut line),
                        Ok(1..=65536)
                    ) {
                        break;
                    }
                    match serde_json::from_str::<Value>(&line) {
                        Ok(value) => match serde_json::from_value(value.clone()) {
                            Ok(request) => send(request, tx.clone()),
                            Err(e) => reply(&tx, &value["id"], Err(e.into())),
                        },
                        Err(e) => reply(&tx, &Value::Null, Err(e.into())),
                    }
                }
            });
        }
    });
}
pub fn call(req: &Value) -> Result<Value> {
    let mut stream = UnixStream::connect(socket()?).context("cannot connect to wallpix daemon")?;
    writeln!(stream, "{req}")?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let reply: Value = serde_json::from_str(&line)?;
    ensure!(
        reply["ok"] == true,
        "{}",
        reply["error"].as_str().unwrap_or("IPC error")
    );
    Ok(reply)
}
