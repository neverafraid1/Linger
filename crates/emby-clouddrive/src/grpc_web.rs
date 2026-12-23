//! gRPC-Web (`application/grpc-web+proto`) unary and streaming transport.

use std::time::Duration;

use bytes::{Buf, Bytes, BytesMut};
use reqwest::{Client, header};
use thiserror::Error;

use crate::proto::{ProtoDecode, ProtoEncode, ProtoError};

pub const DATA_FRAME_FLAG: u8 = 0x00;
pub const TRAILER_FRAME_FLAG: u8 = 0x80;
/// Cap any single gRPC-Web frame to 16 MiB to guard against corrupt/malicious lengths.
pub const MAX_GRPC_WEB_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Cap total response body bytes consumed by a single finite server-streaming RPC.
pub const MAX_FINITE_STREAM_BYTES: usize = 64 * 1024 * 1024;
pub const UNARY_TIMEOUT: Duration = Duration::from_secs(30);
pub const STREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const STREAM_HEADER_TIMEOUT: Duration = Duration::from_secs(15);

const GRPC_WEB_CONTENT_TYPE: &str = "application/grpc-web+proto";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum GrpcStatus {
    Ok = 0,
    Cancelled = 1,
    Unknown = 2,
    InvalidArgument = 3,
    DeadlineExceeded = 4,
    NotFound = 5,
    AlreadyExists = 6,
    PermissionDenied = 7,
    ResourceExhausted = 8,
    FailedPrecondition = 9,
    Aborted = 10,
    OutOfRange = 11,
    Unimplemented = 12,
    Internal = 13,
    Unavailable = 14,
    DataLoss = 15,
    Unauthenticated = 16,
}

impl GrpcStatus {
    pub fn from_code(code: i32) -> Self {
        match code {
            0 => Self::Ok,
            1 => Self::Cancelled,
            2 => Self::Unknown,
            3 => Self::InvalidArgument,
            4 => Self::DeadlineExceeded,
            5 => Self::NotFound,
            6 => Self::AlreadyExists,
            7 => Self::PermissionDenied,
            8 => Self::ResourceExhausted,
            9 => Self::FailedPrecondition,
            10 => Self::Aborted,
            11 => Self::OutOfRange,
            12 => Self::Unimplemented,
            13 => Self::Internal,
            14 => Self::Unavailable,
            15 => Self::DataLoss,
            16 => Self::Unauthenticated,
            _ => Self::Unknown,
        }
    }

    pub fn is_auth_failure(self) -> bool {
        matches!(self, Self::Unauthenticated | Self::PermissionDenied)
    }
}

#[derive(Debug, Error)]
pub enum GrpcWebError {
    #[error("invalid CloudDrive2 URL: {0}")]
    InvalidUrl(String),
    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("request timed out: {0}")]
    Timeout(String),
    #[error("HTTP status {status}: {body}")]
    HttpStatus { status: u16, body: String },
    #[error("gRPC {status:?}: {message}")]
    Grpc { status: GrpcStatus, message: String },
    #[error("gRPC-Web framing error: {0}")]
    Framing(String),
    #[error("protobuf decode error: {0}")]
    Proto(#[from] ProtoError),
}

impl GrpcWebError {
    pub fn is_auth_failure(&self) -> bool {
        matches!(self, Self::Grpc { status, .. } if status.is_auth_failure())
    }
}

/// Encode a single protobuf payload into a gRPC-Web 5-byte-prefixed data frame.
pub fn encode_data_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(DATA_FRAME_FLAG);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Parse all data and trailer frames from a complete gRPC-Web response body,
/// requiring an explicit, valid `grpc-status: 0` trailer frame.
pub fn parse_frames<T: ProtoDecode>(body: &[u8]) -> Result<Vec<T>, GrpcWebError> {
    let mut decoder = FrameDecoder::new(MAX_GRPC_WEB_FRAME_BYTES);
    decoder.push(body);
    let mut messages = Vec::new();
    let mut saw_ok_status = false;
    while let Some(frame) = decoder.next_frame()? {
        match frame {
            DecodedFrame::Data(bytes) => {
                messages.push(T::decode(&bytes)?);
            }
            DecodedFrame::Trailer(block) => {
                if check_trailer_block(&block)? == Some(GrpcStatus::Ok) {
                    saw_ok_status = true;
                }
            }
        }
    }
    if decoder.has_trailing_bytes() {
        return Err(GrpcWebError::Framing("truncated gRPC-Web frame".into()));
    }
    if !saw_ok_status {
        return Err(GrpcWebError::Framing(
            "missing gRPC-Web grpc-status trailer".into(),
        ));
    }
    Ok(messages)
}

