//! Reads the key-exchange result from a Cloudflare `/cdn-cgi/trace` body.

use serde::Serialize;

/// Reference host whose trace reports the key exchange its client negotiated.
pub const TRACE_URL: &str = "https://pq.cloudflareresearch.com/cdn-cgi/trace";

/// Hybrid post-quantum key-exchange groups.
const POST_QUANTUM: &[&str] = &["X25519MLKEM768", "X25519Kyber768Draft00"];

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct TlsTrace {
    pub tls: Option<String>,
    pub kex: Option<String>,
    pub http: Option<String>,
    pub post_quantum: bool,
}

/// Trace values are short tokens like `TLSv1.3` or `http/2`; anything else is dropped.
fn safe(value: &str) -> bool {
    (1..=40).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._/-".contains(&byte))
}

/// Keeps only the TLS fields; the trace's client IP and location are dropped.
pub fn parse(body: &str) -> TlsTrace {
    let field = |name: &str| {
        body.lines()
            .filter_map(|line| line.split_once('='))
            .find(|(key, _)| key.trim() == name)
            .map(|(_, value)| value.trim())
            .filter(|value| safe(value))
            .map(str::to_owned)
    };
    let kex = field("kex");
    TlsTrace {
        tls: field("tls"),
        post_quantum: kex
            .as_deref()
            .is_some_and(|kex| POST_QUANTUM.contains(&kex)),
        kex,
        http: field("http"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_key_exchange_is_post_quantum_and_ip_is_dropped() {
        let trace = parse("fl=1\nip=192.0.2.1\nhttp=http/1.1\ntls=TLSv1.3\nkex=X25519MLKEM768\n");
        assert_eq!(
            trace,
            TlsTrace {
                tls: Some("TLSv1.3".into()),
                kex: Some("X25519MLKEM768".into()),
                http: Some("http/1.1".into()),
                post_quantum: true,
            }
        );
        assert!(!serde_json::to_string(&trace).unwrap().contains("192.0.2.1"));
    }

    #[test]
    fn classic_or_missing_key_exchange_is_not_post_quantum() {
        assert!(!parse("tls=TLSv1.3\nkex=X25519\n").post_quantum);
        let missing = parse("tls=off\nkex=\n");
        assert_eq!(missing.kex, None);
        assert!(!missing.post_quantum);
        let hostile = parse("tls=TLSv1.3\nkex=X25519MLKEM768 ::warning::x\nhttp=a\u{1b}b\n");
        assert_eq!((hostile.kex, hostile.http), (None, None));
    }
}
