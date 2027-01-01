//! The model files the workflows need: the catalogue (every file named by a shipped, studio or
//! user workflow's pipelines, with where it comes from), where a file is on this machine, what
//! Hugging Face says about it, and its download into the models root.

use super::{download, hf, Cancel, Sink};
use crate::workflow::library::Library;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One model file of the catalogue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelFile {
    /// ComfyUI's folder ("loras", "diffusion_models"…).
    pub folder: String,
    /// The file name (may hold a subfolder).
    pub file: String,
    /// Where it comes from; empty when no manifest says.
    pub url: String,
    pub size: Option<u64>,
    /// `owner/name` on huggingface.co, when the URL is there.
    pub repo: Option<String>,
    /// The workflows that need it, by name; with the pipelines in brackets when only some of a
    /// workflow's pipelines do.
    pub needed_by: Vec<String>,
}

impl ModelFile {
    /// `<folder>/<file>`, as the manifests write it.
    pub fn key(&self) -> String {
        format!("{}/{}", self.folder, self.file)
    }
}

/// `<folder>/<file>` split; a bare file name goes in an empty folder.
fn split_key(key: &str) -> (String, String) {
    let k = key.replace('\\', "/");
    match k.split_once('/') {
        Some((f, n)) => (f.to_string(), n.to_string()),
        None => (String::new(), k),
    }
}

/// Every model file of the catalogue's workflows, one entry per file, sorted by folder then
/// file.
pub fn catalogue(lib: &mut Library) -> Vec<ModelFile> {
    // (folder, file) → the file, and who needs it: workflow name → (pipelines needing it, pipelines in all)
    let mut files: BTreeMap<(String, String), ModelFile> = BTreeMap::new();
    type Users = BTreeMap<String, (Vec<String>, usize)>;
    let mut needs: BTreeMap<(String, String), Users> = BTreeMap::new();
    for w in lib.list() {
        let pipelines = w.pipelines();
        for (pname, plabel, _) in &pipelines {
            let m = w.file_manifest.resolved(pname);
            // Still jobs can request each precision by name.
            let choices = m.server.alternates.values().flatten().filter(|_| m.is_still());
            for model in m.server.models.iter().chain(choices) {
                let key = split_key(model);
                let url = m.server.source_of(model).unwrap_or_default().to_string();
                let entry = files.entry(key.clone()).or_insert_with(|| ModelFile {
                    folder: key.0.clone(),
                    file: key.1.clone(),
                    url: String::new(),
                    size: None,
                    repo: None,
                    needed_by: Vec::new(),
                });
                if entry.url.is_empty() && !url.is_empty() {
                    entry.repo = hf::repo_of(&url);
                    entry.url = url;
                }
                let who = needs
                    .entry(key)
                    .or_default()
                    .entry(w.name.clone())
                    .or_insert_with(|| (Vec::new(), pipelines.len()));
                let label = if plabel.is_empty() { pname.clone() } else { plabel.clone() };
                if !who.0.contains(&label) {
                    who.0.push(label);
                }
            }
        }
    }
    files
        .into_iter()
        .map(|(key, mut f)| {
            for (name, (labels, all)) in needs.remove(&key).unwrap_or_default() {
                f.needed_by.push(if labels.len() >= all || labels.iter().all(String::is_empty) {
                    name
                } else {
                    format!("{name} ({})", labels.join(", "))
                });
            }
            f
        })
        .collect()
}

