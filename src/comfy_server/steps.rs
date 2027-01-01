//! The install, step by step: uv, a Python, the virtual environment, torch for the backend,
//! ComfyUI, its requirements, the node packs, the folders. Each step is recorded in the state
//! file when it ends, so a run stopped by a failure or a cancel resumes at the step that did not
//! finish; a step done at the current `spec::VERSION` is skipped. A linked ComfyUI gets only the
//! node packs (and their requirements, into its own Python).

use super::archive::{self, ArchiveKind};
use super::layout::{self, Install, State};
use super::{download, models, runner, spec, Backend, Cancel, Event, Sink};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

/// The steps of a managed install, in order.
const MANAGED: [&str; 8] = ["uv", "python", "venv", "torch", "comfyui", "requirements", "packs", "folders"];

/// The steps `install` runs for this install, in order.
pub fn plan(install: &Install, backend: Backend) -> Vec<&'static str> {
    let _ = backend;
    if install.is_linked() {
        vec!["packs"]
    } else {
        MANAGED.to_vec()
    }
}

/// A rough total for the software (models apart): torch with its CUDA libraries is the bulk,
/// counted twice because uv keeps the wheels in its cache.
pub fn needed_disk_bytes(backend: Backend) -> u64 {
    match backend {
        Backend::Cuda => 20_000_000_000,
        Backend::Mps => 8_000_000_000,
        Backend::Cpu => 6_000_000_000,
    }
}

/// What a linked install needs: uv and the node packs.
const LINKED_DISK_BYTES: u64 = 2_000_000_000;

/// "Not enough disk space: 20.0 GB needed, 3.2 GB free in C:\…".
fn disk_text(needed: u64, free: u64, dir: &Path) -> String {
    format!(
        "Not enough disk space: {} needed, {} free in {}",
        models::human_size(needed),
        models::human_size(free),
        dir.display()
    )
}

/// What the steps call on the outside world: commands and downloads. The tests count calls
/// through one of their own.
pub trait Tools {
    fn run(&self, program: &Path, args: &[String], cwd: Option<&Path>, env: &[(String, String)], sink: &Sink, cancel: &Cancel) -> Result<(), String>;
    fn fetch(&self, url: &str, dest: &Path, opt: &download::Options, sink: &Sink, cancel: &Cancel) -> Result<(), download::Error>;
    fn free_disk(&self, dir: &Path) -> Option<u64> {
        super::platform::free_disk(dir)
    }
}

/// The real commands and downloads.
pub struct RealTools;

impl Tools for RealTools {
    fn run(&self, program: &Path, args: &[String], cwd: Option<&Path>, env: &[(String, String)], sink: &Sink, cancel: &Cancel) -> Result<(), String> {
        runner::run(program, args, cwd, env, sink, cancel)
    }

    fn fetch(&self, url: &str, dest: &Path, opt: &download::Options, sink: &Sink, cancel: &Cancel) -> Result<(), download::Error> {
        download::fetch(url, dest, opt, sink, cancel)
    }
}

/// Runs the install (blocking; the interface calls it on a thread of its own). Sends `Step`,
/// `Progress` and `Line` events, then exactly one of `Done`, `Failed` or `Cancelled`.
pub fn install(install: &Install, backend: Backend, sink: Sink, cancel: Cancel) {
    install_with(install, backend, &sink, &cancel, &RealTools)
}

/// `install` with the commands and downloads of `tools`.
pub fn install_with(install: &Install, backend: Backend, sink: &Sink, cancel: &Cancel, tools: &dyn Tools) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_all(install, backend, sink, cancel, tools)));
    let event = match outcome {
        Ok(Ok(())) => Event::Done,
        Ok(Err(_)) | Err(_) if cancel.load(Ordering::Relaxed) => Event::Cancelled,
        Ok(Err(e)) => Event::Failed(e),
        Err(p) => {
            let msg = p
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            Event::Failed(format!("The installer stopped unexpectedly: {msg}"))
        }
    };
    let _ = sink.send(event);
}

