//! What the managed server is made of, pinned to what the shipped workflows were proven with on
//! the studio's server: Python 3.13, torch 2.14.1, ComfyUI v0.42.5, ComfyUI-LTXVideo at one
//! commit, uv 0.13.6 to put it all in place. `VERSION` changes whenever a pin changes: an
//! install made at an older `VERSION` reports an update.

use super::archive::ArchiveKind;
use super::{layout::Install, server::Launch, Backend};

/// The version of this specification. Bump it when any pin below changes.
pub const VERSION: u32 = 3;

/// The Python the server runs (`uv python install`).
pub const PYTHON: &str = "3.13";
/// uv, the tool that installs Python, the virtual environment and the packages.
pub const UV_VERSION: &str = "0.13.6";
/// ComfyUI's release tag and the commit it points to.
pub const COMFYUI_TAG: &str = "v0.42.5";
pub const COMFYUI_COMMIT: &str = "483dae4326356b81de05d27aca3f433dd323cc25";

/// A node pack: a GitHub repository at one commit, extracted into `custom_nodes/<folder>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pack {
    pub name: &'static str,
    pub folder: &'static str,
    pub url: &'static str,
    pub commit: &'static str,
}

/// The node packs the shipped workflows need.
pub const PACKS: &[Pack] = &[Pack {
    name: "ComfyUI-LTXVideo",
    folder: "ComfyUI-LTXVideo",
    url: "https://github.com/Lightricks/ComfyUI-LTXVideo",
    commit: "220e1d45aa0469f518e982102fca4dca92a61862",
}];

/// How the node classes of a pack are recognised in a server's `/object_info`: a pack is there
/// when any class starting with one of its prefixes is.
pub fn pack_class_prefixes(p: &Pack) -> &'static [&'static str] {
    match p.name {
        "ComfyUI-LTXVideo" => &["LTX"],
        _ => &[],
    }
}

/// Python packages installed after ComfyUI's own requirements: what the HDR nodes (EXR in and
/// out, colour transforms) and the video loader need, as on the proven server.
pub const EXTRA_PACKAGES: &[&str] = &["OpenImageIO==3.2.1.3", "colour-science==0.4.7", "av==19.0.2", "huggingface_hub==2.3.0"];

/// ComfyUI's source archive at the pinned commit (a tag can be moved, a commit cannot).
pub fn comfyui_archive_url() -> String {
    format!("https://github.com/comfyanonymous/ComfyUI/archive/{COMFYUI_COMMIT}.tar.gz")
}

/// A pack's source archive at its pinned commit (GitHub's archive of a public repository).
pub fn pack_archive_url(p: &Pack) -> String {
    format!("{}/archive/{}.tar.gz", p.url.trim_end_matches('/'), p.commit)
}

/// The uv release asset for one platform.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UvAsset {
    pub url: String,
    /// Hex sha256 of the archive.
    pub sha256: String,
    pub kind: ArchiveKind,
}

/// The uv asset for the running platform; None where uv has no build (the server cannot be
/// installed there).
pub fn uv_asset() -> Option<UvAsset> {
    let (file, sha, kind) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => (
            "uv-x86_64-pc-windows-msvc.zip",
            "a2a8820d5eea32f08ef467ef3b7f66883a9b076d5737a2fc2fbb5f458d1bb50f",
            ArchiveKind::Zip,
        ),
        ("linux", "x86_64") => (
            "uv-x86_64-unknown-linux-gnu.tar.gz",
            "f29c3e94ffabd7e6f3ba521dba169a9b7ec12100bf3257087f0f24f6123f3645",
            ArchiveKind::TarGz,
        ),
        ("linux", "aarch64") => (
            "uv-aarch64-unknown-linux-gnu.tar.gz",
            "229e194255c7958d86d56e8790d969a6f74736592133f0dfd0076f754c642c1d",
            ArchiveKind::TarGz,
        ),
        ("macos", "aarch64") => (
            "uv-aarch64-apple-darwin.tar.gz",
            "60fbd5c8a1ed681845eea28d9d622fcde03c51e91a43465b64a1e17db1ed3472",
            ArchiveKind::TarGz,
        ),
        ("macos", "x86_64") => (
            "uv-x86_64-apple-darwin.tar.gz",
            "63ba17fdda55ad1a230d4b37fc6017ffa10c23688c83818bd3bfdf914c652a02",
            ArchiveKind::TarGz,
        ),
        _ => return None,
    };
    Some(UvAsset {
        url: format!("https://github.com/astral-sh/uv/releases/download/{UV_VERSION}/{file}"),
        sha256: sha.to_string(),
        kind,
    })
}

/// torch versions the workflows were proven with.
const TORCH: &str = "2.14.1";
const TORCHVISION: &str = "0.29.1";
const TORCHAUDIO: &str = "2.11.0";

/// Arguments of `uv pip install` for the torch of one backend: the three package pins, and the
/// index they come from when it is not PyPI. CUDA builds come from PyTorch's cu130 index, CPU
/// builds from its cpu index (`+cpu` local versions on Windows and Linux); macOS takes the PyPI
/// wheels, which carry Metal, whatever the backend asked.
pub fn torch_install_args(backend: Backend) -> Vec<String> {
    let pins = |local: &str| {
        vec![
            format!("torch=={TORCH}{local}"),
            format!("torchvision=={TORCHVISION}{local}"),
            format!("torchaudio=={TORCHAUDIO}{local}"),
        ]
    };
    let macos = cfg!(target_os = "macos");
    match backend {
        Backend::Cuda if !macos => {
            let mut v = pins("+cu130");
            v.extend(["--index-url".to_string(), "https://download.pytorch.org/whl/cu130".to_string()]);
            v
        }
        Backend::Cpu if !macos => {
            let mut v = pins("+cpu");
            v.extend(["--index-url".to_string(), "https://download.pytorch.org/whl/cpu".to_string()]);
            v
        }
        _ => pins(""),
    }
}

