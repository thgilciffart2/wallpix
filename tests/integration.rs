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
        ["--zoom", "0.01"],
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
    assert!(proxy.exists());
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

#[test]
fn offline_cli_formats_and_completions() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let img = base.join("sample.png");
    image::RgbImage::from_fn(32, 16, |x, y| image::Rgb([x as u8, y as u8, 128]))
        .save(&img)
        .unwrap();

    // inspect human vs --json
    let human = isolated(BIN, base)
        .args(["inspect", "sample.png"])
        .output()
        .unwrap();
    assert!(human.status.success());
    let human_stdout = String::from_utf8(human.stdout).unwrap();
    assert!(human_stdout.contains("32x16 (2:1)"));
    assert!(!human_stdout.trim_start().starts_with('{'));

    let json_out = isolated(BIN, base)
        .args(["inspect", "sample.png", "--json"])
        .output()
        .unwrap();
    assert!(json_out.status.success());
    let parsed: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["width"], 32);
    assert_eq!(parsed["height"], 16);
    assert!(parsed["digest"].as_str().is_some());

    // cache stats human vs --json
    let c_human = isolated(BIN, base)
        .args(["cache", "stats"])
        .output()
        .unwrap();
    assert!(c_human.status.success());
    let c_human_s = String::from_utf8(c_human.stdout).unwrap();
    assert!(c_human_s.contains("Frames:"));
    assert!(c_human_s.contains("Thumbs:"));
    assert!(!c_human_s.trim_start().starts_with('{'));

    let c_json = isolated(BIN, base)
        .args(["cache", "stats", "--json"])
        .output()
        .unwrap();
    assert!(c_json.status.success());
    let c_val: Value = serde_json::from_slice(&c_json.stdout).unwrap();
    assert!(c_val["frames"]["budget"].as_u64().is_some());
    assert!(c_val["thumbs"]["budget"].as_u64().is_some());

    // completions for bash, zsh, fish
    for shell in ["bash", "zsh", "fish"] {
        let out = isolated(BIN, base)
            .args(["completions", shell])
            .output()
            .unwrap();
        assert!(out.status.success(), "completions {shell} failed");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("wallpix"), "missing wallpix in {shell}");
    }

    // Invalid color rejected before IPC
    for args in [vec!["clear", "--color", "notacolor"], vec!["color", "#123"]] {
        let out = isolated(BIN, base).args(&args).output().unwrap();
        assert!(!out.status.success());
    }
}

