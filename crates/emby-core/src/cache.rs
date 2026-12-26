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

// Redis time and an absolute millisecond deadline keep the score identical
// to the payload expiry even at second boundaries. Publish the payload last.
// The :z suffix lets old SET indexes expire independently during an upgrade.
const WRITE_INDEXED: &str = r#"
    local time = redis.call('TIME')
    local now = time[1] * 1000 + math.floor(time[2] / 1000)
    local ttl = tonumber(ARGV[2]) * 1000
    local expiry = now + ttl
    for i = 2, #KEYS do
        local index = KEYS[i] .. ':z'
        redis.call('ZREMRANGEBYSCORE', index, '-inf', now)
        redis.call('ZADD', index, expiry, ARGV[1])
        local lifetime = math.max(ttl, tonumber(ARGV[i + 2]) * 1000)
        if redis.call('PTTL', index) < lifetime then
            redis.call('PEXPIRE', index, lifetime)
        end
    end
    return redis.call('SET', KEYS[1], ARGV[3], 'PXAT', expiry)
"#;

const REMOVE_INDEX_MEMBER: &str = r#"
    local time = redis.call('TIME')
    local now = time[1] * 1000 + math.floor(time[2] / 1000)
    redis.call('ZREMRANGEBYSCORE', KEYS[1] .. ':z', '-inf', now)
    redis.call('SREM', KEYS[1], ARGV[1])
    return redis.call('ZREM', KEYS[1] .. ':z', ARGV[1])
"#;

// Keep invalidation atomic with respect to concurrent writes. Prune first,
// then unlink only live members in bounded chunks. Legacy sets receive no
// new writes, but revocations must still reach their unexpired payloads.
const DELETE_INDEXED: &str = r#"
    local time = redis.call('TIME')
    local now = time[1] * 1000 + math.floor(time[2] / 1000)
    local batch = 256
    for i = 1, #KEYS do
        redis.call('ZREMRANGEBYSCORE', KEYS[i] .. ':z', '-inf', now)
    end
    local function unlink(members)
        if #members == 0 then return end
        for i = 2, #KEYS do
            redis.call('ZREM', KEYS[i] .. ':z', unpack(members))
            redis.call('SREM', KEYS[i], unpack(members))
        end
        for i, member in ipairs(members) do
            members[i] = ARGV[1] .. member
        end
        redis.call('UNLINK', unpack(members))
    end
    local index = KEYS[1] .. ':z'
    repeat
        local members = redis.call('ZRANGE', index, 0, batch - 1)
        unlink(members)
        redis.call('ZREMRANGEBYRANK', index, 0, batch - 1)
    until #members < batch
    repeat
        local members = redis.call('SPOP', KEYS[1], batch)
        unlink(members)
    until #members < batch
    return 1
