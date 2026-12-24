//! Process helpers for media subprocesses.

use std::ffi::OsStr;

/// Proxy-related environment variables that media subprocesses must not inherit.
pub const MEDIA_PROXY_ENV_VARS: [&str; 8] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

/// Force media subprocesses to access STRM/remote media targets directly.
///
/// Metadata providers may use Linlang's configured proxy, but media traffic is a
/// user-provided source and must not be routed through process or system proxy
/// configuration.
pub fn force_direct_media_network(
    command: &mut tokio::process::Command,
) -> &mut tokio::process::Command {
    for var in MEDIA_PROXY_ENV_VARS {
        command.env_remove(var);
    }
    command
}

/// Start with direct media networking and terminate the child if its owner is dropped.
pub fn media_command(path: impl AsRef<OsStr>) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(path);
    force_direct_media_network(&mut command).kill_on_drop(true);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_media_network_strips_proxy_variables() {
        let command = media_command("ffmpeg");
        let environment: std::collections::HashMap<_, _> = command
            .as_std()
            .get_envs()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect();

        assert_eq!(environment.get("HTTP_PROXY"), Some(&None));
        assert_eq!(environment.get("HTTPS_PROXY"), Some(&None));
    }
}
