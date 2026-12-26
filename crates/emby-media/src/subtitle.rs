//! Subtitle format conversion utilities.
//!
//! Supports conversion between SRT, ASS/SSA, and WebVTT formats.
//! All conversions preserve timestamps and text content.

use emby_core::error::{AppError, AppResult};

use crate::command::HlsClock;

/// Supported subtitle formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleFormat {
    Srt,
    Ass,
    Vtt,
}

impl SubtitleFormat {
    /// Detect format from file extension.
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.trim().to_ascii_lowercase().as_str() {
            "srt" | "subrip" => Some(Self::Srt),
            "ass" | "ssa" => Some(Self::Ass),
            "vtt" | "webvtt" => Some(Self::Vtt),
            _ => None,
        }
    }

    pub fn mime_type(&self) -> &'static str {
        match self {
            Self::Srt => "text/plain",
            Self::Ass => "text/x-ssa",
            Self::Vtt => "text/vtt",
        }
    }

    /// Cache extension, FFmpeg subtitle encoder and muxer.
    pub fn ffmpeg_output(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Vtt => ("vtt", "webvtt", "webvtt"),
            Self::Srt => ("srt", "srt", "srt"),
            Self::Ass => ("ass", "ass", "ass"),
        }
    }
}

/// Whitelist for external originals. Only formats recognized by
/// SubtitleFormat are also eligible for conversion.
fn original_extension(ext: &str) -> Option<&'static str> {
    match ext.trim().to_ascii_lowercase().as_str() {
        "ssa" => Some("ssa"),
        "sub" => Some("sub"),
        "ttml" => Some("ttml"),
        "smi" | "sami" => Some("smi"),
        _ => SubtitleFormat::from_extension(ext).map(|format| format.ffmpeg_output().0),
    }
}

pub fn embedded_delivery_extension(codec: &str) -> Option<&'static str> {
    match codec.trim().to_ascii_lowercase().as_str() {
        "mov_text" | "text" => Some("srt"),
        "ssa" => Some("ssa"),
        _ => SubtitleFormat::from_extension(codec).map(|format| format.ffmpeg_output().0),
    }
}

pub fn delivery_extension(
    codec: Option<&str>,
    path: Option<&str>,
    external: bool,
) -> Option<&'static str> {
    if let Some(path) = path.filter(|path| !path.is_empty()) {
        return file_extension(path);
    }
    if external {
        return None;
    }
    embedded_delivery_extension(codec?)
}

fn file_extension(path: &str) -> Option<&'static str> {
    original_extension(std::path::Path::new(path).extension()?.to_str()?)
}

pub fn subtitle_mime(extension: &str) -> &'static str {
    match original_extension(extension) {
        Some("ttml") => "application/ttml+xml",
        Some("smi") => "application/x-sami",
        _ => SubtitleFormat::from_extension(extension)
            .map(|format| format.mime_type())
            .unwrap_or("text/plain"),
    }
}

fn subtitle_text(data: &[u8]) -> AppResult<&str> {
    std::str::from_utf8(data)
        .map_err(|_| AppError::ValidationError("Subtitle conversion requires UTF-8".into()))
}

/// A known original can be sent unchanged, including non-UTF-8 originals.
/// Cross-format requests must have both a parser and a renderer.
pub fn convert_file(data: Vec<u8>, path: &str, requested: &str) -> AppResult<Vec<u8>> {
    let unsupported =
        || AppError::ValidationError(format!("Unsupported subtitle conversion to {requested}"));
    let source = file_extension(path).ok_or_else(unsupported)?;
    let target = original_extension(requested).ok_or_else(unsupported)?;
    if source == target {
        return Ok(data);
    }
    let from = SubtitleFormat::from_extension(source).ok_or_else(unsupported)?;
    let to = SubtitleFormat::from_extension(target).ok_or_else(unsupported)?;
    convert(subtitle_text(&data)?, from, to).map(String::into_bytes)
}

/// A half-open HLS presentation window, bounded by the selected source.
#[derive(Debug, Clone, Copy)]
pub struct HlsSubtitleSegment {
    start_ms: u64,
    end_ms: u64,
    clock: HlsClock,
}

