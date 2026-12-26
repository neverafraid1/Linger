use super::*;

impl AppState {
    pub(super) fn clear_local_visible_library_ids(&self) {
        self.visible_library_ids_epoch
            .fetch_add(1, Ordering::AcqRel);
        self.visible_library_ids.clear();
    }

    pub fn visible_library_ids_epoch(&self) -> u64 {
        self.visible_library_ids_epoch.load(Ordering::Acquire)
    }

    pub fn global_cache_epoch(&self) -> u64 {
        self.global_cache_epoch.load(Ordering::Acquire)
    }

    pub async fn cached_visible_library_ids(&self, user_id: Uuid) -> Option<Vec<i64>> {
        if let Some(redis) = &self.redis {
            return redis
                .get_json::<Vec<i64>>(&format!("visible-libraries:{user_id}"))
                .await
                .ok()
                .flatten();
        }
        self.visible_library_ids
            .get(&user_id)
            .map(|library_ids| library_ids.clone())
    }

    pub async fn cache_visible_library_ids(&self, user_id: Uuid, library_ids: Vec<i64>) {
        if let Some(redis) = &self.redis {
            let key = format!("visible-libraries:{user_id}");
            redis
                .set_json_indexed(
                    &key,
                    &library_ids,
                    Duration::from_secs(300),
                    &[("visible-library-keys", Duration::from_secs(300))],
                )
                .await;
            return;
        }
        self.visible_library_ids.insert(user_id, library_ids);
    }

    pub async fn cache_visible_library_ids_if_current(
        &self,
        user_id: Uuid,
        library_ids: Vec<i64>,
        expected_epoch: u64,
    ) {
        if self.visible_library_ids_epoch() != expected_epoch {
            return;
        }
        self.cache_visible_library_ids(user_id, library_ids).await;
        // Invalidation can race either the local insert or the Redis write.
        if self.visible_library_ids_epoch() != expected_epoch {
            self.visible_library_ids.remove(&user_id);
            if let Some(redis) = &self.redis {
                let _ = redis
                    .delete_critical(&format!("visible-libraries:{user_id}"))
                    .await;
            }
        }
    }

    /// Gets a current UserPolicy snapshot. When Redis is configured it is the
    /// sole cross-instance authority; otherwise the process-local DashMap is used.
    pub async fn cached_user_policy(&self, user_id: Uuid) -> Option<serde_json::Value> {
        if let Some(redis) = &self.redis {
            let key = format!("user-policy:{user_id}");
            return redis
                .get_json::<serde_json::Value>(&key)
                .await
                .ok()
                .flatten();
        }
        let now = std::time::Instant::now();
        if self
            .user_policy_local_expiry
            .get(&user_id)
            .is_some_and(|expiry| *expiry > now)
        {
            return self
                .user_policies
                .get(&user_id)
                .map(|policy| policy.clone());
        }
        self.user_policies.remove(&user_id);
        self.user_policy_local_expiry.remove(&user_id);
        None
    }

    fn insert_user_policy_locally(&self, user_id: Uuid, policy: serde_json::Value) {
        let now = std::time::Instant::now();
        if !self.user_policies.contains_key(&user_id)
            && self.user_policies.len() >= LOCAL_USER_POLICY_CACHE_LIMIT
        {
            prune_local_user_policy_cache(&self.user_policies, &self.user_policy_local_expiry, now);
        }
        self.user_policies.insert(user_id, policy);
        self.user_policy_local_expiry
            .insert(user_id, now + LOCAL_USER_POLICY_TTL);
    }

    pub async fn cache_user_policy(&self, user_id: Uuid, policy: serde_json::Value) {
        let epoch = self.auth_cache_epoch();
        self.cache_user_policy_if_current(user_id, policy, epoch)
            .await;
    }

    pub async fn cache_user_policy_if_current(
        &self,
        user_id: Uuid,
        policy: serde_json::Value,
        expected_epoch: u64,
    ) {
        if self.auth_cache_epoch() != expected_epoch {
            return;
        }
        if let Some(redis) = &self.redis {
            let key = format!("user-policy:{user_id}");
            redis.set_json(&key, &policy, LOCAL_USER_POLICY_TTL).await;
            if self.auth_cache_epoch() != expected_epoch {
                let _ = redis.delete_critical(&key).await;
            }
            return;
        }
        self.insert_user_policy_locally(user_id, policy);
        if self.auth_cache_epoch() != expected_epoch {
            self.user_policies.remove(&user_id);
            self.user_policy_local_expiry.remove(&user_id);
        }
    }

