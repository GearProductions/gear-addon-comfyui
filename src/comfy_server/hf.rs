//! Hugging Face, where the model files come from. Every Lightricks file is gated: a free
//! account, a token with read access, and the model's licence accepted on its page. These
//! helpers tell which of those is missing, from one HEAD on the file's URL.

use super::download;
use std::time::Duration;

/// Where tokens are made.
pub const TOKENS_PAGE: &str = "https://huggingface.co/settings/tokens";

/// What a HEAD on a file's URL says about getting it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Access {
    /// No token needed.
    Public,
    /// Gated, and the token given gets it.
    Granted,
    /// Gated, no token given.
    NeedsToken,
    /// The token is fine; the licence is not accepted yet.
    NeedsLicence,
    /// The token given is not one Hugging Face knows.
    BadToken,
    /// Could not tell: why (no network, an unexpected status).
    Unknown(String),
}

/// `owner/name` of a repository, from a `resolve` URL
/// (`https://huggingface.co/Lightricks/LTX-2.5/resolve/main/vae/x.safetensors`).
pub fn repo_of(url: &str) -> Option<String> {
    if !download::is_hugging_face(url) {
        return None;
    }
    let path = url.split("://").nth(1)?.split_once('/')?.1;
    let mut parts = path.split('/');
    let owner = parts.next().filter(|s| !s.is_empty())?;
    let name = parts.next().filter(|s| !s.is_empty())?;
    if owner == "api" || owner == "settings" || owner == "datasets" || owner == "spaces" {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

/// The model's page, where the licence is accepted.
pub fn licence_page(repo: &str) -> String {
    format!("https://huggingface.co/{}", repo.trim_matches('/'))
}

/// Can `url` be downloaded, with `token` when given?
#[cfg(test)]
pub fn access(url: &str, token: Option<&str>) -> Access {
    match download::head(url, token) {
        Ok(h) => access_from_status(h.status, token),
        Err(e) => Access::Unknown(e.to_string()),
    }
}

/// The access a HEAD's status means. A 401 with a token: the token is bad when Hugging Face
/// does not know it, otherwise the token simply cannot see this file.
pub fn access_from_status(status: u16, token: Option<&str>) -> Access {
    match status {
        200..=399 => {
            if token.is_some() {
                Access::Granted
            } else {
                Access::Public
            }
        }
        401 => match token {
            Some(t) if whoami(t).is_err() => Access::BadToken,
            _ => Access::NeedsToken,
        },
        403 => Access::NeedsLicence,
        s => Access::Unknown(format!("HTTP {s}")),
    }
}

/// The account a token belongs to (`/api/whoami-v2`), or why Hugging Face refuses it.
pub fn whoami(token: &str) -> Result<String, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("No token".into());
    }
    let r = download::client(Some(token))
        .send_once(
            "https://huggingface.co/api/whoami-v2",
            gear_fetch::Request {
                total: Duration::from_secs(30),
                ..Default::default()
            },
        )
        .map_err(|_| "Hugging Face is unreachable")?;
    let status = r.status();
    if status == 200 {
        let v: serde_json::Value = r
            .into_bytes(10 << 20)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        return v["name"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| "Hugging Face answered without a user name".into());
    }
    Err(if status == 401 {
        "Hugging Face does not accept this token".into()
    } else {
        format!("Hugging Face answered {status}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comfy::fake::{FakeServer, Spec};

    #[test]
    fn repos_and_pages() {
        assert_eq!(
            repo_of("https://huggingface.co/Lightricks/LTX-2.5/resolve/main/vae/ltx-2.5-video-vae-bf16.safetensors").as_deref(),
            Some("Lightricks/LTX-2.5")
        );
        assert_eq!(
            repo_of("https://huggingface.co/example/restore/resolve/main/x.safetensors").as_deref(),
            Some("example/restore")
        );
        assert_eq!(repo_of("https://github.com/astral-sh/uv/releases/download/0.13.6/uv.zip"), None);
        assert_eq!(repo_of("https://huggingface.co/api/whoami-v2"), None);
        assert_eq!(licence_page("Lightricks/LTX-2.5"), "https://huggingface.co/Lightricks/LTX-2.5");
        assert!(TOKENS_PAGE.starts_with("https://huggingface.co/"));
        assert_eq!(access_from_status(302, None), Access::Public);
        assert_eq!(access_from_status(200, Some("t")), Access::Granted);
        assert_eq!(access_from_status(401, None), Access::NeedsToken);
        assert_eq!(access_from_status(403, Some("t")), Access::NeedsLicence);
        assert_eq!(access_from_status(503, None), Access::Unknown("HTTP 503".into()));
        assert!(whoami("  ").is_err());
    }

    #[test]
    fn access_on_the_stand_in() {
        let mut spec = Spec::new(serde_json::json!({}), "1", "x", "2", "y");
        spec.files.insert("m.safetensors".into(), vec![1, 2, 3]);
        let srv = FakeServer::start(spec);
        assert_eq!(access(&format!("{}/file/m.safetensors", srv.url), None), Access::Public);
        assert_eq!(access(&format!("{}/file/m.safetensors", srv.url), Some("hf_good")), Access::Granted);
        assert!(!srv.state.lock().unwrap().saw_authorization);
        assert_eq!(access(&format!("{}/gated/m.safetensors", srv.url), None), Access::NeedsToken);
        assert_eq!(access(&format!("{}/gated/m.safetensors?status=403", srv.url), None), Access::NeedsLicence);
        assert!(matches!(access(&format!("{}/file/none", srv.url), None), Access::Unknown(s) if s == "HTTP 404"));
        assert!(matches!(access("http://127.0.0.1:9/x", None), Access::Unknown(_)));
    }
}