impl HlsSubtitleSegment {
    pub fn at_clock(
        index: u64,
        length_seconds: i32,
        runtime_ticks: i64,
        clock: HlsClock,
    ) -> Option<Self> {
        let duration_ms = u64::try_from(length_seconds).ok()? * 1_000;
        let start_ms = clock
            .local_ms
            .checked_add(index.checked_mul(duration_ms)?)?;
        let runtime_ms = u64::try_from(runtime_ticks).ok()?.div_ceil(10_000);
        if duration_ms == 0 || start_ms >= runtime_ms {
            return None;
        }
        Some(Self {
            start_ms,
            end_ms: (start_ms + duration_ms).min(runtime_ms),
            clock,
        })
    }

    pub fn render_file(self, path: &str, data: &[u8]) -> AppResult<Vec<u8>> {
        Ok(IndexedSubtitleCues::parse(path, data)?.render(self))
    }
}

/// Sorted starts plus prefix maximum ends allow cues spanning segment boundaries.
pub struct IndexedSubtitleCues {
    cues: Vec<SubtitleCue>,
    prefix_max_end: Vec<u64>,
}

impl IndexedSubtitleCues {
    pub fn parse(path: &str, data: &[u8]) -> AppResult<Self> {
        let mut cues = parse_file_cues(path, data)?;
        cues.retain(|cue| cue.start_ms < cue.end_ms);
        cues.sort_by(|a, b| {
            a.start_ms
                .cmp(&b.start_ms)
                .then_with(|| a.index.cmp(&b.index))
        });
        let mut prefix_max_end = Vec::with_capacity(cues.len());
        let mut running_max = 0_u64;
        for cue in &cues {
            running_max = running_max.max(cue.end_ms);
            prefix_max_end.push(running_max);
        }
        Ok(Self {
            cues,
            prefix_max_end,
        })
    }

    pub fn approx_bytes(&self) -> usize {
        self.cues
            .iter()
            .map(|c| std::mem::size_of::<SubtitleCue>() + c.text.len())
            .sum::<usize>()
            .saturating_add(self.prefix_max_end.len() * std::mem::size_of::<u64>())
            .max(64)
    }

    pub fn render(&self, window: HlsSubtitleSegment) -> Vec<u8> {
        let Self {
            cues,
            prefix_max_end,
        } = self;
        let upper = cues.partition_point(|cue| cue.start_ms < window.end_ms);
        let lower = prefix_max_end[..upper].partition_point(|&max_end| max_end <= window.start_ms);
        let mut matched: Vec<&SubtitleCue> = cues[lower..upper]
            .iter()
            .filter(|cue| cue.end_ms > window.start_ms)
            .collect();
        if matched.len() > 1
            && !matched
                .windows(2)
                .all(|pair| pair[0].index <= pair[1].index)
        {
            matched.sort_by_key(|cue| cue.index);
        }

        let header = format!(
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{},LOCAL:{}\n\n",
            window.clock.mpegts,
            format_vtt_timestamp(window.clock.local_ms)
        );
        render_vtt_cues(matched, &header).into_bytes()
    }
}

/// Parse subtitle bytes directly into [`SubtitleCue`]s based on the file extension.
pub fn parse_file_cues(path: &str, data: &[u8]) -> AppResult<Vec<SubtitleCue>> {
    let from = file_extension(path)
        .and_then(SubtitleFormat::from_extension)
        .ok_or_else(|| AppError::ValidationError("Unsupported WebVTT conversion".into()))?;
    parse_cues(subtitle_text(data)?, from)
}

/// A single subtitle cue.
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitleCue {
    /// Cue index (1-based for SRT)
    pub index: usize,
    /// Start time in milliseconds
    pub start_ms: u64,
    /// End time in milliseconds
    pub end_ms: u64,
    /// Text content (may contain HTML-like tags)
    pub text: String,
}

/// Convert subtitle content from one format to another.
pub fn convert(content: &str, from: SubtitleFormat, to: SubtitleFormat) -> AppResult<String> {
    if from == to {
        return Ok(content.to_string());
    }

    let cues = parse_cues(content, from)?;
    let output = match to {
        SubtitleFormat::Srt => render_srt(&cues),
        SubtitleFormat::Ass => render_ass(&cues),
        SubtitleFormat::Vtt => render_vtt(&cues, "WEBVTT\n\n"),
    };

    Ok(output)
}

