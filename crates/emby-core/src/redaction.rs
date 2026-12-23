use std::borrow::Cow;
use std::io::{self, Write};
use std::sync::LazyLock;

use regex::Regex;

macro_rules! pattern {
    ($source:expr) => {{
        static RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new($source).ok());
        RE.as_ref()
    }};
}

fn might_contain_secret(input: &str) -> bool {
    const PATH: &[u8] = b"/auth/keys/";
    input.contains([':', '='])
        || (input.contains('/')
            && input
                .as_bytes()
                .windows(PATH.len())
                .any(|s| s.eq_ignore_ascii_case(PATH)))
}

pub fn redact_log_text(input: &str) -> Cow<'_, str> {
    if !might_contain_secret(input) {
        return Cow::Borrowed(input);
    }

    let mut text = Cow::Borrowed(input);
    macro_rules! mask {
        ($source:expr, $replacement:literal $(,)?) => {
            // Never emit a partially redacted line if a pattern fails to compile.
            let Some(regex) = pattern!($source) else {
                return Cow::Borrowed("[REDACTED]");
            };
            if let Cow::Owned(next) = regex.replace_all(&text, $replacement) {
                text = Cow::Owned(next);
            }
        };
    }

    mask!(
        r#"(?i)\b((?:https?|rtmps?|rtsps?|postgres(?:ql)?|rediss?|socks5h?|ftp)://)[^/\s@'"]*:[^/\s@'"]*@"#,
        "${1}***@"
    );
    mask!(r#"(?i)(/Auth/Keys/)[^/\s?&#'"]+"#, "${1}[REDACTED]");
    mask!(r"(?i)\b((?:Set-)?Cookie\s*:\s*)[^\r\n]+", "${1}[REDACTED]");
    mask!(
        r#"(?i)\b(Authorization\s*[:=]\s*(?:Bearer|Basic)\s+)[^\s,;'"&]+"#,
        "${1}[REDACTED]"
    );
    mask!(
        r#"(?i)\b(X-(?:Emby|MediaBrowser)-Token\s*:\s*)[^\s,;'"&]+"#,
        "${1}[REDACTED]"
    );
    mask!(
        r#"(?i)\b(Token\s*=\s*)"(?:\\.|[^"\\])*""#,
        r#"${1}"[REDACTED]""#
    );
    mask!(r#"(?i)\b(Token\s*=\s*)[^\s,;'"&#<>)]+"#, "${1}[REDACTED]");
    mask!(
        concat!(
            r"(?i)([?&](?:api(?:_|%5f)key|x-emby-token|x-mediabrowser-token|token|",
            r"(?:access|refresh)(?:_|%5f)token|password|pw|newpw|pin|secret|client(?:_|%5f)secret|",
            r"sign|signature|x-amz-signature|x-amz-credential|x-amz-security-token|",
            r##"auth|key|k|cookie)=)[^&\s'"#<>)]*"##
        ),
        "${1}[REDACTED]"
    );
    mask!(
        r#"((?:^|[\s;,"'])(?:UID|CID|SEID|KID)=)[^;\s,"']+"#,
        "${1}[REDACTED]"
    );
    mask!(
        concat!(
            r#"(?i)("(?:api_?key|access_?token|refresh_?token|password|pw|new_?pw|current_?pw|"#,
            r"secret|client_?secret|cookie|authorization|x-emby-token|x-mediabrowser-token|",
            r#"tmdb_?api_?key|webhook_?secret)"\s*:\s*)"(?:\\.|[^"\\])*""#
        ),
        r#"${1}"[REDACTED]""#
    );
    // Cookie headers have already been masked, so only match cookie= here.
    mask!(
        concat!(
            r"(?i)((?:^|[\s,({\[;])(?:(?:password|pw|api_key|access_token|refresh_token|",
            r#"secret|x_emby_token)\s*[:=]|cookie\s*=)\s*)(?:"(?:\\.|[^"\\])*"|[^\s,;'"&})\]]+)"#
        ),
        "${1}[REDACTED]"
    );
    text
}

const MAX_LINE_BUFFER_BYTES: usize = 256 * 1024;
const OVERLAP: usize = 512;

fn safe_prefix(buf: &[u8]) -> Option<usize> {
    // Leave any incomplete UTF-8 character for the next write.
    let text = match std::str::from_utf8(buf) {
        Ok(text) => text,
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&buf[..e.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    let target = text.len() - OVERLAP;
    // Only capture whitespace outside cookies, quotes and multi-word assignments.
    let boundaries = pattern!(
        r#"(?i)\bcookie\s*:.*|"(?:\\.|[^"\\])*(?:"|\\?\z)|\s*[:=]\s*(?:(?:bearer|basic)\s+)?|(\s+)"#
    )?;
    let mut split = None;
    for space in boundaries.captures_iter(text).filter_map(|c| c.get(1)) {
        if space.end() == text.len() {
            break;
        }
        if space.end() > target {
            return split.or(Some(space.end()));
        }
        split = Some(space.end());
    }
    if split.is_none() && !might_contain_secret(text) && !text.contains(char::is_whitespace) {
        return Some(text.floor_char_boundary(target));
    }
    split
}

pub struct RedactingLineWriter<W: Write> {
    inner: W,
    buf: Vec<u8>,
    suppress_tail: bool,
}

impl<W: Write> RedactingLineWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            suppress_tail: false,
        }
    }

    fn emit(&mut self, count: usize) -> io::Result<()> {
        if count > 0 {
            let text = String::from_utf8_lossy(&self.buf[..count]);
            self.inner.write_all(redact_log_text(&text).as_bytes())?;
            self.buf.drain(..count);
        }
        Ok(())
    }

    fn append(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() && !self.suppress_tail {
            if self.buf.len() == MAX_LINE_BUFFER_BYTES {
                let Some(n) = safe_prefix(&self.buf) else {
                    // Never forward the unrecognizable suffix of an unbounded secret.
                    self.inner.write_all(b"[REDACTED]")?;
                    self.buf.clear();
                    self.suppress_tail = true;
                    break;
                };
                self.emit(n)?;
            }
            let n = bytes.len().min(MAX_LINE_BUFFER_BYTES - self.buf.len());
            self.buf.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
        }
        Ok(())
    }
}

