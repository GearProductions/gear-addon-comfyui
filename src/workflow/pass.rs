use super::graph::LiveModels;
use super::manifest::{FileKind, Manifest};
use crate::comfy::{self, Client};
use crate::comfy_server::control;
use crate::config::{open_to_network, unavailable, Config};
use gear_addon_live::{
    program::{Code, Fault, Job, Message, Stage, Task},
    SettingSpec,
};
use serde_json::Value;
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Pictures stay here unless the application says otherwise. Clips go to the server a person allowed.
pub fn settings(task: Task, still: bool) -> Task {
    task.setting(SettingSpec::toggle("local_only", "Only this computer", still))
        .setting(SettingSpec::toggle("unload_after", "Unload models after the job", false).extra())
}

fn exposed(reason: &str) -> Fault {
    Fault::new(
        Code::Unavailable,
        Message::new("server_open_to_network", reason, Value::Null),
        "Turn off “Accept connections from other computers” in the ComfyUI panel and restart the server on loopback only",
    )
}

pub struct Folder {
    pub name: String,
    owned: Vec<PathBuf>,
    lock: Option<std::fs::File>,
    unload: Option<String>,
}

impl Folder {
    pub fn connect(job: &Job) -> Result<(Client, Self), Fault> {
        let cfg = Config::read().map_err(unavailable)?;
        let id = &job.target().unwrap().id;
        let local_only = job.toggle("local_only");
        if local_only && id != "local" {
            return Err(unavailable("This job is limited to the local server"));
        }
        let client = cfg.client(id)?;
        let lock = control::lock(client.url(), true).map_err(|e| unavailable(e.to_string()))?;
        let running = if id == "local" { cfg.running() } else { None };
        let stats = client.system_stats().map_err(|e| if local_only { exposed(&e) } else { unavailable(e) })?;
        let Some(stats) = stats else {
            let fault = unavailable(comfy::UNREACHABLE);
            return Err(if id == "local" {
                fault.fix("Start the server in the ComfyUI panel")
            } else {
                fault
            });
        };
        if local_only && open_to_network(running.as_ref().map(|r| r.listen_all), &stats) {
            return Err(exposed("ComfyUI may accept connections from other computers"));
        }
        let install = cfg.install();
        let mut folder = Self::new(running.as_ref().map(|_| &install));
        folder.lock = Some(lock);
        folder.unload = job.toggle("unload_after").then(|| client.url().to_owned());
        Ok((client, folder))
    }

