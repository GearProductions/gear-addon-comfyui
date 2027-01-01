//! Run the add-on as a Gear application would.
use gear_addon_live::{
    host::{AppInfo, Session},
    job::{self, Code, Fault, Kind, Listing, Media, Record, Request, Stage},
    npy::{self, Picture},
    runs::{self, Jobs, Options, Run, State, Status},
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};
#[path = "../src/fake.rs"]
mod fake;
use fake::{FakeServer, Spec};
#[path = "jobs/command.rs"]
mod command;
#[path = "jobs/still.rs"]
mod still;

fn spec() -> Spec {
    preset(include_str!("../data/workflows/ltx_deblur/manifest.toml"))
}

fn preset(manifest: &str) -> Spec {
    let m: toml::Value = toml::from_str(manifest).unwrap();
    let server = &m["pipelines"][0]["server"];
    let mut info = json!({});
    for n in server["nodes"].as_array().unwrap() {
        info[n.as_str().unwrap()] = json!({})
    }
    let mut s = Spec::new(info, "exr", "path", "save", "output_dir");
    for model in server["models"].as_array().unwrap() {
        let (folder, name) = model.as_str().unwrap().split_once('/').unwrap();
        s.models.entry(folder.into()).or_default().push(name.into());
    }
    s
}

// Session inherits the environment. Run each test in its own process so homes cannot clash.
fn with_home(test: impl FnOnce(&Path)) {
    let thread = std::thread::current();
    let name = thread.name().unwrap();
    if std::env::var("GEAR_COMFYUI_TEST").as_deref() == Ok(name) {
        return test(Path::new(&std::env::var_os("GEAR_COMFYUI_HOME").unwrap()));
    }
    let dir = std::env::temp_dir().join(format!("gear-comfyui-{}-{:?}", std::process::id(), thread.id()));
    fs::create_dir(&dir).unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--no-capture"])
        .env("GEAR_COMFYUI_TEST", name)
        .env("GEAR_COMFYUI_HOME", &dir)
        .env("GEAR_WORKFLOWS", Path::new(env!("CARGO_MANIFEST_DIR")).join("data/workflows"))
        .output()
        .unwrap();
    let ran = dir.join("servers.json").is_file();
    let _ = fs::remove_dir_all(dir);
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success() && ran, "{stdout} {stderr}");
    assert!(!stdout.contains("127.0.0.1") && !stderr.contains("127.0.0.1"));
}

fn checked<T: std::fmt::Debug>(output: T) -> T {
    assert!(!format!("{output:?}").contains("127.0.0.1"));
    output
}

fn check_queries(state: &fake::State, folders: &[&str]) {
    let mut expected = state.prompts[0]
        .as_object()
        .unwrap()
        .values()
        .map(|n| format!("/object_info/{}", n["class_type"].as_str().unwrap()))
        .chain(folders.iter().map(|f| format!("/models/{f}")))
        .collect::<Vec<_>>();
    expected.sort();
    expected.dedup();
    let mut actual: Vec<_> = state
        .requests
        .iter()
        .filter(|p| p.starts_with("/object_info") || p.starts_with("/models"))
        .cloned()
        .collect();
    actual.sort();
    assert_eq!(actual, expected);
}