"#;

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
        self.set_encoded_indexed(key, value.as_bytes(), ttl, indexes)
            .await;
    }

    pub(crate) async fn get_encoded_json(&self, key: &str) -> Option<bytes::Bytes> {
        let mut connection = self.connection.clone();
        let bytes = self
            .execute("read", connection.get::<_, Option<Vec<u8>>>(self.key(key)))
            .await
            .ok()??;
        if serde_json::from_slice::<serde::de::IgnoredAny>(&bytes).is_err() {
            self.delete(key).await;
            return None;
        }
        Some(bytes.into())
    }

    pub(crate) async fn set_encoded_indexed(
        &self,
        key: &str,
        value: &[u8],
        ttl: Duration,
        indexes: &[(&str, Duration)],
    ) {
        let mut connection = self.connection.clone();
        let ttl_secs = ttl.as_secs().max(1);
        let command = if indexes.is_empty() {
            let mut cmd = redis::cmd("SETEX");
            cmd.arg(self.key(key)).arg(ttl_secs).arg(value);
            cmd
        } else {
            let mut cmd = redis::cmd("EVAL");
            cmd.arg(WRITE_INDEXED)
                .arg(indexes.len() + 1)
                .arg(self.key(key));
            for (index, _) in indexes {
                cmd.arg(self.key(index));
            }
            cmd.arg(key).arg(ttl_secs).arg(value);
            for (_, index_ttl) in indexes {
                cmd.arg(index_ttl.as_secs().max(1));
            }
            cmd
        };
        let operation = command.query_async::<()>(&mut connection);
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
            async move {
                redis::cmd("EVAL")
                    .arg(REMOVE_INDEX_MEMBER)
                    .arg(1)
                    .arg(k)
                    .arg(m)
                    .query_async::<i64>(&mut connection)
                    .await
                    .map(|_| ())
            }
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

    fn indexed_delete_command(&self, key: &str, parents: &[&str]) -> redis::Cmd {
        let mut command = redis::cmd("EVAL");
        command
            .arg(DELETE_INDEXED)
            .arg(parents.len() + 1)
            .arg(self.key(key));
        for parent in parents {
            command.arg(self.key(parent));
        }
        command.arg(format!("{}:", self.key_prefix));
        command
    }

    /// Pipeline independent scope invalidations in bounded groups. Each
    /// scope remains atomic, without a network round trip per user or item.
    pub(crate) async fn delete_indexed_members_batch(&self, keys: &[String], parents: &[&str]) {
        let mut connection = self.connection.clone();
        for batch in keys.chunks(32) {
            let mut pipeline = redis::pipe();
            for key in batch {
                pipeline
                    .add_command(self.indexed_delete_command(key, parents))
                    .ignore();
            }
            let operation = pipeline.query_async::<()>(&mut connection);
            if self
                .execute("batch indexed deletion", operation)
                .await
                .is_err()
            {
                break;
            }
        }
    }

    async fn delete_indexed_members_inner(
        &self,
        key: &str,
        parent_indexes: &[&str],
        critical: bool,
    ) -> Result<(), RedisCacheError> {
        let build_and_run = || {
            let mut connection = self.connection.clone();
            let command = self.indexed_delete_command(key, parent_indexes);
            async move {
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

    #[test]
    fn index_scripts_share_the_payload_deadline_and_prune_before_enumeration() {
        use super::{DELETE_INDEXED, WRITE_INDEXED};
        assert!(WRITE_INDEXED.contains("local expiry = now + ttl"));
        assert!(WRITE_INDEXED.contains("'ZADD', index, expiry, ARGV[1]"));
        assert!(WRITE_INDEXED.contains("'PXAT', expiry"));
        for (script, operation) in [(WRITE_INDEXED, "'ZADD'"), (DELETE_INDEXED, "'ZRANGE'")] {
            let prune = script.find("'ZREMRANGEBYSCORE'").unwrap();
            assert!(prune < script.find(operation).unwrap());
        }
        assert!(DELETE_INDEXED.contains("'ZRANGE', index, 0, batch - 1"));
        assert!(!DELETE_INDEXED.contains("SMEMBERS"));
    }

    #[tokio::test]
    #[ignore = "requires REDIS_TEST_URL"]
    async fn index_scores_follow_payload_ttl_and_expired_members_are_pruned() {
        let url = std::env::var("REDIS_TEST_URL").unwrap();
        let prefix = format!("linlang:cache-test:{}", uuid::Uuid::new_v4().simple());
        let cache = RedisCache::connect(&url, &prefix).await.unwrap();
        let mut connection = cache.connection.clone();
        let index = cache.key("index:z");
        let parent = cache.key("parent:z");
        let ttl = Duration::from_secs(300);
        redis::cmd("ZADD")
            .arg(&index)
            .arg(1)
            .arg("stale")
            .query_async::<i64>(&mut connection)
            .await
            .unwrap();
        cache
            .set_json_indexed(
                "live",
                &true,
                Duration::from_secs(30),
                &[("index", ttl), ("parent", ttl)],
            )
            .await;
        let members = redis::cmd("ZRANGE")
            .arg(&index)
            .arg(0)
            .arg(-1)
            .arg("WITHSCORES")
            .query_async::<Vec<String>>(&mut connection)
            .await
            .unwrap();
        let deadline = redis::cmd("PEXPIRETIME")
            .arg(cache.key("live"))
            .query_async::<i64>(&mut connection)
            .await
            .unwrap();
        assert!(deadline > 0);
        assert_eq!(members, ["live".to_owned(), deadline.to_string()]);

        // An expired membership must never unlink a newly reused key.
        cache.set_json("reused", &true, ttl).await;
        redis::cmd("ZADD")
            .arg(index)
            .arg(1)
            .arg("reused")
            .query_async::<i64>(&mut connection)
            .await
            .unwrap();
        cache
            .delete_indexed_members_batch(&["empty".into(), "index".into()], &["parent"])
            .await;
        assert_eq!(cache.get_json::<bool>("live").await.unwrap(), None);
        assert_eq!(cache.get_json::<bool>("reused").await.unwrap(), Some(true));
        let count = redis::cmd("ZCARD")
            .arg(parent)
            .query_async::<i64>(&mut connection)
            .await
            .unwrap();
        assert_eq!(count, 0);
        cache.delete_all_prefixed_critical().await.unwrap();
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