pub fn all(lib: &mut Library) -> Vec<ModelFile> {
    let mut files = catalogue(lib);
    for (_, name, m) in crate::shot::builtins() {
        for key in m.server.models {
            let f = if let Some(i) = files.iter().position(|f| f.key() == key) {
                &mut files[i]
            } else {
                let (folder, file) = split_key(&key);
                files.push(ModelFile {
                    folder,
                    file,
                    needed_by: Vec::new(),
                    url: String::new(),
                    size: None,
                    repo: None,
                });
                files.last_mut().unwrap()
            };
            f.needed_by.push(name.into());
            if f.url.is_empty() {
                let (url, size) = match key.as_str() {
                    "vae/ltx-2.5-video-vae-conv-bf16.safetensors" => (
                        "https://huggingface.co/Lightricks/LTX-2.5/resolve/main/vae/ltx-2.5-video-vae-conv-bf16.safetensors",
                        1_452_269_922,
                    ),
                    "vae/ltx-2.5-audio-vae-bf16.safetensors" => (
                        "https://huggingface.co/Lightricks/LTX-2.5/resolve/main/vae/ltx-2.5-audio-vae-bf16.safetensors",
                        364_866_540,
                    ),
                    "loras/ltx-2.3-22b-ic-lora-in-outpainting-0.9.safetensors" => (
                        "https://huggingface.co/Lightricks/LTX-2.3-22b-IC-LoRA-In-Outpainting/resolve/main/ltx-2.3-22b-ic-lora-in-outpainting-0.9.safetensors",
                        1_308_778_338,
                    ),
                    _ => continue,
                };
                f.url = url.into();
                f.size = Some(size);
                f.repo = hf::repo_of(url);
            }
        }
    }
    files.sort_by_cached_key(ModelFile::key);
    files
}

/// Is `<folder>/<file>` a plain relative path (no `..`, no root, no drive letter), so that the
/// file lands inside the models root? The keys come from manifests, which any workflow folder
/// can hold: a key that leaves the folder is refused wherever a path is made from it.
pub fn key_is_safe(folder: &str, file: &str) -> bool {
    fn plain(s: &str) -> bool {
        let s = s.replace('\\', "/");
        !s.starts_with('/') && s.split('/').all(|c| !c.is_empty() && c != "." && c != ".." && !c.contains(':'))
    }
    !file.is_empty() && (folder.is_empty() || plain(folder)) && plain(file)
}

/// Why a key is refused, for the user.
fn unsafe_key_text(file: &ModelFile) -> String {
    format!(
        "{}: this name leaves the models folder (a '..' or an absolute path): the workflow's manifest is wrong",
        file.key()
    )
}

/// Where the file is, among the model roots (`<root>/<folder>/<file>`); None for a key that
/// leaves the root.
pub fn locate(file: &ModelFile, roots: &[PathBuf]) -> Option<PathBuf> {
    if !key_is_safe(&file.folder, &file.file) {
        return None;
    }
    roots.iter().map(|r| r.join(&file.folder).join(&file.file)).find(|p| p.is_file())
}

/// What a HEAD says about a file: its size, its checksum, whether it can be had.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probe {
    pub size: Option<u64>,
    pub sha256: Option<String>,
    pub access: hf::Access,
}

/// One HEAD on the file's source, with the token when given (it is the Hugging Face token: a
/// source elsewhere is asked without it).
pub fn probe(file: &ModelFile, token: Option<&str>) -> Probe {
    if !key_is_safe(&file.folder, &file.file) {
        return Probe {
            size: None,
            sha256: None,
            access: hf::Access::Unknown(unsafe_key_text(file)),
        };
    }
    if file.url.is_empty() {
        return Probe {
            size: None,
            sha256: None,
            access: hf::Access::Unknown("no download address in the workflow's manifest".into()),
        };
    }
    let token = token.filter(|_| gear_fetch::hf::takes_token(&file.url));
    match download::head(&file.url, token) {
        Ok(h) => Probe {
            size: h.size,
            sha256: h.sha256,
            access: hf::access_from_status(h.status, token),
        },
        Err(e) => Probe {
            size: None,
            sha256: None,
            access: hf::Access::Unknown(e.to_string()),
        },
    }
}

