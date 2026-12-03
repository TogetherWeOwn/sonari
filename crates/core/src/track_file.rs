use std::fmt;

#[derive(Clone, PartialEq, Eq)]
pub struct Redacted(String);

impl Redacted {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Redacted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[redacted]")
    }
}

impl fmt::Debug for Redacted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

pub const FORMATS: [u8; 4] = [27, 7, 6, 5];
pub const INTENT: &str = "stream";

pub fn signature(track_id: u64, format_id: u8, timestamp: u64, secret: &Redacted) -> Redacted {
    // The upstream protocol signs keys in lexical order, without separators.
    let input = format!(
        "trackgetFileUrlformat_id{format_id}intent{INTENT}track_id{track_id}{timestamp}{}",
        secret.expose()
    );
    Redacted::new(format!("{:x}", md5::compute(input)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_fixed_request_signatures() {
        for (track_id, format_id, timestamp, secret, expected) in [
            (
                123,
                27,
                1_700_000_000,
                "test-secret",
                "5576ee9d34aab150a054bfdf0216b852",
            ),
            (
                987654,
                5,
                1_700_000_001,
                "another-test-key",
                "7bb00077607fadd9ab1ad8dc433391ff",
            ),
        ] {
            let actual = signature(
                track_id,
                format_id,
                timestamp,
                &Redacted::new(secret.into()),
            );
            assert!(actual.expose() == expected, "signature mismatch");
        }
    }
}
