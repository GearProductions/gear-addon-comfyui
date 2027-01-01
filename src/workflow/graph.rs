//! The graph of a pass: the workflow's graph with the node's settings written into the nodes
//! the manifest names, the uploaded inputs' paths in the loaders, the job's output folder in the
//! saver; checked against the server's `/object_info` before it is sent, so that a missing custom
//! node or model file is reported in plain words rather than as the server's refusal.

use super::library::Workflow;
use super::manifest::{Manifest, ParamType, ServerReq};
pub type WorkflowParams = std::collections::BTreeMap<String, serde_json::Value>;
use serde_json::{json, Value};

/// A number setting as JSON: an f32's short form (0.9, not the f64 0.8999999761581421 it widens
/// to), as the user typed it.
fn f32_json(x: f32) -> Value {
    serde_json::Number::from_f64(format!("{x}").parse::<f64>().unwrap_or(x as f64))
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

/// The graph to submit for one pass. `inputs`: (input name, path on the server: a folder of
/// frames, a video file or one picture); `output_dir`: the server-side folder of this pass's
/// outputs; `length`: the frames the pass expects back (8n + 1), for `frames.length`; `seed`: a
/// new seed for a "seed" setting left at −1.
pub fn prepare(
    wf: &Workflow,
    params: &WorkflowParams,
    inputs: &[(String, String)],
    output_dir: &str,
    length: usize,
    seed: &mut dyn FnMut(&str) -> i64,
) -> Result<Value, String> {
    let mut graph = wf.graph.clone();
    let m = &wf.manifest;
    // the clip the graph makes follows the node: as many frames as the pass expects back, at
    // the manifest's rate. Written before the settings: a setting the node exposes on the rate's
    // widget wins (the manifest refuses one on the length's)
    if let Some(nf) = &m.frames.length {
        let slot = field_slot(&mut graph, &nf.node, &nf.field).ok_or_else(|| format!("frames.length: node {} has no inputs", nf.node))?;
        *slot = json!(length as i64);
    }
    if let Some(nf) = &m.frames.rate {
        let slot = field_slot(&mut graph, &nf.node, &nf.field).ok_or_else(|| format!("frames.rate: node {} has no inputs", nf.node))?;
        // in the widget's own type: an integer widget gets the rate rounded
        *slot = if slot.is_i64() || slot.is_u64() {
            json!(m.frames.fps.round() as i64)
        } else {
            f32_json(m.frames.fps)
        };
    }
    let text_of = |name: &str| {
        let p = m.param(name)?;
        Some(match params.get(name) {
            None => p.default_text(),
            Some(Value::String(s)) => s.clone(),
            Some(v) => v.to_string(),
        })
    };
    for p in &m.params {
        let slot = field_slot(&mut graph, &p.node, &p.field).ok_or_else(|| format!("setting “{}”: node {} has no inputs", p.name, p.node))?;
        let text = text_of(&p.name).unwrap();
        *slot = match p.ty {
            ParamType::F32 => params.get(&p.name).cloned().unwrap_or_else(|| f32_json(p.default_number())),
            ParamType::Int => json!(text.parse::<i64>().map_err(|_| format!("{} needs a whole number", p.name))?),
            ParamType::Bool => json!(text == "true" || text == "1"),
            ParamType::Seed => {
                let n = text.trim().parse::<i64>().map_err(|_| "Invalid seed")?;
                json!(if n < 0 { seed(&p.name) } else { n })
            }
            ParamType::Text | ParamType::Choice => {
                if p.ty == ParamType::Choice && !p.choices.contains(&text) {
                    return Err(format!("setting “{}”: “{text}” is not one of {}", p.label(), p.choices.join(", ")));
                }
                json!(p.expand(&text, &text_of))
            }
        };
    }
    for (name, path) in inputs {
        let Some(input) = m.input(name) else {
            return Err(format!("the workflow has no input named “{name}”"));
        };
        let slot = field_slot(&mut graph, &input.node, &input.field).ok_or_else(|| format!("input “{name}”: node {} has no inputs", input.node))?;
        *slot = json!(path);
    }
    for (i, o) in m.outputs.iter().enumerate() {
        let output_dir = output_folder(output_dir, i);
        if o.dir_field.is_empty() {
            continue;
        }
        let slot = field_slot(&mut graph, &o.node, &o.dir_field).ok_or_else(|| format!("output: node {} has no inputs", o.node))?;
        // a saver's prefix gets the frame counter appended by the server: a file name stem inside
        // the job's folder; a folder field takes the folder
        *slot = match o.kind {
            _ if o.dir_field == "filename_prefix" => json!(format!("{output_dir}/f")),
            _ => json!(output_dir),
        };
    }
    Ok(graph)
}

pub fn output_folder(folder: &str, i: usize) -> String {
    if i == 0 {
        folder.into()
    } else {
        format!("{folder}_{i}")
    }
}
/// The node classes of `graph` the server's `/object_info` does not have, in the graph's order.
pub fn missing_classes(graph: &Value, object_info: &Value) -> Vec<String> {
    let known = object_info.as_object();
    let mut v: Vec<String> = Vec::new();
    for n in graph.as_object().into_iter().flat_map(|o| o.values()) {
        let class = n["class_type"].as_str().unwrap_or_default();
        if !class.is_empty() && !known.is_some_and(|k| k.contains_key(class)) && !v.iter().any(|c| c == class) {
            v.push(class.to_string());
        }
    }
    v
}

fn field_slot<'a>(graph: &'a mut Value, node: &str, field: &str) -> Option<&'a mut Value> {
    let inputs = graph.get_mut(node)?.get_mut("inputs")?;
    if !inputs.is_object() {
        return None;
    }
    Some(inputs.as_object_mut()?.entry(field.to_string()).or_insert(Value::Null))
}

