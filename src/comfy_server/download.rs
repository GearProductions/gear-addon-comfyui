//! Files over HTTPS (uv, ComfyUI, the node packs, the model files): streamed to `<dest>.part`,
//! resumed where a previous attempt stopped, retried when the network drops, verified by sha256
//! (the caller's, or the one Hugging Face puts in its etag), then renamed into place. A gated
//! model answers 401 without a token and 403 while its licence is not accepted: both become
//! errors that say what to do. The token goes in the request header and nowhere else.

use super::{Cancel, Event, Sink};
use gear_fetch::{host_of, part_path, Client, Download, Error as FetchError, Method, Request, Retry, Rules};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// How a file is fetched.
#[derive(Clone, Copy, Default)]
pub struct Options<'a> {
    /// Sent as `Authorization: Bearer` (Hugging Face).
    pub token: Option<&'a str>,
    /// Hex sha256 the file must have.
    pub sha256: Option<&'a str>,
    /// Continue a `.part` left by an earlier attempt instead of starting over.
    pub resume: bool,
}

#[derive(Debug)]
pub enum Error {
    /// The host wants a token (a gated model, no token given or a token it refused).
    NeedsToken,
    /// The token is fine, the model's licence is not accepted yet.
    NeedsLicence,
    /// Any other HTTP answer: status and reason.
    Http(u16, String),
    /// Network or disk; its text is plain words ("No internet connection, or … is unreachable").
    Io(std::io::Error),
    Checksum {
        expected: String,
        got: String,
    },
    Cancelled,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NeedsToken => write!(
                f,
                "To download this file, enter your Hugging Face token under Models in the ComfyUI panel. The token must have read access."
            ),
            Error::NeedsLicence => write!(
                f,
                "Hugging Face asks you to accept this model's licence first: open the model's page, click Agree, then try again"
            ),
            Error::Http(code, reason) => write!(f, "The server answered {code} {reason}"),
            Error::Io(e) => write!(f, "{e}"),
            Error::Checksum { expected, got } => write!(
                f,
                "The downloaded file is damaged (its checksum is {got}, {expected} expected): it was removed, try again"
            ),
            Error::Cancelled => f.write_str("Cancelled"),
        }
    }
}

impl std::error::Error for Error {}

/// A network or disk failure with its explanation.
fn io_error(kind: std::io::ErrorKind, text: String) -> Error {
    Error::Io(std::io::Error::new(kind, text))
}

/// What a HEAD request says about a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    pub size: Option<u64>,
    /// From the etag when it is a sha256 (Hugging Face's `X-Linked-Etag`).
    pub sha256: Option<String>,
    /// The HTTP status as answered (a redirect, 302, is not followed: Hugging Face puts the
    /// size and the checksum on it).
    pub status: u16,
}

/// At most this often, a `Progress` event.
const PROGRESS_EVERY: Duration = Duration::from_millis(200);
const RETRY: Retry = Retry {
    tries: 6,
    first_wait: Duration::from_secs(2),
    stall: Duration::from_secs(30),
};
/// The rate is measured over this long.
const RATE_WINDOW: Duration = Duration::from_secs(3);

pub(super) fn client(token: Option<&str>) -> Client {
    Client::new(gear_fetch::Config {
        rules: Rules::Open,
        system_proxy: true,
        user_agent: "GearComfyUI".into(),
        connect: Duration::from_secs(20),
        hf_token: token.map(str::to_owned),
    })
}

/// Hugging Face, by its hosts.
pub fn is_hugging_face(url: &str) -> bool {
    let h = host_of(url);
    h == "huggingface.co" || h.ends_with(".huggingface.co") || h == "hf.co" || h.ends_with(".hf.co")
}