    fn new(local: Option<&crate::comfy_server::layout::Install>) -> Self {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let name = format!("gear/{}-{}", std::process::id(), now.as_nanos());
        let mut owned = Vec::new();
        if let Some(install) = local {
            for base in [install.input_dir(), install.output_dir()] {
                let path = base.join(&name);
                // Only remove folders we created exclusively for this job.
                if std::fs::create_dir_all(base.join("gear")).is_ok() && std::fs::create_dir(&path).is_ok() {
                    owned.push(path);
                }
            }
        }
        Self {
            name,
            owned,
            lock: None,
            unload: None,
        }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        for dir in &self.owned {
            let _ = std::fs::remove_dir_all(dir);
        }
        drop(self.lock.take());
        if let Some(address) = &self.unload {
            // Cleanup must preserve the original outcome, including cancellation.
            let _ = control::unload(address);
        }
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Query {
    Folder(String),
    Node(String),
}

fn folder_alias(folder: &str) -> Option<&'static str> {
    match folder {
        "clip" => Some("text_encoders"),
        "text_encoders" => Some("clip"),
        "unet" => Some("diffusion_models"),
        "diffusion_models" => Some("unet"),
        _ => None,
    }
}

/// Shared only while checking one job and suggesting a working pipeline if it fails.
#[derive(Default)]
pub struct ServerInfo {
    pub nodes: Value,
    pub models: LiveModels,
    asked: BTreeSet<Query>,
}

impl ServerInfo {
    pub fn load(&mut self, client: &Client, graph: &Value, m: &Manifest, go: impl Fn() -> Result<(), Fault> + Sync) -> Result<(), Fault> {
        let server = &m.server;
        let still = m.is_still();
        let files = server
            .models
            .iter()
            .chain(server.alternates.keys())
            .chain(server.alternates.values().flatten());
        let mut queries = VecDeque::new();
        for file in files {
            if let Some((folder, _)) = file.split_once(['/', '\\']) {
                queries.push_back(Query::Folder(folder.into()));
            } else if still {
                return Err("Expected a model folder and file name".into());
            }
        }
        for node in graph.as_object().into_iter().flat_map(|o| o.values()) {
            if let Some(class) = node["class_type"].as_str().filter(|s| !s.is_empty()) {
                queries.push_back(Query::Node(class.into()));
            }
        }
        queries.extend(server.nodes.iter().cloned().map(Query::Node));
        queries.retain(|q| self.asked.insert(q.clone()));
        if self.nodes.is_null() {
            self.nodes = serde_json::json!({});
        }
        // More at once gain little, and a server or proxy that accepts few connections refuses the rest.
        let count = queries.len().min(4);
        let pending = Mutex::new(queries);
        let result = Mutex::new(self);
        let ask = |query| -> Result<(), Fault> {
            go()?;
            match query {
                Query::Node(name) => {
                    if let Some(info) = client.object_info(&name).map_err(unavailable)? {
                        result.lock().unwrap().nodes[name] = info;
                    }
                }
                Query::Folder(folder) => {
                    let mut files = client.models_in(&folder).map_err(unavailable)?;
                    if let Some(alias) = folder_alias(&folder).filter(|_| files.is_none()) {
                        go()?;
                        files = client.models_in(alias).map_err(unavailable)?;
                    }
                    // Still loaders need the server's spelling and a live precision match.
                    if still {
                        result.lock().unwrap().models.insert(folder, files.unwrap_or_default());
                    } else if let Some(files) = files {
                        let files = files.into_iter().map(|s| s.replace('\\', "/")).collect();
                        result.lock().unwrap().models.insert(folder, files);
                    }
                }
            }
            Ok(())
        };
        let worker = || loop {
            let Some(query) = pending.lock().unwrap().pop_front() else {
                return Ok(());
            };
            if let Err(e) = ask(query) {
                pending.lock().unwrap().clear();
                return Err(e);
            }
        };
        thread::scope(|scope| {
            let workers: Vec<_> = (0..count).map(|_| scope.spawn(worker)).collect();
            for worker in workers {
                worker.join().unwrap()?;
            }
            go()
        })
    }
}

pub fn submit(job: &Job, client: &Client, graph: &Value, folder: &str) -> Result<String, Fault> {
    job.go()?;
    let id = client.submit(graph, folder)?;
    let cancel = client.clone();
    let prompt = id.clone();
    job.on_cancel(move || cancel.cancel(&[prompt]));
    Ok(id)
}

pub fn wait(job: &Job, client: &Client, id: &str, label: &str) -> Result<Value, Fault> {
    let entry = poll_until_done(
        client,
        id,
        Duration::from_millis(500),
        &mut || job.go().map_err(|e| e.to_string()),
        &mut |p| {
            let (stage, message) = match p {
                Poll::Retrying { failures, error } => (Stage::Waiting, format!("{error}. Retrying ({failures}/{POLL_FAILURES})")),
                Poll::Waiting { behind: Some(n), .. } => (Stage::Waiting, format!("{n} jobs ahead")),
                Poll::Waiting { elapsed, .. } => (Stage::Running, format!("{label} ({elapsed:.0} s)")),
            };
            let _ = job.progress(stage, 0, 0, message);
        },
    );
    if job.toggle("unload_after") && job.go().is_err() {
        // The cancel hook runs on another thread. Give our prompt time to leave the queue.
        if let Ok(probe) = Client::control(client.url()) {
            let until = Instant::now() + Duration::from_secs(2);
            while Instant::now() < until && matches!(probe.queue_position(id), Ok(Some(_))) {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
    let entry = entry?;
    comfy::history_outcome(&entry)?;
    Ok(entry)
}
/// Name of frame `i` of an uploaded sequence, and of the server's output files: `f_00000.exr`.
pub fn frame_name(i: usize, ext: &str) -> String {
    format!("f_{i:05}.{ext}")
}

/// Reuse three scratch files so encoding and uploads can overlap even on long shots.
pub struct Uploads<'a> {
    job: &'a Job,
    client: &'a Client,
    pending: VecDeque<JoinHandle<Result<(), Fault>>>,
    slot: usize,
}

impl<'a> Uploads<'a> {
    pub fn new(job: &'a Job, client: &'a Client) -> Self {
        Self {
            job,
            client,
            pending: VecDeque::new(),
            slot: 0,
        }
    }

    pub fn send(&mut self, dir: &str, i: usize, ext: &str, write: impl FnOnce(&Path) -> Result<(), Fault>) -> Result<(), Fault> {
        const LIMIT: usize = 3;
        if self.pending.len() == LIMIT {
            self.join_one()?;
        }
        self.job.go()?;
        let path = self.job.temp().join(format!("send-{}.{ext}", self.slot));
        self.slot = (self.slot + 1) % LIMIT;
        write(&path)?;
        self.job.go()?;
        let client = self.client.clone();
        let dir = dir.to_owned();
        let name = frame_name(i, ext);
        self.pending
            .push_back(thread::Builder::new().spawn(move || client.upload_file(&path, &name, &dir))?);
        Ok(())
    }

    fn join_one(&mut self) -> Result<(), Fault> {
        self.pending.pop_front().unwrap().join().map_err(|_| "Upload thread stopped")?
    }

    pub fn finish(mut self) -> Result<(), Fault> {
        while !self.pending.is_empty() {
            self.join_one()?;
        }
        Ok(())
    }
}

impl Drop for Uploads<'_> {
    fn drop(&mut self) {
        // Even a cancelled job must release its scratch files before returning.
        for upload in self.pending.drain(..) {
            let _ = upload.join();
        }
    }
}

/// The frames of a result, written several at a time: compressing one takes a core longer than
/// receiving it.
#[derive(Default)]
pub struct Writes {
    pending: VecDeque<JoinHandle<Result<(), String>>>,
}

impl Writes {
    /// How many frames of `bytes` are held at once: one per core up to eight, within half a gigabyte.
    fn limit(bytes: usize) -> usize {
        let cores = thread::available_parallelism().map_or(1, |n| n.get());
        ((512 << 20) / bytes.max(1)).clamp(1, cores.min(8))
    }

    /// Writes a frame of `bytes` with `write`; waits for the oldest ones when too many are held. A
    /// frame that could not be written is said by a later call.
    pub fn push(&mut self, bytes: usize, write: impl FnOnce() -> Result<(), String> + Send + 'static) -> Result<(), String> {
        while self.pending.len() >= Self::limit(bytes) {
            self.join_one()?;
        }
        self.pending.push_back(thread::Builder::new().spawn(write).map_err(|e| e.to_string())?);
        Ok(())
    }

    fn join_one(&mut self) -> Result<(), String> {
        self.pending
            .pop_front()
            .map_or(Ok(()), |w| w.join().map_err(|_| "Writing a frame stopped")?)
    }

    /// Every frame is on disk, or the first error.
    pub fn finish(mut self) -> Result<(), String> {
        while !self.pending.is_empty() {
            self.join_one()?;
        }
        Ok(())
    }
}

impl Drop for Writes {
    fn drop(&mut self) {
        // A cancelled or failed job removes its folder: nothing may still write in it.
        for write in self.pending.drain(..) {
            let _ = write.join();
        }
    }
}

/// `/history` failures in a row (a server restarting) before the run gives up.
const POLL_FAILURES: u32 = 5;
/// Polls in a row with the prompt in neither the queue nor the history before the run gives up:
/// the server lost it (restarted).
const LOST_POLLS: u32 = 4;

/// One step of `poll_until_done`, for the label.
#[derive(Clone, Debug, PartialEq)]
pub enum Poll {
    /// The pass is queued (`behind` jobs ahead) or running (None) since `elapsed` seconds.
    Waiting { behind: Option<usize>, elapsed: f64 },
    /// `/history` failed `failures` times in a row; waiting before the next try.
    Retrying { failures: u32, error: String },
}

/// Polls the server until prompt `pid` is in its history: the entry. A failed `/history` is
/// retried, with a growing delay (in `interval` slices, cancel asked between them),
/// `POLL_FAILURES` times; a prompt in neither the queue nor the history for `LOST_POLLS` polls in
/// a row was lost by the server, an error (never a wait for ever). `cancelled` is asked before
/// each poll; `step` shows each poll and each retry.
pub fn poll_until_done(
    client: &Client,
    pid: &str,
    interval: Duration,
    cancelled: &mut dyn FnMut() -> Result<(), String>,
    step: &mut dyn FnMut(Poll),
) -> Result<Value, String> {
    let t = Instant::now();
    let mut polls = 0u32;
    let mut failures = 0u32;
    let mut lost = 0u32;
    let mut behind: Option<usize> = None;
    loop {
        cancelled()?;
        match client.history(pid) {
            Ok(Some(e)) => return Ok(e),
            Ok(None) => {
                failures = 0;
                // the place in the queue every few polls (another user's jobs may be ahead);
                // a prompt the server no longer knows at all is lost
                if polls.is_multiple_of(3) {
                    match client.queue_position(pid) {
                        Ok(Some(p)) => {
                            behind = (p > 0).then_some(p);
                            lost = 0;
                        }
                        Ok(None) => {
                            behind = None;
                            lost += 1;
                            if lost >= LOST_POLLS {
                                return Err(format!("The ComfyUI server lost the job {pid} (was it restarted?); run again"));
                            }
                        }
                        Err(_) => {}
                    }
                }
            }
            Err(e) => {
                failures += 1;
                if failures >= POLL_FAILURES {
                    return Err(e);
                }
                step(Poll::Retrying { failures, error: e });
                for _ in 0..failures {
                    cancelled()?;
                    std::thread::sleep(interval);
                }
                continue;
            }
        }
        polls += 1;
        step(Poll::Waiting {
            behind,
            elapsed: t.elapsed().as_secs_f64(),
        });
        std::thread::sleep(interval);
    }
}
/// The output frames of a pass, in order, at most `want`, each given to `each(index, name,
/// bytes)`: the files `listed` by the history (`f_00001.png`… of a saver), else (a node that
/// reports nothing there, LTXVHDRDecodePostprocess) the files probed by name in `out_folder`:
/// `f_00000.<ext>` or `f_00001.<ext>` first, then the next numbers until one is missing.
/// Returns how many frames were given.
pub fn output_frames<F: FnMut(usize, &str, Vec<u8>) -> Result<(), String>>(
    client: &Client,
    listed: &[Value],
    kind: FileKind,
    out_folder: &str,
    want: usize,
    each: &mut F,
) -> Result<usize, String> {
    let mut got = 0;
    if !listed.is_empty() {
        for f in listed.iter().take(want) {
            let name = f["filename"].as_str().unwrap_or_default();
            let bytes = client.download(name, f["subfolder"].as_str().unwrap_or_default(), f["type"].as_str().unwrap_or("output"))?;
            each(got, name, bytes)?;
            got += 1;
        }
        return Ok(got);
    }
    let ext = match kind {
        FileKind::ExrSequence => "exr",
        FileKind::PngSequence => "png",
        FileKind::Video | FileKind::Image | FileKind::Text => return Ok(0),
    };
    let mut i = 0;
    while got < want {
        let name = frame_name(i, ext);
        match client.download_opt(&name, out_folder, "output")? {
            Some(bytes) => {
                each(got, &name, bytes)?;
                got += 1;
            }
            // the numbering may start at 1
            None if i == 0 => {}
            None => break,
        }
        i += 1;
    }
    Ok(got)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    #[test]
    fn local_cleanup_keeps_other_jobs() {
        let root = std::env::temp_dir().join(format!("gear-shot-{}", std::process::id()));
        let install = crate::comfy_server::layout::Install::managed(&root);
        let folder = Folder::new(Some(&install));
        let other = Folder::new(Some(&install));
        assert_eq!(folder.owned.len(), 2);
        assert_eq!(other.owned.len(), 2);
        let dirs = folder.owned.clone();
        for dir in &dirs {
            std::fs::write(dir.join("frame.exr"), b"frame").unwrap();
        }
        drop(folder);
        assert!(dirs.iter().all(|d| !d.exists()));
        assert!(other.owned.iter().all(|d| d.is_dir()));
        drop(other);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn frames_written_at_once_are_all_there_and_an_error_is_kept() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering::SeqCst},
            Arc,
        };
        assert_eq!(Writes::limit(usize::MAX), 1);
        assert!((1..=8).contains(&Writes::limit(0)));
        let (done, now, most) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        let frame = |fails: bool| {
            let (done, now, most) = (done.clone(), now.clone(), most.clone());
            move || {
                most.fetch_max(now.fetch_add(1, SeqCst) + 1, SeqCst);
                thread::sleep(std::time::Duration::from_millis(5));
                now.fetch_sub(1, SeqCst);
                done.fetch_add(1, SeqCst);
                if fails {
                    Err("disk full".to_string())
                } else {
                    Ok(())
                }
            }
        };
        let mut w = Writes::default();
        for _ in 0..40 {
            w.push(1, frame(false)).unwrap();
        }
        w.finish().unwrap();
        assert_eq!(done.load(SeqCst), 40);
        assert!(most.load(SeqCst) <= Writes::limit(1));
        // the error comes out at the end at the latest, and nothing is still writing after it
        let mut w = Writes::default();
        w.push(1, frame(true)).unwrap();
        assert_eq!(w.finish().unwrap_err(), "disk full");
        let mut w = Writes::default();
        for _ in 0..3 {
            let _ = w.push(1, frame(false));
        }
        drop(w);
        assert_eq!((now.load(SeqCst), done.load(SeqCst)), (0, 44));
    }