/// What a step works with.
struct Ctx<'a> {
    install: &'a Install,
    state: &'a State,
    backend: Backend,
    sink: &'a Sink,
    cancel: &'a Cancel,
    tools: &'a dyn Tools,
}

impl Ctx<'_> {
    fn line(&self, s: impl Into<String>) {
        let _ = self.sink.send(Event::Line(s.into()));
    }

    fn run(&self, program: &Path, args: &[&str], env: &[(String, String)]) -> Result<(), String> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        self.tools.run(program, &args, None, env, self.sink, self.cancel)
    }

    /// uv's environment: its cache and its Pythons inside the install, no user configuration.
    fn uv_env(&self) -> Vec<(String, String)> {
        vec![
            ("UV_CACHE_DIR".into(), self.install.cache_dir().join("uv").to_string_lossy().to_string()),
            ("UV_PYTHON_INSTALL_DIR".into(), self.install.python_dir().to_string_lossy().to_string()),
            ("UV_PYTHON_PREFERENCE".into(), "only-managed".into()),
            ("UV_NO_CONFIG".into(), "1".into()),
        ]
    }

    fn uv(&self, args: &[&str]) -> Result<(), String> {
        self.run(&self.install.uv_exe(), args, &self.uv_env())
    }

    /// `uv pip install --python <the install's Python> <args>`.
    fn pip_install(&self, args: &[&str]) -> Result<(), String> {
        let py = self.install.venv_python().to_string_lossy().to_string();
        let mut v = vec!["pip", "install", "--python", py.as_str()];
        v.extend_from_slice(args);
        self.uv(&v)
    }

    /// Downloads into the cache (kept there: a second run does not download again). What the
    /// install fetches is public: no token goes with it.
    fn fetch(&self, url: &str, name: &str, sha256: Option<&str>) -> Result<PathBuf, String> {
        let dest = self.install.cache_dir().join(name);
        self.line(format!("Downloading {name}"));
        let opt = download::Options {
            token: None,
            sha256,
            resume: true,
        };
        self.tools
            .fetch(url, &dest, &opt, self.sink, self.cancel)
            .map_err(|e| format!("{name}: {e}"))?;
        Ok(dest)
    }

    /// Downloads and unpacks an archive whose top folder becomes `target`. The archive is
    /// unpacked next to the target (same volume, so the swap is a rename, never a copy across
    /// drives), under a name ComfyUI never loads (`.disabled`); a target already there is set
    /// aside until the new one is in place, and put back if the move fails: the user's pack is
    /// never gone.
    fn fetch_and_unpack(&self, url: &str, name: &str, target: &Path) -> Result<(), String> {
        let file = self.fetch(url, name, None)?;
        let kind = ArchiveKind::of_name(name).ok_or_else(|| format!("This add-on cannot unpack {name}"))?;
        let parent = target.parent().ok_or_else(|| format!("{} has no parent folder", target.display()))?;
        let base = target.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let tmp = parent.join(format!("{base}.new.disabled"));
        let old = parent.join(format!("{base}.old.disabled"));
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::remove_dir_all(&old);
        std::fs::create_dir_all(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
        self.line(format!("Unpacking {name}"));
        archive::extract(&file, kind, &tmp)?;
        let top = archive::single_top_folder(&tmp).unwrap_or_else(|| tmp.clone());
        if target.exists() {
            if let Err(e) = std::fs::rename(target, &old) {
                let _ = std::fs::remove_dir_all(&tmp);
                return Err(format!("Cannot set {} aside: {e}", target.display()));
            }
        }
        if let Err(e) = std::fs::rename(&top, target) {
            if old.exists() {
                let _ = std::fs::rename(&old, target);
            }
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(format!("Cannot move {} to {}: {e}", top.display(), target.display()));
        }
        let _ = std::fs::remove_dir_all(&old);
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }
}

