//! In-process Axum mock gRPC-Web server for `clouddrive.CloudDriveFileSrv` tests.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use bytes::Bytes;
use tokio::sync::mpsc;

use crate::{
    grpc_web::{TRAILER_FRAME_FLAG, encode_data_frame},
    proto::{
        ByteRange, CancelFilePrefetchRequest, FileRequest, FileSystemChangeType,
        FindFileByPathRequest, ListSubFileRequest, MountPoint, PrefetchFileRangesRequest,
        ProtoReader, ProtoWriter, WireType,
    },
};

#[derive(Debug, Clone)]
pub(crate) struct MockCloudFile {
    pub name: String,
    pub full_path: String,
    pub size: i64,
    pub is_dir: bool,
    pub cloud_api: Option<(String, String, String)>,
}

#[derive(Debug, Clone)]
pub(crate) struct RecordedPrefetch {
    pub path: String,
    pub ranges: Vec<ByteRange>,
    pub priority: u32,
    pub ttl_seconds: u32,
    pub replace_existing: bool,
}

#[derive(Default)]
pub(crate) struct MockState {
    pub user_name: Mutex<String>,
    pub valid_tokens: Mutex<Vec<String>>,
    pub minted_tokens: Mutex<Vec<String>>,
    pub mounts: Mutex<Vec<MountPoint>>,
    pub files: Mutex<Vec<MockCloudFile>>,
    pub subfiles: Mutex<std::collections::HashMap<String, Vec<MockCloudFile>>>,
    pub get_mount_points_calls: AtomicUsize,
    pub get_token_calls: AtomicUsize,
    pub find_file_calls: AtomicUsize,
    pub push_stream_calls: AtomicUsize,
    pub force_refreshed_folders: Mutex<Vec<String>>,
    pub prefetches: Mutex<Vec<RecordedPrefetch>>,
    pub cancelled_prefetches: Mutex<Vec<String>>,
    pub closed_readers: Mutex<Vec<String>>,
    /// Push stream queued frames per connection (each item is a vec of raw gRPC-Web frames
    /// or `None` to hold the stream open until dropped / channel closed).
    pub push_tx: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    pub push_fail_auth_count: AtomicUsize,
    pub push_fail_auth_via_trailer_count: AtomicUsize,
    pub push_header_delay_ms: AtomicUsize,
    pub get_mount_points_delay_ms: AtomicUsize,
    pub get_mount_points_fail_count: AtomicUsize,
    pub get_sub_files_empty_no_trailer: std::sync::atomic::AtomicBool,
    pub find_file_delay_ms: AtomicUsize,
    pub cancel_delay_ms: AtomicUsize,
}

impl MockState {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            user_name: Mutex::new("cd2-user".into()),
            valid_tokens: Mutex::new(vec!["valid-api-token".into()]),
            ..Default::default()
        })
    }

    pub(crate) fn encode_fs_change_frame(
        change_type: FileSystemChangeType,
        is_dir: bool,
        path: &str,
        new_path: Option<&str>,
    ) -> Vec<u8> {
        let mut change = ProtoWriter::new();
        change.write_varint(1, change_type as u64);
        change.write_bool(2, is_dir);
        change.write_string(3, path);
        if let Some(np) = new_path {
            change.write_string(4, np);
        }
        let mut msg = ProtoWriter::new();
        msg.write_varint(1, 4);
        msg.write_bytes(5, &change.into_bytes());
        encode_data_frame(&msg.into_bytes())
    }
}

pub(crate) struct MockServer {
    pub url: String,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockServer {
    pub(crate) async fn start(state: Arc<MockState>) -> Self {
        let app = Router::new()
            .route(
                "/clouddrive.CloudDriveFileSrv/GetSystemInfo",
                post(handle_get_system_info),
            )
            .route(
                "/clouddrive.CloudDriveFileSrv/GetToken",
                post(handle_get_token),
            )
            .route(
                "/clouddrive.CloudDriveFileSrv/GetMountPoints",
                post(handle_get_mount_points),
            )
            .route(
                "/clouddrive.CloudDriveFileSrv/FindFileByPath",
                post(handle_find_file_by_path),
            )
            .route(
                "/clouddrive.CloudDriveFileSrv/GetSubFiles",
                post(handle_get_sub_files),
            )
            .route(
                "/clouddrive.CloudDriveFileSrv/PushMessage",
                post(handle_push_message),
            )
            .route(
                "/clouddrive.CloudDriveFileSrv/PrefetchFileRanges",
                post(handle_prefetch),
            )
            .route(
                "/clouddrive.CloudDriveFileSrv/CancelFilePrefetch",
                post(handle_cancel_prefetch),
            )
            .route(
                "/clouddrive.CloudDriveFileSrv/CloseFileReader",
                post(handle_close_reader),
            )
            .with_state(Arc::clone(&state));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            url: format!("http://{addr}"),
            handle,
        }
    }
}

