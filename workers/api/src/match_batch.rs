use std::collections::{BTreeMap, HashMap};
use std::future::Future;

use futures_util::{stream, StreamExt};
use serde_json::{json, Value};
use worker::{Context, Env, Request, Response, Url};

use crate::live_catalog::Client;
use crate::matching::Lookup;
use crate::{catalog_cache, now_ms, upstream, ApiError, RequestLog};

const MAX_ITEMS: usize = 50;
const MAX_BODY_BYTES: usize = 96 * 1024;
const _: () = assert!(
    MAX_BODY_BYTES >= MAX_ITEMS * 2 * crate::matching::MAX_TERM * "\\u0000".len(),
    "the body limit must admit every artist and title pair at its longest, JSON-escaped"
);

struct Batch {
    positions: Vec<Result<String, ApiError>>,
    lookups: BTreeMap<String, Lookup>,
}

impl Batch {
    fn parse(body: &[u8], url: &Url, caller_hash: &[u8; 32]) -> Result<Self, ApiError> {
        let value = serde_json::from_slice(body).map_err(|_| ApiError::INVALID_JSON)?;
        let Value::Object(mut object) = value else {
            return Err(ApiError::INVALID_JSON);
        };
        let Some(Value::Array(items)) = object.remove("items").filter(|_| object.is_empty()) else {
            return Err(ApiError::INVALID_JSON);
        };
        if !(1..=MAX_ITEMS).contains(&items.len()) {
            return Err(ApiError::INVALID_MATCH_BATCH_SIZE);
        }

        let mut lookups = BTreeMap::new();
        let positions = items
            .into_iter()
            .map(|item| {
                let lookup = Lookup::from_item(item)?;
                let key = lookup.cache_key(url, caller_hash);
                lookups.entry(key.clone()).or_insert(lookup);
                Ok(key)
            })
            .collect();
        Ok(Self { positions, lookups })
    }

    async fn resolve<F>(
        self,
        concurrency: usize,
        request_id: &str,
        lookup: impl Fn(String, Lookup) -> F,
    ) -> Value
    where
        F: Future<Output = Result<Value, ApiError>>,
    {
        let results: HashMap<_, _> = stream::iter(self.lookups)
            .map(|(key, item)| {
                let result = lookup(key.clone(), item);
                async move {
                    (
                        key,
                        result
                            .await
                            .unwrap_or_else(|error| item_error(error, request_id)),
                    )
                }
            })
            .buffer_unordered(concurrency)
            .collect()
            .await;
        let items: Vec<_> = self
            .positions
            .into_iter()
            .map(|position| match position {
                Ok(key) => results[&key].clone(),
                Err(error) => item_error(error, request_id),
            })
            .collect();
        json!({ "items": items })
    }
}

pub(crate) fn item_error(error: ApiError, request_id: &str) -> Value {
    let mut item = error.body(request_id);
    if error.retryable() {
        if let Some(seconds) = error.retry_after_header() {
            item["error"]["retry_after_seconds"] = json!(seconds);
        }
    }
    item
}

