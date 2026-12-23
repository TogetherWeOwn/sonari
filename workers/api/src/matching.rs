use std::collections::{BTreeMap, HashSet};

use catalog_core::catalog::matching::{
    rank, release_code, same_upc, upc, Credit, Identity, Match, Preferences,
};
use catalog_core::catalog::Resource;
use catalog_core::resolve::Kind;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use worker::{Env, Url};

use crate::live_catalog::Client;
use crate::meta::isrc;
use crate::routes::{cache_key, Call, Query, SEARCH_TTL};
use crate::{cost, now_ms, ApiError};

pub(crate) const MAX_TERM: usize = 128;
const DEFAULT_LIMIT: u32 = 10;
const STRONG_MATCH: u64 = 98;
const CACHE_VERSION: &str = "match/v2";

pub(crate) struct Lookup {
    mode: Mode,
    limit: u32,
    preferences: Preferences,
}

enum Mode {
    Isrc(String),
    Upc(String),
    Credit(Credit),
}

impl Lookup {
    pub(crate) fn parse(url: &Url) -> Result<Self, ApiError> {
        let query = Query::parse(url)?;
        let text = |key| query.get(key).and_then(nonblank);
        let limit = match_limit(Some(query.number("limit", DEFAULT_LIMIT)?))?;
        let mode = Mode::parse(text("isrc"), text("upc"), text("artist"), text("title"))?;
        let duration = query
            .get("duration")
            .map(|value| match_duration(value.trim().parse().ok()))
            .transpose()?;
        let explicit = query
            .get("explicit")
            .map(|value| match value.trim().to_ascii_lowercase().as_str() {
                "true" => Ok(true),
                "false" => Ok(false),
                _ => Err(ApiError::INVALID_EXPLICIT),
            })
            .transpose()?;
        Ok(Self::new(mode, limit, duration, explicit))
    }

    pub(crate) fn from_item(item: Value) -> Result<Self, ApiError> {
        let invalid = ApiError::INVALID_MATCH_QUERY;
        let Value::Object(mut object) = item else {
            return Err(invalid);
        };
        let limit = object
            .remove("limit")
            .map(|value| match_limit(item_integer(value)))
            .transpose()?
            .unwrap_or(DEFAULT_LIMIT);
        let duration = object.remove("duration");
        let explicit = object.remove("explicit");
        let text = |key| object.get(key).and_then(Value::as_str);
        let mode = match object.len() {
            1 => Mode::parse(text("isrc"), text("upc"), None, None)?,
            2 => Mode::parse(None, None, text("artist"), text("title"))?,
            _ => return Err(invalid),
        };
        let duration = duration
            .map(|value| match_duration(item_integer(value)))
            .transpose()?;
        let explicit = explicit
            .map(|value| value.as_bool().ok_or(ApiError::INVALID_EXPLICIT))
            .transpose()?;
        Ok(Self::new(mode, limit, duration, explicit))
    }

    fn new(mode: Mode, limit: u32, duration: Option<u32>, explicit: Option<bool>) -> Self {
        let inferred_explicit = match &mode {
            Mode::Credit(credit) => credit.explicit(),
            _ => None,
        };
        Self {
            mode,
            limit,
            preferences: Preferences {
                duration,
                explicit: explicit.or(inferred_explicit),
            },
        }
    }

    pub(crate) fn cache_key(&self, url: &Url, caller_hash: &[u8; 32]) -> String {
        let mut args = BTreeMap::from([("limit", self.limit.to_string())]);
        match &self.mode {
            Mode::Isrc(code) => {
                args.insert("isrc", code.to_ascii_lowercase());
            }
            Mode::Upc(code) => {
                args.insert("upc", code.clone());
            }
            Mode::Credit(credit) => {
                args.insert("artist", credit.artist().to_owned());
                args.insert("title", credit.title().to_owned());
                if let Some(version) = credit.version() {
                    args.insert("version", version.to_owned());
                }
            }
        }
        if let Some(duration) = self.preferences.duration {
            args.insert("duration", duration.to_string());
        }
        if let Some(explicit) = self.preferences.explicit {
            args.insert("explicit", explicit.to_string());
        }
        cache_key(url, caller_hash, CACHE_VERSION, &args)
    }