/// Does this workflow chain its passes through a "prefix" input?
pub fn uses_prefix(m: &Manifest) -> bool {
    m.frames.mode == super::manifest::FrameMode::Prefix && m.input("prefix").is_some()
}

/// The choices of a combo input in a class's `/object_info` entry, if it is one.
fn combo_choices(spec: &Value) -> Option<Vec<String>> {
    let first = spec.get(0)?;
    if let Some(a) = first.as_array() {
        return Some(a.iter().filter_map(Value::as_str).map(str::to_string).collect());
    }
    if first.as_str() == Some("COMBO") {
        return spec
            .get(1)?
            .get("options")?
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect());
    }
    None
}

/// Every (field, choices) of a class: required and optional inputs.
fn class_combos(info: &Value) -> Vec<(String, Vec<String>)> {
    let mut v = Vec::new();
    for section in ["required", "optional"] {
        for (field, spec) in info["input"][section].as_object().into_iter().flatten() {
            if let Some(c) = combo_choices(spec) {
                v.push((field.clone(), c));
            }
        }
    }
    v
}

fn looks_like_model(field: &str, choices: &[String]) -> bool {
    let f = field.to_lowercase();
    ["name", "lora", "ckpt", "unet", "vae", "clip", "model", "file"]
        .iter()
        .any(|k| f.contains(k))
        || choices
            .iter()
            .take(8)
            .any(|c| c.contains(".safetensors") || c.contains(".ckpt") || c.contains(".pt") || c.contains(".gguf"))
}

fn few(choices: &[String]) -> String {
    let shown: Vec<&str> = choices.iter().take(5).map(String::as_str).collect();
    if choices.len() > 5 {
        format!("{}… ({} in all)", shown.join(", "), choices.len())
    } else if shown.is_empty() {
        "nothing".into()
    } else {
        shown.join(", ")
    }
}

/// Model files the server has, live: folder → files (`/models/<folder>`), relative to the folder.
pub type LiveModels = std::collections::BTreeMap<String, Vec<String>>;