    #[test]
    fn upload_limit_recognised() {
        let mut spec = Spec::new(info(), "1", "x", "2", "y");
        spec.upload_limit = Some(17);
        let srv = FakeServer::start(spec);
        let c = Client::new(&srv.url).unwrap();
        for file in ["clip.mov", "f_00001.exr"] {
            let err = c.upload(&[0; 31], file, "gear/test").unwrap_err().to_string();
            for want in [file, "413", "31 bytes", "17 bytes", "--max-upload-size"] {
                assert!(err.contains(want), "{err}");
            }
            assert_eq!(err.contains("LTXVLoadEXRSequence"), file == "clip.mov");
        }
    }

    use super::*;
    use crate::comfy::fake::{FakeServer, Spec};
    use crate::workflow::graph;

    #[test]
    fn node_and_folder_checks_overlap() {
        let mut graph = json!({});
        let mut spec = Spec::new(json!({}), "", "", "", "");
        spec.delay = Duration::from_millis(100);
        for i in 0..12 {
            let name = format!("Class{i}");
            graph[i.to_string()] = json!({"class_type":name});
            spec.object_info[name] = json!({});
        }
        let extra = "Pack / #1+β";
        spec.object_info[extra] = json!({});
        spec.models.insert("vae".into(), vec!["a".into()]);
        let mut m = Manifest::default();
        m.server.nodes = vec!["Class0".into(), extra.into()];
        m.server.models = vec!["vae/a".into()];
        let srv = FakeServer::start(spec);
        let client = Client::new(&srv.url).unwrap();
        let mut info = ServerInfo::default();
        let start = Instant::now();
        info.load(&client, &graph, &m, || Ok(())).unwrap();
        graph::validate(&graph, &m, &info.nodes, Some(&info.models)).unwrap();
        assert!(start.elapsed() < Duration::from_millis(600), "{:?}", start.elapsed());
        let state = srv.state.lock().unwrap();
        assert!((2..=4).contains(&state.peak));
        assert_eq!(state.requests.len(), 14);
        assert!(state.requests.iter().any(|p| p == "/object_info/Pack%20%2F%20%231%2B%CE%B2"));
    }