struct Setup {
    dir: PathBuf,
    server: FakeServer,
    session: Session,
    jobs: Jobs,
}
const HDR: &str = "ltx_deblur.hdr_files";
const SDR: &str = "ltx_deblur.sdr_files";
impl Setup {
    fn new(home: &Path, s: Spec) -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let server = FakeServer::start(s);
        let port = server.url.rsplit(':').next().unwrap().parse::<u16>().unwrap();
        let dir = home.join(NEXT.fetch_add(1, Ordering::Relaxed).to_string());
        fs::create_dir(&dir).unwrap();
        fs::write(
            home.join("servers.json"),
            json!({"port":port,"servers":[{"id":"outside","address":server.url}]}).to_string(),
        )
        .unwrap();
        for f in 1001..=1003 {
            let p = Picture {
                width: 7,
                height: 5,
                channels: 4,
                values: [(f - 1000) as f32, 0.5, 0.25, 1.].repeat(35),
            };
            npy::write(&dir.join(format!("plate.{f}.npy")), &p).unwrap()
        }
        let session = Session::new(
            Path::new(env!("CARGO_BIN_EXE_gear-addon-comfyui")),
            AppInfo {
                id: "test".into(),
                version: "1".into(),
                language: "en".into(),
            },
        );
        let jobs = Jobs::new(&session, "gear.comfyui", env!("CARGO_PKG_VERSION"));
        Self { dir, server, session, jobs }
    }

    fn listing(&self) -> Arc<Listing> {
        checked(self.jobs.wait_listing()).unwrap()
    }

    fn command(&self, name: &str) -> gear_addon_live::CommandResult {
        command::run(&self.session, name, json!({}))
    }

    fn plate(&self, task: &str, input: &str, space: &str) -> Request {
        let clip = Media::frames(self.dir.join("plate.####.npy").to_str().unwrap(), 1001, 1003).space(space);
        Request {
            task: task.into(),
            inputs: [(input.into(), clip)].into(),
            ..Default::default()
        }
    }

    fn variant(&self, task: &str) -> Request {
        let mut request = self.plate(task, "A", if task == SDR { "srgb" } else { "acescg" });
        request.inputs.get_mut("A").unwrap().rate = Some(24.);
        request.settings.insert("seed".into(), json!(-1));
        request
    }

    fn start(&self, request: Request) -> Run {
        self.jobs.start(request, &self.dir.join("out"), Options::default())
    }

    fn run(&self, request: Request) -> Status {
        let run = self.start(request);
        let state = wait(&run, |_| ());
        assert!(matches!(state, State::Done(_)), "{state:?}");
        run.status()
    }

    fn fail(&self, request: Request) -> Fault {
        match wait(&self.start(request), |_| ()) {
            State::Failed(fault) => fault,
            other => panic!("expected failure, got {other:?}"),
        }
    }
}

fn wait(run: &Run, mut show: impl FnMut(&Status)) -> State {
    let state = run.wait(|s| show(checked(s)));
    checked(run.status());
    state
}

#[test]
fn local_commands_recognise_an_external_server_and_only_free_it_when_idle() {
    with_home(|home| {
        let mut s = spec();
        s.stats["devices"] = json!([{"vram_free": 123456}]);
        s.stats["loaded_models"] = json!(["model"]);
        let t = Setup::new(home, s);
        let status = t.command("server_status").unwrap();
        assert_eq!(status["started_by"], "external");
        assert_eq!(status["address"], t.server.url);
        assert_eq!(status["running"], true);
        assert_eq!(status["ready"], true);
        assert_eq!(status["open_to_network"], false);
        assert_eq!(status["vram_free"], 123456);
        assert_eq!(status["loaded_models"], json!(["model"]));
        assert_eq!(t.command("server_stop").unwrap_err().code, "not_owned");
        assert_eq!(t.command("server_start").unwrap_err().code, "not_owned");
        let state = &t.server.state;
        state.lock().unwrap().running = Some("other".into());
        assert_eq!(t.command("unload").unwrap_err().code, "server_busy");
        state.lock().unwrap().running = None;
        state.lock().unwrap().pending.push("other".into());
        assert_eq!(t.command("unload").unwrap_err().code, "server_busy");
        state.lock().unwrap().pending.clear();
        state.lock().unwrap().bad_queue = true;
        assert_eq!(t.command("unload").unwrap_err().code, "queue_unknown");
        state.lock().unwrap().bad_queue = false;
        assert!(state.lock().unwrap().frees.is_empty());
        let reply = t.command("unload").unwrap();
        assert_eq!(reply["requested"], json!({"unload_models": true, "free_memory": true}));
        assert_eq!(state.lock().unwrap().frees, [reply["requested"].clone()]);
    });
}

#[test]
fn unload_after_checks_the_queue_on_success_and_failure() {
    with_home(|home| {
        for (enabled, failed, running, pending) in [
            (false, false, false, false),
            (true, false, false, false),
            (true, true, false, false),
            (true, true, true, false),
            (true, false, false, true),
        ] {
            let mut s = spec();
            s.polls_before_done = 0;
            if failed {
                s.missing_file = Some("f_00002.exr".into());
            }
            let t = Setup::new(home, s);
            let mut request = t.variant(HDR);
            if enabled {
                request.settings.insert("unload_after".into(), json!(true));
            }
            if running {
                t.server.state.lock().unwrap().running = Some("other".into());
            }
            if pending {
                t.server.state.lock().unwrap().pending.push("other".into());
            }
            if failed {
                assert!(t.fail(request).to_string().contains("f_00002.exr"));
            } else {
                t.run(request);
            }
            assert_eq!(t.server.state.lock().unwrap().frees.len(), usize::from(enabled && !running && !pending));
        }
    });
}

