//! The manifest of a workflow folder (`manifest.toml`): what the
//! node exposes (its settings), how frames go in (inputs) and come back (outputs), how a clip is
//! cut into server passes. Every optional field has a default, so a two-line manifest works; a
//! folder without one is described from its graph alone (`Manifest::discover`).
//!
//! A manifest may hold several **pipelines** (`[[pipelines]]`): ways of running the same workflow
//! that differ by their graph, encodings or settings (an HDR path taking the linear plate as
//! ACEScct, an SDR path showing it as sRGB). The node picks one; `Manifest::resolved` gives the
//! manifest as that pipeline sees it (the top-level fields with the pipeline's overrides).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The manifest format this version reads.
pub const FORMAT: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Manifest {
    pub format: u32,
    /// Catalogue name (English; the dictionaries translate it).
    pub name: String,
    pub description: String,
    pub version: String,
    /// The graph file, API format, relative to the folder.
    pub workflow: String,
    pub server: ServerReq,
    pub frames: Frames,
    pub inputs: Vec<Input>,
    pub outputs: Vec<Output>,
    pub params: Vec<Param>,
    /// Several ways to run the workflow, each with its own graph, encodings or settings; the
    /// fields above are what every pipeline starts from. Empty: the fields above are the one
    /// pipeline.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pipelines: Vec<Pipeline>,
    /// The pipeline a new node starts with (empty: the first one).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub default_pipeline: String,
    /// The pipeline this manifest is resolved to (`resolved`); empty for the file's own manifest.
    #[serde(skip)]
    pub pipeline: String,
}

impl Default for Manifest {
    fn default() -> Self {
        Manifest {
            format: FORMAT,
            name: String::new(),
            description: String::new(),
            version: String::new(),
            workflow: "workflow.json".into(),
            server: ServerReq::default(),
            frames: Frames::default(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            params: Vec::new(),
            pipelines: Vec::new(),
            default_pipeline: String::new(),
            pipeline: String::new(),
        }
    }
}

/// One way of running the workflow (`[[pipelines]]`): what it overrides of the manifest's
/// top-level fields. A field left out keeps the top-level value.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pipeline {
    /// Its id (letters, digits, _), what the node stores.
    pub name: String,
    /// Shown in the node's Pipeline choice (empty: the name).
    pub label: String,
    /// Shown under the choice: what this path does, when to take it.
    pub description: String,
    pub workflow: Option<String>,
    pub server: Option<ServerReq>,
    pub frames: Option<Frames>,
    pub inputs: Option<Vec<Input>>,
    pub outputs: Option<Vec<Output>>,
    pub params: Option<Vec<Param>>,
}

impl Pipeline {
    pub fn label(&self) -> &str {
        if self.label.is_empty() {
            &self.name
        } else {
            &self.label
        }
    }
}

/// What the graph needs on the server, checked before a run for a readable error.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerReq {
    /// class_types the graph needs (empty: every class_type of the graph).
    pub nodes: Vec<String>,
    /// Files the graph loads (loader widget values), as `<models folder>/<file>`.
    pub models: Vec<String>,
    /// The ComfyUI version the workflow was made and tested with (shown in the help).
    pub comfyui: String,
    /// The custom node packs the graph needs, with their versions (shown in the help and in the
    /// error for a missing node).
    pub packs: Vec<String>,
    /// Where to get each model file: `<models folder>/<file>` → URL (shown in the help and in the
    /// error for a missing file).
    pub sources: BTreeMap<String, String>,
    /// Stand-ins for a model file: `<models folder>/<file>` → other files of the same folder that
    /// do the same work under another name (a server installed from another release). When the
    /// server lacks the file and has one of these, the run uses it (`graph::use_alternates`).
    pub alternates: BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub releases: BTreeMap<String, String>,
    /// Folder names identifying compatible user LoRAs.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lora_folders: Vec<String>,
}

impl ServerReq {
    /// The download of model `file` (as `<folder>/<file>`, or the file alone as a loader combo
    /// writes it), when the manifest knows one.
    pub fn source_of(&self, file: &str) -> Option<&str> {
        let f = file.replace('\\', "/");
        if let Some(u) = self.sources.get(&f) {
            return Some(u);
        }
        self.sources
            .iter()
            .find(|(k, _)| k.rsplit('/').next() == Some(f.as_str()) || k.ends_with(&format!("/{f}")))
            .map(|(_, u)| u.as_str())
    }
}

/// How a clip is cut into server passes, and how frames are sized for the model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Frames {
    /// Frames per pass, 8n + 1 (0: the whole clip in one pass).
    pub chunk: u32,
    pub mode: FrameMode,
    pub overlap: u32,
    pub prefix: u32,
    /// Width and height rounded up to a multiple of this (edge pixels repeated).
    pub multiple: u32,
    pub fit: Fit,
    pub max_width: u32,
    pub max_height: u32,
    /// Frame rate told to the graph and written in a video input.
    pub fps: f32,
    /// The graph's widget that sets how many frames it makes (an image-to-video graph's
    /// `length`): each pass writes there the frame count it expects back (8n + 1), so the clip
    /// follows the node's range without the user typing it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub length: Option<NodeField>,
    /// The graph's widget that reads the frame rate (LTX graphs take it as a number): `fps` is
    /// written there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<NodeField>,
}

impl Default for Frames {
    fn default() -> Self {
        Frames {
            chunk: 97,
            mode: FrameMode::Server,
            overlap: 8,
            prefix: 17,
            multiple: 32,
            fit: Fit::None,
            max_width: 1920,
            max_height: 1088,
            fps: 24.0,
            length: None,
            rate: None,
        }
    }
}

/// One widget of the graph: `{ node = "<id>", field = "<widget>" }`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeField {
    pub node: String,
    pub field: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FrameMode {
    /// The graph windows the clip itself: one pass.
    #[default]
    Server,
    /// Passes of `chunk` frames overlapping by `overlap`, cross-faded.
    Overlap,
    /// Passes chained through the "prefix" input (the previous pass's last `prefix` frames).
    Prefix,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Fit {
    /// The plate as it is.
    #[default]
    None,
    /// Scaled down into max_width × max_height for the server, the result scaled back.
    #[serde(rename = "fit")]
    Scale,
    /// Larger plates refused.
    Error,
}

/// How frames travel: a folder of EXR half files, of 16-bit PNGs, a QuickTime clip or one picture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    #[default]
    ExrSequence,
    PngSequence,
    Video,
    Image,
    Text,
}

impl FileKind {
    pub fn name(self) -> &'static str {
        match self {
            FileKind::ExrSequence => "exr_sequence",
            FileKind::PngSequence => "png_sequence",
            FileKind::Video => "video",
            FileKind::Image => "image",
            FileKind::Text => "text",
        }
    }
}

/// Colour of the frames written or read: scene-linear ACEScg (the graph converts), ACEScct,
/// or display-referred sRGB / Rec.709 for the SDR models; for an output, also a matte.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Encoding {
    #[default]
    Acescg,
    Acescct,
    Srgb,
    Rec709,
    /// Copy the model's green to all four channels without colour conversion.
    Matte,
}

impl Encoding {
    pub fn space(self) -> &'static str {
        if self == Self::Matte {
            "raw"
        } else {
            self.name()
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Encoding::Acescg => "acescg",
            Encoding::Acescct => "acescct",
            Encoding::Srgb => "srgb",
            Encoding::Rec709 => "rec709",
            Encoding::Matte => "matte",
        }
    }
}

/// One input of the node, and where the graph reads it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Input {
    /// The node's input: A, B, mask, or prefix (never shown as a wire).
    pub name: String,
    pub node: String,
    pub field: String,
    pub kind: FileKind,
    pub encoding: Encoding,
}

impl Input {
    pub fn space(&self) -> &'static str {
        if self.name == "mask" {
            "raw"
        } else {
            self.encoding.space()
        }
    }
}

impl Default for Input {
    fn default() -> Self {
        Input {
            name: "A".into(),
            node: String::new(),
            field: String::new(),
            kind: FileKind::default(),
            encoding: Encoding::default(),
        }
    }
}

/// The output node whose files the add-on downloads.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Output {
    pub node: String,
    pub kind: FileKind,
    pub encoding: Encoding,
    /// An input of that node taking the output folder (empty: the node writes where it wants);
    pub dir_field: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParamType {
    #[default]
    F32,
    Int,
    Bool,
    /// An integer with a "new seed" button; −1 means a new one at every run.
    Seed,
    Text,
    Choice,
}

impl ParamType {
    pub fn name(self) -> &'static str {
        match self {
            ParamType::F32 => "f32",
            ParamType::Int => "int",
            ParamType::Bool => "bool",
            ParamType::Seed => "seed",
            ParamType::Text => "text",
            ParamType::Choice => "choice",
        }
    }

    /// Kept as a number in the node (knob, animatable) rather than as a text. A seed is a text:
    /// an integer of up to 64 bits, which a number setting (f32) would round above 2^24.
    pub fn is_numeric(self) -> bool {
        matches!(self, ParamType::F32 | ParamType::Int | ParamType::Bool)
    }
}

/// A default value as the manifest writes it (number, boolean or text).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Default_ {
    Num(f64),
    Bool(bool),
    Text(String),
}

impl Default for Default_ {
    fn default() -> Self {
        Default_::Num(0.0)
    }
}

/// Loader inputs and their ComfyUI model folders.
pub const MODEL_FIELDS: [(&str, &str); 5] = [
    ("unet_name", "diffusion_models"),
    ("clip_name", "text_encoders"),
    ("vae_name", "vae"),
    ("lora_name", "loras"),
    ("ckpt_name", "checkpoints"),
];