fn trailer_frame(status: i32, message: &str) -> Vec<u8> {
    let block = if message.is_empty() {
        format!("grpc-status:{status}\r\n")
    } else {
        format!(
            "grpc-status:{status}\r\ngrpc-message:{}\r\n",
            urlencoding::encode(message)
        )
    };
    let bytes = block.as_bytes();
    let mut out = Vec::with_capacity(5 + bytes.len());
    out.push(TRAILER_FRAME_FLAG);
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

fn grpc_ok_response(payloads: &[Vec<u8>]) -> Response {
    let mut body = Vec::new();
    for payload in payloads {
        body.extend_from_slice(&encode_data_frame(payload));
    }
    body.extend_from_slice(&trailer_frame(0, ""));
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/grpc-web+proto")],
        body,
    )
        .into_response()
}

fn grpc_error_header_response(status: i32, message: &str) -> Response {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "application/grpc-web+proto".to_string(),
            ),
            (
                header::HeaderName::from_static("grpc-status"),
                status.to_string(),
            ),
            (
                header::HeaderName::from_static("grpc-message"),
                urlencoding::encode(message).into_owned(),
            ),
        ],
        Vec::<u8>::new(),
    )
        .into_response()
}

#[allow(clippy::result_large_err)]
fn check_auth(state: &MockState, headers: &HeaderMap) -> Result<(), Response> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    let valid = state.valid_tokens.lock().unwrap();
    if valid.iter().any(|t| t == token) {
        Ok(())
    } else {
        Err(grpc_error_header_response(16, "Unauthenticated"))
    }
}

fn unwrap_request_frame(body: &Bytes) -> &[u8] {
    if body.len() >= 5 {
        let len = u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as usize;
        &body[5..(5 + len).min(body.len())]
    } else {
        &[]
    }
}

async fn handle_get_system_info(State(state): State<Arc<MockState>>) -> Response {
    let mut w = ProtoWriter::new();
    w.write_bool(1, true);
    w.write_string(2, &state.user_name.lock().unwrap());
    w.write_bool(3, true);
    grpc_ok_response(&[w.into_bytes()])
}

async fn handle_get_token(State(state): State<Arc<MockState>>, body: Bytes) -> Response {
    let idx = state.get_token_calls.fetch_add(1, Ordering::SeqCst);
    let slice = unwrap_request_frame(&body);
    let mut r = ProtoReader::new(slice);
    let mut user = String::new();
    let mut pass = String::new();
    while let Ok(Some((f, wt))) = r.read_tag() {
        match (f, wt) {
            (1, WireType::LengthDelimited) => user = r.read_string().unwrap_or_default(),
            (2, WireType::LengthDelimited) => pass = r.read_string().unwrap_or_default(),
            _ => {
                let _ = r.skip_field(wt);
            }
        }
    }
    let mut w = ProtoWriter::new();
    if user == "alice" && pass == "secret" {
        let minted = {
            let queue = state.minted_tokens.lock().unwrap();
            queue
                .get(idx)
                .cloned()
                .unwrap_or_else(|| format!("jwt-token-{}", idx + 1))
        };
        {
            let mut valid = state.valid_tokens.lock().unwrap();
            if !valid.contains(&minted) {
                valid.push(minted.clone());
            }
        }
        w.write_bool(1, true);
        w.write_string(3, &minted);
    } else {
        w.write_bool(1, false);
        w.write_string(2, "Bad credentials");
    }
    grpc_ok_response(&[w.into_bytes()])
}