/// Installation replaces `ComfyUI` and `venv`. Only use a new or empty folder,
/// or one the add-on already manages (marked by `state.json`).
pub fn root_problem(root: &Path) -> Option<String> {
    if !root.exists() {
        return None;
    }
    if !root.is_dir() {
        return Some(format!("{} is a file, not a folder", root.display()));
    }
    if root.join("state.json").is_file() {
        return None;
    }
    let first = match std::fs::read_dir(root) {
        Ok(mut entries) => entries.next(),
        Err(e) => return Some(format!("Cannot read {}: {e}", root.display())),
    };
    first.map(|e| {
        let name = e.map(|e| e.file_name().to_string_lossy().to_string()).unwrap_or_default();
        format!(
            "{} already holds files ({name}, …) that this add-on does not manage. Choose a new or empty folder to keep those files safe.",
            root.display()
        )
    })
}

fn run_all(install: &Install, backend: Backend, sink: &Sink, cancel: &Cancel, tools: &dyn Tools) -> Result<(), String> {
    let mut state = install.state().unwrap_or_default();
    if state.version != spec::VERSION {
        // another version of the pins: everything again (uv keeps what is already there)
        state.done.clear();
        state.version = spec::VERSION;
    }
    if state.backend != backend {
        state.done.retain(|s| s != "torch");
        state.backend = backend;
    }
    let plan = plan(install, backend);
    if plan.iter().all(|s| state.done.iter().any(|d| d == s)) {
        return Ok(());
    }
    let home = install.home();
    if !install.is_linked() {
        if let Some(problem) = root_problem(&home) {
            return Err(problem);
        }
    }
    let needed = if install.is_linked() {
        LINKED_DISK_BYTES
    } else {
        needed_disk_bytes(backend)
    };
    if let Some(free) = tools.free_disk(&home) {
        if free < needed {
            return Err(disk_text(needed, free, &home));
        }
    }
    for d in [home.clone(), install.cache_dir()] {
        std::fs::create_dir_all(&d).map_err(|e| format!("Cannot create {}: {e}", d.display()))?;
    }
    install
        .save_state(&state)
        .map_err(|e| format!("Cannot write {}: {e}", install.state_path().display()))?;
    let count = plan.len();
    for (index, step) in plan.iter().enumerate() {
        if state.done.iter().any(|d| d == step) {
            continue;
        }
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        let _ = sink.send(Event::Step {
            name: step.to_string(),
            index,
            count,
        });
        let ctx = Ctx {
            install,
            state: &state,
            backend,
            sink,
            cancel,
            tools,
        };
        match *step {
            "uv" => step_uv(&ctx),
            "python" => step_python(&ctx),
            "venv" => step_venv(&ctx),
            "torch" => step_torch(&ctx),
            "comfyui" => step_comfyui(&ctx),
            "requirements" => step_requirements(&ctx),
            "packs" => step_packs(&ctx),
            "folders" => step_folders(&ctx),
            other => Err(format!("unknown step {other}")),
        }?;
        state.done.push(step.to_string());
        install
            .save_state(&state)
            .map_err(|e| format!("Cannot write {}: {e}", install.state_path().display()))?;
    }
    state.installed_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    install
        .save_state(&state)
        .map_err(|e| format!("Cannot write {}: {e}", install.state_path().display()))?;
    Ok(())
}

/// uv: the release asset of this platform, verified, its executable put in `uv/`.
fn step_uv(ctx: &Ctx) -> Result<(), String> {
    let asset = spec::uv_asset().ok_or("This add-on needs uv to install the ComfyUI server, but uv is unavailable for this system")?;
    let name = asset.url.rsplit('/').next().unwrap_or("uv-archive").to_string();
    let file = ctx.fetch(&asset.url, &name, Some(&asset.sha256))?;
    let tmp = ctx.install.home().join(".unpack-uv");
    let _ = std::fs::remove_dir_all(&tmp);
    archive::extract(&file, asset.kind, &tmp)?;
    let exe_name = if cfg!(windows) { "uv.exe" } else { "uv" };
    let found = [
        tmp.join(exe_name),
        archive::single_top_folder(&tmp).map(|d| d.join(exe_name)).unwrap_or_default(),
    ]
    .into_iter()
    .find(|p| p.is_file())
    .ok_or_else(|| format!("{name} does not hold {exe_name}"))?;
    let exe = ctx.install.uv_exe();
    std::fs::create_dir_all(exe.parent().unwrap()).map_err(|e| format!("Cannot create {}: {e}", exe.parent().unwrap().display()))?;
    let _ = std::fs::remove_file(&exe);
    std::fs::rename(&found, &exe)
        .or_else(|_| std::fs::copy(&found, &exe).map(|_| ()))
        .map_err(|e| format!("Cannot put {} in place: {e}", exe.display()))?;
    let _ = std::fs::remove_dir_all(&tmp);
    ctx.uv(&["--version"])
}

