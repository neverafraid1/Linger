pub mod formats;
pub mod nfo;
pub mod nfo_writer;
pub mod provider_ids;
pub mod scanner;
pub mod watcher;

mod sidecar;

pub use sidecar::{
    atomic_write_bytes, create_sidecar_if_absent, is_linlang_atomic_temp_path,
    is_recent_linlang_self_write_sync, was_recently_written_by_linlang,
};
