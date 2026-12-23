//! Activity-log helpers shared by user and playback handlers.
//!
//! The public query route remains in `system.rs`, matching Emby's route
//! placement. This module owns the side effects that make that route useful.

use chrono::{Datelike, FixedOffset, Timelike, Weekday};
use emby_core::error::AppResult;
use uuid::Uuid;

use crate::{middleware::auth::AuthenticatedUser, state::ApiState};

struct ActivityContext {
    server_name: String,
    chinese: bool,
}

async fn activity_context(state: &ApiState) -> AppResult<ActivityContext> {
    let server_name = state
        .runtime_config
        .read()
        .await
        .server_name
        .clone()
        .unwrap_or_else(|| emby_core::config::DEFAULT_SERVER_NAME.to_string());
    let ui_culture = emby_db::repo::settings::get(&state.db, "ui_culture")
        .await?
        .unwrap_or_else(|| "zh-CN".to_string());
    Ok(ActivityContext {
        server_name,
        chinese: ui_culture.to_ascii_lowercase().starts_with("zh"),
    })
}

fn chinese_time() -> String {
    #[expect(
        clippy::expect_used,
        reason = "constant +08:00 UTC offset is always in range"
    )]
    let china = FixedOffset::east_opt(8 * 60 * 60).expect("valid China UTC offset");
    let now = chrono::Utc::now().with_timezone(&china);
    let weekday = match now.weekday() {
        Weekday::Mon => "一",
        Weekday::Tue => "二",
        Weekday::Wed => "三",
        Weekday::Thu => "四",
        Weekday::Fri => "五",
        Weekday::Sat => "六",
        Weekday::Sun => "日",
    };
    format!(
        "{}年{}月{}日星期{} {:02}:{:02}",
        now.year(),
        now.month(),
        now.day(),
        weekday,
        now.hour(),
        now.minute()
    )
}

fn activity_overview(context: &ActivityContext, detail: Option<&str>) -> String {
    let time = if context.chinese {
        chinese_time()
    } else {
        chrono::Utc::now().format("%Y-%m-%d %H:%M UTC").to_string()
    };
    match detail.filter(|detail| !detail.trim().is_empty()) {
        Some(detail) => format!("{detail}\n\n\n\n\nTime\n\n{time}"),
        None => format!("\n\n\nTime\n\n{time}"),
    }
}

async fn record_user_event(
    state: &ApiState,
    user_id: Uuid,
    event_type: &str,
    name: impl FnOnce(&ActivityContext) -> String,
    detail: Option<String>,
) -> AppResult<()> {
    let context = activity_context(state).await?;
    emby_db::repo::activity::insert(
        &state.db,
        &name(&context),
        event_type,
        Some(user_id),
        None,
        "Info",
        None,
        Some(&activity_overview(&context, detail.as_deref())),
    )
    .await?;
    Ok(())
}

pub async fn record_user_created(
    state: &ApiState,
    user_id: Uuid,
    user_name: &str,
) -> AppResult<()> {
    record_user_event(
        state,
        user_id,
        "user.created",
        |context| {
            if context.chinese {
                format!("{} 上创建了新用户 {user_name}", context.server_name)
            } else {
                format!(
                    "New user {user_name} was created on {}",
                    context.server_name
                )
            }
        },
        None,
    )
    .await
}

pub async fn record_user_password_changed(
    state: &ApiState,
    user_id: Uuid,
    user_name: &str,
) -> AppResult<()> {
    record_user_event(
        state,
        user_id,
        "user.passwordchanged",
        |context| {
            if context.chinese {
                format!("{} 上 {user_name} 的密码已更改", context.server_name)
            } else {
                format!(
                    "{user_name}'s password was changed on {}",
                    context.server_name
                )
            }
        },
        None,
    )
    .await
}

pub async fn record_user_policy_updated(
    state: &ApiState,
    user_id: Uuid,
    user_name: &str,
) -> AppResult<()> {
    record_user_event(
        state,
        user_id,
        "user.policyupdated",
        |context| {
            if context.chinese {
                format!("{} 上已为 {user_name} 更新了用户策略", context.server_name)
            } else {
                format!(
                    "User policy for {user_name} was updated on {}",
                    context.server_name
                )
            }
        },
        None,
    )
    .await
}

pub async fn record_user_deleted(
    state: &ApiState,
    user_id: Uuid,
    user_name: &str,
) -> AppResult<()> {
    let context = activity_context(state).await?;
    let name = if context.chinese {
        format!("已从 {} 删除了用户 {user_name}", context.server_name)
    } else {
        format!("User {user_name} was deleted from {}", context.server_name)
    };
    emby_db::repo::activity::insert_for_deleted_user(
        &state.db,
        &name,
        "user.deleted",
        user_id,
        "Info",
        None,
        Some(&activity_overview(&context, None)),
    )
    .await?;
    Ok(())
}

pub async fn record_user_authenticated(
    state: &ApiState,
    user_id: Uuid,
    user_name: &str,
    device_name: Option<&str>,
    client_name: Option<&str>,
    remote_end_point: Option<&str>,
) -> AppResult<()> {
    let device = device_name
        .filter(|value| !value.trim().is_empty())
        .or(client_name)
        .unwrap_or("Unknown device");
    let detail = remote_end_point
        .filter(|value| !value.trim().is_empty())
        .map(|remote| format!("{device} {remote}"))
        .or_else(|| (!device.is_empty()).then(|| device.to_string()));
    record_user_event(
        state,
        user_id,
        "user.authenticated",
        |context| {
            if context.chinese {
                format!("{user_name} 已在 {} 上被验证", context.server_name)
            } else {
                format!("{user_name} was authenticated on {}", context.server_name)
            }
        },
        detail,
    )
    .await
}

fn activity_item_name(item: &emby_db::models::MediaItemRow) -> String {
    if item.r#type.eq_ignore_ascii_case("Episode") {
        let series_name = item
            .extra_data
            .get("SeriesName")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.trim().is_empty());
        if let Some(series_name) = series_name {
            let season = item.parent_index_number.unwrap_or(0);
            let episode = item.index_number.unwrap_or(0);
            return format!("{series_name} - S{season}, Ep{episode} - {}", item.name);
        }
    }
    item.name.clone()
}

pub async fn record_playback_event(
    state: &ApiState,
    auth: &AuthenticatedUser,
    user_id: Uuid,
    item_id: i64,
    started: bool,
) -> AppResult<()> {
    let Some(user) = emby_db::repo::users::get_by_id(&state.db, user_id).await? else {
        return Ok(());
    };
    let Some(item) = emby_db::repo::items::get_by_id(&state.db, item_id).await? else {
        return Ok(());
    };
    let session = emby_db::repo::sessions::get_by_id(&state.db, &auth.session_id).await?;
    let device = session
        .as_ref()
        .and_then(|session| session.device_name.as_deref())
        .or(auth.client_name.as_deref())
        .unwrap_or("Unknown device");
    let item_name = activity_item_name(&item);
    let context = activity_context(state).await?;
    let name = if context.chinese {
        if started {
            format!("{} 在 {device} 上开始播放 {item_name}", user.name)
        } else {
            format!("{device} 上 {} 已停止播放 {item_name}", user.name)
        }
    } else if started {
        format!("{} started playing {item_name} on {device}", user.name)
    } else {
        format!("{} stopped playing {item_name} on {device}", user.name)
    };
    emby_db::repo::activity::insert(
        &state.db,
        &name,
        if started {
            "playback.start"
        } else {
            "playback.stop"
        },
        Some(user_id),
        Some(item_id),
        "Info",
        None,
        None,
    )
    .await?;
    Ok(())
}
