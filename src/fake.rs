use super::*;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// What the stand-in answers and how it fakes a run.
#[derive(Clone, Debug)]
pub struct Spec {
    pub port: u16,
    pub stats: Value,
    pub unreadable: Option<String>,
    pub delay: Duration,
    /// Answer of `/object_info` (classes with their inputs).
    pub object_info: Value,
    /// Node and field of the submitted graph that name the input folder (or file).
    pub input_node: String,
    pub input_field: String,
    /// Node whose outputs the history lists, and its field naming the output folder (a
    /// `filename_prefix` ends in "/f": the folder is what comes before).
    pub output_node: String,
    pub output_dir_field: String,
    /// `/history` polls answered "not yet" before the job is done.
    pub polls_before_done: u32,
    /// The history lists the output files (false: a node that reports nothing, the files
    /// are only there to be fetched by name).
    pub history_lists_outputs: bool,
    /// First number of the output files (`f_00000` or `f_00001`).
    pub output_start: u32,
    /// Subfolders listed with backslashes, as a Windows server does.
    pub windows_subfolders: bool,
    /// Model folders and their files (`/models`, `/models/<folder>`).
    pub models: BTreeMap<String, Vec<String>>,
    /// A server that lost its queue (restarted): submitted prompts never reach the history.
    pub forget_prompts: bool,
    pub missing_file: Option<String>,
    pub upload_limit: Option<usize>,
    pub redirect: Option<String>,
    pub preview: Option<Value>,
    /// Files served at `/file/<name>` with Range support and `?chunk=N&delay_ms=M` to serve slowly.
    pub files: BTreeMap<String, Vec<u8>>,
    /// Sent as `X-Linked-Etag` for a file, as Hugging Face sends a file's sha256.
    pub file_etags: BTreeMap<String, String>,
    /// An image-to-video graph: the outputs are as many copies of the uploaded files (the
    /// last one repeated) as the number this node's field holds in the submitted graph.
    /// None: one output per uploaded file.
    pub output_length: Option<(String, String)>,
}

impl Spec {
    /// A spec listing its outputs in the history, files numbered from 1 (SaveImage).
    pub fn new(object_info: Value, input_node: &str, input_field: &str, output_node: &str, output_dir_field: &str) -> Spec {
        Spec {
            port: 0,
            unreadable: None,
            delay: Duration::ZERO,
            stats: json!({"system":{"comfyui_version":"fake","argv":["main.py","--listen","127.0.0.1"]},"devices":[]}),
            object_info,
            input_node: input_node.into(),
            input_field: input_field.into(),
            output_node: output_node.into(),
            output_dir_field: output_dir_field.into(),
            polls_before_done: 1,
            history_lists_outputs: true,
            output_start: 1,
            windows_subfolders: false,
            models: BTreeMap::new(),
            forget_prompts: false,
            missing_file: None,
            upload_limit: None,
            redirect: None,
            preview: None,
            files: BTreeMap::new(),
            file_etags: BTreeMap::new(),
            output_length: None,
        }
    }
}

#[derive(Default)]
pub struct State {
    pub requests: Vec<String>,
    active: usize,
    pub peak: usize,
    pub saw_authorization: bool,
    pub frees: Vec<Value>,
    pub pending: Vec<String>,
    pub bad_queue: bool,
    pub temp_names: Vec<String>,
    /// Uploaded files: "subfolder/name" → bytes.
    pub uploads: BTreeMap<String, Vec<u8>>,
    /// Graphs submitted, in order.
    pub prompts: Vec<Value>,
    /// Polls of each prompt id.
    pub polls: BTreeMap<String, u32>,
    /// Cancelled prompt ids.
    pub cancelled: Vec<String>,
    pub interrupts: u32,
    /// The prompt running now (GET /queue), and the ids /interrupt was given.
    pub running: Option<String>,
    pub interrupted: Vec<String>,
    /// Every `Range` header seen on `/file/`.
    pub ranges: Vec<String>,
    /// Requests served from `files`.
    pub file_requests: u32,
}