fn wait_for_current(socket: &Path, check: impl Fn(&Value) -> bool) -> Value {
    let mut client = Client::new(socket);
    for _ in 0..200 {
        let v = client.call(json!({"op":"get"}));
        if check(&v["current"]) {
            return v;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for current state");
}

#[test]
fn mango_v030_features() {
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

    // Prepare wallpaper directory for random + restore tests.
    let walls = base.join("walls");
    let nested = walls.join("sub");
    fs::create_dir_all(&nested).unwrap();
    let img_a = walls.join("a.png");
    let img_b = nested.join("b.PNG");
    image::RgbImage::from_pixel(64, 64, image::Rgb([200, 40, 40]))
        .save(&img_a)
        .unwrap();
    image::RgbImage::from_pixel(64, 64, image::Rgb([40, 200, 40]))
        .save(&img_b)
        .unwrap();
    fs::write(walls.join("readme.txt"), b"ignore").unwrap();

    // Seed legacy Genoma crop store to verify fallback + migration to wallpix/crops.json.
    let digest_a = blake3::hash(&fs::read(&img_a).unwrap())
        .to_hex()
        .to_string();
    let legacy_crops = base.join("state/genoma/wallpaper_crops.json");
    fs::create_dir_all(legacy_crops.parent().unwrap()).unwrap();
    fs::write(
        &legacy_crops,
        serde_json::to_vec_pretty(&json!({
            digest_a: {
                "aspects": {
                    "16:9": {"center": [0.3, 0.7], "zoom": 1.5, "enabled": true}
                },
                "outputs": {}
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let socket = base.join("wallpix/wayland-0.sock");
    let mut daemon = Some(Process(isolated(BIN, base).arg("daemon").spawn().unwrap()));
    wait(&socket);

    // 1. Human vs --json CLI outputs for outputs, doctor, get, crop.
    let outputs_human = isolated(BIN, base).arg("outputs").output().unwrap();
    assert!(outputs_human.status.success());
    let outputs_s = String::from_utf8(outputs_human.stdout).unwrap();
    assert!(outputs_s.contains("HEADLESS-1"));
    assert!(!outputs_s.trim_start().starts_with('{'));

    let outputs_json = isolated(BIN, base)
        .args(["outputs", "--json"])
        .output()
        .unwrap();
    assert!(outputs_json.status.success());
    let outputs_v: Value = serde_json::from_slice(&outputs_json.stdout).unwrap();
    assert_eq!(outputs_v["outputs"][0]["name"], "HEADLESS-1");

    let doc_human = isolated(BIN, base).arg("doctor").output().unwrap();
    assert!(doc_human.status.success());
    let doc_s = String::from_utf8(doc_human.stdout).unwrap();
    assert!(doc_s.contains("libheif:"));
    assert!(doc_s.contains("HEADLESS-1"));
    assert!(!doc_s.trim_start().starts_with('{'));

    let doc_json = isolated(BIN, base)
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert!(doc_json.status.success());
    let doc_v: Value = serde_json::from_slice(&doc_json.stdout).unwrap();
    assert_eq!(doc_v["ok"], true);
    assert_eq!(doc_v["outputs"][0]["name"], "HEADLESS-1");

    // Verify legacy crop is readable and crop_set migrates to state/wallpix/crops.json.
    let crop_get = isolated(BIN, base)
        .args(["crop", img_a.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(crop_get.status.success());
    let crop_v: Value = serde_json::from_slice(&crop_get.stdout).unwrap();
    assert_eq!(crop_v["crops"][0]["crop"]["zoom"], 1.5);
    assert!(!base.join("state/wallpix/crops.json").exists());

    let crop_set = isolated(BIN, base)
        .args([
            "crop",
            img_b.to_str().unwrap(),
            "--center",
            "0.4,0.6",
            "--zoom",
            "2",
        ])
        .output()
        .unwrap();
    assert!(crop_set.status.success());
    let crop_set_s = String::from_utf8(crop_set.stdout).unwrap();
    assert!(crop_set_s.contains("zoom=2.00x"));
    assert!(base.join("state/wallpix/crops.json").exists());

    // 2. Solid colour: clear + color + subscriber notification + state.json persistence.
    let mut events = Client::new(&socket);
    events.call(json!({"op":"subscribe"}));

    let clear_out = isolated(BIN, base)
        .args(["clear", "--color", "#1a1b26"])
        .output()
        .unwrap();
    assert!(clear_out.status.success());
    let clear_s = String::from_utf8(clear_out.stdout).unwrap();
    assert!(clear_s.contains("Cleared HEADLESS-1 to #1a1b26"));
    let ev = events.read();
    assert_eq!(ev["event"], "changed");
    assert_eq!(ev["current"]["HEADLESS-1"]["color"], "#1a1b26");
    assert!(ev["current"]["HEADLESS-1"]["path"].is_null());

    let get_human = isolated(BIN, base).arg("get").output().unwrap();
    assert!(get_human.status.success());
    let get_s = String::from_utf8(get_human.stdout).unwrap();
    assert!(get_s.contains("HEADLESS-1"));
    assert!(get_s.contains("color  #1a1b26"));

    let color_json = isolated(BIN, base)
        .args(["color", "#223344", "--json"])
        .output()
        .unwrap();
    assert!(color_json.status.success());
    let color_v: Value = serde_json::from_slice(&color_json.stdout).unwrap();
    assert_eq!(color_v["ok"], true);
    assert_eq!(color_v["current"]["HEADLESS-1"]["color"], "#223344");
    assert_eq!(events.read()["event"], "changed");

    let state_file = base.join("state/wallpix/state.json");
    assert!(state_file.exists());
    let saved_state: Value = serde_json::from_slice(&fs::read(&state_file).unwrap()).unwrap();
    assert_eq!(saved_state["outputs"]["all"]["kind"], "clear");
    assert_eq!(saved_state["outputs"]["all"]["color"], "#223344");

    // 3. Random picker: non-recursive picks img_a, recursive alternates without repeating.
    let rand1 = isolated(BIN, base)
        .args(["random", walls.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(rand1.status.success());
    let chosen1 = String::from_utf8(rand1.stdout).unwrap().trim().to_owned();
    assert_eq!(Path::new(&chosen1), img_a.canonicalize().unwrap());

    let rand2 = isolated(BIN, base)
        .args(["random", walls.to_str().unwrap(), "--recursive", "--json"])
        .output()
        .unwrap();
    assert!(rand2.status.success());
    let rand2_v: Value = serde_json::from_slice(&rand2.stdout).unwrap();
    assert_eq!(rand2_v["ok"], true);
    assert_eq!(
        Path::new(rand2_v["path"].as_str().unwrap()),
        img_b.canonicalize().unwrap()
    );

    let rand3 = isolated(BIN, base)
        .args(["random", walls.to_str().unwrap(), "--recursive"])
        .output()
        .unwrap();
    assert!(rand3.status.success());
    let chosen3 = String::from_utf8(rand3.stdout).unwrap().trim().to_owned();
    assert_eq!(Path::new(&chosen3), img_a.canonicalize().unwrap());

    // 4. Restart daemon with --restore and confirm img_a is restored automatically.
    drop(events);
    daemon.take();
    let _ = fs::remove_file(&socket);
    daemon = Some(Process(
        isolated(BIN, base)
            .args(["daemon", "--restore"])
            .spawn()
            .unwrap(),
    ));
    wait(&socket);
    let restored = wait_for_current(&socket, |cur| {
        cur["HEADLESS-1"]["path"].as_str() == img_a.canonicalize().unwrap().to_str()
    });
    assert_eq!(
        restored["current"]["HEADLESS-1"]["path"],
        json!(img_a.canonicalize().unwrap())
    );

    // 5. Modify state.json to solid colour and run `wallpix restore` on running daemon.
    fs::write(
        &state_file,
        serde_json::to_vec_pretty(&json!({
            "version": 1,
            "outputs": {
                "all": {"kind": "clear", "color": "#445566"}
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let restore_cli = isolated(BIN, base).arg("restore").output().unwrap();
    assert!(restore_cli.status.success());
    let restore_s = String::from_utf8(restore_cli.stdout).unwrap();
    assert!(restore_s.contains("Restored HEADLESS-1"));
    let get_after = isolated(BIN, base)
        .args(["get", "--json"])
        .output()
        .unwrap();
    let get_after_v: Value = serde_json::from_slice(&get_after.stdout).unwrap();
    assert_eq!(get_after_v["current"]["HEADLESS-1"]["color"], "#445566");

    // 6. Restart daemon with --restore pointing to a deleted image: must NOT crash!
    fs::write(
        &state_file,
        serde_json::to_vec_pretty(&json!({
            "version": 1,
            "outputs": {
                "all": {"kind": "set", "path": base.join("deleted.png")}
            }
        }))
        .unwrap(),
    )
    .unwrap();
    daemon.take();
    let _ = fs::remove_file(&socket);
    let _daemon = Process(
        isolated(BIN, base)
            .args(["daemon", "--restore"])
            .spawn()
            .unwrap(),
    );
    wait(&socket);
    let healthy = isolated(BIN, base)
        .args(["outputs", "--json"])
        .output()
        .unwrap();
    assert!(healthy.status.success());
    let restore_missing = isolated(BIN, base)
        .args(["restore", "--json"])
        .output()
        .unwrap();
    assert!(restore_missing.status.success());
    let rm_v: Value = serde_json::from_slice(&restore_missing.stdout).unwrap();
    assert_eq!(rm_v["ok"], true);
    assert_eq!(rm_v["skipped"][0]["output"], "HEADLESS-1");
}
