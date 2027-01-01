//! What a running server (the user's own, or the studio's) still lacks for each workflow: the
//! node packs, from `/object_info`; the model files, from the live `/models/<folder>` lists.
//! Three requests, nothing run on the server.

use super::spec;
use crate::comfy::Client;
use crate::workflow::{library::Library, manifest::Manifest};
use std::collections::{BTreeMap, BTreeSet};

/// One workflow pipeline against the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowReadiness {
    /// The folder id.
    pub id: String,
    pub name: String,
    /// The pipeline's name (empty for a workflow without pipelines).
    pub pipeline: String,
    /// class_types the graph needs that the server does not have.
    pub missing_nodes: Vec<String>,
    /// `<folder>/<file>` the graph loads that the server's model folders do not hold.
    pub missing_models: Vec<String>,
}

impl WorkflowReadiness {
    pub fn ready(&self) -> bool {
        self.missing_nodes.is_empty() && self.missing_models.is_empty()
    }
}

/// The server and what it lacks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Readiness {
    /// ComfyUI's version.
    pub version: String,
    /// The first device's name ("NVIDIA RTX 6000…", "cpu").
    pub device: String,
    pub vram_bytes: Option<u64>,
    /// Node packs with none of their classes on the server.
    pub packs_missing: Vec<String>,
    /// Every workflow of the catalogue, one entry per pipeline.
    pub workflows: Vec<WorkflowReadiness>,
}

/// Is `<folder>/<file>` in the server's live lists? By the full relative path first (a file in
/// a subfolder), then by the file name alone.
fn has_model(models: &BTreeMap<String, Vec<String>>, key: &str) -> bool {
    let k = key.replace('\\', "/");
    let Some((folder, file)) = k.split_once('/') else { return false };
    let Some(files) = models.get(folder) else { return false };
    let name = file.rsplit('/').next().unwrap_or(file);
    files.iter().any(|f| f == file || f.rsplit('/').next() == Some(name))
}

