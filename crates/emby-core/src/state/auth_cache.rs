use super::*;

/// 活跃会话信息（内存缓存）
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionCache {
    pub session_id: String,
    pub user_id: Uuid,
    #[serde(default)]
    pub user_name: Option<String>,
    pub device_id: String,
    pub is_admin: bool,
    pub is_api_key: bool,
    pub client_name: Option<String>,
    pub device_name: Option<String>,
}

pub type CachedSession = SessionCache;

impl AppState {
    /// Cache a validated session locally and, when configured, in Redis for
    /// other app instances. Sessions remain authoritative in PostgreSQL.
    pub async fn cache_session(&self, token: String, session: SessionCache) {
        self.cache_session_locally(token.clone(), session.clone());
        if let Some(redis) = &self.redis {
            let key = session_cache_key(&token);
            let user_index = user_session_index_key(session.user_id);
            let device_index = device_session_index_key(&session.device_id);
            redis
                .set_json_indexed(
                    &key,
                    &session,
                    Duration::from_secs(600),
                    &[
                        (&user_index, Duration::from_secs(600)),
                        (&device_index, Duration::from_secs(600)),
                    ],
                )
                .await;
        }
    }

    pub async fn cache_session_if_current(
        &self,
        token: &str,
        session: SessionCache,
        expected_epoch: u64,
    ) {
        if self.auth_cache_epoch() != expected_epoch {
            return;
        }
        let user_id = session.user_id;
        let session_device_id = session.device_id.clone();
        self.cache_session(token.to_owned(), session).await;
        if self.auth_cache_epoch() != expected_epoch {
            self.sessions.remove(token);
            self.session_local_expiry.remove(token);
            if let Some(redis) = &self.redis {
                let key = session_cache_key(token);
                let _ = redis.delete_critical(&key).await;
                let _ = redis
                    .remove_from_set_critical(&user_session_index_key(user_id), &key)
                    .await;
                let _ = redis
                    .remove_from_set_critical(&device_session_index_key(&session_device_id), &key)
                    .await;
            }
        }
    }

    fn local_session_ttl(&self) -> Duration {
        if self.redis.is_some() {
            LOCAL_SHARED_SESSION_TTL
        } else {
            LOCAL_STANDALONE_SESSION_TTL
        }
    }

    fn cache_session_locally(&self, token: String, session: SessionCache) {
        if !self.sessions.contains_key(&token) && self.sessions.len() >= LOCAL_SESSION_CACHE_LIMIT {
            prune_local_session_cache(&self.sessions, &self.session_local_expiry);
        }
        let expires_at = std::time::Instant::now() + self.local_session_ttl();
        self.sessions.insert(token.clone(), session);
        self.session_local_expiry.insert(token, expires_at);
    }

    pub async fn cached_session(&self, token: &str) -> Option<SessionCache> {
        let now = std::time::Instant::now();
        if let Some(redis) = &self.redis {
            if self
                .session_local_expiry
                .get(token)
                .is_some_and(|expiry| *expiry > now)
                && let Some(session) = self.sessions.get(token)
            {
                return Some(session.clone());
            }
            let epoch = self.auth_cache_epoch();
            match redis
                .get_json::<SessionCache>(&session_cache_key(token))
                .await
            {
                Ok(Some(session)) => {
                    // A shared-cache hit should enter the same short-lived
                    // process-local layer as a freshly validated session.
                    // HLS clients request many adjacent segments; without the
                    // expiry marker every segment would make another Redis
                    // round trip even though the session was just read.
                    if self.auth_cache_epoch() == epoch {
                        self.cache_session_locally(token.to_string(), session.clone());
                        if self.auth_cache_epoch() != epoch {
                            self.sessions.remove(token);
                            self.session_local_expiry.remove(token);
                        }
                    }
                    return Some(session);
                }
                Ok(None) => {
                    // Redis is the shared authority when configured. A miss
                    // must invalidate a stale local copy after logout or a
                    // cross-instance policy change.
                    self.sessions.remove(token);
                    self.session_local_expiry.remove(token);
                    return None;
                }
                // When a shared cache is configured, a Redis failure means
                // this process cannot know whether another instance revoked
                // the session. Force the caller to validate PostgreSQL rather
                // than accepting an indefinitely stale local entry.
                Err(_) => {
                    self.session_local_expiry.remove(token);
                    return None;
                }
            }
        }
        if self
            .session_local_expiry
            .get(token)
            .is_some_and(|expiry| *expiry > now)
        {
            return self.sessions.get(token).map(|session| session.clone());
        }
        self.sessions.remove(token);
        self.session_local_expiry.remove(token);
        None
    }

