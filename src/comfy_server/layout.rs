//! The folders of an install and its state file. A **managed** install lives in one folder of
//! the user's choice (uv, Python, the virtual environment, ComfyUI, the models, the server's
//! folders and log). For a **linked** install, the add-on runs an existing ComfyUI with
//! that installation's Python. It keeps state, logs and extra model paths in its own
//! folders. Installing node packs also updates the linked Python's dependencies.

use super::{spec, steps, Backend};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

/// A server managed by the add-on or a link to an existing ComfyUI installation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Managed,
    Linked { comfy_dir: PathBuf, python: PathBuf },
}

/// One install: its root folder and its kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Install {
    pub root: PathBuf,
    pub kind: Kind,
}

/// The settings of an install and what has been done to it, `state.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// `spec::VERSION` the steps in `done` were run at.
    pub version: u32,
    pub backend: Backend,
    /// Steps completed (names of `steps::plan`).
    pub done: Vec<String>,
    /// Unix time the last install run completed, 0 before.
    pub installed_at: u64,
    /// Other model folders the server reads (a studio share, a previous install).
    pub extra_model_dirs: Vec<PathBuf>,
}

impl Default for State {
    fn default() -> Self {
        State {
            version: 0,
            backend: Backend::default_for_this_machine(),
            done: Vec::new(),
            installed_at: 0,
            extra_model_dirs: Vec::new(),
        }
    }
}

/// Where an install stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    NotInstalled,
    /// Some steps done, the next one to run.
    Incomplete {
        next: String,
    },
    Installed {
        version: u32,
        backend: Backend,
        update_available: bool,
    },
}

/// The model folders ComfyUI knows, listed in the extra model paths file for every models root.
pub const MODEL_FOLDERS: &[&str] = &[
    "checkpoints",
    "diffusion_models",
    "text_encoders",
    "vae",
    "loras",
    "embeddings",
    "latent_upscale_models",
    "upscale_models",
    "clip_vision",
    "controlnet",
];

impl Install {
    pub fn managed(root: impl Into<PathBuf>) -> Install {
        Install {
            root: root.into(),
            kind: Kind::Managed,
        }
    }

    /// An existing ComfyUI folder (holding `main.py`) and the Python that runs it.
    pub fn linked(comfy_dir: impl Into<PathBuf>, python: impl Into<PathBuf>) -> Install {
        let comfy_dir = comfy_dir.into();
        Install {
            root: comfy_dir.clone(),
            kind: Kind::Linked {
                comfy_dir,
                python: python.into(),
            },
        }
    }

    /// Where a managed install goes unless the user picks a folder.
    pub fn default_root() -> PathBuf {
        crate::config_dir().join("comfyui")
    }

    pub fn is_linked(&self) -> bool {
        matches!(self.kind, Kind::Linked { .. })
    }

    /// Identify a linked installation by its folder so each has separate working files.
    fn link_key(&self) -> String {
        let key = super::platform::path_key(&self.root.to_string_lossy());
        use sha2::Digest;
        hex::encode(&sha2::Sha256::digest(key.as_bytes())[..8])
    }

    /// Working files live in the managed install or in the add-on's data for a linked install.
    pub fn home(&self) -> PathBuf {
        match self.kind {
            Kind::Managed => self.root.clone(),
            Kind::Linked { .. } => crate::config_dir().join("server").join(self.link_key()),
        }
    }

    pub fn uv_exe(&self) -> PathBuf {
        self.home().join("uv").join(if cfg!(windows) { "uv.exe" } else { "uv" })
    }

    /// Where uv installs its Pythons (`UV_PYTHON_INSTALL_DIR`).
    pub fn python_dir(&self) -> PathBuf {
        self.home().join("python")
    }

    pub fn venv_dir(&self) -> PathBuf {
        self.home().join("venv")
    }

    /// The Python that runs the server: the virtual environment's, or the linked one.
    pub fn venv_python(&self) -> PathBuf {
        match &self.kind {
            Kind::Managed => {
                if cfg!(windows) {
                    self.venv_dir().join("Scripts").join("python.exe")
                } else {
                    self.venv_dir().join("bin").join("python")
                }
            }
            Kind::Linked { python, .. } => python.clone(),
        }
    }

