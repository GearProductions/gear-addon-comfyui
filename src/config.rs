use crate::{
    comfy::Client,
    comfy_server::{
        layout::Install,
        server::{self, Running},
    },
    config_dir,
};
use gear_addon_live::program::{Code, Fault, Target};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub port: Option<u16>,
    pub folder: String,
    pub linked: bool,
    pub python: String,
    pub backend: Option<crate::comfy_server::Backend>,
    pub extra_models: String,
    pub listen_all: bool,
    pub servers: Vec<Server>,
}
#[derive(PartialEq, Clone, Serialize, Deserialize)]
pub struct Server {
    pub id: String,
    pub address: String,
    #[serde(default)]
    pub allowed: bool,
}

impl Config {
    pub fn install(&self) -> Install {
        if self.linked {
            Install::linked(&self.folder, &self.python)
        } else if self.folder.is_empty() {
            Install::managed(Install::default_root())
        } else {
            Install::managed(&self.folder)
        }
    }

    pub fn local_address(&self) -> String {
        format!("http://127.0.0.1:{}", self.port.unwrap_or(8188))
    }

    pub fn running(&self) -> Option<Running> {
        let install = self.install();
        if !install.root.is_absolute() {
            return None;
        }
        server::tracked(&install).filter(|r| r.port == self.port.unwrap_or(8188))
    }

    pub fn save(&self) -> Result<(), String> {
        let dir = config_dir();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!("servers-{}.tmp", std::process::id()));
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).unwrap())
            .and_then(|_| std::fs::rename(tmp, dir.join("servers.json")))
            .map_err(|e| e.to_string())
    }
    pub fn add_server(&mut self, id: &str, address: &str) -> Result<(), String> {
        let id = id.trim();
        if id.len() > 64
            || !id.starts_with(|c: char| c.is_ascii_lowercase())
            || !id.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            || id == "localhost"
            || id == "local"
            || self.servers.iter().any(|s| s.id == id)
        {
            return Err("Choose an unused name starting with a lowercase letter. Use lowercase letters, digits and hyphens.".into());
        }
        let address = address.trim().trim_end_matches('/');
        let uri = address
            .parse::<http::Uri>()
            .map_err(|_| "Enter the server address including http:// or https://")?;
        if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.host().is_none() || address.contains(['@', '?', '#']) {
            return Err("Use an HTTP or HTTPS address without credentials or a query".into());
        }
        self.servers.push(Server {
            id: id.into(),
            address: address.into(),
            allowed: false,
        });
        Ok(())
    }

    pub fn read() -> Result<Self, String> {
        match std::fs::read(config_dir().join("servers.json")) {
            Ok(bytes) => {
                let mut c: Self = serde_json::from_slice(&bytes).map_err(|_| "Check servers.json in the add-on’s settings folder")?;
                for s in std::mem::take(&mut c.servers) {
                    c.add_server(&s.id, &s.address)?;
                    c.servers.last_mut().unwrap().allowed = s.allowed;
                }
                Ok(c)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.to_string()),
        }
    }
    pub fn client(&self, id: &str) -> Result<Client, Fault> {
        if id == "local" {
            return Client::new(&self.local_address()).map_err(unavailable);
        }
        let server = self
            .servers
            .iter()
            .find(|s| s.id == id)
            .ok_or_else(|| Fault::new(Code::UnknownTarget, "Unknown server", "Choose a server in the ComfyUI panel"))?;
        if !server.allowed {
            return Err(unavailable("This server has no permission to receive pictures"));
        }
        Client::named(&server.address).map_err(unavailable)
    }
}
pub fn unavailable(e: impl Into<String>) -> Fault {
    Fault::new(Code::Unavailable, e.into(), "Check the server in the ComfyUI panel")
}

/// A saved checkbox can change while the process keeps its original listeners.
pub fn open_to_network(launch: Option<bool>, stats: &serde_json::Value) -> bool {
    if launch == Some(true) {
        return true;
    }
    let mut known = launch.is_some();
    if let Some(argv) = stats["system"]["argv"].as_array().filter(|a| !a.is_empty()) {
        // Without --listen ComfyUI takes connections from this computer only.
        known = true;
        for (i, arg) in argv.iter().enumerate() {
            let Some(arg) = arg.as_str() else { return true };
            let addresses = if arg == "--listen" {
                argv.get(i + 1).and_then(|v| v.as_str()).unwrap_or_default()
            } else if let Some(value) = arg.strip_prefix("--listen=") {
                value
            } else if arg.starts_with("--li") {
                // The command line also takes shortened options.
                return true;
            } else {
                continue;
            };
            if !addresses
                .split(',')
                .all(|addr| addr.trim().parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()))
            {
                return true;
            }
        }
    }
    !known
}

/// Whether other computers can reach the server now. One that is off is not open.
pub fn reachable(running: Option<&Running>, stats: Option<&serde_json::Value>) -> bool {
    let launch = running.map(|r| r.listen_all);
    stats.map_or(launch == Some(true), |stats| open_to_network(launch, stats))
}

pub fn targets() -> Vec<Target> {
    let local = Target::new("local", "This computer", "comfyui");
    match Config::read() {
        Ok(c) => {
            // Every job looks again before it uploads.
            let stats = Client::control(&c.local_address()).and_then(|client| client.check()).ok();
            let open = reachable(c.running().as_ref(), stats.as_ref());
            std::iter::once(if open { local.sends_outside(true) } else { local })
                .chain(
                    c.servers
                        .into_iter()
                        .map(|s| Target::new(&s.id, &s.id, "comfyui").sends_outside(s.allowed)),
                )
                .collect()
        }
        Err(e) => vec![local.sends_outside(false).unavailable(e, "Check the configuration file", true)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_public_listener_in_either_source_wins() {
        use serde_json::json;
        let public = json!({"system":{"argv":["main.py","--listen","192.0.2.1"]}});
        let local = json!({"system":{"argv":["main.py","--listen=::1"]}});
        assert!(open_to_network(Some(false), &public));
        assert!(open_to_network(Some(true), &local));
        assert!(!open_to_network(Some(false), &json!({})));
        assert!(!open_to_network(None, &local));
        assert!(open_to_network(None, &json!({})));
        assert!(!open_to_network(
            None,
            &json!({"system":{"argv":["main.py","--port","8188","--lowvram"]}})
        ));
        assert!(open_to_network(None, &json!({"system":{"argv":["main.py","--lis","0.0.0.0"]}})));
        assert!(!reachable(None, None));
        assert!(open_to_network(None, &json!({"system":{"argv":["--listen","--port","8188"]}})));
    }

    #[test]
    fn permission_belongs_to_one_server() {
        let mut c = Config::default();
        let addr = "https://example.test";
        for name in ["local", "localhost", "some.host", "@", ""] {
            assert!(c.add_server(name, addr).is_err())
        }
        assert!(c.add_server("studio", "https://user@example.test").is_err());
        c.add_server("studio", addr).unwrap();
        assert!(c.add_server("studio", addr).is_err());
        assert_eq!(c.client("studio").unwrap_err().code, Code::Unavailable);
        c.servers[0].allowed = true;
        assert!(c.client("studio").is_ok());
        c.servers.clear();
        c.add_server("studio", addr).unwrap();
        assert!(c.client("studio").is_err());
    }
}