pub struct FakeServer {
    pub url: String,
    pub state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeServer {
    pub fn start(spec: Spec) -> FakeServer {
        let listener = TcpListener::bind(("127.0.0.1", spec.port)).expect("local port");
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (st, sp) = (state.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            std::thread::scope(|scope| {
                while !sp.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                            if spec.delay.is_zero() {
                                let _ = serve(stream, &spec, &st);
                            } else {
                                scope.spawn(|| serve(stream, &spec, &st));
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(5)),
                        Err(_) => break,
                    }
                }
            })
        });
        FakeServer {
            url,
            state,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// One HTTP request: method, path (without the query), query pairs, headers, body.
struct Req {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn read_request(s: &mut TcpStream) -> std::io::Result<Req> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        let n = s.read(&mut tmp)?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "closed"));
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.lines();
    let first = lines.next().unwrap_or_default();
    let mut it = first.split_whitespace();
    let method = it.next().unwrap_or_default().to_string();
    let target = it.next().unwrap_or_default().to_string();
    let (path, qs) = target
        .split_once('?')
        .map(|(p, q)| (p.to_string(), q.to_string()))
        .unwrap_or((target.clone(), String::new()));
    let query = qs
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            p.split_once('=')
                .map(|(k, v)| (k.to_string(), url_decode(v)))
                .unwrap_or((p.to_string(), String::new()))
        })
        .collect();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let mut body = buf[head_end + 4..].to_vec();
    if headers.iter().any(|(k, v)| k == "expect" && v.eq_ignore_ascii_case("100-continue")) {
        s.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    let len: usize = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    while body.len() < len {
        let n = s.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(len);
    Ok(Req {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap_or(b'?'));
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        416 => "Range Not Satisfiable",
        _ => "Bad Request",
    }
}

/// The status line and headers of an answer (`Content-Length: len`, then `extra`).
fn write_head(s: &mut TcpStream, status: u16, ctype: &str, len: usize, extra: &[(&str, String)]) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {ctype}\r\nContent-Length: {len}\r\nConnection: close\r\n",
        status_text(status)
    );
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes())
}

fn respond(s: &mut TcpStream, status: u16, ctype: &str, body: &[u8]) -> std::io::Result<()> {
    write_head(s, status, ctype, body.len(), &[])?;
    s.write_all(body)?;
    s.flush()
}

/// `/gated/<name>` returns a Hugging Face refusal (401 or `?status=403`).
fn serve_file(s: &mut TcpStream, req: &Req, spec: &Spec, state: &Arc<Mutex<State>>) -> std::io::Result<()> {
    let header = |k: &str| req.headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let q = |k: &str| req.query.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap_or_default();
    if req.path.starts_with("/gated/") {
        let hf = [("X-Error-Code", "GatedRepo".to_string())];
        let status = if q("status") == "403" { 403 } else { 401 };
        return write_head(s, status, "text/plain", 0, &hf);
    }
    let name = req.path.rsplit('/').next().unwrap_or_default();
    let Some(data) = spec.files.get(name) else {
        return respond_json(s, 404, &json!({"error": "no such file"}));
    };
    {
        let mut st = state.lock().unwrap();
        st.file_requests += 1;
        if let Some(r) = header("range") {
            st.ranges.push(r);
        }
    }
    let total = data.len();
    let mut extra = vec![("Accept-Ranges", "bytes".to_string()), ("X-Linked-Size", total.to_string())];
    if let Some(e) = spec.file_etags.get(name) {
        extra.push(("X-Linked-Etag", format!("\"{e}\"")));
    }
    let (status, start, end) = match header("range").and_then(|r| r.strip_prefix("bytes=").map(str::to_string)) {
        Some(r) => {
            let (a, b) = r.split_once('-').unwrap_or((r.as_str(), ""));
            let start: usize = a.parse().unwrap_or(0);
            let end: usize = b.parse::<usize>().map(|e| e + 1).unwrap_or(total).min(total);
            if start >= total {
                extra.push(("Content-Range", format!("bytes */{total}")));
                write_head(s, 416, "text/plain", 0, &extra)?;
                return s.flush();
            }
            extra.push(("Content-Range", format!("bytes {start}-{}/{total}", end - 1)));
            (206, start, end)
        }
        None => (200, 0, total),
    };
    write_head(s, status, "application/octet-stream", end - start, &extra)?;
    if req.method == "HEAD" {
        return s.flush();
    }
    let chunk: usize = q("chunk").parse().unwrap_or(0);
    let delay: u64 = q("delay_ms").parse().unwrap_or(0);
    let body = &data[start..end];
    if chunk == 0 {
        s.write_all(body)?;
    } else {
        for piece in body.chunks(chunk) {
            s.write_all(piece)?;
            s.flush()?;
            std::thread::sleep(Duration::from_millis(delay));
        }
    }
    s.flush()
}