/// A setting the node shows, written into `node`.`field` of the graph before a run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Param {
    pub name: String,
    /// Shown in the panel (empty: the name).
    pub label: String,
    #[serde(rename = "type")]
    pub ty: ParamType,
    pub default: Default_,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub choices: Vec<String>,
    pub node: String,
    pub field: String,
    /// Not shown until the user adds it to a node (the + of its settings): a setting most runs leave
    /// alone, kept in the manifest for its label and range.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// A text setting written into the graph through this template: `{}` is the setting's own
    /// text, `{name}` another setting's (the trained prompt conventions of a model wrap what the
    /// user types).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub template: String,
    /// A line under the setting (what to write, what the model does with it).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub help: String,
}

impl Default for Param {
    fn default() -> Self {
        Param {
            name: String::new(),
            label: String::new(),
            ty: ParamType::F32,
            default: Default_::default(),
            min: None,
            max: None,
            choices: Vec::new(),
            node: String::new(),
            field: String::new(),
            hidden: false,
            template: String::new(),
            help: String::new(),
        }
    }
}

impl Param {
    pub fn label(&self) -> &str {
        if self.label.is_empty() {
            &self.name
        } else {
            &self.label
        }
    }

    /// The text written into the graph for `own` (this setting's text): the template with `{}`
    /// replaced by it and `{name}` by `other(name)`; a `{name}` nobody answers is left as it is.
    /// Without a template, `own` itself.
    pub fn expand(&self, own: &str, other: &dyn Fn(&str) -> Option<String>) -> String {
        if self.template.is_empty() {
            return own.to_string();
        }
        let mut out = String::with_capacity(self.template.len() + own.len());
        let mut rest = self.template.as_str();
        while let Some(open) = rest.find('{') {
            out.push_str(&rest[..open]);
            let after = &rest[open + 1..];
            match after.find('}') {
                Some(close) => {
                    let key = &after[..close];
                    if key.is_empty() {
                        out.push_str(own);
                    } else if key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                        match other(key) {
                            Some(v) => out.push_str(&v),
                            None => out.push_str(&rest[open..open + 2 + key.len()]),
                        }
                    } else {
                        out.push_str(&rest[open..open + 2 + key.len()]);
                    }
                    rest = &after[close + 1..];
                }
                None => {
                    out.push_str(&rest[open..]);
                    rest = "";
                }
            }
        }
        out.push_str(rest);
        out
    }

    /// The names a template refers to (`{name}`).
    pub fn template_refs(&self) -> Vec<String> {
        let mut v = Vec::new();
        let mut rest = self.template.as_str();
        while let Some(open) = rest.find('{') {
            let after = &rest[open + 1..];
            let Some(close) = after.find('}') else { break };
            let key = &after[..close];
            if !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                v.push(key.to_string());
            }
            rest = &after[close + 1..];
        }
        v
    }

    /// Default as a number (bool: 0 / 1; a text: 0).
    pub fn default_number(&self) -> f32 {
        match &self.default {
            Default_::Num(x) => *x as f32,
            Default_::Bool(b) => *b as u32 as f32,
            Default_::Text(s) => s.trim().parse().unwrap_or(0.0),
        }
    }

    /// Default as a text (a number is written plainly).
    pub fn default_text(&self) -> String {
        match &self.default {
            Default_::Text(s) => s.clone(),
            Default_::Num(x) => fmt_num(*x),
            Default_::Bool(b) => b.to_string(),
        }
    }

    /// Knob range: the manifest's, else a sensible one for the type.
    pub fn range(&self) -> (f32, f32) {
        let d = self.default_number();
        let lo = self.min.map(|x| x as f32).unwrap_or(match self.ty {
            ParamType::Bool | ParamType::Seed => 0.0,
            _ => d.min(0.0),
        });
        let hi = self.max.map(|x| x as f32).unwrap_or(match self.ty {
            ParamType::Bool => 1.0,
            ParamType::Seed => 16_777_216.0,
            ParamType::Int => (d * 4.0).max(10.0),
            _ => (d * 4.0).max(1.0),
        });
        (lo, hi.max(lo))
    }
}

fn fmt_num(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e15 {
        format!("{}", x as i64)
    } else {
        format!("{x}")
    }
}

/// Input names a manifest may use.
pub const INPUT_NAMES: [&str; 4] = ["A", "B", "mask", "prefix"];

/// Is `name` a plain relative path (no `..`, no root, no drive letter), so that the graph file it
/// names is inside the workflow's folder? The names come from manifests, which any workflow
/// folder can hold (the same rule as the models' keys, which that feature may not be built with).
pub(crate) fn graph_file_is_safe(name: &str) -> bool {
    let s = name.replace('\\', "/");
    // "./a.json" and "graphs//a.json" stay in the folder (they loaded before this check)
    let parts: Vec<&str> = s.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
    !s.starts_with('/') && !parts.is_empty() && parts.iter().all(|c| *c != ".." && !c.contains(':'))
}

impl Manifest {
    /// Reads and checks a manifest. Errors name what is wrong, in the manifest's own words.
    pub fn parse(text: &str) -> Result<Manifest, String> {
        let m: Manifest = toml::from_str(text).map_err(|e| format!("manifest.toml: {}", e.message()))?;
        m.check()?;
        Ok(m)
    }

    /// The pipelines as the node's choice lists them: (name, label, description). One entry,
    /// unnamed, for a manifest without `[[pipelines]]`.
    pub fn pipeline_list(&self) -> Vec<(String, String, String)> {
        if self.pipelines.is_empty() {
            return vec![(String::new(), String::new(), String::new())];
        }
        self.pipelines
            .iter()
            .map(|p| (p.name.clone(), p.label().to_string(), p.description.clone()))
            .collect()
    }

    /// The pipeline a node without a choice runs: `default_pipeline`, else the first one; empty
    /// without pipelines.
    pub fn default_pipeline_name(&self) -> String {
        if self.pipelines.is_empty() {
            return String::new();
        }
        if self.pipelines.iter().any(|p| p.name == self.default_pipeline) {
            return self.default_pipeline.clone();
        }
        self.pipelines[0].name.clone()
    }

    /// The pipeline a node's choice names: that one when it exists, else the default.
    pub fn pipeline_name_for(&self, chosen: &str) -> String {
        if !chosen.is_empty() && self.pipelines.iter().any(|p| p.name == chosen) {
            chosen.to_string()
        } else {
            self.default_pipeline_name()
        }
    }

    /// The manifest as pipeline `chosen` sees it: the top-level fields with that pipeline's
    /// overrides (an unknown or empty choice: the default pipeline). Without pipelines, the
    /// manifest itself. Always resolved from the file's manifest, never from a resolved one.
    pub fn resolved(&self, chosen: &str) -> Manifest {
        let mut m = self.clone();
        if self.pipelines.is_empty() {
            return m;
        }
        let name = self.pipeline_name_for(chosen);
        let Some(p) = self.pipelines.iter().find(|p| p.name == name) else {
            return m;
        };
        if let Some(w) = &p.workflow {
            m.workflow = w.clone();
        }
        if let Some(s) = &p.server {
            m.server = s.clone();
        }
        if let Some(f) = &p.frames {
            m.frames = f.clone();
        }
        if let Some(i) = &p.inputs {
            m.inputs = i.clone();
        }
        if let Some(o) = &p.outputs {
            m.outputs = o.clone();
        }
        if let Some(ps) = &p.params {
            m.params = ps.clone();
        }
        m.pipeline = name;
        m
    }

    /// The graph files the pipelines name (each once, the top-level one first).
    pub fn graph_files(&self) -> Vec<String> {
        let mut v = vec![self.workflow.clone()];
        for p in &self.pipelines {
            if let Some(w) = &p.workflow {
                if !v.contains(w) {
                    v.push(w.clone());
                }
            }
        }
        v
    }