fn classify(e: FetchError, gated: bool) -> Error {
    use std::io::ErrorKind;
    match e {
        FetchError::Status { status, .. } => http_error(status, gated),
        FetchError::Network { url, why, tries } => {
            let host = host_of(&url);
            if tries.is_some() {
                io_error(
                    ErrorKind::NotConnected,
                    format!("No internet connection, or {host} is unreachable ({why})"),
                )
            } else {
                io_error(ErrorKind::Other, format!("Cannot download from {host}: {why}"))
            }
        }
        FetchError::Io { path, error } => io_error(error.kind(), format!("{}: {error}", path.display())),
        FetchError::Hash { expected, got, .. } => Error::Checksum { expected, got },
        FetchError::Cancelled => Error::Cancelled,
        FetchError::Size { expected, got, .. } => io_error(ErrorKind::InvalidData, format!("The file has {got} bytes, expected {expected}")),
        other => io_error(ErrorKind::Other, other.to_string()),
    }
}

fn http_error(status: u16, gated: bool) -> Error {
    match status {
        401 if gated => Error::NeedsToken,
        403 if gated => Error::NeedsLicence,
        _ => {
            let reason = http::StatusCode::from_u16(status)
                .ok()
                .and_then(|s| s.canonical_reason())
                .unwrap_or_default();
            Error::Http(status, reason.into())
        }
    }
}

/// The sha256 an etag carries, when it is one (64 hex digits, quotes and `W/` stripped).
fn sha_from_etag(etag: &str) -> Option<String> {
    let e = etag.trim().trim_start_matches("W/").trim_matches('"').to_ascii_lowercase();
    gear_fetch::hf::is_sha256(&e).then_some(e)
}

fn probe(client: &Client, url: &str) -> Result<gear_fetch::Reply, Error> {
    let request = Request {
        method: Method::Head,
        total: Duration::from_secs(60),
        ..Request::default()
    };
    client.send_once(url, request).map_err(|e| classify(e, false))
}

/// A redirect can carry the file's metadata on the first hop.
pub fn head(url: &str, token: Option<&str>) -> Result<Head, Error> {
    probe(&client(token), url).map(|r| metadata(&r))
}

fn metadata(r: &gear_fetch::Reply) -> Head {
    let status = r.status();
    if !(200..400).contains(&status) {
        // a refusal's content-length is the size of its error text, not the file's
        return Head {
            size: None,
            sha256: None,
            status,
        };
    }
    // A redirect's Content-Length describes the redirect page.
    let size = r
        .header("x-linked-size")
        .or_else(|| if status < 300 { r.header("content-length") } else { None })
        .and_then(|s| s.trim().parse().ok());
    let sha256 = r.header("x-linked-etag").or_else(|| r.header("etag")).and_then(sha_from_etag);
    Head { size, sha256, status }
}

/// Progress events, throttled, with the rate over the last seconds.
struct Progress<'a> {
    sink: &'a Sink,
    last: Option<Instant>,
    samples: VecDeque<(Instant, u64)>,
}

impl<'a> Progress<'a> {
    fn new(sink: &'a Sink) -> Self {
        Progress {
            sink,
            last: None,
            samples: VecDeque::new(),
        }
    }

    fn report(&mut self, done: u64, total: Option<u64>, force: bool) {
        let now = Instant::now();
        if !force && self.last.is_some_and(|t| now.duration_since(t) < PROGRESS_EVERY) {
            return;
        }
        self.samples.push_back((now, done));
        while self.samples.len() > 1 && now.duration_since(self.samples[0].0) > RATE_WINDOW {
            self.samples.pop_front();
        }
        let rate = match self.samples.front() {
            Some(&(t0, d0)) if now > t0 => (done.saturating_sub(d0)) as f64 / now.duration_since(t0).as_secs_f64(),
            _ => 0.0,
        };
        self.last = Some(now);
        let _ = self.sink.send(Event::Progress { done, total, rate });
    }
}

/// Downloads `url` into `dest`. A file already there with the expected checksum is kept.
pub fn fetch(url: &str, dest: &Path, opt: &Options, sink: &Sink, cancel: &Cancel) -> Result<(), Error> {
    fetch_with_retry(url, dest, opt, sink, cancel, RETRY)
}

