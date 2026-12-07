use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use base64::{engine::general_purpose::STANDARD, Engine};
use regex::Regex;
use serde::{Deserialize, Serialize};

static BUNDLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"/resources/([A-Za-z0-9._-]+)/bundle\.js").expect("constant regex is valid")
});
static APP_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\bproduction\s*:\s*\{\s*api\s*:\s*\{\s*appId\s*:\s*"(\d{9})""#)
        .expect("constant regex is valid")
});
static SEED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"\b[\w$]+\.initialSeed\(\s*"([A-Za-z0-9+/=]+)"\s*,\s*window\.utimezone\.([\w]+)\s*\)"#,
    )
    .expect("constant regex is valid")
});
static TIMEZONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\bname\s*:\s*"([\w-]+(?:/[\w-]+)+)"\s*,\s*info\s*:\s*"([A-Za-z0-9+/=]+)"\s*,\s*extras\s*:\s*"([A-Za-z0-9+/=]+)""#).expect("constant regex is valid")
});

#[derive(Clone, Deserialize, Serialize)]
pub struct Credentials {
    pub app_id: String,
    pub secrets: Vec<String>,
    pub bundle_version: String,
    pub fetched_at: u64,
}

pub fn bundle_version(login_html: &str) -> Option<&str> {
    let version = BUNDLE.captures(login_html)?.get(1)?.as_str();
    (!matches!(version, "." | "..")).then_some(version)
}

pub fn parse_bundle(bundle: &str, version: String, fetched_at: u64) -> Option<Credentials> {
    let app_id = APP_ID.captures(bundle)?.get(1)?.as_str().to_owned();
    let mut seeds: HashMap<String, Vec<&str>> = HashMap::new();
    for captures in SEED.captures_iter(bundle) {
        let [seed, timezone] = captures.extract().1;
        seeds
            .entry(timezone.to_ascii_lowercase())
            .or_default()
            .push(seed);
    }

    let mut secrets = Vec::new();
    let mut seen = HashSet::new();
    for captures in TIMEZONE.captures_iter(bundle) {
        let [name, info, extras] = captures.extract().1;
        let timezone = name
            .rsplit('/')
            .next()?
            .replace('-', "_")
            .to_ascii_lowercase();
        for seed in seeds.get(timezone.as_str()).into_iter().flatten() {
            let encoded = format!("{seed}{info}{extras}");
            let Some(length) = encoded.len().checked_sub(44).filter(|length| *length > 0) else {
                continue;
            };
            let Ok(bytes) = STANDARD.decode(&encoded[..length]) else {
                continue;
            };
            let Ok(secret) = String::from_utf8(bytes) else {
                continue;
            };
            if !secret.is_empty() && seen.insert(secret.clone()) {
                secrets.push(secret);
            }
        }
    }
    Some(Credentials {
        app_id,
        secrets,
        bundle_version: version,
        fetched_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_relative_or_absolute_bundle_paths_from_login_html() {
        let html = r#"<script src="https://play.example/resources/1.2.3-b123/bundle.js"></script>"#;
        assert_eq!(bundle_version(html), Some("1.2.3-b123"));
        assert_eq!(bundle_version("/resources/../bundle.js"), None);
        assert_eq!(bundle_version("/resources/version/nested/bundle.js"), None);
    }

    #[test]
    fn combines_matching_parts_and_rejects_malformed_candidates() {
        let bundle = format!(
            r#"development:{{api:{{appId:"000000000"}}}},production:{{api:{{appId:"123456789"}}}}
               a.initialSeed("c3",window.utimezone.city_one)
               b.initialSeed("b3",window.utimezone.City_Two)
               c.initialSeed("d",window.utimezone.invalid)
               a.initialSeed("Zg",window.utimezone.unmatched)
               name:"Area/City_One",info:"ludG",extras:"hldGlj{}"
               name:"Area/City_Two",info:"RoZXI",extras:"={} "
               name:"Area/City_Two",info:"RoZXI",extras:"={}"
               name:"Area/City_Two",info:"RoZXI",extras:"={}"
               name:"Area/Invalid",info:"A",extras:"A{}"
               name:"Area/Short",info:"A",extras:"B""#,
            "x".repeat(44),
            "y".repeat(44),
            "y".repeat(44),
            "y".repeat(44),
            "z".repeat(44),
        );
        let parsed = parse_bundle(&bundle, "version".into(), 42).unwrap();
        assert_eq!(parsed.app_id, "123456789");
        assert_eq!(parsed.secrets, ["synthetic", "other"]);
        assert_eq!(parsed.bundle_version, "version");
        assert_eq!(parsed.fetched_at, 42);
        assert!(parse_bundle("production:{}", "version".into(), 42).is_none());
    }
}
