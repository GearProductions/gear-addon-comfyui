//! ComfyUI's HTTP API.

use gear_addon_live::program::Fault;
use gear_fetch::{Method, Reply, Request, Rules};
use http::StatusCode;
use serde_json::{json, Value};
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

const CALL_TIMEOUT: Duration = Duration::from_secs(900);
const JSON_LIMIT: u64 = 10 << 20;
pub const UNREACHABLE: &str = "ComfyUI server unreachable. Check the connection in the ComfyUI panel";

/// The server, by its address (`http://host:8188`).
#[derive(Clone)]
pub struct Client {
    url: String,
    agent: Arc<gear_fetch::Client>,
    total: Duration,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client").field("url", &self.url).finish_non_exhaustive()
    }
}

fn status(reply: &Reply) -> StatusCode {
    StatusCode::from_u16(reply.status()).expect("HTTP response status")
}

fn read_json(reply: Reply, limit: u64) -> std::io::Result<Value> {
    Ok(serde_json::from_slice(&reply.into_bytes(limit)?)?)
}

fn path_segment(name: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            write!(out, "%{b:02X}").unwrap();
        }
    }
    out
}

impl Client {
    pub fn new(url: &str) -> Result<Client, String> {
        // A large graph or a long EXR sequence may take minutes.
        Self::build(url, Duration::from_secs(15), CALL_TIMEOUT, false)
    }

    pub fn named(url: &str) -> Result<Client, String> {
        Self::build(url, Duration::from_secs(15), CALL_TIMEOUT, true)
    }

    #[cfg(test)]
    pub fn with_timeout(url: &str, timeout: Duration) -> Result<Client, String> {
        Self::build(url, timeout, timeout, false)
    }

    fn build(url: &str, connect: Duration, total: Duration, named: bool) -> Result<Client, String> {
        let url = url.trim().trim_end_matches('/');
        if url.is_empty() {
            return Err("Enter the server address in the ComfyUI panel".into());
        }
        let url = if url.contains("://") { url.to_string() } else { format!("http://{url}") };
        let uri = url.parse::<http::Uri>().map_err(|_| "Invalid ComfyUI server address")?;
        let host = uri.host().ok_or("Missing ComfyUI server host")?;
        let local = matches!(host, "127.0.0.1" | "[::1]") || host.eq_ignore_ascii_case("localhost");
        let rules = if local && !named {
            Rules::LocalOnly
        } else {
            Rules::Closed {
                allow: vec![host.to_owned()],
            }
        };
        let agent = Arc::new(gear_fetch::Client::direct(gear_fetch::Config {
            rules,
            // Windows takes seconds to refuse a closed port on this computer.
            connect: if local { connect.min(Duration::from_millis(250)) } else { connect },
            // (`direct`: frames and prompts go to the server itself, never through a proxy)
            system_proxy: false,
            user_agent: "GearComfyUI".into(),
            hf_token: None,
        }));
        Ok(Client { url, agent, total })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn control(url: &str) -> Result<Self, String> {
        Self::build(url, Duration::from_secs(2), Duration::from_secs(2), false)
    }

    fn timeouts(&self) -> Request<'static> {
        Request {
            total: self.total,
            stall: self.total,
            ..Request::default()
        }
    }

    fn send(&self, path: &str, method: Method<'_>) -> gear_fetch::Result<Reply> {
        self.agent
            .send_once(&format!("{}{path}", self.url), Request { method, ..self.timeouts() })
    }

    fn request(&self, path: &str, method: Method<'_>) -> Result<Reply, String> {
        self.send(path, method).map_err(|_| UNREACHABLE.into())
    }

    fn get_json(&self, path: &str) -> Result<Value, String> {
        Self::answer(path, self.request(path, Method::Get)?)
    }

    fn answer(path: &str, r: Reply) -> Result<Value, String> {
        if !status(&r).is_success() {
            return Err(format!("ComfyUI server: {path} answers {}", status(&r)));
        }
        read_json(r, 1 << 30).map_err(|e| format!("ComfyUI server: {path}: unreadable answer ({e})"))
    }

    /// Is the server there? Its `/system_stats` (ComfyUI version, devices).
    pub fn check(&self) -> Result<Value, String> {
        self.system_stats()?.ok_or_else(|| UNREACHABLE.into())
    }