async fn handle_get_mount_points(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers) {
        return resp;
    }
    state.get_mount_points_calls.fetch_add(1, Ordering::SeqCst);
    let delay_ms = state.get_mount_points_delay_ms.load(Ordering::SeqCst);
    if delay_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms as u64)).await;
    }
    let fail_left = state.get_mount_points_fail_count.load(Ordering::SeqCst);
    if fail_left > 0 {
        state
            .get_mount_points_fail_count
            .fetch_sub(1, Ordering::SeqCst);
        return grpc_error_header_response(14, "Mount service unavailable");
    }
    let mounts = state.mounts.lock().unwrap().clone();
    let mut w = ProtoWriter::new();
    for m in mounts {
        let mut mw = ProtoWriter::new();
        mw.write_string(1, &m.mount_path);
        mw.write_string(2, &m.source_dir);
        mw.write_bool(3, m.local_mount);
        mw.write_bool(4, m.read_only);
        mw.write_bool(9, m.is_mounted);
        w.write_bytes(1, &mw.into_bytes());
    }
    grpc_ok_response(&[w.into_bytes()])
}

fn encode_cloud_file(file: &MockCloudFile) -> Vec<u8> {
    let mut fw = ProtoWriter::new();
    fw.write_string(2, &file.name);
    fw.write_string(3, &file.full_path);
    fw.write_varint(4, file.size.max(0) as u64);
    if let Some((api_name, user_name, nick_name)) = &file.cloud_api {
        let mut aw = ProtoWriter::new();
        aw.write_string(1, api_name);
        aw.write_string(2, user_name);
        aw.write_string(3, nick_name);
        fw.write_bytes(9, &aw.into_bytes());
    }
    fw.write_bool(30, file.is_dir);
    fw.into_bytes()
}

async fn handle_find_file_by_path(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers) {
        return resp;
    }
    state.find_file_calls.fetch_add(1, Ordering::SeqCst);
    let delay_ms = state.find_file_delay_ms.load(Ordering::SeqCst);
    if delay_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms as u64)).await;
    }
    let slice = unwrap_request_frame(&body);
    let mut r = ProtoReader::new(slice);
    let mut req = FindFileByPathRequest::default();
    while let Ok(Some((f, wt))) = r.read_tag() {
        match (f, wt) {
            (1, WireType::LengthDelimited) => req.parent_path = r.read_string().unwrap_or_default(),
            (2, WireType::LengthDelimited) => req.path = r.read_string().unwrap_or_default(),
            _ => {
                let _ = r.skip_field(wt);
            }
        }
    }
    let found = state
        .files
        .lock()
        .unwrap()
        .iter()
        .find(|f| f.full_path == req.path)
        .cloned();
    match found {
        Some(file) => grpc_ok_response(&[encode_cloud_file(&file)]),
        None => grpc_error_header_response(5, "File not found"),
    }
}

async fn handle_get_sub_files(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers) {
        return resp;
    }
    let slice = unwrap_request_frame(&body);
    let mut r = ProtoReader::new(slice);
    let mut req = ListSubFileRequest::default();
    while let Ok(Some((f, wt))) = r.read_tag() {
        match (f, wt) {
            (1, WireType::LengthDelimited) => req.path = r.read_string().unwrap_or_default(),
            (2, WireType::Varint) => req.force_refresh = r.read_bool().unwrap_or(false),
            _ => {
                let _ = r.skip_field(wt);
            }
        }
    }
    if req.force_refresh {
        state
            .force_refreshed_folders
            .lock()
            .unwrap()
            .push(req.path.clone());
    }
    if state.get_sub_files_empty_no_trailer.load(Ordering::SeqCst) {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/grpc-web+proto")],
            Body::empty(),
        )
            .into_response();
    }
    let list = state
        .subfiles
        .lock()
        .unwrap()
        .get(&req.path)
        .cloned()
        .unwrap_or_default();
    let mut reply = ProtoWriter::new();
    for file in list {
        reply.write_bytes(1, &encode_cloud_file(&file));
    }
    grpc_ok_response(&[reply.into_bytes()])
}

