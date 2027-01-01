//! Only panel gestures can install software, manage credentials or change permission.
use crate::{
    comfy_server::{
        check,
        control::Action,
        hf,
        layout::{self, Install},
        models::{self, human_size, Probe},
        secrets, server, spec, steps, Backend, Cancel, Event, Sink,
    },
    config::Config,
    workflow::{
        library::{Library, Origin},
        manifest::{param_from_widget, Manifest},
    },
};
use gear_addon_live::{
    egui::{self, Ui},
    program::App,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{atomic::Ordering, mpsc, Arc, Mutex},
    thread,
    time::Duration,
};

enum Update {
    Message(String),
    Sizes(BTreeMap<String, Probe>),
    Check(check::Readiness),
}
struct Work {
    thread: thread::JoinHandle<Result<Update, String>>,
    events: mpsc::Receiver<Event>,
    cancel: Cancel,
}
pub struct Panel {
    tab: usize,
    config: Config,
    reserve_gb: f64,
    token: String,
    name: String,
    address: String,
    message: String,
    log: Vec<String>,
    confirm: bool,
    probes: BTreeMap<String, Probe>,
    readiness: Option<check::Readiness>,
    work: Option<Work>,
}

impl Panel {
    pub fn new() -> Self {
        let (mut config, message) = match Config::read() {
            Ok(c) => (c, String::new()),
            Err(e) => (Config::default(), e),
        };
        if config.folder.is_empty() {
            config.folder = Install::default_root().display().to_string()
        }
        Self {
            tab: 0,
            config,
            reserve_gb: 0.,
            token: String::new(),
            name: String::new(),
            address: String::new(),
            message,
            log: vec![],
            confirm: false,
            probes: BTreeMap::new(),
            readiness: None,
            work: None,
        }
    }
    fn start(&mut self, work: impl FnOnce(Sink, Cancel) -> Result<Update, String> + Send + 'static) {
        if self.work.is_some() {
            return;
        }
        self.message = "Working…".into();
        self.log.clear();
        let (tx, events) = mpsc::channel();
        let cancel = Cancel::default();
        let flag = cancel.clone();
        self.work = Some(Work {
            thread: thread::spawn(move || work(tx, flag)),
            events,
            cancel,
        });
    }
    fn progress(&mut self, ui: &mut Ui) {
        if let Some(work) = &self.work {
            let finished = work.thread.is_finished();
            for event in work.events.try_iter() {
                match event {
                    Event::Step { name, index, count } => self.message = format!("{} of {count} · {name}", index + 1),
                    Event::Progress { done, total, rate } => {
                        self.message = format!(
                            "{} of {} · {}/s",
                            human_size(done),
                            total.map(human_size).unwrap_or_else(|| "unknown".into()),
                            human_size(rate as u64)
                        )
                    }
                    Event::Line(line) => {
                        if self.log.len() >= 100 {
                            self.log.remove(0);
                        }
                        self.log.push(line)
                    }
                    Event::Done => self.message = "Installed".into(),
                    Event::Failed(s) => self.message = s,
                    Event::Cancelled => self.message = "Cancelled".into(),
                }
            }
            if finished {
                let work = self.work.take().unwrap();
                match work.thread.join() {
                    Ok(Ok(Update::Message(s))) if s.is_empty() => {}
                    Ok(Err(s)) | Ok(Ok(Update::Message(s))) => self.message = s,
                    Ok(Ok(Update::Sizes(p))) => {
                        self.probes = p;
                        self.message = "Checked model sizes and access".into()
                    }
                    Ok(Ok(Update::Check(r))) => {
                        self.readiness = Some(r);
                        self.message = "Checked the server".into()
                    }
                    Err(_) => self.message = "The operation stopped unexpectedly".into(),
                }
            } else {
                ui.ctx().request_repaint_after(Duration::from_millis(150));
                if ui.button("Cancel").clicked() {
                    work.cancel.store(true, Ordering::Relaxed)
                }
            }
        }
        ui.label(&self.message);
        if !self.log.is_empty() {
            ui.collapsing("Installation log", |ui| {
                ui.monospace(self.log.join("\n"));
            });
        }
    }
    pub fn show(&mut self, ui: &mut Ui, app: &App, lib: &Arc<Mutex<Library>>) {
        ui.horizontal_wrapped(|ui| {
            for (i, label) in ["Local server", "Targets", "Models", "Workflows"].iter().enumerate() {
                if ui.selectable_value(&mut self.tab, i, *label).changed() {
                    self.confirm = false;
                    self.token.clear();
                }
            }
        });
        ui.separator();
        egui::ScrollArea::vertical().show(ui, |ui| {
            self.progress(ui);
            ui.add_enabled_ui(self.work.is_none(), |ui| {
                let result = match self.tab {
                    0 => self.local(ui, app),
                    1 => self.targets(ui, app),
                    2 => self.models(ui, &mut lib.lock().unwrap()),
                    _ => self.workflows(ui, app, &mut lib.lock().unwrap()),
                };
                if let Err(e) = result {
                    self.message = e
                }
            });
        });
    }

