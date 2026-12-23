//! EnvironmentService route handlers.

use axum::{
    Json, Router,
    extract::{Extension, Query},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use emby_core::error::{AppError, AppResult};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::middleware::auth::AuthenticatedUser;
use crate::state::ApiState;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Environment/ValidatePath", post(validate_path))
        .route(
            "/Environment/DefaultDirectoryBrowser",
            get(get_default_browser),
        )
        .route(
            "/Environment/DirectoryContents",
            get(list_directory).post(list_directory_post),
        )
        .route("/Environment/NetworkShares", get(list_network_shares))
        .route("/Environment/Drives", get(list_drives))
        .route("/Environment/ParentPath", get(get_parent_path))
        .route("/Environment/NetworkDevices", get(list_network_devices))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct ValidatePathBody {
    path: Option<String>,
    is_file: Option<bool>,
    validate_writable: Option<bool>,
}

async fn validate_path(
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<ValidatePathBody>,
) -> AppResult<Response> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let Some(path) = body.path.as_deref() else {
        return Ok(object_reference_not_set_response());
    };
    let expects_file = body.is_file.unwrap_or(false);
    if path.is_empty() {
        return Ok(if expects_file {
            file_not_found_response(path)
        } else {
            directory_not_found_response(path)
        });
    }

    match tokio::fs::metadata(path).await {
        Ok(metadata) => {
            let matches_expected_type = if expects_file {
                metadata.is_file()
            } else {
                metadata.is_dir()
            };
            if !matches_expected_type {
                return Ok(if expects_file {
                    file_not_found_response(path)
                } else {
                    directory_not_found_response(path)
                });
            }
            if body.validate_writable == Some(true) {
                verify_path_writable(path, expects_file, &metadata).await?;
            }
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(if expects_file {
                file_not_found_response(path)
            } else {
                directory_not_found_response(path)
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            Err(AppError::PlainText {
                status: StatusCode::FORBIDDEN,
                message: format!(
                    "Permission denied while accessing path: {path}. Check the container MEDIA_GID/group_add setting."
                ),
            })
        }
        Err(error) => {
            tracing::warn!(path, kind = ?error.kind(), %error, "Filesystem error while validating path");
            Err(AppError::IoError(error))
        }
    }
}

async fn verify_path_writable(
    path: &str,
    expects_file: bool,
    metadata: &std::fs::Metadata,
) -> AppResult<()> {
    let forbidden = || AppError::PlainText {
        status: StatusCode::FORBIDDEN,
        message: format!("Path is not writable: {path}"),
    };
    if metadata.permissions().readonly() {
        return Err(forbidden());
    }
    if expects_file {
        tokio::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .await
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
                    forbidden()
                }
                _ => AppError::IoError(error),
            })?;
    } else {
        let probe = std::path::Path::new(path)
            .join(format!(".linlang-write-probe-{}", uuid::Uuid::new_v4()));
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
            .await
        {
            Ok(_) => {
                let _ = tokio::fs::remove_file(&probe).await;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                return Err(forbidden());
            }
            Err(error) => return Err(AppError::IoError(error)),
        }
    }
    Ok(())
}

async fn get_default_browser(Extension(auth): Extension<AuthenticatedUser>) -> AppResult<Response> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    Ok(json_text_response("{}"))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct DirectoryQuery {
    path: Option<String>,
    include_files: Option<bool>,
    include_directories: Option<bool>,
}