    /// None means no reply. A reply we cannot read is an error.
    pub fn system_stats(&self) -> Result<Option<Value>, String> {
        let path = "/system_stats";
        self.send(path, Method::Get).ok().map(|r| Self::answer(path, r)).transpose()
    }

    pub fn idle(&self) -> Result<bool, String> {
        let queue = self.get_json("/queue")?;
        for key in ["queue_running", "queue_pending"] {
            if !queue[key].as_array().ok_or("Cannot read the server queue")?.is_empty() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn free(&self) -> Result<Value, String> {
        let request = json!({"unload_models": true, "free_memory": true});
        let reply = self.request("/free", Method::Json(&request.to_string()))?;
        if !status(&reply).is_success() {
            return Err(format!("ComfyUI server: /free answers {}", status(&reply)));
        }
        Ok(request)
    }

    /// Every node class the server knows, with their inputs (`/object_info`).
    pub fn object_info_all(&self) -> Result<Value, String> {
        self.get_json("/object_info")
    }

    /// One node class, or None when the server does not have it.
    pub fn object_info(&self, class: &str) -> Result<Option<Value>, String> {
        let path = format!("/object_info/{}", path_segment(class));
        let r = self.request(&path, Method::Get)?;
        if r.status() == 404 {
            return Ok(None);
        }
        let mut v = Self::answer(&path, r)?;
        Ok(v.get_mut(class).filter(|c| c.is_object()).map(Value::take))
    }

    fn upload_form(name: &str, subfolder: &str, kind: &str) -> (String, Vec<u8>, Vec<u8>) {
        let boundary = format!("gear{:016x}", fnv(name) ^ fnv(subfolder));
        let mut head = Vec::with_capacity(512);
        let field = |body: &mut Vec<u8>, key: &str, val: &str| {
            body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{key}\"\r\n\r\n{val}\r\n").as_bytes());
        };
        field(&mut head, "subfolder", subfolder);
        field(&mut head, "type", kind);
        field(&mut head, "overwrite", "true");
        head.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"{name}\"\r\nContent-Type: {}\r\n\r\n",
                mime_of(name)
            )
            .as_bytes(),
        );
        let tail = format!("\r\n--{boundary}--\r\n").into_bytes();
        (boundary, head, tail)
    }

    #[cfg(test)]
    pub fn upload(&self, bytes: &[u8], name: &str, subfolder: &str) -> Result<(), Fault> {
        self.post_upload(bytes, bytes.len() as u64, name, subfolder, "input").map(drop)
    }

    pub fn upload_file(&self, path: &std::path::Path, name: &str, subfolder: &str) -> Result<(), Fault> {
        let file = std::fs::File::open(path)?;
        let size = file.metadata()?.len();
        self.post_upload(file, size, name, subfolder, "input").map(drop)
    }

    pub fn upload_temp(&self, png: &[u8]) -> Result<String, Fault> {
        use std::hash::BuildHasher;
        let name = format!("{:016x}.png", std::collections::hash_map::RandomState::new().hash_one(()));
        let response = self.post_upload(png, png.len() as u64, &name, "", "temp")?;
        let file = read_json(response, JSON_LIMIT).map_err(|_| "Invalid upload response")?;
        let name = file["name"].as_str().filter(|s| !s.is_empty()).ok_or("Missing upload name")?;
        if file["type"].as_str().is_some_and(|t| t != "temp") {
            return Err("The ComfyUI server did not store the image in temp".into());
        }
        Ok(format!("{name} [temp]"))
    }

    fn post_upload(&self, data: impl Read, size: u64, name: &str, subfolder: &str, kind: &str) -> Result<Reply, Fault> {
        let (boundary, head, tail) = Self::upload_form(name, subfolder, kind);
        let length = size + (head.len() + tail.len()) as u64;
        let mut body = head.as_slice().chain(data).chain(tail.as_slice());
        let content_type = &format!("multipart/form-data; boundary={boundary}");
        let r = self
            .agent
            .send_reader(&format!("{}/upload/image", self.url), content_type, &mut body, length, self.timeouts())
            .map_err(|e| format!("ComfyUI server: sending {subfolder}/{name} failed ({e})"))?;
        let code = status(&r);
        if !code.is_success() {
            let body = r.into_bytes(4096).unwrap_or_default();
            return Err(upload_error(code, name, size, &String::from_utf8_lossy(&body)));
        }
        Ok(r)
    }

    /// Queues a graph (API format); returns its prompt id. A refusal names the failing nodes.
    pub fn submit(&self, graph: &Value, client_id: &str) -> Result<String, String> {
        let body = json!({"prompt": graph, "client_id": client_id}).to_string();
        let r = self.request("/prompt", Method::Json(&body))?;
        let ok = status(&r).is_success();
        let v = read_json(r, JSON_LIMIT).unwrap_or(Value::Null);
        if !ok {
            return Err(format!("The ComfyUI server refused the graph: {}", node_errors_text(&v)));
        }
        v["prompt_id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| "ComfyUI server: no prompt id in its answer".into())
    }

    /// History entry of a finished job, None while it is queued or running.
    pub fn history(&self, prompt_id: &str) -> Result<Option<Value>, String> {
        let v = self.get_json(&format!("/history/{prompt_id}"))?;
        Ok(v.get(prompt_id).cloned().filter(|e| e.is_object()))
    }

    /// Place of a job in the server's queue: Some(0) running, Some(k) k jobs before it; None
    /// when it is not queued (finished, or unknown).
    pub fn queue_position(&self, prompt_id: &str) -> Result<Option<usize>, String> {
        let v = self.get_json("/queue")?;
        let id_of = |e: &Value| e.get(1).and_then(Value::as_str).map(str::to_string);
        if v["queue_running"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|e| id_of(e).as_deref() == Some(prompt_id))
        {
            return Ok(Some(0));
        }
        Ok(v["queue_pending"]
            .as_array()
            .into_iter()
            .flatten()
            .position(|e| id_of(e).as_deref() == Some(prompt_id))
            .map(|p| p + 1))
    }

    /// One output file (`/view`): `kind` is the file's folder on the server ("output",
    /// "input", "temp"). A file that is not there is an error.
    pub fn download(&self, filename: &str, subfolder: &str, kind: &str) -> Result<Vec<u8>, String> {
        self.download_opt(filename, subfolder, kind)?
            .ok_or_else(|| format!("ComfyUI server: {subfolder}/{filename} is not there"))
    }

    /// One output file, or None when the server has no such file (404): how the files of a node
    /// that reports nothing in the history are found, one name after the other.
    pub fn download_opt(&self, filename: &str, subfolder: &str, kind: &str) -> Result<Option<Vec<u8>>, String> {
        let Some(r) = self.view(filename, subfolder, kind)? else {
            return Ok(None);
        };
        r.into_bytes(1 << 32)
            .map(Some)
            .map_err(|e| format!("ComfyUI server: downloading {subfolder}/{filename} failed ({e})"))
    }

    /// `GET /view` of one file: the response, or None when the server has no such file.
    fn view(&self, filename: &str, subfolder: &str, kind: &str) -> Result<Option<Reply>, String> {
        let path = gear_fetch::with_query("/view", &[("filename", filename), ("subfolder", subfolder), ("type", kind)]);
        let r = self
            .send(&path, Method::Get)
            .map_err(|e| format!("ComfyUI server: downloading {subfolder}/{filename} failed ({e})"))?;
        if r.status() == 404 {
            return Ok(None);
        }
        if !status(&r).is_success() {
            return Err(format!("ComfyUI server: {subfolder}/{filename}: {}", status(&r)));
        }
        Ok(Some(r))
    }

    /// The model folders the server has (`/models`: "checkpoints", "loras", "vae"…).
    pub fn model_folders(&self) -> Result<Vec<String>, String> {
        let v = self.get_json("/models")?;
        Ok(v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect())
    }

    /// The files of one model folder, live (`/models/<folder>`; the combo lists of
    /// `/object_info` can be stale, cached at the server's start). None: no such folder.
    pub fn models_in(&self, folder: &str) -> Result<Option<Vec<String>>, String> {
        let r = self.request(&format!("/models/{}", path_segment(folder)), Method::Get)?;
        if r.status() == 404 {
            return Ok(None);
        }
        if !status(&r).is_success() {
            return Err(format!("ComfyUI server: /models/{folder} answers {}", status(&r)));
        }
        let v = read_json(r, JSON_LIMIT).map_err(|e| format!("ComfyUI server: /models/{folder}: unreadable answer ({e})"))?;
        Ok(Some(
            v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect(),
        ))
    }

    /// Every model file the server has, live: folder → files (relative to the folder). An old
    /// server without `/models` gives an empty map.
    pub fn models(&self) -> std::collections::BTreeMap<String, Vec<String>> {
        let mut out = std::collections::BTreeMap::new();
        for folder in self.model_folders().unwrap_or_default() {
            if let Ok(Some(files)) = self.models_in(&folder) {
                out.insert(folder, files.into_iter().map(|s| s.replace('\\', "/")).collect());
            }
        }
        out
    }

    /// Removes these jobs from the queue, and interrupts the running one if it is ours (never
    /// another user's job). Best effort: a server gone away is not an error here.
    pub fn cancel(&self, prompt_ids: &[String]) {
        if prompt_ids.is_empty() {
            return;
        }
        let _ = self.send("/queue", Method::Json(&json!({"delete": prompt_ids}).to_string()));
        // the running one by its id: the server interrupts it only while it is still the one
        // running, so another user's job started in between is left alone
        for p in prompt_ids.iter().filter(|p| matches!(self.queue_position(p), Ok(Some(0)))) {
            let _ = self.send("/interrupt", Method::Json(&json!({"prompt_id": p}).to_string()));
        }
    }
}

