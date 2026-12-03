//! `GET /v1/match`: find catalog tracks by ISRC, by album UPC or by artist + title.

use catalog_core::catalog::matching::{rank, same_upc, upc, Match};
use catalog_core::catalog::Resource;
use catalog_core::resolve::Kind;
use serde_json::{json, Value};
use worker::{Env, Url};

use crate::meta::isrc;
use crate::routes::{Call, Query};
use crate::{catalog, ApiError};

const MAX_TERM: usize = 128;

pub async fn find(env: &Env, url: &Url) -> Result<Value, ApiError> {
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
    let (isrc_input, upc_input, artist, title) =
        (text("isrc"), text("upc"), text("artist"), text("title"));
    let mut items = match (isrc_input, upc_input, artist, title) {
        (Some(input), None, None, None) => {
            let code = isrc(input).ok_or(ApiError::bad("invalid_isrc"))?;
            let mut items = tracks(env, &code, 50).await?;
            items.retain(|item| item["isrc"].as_str() == Some(code.as_str()));
            items
        }
        (None, Some(input), None, None) => {
            let code = upc(input).ok_or(ApiError::bad("invalid_upc"))?;
            album_tracks(env, &code).await?
        }
        (None, None, Some(artist), Some(title)) => {
            if artist.len() > MAX_TERM || title.len() > MAX_TERM {
                return Err(ApiError::bad("invalid_search_query"));
            }
            // Rank a full pool first so a later, better candidate survives a small `limit`.
            let mut items = tracks(env, &format!("{artist} {title}"), 50).await?;
            rank(&mut items, artist, title);
            items
        }
        _ => return Err(ApiError::bad("invalid_match_query")),
    };
    items.truncate(limit as usize);
    Ok(json!({ "items": items }))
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