    fn save(&mut self, app: &App) -> Result<(), String> {
        self.config.servers = Config::read()?.servers;
        self.config.save()?;
        app.tasks_changed();
        self.message = "Settings saved".into();
        Ok(())
    }

    fn local(&mut self, ui: &mut Ui, app: &App) -> Result<(), String> {
        ui.heading("ComfyUI");
        ui.label("Use a separate installation or link an existing one. ComfyUI and its models have their own licences.");
        let c = &mut self.config;
        ui.checkbox(&mut c.linked, "Link an existing ComfyUI installation");
        ui.label("Folder");
        ui.text_edit_singleline(&mut c.folder);
        if c.linked {
            if ui.button("Find ComfyUI and Python in this folder").clicked() {
                let (dir, python) = layout::detect_linked(Path::new(&c.folder))?;
                c.folder = dir.display().to_string();
                c.python = python.display().to_string();
            }
            ui.label("Python executable");
            ui.text_edit_singleline(&mut c.python);
            ui.label("Installing replaces the LTXVideo pack and installs its requirements in this environment.");
        } else {
            ui.label(format!(
                "ComfyUI {} · Python {} · uv {}",
                spec::COMFYUI_TAG,
                spec::PYTHON,
                spec::UV_VERSION
            ));
        }
        let backend = *c.backend.get_or_insert_with(Backend::default_for_this_machine);
        ui.horizontal(|ui| {
            for b in [Backend::Cuda, Backend::Mps, Backend::Cpu] {
                ui.selectable_value(&mut c.backend, Some(b), b.name());
            }
        });
        ui.label(format!(
            "Allow {} for the software plus space for models and clips.",
            human_size(steps::needed_disk_bytes(backend))
        ));
        ui.horizontal(|ui| {
            let port = c.port.get_or_insert(8188);
            ui.label("Port");
            ui.add(egui::DragValue::new(port).range(1..=65535));
            if ui.button("Find free port").clicked() {
                *port = server::free_port(*port);
            }
        });
        ui.checkbox(&mut c.listen_all, "Accept connections from other computers");
        if c.listen_all {
            ui.label("Anyone who can reach this port can run jobs. Use only on a trusted network.");
        }
        ui.label("Additional models folders, one per line");
        ui.text_edit_multiline(&mut c.extra_models);
        let install = self.config.install();
        ui.label(match install.status() {
            layout::Status::Installed { update_available: true, .. } => "Update available".into(),
            layout::Status::Installed { .. } => "Installed".into(),
            layout::Status::Incomplete { next } => format!("Resume from {next}"),
            layout::Status::NotInstalled if install.is_linked() => "Linked · node packs optional".into(),
            layout::Status::NotInstalled => "Not installed".into(),
        });
        if ui.button("Save settings").clicked() {
            self.save(app)?
        }
        let setup = ui.button("Install, resume or update").clicked();
        let packs = ui.button("Reinstall node packs").clicked();
        if setup || packs {
            if !install.root.is_absolute() {
                return Err("Enter an absolute installation folder".into());
            }
            if install.is_linked() && (!install.comfy_dir().join("main.py").is_file() || !install.venv_python().is_file()) {
                return Err("Check the linked folder and Python executable".into());
            }
            self.save(app)?;
            self.start(move |tx, cancel| {
                if server::tracked(&install).is_some() {
                    return Err("Stop the server before installing".into());
                }
                if packs {
                    let mut state = install.state().ok_or("Install the server first")?;
                    state.done.retain(|d| d != "packs");
                    install.save_state(&state).map_err(|e| e.to_string())?;
                }
                steps::install(&install, backend, tx, cancel);
                Ok(Update::Message(String::new()))
            });
            return Ok(());
        }
        ui.horizontal(|ui| {
            ui.label("Graphics memory to reserve (GB)");
            ui.add(egui::DragValue::new(&mut self.reserve_gb).speed(0.1).range(0.0..=f64::MAX));
        });
        let action = if ui.button("Start server").clicked() {
            self.save(app)?;
            Some(Action::Start(self.reserve_gb))
        } else if ui.button("Stop server").clicked() {
            Some(Action::Stop(false))
        } else if ui.button("Stop a server that does not answer").clicked() {
            Some(Action::Stop(true))
        } else if ui.button("Check status").clicked() {
            Some(Action::Status)
        } else if ui.button("Unload models and free memory").clicked() {
            Some(Action::Unload)
        } else {
            None
        };
        if let Some(action) = action {
            let app = app.clone();
            self.start(move |_, _| {
                let reply = action.run(&app).map_err(|e| e.to_string())?;
                Ok(Update::Message(reply["message"].as_str().unwrap().into()))
            });
        }
        ui.collapsing("Server log", |ui| {
            ui.monospace(server::tail_log(&server::log_path(&install), 40));
        });
        if !install.is_linked() {
            ui.collapsing("Remove software", |ui| {
                ui.checkbox(&mut self.confirm, "Remove this installation and logs. Keep models and clips.");
                if ui.add_enabled(self.confirm, egui::Button::new("Remove")).clicked() {
                    self.confirm = false;
                    self.start(move |_, _| {
                        steps::uninstall(&install)?;
                        Ok(Update::Message("Software removed".into()))
                    });
                }
            });
        }
        Ok(())
    }