fn respond_json(s: &mut TcpStream, status: u16, v: &Value) -> std::io::Result<()> {
    respond(s, status, "application/json", v.to_string().as_bytes())
}

/// Fields of a multipart body: (name, filename, data).
fn multipart(req: &Req) -> Vec<(String, String, Vec<u8>)> {
    let ct = req
        .headers
        .iter()
        .find(|(k, _)| k == "content-type")
        .map(|(_, v)| v.as_str())
        .unwrap_or_default();
    let Some(b) = ct.split("boundary=").nth(1) else { return Vec::new() };
    let sep = format!("--{}", b.trim());
    let mut out = Vec::new();
    let body = &req.body;
    let mut pos = 0;
    while let Some(i) = find(body, sep.as_bytes(), pos) {
        let start = i + sep.len();
        if body[start..].starts_with(b"--") {
            break;
        }
        let Some(next) = find(body, sep.as_bytes(), start) else { break };
        let part = &body[start..next];
        let Some(h) = find(part, b"\r\n\r\n", 0) else { break };
        let head = String::from_utf8_lossy(&part[..h]).to_string();
        let mut data = &part[h + 4..];
        if data.ends_with(b"\r\n") {
            data = &data[..data.len() - 2];
        }
        let attr = |k: &str| {
            head.split(&format!("{k}=\""))
                .nth(1)
                .and_then(|r| r.split('"').next())
                .unwrap_or_default()
                .to_string()
        };
        out.push((attr("name"), attr("filename"), data.to_vec()));
        pos = next;
    }
    out
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    hay.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|p| p + from)
}

