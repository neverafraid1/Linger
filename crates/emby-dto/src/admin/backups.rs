//! Backup listing and operation responses. Archive upload and download use raw gzip bodies.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct BackupStatus {
    pub running: bool,
    pub operation: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub backup_name: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct BackupFile {
    pub name: String,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub size: u64,
    pub modified_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct BackupListResponse {
    pub status: BackupStatus,
    pub backups: Vec<BackupFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct UploadedBackup {
    pub name: String,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub size: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::assert_wire;
    use serde_json::{json, to_value};

    #[test]
    fn idle_status_and_missing_modification_time_use_nulls() -> serde_json::Result<()> {
        let idle = json!({
            "Running": false, "Operation": null, "StartedAt": null,
            "CompletedAt": null, "BackupName": null, "Message": null
        });
        assert_eq!(to_value(BackupStatus::default())?, idle);
        assert_wire::<BackupListResponse>(json!({
            "Status": idle,
            "Backups": [{"Name": "backup.tar.gz", "Size": 5000000000_u64, "ModifiedAt": null}]
        }))?;
        assert_wire::<BackupStatus>(json!({
            "Running": true, "Operation": "restore", "StartedAt": "2026-12-23T01:00:00Z",
            "CompletedAt": null, "BackupName": "backup.tar.gz", "Message": "Validating backup"
        }))?;
        assert_wire::<UploadedBackup>(json!({"Name": "uploaded.tar.gz", "Size": 5000000000_u64}))
    }
}