/// Parse subtitle text in `from` format into normalized [`SubtitleCue`]s.
pub fn parse_cues(content: &str, from: SubtitleFormat) -> AppResult<Vec<SubtitleCue>> {
    match from {
        SubtitleFormat::Srt => parse_srt(content),
        SubtitleFormat::Ass => parse_ass(content),
        SubtitleFormat::Vtt => parse_vtt(content),
    }
}

fn normalize_subtitle_text(content: &str) -> String {
    content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

// Both SRT and WebVTT end a cue at the next blank line or end of input.
fn read_cue_text<'a>(lines: &mut impl Iterator<Item = &'a str>) -> String {
    lines
        .by_ref()
        .take_while(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

// ============================================================
// SRT
// ============================================================

fn parse_srt(content: &str) -> AppResult<Vec<SubtitleCue>> {
    let normalized = normalize_subtitle_text(content);
    let mut cues = Vec::new();
    let mut lines = normalized.lines();

    while let Some(line) = lines.next() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        // Index line
        let index: usize = match line.parse() {
            Ok(n) => n,
            Err(_) => continue,
        };

        // Timestamp line
        let ts_line = match lines.next() {
            Some(l) => l.trim().to_string(),
            None => break,
        };

        let (start_ms, end_ms) = parse_srt_timestamp(&ts_line).map_err(|e| {
            AppError::ValidationError(format!("Invalid SRT timestamp '{ts_line}': {e}"))
        })?;

        cues.push(SubtitleCue {
            index,
            start_ms,
            end_ms,
            text: read_cue_text(&mut lines),
        });
    }

    Ok(cues)
}

fn parse_srt_timestamp(s: &str) -> Result<(u64, u64), String> {
    let (start, end_and_settings) = s
        .split_once("-->")
        .ok_or_else(|| format!("Expected 'start --> end', got: {s}"))?;
    let end = end_and_settings
        .split_ascii_whitespace()
        .next()
        .ok_or_else(|| format!("Missing cue end timestamp: {s}"))?;
    Ok((srt_ts_to_ms(start.trim())?, srt_ts_to_ms(end)?))
}

fn srt_ts_to_ms(s: &str) -> Result<u64, String> {
    // Format: HH:MM:SS,mmm
    let s = s.replace(',', ".");
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 3 {
        return Err(format!("Invalid timestamp: {s}"));
    }
    let h: u64 = parts[0]
        .parse()
        .map_err(|_| format!("Bad hours: {}", parts[0]))?;
    let m: u64 = parts[1]
        .parse()
        .map_err(|_| format!("Bad minutes: {}", parts[1]))?;
    let (seconds, fraction) = parts[2]
        .split_once('.')
        .map_or((parts[2], None), |(seconds, fraction)| {
            (seconds, Some(fraction))
        });
    let sec: u64 = seconds
        .parse()
        .map_err(|_| format!("Bad seconds: {seconds}"))?;
    let ms = fraction
        .map(fraction_to_milliseconds)
        .transpose()?
        .unwrap_or(0);
    checked_timestamp_ms(h, m, sec, ms, &s)
}

fn ms_to_srt_ts(ms: u64) -> String {
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1_000;
    let millis = ms % 1_000;
    format!("{h:02}:{m:02}:{s:02},{millis:03}")
}

fn render_srt(cues: &[SubtitleCue]) -> String {
    cues.iter()
        .enumerate()
        .map(|(i, c)| {
            format!(
                "{}\n{} --> {}\n{}\n",
                i + 1,
                ms_to_srt_ts(c.start_ms),
                ms_to_srt_ts(c.end_ms),
                c.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ============================================================
// WebVTT
// ============================================================

fn parse_vtt(content: &str) -> AppResult<Vec<SubtitleCue>> {
    let normalized = normalize_subtitle_text(content);
    let mut lines = normalized.lines().peekable();

    if lines
        .peek()
        .is_some_and(|line| line.trim_start().starts_with("WEBVTT"))
    {
        lines.next();
        // WebVTT header metadata ends at the first blank line.
        while lines.peek().is_some_and(|line| !line.trim().is_empty()) {
            lines.next();
        }
    }

    let mut cues = Vec::new();
    while let Some(line) = lines.next() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        if is_vtt_metadata_block(line) {
            while lines.peek().is_some_and(|line| !line.trim().is_empty()) {
                lines.next();
            }
            continue;
        }

        // A cue identifier is optional. If this line is not timing information,
        // the following line must be the timing line.
        let timing_line = if line.contains("-->") {
            line
        } else {
            match lines.next() {
                Some(candidate) if candidate.contains("-->") => candidate.trim(),
                _ => continue,
            }
        };
        let (start_ms, end_ms) = parse_vtt_timestamp(timing_line).map_err(|e| {
            AppError::ValidationError(format!("Invalid WebVTT timestamp '{timing_line}': {e}"))
        })?;

        cues.push(SubtitleCue {
            index: cues.len() + 1,
            start_ms,
            end_ms,
            text: read_cue_text(&mut lines),
        });
    }

    Ok(cues)
}

fn is_vtt_metadata_block(line: &str) -> bool {
    ["NOTE", "STYLE", "REGION"].iter().any(|prefix| {
        line == *prefix
            || line
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with([' ', '\t']))
    })
}

fn parse_vtt_timestamp(line: &str) -> Result<(u64, u64), String> {
    let (start, end_and_settings) = line
        .split_once("-->")
        .ok_or_else(|| format!("Expected 'start --> end', got: {line}"))?;
    let end = end_and_settings
        .split_ascii_whitespace()
        .next()
        .ok_or_else(|| "Missing cue end timestamp".to_string())?;
    Ok((vtt_ts_to_ms(start.trim())?, vtt_ts_to_ms(end)?))
}

fn vtt_ts_to_ms(timestamp: &str) -> Result<u64, String> {
    let parts: Vec<&str> = timestamp.split(':').collect();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [minutes, seconds] => (0, parse_time_component(minutes, "minutes")?, *seconds),
        [hours, minutes, seconds] => (
            parse_time_component(hours, "hours")?,
            parse_time_component(minutes, "minutes")?,
            *seconds,
        ),
        _ => return Err(format!("Invalid timestamp: {timestamp}")),
    };

    let (seconds, fraction) = seconds
        .split_once('.')
        .ok_or_else(|| format!("Missing milliseconds: {timestamp}"))?;
    let seconds = parse_time_component(seconds, "seconds")?;
    if minutes > 59 || seconds > 59 {
        return Err(format!("Timestamp component out of range: {timestamp}"));
    }
    let milliseconds = fraction_to_milliseconds(fraction)?;

    checked_timestamp_ms(hours, minutes, seconds, milliseconds, timestamp)
}

fn checked_timestamp_ms(
    hours: u64,
    minutes: u64,
    seconds: u64,
    milliseconds: u64,
    original: &str,
) -> Result<u64, String> {
    if minutes > 59 || seconds > 59 || milliseconds > 999 {
        return Err(format!("Timestamp component out of range: {original}"));
    }
    hours
        .checked_mul(3_600_000)
        .and_then(|value| value.checked_add(minutes * 60_000))
        .and_then(|value| value.checked_add(seconds * 1_000))
        .and_then(|value| value.checked_add(milliseconds))
        .ok_or_else(|| format!("Timestamp is too large: {original}"))
}

fn parse_time_component(value: &str, name: &str) -> Result<u64, String> {
    value
        .parse()
        .map_err(|_| format!("Invalid {name}: {value}"))
}

fn fraction_to_milliseconds(fraction: &str) -> Result<u64, String> {
    if fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("Invalid milliseconds: {fraction}"));
    }
    let digits = &fraction[..fraction.len().min(3)];
    let value: u64 = digits
        .parse()
        .map_err(|_| format!("Invalid milliseconds: {fraction}"))?;
    Ok(match digits.len() {
        1 => value * 100,
        2 => value * 10,
        _ => value,
    })
}

