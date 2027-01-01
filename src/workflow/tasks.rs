use super::{
    import,
    library::{Library, Workflow},
    manifest::{Encoding, FileKind, Manifest, Param, ParamType},
    run, still,
};
use crate::config::Config;
use gear_addon_live::{
    program::{App, Code, Fault, Job, Kind, Port, Task, Tasks},
    SettingSpec,
};
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

pub struct Workflows(pub Arc<Mutex<Library>>);
impl Workflows {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(Library::from_env())))
    }
}
pub fn id(w: &Workflow) -> String {
    let mut name = w.id.to_ascii_lowercase();
    if !w.pipeline.is_empty() {
        name.push('.');
        name.push_str(&w.pipeline.to_ascii_lowercase())
    }
    if name.len() > 64
        || !name.starts_with(|c: char| c.is_ascii_lowercase())
        || name.contains(|c: char| !c.is_ascii_alphanumeric() && !"_-.".contains(c))
        || matches!(name.as_str(), "matte" | "erase")
    {
        format!("workflow-{:016x}", crate::comfy::fnv(&name))
    } else {
        name
    }
}

fn setting(p: &Param) -> SettingSpec {
    let text = p.default_text();
    let (kind, default) = match p.ty {
        ParamType::Int => ("integer", json!(text.parse::<i64>().ok())),
        ParamType::F32 => ("number", json!(text.parse::<f64>().ok())),
        ParamType::Bool => ("toggle", json!(text == "true" || text == "1")),
        ParamType::Choice => ("choice", json!(text)),
        ParamType::Text => ("text", json!(text)),
        ParamType::Seed => ("seed", json!(text.parse::<i64>().ok())),
    };
    SettingSpec {
        id: p.name.clone(),
        name: p.label().into(),
        kind: kind.into(),
        default,
        hint: p.help.clone(),
        min: p.min,
        max: p.max,
        options: p.choices.clone(),
        extra: p.hidden,
        ..Default::default()
    }
}

pub fn result_id(i: usize) -> String {
    if i == 0 {
        "result".into()
    } else {
        format!("result-{}", i + 1)
    }
}
pub fn input_port(kind: Kind, id: &str, label: &str, space: &str) -> Port {
    Port::new(kind, id, label, &["npy", "exr"]).space(space)
}

/// Only this pipeline's resolved values count. Struct fields and ordered maps have a fixed order.
fn definition(graph_hash: &str, m: &Manifest) -> Vec<u8> {
    let mut server = m.server.clone();
    server.sources.clear();
    server.releases.clear();
    let mut params = m.params.clone();
    for p in &mut params {
        p.label.clear();
        p.help.clear();
    }
    let revision = if m.outputs.iter().any(|o| o.encoding == Encoding::Matte) { 4 } else { 3 };
    serde_json::to_vec(&(revision, graph_hash, &m.frames, &m.inputs, &m.outputs, params, server)).unwrap()
}

fn task(w: &Workflow) -> Task {
    let m = &w.manifest;
    let mut task = Task::new(&id(w), &w.name, definition(&w.graph_hash, m)).group("ComfyUI");
    let mut description = w.description.clone();
    if let Some((_, label, about)) = w.pipelines().into_iter().find(|(n, _, _)| !n.is_empty() && *n == w.pipeline) {
        task = task.variant(&w.id, &label);
        description.push(' ');
        description.push_str(&about);
    }
    task = task.about(description.trim());
    task.settings = m.params.iter().map(setting).collect();
    task = super::pass::settings(task, m.is_still());
    if m.is_still() {
        return still::task(task, m);
    }
    for input in m.inputs.iter().filter(|i| i.name != "prefix") {
        let still = input.kind == FileKind::Image;
        let kind = if input.name == "mask" {
            Kind::Mask
        } else if still {
            Kind::Picture
        } else {
            Kind::Clip
        };
        let port = input_port(kind, &input.name, &input.name, input.space());
        task.inputs.push(if still { port } else { port.over_range() });
    }
    if task.inputs.iter().all(|p| !p.range) {
        let length = m
            .frames
            .length
            .as_ref()
            .and_then(|f| w.graph[&f.node]["inputs"][&f.field].as_i64())
            .unwrap_or(1);
        task.settings
            .push(SettingSpec::integer("frame-count", "Frames", length, 1, i32::MAX.into()));
    }
    for (i, o) in m.outputs.iter().enumerate() {
        let kind = if o.encoding == Encoding::Matte { Kind::Mask } else { Kind::Clip };
        task.outputs.push(
            Port::new(kind, &result_id(i), &o.node, &["exr", "npy"])
                .over_range()
                .space(o.encoding.space()),
        );
    }
    if m.outputs.is_empty() {
        return task.output(Port::new(Kind::Clip, "result", "Result", &["exr"]).over_range()).unavailable(
            "No image output",
            "Add a frame saver to the workflow",
            true,
        );
    }
    if !task.inputs.iter().any(|p| matches!(p.kind, Kind::Picture | Kind::Clip)) {
        return task.unavailable(
            "The graph has no picture or clip input",
            "Add LTXVLoadEXRSequence, LoadImage or LoadVideo, or name the input in manifest.toml",
            true,
        );
    }
    task
}