#[test]
fn wrong_space_is_refused_before_upload() {
    with_home(|home| {
        let t = Setup::new(home, spec());
        let listing = t.listing();
        for (task, input, space, wanted) in [
            (HDR, "A", "Studio Log", "acescg"),
            (SDR, "A", "acescg", "srgb"),
            ("matte", "clip", "rec709", "srgb"),
            ("erase", "clip", "raw", "srgb"),
        ] {
            assert_eq!(listing.task(task).unwrap().inputs[0].space, wanted);
            let mut request = t.plate(task, input, space);
            if task == "erase" {
                request.inputs.insert("mask".into(), request.inputs["clip"].clone());
            }
            let fault = t.fail(request);
            assert_eq!(fault.code, Code::BadInput);
            let end = fault.to_string();
            assert!(end.contains(wanted) && end.contains(space), "{end}");
            assert!(!t.dir.join("out").exists());
        }
        let mut request = t.plate("erase", "clip", "srgb");
        request.inputs.insert("mask".into(), request.inputs["clip"].clone());
        let fault = t.fail(request);
        assert_eq!(fault.code, Code::BadInput);
        let end = fault.to_string();
        assert!(end.contains("mask") && end.contains("raw"), "{end}");
        assert!(t.server.state.lock().unwrap().uploads.is_empty());
    });
}

#[test]
fn sdr_to_hdr_returns_linear_highlights() {
    with_home(|home| {
        let t = Setup::new(home, preset(include_str!("../data/workflows/ltx_sdr_to_hdr/manifest.toml")));
        let task = "ltx_sdr_to_hdr.hdr_files";
        assert_eq!(t.listing().task(task).unwrap().outputs[0].space, "acescg");
        t.run(t.plate(task, "A", "srgb"));
        let out = t.dir.join("out");
        let record = Record::open(&out).unwrap();
        assert_eq!(record.outcome.outputs["result"].space, "acescg");
        let frame = gear_addon_live::exr::read(&record.file(&out, "result", 1003).unwrap()).unwrap();
        assert_eq!(frame.values[0], 3.);
    });
}

#[test]
fn unavailable_variant_names_the_fix_before_upload() {
    with_home(|home| {
        let t = Setup::new(home, spec());
        let fault = t.fail(t.variant(SDR));
        assert_eq!(fault.code, Code::Unavailable);
        let end = fault.to_string();
        assert!(end.contains(HDR) && end.contains("SaveImageAdvanced"), "{end}");
        let mut outside = t.variant(HDR);
        outside.target = "outside".into();
        assert!(t.fail(outside).to_string().contains("allowed"));
        assert!(t.server.state.lock().unwrap().uploads.is_empty());
        assert!(!t.dir.join("out").exists());
    });
}

#[test]
fn files_variant_has_its_own_key_and_a_whole_result() {
    with_home(|home| {
        let t = Setup::new(home, spec());
        let list = t.listing();
        assert_eq!(list.tasks.iter().filter(|v| v.id.starts_with("ltx_")).count(), 22);
        let spaces = |task: &str| {
            list.task(task)
                .unwrap()
                .inputs
                .iter()
                .filter(|p| !p.space.is_empty())
                .map(|p| (p.id.clone(), json!(p.space)))
                .collect::<Value>()
        };
        assert_eq!(spaces(HDR), json!({"A": "acescg"}));
        assert_eq!(spaces(SDR), json!({"A": "srgb"}));
        assert_eq!(spaces("erase"), json!({"clip": "srgb", "mask": "raw"}));
        let key = |id| {
            let mut request = job::check(&list, &t.variant(id)).unwrap();
            job::fingerprint(list.task(id).unwrap(), &mut request, &|| true).unwrap();
            checked((&request, list.refusal(&request)));
            checked(t.jobs.key(&request)).unwrap()
        };
        let hdr = key(HDR);
        assert_ne!(key(SDR), hdr);
        let mut running = false;
        let state = wait(&t.start(t.variant(HDR)), |s| running |= s.progress.stage == Stage::Running);
        assert!(matches!(state, State::Done(_)), "{state:?}");
        assert!(running);
        let out = t.dir.join("out");
        let record = Record::open(&out).unwrap();
        assert_eq!(hdr, record.key);
        let result = &record.outcome.outputs["result"];
        assert_eq!(
            (result.first, result.last, result.width, result.height, result.rate),
            (Some(1001), Some(1003), Some(7), Some(5), Some(24.))
        );
        for f in 1001..=1003 {
            let p = gear_addon_live::exr::read(&record.file(&out, "result", f).unwrap()).unwrap();
            assert_eq!(p.values, [(f - 1000) as f32, 0.5, 0.25, 1.].repeat(35))
        }
        assert!(t.run(t.variant(HDR)).reused);
        let st = t.server.state.lock().unwrap();
        assert_eq!(st.prompts.len(), 1);
        assert_eq!(st.prompts[0]["noise"]["inputs"]["noise_seed"], record.outcome.used["seed"]);
        check_queries(&st, &["diffusion_models", "text_encoders", "vae", "loras"]);
        assert_eq!(st.uploads.keys().filter(|k| k.contains("/A/") && k.ends_with(".exr")).count(), 9);
    });
}