/// Format a millisecond timestamp as WebVTT `HH:MM:SS.mmm`.
pub fn format_vtt_timestamp(ms: u64) -> String {
    ms_to_vtt_ts(ms)
}

fn ms_to_vtt_ts(ms: u64) -> String {
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1_000;
    let millis = ms % 1_000;
    format!("{h:02}:{m:02}:{s:02}.{millis:03}")
}

fn sanitize_vtt_cue_payload(text: &str) -> std::borrow::Cow<'_, str> {
    if text.is_empty() || !text.lines().any(|line| line.trim().is_empty()) {
        std::borrow::Cow::Borrowed(text)
    } else {
        // WebVTT terminates a cue at the first blank line; collapse interior
        // empty lines (e.g. ASS `\N\N`) so multi-paragraph cues stay intact.
        std::borrow::Cow::Owned(
            text.lines()
                .filter(|line| !line.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }
}

/// Render an iterator of [`SubtitleCue`]s into a WebVTT document with `header`.
pub fn render_vtt_cues<'a>(
    cues: impl IntoIterator<Item = &'a SubtitleCue>,
    header: &str,
) -> String {
    let mut out = header.to_owned();
    for (i, c) in cues.into_iter().enumerate() {
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            i + 1,
            ms_to_vtt_ts(c.start_ms),
            ms_to_vtt_ts(c.end_ms),
            sanitize_vtt_cue_payload(&c.text)
        ));
    }
    out
}

