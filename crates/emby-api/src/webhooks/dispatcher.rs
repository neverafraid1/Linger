//! Webhook configuration cache, URL/header security validation, GroupItems
//! batching, per-endpoint FIFO ordered HTTP delivery, retries, and ring log.

use chrono::{DateTime, Utc};
use emby_core::{
    error::{AppError, AppResult},
    state::AppState,
    webhook::{
        DeletedItemSummary, ItemUserDataWebhookKind, PlaybackWebhookKind, TaskWebhookKind,
        UserWebhookKind, WebhookEvent,
    },
};
use emby_db::models::{MediaItemRow, UserNotificationRow};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::routes::items::row_to_dto_with_server_id;
use crate::routes::library::emby_date;
use crate::webhooks::catalog::{DEFAULT_SERVER_NAME, NOTIFIER_KEY};
use crate::webhooks::payload::{
    NotificationPlaybackInfo, NotificationSessionInfo, NotificationUserDto, WebhookPayload,
    build_deleted_item_value, build_test_payload, item_dto_to_webhook_value,
    sanitize_item_for_webhook, sanitize_media_source_for_webhook, server_info,
};

const DELIVERY_LOG_CAPACITY: usize = 50;
const MAX_CONCURRENT_DELIVERIES: usize = 4;
const MAX_PER_ENDPOINT_QUEUE: usize = 256;
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(500), Duration::from_secs(2)];
const GROUP_ITEMS_DEBOUNCE: Duration = Duration::from_secs(5);
const AUTH_FAILURE_RATE_LIMIT: Duration = Duration::from_secs(30);
const MAX_AUTH_FAILURE_TRACKED_KEYS: usize = 1024;

const FORBIDDEN_CUSTOM_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "content-type",
    "connection",
    "keep-alive",
    "te",
    "trailer",
    "upgrade",
    "proxy-authorization",
];

#[derive(Debug, Clone)]
pub struct WebhookConfig {
    pub id: Uuid,
    pub friendly_name: String,
    pub enabled: bool,
    pub user_id: Option<Uuid>,
    pub user_ids: HashSet<Uuid>,
    pub device_ids: HashSet<String>,
    pub library_ids: HashSet<Uuid>,
    pub event_ids: HashSet<String>,
    pub is_self_notification: bool,
    pub group_items: bool,
    pub url: String,
    pub enable_multipart_form_data: bool,
    pub custom_headers: HashMap<String, String>,
}

fn event_filter_dimensions(event_id: &str) -> (bool, bool) {
    let lower = event_id.to_ascii_lowercase();
    let user_scoped =
        lower.starts_with("playback.") || lower.starts_with("item.") || lower.starts_with("user.");
    let device_scoped = lower.starts_with("playback.")
        || lower.starts_with("item.")
        || matches!(
            lower.as_str(),
            "user.authenticated" | "user.authenticationfailed"
        );
    (user_scoped, device_scoped)
}