    /// Cache a validated `(api_key, device_id)` session without overwriting
    /// other devices sharing the same API key.
    pub async fn cache_api_key_session(
        &self,
        token: String,
        device_id: String,
        session: CachedSession,
    ) {
        self.cache_api_key_session_locally(token.clone(), device_id.clone(), session.clone());
        if let Some(redis) = &self.redis {
            let key = api_key_session_cache_key(&token, &device_id);
            let token_index = api_key_token_index_key(&token);
            let user_index = user_session_index_key(session.user_id);
            let session_device_index = device_session_index_key(&session.device_id);
            let extra_device_index =
                (device_id != session.device_id).then(|| device_session_index_key(&device_id));
            let ttl = Duration::from_secs(600);
            let mut indexes = [
                (token_index.as_str(), ttl),
                (user_index.as_str(), ttl),
                (session_device_index.as_str(), ttl),
                ("", ttl),
            ];
            let mut count = 3;
            if let Some(ref lookup_device_index) = extra_device_index {
                indexes[count].0 = lookup_device_index.as_str();
                count += 1;
            }
            redis
                .set_json_indexed(&key, &session, ttl, &indexes[..count])
                .await;
        }
    }

    pub async fn cache_api_key_session_if_current(
        &self,
        token: &str,
        device_id: &str,
        session: SessionCache,
        expected_epoch: u64,
    ) {
        if self.auth_cache_epoch() != expected_epoch {
            return;
        }
        let user_id = session.user_id;
        let session_device_id = session.device_id.clone();
        self.cache_api_key_session(token.to_owned(), device_id.to_owned(), session)
            .await;
        if self.auth_cache_epoch() != expected_epoch {
            let local_key = (token.to_owned(), device_id.to_owned());
            self.api_key_sessions.remove(&local_key);
            self.api_key_session_local_expiry.remove(&local_key);
            if let Some(redis) = &self.redis {
                let key = api_key_session_cache_key(token, device_id);
                let _ = redis.delete_critical(&key).await;
                let _ = redis
                    .remove_from_set_critical(&api_key_token_index_key(token), &key)
                    .await;
                let _ = redis
                    .remove_from_set_critical(&user_session_index_key(user_id), &key)
                    .await;
                let _ = redis
                    .remove_from_set_critical(&device_session_index_key(&session_device_id), &key)
                    .await;
                if device_id != session_device_id {
                    let _ = redis
                        .remove_from_set_critical(&device_session_index_key(device_id), &key)
                        .await;
                }
            }
        }
    }

    fn cache_api_key_session_locally(
        &self,
        token: String,
        device_id: String,
        session: SessionCache,
    ) {
        let key = (token, device_id);
        if !self.api_key_sessions.contains_key(&key)
            && self.api_key_sessions.len() >= LOCAL_SESSION_CACHE_LIMIT
        {
            prune_local_session_cache(&self.api_key_sessions, &self.api_key_session_local_expiry);
        }
        let expires_at = std::time::Instant::now() + self.local_session_ttl();
        self.api_key_sessions.insert(key.clone(), session);
        self.api_key_session_local_expiry.insert(key, expires_at);
    }