/// Asks the server at `url` and checks every workflow of the library against it.
pub fn readiness(url: &str, lib: &mut Library) -> Result<Readiness, String> {
    let c = Client::new(url)?;
    let stats = c.check()?;
    let info = c.object_info_all()?;
    let classes: BTreeSet<String> = info.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    let models = c.models();
    let version = stats["system"]["comfyui_version"].as_str().unwrap_or("unknown").to_string();
    let dev = &stats["devices"][0];
    let device = dev["name"].as_str().or_else(|| dev["type"].as_str()).unwrap_or("unknown").to_string();
    let vram_bytes = dev["vram_total"].as_u64().filter(|v| *v > 0);
    let missing: Vec<&spec::Pack> = spec::PACKS
        .iter()
        .filter(|p| {
            let prefixes = spec::pack_class_prefixes(p);
            !prefixes.is_empty() && !classes.iter().any(|c| prefixes.iter().any(|x| c.starts_with(x)))
        })
        .collect();
    let packs_missing = missing.iter().map(|p| p.name.to_string()).collect();
    let missing_models = |m: &Manifest| {
        let installed = |key: &str| {
            if m.is_still() {
                key.split_once('/')
                    .is_some_and(|(folder, name)| models.get(folder).is_some_and(|files| files.iter().any(|f| f == name)))
            } else {
                has_model(&models, key)
            }
        };
        m.server
            .models
            .iter()
            .filter(|k| !installed(k) && !m.server.alternates.get(*k).is_some_and(|alts| alts.iter().any(|a| installed(a))))
            .cloned()
            .collect()
    };
    let mut workflows = Vec::new();
    for w in lib.list() {
        for (pname, _, _) in w.pipelines() {
            let m = w.file_manifest.resolved(&pname);
            let needed: BTreeSet<String> = if m.server.nodes.is_empty() {
                w.graphs
                    .get(&m.workflow)
                    .and_then(|(g, _)| g.as_object())
                    .map(|o| o.values().filter_map(|n| n["class_type"].as_str()).map(str::to_string).collect())
                    .unwrap_or_default()
            } else {
                m.server.nodes.iter().cloned().collect()
            };
            let missing_nodes = needed.into_iter().filter(|n| !classes.contains(n)).collect();
            workflows.push(WorkflowReadiness {
                id: w.id.clone(),
                name: w.name.clone(),
                pipeline: pname,
                missing_nodes,
                missing_models: missing_models(&m),
            });
        }
    }
    for (id, name, m) in crate::shot::builtins() {
        workflows.push(WorkflowReadiness {
            id: id.into(),
            name: name.into(),
            pipeline: String::new(),
            missing_models: missing_models(&m),
            missing_nodes: m.server.nodes.into_iter().filter(|n| !classes.contains(n)).collect(),
        });
    }
    Ok(Readiness {
        version,
        device,
        vram_bytes,
        packs_missing,
        workflows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comfy::fake::{FakeServer, Spec};
    use serde_json::json;
    use std::path::{Path, PathBuf};

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gear_comfyui_check_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn folder(root: &Path, id: &str, manifest: &str) {
        let d = root.join(id);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("manifest.toml"), manifest).unwrap();
        std::fs::write(
            d.join("workflow.json"),
            r#"{"1": {"class_type": "UNETLoader", "inputs": {}}, "2": {"class_type": "LTXVLoadEXRSequence", "inputs": {}}, "3": {"class_type": "LTXVTiledFusionSampler", "inputs": {}}}"#,
        )
        .unwrap();
    }

    const MANIFEST: &str = r#"format = 1
name = "Deblur"
[server]
nodes = ["UNETLoader", "LTXVLoadEXRSequence", "LTXVTiledFusionSampler"]
models = ["loras/a.safetensors", "loras/b.safetensors", "diffusion_models/sub/ltx.safetensors"]
"#;

    const NO_NODES: &str = r#"format = 1
name = "Plain"
[server]
models = ["vae/v.safetensors"]
"#;

    #[test]
    fn missing_nodes_and_models_are_reported() {
        let root = temp("ready");
        folder(&root, "ltx_deblur", MANIFEST);
        folder(&root, "plain", NO_NODES);
        let mut spec = Spec::new(
            json!({"UNETLoader": {"input": {}}, "LTXVLoadEXRSequence": {"input": {}}, "VAELoader": {"input": {}}}),
            "1",
            "x",
            "2",
            "y",
        );
        spec.models.insert("loras".into(), vec!["a.safetensors".into()]);
        spec.models.insert("diffusion_models".into(), vec!["sub\\ltx.safetensors".into()]);
        spec.models
            .insert("vae".into(), vec!["v.safetensors".into(), "ltx-2.5-video-vae-bf16.safetensors".into()]);
        let srv = FakeServer::start(spec);
        let mut lib = Library::new(vec![root.clone()], root.join("user"), Vec::new());
        let r = readiness(&srv.url, &mut lib).unwrap();
        assert_eq!(r.version, "fake");
        assert_eq!(r.device, "unknown");
        assert_eq!(r.vram_bytes, None);
        assert!(r.packs_missing.is_empty(), "an LTX class is there: {:?}", r.packs_missing);
        assert_eq!(r.workflows.len(), 4);
        assert_eq!(r.workflows[2].id, "matte");
        let video = format!("vae/{}", crate::shot::VIDEO_VAE);
        for w in &r.workflows[2..] {
            assert!(!w.missing_models.contains(&video));
        }
        assert!(r.workflows[3].missing_nodes.contains(&"ImageToMask".to_string()));
        assert!(!r.workflows[3].missing_nodes.contains(&"LTXVLoadEXRSequence".to_string()));
        let d = r.workflows.iter().find(|w| w.id == "ltx_deblur").unwrap();
        assert_eq!(d.missing_nodes, ["LTXVTiledFusionSampler"]);
        assert_eq!(d.missing_models, ["loras/b.safetensors"]);
        assert!(!d.ready());
        let p = r.workflows.iter().find(|w| w.id == "plain").unwrap();
        assert_eq!(p.missing_nodes, ["LTXVTiledFusionSampler"], "without [server] nodes, the graph's classes");
        assert!(p.missing_models.is_empty());
        // a server without any LTX class lacks the pack
        let srv2 = FakeServer::start(Spec::new(json!({"UNETLoader": {}}), "1", "x", "2", "y"));
        let r = readiness(&srv2.url, &mut lib).unwrap();
        assert_eq!(r.packs_missing, ["ComfyUI-LTXVideo"]);
        for w in &r.workflows[2..] {
            assert!(w.missing_nodes.contains(&"LTXVLoadEXRSequence".to_string()));
            assert!(w.missing_models.contains(&video));
        }
        assert_eq!(r.workflows[0].missing_models.len(), 3);
        assert!(readiness("http://127.0.0.1:9", &mut lib).unwrap_err().contains("unreachable"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