/// Match the whole relative path, retaining the server's separators for the loader.
pub fn listed_name<'a>(files: &'a [String], file: &str) -> Option<&'a str> {
    let separators = ['/', '\\'];
    files.iter().find(|s| s.split(separators).eq(file.split(separators))).map(String::as_str)
}

/// Is `file` in one of the live model lists? As a combo value (relative to its folder), or as
/// `<folder>/<file>`.
fn live_has(live: Option<&LiveModels>, file: &str) -> bool {
    let f = file.replace('\\', "/");
    let Some(m) = live else { return false };
    if m.values().any(|files| listed_name(files, file).is_some()) {
        return true;
    }
    f.split_once('/')
        .is_some_and(|(folder, rest)| m.get(folder).and_then(|files| listed_name(files, rest)).is_some())
}

/// Whether the server has model `m` (`<folder>/<file>`): the live list of that folder decides
/// when the server gives one; otherwise any live list, then the combo lists of `/object_info`.
fn server_has(m: &str, known: &serde_json::Map<String, Value>, live: Option<&LiveModels>) -> bool {
    let m = m.replace('\\', "/");
    let folder_says = match (live, m.split_once('/')) {
        (Some(live), Some((folder, file))) => live.get(folder).map(|files| listed_name(files, file).is_some()),
        _ => None,
    };
    let in_combos = || {
        known.values().any(|info| {
            class_combos(info)
                .iter()
                .any(|(_, c)| c.contains(&m) || m.split_once('/').is_some_and(|(_, file)| c.iter().any(|x| x.replace('\\', "/") == file)))
        })
    };
    match folder_says {
        Some(b) => b,
        None => live_has(live, &m) || in_combos(),
    }
}

/// The manifest's stand-ins (`[server.alternates]`): each listed model file the server lacks,
/// when it has one of its alternates, is replaced by it in the workflow's graph (every loader
/// value naming that file, its sub-folder kept) and in the manifest's models. Returns the
/// replacements made (`<folder>/<file>` → `<folder>/<file>`).
pub fn use_alternates(graph: &mut Value, server: &mut ServerReq, object_info: &Value, live: Option<&LiveModels>) -> Vec<(String, String)> {
    let Some(known) = object_info.as_object() else { return Vec::new() };
    let mut done = Vec::new();
    for (main, alts) in &server.alternates {
        if server_has(main, known, live) {
            continue;
        }
        let Some(alt) = alts.iter().find(|a| server_has(a, known, live)) else {
            continue;
        };
        replace_model(graph, &mut server.models, main, alt);
        done.push((main.clone(), alt.clone()));
    }
    done
}

pub fn replace_model(graph: &mut Value, models: &mut [String], main: &str, alt: &str) {
    replace_loader(graph, main, alt);
    for m in models {
        if m.replace('\\', "/") == main.replace('\\', "/") {
            *m = alt.to_owned();
        }
    }
}

pub fn replace_loader(graph: &mut Value, main: &str, alt: &str) {
    let base = |x: &str| x.replace('\\', "/").rsplit('/').next().unwrap_or_default().to_string();
    let (from, to) = (base(main), base(alt));
    if let Some(nodes) = graph.as_object_mut() {
        for n in nodes.values_mut() {
            let Some(inputs) = n.get_mut("inputs").and_then(Value::as_object_mut) else {
                continue;
            };
            for v in inputs.values_mut() {
                if let Some(s) = v.as_str().filter(|s| base(s) == from) {
                    // the value's own sub-folder and separator kept, only the file's name changed
                    let cut = s.len() - from.len();
                    *v = Value::String(format!("{}{to}", &s[..cut]));
                }
            }
        }
    }
}

