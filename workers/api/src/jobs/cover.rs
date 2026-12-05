//! Best-effort artwork reuse in the private downloads bucket.

use catalog_core::jobs::{hex, R2Usage};
use catalog_core::tagger::{picture_size, Picture, MAX_PICTURE_BYTES};
use futures_util::lock::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use worker::{
    console_log, Bucket, Env, Error, HttpMetadata, Method, Request, RequestInit, Response, Result,
    Url,
};

use crate::download::fetch_cover;

pub(super) const FILL_PATH: &str = "/cover";
const ACCESS_HEADER: &str = "X-Cover-Access";

pub(crate) struct CoverCache<'a> {
    env: &'a Env,
    bucket: &'a Bucket,
    job: &'a str,
    track: Option<usize>,
    usage: &'a mut R2Usage,
}

impl<'a> CoverCache<'a> {
    pub(super) fn new(
        env: &'a Env,
        bucket: &'a Bucket,
        job: &'a str,
        track: Option<usize>,
        usage: &'a mut R2Usage,
    ) -> Self {
        Self {
            env,
            bucket,
            job,
            track,
            usage,
        }
    }

    pub(crate) async fn picture(&mut self, url: &Url) -> Option<Picture> {
        let key = cache_key(url);
        let (picture, access) = lookup(
            self.bucket,
            &key,
            || request_fill(self.env, &key, url),
            || fetch_cover(self.env, url),
        )
        .await;
        self.usage.add(access.usage);
        crate::cost::cache(access.outcome == Outcome::Hit);
        console_log!(
            "{}",
            json!({
                "event": "job_cover",
                "job": self.job,
                "track": self.track,
                "outcome": access.outcome,
                "cdn_fetches": access.cdn_fetches,
                "r2": access.usage,
            })
        );
        picture
    }
}

fn cache_key(url: &Url) -> String {
    format!("cache/covers/v1/{}", hex(&Sha256::digest(url.as_str())))
}

// Only validated JPEGs and PNGs enter the cache. Other pictures still take the original
// download path. Check HTTP metadata and the payload on cache reads as well.
fn cacheable(picture: &Picture) -> bool {
    let data = &picture.data;
    let mime = picture.mime.split(';').next().unwrap_or("").trim();
    data.len() <= MAX_PICTURE_BYTES
        && match mime {
            "image/jpeg" => data.starts_with(b"\xff\xd8\xff") && data.ends_with(b"\xff\xd9"),
            "image/png" => {
                data.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR")
                    && data.ends_with(b"\0\0\0\0IEND\xae\x42\x60\x82")
            }
            _ => false,
        }
        && matches!(picture_size(data), (1.., 1..))
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Hit,
    Filled,
    Unavailable,
    Uncacheable,
    ReadFallback,
    WriteFallback,
    CoordinationFallback,
}

#[derive(Deserialize, Serialize)]
struct Access {
    outcome: Outcome,
    cdn_fetches: u8,
    usage: R2Usage,
}

type Lookup = (Option<Picture>, Access);

async fn lookup(
    store: &impl Store,
    key: &str,
    cold: impl AsyncFnOnce() -> Result<Lookup>,
    direct: impl AsyncFnOnce() -> Option<Picture>,
) -> Lookup {
    let usage = R2Usage {
        class_b: 1,
        ..R2Usage::default()
    };
    let outcome = match store.read(key).await {
        Ok(Some(picture)) => {
            return (
                Some(picture),
                Access {
                    outcome: Outcome::Hit,
                    cdn_fetches: 0,
                    usage,
                },
            )
        }
        Ok(None) => match cold().await {
            Ok((picture, mut access)) => {
                access.usage.add(usage);
                return (picture, access);
            }
            Err(_) => Outcome::CoordinationFallback,
        },
        Err(_) => Outcome::ReadFallback,
    };
    (
        direct().await,
        Access {
            outcome,
            cdn_fetches: 1,
            usage,
        },
    )
}