pub(crate) async fn respond(
    req: &mut Request,
    env: &Env,
    ctx: &Context,
    url: &Url,
    caller_hash: &[u8; 32],
    log: &mut RequestLog,
) -> Result<Response, ApiError> {
    let mut body = Vec::new();
    let mut chunks = req.stream().map_err(|_| ApiError::INVALID_JSON)?;
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|_| ApiError::INVALID_JSON)?;
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(ApiError::BODY_TOO_LARGE);
        }
        body.extend_from_slice(&chunk);
    }
    let batch = Batch::parse(&body, url, caller_hash)?;
    let started = now_ms();
    let request_id = log.request_id.as_str();
    let result = batch
        .resolve(
            upstream::max_concurrency(env) as usize,
            request_id,
            |key, lookup| async move {
                let client = Client::new(env, request_id, url, caller_hash, Some(ctx));
                catalog_cache::load_batch_item(ctx, env, &client, key, &lookup).await
            },
        )
        .await;
    log.upstream_ms = now_ms().saturating_sub(started);
    Response::from_json(&result).map_err(|_| ApiError::INTERNAL)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::{pending, Future};
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;

    const CALLER: [u8; 32] = [1; 32];

    fn url(path: &str) -> Url {
        Url::parse(&format!("https://example.test{path}")).unwrap()
    }

    fn batch(items: Value) -> Batch {
        Batch::parse(
            json!({ "items": items }).to_string().as_bytes(),
            &url("/v1/match/batch"),
            &CALLER,
        )
        .ok()
        .unwrap()
    }

    #[test]
    fn batch_envelope_accepts_one_to_fifty_items() {
        for value in [
            b"null".as_slice(),
            b"[]",
            b"[[{}]]",
            b"{}",
            b"{\"items\":{}}",
            b"{\"items\":[],\"other\":1}",
        ] {
            let result = Batch::parse(value, &url("/v1/match/batch"), &CALLER);
            assert_eq!(result.err().unwrap().code(), "invalid_json");
        }
        for count in [0, 51] {
            let body = json!({ "items": vec![json!({"isrc":"USSM19900543"}); count] });
            let result = Batch::parse(
                body.to_string().as_bytes(),
                &url("/v1/match/batch"),
                &CALLER,
            );
            assert_eq!(result.err().unwrap().code(), "invalid_match_batch_size");
        }
        let large_batch = batch(json!(vec![json!({"isrc":"USSM19900543"}); MAX_ITEMS]));
        assert_eq!(large_batch.positions.len(), MAX_ITEMS);
        assert_eq!(large_batch.lookups.len(), 1);
    }

    #[test]
    fn same_normalized_lookup_shares_the_get_key_for_the_same_caller() {
        for (item, query) in [
            (json!({"isrc":"us-sm1-99-00543"}), "isrc=USSM19900543"),
            (json!({"upc":"0886443927087"}), "upc=886443927087"),
            (
                json!({"artist":" Björk ", "title":"Jóga [Clean]"}),
                "artist=Bj%C3%B6rk&title=J%C3%B3ga+%5BClean%5D",
            ),
            (
                json!({"isrc":"USSM19900543", "limit":1, "duration":1, "explicit":true}),
                "isrc=USSM19900543&limit=1&duration=1&explicit=true",
            ),
            (
                json!({"upc":"0886443927087", "limit":50, "duration":u32::MAX, "explicit":false}),
                "upc=886443927087&limit=50&duration=4294967295&explicit=false",
            ),
            (
                json!({"artist":"Björk", "title":"Jóga [Clean]", "explicit":true}),
                "artist=Bj%C3%B6rk&title=J%C3%B3ga+%5BClean%5D&explicit=true",
            ),
        ] {
            let batch = batch(json!([item]));
            let get = url(&format!("/v1/match?{query}"));
            let lookup = Lookup::parse(&get).ok().unwrap();
            let key = batch.lookups.keys().next().unwrap();
            assert_eq!(*key, lookup.cache_key(&get, &CALLER));
            assert_ne!(*key, lookup.cache_key(&get, &[2; 32]));
        }
    }

    #[test]
    fn coalesces_equivalent_options_and_keeps_distinct_options_separate() {
        let batch = batch(json!([
            {"artist":"Björk","title":"Jóga [Clean]"},
            {"artist":"Björk","title":"Jóga [Clean]","limit":10,"explicit":false},
            {"artist":"Björk","title":"Jóga [Clean]","limit":1},
            {"artist":"Björk","title":"Jóga [Clean]","duration":305},
            {"artist":"Björk","title":"Jóga [Clean]","duration":306},
            {"artist":"Björk","title":"Jóga [Clean]","explicit":true}
        ]));
        assert!(batch.positions.iter().all(Result::is_ok));
        assert_eq!(batch.lookups.len(), 5);
        assert_eq!(
            batch.positions[0].as_ref().ok(),
            batch.positions[1].as_ref().ok()
        );
    }

    #[test]
    fn invalid_options_return_non_retryable_item_errors_without_resolving() {
        let cases = [
            (
                "limit",
                vec![json!(0), json!(51)],
                ApiError::INVALID_PAGINATION,
            ),
            (
                "duration",
                vec![json!(0), json!(4294967296u64)],
                ApiError::INVALID_DURATION,
            ),
            (
                "explicit",
                vec![json!(0), json!(1), json!("false"), Value::Null],
                ApiError::INVALID_EXPLICIT,
            ),
        ];
        let mut inputs = vec![json!({"isrc": "USSM19900543", "limit": 1})];
        let mut expected = vec![json!({"items": []})];
        for (option, mut values, code) in cases {
            if option != "explicit" {
                values.extend([json!(-1), json!(1.5), json!("1"), json!(true), Value::Null]);
            }
            for value in values {
                let mut item = json!({"isrc": "USSM19900543"});
                item[option] = value;
                inputs.push(item);
                expected.push(code.body("batch-request"));
            }
        }
        for item in [
            json!({"limit": 1}),
            json!({"isrc": "USSM19900543", "title": null, "limit": 1}),
            json!({"isrc": "USSM19900543", "upc": "886443927087", "duration": 360}),
            json!({"isrc": "USSM19900543", "limit": 1, "other": true}),
        ] {
            inputs.push(item);
            expected.push(ApiError::INVALID_MATCH_QUERY.body("batch-request"));
        }
        let calls = Cell::new(0);
        let result = pin!(batch(json!(inputs)).resolve(1, "batch-request", |_, _| {
            calls.set(calls.get() + 1);
            std::future::ready(Ok(json!({"items": []})))
        }));
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(
            result.poll(&mut cx),
            Poll::Ready(json!({"items": expected}))
        );
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn retains_positions_and_codes_for_duplicates_and_failed_items() {
        let batch = batch(json!([
            {"isrc":"USSM19900543"},
            {"isrc":"invalid"},
            {"upc":"886443927087"},
            {"isrc":"us-sm1-99-00543"},
            {"upc":"invalid"},
            {"isrc":"USSM19900543","artist":null},
            {"artist":"Björk","title":" "},
            {"artist":"Björk","title":"Jóga"},
            null,
            {"isrc":7}
        ]));
        let isrc = batch.positions[0].as_ref().ok().unwrap().clone();
        let upc = batch.positions[2].as_ref().ok().unwrap().clone();
        let calls = Cell::new(0);
        let result = pin!(batch.resolve(2, "batch-request", |key, _| {
            calls.set(calls.get() + 1);
            let result = if key == isrc {
                Ok(json!({ "items": [{"track_id":"1"}] }))
            } else if key == upc {
                Err(ApiError::UPSTREAM_RATE_LIMITED.with_retry_after(17))
            } else {
                Ok(json!({ "items": [] }))
            };
            std::future::ready(result)
        }));
        let mut cx = Context::from_waker(Waker::noop());
        let error = |error: ApiError| error.body("batch-request");
        let mut throttled = error(ApiError::UPSTREAM_RATE_LIMITED);
        throttled["error"]["retry_after_seconds"] = json!(17);
        assert_eq!(
            result.poll(&mut cx),
            Poll::Ready(json!({"items":[
                {"items":[{"track_id":"1"}]},
                error(ApiError::INVALID_ISRC),
                throttled,
                {"items":[{"track_id":"1"}]},
                error(ApiError::INVALID_UPC),
                error(ApiError::INVALID_MATCH_QUERY),
                error(ApiError::INVALID_SEARCH_QUERY),
                {"items":[]},
                error(ApiError::INVALID_MATCH_QUERY),
                error(ApiError::INVALID_MATCH_QUERY)
            ]}))
        );
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn uses_http_retry_timing_only_for_retryable_items() {
        let mut unavailable = ApiError::UPSTREAM_UNAVAILABLE.body("batch-request");
        unavailable["error"]["retry_after_seconds"] = json!(5);
        assert_eq!(
            item_error(ApiError::UPSTREAM_UNAVAILABLE, "batch-request"),
            unavailable
        );
        assert_eq!(
            item_error(ApiError::UPSTREAM, "batch-request"),
            ApiError::UPSTREAM.body("batch-request")
        );
        assert_eq!(
            item_error(
                ApiError::SESSION_EXPIRED.with_retry_after(120),
                "batch-request"
            ),
            ApiError::SESSION_EXPIRED.body("batch-request")
        );
    }

    #[test]
    fn respects_the_configured_in_flight_limit() {
        for limit in [1, 2] {
            let batch = batch(json!([
                {"isrc":"USSM19900543"},
                {"isrc":"USSM19900544"},
                {"isrc":"USSM19900545"},
            ]));
            let started = Cell::new(0);
            let mut result = pin!(batch.resolve(limit, "batch-request", |_, _| {
                started.set(started.get() + 1);
                pending::<Result<Value, ApiError>>()
            }));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(result.as_mut().poll(&mut cx).is_pending());
            assert_eq!(started.get(), limit);
        }
    }
}
