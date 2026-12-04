//! `GET /v1/match`: find catalog tracks by ISRC, by album UPC or by artist + title.

use std::collections::BTreeMap;

use catalog_core::catalog::matching::{rank, same_upc, upc, Match};
use catalog_core::catalog::Resource;
use catalog_core::resolve::Kind;
use serde_json::{json, Value};
use worker::{Env, Url};

use crate::meta::isrc;
use crate::routes::{cache_key, Call, Query};
use crate::{catalog, ApiError};

const MAX_TERM: usize = 128;

pub(crate) struct Lookup {
    mode: Mode,
    limit: u32,
}

enum Mode {
    Isrc(String),
    Upc(String),
    Credit { artist: String, title: String },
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
                Mode::Credit {
                    artist: artist.to_owned(),
                    title: title.to_owned(),
                }
            }
            _ => return Err(ApiError::bad("invalid_match_query")),
        };
        Ok(Self { mode, limit })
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
            Mode::Credit { artist, title } => {
                args.insert("artist", artist.clone());
                args.insert("title", title.clone());
            }
        }
        cache_key(url, "match", &args)
    }

    pub(crate) async fn find(&self, env: &Env) -> Result<Value, ApiError> {
        let mut items = match &self.mode {
            Mode::Isrc(code) => {
                let mut items = tracks(env, code, 50).await?;
                items.retain(|item| item["isrc"].as_str() == Some(code.as_str()));
                items
            }
            Mode::Upc(code) => album_tracks(env, code).await?,
            Mode::Credit { artist, title } => {
                // Rank the full pool before applying the caller's limit.
                let mut items = tracks(env, &format!("{artist} {title}"), 50).await?;
                rank(&mut items, artist, title);
                items
            }
        };
        items.truncate(self.limit as usize);
        Ok(json!({ "items": items }))
    }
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

async fn tracks(env: &Env, term: &str, limit: u32) -> Result<Vec<Value>, ApiError> {
    let mut call = Call::new("track/search", Resource::Match(Match::Tracks), 0);
    call.arg("query", term);
    call.arg("limit", limit.to_string());
    Ok(items(catalog(env, &call).await?))
}

/// The store's album IDs are not always the UPC, so find the album by UPC first.
async fn album_tracks(env: &Env, code: &str) -> Result<Vec<Value>, ApiError> {
    let mut search = Call::new("album/search", Resource::Search(Kind::Album), 0);
    search.arg("query", code);
    search.arg("limit", "10");
    let album_id = items(catalog(env, &search).await?)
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
    match catalog(env, &album).await {
        Ok(value) => Ok(items(value)),
        // A search hit for a release that is gone means no match, not a missing route.
        Err(error) if error.status == 404 => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}