async fn fill(
    store: &impl Store,
    lock: &Mutex<()>,
    key: &str,
    direct: impl AsyncFnOnce() -> Option<Picture>,
) -> Lookup {
    // Every cold caller for this URL goes to the same object. Read again inside its
    // lock so a concurrent fill cannot duplicate the CDN request.
    let _guard = lock.lock().await;
    let mut usage = R2Usage {
        class_b: 1,
        ..R2Usage::default()
    };
    let read = store.read(key).await;
    if let Ok(Some(picture)) = read {
        return (
            Some(picture),
            Access {
                outcome: Outcome::Hit,
                cdn_fetches: 0,
                usage,
            },
        );
    }
    let picture = direct().await;
    let outcome = match &picture {
        _ if read.is_err() => Outcome::ReadFallback,
        None => Outcome::Unavailable,
        Some(picture) if cacheable(picture) => {
            usage.class_a += 1;
            usage.bytes_written += picture.data.len() as u64;
            if store.write(key, picture).await.is_ok() {
                Outcome::Filled
            } else {
                Outcome::WriteFallback
            }
        }
        Some(_) => Outcome::Uncacheable,
    };
    (
        picture,
        Access {
            outcome,
            cdn_fetches: 1,
            usage,
        },
    )
}

async fn request_fill(env: &Env, key: &str, url: &Url) -> Result<Lookup> {
    let stub = env
        .durable_object("JOB_LEDGER")?
        .id_from_name(key)?
        .get_stub()?;
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_body(Some(serde_json::to_string(url.as_str())?.into()));
    let request = Request::new_with_init(&format!("https://cover.internal{FILL_PATH}"), &init)?;
    let mut response = stub.fetch_with_request(request).await?;
    let access = response
        .headers()
        .get(ACCESS_HEADER)?
        .ok_or_else(invalid_entry)?;
    let access: Access = serde_json::from_str(&access)?;
    let picture = match response.status_code() {
        204 => None,
        200 => {
            let mime = response
                .headers()
                .get("Content-Type")?
                .ok_or_else(invalid_entry)?;
            let data = response.bytes().await?;
            Some(Picture { mime, data })
        }
        _ => return Err(invalid_entry()),
    };
    // The coordinator fetches in a separate invocation, so attribute its one
    // CDN call to the waiting queue delivery. Direct fallback is counted at send.
    crate::cost::upstream_calls(access.cdn_fetches);
    Ok((picture, access))
}

/// Internal cold path on a per-cover instance of the existing Durable Object class.
/// The job ledger itself stays on its own instance and never waits on these fetches.
pub(super) async fn serve_fill(
    env: &Env,
    lock: &Mutex<()>,
    mut request: Request,
) -> Result<Response> {
    let raw: String = request.json().await?;
    let url = Url::parse(&raw).map_err(|_| invalid_entry())?;
    if url.scheme() != "https" {
        return Response::error("invalid cover URL", 400);
    }
    let bucket = env.bucket("DOWNLOADS")?;
    let (picture, access) = fill(&bucket, lock, &cache_key(&url), || fetch_cover(env, &url)).await;
    let mut response = match picture {
        Some(Picture { mime, data }) => {
            let mut response = Response::from_bytes(data)?;
            response.headers_mut().set("Content-Type", &mime)?;
            response
        }
        None => Response::builder().with_status(204).empty(),
    };
    response
        .headers_mut()
        .set(ACCESS_HEADER, &serde_json::to_string(&access)?)?;
    Ok(response)
}

fn invalid_entry() -> Error {
    Error::RustError("invalid cover cache entry".into())
}

trait Store {
    async fn read(&self, key: &str) -> Result<Option<Picture>>;
    async fn write(&self, key: &str, picture: &Picture) -> Result<()>;
}

impl Store for Bucket {
    async fn read(&self, key: &str) -> Result<Option<Picture>> {
        let Some(object) = self.get(key).execute().await? else {
            return Ok(None);
        };
        if !(1..=MAX_PICTURE_BYTES as u64).contains(&object.size()) {
            return Err(invalid_entry());
        }
        let mime = object
            .http_metadata()
            .content_type
            .ok_or_else(invalid_entry)?;
        let data = object.body().ok_or_else(invalid_entry)?.bytes().await?;
        let picture = Picture { mime, data };
        if picture.data.len() as u64 != object.size() || !cacheable(&picture) {
            return Err(invalid_entry());
        }
        Ok(Some(picture))
    }