    #[test]
    fn cancellation_stops_pending_queries() {
        let srv = FakeServer::start(Spec::new(json!({}), "", "", "", ""));
        let client = Client::new(&srv.url).unwrap();
        let mut m = Manifest::default();
        m.server.nodes = (0..24).map(|i| format!("Class{i}")).collect();
        let go = || {
            if srv.state.lock().unwrap().requests.is_empty() {
                Ok(())
            } else {
                Err(Fault::from("cancelled"))
            }
        };
        let err = ServerInfo::default().load(&client, &json!({}), &m, go).unwrap_err();
        assert_eq!(err.message.text, "cancelled");
        assert!((1..=8).contains(&srv.state.lock().unwrap().requests.len()));
    }

    #[test]
    fn model_aliases_alternates_and_old_servers() {
        let mut spec = Spec::new(json!({}), "", "", "", "");
        spec.models.insert("unet".into(), vec![r"dir\model".into()]);
        spec.models.insert("text_encoders".into(), vec!["encoder".into()]);
        let mut m = Manifest::default();
        m.server.models = vec![r"diffusion_models\dir\model".into(), "other/main".into()];
        m.server.alternates.insert("other/main".into(), vec!["clip/encoder".into()]);
        let srv = FakeServer::start(spec);
        let mut info = ServerInfo::default();
        let mut graph = json!({});
        info.load(&Client::new(&srv.url).unwrap(), &graph, &m, || Ok(())).unwrap();
        assert_eq!(info.models["diffusion_models"], ["dir/model"]);
        graph::use_alternates(&mut graph, &mut m.server, &info.nodes, Some(&info.models));
        assert_eq!(m.server.models[1], "clip/encoder");
        graph::validate(&graph, &m, &info.nodes, Some(&info.models)).unwrap();

        let old = FakeServer::start(Spec::new(
            json!({"Loader":{"input":{"required":{"model":[["dir/model","encoder"]]}}}}),
            "",
            "",
            "",
            "",
        ));
        let graph = json!({"1":{"class_type":"Loader"}});
        let mut info = ServerInfo::default();
        info.load(&Client::new(&old.url).unwrap(), &graph, &m, || Ok(())).unwrap();
        assert!(info.models.is_empty());
        graph::validate(&graph, &m, &info.nodes, Some(&info.models)).unwrap();
    }

