//! Emby-compatible single-range request parsing.
//!
//! The reference server accepts the unit token leniently, treats `-N` as
//! `0-N`, and ignores malformed or reversed ranges. Keep those observable
//! quirks shared by download, direct stream, and BIF file responses.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RangeRequest {
    Ignore,
    OutOfRange,
    Valid { start: u64, end: u64 },
}

pub(crate) fn parse_range_request(value: &str, file_size: u64) -> RangeRequest {
    let Some((_, bounds)) = value.split_once('=') else {
        return RangeRequest::Ignore;
    };
    let mut ranges = bounds.split(',');
    let Some(first_range) = ranges.next() else {
        return RangeRequest::Ignore;
    };
    // Emby accepts multi-range headers but serves only the first span. A
    // malformed trailing span invalidates the entire header, while a valid
    // out-of-range trailing span does not affect the first response.
    if ranges.any(|range| !is_syntactically_valid_range(range)) {
        return RangeRequest::Ignore;
    }
    let Some((start, end)) = first_range.split_once('-') else {
        return RangeRequest::Ignore;
    };

    let start = if start.trim().is_empty() {
        0
    } else if let Ok(start) = start.trim().parse::<u64>() {
        start
    } else {
        return RangeRequest::Ignore;
    };
    if file_size == 0 || start >= file_size {
        return RangeRequest::OutOfRange;
    }

    let end = if end.trim().is_empty() {
        file_size - 1
    } else if let Ok(end) = end.trim().parse::<u64>() {
        end.min(file_size - 1)
    } else {
        return RangeRequest::Ignore;
    };

    if end < start {
        return RangeRequest::Ignore;
    }
    RangeRequest::Valid { start, end }
}

fn is_syntactically_valid_range(value: &str) -> bool {
    let Some((start, end)) = value.split_once('-') else {
        return false;
    };
    (start.trim().is_empty() || start.trim().parse::<u64>().is_ok())
        && (end.trim().is_empty() || end.trim().parse::<u64>().is_ok())
}

pub(crate) const OUT_OF_RANGE_MESSAGE: &str = "Exception of type 'MediaBrowser.Common.Extensions.RangeRequestOutOfRangeException' was thrown.";

#[cfg(test)]
mod tests {
    use super::{RangeRequest, parse_range_request};

    #[test]
    fn range_parser_matches_reference_emby_quirks() {
        assert_eq!(
            parse_range_request("bytes=0-9", 100),
            RangeRequest::Valid { start: 0, end: 9 }
        );
        assert_eq!(
            parse_range_request("items=-10", 100),
            RangeRequest::Valid { start: 0, end: 10 }
        );
        assert_eq!(
            parse_range_request("bytes=90-999", 100),
            RangeRequest::Valid { start: 90, end: 99 }
        );
        assert_eq!(parse_range_request("bytes=10-5", 100), RangeRequest::Ignore);
        assert_eq!(
            parse_range_request("bytes=foo-bar", 100),
            RangeRequest::Ignore
        );
        assert_eq!(
            parse_range_request("bytes=100-", 100),
            RangeRequest::OutOfRange
        );
        assert_eq!(
            parse_range_request("bytes=0-0,1-1", 100),
            RangeRequest::Valid { start: 0, end: 0 }
        );
        assert_eq!(
            parse_range_request("bytes=1-1,0-0", 100),
            RangeRequest::Valid { start: 1, end: 1 }
        );
        assert_eq!(
            parse_range_request("bytes=0-0,999999-", 100),
            RangeRequest::Valid { start: 0, end: 0 }
        );
        assert_eq!(
            parse_range_request("bytes=0-0,wat", 100),
            RangeRequest::Ignore
        );
    }
}