    /// Everything the loader relies on later: the top-level fields, then every pipeline resolved.
    pub fn check(&self) -> Result<(), String> {
        if self.format != FORMAT {
            return Err(format!(
                "manifest.toml: format = {} is not read by this version (format = {FORMAT} expected)",
                self.format
            ));
        }
        if self.name.trim().is_empty() {
            return Err("manifest.toml: name is missing".into());
        }
        // the graph files are read from the workflow's own folder: a name that leaves it
        // (`..`, an absolute path, a drive letter) is refused
        for file in self.graph_files().iter().filter(|f| !f.trim().is_empty()) {
            if !graph_file_is_safe(file) {
                return Err(format!(
                    "manifest.toml: the graph file “{file}” leaves the workflow's folder (a '..' or an absolute path)"
                ));
            }
        }
        let mut names = std::collections::BTreeSet::new();
        for p in &self.pipelines {
            if p.name.trim().is_empty() || !p.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(format!("manifest.toml: pipeline name “{}”: letters, digits and _ only", p.name));
            }
            if !names.insert(p.name.as_str()) {
                return Err(format!("manifest.toml: two pipelines named “{}”", p.name));
            }
        }
        if !self.default_pipeline.is_empty() && !names.contains(self.default_pipeline.as_str()) {
            return Err(format!(
                "manifest.toml: default_pipeline = \"{}\" names no [[pipelines]] entry",
                self.default_pipeline
            ));
        }
        if self.pipelines.is_empty() {
            return self.check_resolved("");
        }
        for p in &self.pipelines {
            self.resolved(&p.name).check_resolved(&format!("pipeline “{}”: ", p.name))?;
        }
        Ok(())
    }

    pub fn is_still(&self) -> bool {
        self.input("image").is_some()
    }

    /// The checks on one pipeline's view of the manifest; `at` prefixes the errors.
    fn check_resolved(&self, at: &str) -> Result<(), String> {
        if self.workflow.trim().is_empty() {
            return Err(format!("manifest.toml: {at}workflow (the graph file) is missing"));
        }
        let still = self.is_still();
        if still && (self.outputs.len() != 1 || !matches!(self.outputs[0].kind, FileKind::Image | FileKind::Text)) {
            return Err(format!("manifest.toml: {at}a still needs one image or text output"));
        }
        for i in &self.inputs {
            if still {
                let valid = match i.kind {
                    FileKind::Image => matches!(i.name.as_str(), "image" | "clay" | "albedo"),
                    FileKind::Text => matches!(i.name.as_str(), "prompt" | "system" | "request"),
                    _ => false,
                };
                if !valid || self.inputs.iter().filter(|other| other.name == i.name).count() != 1 {
                    return Err(format!("manifest.toml: {at}invalid still input “{}”", i.name));
                }
            } else if !INPUT_NAMES.contains(&i.name.as_str()) || i.kind == FileKind::Text {
                return Err(format!("manifest.toml: input “{}”: the name must be one of A, B, mask, prefix", i.name));
            }
            if i.node.is_empty() || i.field.is_empty() {
                return Err(format!("manifest.toml: input “{}” needs node and field", i.name));
            }
            if i.encoding == Encoding::Matte {
                return Err(format!(
                    "manifest.toml: {at}input “{}”: \"matte\" is the encoding of an output (what the server gives back)",
                    i.name
                ));
            }
            if i.kind == FileKind::Image {
                // the prefix carries the previous pass's frames, never one picture
                if i.name == "prefix" {
                    return Err(format!(
                        "manifest.toml: {at}the prefix input cannot be an image: it carries the previous pass's frames"
                    ));
                }
                // one picture for the whole range: one pass, the graph makes the clip
                if self.frames.mode != FrameMode::Server {
                    return Err(format!(
                        "manifest.toml: {at}input “{}”: an image input sends one picture: frames.mode must be \"server\"",
                        i.name
                    ));
                }
            }
        }
        if self.inputs.iter().filter(|i| i.name == "A").count() > 1 {
            return Err("manifest.toml: two inputs named A".into());
        }
        // the first pass of a prefix run is fed with A's frames: they must be what the prefix
        // loader expects
        if let (Some(a), Some(p)) = (self.input("A"), self.input("prefix")) {
            if a.encoding != p.encoding {
                return Err(format!(
                    "manifest.toml: the prefix input must have input A's encoding ({}), its first pass is fed with A's frames",
                    a.encoding.name()
                ));
            }
        }
        for o in &self.outputs {
            if o.node.is_empty() {
                return Err("manifest.toml: an output needs node".into());
            }
            if !still && matches!(o.kind, FileKind::Image | FileKind::Video | FileKind::Text) {
                return Err(format!(
                    "manifest.toml: {at}kind = \"{}\" is for an input. Save output frames as \"png_sequence\" or \"exr_sequence\".",
                    o.kind.name()
                ));
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for p in &self.params {
            if p.name.trim().is_empty() || !p.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(format!("manifest.toml: {at}param name “{}”: letters, digits and _ only", p.name));
            }
            if !seen.insert(p.name.as_str()) {
                return Err(format!("manifest.toml: {at}two params named “{}”", p.name));
            }
            if p.node.is_empty() || p.field.is_empty() {
                return Err(format!("manifest.toml: {at}param “{}” needs node and field", p.name));
            }
            if p.ty == ParamType::Choice && p.choices.is_empty() {
                return Err(format!("manifest.toml: {at}param “{}” is a choice without choices", p.name));
            }
            if !p.template.is_empty() && p.ty != ParamType::Text {
                return Err(format!("manifest.toml: {at}param “{}”: only a text setting takes a template", p.name));
            }
        }
        for p in &self.params {
            for r in p.template_refs() {
                if r == p.name {
                    return Err(format!(
                        "manifest.toml: {at}param “{}”: its template refers to itself; write {{}} for its own text",
                        p.name
                    ));
                }
                if self.param(&r).is_none() {
                    return Err(format!(
                        "manifest.toml: {at}param “{}”: its template refers to “{r}”, which is not a setting",
                        p.name
                    ));
                }
            }
        }
        let f = &self.frames;
        if f.mode != FrameMode::Server && f.chunk == 0 {
            return Err(format!(
                "manifest.toml: {at}frames.mode = \"{}\" needs frames.chunk (frames per pass)",
                mode_name(f.mode)
            ));
        }
        if f.mode == FrameMode::Overlap && f.overlap >= f.chunk.max(1) {
            return Err(format!("manifest.toml: {at}frames.overlap must be smaller than frames.chunk"));
        }
        if f.mode == FrameMode::Prefix && f.prefix >= f.chunk.max(1) {
            return Err(format!("manifest.toml: {at}frames.prefix must be smaller than frames.chunk"));
        }
        if f.mode == FrameMode::Prefix && !self.inputs.iter().any(|i| i.name == "prefix") {
            return Err(format!("manifest.toml: {at}frames.mode = \"prefix\" needs an input named \"prefix\""));
        }
        if f.mode == FrameMode::Prefix && self.input("A").is_none() {
            return Err(format!("manifest.toml: {at}prefix mode needs input A for the first pass"));
        }
        if f.fit == Fit::Scale && (f.max_width < 2 || f.max_height < 2) {
            return Err(format!("manifest.toml: {at}fit needs a width and height of at least two"));
        }
        if f.multiple == 0 {
            return Err(format!("manifest.toml: {at}frames.multiple must be 1 or more"));
        }
        if !f.fps.is_finite() || f.fps <= 0.0 {
            return Err(format!("manifest.toml: {at}frames.fps must be above 0"));
        }
        for (what, nf) in [("length", &f.length), ("rate", &f.rate)] {
            if nf.as_ref().is_some_and(|nf| nf.node.is_empty() || nf.field.is_empty()) {
                return Err(format!("manifest.toml: {at}frames.{what} needs node and field"));
            }
        }
        // the clip's length follows the node's range: a setting may not write another one there
        if let Some(len) = &f.length {
            if let Some(p) = self.params.iter().find(|p| p.node == len.node && p.field == len.field) {
                return Err(format!(
                    "manifest.toml: {at}param “{}” writes the widget frames.length fills (node {}, field {}): the clip's length follows the node's range",
                    p.name, len.node, len.field
                ));
            }
        }
        Ok(())
    }

    pub fn input(&self, name: &str) -> Option<&Input> {
        self.inputs.iter().find(|i| i.name == name)
    }

    pub fn param(&self, name: &str) -> Option<&Param> {
        self.params.iter().find(|p| p.name == name)
    }

    /// The settings shown on a node: the manifest's that are not hidden, the hidden ones the node
    /// exposed (`extra` by name), then the node's own (`extra` for widgets the manifest does not
    /// declare). The manifest's definition wins over an `extra` of the same name.
    pub fn shown_params<'a>(&'a self, extra: &'a [Param]) -> Vec<&'a Param> {
        let mut v: Vec<&Param> = self
            .params
            .iter()
            .filter(|p| !p.hidden || extra.iter().any(|e| e.name == p.name))
            .collect();
        v.extend(extra.iter().filter(|e| self.param(&e.name).is_none()));
        v
    }

    /// Every setting a run writes into the graph: the manifest's (hidden ones at their value,
    /// which is the default unless exposed) and the node's own.
    pub fn all_params<'a>(&'a self, extra: &'a [Param]) -> Vec<&'a Param> {
        let mut v: Vec<&Param> = self.params.iter().collect();
        v.extend(extra.iter().filter(|e| self.param(&e.name).is_none()));
        v
    }

    /// A graph without a manifest, described from the graph alone: every `Primitive*` node with
    /// a title is a setting (typed from its widget value), the first video / sequence loader is
    /// input A (without one, the first `LoadImage`, as one picture), the first saver is the
    /// output; an LTX latent video's `length` and the "fps" Primitive (or LTXVConditioning's
    /// `frame_rate`) are `frames.length` and `frames.rate`.
    pub fn discover(graph: &Value, name: &str) -> Manifest {
        let mut m = Manifest {
            name: name.to_string(),
            ..Manifest::default()
        };
        let mut ids: Vec<&String> = graph.as_object().map(|o| o.keys().collect()).unwrap_or_default();
        ids.sort_by_key(|k| (k.parse::<u64>().unwrap_or(u64::MAX), (*k).clone()));
        let mut used = std::collections::BTreeSet::new();
        for id in &ids {
            let n = &graph[*id];
            let class = n["class_type"].as_str().unwrap_or_default();
            let title = n["_meta"]["title"].as_str().unwrap_or_default().trim();
            for (field, folder) in MODEL_FIELDS {
                if let Some(file) = n["inputs"][field]
                    .as_str()
                    .filter(|s| s.ends_with(".safetensors") || s.ends_with(".ckpt") || s.ends_with(".gguf"))
                {
                    let key = format!("{folder}/{file}").replace('\\', "/");
                    if !m.server.models.contains(&key) {
                        m.server.models.push(key)
                    }
                }
            }
            // a Primitive node: its title says what it drives
            if class.starts_with("Primitive") && !title.is_empty() {
                let (field, value) = primitive_value(n);
                let Some(value) = value else { continue };
                let mut pname = param_name(title);
                let mut k = 2;
                while !used.insert(pname.clone()) {
                    pname = format!("{}_{k}", param_name(title));
                    k += 1;
                }
                let (ty, default) = match value {
                    Value::Bool(b) => (ParamType::Bool, Default_::Bool(*b)),
                    Value::Number(x) => {
                        let f = x.as_f64().unwrap_or(0.0);
                        let is_seed = title.to_lowercase().contains("seed") || field.contains("seed");
                        let ty = if is_seed {
                            ParamType::Seed
                        } else if x.is_i64() || x.is_u64() || class.contains("Int") {
                            ParamType::Int
                        } else {
                            ParamType::F32
                        };
                        (ty, Default_::Num(f))
                    }
                    Value::String(s) => (ParamType::Text, Default_::Text(s.clone())),
                    _ => continue,
                };
                m.params.push(Param {
                    name: pname,
                    label: title.to_string(),
                    ty,
                    default,
                    node: (*id).clone(),
                    field: field.to_string(),
                    ..Param::default()
                });
                continue;
            }
            if m.inputs.is_empty() {
                if let Some((field, kind)) = loader_field(class) {
                    m.inputs.push(Input {
                        name: "A".into(),
                        node: (*id).clone(),
                        field: field.into(),
                        kind,
                        encoding: if kind == FileKind::ExrSequence {
                            Encoding::Acescg
                        } else {
                            Encoding::Srgb
                        },
                    });
                    continue;
                }
            }
            if m.outputs.is_empty() {
                if let Some((dir_field, kind)) = saver_field(class) {
                    m.outputs.push(Output {
                        node: (*id).clone(),
                        kind,
                        encoding: if kind == FileKind::ExrSequence {
                            Encoding::Acescg
                        } else {
                            Encoding::Srgb
                        },
                        dir_field: dir_field.into(),
                    });
                }
            }
        }
        // an image-to-video graph: no video or sequence loader, its first LoadImage takes the
        // picture (the range's first frame)
        if m.inputs.is_empty() {
            if let Some(id) = ids.iter().find(|id| graph[id.as_str()]["class_type"].as_str() == Some("LoadImage")) {
                m.inputs.push(Input {
                    name: "A".into(),
                    node: (*id).clone(),
                    field: "image".into(),
                    kind: FileKind::Image,
                    encoding: Encoding::Srgb,
                });
            }
        }
        // the clip's length: the `length` widget of the node that makes the latent video (a
        // number typed there, not a link)
        m.frames.length = ids
            .iter()
            .find(|id| {
                let n = &graph[id.as_str()];
                matches!(n["class_type"].as_str(), Some("LTXVImgToVideo" | "EmptyLTXVLatentVideo")) && n["inputs"]["length"].is_number()
            })
            .map(|id| NodeField {
                node: (*id).clone(),
                field: "length".into(),
            });
        // the frame rate: a Primitive titled "fps", else LTXVConditioning's `frame_rate` widget.
        // The graph's value becomes frames.fps, so the graph runs at the rate it was saved with
        let rate = ids.iter().find_map(|id| {
            let n = &graph[id.as_str()];
            let class = n["class_type"].as_str().unwrap_or_default();
            if class.starts_with("Primitive") && n["_meta"]["title"].as_str().is_some_and(|t| t.trim().eq_ignore_ascii_case("fps")) {
                let (field, value) = primitive_value(n);
                return value.and_then(Value::as_f64).map(|v| {
                    (
                        NodeField {
                            node: (*id).clone(),
                            field: field.to_string(),
                        },
                        v,
                    )
                });
            }
            None
        });
        let rate = rate.or_else(|| {
            ids.iter().find_map(|id| {
                let n = &graph[id.as_str()];
                (n["class_type"].as_str() == Some("LTXVConditioning"))
                    .then(|| n["inputs"]["frame_rate"].as_f64())
                    .flatten()
                    .map(|v| {
                        (
                            NodeField {
                                node: (*id).clone(),
                                field: "frame_rate".into(),
                            },
                            v,
                        )
                    })
            })
        });
        if let Some((nf, fps)) = rate {
            if fps > 0.0 {
                m.frames.fps = fps as f32;
            }
            m.frames.rate = Some(nf);
        }
        m
    }

    /// Every widget of every node of a graph (the "Add parameter…" picker): the values the graph
    /// carries, links left out.
    pub fn skeleton(graph: &Value) -> Vec<Widget> {
        let mut ids: Vec<&String> = graph.as_object().map(|o| o.keys().collect()).unwrap_or_default();
        ids.sort_by_key(|k| (k.parse::<u64>().unwrap_or(u64::MAX), (*k).clone()));
        let mut out = Vec::new();
        for id in ids {
            let n = &graph[id];
            let class = n["class_type"].as_str().unwrap_or_default().to_string();
            let title = n["_meta"]["title"].as_str().unwrap_or(&class).to_string();
            let inputs: BTreeMap<String, Value> = n["inputs"]
                .as_object()
                .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            for (field, value) in inputs {
                // a link is ["node id", output index]: not a widget
                if value.is_array() || value.is_object() || value.is_null() {
                    continue;
                }
                let ty = match &value {
                    Value::Bool(_) => ParamType::Bool,
                    Value::Number(x) if x.is_f64() => ParamType::F32,
                    Value::Number(_) if field.contains("seed") => ParamType::Seed,
                    Value::Number(_) => ParamType::Int,
                    _ => ParamType::Text,
                };
                out.push(Widget {
                    node: id.clone(),
                    title: title.clone(),
                    class_type: class.clone(),
                    field,
                    value,
                    ty,
                });
            }
        }
        out
    }
}