#[test]
fn lora_strength_is_optional_and_the_graph_gets_its_default() {
    with_home(|home| {
        let t = Setup::new(home, spec());
        let listing = t.listing();
        let strength = listing.task(HDR).unwrap().settings.iter().find(|s| s.id == "strength").unwrap();
        assert!(strength.extra);
        assert!(!strength.hidden);
        assert_eq!(strength.default, 1.0);
        let run = |given: Option<f64>, reused: bool, prompts: usize| {
            let mut request = t.variant(HDR);
            if let Some(value) = given {
                request.settings.insert("strength".into(), json!(value));
            }
            assert_eq!(t.run(request).reused, reused);
            let record = Record::open(&t.dir.join("out")).unwrap();
            assert_eq!(record.settings.get("strength").map(|v| v.as_f64().unwrap()), given.filter(|v| *v != 1.0));
            let state = t.server.state.lock().unwrap();
            assert_eq!(state.prompts.len(), prompts);
            assert_eq!(state.prompts.last().unwrap()["lora"]["inputs"]["strength_model"], given.unwrap_or(1.0));
            record.key
        };
        let key = run(None, false, 1);
        assert_eq!(run(Some(1.0), true, 1), key);
        assert_ne!(run(Some(0.75), false, 2), key);
    });
}

#[test]
fn sdr_sends_srgb_samples_in_individual_exrs() {
    with_home(|home| {
        let mut s = spec();
        s.object_info["SaveImageAdvanced"] = json!({});
        s.output_dir_field = "filename_prefix".into();
        let t = Setup::new(home, s);
        t.run(t.plate(SDR, "A", "srgb"));
        let state = t.server.state.lock().unwrap();
        let graph = &state.prompts[0];
        let folder = graph["exr"]["inputs"]["path"].as_str().unwrap();
        assert_eq!(graph["exr"]["inputs"]["frame_rate"], 24.);
        assert_eq!(graph["exr"]["inputs"]["color_space"], "acescct");
        let path = t.dir.join("sent.exr");
        for i in 0..9 {
            fs::write(&path, &state.uploads[&format!("{folder}/f_{i:05}.exr")]).unwrap();
            let frame = gear_addon_live::exr::read(&path).unwrap();
            assert_eq!(&frame.values[1..3], &[0.5, 0.25]);
        }
        assert!(!state.uploads.keys().any(|k| k.ends_with(".mov")));
    });
}

