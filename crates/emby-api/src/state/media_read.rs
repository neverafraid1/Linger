use super::*;

impl ApiState {
    pub(crate) fn media_read_cache_lock(&self, cache_key: String) -> Arc<Mutex<()>> {
        self.media_read_cache_locks.lock_for(cache_key)
    }

    pub(crate) async fn get_or_compute_media_read_json<F, Fut>(
        &self,
        cache_key: impl FnOnce() -> String,
        ttl: Duration,
        compute: F,
    ) -> AppResult<Value>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AppResult<Value>>,
    {
        if self.redis.is_none() {
            return compute().await;
        }
        self.compute_cached_json(None, &cache_key(), ttl, compute)
            .await
    }

    pub(crate) async fn get_or_compute_user_media_read_json<F, Fut>(
        &self,
        user_id: Uuid,
        cache_key: &str,
        ttl: Duration,
        compute: F,
    ) -> AppResult<Value>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AppResult<Value>>,
    {
        if self.redis.is_none() {
            return compute().await;
        }
        self.compute_cached_json(Some(user_id), cache_key, ttl, compute)
            .await
    }

    async fn compute_cached_json<F, Fut>(
        &self,
        user: Option<Uuid>,
        key: &str,
        ttl: Duration,
        compute: F,
    ) -> AppResult<Value>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AppResult<Value>>,
    {
        let read = || async {
            match user {
                Some(id) => self.cached_user_media_read_json(id, key).await,
                None => self.cached_media_read_json(key).await,
            }
        };
        if let Some(value) = read().await {
            return Ok(value);
        }
        let lock = self.media_read_cache_lock(match user {
            Some(id) => format!("user:{id}:{key}"),
            None => key.to_owned(),
        });
        let _guard = lock.lock().await;
        if let Some(value) = read().await {
            return Ok(value);
        }
        let epoch = user.map_or_else(
            || (self.media_read_cache_epoch(), 0),
            |id| self.user_media_read_cache_epoch(id),
        );
        let value = compute().await?;
        if let Some(id) = user {
            self.cache_user_media_read_json_if_current(id, key, &value, ttl, epoch)
                .await;
        } else {
            self.cache_media_read_json_if_current(key, &value, ttl, epoch.0)
                .await;
        }
        Ok(value)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn user_media_response<F, Fut>(
        &self,
        user_id: Uuid,
        item_id: Option<i64>,
        key: &str,
        local_key: &str,
        epoch: (u64, u64),
        ttl: Duration,
        local_limit: usize,
        compute: F,
    ) -> AppResult<axum::response::Response>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AppResult<Value>>,
    {
        use axum::{http::header, response::IntoResponse};
        use bytes::Bytes;

        let respond =
            |bytes: Bytes| ([(header::CONTENT_TYPE, "application/json")], bytes).into_response();
        let remember = |bytes: Bytes| {
            if bytes.len() <= local_limit {
                self.cache_item_detail_response_locally_for_user_if_current(
                    local_key.to_owned(),
                    bytes.clone(),
                    ttl,
                    epoch,
                );
            }
            respond(bytes)
        };
        let read = || async {
            if let Some(bytes) = self.cached_item_detail_response_locally(local_key) {
                return Some(respond(bytes));
            }
            self.cached_user_media_bytes(user_id, key)
                .await
                .map(remember)
        };
        if let Some(response) = read().await {
            return Ok(response);
        }
        let lock = self.media_read_cache_lock(local_key.to_owned());
        let _guard = lock.lock().await;
        if let Some(response) = read().await {
            return Ok(response);
        }
        let bytes = Bytes::from(serde_json::to_vec(&compute().await?).map_err(|error| {
            AppError::InternalError(format!("Cannot encode media response: {error}"))
        })?);
        self.cache_user_media_bytes_if_current(user_id, item_id, key, &bytes, ttl, epoch)
            .await;
        Ok(remember(bytes))
    }
}