    fn info() -> Value {
        json!({"Load": {"input": {"required": {"path": ["STRING", {}]}}}, "Save": {"input": {"required": {"images": ["IMAGE"], "filename_prefix": ["STRING", {}]}}}, "Hdr": {"input": {"required": {"images": ["IMAGE"], "output_dir": ["STRING", {}]}}}})
    }

    /// Uploads three frames, submits, polls to the end; returns the history entry.
    fn run(c: &Client, graph: Value, folder: &str) -> Value {
        for i in 0..3 {
            c.upload(format!("FRAME-{i}").as_bytes(), &frame_name(i, "exr"), folder).unwrap();
        }
        let pid = c.submit(&graph, "t").unwrap();
        loop {
            if let Some(e) = c.history(&pid).unwrap() {
                return e;
            }
        }
    }

    /// A saver's files, 1-based and listed by the history (a Windows server's backslashes).
    #[test]
    fn listed_outputs_one_based() {
        let mut spec = Spec::new(info(), "1", "path", "2", "filename_prefix");
        spec.windows_subfolders = true;
        let srv = FakeServer::start(spec);
        let c = Client::new(&srv.url).unwrap();
        let entry = run(
            &c,
            json!({"1": {"class_type": "Load", "inputs": {"path": "gear/j/p0/A"}}, "2": {"class_type": "Save", "inputs": {"images": ["1", 0], "filename_prefix": "gear/j/p0/out/f"}}}),
            "gear/j/p0/A",
        );
        let listed = comfy::output_files(&entry, "2");
        assert_eq!(
            listed.iter().map(|f| f["filename"].as_str().unwrap()).collect::<Vec<_>>(),
            ["f_00001.exr", "f_00002.exr", "f_00003.exr"]
        );
        assert_eq!(listed[0]["subfolder"], json!("gear\\j\\p0\\out"));
        let mut seen = Vec::new();
        let got = output_frames(&c, &listed, FileKind::PngSequence, "gear/j/p0/out", 2, &mut |j, name, bytes| {
            seen.push((j, name.to_string(), String::from_utf8(bytes).unwrap()));
            Ok(())
        })
        .unwrap();
        assert_eq!(got, 2, "at most the frames wanted (the padding is left on the server)");
        assert_eq!(
            seen,
            [
                (0, "f_00001.exr".to_string(), "FRAME-0".to_string()),
                (1, "f_00002.exr".to_string(), "FRAME-1".to_string())
            ]
        );
    }