fn fetch_with_retry(url: &str, dest: &Path, opt: &Options, sink: &Sink, cancel: &Cancel, retry: Retry) -> Result<(), Error> {
    let name = dest.file_name().unwrap_or_default().to_string_lossy();
    let mut expected = opt.sha256.map(|s| s.trim().to_ascii_lowercase());
    if dest.is_file() {
        match &expected {
            Some(exp) if gear_fetch::sha256_file(dest).map_err(|e| classify(e, false))? != *exp => {
                std::fs::remove_file(dest).map_err(Error::Io)?;
            }
            _ => {
                let _ = sink.send(Event::Line(format!("{name}: already downloaded")));
                return Ok(());
            }
        }
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(Error::Io)?;
    }
    let part = part_path(dest);
    if !opt.resume && part.exists() {
        std::fs::remove_file(&part).map_err(Error::Io)?;
    }
    let client = client(opt.token);
    // A failed HEAD gets one quick retry so an offline user needn't wait for all the GET retries.
    let mut probe_result = probe(&client, url);
    if matches!(&probe_result, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotConnected) {
        for _ in 0..10 {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        probe_result = probe(&client, url);
    }
    let mut gated = is_hugging_face(url);
    let mut size = None;
    match probe_result {
        Ok(r) => {
            let h = metadata(&r);
            if gated && matches!(h.status, 401 | 403) {
                return Err(http_error(h.status, true));
            }
            gated |= r.header("x-error-code").is_some();
            size = h.size;
            expected = expected.or(h.sha256);
        }
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotConnected => return Err(Error::Io(e)),
        Err(_) => {}
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    let start = std::fs::metadata(&part).map_or(0, |m| m.len());
    if start > 0 {
        let _ = sink.send(Event::Line(format!("{name}: resuming at {start} bytes (Range request)")));
    }
    let mut progress = Progress::new(sink);
    progress.report(start, size, true);
    let opts = Download {
        retry,
        sha256: expected.as_deref(),
        size,
        progress: Some(&mut |done, total: Option<u64>| progress.report(done, total.or(size), false)),
        cancel: Some(cancel),
    };
    let done = client
        .download_with_notice(url, dest, opts, &mut |why, attempt, wait| {
            let _ = sink.send(Event::Line(format!("{name}: {why}. Retry {attempt} in {} s", wait.as_secs())));
        })
        .map_err(|e| classify(e, gated))?;
    progress.report(done, size.or(Some(done)), true);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comfy::fake::{FakeServer, Spec};
    use gear_fetch::hf::takes_token;
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::{mpsc, Arc};

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gear_comfyui_download_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn payload(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8 ^ (i / 251) as u8).collect()
    }

    fn server(files: &[(&str, Vec<u8>)]) -> FakeServer {
        let mut spec = Spec::new(serde_json::json!({}), "1", "x", "2", "y");
        for (name, data) in files {
            spec.file_etags.insert(name.to_string(), hex::encode(Sha256::digest(data)));
            spec.files.insert(name.to_string(), data.clone());
        }
        FakeServer::start(spec)
    }

    fn sink() -> (Sink, mpsc::Receiver<Event>, Cancel) {
        let (tx, rx) = mpsc::channel();
        (tx, rx, Arc::new(AtomicBool::new(false)))
    }

    /// A server that sends `first` bytes of `data` and then says nothing (the connection stays open); a
    /// request with a Range gets the rest at once when `serve_rest`.
    fn stalling_server(data: Vec<u8>, first: usize, serve_rest: bool) -> (String, Arc<AtomicBool>) {
        use std::io::{BufRead, BufReader};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/m.bin", l.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for s in l.incoming() {
                let Ok(mut s) = s else { break };
                if stopped.load(Ordering::Relaxed) {
                    break;
                }
                let mut from = 0usize;
                let mut lines = BufReader::new(s.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if lines.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(r) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        from = r.trim().trim_end_matches('-').parse().unwrap_or(0);
                    }
                }
                let n = data.len();
                if from > 0 && serve_rest {
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{}/{n}\r\nConnection: close\r\n\r\n",
                        n - from,
                        n - 1
                    );
                    let _ = s.write_all(head.as_bytes());
                    let _ = s.write_all(&data[from..]);
                } else {
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {n}\r\n\r\n");
                    let _ = s.write_all(head.as_bytes());
                    let _ = s.write_all(&data[..first]);
                    held.push(s);
                }
            }
        });
        (url, stop)
    }

    #[test]
    fn a_stalled_connection_is_dropped_and_resumed() {
        let data = payload(300_000);
        let (url, stop) = stalling_server(data.clone(), 100_000, true);
        let root = temp("stall");
        let dest = root.join("m.bin");
        let (tx, rx, cancel) = sink();
        let t = Instant::now();
        fetch_with_retry(
            &url,
            &dest,
            &Options {
                resume: true,
                ..Options::default()
            },
            &tx,
            &cancel,
            Retry {
                stall: Duration::from_millis(1500),
                ..RETRY
            },
        )
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert!(t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
        let lines: Vec<String> = rx
            .try_iter()
            .filter_map(|e| if let Event::Line(l) = e { Some(l) } else { None })
            .collect();
        assert_eq!(lines, ["m.bin: timeout: per read. Retry 1 in 2 s"]);
        stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(url.trim_start_matches("http://").split('/').next().unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cancel_works_during_a_stalled_read() {
        let data = payload(300_000);
        let (url, stop) = stalling_server(data, 100_000, false);
        let root = temp("stallcancel");
        let dest = root.join("m.bin");
        let (tx, _rx, cancel) = sink();
        let c2 = cancel.clone();
        let part = part_path(&dest);
        let watcher = std::thread::spawn(move || {
            // The bytes sent have arrived: the read after them is the one that waits.
            let start = Instant::now();
            while std::fs::metadata(&part).map_or(0, |m| m.len()) == 0 && start.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_millis(300));
            let t = Instant::now();
            c2.store(true, Ordering::Relaxed);
            t
        });
        let r = fetch(
            &url,
            &dest,
            &Options {
                resume: true,
                ..Options::default()
            },
            &tx,
            &cancel,
        );
        assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
        let elapsed = watcher.join().unwrap().elapsed();
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
        assert!(std::fs::metadata(part_path(&dest)).unwrap().len() > 0);
        stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(url.trim_start_matches("http://").split('/').next().unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn full_download_verified_and_progress_reported() {
        let data = payload(600_000);
        let srv = server(&[("a.bin", data.clone())]);
        let root = temp("full");
        let dest = root.join("sub").join("a.bin");
        let (tx, rx, cancel) = sink();
        let url = format!("{}/file/a.bin?chunk=65536&delay_ms=5", srv.url);
        fetch(
            &url,
            &dest,
            &Options {
                resume: true,
                ..Options::default()
            },
            &tx,
            &cancel,
        )
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert!(!part_path(&dest).exists());
        let events: Vec<Event> = rx.try_iter().collect();
        let progress: Vec<(u64, Option<u64>)> = events
            .iter()
            .filter_map(|e| {
                if let Event::Progress { done, total, .. } = e {
                    Some((*done, *total))
                } else {
                    None
                }
            })
            .collect();
        assert!(progress.len() >= 2, "{progress:?}");
        assert_eq!(progress.last().unwrap(), &(600_000, Some(600_000)));
        assert!(
            progress.iter().all(|(_, t)| *t == Some(600_000)),
            "the size is known from the start: {progress:?}"
        );
        assert_eq!(srv.state.lock().unwrap().ranges.len(), 0, "no Range on a fresh download");
        // the head
        let h = head(&format!("{}/file/a.bin", srv.url), None).unwrap();
        assert_eq!(
            h,
            Head {
                size: Some(600_000),
                sha256: Some(hex::encode(Sha256::digest(&data))),
                status: 200
            }
        );
        // already there: kept, with no request
        let n = srv.state.lock().unwrap().file_requests;
        fetch(
            &url,
            &dest,
            &Options {
                sha256: Some(&hex::encode(Sha256::digest(&data))),
                ..Options::default()
            },
            &tx,
            &cancel,
        )
        .unwrap();
        assert_eq!(srv.state.lock().unwrap().file_requests, n);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resume_sends_one_range_request() {
        let data = payload(400_000);
        let srv = server(&[("b.bin", data.clone())]);
        let root = temp("resume");
        let dest = root.join("b.bin");
        std::fs::write(part_path(&dest), &data[..200_000]).unwrap();
        let (tx, _rx, cancel) = sink();
        fetch(
            &format!("{}/file/b.bin", srv.url),
            &dest,
            &Options {
                resume: true,
                ..Options::default()
            },
            &tx,
            &cancel,
        )
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert_eq!(srv.state.lock().unwrap().ranges, ["bytes=200000-"]);
        // without resume, the part is thrown away
        std::fs::write(part_path(&dest), b"garbage").unwrap();
        std::fs::remove_file(&dest).unwrap();
        fetch(&format!("{}/file/b.bin", srv.url), &dest, &Options::default(), &tx, &cancel).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert_eq!(srv.state.lock().unwrap().ranges.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn checksum_mismatch_is_refused() {
        let data = payload(50_000);
        let srv = server(&[("c.bin", data.clone())]);
        let root = temp("sum");
        let dest = root.join("c.bin");
        let (tx, _rx, cancel) = sink();
        let wrong = "0".repeat(64);
        let e = fetch(
            &format!("{}/file/c.bin", srv.url),
            &dest,
            &Options {
                sha256: Some(&wrong),
                ..Options::default()
            },
            &tx,
            &cancel,
        )
        .unwrap_err();
        assert!(
            matches!(&e, Error::Checksum { expected, got } if *expected == wrong && *got == hex::encode(Sha256::digest(&data))),
            "{e:?}"
        );
        assert!(!dest.exists() && !part_path(&dest).exists(), "nothing left behind");
        assert!(e.to_string().contains("damaged"));
        // the host's own etag is trusted when the caller gives none: a wrong one refuses the file
        let mut spec = Spec::new(serde_json::json!({}), "1", "x", "2", "y");
        spec.files.insert("d.bin".into(), data.clone());
        spec.file_etags.insert("d.bin".into(), "f".repeat(64));
        let srv2 = FakeServer::start(spec);
        let e = fetch(
            &format!("{}/file/d.bin", srv2.url),
            &root.join("d.bin"),
            &Options::default(),
            &tx,
            &cancel,
        )
        .unwrap_err();
        assert!(matches!(e, Error::Checksum { .. }), "{e:?}");
        // a right etag passes
        fetch(&format!("{}/file/c.bin", srv.url), &dest, &Options::default(), &tx, &cancel).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn token_is_never_sent_to_the_stand_in() {
        let data = payload(1000);
        let srv = server(&[("g.bin", data.clone())]);
        let root = temp("token");
        let dest = root.join("g.bin");
        let (tx, _rx, cancel) = sink();
        let url = format!("{}/file/g.bin", srv.url);
        let opt = Options {
            token: Some("hf_good"),
            ..Options::default()
        };
        fetch(&url, &dest, &opt, &tx, &cancel).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        let state = srv.state.lock().unwrap();
        assert_eq!(state.file_requests, 2, "one HEAD and GET");
        assert!(!state.saw_authorization);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gated_files_map_401_and_403() {
        let srv = server(&[]);
        let root = temp("gated");
        let dest = root.join("g.bin");
        let (tx, _rx, cancel) = sink();
        let url = format!("{}/gated/g.bin", srv.url);
        let opt = Options::default();
        let e = fetch(&url, &dest, &opt, &tx, &cancel).unwrap_err();
        assert!(matches!(e, Error::NeedsToken), "{e:?}");
        assert!(e.to_string().contains("enter your Hugging Face token"));
        let e = fetch(&format!("{url}?status=403"), &dest, &opt, &tx, &cancel).unwrap_err();
        assert!(matches!(e, Error::NeedsLicence), "{e:?}");
        assert!(e.to_string().contains("click Agree"));
        assert!(!srv.state.lock().unwrap().saw_authorization);
        // a missing file is a plain HTTP error; an unreachable host says so
        let e = fetch(
            &format!("{}/file/nope.bin", srv.url),
            &root.join("n.bin"),
            &Options::default(),
            &tx,
            &cancel,
        )
        .unwrap_err();
        assert!(matches!(&e, Error::Http(404, r) if r == "Not Found"), "{e:?}");
        let e = fetch("http://127.0.0.1:9/file/x", &root.join("x.bin"), &Options::default(), &tx, &cancel).unwrap_err();
        assert!(matches!(&e, Error::Io(s) if s.to_string().contains("127.0.0.1")), "{e:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cancel_keeps_the_part_for_a_later_resume() {
        let data = payload(2_000_000);
        let srv = server(&[("e.bin", data.clone())]);
        let root = temp("cancel");
        let dest = root.join("e.bin");
        let (tx, rx, cancel) = sink();
        let url = format!("{}/file/e.bin?chunk=65536&delay_ms=20", srv.url);
        let c2 = cancel.clone();
        let watcher = std::thread::spawn(move || {
            // cancel once some bytes are in, well before the end
            for e in rx.iter() {
                if let Event::Progress { done, .. } = e {
                    if done >= 200_000 {
                        c2.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        });
        let r = fetch(
            &url,
            &dest,
            &Options {
                resume: true,
                ..Options::default()
            },
            &tx,
            &cancel,
        );
        drop(tx);
        let _ = watcher.join();
        assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
        let part = std::fs::metadata(part_path(&dest)).map(|m| m.len()).unwrap_or(0);
        assert!(part > 0 && part < 2_000_000, "part of {part} bytes kept");
        // the rest comes with one Range request
        let (tx, _rx, cancel) = sink();
        fetch(
            &format!("{}/file/e.bin", srv.url),
            &dest,
            &Options {
                resume: true,
                ..Options::default()
            },
            &tx,
            &cancel,
        )
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert_eq!(srv.state.lock().unwrap().ranges, [format!("bytes={part}-")]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hosts_and_etags() {
        assert_eq!(host_of("https://huggingface.co/Lightricks/LTX-2.5/resolve/main/x"), "huggingface.co");
        assert_eq!(host_of("http://127.0.0.1:8188/file/a?b=1"), "127.0.0.1");
        assert!(is_hugging_face("https://cdn-lfs.huggingface.co/x") && is_hugging_face("https://hf.co/x"));
        assert!(!is_hugging_face("https://github.com/x"));
        // the token goes to Hugging Face, over https, nowhere else
        assert!(takes_token("https://huggingface.co/a/b/resolve/main/x"));
        for alias in ["https://cdn-lfs.huggingface.co/x", "HTTPS://hf.co/x"] {
            assert!(is_hugging_face(alias), "{alias}");
            assert!(!takes_token(alias), "{alias}");
        }
        for no in [
            "http://huggingface.co/x",
            "https://github.com/a/b/archive/c.tar.gz",
            "https://example.com/x",
            "https://huggingface.co.example.com/x",
            "https://user@evil.example/x",
            "ftp://hf.co/x",
            "https://",
        ] {
            assert!(!takes_token(no), "{no}");
        }
        assert!(
            !takes_token("https://api.github.com/repos/a/b/tarball/c"),
            "nothing of GitHub's takes a token"
        );
        assert_eq!(
            sha_from_etag("\"f15ec21298c160472217e881c1d33dc8312cec2f152e7fa1f9613d299cad3e3f\""),
            Some("f15ec21298c160472217e881c1d33dc8312cec2f152e7fa1f9613d299cad3e3f".into())
        );
        assert_eq!(sha_from_etag("W/\"7e-ZAf7l9Xd/hW8408S8VqNpR3Q2cQ\""), None);
        assert_eq!(
            part_path(Path::new("/m/loras/x.safetensors")),
            PathBuf::from("/m/loras/x.safetensors.part")
        );
    }
}
