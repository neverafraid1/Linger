//! Emby 4.10-compatible Webhook & Notifications engine.

pub mod catalog;
pub mod dispatcher;
pub mod payload;

pub use catalog::{
    NOTIFIER_KEY, NotificationCategoryInfo, NotificationSampleInfo, NotificationSamplePart,
    NotificationServiceInfo, NotificationTypeInfo, SERVICE_NAME, SETUP_MODULE_URL,
    UserNotificationInfo, WEBHOOK_PLUGIN_ID, default_notification_info, notification_categories,
    notification_services,
};
pub use dispatcher::{
    WebhookConfig, WebhookDeliveryRecord, WebhookService, WebhookTestResult, redact_webhook_url,
    validate_custom_headers, validate_webhook_url,
};
pub use payload::{WebhookPayload, build_sample_payload, sanitize_item_for_webhook};