    pub fn comfy_dir(&self) -> PathBuf {
        match &self.kind {
            Kind::Managed => self.root.join("ComfyUI"),
            Kind::Linked { comfy_dir, .. } => comfy_dir.clone(),
        }
    }

    pub fn custom_nodes_dir(&self) -> PathBuf {
        self.comfy_dir().join("custom_nodes")
    }

    /// The models root: `<root>/models` (listed in the extra model paths file) for a managed
    /// install, ComfyUI's own `models` for a linked one.
    pub fn models_dir(&self) -> PathBuf {
        match self.kind {
            Kind::Managed => self.root.join("models"),
            Kind::Linked { .. } => self.comfy_dir().join("models"),
        }
    }

    pub fn input_dir(&self) -> PathBuf {
        self.home().join("input")
    }

    pub fn output_dir(&self) -> PathBuf {
        self.home().join("output")
    }

    pub fn temp_dir(&self) -> PathBuf {
        self.home().join("temp")
    }

    pub fn user_dir(&self) -> PathBuf {
        self.home().join("user")
    }

    /// The server's log and pid file.
    pub fn logs_dir(&self) -> PathBuf {
        self.home().join("logs")
    }

    /// Downloaded archives and uv's cache.
    pub fn cache_dir(&self) -> PathBuf {
        self.home().join("cache")
    }

    /// The YAML ComfyUI reads for the model folders beyond its own (`--extra-model-paths-config`).
    pub fn extra_model_paths(&self) -> PathBuf {
        self.home().join("extra_model_paths.yaml")
    }

    pub fn write_model_paths(&self, extra: &[PathBuf]) -> Result<(), String> {
        let mut roots = vec![self.models_dir()];
        for dir in extra {
            if !roots
                .iter()
                .any(|r| super::platform::path_key(&r.to_string_lossy()) == super::platform::path_key(&dir.to_string_lossy()))
            {
                roots.push(dir.clone());
            }
        }
        let nodes = self.is_linked().then(|| self.custom_nodes_dir());
        let yaml = self.extra_model_paths();
        write_extra_model_paths(&yaml, &roots, nodes.as_deref()).map_err(|e| format!("Cannot write {}: {e}", yaml.display()))
    }

    /// The state file: in the install for a managed one, in the settings folder for a linked
    /// ComfyUI (named after its folder).
    pub fn state_path(&self) -> PathBuf {
        match self.kind {
            Kind::Managed => self.root.join("state.json"),
            Kind::Linked { .. } => crate::config_dir().join("server").join(format!("{}.json", self.link_key())),
        }
    }