pub fn launch_args(install: &Install, launch: &Launch) -> Vec<String> {
    let root = install.home();
    let p = |rel: &str| root.join(rel).to_string_lossy().to_string();
    let mut v = vec![
        install.comfy_dir().join("main.py").to_string_lossy().into_owned(),
        "--listen".into(),
        if launch.listen_all { "0.0.0.0" } else { "127.0.0.1" }.into(),
        "--port".into(),
        launch.port.to_string(),
        "--fast".into(),
        "fp16_accumulation".into(),
        "--disable-auto-launch".into(),
        "--input-directory".into(),
        p("input"),
        "--output-directory".into(),
        p("output"),
        "--temp-directory".into(),
        p("temp"),
        "--user-directory".into(),
        p("user"),
        "--max-upload-size".into(),
        "4096".into(),
        "--extra-model-paths-config".into(),
        p("extra_model_paths.yaml"),
    ];
    if install.is_linked() {
        // Even embedded Python must leave the linked tree free of bytecode.
        v.insert(0, "-B".into());
        v.extend(["--base-directory".into(), root.to_string_lossy().into_owned()]);
    }
    if launch.reserve_gb > 0. {
        v.extend(["--reserve-vram".into(), launch.reserve_gb.to_string()]);
    }
    if launch.backend == Backend::Cpu {
        v.push("--cpu".into());
    }
    v
}

/// Environment of the server process: UTF-8 console output, EXR enabled in OpenCV, no call to
/// Hugging Face at run time (the models are local), the log written line by line.
pub fn launch_env() -> Vec<(&'static str, &'static str)> {
    vec![
        ("PYTHONIOENCODING", "utf-8"),
        ("PYTHONUNBUFFERED", "1"),
        ("OPENCV_IO_ENABLE_OPENEXR", "1"),
        ("HF_HUB_OFFLINE", "1"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uv_asset_of_this_platform_is_pinned() {
        let a = uv_asset().expect("this platform has a uv build");
        assert!(
            a.url.starts_with("https://github.com/astral-sh/uv/releases/download/0.13.6/uv-"),
            "{}",
            a.url
        );
        assert_eq!(a.sha256.len(), 64);
        assert!(a.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(a.kind, if cfg!(windows) { ArchiveKind::Zip } else { ArchiveKind::TarGz });
        assert_eq!(
            comfyui_archive_url(),
            "https://github.com/comfyanonymous/ComfyUI/archive/483dae4326356b81de05d27aca3f433dd323cc25.tar.gz"
        );
        assert_eq!(
            pack_archive_url(&PACKS[0]),
            "https://github.com/Lightricks/ComfyUI-LTXVideo/archive/220e1d45aa0469f518e982102fca4dca92a61862.tar.gz"
        );
        assert_eq!(pack_class_prefixes(&PACKS[0]), ["LTX"]);
        assert!(PACKS
            .iter()
            .all(|p| p.commit.len() == 40 && p.commit.bytes().all(|b| b.is_ascii_hexdigit())));
    }

    #[test]
    fn torch_args_per_backend() {
        let cuda = torch_install_args(Backend::Cuda);
        let cpu = torch_install_args(Backend::Cpu);
        let mps = torch_install_args(Backend::Mps);
        assert_eq!(mps, ["torch==2.14.1", "torchvision==0.29.1", "torchaudio==2.11.0"]);
        if cfg!(target_os = "macos") {
            assert_eq!(cuda, mps);
            assert_eq!(cpu, mps);
        } else {
            assert_eq!(cuda[0], "torch==2.14.1+cu130");
            assert_eq!(cuda[cuda.len() - 2..], ["--index-url", "https://download.pytorch.org/whl/cu130"]);
            assert_eq!(cpu[..3], ["torch==2.14.1+cpu", "torchvision==0.29.1+cpu", "torchaudio==2.11.0+cpu"]);
            assert_eq!(cpu[cpu.len() - 1], "https://download.pytorch.org/whl/cpu");
        }
    }

    #[test]
    fn launch_args_name_the_folders_and_the_port() {
        let install = Install::managed("/srv/comfy");
        let a = launch_args(
            &install,
            &Launch {
                port: 8190,
                listen_all: false,
                backend: Backend::Cuda,
                reserve_gb: 0.,
            },
        );
        assert!(!a.iter().any(|a| a == "--reserve-vram"));
        assert!(a[0].ends_with("main.py"));
        assert_eq!(a[1..3], ["--listen", "127.0.0.1"]);
        assert_eq!(a[3..5], ["--port", "8190"]);
        assert!(a.windows(2).any(|pair| pair == ["--max-upload-size", "4096"]));
        for folder in ["input", "output", "temp", "user"] {
            assert!(a.iter().any(|x| x.ends_with(folder) && x.contains("comfy")), "{folder} folder in {a:?}");
        }
        assert!(a.iter().any(|x| x.ends_with("extra_model_paths.yaml")));
        assert!(!a.contains(&"--cpu".to_string()));
        let b = launch_args(
            &install,
            &Launch {
                port: 8188,
                listen_all: true,
                backend: Backend::Cpu,
                reserve_gb: 2.5,
            },
        );
        assert!(b.windows(2).any(|p| p == ["--reserve-vram", "2.5"]));
        assert_eq!(b[2], "0.0.0.0");
        assert_eq!(b.last().unwrap(), "--cpu");
        assert!(launch_env().iter().any(|(k, v)| *k == "HF_HUB_OFFLINE" && *v == "1"));
    }
}