    pub async fn cached_api_key_session(
        &self,
        token: &str,
        device_id: &str,
    ) -> Option<CachedSession> {
        let now = std::time::Instant::now();
        let local_key = (token.to_owned(), device_id.to_owned());
        if let Some(redis) = &self.redis {
            if self
                .api_key_session_local_expiry
                .get(&local_key)
                .is_some_and(|expiry| *expiry > now)
                && let Some(session) = self.api_key_sessions.get(&local_key)
            {
                return Some(session.clone());
            }
            let epoch = self.auth_cache_epoch();
            match redis
                .get_json::<SessionCache>(&api_key_session_cache_key(token, device_id))
                .await
            {
                Ok(Some(session)) => {
                    if self.auth_cache_epoch() == epoch {
                        self.cache_api_key_session_locally(
                            local_key.0.clone(),
                            local_key.1.clone(),
                            session.clone(),
                        );
                        if self.auth_cache_epoch() != epoch {
                            self.api_key_sessions.remove(&local_key);
                            self.api_key_session_local_expiry.remove(&local_key);
                        }
                    }
                    return Some(session);
                }
                Ok(None) => {
                    self.api_key_sessions.remove(&local_key);
                    self.api_key_session_local_expiry.remove(&local_key);
                    return None;
                }
                Err(_) => {
                    self.api_key_session_local_expiry.remove(&local_key);
                    return None;
                }
            }
        }
        if self
            .api_key_session_local_expiry
            .get(&local_key)
            .is_some_and(|expiry| *expiry > now)
        {
            return self
                .api_key_sessions
                .get(&local_key)
                .map(|session| session.clone());
        }
        self.api_key_sessions.remove(&local_key);
        self.api_key_session_local_expiry.remove(&local_key);
        None
    }

    /// Registers an active WebSocket for `session_id` and returns its unique
    /// connection ID plus the session-scoped broadcast receiver. Any previous
    /// WebSocket on the same `session_id` has its sender dropped immediately.
    pub fn register_ws_connection(
        &self,
        session_id: String,
        user_id: Uuid,
        device_id: String,
        token: &str,
    ) -> (u64, broadcast::Receiver<String>) {
        let connection_id = self.ws_connection_seq.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = broadcast::channel(64);
        let token_hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        self.ws_connections.insert(
            session_id,
            WsSessionConnection {
                connection_id,
                user_id,
                device_id,
                token_hash,
                tx,
            },
        );
        (connection_id, rx)
    }

    /// Unregisters a WebSocket only if `connection_id` is still the active
    /// connection for `session_id`.
    pub fn unregister_ws_connection(&self, session_id: &str, connection_id: u64) {
        self.ws_connections
            .remove_if(session_id, |_, conn| conn.connection_id == connection_id);
    }

    pub async fn remove_cached_session(&self, token: &str) {
        self.advance_auth_cache_epoch();
        let session = self.sessions.remove(token).map(|(_, session)| session);
        self.session_local_expiry.remove(token);
        if let Some(ref session) = session {
            self.ws_connections.remove(&session.session_id);
        }
        let api_key_entries: Vec<((String, String), String)> = self
            .api_key_sessions
            .iter()
            .filter(|entry| entry.key().0 == token)
            .map(|entry| (entry.key().clone(), entry.value().session_id.clone()))
            .collect();
        for (key, session_id) in api_key_entries {
            self.api_key_sessions.remove(&key);
            self.api_key_session_local_expiry.remove(&key);
            self.ws_connections.remove(&session_id);
        }
        let token_hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        self.ws_connections
            .retain(|_, conn| conn.token_hash != token_hash);
        if let Some(redis) = &self.redis {
            let key = session_cache_key(token);
            let _ = redis.delete_critical(&key).await;
            if let Some(session) = session {
                let _ = redis
                    .remove_from_set_critical(&user_session_index_key(session.user_id), &key)
                    .await;
                let _ = redis
                    .remove_from_set_critical(&device_session_index_key(&session.device_id), &key)
                    .await;
            }
            let _ = redis
                .delete_indexed_members_critical(&api_key_token_index_key(token), &[])
                .await;
        }
    }