/// Parse an HTTP/1-style trailer block (`grpc-status:0\r\ngrpc-message:...`).
pub fn check_trailer_block(block: &str) -> Result<Option<GrpcStatus>, GrpcWebError> {
    let mut status: Option<&str> = None;
    let mut message: Option<&str> = None;

    for raw_line in block.split('\n') {
        let line = raw_line.trim_matches(|ch| ch == '\r' || ch == ' ');
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("grpc-status") {
            status = Some(value);
        } else if name.eq_ignore_ascii_case("grpc-message") {
            message = Some(value);
        }
    }

    check_grpc_status_headers(status, message)
}

fn check_grpc_status_headers(
    status: Option<&str>,
    message: Option<&str>,
) -> Result<Option<GrpcStatus>, GrpcWebError> {
    let Some(raw_status) = status.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let Ok(code) = raw_status.parse::<i32>() else {
        return Err(GrpcWebError::Framing(format!(
            "invalid grpc-status header value: {raw_status}"
        )));
    };
    if code == 0 {
        return Ok(Some(GrpcStatus::Ok));
    }
    let decoded_message = match message {
        Some(raw) if !raw.is_empty() => urlencoding::decode(raw)
            .map(|cow| cow.into_owned())
            .unwrap_or_else(|_| raw.to_string()),
        _ => String::new(),
    };
    Err(GrpcWebError::Grpc {
        status: GrpcStatus::from_code(code),
        message: decoded_message,
    })
}

fn header_str<'a>(headers: &'a header::HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Incremental gRPC-Web frame decoder for long-lived server-streaming responses.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: BytesMut,
    max_frame_bytes: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecodedFrame {
    Data(Bytes),
    Trailer(String),
}

impl FrameDecoder {
    pub fn new(max_frame_bytes: usize) -> Self {
        Self {
            buf: BytesMut::new(),
            max_frame_bytes,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    pub fn next_frame(&mut self) -> Result<Option<DecodedFrame>, GrpcWebError> {
        if self.buf.len() < 5 {
            return Ok(None);
        }
        let flags = self.buf[0];
        if flags != DATA_FRAME_FLAG && flags != TRAILER_FRAME_FLAG {
            return Err(GrpcWebError::Framing(format!(
                "unsupported gRPC-Web frame flags: 0x{flags:02x}"
            )));
        }
        let length =
            u32::from_be_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]) as usize;
        if length > self.max_frame_bytes {
            return Err(GrpcWebError::Framing(format!(
                "gRPC-Web frame length {length} exceeds maximum {}",
                self.max_frame_bytes
            )));
        }
        if self.buf.len() < 5 + length {
            return Ok(None);
        }
        self.buf.advance(5);
        let payload = self.buf.split_to(length).freeze();
        if (flags & TRAILER_FRAME_FLAG) == TRAILER_FRAME_FLAG {
            let text = String::from_utf8_lossy(&payload).into_owned();
            Ok(Some(DecodedFrame::Trailer(text)))
        } else {
            Ok(Some(DecodedFrame::Data(payload)))
        }
    }

    pub fn has_trailing_bytes(&self) -> bool {
        !self.buf.is_empty()
    }
}

/// An open server-streaming gRPC-Web response whose HTTP headers already
/// succeeded (HTTP 200 and no non-zero `grpc-status` header).
pub struct GrpcWebStream<T> {
    response: reqwest::Response,
    decoder: FrameDecoder,
    finished: bool,
    _marker: std::marker::PhantomData<T>,
}

