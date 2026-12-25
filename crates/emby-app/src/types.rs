pub const EMBY_COMPAT_VERSION: &str = "4.10.3.0";

/// Process action requested by an authenticated system-management endpoint.
///
/// The API layer only asks for an action. The server binary owns the actual
/// signal handling and, on Unix, process replacement for a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServerControl {
    #[default]
    None,
    Shutdown,
    Restart,
}

/// Progress for the administrator-triggered full backup or restore operation.
/// Both operations are deliberately serialized: a database dump must describe
/// one coherent server state, and a restore must not race a new backup.
pub use emby_dto::admin::BackupStatus;

pub fn emby_date(dt: chrono::DateTime<chrono::Utc>) -> String {
    format!(
        "{}.{:07}Z",
        dt.format("%Y-%m-%dT%H:%M:%S"),
        dt.timestamp_subsec_nanos() / 100
    )
}

pub fn stable_tag(input: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    input.hash(&mut h);
    format!("{:016x}", h.finish())
}