impl WebhookConfig {
    pub fn from_row(row: &UserNotificationRow) -> Option<Self> {
        if !row.notifier_key.eq_ignore_ascii_case(NOTIFIER_KEY) {
            return None;
        }
        let options = row.options.as_object();
        let url = options
            .and_then(|map| map.get("Url").or_else(|| map.get("url")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())?
            .to_string();
        let enable_multipart_form_data = options
            .and_then(|map| {
                map.get("EnableMultipartFormData")
                    .or_else(|| map.get("enableMultipartFormData"))
            })
            .map(|value| match value {
                Value::Bool(b) => *b,
                Value::String(s) => !s.eq_ignore_ascii_case("false"),
                _ => true,
            })
            .unwrap_or(true);
        let custom_headers = row
            .custom_headers
            .as_object()
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        Some(Self {
            id: row.id,
            friendly_name: row.friendly_name.clone(),
            enabled: row.enabled,
            user_id: row.user_id,
            user_ids: row.user_ids.iter().copied().collect(),
            device_ids: row
                .device_ids
                .iter()
                .map(|d| d.trim().to_ascii_lowercase())
                .filter(|d| !d.is_empty())
                .collect(),
            library_ids: row.library_ids.iter().copied().collect(),
            event_ids: row
                .event_ids
                .iter()
                .map(|e| e.trim().to_ascii_lowercase())
                .filter(|e| !e.is_empty())
                .collect(),
            is_self_notification: row.is_self_notification,
            group_items: row.group_items,
            url,
            enable_multipart_form_data,
            custom_headers,
        })
    }

    pub fn matches_event(
        &self,
        event_id: &str,
        user_id: Option<Uuid>,
        library_id: Option<Uuid>,
        device_id: Option<&str>,
    ) -> bool {
        if !self.enabled {
            return false;
        }
        if !self.event_ids.contains(&event_id.to_ascii_lowercase()) {
            return false;
        }
        let (user_scoped, device_scoped) = event_filter_dimensions(event_id);
        if user_scoped || user_id.is_some() {
            if self.is_self_notification {
                if user_id.is_none() || self.user_id != user_id {
                    return false;
                }
            } else if !self.user_ids.is_empty()
                && !user_id.is_some_and(|ev_user_id| self.user_ids.contains(&ev_user_id))
            {
                return false;
            }
        }
        if let Some(ev_library_id) = library_id
            && !self.library_ids.is_empty()
            && !self.library_ids.contains(&ev_library_id)
        {
            return false;
        }
        let normalized_device = device_id
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(str::to_ascii_lowercase);
        let device_blocked = (device_scoped || normalized_device.is_some())
            && !self.device_ids.is_empty()
            && !normalized_device
                .as_deref()
                .is_some_and(|ev_device| self.device_ids.contains(ev_device));
        !device_blocked
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct WebhookDeliveryRecord {
    pub timestamp: DateTime<Utc>,
    pub endpoint_id: String,
    pub endpoint_name: String,
    pub target_host: String,
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    pub success: bool,
    pub latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct WebhookTestResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    pub latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

struct CachedWebhookHttpClient {
    proxy: Option<String>,
    client: reqwest::Client,
}

#[derive(Default)]
struct ConfigSnapshot {
    generation: u64,
    endpoints: HashMap<Uuid, WebhookConfig>,
}

pub struct WebhookService {
    configs: Arc<RwLock<ConfigSnapshot>>,
    deliveries: Arc<StdMutex<VecDeque<WebhookDeliveryRecord>>>,
    http_client: Arc<RwLock<Option<CachedWebhookHttpClient>>>,
    auth_fail_seen: Arc<StdMutex<HashMap<String, Instant>>>,
}

impl Default for WebhookService {
    fn default() -> Self {
        Self::new()
    }
}

impl WebhookService {
    pub fn new() -> Self {
        Self {
            configs: Arc::new(RwLock::new(ConfigSnapshot::default())),
            deliveries: Arc::new(StdMutex::new(VecDeque::with_capacity(
                DELIVERY_LOG_CAPACITY,
            ))),
            http_client: Arc::new(RwLock::new(None)),
            auth_fail_seen: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    pub async fn reload(&self, state: &AppState) -> AppResult<()> {
        let rows = emby_db::repo::notifications::list_enabled_webhooks(&state.db).await?;
        let mut endpoints = HashMap::new();
        let mut has_deleted = false;
        for row in &rows {
            if let Some(cfg) = WebhookConfig::from_row(row)
                && validate_webhook_url(&cfg.url).is_ok()
            {
                if cfg.event_ids.contains("library.deleted") {
                    has_deleted = true;
                }
                endpoints.insert(cfg.id, cfg);
            }
        }
        let count = endpoints.len();
        {
            let mut guard = self.configs.write().await;
            guard.generation = guard.generation.wrapping_add(1).max(1);
            guard.endpoints = endpoints;
        }
        state.set_deleted_webhook_subscribers(has_deleted);
        debug!(
            count,
            has_deleted, "Reloaded enabled webhook configurations"
        );
        Ok(())
    }

    async fn active_configs_with_gen(&self) -> (u64, Vec<WebhookConfig>) {
        let guard = self.configs.read().await;
        (
            guard.generation,
            guard.endpoints.values().cloned().collect(),
        )
    }

    async fn resolve_live_config(
        &self,
        endpoint_id: Uuid,
        expected_gen: u64,
    ) -> Option<WebhookConfig> {
        let guard = self.configs.read().await;
        if guard.generation != expected_gen {
            return None;
        }
        guard.endpoints.get(&endpoint_id).cloned()
    }

    pub fn deliveries(&self) -> Vec<WebhookDeliveryRecord> {
        let guard = self
            .deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.iter().cloned().collect()
    }

    pub fn clear_deliveries(&self) {
        let mut guard = self
            .deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clear();
    }

    fn record_delivery(&self, record: WebhookDeliveryRecord) {
        let mut guard = self
            .deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.len() >= DELIVERY_LOG_CAPACITY {
            guard.pop_back();
        }
        guard.push_front(record);
    }

    async fn http_client(&self, state: &AppState) -> AppResult<reqwest::Client> {
        let proxy = state
            .runtime_config
            .read()
            .await
            .http_proxy
            .clone()
            .filter(|p| !p.trim().is_empty());
        {
            let cached = self.http_client.read().await;
            if let Some(entry) = cached.as_ref().filter(|entry| entry.proxy == proxy) {
                return Ok(entry.client.clone());
            }
        }
        let mut cached = self.http_client.write().await;
        if let Some(entry) = cached.as_ref().filter(|entry| entry.proxy == proxy) {
            return Ok(entry.client.clone());
        }
        let mut builder = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none());
        if let Some(proxy_url) = proxy.as_deref() {
            let proxy_cfg = reqwest::Proxy::all(proxy_url).map_err(|error| {
                AppError::ValidationError(format!("Invalid proxy URL: {error}"))
            })?;
            builder = builder.proxy(proxy_cfg);
        }
        let client = builder.build().map_err(|error| {
            AppError::InternalError(format!("Failed to build webhook HTTP client: {error}"))
        })?;
        *cached = Some(CachedWebhookHttpClient {
            proxy,
            client: client.clone(),
        });
        Ok(client)
    }

    /// Synchronously delivers a single `system.webhooktest` notification
    /// (without retries) and records the outcome in the delivery ring log.
    pub async fn send_test(&self, state: &AppState, config: &WebhookConfig) -> WebhookTestResult {
        if let Err(err) = validate_webhook_url(&config.url) {
            return WebhookTestResult {
                ok: false,
                status_code: None,
                latency_ms: 0,
                error: Some(err),
            };
        }
        if let Err(err) = validate_custom_headers(&config.custom_headers) {
            return WebhookTestResult {
                ok: false,
                status_code: None,
                latency_ms: 0,
                error: Some(err),
            };
        }

        let client = match self.http_client(state).await {
            Ok(client) => client,
            Err(err) => {
                return WebhookTestResult {
                    ok: false,
                    status_code: None,
                    latency_ms: 0,
                    error: Some(err.to_string()),
                };
            }
        };

        let server_name = current_server_name(state).await;
        let payload = build_test_payload(&server_name, &state.config.server_id);
        let record = deliver_once(&client, config, &payload, false).await;
        let result = WebhookTestResult {
            ok: record.success,
            status_code: record.status_code,
            latency_ms: record.latency_ms,
            error: record.error.clone(),
        };
        self.record_delivery(record);
        result
    }

    fn should_rate_limit_auth_failure(&self, user_name: &str, remote_ip: Option<&str>) -> bool {
        let key = format!(
            "{}|{}",
            user_name.trim().to_ascii_lowercase(),
            remote_ip.unwrap_or("-")
        );
        let now = Instant::now();
        let mut seen = self
            .auth_fail_seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(prev) = seen.get(&key)
            && now.duration_since(*prev) < AUTH_FAILURE_RATE_LIMIT
        {
            return true;
        }
        if seen.len() >= MAX_AUTH_FAILURE_TRACKED_KEYS {
            seen.retain(|_, ts| now.duration_since(*ts) < AUTH_FAILURE_RATE_LIMIT);
        }
        seen.insert(key, now);
        false
    }

    /// Starts the single background dispatcher consuming `WebhookEvent`s with:
    /// - 5s sliding debounce for `GroupItems` (`library.new` series episodes)
    /// - per-endpoint FIFO queue (preserves playback event order)
    /// - bounded global HTTP concurrency (`MAX_CONCURRENT_DELIVERIES`)
    pub fn spawn_dispatcher(
        self: Arc<Self>,
        state: AppState,
        mut rx: mpsc::Receiver<WebhookEvent>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            if let Err(error) = self.reload(&state).await {
                warn!(%error, "Failed to load initial webhook configurations");
            }

            let mut pending_groups: HashMap<(Uuid, Uuid, Uuid), PendingSeriesGroup> =
                HashMap::new();
            let mut per_endpoint_queues: HashMap<Uuid, VecDeque<DeliveryBatch>> = HashMap::new();
            let mut inflight_endpoints: HashSet<Uuid> = HashSet::new();
            let mut inflight_tasks: HashMap<tokio::task::Id, Uuid> = HashMap::new();
            let mut inflight: JoinSet<(Uuid, WebhookDeliveryRecord)> = JoinSet::new();

            loop {
                let next_deadline = pending_groups.values().map(|group| group.flush_at).min();

                tokio::select! {
                    _ = wait_for_shutdown(&mut shutdown_rx) => {
                        // Drain already-queued events quickly without blocking shutdown.
                        while let Ok(ev) = rx.try_recv() {
                            self.handle_event(&state, ev, &mut pending_groups, &mut per_endpoint_queues).await;
                        }
                        if !pending_groups.is_empty() {
                            let all_keys: Vec<_> = pending_groups.keys().copied().collect();
                            for key in all_keys {
                                if let Some(group) = pending_groups.remove(&key) {
                                    self.flush_series_group(&state, group, &mut per_endpoint_queues).await;
                                }
                            }
                        }
                        let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                        self.pump_deliveries(&state, &mut per_endpoint_queues, &mut inflight_endpoints, &mut inflight_tasks, &mut inflight).await;
                        while !inflight.is_empty() {
                            match tokio::time::timeout_at(drain_deadline, inflight.join_next_with_id()).await {
                                Ok(Some(Ok((task_id, (endpoint_id, record))))) => {
                                    inflight_tasks.remove(&task_id);
                                    inflight_endpoints.remove(&endpoint_id);
                                    self.record_delivery(record);
                                    self.pump_deliveries(&state, &mut per_endpoint_queues, &mut inflight_endpoints, &mut inflight_tasks, &mut inflight).await;
                                }
                                Ok(Some(Err(error))) => {
                                    if let Some(endpoint_id) = inflight_tasks.remove(&error.id()) {
                                        inflight_endpoints.remove(&endpoint_id);
                                    }
                                    warn!(%error, "Webhook delivery task failed during shutdown drain");
                                    self.pump_deliveries(&state, &mut per_endpoint_queues, &mut inflight_endpoints, &mut inflight_tasks, &mut inflight).await;
                                }
                                Ok(None) | Err(_) => break,
                            }
                        }
                        break;
                    }
                    maybe_event = rx.recv() => {
                        let Some(event) = maybe_event else {
                            break;
                        };
                        self.handle_event(&state, event, &mut pending_groups, &mut per_endpoint_queues).await;
                        self.pump_deliveries(&state, &mut per_endpoint_queues, &mut inflight_endpoints, &mut inflight_tasks, &mut inflight).await;
                    }
                    _ = async {
                        if let Some(deadline) = next_deadline {
                            tokio::time::sleep_until(deadline).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    }, if next_deadline.is_some() => {
                        let now = tokio::time::Instant::now();
                        let due_keys: Vec<_> = pending_groups
                            .iter()
                            .filter(|(_, group)| group.flush_at <= now)
                            .map(|(key, _)| *key)
                            .collect();
                        for key in due_keys {
                            if let Some(group) = pending_groups.remove(&key) {
                                self.flush_series_group(&state, group, &mut per_endpoint_queues).await;
                            }
                        }
                        self.pump_deliveries(&state, &mut per_endpoint_queues, &mut inflight_endpoints, &mut inflight_tasks, &mut inflight).await;
                    }
                    Some(joined) = inflight.join_next_with_id(), if !inflight.is_empty() => {
                        match joined {
                            Ok((task_id, (endpoint_id, record))) => {
                                inflight_tasks.remove(&task_id);
                                inflight_endpoints.remove(&endpoint_id);
                                self.record_delivery(record);
                            }
                            Err(error) => {
                                if let Some(endpoint_id) = inflight_tasks.remove(&error.id()) {
                                    inflight_endpoints.remove(&endpoint_id);
                                }
                                warn!(%error, "Webhook delivery worker task failed");
                            }
                        }
                        self.pump_deliveries(&state, &mut per_endpoint_queues, &mut inflight_endpoints, &mut inflight_tasks, &mut inflight).await;
                    }
                }
            }
            info!("Webhook dispatcher stopped");
        })
    }

    async fn pump_deliveries(
        &self,
        state: &AppState,
        per_endpoint_queues: &mut HashMap<Uuid, VecDeque<DeliveryBatch>>,
        inflight_endpoints: &mut HashSet<Uuid>,
        inflight_tasks: &mut HashMap<tokio::task::Id, Uuid>,
        inflight: &mut JoinSet<(Uuid, WebhookDeliveryRecord)>,
    ) {
        while inflight.len() < MAX_CONCURRENT_DELIVERIES {
            let next_endpoint = per_endpoint_queues
                .iter()
                .find(|(endpoint_id, queue)| {
                    !queue.is_empty() && !inflight_endpoints.contains(endpoint_id)
                })
                .map(|(endpoint_id, _)| *endpoint_id);
            let Some(endpoint_id) = next_endpoint else {
                break;
            };
            let popped = pop_next_payload(per_endpoint_queues, endpoint_id);
            let Some((config_gen, payload)) = popped else {
                continue;
            };
            // Drop stale deliveries if the endpoint was disabled, deleted, or modified.
            let Some(config) = self.resolve_live_config(endpoint_id, config_gen).await else {
                discard_stale_batches(per_endpoint_queues, endpoint_id, config_gen);
                debug!(%endpoint_id, config_gen, "Discarding stale queued webhook delivery after config reload");
                continue;
            };

            let client = match self.http_client(state).await {
                Ok(client) => client,
                Err(error) => {
                    warn!(endpoint = %config.friendly_name, %error, "Skipping webhook delivery: HTTP client unavailable");
                    self.record_delivery(WebhookDeliveryRecord {
                        timestamp: Utc::now(),
                        endpoint_id: config.id.to_string(),
                        endpoint_name: config.friendly_name,
                        target_host: redact_webhook_url(&config.url),
                        event: payload.event,
                        status_code: None,
                        success: false,
                        latency_ms: 0,
                        error: Some(error.to_string()),
                    });
                    continue;
                }
            };
            inflight_endpoints.insert(endpoint_id);
            let handle = inflight.spawn(async move {
                let record = deliver_once(&client, &config, &payload, true).await;
                (endpoint_id, record)
            });
            inflight_tasks.insert(handle.id(), endpoint_id);
        }
    }

    async fn handle_event(
        &self,
        state: &AppState,
        event: WebhookEvent,
        pending_groups: &mut HashMap<(Uuid, Uuid, Uuid), PendingSeriesGroup>,
        per_endpoint_queues: &mut HashMap<Uuid, VecDeque<DeliveryBatch>>,
    ) {
        let (config_gen, configs) = self.active_configs_with_gen().await;
        if configs.is_empty() {
            return;
        }
        let server_name = current_server_name(state).await;
        let server_id = &state.config.server_id;

        match event {
            WebhookEvent::LibraryNew {
                library_id,
                item_ids,
            } => {
                let matching: Vec<WebhookConfig> = configs
                    .into_iter()
                    .filter(|c| c.matches_event("library.new", None, Some(library_id), None))
                    .collect();
                if matching.is_empty() || item_ids.is_empty() {
                    return;
                }
                let rows = match emby_db::repo::items::get_by_ids(&state.db, &item_ids).await {
                    Ok(rows) => rows,
                    Err(error) => {
                        warn!(%error, "Failed to load items for library.new webhook");
                        return;
                    }
                };
                let mut per_endpoint_direct: HashMap<Uuid, VecDeque<WebhookPayload>> =
                    HashMap::new();
                for row in rows {
                    if !matches!(row.r#type.as_str(), "Movie" | "Episode") {
                        continue;
                    }
                    let direct_payload =
                        build_library_new_item_payload(&row, &server_name, server_id);
                    for cfg in &matching {
                        if cfg.group_items
                            && row.r#type == "Episode"
                            && let Some(series_id) = row.series_id
                        {
                            let key = (cfg.id, library_id, series_id);
                            let flush_at = tokio::time::Instant::now() + GROUP_ITEMS_DEBOUNCE;
                            let entry =
                                pending_groups
                                    .entry(key)
                                    .or_insert_with(|| PendingSeriesGroup {
                                        endpoint_id: cfg.id,
                                        config_gen,
                                        series_id,
                                        item_ids: Vec::new(),
                                        seen: HashSet::new(),
                                        flush_at,
                                    });
                            if entry.config_gen != config_gen {
                                entry.config_gen = config_gen;
                            }
                            if entry.seen.insert(row.id) {
                                entry.item_ids.push(row.id);
                            }
                            entry.flush_at = flush_at;
                        } else {
                            per_endpoint_direct
                                .entry(cfg.id)
                                .or_default()
                                .push_back(direct_payload.clone());
                        }
                    }
                }
                for (endpoint_id, payloads) in per_endpoint_direct {
                    enqueue_batch(per_endpoint_queues, endpoint_id, config_gen, payloads);
                }
            }
            WebhookEvent::LibraryDeleted { library_id, items } => {
                let matching: Vec<WebhookConfig> = configs
                    .into_iter()
                    .filter(|c| c.matches_event("library.deleted", None, Some(library_id), None))
                    .collect();
                if matching.is_empty() || items.is_empty() {
                    return;
                }
                let payloads: VecDeque<WebhookPayload> = items
                    .iter()
                    .map(|summary| build_library_deleted_payload(summary, &server_name, server_id))
                    .collect();
                for cfg in &matching {
                    enqueue_batch(per_endpoint_queues, cfg.id, config_gen, payloads.clone());
                }
            }
            WebhookEvent::Playback {
                kind,
                user_id,
                item_id,
                library_id,
                session_id,
                device_id,
                position_ticks,
                played_to_completion,
                play_session_id,
                media_source_id,
            } => {
                let event_id = kind.event_id();
                let row = match emby_db::repo::items::get_by_id(&state.db, item_id).await {
                    Ok(Some(row)) => row,
                    Ok(None) => return,
                    Err(error) => {
                        warn!(%error, %item_id, "Failed to load item for playback webhook");
                        return;
                    }
                };
                let effective_library_id = library_id.unwrap_or(row.library_id);
                let matching: Vec<WebhookConfig> = configs
                    .into_iter()
                    .filter(|c| {
                        c.matches_event(
                            event_id,
                            user_id,
                            Some(effective_library_id),
                            Some(&device_id),
                        )
                    })
                    .collect();
                if matching.is_empty() {
                    return;
                }
                let user_dto = load_user_dto(&state.db, user_id).await;
                let session_dto = load_session_dto(&state.db, &session_id).await;
                let payload = build_playback_payload(
                    kind,
                    &row,
                    user_dto,
                    session_dto,
                    position_ticks,
                    played_to_completion,
                    play_session_id,
                    media_source_id.as_deref(),
                    &server_name,
                    server_id,
                );
                for cfg in matching {
                    enqueue_single(per_endpoint_queues, cfg.id, config_gen, payload.clone());
                }
            }
            WebhookEvent::ItemUserData {
                kind,
                user_id,
                item_id,
                library_id,
                device_id,
                is_favorite,
            } => {
                let event_id = kind.event_id();
                let row = match emby_db::repo::items::get_by_id(&state.db, item_id).await {
                    Ok(Some(row)) => row,
                    Ok(None) => return,
                    Err(error) => {
                        warn!(%error, %item_id, "Failed to load item for user-data webhook");
                        return;
                    }
                };
                let effective_library_id = library_id.unwrap_or(row.library_id);
                let matching: Vec<WebhookConfig> = configs
                    .into_iter()
                    .filter(|c| {
                        c.matches_event(
                            event_id,
                            Some(user_id),
                            Some(effective_library_id),
                            Some(&device_id),
                        )
                    })
                    .collect();
                if matching.is_empty() {
                    return;
                }
                let user_dto = load_user_dto(&state.db, Some(user_id)).await;
                let payload = build_user_data_payload(
                    kind,
                    &row,
                    user_dto,
                    is_favorite,
                    &server_name,
                    server_id,
                );
                for cfg in matching {
                    enqueue_single(per_endpoint_queues, cfg.id, config_gen, payload.clone());
                }
            }
            WebhookEvent::User {
                kind,
                user_id,
                user_name,
                device_name,
                client_name,
                device_id,
                remote_end_point,
            } => {
                if kind == UserWebhookKind::AuthenticationFailed
                    && self.should_rate_limit_auth_failure(&user_name, remote_end_point.as_deref())
                {
                    debug!(user = %user_name, "Rate-limited repeated authentication failure webhook");
                    return;
                }
                let event_id = kind.event_id();
                let matching: Vec<WebhookConfig> = configs
                    .into_iter()
                    .filter(|c| c.matches_event(event_id, user_id, None, device_id.as_deref()))
                    .collect();
                if matching.is_empty() {
                    return;
                }
                let payload = build_user_event_payload(
                    kind,
                    user_id,
                    &user_name,
                    device_name,
                    client_name,
                    device_id,
                    remote_end_point,
                    &server_name,
                    server_id,
                );
                for cfg in matching {
                    enqueue_single(per_endpoint_queues, cfg.id, config_gen, payload.clone());
                }
            }
            WebhookEvent::ScheduledTask {
                kind,
                task_id: _,
                task_name,
                task_key,
                error_message,
            } => {
                let event_id = kind.event_id();
                let matching: Vec<WebhookConfig> = configs
                    .into_iter()
                    .filter(|c| c.matches_event(event_id, None, None, None))
                    .collect();
                if matching.is_empty() {
                    return;
                }
                let (title, severity) = match kind {
                    TaskWebhookKind::Completed => (format!("{task_name} completed"), "Info"),
                    TaskWebhookKind::Failed => (format!("{task_name} failed"), "Error"),
                    TaskWebhookKind::Cancelled => (format!("{task_name} cancelled"), "Warning"),
                };
                let payload = WebhookPayload {
                    title,
                    description: error_message.or_else(|| Some(format!("Task key: {task_key}"))),
                    url: None,
                    date: emby_date(Utc::now()),
                    event: event_id.to_string(),
                    severity: severity.to_string(),
                    server: server_info(&server_name, server_id),
                    user: None,
                    item: None,
                    session: None,
                    playback_info: None,
                };
                for cfg in matching {
                    enqueue_single(per_endpoint_queues, cfg.id, config_gen, payload.clone());
                }
            }
            WebhookEvent::AdminNotification {
                name,
                description,
                image_url: _,
                url,
                level,
            } => {
                let matching: Vec<WebhookConfig> = configs
                    .into_iter()
                    .filter(|c| c.matches_event("notifications.admin", None, None, None))
                    .collect();
                if matching.is_empty() {
                    return;
                }
                let severity = match level.trim().to_ascii_lowercase().as_str() {
                    "error" => "Error",
                    "warning" | "warn" => "Warning",
                    _ => "Info",
                };
                let payload = WebhookPayload {
                    title: name,
                    description: (!description.trim().is_empty()).then_some(description),
                    url: url.filter(|u| !u.trim().is_empty()),
                    date: emby_date(Utc::now()),
                    event: "notifications.admin".to_string(),
                    severity: severity.to_string(),
                    server: server_info(&server_name, server_id),
                    user: None,
                    item: None,
                    session: None,
                    playback_info: None,
                };
                for cfg in matching {
                    enqueue_single(per_endpoint_queues, cfg.id, config_gen, payload.clone());
                }
            }
            WebhookEvent::SystemStartup => {
                let matching: Vec<WebhookConfig> = configs
                    .into_iter()
                    .filter(|c| c.matches_event("system.serverstartup", None, None, None))
                    .collect();
                if matching.is_empty() {
                    return;
                }
                let payload = WebhookPayload {
                    title: format!("{server_name} started"),
                    description: Some(format!("{server_name} is now running.")),
                    url: None,
                    date: emby_date(Utc::now()),
                    event: "system.serverstartup".to_string(),
                    severity: "Info".to_string(),
                    server: server_info(&server_name, server_id),
                    user: None,
                    item: None,
                    session: None,
                    playback_info: None,
                };
                for cfg in matching {
                    enqueue_single(per_endpoint_queues, cfg.id, config_gen, payload.clone());
                }
            }
        }
    }

    async fn flush_series_group(
        &self,
        state: &AppState,
        group: PendingSeriesGroup,
        per_endpoint_queues: &mut HashMap<Uuid, VecDeque<DeliveryBatch>>,
    ) {
        if group.item_ids.is_empty() {
            return;
        }
        // Re-verify the endpoint is still enabled and unchanged before emitting.
        if self
            .resolve_live_config(group.endpoint_id, group.config_gen)
            .await
            .is_none()
        {
            debug!(
                endpoint_id = %group.endpoint_id,
                config_gen = group.config_gen,
                "Discarding stale grouped library.new batch after config reload"
            );
            return;
        }
        let server_name = current_server_name(state).await;
        let server_id = &state.config.server_id;

        if group.item_ids.len() == 1 {
            if let Ok(Some(row)) =
                emby_db::repo::items::get_by_id(&state.db, group.item_ids[0]).await
            {
                let payload = build_library_new_item_payload(&row, &server_name, server_id);
                enqueue_single(
                    per_endpoint_queues,
                    group.endpoint_id,
                    group.config_gen,
                    payload,
                );
            }
            return;
        }

        let count = group.item_ids.len();
        let series_row = emby_db::repo::items::get_by_id(&state.db, group.series_id)
            .await
            .ok()
            .flatten();
        if let Some(series) = series_row {
            let mut dto = row_to_dto_with_server_id(series.clone(), Some(server_id));
            sanitize_item_for_webhook(&mut dto, series.path.as_deref());
            let title = format!(
                "{} added {} new episodes on {}",
                series.name, count, server_name
            );
            let payload = WebhookPayload {
                title,
                description: series.overview.clone(),
                url: None,
                date: emby_date(Utc::now()),
                event: "library.new".to_string(),
                severity: "Info".to_string(),
                server: server_info(&server_name, server_id),
                user: None,
                item: Some(item_dto_to_webhook_value(&dto)),
                session: None,
                playback_info: None,
            };
            enqueue_single(
                per_endpoint_queues,
                group.endpoint_id,
                group.config_gen,
                payload,
            );
        } else if let Ok(Some(first)) =
            emby_db::repo::items::get_by_id(&state.db, group.item_ids[0]).await
        {
            let payload = build_library_new_item_payload(&first, &server_name, server_id);
            enqueue_single(
                per_endpoint_queues,
                group.endpoint_id,
                group.config_gen,
                payload,
            );
        }
    }
}

struct PendingSeriesGroup {
    endpoint_id: Uuid,
    config_gen: u64,
    series_id: Uuid,
    item_ids: Vec<Uuid>,
    seen: HashSet<Uuid>,
    flush_at: tokio::time::Instant,
}

struct DeliveryBatch {
    config_gen: u64,
    payloads: VecDeque<WebhookPayload>,
}

fn enqueue_single(
    queues: &mut HashMap<Uuid, VecDeque<DeliveryBatch>>,
    endpoint_id: Uuid,
    config_gen: u64,
    payload: WebhookPayload,
) {
    let mut batch = VecDeque::with_capacity(1);
    batch.push_back(payload);
    enqueue_batch(queues, endpoint_id, config_gen, batch);
}

fn enqueue_batch(
    queues: &mut HashMap<Uuid, VecDeque<DeliveryBatch>>,
    endpoint_id: Uuid,
    config_gen: u64,
    payloads: VecDeque<WebhookPayload>,
) {
    if payloads.is_empty() {
        return;
    }
    let queue = queues.entry(endpoint_id).or_default();
    if queue.len() >= MAX_PER_ENDPOINT_QUEUE {
        warn!(
            %endpoint_id,
            batch_len = payloads.len(),
            "Per-endpoint webhook batch queue full; dropping oldest batch"
        );
        queue.pop_front();
    }
    queue.push_back(DeliveryBatch {
        config_gen,
        payloads,
    });
}

fn pop_next_payload(
    queues: &mut HashMap<Uuid, VecDeque<DeliveryBatch>>,
    endpoint_id: Uuid,
) -> Option<(u64, WebhookPayload)> {
    let queue = queues.get_mut(&endpoint_id)?;
    while let Some(front) = queue.front_mut() {
        if let Some(payload) = front.payloads.pop_front() {
            let config_gen = front.config_gen;
            if front.payloads.is_empty() {
                queue.pop_front();
            }
            if queue.is_empty() {
                queues.remove(&endpoint_id);
            }
            return Some((config_gen, payload));
        }
        queue.pop_front();
    }
    queues.remove(&endpoint_id);
    None
}

fn discard_stale_batches(
    queues: &mut HashMap<Uuid, VecDeque<DeliveryBatch>>,
    endpoint_id: Uuid,
    stale_gen: u64,
) {
    if let Some(queue) = queues.get_mut(&endpoint_id) {
        queue.retain(|batch| batch.config_gen != stale_gen);
        if queue.is_empty() {
            queues.remove(&endpoint_id);
        }
    }
}

async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    while !*shutdown_rx.borrow() {
        if shutdown_rx.changed().await.is_err() {
            break;
        }
    }
}

async fn current_server_name(state: &AppState) -> String {
    state
        .runtime_config
        .read()
        .await
        .server_name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_SERVER_NAME.to_string())
}

async fn load_user_dto(
    pool: &emby_db::PgPool,
    user_id: Option<Uuid>,
) -> Option<NotificationUserDto> {
    let uid = user_id?;
    let row = emby_db::repo::users::get_by_id(pool, uid).await.ok()??;
    Some(NotificationUserDto {
        name: row.name,
        id: row.id.simple().to_string(),
    })
}

async fn load_session_dto(
    pool: &emby_db::PgPool,
    session_id: &str,
) -> Option<NotificationSessionInfo> {
    let row = emby_db::repo::sessions::get_by_id(pool, session_id)
        .await
        .ok()??;
    Some(NotificationSessionInfo {
        remote_end_point: row.remote_end_point.filter(|v| !v.is_empty()),
        client: row.client_name.filter(|v| !v.is_empty()),
        device_name: row.device_name.filter(|v| !v.is_empty()),
        device_id: (!row.device_id.is_empty()).then_some(row.device_id),
        application_version: row.app_version.filter(|v| !v.is_empty()),
        id: Some(row.id),
    })
}

fn format_item_display_title(row: &MediaItemRow) -> String {
    if row.r#type == "Episode" {
        let series_name = row
            .extra_data
            .get("SeriesName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let (Some(series), Some(season), Some(ep)) =
            (series_name, row.parent_index_number, row.index_number)
        {
            return format!("{series} S{season:02}E{ep:02} - {}", row.name);
        }
        if let Some(series) = series_name {
            return format!("{series} - {}", row.name);
        }
    }
    row.name.clone()
}

fn build_library_new_item_payload(
    row: &MediaItemRow,
    server_name: &str,
    server_id: &str,
) -> WebhookPayload {
    let mut dto = row_to_dto_with_server_id(row.clone(), Some(server_id));
    sanitize_item_for_webhook(&mut dto, row.path.as_deref());
    let display = format_item_display_title(row);
    WebhookPayload {
        title: format!("New media added: {display} on {server_name}"),
        description: row.overview.clone(),
        url: None,
        date: emby_date(Utc::now()),
        event: "library.new".to_string(),
        severity: "Info".to_string(),
        server: server_info(server_name, server_id),
        user: None,
        item: Some(item_dto_to_webhook_value(&dto)),
        session: None,
        playback_info: None,
    }
}

fn build_library_deleted_payload(
    summary: &DeletedItemSummary,
    server_name: &str,
    server_id: &str,
) -> WebhookPayload {
    let display = if let (Some(series), Some(s), Some(e)) = (
        summary.series_name.as_deref(),
        summary.parent_index_number,
        summary.index_number,
    ) {
        format!("{series} S{s:02}E{e:02} - {}", summary.name)
    } else {
        summary.name.clone()
    };
    WebhookPayload {
        title: format!("Media deleted: {display} on {server_name}"),
        description: None,
        url: None,
        date: emby_date(Utc::now()),
        event: "library.deleted".to_string(),
        severity: "Info".to_string(),
        server: server_info(server_name, server_id),
        user: None,
        item: Some(build_deleted_item_value(summary, server_id)),
        session: None,
        playback_info: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_playback_payload(
    kind: PlaybackWebhookKind,
    row: &MediaItemRow,
    user: Option<NotificationUserDto>,
    session: Option<NotificationSessionInfo>,
    position_ticks: Option<i64>,
    played_to_completion: bool,
    play_session_id: Option<String>,
    media_source_id: Option<&str>,
    server_name: &str,
    server_id: &str,
) -> WebhookPayload {
    let mut dto = row_to_dto_with_server_id(row.clone(), Some(server_id));
    sanitize_item_for_webhook(&mut dto, row.path.as_deref());

    let media_source = {
        let sources = &dto.media_sources;
        let matched = media_source_id
            .filter(|id| !id.trim().is_empty())
            .and_then(|req| {
                sources
                    .iter()
                    .find(|s| s.id.as_deref() == Some(req))
                    .cloned()
            })
            .or_else(|| sources.first().cloned());
        matched.map(|mut ms| {
            sanitize_media_source_for_webhook(&mut ms, row.path.as_deref());
            ms
        })
    };

    let user_name = user
        .as_ref()
        .map(|u| u.name.as_str())
        .unwrap_or("Unknown user");
    let device = session
        .as_ref()
        .and_then(|s| s.device_name.as_deref().or(s.client.as_deref()))
        .unwrap_or("unknown device");
    let item_title = format_item_display_title(row);
    let action = match kind {
        PlaybackWebhookKind::Start => "started playing",
        PlaybackWebhookKind::Pause => "paused",
        PlaybackWebhookKind::Unpause => "resumed",
        PlaybackWebhookKind::Stop => "stopped playing",
    };

    WebhookPayload {
        title: format!("{user_name} {action} {item_title} on {device}"),
        description: row.overview.clone(),
        url: None,
        date: emby_date(Utc::now()),
        event: kind.event_id().to_string(),
        severity: "Info".to_string(),
        server: server_info(server_name, server_id),
        user,
        item: Some(item_dto_to_webhook_value(&dto)),
        session,
        playback_info: Some(NotificationPlaybackInfo {
            played_to_completion,
            position_ticks,
            playlist_index: Some(0),
            playlist_length: Some(1),
            playlist_item_id: None,
            next_media_type: None,
            play_session_id: play_session_id.filter(|v| !v.trim().is_empty()),
            media_source,
        }),
    }
}

fn build_user_data_payload(
    kind: ItemUserDataWebhookKind,
    row: &MediaItemRow,
    user: Option<NotificationUserDto>,
    is_favorite: Option<bool>,
    server_name: &str,
    server_id: &str,
) -> WebhookPayload {
    let mut dto = row_to_dto_with_server_id(row.clone(), Some(server_id));
    sanitize_item_for_webhook(&mut dto, row.path.as_deref());
    let user_name = user
        .as_ref()
        .map(|u| u.name.as_str())
        .unwrap_or("Unknown user");
    let item_title = format_item_display_title(row);
    let title = match kind {
        ItemUserDataWebhookKind::MarkPlayed => {
            format!("{user_name} marked {item_title} played on {server_name}")
        }
        ItemUserDataWebhookKind::MarkUnplayed => {
            format!("{user_name} marked {item_title} unplayed on {server_name}")
        }
        ItemUserDataWebhookKind::Rate => {
            if is_favorite == Some(false) {
                format!("{user_name} removed {item_title} from favorites on {server_name}")
            } else {
                format!("{user_name} added {item_title} to favorites on {server_name}")
            }
        }
    };

    WebhookPayload {
        title,
        description: row.overview.clone(),
        url: None,
        date: emby_date(Utc::now()),
        event: kind.event_id().to_string(),
        severity: "Info".to_string(),
        server: server_info(server_name, server_id),
        user,
        item: Some(item_dto_to_webhook_value(&dto)),
        session: None,
        playback_info: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_user_event_payload(
    kind: UserWebhookKind,
    user_id: Option<Uuid>,
    user_name: &str,
    device_name: Option<String>,
    client_name: Option<String>,
    device_id: Option<String>,
    remote_end_point: Option<String>,
    server_name: &str,
    server_id: &str,
) -> WebhookPayload {
    let (title, severity) = match kind {
        UserWebhookKind::Authenticated => (
            format!("{user_name} authenticated on {server_name}"),
            "Info",
        ),
        UserWebhookKind::AuthenticationFailed => (
            format!("Authentication failed for {user_name} on {server_name}"),
            "Warning",
        ),
        UserWebhookKind::Created => (format!("User {user_name} created on {server_name}"), "Info"),
        UserWebhookKind::Deleted => (format!("User {user_name} deleted on {server_name}"), "Info"),
        UserWebhookKind::PasswordChanged => (
            format!("Password changed for {user_name} on {server_name}"),
            "Info",
        ),
        UserWebhookKind::PolicyUpdated => (
            format!("Policy updated for {user_name} on {server_name}"),
            "Info",
        ),
    };

    let session = if device_name.is_some()
        || client_name.is_some()
        || device_id.is_some()
        || remote_end_point.is_some()
    {
        Some(NotificationSessionInfo {
            remote_end_point,
            client: client_name,
            device_name,
            device_id,
            application_version: None,
            id: None,
        })
    } else {
        None
    };

    WebhookPayload {
        title,
        description: None,
        url: None,
        date: emby_date(Utc::now()),
        event: kind.event_id().to_string(),
        severity: severity.to_string(),
        server: server_info(server_name, server_id),
        user: user_id.map(|id| NotificationUserDto {
            name: user_name.to_string(),
            id: id.simple().to_string(),
        }),
        item: None,
        session,
        playback_info: None,
    }
}

async fn deliver_once(
    client: &reqwest::Client,
    config: &WebhookConfig,
    payload: &WebhookPayload,
    allow_retries: bool,
) -> WebhookDeliveryRecord {
    let target_host = redact_webhook_url(&config.url);
    let started = Instant::now();

    if let Err(err) = validate_webhook_url(&config.url) {
        return WebhookDeliveryRecord {
            timestamp: Utc::now(),
            endpoint_id: config.id.to_string(),
            endpoint_name: config.friendly_name.clone(),
            target_host,
            event: payload.event.clone(),
            status_code: None,
            success: false,
            latency_ms: 0,
            error: Some(err),
        };
    }

    let custom_headers = match build_header_map(&config.custom_headers) {
        Ok(headers) => headers,
        Err(err) => {
            return WebhookDeliveryRecord {
                timestamp: Utc::now(),
                endpoint_id: config.id.to_string(),
                endpoint_name: config.friendly_name.clone(),
                target_host,
                event: payload.event.clone(),
                status_code: None,
                success: false,
                latency_ms: 0,
                error: Some(err),
            };
        }
    };

    let json_body = match serde_json::to_string(payload) {
        Ok(body) => body,
        Err(error) => {
            return WebhookDeliveryRecord {
                timestamp: Utc::now(),
                endpoint_id: config.id.to_string(),
                endpoint_name: config.friendly_name.clone(),
                target_host,
                event: payload.event.clone(),
                status_code: None,
                success: false,
                latency_ms: 0,
                error: Some(format!("Serialization error: {error}")),
            };
        }
    };

    let max_attempts = if allow_retries {
        1 + RETRY_DELAYS.len()
    } else {
        1
    };
    let mut last_status: Option<u16> = None;
    let mut last_error: Option<String> = None;

    for attempt in 0..max_attempts {
        if attempt > 0 {
            tokio::time::sleep(RETRY_DELAYS[attempt - 1]).await;
        }
        let mut req = client.post(&config.url).headers(custom_headers.clone());
        if config.enable_multipart_form_data {
            let part = match reqwest::multipart::Part::text(json_body.clone())
                .mime_str("application/json; charset=utf-8")
            {
                Ok(part) => part,
                Err(error) => {
                    last_error = Some(format!("Multipart build error: {error}"));
                    break;
                }
            };
            req = req.multipart(reqwest::multipart::Form::new().part("data", part));
        } else {
            req = req
                .header(
                    reqwest::header::CONTENT_TYPE,
                    "application/json; charset=utf-8",
                )
                .body(json_body.clone());
        }

        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                last_status = Some(status.as_u16());
                if status.is_success() {
                    let latency_ms = started.elapsed().as_millis() as u64;
                    debug!(
                        endpoint = %config.friendly_name,
                        target = %target_host,
                        event = %payload.event,
                        status = status.as_u16(),
                        latency_ms,
                        "Webhook delivered"
                    );
                    return WebhookDeliveryRecord {
                        timestamp: Utc::now(),
                        endpoint_id: config.id.to_string(),
                        endpoint_name: config.friendly_name.clone(),
                        target_host,
                        event: payload.event.clone(),
                        status_code: Some(status.as_u16()),
                        success: true,
                        latency_ms,
                        error: None,
                    };
                }
                let retryable =
                    status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error();
                last_error = Some(format!("HTTP {}", status.as_u16()));
                if !retryable {
                    break;
                }
            }
            Err(error) => {
                last_status = None;
                last_error = Some(error.without_url().to_string());
            }
        }
    }

    let latency_ms = started.elapsed().as_millis() as u64;
    warn!(
        endpoint = %config.friendly_name,
        target = %target_host,
        event = %payload.event,
        status = ?last_status,
        error = ?last_error,
        latency_ms,
        "Webhook delivery failed"
    );
    WebhookDeliveryRecord {
        timestamp: Utc::now(),
        endpoint_id: config.id.to_string(),
        endpoint_name: config.friendly_name.clone(),
        target_host,
        event: payload.event.clone(),
        status_code: last_status,
        success: false,
        latency_ms,
        error: last_error,
    }
}

fn is_blocked_metadata_ipv4(v4: std::net::Ipv4Addr) -> bool {
    let octets = v4.octets();
    octets == [169, 254, 169, 254] || octets == [169, 254, 170, 2]
}

pub fn validate_webhook_url(raw: &str) -> Result<reqwest::Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Webhook URL is required".to_string());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| "Webhook URL must be a valid http:// or https:// URL".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Webhook URL must use http:// or https://".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Webhook URL must not contain embedded credentials".to_string());
    }
    let Some(host) = parsed.host_str() else {
        return Err("Webhook URL must include a host".to_string());
    };
    let lower_host = host
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if lower_host == "metadata.google.internal" {
        return Err("Webhook URL target host is not allowed".to_string());
    }
    if let Ok(ip) = IpAddr::from_str(&lower_host) {
        let blocked = match ip {
            IpAddr::V4(v4) => is_blocked_metadata_ipv4(v4),
            IpAddr::V6(v6) => {
                v6.segments() == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254]
                    || v6.to_ipv4_mapped().is_some_and(is_blocked_metadata_ipv4)
            }
        };
        if blocked {
            return Err("Webhook URL target metadata IP is not allowed".to_string());
        }
    }
    Ok(parsed)
}

pub fn validate_custom_headers(
    headers: &HashMap<String, String>,
) -> Result<HashMap<String, String>, String> {
    let mut clean = HashMap::with_capacity(headers.len());
    let mut seen_lower = HashSet::with_capacity(headers.len());
    for (raw_name, raw_value) in headers {
        let name = raw_name.trim();
        let value = raw_value.trim();
        if name.is_empty() {
            return Err("Custom header name cannot be empty".to_string());
        }
        let lower = name.to_ascii_lowercase();
        if FORBIDDEN_CUSTOM_HEADERS.contains(&lower.as_str()) {
            return Err(format!("Header '{name}' cannot be overridden"));
        }
        if !seen_lower.insert(lower) {
            return Err(format!("Duplicate custom header '{name}'"));
        }
        HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("Invalid HTTP header name '{name}'"))?;
        HeaderValue::from_str(value)
            .map_err(|_| format!("Invalid HTTP header value for '{name}'"))?;
        clean.insert(name.to_string(), value.to_string());
    }
    Ok(clean)
}

