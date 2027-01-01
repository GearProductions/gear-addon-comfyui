use gear_addon_live::{host::Session, CommandResult, Value};
use std::time::Duration;

pub fn run(session: &Session, name: &str, args: Value) -> CommandResult {
    let manifest: toml::Value = toml::from_str(include_str!("../../addon.toml")).unwrap();
    let commands = manifest["provides"][0]["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let id = c["id"].as_str().unwrap();
            let changes = c.get("changes").and_then(toml::Value::as_bool).unwrap_or_default();
            assert_eq!(changes, id != "server_status");
            let settings = c.get("setting").map(|s| s.clone().try_into().unwrap()).unwrap_or_default();
            gear_addon_live::CommandSpec {
                id: id.into(),
                settings,
                changes,
                ..Default::default()
            }
        })
        .collect::<Vec<_>>();

    session.command(&commands, name, &args, Duration::from_secs(10))
}