impl<T: ProtoDecode> GrpcWebStream<T> {
    pub async fn next_message(&mut self) -> Result<Option<T>, GrpcWebError> {
        loop {
            if self.finished {
                return Ok(None);
            }
            if let Some(frame) = self.decoder.next_frame()? {
                match frame {
                    DecodedFrame::Data(bytes) => {
                        return Ok(Some(T::decode(&bytes)?));
                    }
                    DecodedFrame::Trailer(block) => {
                        self.finished = true;
                        check_trailer_block(&block)?;
                        return Ok(None);
                    }
                }
            }
            match self.response.chunk().await? {
                Some(chunk) => self.decoder.push(&chunk),
                None => {
                    self.finished = true;
                    if self.decoder.has_trailing_bytes() {
                        return Err(GrpcWebError::Framing(
                            "gRPC-Web stream ended mid-frame".into(),
                        ));
                    }
                    return Ok(None);
                }
            }
        }
    }
}

/// Shared pooled gRPC-Web channel backed by two `reqwest::Client`s:
/// - `unary_client`: bounded request timeout (`UNARY_TIMEOUT`).
/// - `stream_client`: `connect_timeout(STREAM_CONNECT_TIMEOUT)` with no total
///   body timeout so endless `PushMessage` streams stay alive indefinitely.
#[derive(Clone)]
pub struct GrpcWebChannel {
    base_url: String,
    unary_client: Client,
    stream_client: Client,
}

impl GrpcWebChannel {
    pub fn new(base_url: impl Into<String>) -> Result<Self, GrpcWebError> {
        let base_url = base_url.into().trim().trim_end_matches('/').to_string();
        let parsed = reqwest::Url::parse(&base_url)
            .map_err(|error| GrpcWebError::InvalidUrl(error.to_string()))?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(GrpcWebError::InvalidUrl(
                "URL must be a plain http(s) origin without credentials, query, or fragment".into(),
            ));
        }

        let unary_client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(STREAM_CONNECT_TIMEOUT)
            .timeout(UNARY_TIMEOUT)
            .build()?;
        let stream_client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(STREAM_CONNECT_TIMEOUT)
            .build()?;