fn mode_name(m: FrameMode) -> &'static str {
    match m {
        FrameMode::Server => "server",
        FrameMode::Overlap => "overlap",
        FrameMode::Prefix => "prefix",
    }
}

fn fit_name(f: Fit) -> &'static str {
    match f {
        Fit::None => "none",
        Fit::Scale => "fit",
        Fit::Error => "error",
    }
}

/// A TOML string literal (quoted, escaped).
fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

fn toml_list(v: &[String]) -> String {
    format!("[{}]", v.iter().map(|s| toml_str(s)).collect::<Vec<_>>().join(", "))
}

impl Param {
    /// This setting as a `[[params]]` entry of manifest.toml.
    pub fn to_toml(&self) -> String {
        let mut s = format!("[[params]]\nname = {}\n", toml_str(&self.name));
        if !self.label.is_empty() {
            s += &format!("label = {}\n", toml_str(&self.label));
        }
        s += &format!("type = {}\n", toml_str(self.ty.name()));
        let default = match &self.default {
            Default_::Num(x) => fmt_num(*x),
            Default_::Bool(b) => b.to_string(),
            Default_::Text(t) => toml_str(t),
        };
        s += &format!("default = {default}\n");
        if let Some(x) = self.min {
            s += &format!("min = {}\n", fmt_num(x));
        }
        if let Some(x) = self.max {
            s += &format!("max = {}\n", fmt_num(x));
        }
        if !self.choices.is_empty() {
            s += &format!("choices = {}\n", toml_list(&self.choices));
        }
        s += &format!("node = {}\nfield = {}\n", toml_str(&self.node), toml_str(&self.field));
        if self.hidden {
            s += "hidden = true\n";
        }
        if !self.template.is_empty() {
            s += &format!("template = {}\n", toml_str(&self.template));
        }
        if !self.help.is_empty() {
            s += &format!("help = {}\n", toml_str(&self.help));
        }
        s
    }

    /// The same entry inside a pipeline (`[[pipelines.params]]`).
    fn to_toml_in_pipeline(&self) -> String {
        self.to_toml().replacen("[[params]]", "[[pipelines.params]]", 1)
    }
}

fn server_toml(s: &ServerReq, header: &str) -> String {
    let mut t = String::new();
    if !s.nodes.is_empty() || !s.models.is_empty() || !s.comfyui.is_empty() || !s.packs.is_empty() || !s.lora_folders.is_empty() {
        t += &format!("\n[{header}]\n");
        if !s.comfyui.is_empty() {
            t += &format!("comfyui = {}\n", toml_str(&s.comfyui));
        }
        if !s.packs.is_empty() {
            t += &format!("packs = {}\n", toml_list(&s.packs));
        }
        if !s.nodes.is_empty() {
            t += &format!("nodes = {}\n", toml_list(&s.nodes));
        }
        if !s.models.is_empty() {
            t += &format!("models = {}\n", toml_list(&s.models));
        }
        if !s.lora_folders.is_empty() {
            t += &format!("lora_folders = {}\n", toml_list(&s.lora_folders));
        }
    }
    if !s.alternates.is_empty() {
        t += &format!("\n[{header}.alternates]\n");
        for (k, v) in &s.alternates {
            t += &format!("{} = {}\n", toml_str(k), toml_list(v));
        }
    }
    for (name, map) in [("sources", &s.sources), ("releases", &s.releases)] {
        if !map.is_empty() {
            t += &format!("\n[{header}.{name}]\n");
            for (k, v) in map {
                t += &format!("{} = {}\n", toml_str(k), toml_str(v));
            }
        }
    }
    t
}

fn frames_toml(f: &Frames, header: &str) -> String {
    let mut s = format!(
        "\n[{header}]\nchunk = {}\nmode = {}\noverlap = {}\nprefix = {}\nmultiple = {}\nfit = {}\nmax_width = {}\nmax_height = {}\nfps = {}\n",
        f.chunk,
        toml_str(mode_name(f.mode)),
        f.overlap,
        f.prefix,
        f.multiple,
        toml_str(fit_name(f.fit)),
        f.max_width,
        f.max_height,
        fmt_num(f.fps as f64)
    );
    for (key, nf) in [("length", &f.length), ("rate", &f.rate)] {
        if let Some(nf) = nf {
            s += &format!("{key} = {{ node = {}, field = {} }}\n", toml_str(&nf.node), toml_str(&nf.field));
        }
    }
    s
}

fn inputs_toml(inputs: &[Input], header: &str) -> String {
    let mut s = String::new();
    for i in inputs {
        s += &format!(
            "\n[[{header}]]\nname = {}\nnode = {}\nfield = {}\nkind = {}\nencoding = {}\n",
            toml_str(&i.name),
            toml_str(&i.node),
            toml_str(&i.field),
            toml_str(i.kind.name()),
            toml_str(i.encoding.name())
        );
    }
    s
}