    fn targets(&mut self, ui: &mut Ui, app: &App) -> Result<(), String> {
        ui.heading("Servers");
        ui.label("Jobs run locally by default. Allowing a named server lets it receive your pictures.");
        let mut check = None;
        if ui.button("Check local server").clicked() {
            check = Some(self.config.local_address())
        }
        let mut remove = None;
        let previous = self.config.servers.clone();
        let mut changed = false;
        for (i, s) in self.config.servers.iter_mut().enumerate() {
            ui.separator();
            ui.strong(&s.id);
            ui.label(&s.address);
            ui.horizontal(|ui| {
                changed |= ui.checkbox(&mut s.allowed, "Allow sending pictures outside").changed();
                if ui.button("Check").clicked() {
                    check = Some(s.address.clone())
                }
                if ui.button("Remove").clicked() {
                    remove = Some(i)
                }
            });
        }
        if let Some(i) = remove {
            self.config.servers.remove(i);
            changed = true;
        }
        ui.separator();
        ui.label("New server name");
        ui.text_edit_singleline(&mut self.name);
        ui.label("Address including http:// or https://");
        ui.text_edit_singleline(&mut self.address);
        if ui.button("Add server").clicked() {
            self.config.add_server(&self.name, &self.address)?;
            self.name.clear();
            self.address.clear();
            changed = true;
        }
        if changed {
            let mut latest = Config::read()?;
            if previous != latest.servers {
                self.config.servers = latest.servers;
                return Err("The servers changed in another panel. Review the current list.".into());
            }
            latest.servers = self.config.servers.clone();
            latest.save()?;
            app.tasks_changed();
        }
        if let Some(url) = check {
            self.readiness = None;
            self.start(move |_, _| check::readiness(&url, &mut Library::from_env()).map(Update::Check));
        }
        if let Some(r) = &self.readiness {
            ui.separator();
            ui.strong(format!("ComfyUI {} · {}", r.version, r.device));
            for pack in &r.packs_missing {
                ui.label(format!("Missing pack · {pack}"));
            }
            for w in &r.workflows {
                let state = if w.ready() {
                    "ready".into()
                } else {
                    format!(
                        "missing {}",
                        w.missing_nodes.iter().chain(&w.missing_models).cloned().collect::<Vec<_>>().join(", ")
                    )
                };
                ui.label(format!("{} {} · {state}", w.name, w.pipeline));
            }
        }
        Ok(())
    }

