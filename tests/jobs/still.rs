use super::*;
use std::collections::BTreeMap;

fn png(width: u32, code: u8) -> Vec<u8> {
    rgb_png(width, 2, code)
}

fn rgb_png(width: u32, height: u32, code: u8) -> Vec<u8> {
    let mut bytes = vec![];
    let mut enc = png::Encoder::new(&mut bytes, width, height);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().unwrap();
    writer.write_image_data(&[0, code, 255].repeat((width * height) as usize)).unwrap();
    writer.finish().unwrap();
    bytes
}

fn fixture(case: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/graphs/{case}.json"));
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

const ANSWER: &str = "Soft light on a sphere ☀";
fn server(graph: &Value) -> Spec {
    let mut s = Spec::new(json!({}), "", "", "", "");
    s.polls_before_done = 0;
    for node in graph.as_object().unwrap().values() {
        s.object_info[node["class_type"].as_str().unwrap()] = json!({});
        for (field, folder) in [
            ("unet_name", "diffusion_models"),
            ("clip_name", "text_encoders"),
            ("vae_name", "vae"),
            ("lora_name", "loras"),
        ] {
            if let Some(file) = node["inputs"][field].as_str() {
                s.models.entry(folder.into()).or_default().push(file.into());
            }
        }
    }
    s.files.insert("result.png".into(), png(3, 127));
    s.preview = Some(json!({
        "other":{"text":"wrong node","images":[{"filename":"wrong.png"}]},
        "out":{"images":[{"filename":"result.png","subfolder":"preview","type":"temp"}]},
        "show":{"text":[ANSWER]}
    }));
    s
}

fn image(t: &Setup, file: &str) -> Media {
    Media::file(t.dir.join(file).to_str().unwrap()).space("srgb")
}

fn request(t: &Setup, task: &str) -> Request {
    fs::write(t.dir.join("input.png"), png(5, 1)).unwrap();
    Request {
        task: task.into(),
        target: "local".into(),
        inputs: [("image".into(), image(t, "input.png"))].into(),
        ..Default::default()
    }
}

// Number nodes from the output, visiting input keys in sorted order. Keep every link and slot.
fn canonical(graph: &Value) -> Vec<Value> {
    let nodes = graph.as_object().unwrap();
    let root = nodes
        .iter()
        .find(|(_, n)| matches!(n["class_type"].as_str(), Some("PreviewImage" | "PreviewAny")))
        .unwrap()
        .0;
    let mut ids = BTreeMap::new();
    let mut order = vec![root.clone()];
    ids.insert(root.clone(), 0);
    let mut result = Vec::new();
    while result.len() < order.len() {
        let mut node = nodes[&order[result.len()]].clone();
        for v in node["inputs"].as_object_mut().unwrap().values_mut() {
            if v.is_array() && v[1].is_u64() {
                let key = v[0].as_str().unwrap().to_string();
                let id = ids.entry(key.clone()).or_insert_with(|| {
                    order.push(key);
                    order.len() - 1
                });
                v[0] = json!(*id);
            }
        }
        result.push(node);
    }
    assert_eq!(nodes.len(), result.len(), "disconnected node");
    result
}

#[test]
fn posted_graphs_match_both_apps() {
    with_home(|home| {
        let cases = fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/graphs")).unwrap();
        let mut count = 0;
        for entry in cases {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            count += 1;
            let case = path.file_stem().unwrap().to_str().unwrap();
            let task = case.split('-').nth(1).unwrap();
            let expected = fixture(case);
            let mut s = server(&expected);
            let writer = task.starts_with("prompt.");
            if writer && case.starts_with("photo") {
                s.preview.as_mut().unwrap()["show"]["text"] = json!(ANSWER);
            }
            let t = Setup::new(home, s);
            let mut r = request(&t, task);
            if writer {
                r.inputs
                    .insert("system".into(), Media::words(expected["system"]["inputs"]["value"].as_str().unwrap()));
                r.inputs
                    .insert("request".into(), Media::words(expected["gen"]["inputs"]["prompt"].as_str().unwrap()));
            } else {
                r.inputs.insert("prompt".into(), Media::words("A blue sphere in soft daylight."));
                r.settings.insert("seed".into(), json!(987654321));
                let mut list = vec![];
                for (id, strength) in [("lora0", 0.7346), ("lora1", -1.25)] {
                    if let Some(name) = expected[id]["inputs"]["lora_name"].as_str() {
                        list.push(json!({"name":name.replace('\\',"/"),"strength":strength}));
                    }
                }
                if !list.is_empty() {
                    r.settings.insert("loras".into(), json!(serde_json::to_string(&list).unwrap()));
                }
                match case {
                    "photo-moss.edit-low" => {
                        r.settings.insert("freedom".into(), json!(0.3));
                        r.settings.insert("steps".into(), json!(12));
                        r.settings.insert("guidance".into(), json!(1.5));
                    }
                    "render-moss.edit-high" => {
                        r.settings.insert("freedom".into(), json!(1.0));
                        r.settings.insert("steps".into(), json!(60));
                        r.settings.insert("guidance".into(), json!(6.0));
                    }
                    "render-moss.edit-threshold" | "render-zimage.full" => {
                        r.settings.insert("freedom".into(), json!(0.999));
                    }
                    _ => {}
                }
            }
            let three = case.starts_with("render-qwen21");
            if three {
                fs::write(t.dir.join("clay.png"), png(5, 2)).unwrap();
                fs::write(t.dir.join("albedo.png"), png(5, 3)).unwrap();
                r.inputs.insert("albedo".into(), image(&t, "albedo.png"));
                r.inputs.insert("clay".into(), image(&t, "clay.png"));
                r.formats.insert("result".into(), "exr".into());
            }
            t.run(r);
            let st = t.server.state.lock().unwrap();
            assert!(st.frees.is_empty(), "{case}");
            assert_eq!(st.prompts.len(), 1);
            assert_eq!(canonical(&st.prompts[0]), canonical(&expected), "{case}");
            assert_eq!(st.temp_names.len(), if three { 3 } else { 1 });
            for (i, name) in st.temp_names.iter().enumerate() {
                let stem = name.strip_suffix(".png").unwrap();
                assert!(stem.len() == 16 && stem.bytes().all(|c| c.is_ascii_hexdigit()));
                assert!(!st.temp_names[..i].contains(name));
                let bytes = &st.uploads[&format!("{}.png", (b'a' + i as u8) as char)];
                let mut reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
                let mut buf = [0; 30];
                let info = reader.next_frame(&mut buf).unwrap();
                assert_eq!(
                    (info.width, info.height, info.color_type, info.bit_depth),
                    (5, 2, png::ColorType::Rgb, png::BitDepth::Eight)
                );
                assert_eq!(buf.as_slice(), [0, i as u8 + 1, 255].repeat(10));
            }
            let out = t.dir.join("out");
            let record = Record::open(&out).unwrap();
            if writer {
                let text = &record.outcome.outputs["text"];
                assert_eq!(text.text.as_deref(), Some(ANSWER));
                assert!(text.path.is_empty());
            } else {
                let result = &record.outcome.outputs["result"];
                assert_eq!((result.width, result.height, result.space.as_str()), (Some(3), Some(2), "srgb"));
                let path = record.file(&out, "result", 0).unwrap();
                if three {
                    let picture = gear_addon_live::exr::read(&path).unwrap();
                    assert_eq!(picture.values, [0., 127. / 255., 1., 1.].repeat(6));
                } else {
                    assert_eq!(fs::read(path).unwrap(), png(3, 127));
                }
            }
        }
        assert_eq!(count, 22);
    });
}

fn edit(t: &Setup, task: &str) -> Request {
    let mut r = request(t, task);
    r.inputs.insert("prompt".into(), Media::words("Soft light"));
    r
}

#[test]
fn still_queries_only_the_prepared_graph_and_its_models() {
    with_home(|home| {
        let mut s = server(&fixture("render-klein.full"));
        s.models.insert("unused".into(), vec!["other.safetensors".into()]);
        s.object_info["Unused"] = json!({"input":{"required":{"model":[["other.safetensors"]]}}});
        let t = Setup::new(home, s);
        t.run(edit(&t, "klein.full"));
        check_queries(&t.server.state.lock().unwrap(), &["diffusion_models", "text_encoders", "vae"]);
    });
}

#[test]
fn missing_class_and_model_keep_their_messages() {
    with_home(|home| {
        let mut s = server(&fixture("render-klein.full"));
        s.object_info.as_object_mut().unwrap().remove("KSampler").unwrap();
        s.models.get_mut("vae").unwrap().clear();
        let t = Setup::new(home, s);
        let fault = t.fail(edit(&t, "klein.full"));
        assert_eq!(fault.code, Code::Unavailable);
        assert_eq!(fault.message.text, "The ComfyUI server has no node “KSampler” (install the custom node pack that provides it). Model file “vae/flux2-vae.safetensors” is not on the ComfyUI server");
        assert!(t.server.state.lock().unwrap().uploads.is_empty());
    });
}

#[test]
fn unreadable_answers_stop_the_job_before_upload() {
    with_home(|home| {
        for path in ["/system_stats", "/object_info/CLIPLoader", "/models/vae"] {
            let mut s = server(&fixture("render-klein.full"));
            s.unreadable = Some(path.into());
            let t = Setup::new(home, s);
            let fault = t.fail(edit(&t, "klein.full"));
            assert_eq!(fault.code, Code::Unavailable);
            assert!(fault.message.text.contains(&format!("{path}: unreadable answer")), "{fault}");
            let state = t.server.state.lock().unwrap();
            assert!(state.uploads.is_empty() && state.prompts.is_empty());
        }
    });
}

#[test]
fn render_controls_keep_the_prepared_canvas_and_unload_on_request() {
    with_home(|home| {
        for (task, setting, value, expected) in [
            ("zimage.turbo", "freedom", 0.0, 0.05_f32),
            ("zimage.full", "freedom", 1.0, 1.0),
            ("qwen2511.draft", "anything2real", 0.4, 0.4),
            ("qwen2511.full", "anything2real", 0.0, 0.0),
        ] {
            let t = Setup::new(home, server(&fixture(&format!("render-{task}"))));
            let mut r = edit(&t, task);
            let (w, h) = if setting == "freedom" { (256, 320) } else { (512, 288) };
            fs::write(t.dir.join("input.png"), rgb_png(w, h, 5)).unwrap();
            r.settings.insert(setting.into(), json!(value));
            r.settings.insert("unload_after".into(), json!(true));
            t.run(r);
            let state = t.server.state.lock().unwrap();
            assert_eq!(state.frees, [json!({"unload_models":true,"free_memory":true})]);
            let image = png::Decoder::new(std::io::Cursor::new(&state.uploads["a.png"])).read_info().unwrap();
            assert_eq!((image.info().width, image.info().height), (w, h));
            let g = &state.prompts[0];
            if setting == "freedom" {
                assert_eq!(g["ks"]["inputs"]["denoise"], json!(expected));
                assert_eq!(g["latent"]["class_type"], "VAEEncode");
                assert_eq!(g["shift"]["inputs"]["model"], json!(["unet", 0]));
            } else {
                assert_eq!(g["a2r"]["inputs"]["strength_model"], json!(expected));
                assert_eq!(g["a2r"]["inputs"]["model"], json!(["unet", 0]));
            }
        }
    });
}

#[test]
fn render_jobs_name_missing_nodes_and_files_before_upload() {
    with_home(|home| {
        for (task, node, folder, file) in [
            ("zimage.turbo", "ConditioningZeroOut", "text_encoders", "qwen_3_4b.safetensors"),
            ("zimage.full", "ModelSamplingAuraFlow", "diffusion_models", "z_image_bf16.safetensors"),
            (
                "qwen2511.draft",
                "CFGNorm",
                "loras",
                "qwen/Qwen-Image-Edit-2511-Lightning-4steps-V1.0-bf16.safetensors",
            ),
            (
                "qwen2511.full",
                "TextEncodeQwenImageEditPlus",
                "loras",
                "qwen/Anything2Real_2601_A_2511.safetensors",
            ),
        ] {
            let mut s = server(&fixture(&format!("render-{task}")));
            s.object_info.as_object_mut().unwrap().remove(node).unwrap();
            let files = s.models.get_mut(folder).unwrap();
            let missing = files.iter_mut().find(|f| f.replace('\\', "/") == file).unwrap();
            *missing = format!("other/{}", file.rsplit('/').next().unwrap());
            let t = Setup::new(home, s);
            let fault = t.fail(edit(&t, task));
            assert_eq!(fault.code, Code::Unavailable);
            let error = fault.to_string();
            assert!(error.contains(node) && error.contains(file), "{error}");
            let state = t.server.state.lock().unwrap();
            assert!(state.uploads.is_empty() && state.prompts.is_empty());
        }
    });
}

#[test]
fn local_only_checks_the_live_listener_before_uploading() {
    with_home(|home| {
        for argv in [
            json!(["main.py", "--listen"]),
            json!(["--listen=127.0.0.1,::"]),
            json!(["--listen", "0.0.0.0"]),
            Value::Null,
        ] {
            let mut s = server(&fixture("photo-klein.draft"));
            s.stats["system"]["argv"] = argv;
            let t = Setup::new(home, s);
            let listing = t.listing();
            assert!(listing.targets[0].sends_outside);
            assert_eq!(t.command("server_status").unwrap()["open_to_network"], true);
            let fault = t.fail(edit(&t, "klein.draft"));
            assert_eq!(fault.code, Code::Unavailable);
            assert_eq!(fault.message.id, "server_open_to_network");
            assert_eq!(fault.message.text, "ComfyUI may accept connections from other computers");
            assert!(fault.fix.text.contains("Accept connections from other computers"));
            assert!(t.server.state.lock().unwrap().uploads.is_empty());
            assert!(t.server.state.lock().unwrap().prompts.is_empty());
            let mut r = edit(&t, "klein.draft");
            r.settings.insert("local_only".into(), json!(false));
            t.run(r);
        }
        let mut s = server(&fixture("photo-klein.draft"));
        s.stats["system"]["argv"] = json!(["main.py", "--listen=127.0.0.1,::1"]);
        let t = Setup::new(home, s);
        assert!(!t.listing().targets[0].sends_outside);
        let mut r = edit(&t, "klein.draft");
        r.settings.insert("unload_after".into(), json!(true));
        t.run(r);
        assert_eq!(t.server.state.lock().unwrap().frees.len(), 1);
    });
}

#[test]
fn a_server_that_is_off_is_listed_at_once_and_not_called_open() {
    with_home(|home| {
        let t = Setup::new(home, server(&fixture("photo-klein.draft")));
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        fs::write(home.join("servers.json"), json!({"port":port,"servers":[]}).to_string()).unwrap();
        let start = std::time::Instant::now();
        assert!(!t.listing().targets[0].sends_outside);
        let status = t.command("server_status").unwrap();
        assert!(start.elapsed() < std::time::Duration::from_millis(1800), "{:?}", start.elapsed());
        assert_eq!((&status["running"], &status["open_to_network"]), (&json!(false), &json!(false)));
        for local_only in [true, false] {
            let mut r = edit(&t, "klein.draft");
            r.settings.insert("local_only".into(), json!(local_only));
            let fault = t.fail(r);
            assert_eq!(fault.code, Code::Unavailable);
            assert_ne!(fault.message.id, "server_open_to_network");
            assert_eq!(
                fault.message.text,
                "ComfyUI server unreachable. Check the connection in the ComfyUI panel"
            );
            assert_eq!(fault.fix.text, "Start the server in the ComfyUI panel");
        }
        assert!(t.server.state.lock().unwrap().uploads.is_empty());
    });
}

#[test]
fn only_pictures_stay_on_this_computer_unless_told_otherwise() {
    with_home(|home| {
        let t = Setup::new(home, server(&fixture("photo-klein.draft")));
        let listing = t.listing();
        let default = |id: &str| {
            let task = listing.tasks.iter().find(|t| t.id == id).unwrap();
            task.settings.iter().find(|s| s.id == "local_only").unwrap().default.clone()
        };
        assert_eq!(default("klein.draft"), json!(true));
        assert_eq!(default("ltx_deblur.hdr_files"), json!(false));
    });
}

#[test]
fn local_jobs_refuse_even_authorised_targets_and_redirects() {
    with_home(|home| {
        let spec = server(&fixture("photo-klein.draft"));
        let other = FakeServer::start(spec.clone());
        let mut redirect = spec;
        redirect.redirect = Some(other.url.clone());
        let t = Setup::new(home, redirect);
        let port = t.server.url.rsplit(':').next().unwrap().parse::<u16>().unwrap();
        fs::write(
            home.join("servers.json"),
            json!({"port":port,"servers":[{"id":"outside","address":other.url,"allowed":true}]}).to_string(),
        )
        .unwrap();
        let mut remote = edit(&t, "klein.draft");
        remote.target = "outside".into();
        remote.settings.insert("local_only".into(), json!(true));
        let end = t.fail(remote);
        assert!(end.to_string().contains("limited to the local server"), "{end}");
        // Only the listing and the target recheck may probe local exposure.
        assert_eq!(t.server.state.lock().unwrap().requests, ["/system_stats"; 2]);
        let end = t.fail(edit(&t, "klein.draft"));
        assert!(end.to_string().contains("307"), "{end}");
        assert_eq!(t.server.state.lock().unwrap().requests, ["/system_stats"; 4]);
        assert!(t.server.state.lock().unwrap().uploads.is_empty());
        assert!(other.state.lock().unwrap().requests.is_empty());
    });
}

#[test]
fn missing_weights_or_invalid_requests_upload_nothing() {
    with_home(|home| {
        let mut s = server(&fixture("photo-moss.edit"));
        s.models.remove("loras");
        let t = Setup::new(home, s);
        let err = t.fail(edit(&t, "moss.edit"));
        assert!(err.to_string().contains("moss_image_edit_lora_rank_64_bf16.safetensors"));
        for (name, value) in [
            ("steps", json!(11)),
            ("steps", json!(61)),
            ("guidance", json!(1.4)),
            ("guidance", json!(6.1)),
            ("freedom", json!(0.29)),
            ("freedom", json!(1.1)),
            ("seed", json!(-1)),
            ("seed", json!(1000000000)),
            ("loras", json!(r#"[{"name":"moss/a","strength":2.1}]"#)),
        ] {
            let mut r = edit(&t, "moss.edit");
            r.settings.insert(name.into(), value);
            assert_eq!(t.fail(r).code, Code::BadSetting);
        }
        assert!(t.server.state.lock().unwrap().uploads.is_empty());
        let t = Setup::new(home, server(&fixture("render-qwen21.turbo")));
        fs::write(t.dir.join("small.png"), png(4, 3)).unwrap();
        for (guides, message) in [
            (vec![("clay", "input.png")], "together"),
            (vec![("albedo", "input.png")], "together"),
            (vec![("albedo", "input.png"), ("clay", "small.png")], "same size"),
        ] {
            let mut r = edit(&t, "qwen21.turbo");
            for (port, file) in guides {
                r.inputs.insert(port.into(), image(&t, file));
            }
            let err = t.fail(r);
            assert!(err.to_string().contains(message), "{err}");
        }
        for (name, value, message) in [
            (
                "diffusion_models",
                "diffusion_models/qwen_image_2.1_turbo_int8_convrot.safetensors",
                "qwen_image_2.1_turbo_int8_convrot.safetensors",
            ),
            (
                "loras",
                r#"[{"name":"nested/QWEN/missing.safetensors","strength":1}]"#,
                "missing.safetensors",
            ),
        ] {
            let mut r = edit(&t, "qwen21.turbo");
            r.settings.insert(name.into(), json!(value));
            let err = t.fail(r);
            assert!(err.to_string().contains(message), "{err}");
        }
        assert!(t.server.state.lock().unwrap().uploads.is_empty());
    });
}

#[test]
fn primary_precision_wins_unless_the_host_pins_another() {
    with_home(|home| {
        let primary = "flux3_image_klein_int8_convrot.safetensors";
        let alternate = "flux3_image_klein_bf16.safetensors";
        let mut s = server(&fixture("render-klein.full"));
        s.models.get_mut("diffusion_models").unwrap().insert(0, alternate.into());
        s.models.insert("loras".into(), vec![r"nested\Flux3\soft.safetensors".into()]);
        s.object_info["LoraLoaderModelOnly"] = json!({"input":{"required":{"lora_name":[["stale.safetensors"]]}}});
        let t = Setup::new(home, s);
        let auto = edit(&t, "klein.full");
        t.run(auto.clone());
        let out = t.dir.join("out");
        let record = Record::open(&out).unwrap();
        assert_eq!(record.outcome.used["diffusion_models"], format!("diffusion_models/{primary}"));
        assert!(t.run(auto).reused);
        let mut pinned = edit(&t, "klein.full");
        pinned.inputs.insert("prompt".into(), Media::words(primary));
        pinned
            .settings
            .insert("diffusion_models".into(), json!(format!("diffusion_models/{alternate}")));
        pinned.settings.insert(
            "loras".into(),
            json!(r#"[{"name":"flux3/skip","strength":0},{"name":"nested/Flux3/soft.safetensors"}]"#),
        );
        t.run(pinned);
        let st = t.server.state.lock().unwrap();
        assert_eq!(st.prompts.len(), 2);
        assert_eq!(st.requests.iter().filter(|p| *p == "/models/vae").count(), 2);
        assert_eq!(st.requests.iter().filter(|p| *p == "/models/loras").count(), 1);
        assert_eq!(st.requests.iter().filter(|p| *p == "/object_info/LoraLoaderModelOnly").count(), 1);
        assert_eq!(st.prompts[0]["unet"]["inputs"]["unet_name"], primary);
        assert_eq!(st.prompts[1]["unet"]["inputs"]["unet_name"], alternate);
        assert_eq!(st.prompts[1]["pos"]["inputs"]["text"], primary);
        assert_eq!(st.prompts[1]["lora0"]["inputs"]["lora_name"], r"nested\Flux3\soft.safetensors");
        assert_eq!(st.prompts[1]["lora0"]["inputs"]["strength_model"], 1.);
        assert!(st.prompts[1].get("lora1").is_none());
    });
}

#[test]
fn blank_or_missing_preview_is_an_error() {
    with_home(|home| {
        for value in [json!("  "), json!([]), json!(null)] {
            let mut s = server(&fixture("photo-prompt.klein"));
            s.preview.as_mut().unwrap()["show"]["text"] = value;
            let t = Setup::new(home, s);
            let mut r = request(&t, "prompt.klein");
            r.inputs.insert("system".into(), Media::words("Describe"));
            r.inputs.insert("request".into(), Media::words("Light"));
            assert!(t.fail(r).to_string().contains("No text from PreviewAny"));
            assert!(!t.dir.join("out").exists());
        }
    });
}
