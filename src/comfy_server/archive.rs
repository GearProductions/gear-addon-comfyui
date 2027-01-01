//! Unpacking what gets downloaded: tar.gz (uv on Linux and macOS, ComfyUI, the node packs) in
//! process, zip (uv on Windows) through the system's `tar`, which reads zips on Windows 10 and
//! later and on macOS.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveKind {
    TarGz,
    Zip,
}

impl ArchiveKind {
    /// The kind a file name says, by its extension.
    pub fn of_name(name: &str) -> Option<ArchiveKind> {
        let n = name.to_ascii_lowercase();
        if n.ends_with(".tar.gz") || n.ends_with(".tgz") {
            Some(ArchiveKind::TarGz)
        } else if n.ends_with(".zip") {
            Some(ArchiveKind::Zip)
        } else {
            None
        }
    }
}

/// Unpacks `file` into `into` (created). Entries that would land outside `into` are refused.
pub fn extract(file: &Path, kind: ArchiveKind, into: &Path) -> Result<(), String> {
    std::fs::create_dir_all(into).map_err(|e| format!("Cannot create {}: {e}", into.display()))?;
    match kind {
        ArchiveKind::TarGz => extract_tar_gz(file, into),
        ArchiveKind::Zip => extract_zip(file, into),
    }
}

fn extract_tar_gz(file: &Path, into: &Path) -> Result<(), String> {
    let f = std::fs::File::open(file).map_err(|e| format!("Cannot open {}: {e}", file.display()))?;
    let gz = flate2::read::GzDecoder::new(std::io::BufReader::with_capacity(1 << 20, f));
    let mut ar = tar::Archive::new(gz);
    ar.set_preserve_permissions(true);
    ar.set_overwrite(true);
    ar.unpack(into)
        .map_err(|e| format!("Cannot unpack {} into {}: {e}", file.display(), into.display()))
}

/// The programs that read a zip here, in the order tried: the system's tar on Windows (bsdtar,
/// `C:\Windows\System32\tar.exe`; a GNU tar further up the PATH cannot read zips), `unzip` then
/// `tar` elsewhere.
fn zip_readers() -> Vec<(PathBuf, Vec<&'static str>)> {
    let mut v = Vec::new();
    if cfg!(windows) {
        let sys = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("C:\\Windows"));
        let system_tar = sys.join("System32").join("tar.exe");
        if system_tar.is_file() {
            v.push((system_tar, vec!["-xf"]));
        }
        v.push((PathBuf::from("tar"), vec!["-xf"]));
    } else {
        v.push((PathBuf::from("unzip"), vec!["-q", "-o"]));
        v.push((PathBuf::from("tar"), vec!["-xf"]));
    }
    v
}

fn extract_zip(file: &Path, into: &Path) -> Result<(), String> {
    let mut missing = Vec::new();
    for (program, flags) in zip_readers() {
        let mut cmd = std::process::Command::new(&program);
        cmd.args(&flags).arg(file);
        if program.file_stem().is_some_and(|s| s == "unzip") {
            cmd.arg("-d").arg(into);
        } else {
            cmd.arg("-C").arg(into);
        }
        super::platform::no_console(&mut cmd);
        match cmd.output() {
            Ok(out) if out.status.success() => return Ok(()),
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(format!(
                    "{} could not unpack {}: {}",
                    program.display(),
                    file.display(),
                    if err.is_empty() { out.status.to_string() } else { err }
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing.push(program.display().to_string()),
            Err(e) => return Err(format!("Cannot run {}: {e}", program.display())),
        }
    }
    Err(format!(
        "{} is not installed: it is needed to unpack {}. Install it (it comes with Windows 10 and later, and with macOS), then try again.",
        if missing.len() == 1 { missing[0].clone() } else { "tar".to_string() },
        file.display()
    ))
}

/// The one folder `dir` holds, when it holds exactly one entry and that is a folder: a GitHub
/// archive unpacks to `<repo>-<ref>/`, which the caller renames.
pub fn single_top_folder(dir: &Path) -> Option<PathBuf> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).collect();
    if entries.len() == 1 && entries[0].is_dir() {
        entries.pop()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gear_comfyui_archive_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn tar_gz_round_trip_and_top_folder() {
        let root = temp("targz");
        let src = root.join("src").join("Repo-abc123");
        std::fs::create_dir_all(src.join("custom")).unwrap();
        std::fs::write(src.join("sample.txt"), "sample\n").unwrap();
        std::fs::write(src.join("custom").join("x.txt"), "x".repeat(10_000)).unwrap();
        let archive = root.join("repo.tar.gz");
        {
            let f = std::fs::File::create(&archive).unwrap();
            let gz = flate2::write::GzEncoder::new(f, flate2::Compression::fast());
            let mut b = tar::Builder::new(gz);
            b.append_dir_all("Repo-abc123", &src).unwrap();
            b.into_inner().unwrap().finish().unwrap();
        }
        let out = root.join("out");
        extract(&archive, ArchiveKind::TarGz, &out).unwrap();
        let top = single_top_folder(&out).expect("one top folder");
        assert_eq!(top.file_name().unwrap(), "Repo-abc123");
        assert_eq!(std::fs::read_to_string(top.join("sample.txt")).unwrap(), "sample\n");
        assert_eq!(std::fs::metadata(top.join("custom").join("x.txt")).unwrap().len(), 10_000);
        // two entries at the top: no single folder
        std::fs::write(out.join("stray.txt"), "").unwrap();
        assert_eq!(single_top_folder(&out), None);
        assert_eq!(single_top_folder(&root.join("missing")), None);
        assert_eq!(ArchiveKind::of_name("uv-x86_64-pc-windows-msvc.zip"), Some(ArchiveKind::Zip));
        assert_eq!(ArchiveKind::of_name("v0.42.5.tar.gz"), Some(ArchiveKind::TarGz));
        assert_eq!(ArchiveKind::of_name("model.safetensors"), None);
        // a damaged archive is an error naming the file
        std::fs::write(root.join("bad.tar.gz"), b"not an archive").unwrap();
        let e = extract(&root.join("bad.tar.gz"), ArchiveKind::TarGz, &root.join("out2")).unwrap_err();
        assert!(e.contains("bad.tar.gz"), "{e}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Windows and macOS ship a tar that reads zips; the test builds one with the same tool.
    #[test]
    fn zip_through_the_system_tar() {
        if !(cfg!(windows) || cfg!(target_os = "macos")) {
            return;
        }
        let root = temp("zip");
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("uv.txt"), "uv").unwrap();
        let (program, _) = zip_readers().into_iter().next().unwrap();
        let archive = root.join("a.zip");
        let ok = std::process::Command::new(&program)
            .args(["-a", "-cf"])
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .arg("uv.txt")
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("no zip-writing tar here: skipped");
            return;
        }
        let out = root.join("out");
        extract(&archive, ArchiveKind::Zip, &out).unwrap();
        assert_eq!(std::fs::read_to_string(out.join("uv.txt")).unwrap(), "uv");
        let _ = std::fs::remove_dir_all(&root);
    }
}