    fn models(&mut self, ui: &mut Ui, lib: &mut Library) -> Result<(), String> {
        ui.heading("Hugging Face");
        ui.label("Use a read token. Accept each gated model’s licence on its repository page.");
        ui.monospace(hf::TOKENS_PAGE);
        ui.add(egui::TextEdit::singleline(&mut self.token).password(true).hint_text("Read token"));
        if ui.button("Store in system keychain").clicked() {
            if !secrets::keychain_available() {
                return Err("Unlock the system keychain first".into());
            }
            secrets::store_hf_token(&std::mem::take(&mut self.token))?;
            self.message = "Token stored".into();
            self.probes.clear();
        }
        if ui.button("Check saved token").clicked() {
            self.start(|_, _| {
                let token = secrets::hf_token().ok_or("No token in the system keychain")?;
                hf::whoami(&token)?;
                Ok(Update::Message("Hugging Face accepted the token".into()))
            })
        }
        if ui.button("Forget token").clicked() {
            secrets::forget_hf_token()?;
            self.token.clear();
            self.probes.clear();
            self.message = "Token removed".into();
        }
        ui.separator();
        let root = self.config.install().models_dir();
        let mut roots = vec![root.clone()];
        roots.extend(
            self.config
                .extra_models
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
        );
        ui.label(format!("Download to {}", root.display()));
        let files = models::all(lib);
        if ui.button("Check sizes and licences").clicked() {
            self.start(move |_, cancel| {
                let mut probes = BTreeMap::new();
                let token = secrets::hf_token();
                for f in files.into_iter().filter(|f| !f.url.is_empty()) {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    probes.insert(f.key(), models::probe(&f, token.as_deref()));
                }
                Ok(Update::Sizes(probes))
            });
            return Ok(());
        }
        for f in files {
            ui.separator();
            ui.strong(f.key());
            ui.label(f.needed_by.join(", "));
            if let Some(repo) = &f.repo {
                ui.label("Licence and access");
                ui.monospace(hf::licence_page(repo));
            } else if !f.url.is_empty() {
                ui.monospace(&f.url);
            }
            if let Some(path) = models::locate(&f, &roots) {
                ui.label(format!("Installed · {}", human_size(path.metadata().map_or(0, |m| m.len()))));
                continue;
            }
            if f.url.is_empty() {
                ui.label(format!("No download address. Put {} in the models folder by hand.", f.key()));
                continue;
            }
            if let Some(p) = self.probes.get(&f.key()) {
                let access = match &p.access {
                    hf::Access::Granted => "Access granted",
                    hf::Access::Public => "Public",
                    hf::Access::NeedsToken => "Read token required",
                    hf::Access::NeedsLicence => "Accept the licence first",
                    hf::Access::BadToken => "Replace the token",
                    hf::Access::Unknown(s) => s.as_str(),
                };
                ui.label(format!(
                    "{} · {access}",
                    p.size.or(f.size).map(human_size).unwrap_or_else(|| "Size unknown".into())
                ));
            } else if let Some(size) = f.size {
                ui.label(human_size(size));
            }
            if ui.button("Download").clicked() {
                if !self.config.install().state_path().is_file() {
                    return Err("Install or link the local server first".into());
                }
                self.start(move |tx, cancel| {
                    let token = secrets::hf_token();
                    models::download(&f, &root, token.as_deref(), &tx, &cancel).map_err(|e| e.to_string())?;
                    Ok(Update::Message(format!(
                        "Downloaded {}. Restart the server to refresh its model list.",
                        f.key()
                    )))
                });
                break;
            }
        }
        Ok(())
    }