/// Downloads the file into `<models_root>/<folder>/<file>` (resumed when a part is there,
/// verified against Hugging Face's checksum), reporting progress to `sink`. The token is the
/// Hugging Face token: a source elsewhere is fetched without it.
pub fn download(file: &ModelFile, models_root: &Path, token: Option<&str>, sink: &Sink, cancel: &Cancel) -> Result<PathBuf, download::Error> {
    if !key_is_safe(&file.folder, &file.file) {
        return Err(download::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            unsafe_key_text(file),
        )));
    }
    if file.url.is_empty() {
        return Err(download::Error::Http(0, format!("no download address for {}", file.key())));
    }
    let dest = models_root.join(&file.folder).join(&file.file);
    let token = token.filter(|_| gear_fetch::hf::takes_token(&file.url));
    let opt = download::Options {
        token,
        sha256: None,
        resume: true,
    };
    download::fetch(&file.url, &dest, &opt, sink, cancel)?;
    Ok(dest)
}

/// "21.5 GB", "250 MB", "512 kB", "12 bytes" (decimal units, as the sites show them).
pub fn human_size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.0} MB", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.0} kB", b / 1e3)
    } else {
        format!("{bytes} bytes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::library::Library;

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gear_comfyui_models_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn folder(root: &Path, id: &str, manifest: &str) {
        let d = root.join(id);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("manifest.toml"), manifest).unwrap();
        std::fs::write(d.join("workflow.json"), r#"{"1": {"class_type": "UNETLoader", "inputs": {}}}"#).unwrap();
    }

    const TWO_PIPELINES: &str = r#"format = 1
name = "Deblur"

[[pipelines]]
name = "hdr"
label = "HDR"
[pipelines.server]
models = ["diffusion_models/ltx.safetensors", "loras/deblur.safetensors"]
[pipelines.server.sources]
"diffusion_models/ltx.safetensors" = "https://huggingface.co/Lightricks/LTX-2.5/resolve/main/diffusion_models/ltx.safetensors"
"loras/deblur.safetensors" = "https://huggingface.co/Lightricks/LTX-2.5-22b-IC-LoRA-Deblur/resolve/main/deblur.safetensors"

[[pipelines]]
name = "sdr"
label = "SDR"
[pipelines.server]
models = ["diffusion_models/ltx.safetensors", "loras/deblur-sdr.safetensors"]
[pipelines.server.sources]
"diffusion_models/ltx.safetensors" = "https://huggingface.co/Lightricks/LTX-2.5/resolve/main/diffusion_models/ltx.safetensors"
"#;

    const ONE_PIPELINE: &str = r#"format = 1
name = "Restore"
[server]
models = ["diffusion_models/ltx.safetensors", "loras/restore.safetensors", "vae/v.safetensors"]
[server.sources]
"loras/restore.safetensors" = "https://huggingface.co/example/restore/resolve/main/restore.safetensors"
"#;

    #[test]
    fn shipped_model_downloads_and_manual_installations() {
        let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).join("data/workflows");
        let mut lib = Library::new(vec![shipped.clone()], shipped.join("none"), vec![]);
        let files = all(&mut lib);
        let manual: Vec<_> = files.iter().filter(|f| f.url.is_empty()).map(ModelFile::key).collect();
        assert_eq!(
            manual,
            [
                "diffusion_models/flux3_image_klein_bf16.safetensors",
                "diffusion_models/flux3_image_klein_int8_convrot.safetensors",
                "diffusion_models/flux3_image_klein_sd_int8_convrot.safetensors",
                "diffusion_models/moss_image_sft_int8_convrot.safetensors",
                "diffusion_models/qwen_image_2.1_bf16.safetensors",
                "diffusion_models/qwen_image_2.1_int8_convrot.safetensors",
                "diffusion_models/qwen_image_2.1_turbo_bf16.safetensors",
                "diffusion_models/qwen_image_2.1_turbo_int8_convrot.safetensors",
                "diffusion_models/qwen_image_edit_2511_bf16.safetensors",
                "diffusion_models/z_image_bf16.safetensors",
                "diffusion_models/z_image_turbo_bf16.safetensors",
                "loras/moss_image_edit_lora_rank_64_bf16.safetensors",
                "loras/qwen/Anything2Real_2601_A_2511.safetensors",
                "loras/qwen/Qwen-Image-Edit-2511-Lightning-4steps-V1.0-bf16.safetensors",
                "text_encoders/qwen3.5_9b_flux3_prompt_upsampler_int8_convrot.safetensors",
                "text_encoders/qwen3.5_9b_int8_convrot.safetensors",
                "text_encoders/qwen3vl_4b_bf16.safetensors",
                "text_encoders/qwen3vl_4b_int8_convrot.safetensors",
                "text_encoders/qwen3vl_8b_int8_convrot.safetensors",
                "text_encoders/qwen_2.5_vl_7b.safetensors",
                "text_encoders/qwen_3_4b.safetensors",
                "vae/ae.safetensors",
                "vae/flux2-vae.safetensors",
                "vae/qwen_image_2.1_vae_bf16.safetensors",
                "vae/qwen_image_vae.safetensors",
            ]
        );
        for f in files.iter().filter(|f| !f.url.is_empty()) {
            assert!(f.url.starts_with("https://"), "Invalid download address for {}", f.key());
        }
        for w in lib.list() {
            for (name, _, _) in w.pipelines() {
                let m = w.file_manifest.resolved(&name);
                let server = &m.server;
                for key in server.models.iter().chain(server.alternates.values().flatten()) {
                    assert!(files.iter().any(|f| f.key() == *key), "Missing {key} for {} {name}", w.name);
                    assert_eq!(manual.contains(key), m.is_still(), "{key}");
                }
            }
        }
        let video = files.iter().find(|f| f.key() == "vae/ltx-2.5-video-vae-conv-bf16.safetensors").unwrap();
        assert_eq!(video.size, Some(1_452_269_922));
        assert_eq!(video.needed_by, ["Matte", "Erase"]);
        assert_eq!(
            video.url,
            format!("https://huggingface.co/Lightricks/LTX-2.5/resolve/main/{}", video.key())
        );
        let audio = files.iter().find(|f| f.size == Some(364_866_540)).unwrap();
        assert_eq!(audio.needed_by, ["Matte", "Erase"]);
        assert_eq!(
            audio.url,
            format!("https://huggingface.co/Lightricks/LTX-2.5/resolve/main/{}", audio.key())
        );
        let lora = files.iter().find(|f| f.size == Some(1_308_778_338)).unwrap();
        assert_eq!(lora.needed_by, ["Erase"]);
        assert_eq!(lora.folder, "loras");
        assert_eq!(lora.repo.as_deref(), Some("Lightricks/LTX-2.3-22b-IC-LoRA-In-Outpainting"));
        assert!(lora.url.ends_with(&format!("/resolve/main/{}", lora.file)));
    }

    #[test]
    fn catalogue_merges_files_across_workflows() {
        let root = temp("cat");
        let (shipped, user) = (root.join("shipped"), root.join("user"));
        folder(&shipped, "ltx_deblur", TWO_PIPELINES);
        folder(&user, "ltx_restore", ONE_PIPELINE);
        let mut lib = Library::new(vec![shipped], user, Vec::new());
        let cat = catalogue(&mut lib);
        let keys: Vec<String> = cat.iter().map(ModelFile::key).collect();
        assert_eq!(
            keys,
            [
                "diffusion_models/ltx.safetensors",
                "loras/deblur-sdr.safetensors",
                "loras/deblur.safetensors",
                "loras/restore.safetensors",
                "vae/v.safetensors"
            ]
        );
        let ltx = &cat[0];
        assert_eq!(
            ltx.needed_by,
            ["Deblur", "Restore"],
            "needed by every pipeline of the first, and by the second"
        );
        assert_eq!(ltx.repo.as_deref(), Some("Lightricks/LTX-2.5"));
        assert!(ltx.url.ends_with("/diffusion_models/ltx.safetensors"));
        assert_eq!(cat[1].needed_by, ["Deblur (SDR)"]);
        assert_eq!(cat[1].url, "", "no source given for it");
        assert_eq!(cat[2].needed_by, ["Deblur (HDR)"]);
        assert_eq!(cat[3].repo.as_deref(), Some("example/restore"));
        assert_eq!(cat[4].needed_by, ["Restore"]);
        // locate
        let models = root.join("models");
        std::fs::create_dir_all(models.join("loras")).unwrap();
        std::fs::write(models.join("loras").join("deblur.safetensors"), "x").unwrap();
        assert_eq!(
            locate(&cat[2], &[root.join("nowhere"), models.clone()]),
            Some(models.join("loras").join("deblur.safetensors"))
        );
        assert_eq!(locate(&cat[0], &[models]), None);
        let p = probe(&cat[1], None);
        assert!(matches!(p.access, hf::Access::Unknown(_)));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A manifest's key that leaves the models folder is refused (no path is made from it),
    /// and the Hugging Face token goes to Hugging Face only: a file hosted elsewhere is asked
    /// for without it (the stand-in's gated route then answers 401, as any host asking for a
    /// token it did not get).
    #[test]
    fn keys_and_tokens_stay_inside() {
        use crate::comfy::fake::{FakeServer, Spec};
        use std::sync::atomic::AtomicBool;
        use std::sync::{mpsc, Arc};
        assert!(key_is_safe("loras", "x.safetensors") && key_is_safe("", "x.safetensors") && key_is_safe("loras", "sub/x.safetensors"));
        for (folder, file) in [
            ("loras", "../../x"),
            ("..", "x"),
            ("/etc", "x"),
            ("loras", "/x"),
            ("C:", "x"),
            ("loras", "C:\\x"),
            ("loras", ""),
            ("loras", "./x"),
            ("\\\\srv\\share", "x"),
            ("loras", "a//x"),
        ] {
            assert!(!key_is_safe(folder, file), "{folder}/{file}");
        }
        let root = temp("inside");
        let (tx, _rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let bad = ModelFile {
            folder: "loras".into(),
            file: "../../x.safetensors".into(),
            url: "https://huggingface.co/a/b/resolve/main/x".into(),
            size: None,
            repo: None,
            needed_by: vec![],
        };
        assert_eq!(locate(&bad, std::slice::from_ref(&root)), None);
        assert!(matches!(probe(&bad, None).access, hf::Access::Unknown(s) if s.contains("leaves the models folder")));
        let e = download(&bad, &root, None, &tx, &cancel).unwrap_err();
        assert!(e.to_string().contains("leaves the models folder"), "{e}");
        assert!(!root.parent().unwrap().join("x.safetensors").exists());
        let spec = Spec::new(serde_json::json!({}), "1", "x", "2", "y");
        let srv = FakeServer::start(spec);
        let elsewhere = ModelFile {
            folder: "loras".into(),
            file: "m.safetensors".into(),
            url: format!("{}/gated/m.safetensors", srv.url),
            size: None,
            repo: None,
            needed_by: vec![],
        };
        assert_eq!(probe(&elsewhere, Some("hf_good")).access, hf::Access::NeedsToken);
        let e = download(&elsewhere, &root, Some("hf_good"), &tx, &cancel).unwrap_err();
        assert!(matches!(e, download::Error::NeedsToken), "{e:?}");
        assert!(!srv.state.lock().unwrap().saw_authorization);
        assert!(!root.join("loras").join("m.safetensors").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sizes_read_well() {
        assert_eq!(human_size(21_500_000_000), "21.5 GB");
        assert_eq!(human_size(1_308_756_416), "1.3 GB");
        assert_eq!(human_size(250_000_000), "250 MB");
        assert_eq!(human_size(15_400_000), "15 MB");
        assert_eq!(human_size(512_000), "512 kB");
        assert_eq!(human_size(12), "12 bytes");
        assert_eq!(split_key("loras\\x.safetensors"), ("loras".into(), "x.safetensors".into()));
        assert_eq!(split_key("x.safetensors"), ("".into(), "x.safetensors".into()));
    }
}
