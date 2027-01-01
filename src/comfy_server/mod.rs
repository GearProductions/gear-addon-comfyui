//! Installing and running a local ComfyUI server from the panel.
pub mod archive;
pub mod check;
pub mod control;
pub mod download;
pub mod hf;
pub mod layout;
pub mod models;
mod platform;
pub mod runner;
pub mod secrets;
pub mod server;
pub mod spec;
pub mod steps;

use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};

/// What a long task tells the interface while it runs.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A step begins: its name (English, translated by the window), its index and the count.
    Step { name: String, index: usize, count: usize },
    /// Progress inside the step: bytes (or units) done, the total when known, the rate per
    /// second measured over the last seconds.
    Progress { done: u64, total: Option<u64>, rate: f64 },
    /// A line for the log (a command's output, a note).
    Line(String),
    /// The task ended well.
    Done,
    /// The task ended in failure: why, in plain words (what to do next when known).
    Failed(String),
    /// The task was cancelled (the cancel flag was raised).
    Cancelled,
}

/// Raised by the interface to stop a task at its next step or chunk.
pub type Cancel = Arc<AtomicBool>;
/// Where a task sends its events.
pub type Sink = mpsc::Sender<Event>;

/// Which torch the server runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// NVIDIA cards (CUDA): what the LTX models need in practice.
    Cuda,
    /// Apple silicon (Metal), the default on macOS.
    Mps,
    /// No card: the models cannot run, but the server can (installs are testable without a card).
    Cpu,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Backend::Cuda => "cuda",
            Backend::Mps => "mps",
            Backend::Cpu => "cpu",
        }
    }

    /// The backend a machine most likely wants: CUDA on Windows and Linux, Metal on macOS.
    pub fn default_for_this_machine() -> Backend {
        if cfg!(target_os = "macos") {
            Backend::Mps
        } else {
            Backend::Cuda
        }
    }
}
