use super::*;

pub(super) fn apply_vtt_timestamp_map(
    data: Vec<u8>,
    requested_format: &str,
    window: SubtitleWindow,
) -> Vec<u8> {
    let Some(mpegts) = window.vtt_time_map_mpegts else {
        return data;
    };
    if !matches!(
        requested_format.to_ascii_lowercase().as_str(),
        "vtt" | "webvtt"
    ) {
        return data;
    }
    let text = match String::from_utf8(data) {
        Ok(text) => text,
        Err(error) => return error.into_bytes(),
    };
    let normalized = text
        .strip_prefix('\u{feff}')
        .unwrap_or(&text)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let local_ms = if window.copy_timestamps {
        window
            .start_ticks
            .filter(|&ticks| ticks > 0)
            .map(|ticks| (ticks / 10_000) as u64)
            .unwrap_or(0)
    } else {
        0
    };
    let map_line = format!(
        "X-TIMESTAMP-MAP=MPEGTS:{mpegts},LOCAL:{}",
        format_vtt_timestamp(local_ms)
    );
    let (header_block, body_opt) = match normalized.split_once("\n\n") {
        Some((header, body)) => (header, Some(body)),
        None => (normalized.trim_end_matches('\n'), None),
    };
    let mut header_lines = header_block.lines();
    let first_line = header_lines
        .next()
        .filter(|line| line.trim_start().starts_with("WEBVTT"))
        .unwrap_or("WEBVTT");
    let mut out = String::with_capacity(normalized.len() + map_line.len() + 4);
    out.push_str(first_line);
    out.push('\n');
    out.push_str(&map_line);
    for extra in header_lines {
        if !extra.trim_start().starts_with("X-TIMESTAMP-MAP=") {
            out.push('\n');
            out.push_str(extra);
        }
    }
    out.push_str("\n\n");
    if let Some(body) = body_opt {
        out.push_str(body);
    }
    out.into_bytes()
}

#[derive(Debug, Clone, Copy)]
struct SubtitleTimestampShape {
    components: usize,
    separator: char,
    fraction_digits: usize,
}

pub(super) fn apply_subtitle_window(
    data: Vec<u8>,
    requested_format: &str,
    window: SubtitleWindow,
) -> Vec<u8> {
    if window.start_ticks.is_none() && window.end_ticks.is_none() {
        return data;
    }
    if !matches!(
        requested_format.to_ascii_lowercase().as_str(),
        "vtt" | "webvtt" | "srt" | "subrip"
    ) {
        return data;
    }
    let text = match String::from_utf8(data) {
        Ok(text) => text,
        Err(error) => return error.into_bytes(),
    };

    let normalized = text
        .strip_prefix('\u{feff}')
        .unwrap_or(&text)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let start_ticks = window.start_ticks.unwrap_or(0).max(0);
    let end_ticks = window
        .end_ticks
        .map(|duration| start_ticks.saturating_add(duration.max(0)));
    let mut output = Vec::new();

    for block in normalized.split("\n\n") {
        let Some((timestamp_line_index, start, end, start_shape, end_shape)) = block
            .lines()
            .enumerate()
            .find_map(|(index, line)| {
                parse_subtitle_timestamp_line(line).map(|range| (index, range))
            })
            .map(|(index, (start, end, start_shape, end_shape))| {
                (index, start, end, start_shape, end_shape)
            })
        else {
            output.push(block.to_string());
            continue;
        };

        if start < start_ticks || end_ticks.is_some_and(|limit| start >= limit) {
            continue;
        }

        let mut lines: Vec<String> = block.lines().map(str::to_string).collect();
        if !window.copy_timestamps {
            lines[timestamp_line_index] = format_subtitle_timestamp_line(
                &lines[timestamp_line_index],
                start.saturating_sub(start_ticks),
                end.saturating_sub(start_ticks),
                start_shape,
                end_shape,
            );
        }
        output.push(lines.join("\n"));
    }

    let mut rendered = output.join("\n\n");
    if normalized.ends_with('\n') {
        rendered.push('\n');
    }
    rendered.into_bytes()
}

fn parse_subtitle_timestamp_line(
    line: &str,
) -> Option<(i64, i64, SubtitleTimestampShape, SubtitleTimestampShape)> {
    let (raw_start, raw_end) = line.split_once("-->")?;
    let (start, start_shape) = parse_subtitle_timestamp(raw_start.trim())?;
    let end_token = raw_end.split_whitespace().next()?;
    let (end, end_shape) = parse_subtitle_timestamp(end_token)?;
    Some((start, end, start_shape, end_shape))
}

fn parse_subtitle_timestamp(value: &str) -> Option<(i64, SubtitleTimestampShape)> {
    let value = value.trim();
    let separator = if value.contains('.') { '.' } else { ',' };
    let (whole, fraction) = value.split_once(separator).unwrap_or((value, ""));
    let parts: Vec<_> = whole.split(':').collect();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [minutes, seconds] => (
            0_i64,
            minutes.parse::<i64>().ok()?,
            seconds.parse::<i64>().ok()?,
        ),
        [hours, minutes, seconds] => (
            hours.parse::<i64>().ok()?,
            minutes.parse::<i64>().ok()?,
            seconds.parse::<i64>().ok()?,
        ),
        _ => return None,
    };
    let fraction_digits = fraction.len().clamp(1, 3);
    let mut millis = fraction.chars().take(3).collect::<String>();
    while millis.len() < 3 {
        millis.push('0');
    }
    let millis: i64 = millis.parse().ok()?;
    let total_millis: i64 = (((hours * 60 + minutes) * 60 + seconds) * 1_000) + millis;
    Some((
        total_millis.saturating_mul(10_000),
        SubtitleTimestampShape {
            components: parts.len(),
            separator,
            fraction_digits,
        },
    ))
}

fn format_subtitle_timestamp_line(
    original: &str,
    start_ticks: i64,
    end_ticks: i64,
    start_shape: SubtitleTimestampShape,
    end_shape: SubtitleTimestampShape,
) -> String {
    let Some((raw_start, raw_end)) = original.split_once("-->") else {
        return original.to_string();
    };
    let leading = raw_start
        .find(|character: char| !character.is_whitespace())
        .unwrap_or(raw_start.len());
    let trailing = raw_end
        .trim_start()
        .find(char::is_whitespace)
        .map(|index| &raw_end.trim_start()[index..])
        .unwrap_or("");
    format!(
        "{}{} --> {}{}",
        &raw_start[..leading],
        format_subtitle_timestamp(start_ticks, start_shape),
        format_subtitle_timestamp(end_ticks, end_shape),
        trailing
    )
}

fn format_subtitle_timestamp(ticks: i64, shape: SubtitleTimestampShape) -> String {
    let total_millis = ticks.max(0) / 10_000;
    let hours = total_millis / 3_600_000;
    let minutes = (total_millis / 60_000) % 60;
    let seconds = (total_millis / 1_000) % 60;
    let millis = total_millis % 1_000;
    let fraction = format!("{millis:03}");
    let fraction = &fraction[..shape.fraction_digits];
    if shape.components == 3 {
        format!(
            "{hours:02}:{minutes:02}:{seconds:02}{}{fraction}",
            shape.separator
        )
    } else {
        format!(
            "{:02}:{seconds:02}{}{fraction}",
            hours * 60 + minutes,
            shape.separator
        )
    }
}