fn outputs_toml(outputs: &[Output], header: &str) -> String {
    let mut s = String::new();
    for o in outputs {
        s += &format!(
            "\n[[{header}]]\nnode = {}\nkind = {}\nencoding = {}\n",
            toml_str(&o.node),
            toml_str(o.kind.name()),
            toml_str(o.encoding.name())
        );
        if !o.dir_field.is_empty() {
            s += &format!("dir_field = {}\n", toml_str(&o.dir_field));
        }
    }
    s
}

impl Manifest {
    /// The whole manifest as manifest.toml text (a folder read from its graph alone gets one when
    /// a setting is added to it). `parse` reads it back to the same manifest. Pipelines are
    /// written after the top-level fields, each with the fields it overrides.
    pub fn to_toml(&self) -> String {
        let mut s = format!("format = {}\nname = {}\n", self.format, toml_str(&self.name));
        if !self.description.is_empty() {
            s += &format!("description = {}\n", toml_str(&self.description));
        }
        if !self.version.is_empty() {
            s += &format!("version = {}\n", toml_str(&self.version));
        }
        s += &format!("workflow = {}\n", toml_str(&self.workflow));
        if !self.default_pipeline.is_empty() {
            s += &format!("default_pipeline = {}\n", toml_str(&self.default_pipeline));
        }
        s += &server_toml(&self.server, "server");
        s += &frames_toml(&self.frames, "frames");
        s += &inputs_toml(&self.inputs, "inputs");
        s += &outputs_toml(&self.outputs, "outputs");
        for p in &self.params {
            s += "\n";
            s += &p.to_toml();
        }
        for p in &self.pipelines {
            s += &format!("\n[[pipelines]]\nname = {}\n", toml_str(&p.name));
            if !p.label.is_empty() {
                s += &format!("label = {}\n", toml_str(&p.label));
            }
            if !p.description.is_empty() {
                s += &format!("description = {}\n", toml_str(&p.description));
            }
            if let Some(w) = &p.workflow {
                s += &format!("workflow = {}\n", toml_str(w));
            }
            if let Some(sv) = &p.server {
                let t = server_toml(sv, "pipelines.server");
                // an empty override still counts: written as an empty table
                s += if t.is_empty() { "\n[pipelines.server]\n" } else { &t };
            }
            if let Some(f) = &p.frames {
                s += &frames_toml(f, "pipelines.frames");
            }
            if let Some(i) = &p.inputs {
                s += &inputs_toml(i, "pipelines.inputs");
            }
            if let Some(o) = &p.outputs {
                s += &outputs_toml(o, "pipelines.outputs");
            }
            if let Some(ps) = &p.params {
                for q in ps {
                    s += "\n";
                    s += &q.to_toml_in_pipeline();
                }
            }
        }
        s
    }

    /// Adds setting `p` to the manifest of folder `dir`, for pipeline `pipeline` (empty: the
    /// manifest's top level): appended to its manifest.toml (comments and layout kept) when the
    /// manifest has no pipelines, else the whole manifest is written again with the setting in
    /// the pipeline's list when that pipeline has its own, in the shared list otherwise. A folder
    /// read from its graph alone gets a whole manifest. The new text is checked, written beside,
    /// then moved into place. Returns the manifest's path.
    pub fn add_param(dir: &Path, current: &Manifest, pipeline: &str, p: &Param) -> Result<PathBuf, String> {
        let seen_by = current.resolved(pipeline);
        if seen_by.param(&p.name).is_some() {
            return Err(format!("the manifest already has a setting named “{}”", p.name));
        }
        let path = dir.join("manifest.toml");
        let text = if path.is_file() && current.pipelines.is_empty() {
            let mut text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            if !text.ends_with('\n') && !text.is_empty() {
                text.push('\n');
            }
            text.push('\n');
            text += &p.to_toml();
            text
        } else {
            let mut m = current.clone();
            let name = m.pipeline_name_for(pipeline);
            match m.pipelines.iter_mut().find(|q| q.name == name).and_then(|q| q.params.as_mut()) {
                Some(list) => list.push(p.clone()),
                None => m.params.push(p.clone()),
            }
            m.to_toml()
        };
        // the text must read back with the new setting in it
        let back = Manifest::parse(&text)?;
        if back.resolved(pipeline).param(&p.name).is_none() {
            return Err("the new setting did not read back from the manifest".into());
        }
        let tmp = dir.join("manifest.toml.new");
        std::fs::write(&tmp, &text).map_err(|e| format!("{}: {e}", tmp.display()))?;

        std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(path)
    }
}

/// A setting for one widget of the graph (the "Add parameter…" picker): a name free among
/// `taken` (the field's name when it is free, else the node's title and the field), a label from
/// the node's title, the type and default the widget's value gives.
pub fn param_from_widget(w: &Widget, taken: &[String]) -> Param {
    let free = |n: &str| !taken.iter().any(|t| t == n);
    let mut name = if w.field == "value" && !w.title.trim().is_empty() {
        param_name(&w.title)
    } else {
        param_name(&w.field)
    };
    if !free(&name) {
        name = param_name(&format!("{} {}", w.title, w.field));
    }
    let base = name.clone();
    let mut k = 2;
    while !free(&name) {
        name = format!("{base}_{k}");
        k += 1;
    }
    let label = if w.field == "value" {
        w.title.clone()
    } else {
        format!("{} {}", w.title, w.field.replace('_', " "))
    };
    let default = match &w.value {
        Value::Bool(b) => Default_::Bool(*b),
        Value::Number(x) => Default_::Num(x.as_f64().unwrap_or(0.0)),
        Value::String(s) => Default_::Text(s.clone()),
        other => Default_::Text(other.to_string()),
    };
    Param {
        name,
        label,
        ty: w.ty,
        default,
        node: w.node.clone(),
        field: w.field.clone(),
        ..Param::default()
    }
}

/// One widget of a graph node.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Widget {
    pub node: String,
    pub title: String,
    pub class_type: String,
    pub field: String,
    pub value: Value,
    /// The setting type it would make.
    pub ty: ParamType,
}

/// The widget of a Primitive node: ComfyUI's primitives keep their value under "value"; the
/// first non-link input otherwise.
fn primitive_value(n: &Value) -> (&str, Option<&Value>) {
    let inputs = n["inputs"].as_object();
    if let Some(v) = inputs.and_then(|o| o.get("value")) {
        return ("value", Some(v));
    }
    let mut keys: Vec<&String> = inputs.map(|o| o.keys().collect()).unwrap_or_default();
    keys.sort();
    for k in keys {
        let v = &n["inputs"][k];
        if !v.is_array() && !v.is_object() && !v.is_null() {
            return (k.as_str(), Some(v));
        }
    }
    ("value", None)
}

/// A setting name from a node title: "Prompt (positive)" → prompt_positive.
pub fn param_name(title: &str) -> String {
    let mut s = String::new();
    let mut last_us = true;
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c.to_ascii_lowercase());
            last_us = false;
        } else if !last_us {
            s.push('_');
            last_us = true;
        }
    }
    let s = s.trim_matches('_').to_string();
    if s.is_empty() || s.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        format!("p_{s}")
    } else {
        s
    }
}

/// Loader nodes a graph without a manifest is read with: (field taking the path, file kind).
fn loader_field(class: &str) -> Option<(&'static str, FileKind)> {
    match class {
        "LoadVideo" => Some(("file", FileKind::Video)),
        "LTXVLoadEXRSequence" => Some(("path", FileKind::ExrSequence)),
        _ => None,
    }
}