    async fn find(&self, client: &Client<'_>) -> Result<Value, ApiError> {
        let mut items = match &self.mode {
            Mode::Isrc(code) => {
                let mut items = tracks(client, code, 50).await?;
                items.retain(|item| item["isrc"].as_str() == Some(code.as_str()));
                rank(&mut items, Identity::Isrc, self.preferences);
                items
            }
            Mode::Upc(code) => {
                let mut items = album_tracks(client, code).await?;
                items.retain(|item| {
                    release_code(item["upc"].as_str()).is_none_or(|served| same_upc(served, code))
                });
                rank(&mut items, Identity::Upc, self.preferences);
                items
            }
            Mode::Credit(credit) => credit_tracks(client, credit, self.preferences).await?,
        };
        items.truncate(self.limit as usize);
        Ok(json!({ "items": items }))
    }
}

impl Mode {
    fn parse(
        isrc_input: Option<&str>,
        upc_input: Option<&str>,
        artist: Option<&str>,
        title: Option<&str>,
    ) -> Result<Self, ApiError> {
        match (isrc_input, upc_input, artist, title) {
            (Some(input), None, None, None) => Ok(Self::Isrc(
                isrc(input.trim()).ok_or(ApiError::INVALID_ISRC)?,
            )),
            (None, Some(input), None, None) => {
                Ok(Self::Upc(upc(input.trim()).ok_or(ApiError::INVALID_UPC)?))
            }
            (None, None, Some(artist), Some(title)) => {
                let (artist, title) = nonblank(artist)
                    .zip(nonblank(title))
                    .filter(|(artist, title)| artist.len() <= MAX_TERM && title.len() <= MAX_TERM)
                    .ok_or(ApiError::INVALID_SEARCH_QUERY)?;
                Ok(Self::Credit(Credit::new(artist, title)))
            }
            _ => Err(ApiError::INVALID_MATCH_QUERY),
        }
    }
}

