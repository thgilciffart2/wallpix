use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::Duration,
};

const BIN: &str = env!("CARGO_BIN_EXE_wallpix");

fn isolated(bin: &str, base: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", base)
        .env("XDG_CONFIG_HOME", base)
        .env("XDG_RUNTIME_DIR", base)
        .env("XDG_CACHE_HOME", base.join("cache"))
        .env("XDG_STATE_HOME", base.join("state"))
        .env("WAYLAND_DISPLAY", "wayland-0")
        .current_dir(base);
    cmd
}
#[test]
fn offline() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let pixels = image::RgbImage::from_fn(32, 16, |x, y| image::Rgb([x as u8, y as u8, 192]));
    for ext in ["png", "webp", "jpg", "jpeg"] {
        let input = format!("source.{ext}");
        pixels.save(base.join(&input)).unwrap();
        let status = isolated(BIN, base)
            .args([
                "render",
                &input,
                "--out",
                "frame.png",
                "--width",
                "32",
                "--height",
                "16",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        let result = image::open(base.join("frame.png")).unwrap().to_rgb8();
        assert_eq!(result, image::open(base.join(&input)).unwrap().to_rgb8());
    }
    for args in [
        ["--width", "0"],
        ["--color", "#FF00ZZ"],
        ["--rect", "0,0,33,4"],
        ["--zoom", "0.5"],
    ] {
        let out = isolated(BIN, base)
            .args([
                "render",
                "source.png",
                "--width",
                "32",
                "--height",
                "16",
                "--out",
                "invalid.bmp",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success() && !base.join("invalid.bmp").exists());
    }
}
#[test]
fn lru() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache/wallpix/v1/thumbs");
    fs::create_dir_all(&cache).unwrap();
    let old = fs::File::create(cache.join("old.raw")).unwrap();
    old.set_len(100 << 20).unwrap();
    old.set_modified(std::time::UNIX_EPOCH).unwrap();
    fs::File::create(cache.join("recent.raw"))
        .unwrap()
        .set_len(80 << 20)
        .unwrap();
    let prune = isolated(BIN, dir.path())
        .args(["cache", "prune"])
        .output()
        .unwrap();
    assert!(prune.status.success());
    assert!(!cache.join("old.raw").exists() && cache.join("recent.raw").exists());
}
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn wait(path: &Path) {
    for _ in 0..250 {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("missing socket {}", path.display());
}
struct Client(BufReader<UnixStream>);
impl Client {
    fn new(path: &Path) -> Self {
        let s = UnixStream::connect(path).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        Self(BufReader::new(s))
    }
    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
    fn call(&mut self, mut req: Value) -> Value {
        req["id"] = json!("test");
        writeln!(self.0.get_mut(), "{req}").unwrap();
        let v = self.read();
        assert_eq!(v["id"], "test");
        assert_eq!(v["ok"], true, "{v}");
        v
    }
}

#[test]
fn mango_ipc() {
    if Command::new("mango").arg("-h").output().is_err() {
        eprintln!("mango unavailable");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    fs::set_permissions(base, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(base.join("config.conf"), "").unwrap();
    let _wm = Process(
        isolated("mango", base)
            .env("WLR_BACKENDS", "headless")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_RENDERER", "pixman")
            .args(["-c", "config.conf"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait(&base.join("wayland-0"));
    let _daemon = Process(isolated(BIN, base).arg("daemon").spawn().unwrap());
    let socket = base.join("wallpix/wayland-0.sock");
    wait(&socket);
    let mut client = Client::new(&socket);
    let mut events = Client::new(&socket);
    let outputs = client.call(json!({"op":"outputs"}));
    assert_eq!(outputs["outputs"][0]["name"], "HEADLESS-1");
    assert_eq!(
        socket.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        socket
            .parent()
            .unwrap()
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(
        !isolated(BIN, base)
            .arg("daemon")
            .output()
            .unwrap()
            .status
            .success()
    );
    events.call(json!({"op":"subscribe"}));
    let path = base.join("image.png");
    image::RgbImage::from_fn(512, 512, |x, y| image::Rgb([x as u8, y as u8, 42]))
        .save(&path)
        .unwrap();
    let prepare = json!({"op":"prepare","path":path});
    let cold = client.call(prepare.clone());
    assert_eq!(cold["frames"][0]["cache_hit"], false);
    let bmp = Path::new(cold["preview"].as_str().unwrap());
    let data = fs::read(bmp).unwrap();
    assert_eq!(&data[..2], b"BM");
    assert!(i32::from_le_bytes(data[22..26].try_into().unwrap()) < 0);
    let committed = client.call(json!({"op":"commit","token":cold["token"]}));
    assert!(!bmp.exists());
    assert_eq!(committed["current"]["HEADLESS-1"]["path"], json!(path));
    assert_eq!(events.read()["event"], "changed");
    assert_eq!(
        client.call(json!({"op":"get"}))["current"],
        committed["current"]
    );
    let warm = client.call(prepare.clone());
    assert_eq!(warm["frames"][0]["cache_hit"], true);
    assert_eq!(fs::read(warm["preview"].as_str().unwrap()).unwrap(), data);
    client.call(json!({"op":"release","token":warm["token"]}));
    let cache = fs::read_dir(base.join("cache/wallpix/v1/frames"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut damaged = fs::read(&cache).unwrap();
    damaged[40] ^= 255;
    fs::write(&cache, damaged).unwrap();
    let repaired = client.call(json!({"op":"prewarm","path":path}));
    assert_eq!(repaired["frames"][0]["cache_hit"], false);
    assert_eq!(&fs::read(cache).unwrap()[32..], &data[54..]);
    let output = "HEADLESS-1";
    let zoom = client.call(json!({"op":"crop_set","path":path,"center":[0.25,0.5],"zoom":2.0}));
    assert_eq!(zoom["crops"][0]["crop"]["zoom"], 2.);
    client.call(json!({"op":"crop_set","path":path,"output":output,"enabled":false}));
    assert_eq!(
        client.call(json!({"op":"crop_get","path":path,"output":output}))["crops"][0]["crop"]["enabled"],
        false
    );
    let deleted = client.call(json!({"op":"crop_delete","path":path,"output":output}));
    assert_eq!(deleted["crops"][0]["crop"]["zoom"], 2.);
    let set = client.call(json!({"op":"set","path":path}));
    assert_eq!(set["frames"][0]["crop"]["zoom"], 2.);
    let thumb = client.call(json!({"op":"thumb","path":path,"width":64,"height":32}));
    assert_eq!(
        fs::metadata(thumb["preview"].as_str().unwrap())
            .unwrap()
            .len(),
        54 + 64 * 32 * 4
    );
    client.call(json!({"op":"release","token":thumb["token"]}));
    let session = client.call(json!({"op":"edit_begin","path":path,"preview":true,"width":256}));
    let proxy = Path::new(session["proxy"].as_str().unwrap()).to_path_buf();
    assert_eq!(&fs::read(&proxy).unwrap()[..2], b"BM");
    fs::remove_file(&path).unwrap();
    let edit = client
        .call(json!({"op":"edit_render","token":session["token"],"center":[0.5,0.5],"zoom":3.0}));
    client.call(json!({"op":"release","token":edit["token"]}));
    client.call(json!({"op":"edit_cancel","token":session["token"]}));
    assert!(!proxy.exists());
    assert_eq!(
        client.call(json!({"op":"cancel","target":"unused"}))["cancelled"],
        0
    );
    writeln!(
        client.0.get_mut(),
        "bad json\n{{\"op\":\"invalid\",\"id\":55}}"
    )
    .unwrap();
    assert_eq!(client.read()["ok"], false);
    let error = client.read();
    assert_eq!(error["id"], 55);
    assert_eq!(error["ok"], false);
}
