use std::ops::Range;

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
