//! Best-effort Redis-backed shared cache.
//!
//! Cache availability must never affect authentication or playback. Callers
//! receive a cache miss when Redis is unavailable and use PostgreSQL instead.

use redis::{AsyncCommands, aio::ConnectionManager};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::time::timeout;
use tracing::{debug, warn};

const REDIS_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REDIS_OPERATION_TIMEOUT: Duration = Duration::from_millis(100);
const REDIS_CRITICAL_TIMEOUT: Duration = Duration::from_millis(500);
const REDIS_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Best-effort cache unavailability error (Redis timed out, failed, or circuit-open).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedisCacheError;

#[derive(Clone)]
pub struct RedisCache {
    connection: ConnectionManager,
    key_prefix: Arc<str>,
    health_epoch: Instant,
    /// Milliseconds since `health_epoch` until which Redis operations are
    /// short-circuited (`0` means healthy, avoiding locks on the hot path).
    retry_after_ms: Arc<AtomicU64>,
}

impl RedisCache {
    pub async fn connect(url: &str, key_prefix: &str) -> Result<Self, redis::RedisError> {
        let client = redis::Client::open(url)?;
        let connection = timeout(REDIS_CONNECT_TIMEOUT, ConnectionManager::new(client))
            .await
            .map_err(|_| redis_timeout_error("Redis connection timed out"))??;
        let mut healthcheck = connection.clone();
        timeout(
            REDIS_CONNECT_TIMEOUT,
            redis::cmd("PING").query_async::<String>(&mut healthcheck),
        )
        .await
        .map_err(|_| redis_timeout_error("Redis health check timed out"))??;
        Ok(Self {
            connection,
            key_prefix: Arc::from(key_prefix.trim_end_matches(':')),
            health_epoch: Instant::now(),
            retry_after_ms: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Reads a cache value. `Err` means Redis itself is unavailable, while
    /// `Ok(None)` is an authoritative cache miss.
    pub async fn get_json<T: DeserializeOwned>(
        &self,
        key: &str,
    ) -> Result<Option<T>, RedisCacheError> {
        let mut connection = self.connection.clone();
        let value = self
            .execute("read", connection.get::<_, Option<String>>(self.key(key)))
            .await?;
        let Some(value) = value else {
            return Ok(None);
        };
        match serde_json::from_str(&value) {
            Ok(value) => Ok(Some(value)),
            Err(error) => {
                debug!(%error, "Redis cache entry could not be decoded");
                self.delete(key).await;
                Ok(None)
            }
        }
    }

    pub async fn set_json<T: Serialize>(&self, key: &str, value: &T, ttl: Duration) {
        self.set_json_indexed(key, value, ttl, &[]).await;
    }

    /// Store a JSON value and register its logical key in each invalidation
    /// index atomically. A partial Redis write must not leave a live cache
    /// entry that authorization or library invalidation cannot discover.
    pub async fn set_json_indexed<T: Serialize>(
        &self,
        key: &str,
        value: &T,
        ttl: Duration,
        indexes: &[(&str, Duration)],
    ) {
        let Ok(value) = serde_json::to_string(value) else {
            debug!(key, "Redis cache value could not be encoded");
            return;
        };
        let mut connection = self.connection.clone();
        let mut pipeline = redis::pipe();
        pipeline
            .atomic()
            .cmd("SETEX")
            .arg(self.key(key))
            .arg(ttl.as_secs().max(1))
            .arg(value)
            .ignore();
        for (index, index_ttl) in indexes {
            let index = self.key(index);
            pipeline
                .cmd("SADD")
                .arg(&index)
                .arg(key)
                .ignore()
                .cmd("EXPIRE")
                .arg(index)
                .arg(index_ttl.as_secs().max(1))
                .ignore();
        }
        let operation = pipeline.query_async::<()>(&mut connection);
        let _ = self.execute("indexed write", operation).await;
    }

    pub async fn delete(&self, key: &str) {
        let mut connection = self.connection.clone();
        let _ = self
            .execute("delete", connection.del::<_, ()>(self.key(key)))
            .await;
    }

    /// Security-critical delete (e.g. session/policy/device revocation):
    /// bypasses the read circuit breaker, uses a longer timeout with one retry,
    /// and logs failures at `warn!` so operators have immediate visibility.
    pub async fn delete_critical(&self, key: &str) -> Result<(), RedisCacheError> {
        let full_key = self.key(key);
        self.execute_critical("critical delete", || {
            let mut connection = self.connection.clone();
            let k = full_key.clone();
            async move { connection.del::<_, ()>(k).await }
        })
        .await
    }

    pub async fn remove_from_set_critical(
        &self,
        key: &str,
        member: &str,
    ) -> Result<(), RedisCacheError> {
        let full_key = self.key(key);
        let member = member.to_string();
        self.execute_critical("critical set removal", || {
            let mut connection = self.connection.clone();
            let k = full_key.clone();
            let m = member.clone();
            async move { connection.srem::<_, _, ()>(k, m).await }
        })
        .await
    }

    /// Atomically delete every cache value referenced by an invalidation set,
    /// remove those logical keys from optional parent indexes, and finally
    /// delete the invalidation set itself.
    pub async fn delete_indexed_members(&self, key: &str, parent_indexes: &[&str]) {
        let _ = self
            .delete_indexed_members_inner(key, parent_indexes, false)
            .await;
    }

    /// Security-critical variant of [`Self::delete_indexed_members`] for user
    /// session, device session, and library visibility revocations.
    pub async fn delete_indexed_members_critical(
        &self,
        key: &str,
        parent_indexes: &[&str],
    ) -> Result<(), RedisCacheError> {
        self.delete_indexed_members_inner(key, parent_indexes, true)
            .await
    }

    async fn delete_indexed_members_inner(
        &self,
        key: &str,
        parent_indexes: &[&str],
        critical: bool,
    ) -> Result<(), RedisCacheError> {
        const SCRIPT: &str = r#"
            local members = redis.call('SMEMBERS', KEYS[1])
            for _, member in ipairs(members) do
                redis.call('UNLINK', ARGV[1] .. member)
                for index = 2, #KEYS do
                    redis.call('SREM', KEYS[index], member)
                end
            end
            redis.call('UNLINK', KEYS[1])
            return #members
        "#;

        let primary = self.key(key);
        let parents: Vec<String> = parent_indexes.iter().map(|idx| self.key(idx)).collect();
        let prefix = format!("{}:", self.key_prefix);

        let build_and_run = || {
            let mut connection = self.connection.clone();
            let primary = primary.clone();
            let parents = parents.clone();
            let prefix = prefix.clone();
            async move {
                let mut command = redis::cmd("EVAL");
                command.arg(SCRIPT).arg(parents.len() + 1).arg(primary);
                for index in &parents {
                    command.arg(index);
                }
                command.arg(prefix);
                command
                    .query_async::<i64>(&mut connection)
                    .await
                    .map(|_| ())
            }
        };

        if critical {
            self.execute_critical("critical indexed deletion", build_and_run)
                .await
        } else {
            self.execute("indexed deletion", build_and_run()).await
        }
    }

    /// Security-critical full-prefix flush (used after backup restoration) so
    /// cached sessions, user policies, device flags, and read caches under this
    /// instance's key prefix cannot outlive a restore.
    pub async fn delete_all_prefixed_critical(&self) -> Result<(), RedisCacheError> {
        let pattern = prefix_scan_pattern(&self.key_prefix);
        let mut cursor: u64 = 0;
        loop {
            let pat = pattern.clone();
            let current_cursor = cursor;
            let (next_cursor, keys): (u64, Vec<String>) = self
                .execute_critical("critical prefix scan", || {
                    let mut connection = self.connection.clone();
                    let pat = pat.clone();
                    async move {
                        redis::cmd("SCAN")
                            .arg(current_cursor)
                            .arg("MATCH")
                            .arg(&pat)
                            .arg("COUNT")
                            .arg(200)
                            .query_async(&mut connection)
                            .await
                    }
                })
                .await?;
            if !keys.is_empty() {
                self.execute_critical("critical prefix unlink", || {
                    let mut connection = self.connection.clone();
                    let batch = keys.clone();
                    async move {
                        let mut cmd = redis::cmd("UNLINK");
                        for key in &batch {
                            cmd.arg(key);
                        }
                        cmd.query_async::<i64>(&mut connection).await.map(|_| ())
                    }
                })
                .await?;
            }
            if next_cursor == 0 {
                break;
            }
            cursor = next_cursor;
        }
        Ok(())
    }

    fn key(&self, key: &str) -> String {
        format!("{}:{key}", self.key_prefix)
    }

    async fn execute<T, F>(&self, action: &'static str, operation: F) -> Result<T, RedisCacheError>
    where
        F: Future<Output = redis::RedisResult<T>>,
    {
        if !self.begin_operation() {
            return Err(RedisCacheError);
        }
        match timeout(REDIS_OPERATION_TIMEOUT, operation).await {
            Ok(Ok(value)) => {
                self.finish_operation(true);
                Ok(value)
            }
            Ok(Err(error)) => {
                self.finish_operation(false);
                debug!(%error, action, "Redis cache operation failed; falling back to source of truth");
                Err(RedisCacheError)
            }
            Err(_) => {
                self.finish_operation(false);
                debug!(
                    action,
                    "Redis cache operation timed out; falling back to source of truth"
                );
                Err(RedisCacheError)
            }
        }
    }

    async fn execute_critical<T, Mk, F>(
        &self,
        action: &'static str,
        make_op: Mk,
    ) -> Result<T, RedisCacheError>
    where
        Mk: Fn() -> F,
        F: Future<Output = redis::RedisResult<T>>,
    {
        for attempt in 0..2 {
            match timeout(REDIS_CRITICAL_TIMEOUT, make_op()).await {
                Ok(Ok(value)) => {
                    self.finish_operation(true);
                    return Ok(value);
                }
                Ok(Err(error)) => {
                    self.finish_operation(false);
                    if attempt == 1 {
                        warn!(%error, action, "Security-critical Redis invalidation failed after retry");
                    }
                }
                Err(_) => {
                    self.finish_operation(false);
                    if attempt == 1 {
                        warn!(
                            action,
                            "Security-critical Redis invalidation timed out after retry"
                        );
                    }
                }
            }
            if attempt == 0 {
                tokio::task::yield_now().await;
            }
        }
        Err(RedisCacheError)
    }

    fn begin_operation(&self) -> bool {
        let retry_after = self.retry_after_ms.load(Ordering::Relaxed);
        if retry_after == 0 {
            return true;
        }
        let elapsed_ms = u64::try_from(self.health_epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
        elapsed_ms >= retry_after
    }

    fn finish_operation(&self, success: bool) {
        if success {
            if self.retry_after_ms.load(Ordering::Relaxed) != 0 {
                self.retry_after_ms.store(0, Ordering::Relaxed);
            }
        } else {
            let now_ms = u64::try_from(self.health_epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
            let delay_ms = u64::try_from(REDIS_RETRY_DELAY.as_millis()).unwrap_or(1000);
            let until = now_ms.saturating_add(delay_ms).max(1);
            self.retry_after_ms.store(until, Ordering::Relaxed);
        }
    }
}

fn prefix_scan_pattern(prefix: &str) -> String {
    let mut pattern = String::with_capacity(prefix.len() + 2);
    for ch in prefix.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '\\') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern.push_str(":*");
    pattern
}

fn redis_timeout_error(message: &'static str) -> redis::RedisError {
    redis::RedisError::from((redis::ErrorKind::Io, message))
}

#[cfg(test)]
mod tests {
    use super::{RedisCache, prefix_scan_pattern};
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn prefix_scan_only_treats_the_key_suffix_as_a_glob() {
        assert_eq!(prefix_scan_pattern("linlang"), "linlang:*");
        assert_eq!(prefix_scan_pattern(r"部署:*?[]\a"), r"部署:\*\?\[\]\\a:*");
    }

    #[tokio::test]
    #[ignore = "requires REDIS_TEST_URL"]
    async fn critical_prefix_flush_does_not_delete_neighboring_namespaces() {
        let url = std::env::var("REDIS_TEST_URL").unwrap();
        let base = format!("linlang:cache-test:{}", uuid::Uuid::new_v4().simple());
        let cache = RedisCache::connect(&url, &format!(r"{base}:*?[ab]\x"))
            .await
            .unwrap();
        let neighbor = RedisCache::connect(&url, &format!("{base}:otherax"))
            .await
            .unwrap();
        for namespace in [&cache, &neighbor] {
            namespace
                .set_json("key", &true, Duration::from_secs(30))
                .await;
            assert_eq!(namespace.get_json::<bool>("key").await.unwrap(), Some(true));
        }
        cache.delete_all_prefixed_critical().await.unwrap();
        assert_eq!(cache.get_json::<bool>("key").await.unwrap(), None);
        assert_eq!(neighbor.get_json::<bool>("key").await.unwrap(), Some(true));
        neighbor.delete_critical("key").await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires REDIS_TEST_URL"]
    async fn indexed_value_write_and_invalidation_are_consistent() {
        let redis_url = std::env::var("REDIS_TEST_URL").expect("REDIS_TEST_URL must be set");
        let prefix = format!("linlang:cache-test:{}", uuid::Uuid::new_v4().simple());
        let cache = RedisCache::connect(&redis_url, &prefix).await.unwrap();
        cache
            .set_json_indexed(
                "value",
                &json!({ "ready": true }),
                Duration::from_secs(10),
                &[("index", Duration::from_secs(10))],
            )
            .await;

        assert_eq!(
            cache.get_json::<serde_json::Value>("value").await.unwrap(),
            Some(json!({ "ready": true }))
        );
        cache.delete_indexed_members("index", &[]).await;
        assert_eq!(
            cache.get_json::<serde_json::Value>("value").await.unwrap(),
            None
        );
    }
}