/// Saver nodes: (field taking the output folder, file kind).
fn saver_field(class: &str) -> Option<(&'static str, FileKind)> {
    match class {
        "SaveImage" | "SaveImageAdvanced" => Some(("filename_prefix", FileKind::PngSequence)),
        "LTXVHDRDecodePostprocess" => Some(("output_dir", FileKind::ExrSequence)),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// A sample clip workflow.
    pub const README_EXAMPLE: &str = r#"format = 1
name = "LTX Deblur"
description = "Removes defocus blur. LTX 2.5 IC-LoRA Deblur 0.9, trained on SDR video."
version = "1.0"
workflow = "workflow.json"

[server]
nodes = ["LTXICLoRALoaderModelOnly", "LTXAddVideoICLoRAGuide"]
models = ["loras/ltx-2.5-22b-ic-lora-deblur-0.9.safetensors"]

[frames]
chunk = 97
mode = "overlap"
overlap = 8
prefix = 17
multiple = 32
fit = "none"
max_width = 1920
max_height = 1088
fps = 24

[[inputs]]
name = "A"
node = "10"
field = "path"
kind = "exr_sequence"
encoding = "acescg"

[[outputs]]
node = "48"
kind = "exr_sequence"
encoding = "acescg"
dir_field = "output_dir"

[[params]]
name = "prompt"
label = "Prompt"
type = "text"
default = "DEBLUR. A sharp, in-focus video."
node = "7"
field = "value"

[[params]]
name = "strength"
label = "LoRA strength"
type = "f32"
default = 1.0
min = 0.0
max = 1.5
node = "2"
field = "strength_model"

[[params]]
name = "seed"
type = "seed"
default = 42
node = "20"
field = "noise_seed"

[[params]]
name = "tile"
label = "Tile size"
type = "choice"
choices = ["HD", "FullHD"]
default = "HD"
node = "30"
field = "tile_size"
"#;

    /// A graph exported without a manifest: titled primitives, a video loader, a saver.
    pub fn exported_graph() -> Value {
        json!({
            "3": {"class_type": "PrimitiveStringMultiline", "inputs": {"value": "A sharp video."}, "_meta": {"title": "Prompt (positive)"}},
            "4": {"class_type": "PrimitiveFloat", "inputs": {"value": 24.0}, "_meta": {"title": "fps"}},
            "5": {"class_type": "PrimitiveInt", "inputs": {"value": 7, "control_after_generate": "randomize"}, "_meta": {"title": "Seed"}},
            "6": {"class_type": "PrimitiveBoolean", "inputs": {"value": true}, "_meta": {"title": "Use tiles"}},
            "7": {"class_type": "PrimitiveInt", "inputs": {"value": 3}},
            "10": {"class_type": "LoadVideo", "inputs": {"file": "input.mp4"}, "_meta": {"title": "Load Video"}},
            "11": {"class_type": "LoadVideo", "inputs": {"file": "other.mp4"}},
            "20": {"class_type": "UNETLoader", "inputs": {"unet_name": "ltx.safetensors", "weight_dtype": "default"}},
            "30": {"class_type": "KSampler", "inputs": {"model": ["20", 0], "seed": ["5", 0], "steps": 8, "cfg": 1.0, "sampler_name": "euler"}},
            "40": {"class_type": "SaveImage", "inputs": {"images": ["30", 0], "filename_prefix": "ComfyUI"}}
        })
    }

    #[test]
    fn readme_example_parses() {
        let m = Manifest::parse(README_EXAMPLE).unwrap();
        assert_eq!(m.name, "LTX Deblur");
        assert_eq!(m.frames.mode, FrameMode::Overlap);
        assert_eq!((m.frames.chunk, m.frames.overlap, m.frames.prefix, m.frames.multiple), (97, 8, 17, 32));
        assert_eq!(m.frames.fit, Fit::None);
        assert_eq!(m.inputs.len(), 1);
        assert_eq!(m.inputs[0].kind, FileKind::ExrSequence);
        assert_eq!(m.outputs[0].dir_field, "output_dir");
        assert_eq!(m.params.len(), 4);
        let p = m.param("prompt").unwrap();
        assert_eq!((p.ty, p.default_text().as_str()), (ParamType::Text, "DEBLUR. A sharp, in-focus video."));
        let s = m.param("strength").unwrap();
        assert_eq!(
            (s.ty, s.default_number(), s.range(), s.label()),
            (ParamType::F32, 1.0, (0.0, 1.5), "LoRA strength")
        );
        let seed = m.param("seed").unwrap();
        assert_eq!((seed.ty, seed.default_text().as_str(), seed.label()), (ParamType::Seed, "42", "seed"));
        assert!(!ParamType::Seed.is_numeric(), "a seed is a text: every digit of a large one is kept");
        assert_eq!(m.param("tile").unwrap().choices, ["HD", "FullHD"]);
        assert_eq!(m.server.models, ["loras/ltx-2.5-22b-ic-lora-deblur-0.9.safetensors"]);
    }

    #[test]
    fn minimal_manifest_takes_the_defaults() {
        let m = Manifest::parse("format = 1\nname = \"Tiny\"\n").unwrap();
        assert_eq!(m.workflow, "workflow.json");
        assert_eq!(m.frames, Frames::default());
        assert_eq!(m.frames.mode, FrameMode::Server);
        assert!(m.inputs.is_empty() && m.outputs.is_empty() && m.params.is_empty());
        // a missing format is this version's; another version is refused, with the reason
        assert_eq!(Manifest::parse("name = \"x\"").unwrap().format, FORMAT);
        // graph files stay inside the folder
        for bad in [
            "../x.json",
            "/etc/x.json",
            "C:/x.json",
            "C:x.json",
            "sub/../../x.json",
            "\\\\server\\share\\x.json",
        ] {
            let top = format!("name = \"x\"\nworkflow = {bad:?}\n");
            assert!(Manifest::parse(&top).unwrap_err().contains("leaves the workflow's folder"), "{bad}");
            let piped = format!("name = \"x\"\nworkflow = \"a.json\"\n[[pipelines]]\nname = \"p\"\nworkflow = {bad:?}\n");
            assert!(Manifest::parse(&piped).unwrap_err().contains("leaves the workflow's folder"), "{bad}");
        }
        for good in ["graphs/a.json", "./a.json", "graphs//a.json", "graphs\\a.json"] {
            assert!(Manifest::parse(&format!("name = \"x\"\nworkflow = {good:?}\n")).is_ok(), "{good}");
        }
        assert!(Manifest::parse("format = 2\nname = \"x\"").unwrap_err().contains("format = 1"));
        assert!(Manifest::parse("format = 1\n").unwrap_err().contains("name"));
        assert!(
            Manifest::parse("format = 1\nname = \"x\"\n[[inputs]]\nname = \"C\"\nnode = \"1\"\nfield = \"f\"")
                .unwrap_err()
                .contains("A, B, mask, prefix")
        );
        assert!(
            Manifest::parse("format = 1\nname = \"x\"\n[frames]\nmode = \"prefix\"\nchunk = 33\nprefix = 9")
                .unwrap_err()
                .contains("input named \"prefix\"")
        );
        let two = |enc: &str| {
            format!("format = 1\nname = \"x\"\n[[inputs]]\nname = \"A\"\nnode = \"1\"\nfield = \"f\"\nencoding = \"srgb\"\n[[inputs]]\nname = \"prefix\"\nnode = \"2\"\nfield = \"f\"\nencoding = \"{enc}\"\n")
        };
        assert!(Manifest::parse(&two("acescg")).unwrap_err().contains("input A's encoding (srgb)"));
        assert!(Manifest::parse(&two("srgb")).is_ok());
        // a matte is what comes back, never what goes
        assert!(
            Manifest::parse(&two("srgb").replace("encoding = \"srgb\"\n[[inputs]]", "encoding = \"matte\"\n[[inputs]]"))
                .unwrap_err()
                .contains("encoding of an output")
        );
        assert!(
            Manifest::parse("format = 1\nname = \"x\"\n[frames]\nmode = \"overlap\"\nchunk = 9\noverlap = 9")
                .unwrap_err()
                .contains("overlap")
        );
        assert!(
            Manifest::parse("format = 1\nname = \"x\"\n[[params]]\nname = \"t\"\ntype = \"choice\"\nnode = \"1\"\nfield = \"f\"")
                .unwrap_err()
                .contains("choice")
        );
        assert!(
            Manifest::parse("format = 1\nname = \"x\"\n[[params]]\nname = \"bad name\"\nnode = \"1\"\nfield = \"f\"")
                .unwrap_err()
                .contains("letters")
        );
        assert!(Manifest::parse("format = 1\nname = \"x\"\n[frames]\nmode = \"sideways\"").is_err());
    }

    #[test]
    fn discovery_reads_an_exported_graph() {
        let m = Manifest::discover(&exported_graph(), "ltx_thing");
        assert_eq!(m.name, "ltx_thing");
        let names: Vec<&str> = m.params.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            ["prompt_positive", "fps", "seed", "use_tiles"],
            "titled primitives only, in node order"
        );
        let p = m.param("prompt_positive").unwrap();
        assert_eq!(
            (p.ty, p.label(), p.node.as_str(), p.field.as_str()),
            (ParamType::Text, "Prompt (positive)", "3", "value")
        );
        assert_eq!(m.param("fps").unwrap().ty, ParamType::F32);
        assert_eq!(m.param("seed").unwrap().ty, ParamType::Seed);
        assert_eq!(
            (m.param("use_tiles").unwrap().ty, m.param("use_tiles").unwrap().default_number()),
            (ParamType::Bool, 1.0)
        );
        assert_eq!(m.inputs.len(), 1, "the first loader only");
        assert_eq!(m.server.models, ["diffusion_models/ltx.safetensors"]);
        assert_eq!(
            (
                m.inputs[0].name.as_str(),
                m.inputs[0].node.as_str(),
                m.inputs[0].field.as_str(),
                m.inputs[0].kind,
                m.inputs[0].encoding
            ),
            ("A", "10", "file", FileKind::Video, Encoding::Srgb)
        );
        assert_eq!(
            (m.outputs[0].node.as_str(), m.outputs[0].kind, m.outputs[0].dir_field.as_str()),
            ("40", FileKind::PngSequence, "filename_prefix")
        );
        m.check().unwrap();
        // every widget, links left out
        let sk = Manifest::skeleton(&exported_graph());
        assert!(sk.iter().any(|w| w.node == "30" && w.field == "steps" && w.ty == ParamType::Int));
        assert!(sk.iter().any(|w| w.node == "30" && w.field == "cfg" && w.ty == ParamType::F32));
        assert!(!sk.iter().any(|w| w.node == "30" && w.field == "model"), "a link is not a widget");
        assert!(sk.iter().any(|w| w.node == "20" && w.field == "unet_name" && w.title == "UNETLoader"));
        assert_eq!(param_name("Prompt (positive)"), "prompt_positive");
        assert_eq!(param_name("2nd pass"), "p_2nd_pass");
    }

    /// The README's manifest written back reads the same; a setting added to a manifest keeps its
    /// text and comments; a folder without a manifest gets a whole one; a taken name is refused.
    #[test]
    fn manifest_writes_and_adds_params() {
        let m = Manifest::parse(README_EXAMPLE).unwrap();
        let back = Manifest::parse(&m.to_toml()).unwrap();
        assert_eq!(back, m, "{}", m.to_toml());
        // the picker's guess for a widget
        let sk = Manifest::skeleton(&exported_graph());
        let steps = sk.iter().find(|w| w.node == "30" && w.field == "steps").unwrap();
        let taken: Vec<String> = m.params.iter().map(|p| p.name.clone()).collect();
        let p = param_from_widget(steps, &taken);
        assert_eq!(
            (
                p.name.as_str(),
                p.label.as_str(),
                p.ty,
                p.default_number(),
                p.node.as_str(),
                p.field.as_str()
            ),
            ("steps", "KSampler steps", ParamType::Int, 8.0, "30", "steps")
        );
        let prompt = sk.iter().find(|w| w.node == "3").unwrap();
        let p2 = param_from_widget(prompt, &taken);
        assert_eq!(
            (p2.name.as_str(), p2.label.as_str(), p2.ty),
            ("prompt_positive", "Prompt (positive)", ParamType::Text),
            "a Primitive's “value” takes the title"
        );
        let p3 = param_from_widget(
            sk.iter().find(|w| w.node == "30" && w.field == "cfg").unwrap(),
            &["cfg".to_string(), "ksampler_cfg".to_string()],
        );
        assert_eq!(p3.name, "ksampler_cfg_2");
        let d = std::env::temp_dir().join(format!("gear_manifest_add_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // appended to an existing manifest, whose text stays
        let with_comment = format!("# kept comment\n{README_EXAMPLE}");
        std::fs::write(d.join("manifest.toml"), &with_comment).unwrap();
        let path = Manifest::add_param(&d, &m, "", &p).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# kept comment\n"), "{text}");
        let m2 = Manifest::parse(&text).unwrap();
        assert_eq!(m2.params.len(), 5);
        assert_eq!(m2.param("steps").unwrap().default_number(), 8.0);
        assert!(!d.join("manifest.toml.new").exists());
        assert!(Manifest::add_param(&d, &m2, "", &p).unwrap_err().contains("already has"));
        // a folder read from its graph alone: a whole manifest is written
        let d2 = d.join("discovered");
        std::fs::create_dir_all(&d2).unwrap();
        let disc = Manifest::discover(&exported_graph(), "discovered");
        let path2 = Manifest::add_param(&d2, &disc, "", &p).unwrap();
        let m3 = Manifest::parse(&std::fs::read_to_string(&path2).unwrap()).unwrap();
        assert_eq!(m3.name, "discovered");
        assert_eq!(m3.inputs[0].node, "10");
        assert_eq!(m3.params.len(), disc.params.len() + 1);
        assert_eq!(m3.params.last().unwrap().name, "steps");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A manifest with two pipelines: the shared fields, each pipeline's overrides, the default,
    /// the resolved views, the TOML round trip, and a setting added to one pipeline.
    pub const PIPELINES_EXAMPLE: &str = r#"format = 1
name = "Deblur"
description = "Restores sharpness."
version = "2.0"
workflow = "workflow_hdr.json"
default_pipeline = "hdr"

[server]
comfyui = "0.42.5"
packs = ["ComfyUI-LTXVideo 220e1d4"]
models = ["loras/ltx-2.5-22b-ic-lora-deblur-0.9.safetensors"]

[server.sources]
"loras/ltx-2.5-22b-ic-lora-deblur-0.9.safetensors" = "https://huggingface.co/Lightricks/LTX-2.5-22b-IC-LoRA-Deblur/resolve/main/ltx-2.5-22b-ic-lora-deblur-0.9.safetensors"

[frames]
chunk = 97
mode = "overlap"
overlap = 8

[[outputs]]
node = "save"
kind = "exr_sequence"
encoding = "acescg"
dir_field = "output_dir"

[[params]]
name = "scene"
label = "Scene"
type = "text"
default = "the scene"
help = "What the shot shows, in a few words."
node = "positive"
field = "text"
template = "Reference shows {}, out of focus. Edited shows the same scene in focus. DEBLUR {}."

[[params]]
name = "strength"
label = "LoRA strength"
type = "f32"
default = 1.0
min = 0.0
max = 1.5
node = "lora"
field = "strength_model"
hidden = true

[[params]]
name = "seed"
type = "seed"
default = 42
node = "noise"
field = "noise_seed"

[[pipelines]]
name = "hdr"
label = "HDR (ACEScct)"
description = "The linear plate as ACEScct log frames; highlights kept."

[[pipelines.inputs]]
name = "A"
node = "exr"
field = "path"
kind = "exr_sequence"
encoding = "acescg"

[[pipelines]]
name = "sdr"
label = "SDR (sRGB)"
description = "The plate as an sRGB display image; above white is clipped."
workflow = "workflow_sdr.json"

[[pipelines.inputs]]
name = "A"
node = "video"
field = "file"
kind = "video"
encoding = "srgb"

[[pipelines.outputs]]
node = "save"
kind = "png_sequence"
encoding = "srgb"
dir_field = "filename_prefix"

[[pipelines.params]]
name = "scene"
type = "text"
default = "the scene"
node = "positive"
field = "text"
template = "DEBLUR {}."

[[pipelines.params]]
name = "seed"
type = "seed"
default = 7
node = "noise"
field = "noise_seed"
"#;

    #[test]
    fn pipelines_resolve_and_round_trip() {
        let m = Manifest::parse(PIPELINES_EXAMPLE).unwrap();
        assert_eq!(
            m.pipeline_list().iter().map(|(n, l, _)| (n.as_str(), l.as_str())).collect::<Vec<_>>(),
            [("hdr", "HDR (ACEScct)"), ("sdr", "SDR (sRGB)")]
        );
        assert_eq!(m.default_pipeline_name(), "hdr");
        assert_eq!(m.pipeline_name_for("sdr"), "sdr");
        assert_eq!(m.pipeline_name_for("nope"), "hdr", "an unknown choice: the default");
        assert_eq!(m.graph_files(), ["workflow_hdr.json", "workflow_sdr.json"]);
        let hdr = m.resolved("");
        assert_eq!((hdr.pipeline.as_str(), hdr.workflow.as_str()), ("hdr", "workflow_hdr.json"));
        assert_eq!(hdr.inputs[0].node, "exr");
        assert_eq!(hdr.outputs[0].kind, FileKind::ExrSequence, "the shared output");
        assert_eq!(
            hdr.params.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["scene", "strength", "seed"],
            "the shared settings"
        );
        assert_eq!((hdr.frames.mode, hdr.frames.chunk), (FrameMode::Overlap, 97));
        let sdr = m.resolved("sdr");
        assert_eq!((sdr.pipeline.as_str(), sdr.workflow.as_str()), ("sdr", "workflow_sdr.json"));
        assert_eq!((sdr.inputs[0].node.as_str(), sdr.inputs[0].kind), ("video", FileKind::Video));
        assert_eq!(sdr.outputs[0].kind, FileKind::PngSequence, "overridden");
        assert_eq!(
            sdr.params.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["scene", "seed"],
            "its own settings"
        );
        assert_eq!(sdr.param("seed").unwrap().default_number(), 7.0);
        assert_eq!(sdr.frames.chunk, 97, "frames shared");
        // the round trip through TOML
        let back = Manifest::parse(&m.to_toml()).unwrap();
        assert_eq!(back, m, "{}", m.to_toml());
        // what the server needs: version, packs, where to get a model (by its folder path or its
        // file name alone, as a loader combo writes it)
        assert_eq!((hdr.server.comfyui.as_str(), hdr.server.packs.len()), ("0.42.5", 1));
        let url = "https://huggingface.co/Lightricks/LTX-2.5-22b-IC-LoRA-Deblur/resolve/main/ltx-2.5-22b-ic-lora-deblur-0.9.safetensors";
        assert_eq!(hdr.server.source_of("loras/ltx-2.5-22b-ic-lora-deblur-0.9.safetensors"), Some(url));
        assert_eq!(hdr.server.source_of("ltx-2.5-22b-ic-lora-deblur-0.9.safetensors"), Some(url));
        assert_eq!(hdr.server.source_of("other.safetensors"), None);
        // hidden settings and the node's own
        let shown: Vec<&str> = hdr.shown_params(&[]).iter().map(|p| p.name.as_str()).collect();
        assert_eq!(shown, ["scene", "seed"], "the hidden strength is not shown");
        let exposed = vec![hdr.param("strength").unwrap().clone()];
        let shown: Vec<&str> = hdr.shown_params(&exposed).iter().map(|p| p.name.as_str()).collect();
        assert_eq!(shown, ["scene", "strength", "seed"], "exposed on the node: shown in the manifest's order");
        let own = vec![Param {
            name: "cfg".into(),
            node: "guider".into(),
            field: "cfg".into(),
            ..Param::default()
        }];
        assert_eq!(
            hdr.shown_params(&own).iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["scene", "seed", "cfg"]
        );
        assert_eq!(hdr.all_params(&own).len(), 4);
        // errors
        assert!(
            Manifest::parse(&PIPELINES_EXAMPLE.replace("default_pipeline = \"hdr\"", "default_pipeline = \"x\""))
                .unwrap_err()
                .contains("default_pipeline")
        );
        assert!(Manifest::parse(&PIPELINES_EXAMPLE.replace("name = \"sdr\"", "name = \"hdr\""))
            .unwrap_err()
            .contains("two pipelines"));
        let e = Manifest::parse(&PIPELINES_EXAMPLE.replace(
            "kind = \"video\"",
            "kind = \"video\"\n[[pipelines.params]]\nname = \"bad name\"\nnode = \"n\"\nfield = \"f\"",
        ))
        .unwrap_err();
        assert!(e.contains("pipeline “sdr”") && e.contains("letters"), "{e}");
    }

    /// A text setting's template: its own text at `{}`, other settings at `{name}`, the rest as
    /// written; a template on a number, or naming an unknown setting, is refused.
    #[test]
    fn templates_expand() {
        let m = Manifest::parse(PIPELINES_EXAMPLE).unwrap().resolved("hdr");
        let scene = m.param("scene").unwrap();
        let none = |_: &str| None;
        assert_eq!(
            scene.expand("a red car", &none),
            "Reference shows a red car, out of focus. Edited shows the same scene in focus. DEBLUR a red car."
        );
        assert_eq!(m.param("seed").unwrap().expand("x", &none), "x", "no template: the text itself");
        let p = Param {
            template: "COLORIZE {colours} of {}; {unknown} stays, {bad key} too, {}".into(),
            ..Param::default()
        };
        let other = |n: &str| (n == "colours").then(|| "warm tones".to_string());
        assert_eq!(
            p.expand("the scene", &other),
            "COLORIZE warm tones of the scene; {unknown} stays, {bad key} too, the scene"
        );
        assert_eq!(p.template_refs(), ["colours", "unknown"]);
        assert_eq!(
            Param {
                template: "open {".into(),
                ..Param::default()
            }
            .expand("x", &none),
            "open {"
        );
        let bad = PIPELINES_EXAMPLE.replace("hidden = true", "template = \"{}\"");
        assert!(Manifest::parse(&bad).unwrap_err().contains("only a text setting takes a template"));
        let bad = PIPELINES_EXAMPLE.replacen("DEBLUR {}.", "DEBLUR {} {colours}.", 1);
        assert!(Manifest::parse(&bad).unwrap_err().contains("“colours”, which is not a setting"));
        let bad = PIPELINES_EXAMPLE.replacen("DEBLUR {}.", "DEBLUR {scene}.", 1);
        assert!(Manifest::parse(&bad).unwrap_err().contains("refers to itself"));
        // the written form keeps hidden, template and help
        let t = scene.to_toml();
        assert!(
            t.contains("template = \"Reference shows {}") && t.contains("help = \"What the shot shows"),
            "{t}"
        );
        assert!(m.param("strength").unwrap().to_toml().contains("hidden = true"));
    }

    /// A setting added to a manifest with pipelines lands in the pipeline's own list when it has
    /// one, in the shared list otherwise; the file is written whole.
    #[test]
    fn add_param_with_pipelines() {
        let d = std::env::temp_dir().join(format!("gear_manifest_pipe_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("manifest.toml"), PIPELINES_EXAMPLE).unwrap();
        let m = Manifest::parse(PIPELINES_EXAMPLE).unwrap();
        let cfg = Param {
            name: "cfg".into(),
            label: "Guidance".into(),
            ty: ParamType::F32,
            default: Default_::Num(1.0),
            node: "guider".into(),
            field: "cfg".into(),
            ..Param::default()
        };
        Manifest::add_param(&d, &m, "sdr", &cfg).unwrap();
        let m2 = Manifest::parse(&std::fs::read_to_string(d.join("manifest.toml")).unwrap()).unwrap();
        assert!(m2.resolved("sdr").param("cfg").is_some(), "in the sdr pipeline's list");
        assert!(m2.resolved("hdr").param("cfg").is_none(), "not in the shared list");
        assert!(Manifest::add_param(&d, &m2, "sdr", &cfg).unwrap_err().contains("already has"));
        Manifest::add_param(&d, &m2, "hdr", &cfg).unwrap();
        let m3 = Manifest::parse(&std::fs::read_to_string(d.join("manifest.toml")).unwrap()).unwrap();
        assert!(m3.params.iter().any(|p| p.name == "cfg"), "hdr has no list of its own: the shared list");
        assert_eq!(
            m3.resolved("sdr").params.iter().filter(|p| p.name == "cfg").count(),
            1,
            "sdr keeps its own"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An LTX image-to-video graph exported without a manifest: LoadImage → LTXVImgToVideo
    /// (its `length`) → decode → save, the rate in LTXVConditioning.
    pub fn image_to_video_graph() -> Value {
        json!({
            "1": {"class_type": "LoadImage", "inputs": {"image": "example.png"}},
            "2": {"class_type": "LTXVImgToVideo", "inputs": {"image": ["1", 0], "vae": ["9", 0], "width": 768, "height": 512, "length": 97, "batch_size": 1}},
            "3": {"class_type": "LTXVConditioning", "inputs": {"positive": ["2", 0], "negative": ["2", 1], "frame_rate": 25.0}},
            "4": {"class_type": "VAEDecode", "inputs": {"samples": ["2", 2], "vae": ["9", 0]}},
            "5": {"class_type": "SaveImage", "inputs": {"images": ["4", 0], "filename_prefix": "ComfyUI"}},
            "9": {"class_type": "VAELoader", "inputs": {"vae_name": "ltx.safetensors"}}
        })
    }

    /// Without a video or sequence loader, the LoadImage is input A as one picture; the latent
    /// video's `length` and LTXVConditioning's `frame_rate` are bound, the graph's rate kept.
    #[test]
    fn discovery_reads_an_image_to_video_graph() {
        let m = Manifest::discover(&image_to_video_graph(), "i2v");
        assert_eq!(m.inputs.len(), 1);
        let a = &m.inputs[0];
        assert_eq!(
            (a.name.as_str(), a.node.as_str(), a.field.as_str(), a.kind, a.encoding),
            ("A", "1", "image", FileKind::Image, Encoding::Srgb)
        );
        assert_eq!(
            m.frames.length,
            Some(NodeField {
                node: "2".into(),
                field: "length".into()
            })
        );
        assert_eq!(
            m.frames.rate,
            Some(NodeField {
                node: "3".into(),
                field: "frame_rate".into()
            })
        );
        assert_eq!((m.frames.fps, m.frames.mode), (25.0, FrameMode::Server), "the graph's own rate");
        assert_eq!((m.outputs[0].node.as_str(), m.outputs[0].kind), ("5", FileKind::PngSequence));
        m.check().unwrap();
        // written as manifest.toml and read back the same
        let back = Manifest::parse(&m.to_toml()).unwrap();
        assert_eq!(back, m, "{}", m.to_toml());
        // a "fps" Primitive is the rate before LTXVConditioning's widget; a video loader stays input A
        let mut g = image_to_video_graph();
        g["7"] = json!({"class_type": "PrimitiveFloat", "inputs": {"value": 24.0}, "_meta": {"title": "FPS"}});
        g["8"] = json!({"class_type": "LoadVideo", "inputs": {"file": "in.mp4"}});
        let m = Manifest::discover(&g, "i2v");
        assert_eq!(
            m.frames.rate,
            Some(NodeField {
                node: "7".into(),
                field: "value".into()
            })
        );
        assert_eq!(
            (m.inputs[0].node.as_str(), m.inputs[0].kind),
            ("8", FileKind::Video),
            "a video loader comes first"
        );
        // a length fed by a link is left alone; an EmptyLTXVLatentVideo's widget is taken
        let mut g = image_to_video_graph();
        g["2"]["inputs"]["length"] = json!(["7", 0]);
        assert_eq!(Manifest::discover(&g, "i2v").frames.length, None);
        g["6"] = json!({"class_type": "EmptyLTXVLatentVideo", "inputs": {"width": 768, "height": 512, "length": 49, "batch_size": 1}});
        assert_eq!(
            Manifest::discover(&g, "i2v").frames.length,
            Some(NodeField {
                node: "6".into(),
                field: "length".into()
            })
        );
        // the exported graph of the other test: no latent video, its "fps" Primitive bound
        let m = Manifest::discover(&exported_graph(), "x");
        assert_eq!(
            (m.frames.length.clone(), m.frames.rate.clone().map(|r| r.node)),
            (None, Some("4".to_string()))
        );
    }

    /// An image input: one picture, so one pass ("server"), never the prefix; never an output;
    /// frames.length and frames.rate read, written back, and checked.
    #[test]
    fn image_inputs_and_frame_widgets_are_checked() {
        let base = "format = 1\nname = \"x\"\n[frames]\nfps = 25\nlength = { node = \"2\", field = \"length\" }\nrate = { node = \"3\", field = \"frame_rate\" }\n[[inputs]]\nname = \"A\"\nnode = \"1\"\nfield = \"image\"\nkind = \"image\"\nencoding = \"srgb\"\n";
        let m = Manifest::parse(base).unwrap();
        assert_eq!(m.inputs[0].kind, FileKind::Image);
        assert_eq!(
            m.frames.length,
            Some(NodeField {
                node: "2".into(),
                field: "length".into()
            })
        );
        assert_eq!(m.frames.rate.as_ref().map(|r| r.field.as_str()), Some("frame_rate"));
        assert_eq!(Manifest::parse(&m.to_toml()).unwrap(), m, "{}", m.to_toml());
        let e = Manifest::parse(&base.replace("fps = 25\n", "fps = 25\nmode = \"overlap\"\nchunk = 33\n")).unwrap_err();
        assert!(e.contains("an image input sends one picture: frames.mode must be \"server\""), "{e}");
        let e = Manifest::parse(&format!(
            "{base}[[inputs]]\nname = \"prefix\"\nnode = \"4\"\nfield = \"image\"\nkind = \"image\"\nencoding = \"srgb\"\n"
        ))
        .unwrap_err();
        assert!(e.contains("the prefix input cannot be an image"), "{e}");
        let e = Manifest::parse(&format!("{base}[[outputs]]\nnode = \"5\"\nkind = \"image\"\n")).unwrap_err();
        assert!(e.contains("kind = \"image\" is for an input"), "{e}");
        let e = Manifest::parse(&base.replace("field = \"length\"", "field = \"\"")).unwrap_err();
        assert!(e.contains("frames.length needs node and field"), "{e}");
        let e = Manifest::parse(&format!(
            "{base}[[params]]\nname = \"frames\"\ntype = \"int\"\nnode = \"2\"\nfield = \"length\"\n"
        ))
        .unwrap_err();
        assert!(e.contains("param “frames” writes the widget frames.length fills"), "{e}");
        // an image for B or mask too
        let b = base.to_string() + "[[inputs]]\nname = \"B\"\nnode = \"4\"\nfield = \"image\"\nkind = \"image\"\n";
        assert!(Manifest::parse(&b).is_ok());
    }
}