fn build_header_map(headers: &HashMap<String, String>) -> Result<HeaderMap, String> {
    let validated = validate_custom_headers(headers)?;
    let mut map = HeaderMap::new();
    for (name, value) in validated {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("Invalid HTTP header name '{name}'"))?;
        let header_value = HeaderValue::from_str(&value)
            .map_err(|_| format!("Invalid HTTP header value for '{name}'"))?;
        map.insert(header_name, header_value);
    }
    Ok(map)
}

/// Redacts path and query tokens from a webhook URL so secrets embedded in
/// Discord/Feishu/MoviePilot URLs never appear in logs or delivery records.
pub fn redact_webhook_url(raw: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(raw.trim()) else {
        return "<invalid-url>".to_string();
    };
    let host = parsed.host_str().unwrap_or("unknown");
    match parsed.port() {
        Some(port) => format!("{}://{host}:{port}/***", parsed.scheme()),
        None => format!("{}://{host}/***", parsed.scheme()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> WebhookConfig {
        WebhookConfig {
            id: Uuid::new_v4(),
            friendly_name: "Test".into(),
            enabled: true,
            user_id: Some(Uuid::nil()),
            user_ids: HashSet::new(),
            device_ids: HashSet::new(),
            library_ids: HashSet::new(),
            event_ids: ["playback.start", "library.new"]
                .into_iter()
                .map(String::from)
                .collect(),
            is_self_notification: false,
            group_items: true,
            url: "http://192.168.1.10:3000/api/v1/webhook/?token=secret".into(),
            enable_multipart_form_data: true,
            custom_headers: HashMap::new(),
        }
    }

    #[test]
    fn url_validation_allows_lan_and_blocks_dangerous_targets() {
        assert!(validate_webhook_url("http://192.168.1.10:3000/api/v1/webhook/?token=abc").is_ok());
        assert!(validate_webhook_url("https://hooks.example.com/secret-path").is_ok());
        assert!(validate_webhook_url("http://127.0.0.1:8096/emby/Webhooks/Test").is_ok());
        assert!(validate_webhook_url("ftp://example.com/hook").is_err());
        assert!(validate_webhook_url("http://user:pass@example.com/hook").is_err());
        assert!(validate_webhook_url("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_webhook_url("http://metadata.google.internal/").is_err());
    }

    #[test]
    fn url_validation_blocks_ipv4_mapped_ipv6_metadata_and_fqdn_trailing_dot() {
        assert!(
            validate_webhook_url("http://[::ffff:169.254.169.254]/latest/meta-data").is_err(),
            "IPv4-mapped IPv6 AWS/GCP metadata address must be rejected"
        );
        assert!(
            validate_webhook_url("http://[::ffff:169.254.170.2]/v2/credentials").is_err(),
            "IPv4-mapped IPv6 AWS ECS metadata address must be rejected"
        );
        assert!(
            validate_webhook_url("http://metadata.google.internal./computeMetadata/v1/").is_err(),
            "trailing-dot FQDN for Google metadata host must be rejected"
        );
        assert!(
            validate_webhook_url("http://[fd00:ec2::254]/latest/meta-data").is_err(),
            "IPv6 AWS IMDSv2 address must be rejected"
        );
    }

    #[test]
    fn custom_header_validation_rejects_case_insensitive_duplicates() {
        let mut dup = HashMap::new();
        dup.insert("Authorization".into(), "Bearer first".into());
        dup.insert("authorization".into(), "Bearer second".into());
        assert!(
            validate_custom_headers(&dup).is_err(),
            "case-insensitive duplicate custom headers must be rejected"
        );
    }

    #[test]
    fn event_filter_blocks_missing_device_or_unknown_user_when_scoped() {
        let user_a = Uuid::new_v4();
        let lib_a = Uuid::new_v4();

        let mut cfg = sample_config();
        cfg.event_ids.insert("user.authenticationfailed".into());
        cfg.user_ids.insert(user_a);
        cfg.device_ids.insert("living-room-tv".into());

        // Scoped device filter MUST reject playback events with empty or missing device_id.
        assert!(
            !cfg.matches_event("playback.start", Some(user_a), Some(lib_a), Some("")),
            "empty device_id must not bypass device_ids filter on playback events"
        );
        assert!(
            !cfg.matches_event("playback.start", Some(user_a), Some(lib_a), None),
            "missing device_id must not bypass device_ids filter on playback events"
        );
        assert!(cfg.matches_event(
            "playback.start",
            Some(user_a),
            Some(lib_a),
            Some("Living-Room-TV")
        ));

        // Scoped user filter / self-notification MUST reject unknown-user auth failures (user_id=None).
        assert!(
            !cfg.matches_event(
                "user.authenticationfailed",
                None,
                None,
                Some("living-room-tv")
            ),
            "unknown-user auth failure must not bypass user_ids filter"
        );
        cfg.user_ids.clear();
        cfg.is_self_notification = true;
        cfg.user_id = Some(user_a);
        assert!(
            !cfg.matches_event(
                "user.authenticationfailed",
                None,
                None,
                Some("living-room-tv")
            ),
            "unknown-user auth failure must not bypass is_self_notification"
        );

        // Non-user, non-device library.new still matches without user/device context.
        assert!(cfg.matches_event("library.new", None, Some(lib_a), None));
    }

    #[test]
    fn url_redaction_strips_path_and_query_tokens() {
        assert_eq!(
            redact_webhook_url("https://discord.com/api/webhooks/12345/secret-token?wait=true"),
            "https://discord.com/***"
        );
        assert_eq!(
            redact_webhook_url("http://192.168.1.10:3000/api/v1/webhook/?token=supersecret"),
            "http://192.168.1.10:3000/***"
        );
    }

    #[test]
    fn custom_header_validation_blocks_transport_headers_and_newlines() {
        let mut ok = HashMap::new();
        ok.insert("Authorization".into(), "Bearer tok".into());
        ok.insert("X-Webhook-Secret".into(), "my-secret".into());
        assert!(validate_custom_headers(&ok).is_ok());

        for forbidden in [
            "Host",
            "Content-Type",
            "Content-Length",
            "Transfer-Encoding",
        ] {
            let mut bad = HashMap::new();
            bad.insert(forbidden.into(), "val".into());
            assert!(
                validate_custom_headers(&bad).is_err(),
                "{forbidden} must be rejected"
            );
        }

        let mut crlf = HashMap::new();
        crlf.insert("X-Test".into(), "ok\r\nInjected: bad".into());
        assert!(validate_custom_headers(&crlf).is_err());
    }

    #[test]
    fn event_filter_respects_applicable_dimensions() {
        let user_a = Uuid::new_v4();
        let user_b = Uuid::new_v4();
        let lib_a = Uuid::new_v4();
        let lib_b = Uuid::new_v4();

        let mut cfg = sample_config();
        cfg.user_ids.insert(user_a);
        cfg.library_ids.insert(lib_a);

        // library.new has no user context -> should NOT be rejected by user_ids filter
        assert!(cfg.matches_event("library.new", None, Some(lib_a), None));
        assert!(!cfg.matches_event("library.new", None, Some(lib_b), None));

        // playback.start has user + library -> both apply
        assert!(cfg.matches_event("playback.start", Some(user_a), Some(lib_a), Some("dev-1")));
        assert!(!cfg.matches_event("playback.start", Some(user_b), Some(lib_a), Some("dev-1")));

        // Self-notification only matches owner
        cfg.is_self_notification = true;
        cfg.user_id = Some(user_b);
        assert!(cfg.matches_event("playback.start", Some(user_b), Some(lib_a), None));
        assert!(!cfg.matches_event("playback.start", Some(user_a), Some(lib_a), None));
    }

    #[test]
    fn batch_queue_preserves_thousand_deletes_and_prior_playback_order() {
        let ep = Uuid::new_v4();
        let mut queues: HashMap<Uuid, VecDeque<DeliveryBatch>> = HashMap::new();
        let mut play = build_test_payload("Linlang", "srv");
        play.event = "playback.start".into();
        enqueue_single(&mut queues, ep, 1, play);

        let mut deletes = VecDeque::with_capacity(1_000);
        for idx in 0..1_000 {
            let mut p = build_test_payload("Linlang", "srv");
            p.event = "library.deleted".into();
            p.title = format!("deleted-{idx}");
            deletes.push_back(p);
        }
        enqueue_batch(&mut queues, ep, 1, deletes);

        let mut popped = Vec::with_capacity(1_001);
        while let Some((_, payload)) = pop_next_payload(&mut queues, ep) {
            popped.push(payload);
        }
        assert_eq!(popped.len(), 1_001);
        assert_eq!(popped[0].event, "playback.start");
        assert_eq!(popped[1].title, "deleted-0");
        assert_eq!(popped[1_000].title, "deleted-999");
        assert!(queues.is_empty());
    }

    #[test]
    fn discard_stale_batches_drops_only_old_generation() {
        let ep = Uuid::new_v4();
        let mut queues: HashMap<Uuid, VecDeque<DeliveryBatch>> = HashMap::new();
        enqueue_single(&mut queues, ep, 1, build_test_payload("Linlang", "srv"));
        enqueue_single(&mut queues, ep, 2, build_test_payload("Linlang", "srv"));
        discard_stale_batches(&mut queues, ep, 1);
        let (config_gen, _) = pop_next_payload(&mut queues, ep).expect("gen 2 remains");
        assert_eq!(config_gen, 2);
        assert!(pop_next_payload(&mut queues, ep).is_none());
    }
}
