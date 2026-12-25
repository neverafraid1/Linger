//! Administrator-only backup and recovery endpoints.

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{
        DefaultBodyLimit, Extension, FromRequest, Multipart, Path as AxumPath, Request, State,
    },
    http::{HeaderValue, StatusCode, header},
    response::Response,
    routing::{get, post},
};
use futures_util::{Stream, StreamExt};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::watch,
};
use tokio_util::io::ReaderStream;

use emby_app::{
    backup::{self, BackupContext},
    temp_file::TempFileGuard,
    types::ServerControl,
};
use emby_core::error::{AppError, AppResult};
use emby_dto::admin::{BackupListResponse, BackupStatus, UploadedBackup};

use crate::{middleware::auth::AuthenticatedUser, routes::access::require_admin, state::ApiState};

const MAX_UPLOAD_BYTES: u64 = 100 * 1024 * 1024 * 1024;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Linlang/Backups", get(get_backups).post(start_backup))
        .route(
            "/Linlang/Backups/Upload",
            post(upload_backup).layer(DefaultBodyLimit::disable()),
        )
        .route("/Linlang/Backups/{name}", get(download_backup))
        .route("/Linlang/Backups/{name}/Restore", post(start_restore))
}

fn backup_context(state: &ApiState) -> BackupContext {
    BackupContext {
        app: state.inner.clone(),
        status: state.backup_operation.clone(),
        server_control_tx: None,
    }
}

// ApiState keeps its sender private. Forward the single control request from a
// restore, or exit when the worker drops the sender without requesting restart.
fn restore_context(state: ApiState) -> BackupContext {
    let mut context = backup_context(&state);
    if state.can_control_server() {
        let (tx, mut rx) = watch::channel(ServerControl::None);
        tokio::spawn(async move {
            if rx.changed().await.is_ok() {
                state.request_server_control(*rx.borrow());
            }
        });
        context.server_control_tx = Some(tx);
    }
    context
}

async fn get_backups(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<BackupListResponse>> {
    require_admin(&auth)?;
    let context = backup_context(&state);
    let backups = backup::list_backups(&context.app).await?;
    Ok(Json(BackupListResponse {
        status: context.status_snapshot(),
        backups,
    }))
}

async fn start_backup(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<(StatusCode, Json<BackupStatus>)> {
    require_admin(&auth)?;
    let status = backup::spawn_backup_job(backup_context(&state))?;
    Ok((StatusCode::ACCEPTED, Json(status)))
}

async fn upload_backup(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    request: Request,
) -> AppResult<(StatusCode, Json<UploadedBackup>)> {
    require_admin(&auth)?;
    let dir = backup::backups_dir(&state);
    tokio::fs::create_dir_all(&dir).await?;
    let name = backup::new_upload_name();
    let final_path = dir.join(&name);
    let temporary_path = dir.join(format!(".{name}.part"));
    let mut temp_guard = TempFileGuard::new(temporary_path.clone());
    let mut file = tokio::fs::File::create(&temporary_path).await?;
    let size = receive_upload(request, &mut file).await?;
    file.flush().await?;
    drop(file);
    backup::inspect_archive(&temporary_path).await?;
    tokio::fs::rename(&temporary_path, &final_path).await?;
    temp_guard.disarm();
    Ok((StatusCode::CREATED, Json(UploadedBackup { name, size })))
}

fn upload_error(error: impl std::fmt::Display) -> AppError {
    AppError::ValidationError(format!("Cannot receive backup upload: {error}"))
}

// The admin client posts raw gzip. Multipart clients send the same bytes in
// a single field. Both share the streaming size limit and server-generated name.
async fn receive_upload(request: Request, file: &mut (impl AsyncWrite + Unpin)) -> AppResult<u64> {
    let multipart = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("multipart/form-data"));
    if !multipart {
        return write_upload(file, request.into_body().into_data_stream()).await;
    }

    let mut form = Multipart::from_request(request, &())
        .await
        .map_err(upload_error)?;
    let field = form
        .next_field()
        .await
        .map_err(upload_error)?
        .ok_or_else(|| upload_error("missing file"))?;
    let size = write_upload(file, field).await?;
    if form.next_field().await.map_err(upload_error)?.is_some() {
        return Err(upload_error("expected a single file"));
    }
    Ok(size)
}

async fn write_upload<E: std::fmt::Display>(
    file: &mut (impl AsyncWrite + Unpin),
    mut stream: impl Stream<Item = Result<Bytes, E>> + Unpin,
) -> AppResult<u64> {
    let mut size = 0_u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(upload_error)?;
        size = size.saturating_add(chunk.len() as u64);
        if size > MAX_UPLOAD_BYTES {
            return Err(AppError::ValidationError(
                "Backup upload exceeds the 100 GiB limit".into(),
            ));
        }
        file.write_all(&chunk).await?;
    }
    Ok(size)
}