impl Tasks for Workflows {
    fn list(&self) -> Vec<Task> {
        let mut lib = self.0.lock().unwrap();
        lib.refresh();
        let mut tasks = Vec::new();
        for w in lib.list() {
            tasks.push(task(w));
            for (name, _, _) in w.pipelines() {
                if name != w.pipeline {
                    tasks.push(task(&w.for_pipeline(&name)))
                }
            }
        }
        tasks
    }
    fn run(&self, job: &Job) -> Result<(), Fault> {
        let w = {
            let mut lib = self.0.lock().unwrap();
            lib.refresh();
            lib.list()
                .into_iter()
                .filter(|w| w.id == job.task().family || id(w) == job.task().id)
                .flat_map(|w| w.pipelines().into_iter().map(move |(n, _, _)| w.for_pipeline(&n)))
                .find(|w| id(w) == job.task().id && task(w).hash == job.task().hash)
        }
        .ok_or_else(|| Fault::new(Code::TaskChanged, "Workflow changed", "Refresh the task list"))?;
        run::run(job, w)
    }
    fn import(&self, path: &Path) -> Result<Vec<String>, Fault> {
        let bytes = std::fs::read(path)?;
        let input: Value = serde_json::from_slice(&bytes).map_err(|e| format!("Invalid JSON: {e}"))?;
        let name = path.file_stem().and_then(|n| n.to_str()).unwrap_or("workflow");
        let (graph, original) = if import::is_ui_format(&input) {
            let info = Config::read()?
                .client("local")?
                .object_info_all()
                .map_err(|e| Fault::new(Code::Unavailable, e, "Start the local server for editor JSON or export API JSON"))?;
            (import::ui_to_api(&input, &info)?, Some(("original.json", bytes.as_slice())))
        } else {
            (input, None)
        };
        let mut lib = self.0.lock().unwrap();
        let key = lib.import_graph(name, &graph, original)?;
        let wf = lib.find(&key).ok_or("Cannot read the imported workflow")?;
        Ok(vec![id(wf)])
    }
    fn started(&self, app: &App) {
        let lib = Arc::downgrade(&self.0);
        let app = app.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(3));
            let Some(lib) = lib.upgrade() else { break };
            let changed = {
                let mut lib = lib.lock().unwrap();
                let last = lib.generation();
                lib.refresh();
                lib.generation() != last
            };
            if changed {
                app.tasks_changed()
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_pipeline_definition_counts_for_its_hash() {
        let text = include_str!("../../data/workflows/ltx_deblur/manifest.toml");
        let hash = |text: &str| {
            let m = Manifest::parse(text).unwrap().resolved("hdr_files");
            Task::new("deblur", &m.name, definition("graph", &m)).hash
        };
        let original = hash(text);
        for (from, to) in [
            ("name = \"Deblur\"", "name = \"Sharpen\""),
            ("Restores sharpness", "Sharpens"),
            ("HDR (ACEScct)", "High dynamic range"),
            ("The HDR path", "HDR"),
            ("LoRA strength", "Strength"),
            ("What the shot shows", "Subject"),
            ("https://huggingface.co", "https://example.org"),
            ("chunk = 97", "chunk = 97 # frames"),
            ("overlap = 8\nmultiple = 32", "multiple=32\n\noverlap=8"),
        ] {
            assert!(text.contains(from), "{from}");
            assert_eq!(hash(&text.replace(from, to)), original, "{from}");
        }
        for (from, to) in [
            ("chunk = 97", "chunk = 81"),
            ("encoding = \"acescg\"", "encoding = \"acescct\""),
            ("ltx-2.5-22b-ic-lora-deblur-0.9", "other-model"),
            ("default = 1.0", "default = 0.75"),
            ("strength_model", "weight"),
            ("Reference shows", "Photo shows"),
            ("vae-conv-bf16", "vae-conv-fp16"),
        ] {
            assert_ne!(hash(&text.replacen(from, to, 1)), original, "{from}");
        }
    }
}
