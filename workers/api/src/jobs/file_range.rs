use std::ops::Range;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum FileResponse {
    Full,
    Head,
    NotModified,
    Partial(Range<u64>),
    Unsatisfiable,
}

pub(super) fn select(
    head: bool,
    range: Option<FileRange>,
    if_none_match: Option<&str>,
    if_range: Option<&str>,
    etag: &str,
    modified: SystemTime,
    size: u64,
) -> FileResponse {
    if if_none_match.is_some_and(|value| none_match(value, etag)) {
        return FileResponse::NotModified;
    }
    if head {
        return FileResponse::Head;
    }
    let Some(range) = range else {
        return FileResponse::Full;
    };
    if if_range.is_some_and(|value| !range_matches(value, etag, modified)) {
        return FileResponse::Full;
    }
    match range.resolve(size) {
        Ok(bytes) => FileResponse::Partial(bytes),
        Err(()) => FileResponse::Unsatisfiable,
    }
}

pub(super) fn modified_time(uploaded_ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(uploaded_ms / 1_000)
}

fn range_matches(value: &str, etag: &str, modified: SystemTime) -> bool {
    let value = value.trim();
    value == etag || httpdate::parse_http_date(value).is_ok_and(|date| date == modified)
}

fn none_match(value: &str, etag: &str) -> bool {
    let mut list = value.trim();
    if list == "*" {
        return true;
    }
    let mut matched = false;
    loop {
        list = list.trim_start_matches([',', ' ', '\t']);
        if list.is_empty() {
            return matched;
        }
        let tag = list.strip_prefix("W/").unwrap_or(list);
        let Some((opaque, rest)) = tag.strip_prefix('"').and_then(|tag| tag.split_once('"')) else {
            return false;
        };
        matched |= etag.strip_prefix('"').and_then(|tag| tag.strip_suffix('"')) == Some(opaque);
        let rest = rest.trim_start_matches([' ', '\t']);
        if rest.is_empty() {
            return matched;
        }
        let Some(next) = rest.strip_prefix(',') else {
            return false;
        };
        list = next;
    }
}

pub(super) enum FileRange {
    From { start: u64, end: Option<u64> },
    Suffix(u64),
}

impl FileRange {
    /// Unsupported units, malformed headers, and multiple ranges fall back to a full GET.
    pub(super) fn parse(header: &str) -> Option<Self> {
        let (unit, spec) = header.trim().split_once('=')?;
        if !unit.eq_ignore_ascii_case("bytes") {
            return None;
        }
        let (start, end) = spec.split_once('-')?;
        match (start, end) {
            ("", suffix) => Some(Self::Suffix(decimal(suffix)?)),
            (start, "") => Some(Self::From {
                start: decimal(start)?,
                end: None,
            }),
            (start, end) => Some(Self::From {
                start: decimal(start)?,
                end: Some(decimal(end)?),
            }),
        }
    }

    /// Convert inclusive HTTP bounds to a nonempty half-open range within the object.
    pub(super) fn resolve(self, size: u64) -> Result<Range<u64>, ()> {
        let bytes = match self {
            Self::From { start, end } => {
                start..end.map_or(size, |end| end.saturating_add(1).min(size))
            }
            Self::Suffix(length) => size.saturating_sub(length)..size,
        };
        if bytes.is_empty() {
            return Err(());
        }
        Ok(bytes)
    }
}

fn decimal(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // R2 objects are smaller than u64::MAX. Clamp oversized end and suffix values
    // to the object in resolve(), and reject oversized starts as unsatisfiable.
    Some(value.parse().unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_preconditions_before_range_and_ignores_range_on_head() {
        let etag = "\"current\"";
        let modified = modified_time(1_764_000_000_987);
        let date = httpdate::fmt_http_date(modified);
        let later = httpdate::fmt_http_date(modified + Duration::from_secs(1));
        for (head, range, if_none_match, if_range, expected) in [
            (
                false,
                "bytes=10-",
                Some("*"),
                None,
                FileResponse::NotModified,
            ),
            (
                true,
                "bytes=2-4",
                Some("W/\"current\""),
                None,
                FileResponse::NotModified,
            ),
            (
                false,
                "bytes=10-",
                Some("\"different,tag\", W/\"current\""),
                Some(later.as_str()),
                FileResponse::NotModified,
            ),
            (
                false,
                "bytes=2-4",
                Some("\"current\" garbage"),
                None,
                FileResponse::Partial(2..5),
            ),
            (
                false,
                "bytes=2-4",
                Some("\"different,tag\""),
                Some(etag),
                FileResponse::Partial(2..5),
            ),
            (
                false,
                "bytes=2-4",
                None,
                Some("W/\"current\""),
                FileResponse::Full,
            ),
            (
                false,
                "bytes=2-4",
                None,
                Some(&date),
                FileResponse::Partial(2..5),
            ),
            (false, "bytes=2-4", None, Some(&later), FileResponse::Full),
            (
                false,
                "bytes=10-",
                None,
                Some("\"stale\""),
                FileResponse::Full,
            ),
            (
                false,
                "bytes=10-",
                None,
                Some(etag),
                FileResponse::Unsatisfiable,
            ),
            (true, "bytes=10-", None, Some(etag), FileResponse::Head),
        ] {
            assert_eq!(
                select(
                    head,
                    FileRange::parse(range),
                    if_none_match,
                    if_range,
                    etag,
                    modified,
                    10
                ),
                expected,
                "{head} {range} {if_none_match:?} {if_range:?}",
            );
        }
    }

    #[test]
    fn resolves_single_byte_ranges() {
        for (header, expected) in [
            ("bytes=0-0", 0..1),
            ("bytes=2-4", 2..5),
            ("bytes=2-", 2..10),
            ("bytes=9-999", 9..10),
            ("bytes=-3", 7..10),
            ("bytes=-20", 0..10),
            (" Bytes=0002-04\t", 2..5),
            ("bytes=2-18446744073709551616", 2..10),
            ("bytes=-18446744073709551616", 0..10),
        ] {
            assert_eq!(FileRange::parse(header).unwrap().resolve(10), Ok(expected));
        }
    }

    #[test]
    fn rejects_unsatisfiable_ranges() {
        for (header, size) in [
            ("bytes=10-", 10),
            ("bytes=5-4", 10),
            ("bytes=-0", 10),
            ("bytes=0-0", 0),
            ("bytes=-20", 0),
            ("bytes=18446744073709551616-", 10),
        ] {
            assert_eq!(FileRange::parse(header).unwrap().resolve(size), Err(()));
        }
    }

    #[test]
    fn ignores_unsupported_or_malformed_ranges() {
        for header in [
            "items=0-1",
            "bytes=0-1,4-5",
            "bytes=0-1, bytes=4-5",
            "bytes=",
            "bytes=-",
            "bytes=+1-4",
            "bytes=0 -1",
            "bytes=0--1",
            "bytes=0-x",
        ] {
            assert!(FileRange::parse(header).is_none(), "{header}");
        }
    }
}