    fn workflows(&mut self, ui: &mut Ui, app: &App, lib: &mut Library) -> Result<(), String> {
        ui.heading("Workflow folders");
        ui.monospace(lib.user_dir().display().to_string());
        ui.label("Import JSON from the host or put a preset folder here. Copy a preset before editing it.");
        if ui.button("Rescan").clicked() {
            lib.refresh();
            app.tasks_changed()
        }
        ui.label(format!("{} folders", lib.all().len()));
        for (dir, why) in lib.errors() {
            ui.label(format!("{} · {why}", dir.display()));
        }
        let mut copy = None;
        let mut add = None;
        for w in lib.list() {
            ui.collapsing(format!("{} · {} {}", w.name, w.origin.name(), w.version), |ui| {
                ui.label(&w.description);
                if let Some(s) = &w.readme {
                    ui.label(s);
                }
                if w.discovered {
                    ui.label("Settings inferred from the graph");
                }
                if w.origin != Origin::User && ui.button("Copy to my workflows").clicked() {
                    copy = Some(w.id.clone())
                }
                for (pipeline, label, about) in w.pipelines() {
                    let wf = w.for_pipeline(&pipeline);
                    let m = &wf.manifest;
                    ui.strong(label);
                    ui.label(about);
                    for p in m.shown_params(&[]) {
                        let range = if p.ty.is_numeric() {
                            let (lo, hi) = p.range();
                            format!(" · {lo}–{hi}")
                        } else {
                            String::new()
                        };
                        ui.label(format!("{} · {}{range}", p.label(), p.default_text())).on_hover_text(&p.help);
                    }
                    if w.origin != Origin::User {
                        continue;
                    }
                    ui.push_id((&w.id, &pipeline), |ui| {
                        ui.collapsing("Add a setting", |ui| {
                            let taken = m.all_params(&[]).iter().map(|p| p.name.clone()).collect::<Vec<_>>();
                            for widget in Manifest::skeleton(&wf.graph) {
                                let bound = |node: &str, field: &str| node == widget.node && field == widget.field;
                                if m.params.iter().any(|p| bound(&p.node, &p.field))
                                    || m.inputs.iter().any(|i| bound(&i.node, &i.field))
                                    || m.outputs.iter().any(|o| bound(&o.node, &o.dir_field))
                                    || m.frames.length.as_ref().is_some_and(|f| bound(&f.node, &f.field))
                                {
                                    continue;
                                }
                                if ui.button(format!("{} · {} · {}", widget.node, widget.title, widget.field)).clicked() {
                                    add = Some((
                                        w.dir.clone(),
                                        w.file_manifest.clone(),
                                        pipeline.clone(),
                                        param_from_widget(&widget, &taken),
                                    ));
                                }
                            }
                        });
                    });
                }
            });
        }
        if let Some(id) = copy {
            lib.copy_to_user(&id)?;
            self.message = "Copied to your workflows".into();
            app.tasks_changed()
        }
        if let Some((dir, m, pipeline, p)) = add {
            Manifest::add_param(&dir, &m, &pipeline, &p)?;
            lib.refresh();
            app.tasks_changed();
            self.message = format!("Added {}", p.label())
        }
        Ok(())
    }
}