fn nonblank(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

fn item_integer(value: Value) -> Option<u32> {
    value.as_u64().and_then(|value| u32::try_from(value).ok())
}

fn match_limit(limit: Option<u32>) -> Result<u32, ApiError> {
    limit
        .filter(|limit| (1..=50).contains(limit))
        .ok_or(ApiError::INVALID_PAGINATION)
}

fn match_duration(duration: Option<u32>) -> Result<u32, ApiError> {
    duration
        .filter(|&seconds| seconds > 0)
        .ok_or(ApiError::INVALID_DURATION)
}

#[derive(Deserialize, Serialize)]
pub(crate) struct CachedMatch {
    pub value: Value,
    pub fresh_until: u64,
}

pub(crate) async fn load(
    lookup: &Lookup,
    key: &str,
    env: &Env,
    client: &Client<'_>,
) -> Result<(CachedMatch, bool), ApiError> {
    let kv = env.kv("CREDENTIALS").ok();
    let key = format!("match:v1:{}", key.rsplit('/').next().unwrap_or(key));
    if let Some(kv) = &kv {
        cost::match_kv_read();
        if let Ok(Some(entry)) = kv.get(&key).json::<CachedMatch>().await {
            if entry.fresh_until > now_ms() {
                cost::cache(true);
                return Ok((entry, true));
            }
        }
    }

    cost::cache(false);
    let value = lookup.find(client).await?;
    let entry = CachedMatch {
        value,
        fresh_until: now_ms() + u64::from(SEARCH_TTL) * 1_000,
    };
    if let Some(kv) = kv.filter(|_| client.cacheable()) {
        if let Ok(put) = kv.put(&key, &entry) {
            let _ = put.expiration_ttl(u64::from(SEARCH_TTL)).execute().await;
        }
    }
    Ok((entry, false))
}

async fn credit_tracks(
    client: &Client<'_>,
    credit: &Credit,
    preferences: Preferences,
) -> Result<Vec<Value>, ApiError> {
    let identity = Identity::Credit(credit);
    let mut candidates = tracks(client, &credit.search_term(), 50).await?;
    rank(&mut candidates, identity, preferences);
    if candidates
        .first()
        .and_then(|item| item["confidence"].as_u64())
        .unwrap_or_default()
        >= STRONG_MATCH
    {
        return Ok(candidates);
    }
    // A broad search can omit the requested recording from its first page.
    match tracks(client, &credit.fallback_term(), 50).await {
        Ok(fallback) => {
            let mut ids: HashSet<_> = candidates
                .iter()
                .filter_map(|item| item["track_id"].as_str().map(str::to_owned))
                .collect();
            candidates.extend(fallback.into_iter().filter(|item| {
                item["track_id"]
                    .as_str()
                    .is_some_and(|id| ids.insert(id.to_owned()))
            }));
            rank(&mut candidates, identity, preferences);
        }
        Err(error) if candidates.is_empty() => return Err(error),
        Err(_) => (),
    }
    Ok(candidates)
}

fn items(value: Value) -> Vec<Value> {
    match value {
        Value::Object(mut object) => match object.remove("items") {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

async fn tracks(client: &Client<'_>, term: &str, limit: u32) -> Result<Vec<Value>, ApiError> {
    let mut call = Call::new("track/search", Resource::Match(Match::Tracks), 0);
    call.arg("query", term);
    call.arg("limit", limit.to_string());
    Ok(items(client.get(&call).await?))
}

/// The store's album IDs are not always the UPC, so find the album by UPC first.
async fn album_tracks(client: &Client<'_>, code: &str) -> Result<Vec<Value>, ApiError> {
    let mut search = Call::new("album/search", Resource::Search(Kind::Album), 0);
    search.arg("query", code);
    search.arg("limit", "10");
    let album_id = items(client.get(&search).await?)
        .into_iter()
        .find(|album| {
            album["upc"]
                .as_str()
                .is_some_and(|value| same_upc(value, code))
        })
        .and_then(|album| album["id"].as_str().map(str::to_owned));
    let Some(album_id) = album_id else {
        return Ok(Vec::new());
    };
    let mut album = Call::new("album/get", Resource::Match(Match::Album), 0);
    album.id(Kind::Album, &album_id)?;
    match client.get(&album).await {
        Ok(value) => Ok(items(value)),
        Err(error) if error.status() == 404 => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use catalog_core::jobs::hex;
    use sha2::{Digest, Sha256};

    use super::*;

    fn without_prose(value: &Value, refs: &mut Vec<String>) -> Value {
        match value {
            Value::Object(fields) => fields
                .iter()
                .filter(|(key, _)| !matches!(key.as_str(), "description" | "example" | "examples"))
                .map(|(key, field)| {
                    if let (Some(name), "$ref") = (field.as_str(), key.as_str()) {
                        refs.push(name.trim_start_matches("#/components/schemas/").to_owned());
                    }
                    (key.clone(), without_prose(field, refs))
                })
                .collect(),
            Value::Array(items) => items.iter().map(|item| without_prose(item, refs)).collect(),
            other => other.clone(),
        }
    }

    #[test]
    fn the_cache_version_moves_with_the_match_response_and_ranking() {
        let spec: Value = serde_json::from_str(include_str!("../openapi.json")).unwrap();
        let mut shape = BTreeMap::new();
        let mut pending = vec!["MatchResult".to_owned()];
        while let Some(name) = pending.pop() {
            let schema = &spec["components"]["schemas"][&name];
            shape
                .entry(name)
                .or_insert_with(|| without_prose(schema, &mut pending));
        }
        let cases: Vec<Value> = serde_json::from_str(include_str!(
            "../../../crates/core/tests/fixtures/match-quality.json"
        ))
        .unwrap();
        let mut ranked = Vec::new();
        for case in &cases {
            let credit = Credit::new(
                case["artist"].as_str().unwrap_or_default(),
                case["title"].as_str().unwrap_or_default(),
            );
            let preferences = Preferences {
                duration: case["duration"].as_u64().map(|seconds| seconds as u32),
                explicit: case["explicit"].as_bool().or(credit.explicit()),
            };
            for identity in [Identity::Credit(&credit), Identity::Isrc, Identity::Upc] {
                let body = json!({"tracks": {"items": case["tracks"]}}).to_string();
                let mut items = items(
                    Resource::Match(Match::Tracks)
                        .normalize(&body)
                        .unwrap()
                        .unwrap(),
                );
                rank(&mut items, identity, preferences);
                ranked.push(items);
            }
        }
        let fingerprint = hex(&Sha256::digest(json!([shape, ranked]).to_string()));
        assert_eq!(
            (CACHE_VERSION, fingerprint.as_str()),
            ("match/v2", "c0d53b961b0ee0aff3933bf6521738648036b27e32ca939964059dc09c0d8d52"),
            "the match response or its ranking changed: bump CACHE_VERSION, then pin the new fingerprint"
        );
    }
}