impl<W: Write> Write for RedactingLineWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        for chunk in buf.split_inclusive(|&b| b == b'\n') {
            self.append(chunk)?;
            if chunk.ends_with(b"\n") {
                if self.suppress_tail {
                    self.inner.write_all(b"\n")?;
                    self.suppress_tail = false;
                } else {
                    self.emit(self.buf.len())?;
                }
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.emit(self.buf.len())?;
        self.inner.flush()
    }
}

impl<W: Write> Drop for RedactingLineWriter<W> {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_url_credentials_and_sensitive_query_params() {
        assert_eq!(
            redact_log_text("postgres://linger:secret@127.0.0.1:5432/db"),
            "postgres://***@127.0.0.1:5432/db"
        );
        assert_eq!(
            redact_log_text("redis://:pw@127.0.0.1:6379"),
            "redis://***@127.0.0.1:6379"
        );
        let url = concat!(
            "https://user:pass@cdn.example.com/a.mkv?api_key=k1&X-Emby-Token=t2",
            "&api%5Fkey=k3&sign=s4&X-Amz-Signature=amz5&k=v6&page=2"
        );
        assert_eq!(
            redact_log_text(url),
            concat!(
                "https://***@cdn.example.com/a.mkv?api_key=[REDACTED]&X-Emby-Token=[REDACTED]",
                "&api%5Fkey=[REDACTED]&sign=[REDACTED]&X-Amz-Signature=[REDACTED]",
                "&k=[REDACTED]&page=2"
            )
        );
    }

    #[test]
    fn redacts_api_key_paths_auth_headers_cookies_and_json_fields() {
        for (input, expected) in [
            (
                "/Auth/Keys/top-secret/Delete",
                "/Auth/Keys/[REDACTED]/Delete",
            ),
            ("/emby/Auth/Keys/abc123", "/emby/Auth/Keys/[REDACTED]"),
            (
                "Authorization: Bearer eyJ.abc.def",
                "Authorization: Bearer [REDACTED]",
            ),
            (
                "Authorization: Basic dXNlcjpwYXNz",
                "Authorization: Basic [REDACTED]",
            ),
            ("X-Emby-Token: tok123", "X-Emby-Token: [REDACTED]"),
            (
                "Cookie: UID=u1; CID=c2; SEID=s3; KID=k4",
                "Cookie: [REDACTED]",
            ),
            ("UID=u1; SEID=s3", "UID=[REDACTED]; SEID=[REDACTED]"),
            (
                r#"{"password":"p1","api_key":"k1","tmdb_api_key":"t1","webhook_secret":"w1"}"#,
                concat!(
                    r#"{"password":"[REDACTED]","api_key":"[REDACTED]","#,
                    r#""tmdb_api_key":"[REDACTED]","webhook_secret":"[REDACTED]"}"#
                ),
            ),
            (
                "password=p1 api_key=k2",
                "password=[REDACTED] api_key=[REDACTED]",
            ),
        ] {
            assert_eq!(redact_log_text(input), expected, "input: {input}");
        }
    }

    #[test]
    fn redaction_preserves_benign_logs_and_mediabrowser_client_metadata() {
        let benign = concat!(
            "2026-12-23T12:00:00Z INFO emby_server: Scanning /media/电影/千与千寻 (2001)/",
            "item_id=550e8400-e29b-41d4-a716-446655440000 display_key=primary"
        );
        assert!(matches!(redact_log_text(benign), Cow::Borrowed(s) if s == benign));

        let auth =
            r#"Authorization: MediaBrowser Client="Infuse", Device="AppleTV", Token="secret-tok""#;
        assert_eq!(
            redact_log_text(auth),
            r#"Authorization: MediaBrowser Client="Infuse", Device="AppleTV", Token="[REDACTED]""#
        );
    }

    #[test]
    fn redacting_line_writer_handles_chunk_splits_and_oversized_lines() -> io::Result<()> {
        let mut writer = RedactingLineWriter::new(Vec::new());
        writer.write_all(b"GET /Items?api_")?;
        writer.write_all(b"key=supersecret&limit=10\n")?;
        assert_eq!(
            writer.inner.as_slice(),
            b"GET /Items?api_key=[REDACTED]&limit=10\n"
        );

        // Place the 256 KiB boundary between "huge_" and "secret".
        const LIMIT: usize = 256 * 1024;
        let prefix = "x".repeat(LIMIT - " api_key=huge_".len());
        let line = format!("{prefix} api_key=huge_secret");
        for explicit_flush in [true, false] {
            let mut output = Vec::new();
            {
                let mut writer = RedactingLineWriter::new(&mut output);
                writer.write_all(line.as_bytes())?;
                assert!(
                    writer.inner.len() >= line.len() - LIMIT,
                    "more than 256 KiB retained before flush or drop"
                );
                if explicit_flush {
                    writer.flush()?;
                    assert!(writer.inner.ends_with(b" api_key=[REDACTED]"));
                }
            }
            assert!(output.starts_with(prefix.as_bytes()));
            assert_eq!(&output[prefix.len()..], b" api_key=[REDACTED]");
        }
        Ok(())
    }
}
