use super::{
    encode, graph,
    library::Workflow,
    manifest::{FileKind, Manifest, ParamType, MODEL_FIELDS},
    pass,
};
use crate::{comfy::Client, comfy_server::models::key_is_safe, config::unavailable};
use gear_addon_live::{
    program::{Code, Fault, Job, Kind, Media, Port, Stage, Task},
    SettingSpec,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs;

pub fn task(mut task: Task, m: &Manifest) -> Task {
    for i in &m.inputs {
        let port = match i.kind {
            FileKind::Text => Port::new(Kind::Text, &i.name, &i.name, &[]),
            _ => Port::new(Kind::Picture, &i.name, &i.name, &["png"]).space(i.space()),
        };
        task.inputs.push(if matches!(i.name.as_str(), "clay" | "albedo") {
            port.optional()
        } else {
            port
        });
    }
    for (main, alternatives) in &m.server.alternates {
        if let Some((folder, _)) = main.split_once('/') {
            let mut options = vec!["auto", main.as_str()];
            options.extend(alternatives.iter().map(String::as_str));
            task.settings.push(SettingSpec::choice(folder, folder, &options));
        }
    }
    if !m.server.lora_folders.is_empty() {
        task.settings.push(
            SettingSpec::text("loras", "LoRAs", "[]")
                .hint(r#"Ordered JSON list, e.g. [{"name":"folder/file.safetensors","strength":1}]. Strength ranges from -2 to 2."#)
                .extra(),
        );
    }
    let output = &m.outputs[0];
    if output.kind == FileKind::Text {
        task.output(Port::new(Kind::Text, "text", "Text", &[]))
    } else {
        task.output(Port::new(Kind::Picture, "result", "Result", &["png", "exr"]).space(output.encoding.space()))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lora {
    name: String,
    #[serde(default = "full_strength")]
    strength: f64,
}

fn full_strength() -> f64 {
    1.0
}

fn loras(text: &str, folders: &[String]) -> Result<Vec<Lora>, Fault> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let bad = |msg| Fault::new(Code::BadSetting, msg, "Give loras as a JSON list of name and strength pairs");
    let mut list: Vec<Lora> = serde_json::from_str(text).map_err(|_| bad("Invalid LoRA list"))?;
    list.retain(|l| l.strength != 0.);
    for item in &mut list {
        if !(-2.0..=2.0).contains(&item.strength) {
            return Err(bad("LoRA strength must be between -2 and 2"));
        }
        item.name = item.name.replace('\\', "/");
        let (dir, _) = item.name.rsplit_once('/').ok_or_else(|| bad("Give the LoRA folder and file name"))?;
        if !key_is_safe("loras", &item.name) || !dir.split('/').any(|p| folders.iter().any(|f| f.eq_ignore_ascii_case(p))) {
            return Err(bad("Invalid LoRA folder for this model"));
        }
    }
    Ok(list)
}

fn apply_loras(g: &mut Value, list: &[Lora]) -> Result<(), Fault> {
    // User LoRAs precede any adapters in the preset.
    let first = g
        .as_object_mut()
        .unwrap()
        .values_mut()
        .find(|n| n["inputs"]["model"] == json!(["unet", 0]))
        .ok_or("Missing model connection")?;
    first["inputs"]["model"][0] = json!(format!("lora{}", list.len() - 1));
    let mut model = "unet".to_string();
    for (i, lora) in list.iter().enumerate() {
        let strength = (lora.strength as f32 as f64 * 1000.).round() / 1000.;
        let id = format!("lora{i}");
        g[&id] = json!({"class_type":"LoraLoaderModelOnly","inputs":{"model":[model,0],"lora_name":lora.name,"strength_model":strength}});
        model = id;
    }
    Ok(())
}

fn models(job: &Job, graph: &mut Value, m: &mut Manifest, info: &pass::ServerInfo) -> Result<(), Fault> {
    for (main, alternatives) in std::mem::take(&mut m.server.alternates) {
        let (folder, _) = main.split_once('/').ok_or("Missing model folder")?;
        let selected = job.text(folder);
        if selected == "auto" {
            m.server.alternates.insert(main, alternatives);
        } else {
            graph::replace_model(graph, &mut m.server.models, &main, selected);
        }
    }
    let swaps = graph::use_alternates(graph, &mut m.server, &info.nodes, Some(&info.models));
    for main in m.server.alternates.keys() {
        let (folder, _) = main.split_once('/').unwrap();
        let model = swaps.iter().find(|(from, _)| from == main).map_or(main, |(_, to)| to);
        job.used(folder, json!(model));
    }
    Ok(())
}

fn prepare(job: &Job, client: &Client, w: &mut Workflow) -> Result<Value, Fault> {
    let inputs = &job.request().inputs;
    if inputs.contains_key("clay") != inputs.contains_key("albedo") {
        return Err(Fault::new(Code::BadInput, "Give clay and albedo together", ""));
    }
    let list = loras(job.text("loras"), &w.manifest.server.lora_folders)?;
    w.manifest.server.models.extend(list.iter().map(|l| format!("loras/{}", l.name)));
    job.progress(Stage::Preparing, 0, 0, "Checking the workflow on the ComfyUI server")?;
    let m = &mut w.manifest;
    let mut params = job.request().settings.clone();
    // Preserve the apps' f32 values, including at the MOSS noise threshold.
    for p in m.params.iter().filter(|p| p.ty == ParamType::F32) {
        let mut value = job.number(&p.name) as f32;
        if p.name == "freedom" {
            value = value.clamp(0.05, 1.0);
            if w.graph["pos"]["class_type"] == "TextEncodeMOSSImageEdit" && value >= 0.999 {
                value = 1.0;
                m.server.nodes.retain(|n| n != "VAEEncode");
                w.graph["size"] = json!({"class_type":"GetImageSize","inputs":{"image":["img0",0]}});
                w.graph["latent"] = json!({"class_type":"EmptyFlux2LatentImage","inputs":{"width":["size",0],"height":["size",1],"batch_size":1}});
            }
        }
        params.insert(p.name.clone(), json!(value));
    }
    if m.input("clay").is_some() && !inputs.contains_key("clay") {
        for (node, field) in [("img1", "images.image_2"), ("img2", "images.image_3")] {
            w.graph.as_object_mut().unwrap().remove(node);
            w.graph["enc"]["inputs"].as_object_mut().ok_or("Missing Qwen encoder")?.remove(field);
        }
    }
    if !list.is_empty() {
        apply_loras(&mut w.graph, &list)?;
    }
    let mut info = pass::ServerInfo::default();
    info.load(client, &w.graph, m, || job.go())?;
    models(job, &mut w.graph, m, &info)?;
    let text = inputs
        .iter()
        .filter_map(|(id, media)| Some((id.clone(), media.text.clone()?)))
        .collect::<Vec<_>>();
    let mut g = graph::prepare(w, &params, &text, "", 1, &mut |id| job.seed(id))?;
    for node in g.as_object_mut().unwrap().values_mut() {
        for (field, folder) in MODEL_FIELDS {
            let Some(file) = node["inputs"][field].as_str() else { continue };
            if let Some(name) = info.models.get(folder).and_then(|files| graph::listed_name(files, file)) {
                node["inputs"][field] = json!(name);
            }
        }
    }
    graph::validate(&g, &w.manifest, &info.nodes, Some(&info.models)).map_err(unavailable)?;
    Ok(g)
}

// Decode before upload to check the actual canvas and strip metadata.
fn reference(path: &str, size: &mut Option<(u32, u32)>) -> Result<Vec<u8>, String> {
    let file = fs::File::open(path).map_err(|_| "Cannot open the reference image")?;
    let mut reader = png::Decoder::new(std::io::BufReader::new(file)).read_info().map_err(|e| e.to_string())?;
    let info = reader.info();
    if info.color_type != png::ColorType::Rgb || info.bit_depth != png::BitDepth::Eight || info.animation_control.is_some() {
        return Err("Give a single RGB8 PNG".into());
    }
    let (w, h) = (info.width, info.height);
    if *size.get_or_insert((w, h)) != (w, h) {
        return Err("The reference images must have the same size".into());
    }
    let mut rgb = vec![0; reader.output_buffer_size().ok_or("PNG is too large")?];
    reader.next_frame(&mut rgb).map_err(|e| e.to_string())?;
    encode::rgb_png(w, h, png::BitDepth::Eight, &rgb)
}

pub fn run(job: &Job, client: &Client, folder: &str, mut w: Workflow) -> Result<(), Fault> {
    let mut graph = prepare(job, client, &mut w)?;
    let mut size = None;
    let mut pictures = Vec::new();
    for i in w.manifest.inputs.iter().filter(|i| i.kind == FileKind::Image) {
        if let Some(media) = job.request().inputs.get(&i.name) {
            job.go()?;
            let png = reference(&media.path, &mut size).map_err(|e| Fault::new(Code::BadInput, format!("{}: {e}", i.name), ""))?;
            pictures.push((i, png));
        }
    }
    for (i, png) in pictures {
        job.go()?;
        graph[&i.node]["inputs"][&i.field] = json!(client.upload_temp(&png)?);
    }
    let id = pass::submit(job, client, &graph, folder)?;
    let entry = pass::wait(job, client, &id, &w.name)?;
    job.go()?;
    let output = &w.manifest.outputs[0];
    let result = &entry["outputs"][&output.node];
    if output.kind == FileKind::Text {
        let value = &result["text"];
        let text = value
            .as_str()
            .or_else(|| value[0].as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or("No text from PreviewAny")?;
        job.give("text", Media::words(text));
    } else {
        let image = &result["images"][0];
        let name = image["filename"].as_str().filter(|s| !s.is_empty()).ok_or("No image from PreviewImage")?;
        let bytes = client.download(
            name,
            image["subfolder"].as_str().unwrap_or_default(),
            image["type"].as_str().unwrap_or("temp"),
        )?;
        let mut img = encode::read_png(&bytes)?;
        let file = format!("result.{}", job.format("result"));
        let media = Media::file(&file).size(img.w, img.h).space(output.encoding.space());
        if job.format("result") == "exr" {
            encode::to_host(&mut img, output.encoding);
            encode::write(&job.out(&file), &img.picture())?;
        } else {
            fs::write(job.out(&file), bytes)?;
        }
        job.give("result", media);
    }
    Ok(())
}