fn upload_error(status: StatusCode, name: &str, size: u64, body: &str) -> Fault {
    if status.as_u16() != 413 {
        return Fault::from(format!("The ComfyUI server refused {name} ({status})"));
    }
    // aiohttp reports bytes. A proxy may give only the status.
    let limit = body
        .split_once("Maximum request body size ")
        .and_then(|(_, s)| s.split_whitespace().next()?.parse::<u64>().ok())
        .map(|n| format!("{:.2} MiB ({n} bytes)", n as f64 / 1048576.0))
        .unwrap_or_else(|| "unknown (ComfyUI defaults to 100 MB)".into());
    let fix = if name.ends_with(".mov") {
        "Raise ComfyUI's --max-upload-size or use an EXR sequence node (LTXVLoadEXRSequence) in the graph"
    } else {
        "Raise ComfyUI's --max-upload-size or reduce the frame dimensions"
    };
    Fault::from(format!(
        "The server refused {name} ({:.2} MiB, {size} bytes) as too large (HTTP 413). The upload limit is {limit}.",
        size as f64 / 1048576.0
    ))
    .fix(fix)
}

fn mime_of(name: &str) -> &'static str {
    match name.rsplit('.').next().map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("exr") => "image/x-exr",
        Some("mov") => "video/quicktime",
        Some("mp4") => "video/mp4",
        _ => "application/octet-stream",
    }
}

