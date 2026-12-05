//! `GET /v1/match`: find catalog tracks by ISRC, by album UPC or by artist + title.
//! Optional `duration` (positive integer seconds) and `explicit` (`true`/`false`) rank
//! the returned candidates. `confidence` is a heuristic from 0 to 100. For UPC lookups
//! it describes the release match, with any supplied track preferences applied.

use std::collections::{BTreeMap, HashSet};

use catalog_core::catalog::matching::{rank, same_upc, upc, Credit, Identity, Match, Preferences};
use catalog_core::catalog::Resource;
use catalog_core::resolve::Kind;
use serde_json::{json, Value};
use worker::Url;

use crate::live_catalog::Client;
use crate::meta::isrc;
use crate::routes::{cache_key, Call, Query};
use crate::ApiError;

const MAX_TERM: usize = 128;
const STRONG_MATCH: u64 = 98;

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
        let text = |key| {
            query
                .get(key)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        };
        let limit = query.number("limit", 10)?;
        if !(1..=50).contains(&limit) {
            return Err(ApiError::bad("invalid_pagination"));
        }
        let mode = match (text("isrc"), text("upc"), text("artist"), text("title")) {
            (Some(input), None, None, None) => {
                Mode::Isrc(isrc(input).ok_or(ApiError::bad("invalid_isrc"))?)
            }
            (None, Some(input), None, None) => {
                Mode::Upc(upc(input).ok_or(ApiError::bad("invalid_upc"))?)
            }
            (None, None, Some(artist), Some(title)) => {
                if artist.len() > MAX_TERM || title.len() > MAX_TERM {
                    return Err(ApiError::bad("invalid_search_query"));
                }
                Mode::Credit(Credit::new(artist, title))
            }
            _ => return Err(ApiError::bad("invalid_match_query")),
        };
        let duration = query
            .get("duration")
            .map(|value| {
                value
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|&value| value > 0)
                    .ok_or(ApiError::bad("invalid_duration"))
            })
            .transpose()?;
        let explicit = query
            .get("explicit")
            .map(|value| match value.trim().to_ascii_lowercase().as_str() {
                "true" => Ok(true),
                "false" => Ok(false),
                _ => Err(ApiError::bad("invalid_explicit")),
            })
            .transpose()?;
        let inferred_explicit = match &mode {
            Mode::Credit(credit) => credit.explicit(),
            _ => None,
        };
        Ok(Self {
            mode,
            limit,
            preferences: Preferences {
                duration,
                explicit: explicit.or(inferred_explicit),
            },
        })
    }

    pub(crate) fn cache_key(&self, url: &Url) -> String {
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
        // Version the cache path with the match response fields and ranking.
        cache_key(url, "match/v2", &args)
    }

    pub(crate) async fn find(&self, client: &Client<'_>) -> Result<Value, ApiError> {
        let mut items = match &self.mode {
            Mode::Isrc(code) => {
                let mut items = tracks(client, code, 50).await?;
                items.retain(|item| item["isrc"].as_str() == Some(code.as_str()));
                rank(&mut items, Identity::Isrc, self.preferences);
                items
            }
            Mode::Upc(code) => {
                let mut items = album_tracks(client, code).await?;
                rank(&mut items, Identity::Upc, self.preferences);
                items
            }
            Mode::Credit(credit) => credit_tracks(client, credit, self.preferences).await?,
        };
        items.truncate(self.limit as usize);
        Ok(json!({ "items": items }))
    }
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
    // A broad search can omit the requested recording from its first page. Try one
    // alternate term and retain the original pool if the second search fails.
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
    album.id("album_id", &album_id)?;
    match client.get(&album).await {
        Ok(value) => Ok(items(value)),
        // A search hit for a release that is gone means no match, not a missing route.
        Err(error) if error.status == 404 => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}
