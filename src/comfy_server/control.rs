//! The panel and headless commands control the same local server.
use super::{
    layout,
    server::{self, Launch, Running},
    Backend,
};
use crate::{
    comfy::{fnv, Client},
    config::{reachable, Config},
    config_dir,
};
use gear_addon_live::{program::App, CommandError, CommandResult};
use serde_json::{json, Value};
use std::{fs::File, path::PathBuf};

pub enum Action {
    Status,
    Start(f64),
    /// Also when the server no longer answers.
    Stop(bool),
    Unload,
}

// A job may be uploading or between passes and invisible to /queue.
// Applications share this lock until the last job on the address finishes.
pub fn lock(address: &str, shared: bool) -> Result<File, CommandError> {
    let dir = config_dir().join("locks");
    let file = std::fs::create_dir_all(&dir)
        .and_then(|_| {
            File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join(format!("{:016x}", fnv(address))))
        })
        .map_err(|e| e.to_string())?;
    if shared { file.try_lock_shared() } else { file.try_lock() }.map_err(|_| busy())?;
    Ok(file)
}

fn busy() -> CommandError {
    CommandError::new("server_busy", "The server is in use").hint("Wait for running and queued jobs to finish")
}

fn require_idle(client: &Client) -> Result<(), CommandError> {
    if !client.idle().map_err(|e| CommandError::new("queue_unknown", e))? {
        return Err(busy());
    }
    Ok(())
}

pub fn unload(address: &str) -> CommandResult {
    let _lock = lock(address, false)?;
    let client = Client::control(address)?;
    require_idle(&client)?;
    let requested = client.free()?;
    Ok(json!({"requested": requested, "message": "Asked ComfyUI to unload models and free memory"}))
}

fn status(cfg: &Config, running: Option<&Running>, stats: &Value) -> Value {
    let ready = stats.is_object();
    let owner = if running.is_some() { Some("addon") } else { ready.then_some("external") };
    let open = reachable(running, ready.then_some(stats));
    let address = cfg.local_address();
    let state = match (ready, running) {
        (true, _) => "Ready",
        (false, Some(_)) => "Starting or not responding",
        _ => "Stopped",
    };
    let access = match (owner, open) {
        (None, _) => "",
        (_, true) => " · Open to the network or unknown",
        _ => " · Local only",
    };
    let mut result = json!({
        "installed": matches!(cfg.install().status(), layout::Status::Installed { .. }),
        "linked": cfg.linked,
        "running": owner.is_some(),
        "ready": ready,
        "started_by": owner,
        "address": address,
        "open_to_network": open,
        "reserve_gb": running.map(|r| r.reserve_gb),
        "uptime_seconds": running.map(|r| r.uptime().as_secs()),
        "message": format!("{state} · {address}{access}"),
    });
    if let Some(bytes) = stats["devices"][0]["vram_free"].as_u64() {
        result["vram_free"] = json!(bytes);
    }
    if let Some(models) = stats.get("loaded_models") {
        result["loaded_models"] = models.clone();
    }
    result
}

fn start(cfg: &Config, reserve_gb: f64) -> Result<Running, CommandError> {
    let install = cfg.install();
    if !install.root.is_absolute() || !install.venv_python().is_absolute() {
        return Err("Choose an absolute installation folder and Python path".into());
    }
    let backend = cfg.backend.unwrap_or_else(Backend::default_for_this_machine);
    if !cfg.linked {
        let layout::Status::Installed { backend: installed, .. } = install.status() else {
            return Err("Complete the installation first".into());
        };
        if backend != installed {
            return Err("Run Install for the selected backend first".into());
        }
    }
    if let Some(other) = server::tracked(&install) {
        return Err(
            CommandError::new("port_changed", format!("This installation is running on port {}", other.port))
                .hint("Select that port to control the server"),
        );
    }
    let extra: Vec<_> = cfg
        .extra_models
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    if cfg.linked {
        // ComfyUI scans the base directory before it loads the extra paths.
        for dir in [
            install.home().join("custom_nodes"),
            install.input_dir(),
            install.output_dir(),
            install.temp_dir(),
            install.user_dir(),
        ] {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
    }
    install.write_model_paths(&extra)?;
    let launch = Launch {
        port: cfg.port.unwrap_or(8188),
        listen_all: cfg.listen_all,
        backend,
        reserve_gb,
    };
    Ok(server::start(&install, &launch)?)
}

impl Action {
    pub fn run(self, app: &App) -> CommandResult {
        let cfg = Config::read()?;
        let result = self.execute(&cfg)?;
        if matches!(self, Self::Start(_) | Self::Stop(_)) {
            app.tasks_changed();
        }
        Ok(result)
    }

    fn execute(&self, cfg: &Config) -> CommandResult {
        let address = cfg.local_address();
        let client = Client::control(&address)?;
        let external = || CommandError::new("not_owned", "This add-on did not start this server");
        match *self {
            Self::Status => Ok(status(cfg, cfg.running().as_ref(), &client.check().unwrap_or_default())),
            Self::Start(reserve) => {
                if !reserve.is_finite() || reserve < 0. {
                    return Err(CommandError::bad_argument("reserve_gb must be a non-negative number"));
                }
                if let Some(r) = cfg.running() {
                    if r.reserve_gb < reserve {
                        return Err(
                            CommandError::new("reserve_too_low", format!("The running server reserves only {} GB", r.reserve_gb))
                                .hint("When the server is idle, stop it and start it with more memory reserved"),
                        );
                    }
                    return Ok(status(cfg, Some(&r), &client.check().unwrap_or_default()));
                }
                let _lock = lock(&address, false)?;
                if client.check().is_ok() {
                    return Err(external());
                }
                let r = start(cfg, reserve)?;
                Ok(status(cfg, Some(&r), &Value::Null))
            }
            Self::Stop(force) => {
                let _lock = lock(&address, false)?;
                let r = cfg.running().ok_or_else(external)?;
                match require_idle(&client) {
                    Err(e) if e.code == "queue_unknown" && !force => {
                        return Err(e.hint("It may be loading or very busy. If it does not answer for long, stop it with force"));
                    }
                    Err(e) if e.code != "queue_unknown" => return Err(e),
                    _ => r.stop()?,
                }
                Ok(json!({"stopped": true, "message": "Stopped"}))
            }
            Self::Unload => unload(&address),
        }
    }
}