    fn evict_local_sessions_where(&self, predicate: impl Fn(&SessionCache) -> bool) {
        let tokens: Vec<(String, String)> = self
            .sessions
            .iter()
            .filter(|entry| predicate(entry.value()))
            .map(|entry| (entry.key().clone(), entry.value().session_id.clone()))
            .collect();
        for (token, session_id) in tokens {
            self.sessions.remove(&token);
            self.session_local_expiry.remove(&token);
            self.ws_connections.remove(&session_id);
        }
        let api_keys: Vec<((String, String), String)> = self
            .api_key_sessions
            .iter()
            .filter(|entry| predicate(entry.value()))
            .map(|entry| (entry.key().clone(), entry.value().session_id.clone()))
            .collect();
        for (key, session_id) in api_keys {
            self.api_key_sessions.remove(&key);
            self.api_key_session_local_expiry.remove(&key);
            self.ws_connections.remove(&session_id);
        }
    }

    /// Evict cached sessions matching any of the given session IDs (used when
    /// inactive sessions are timed out in PostgreSQL) and drop their WebSocket
    /// channels so timed-out sessions cannot stay cached in memory.
    pub async fn evict_cached_sessions_by_ids(&self, session_ids: &[String]) {
        self.advance_auth_cache_epoch();
        if session_ids.is_empty() {
            return;
        }
        let id_set: std::collections::HashSet<&str> =
            session_ids.iter().map(String::as_str).collect();
        for sid in session_ids {
            self.ws_connections.remove(sid);
        }
        let tokens: Vec<(String, SessionCache)> = self
            .sessions
            .iter()
            .filter(|entry| id_set.contains(entry.value().session_id.as_str()))
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();
        for (token, _) in &tokens {
            self.sessions.remove(token);
            self.session_local_expiry.remove(token);
        }
        let api_keys: Vec<((String, String), SessionCache)> = self
            .api_key_sessions
            .iter()
            .filter(|entry| id_set.contains(entry.value().session_id.as_str()))
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();
        for (key, _) in &api_keys {
            self.api_key_sessions.remove(key);
            self.api_key_session_local_expiry.remove(key);
        }
        if let Some(redis) = &self.redis {
            for (token, session) in tokens {
                let key = session_cache_key(&token);
                let _ = redis.delete_critical(&key).await;
                let _ = redis
                    .remove_from_set_critical(&user_session_index_key(session.user_id), &key)
                    .await;
                let _ = redis
                    .remove_from_set_critical(&device_session_index_key(&session.device_id), &key)
                    .await;
            }
            for ((token, device_id), session) in api_keys {
                let key = api_key_session_cache_key(&token, &device_id);
                let _ = redis.delete_critical(&key).await;
                let _ = redis
                    .remove_from_set_critical(&api_key_token_index_key(&token), &key)
                    .await;
                let _ = redis
                    .remove_from_set_critical(&user_session_index_key(session.user_id), &key)
                    .await;
                let _ = redis
                    .remove_from_set_critical(&device_session_index_key(&session.device_id), &key)
                    .await;
                if device_id != session.device_id {
                    let _ = redis
                        .remove_from_set_critical(&device_session_index_key(&device_id), &key)
                        .await;
                }
            }
        }
    }

    /// Clear all process-local and shared access/read caches (used after full
    /// backup restoration so stale permissions or catalog entries cannot linger).
    pub async fn invalidate_all_caches(&self) -> Result<(), RedisCacheError> {
        self.advance_auth_cache_epoch();
        self.global_cache_epoch.fetch_add(1, Ordering::AcqRel);
        self.sessions.clear();
        self.session_local_expiry.clear();
        self.api_key_sessions.clear();
        self.api_key_session_local_expiry.clear();
        self.ws_connections.clear();
        self.device_disabled.clear();
        self.user_policies.clear();
        self.user_policy_local_expiry.clear();
        self.media_resource_kinds.clear();
        self.runtime_config.write().await.client_network = None;
        self.clear_local_visible_library_ids();
        self.clear_local_media_read_cache();
        // The full prefix sweep also removes the Redis invalidation indexes.
        if let Some(redis) = &self.redis {
            redis.delete_all_prefixed_critical().await?;
        }
        Ok(())
    }

