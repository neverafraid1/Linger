use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::str::FromStr;
use std::time::Duration;

/// 创建 PostgreSQL 连接池。迁移由 [`run_migrations`] 显式执行。
///
/// Linlang 作为单进程常驻 Rust 服务，直接通过 `sqlx::PgPool` 维护持久化连接池即可
/// （无需额外 PgBouncer 代理，避免破坏服务端 prepared statement 缓存与增加网络跳数）。
/// 调大单连接 prepared statement 缓存至 256 并关闭 `test_before_acquire`，避免每次
/// 借用连接前多做一次 Ping 往返。
pub async fn create_pool(database_url: &str, max_connections: u32) -> Result<PgPool, sqlx::Error> {
    let connect_options = PgConnectOptions::from_str(database_url)?
        .application_name("linlang")
        .statement_cache_capacity(256)
        .options([("jit", "off")]);

    let pool = PgPoolOptions::new()
        .max_connections(max_connections)
        .min_connections(2)
        .acquire_timeout(Duration::from_secs(30))
        .idle_timeout(Duration::from_secs(300))
        .max_lifetime(Duration::from_secs(1800))
        .test_before_acquire(false)
        .connect_with(connect_options)
        .await?;

    Ok(pool)
}

/// 运行所有待执行的数据库迁移
/// 迁移文件位于 workspace 根目录的 migrations/ 目录
/// 注意：此函数在运行时执行，不需要编译时数据库连接
pub async fn run_migrations(pool: &PgPool) -> Result<(), sqlx::migrate::MigrateError> {
    // Production images place migrations beside the process working directory,
    // while workspace test packages run with their own package directory as cwd.
    let runtime_path = std::path::Path::new("./migrations");
    let workspace_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../migrations");
    let migration_path = if tokio::fs::metadata(runtime_path)
        .await
        .is_ok_and(|m| m.is_dir())
    {
        runtime_path
    } else {
        workspace_path.as_path()
    };
    let migrator = sqlx::migrate::Migrator::new(migration_path).await?;
    migrator.run(pool).await
}

/// Drops and recreates the `public` schema using a dedicated short-lived
/// connection so a full backup restore can load dumps from older migrations
/// without failing on newer tables' foreign keys to `users(id)` etc.
pub async fn reset_public_schema(database_url: &str) -> Result<(), sqlx::Error> {
    use sqlx::{Connection, Executor};

    let options = PgConnectOptions::from_str(database_url)?;
    let mut conn = sqlx::PgConnection::connect_with(&options).await?;
    conn.execute("DROP SCHEMA IF EXISTS public CASCADE; CREATE SCHEMA public;")
        .await?;
    conn.close().await?;
    Ok(())
}