#[test]
fn missing_model_and_missing_frame() {
    with_home(|home| {
        let mut s = spec();
        s.models.get_mut("loras").unwrap().clear();
        let t = Setup::new(home, s);
        let fault = t.fail(t.variant(HDR));
        assert_eq!(fault.code, Code::Unavailable);
        assert!(fault.to_string().contains("safetensors"), "{fault}");
        assert!(t.server.state.lock().unwrap().uploads.is_empty());
        let mut s = spec();
        s.missing_file = Some("f_00002.exr".into());
        let t = Setup::new(home, s);
        assert!(t.fail(t.variant(HDR)).to_string().contains("f_00002.exr"));
        assert!(!t.dir.join("out").exists());
    });
}
#[test]
fn cancel_removes_the_prompt_and_leaves_no_folder() {
    with_home(|home| {
        let mut s = spec();
        s.polls_before_done = 100;
        let t = Setup::new(home, s);
        let mut request = t.variant(HDR);
        request.settings.insert("unload_after".into(), json!(true));
        let run = t.start(request);
        let start = Instant::now();
        while t.server.state.lock().unwrap().prompts.is_empty() {
            assert!(start.elapsed() < Duration::from_secs(12));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(t.command("unload").unwrap_err().code, "server_busy");
        t.server.state.lock().unwrap().running = Some("fake-1".into());
        assert!(checked(runs::cancel(run.folder(), runs::STOP_LIMIT + Duration::from_secs(10))).unwrap());
        assert_eq!(wait(&run, |_| ()), State::Cancelled);
        assert_eq!(t.server.state.lock().unwrap().cancelled, ["fake-1"]);
        assert_eq!(t.server.state.lock().unwrap().interrupted, ["fake-1"]);
        assert_eq!(t.server.state.lock().unwrap().frees, [json!({"unload_models":true,"free_memory":true})]);
        assert!(!t.dir.join("out").exists());
    });
}
#[test]
fn refused_frame_and_imported_movie_give_upload_limits_before_submit() {
    with_home(|home| {
        let mut s = spec();
        s.upload_limit = Some(57);
        for class in ["LoadVideo", "GetVideoComponents", "SaveImageAdvanced"] {
            s.object_info[class] = json!({});
        }
        let t = Setup::new(home, s);
        fs::write(
            t.dir.join("video.json"),
            json!({
                "1":{"class_type":"LoadVideo","inputs":{"file":""}},
                "2":{"class_type":"GetVideoComponents","inputs":{"video":["1",0]}},
                "3":{"class_type":"SaveImageAdvanced","inputs":{"images":["2",0],"filename_prefix":"out"}}
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(checked(t.jobs.import(&t.dir.join("video.json"))).unwrap(), ["video"]);
        for (task, file) in [(SDR, ".exr"), ("video", "clip.mov")] {
            let why = t.fail(t.plate(task, "A", "srgb")).to_string();
            for want in [file, "413", "57 bytes", "--max-upload-size"] {
                assert!(why.contains(want), "{why}");
            }
            assert_eq!(why.contains("LTXVLoadEXRSequence"), task == "video");
            assert!(!t.dir.join("out").exists());
        }
        assert!(t.server.state.lock().unwrap().prompts.is_empty());
    });
}

#[test]
fn import_refuses_finished_video() {
    with_home(|home| {
        let t = Setup::new(home, spec());
        let path = t.dir.join("sample.json");
        fs::write(
            &path,
            json!({"1":{"class_type":"LoadVideo","inputs":{}},"2":{"class_type":"SaveVideo","inputs":{"video":["1",0]}}}).to_string(),
        )
        .unwrap();
        let import = || checked(t.jobs.import(&path));
        assert!(import().unwrap_err().to_string().contains("finished video"));
        assert!(!home.join("workflows/sample").exists());
        fs::write(
            &path,
            json!({"1":{"class_type":"LoadImage","inputs":{}},"2":{"class_type":"SaveImage","inputs":{"images":["1",0]}}}).to_string(),
        )
        .unwrap();
        assert_eq!(import().unwrap(), ["sample"]);
        assert_eq!(t.listing().task("sample").unwrap().inputs[0].kind, Kind::Picture);
    });
}

const VIDEO_VAE: &str = "ltx-2.5-video-vae-conv-bf16.safetensors";
const ALT_VAE: &str = "ltx-2.5-video-vae-bf16.safetensors";

fn shot_server(erase: bool, video_vaes: &[&str]) -> Spec {
    let mut info = json!({});
    for class in [
        "CFGGuider",
        "CLIPLoader",
        "CLIPTextEncode",
        "EmptyAudio",
        "EmptyLTXVLatentVideo",
        "ImageScale",
        "ImageToMask",
        "KSamplerSelect",
        "LTXAddVideoICLoRAGuide",
        "LTXAddVideoICLoRAGuideAdvanced",
        "LTXICLoRALoaderModelOnly",
        "LTXVConcatAVLatent",
        "LTXVConditioning",
        "LTXVCropGuides",
        "LTXVDilateVideoMask",
        "LTXVInpaintPreprocess",
        "LTXVLaplacianPyramidBlend",
        "LTXVSeparateAVLatent",
        "LTXVSetAudioRefTokens",
        "LTXVTiledVAEDecode",
        "ManualSigmas",
        "RandomNoise",
        "SamplerCustomAdvanced",
        "SaveImageAdvanced",
        "UNETLoader",
        "VAEDecodeTiled",
        "VAEEncodeAudio",
        "VAEEncodeTiled",
        "VAELoader",
        "LTXVLoadEXRSequence",
    ] {
        info[class] = json!({});
    }
    let mut s = Spec::new(
        info,
        if erase { "29" } else { "9" },
        "path",
        if erase { "46" } else { "24" },
        "filename_prefix",
    );
    for (kind, name) in [
        ("diffusion_models", "ltx-2.5-22b-distilled-transformer-comfy-int8-convrot.safetensors"),
        ("loras", "ltx-2.5-22b-ic-lora-alpha-gen-0.9.safetensors"),
        ("text_encoders", "gemma4-12b-with-proj-ltx-2.5-comfy-int8-convrot.safetensors"),
        ("vae", "ltx-2.5-audio-vae-bf16.safetensors"),
        ("loras", "ltx-2.3-22b-ic-lora-in-outpainting-0.9.safetensors"),
    ] {
        s.models.entry(kind.into()).or_default().push(name.into());
    }
    s.models.get_mut("vae").unwrap().extend(video_vaes.iter().map(|&name| name.to_owned()));
    s
}

#[test]
fn matte_and_erase_choose_the_video_vae_before_upload() {
    with_home(|home| {
        for task in ["matte", "erase"] {
            for (files, expected) in [
                (&[VIDEO_VAE][..], Some(VIDEO_VAE)),
                (&[ALT_VAE], Some(ALT_VAE)),
                (&[ALT_VAE, VIDEO_VAE], Some(VIDEO_VAE)),
                (&[], None),
            ] {
                let t = Setup::new(home, shot_server(task == "erase", files));
                let frame = Media::frames(t.dir.join("plate.####.npy").to_str().unwrap(), 1001, 1001);
                let mut request = Request {
                    task: task.into(),
                    inputs: [("clip".into(), frame.clone().space("srgb"))].into(),
                    ..Default::default()
                };
                if task == "erase" {
                    request.inputs.insert("mask".into(), frame.space("raw"));
                }
                if let Some(name) = expected {
                    t.run(request);
                    let record = Record::open(&t.dir.join("out")).unwrap();
                    assert!(record.outcome.meta["models"].as_array().unwrap().contains(&json!(format!("vae/{name}"))));
                    let state = t.server.state.lock().unwrap();
                    let graph = &state.prompts[0];
                    assert_eq!(graph["7"]["inputs"]["vae_name"], name);
                    assert_eq!(graph["8"]["inputs"]["vae_name"], "ltx-2.5-audio-vae-bf16.safetensors");
                } else {
                    let fault = t.fail(request);
                    assert_eq!(fault.code, Code::Unavailable);
                    assert!(fault.to_string().contains(&format!("vae/{VIDEO_VAE}")), "{fault}");
                    let state = t.server.state.lock().unwrap();
                    assert!(state.uploads.is_empty() && state.prompts.is_empty());
                }
            }
        }
    });
}

#[test]
fn matte_crops_back_to_the_shot() {
    with_home(|home| {
        let mut s = shot_server(false, &[VIDEO_VAE]);
        s.models.insert("unused".into(), vec!["other.safetensors".into()]);
        let t = Setup::new(home, s);
        t.run(t.plate("matte", "clip", "srgb"));
        let out = t.dir.join("out");
        let r = Record::open(&out).unwrap();
        assert_eq!(r.outcome.outputs["result"].space, "raw");
        for f in 1001..=1003 {
            let p = gear_addon_live::exr::read(&r.file(&out, "result", f).unwrap()).unwrap();
            assert_eq!((p.width, p.height), (7, 5));
            assert!(p.values.iter().all(|v| (*v - 0.5).abs() <= 0.5 / 255. + 1e-6));
        }
        let state = t.server.state.lock().unwrap();
        let g = &state.prompts[0];
        check_queries(&state, &["diffusion_models", "text_encoders", "vae", "loras"]);
        assert_eq!(g["10"]["inputs"]["length"], 9);
        assert_eq!(g["11"]["inputs"]["image"], json!(["9", 0]));
        let frame = uploaded_rgb(&t, &state, "9");
        assert_eq!((frame.width, frame.height), (32, 32));
        assert_eq!(frame.values[1], 0.5);
    });
}

#[test]
fn alpha_gen_uses_green() {
    with_home(|home| {
        let mut s = preset(include_str!("../data/workflows/ltx_alpha_gen/manifest.toml"));
        s.output_dir_field = "filename_prefix".into();
        let t = Setup::new(home, s);
        t.run(t.plate("ltx_alpha_gen.sdr_files", "A", "srgb"));
        let out = t.dir.join("out");
        let record = Record::open(&out).unwrap();
        assert_eq!(record.outcome.outputs["result"].space, "raw");
        let mask = gear_addon_live::exr::read(&record.file(&out, "result", 1001).unwrap()).unwrap();
        assert_eq!(mask.values, vec![0.5; 7 * 5 * 4]);
    });
}

fn uploaded_rgb(t: &Setup, state: &fake::State, id: &str) -> Picture {
    let node = &state.prompts[0][id];
    assert_eq!(node["class_type"], "LTXVLoadEXRSequence");
    let inputs = &node["inputs"];
    assert_eq!(inputs["trim_to_8k1"], false);
    assert_eq!(inputs["color_space"], "acescct");
    let key = format!("{}/f_00000.exr", inputs["path"].as_str().unwrap());
    let path = t.dir.join("uploaded.exr");
    fs::write(&path, &state.uploads[&key]).unwrap();
    let p = gear_addon_live::exr::read(&path).unwrap();
    assert_eq!(p.channels, 3);
    p
}
#[test]
fn erase_sends_two_resolutions_and_returns_a_patch() {
    with_home(|home| {
        let t = Setup::new(home, shot_server(true, &[VIDEO_VAE]));
        for name in ["shot", "mask"] {
            let mut values = [0.25, 0.5, 0.75, 1.].repeat(32 * 32);
            if name == "mask" {
                values.fill(0.);
                values[(16 * 32 + 16) * 4] = 1.;
            }
            npy::write(
                &t.dir.join(format!("{name}.0001.npy")),
                &Picture {
                    width: 32,
                    height: 32,
                    channels: 4,
                    values,
                },
            )
            .unwrap();
        }
        let frames = |name| Media::frames(t.dir.join(format!("{name}.####.npy")).to_str().unwrap(), 1, 1);
        t.run(Request {
            task: "erase".into(),
            inputs: [
                ("clip".into(), frames("shot").space("srgb")),
                ("mask".into(), frames("mask").space("raw")),
            ]
            .into(),
            ..Default::default()
        });
        let out = t.dir.join("out");
        let r = Record::open(&out).unwrap();
        let p = gear_addon_live::exr::read(&r.file(&out, "result", 1).unwrap()).unwrap();
        assert_eq!((p.width, p.height), (32, 32));
        assert_eq!(&p.values[..4], &[0.; 4]);
        let centre = &p.values[(16 * 32 + 16) * 4..][..4];
        assert_eq!(centre[3], 1.);
        assert!((centre[1] - 0.5).abs() <= 0.5 / 255. + 1e-6);
        let state = t.server.state.lock().unwrap();
        let g = &state.prompts[0];
        for (image, mask, convert, stage) in [("9", "10", "11", "13"), ("29", "30", "31", "33")] {
            let rgb = uploaded_rgb(&t, &state, image);
            let gray = uploaded_rgb(&t, &state, mask);
            assert_eq!((rgb.width, rgb.height), (gray.width, gray.height));
            assert_eq!(rgb.values[1], 0.5);
            assert!(gray.values.as_chunks::<3>().0.iter().all(|p| p[0] == p[1] && p[1] == p[2]));
            assert!(gray.values.iter().any(|&v| v > 0. && v < 1. && v != (v * 255.).round() / 255.));
            assert_eq!(g[convert]["class_type"], "ImageToMask");
            assert_eq!(g[convert]["inputs"]["image"], json!([mask, 0]));
            assert_eq!(g[convert]["inputs"]["channel"], "red");
            assert_eq!(g[stage]["inputs"]["images"], json!([image, 0]));
        }
        for name in ["s1", "s2", "m1", "m2"] {
            assert!(state.uploads.keys().any(|k| k.ends_with(&format!("/{name}/f_00000.exr"))));
        }
    });
}

#[test]
fn imported_video_output_runs_as_frames_from_one_picture() {
    with_home(|home| {
        let mut s = Spec::new(
            json!({"LoadImage":{},"LTXVImgToVideo":{},"LTXVConditioning":{},"SaveImageAdvanced":{}}),
            "1",
            "image",
            "5",
            "filename_prefix",
        );
        s.output_length = Some(("2".into(), "length".into()));
        let t = Setup::new(home, s);
        fs::write(
            t.dir.join("animate.json"),
            json!({
                "1":{"class_type":"LoadImage","inputs":{"image":"still.png"}},
                "2":{"class_type":"LTXVImgToVideo","inputs":{"image":["1",0],"length":97}},
                "3":{"class_type":"LTXVConditioning","inputs":{"frame_rate":25.0}},
                "4":{"class_type":"CreateVideo","inputs":{"images":["2",0]}},
                "5":{"class_type":"SaveVideo","inputs":{"video":["4",0]}}
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(checked(t.jobs.import(&t.dir.join("animate.json"))).unwrap(), ["animate"]);
        let still = Media::file(t.dir.join("plate.1001.npy").to_str().unwrap()).space("srgb");
        t.run(Request {
            task: "animate".into(),
            inputs: [("A".into(), still)].into(),
            settings: [("frame-count".into(), json!(10))].into(),
            ..Default::default()
        });
        let out = t.dir.join("out");
        let r = Record::open(&out).unwrap();
        let result = &r.outcome.outputs["result"];
        assert_eq!((result.first, result.last, result.rate), (Some(1), Some(10), Some(25.)));
        assert!(r.file(&out, "result", 10).unwrap().exists());
        let state = t.server.state.lock().unwrap();
        assert_eq!(state.uploads.keys().filter(|k| k.contains("/A/")).count(), 1);
        let graph = &state.prompts[0];
        assert_eq!(graph["2"]["inputs"]["length"], 17);
        assert_eq!(graph["5"]["inputs"]["images"], json!(["2", 0]));
        assert_eq!(graph["5"]["class_type"], "SaveImageAdvanced");
        assert!(graph.get("4").is_none());
    });
}

#[test]
fn prefix_starts_with_the_plate_then_uses_the_previous_pass() {
    with_home(|home| {
        let t = Setup::new(
            home,
            Spec::new(
                json!({"LTXVLoadEXRSequence":{},"LTXVHDRDecodePostprocess":{},"RandomNoise":{}}),
                "1",
                "path",
                "3",
                "output_dir",
            ),
        );
        let dir = home.join("workflows/prefix_test");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("manifest.toml"),
            r#"format = 1
name = "Prefix Test"
[[params]]
name = "seed"
node = "4"
field = "noise_seed"
type = "seed"
default = -1
hidden = true
[frames]
mode = "prefix"
chunk = 9
prefix = 1
multiple = 16
[[inputs]]
name = "A"
node = "1"
field = "path"
[[inputs]]
name = "prefix"
node = "2"
field = "path"
[[outputs]]
node = "3"
dir_field = "output_dir"
"#,
        )
        .unwrap();
        fs::write(
            dir.join("workflow.json"),
            json!({
                "1":{"class_type":"LTXVLoadEXRSequence","inputs":{"path":""}},
                "2":{"class_type":"LTXVLoadEXRSequence","inputs":{"path":""}},
                "3":{"class_type":"LTXVHDRDecodePostprocess","inputs":{"output_dir":"","images":["1",0],"prefix":["2",0]}},
                "4":{"class_type":"RandomNoise","inputs":{"noise_seed":42}}
            })
            .to_string(),
        )
        .unwrap();
        for i in 1004..=1017 {
            npy::write(
                &t.dir.join(format!("plate.{i}.npy")),
                &Picture {
                    width: 7,
                    height: 5,
                    channels: 4,
                    values: [(i - 1000) as f32, 0.5, 0.25, 1.].repeat(35),
                },
            )
            .unwrap();
        }
        let mut request = t.plate("prefix_test", "A", "acescg");
        request.inputs.get_mut("A").unwrap().last = Some(1017);
        t.run(request);
        let state = t.server.state.lock().unwrap();
        assert_eq!(state.prompts.len(), 2);
        let out = t.dir.join("out");
        let r = Record::open(&out).unwrap();
        assert!(!r.settings.contains_key("seed"));
        for (i, p) in state.prompts.iter().enumerate() {
            assert_eq!(p["4"]["inputs"]["noise_seed"], r.outcome.used["seed"]);
            let folder = p["2"]["inputs"]["path"].as_str().unwrap();
            assert!(folder.ends_with(&format!("/p{i}/prefix")));
            let key = format!("{folder}/f_00000.exr");
            assert_eq!(state.uploads.keys().filter(|k| k.starts_with(folder)).count(), 1);
            let path = t.dir.join("prefix.exr");
            fs::write(&path, &state.uploads[&key]).unwrap();
            assert_eq!(gear_addon_live::exr::read(&path).unwrap().values[0], (1 + i * 8) as f32);
        }
        for f in 1001..=1017 {
            assert_eq!(
                gear_addon_live::exr::read(&r.file(&out, "result", f).unwrap()).unwrap().values[0],
                (f - 1000) as f32
            );
        }
    });
}