    /// A prompt the server forgot (restarted) ends the wait with an error; one it still runs is
    /// waited for; a server gone away is retried a few times, then an error.
    #[test]
    fn polling_gives_up_on_a_lost_prompt() {
        let mut spec = Spec::new(info(), "1", "path", "2", "output_dir");
        spec.forget_prompts = true;
        let srv = FakeServer::start(spec);
        let c = Client::new(&srv.url).unwrap();
        let pid = c.submit(&json!({"1": {"class_type": "Load", "inputs": {"path": "x"}}}), "t").unwrap();
        let mut steps = 0;
        let e = poll_until_done(&c, &pid, Duration::from_millis(5), &mut || Ok(()), &mut |_| steps += 1).unwrap_err();
        assert!(e.contains("lost the job"), "{e}");
        assert!((3..20).contains(&steps), "{steps}");
        // cancelled: the wait ends at once
        let e = poll_until_done(&c, &pid, Duration::from_millis(5), &mut || Err("cancelled".into()), &mut |_| {}).unwrap_err();
        assert_eq!(e, "cancelled");
        // a normal run: done after the stand-in's "not yet" polls
        let spec = Spec::new(info(), "1", "path", "2", "output_dir");
        let srv2 = FakeServer::start(spec);
        let c2 = Client::new(&srv2.url).unwrap();
        let pid2 = c2.submit(&json!({"1": {"class_type": "Load", "inputs": {"path": "x"}}}), "t").unwrap();
        let entry = poll_until_done(&c2, &pid2, Duration::from_millis(5), &mut || Ok(()), &mut |_| {}).unwrap();
        assert_eq!(entry["status"]["status_str"], json!("success"));
        // a server that is not there: a few retries, shown, then the error
        let gone = Client::new("http://127.0.0.1:9").unwrap();
        let t = Instant::now();
        let mut retries = Vec::new();
        let e = poll_until_done(&gone, "p", Duration::from_millis(5), &mut || Ok(()), &mut |p| {
            if let Poll::Retrying { failures, .. } = p {
                retries.push(failures);
            }
        })
        .unwrap_err();
        assert!(e.contains("unreachable"), "{e}");
        assert_eq!(retries, [1, 2, 3, 4]);
        assert!(t.elapsed() < Duration::from_secs(20));
        // a cancel during the retries' wait ends it at once (not after the backoff)
        let mut asked = 0;
        let e = poll_until_done(
            &gone,
            "p",
            Duration::from_millis(5),
            &mut || {
                asked += 1;
                if asked > 1 {
                    Err("cancelled".into())
                } else {
                    Ok(())
                }
            },
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(e, "cancelled");
        assert_eq!(asked, 2, "asked before the poll, then during the first retry's wait");
    }

    /// A node that reports nothing in the history: its files are found by name, from f_00000
    /// or from f_00001, until one is missing; none at all is an error.
    #[test]
    fn probed_outputs_zero_or_one_based() {
        for start in [0u32, 1] {
            let mut spec = Spec::new(info(), "1", "path", "2", "output_dir");
            spec.history_lists_outputs = false;
            spec.output_start = start;
            let srv = FakeServer::start(spec);
            let c = Client::new(&srv.url).unwrap();
            let entry = run(
                &c,
                json!({"1": {"class_type": "Load", "inputs": {"path": "gear/j/p0/A"}}, "2": {"class_type": "Hdr", "inputs": {"images": ["1", 0], "output_dir": "gear/j/p0/out"}}}),
                "gear/j/p0/A",
            );
            assert!(comfy::output_files(&entry, "2").is_empty(), "nothing listed");
            let mut seen = Vec::new();
            let got = output_frames(&c, &[], FileKind::ExrSequence, "gear/j/p0/out", 10, &mut |j, name, bytes| {
                seen.push((j, name.to_string(), String::from_utf8(bytes).unwrap()));
                Ok(())
            })
            .unwrap();
            assert_eq!(got, 3, "start {start}");
            assert_eq!(seen[0], (0, frame_name(start as usize, "exr"), "FRAME-0".to_string()));
            assert_eq!(seen[2].2, "FRAME-2");
            // another folder: nothing there
            let got = output_frames(&c, &[], FileKind::ExrSequence, "gear/elsewhere", 10, &mut |_, _, _| Ok(())).unwrap();
            assert_eq!(got, 0);
            assert_eq!(
                output_frames(&c, &[], FileKind::Video, "gear/j/p0/out", 10, &mut |_, _, _| Ok(())).unwrap(),
                0,
                "a clip is never probed by frame name"
            );
        }
    }
}
