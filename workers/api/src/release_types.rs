//! The release categories `/v1/artists/:id/albums` accepts.
//!
//! The artist releases call is paced upstream, so an unknown category must not reach it.
//! The accepted list is the well-known categories plus every category the catalog lists on
//! an artist page, cached for six hours per Cloudflare location. A category already in the
//! cached list, or in the well-known set, never costs an upstream call; an unknown one costs
//! one artist page read when the cached list is missing and none after that.

use catalog_core::resolve::valid_id;
use serde_json::Value;
use worker::{Cache, Context, Env, Response, Url};

use crate::meta::Endpoint;
use crate::routes::Query;
use crate::ApiError;

const KNOWN: [&str; 6] = [
    "album",
    "compilation",
    "download",
    "epSingle",
    "live",
    "other",
];
const CACHE_SECONDS: u32 = 21_600;
const CACHE_PATH: &str = "/.catalog-cache/release-types/v1";

/// The upstream spelling of `value`, matched without regard to case.
fn canonical<S: AsRef<str>>(value: &str, accepted: &[S]) -> Option<String> {
    accepted
        .iter()
        .map(AsRef::as_ref)
        .find(|candidate| candidate.eq_ignore_ascii_case(value))
        .map(str::to_owned)
}

/// The well-known categories followed by any the artist page lists that are not among them.
fn accepted_with(page: &Value) -> Vec<String> {
    let mut accepted: Vec<String> = KNOWN.iter().map(|kind| (*kind).to_owned()).collect();
    for group in page["releases"].as_array().into_iter().flatten() {
        let Some(kind) = group["type"].as_str() else {
            continue;
        };
        if valid_id(kind) && canonical(kind, &accepted).is_none() {
            accepted.push(kind.to_owned());
        }
    }
    accepted
}

/// Check `value` against the accepted categories and return its upstream spelling.
pub(crate) async fn resolve(
    env: &Env,
    ctx: &Context,
    url: &Url,
    artist_id: &str,
    value: &str,
) -> Result<String, ApiError> {
    if let Some(kind) = canonical(value, &KNOWN) {
        return Ok(kind);
    }
    let mut key = url.clone();
    key.set_path(CACHE_PATH);
    key.set_query(None);
    key.set_fragment(None);
    let cache = Cache::default();
    let cached = match cache.get(key.as_str(), false).await {
        Ok(Some(mut entry)) if entry.status_code() == 200 => entry.json::<Vec<String>>().await.ok(),
        _ => None,
    };
    let accepted = match cached {
        Some(accepted) => accepted,
        None => {
            let call = Endpoint::ArtistPage(artist_id).call(&Query::parse(url)?)?;
            let page = crate::catalog(env, &call).await?;
            let accepted = accepted_with(&page);
            if let Ok(mut entry) = Response::from_json(&accepted) {
                if entry
                    .headers_mut()
                    .set("Cache-Control", &format!("public, max-age={CACHE_SECONDS}"))
                    .is_ok()
                {
                    let key = key.to_string();
                    ctx.wait_until(async move {
                        let _ = cache.put(&key, entry).await;
                    });
                }
            }
            accepted
        }
    };
    canonical(value, &accepted).ok_or(ApiError::INVALID_RELEASE_TYPE)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{accepted_with, canonical, KNOWN};

    #[test]
    fn known_categories_match_without_regard_to_case() {
        assert_eq!(canonical("EPSINGLE", &KNOWN).as_deref(), Some("epSingle"));
        assert_eq!(canonical("Album", &KNOWN).as_deref(), Some("album"));
        for value in ["bogus", "albums", "ep_single", "", "other "] {
            assert_eq!(canonical(value, &KNOWN), None, "{value}");
        }
    }

    #[test]
    fn artist_page_categories_extend_the_known_set() {
        let page = json!({"releases": [
            {"type": "album", "items": []},
            {"type": "awardedReleases", "items": []},
            {"type": "awardedreleases"},
            {"type": "not a category"},
            {"items": []},
            {"type": 7},
        ]});
        let accepted = accepted_with(&page);
        assert_eq!(accepted.len(), KNOWN.len() + 1);
        assert_eq!(
            canonical("AWARDEDRELEASES", &accepted).as_deref(),
            Some("awardedReleases")
        );
        assert_eq!(accepted_with(&json!({})).len(), KNOWN.len());
    }
}