async fn download_backup(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    AxumPath(name): AxumPath<String>,
) -> AppResult<Response> {
    require_admin(&auth)?;
    let path = backup::backup_path(&state, &name)?;
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => AppError::NotFound("Backup not found".into()),
            _ => AppError::IoError(error),
        })?;
    let size = file.metadata().await?.len();
    let mut response = Response::new(Body::from_stream(ReaderStream::with_capacity(
        file,
        crate::media_io::MEDIA_STREAM_BUFFER_BYTES,
    )));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/gzip"),
    );
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{name}\""))
        .map_err(|_| AppError::ValidationError("Invalid backup name".into()))?;
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, disposition);
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&size.to_string())
            .map_err(|_| AppError::InternalError("Invalid backup size".into()))?,
    );
    Ok(response)
}

fn ensure_restore_control_available(state: &ApiState) -> AppResult<()> {
    if !state.can_control_server() {
        return Err(AppError::ServiceUnavailable(
            "Server restart control is unavailable in this environment; online restore requires process supervision".into(),
        ));
    }
    Ok(())
}

async fn start_restore(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    AxumPath(name): AxumPath<String>,
) -> AppResult<(StatusCode, Json<BackupStatus>)> {
    require_admin(&auth)?;
    ensure_restore_control_available(&state)?;
    let status = backup::spawn_restore_job(restore_context(state), name).await?;
    Ok((StatusCode::ACCEPTED, Json(status)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn raw_and_multipart_uploads_write_only_the_file_bytes() {
        let raw = axum::http::Request::builder()
            .header(header::CONTENT_TYPE, "application/gzip")
            .body(Body::from("archive"))
            .unwrap();
        let multipart = axum::http::Request::builder()
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=upload")
            .body(Body::from(concat!(
                "--upload\r\n",
                "Content-Disposition: form-data; name=\"file\"; filename=\"backup.gz\"\r\n",
                "Content-Type: application/gzip\r\n\r\n",
                "archive\r\n--upload--\r\n"
            )))
            .unwrap();

        for request in [raw, multipart] {
            let mut bytes = Vec::new();
            let size = receive_upload(request, &mut bytes).await.unwrap();
            assert_eq!(size, 7);
            assert_eq!(bytes, b"archive");
        }
    }

    #[tokio::test]
    async fn start_restore_requires_server_restart_control_before_spawning() {
        use axum::response::IntoResponse;
        use emby_core::{config::AppConfig, state::AppState};
        use emby_media::transcode::TranscodeManager;
        use std::sync::Arc;

        let config = AppConfig {
            database_url: "postgres://localhost/unused".into(),
            database_max_connections: 1,
            redis_url: None,
            redis_key_prefix: "test".into(),
            server_host: "127.0.0.1".into(),
            server_port: 0,
            ffmpeg_path: "ffmpeg".into(),
            ffprobe_path: "ffprobe".into(),
            transcode_dir: std::env::temp_dir(),
            cache_dir: std::env::temp_dir(),
            config_dir: std::env::temp_dir(),
            data_dir: std::env::temp_dir(),
            server_id: "backup-restore-control-test".into(),
            web_dir: None,
        };
        let pool = emby_db::PgPool::connect_lazy(&config.database_url).unwrap();
        let transcode =
            TranscodeManager::new(config.ffmpeg_path.clone(), config.transcode_dir.clone());
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (app, _, _) = AppState::new(pool.clone(), config, tx, None);
        let unsupervised_state = ApiState::new(app, Arc::new(transcode));

        let err = ensure_restore_control_available(&unsupervised_state).unwrap_err();
        let response = err.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            !pool.is_closed(),
            "Database pool must not close when supervision is absent"
        );

        let (ctrl_tx, _ctrl_rx) = watch::channel(ServerControl::None);
        let supervised_state = unsupervised_state.with_server_control(ctrl_tx);
        assert!(ensure_restore_control_available(&supervised_state).is_ok());
        pool.close().await;
    }
}
