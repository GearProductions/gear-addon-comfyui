//! Track each server by process id and creation time, even while ComfyUI is busy.

use super::layout::Install;
use super::{spec, Backend};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How to start the server.
#[derive(Clone, Debug)]
pub struct Launch {
    pub port: u16,
    /// Open the port to other machines (`--listen 0.0.0.0`).
    pub listen_all: bool,
    pub backend: Backend,
    pub reserve_gb: f64,
}

/// The launch record is valid only while the process creation time matches.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "started_by", rename = "addon")]
pub struct Running {
    pub pid: u32,
    pub port: u16,
    pub listen_all: bool,
    pub reserve_gb: f64,
    started: u64,
    stamp: Option<u64>,
    direct: bool,
    #[serde(skip)]
    pid_file: PathBuf,
}

/// Seconds a terminated server gets to exit before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);

fn bindable(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// `preferred` when nothing listens on it, else the next free port above it.
pub fn free_port(preferred: u16) -> u16 {
    (preferred..=u16::MAX).find(|p| bindable(*p)).unwrap_or(preferred)
}

/// `logs/server.log`.
pub fn log_path(install: &Install) -> PathBuf {
    install.logs_dir().join("server.log")
}

fn pid_path(install: &Install) -> PathBuf {
    install.logs_dir().join("server.pid")
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Does `/system_stats` answer on this port, within a few seconds? Blocking up to its timeout:
/// the interface asks on a thread of its own, never on the one that draws.
#[cfg(test)]
fn answers(port: u16) -> bool {
    crate::comfy::Client::with_timeout(&format!("http://127.0.0.1:{port}"), Duration::from_secs(4)).is_ok_and(|c| c.check().is_ok())
}

/// Returns as soon as the process is recorded. ComfyUI can take a minute to load.
pub fn start(install: &Install, launch: &Launch) -> Result<Running, String> {
    let python = install.venv_python();
    if !python.is_file() {
        return Err(format!("The ComfyUI server is not installed: {} is missing", python.display()));
    }
    let main = install.comfy_dir().join("main.py");
    if !main.is_file() {
        return Err(format!("The ComfyUI server is not installed: {} is missing", main.display()));
    }
    if let Some(r) = tracked(install) {
        return Err(format!("The ComfyUI server is already running (process {}, port {})", r.pid, r.port));
    }
    if !bindable(launch.port) {
        return Err(format!(
            "Port {} is taken by another program: pick another port in the settings",
            launch.port
        ));
    }
    let logs = install.logs_dir();
    std::fs::create_dir_all(&logs).map_err(|e| format!("Cannot create {}: {e}", logs.display()))?;
    let log = log_path(install);
    if log.exists() {
        let _ = std::fs::rename(&log, logs.join("server.1.log"));
    }
    let out = std::fs::File::create(&log).map_err(|e| format!("Cannot write {}: {e}", log.display()))?;
    let err = out.try_clone().map_err(|e| format!("Cannot write {}: {e}", log.display()))?;
    let mut cmd = Command::new(&python);
    #[cfg(test)]
    cmd.env("GEAR_TEST_PORT", launch.port.to_string())
        .args(["--exact", "comfy_server::server::tests::child", "--nocapture"]);
    #[cfg(not(test))]
    cmd.args(spec::launch_args(install, launch));
    cmd.current_dir(if install.is_linked() { install.home() } else { install.comfy_dir() })
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));
    for (k, v) in spec::launch_env() {
        cmd.env(k, v);
    }
    super::platform::no_console(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("Cannot start {}: {e}", python.display()))?;
    let pid = child.id();
    let pid_file = pid_path(install);
    let stamp = super::platform::process_start_stamp(pid);
    // A Windows venv launcher needs its whole tree stopped, unlike portable Python.
    let direct = cfg!(windows) && install.is_linked() && !python.ancestors().skip(1).take(2).any(|p| p.join("pyvenv.cfg").is_file());
    let running = Running {
        pid,
        port: launch.port,
        listen_all: launch.listen_all,
        reserve_gb: launch.reserve_gb,
        direct,
        started: unix_now(),
        stamp,
        pid_file,
    };
    if let Err(e) = running.record() {
        if matches!(child.try_wait(), Ok(None)) {
            let _ = terminate(pid);
            let _ = child.kill();
            let _ = child.wait();
        }
        return Err(e);
    }
    // Reap the child even if another application stops it.
    std::thread::spawn(move || child.wait());
    Ok(running)
}