/// The Python, by uv, into the install.
fn step_python(ctx: &Ctx) -> Result<(), String> {
    ctx.uv(&["python", "install", spec::PYTHON])
}

/// The virtual environment, with pip for node packs that call it.
fn step_venv(ctx: &Ctx) -> Result<(), String> {
    let venv = ctx.install.venv_dir();
    if venv.exists() {
        std::fs::remove_dir_all(&venv).map_err(|e| format!("Cannot replace {}: {e}", venv.display()))?;
    }
    let venv = venv.to_string_lossy().to_string();
    ctx.uv(&["venv", "--python", spec::PYTHON, "--seed", &venv])
}

/// torch for the backend, from PyTorch's own index when needed.
fn step_torch(ctx: &Ctx) -> Result<(), String> {
    let args = spec::torch_install_args(ctx.backend);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    ctx.pip_install(&refs)
}

/// ComfyUI's source at the pinned commit, as `ComfyUI/`.
fn step_comfyui(ctx: &Ctx) -> Result<(), String> {
    let name = format!("ComfyUI-{}-{}.tar.gz", spec::COMFYUI_TAG, &spec::COMFYUI_COMMIT[..12]);
    ctx.fetch_and_unpack(&spec::comfyui_archive_url(), &name, &ctx.install.comfy_dir())
}

/// ComfyUI's requirements (torch already there is kept), then the extra packages.
fn step_requirements(ctx: &Ctx) -> Result<(), String> {
    let req = ctx.install.comfy_dir().join("requirements.txt");
    if !req.is_file() {
        return Err(format!("{} is missing: ComfyUI did not unpack as expected", req.display()));
    }
    ctx.pip_install(&["-r", &req.to_string_lossy()])?;
    ctx.pip_install(spec::EXTRA_PACKAGES)
}

/// Install node packs and their requirements. Linked installs use uv from the add-on's folder.
fn step_packs(ctx: &Ctx) -> Result<(), String> {
    if ctx.install.is_linked() && !ctx.install.uv_exe().is_file() {
        step_uv(ctx)?;
    }
    for p in spec::PACKS {
        let name = format!("{}-{}.tar.gz", p.name, &p.commit[..p.commit.len().min(12)]);
        let target = ctx.install.custom_nodes_dir().join(p.folder);
        ctx.fetch_and_unpack(&spec::pack_archive_url(p), &name, &target)?;
        let req = target.join("requirements.txt");
        if req.is_file() {
            ctx.pip_install(&["-r", &req.to_string_lossy()])?;
        }
    }
    Ok(())
}

/// The server's folders and the extra model paths file.
fn step_folders(ctx: &Ctx) -> Result<(), String> {
    let i = ctx.install;
    let mut dirs = vec![i.input_dir(), i.output_dir(), i.temp_dir(), i.user_dir(), i.logs_dir(), i.models_dir()];
    dirs.extend(layout::MODEL_FOLDERS.iter().map(|f| i.models_dir().join(f)));
    for d in dirs {
        std::fs::create_dir_all(&d).map_err(|e| format!("Cannot create {}: {e}", d.display()))?;
    }
    i.write_model_paths(&ctx.state.extra_model_dirs)
}