fn serve(mut s: TcpStream, spec: &Spec, state: &Arc<Mutex<State>>) -> std::io::Result<()> {
    let req = read_request(&mut s)?;
    {
        let mut st = state.lock().unwrap();
        st.requests.push(req.path.clone());
        st.saw_authorization |= req.headers.iter().any(|(k, _)| k == "authorization");
        st.active += 1;
        st.peak = st.peak.max(st.active);
    }
    if !spec.delay.is_zero() {
        std::thread::sleep(spec.delay);
    }
    state.lock().unwrap().active -= 1;
    if spec.unreadable.as_deref() == Some(&req.path) {
        return respond(&mut s, 200, "application/json", b"{");
    }
    if let Some(url) = &spec.redirect {
        return write_head(&mut s, 307, "text/plain", 0, &[("Location", format!("{url}{}", req.path))]);
    }
    let q = |k: &str| req.query.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap_or_default();
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/system_stats") => respond_json(&mut s, 200, &spec.stats),
        ("GET", "/object_info") => respond_json(&mut s, 200, &spec.object_info),
        ("GET", p) if p.starts_with("/object_info/") => {
            let class = url_decode(&p["/object_info/".len()..]);
            match spec.object_info.get(&class) {
                Some(c) => respond_json(&mut s, 200, &json!({class: c})),
                None => respond_json(&mut s, 200, &json!({})),
            }
        }
        ("POST", "/upload/image") => {
            let parts = multipart(&req);
            let field = |n: &str| {
                parts
                    .iter()
                    .find(|(k, _, _)| k == n)
                    .map(|(_, _, d)| String::from_utf8_lossy(d).to_string())
                    .unwrap_or_default()
            };
            let sub = field("subfolder");
            let Some((_, name, data)) = parts.iter().find(|(k, _, _)| k == "image") else {
                return respond_json(&mut s, 400, &json!({"error": "no image"}));
            };
            if let Some(limit) = spec.upload_limit.filter(|&n| data.len() > n) {
                let message = format!("Maximum request body size {limit} exceeded, actual body size {}", data.len());
                return respond(&mut s, 413, "text/plain", message.as_bytes());
            }
            if field("type") == "temp" && sub.is_empty() {
                let mut st = state.lock().unwrap();
                let saved = format!("{}.png", (b'a' + st.temp_names.len() as u8) as char);
                st.temp_names.push(name.clone());
                st.uploads.insert(saved.clone(), data.clone());
                return respond_json(&mut s, 200, &json!({"name":saved, "type":"temp", "subfolder":""}));
            }
            let key = if sub.is_empty() { name.clone() } else { format!("{sub}/{name}") };
            state.lock().unwrap().uploads.insert(key, data.clone());
            respond_json(&mut s, 200, &json!({"name": name, "subfolder": sub, "type": "input"}))
        }
        ("POST", "/prompt") => {
            let v: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let graph = v["prompt"].clone();
            // every class_type must be known, as the real server checks
            let mut errors = serde_json::Map::new();
            for (id, n) in graph.as_object().into_iter().flatten() {
                let class = n["class_type"].as_str().unwrap_or_default();
                if spec.object_info.get(class).is_none() {
                    errors.insert(id.clone(), json!({"class_type": class, "errors": [{"type": "invalid_prompt", "message": format!("Cannot execute because node {class} does not exist."), "details": format!("Node ID '#{id}'")}]}));
                }
            }
            if !errors.is_empty() {
                return respond_json(
                    &mut s,
                    400,
                    &json!({"error": {"type": "invalid_prompt", "message": "Cannot execute because a node is missing the class_type property.", "details": ""}, "node_errors": errors}),
                );
            }
            let mut st = state.lock().unwrap();
            st.prompts.push(graph);
            let id = format!("fake-{}", st.prompts.len());
            st.polls.insert(id.clone(), 0);
            respond_json(&mut s, 200, &json!({"prompt_id": id, "number": st.prompts.len(), "node_errors": {}}))
        }
        ("GET", p) if p.starts_with("/history/") => {
            let id = &p["/history/".len()..];
            let mut st = state.lock().unwrap();
            if spec.forget_prompts {
                return respond_json(&mut s, 200, &json!({}));
            }
            let polls = match st.polls.get_mut(id) {
                Some(n) => {
                    *n += 1;
                    *n
                }
                None => return respond_json(&mut s, 200, &json!({})),
            };
            let k: usize = id.trim_start_matches("fake-").parse().unwrap_or(1);
            let graph = st.prompts.get(k - 1).cloned().unwrap_or(Value::Null);
            // the outputs: the files uploaded into the input folder, copied into the graph's
            // output folder as f_00001.<ext>… (or from f_00000), once
            let folder = graph[&spec.input_node]["inputs"][&spec.input_field]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let out_dir = graph[&spec.output_node]["inputs"][&spec.output_dir_field]
                .as_str()
                .unwrap_or_default()
                .trim_end_matches("/f")
                .trim_end_matches('/')
                .to_string();
            if polls <= spec.polls_before_done {
                return respond_json(&mut s, 200, &json!({}));
            }
            if let Some(outputs) = &spec.preview {
                return respond_json(&mut s, 200, &json!({id:{"outputs":outputs}}));
            }
            let prefix = format!("{}/", folder.trim_end_matches('/'));
            let mut files = Vec::new();
            let mut keys: Vec<String> = st.uploads.keys().filter(|k| k.starts_with(&prefix) || **k == folder).cloned().collect();
            if let (Some((node, field)), Some(last)) = (&spec.output_length, keys.last().cloned()) {
                let n = graph[node]["inputs"][field].as_u64().unwrap_or(0) as usize;
                keys.truncate(n);
                keys.resize(n, last);
            }
            if polls == spec.polls_before_done + 1 {
                for (i, key) in keys.iter().enumerate() {
                    let ext = key.rsplit('.').next().unwrap_or("bin").to_string();
                    let name = if keys.len() == 1 && ext != "exr" && ext != "png" {
                        key.rsplit('/').next().unwrap_or(key).to_string()
                    } else {
                        format!("f_{:05}.{ext}", spec.output_start as usize + i)
                    };
                    let data = st.uploads[key].clone();
                    st.uploads.insert(format!("{out_dir}/{name}"), data);
                }
            }
            if spec.history_lists_outputs {
                let listed_dir = if spec.windows_subfolders {
                    out_dir.replace('/', "\\")
                } else {
                    out_dir.clone()
                };
                let mut names: Vec<String> = st
                    .uploads
                    .keys()
                    .filter(|k| k.starts_with(&format!("{out_dir}/")))
                    .map(|k| k[out_dir.len() + 1..].to_string())
                    .collect();
                names.sort();
                files = names
                    .into_iter()
                    .map(|name| json!({"filename": name, "subfolder": listed_dir, "type": "output"}))
                    .collect();
            }
            let outputs = if spec.history_lists_outputs {
                json!({&spec.output_node: {"images": files}})
            } else {
                json!({})
            };
            respond_json(
                &mut s,
                200,
                &json!({id: {"status": {"status_str": "success", "completed": true, "messages": []}, "outputs": outputs}}),
            )
        }
        ("GET", "/models") => respond_json(&mut s, 200, &json!(spec.models.keys().collect::<Vec<_>>())),
        ("GET", p) if p.starts_with("/models/") => match spec.models.get(&url_decode(&p["/models/".len()..])) {
            Some(files) => respond_json(&mut s, 200, &json!(files)),
            None => respond_json(&mut s, 404, &json!({"error": "no such folder"})),
        },
        ("GET", "/view") => {
            if q("type") == "temp" && q("subfolder") == "preview" {
                if let Some(data) = spec.files.get(&q("filename")) {
                    return respond(&mut s, 200, "image/png", data);
                }
            }
            // a Windows server lists subfolders with backslashes; both are accepted here
            let (name, sub) = (q("filename"), q("subfolder").replace('\\', "/"));
            if spec.missing_file.as_ref() == Some(&name) {
                return respond_json(&mut s, 404, &json!({}));
            }
            let key = if sub.is_empty() { name } else { format!("{sub}/{name}") };
            match state.lock().unwrap().uploads.get(&key) {
                Some(d) => respond(&mut s, 200, "application/octet-stream", d),
                None => respond_json(&mut s, 404, &json!({"error": "no such file"})),
            }
        }
        ("POST", "/free") => {
            state.lock().unwrap().frees.push(serde_json::from_slice(&req.body).unwrap());
            respond_json(&mut s, 200, &json!({}))
        }
        ("GET", "/queue") => {
            let st = state.lock().unwrap();
            if st.bad_queue {
                return respond_json(&mut s, 200, &json!({"queue_running":[]}));
            }
            let running: Vec<Value> = st.running.iter().map(|p| json!([0, p])).collect();
            let pending: Vec<Value> = st.pending.iter().map(|p| json!([1, p])).collect();
            respond_json(&mut s, 200, &json!({"queue_running": running, "queue_pending": pending}))
        }
        ("POST", "/queue") => {
            let v: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let mut st = state.lock().unwrap();
            st.cancelled
                .extend(v["delete"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string));
            respond_json(&mut s, 200, &json!({}))
        }
        ("POST", "/interrupt") => {
            let v: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let mut st = state.lock().unwrap();
            st.interrupts += 1;
            if let Some(p) = v["prompt_id"].as_str() {
                st.interrupted.push(p.to_string());
                if st.running.as_deref() == Some(p) {
                    st.running = None;
                }
            }
            respond_json(&mut s, 200, &json!({}))
        }
        (m, p) if (m == "GET" || m == "HEAD") && (p.starts_with("/file/") || p.starts_with("/gated/")) => serve_file(&mut s, &req, spec, state),
        _ => respond_json(&mut s, 404, &json!({"error": "unknown endpoint"})),
    }
}
