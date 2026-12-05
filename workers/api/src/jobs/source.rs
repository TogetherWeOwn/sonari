//! Where tagged track bytes come from. The jobs pipeline only depends on [`TrackSource`]; the
//! real source is the same resolve-and-tag path as `GET /v1/tracks/:id/download`.

use catalog_core::tagger::Format;
use futures_util::stream::LocalBoxStream;
use futures_util::StreamExt;
use worker::{Env, Url};

use super::CoverCache;
use crate::download;
use crate::routes::Query;

pub(crate) type Chunks = LocalBoxStream<'static, Result<Vec<u8>, SourceError>>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SourceError {
    pub code: String,
    pub retryable: bool,
    pub retry_after: u32,
}

impl SourceError {
    pub fn retryable(code: &str) -> Self {
        Self {
            code: code.to_owned(),
            retryable: true,
            retry_after: 0,
        }
    }

    pub fn fatal(code: &str) -> Self {
        Self {
            code: code.to_owned(),
            retryable: false,
            retry_after: 0,
        }
    }

    pub fn from_upstream(error: crate::ApiError) -> Self {
        Self {
            code: error.code().to_owned(),
            // Restrictions, missing tracks and an expired sign-in require a change upstream.
            retryable: !matches!(error.status(), 400 | 403 | 404)
                && error.code() != "session_expired",
            retry_after: error
                .retry_after()
                .unwrap_or_default()
                .min(u64::from(catalog_core::jobs::MAX_RETRY_AFTER_SECONDS))
                as u32,
        }
    }
}

pub(crate) struct TrackRequest<'a> {
    pub track_id: &'a str,
    pub quality: u8,
}

/// A fully tagged audio file as a byte stream of unknown length.
pub(crate) struct TaggedTrack {
    pub body: Chunks,
    pub format: Format,
    pub format_id: u8,
    pub tags_complete: bool,
}

pub(crate) trait TrackSource {
    async fn open(
        &self,
        env: &Env,
        request: TrackRequest<'_>,
        cache: &mut CoverCache<'_>,
    ) -> Result<TaggedTrack, SourceError>;
}

/// Resolves the signed file for the owner session and streams it through the tagger, so job
/// files carry the same tags (ISRC, UPC, credits, cover) as direct downloads.
pub(crate) struct TaggedSource;

impl TrackSource for TaggedSource {
    async fn open(
        &self,
        env: &Env,
        request: TrackRequest<'_>,
        cache: &mut CoverCache<'_>,
    ) -> Result<TaggedTrack, SourceError> {
        let track_id = request
            .track_id
            .parse()
            .map_err(|_| SourceError::fatal("invalid_identifier"))?;
        let query = job_query()?;
        // G1: errors carry codes only; the signed file URL never leaves the download module.
        let tagged = download::tagged(env, track_id, request.quality, &query, None, Some(cache))
            .await
            .map_err(SourceError::from_upstream)?;
        let body = tagged
            .body
            .map(|chunk| chunk.map_err(|_| SourceError::retryable("file_fetch_failed")))
            .boxed_local();
        Ok(TaggedTrack {
            body,
            format: tagged.format,
            format_id: tagged.format_id,
            tags_complete: tagged.tags_complete,
        })
    }
}

pub(super) fn job_query() -> Result<Query, SourceError> {
    let lookup =
        Url::parse("https://jobs.internal/").map_err(|_| SourceError::fatal("internal_error"))?;
    Query::parse(&lookup).map_err(|_| SourceError::fatal("internal_error"))
}
