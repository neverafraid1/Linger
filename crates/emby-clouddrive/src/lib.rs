//! Built-in CloudDrive2 (CD2) integration for Linlang.
//!
//! Implements the gRPC-Web protocol for `clouddrive.CloudDriveFileSrv`, mount
//! path resolution, real-time `PushMessage` file-system change monitoring, and
//! playback prefetching with 1:1 Emby plugin API compatibility.

pub mod client;
pub mod config;
pub mod grpc_web;
pub mod models;
pub mod monitor;
pub mod path;
pub mod prefetch;
pub mod proto;
pub mod service;

#[cfg(test)]
pub(crate) mod test_mock;

pub use client::CloudDriveClient;
pub use config::{CLOUDDRIVE_SETTING_KEY, CloudDriveConfig};
pub use grpc_web::{GrpcStatus, GrpcWebChannel, GrpcWebError};
pub use models::*;
pub use monitor::{CloudFsChange, CloudFsChangeKind, FileSystemChangeMonitor};
pub use path::{PathFormat, PathResolver, PrefixOverride};
pub use prefetch::{PlaybackInstanceKey, PlaybackPrefetchService};
pub use service::{CloudDriveService, TestConnectionResult};
