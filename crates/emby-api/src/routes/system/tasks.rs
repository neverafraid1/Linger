use super::*;

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub(super) struct ScheduledTasksQuery {
    is_hidden: Option<bool>,
    is_enabled: Option<bool>,
}

fn scheduled_task_json(task: emby_db::repo::tasks::ScheduledTaskRow) -> Value {
    let mut result = json!({
        "Name": task.name,
        "State": task.state,
        "Id": task.id,
        "LastExecutionResult": task.last_execution_result,
        "Triggers": task.triggers,
        "Description": task.description.unwrap_or_default(),
        "Category": task.category.unwrap_or_default(),
        "IsHidden": task.is_hidden,
        "Key": task.key,
    });
    if let Some(progress) = task.current_progress {
        result["CurrentProgressPercentage"] = json!(progress);
    }
    result
}

pub(super) async fn list_scheduled_tasks(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<ScheduledTasksQuery>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    emby_db::repo::tasks::ensure_builtin_tasks(&state.db).await?;
    let tasks = emby_db::repo::tasks::list(&state.db, query.is_hidden, query.is_enabled)
        .await?
        .into_iter()
        .map(scheduled_task_json)
        .collect::<Vec<_>>();
    Ok(Json(tasks))
}

pub(super) async fn get_scheduled_task(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    emby_db::repo::tasks::ensure_builtin_tasks(&state.db).await?;
    let task = emby_db::repo::tasks::get_by_id(&state.db, &id)
        .await?
        .ok_or_else(|| AppError::PlainText {
            status: StatusCode::NOT_FOUND,
            message: "Task not found".into(),
        })?;
    Ok(Json(scheduled_task_json(task)))
}

pub(super) async fn update_task_triggers(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    emby_db::repo::tasks::ensure_builtin_tasks(&state.db).await?;
    if emby_db::repo::tasks::get_by_id(&state.db, &id)
        .await?
        .is_none()
    {
        return Err(AppError::PlainText {
            status: StatusCode::NOT_FOUND,
            message: "Task not found".into(),
        });
    }
    emby_db::repo::tasks::validate_triggers(&body).map_err(AppError::ValidationError)?;
    let _ = emby_db::repo::tasks::set_triggers(&state.db, &id, body).await?;
    state.notify_scheduled_tasks();
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn start_task(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    match emby_db::repo::tasks::dispatch_by_id(&state.inner, &id).await? {
        emby_db::repo::tasks::StartTaskResult::NotFound => Err(AppError::PlainText {
            status: StatusCode::NOT_FOUND,
            message: "Task not found".into(),
        }),
        emby_db::repo::tasks::StartTaskResult::NotIdle => Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Cannot run a Task unless it is in the Idle state.".into(),
        }),
        emby_db::repo::tasks::StartTaskResult::Started => Ok(StatusCode::NO_CONTENT),
    }
}

pub(super) async fn stop_task(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    emby_db::repo::tasks::ensure_builtin_tasks(&state.db).await?;
    match emby_db::repo::tasks::request_cancel(&state.db, &id).await? {
        emby_db::repo::tasks::CancelTaskResult::CancelRequested(key) => {
            state.cancel_running_task(&key);
        }
        emby_db::repo::tasks::CancelTaskResult::NotFound => {
            return Err(AppError::PlainText {
                status: StatusCode::NOT_FOUND,
                message: "Task not found".into(),
            });
        }
        emby_db::repo::tasks::CancelTaskResult::NotRunning => {}
    }
    Ok(StatusCode::NO_CONTENT)
}