async fn handle_push_message(State(state): State<Arc<MockState>>, headers: HeaderMap) -> Response {
    state.push_stream_calls.fetch_add(1, Ordering::SeqCst);
    let delay_ms = state.push_header_delay_ms.load(Ordering::SeqCst);
    if delay_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms as u64)).await;
    }
    let fail_left = state.push_fail_auth_count.load(Ordering::SeqCst);
    if fail_left > 0 {
        state.push_fail_auth_count.fetch_sub(1, Ordering::SeqCst);
        return grpc_error_header_response(16, "Expired token");
    }
    let trailer_fail_left = state
        .push_fail_auth_via_trailer_count
        .load(Ordering::SeqCst);
    if trailer_fail_left > 0 {
        state
            .push_fail_auth_via_trailer_count
            .fetch_sub(1, Ordering::SeqCst);
        let body = trailer_frame(16, "Expired trailer token");
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/grpc-web+proto")],
            body,
        )
            .into_response();
    }
    if let Err(resp) = check_auth(&state, &headers) {
        return resp;
    }
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    *state.push_tx.lock().unwrap() = Some(tx);

    let stream = async_stream::stream! {
        while let Some(frame) = rx.recv().await {
            yield Ok::<Bytes, std::io::Error>(Bytes::from(frame));
        }
        yield Ok(Bytes::from(trailer_frame(0, "")));
    };

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/grpc-web+proto")],
        Body::from_stream(stream),
    )
        .into_response()
}

async fn handle_prefetch(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers) {
        return resp;
    }
    let slice = unwrap_request_frame(&body);
    let mut r = ProtoReader::new(slice);
    let mut req = PrefetchFileRangesRequest::default();
    while let Ok(Some((f, wt))) = r.read_tag() {
        match (f, wt) {
            (1, WireType::LengthDelimited) => req.path = r.read_string().unwrap_or_default(),
            (2, WireType::LengthDelimited) => {
                if let Ok(nested) = r.read_bytes() {
                    let mut nr = ProtoReader::new(nested);
                    let mut range = ByteRange::default();
                    while let Ok(Some((nf, nwt))) = nr.read_tag() {
                        match (nf, nwt) {
                            (1, WireType::Varint) => range.start = nr.read_varint().unwrap_or(0),
                            (2, WireType::Varint) => range.length = nr.read_varint().unwrap_or(0),
                            _ => {
                                let _ = nr.skip_field(nwt);
                            }
                        }
                    }
                    req.ranges.push(range);
                }
            }
            (3, WireType::Varint) => req.priority = r.read_varint().unwrap_or(0) as u32,
            (5, WireType::Varint) => req.ttl_seconds = r.read_varint().unwrap_or(0) as u32,
            (6, WireType::Varint) => req.replace_existing = r.read_bool().unwrap_or(false),
            _ => {
                let _ = r.skip_field(wt);
            }
        }
    }
    let accepted = req.ranges.len() as u32;
    state.prefetches.lock().unwrap().push(RecordedPrefetch {
        path: req.path,
        ranges: req.ranges,
        priority: req.priority,
        ttl_seconds: req.ttl_seconds,
        replace_existing: req.replace_existing,
    });
    let mut reply = ProtoWriter::new();
    reply.write_varint(1, 1);
    reply.write_varint(2, u64::from(accepted));
    grpc_ok_response(&[reply.into_bytes()])
}

async fn handle_cancel_prefetch(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers) {
        return resp;
    }
    let slice = unwrap_request_frame(&body);
    let mut r = ProtoReader::new(slice);
    let mut req = CancelFilePrefetchRequest::default();
    while let Ok(Some((f, wt))) = r.read_tag() {
        match (f, wt) {
            (1, WireType::LengthDelimited) => req.path = r.read_string().unwrap_or_default(),
            _ => {
                let _ = r.skip_field(wt);
            }
        }
    }
    let delay_ms = state.cancel_delay_ms.load(Ordering::SeqCst);
    if delay_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms as u64)).await;
    }
    state.cancelled_prefetches.lock().unwrap().push(req.path);
    grpc_ok_response(&[Vec::new()])
}

async fn handle_close_reader(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers) {
        return resp;
    }
    let slice = unwrap_request_frame(&body);
    let mut r = ProtoReader::new(slice);
    let mut req = FileRequest::default();
    while let Ok(Some((f, wt))) = r.read_tag() {
        match (f, wt) {
            (1, WireType::LengthDelimited) => req.path = r.read_string().unwrap_or_default(),
            _ => {
                let _ = r.skip_field(wt);
            }
        }
    }
    state.closed_readers.lock().unwrap().push(req.path);
    grpc_ok_response(&[Vec::new()])
}