async fn list_directory(
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<DirectoryQuery>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let Some(path) = q.path.as_deref() else {
        return Ok(missing_path_response());
    };
    list_directory_entries(
        auth,
        path,
        q.include_files.unwrap_or(true),
        q.include_directories.unwrap_or(true),
    )
    .await
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct DirectoryRequestBody {
    path: Option<String>,
    include_files: Option<bool>,
    include_directories: Option<bool>,
}

async fn list_directory_post(
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<DirectoryQuery>,
    Json(body): Json<DirectoryRequestBody>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let Some(path) = q.path.as_deref().or(body.path.as_deref()) else {
        return Ok(missing_path_response());
    };
    list_directory_entries(
        auth,
        path,
        q.include_files.or(body.include_files).unwrap_or(false),
        q.include_directories
            .or(body.include_directories)
            .unwrap_or(false),
    )
    .await
}

async fn list_directory_entries(
    auth: AuthenticatedUser,
    path: &str,
    include_files: bool,
    include_dirs: bool,
) -> AppResult<Response> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }

    let mut entries = Vec::new();
    let mut dir = match tokio::fs::read_dir(path).await {
        Ok(directory) => directory,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(directory_not_found_response(path));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {
            return Ok(directory_not_found_response(path));
        }
        Err(error) => {
            return Err(AppError::IoError(std::io::Error::new(
                error.kind(),
                format!("Cannot read directory '{path}': {error}"),
            )));
        }
    };
    while let Some(entry) = dir.next_entry().await.map_err(|error| {
        AppError::IoError(std::io::Error::new(
            error.kind(),
            format!("Cannot enumerate directory '{path}': {error}"),
        ))
    })? {
        let entry_path = entry.path();
        // Follow symlinks via `tokio::fs::metadata` (unlike `entry.metadata()`,
        // which uses `lstat` and hides symlinked mount directories), and skip
        // dangling/unreadable entries instead of failing the whole listing.
        let metadata = match tokio::fs::metadata(&entry_path).await {
            Ok(metadata) => metadata,
            Err(error) => {
                tracing::debug!(
                    path = %entry_path.display(),
                    kind = ?error.kind(),
                    %error,
                    "Skipping unreadable or dangling directory entry"
                );
                continue;
            }
        };
        let is_dir = metadata.is_dir();
        let is_file = metadata.is_file();

        if (is_dir && include_dirs) || (is_file && include_files) {
            entries.push(json!({
                "Name": entry.file_name().to_string_lossy(),
                "Path": entry_path.to_string_lossy(),
                "Type": if is_dir { "Directory" } else { "File" },
            }));
        }
    }
    entries.sort_by(|left, right| {
        let left_dir = left.get("Type").and_then(Value::as_str) == Some("Directory");
        let right_dir = right.get("Type").and_then(Value::as_str) == Some("Directory");
        let left_name = left
            .get("Name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let right_name = right
            .get("Name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        right_dir
            .cmp(&left_dir)
            .then_with(|| left_name.cmp(&right_name))
    });
    Ok(json_text_response(Value::Array(entries).to_string()))
}

async fn list_network_shares(
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<ParentPathQuery>,
) -> AppResult<Response> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let Some(path) = q.path.as_deref() else {
        return Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            [(axum::http::header::CONTENT_TYPE, "text/plain")],
            "Object reference not set to an instance of an object.",
        )
            .into_response());
    };
    if path == "/" {
        return Ok((
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain")],
            "Required fullPath.",
        )
            .into_response());
    }
    Ok(Json(json!([])).into_response())
}

async fn list_drives(Extension(auth): Extension<AuthenticatedUser>) -> AppResult<Response> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    // Return root on Unix, common drives on Windows
    let drives = if cfg!(windows) {
        vec![
            json!({ "Name": "C:\\", "Path": "C:\\", "Type": "Directory" }),
            json!({ "Name": "D:\\", "Path": "D:\\", "Type": "Directory" }),
        ]
    } else {
        vec![json!({ "Name": "/", "Path": "/", "Type": "Directory" })]
    };
    Ok(json_text_response(Value::Array(drives).to_string()))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct ParentPathQuery {
    path: Option<String>,
}

async fn get_parent_path(
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<ParentPathQuery>,
) -> AppResult<Response> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let Some(path) = q.path.as_deref() else {
        return Ok(object_reference_not_set_response());
    };
    if path == "/" {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let parent = std::path::Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/".to_string());
    Ok(axum::Json(parent).into_response())
}

async fn list_network_devices(
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Response> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    Ok(json_text_response("[]"))
}

fn json_text_response(body: impl Into<String>) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        body.into(),
    )
        .into_response()
}

fn object_reference_not_set_response() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(header::CONTENT_TYPE, "text/plain")],
        "Object reference not set to an instance of an object.",
    )
        .into_response()
}

fn missing_path_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        [(header::CONTENT_TYPE, "text/plain")],
        "Value cannot be null. (Parameter 'Path')",
    )
        .into_response()
}

fn directory_not_found_response(path: &str) -> Response {
    let message = if path.is_empty() {
        "Directory not found: ".into()
    } else {
        format!("找不到目录 “{path}” 。")
    };
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/plain")],
        message,
    )
        .into_response()
}

fn file_not_found_response(path: &str) -> Response {
    let message = if path.is_empty() {
        "File not found: ".into()
    } else {
        format!("找不到文件 “{path}” 。")
    };
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/plain")],
        message,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use axum::{body::to_bytes, http::StatusCode};

    use super::{directory_not_found_response, file_not_found_response};

    #[tokio::test]
    async fn not_found_responses_match_emby_literals() {
        let directory = directory_not_found_response("/missing");
        assert_eq!(directory.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            directory.headers().get("content-type").unwrap(),
            "text/plain"
        );
        assert_eq!(
            std::str::from_utf8(&to_bytes(directory.into_body(), usize::MAX).await.unwrap())
                .unwrap(),
            "找不到目录 “/missing” 。"
        );

        let file = file_not_found_response("/missing");
        assert_eq!(
            std::str::from_utf8(&to_bytes(file.into_body(), usize::MAX).await.unwrap()).unwrap(),
            "找不到文件 “/missing” 。"
        );
        let empty_file = file_not_found_response("");
        assert_eq!(
            std::str::from_utf8(&to_bytes(empty_file.into_body(), usize::MAX).await.unwrap())
                .unwrap(),
            "File not found: "
        );
    }
}
