//! Run the actual launch command against a portable folder without installing anything.
use gear_addon_live::{
    host::{AppInfo, Session},
    job::{Code, Media, Request},
    npy::{self, Picture},
    runs::{Jobs, State},
};
use serde_json::{json, Value};
use std::{
    env, fs,
    net::TcpListener,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[path = "jobs/command.rs"]
mod command;
#[path = "../src/fake.rs"]
mod fake;

fn stand_in(args: &[String]) {
    let home = PathBuf::from(env::var_os("GEAR_COMFYUI_HOME").unwrap());
    let arg = |name| &args[args.iter().position(|a| a == name).unwrap() + 1];
    assert!(args[1].ends_with("main.py"));
    assert_eq!(arg("--listen"), "127.0.0.1");
    assert_eq!(arg("--reserve-vram"), "3.5");
    assert!(env::current_dir().unwrap().starts_with(&home));
    for name in [
        "--base-directory",
        "--input-directory",
        "--output-directory",
        "--user-directory",
        "--temp-directory",
        "--extra-model-paths-config",
    ] {
        assert!(Path::new(arg(name)).starts_with(&home));
    }
    let yaml = fs::read_to_string(arg("--extra-model-paths-config")).unwrap();
    assert!(yaml.contains("custom_nodes") && yaml.contains("ComfyUI/models") && yaml.contains("more-models"));
    if home.join("silent").exists() {
        return std::thread::sleep(Duration::from_secs(20));
    }
    let mut spec = fake::Spec::new(json!({}), "", "", "", "");
    spec.stats["system"]["argv"] = Value::Null;
    spec.port = arg("--port").parse().unwrap();
    let server = fake::FakeServer::start(spec);
    assert_eq!(server.url, format!("http://127.0.0.1:{}", arg("--port")));
    server.state.lock().unwrap().running = Some("other".into());
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(30) {
        if home.join("idle").exists() {
            let mut state = server.state.lock().unwrap();
            assert!(state.uploads.is_empty() && state.prompts.is_empty());
            state.running = None;
            fs::write(home.join("ready"), "").unwrap();
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_secs(20));
}

fn snapshot(dir: &Path) -> Vec<(PathBuf, std::time::SystemTime, Vec<u8>)> {
    let mut files = vec![];
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let data = if path.is_dir() {
            files.extend(snapshot(&path));
            vec![]
        } else {
            fs::read(&path).unwrap()
        };
        files.push((path.clone(), path.metadata().unwrap().modified().unwrap(), data));
    }
    files.sort();
    files
}

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.iter().any(|a| a.ends_with("main.py")) {
        assert_eq!(args[0], "-B");
        return stand_in(&args);
    }
    let root = env::temp_dir().join(format!("gear-linked-{}", std::process::id()));
    let home = root.join("home");
    let portable = root.join("portable");
    let folder = portable.join("ComfyUI");
    let python = portable.join("python_embeded").join(if cfg!(windows) { "python.exe" } else { "python" });
    fs::create_dir(&root).unwrap();
    fs::create_dir(&home).unwrap();
    fs::create_dir_all(python.parent().unwrap()).unwrap();
    fs::copy(env::current_exe().unwrap(), &python).unwrap();
    fs::create_dir_all(folder.join("custom_nodes")).unwrap();
    fs::write(folder.join("main.py"), "").unwrap();
    fs::write(folder.join("nodes.py"), "").unwrap();
    fs::write(folder.join("extra_model_paths.yaml"), "keep").unwrap();
    let before = snapshot(&portable);
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut cfg = json!({"linked":true,"folder":folder,"python":python,"port":port,"backend":"cpu","extra_models":"more-models"});
    fs::write(home.join("servers.json"), cfg.to_string()).unwrap();
    env::set_var("GEAR_COMFYUI_HOME", &home);
    env::set_var("GEAR_WORKFLOWS", Path::new(env!("CARGO_MANIFEST_DIR")).join("data/workflows"));
    let session = Session::new(
        Path::new(env!("CARGO_BIN_EXE_gear-addon-comfyui")),
        AppInfo {
            id: "test".into(),
            version: "1".into(),
            language: "en".into(),
        },
    );
    let call = |name, args| command::run(&session, name, args);
    let started = call("server_start", json!({"reserve_gb":3.5})).unwrap();
    assert_eq!(started["linked"], true);
    assert_eq!(started["installed"], false);
    assert_eq!(started["started_by"], "addon");
    cfg["listen_all"] = json!(true);
    fs::write(home.join("servers.json"), cfg.to_string()).unwrap();
    let start = Instant::now();
    loop {
        let status = call("server_status", json!({})).unwrap();
        assert_eq!(status["running"], true);
        assert_eq!(status["started_by"], "addon");
        assert_eq!(status["open_to_network"], false);
        if status["ready"] == true {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(call("server_start", json!({"reserve_gb":4})).unwrap_err().code, "reserve_too_low");
    assert_eq!(call("server_start", json!({})).unwrap()["reserve_gb"], 3.5);
    assert_eq!(call("server_stop", json!({})).unwrap_err().code, "server_busy");
    assert_eq!(call("server_stop", json!({"force":true})).unwrap_err().code, "server_busy");
    let jobs = Jobs::new(&session, "gear.comfyui", env!("CARGO_PKG_VERSION"));
    let plate = Picture {
        width: 1,
        height: 1,
        channels: 4,
        values: vec![1.; 4],
    };
    npy::write(&home.join("plate.0001.npy"), &plate).unwrap();
    let clip = Media::frames(home.join("plate.####.npy").to_str().unwrap(), 1, 1).space("acescg");
    let request = Request {
        task: "ltx_deblur.hdr_files".into(),
        inputs: [("A".into(), clip)].into(),
        ..Default::default()
    };
    let run = jobs.start(request, &home.join("result"), Default::default());
    let State::Failed(fault) = run.wait(|_| ()) else {
        panic!("expected missing nodes")
    };
    assert_eq!(fault.code, Code::Unavailable);
    assert!(fault.message.text.contains("LTXVLoadEXRSequence"), "{fault}");
    fs::write(home.join("idle"), "").unwrap();
    while !home.join("ready").exists() {
        assert!(start.elapsed() < Duration::from_secs(15));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(call("server_stop", json!({})).unwrap()["stopped"], true);
    let stopped = call("server_status", json!({})).unwrap();
    assert_eq!(stopped["running"], false);
    assert_eq!(stopped.get("started_by"), Some(&Value::Null));
    // One that never answers can still be stopped, but only when asked to.
    fs::write(home.join("silent"), "").unwrap();
    cfg["listen_all"] = json!(false);
    fs::write(home.join("servers.json"), cfg.to_string()).unwrap();
    call("server_start", json!({"reserve_gb":3.5})).unwrap();
    let refused = call("server_stop", json!({})).unwrap_err();
    assert_eq!(refused.code, "queue_unknown");
    assert!(refused.hint.unwrap().contains("force"));
    assert_eq!(call("server_stop", json!({"force":true})).unwrap()["stopped"], true);
    assert_eq!(call("server_status", json!({})).unwrap()["running"], false);
    assert!(snapshot(&portable) == before, "the linked folder changed");
    drop(session);
    fs::remove_dir_all(root).unwrap();
}