    async fn write(&self, key: &str, picture: &Picture) -> Result<()> {
        self.put(key, picture.data.clone())
            .http_metadata(HttpMetadata {
                content_type: Some(picture.mime.clone()),
                ..HttpMetadata::default()
            })
            .execute()
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{future, FutureExt};
    use std::{
        cell::{Cell, RefCell},
        task::Poll,
    };

    #[derive(Default)]
    struct Memory {
        item: RefCell<Option<Picture>>,
        read_fails: bool,
        write_fails: bool,
    }

    impl Store for Memory {
        async fn read(&self, _: &str) -> Result<Option<Picture>> {
            if self.read_fails {
                return Err(invalid_entry());
            }
            Ok(self.item.borrow().clone())
        }

        async fn write(&self, _: &str, picture: &Picture) -> Result<()> {
            if self.write_fails {
                return Err(invalid_entry());
            }
            self.item.replace(Some(picture.clone()));
            Ok(())
        }
    }

    fn image() -> Picture {
        Picture {
            mime: "image/png".into(),
            data: include_bytes!("../../../../crates/core/src/tagger/testdata/cover.png").to_vec(),
        }
    }

    #[test]
    fn miss_fills_once_and_hit_preserves_bytes_and_mime() {
        let store = Memory::default();
        let lock = Mutex::new(());
        let direct = || async { Some(image()) };
        let (picture, access) = lookup(
            &store,
            "key",
            || async { Ok(fill(&store, &lock, "key", direct).await) },
            || async { panic!("cold fill should serve the image") },
        )
        .now_or_never()
        .unwrap();
        assert_eq!(picture, Some(image()));
        assert_eq!(access.outcome, Outcome::Filled);
        assert_eq!(access.cdn_fetches, 1);
        assert_eq!(
            access.usage,
            R2Usage {
                class_a: 1,
                class_b: 2,
                bytes_written: image().data.len() as u64
            }
        );

        let (picture, access) = lookup(
            &store,
            "key",
            || async { panic!("hit should skip the Durable Object") },
            || async { panic!("hit should skip the CDN") },
        )
        .now_or_never()
        .unwrap();
        assert_eq!(picture, Some(image()));
        assert_eq!(access.outcome, Outcome::Hit);
        assert_eq!(access.cdn_fetches, 0);
        assert_eq!(
            access.usage,
            R2Usage {
                class_b: 1,
                ..R2Usage::default()
            }
        );
    }

    #[test]
    fn simultaneous_cold_callers_share_the_fill() {
        let store = Memory::default();
        let lock = Mutex::new(());
        let calls = Cell::new(0);
        let direct = || async {
            calls.set(calls.get() + 1);
            let mut first_poll = true;
            future::poll_fn(|cx| {
                if std::mem::take(&mut first_poll) {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
            Some(image())
        };
        let mut both = Box::pin(future::join(
            fill(&store, &lock, "key", direct),
            fill(&store, &lock, "key", direct),
        ));
        assert!(both.as_mut().now_or_never().is_none());
        let ((first, a), (second, b)) = both.now_or_never().unwrap();
        assert_eq!(first, second);
        assert_eq!(calls.get(), 1);
        assert_eq!((a.outcome, b.outcome), (Outcome::Filled, Outcome::Hit));
    }

    #[test]
    fn read_and_coordinator_failures_fetch_directly() {
        for read_fails in [false, true] {
            let store = Memory {
                read_fails,
                ..Memory::default()
            };
            let (picture, access) = lookup(
                &store,
                "key",
                || async {
                    assert!(!read_fails);
                    Err(invalid_entry())
                },
                || async { Some(image()) },
            )
            .now_or_never()
            .unwrap();
            assert_eq!(picture, Some(image()));
            assert_eq!(access.cdn_fetches, 1);
            assert_eq!(
                access.outcome,
                if read_fails {
                    Outcome::ReadFallback
                } else {
                    Outcome::CoordinationFallback
                }
            );
        }
    }

    #[test]
    fn write_failure_returns_the_fetched_art_without_a_second_fetch() {
        let store = Memory {
            write_fails: true,
            ..Memory::default()
        };
        let (picture, access) = fill(&store, &Mutex::new(()), "key", || async { Some(image()) })
            .now_or_never()
            .unwrap();
        assert_eq!(picture, Some(image()));
        assert_eq!(access.outcome, Outcome::WriteFallback);
        assert_eq!(access.cdn_fetches, 1);
        assert!(store.item.borrow().is_none());
    }

    #[test]
    fn malformed_art_is_never_written() {
        let store = Memory::default();
        let mut malformed = image();
        malformed.data.truncate(24);
        let (_, access) = fill(&store, &Mutex::new(()), "key", || async { Some(malformed) })
            .now_or_never()
            .unwrap();
        assert_eq!(access.outcome, Outcome::Uncacheable);
        assert_eq!(access.usage.class_a, 0);
        assert!(store.item.borrow().is_none());
    }
}