/// Small hash for multipart boundaries and job names.
pub fn fnv(s: &str) -> u64 {
    s.bytes()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

fn short(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() > 300 {
        format!("{}…", s.chars().take(300).collect::<String>())
    } else {
        s.to_string()
    }
}

/// The refusal of `/prompt` as one sentence: the message, then each failing node (class and id)
/// with its errors.
pub fn node_errors_text(v: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(m) = v["error"]["message"].as_str() {
        let d = v["error"]["details"].as_str().unwrap_or_default();
        parts.push(if d.is_empty() { m.to_string() } else { format!("{m} ({d})") });
    }
    if let Some(nodes) = v["node_errors"].as_object() {
        let mut ids: Vec<&String> = nodes.keys().collect();
        ids.sort();
        for id in ids {
            let n = &nodes[id];
            let class = n["class_type"].as_str().unwrap_or("node");
            let errs: Vec<String> = n["errors"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|e| {
                    let m = e["message"].as_str().unwrap_or_default();
                    let d = e["details"].as_str().unwrap_or_default();
                    if d.is_empty() {
                        m.to_string()
                    } else {
                        format!("{m}: {d}")
                    }
                })
                .collect();
            parts.push(format!("{class} ({id}): {}", errs.join("; ")));
        }
    }
    if parts.is_empty() {
        return short(&v.to_string());
    }
    short(&parts.join(" — "))
}

/// The execution error a history entry carries (`status.messages`), readable, if any.
pub fn history_messages(entry: &Value) -> Option<String> {
    for m in entry["status"]["messages"].as_array().into_iter().flatten() {
        if m.get(0).and_then(Value::as_str) == Some("execution_error") {
            let d = &m[1];
            let ty = d["node_type"].as_str().unwrap_or("node");
            let id = d["node_id"]
                .as_str()
                .map(str::to_string)
                .or_else(|| d["node_id"].as_u64().map(|x| x.to_string()))
                .unwrap_or_default();
            let msg = d["exception_message"].as_str().unwrap_or("failed");
            return Some(short(&format!("The ComfyUI server failed in {ty} ({id}): {msg}")));
        }
    }
    None
}

/// Did a finished job succeed? Otherwise the server's execution error, readable.
pub fn history_outcome(entry: &Value) -> Result<(), String> {
    let status = entry["status"]["status_str"].as_str().unwrap_or("success");
    if status == "success" {
        return Ok(());
    }
    Err(history_messages(entry).unwrap_or_else(|| format!("The ComfyUI server failed on the graph (status {status})")))
}

/// Files an output node produced (any list of `{filename, subfolder, type}` under it: images,
/// videos…), sorted by name.
pub fn output_files(entry: &Value, node: &str) -> Vec<Value> {
    let mut v: Vec<Value> = entry["outputs"][node]
        .as_object()
        .into_iter()
        .flat_map(|o| o.values())
        .filter_map(Value::as_array)
        .flatten()
        .filter(|f| f.get("filename").and_then(Value::as_str).is_some())
        .cloned()
        .collect();
    v.sort_by(|a, b| a["filename"].as_str().cmp(&b["filename"].as_str()));
    v.dedup_by(|a, b| a["filename"] == b["filename"] && a["subfolder"] == b["subfolder"]);
    v
}

#[cfg(test)]
#[path = "fake.rs"]
pub mod fake;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_client_refuses_another_host_before_connecting() {
        let client = crate::config::Config::default().client("local").unwrap();
        let result = client.agent.send_once("http://192.0.2.1:8188/system_stats", Request::default());
        assert!(matches!(result, Err(gear_fetch::Error::Refused { host, proxy: false }) if host == "192.0.2.1"));
    }

    #[test]
    fn large_file_upload_preserves_the_multipart_payload() {
        let srv = fake::FakeServer::start(spec());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mov");
        let bytes = vec![0x55; (16 << 20) + 1];
        std::fs::write(&path, &bytes).unwrap();
        Client::named(&srv.url).unwrap().upload_file(&path, "clip.mov", "input").unwrap();
        assert!(srv.state.lock().unwrap().uploads["input/clip.mov"] == bytes);
    }

    #[test]
    fn a_bare_413_gives_the_default_and_the_measured_size() {
        let error = upload_error(StatusCode::PAYLOAD_TOO_LARGE, "clip.mov", 1_505_688_495, "").to_string();
        let other = upload_error(StatusCode::INTERNAL_SERVER_ERROR, "clip.mov", 1_505_688_495, "").to_string();
        assert!(other.contains("500") && !other.contains("--max-upload-size"));
        for want in ["unknown", "100 MB", "1505688495 bytes", "--max-upload-size", "EXR sequence"] {
            assert!(error.contains(want), "{error}");
        }
    }

    fn spec() -> fake::Spec {
        let mut s = fake::Spec::new(
            json!({"LoadImage": {"input": {"required": {"image": [["a.png"]]}}}, "SaveImage": {"input": {"required": {"images": ["IMAGE"], "filename_prefix": ["STRING"]}}}}),
            "1",
            "image",
            "2",
            "filename_prefix",
        );
        s.models.insert("loras".into(), vec!["ltx-2.5-22b-ic-lora-deblur-0.9.safetensors".into()]);
        s.windows_subfolders = true;
        s
    }

    /// Check, object_info, upload, submit, history (done after one "not yet"), download, cancel.
    #[test]
    fn client_round_trip_on_the_fake_server() {
        let srv = fake::FakeServer::start(spec());
        let c = Client::new(&srv.url).unwrap();
        assert!(c.check().is_ok());
        assert!(c.object_info("LoadImage").unwrap().is_some());
        assert!(c.object_info("Nope").unwrap().is_none());
        assert!(c.object_info_all().unwrap().get("SaveImage").is_some());
        c.upload(b"PNGDATA-1", "f0000.png", "gear/j/A").unwrap();
        c.upload(b"PNGDATA-2", "f0001.png", "gear/j/A").unwrap();
        let graph = json!({"1": {"class_type": "LoadImage", "inputs": {"image": "gear/j/A"}}, "2": {"class_type": "SaveImage", "inputs": {"images": ["1", 0], "filename_prefix": "gear/j/out/f"}}});
        let pid = c.submit(&graph, "test").unwrap();
        assert!(c.history(&pid).unwrap().is_none(), "first poll: still running");
        let entry = c.history(&pid).unwrap().expect("done at the second poll");
        history_outcome(&entry).unwrap();
        let files = output_files(&entry, "2");
        assert_eq!(files.len(), 2);
        let f = &files[1];
        assert_eq!(
            (f["filename"].as_str(), f["subfolder"].as_str()),
            (Some("f_00002.png"), Some("gear\\j\\out")),
            "1-based names, a Windows server's subfolder"
        );
        let bytes = c
            .download(
                f["filename"].as_str().unwrap(),
                f["subfolder"].as_str().unwrap(),
                f["type"].as_str().unwrap(),
            )
            .unwrap();
        assert_eq!(bytes, b"PNGDATA-2");
        assert_eq!(
            c.download_opt("f_00003.png", "gear/j/out", "output").unwrap(),
            None,
            "a missing file is None, not an error"
        );
        assert_eq!(c.model_folders().unwrap(), ["loras"]);
        assert_eq!(c.models_in("loras").unwrap().unwrap(), ["ltx-2.5-22b-ic-lora-deblur-0.9.safetensors"]);
        assert_eq!(c.models_in("vae").unwrap(), None);
        assert_eq!(c.models().len(), 1);
        assert_eq!(c.queue_position(&pid).unwrap(), None);
        c.cancel(std::slice::from_ref(&pid));
        assert_eq!(srv.state.lock().unwrap().cancelled, vec![pid.clone()]);
        assert_eq!(srv.state.lock().unwrap().interrupts, 0, "not running: nothing interrupted");
        // ours is the running one: interrupted by its id, so that a job started in between is not
        srv.state.lock().unwrap().running = Some(pid.clone());
        assert_eq!(c.queue_position(&pid).unwrap(), Some(0));
        c.cancel(std::slice::from_ref(&pid));
        assert_eq!(srv.state.lock().unwrap().interrupted, vec![pid.clone()]);
        srv.state.lock().unwrap().running = Some("someone-else".into());
        c.cancel(std::slice::from_ref(&pid));
        assert_eq!(srv.state.lock().unwrap().interrupts, 1, "another user's job runs now: left alone");
        // an unknown class is refused with the node named
        let bad = json!({"1": {"class_type": "Missing", "inputs": {}}});
        let e = c.submit(&bad, "test").unwrap_err();
        assert!(e.contains("Missing (1)"), "{e}");
    }

    #[test]
    fn errors_read_well() {
        assert!(Client::new("  ").unwrap_err().contains("the ComfyUI panel"));
        assert_eq!(Client::new("host:8188/").unwrap().url(), "http://host:8188");
        let c = Client::new("http://127.0.0.1:9").unwrap();
        let e = c.check().unwrap_err();
        assert!(e.starts_with("ComfyUI server unreachable. Check the connection"), "{e}");
        let entry = json!({"status": {"status_str": "error", "messages": [["execution_start", {}], ["execution_error", {"node_id": "7", "node_type": "KSampler", "exception_message": "CUDA out of memory"}]]}});
        assert_eq!(
            history_outcome(&entry).unwrap_err(),
            "The ComfyUI server failed in KSampler (7): CUDA out of memory"
        );
        assert_eq!(
            history_messages(&entry).as_deref(),
            Some("The ComfyUI server failed in KSampler (7): CUDA out of memory")
        );
        assert_eq!(history_messages(&json!({"status": {"messages": []}})), None);
        let refusal = json!({"error": {"type": "prompt_outputs_failed_validation", "message": "Prompt outputs failed validation", "details": ""}, "node_errors": {"3": {"class_type": "UNETLoader", "errors": [{"type": "value_not_in_list", "message": "Value not in list", "details": "unet_name: 'x.safetensors' not in ['a.safetensors']"}]}}});
        assert_eq!(
            node_errors_text(&refusal),
            "Prompt outputs failed validation — UNETLoader (3): Value not in list: unet_name: 'x.safetensors' not in ['a.safetensors']"
        );
        let entry = json!({"outputs": {"9": {"images": [{"filename": "b.png", "subfolder": "", "type": "output"}, {"filename": "a.png", "subfolder": "", "type": "output"}], "animated": [false]}}});
        let files = output_files(&entry, "9");
        assert_eq!(
            files.iter().map(|f| f["filename"].as_str().unwrap()).collect::<Vec<_>>(),
            ["a.png", "b.png"]
        );
    }
}
