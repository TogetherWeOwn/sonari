use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// File links live this long.
pub const LINK_TTL_SECONDS: u64 = 15 * 60;

fn mac(key: &[u8]) -> HmacSha256 {
    HmacSha256::new_from_slice(key).expect("HMAC accepts keys of any length")
}

fn link_message(job: &str, name: &str, expires: u64) -> String {
    format!("job-file-link-v1\n{job}\n{name}\n{expires}")
}

/// Signature for a file link. The MAC key is the requesting API key itself, so a link only
/// verifies when the same key presents it, and nothing extra needs storing.
pub fn link_signature(api_key: &str, job: &str, name: &str, expires: u64) -> String {
    let mut mac = mac(api_key.as_bytes());
    mac.update(link_message(job, name, expires).as_bytes());
    hex(&mac.finalize().into_bytes())
}

pub fn verify_link(
    api_key: &str,
    job: &str,
    name: &str,
    expires: u64,
    signature: &str,
    now_seconds: u64,
) -> bool {
    if expires < now_seconds || expires > now_seconds + LINK_TTL_SECONDS + 60 {
        return false;
    }
    let Some(signature) = unhex(signature) else {
        return false;
    };
    let mut mac = mac(api_key.as_bytes());
    mac.update(link_message(job, name, expires).as_bytes());
    mac.verify_slice(&signature).is_ok()
}

/// `X-Signature` value for a callback: `sha256=` + hex HMAC-SHA256 over the raw body.
pub fn callback_signature(signing_key: &str, body: &[u8]) -> String {
    let mut mac = mac(signing_key.as_bytes());
    mac.update(body);
    format!("sha256={}", hex(&mac.finalize().into_bytes()))
}

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[usize::from(byte >> 4)] as char);
        out.push(DIGITS[usize::from(byte & 0x0f)] as char);
    }
    out
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() != 64 {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "fake-owner-key";

    #[test]
    fn links_verify_only_for_the_signing_key_and_before_expiry() {
        let signature = link_signature(KEY, "job", "01-01.flac", 1_900);
        assert_eq!(
            signature,
            "b086ca58f3224c04851e2cdbd44df5bbdd4b387593602cdcebcdcf6812af2f7b"
        );
        assert!(verify_link(
            KEY,
            "job",
            "01-01.flac",
            1_900,
            &signature,
            1_000
        ));
        assert!(!verify_link(
            "other-key",
            "job",
            "01-01.flac",
            1_900,
            &signature,
            1_000
        ));
        assert!(!verify_link(
            KEY,
            "job",
            "01-02.flac",
            1_900,
            &signature,
            1_000
        ));
        assert!(!verify_link(
            KEY,
            "job2",
            "01-01.flac",
            1_900,
            &signature,
            1_000
        ));
        assert!(!verify_link(
            KEY,
            "job",
            "01-01.flac",
            1_900,
            &signature,
            1_901
        ));
        assert!(!verify_link(KEY, "job", "01-01.flac", 1_900, "zz", 1_000));
        // Links cannot be minted far into the future.
        let late = link_signature(KEY, "job", "01-01.flac", 1_000 + 2 * LINK_TTL_SECONDS);
        assert!(!verify_link(
            KEY,
            "job",
            "01-01.flac",
            1_000 + 2 * LINK_TTL_SECONDS,
            &late,
            1_000
        ));
    }

    #[test]
    fn callback_signature_matches_rfc_4231_style_vector() {
        // HMAC-SHA256(key="key", "The quick brown fox jumps over the lazy dog").
        assert_eq!(
            callback_signature("key", b"The quick brown fox jumps over the lazy dog"),
            "sha256=f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
    }
}