    /// The state file read; None when there is none or it cannot be read.
    pub fn state(&self) -> Option<State> {
        let text = std::fs::read_to_string(self.state_path()).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Writes the state file (its folder created), whole or not at all.
    pub fn save_state(&self, state: &State) -> io::Result<()> {
        let path = self.state_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(state).map_err(io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &path)
    }

    /// Not installed, part way, or installed (at which version, and is there a newer one).
    pub fn status(&self) -> Status {
        let Some(state) = self.state() else { return Status::NotInstalled };
        if state.done.is_empty() {
            return Status::NotInstalled;
        }
        let plan = steps::plan(self, state.backend);
        match plan.iter().find(|s| !state.done.iter().any(|d| d == *s)) {
            Some(next) => Status::Incomplete { next: next.to_string() },
            None => Status::Installed {
                version: state.version,
                backend: state.backend,
                update_available: state.version < spec::VERSION,
            },
        }
    }
}

/// Given a folder, finds ComfyUI's `main.py` (the folder itself or its `ComfyUI` subfolder)
/// and a Python next to it: a `venv` or `.venv`, or the `python_embeded` of the portable build.
/// The error lists what was looked for.
pub fn detect_linked(dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let candidates = [dir.to_path_buf(), dir.join("ComfyUI")];
    let Some(comfy) = candidates
        .iter()
        .find(|c| c.join("main.py").is_file() && c.join("nodes.py").is_file())
        .cloned()
    else {
        return Err(format!(
            "No ComfyUI in {}: its main.py was looked for in that folder and in its ComfyUI subfolder",
            dir.display()
        ));
    };
    let mut roots = vec![dir.to_path_buf(), comfy.clone()];
    if let Some(p) = comfy.parent() {
        roots.push(p.to_path_buf());
    }
    roots.dedup();
    let names: &[&str] = if cfg!(windows) {
        &[
            "venv/Scripts/python.exe",
            ".venv/Scripts/python.exe",
            "python_embeded/python.exe",
            "python_embedded/python.exe",
            "python/python.exe",
        ]
    } else {
        &[
            "venv/bin/python",
            ".venv/bin/python",
            "venv/bin/python3",
            ".venv/bin/python3",
            "python_embeded/python",
            "python/bin/python",
        ]
    };
    let mut looked = Vec::new();
    for root in &roots {
        for name in names {
            let p = root.join(name);
            if p.is_file() {
                return Ok((comfy, p));
            }
            looked.push(p.display().to_string());
        }
    }
    Err(format!(
        "ComfyUI found in {}, but no Python next to it: looked for {}. Pick the Python yourself, or install a managed server instead.",
        comfy.display(),
        looked.join(", ")
    ))
}

/// Writes the YAML ComfyUI reads with `--extra-model-paths-config`: one entry per models root,
/// with the standard folders under it. Only a managed root becomes the default for saves.
fn write_extra_model_paths(path: &Path, roots: &[PathBuf], linked_nodes: Option<&Path>) -> io::Result<()> {
    let mut s =
        String::from("# The add-on generates these model paths for the ComfyUI server.\n# Edit additional model folders in the ComfyUI panel.\n");
    for (i, root) in roots.iter().enumerate() {
        let base = root.to_string_lossy().replace('\\', "/");
        s.push_str(&format!("gear_models_{}:\n    base_path: \"{}\"\n", i + 1, base.replace('"', "\\\"")));
        if i == 0 && linked_nodes.is_none() {
            s.push_str("    is_default: true\n");
        }
        for f in MODEL_FOLDERS {
            s.push_str(&format!("    {f}: {f}\n"));
        }
    }
    if let Some(nodes) = linked_nodes {
        let nodes = serde_json::to_string(&nodes.to_string_lossy()).unwrap();
        s.push_str(&format!("gear_link:\n    custom_nodes: {nodes}\n"));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gear_comfyui_layout_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn managed_paths_hang_from_the_root() {
        let i = Install::managed("/srv/gear/comfyui");
        let root = Path::new("/srv/gear/comfyui");
        assert_eq!(i.comfy_dir(), root.join("ComfyUI"));
        assert_eq!(i.custom_nodes_dir(), root.join("ComfyUI").join("custom_nodes"));
        assert_eq!(i.models_dir(), root.join("models"));
        assert_eq!(i.venv_dir(), root.join("venv"));
        let py = i.venv_python();
        assert!(py.starts_with(root.join("venv")) && py.file_name().unwrap().to_string_lossy().starts_with("python"));
        assert_eq!(i.state_path(), root.join("state.json"));
        assert_eq!(i.logs_dir(), root.join("logs"));
        assert_eq!(i.cache_dir(), root.join("cache"));
        assert_eq!(i.extra_model_paths(), root.join("extra_model_paths.yaml"));
        assert!(i.uv_exe().starts_with(root.join("uv")));
        assert!(Install::default_root().ends_with("comfyui"));
        // The add-on keeps working files outside a linked installation.
        let l = Install::linked("/home/me/ComfyUI", "/home/me/ComfyUI/venv/bin/python");
        assert_eq!(l.comfy_dir(), Path::new("/home/me/ComfyUI"));
        assert_eq!(l.models_dir(), Path::new("/home/me/ComfyUI/models"));
        assert_eq!(l.input_dir(), l.home().join("input"));
        assert!(!l.home().starts_with("/home/me"));
        assert_eq!(l.venv_python(), Path::new("/home/me/ComfyUI/venv/bin/python"));
        assert!(!l.state_path().starts_with("/home/me"), "{:?}", l.state_path());
        assert!(!l.logs_dir().starts_with("/home/me"), "{:?}", l.logs_dir());
        assert_eq!(l.state_path().parent().unwrap(), crate::config_dir().join("server"));
    }

    #[test]
    fn state_round_trip_and_status_transitions() {
        let root = temp("state");
        let i = Install::managed(&root);
        assert_eq!(i.status(), Status::NotInstalled);
        let mut s = State {
            version: spec::VERSION,
            backend: Backend::Cpu,
            extra_model_dirs: vec![root.join("more")],
            ..State::default()
        };
        i.save_state(&s).unwrap();
        assert_eq!(i.state().unwrap(), s);
        assert_eq!(i.status(), Status::NotInstalled, "a state without a step done is not an install");
        s.done.push("uv".into());
        i.save_state(&s).unwrap();
        assert_eq!(i.status(), Status::Incomplete { next: "python".into() });
        s.done = steps::plan(&i, Backend::Cpu).iter().map(|x| x.to_string()).collect();
        i.save_state(&s).unwrap();
        assert_eq!(
            i.status(),
            Status::Installed {
                version: spec::VERSION,
                backend: Backend::Cpu,
                update_available: false
            }
        );
        s.version = spec::VERSION - 1;
        i.save_state(&s).unwrap();
        assert_eq!(
            i.status(),
            Status::Installed {
                version: spec::VERSION - 1,
                backend: Backend::Cpu,
                update_available: true
            }
        );
        // an older file without the newer fields still reads
        std::fs::write(i.state_path(), r#"{"version": 1, "done": ["uv"]}"#).unwrap();
        let s = i.state().unwrap();
        assert_eq!((s.version, s.done.len()), (1, 1));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn linked_detection_on_a_fake_tree() {
        let root = temp("linked");
        let e = detect_linked(&root).unwrap_err();
        assert!(e.contains("No ComfyUI in"), "{e}");
        let comfy = root.join("ComfyUI");
        std::fs::create_dir_all(&comfy).unwrap();
        std::fs::write(comfy.join("main.py"), "").unwrap();
        std::fs::write(comfy.join("nodes.py"), "").unwrap();
        let e = detect_linked(&root).unwrap_err();
        assert!(e.contains("no Python next to it") && e.contains("venv"), "{e}");
        let py = if cfg!(windows) {
            comfy.join("venv/Scripts/python.exe")
        } else {
            comfy.join("venv/bin/python")
        };
        std::fs::create_dir_all(py.parent().unwrap()).unwrap();
        std::fs::write(&py, "").unwrap();
        assert_eq!(detect_linked(&root).unwrap(), (comfy.clone(), py.clone()));
        assert_eq!(detect_linked(&comfy).unwrap(), (comfy, py), "the ComfyUI folder itself works too");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn extra_model_paths_yaml() {
        let root = temp("yaml");
        let path = root.join("sub").join("extra_model_paths.yaml");
        write_extra_model_paths(&path, &[PathBuf::from("C:\\gear\\models"), PathBuf::from("/mnt/share/models")], None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let expected = "# The add-on generates these model paths for the ComfyUI server.\n# Edit additional model folders in the ComfyUI panel.\n\
gear_models_1:\n    base_path: \"C:/gear/models\"\n    is_default: true\n    checkpoints: checkpoints\n    diffusion_models: diffusion_models\n    text_encoders: text_encoders\n    vae: vae\n    loras: loras\n    embeddings: embeddings\n    latent_upscale_models: latent_upscale_models\n    upscale_models: upscale_models\n    clip_vision: clip_vision\n    controlnet: controlnet\n\
gear_models_2:\n    base_path: \"/mnt/share/models\"\n    checkpoints: checkpoints\n    diffusion_models: diffusion_models\n    text_encoders: text_encoders\n    vae: vae\n    loras: loras\n    embeddings: embeddings\n    latent_upscale_models: latent_upscale_models\n    upscale_models: upscale_models\n    clip_vision: clip_vision\n    controlnet: controlnet\n";
        assert_eq!(text, expected);
        let _ = std::fs::remove_dir_all(&root);
    }
}