    pub async fn invalidate_all_visible_library_ids(&self) {
        self.clear_local_visible_library_ids();
        if let Some(redis) = &self.redis {
            let _ = redis
                .delete_indexed_members_critical("visible-library-keys", &[])
                .await;
        }
        self.invalidate_media_read_cache().await;
    }

    pub async fn invalidate_user_authorization_cache(&self, user_id: Uuid) {
        self.advance_auth_cache_epoch();
        self.visible_library_ids_epoch
            .fetch_add(1, Ordering::AcqRel);
        self.visible_library_ids.remove(&user_id);
        self.user_policies.remove(&user_id);
        self.user_policy_local_expiry.remove(&user_id);
        self.remove_cached_user_sessions(user_id).await;
        if let Some(redis) = &self.redis {
            let _ = redis
                .delete_critical(&format!("visible-libraries:{user_id}"))
                .await;
            let _ = redis
                .delete_critical(&format!("user-policy:{user_id}"))
                .await;
        }
        self.invalidate_user_media_read_cache(user_id).await;
    }

    pub async fn cached_device_disabled(&self, device_id: &str) -> Option<bool> {
        if let Some(redis) = &self.redis {
            return redis
                .get_json::<bool>(&format!("device-disabled:{device_id}"))
                .await
                .ok()
                .flatten();
        }
        self.device_disabled.get(device_id).map(|value| *value)
    }

    pub async fn cache_device_disabled(&self, device_id: String, disabled: bool) {
        let epoch = self.auth_cache_epoch();
        self.cache_device_disabled_if_current(device_id, disabled, epoch)
            .await;
    }

    pub async fn cache_device_disabled_if_current(
        &self,
        device_id: String,
        disabled: bool,
        expected_epoch: u64,
    ) {
        if self.auth_cache_epoch() != expected_epoch {
            return;
        }
        if let Some(redis) = &self.redis {
            let key = format!("device-disabled:{device_id}");
            redis
                .set_json(&key, &disabled, Duration::from_secs(300))
                .await;
            if self.auth_cache_epoch() != expected_epoch {
                let _ = redis.delete_critical(&key).await;
            }
            return;
        }
        self.insert_device_disabled_locally(device_id.clone(), disabled);
        if self.auth_cache_epoch() != expected_epoch {
            self.device_disabled.remove(&device_id);
        }
    }

    fn insert_device_disabled_locally(&self, device_id: String, disabled: bool) {
        if !self.device_disabled.contains_key(&device_id)
            && self.device_disabled.len() >= LOCAL_DEVICE_DISABLED_CACHE_LIMIT
        {
            self.device_disabled.clear();
        }
        self.device_disabled.insert(device_id, disabled);
    }

    pub async fn remove_cached_device_disabled(&self, device_id: &str) {
        self.advance_auth_cache_epoch();
        self.device_disabled.remove(device_id);
        if let Some(redis) = &self.redis {
            let _ = redis
                .delete_critical(&format!("device-disabled:{device_id}"))
                .await;
        }
    }
}

fn prune_local_user_policy_cache(
    policies: &DashMap<Uuid, serde_json::Value>,
    expiry: &DashMap<Uuid, std::time::Instant>,
    now: std::time::Instant,
) {
    let expired: Vec<Uuid> = expiry
        .iter()
        .filter(|entry| *entry.value() <= now)
        .map(|entry| *entry.key())
        .collect();
    for user_id in expired {
        policies.remove(&user_id);
        expiry.remove(&user_id);
    }
    if policies.len() >= LOCAL_USER_POLICY_CACHE_LIMIT {
        let excess = policies.len() - LOCAL_USER_POLICY_CACHE_LIMIT + 1;
        let mut by_expiry: Vec<(Uuid, std::time::Instant)> = expiry
            .iter()
            .map(|entry| (*entry.key(), *entry.value()))
            .collect();
        by_expiry.sort_unstable_by_key(|(_, expires_at)| *expires_at);
        for (user_id, _) in by_expiry.into_iter().take(excess) {
            policies.remove(&user_id);
            expiry.remove(&user_id);
        }
        if policies.len() >= LOCAL_USER_POLICY_CACHE_LIMIT {
            policies.clear();
            expiry.clear();
        }
    }
}