    /// Update cached username for a user's active sessions without disconnecting
    /// live WebSockets; when Redis is configured, evict shared session entries
    /// so sibling instances reload the new username cleanly.
    pub async fn refresh_cached_user_name(&self, user_id: Uuid, user_name: &str) {
        let mut matched_tokens = Vec::new();
        for mut entry in self.sessions.iter_mut() {
            if entry.value().user_id == user_id {
                entry.value_mut().user_name = Some(user_name.to_owned());
                matched_tokens.push(entry.key().clone());
            }
        }
        let mut matched_api_keys = Vec::new();
        for mut entry in self.api_key_sessions.iter_mut() {
            if entry.value().user_id == user_id {
                entry.value_mut().user_name = Some(user_name.to_owned());
                matched_api_keys.push(entry.key().clone());
            }
        }
        if let Some(redis) = &self.redis {
            for token in matched_tokens {
                self.session_local_expiry.remove(&token);
            }
            for key in matched_api_keys {
                self.api_key_session_local_expiry.remove(&key);
            }
            let index_key = user_session_index_key(user_id);
            let _ = redis.delete_indexed_members_critical(&index_key, &[]).await;
        }
    }

    pub async fn remove_cached_device_sessions(&self, device_id: &str) {
        self.advance_auth_cache_epoch();
        self.ws_connections
            .retain(|_, conn| conn.device_id != device_id);
        self.evict_local_sessions_where(|session| session.device_id == device_id);
        if let Some(redis) = &self.redis {
            let index_key = device_session_index_key(device_id);
            let _ = redis.delete_indexed_members_critical(&index_key, &[]).await;
        }
    }

    pub async fn remove_cached_user_sessions(&self, user_id: Uuid) {
        self.advance_auth_cache_epoch();
        self.ws_connections
            .retain(|_, conn| conn.user_id != user_id);
        self.evict_local_sessions_where(|session| session.user_id == user_id);
        if let Some(redis) = &self.redis {
            let index_key = user_session_index_key(user_id);
            let _ = redis.delete_indexed_members_critical(&index_key, &[]).await;
        }
    }

    pub fn auth_cache_epoch(&self) -> u64 {
        self.auth_cache_epoch.load(Ordering::Acquire)
    }

    pub(super) fn advance_auth_cache_epoch(&self) -> u64 {
        self.auth_cache_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }
}

pub(super) fn prune_local_session_cache<K>(
    sessions: &DashMap<K, SessionCache>,
    expiry: &DashMap<K, std::time::Instant>,
) where
    K: Eq + std::hash::Hash + Clone,
{
    let now = std::time::Instant::now();
    let expired = expiry
        .iter()
        .filter(|entry| *entry.value() <= now)
        .map(|entry| entry.key().clone())
        .collect::<Vec<_>>();
    for expired_key in expired {
        sessions.remove(&expired_key);
        expiry.remove(&expired_key);
    }
    // Redis or PostgreSQL remains authoritative. This hard ceiling is
    // preferable to retaining every historical device token forever on a
    // long-running, public installation.
    if sessions.len() >= LOCAL_SESSION_CACHE_LIMIT {
        sessions.clear();
        expiry.clear();
    }
}

pub(super) fn session_cache_key(token: &str) -> String {
    format!("session:{}", hex::encode(Sha256::digest(token.as_bytes())))
}

fn api_key_session_cache_key(token: &str, device_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hasher.update([0]);
    hasher.update(device_id.as_bytes());
    format!("api-key-session:{}", hex::encode(hasher.finalize()))
}

fn api_key_token_index_key(token: &str) -> String {
    format!(
        "api-key-sessions:{}",
        hex::encode(Sha256::digest(token.as_bytes()))
    )
}

fn user_session_index_key(user_id: Uuid) -> String {
    format!("user-sessions:{user_id}")
}

fn device_session_index_key(device_id: &str) -> String {
    format!(
        "device-sessions:{}",
        hex::encode(Sha256::digest(device_id.as_bytes()))
    )
}
