mod config;
pub mod dispatcher;
pub mod ws_sync;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use emby_core::{
    concurrency::lock_unpoisoned,
    error::{AppError, AppResult},
    state::AppState,
};
use emby_dto::admin::{
    PosterizarrConfigView, PosterizarrLogEntry, PosterizarrTestRequest, PosterizarrTestResult,
    PosterizarrWsStatus, UpdatePosterizarrConfigPayload,
};
use emby_metadata::posterizarr::http_client;
use serde_json::{Value, json};
use tokio::sync::Notify;

pub use config::{POSTERIZARR_SETTING_KEY, PosterizarrConfig};

#[derive(Default)]
struct Snapshot {
    config: Arc<PosterizarrConfig>,
    loaded: bool,
    ws_status: PosterizarrWsStatus,
    last_error: Option<String>,
}

#[derive(Default)]
pub struct PosterizarrService {
    snapshot: Mutex<Snapshot>,
    logs: Mutex<VecDeque<PosterizarrLogEntry>>,
    pub config_notify: Arc<Notify>,
}

impl PosterizarrService {
    pub fn config(&self) -> Arc<PosterizarrConfig> {
        lock_unpoisoned(&self.snapshot).config.clone()
    }

    pub fn load_failure(&self) -> bool {
        !lock_unpoisoned(&self.snapshot).loaded
    }

    pub fn config_view(&self) -> PosterizarrConfigView {
        let snap = lock_unpoisoned(&self.snapshot);
        snap.config.to_view(snap.ws_status, snap.last_error.clone())
    }

    fn publish(&self, config: PosterizarrConfig, loaded: bool) {
        let ws_status = if config.ws_enabled() {
            PosterizarrWsStatus::Disconnected
        } else {
            PosterizarrWsStatus::Disabled
        };
        *lock_unpoisoned(&self.snapshot) = Snapshot {
            config: Arc::new(config),
            loaded,
            ws_status,
            last_error: None,
        };
        self.config_notify.notify_waiters();
    }

    pub async fn sync_to_runtime_config(&self, state: &AppState) {
        let mut runtime = state.runtime_config.write().await;
        runtime.posterizarr = self.config().to_runtime_config();
    }

    pub async fn load(&self, state: &AppState) -> AppResult<()> {
        let raw = emby_db::repo::settings::get(&state.db, POSTERIZARR_SETTING_KEY).await;
        self.load_persisted(
            state,
            raw.is_ok(),
            raw.as_ref().ok().and_then(Option::as_deref),
        )
        .await
    }

    pub async fn load_persisted(
        &self,
        state: &AppState,
        available: bool,
        raw: Option<&str>,
    ) -> AppResult<()> {
        let result = match (available, raw) {
            (true, Some(value)) => serde_json::from_str::<PosterizarrConfig>(value)
                .ok()
                .and_then(|saved| saved.merge_update(Default::default()).ok()),
            (true, None) => Some(PosterizarrConfig::default()),
            (false, _) => None,
        };
        let loaded = result.is_some();
        self.publish(result.unwrap_or_default(), loaded);
        self.sync_to_runtime_config(state).await;
        if !loaded {
            return Err(AppError::ServiceUnavailable(
                "Posterizarr configuration unavailable".into(),
            ));
        }
        Ok(())
    }

    pub async fn save(
        &self,
        state: &AppState,
        patch: UpdatePosterizarrConfigPayload,
    ) -> AppResult<()> {
        let next = self.config().merge_update(patch)?;
        let raw = serde_json::to_string(&next)
            .map_err(|_| AppError::InternalError("Cannot serialize Posterizarr settings".into()))?;
        emby_db::repo::settings::set(&state.db, POSTERIZARR_SETTING_KEY, &raw).await?;
        self.publish(next, true);
        self.sync_to_runtime_config(state).await;
        Ok(())
    }

    fn status(
        &self,
        config: &Arc<PosterizarrConfig>,
        status: PosterizarrWsStatus,
        error: Option<&'static str>,
    ) {
        let mut snap = lock_unpoisoned(&self.snapshot);
        if Arc::ptr_eq(config, &snap.config) {
            snap.ws_status = status;
            snap.last_error = error.map(str::to_owned);
        }
    }

    pub fn logs(&self) -> Vec<PosterizarrLogEntry> {
        lock_unpoisoned(&self.logs).iter().cloned().collect()
    }

    // Never record upstream bodies, URLs, file paths or transport errors.
    fn record(
        &self,
        action: &'static str,
        item: Option<i64>,
        start: Instant,
        error: Option<&'static str>,
    ) {
        let mut logs = lock_unpoisoned(&self.logs);
        if logs.len() >= 200 {
            logs.pop_back();
        }
        logs.push_front(PosterizarrLogEntry {
            timestamp: chrono::Utc::now(),
            action: action.into(),
            target: item.map_or_else(|| "Posterizarr".into(), |id| id.to_string()),
            outcome: if error.is_some() { "error" } else { "ok" }.into(),
            latency_ms: elapsed(start),
            error: error.map(str::to_owned),
        });
    }

    pub async fn test_connection(
        &self,
        request: &PosterizarrTestRequest,
    ) -> AppResult<PosterizarrTestResult> {
        let draft = self.config().merge_update(UpdatePosterizarrConfigPayload {
            enabled: Some(true),
            server_url: request.server_url.clone(),
            api_key: request.api_key.clone(),
            clear_api_key: request.clear_api_key,
            timeout_ms: request.timeout_ms,
            ..Default::default()
        })?;
        let start = Instant::now();
        let error = post_arr(&draft, &json!({"eventType": "Test"})).await.err();
        self.record("test", None, start, error);
        Ok(PosterizarrTestResult {
            ok: error.is_none(),
            latency_ms: elapsed(start),
            error: error.map(str::to_owned),
        })
    }
}

fn elapsed(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

async fn post_arr(config: &PosterizarrConfig, body: &Value) -> Result<(), &'static str> {
    let response = http_client(config.timeout_ms, &config.api_key)?
        .post(format!("{}/api/webhook/arr", config.server_url))
        .json(body)
        .send()
        .await
        .map_err(|_| "Webhook request failed")?;
    match response.status().as_u16() {
        200..=299 => Ok(()),
        401 | 403 => Err("Authentication failed"),
        _ => Err("Webhook rejected"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_is_consistent_and_history_is_bounded() {
        let service = PosterizarrService::default();
        assert!(service.load_failure());
        let old = service.config();
        service.publish(
            PosterizarrConfig {
                enabled: true,
                enable_ws_sync: true,
                api_key: "private".into(),
                ..Default::default()
            },
            true,
        );
        assert!(!service.load_failure());
        service.status(&old, PosterizarrWsStatus::Connected, None);
        let view = service.config_view();
        assert_eq!(view.ws_status, PosterizarrWsStatus::Disconnected);
        assert!(view.has_api_key);
        for id in 0..210 {
            service.record("dispatch", Some(id), Instant::now(), None);
        }
        let logs = service.logs();
        assert_eq!(logs.len(), 200);
        assert_eq!(logs[0].target, "209");
        assert_eq!(logs[199].target, "10");
        assert!(!format!("{view:?}{logs:?}").contains("private"));
    }
}
