use std::cell::RefCell;
use std::collections::HashSet;

use catalog_core::catalog::{meta::Meta, Resource};
use catalog_core::resolve::{CatalogRef, Kind};
use serde_json::{json, Value};
use worker::{console_log, Cache, Context, Env, Response, ResponseBody};

use crate::live_catalog::Client;
use crate::matching::{self, Lookup};
use crate::routes::CatalogRequest;
use crate::{cost, now_ms, ApiError, RequestLog};

const STALE_SECONDS: u32 = 3_600;
const FRESH_UNTIL: &str = "X-Catalog-Fresh-Until";
pub(crate) const REVALIDATE_EVENT: &str = "catalog_revalidate";

thread_local! {
    static REVALIDATING: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

struct Refresh(String);

impl Refresh {
    fn claim(key: &str) -> Option<Self> {
        REVALIDATING
            .with_borrow_mut(|keys| keys.insert(key.to_owned()))
            .then(|| Self(key.to_owned()))
    }
}

impl Drop for Refresh {
    fn drop(&mut self) {
        REVALIDATING.with_borrow_mut(|keys| keys.remove(&self.0));
    }
}

pub(crate) async fn respond(
    ctx: &Context,
    log: &mut RequestLog,
    env: &Env,
    route: &'static str,
    request: CatalogRequest,
    key: String,
    ttl: u32,
) -> Result<Response, ApiError> {
    let cache = Cache::default();
    let stale_seconds = stale_window(&request);
    let reference = match &request {
        CatalogRequest::Upstream(_, reference) => reference.as_ref(),
        CatalogRequest::Match(_) => None,
    };
    if let Some((entry, stale)) = read_entry(&cache, &key, stale_seconds).await {
        if let Some(mut response) = cached_reply(entry, reference).await? {
            log.cache_hit = true;
            log.cache_stale = stale;
            cost::cache(true);
            if stale {
                response
                    .headers_mut()
                    .set("X-Catalog-Cache", "stale")
                    .map_err(|_| ApiError::INTERNAL)?;
                if let Some(refresh) = Refresh::claim(&key) {
                    let env = env.clone();
                    let request_id = log.request_id.clone();
                    ctx.wait_until(async move {
                        revalidate(cache, refresh, request, &env, &request_id, route, ttl).await;
                    });
                }
            }
            return Ok(response);
        }
    }

    let started = now_ms();
    let client = Client::new(env, &log.request_id);
    let result = load(&request, &client, env, &key, ttl).await;
    log.upstream_ms = now_ms().saturating_sub(started);
    let (value, fresh_until, cache_hit) = result?;
    log.cache_hit = cache_hit;
    if client.cacheable() {
        store_entry(ctx, cache, key, &value, fresh_until, stale_seconds);
    }
    reply(value, reference)
}

pub(crate) async fn load_batch_item(
    ctx: &Context,
    env: &Env,
    request_id: &str,
    key: String,
    lookup: &Lookup,
) -> Result<Value, ApiError> {
    let cache = Cache::default();
    // Batch lookups need fresh data, even when GET can serve a stale entry.
    if let Some((mut entry, _)) = read_entry(&cache, &key, 0).await {
        if let Ok(value) = entry.json::<Value>().await {
            if value["items"].is_array() {
                cost::cache(true);
                return Ok(value);
            }
        }
    }

    // Keep each item's cacheability independent of other lookups in the batch.
    let client = Client::new(env, request_id);
    let (entry, _) = matching::load(lookup, &key, env, &client).await?;
    if client.cacheable() {
        store_entry(
            ctx,
            cache,
            key,
            &entry.value,
            entry.fresh_until,
            STALE_SECONDS,
        );
    }
    Ok(entry.value)
}

async fn read_entry(cache: &Cache, key: &str, stale_seconds: u32) -> Option<(Response, bool)> {
    let entry = cache.get(key, false).await.ok()??;
    if entry.status_code() != 200 {
        return None;
    }
    let fresh_until = entry.headers().get(FRESH_UNTIL).ok().flatten();
    let stale = cache_age(fresh_until.as_deref(), now_ms(), stale_seconds)?;
    Some((entry, stale))
}

fn store_entry(
    ctx: &Context,
    cache: Cache,
    key: String,
    value: &Value,
    fresh_until: u64,
    stale_seconds: u32,
) {
    if let Some(entry) = cache_entry(value, fresh_until, stale_seconds) {
        ctx.wait_until(async move {
            let _ = cache.put(&key, entry).await;
        });
    }
}

fn stale_window(request: &CatalogRequest) -> u32 {
    // A public playlist can become private. Keep its existing freshness limit,
    // including for responses that contain lists of public playlists.
    match request {
        CatalogRequest::Upstream(call, _) => match call.resource {
            Resource::Entity(Kind::Playlist) | Resource::Search(Kind::Playlist) => 0,
            Resource::Meta(Meta::Discover | Meta::CatalogFeatured | Meta::FeaturedPlaylists) => 0,
            _ => STALE_SECONDS,
        },
        CatalogRequest::Match(_) => STALE_SECONDS,
    }
}

fn cache_age(fresh_until: Option<&str>, now: u64, stale_seconds: u32) -> Option<bool> {
    let fresh_until = fresh_until?.parse::<u64>().ok()?;
    if now < fresh_until {
        Some(false)
    } else if now < fresh_until.saturating_add(u64::from(stale_seconds) * 1_000) {
        Some(true)
    } else {
        None
    }
}

fn cache_entry(value: &Value, fresh_until: u64, stale_seconds: u32) -> Option<Response> {
    let mut entry = Response::from_json(value).ok()?;
    let headers = entry.headers_mut();
    let seconds_left = fresh_until.saturating_sub(now_ms()).div_ceil(1_000);
    headers
        .set(
            "Cache-Control",
            &format!(
                "public, max-age={}",
                seconds_left + u64::from(stale_seconds)
            ),
        )
        .ok()?;
    headers.set(FRESH_UNTIL, &fresh_until.to_string()).ok()?;
    Some(entry)
}

async fn load(
    request: &CatalogRequest,
    client: &Client<'_>,
    env: &Env,
    key: &str,
    ttl: u32,
) -> Result<(Value, u64, bool), ApiError> {
    match request {
        CatalogRequest::Upstream(call, _) => {
            cost::cache(false);
            let value = client.get(call).await?;
            Ok((value, now_ms() + u64::from(ttl) * 1_000, false))
        }
        CatalogRequest::Match(lookup) => {
            let (entry, hit) = matching::load(lookup, key, env, client).await?;
            Ok((entry.value, entry.fresh_until, hit))
        }
    }
}

async fn revalidate(
    cache: Cache,
    refresh: Refresh,
    request: CatalogRequest,
    env: &Env,
    request_id: &str,
    route: &str,
    ttl: u32,
) {
    let (result, activity) = cost::measure(async {
        let client = Client::new(env, request_id);
        match load(&request, &client, env, &refresh.0, ttl).await {
            Ok((value, fresh_until, _)) if client.cacheable() => {
                if let Some(entry) = cache_entry(&value, fresh_until, stale_window(&request)) {
                    if cache.put(&refresh.0, entry).await.is_ok() {
                        return "refreshed";
                    }
                }
                "cache_write_failed"
            }
            Ok(_) => "partial_match",
            Err(error) if (400..500).contains(&error.status()) => {
                let _ = cache.delete(&refresh.0, false).await;
                error.code()
            }
            Err(error) => error.code(),
        }
    })
    .await;
    console_log!(
        "{}",
        json!({
            "event": REVALIDATE_EVENT,
            "route": route,
            "request_id": request_id,
            "result": result,
            "upstream_calls": activity.traffic.upstream_calls,
        })
    );
}

async fn cached_reply(
    mut entry: Response,
    reference: Option<&CatalogRef>,
) -> Result<Option<Response>, ApiError> {
    if reference.is_none()
        && entry
            .headers()
            .get("Content-Type")
            .ok()
            .flatten()
            .as_deref()
            == Some("application/json")
        && matches!(entry.headers().get("Content-Encoding"), Ok(None))
        && !matches!(entry.body(), ResponseBody::Empty)
    {
        // The stored body is already normalized. Forward it with current headers.
        let (_, body) = entry.into_parts();
        let mut response = Response::from_body(body).map_err(|_| ApiError::INTERNAL)?;
        response
            .headers_mut()
            .set("Content-Type", "application/json")
            .map_err(|_| ApiError::INTERNAL)?;
        return Ok(Some(response));
    }
    match entry.json::<Value>().await {
        Ok(value) => reply(value, reference).map(Some),
        Err(_) => Ok(None),
    }
}

fn reply(value: Value, reference: Option<&CatalogRef>) -> Result<Response, ApiError> {
    let value = match reference {
        Some(reference) => json!({ "type": reference.kind, "id": reference.id, "object": value }),
        None => value,
    };
    Response::from_json(&value).map_err(|_| ApiError::INTERNAL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::Route;
    use worker::Url;

    #[test]
    fn fresh_stale_and_expired_entries_use_distinct_deadlines() {
        assert_eq!(cache_age(None, 1_000, STALE_SECONDS), None);
        assert_eq!(cache_age(Some("invalid"), 1_000, STALE_SECONDS), None);
        assert_eq!(cache_age(Some("1000"), 999, 1), Some(false));
        assert_eq!(cache_age(Some("1000"), 1_000, 1), Some(true));
        assert_eq!(cache_age(Some("1000"), 1_999, 1), Some(true));
        assert_eq!(cache_age(Some("1000"), 2_000, 1), None);
    }

    #[test]
    fn fresh_only_reads_reject_entries_at_the_freshness_deadline() {
        assert_eq!(cache_age(Some("1000"), 999, 0), Some(false));
        assert_eq!(cache_age(Some("1000"), 1_000, 0), None);
        assert_eq!(cache_age(Some("1000"), 1_001, 0), None);
    }

    #[test]
    fn cache_window_does_not_extend_playlist_visibility() {
        for (path, seconds) in [
            ("/v1/albums/123", STALE_SECONDS),
            ("/v1/search?q=music", STALE_SECONDS),
            ("/v1/match?isrc=USSM19900543", STALE_SECONDS),
            ("/v1/playlists/123", 0),
            ("/v1/search?q=music&type=playlist", 0),
            ("/v1/discover", 0),
            ("/v1/playlists/featured", 0),
        ] {
            let url = Url::parse(&format!("https://example.test{path}")).unwrap();
            let request = Route::from_path(url.path())
                .catalog_request(&url)
                .ok()
                .unwrap();
            assert_eq!(stale_window(&request), seconds, "{path}");
        }
    }

    #[test]
    fn one_refresh_per_key_is_released_when_finished_or_cancelled() {
        let search = Refresh::claim("search").unwrap();
        let _album = Refresh::claim("album").unwrap();
        assert!(Refresh::claim("search").is_none());
        drop(search);
        assert!(Refresh::claim("search").is_some());
        assert!(Refresh::claim("album").is_none());
    }
}