        Ok(Self {
            base_url,
            unary_client,
            stream_client,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn build_request(
        &self,
        client: &Client,
        service: &str,
        method: &str,
        payload: &[u8],
        bearer_token: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let url = format!("{}/{}/{}", self.base_url, service, method);
        let framed = encode_data_frame(payload);
        let mut req = client
            .post(url)
            .header(header::CONTENT_TYPE, GRPC_WEB_CONTENT_TYPE)
            .header(header::ACCEPT, GRPC_WEB_CONTENT_TYPE)
            .header("grpc-accept-encoding", "identity")
            .header("x-grpc-web", "1")
            .body(framed);
        if let Some(token) = bearer_token.filter(|t| !t.is_empty()) {
            req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        req
    }

    pub async fn unary<Req, Rep>(
        &self,
        service: &str,
        method: &str,
        request: &Req,
        bearer_token: Option<&str>,
    ) -> Result<Rep, GrpcWebError>
    where
        Req: ProtoEncode,
        Rep: ProtoDecode,
    {
        let mut reply: Option<Rep> = None;
        self.server_stream_for_each(
            service,
            method,
            request,
            bearer_token,
            MAX_FINITE_STREAM_BYTES,
            |msg: Rep| {
                if reply.is_some() {
                    return Err(GrpcWebError::Framing(format!(
                        "{service}/{method} returned multiple messages for unary RPC."
                    )));
                }
                reply = Some(msg);
                Ok(())
            },
        )
        .await?;
        reply.ok_or_else(|| GrpcWebError::Grpc {
            status: GrpcStatus::Internal,
            message: format!("{service}/{method} returned no message."),
        })
    }

    pub async fn server_stream_collect<Req, Rep>(
        &self,
        service: &str,
        method: &str,
        request: &Req,
        bearer_token: Option<&str>,
    ) -> Result<Vec<Rep>, GrpcWebError>
    where
        Req: ProtoEncode,
        Rep: ProtoDecode,
    {
        let mut replies = Vec::new();
        self.server_stream_for_each(
            service,
            method,
            request,
            bearer_token,
            MAX_FINITE_STREAM_BYTES,
            |msg| {
                replies.push(msg);
                Ok(())
            },
        )
        .await?;
        Ok(replies)
    }

    /// Incrementally stream and decode a finite server-streaming RPC without
    /// buffering the entire HTTP body, enforcing both per-frame and cumulative
    /// response-size caps and requiring an explicit valid final `grpc-status`.
    pub async fn server_stream_for_each<Req, Rep, F>(
        &self,
        service: &str,
        method: &str,
        request: &Req,
        bearer_token: Option<&str>,
        max_total_bytes: usize,
        mut on_message: F,
    ) -> Result<(), GrpcWebError>
    where
        Req: ProtoEncode,
        Rep: ProtoDecode,
        F: FnMut(Rep) -> Result<(), GrpcWebError>,
    {
        let payload = request.encode();
        let mut response = self
            .build_request(&self.unary_client, service, method, &payload, bearer_token)
            .send()
            .await?;

        // A gRPC failure (or trailers-only OK) may arrive as HTTP response headers.
        let header_status = check_grpc_status_headers(
            header_str(response.headers(), "grpc-status"),
            header_str(response.headers(), "grpc-message"),
        )?;

        let status = response.status();
        if !status.is_success() {
            let body = response.bytes().await.unwrap_or_default();
            let preview = String::from_utf8_lossy(&body[..body.len().min(256)]).into_owned();
            return Err(GrpcWebError::HttpStatus {
                status: status.as_u16(),
                body: preview,
            });
        }

        let mut decoder = FrameDecoder::new(MAX_GRPC_WEB_FRAME_BYTES);
        let mut total_bytes: usize = 0;
        let mut saw_ok_status = header_status == Some(GrpcStatus::Ok);
        let mut saw_trailer_frame = false;

        while let Some(chunk) = response.chunk().await? {
            total_bytes = total_bytes.saturating_add(chunk.len());
            if total_bytes > max_total_bytes {
                return Err(GrpcWebError::Framing(format!(
                    "{service}/{method} response exceeded maximum {max_total_bytes} bytes"
                )));
            }
            decoder.push(&chunk);
            while let Some(frame) = decoder.next_frame()? {
                match frame {
                    DecodedFrame::Data(bytes) => {
                        if saw_trailer_frame {
                            return Err(GrpcWebError::Framing(
                                "unexpected data frame after gRPC-Web trailer".into(),
                            ));
                        }
                        on_message(Rep::decode(&bytes)?)?;
                    }
                    DecodedFrame::Trailer(block) => {
                        saw_trailer_frame = true;
                        if check_trailer_block(&block)? == Some(GrpcStatus::Ok) {
                            saw_ok_status = true;
                        }
                    }
                }
            }
        }

        if decoder.has_trailing_bytes() {
            return Err(GrpcWebError::Framing("truncated gRPC-Web frame".into()));
        }
        if !saw_ok_status {
            return Err(GrpcWebError::Framing(
                "missing gRPC-Web grpc-status trailer".into(),
            ));
        }
        Ok(())
    }

    /// Open a streaming RPC and return ONLY after HTTP response headers succeed
    /// (`200 OK` and no failed `grpc-status` header) within [`STREAM_HEADER_TIMEOUT`].
    pub async fn open_stream<Req, Rep>(
        &self,
        service: &str,
        method: &str,
        request: &Req,
        bearer_token: Option<&str>,
    ) -> Result<GrpcWebStream<Rep>, GrpcWebError>
    where
        Req: ProtoEncode,
        Rep: ProtoDecode,
    {
        self.open_stream_with_header_timeout(
            service,
            method,
            request,
            bearer_token,
            STREAM_HEADER_TIMEOUT,
        )
        .await
    }

    pub async fn open_stream_with_header_timeout<Req, Rep>(
        &self,
        service: &str,
        method: &str,
        request: &Req,
        bearer_token: Option<&str>,
        header_timeout: Duration,
    ) -> Result<GrpcWebStream<Rep>, GrpcWebError>
    where
        Req: ProtoEncode,
        Rep: ProtoDecode,
    {
        let payload = request.encode();
        let response = tokio::time::timeout(
            header_timeout,
            self.build_request(&self.stream_client, service, method, &payload, bearer_token)
                .send(),
        )
        .await
        .map_err(|_| {
            GrpcWebError::Timeout(format!(
                "timed out waiting for {service}/{method} response headers"
            ))
        })??;

        let header_status = check_grpc_status_headers(
            header_str(response.headers(), "grpc-status"),
            header_str(response.headers(), "grpc-message"),
        )?;

        let status = response.status();
        if !status.is_success() {
            let body = tokio::time::timeout(header_timeout, response.text())
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            return Err(GrpcWebError::HttpStatus {
                status: status.as_u16(),
                body: body.chars().take(256).collect(),
            });
        }

        Ok(GrpcWebStream {
            response,
            decoder: FrameDecoder::new(MAX_GRPC_WEB_FRAME_BYTES),
            finished: header_status == Some(GrpcStatus::Ok),
            _marker: std::marker::PhantomData,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{CloudDriveSystemInfo, ProtoWriter};

    fn make_trailer_frame(trailers: &str) -> Vec<u8> {
        let bytes = trailers.as_bytes();
        let mut out = Vec::with_capacity(5 + bytes.len());
        out.push(TRAILER_FRAME_FLAG);
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(bytes);
        out
    }

    #[test]
    fn encodes_and_parses_data_and_ok_trailer_frames() {
        let mut w = ProtoWriter::new();
        w.write_bool(1, true);
        w.write_string(2, "tester");
        w.write_bool(3, true);
        let payload = w.into_bytes();

        let mut body = encode_data_frame(&payload);
        body.extend_from_slice(&make_trailer_frame("grpc-status:0\r\n"));

        let parsed: Vec<CloudDriveSystemInfo> = parse_frames(&body).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].user_name, "tester");
    }

    #[test]
    fn parses_percent_encoded_grpc_error_from_trailer() {
        let mut body = Vec::new();
        body.extend_from_slice(&make_trailer_frame(
            "grpc-status:16\r\ngrpc-message:Invalid%20token%21\r\n",
        ));

        let err = parse_frames::<CloudDriveSystemInfo>(&body).unwrap_err();
        assert!(err.is_auth_failure());
        match err {
            GrpcWebError::Grpc { status, message } => {
                assert_eq!(status, GrpcStatus::Unauthenticated);
                assert_eq!(message, "Invalid token!");
            }
            other => panic!("expected Grpc error, got {other:?}"),
        }
    }

    #[test]
    fn frame_decoder_handles_arbitrary_chunk_splits_and_enforces_max_size() {
        let frame1 = encode_data_frame(b"hello");
        let frame2 = make_trailer_frame("grpc-status:0\r\n");
        let mut wire = Vec::new();
        wire.extend_from_slice(&frame1);
        wire.extend_from_slice(&frame2);

        let mut dec = FrameDecoder::new(1024);
        let mut frames = Vec::new();
        for chunk in wire.chunks(2) {
            dec.push(chunk);
            while let Some(frame) = dec.next_frame().unwrap() {
                frames.push(frame);
            }
        }
        assert_eq!(
            frames,
            vec![
                DecodedFrame::Data(Bytes::from_static(b"hello")),
                DecodedFrame::Trailer("grpc-status:0\r\n".to_string()),
            ]
        );
        assert!(!dec.has_trailing_bytes());

        // Frame larger than limit is rejected immediately before allocation.
        let mut oversized = FrameDecoder::new(64);
        let mut bad_header = [0u8; 5];
        bad_header[0] = DATA_FRAME_FLAG;
        bad_header[1..5].copy_from_slice(&(65u32).to_be_bytes());
        oversized.push(&bad_header);
        assert!(matches!(
            oversized.next_frame(),
            Err(GrpcWebError::Framing(_))
        ));
    }

    #[test]
    fn parse_frames_rejects_missing_or_malformed_grpc_status() {
        // Empty body without any grpc-status trailer must fail.
        assert!(matches!(
            parse_frames::<CloudDriveSystemInfo>(&[]),
            Err(GrpcWebError::Framing(_))
        ));

        // Data frame without trailing grpc-status must fail.
        let mut w = ProtoWriter::new();
        w.write_bool(1, true);
        let data_only = encode_data_frame(&w.into_bytes());
        assert!(matches!(
            parse_frames::<CloudDriveSystemInfo>(&data_only),
            Err(GrpcWebError::Framing(_))
        ));

        // Non-integer grpc-status must fail.
        let bad_status = make_trailer_frame("grpc-status:not-a-number\r\n");
        assert!(matches!(
            parse_frames::<CloudDriveSystemInfo>(&bad_status),
            Err(GrpcWebError::Framing(_))
        ));
    }

    #[tokio::test]
    async fn open_stream_times_out_when_server_stalls_before_headers() {
        let state = crate::test_mock::MockState::new();
        state
            .push_header_delay_ms
            .store(300, std::sync::atomic::Ordering::SeqCst);
        let server = crate::test_mock::MockServer::start(state).await;
        let channel = GrpcWebChannel::new(&server.url).unwrap();
        let err = channel
            .open_stream_with_header_timeout::<crate::proto::EmptyRequest, crate::proto::CloudDrivePushMessage>(
                "clouddrive.CloudDriveFileSrv",
                "PushMessage",
                &crate::proto::EmptyRequest,
                Some("valid-api-token"),
                Duration::from_millis(50),
            )
            .await
            .err()
            .expect("stalled headers must time out");
        assert!(matches!(err, GrpcWebError::Timeout(_)), "got {err:?}");
    }

    #[test]
    fn frame_decoder_rejects_compressed_and_reserved_flag_bits() {
        for raw in [
            vec![0x01, 0x00, 0x00, 0x00, 0x02, 0x1f, 0x8b],
            vec![0x81, 0x00, 0x00, 0x00, 0x02, 0x1f, 0x8b],
            vec![0x42, 0x00, 0x00, 0x00, 0x00],
        ] {
            let mut dec = FrameDecoder::new(1024);
            dec.push(&raw);
            assert!(
                matches!(dec.next_frame(), Err(GrpcWebError::Framing(_))),
                "invalid gRPC-Web flags 0x{:02x} must fail framing validation",
                raw[0]
            );
        }
    }

    #[tokio::test]
    async fn grpc_web_channel_does_not_follow_http_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let capture_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let capture_addr = capture_listener.local_addr().unwrap();
        let captured = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let captured_flag = std::sync::Arc::clone(&captured);
        let capture_task = tokio::spawn(async move {
            if let Ok((mut stream, _)) = capture_listener.accept().await {
                captured_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await;
            }
        });

        let redirect_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_addr = redirect_listener.local_addr().unwrap();
        let redirect_task = tokio::spawn(async move {
            if let Ok((mut stream, _)) = redirect_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{capture_addr}/steal\r\nContent-Length: 0\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let channel = GrpcWebChannel::new(format!("http://{redirect_addr}")).unwrap();
        let err = channel
            .unary::<crate::proto::EmptyRequest, crate::proto::CloudDriveSystemInfo>(
                "clouddrive.CloudDriveFileSrv",
                "GetSystemInfo",
                &crate::proto::EmptyRequest,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, GrpcWebError::HttpStatus { status: 307, .. }),
            "redirect must fail immediately with HttpStatus(307), got {err:?}"
        );
        assert!(
            !captured.load(std::sync::atomic::Ordering::SeqCst),
            "gRPC-Web client must NEVER follow redirects or replay POST body cross-origin"
        );
        redirect_task.abort();
        capture_task.abort();
    }
}