fn render_vtt(cues: &[SubtitleCue], header: &str) -> String {
    render_vtt_cues(cues, header)
}

// ============================================================
// ASS/SSA (simplified — strips formatting, preserves text + timing)
// ============================================================

fn strip_ascii_prefix_ignore_case<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    (line.len() >= prefix.len()
        && line.is_char_boundary(prefix.len())
        && line[..prefix.len()].eq_ignore_ascii_case(prefix))
    .then(|| &line[prefix.len()..])
}

const DEFAULT_ASS_EVENT_FORMAT: &[&str] = &[
    "layer", "start", "end", "style", "name", "marginl", "marginr", "marginv", "effect", "text",
];

fn parse_ass(content: &str) -> AppResult<Vec<SubtitleCue>> {
    let normalized = normalize_subtitle_text(content);
    let mut cues = Vec::new();
    let mut in_events = false;
    let mut format_indices: Vec<String> = Vec::new();

    for line in normalized.lines() {
        let line = line.trim();
        if line.eq_ignore_ascii_case("[Events]") {
            in_events = true;
            continue;
        }
        if line.starts_with('[') {
            in_events = false;
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(format) = strip_ascii_prefix_ignore_case(line, "Format:") {
            format_indices = format
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .collect();
            continue;
        }
        if let Some(dialogue) = strip_ascii_prefix_ignore_case(line, "Dialogue:") {
            let active_format: Vec<&str> = if format_indices.is_empty() {
                DEFAULT_ASS_EVENT_FORMAT.to_vec()
            } else {
                format_indices.iter().map(String::as_str).collect()
            };
            let fields: Vec<&str> = dialogue.splitn(active_format.len(), ',').collect();
            let get = |name: &str| -> Option<&str> {
                active_format
                    .iter()
                    .position(|f| *f == name)
                    .and_then(|i| fields.get(i).copied())
            };

            let start = match get("start").and_then(|s| ass_ts_to_ms(s).ok()) {
                Some(v) => v,
                None => continue,
            };
            let end = match get("end").and_then(|s| ass_ts_to_ms(s).ok()) {
                Some(v) => v,
                None => continue,
            };
            let text = get("text").unwrap_or("").to_string();
            // Strip ASS override tags like {\an8}
            let text = strip_ass_tags(&text);

            cues.push(SubtitleCue {
                index: cues.len() + 1,
                start_ms: start,
                end_ms: end,
                text,
            });
        }
    }

    Ok(cues)
}

fn ass_ts_to_ms(s: &str) -> Result<u64, String> {
    // Format: H:MM:SS.cc (centiseconds)
    let parts: Vec<&str> = s.trim().split(':').collect();
    if parts.len() != 3 {
        return Err(format!("Invalid ASS timestamp: {s}"));
    }
    let h: u64 = parts[0].parse().map_err(|_| "bad h".to_string())?;
    let m: u64 = parts[1].parse().map_err(|_| "bad m".to_string())?;
    let (seconds, fraction) = parts[2]
        .split_once('.')
        .map_or((parts[2], None), |(seconds, fraction)| {
            (seconds, Some(fraction))
        });
    let sec: u64 = seconds.parse().map_err(|_| "bad s".to_string())?;
    let milliseconds = fraction
        .map(fraction_to_milliseconds)
        .transpose()?
        .unwrap_or(0);
    checked_timestamp_ms(h, m, sec, milliseconds, s)
}

fn strip_ass_tags(s: &str) -> String {
    // Remove {…} override blocks and \N line breaks
    let mut out = String::new();
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '{' => in_tag = true,
            '}' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("\\N", "\n")
        .replace("\\n", "\n")
        .replace("\\h", " ")
}

fn render_ass(cues: &[SubtitleCue]) -> String {
    let mut out = String::from(
        "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for c in cues {
        out.push_str(&format!(
            "Dialogue: 0,{},{},Default,,0,0,0,,{}\n",
            ms_to_ass_ts(c.start_ms),
            ms_to_ass_ts(c.end_ms),
            c.text.replace('\n', "\\N")
        ));
    }
    out
}

fn ms_to_ass_ts(ms: u64) -> String {
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1_000;
    let cs = (ms % 1_000) / 10;
    format!("{h}:{m:02}:{s:02}.{cs:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_SRT: &str = "1\n00:00:01,000 --> 00:00:03,500\nHello, world!\n\n2\n00:00:05,000 --> 00:00:07,000\nSecond line\n";

    #[test]
    fn hls_segments_keep_absolute_cues_and_one_clock_across_a_seek() {
        let data = b"1\n00:00:01,000 --> 00:00:03,500\nBefore\n\n\
                     2\n00:00:29,500 --> 00:00:34,000\nAcross\n";
        let runtime = 345_000_000;
        for (map, pts) in [(None, 2_700_000), (Some(112_500), 112_500), (Some(0), 0)] {
            let clock = HlsClock::new(Some(30.0), map);
            for index in 0..2 {
                let segment = HlsSubtitleSegment::at_clock(index, 3, runtime, clock).unwrap();
                let bytes = segment.render_file("test.srt", data).unwrap();
                let vtt = std::str::from_utf8(&bytes).unwrap();
                assert!(vtt.starts_with(&format!(
                    "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{pts},LOCAL:00:00:30.000\n\n"
                )));
                assert!(!vtt.contains("Before"));
                assert!(vtt.contains("00:00:29.500 --> 00:00:34.000\nAcross"));
            }
            assert!(HlsSubtitleSegment::at_clock(2, 3, runtime, clock).is_none());
        }
    }

    #[test]
    fn passthrough_formats_cannot_be_relabelled_or_extracted() {
        for ext in ["ttml", "smi", "sami", "sub"] {
            let path = format!("original.{ext}");
            assert!(embedded_delivery_extension(ext).is_none());
            let advertised = delivery_extension(Some(ext), Some(&path), true).unwrap();
            let bytes = vec![0xff, b'x'];
            assert_eq!(
                convert_file(bytes.clone(), &path, advertised).unwrap(),
                bytes
            );
            assert!(matches!(
                convert_file(bytes.clone(), &path, "vtt"),
                Err(AppError::ValidationError(_))
            ));
            assert!(convert_file(bytes, "original.srt", ext).is_err());
        }
        assert!(convert_file(Vec::new(), "unknown.bin", "vtt").is_err());
        assert!(convert_file(Vec::new(), "known.vtt", "unknown").is_err());
    }

    #[test]
    fn srt_roundtrip() {
        let cues = parse_srt(SAMPLE_SRT).unwrap();
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start_ms, 1000);
        assert_eq!(cues[0].end_ms, 3500);
        assert_eq!(cues[0].text, "Hello, world!");
        let rendered = render_srt(&cues);
        let cues2 = parse_srt(&rendered).unwrap();
        assert_eq!(cues, cues2);
    }

    #[test]
    fn srt_to_vtt() {
        let vtt = convert(SAMPLE_SRT, SubtitleFormat::Srt, SubtitleFormat::Vtt).unwrap();
        assert!(vtt.starts_with("WEBVTT"));
        assert!(vtt.contains("00:00:01.000 --> 00:00:03.500"));
        assert!(vtt.contains("Hello, world!"));
    }

    #[test]
    fn vtt_to_srt() {
        let vtt = "WEBVTT\n\n1\n00:00:01.000 --> 00:00:03.500\nHello\n\n";
        let srt = convert(vtt, SubtitleFormat::Vtt, SubtitleFormat::Srt).unwrap();
        assert!(srt.contains("00:00:01,000 --> 00:00:03,500"));
        assert!(srt.contains("Hello"));
    }

    #[test]
    fn vtt_to_srt_preserves_text_punctuation() {
        let vtt = "WEBVTT\n\n00:01.000 --> 00:03.500 align:start\nDr. Mario wins. Really.\n\n";
        let srt = convert(vtt, SubtitleFormat::Vtt, SubtitleFormat::Srt).unwrap();
        assert!(srt.contains("00:00:01,000 --> 00:00:03,500"));
        assert!(srt.contains("Dr. Mario wins. Really."));
    }

    #[test]
    fn vtt_parser_accepts_optional_identifier_and_skips_note_blocks() {
        let vtt = "WEBVTT - test\nKind: captions\n\nNOTE generated metadata\nignore.me\n\ncue-a\n00:00:02.250 --> 00:00:04.000\nVisible text.\n\n";
        let cues = parse_vtt(vtt).unwrap();
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].start_ms, 2_250);
        assert_eq!(cues[0].end_ms, 4_000);
        assert_eq!(cues[0].text, "Visible text.");
    }

    #[test]
    fn timestamp_precision_preserved() {
        let cues = parse_srt(SAMPLE_SRT).unwrap();
        assert_eq!(cues[0].start_ms, 1000);
        assert_eq!(cues[0].end_ms, 3500);
        assert_eq!(cues[1].start_ms, 5000);
        assert_eq!(cues[1].end_ms, 7000);
    }

    #[test]
    fn same_format_returns_unchanged() {
        let result = convert(SAMPLE_SRT, SubtitleFormat::Srt, SubtitleFormat::Srt).unwrap();
        assert_eq!(result, SAMPLE_SRT);
    }

    #[test]
    fn subtitle_timestamps_reject_invalid_components_and_overflow() {
        assert!(srt_ts_to_ms("00:60:00,000").is_err());
        assert!(srt_ts_to_ms("00:00:00,abc").is_err());
        assert!(srt_ts_to_ms("18446744073709:00:00,000").is_err());
        assert!(ass_ts_to_ms("0:00:00.invalid").is_err());
    }

    #[test]
    fn srt_and_ass_strip_utf8_bom_and_ass_hard_spaces() {
        let bom_srt = "\u{feff}1\r\n00:00:01,000 --> 00:00:02,000\r\nFirst cue\r\n\r\n";
        let cues = parse_srt(bom_srt).unwrap();
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].index, 1);
        assert_eq!(cues[0].text, "First cue");

        let bom_ass = "\u{feff}[Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\an8}Hello\\hWorld\\NNext\r\n";
        let ass_cues = parse_ass(bom_ass).unwrap();
        assert_eq!(ass_cues.len(), 1);
        assert_eq!(ass_cues[0].text, "Hello World\nNext");
    }

    #[test]
    fn srt_parser_handles_extended_coordinates_and_tight_arrow() {
        let srt = "1\n00:00:01,000 --> 00:00:03,500 X1:100 X2:500 Y1:400 Y2:450\nPositioned line\n\n2\n00:00:05,000-->00:00:07,250\nTight arrow\n";
        let cues = parse_srt(srt).unwrap();
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start_ms, 1_000);
        assert_eq!(cues[0].end_ms, 3_500);
        assert_eq!(cues[0].text, "Positioned line");
        assert_eq!(cues[1].start_ms, 5_000);
        assert_eq!(cues[1].end_ms, 7_250);
        assert_eq!(cues[1].text, "Tight arrow");
    }

    #[test]
    fn ass_parser_handles_case_insensitive_headers_and_default_events_format() {
        let mixed_case = "[events]\nformat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\ndialogue: 0,0:00:02.00,0:00:04.50,Default,,0,0,0,,Line, with comma\n";
        let cues = parse_ass(mixed_case).unwrap();
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].start_ms, 2_000);
        assert_eq!(cues[0].end_ms, 4_500);
        assert_eq!(cues[0].text, "Line, with comma");

        let no_format =
            "[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Implicit layout\n";
        let fallback_cues = parse_ass(no_format).unwrap();
        assert_eq!(fallback_cues.len(), 1);
        assert_eq!(fallback_cues[0].text, "Implicit layout");

        let multi_para =
            b"[Events]\nDialogue: 0,0:00:01.00,0:00:04.00,Default,,0,0,0,,First para\\N\\NSecond para\n";
        let direct_cues = parse_file_cues("episode.ass", multi_para).unwrap();
        assert_eq!(direct_cues.len(), 1);
        assert_eq!(direct_cues[0].text, "First para\n\nSecond para");
        let rendered = render_vtt_cues(&direct_cues, "WEBVTT\n\n");
        let reparsed = parse_vtt(&rendered).unwrap();
        assert_eq!(reparsed.len(), 1);
        assert_eq!(reparsed[0].text, "First para\nSecond para");
    }
}
