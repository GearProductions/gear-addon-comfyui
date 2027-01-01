//! Commands run during an install (uv, Python), their output streamed line by line into the
//! events, cancellable: the cancel flag kills the child. No console window flashes on Windows.

use super::{Cancel, Event, Sink};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Lines of output kept for the error text when the command fails.
const KEPT_LINES: usize = 20;

/// Runs `program` with `args` (in `cwd` when given, with `env` added), sends every line of its
/// stdout and stderr as `Event::Line`, and returns when it exits. A non-zero exit is an error
/// naming the status, with the last lines of output. The cancel flag kills the child and gives
/// an error too (the caller tells cancellation from failure by the flag).
pub fn run(program: &Path, args: &[String], cwd: Option<&Path>, env: &[(String, String)], sink: &Sink, cancel: &Cancel) -> Result<(), String> {
    let name = program
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| program.display().to_string());
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    super::platform::no_console(&mut cmd);
    let _ = sink.send(Event::Line(format!("> {name} {}", args.join(" "))));
    let mut child = cmd.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("{} is not there: {e}", program.display()),
        _ => format!("Cannot start {}: {e}", program.display()),
    })?;
    let kept: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let readers: Vec<_> = [
        child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>),
        child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .flatten()
    .map(|stream| {
        let (sink, kept) = (sink.clone(), kept.clone());
        std::thread::spawn(move || pump(stream, &sink, &kept))
    })
    .collect();
    let mut cancelled = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(e) => break Err(format!("{name}: {e}")),
        }
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            let _ = child.kill();
            break child.wait().map_err(|e| format!("{name}: {e}"));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    for r in readers {
        let _ = r.join();
    }
    let status = status?;
    if cancelled {
        return Err(format!("{name} was stopped"));
    }
    if status.success() {
        return Ok(());
    }
    let tail: Vec<String> = kept.lock().unwrap_or_else(|p| p.into_inner()).iter().cloned().collect();
    let code = status
        .code()
        .map(|c| format!("exit code {c}"))
        .unwrap_or_else(|| "stopped by a signal".to_string());
    if tail.is_empty() {
        Err(format!("{name} failed ({code})"))
    } else {
        Err(format!("{name} failed ({code}):\n{}", tail.join("\n")))
    }
}

/// Reads one stream to its end, line by line (bytes, lossy UTF-8, CR stripped: uv draws
/// progress with carriage returns), sending each line and keeping the last ones.
fn pump(stream: Box<dyn Read + Send>, sink: &Sink, kept: &Mutex<VecDeque<String>>) {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&buf);
        // a line redrawn with carriage returns: keep its last state
        let line = text.trim_end_matches(['\n', '\r']).rsplit('\r').next().unwrap_or_default().to_string();
        if line.trim().is_empty() {
            continue;
        }
        {
            let mut k = kept.lock().unwrap_or_else(|p| p.into_inner());
            if k.len() == KEPT_LINES {
                k.pop_front();
            }
            k.push_back(line.clone());
        }
        let _ = sink.send(Event::Line(super::server::strip_ansi(&line)));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;

    #[test]
    fn child() {
        match std::env::var("GEAR_TEST_CHILD").as_deref() {
            Ok("lines") => {
                println!("\n1");
                eprintln!("2");
            }
            Ok("fail") => {
                eprintln!("nearly");
                std::process::exit(3);
            }
            Ok("wait") => std::thread::sleep(Duration::from_secs(30)),
            _ => {}
        }
    }
    fn invoke(mode: &str, tx: &Sink, cancel: &Cancel) -> Result<(), String> {
        run(
            &std::env::current_exe().unwrap(),
            &[
                "--exact".into(),
                "comfy_server::runner::tests::child".into(),
                "--nocapture".into(),
                "--quiet".into(),
            ],
            None,
            &[("GEAR_TEST_CHILD".into(), mode.into())],
            tx,
            cancel,
        )
    }
    #[test]
    fn streams_both_outputs_and_reports_the_exit_code() {
        let (tx, rx) = mpsc::channel();
        let cancel: Cancel = Arc::new(AtomicBool::new(false));
        invoke("lines", &tx, &cancel).unwrap();
        let lines: Vec<String> = rx
            .try_iter()
            .filter_map(|e| if let Event::Line(l) = e { Some(l) } else { None })
            .collect();
        assert!(lines.contains(&"1".to_string()) && lines.contains(&"2".to_string()), "{lines:?}");
        assert!(lines[0].starts_with("> "), "the command itself is logged first: {lines:?}");
        // a failure names the status and keeps the last lines
        let e = invoke("fail", &tx, &cancel).unwrap_err();
        assert!(e.contains("exit code 3") && e.contains("nearly"), "{e}");
        // a program that is not there
        let e = run(Path::new("no-such-program-gear"), &[], None, &[], &tx, &cancel).unwrap_err();
        assert!(e.contains("not there") || e.contains("Cannot start"), "{e}");
    }

    #[test]
    fn cancel_kills_the_child() {
        let (tx, _rx) = mpsc::channel();
        let cancel: Cancel = Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            c2.store(true, Ordering::Relaxed);
        });
        let t = std::time::Instant::now();
        let e = invoke("wait", &tx, &cancel).unwrap_err();
        assert!(e.contains("stopped"), "{e}");
        assert!(t.elapsed() < Duration::from_secs(10), "killed, not waited for");
    }
}