/// Checks a prepared graph against the server's `/object_info`: node classes the server lacks,
/// combo values (model files among them) it does not offer, the manifest's listed nodes and
/// models. `live`: the model files as `/models/<folder>` lists them now (the combo lists can be
/// stale, cached at the server's start): a file found there is accepted, and a manifest model
/// `<folder>/<file>` is looked for there first. Every problem in one readable error.
pub fn validate(graph: &Value, manifest: &Manifest, object_info: &Value, live: Option<&LiveModels>) -> Result<(), String> {
    let known = object_info
        .as_object()
        .ok_or("the ComfyUI server's node list (/object_info) is unreadable")?;
    let mut problems: Vec<String> = Vec::new();
    let mut missing_classes = missing_classes(graph, object_info);
    let mut ids: Vec<&String> = graph.as_object().map(|o| o.keys().collect()).unwrap_or_default();
    ids.sort_by_key(|k| (k.parse::<u64>().unwrap_or(u64::MAX), (*k).clone()));
    // the fields the add-on fills itself (the uploaded inputs' paths, the output folder) are not values
    // to check: a loader's file combo lists the server's input folder, not what is about to be sent
    let filled = |id: &str, field: &str| {
        manifest.inputs.iter().any(|i| i.node == id && i.field == field) || manifest.outputs.iter().any(|o| o.node == id && o.dir_field == field)
    };
    for id in &ids {
        let n = &graph[*id];
        let class = n["class_type"].as_str().unwrap_or_default();
        let Some(info) = known.get(class) else {
            continue;
        };
        for (field, choices) in class_combos(info) {
            if filled(id, &field) {
                continue;
            }
            let Some(v) = n["inputs"].get(&field).and_then(Value::as_str) else {
                continue;
            };
            if choices.contains(&v.to_string()) {
                continue;
            }
            if looks_like_model(&field, &choices) {
                if live_has(live, v) {
                    continue;
                }
                // a file the manifest lists is told once, with the others, below
                let base = |x: &str| x.replace('\\', "/").rsplit('/').next().unwrap_or_default().to_string();
                if manifest.server.models.iter().any(|m| base(m) == base(v)) {
                    continue;
                }
                let get = manifest.server.source_of(v).map(|u| format!("; get it from {u}")).unwrap_or_default();
                let has = if choices.is_empty() { "none".to_string() } else { few(&choices) };
                problems.push(format!(
                    "Model file “{v}” is not on the ComfyUI server ({field} of {class}, node {id}); it has: {has}{get}"
                ));
            } else {
                problems.push(format!(
                    "“{v}” is not a value the ComfyUI server accepts for {field} of {class} (node {id}); it accepts: {}",
                    few(&choices)
                ));
            }
        }
    }
    for c in &manifest.server.nodes {
        if !known.contains_key(c) && !missing_classes.contains(c) {
            missing_classes.push(c.clone());
        }
    }
    if !missing_classes.is_empty() {
        let s = if missing_classes.len() == 1 { "" } else { "s" };
        let packs = &manifest.server.packs;
        let fix = if packs.is_empty() {
            format!("install the custom node pack that provides {}", if s.is_empty() { "it" } else { "them" })
        } else {
            format!(
                "this workflow needs the custom node pack{} {}",
                if packs.len() == 1 { "" } else { "s" },
                packs.join(", ")
            )
        };
        if !manifest.server.comfyui.is_empty() {
            problems.insert(0, format!("the workflow was made with ComfyUI {}", manifest.server.comfyui));
        }
        problems.insert(0, format!("The ComfyUI server has no node{s} “{}” ({fix})", missing_classes.join("”, “")));
    }
    let mut missing_files: Vec<String> = Vec::new();
    for m in &manifest.server.models {
        if !server_has(m, known, live) {
            missing_files.push(m.replace('\\', "/"));
        }
    }
    // the files the workflow needs and the server lacks: one sentence (where to get each one is
    // in the ComfyUI panel; the panel downloads them onto a server of the user's own)
    match missing_files.as_slice() {
        [] => {}
        [m] => {
            let get = manifest
                .server
                .source_of(m)
                .map(|u| format!(" (in ComfyUI's models/{}; get it from {u})", m.split('/').next().unwrap_or("")))
                .unwrap_or_default();
            problems.push(format!("Model file “{m}” is not on the ComfyUI server{get}"));
        }
        many => problems.push(format!(
            "{} model files are not on the ComfyUI server: “{}” (the ComfyUI panel says where to get each one)",
            many.len(),
            many.join("”, “")
        )),
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join(". "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An f32 setting is written short (0.9 as typed, not 0.8999999761581421), in the graph and
    /// in a text's template.
    #[test]
    fn f32_settings_are_written_short() {
        assert_eq!(f32_json(0.9).to_string(), "0.9");
        assert_eq!(f32_json(1.0).to_string(), "1.0");
        assert_eq!(f32_json(0.3333).to_string(), "0.3333");
        assert_eq!(f32_json(f32::NAN), Value::Null);
    }
    use crate::workflow::library::{load_folder, Origin};
    use crate::workflow::manifest::tests::README_EXAMPLE;
    use std::collections::BTreeMap;

    fn workflow(tag: &str) -> Workflow {
        let root = std::env::temp_dir().join(format!("gear_wf_prepare_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let d = root.join("ltx_deblur");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("manifest.toml"), README_EXAMPLE).unwrap();
        let graph = json!({
            "2": {"class_type": "LTXICLoRALoaderModelOnly", "inputs": {"lora_name": "loras/ltx-2.5-22b-ic-lora-deblur-0.9.safetensors", "strength_model": 0.5}},
            "7": {"class_type": "PrimitiveStringMultiline", "inputs": {"value": "old"}},
            "10": {"class_type": "LTXVLoadEXRSequence", "inputs": {"path": ""}},
            "20": {"class_type": "RandomNoise", "inputs": {"noise_seed": 1}},
            "30": {"class_type": "Tiler", "inputs": {"tile_size": "HD"}},
            "48": {"class_type": "LTXVHDRDecodePostprocess", "inputs": {"output_dir": "", "images": ["30", 0]}}
        });
        std::fs::write(d.join("workflow.json"), graph.to_string()).unwrap();
        let w = load_folder(&d, Origin::User).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        w
    }

    fn object_info(with_lora: bool) -> Value {
        let loras = if with_lora {
            json!(["loras/ltx-2.5-22b-ic-lora-deblur-0.9.safetensors", "loras/other.safetensors"])
        } else {
            json!(["loras/other.safetensors"])
        };
        json!({
            "LTXICLoRALoaderModelOnly": {"input": {"required": {"lora_name": [loras], "strength_model": ["FLOAT", {"default": 1.0}]}}},
            "PrimitiveStringMultiline": {"input": {"required": {"value": ["STRING", {"multiline": true}]}}},
            "LTXVLoadEXRSequence": {"input": {"required": {"path": ["STRING", {}]}}},
            "RandomNoise": {"input": {"required": {"noise_seed": ["INT", {}]}}},
            "Tiler": {"input": {"required": {"tile_size": ["COMBO", {"options": ["HD", "FullHD"]}]}}},
            "LTXVHDRDecodePostprocess": {"input": {"required": {"images": ["IMAGE"], "output_dir": ["STRING", {}]}}},
            "LTXAddVideoICLoRAGuide": {"input": {"required": {}}}
        })
    }

    /// Settings, inputs and the output folder land in the right fields; a seed at −1 is drawn.
    #[test]
    fn prepare_writes_the_fields() {
        let wf = workflow("prepare");
        let mut p = WorkflowParams::default();

        p.insert("strength".into(), json!(1.25));
        p.insert("seed".into(), json!("-1"));
        p.insert("prompt".into(), json!("DEBLUR. Crisp."));
        let inputs = [("A".to_string(), "gear/job1/p0/A".to_string())];
        let mut drawn = 0;
        let g = prepare(&wf, &p, &inputs, "gear/job1/p0/out", 9, &mut |_| {
            drawn += 1;
            4242
        })
        .unwrap();
        assert_eq!(g["2"]["inputs"]["strength_model"], json!(1.25));
        assert_eq!(g["7"]["inputs"]["value"], json!("DEBLUR. Crisp."));
        assert_eq!(g["20"]["inputs"]["noise_seed"], json!(4242));
        assert_eq!(drawn, 1);
        assert_eq!(g["30"]["inputs"]["tile_size"], json!("HD"), "the default choice");
        assert_eq!(g["10"]["inputs"]["path"], json!("gear/job1/p0/A"));
        assert_eq!(g["48"]["inputs"]["output_dir"], json!("gear/job1/p0/out"));
        assert_eq!(g["48"]["inputs"]["images"], json!(["30", 0]), "links untouched");
        // a fixed seed is written as an integer with every digit, a bad choice refused
        p.insert("seed".into(), json!("123456789"));
        p.insert("tile".into(), json!("4K"));
        let e = prepare(&wf, &p, &inputs, "o", 9, &mut |_| 0).unwrap_err();
        assert!(e.contains("“4K” is not one of HD, FullHD"), "{e}");
        p.insert("tile".into(), json!("FullHD"));
        let g = prepare(&wf, &p, &inputs, "o", 9, &mut |_| 0).unwrap();
        assert_eq!(g["20"]["inputs"]["noise_seed"], json!(123456789));
        p.insert("seed".into(), json!(" 7 "));
        let g = prepare(&wf, &p, &inputs, "o", 9, &mut |_| 0).unwrap();
        assert_eq!(g["20"]["inputs"]["noise_seed"], json!(7));
        assert!(prepare(&wf, &p, &[("C".into(), "x".into())], "o", 9, &mut |_| 0)
            .unwrap_err()
            .contains("no input named “C”"));
        assert!(!uses_prefix(&wf.manifest));
        let _ = BTreeMap::<String, String>::new();
    }

    /// `frames.length` gets the pass's frame count, `frames.rate` the manifest's fps in the
    /// widget's own type; a setting on the rate's widget wins.
    #[test]
    fn prepare_writes_the_clip_length_and_rate() {
        use crate::workflow::manifest::NodeField;
        let mut wf = workflow("length");
        wf.graph["40"] = json!({"class_type": "LTXVImgToVideo", "inputs": {"length": 97, "image": ["10", 0]}});
        wf.graph["41"] = json!({"class_type": "LTXVConditioning", "inputs": {"frame_rate": 24.0}});
        wf.manifest.frames.fps = 25.0;
        wf.manifest.frames.length = Some(NodeField {
            node: "40".into(),
            field: "length".into(),
        });
        wf.manifest.frames.rate = Some(NodeField {
            node: "41".into(),
            field: "frame_rate".into(),
        });
        let p = WorkflowParams::default();
        let g = prepare(&wf, &p, &[], "o", 25, &mut |_| 0).unwrap();
        assert_eq!(
            (g["40"]["inputs"]["length"].clone(), g["41"]["inputs"]["frame_rate"].clone()),
            (json!(25), json!(25.0))
        );
        assert_eq!(g["40"]["inputs"]["image"], json!(["10", 0]), "links untouched");
        // an integer widget: the rate rounded
        wf.graph["41"]["inputs"]["frame_rate"] = json!(24);
        wf.manifest.frames.fps = 23.976;
        let g = prepare(&wf, &p, &[], "o", 17, &mut |_| 0).unwrap();
        assert_eq!(
            (g["40"]["inputs"]["length"].clone(), g["41"]["inputs"]["frame_rate"].clone()),
            (json!(17), json!(24))
        );
        // a setting on the same widget is written after
        wf.manifest.params.push(crate::workflow::manifest::Param {
            name: "fps".into(),
            ty: crate::workflow::manifest::ParamType::Int,
            default: crate::workflow::manifest::Default_::Num(30.0),
            node: "41".into(),
            field: "frame_rate".into(),
            ..Default::default()
        });
        let g = prepare(&wf, &p, &[], "o", 17, &mut |_| 0).unwrap();
        assert_eq!(g["41"]["inputs"]["frame_rate"], json!(30));
        // a node the graph lacks is named
        wf.manifest.frames.length = Some(NodeField {
            node: "99".into(),
            field: "length".into(),
        });
        assert!(prepare(&wf, &p, &[], "o", 17, &mut |_| 0).unwrap_err().contains("frames.length: node 99"));
    }

    /// A model file the server has only under an accepted other name: the graph and the
    /// manifest use that one; the file itself on the server: nothing changes.
    #[test]
    fn alternates_stand_in() {
        let main = "vae/ltx-2.5-video-vae-bf16.safetensors";
        let alt = "vae/ltx-2.5-video-vae-conv-bf16.safetensors";
        let mut wf = workflow("alternates");
        wf.graph["99"] = json!({"class_type": "VAELoader", "inputs": {"vae_name": "ltx\\ltx-2.5-video-vae-bf16.safetensors"}});
        wf.manifest.server.models.push(main.into());
        wf.manifest.server.alternates.insert(main.into(), vec![alt.into()]);
        let info = json!({"VAELoader": {"input": {"required": {"vae_name": [["ltx\\ltx-2.5-video-vae-conv-bf16.safetensors"]]}}}});
        // the file itself: kept
        let mut both = LiveModels::new();
        both.insert(
            "vae".into(),
            vec![
                "ltx-2.5-video-vae-bf16.safetensors".into(),
                "ltx-2.5-video-vae-conv-bf16.safetensors".into(),
            ],
        );
        let mut w = wf.clone();
        assert!(use_alternates(&mut w.graph, &mut w.manifest.server, &info, Some(&both)).is_empty());
        assert_eq!(w.graph, wf.graph);
        // only the other name: used, its sub-folder kept
        let mut only = LiveModels::new();
        only.insert("vae".into(), vec!["ltx-2.5-video-vae-conv-bf16.safetensors".into()]);
        let mut w = wf.clone();
        let swaps = use_alternates(&mut w.graph, &mut w.manifest.server, &info, Some(&only));
        assert_eq!(swaps, vec![(main.to_string(), alt.to_string())]);
        assert_eq!(w.graph["99"]["inputs"]["vae_name"], json!("ltx\\ltx-2.5-video-vae-conv-bf16.safetensors"));
        assert!(w.manifest.server.models.contains(&alt.to_string()) && !w.manifest.server.models.contains(&main.to_string()));
        // neither: nothing changes (validate names the file)
        let mut w = wf.clone();
        assert!(use_alternates(&mut w.graph, &mut w.manifest.server, &info, Some(&LiveModels::new())).is_empty());
        assert_eq!(w.graph["99"]["inputs"]["vae_name"], json!("ltx\\ltx-2.5-video-vae-bf16.safetensors"));
    }

    /// Every shipped workflow that loads the LTX-2.5 video VAE accepts its "conv" name too.
    #[test]
    fn shipped_ltx_accept_conv_vae() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("data/workflows");
        let mut n = 0;
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            let Ok(text) = std::fs::read_to_string(e.path().join("manifest.toml")) else {
                continue;
            };
            let m: Manifest = toml::from_str(&text).unwrap_or_else(|err| panic!("{}: {err}", e.path().display()));
            for p in m.pipelines.iter().filter_map(|p| p.server.as_ref()).chain(std::iter::once(&m.server)) {
                if p.models.iter().any(|x| x == "vae/ltx-2.5-video-vae-bf16.safetensors") {
                    assert_eq!(
                        p.alternates.get("vae/ltx-2.5-video-vae-bf16.safetensors"),
                        Some(&vec!["vae/ltx-2.5-video-vae-conv-bf16.safetensors".to_string()]),
                        "{}",
                        e.path().display()
                    );
                    n += 1;
                }
            }
        }
        assert!(n >= 12, "{n} pipelines");
    }

    /// A missing class and a missing model file are named; a good graph passes.
    #[test]
    fn validate_against_the_server() {
        let wf = workflow("validate");
        let p = WorkflowParams::default();
        let g = prepare(&wf, &p, &[], "o", 9, &mut |_| 0).unwrap();
        validate(&g, &wf.manifest, &object_info(true), None).unwrap();
        let e = validate(&g, &wf.manifest, &object_info(false), None).unwrap_err();
        assert!(
            e.contains("“loras/ltx-2.5-22b-ic-lora-deblur-0.9.safetensors”") && e.contains("not on the ComfyUI server"),
            "{e}"
        );
        assert_eq!(e.matches("ic-lora-deblur-0.9").count(), 1, "each missing file told once: {e}");
        // the combo list is stale but the live list has the file: accepted
        let live: LiveModels = [("loras".to_string(), vec!["ltx-2.5-22b-ic-lora-deblur-0.9.safetensors".to_string()])]
            .into_iter()
            .collect();
        validate(&g, &wf.manifest, &object_info(false), Some(&live)).unwrap();
        // the live list is there and lacks the file: refused even if a combo still names it
        let stale: LiveModels = [("loras".to_string(), vec!["other.safetensors".to_string()])].into_iter().collect();
        let e = validate(&g, &wf.manifest, &object_info(true), Some(&stale)).unwrap_err();
        assert!(
            e.contains("Model file “loras/ltx-2.5-22b-ic-lora-deblur-0.9.safetensors” is not on the ComfyUI server"),
            "{e}"
        );
        let mut info = object_info(true);
        info.as_object_mut().unwrap().remove("Tiler");
        info.as_object_mut().unwrap().remove("LTXAddVideoICLoRAGuide");
        let e = validate(&g, &wf.manifest, &info, None).unwrap_err();
        assert!(e.starts_with("The ComfyUI server has no nodes “Tiler”, “LTXAddVideoICLoRAGuide”"), "{e}");
        // a manifest that says where its files come from and which packs it needs: the errors say so
        let mut ms = wf.manifest.clone();
        ms.server.comfyui = "0.42.5".into();
        ms.server.packs.push("ComfyUI-LTXVideo 220e1d4".into());
        ms.server.sources.insert(
            "loras/ltx-2.5-22b-ic-lora-deblur-0.9.safetensors".into(),
            "https://example.test/deblur.safetensors".into(),
        );
        let e = validate(&g, &ms, &info, None).unwrap_err();
        assert!(e.contains("(this workflow needs the custom node pack ComfyUI-LTXVideo 220e1d4)"), "{e}");
        assert!(e.contains("the workflow was made with ComfyUI 0.42.5"), "{e}");
        let e = validate(&g, &ms, &object_info(false), None).unwrap_err();
        assert!(e.contains("get it from https://example.test/deblur.safetensors"), "{e}");
        assert!(e.contains("in ComfyUI's models/loras"), "{e}");
        let mut g2 = g.clone();
        g2["30"]["inputs"]["tile_size"] = json!("8K");
        let e = validate(&g2, &wf.manifest, &object_info(true), None).unwrap_err();
        assert!(
            e.contains("“8K” is not a value the ComfyUI server accepts for tile_size of Tiler (node 30); it accepts: HD, FullHD"),
            "{e}"
        );
        // a loader's file combo lists the server's input folder: not checked, the add-on uploads there
        let mut info = object_info(true);
        info["LTXVLoadEXRSequence"]["input"]["required"]["path"] = json!([["old_clip.exr"]]);
        info["LTXVHDRDecodePostprocess"]["input"]["required"]["output_dir"] = json!([["out"]]);
        let g3 = prepare(&wf, &p, &[("A".into(), "gear/job9/p0/A".into())], "gear/job9/p0/out", 9, &mut |_| 0).unwrap();
        validate(&g3, &wf.manifest, &info, None).unwrap();
    }
}
