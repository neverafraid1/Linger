// SQLx 0.9 requires an explicit audit boundary around dynamically assembled
// SQL. This macro is only for repository-owned column lists and allowlisted
// clauses; request values must continue to use bind parameters.
macro_rules! trusted_sql {
    ($($tokens:tt)*) => {
        sqlx::AssertSqlSafe(format!($($tokens)*))
    };
}

pub mod activity;
pub mod api_keys;
pub mod collections;
pub mod devices;
pub mod episode_catalog;
pub mod images;
pub mod import_jobs;
pub mod items;
pub mod libraries;
pub mod people;
pub mod playlists;
pub mod playstate;
pub mod public_ids;
pub mod sessions;
pub mod settings;
pub mod tasks;
pub mod taxonomy;
pub mod users;