/// Removes the software of a managed install (uv, Python, the virtual environment, ComfyUI,
/// the cache, the logs); the models and the server's input and output folders stay. The state
/// keeps the settings, with no step done.
pub fn uninstall(install: &Install) -> Result<(), String> {
    if install.is_linked() {
        return Err("A linked ComfyUI is the user's own: unlink it instead of removing it".into());
    }
    if install.state().is_none() {
        return Err(format!(
            "The add-on cannot verify that it manages {} (no state.json). Nothing was removed.",
            install.root.display()
        ));
    }
    if let Some(r) = super::server::tracked(install) {
        return Err(format!("Stop the ComfyUI server first (process {} runs on port {})", r.pid, r.port));
    }
    for d in [
        install.uv_exe().parent().map(Path::to_path_buf).unwrap_or_default(),
        install.python_dir(),
        install.venv_dir(),
        install.comfy_dir(),
        install.cache_dir(),
        install.logs_dir(),
    ] {
        if d.exists() {
            std::fs::remove_dir_all(&d).map_err(|e| format!("Cannot remove {}: {e}", d.display()))?;
        }
    }
    let _ = std::fs::remove_file(install.extra_model_paths());
    if let Some(mut s) = install.state() {
        s.done.clear();
        s.installed_at = 0;
        install
            .save_state(&s)
            .map_err(|e| format!("Cannot write {}: {e}", install.state_path().display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::layout::Status;
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::{mpsc, Arc};

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gear_comfyui_steps_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Counts what the steps ask for; answers with a chosen free disk; keeps the URLs fetched
    /// and the token each was fetched with; refuses the URLs holding `refused`.
    struct Counting {
        runs: AtomicUsize,
        fetches: AtomicUsize,
        free: u64,
        refused: Option<&'static str>,
        urls: std::sync::Mutex<Vec<(String, Option<String>)>>,
    }

    impl Counting {
        fn new(free: u64) -> Counting {
            Counting {
                runs: AtomicUsize::new(0),
                fetches: AtomicUsize::new(0),
                free,
                refused: None,
                urls: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl Tools for Counting {
        fn run(&self, _: &Path, _: &[String], _: Option<&Path>, _: &[(String, String)], _: &Sink, _: &Cancel) -> Result<(), String> {
            self.runs.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn fetch(&self, url: &str, dest: &Path, opt: &download::Options, _: &Sink, _: &Cancel) -> Result<(), download::Error> {
            self.fetches.fetch_add(1, Ordering::Relaxed);
            self.urls.lock().unwrap().push((url.to_string(), opt.token.map(str::to_string)));
            if self.refused.is_some_and(|r| url.contains(r)) {
                return Err(download::Error::Http(404, "Not Found".into()));
            }
            // an archive that unpacks to nothing, so a pack step can go on
            if url.ends_with(".tar.gz") {
                use std::io::Write;
                let _ = std::fs::create_dir_all(dest.parent().unwrap());
                let f = std::fs::File::create(dest).unwrap();
                let mut gz = flate2::write::GzEncoder::new(f, flate2::Compression::fast());
                gz.write_all(&[0u8; 1024]).unwrap();
                gz.finish().unwrap();
            }
            Ok(())
        }
        fn free_disk(&self, _: &Path) -> Option<u64> {
            Some(self.free)
        }
    }

    fn events(rx: &mpsc::Receiver<Event>) -> Vec<Event> {
        rx.try_iter().collect()
    }

    #[test]
    fn plan_names_in_order() {
        let m = Install::managed("/x");
        assert_eq!(
            plan(&m, Backend::Cuda),
            ["uv", "python", "venv", "torch", "comfyui", "requirements", "packs", "folders"]
        );
        assert_eq!(plan(&m, Backend::Cpu), plan(&m, Backend::Cuda));
        assert_eq!(plan(&Install::linked("/c", "/c/venv/bin/python"), Backend::Cuda), ["packs"]);
        assert!(needed_disk_bytes(Backend::Cuda) > needed_disk_bytes(Backend::Cpu));
        assert_eq!(
            disk_text(20_000_000_000, 3_200_000_000, Path::new("D:\\gear")),
            "Not enough disk space: 20.0 GB needed, 3.2 GB free in D:\\gear"
        );
    }

    #[test]
    fn everything_done_runs_nothing() {
        let root = temp("done");
        let install = Install::managed(&root);
        let state = State {
            version: spec::VERSION,
            backend: Backend::Cpu,
            done: MANAGED.iter().map(|s| s.to_string()).collect(),
            ..State::default()
        };
        install.save_state(&state).unwrap();
        let tools = Counting::new(u64::MAX);
        let (tx, rx) = mpsc::channel();
        install_with(&install, Backend::Cpu, &tx, &Arc::new(AtomicBool::new(false)), &tools);
        assert_eq!(events(&rx), [Event::Done]);
        assert_eq!((tools.runs.load(Ordering::Relaxed), tools.fetches.load(Ordering::Relaxed)), (0, 0));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn disk_space_is_checked_first() {
        let root = temp("disk");
        let install = Install::managed(&root);
        let tools = Counting::new(1_000_000_000);
        let (tx, rx) = mpsc::channel();
        install_with(&install, Backend::Cuda, &tx, &Arc::new(AtomicBool::new(false)), &tools);
        let ev = events(&rx);
        assert_eq!(ev.len(), 1);
        match &ev[0] {
            Event::Failed(t) => assert!(t.starts_with("Not enough disk space: 20.0 GB needed, 1.0 GB free in"), "{t}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(tools.fetches.load(Ordering::Relaxed), 0);
        assert_eq!(install.status(), Status::NotInstalled);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Only the last step left: the folders are made, the YAML written, the state completed;
    /// a cancel flag raised before the run gives Cancelled.
    #[test]
    fn resumes_at_the_step_left() {
        let root = temp("resume");
        let install = Install::managed(&root);
        let done: Vec<String> = MANAGED.iter().filter(|s| **s != "folders").map(|s| s.to_string()).collect();
        let state = State {
            version: spec::VERSION,
            backend: Backend::Cpu,
            done,
            extra_model_dirs: vec![root.join("share")],
            ..State::default()
        };
        install.save_state(&state).unwrap();
        assert_eq!(install.status(), Status::Incomplete { next: "folders".into() });
        let tools = Counting::new(u64::MAX);
        let (tx, rx) = mpsc::channel();
        install_with(&install, Backend::Cpu, &tx, &Arc::new(AtomicBool::new(false)), &tools);
        let ev = events(&rx);
        assert_eq!(
            ev[0],
            Event::Step {
                name: "folders".into(),
                index: 7,
                count: 8
            }
        );
        assert_eq!(ev.last(), Some(&Event::Done));
        assert_eq!(tools.runs.load(Ordering::Relaxed), 0);
        assert!(install.models_dir().join("loras").is_dir() && install.input_dir().is_dir() && install.logs_dir().is_dir());
        let yaml = std::fs::read_to_string(install.extra_model_paths()).unwrap();
        assert!(yaml.contains("gear_models_2") && yaml.contains("share"), "{yaml}");
        assert_eq!(
            install.status(),
            Status::Installed {
                version: spec::VERSION,
                backend: Backend::Cpu,
                update_available: false
            }
        );
        assert!(install.state().unwrap().installed_at > 0);
        // a backend change redoes torch only
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(true));
        install_with(&install, Backend::Cuda, &tx, &cancel, &tools);
        assert_eq!(events(&rx), [Event::Cancelled]);
        assert_eq!(install.status(), Status::Incomplete { next: "torch".into() });
        // uninstall keeps the models and the settings
        std::fs::create_dir_all(install.venv_dir()).unwrap();
        std::fs::write(install.models_dir().join("loras").join("x.safetensors"), "x").unwrap();
        uninstall(&install).unwrap();
        assert!(!install.venv_dir().exists() && install.models_dir().join("loras").join("x.safetensors").is_file());
        assert_eq!(install.status(), Status::NotInstalled);
        assert_eq!(install.state().unwrap().extra_model_dirs, [root.join("share")]);
        assert!(uninstall(&Install::linked("/c", "/c/python")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn packs_are_public_and_required() {
        let root = temp("packs");
        let install = Install::managed(&root);
        let before_packs = || -> Vec<String> { MANAGED.iter().take_while(|s| **s != "packs").map(|s| s.to_string()).collect() };
        install
            .save_state(&State {
                version: spec::VERSION,
                backend: Backend::Cpu,
                done: before_packs(),
                ..State::default()
            })
            .unwrap();
        let tools = Counting::new(u64::MAX);
        let (tx, rx) = mpsc::channel();
        install_with(&install, Backend::Cpu, &tx, &Arc::new(AtomicBool::new(false)), &tools);
        assert_eq!(events(&rx).last(), Some(&Event::Done));
        let urls = tools.urls.lock().unwrap().clone();
        assert_eq!(urls.len(), 1, "{urls:?}");
        assert!(urls[0].0.ends_with("220e1d45aa0469f518e982102fca4dca92a61862.tar.gz"));
        assert!(urls.iter().all(|u| u.1.is_none()), "no token goes with a pack: {urls:?}");
        assert!(install.custom_nodes_dir().join("ComfyUI-LTXVideo").is_dir());
        // the required pack refused: the install stops there
        let _ = std::fs::remove_dir_all(install.custom_nodes_dir());
        install
            .save_state(&State {
                version: spec::VERSION,
                backend: Backend::Cpu,
                done: before_packs(),
                ..State::default()
            })
            .unwrap();
        let mut tools = Counting::new(u64::MAX);
        tools.refused = Some("ComfyUI-LTXVideo");
        let (tx, rx) = mpsc::channel();
        install_with(&install, Backend::Cpu, &tx, &Arc::new(AtomicBool::new(false)), &tools);
        assert!(
            matches!(events(&rx).last(), Some(Event::Failed(_))),
            "a required pack that cannot be fetched stops the install"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A folder that is not ours is refused before anything is written or removed; a pack folder
    /// already there is replaced by a swap next to it, with nothing of the swap left behind.
    #[test]
    fn foreign_folders_are_refused_and_packs_swapped_in_place() {
        let root = temp("foreign");
        std::fs::write(root.join("README.txt"), "mine").unwrap();
        let p = root_problem(&root).unwrap();
        assert!(p.contains("already holds files") && p.contains("README.txt"), "{p}");
        let install = Install::managed(&root);
        let tools = Counting::new(u64::MAX);
        let (tx, rx) = mpsc::channel();
        install_with(&install, Backend::Cpu, &tx, &Arc::new(AtomicBool::new(false)), &tools);
        assert!(matches!(events(&rx).last(), Some(Event::Failed(e)) if e.contains("already holds files")));
        assert!(
            !install.state_path().exists() && tools.fetches.load(Ordering::Relaxed) == 0,
            "nothing written, nothing fetched"
        );
        assert!(matches!(uninstall(&install), Err(e) if e.contains("no state.json")));
        assert!(root.join("README.txt").is_file());
        assert_eq!(root_problem(&root.join("new")), None, "a folder to be made");
        assert_eq!(root_problem(&temp("empty")), None, "an empty one");
        std::fs::write(root.join("state.json"), "{}").unwrap();
        assert_eq!(root_problem(&root), None, "one of ours");
        let _ = std::fs::remove_dir_all(&root);
        let root = temp("swap");
        let install = Install::managed(&root);
        let before_packs: Vec<String> = MANAGED.iter().take_while(|s| **s != "packs").map(|s| s.to_string()).collect();
        install
            .save_state(&State {
                version: spec::VERSION,
                backend: Backend::Cpu,
                done: before_packs,
                ..State::default()
            })
            .unwrap();
        let nodes = install.custom_nodes_dir();
        std::fs::create_dir_all(nodes.join("ComfyUI-LTXVideo")).unwrap();
        std::fs::write(nodes.join("ComfyUI-LTXVideo").join("mine.py"), "x").unwrap();
        let tools = Counting::new(u64::MAX);
        let (tx, rx) = mpsc::channel();
        install_with(&install, Backend::Cpu, &tx, &Arc::new(AtomicBool::new(false)), &tools);
        assert_eq!(events(&rx).last(), Some(&Event::Done));
        assert!(
            nodes.join("ComfyUI-LTXVideo").is_dir() && !nodes.join("ComfyUI-LTXVideo").join("mine.py").exists(),
            "replaced"
        );
        let mut left: Vec<String> = std::fs::read_dir(&nodes)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        left.sort();
        assert_eq!(left, ["ComfyUI-LTXVideo"], "the pack, and nothing of the swap left behind");
        let _ = std::fs::remove_dir_all(&root);
    }
}
