//! Process helpers for media subprocesses.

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
/// Metadata providers may use Linger's configured proxy, but media traffic is a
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

/// Apply FFmpeg runtime environment overrides before restoring Linger's
/// invariant that media source traffic never inherits a proxy configuration.
pub fn configure_media_process<'a>(
    command: &'a mut tokio::process::Command,
    environment: &[(String, String)],
) -> &'a mut tokio::process::Command {
    for (name, value) in environment {
        command.env(name, value);
    }
    force_direct_media_network(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_media_environment_is_applied_but_proxies_are_removed() {
        let mut command = tokio::process::Command::new("ffmpeg");
        configure_media_process(
            &mut command,
            &[
                ("LIBVA_DRIVER_NAME".to_string(), "i965".to_string()),
                ("HTTP_PROXY".to_string(), "http://must-not-leak".to_string()),
            ],
        );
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

        assert_eq!(
            environment.get("LIBVA_DRIVER_NAME"),
            Some(&Some("i965".to_string()))
        );
        assert_eq!(environment.get("HTTP_PROXY"), Some(&None));
    }
}
