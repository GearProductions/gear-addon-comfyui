mod comfy;
mod comfy_server;
mod config;
mod erase;
mod matte;
mod panel;
mod shot;
mod workflow;

fn config_dir() -> std::path::PathBuf {
    use std::{env, path::PathBuf};
    if let Some(dir) = env::var_os("GEAR_COMFYUI_HOME") {
        return dir.into();
    }
    #[cfg(windows)]
    let base = PathBuf::from(env::var_os("LOCALAPPDATA").unwrap()).join("Gear");
    #[cfg(target_os = "macos")]
    let base = PathBuf::from(env::var_os("HOME").unwrap()).join("Library/Application Support/Gear");
    #[cfg(not(any(windows, target_os = "macos")))]
    let base = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").unwrap()).join(".local/share"))
        .join("gear");
    base.join("comfyui")
}

use comfy_server::control::Action;
use gear_addon_live::program::{CommandError, Program};
fn main() {
    let workflows = workflow::Workflows::new();
    let library = workflows.0.clone();
    let mut panel = None;
    Program::new("ComfyUI", env!("CARGO_PKG_VERSION"))
        .command("server_status", |_, app| Action::Status.run(app))
        .command("server_start", |args, app| {
            let reserve = args["reserve_gb"]
                .as_f64()
                .ok_or_else(|| CommandError::bad_argument("Give reserve_gb in GB"))?;
            Action::Start(reserve).run(app)
        })
        .command("server_stop", |args, app| Action::Stop(args["force"] == true).run(app))
        .command("unload", |_, app| Action::Unload.run(app))
        .task(matte::task(), matte::run)
        .task(erase::task(), erase::run)
        .tasks(workflows)
        .panel("server", move |ui, app| {
            let panel = panel.get_or_insert_with(panel::Panel::new);
            panel.show(ui, app, &library)
        })
        .targets(config::targets)
        .jobs_at_once(1)
        .run()
}