/// Whether the process now under the server's number is the one that was started: the creation
/// time must be known and match before adopting or stopping it.
fn same_process(noted: Option<u64>, now: Option<u64>) -> bool {
    match (noted, now) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// A server the add-on left running must still be loading or answering on its port.
#[cfg(test)]
fn running_at(install: &Install) -> Option<Running> {
    tracked(install).filter(|r| r.uptime() <= Duration::from_secs(180) || answers(r.port))
}

/// Stop, reinstall and removal must account for an unresponsive process too.
pub fn tracked(install: &Install) -> Option<Running> {
    let pid_file = pid_path(install);
    let text = std::fs::read_to_string(&pid_file).ok()?;
    if let Ok(mut r) = serde_json::from_str::<Running>(&text) {
        if r.alive() {
            r.pid_file = pid_file;
            return Some(r);
        }
    }
    let _ = std::fs::remove_file(pid_file);
    None
}

/// Asks the process to end: the whole tree on Windows (a venv's python is a launcher with the
/// interpreter as its child), SIGTERM elsewhere.
fn terminate(pid: u32) -> Result<(), String> {
    if cfg!(windows) {
        let mut c = Command::new("taskkill");
        c.args(["/PID", &pid.to_string(), "/T", "/F"]);
        super::platform::no_console(&mut c);
        let out = c.output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
        }
    } else {
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    Ok(())
}

impl Running {
    fn record(&self) -> Result<(), String> {
        if self.stamp.is_none() {
            return Err("Cannot verify the server process. Check the server log.".into());
        }
        let tmp = self.pid_file.with_extension("tmp");
        let text = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text)
            .and_then(|_| std::fs::rename(tmp, &self.pid_file))
            .map_err(|e| e.to_string())
    }

    pub fn uptime(&self) -> Duration {
        Duration::from_secs(unix_now().saturating_sub(self.started))
    }

    /// Is the process there?
    pub fn alive(&self) -> bool {
        same_process(self.stamp, super::platform::process_start_stamp(self.pid))
    }

    /// Terminates the server, kills it after five seconds, removes the pid file.
    pub fn stop(&self) -> Result<(), String> {
        // the number may belong to another program by now: it is not stopped
        if !self.alive() {
            let _ = std::fs::remove_file(&self.pid_file);
            return Ok(());
        }
        #[cfg(windows)]
        if !self.direct || !super::platform::stop_interpreter(self.pid, self.stamp) {
            terminate(self.pid)?;
        }
        #[cfg(not(windows))]
        terminate(self.pid)?;
        let until = Instant::now() + STOP_GRACE;
        while Instant::now() < until && self.alive() {
            std::thread::sleep(Duration::from_millis(100));
        }
        if !cfg!(windows) && self.alive() {
            let _ = Command::new("kill").args(["-KILL", &self.pid.to_string()]).status();
            let until = Instant::now() + Duration::from_secs(2);
            while Instant::now() < until && self.alive() {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        if self.alive() {
            return Err("Could not stop the server. Check process permissions.".into());
        }
        let _ = std::fs::remove_file(&self.pid_file);
        Ok(())
    }
}

/// The last `lines` lines of a log (read from its last 256 KB).
pub fn tail_log(path: &Path, lines: usize) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let keep = 256 * 1024;
    let mut buf = Vec::new();
    if len > keep {
        let _ = f.seek(SeekFrom::Start(len - keep));
    }
    let _ = f.read_to_end(&mut buf);
    let text = strip_ansi(&String::from_utf8_lossy(&buf));
    let all: Vec<&str> = text.lines().collect();
    let skip = all.len().saturating_sub(lines);
    all[skip..].join("\n")
}

/// A line as a terminal would show it, without its colour and cursor codes (`ESC [ … m`): the
/// server's logger colours its levels, and the window shows plain text.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        // ESC [ parameters final-letter; a lone ESC (or ESC + one char) is dropped too
        if it.peek() == Some(&'[') {
            it.next();
            while let Some(&n) = it.peek() {
                it.next();
                if n.is_ascii_alphabetic() || n == '~' {
                    break;
                }
            }
        } else {
            it.next();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The server log's colour codes are not shown in the window.
    #[test]
    fn colour_codes_are_taken_out() {
        assert_eq!(strip_ansi("\u{1b}[32m[INFO]\u{1b}[0m Device: cuda:0"), "[INFO] Device: cuda:0");
        assert_eq!(strip_ansi("plain ✓ text"), "plain ✓ text");
        assert_eq!(strip_ansi("\u{1b}[1;31merror\u{1b}[0m\u{1b}[K"), "error");
    }

    /// A process number given to another program since the server ended is not adopted (nor stopped).
    #[test]
    fn a_reused_process_number_is_not_the_server() {
        assert!(same_process(Some(5), Some(5)));
        assert!(!same_process(Some(5), Some(6)));
        assert!(!same_process(None, Some(6)));
        assert!(!same_process(Some(5), None));
        let me = std::process::id();
        let stamp = crate::comfy_server::platform::process_start_stamp(me);
        assert!(stamp.is_some(), "this system can tell when a process started");
        assert_eq!(stamp, crate::comfy_server::platform::process_start_stamp(me));
        let root = temp("pidreuse");
        let install = Install::managed(&root);
        std::fs::create_dir_all(install.logs_dir()).unwrap();
        let write = |stamp: Option<u64>, started: u64| {
            let text = serde_json::to_string(&Running {
                pid_file: pid_path(&install),
                pid: me,
                port: 1,
                listen_all: false,
                reserve_gb: 0.,
                direct: false,
                started,
                stamp,
            })
            .unwrap();
            std::fs::write(pid_path(&install), text).unwrap();
        };
        // this process's number with another process's creation time: refused, file removed
        write(stamp.map(|s| s.wrapping_add(1)), unix_now());
        assert!(running_at(&install).is_none());
        assert!(!pid_path(&install).is_file());
        // the right creation time, just started (loading): adopted
        write(stamp, unix_now());
        assert!(running_at(&install).is_some());
        // the right creation time, not answering long after the start (busy, or hung): not adopted
        // now, but the file stays, so that a later look adopts it or Stop can still end it
        write(stamp, 1);
        assert!(running_at(&install).is_none());
        assert!(pid_path(&install).is_file());
        assert_eq!(tracked(&install).unwrap().pid, me);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gear_comfyui_server_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn child() {
        let Ok(port) = std::env::var("GEAR_TEST_PORT") else { return };
        let listener = TcpListener::bind(("127.0.0.1", port.parse::<u16>().unwrap())).unwrap();
        eprintln!("stand-in server on {port}");
        for mut stream in listener.incoming().flatten() {
            use std::io::{BufRead, Write};
            let mut headers = std::io::BufReader::new(&stream).lines();
            assert!(headers.next().unwrap().unwrap().starts_with("GET /system_stats "));
            for line in headers {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .unwrap();
        }
    }

    #[test]
    fn free_port_skips_a_taken_one() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = l.local_addr().unwrap().port();
        let p = free_port(taken);
        // ports churn on a busy machine (the CI runner): the one found may already be taken again
        // when checked, so only the skip is asserted here, the freeness on the next answer
        assert!(p > taken, "{p} > {taken}");
        drop(l);
        // the answer starts its search at the port asked. Whether it is still free is not
        // asserted: on a busy machine (the CI runner, the other tests) another process can take
        // it between free_port and a second check
        let q = free_port(p);
        assert!(q >= p, "{q} >= {p}");
        let log = temp("tail").join("x.log");
        std::fs::write(&log, "a\nb\nc\nd\n").unwrap();
        assert_eq!(tail_log(&log, 2), "c\nd");
        assert_eq!(tail_log(&log.with_extension("none"), 2), "");
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }

    #[test]
    fn start_health_stop() {
        let root = temp("run");
        let install = Install::managed(&root);
        std::fs::create_dir_all(install.venv_python().parent().unwrap()).unwrap();
        std::fs::create_dir_all(install.comfy_dir()).unwrap();
        std::fs::copy(std::env::current_exe().unwrap(), install.venv_python()).unwrap();
        std::fs::write(install.comfy_dir().join("main.py"), "").unwrap();
        let port = free_port(18488);
        let launch = Launch {
            port,
            listen_all: false,
            backend: Backend::Cpu,
            reserve_gb: 3.5,
        };
        let r = start(&install, &launch).unwrap();
        assert_eq!(r.port, port);
        let t = Instant::now();
        while !answers(r.port) && t.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(answers(r.port), "the stand-in answers: log: {}", tail_log(&log_path(&install), 20));
        assert!(r.alive());
        assert!(pid_path(&install).is_file());
        let record: serde_json::Value = serde_json::from_slice(&std::fs::read(pid_path(&install)).unwrap()).unwrap();
        assert_eq!(record["started_by"], "addon");
        let e = start(&install, &launch).unwrap_err();
        assert!(e.contains("already running"), "{e}");
        // A second panel finds the same server.
        let adopted = running_at(&install).expect("adopted from the pid file");
        assert_eq!((adopted.pid, adopted.port), (r.pid, port));
        assert_eq!(adopted.reserve_gb, 3.5);
        assert!(adopted.alive() && answers(adopted.port));
        r.stop().unwrap();
        assert!(!r.alive());
        assert!(!pid_path(&install).is_file(), "the pid file is removed");
        let t = Instant::now();
        while answers(port) && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!answers(port), "nothing listens any more");
        assert!(!adopted.alive());
        assert!(running_at(&install).is_none());
        let log = tail_log(&log_path(&install), 5);
        assert!(log.contains("stand-in server on"), "{log}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
