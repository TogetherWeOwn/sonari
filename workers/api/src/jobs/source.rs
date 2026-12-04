//! Where tagged track bytes come from. The jobs pipeline only depends on [`TrackSource`]; the
//! real source is the same resolve-and-tag path as `GET /v1/tracks/:id/download`.

use catalog_core::tagger::Format;
use futures_util::stream::LocalBoxStream;
use futures_util::StreamExt;
use worker::{Env, Url};

use super::CoverCache;
use crate::routes::Query;
use crate::{download, ApiError};

pub(crate) type Chunks = LocalBoxStream<'static, Result<Vec<u8>, SourceError>>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SourceError {
    pub code: &'static str,
    pub retryable: bool,
}

impl SourceError {
    pub fn retryable(code: &'static str) -> Self {
        Self {
            code,
            retryable: true,
        }
    }

    pub fn fatal(code: &'static str) -> Self {
        Self {
            code,
            retryable: false,
        }
    }
}

impl From<ApiError> for SourceError {
    fn from(error: ApiError) -> Self {
        // The API's static code is the only value that crosses into the job ledger.
        // Restrictions, missing tracks and an expired sign-in cannot recover by retry.
        Self {
            code: error.code,
            retryable: matches!(error.status, 408 | 429 | 500..=599)
                && !matches!(error.code, "session_expired" | "unsupported_file"),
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
        let lookup = Url::parse("https://jobs.internal/")
            .map_err(|_| SourceError::fatal("internal_error"))?;
        let query = Query::parse(&lookup).map_err(|_| SourceError::fatal("internal_error"))?;
        // G1: errors carry codes only; the signed file URL never leaves the download module.
        let tagged =
            download::tagged(env, track_id, request.quality, &query, None, Some(cache)).await?;
        let body = tagged
            .body
            .map(|chunk| chunk.map_err(|_| SourceError::retryable("file_fetch_failed")))
            .boxed_local();
        Ok(TaggedTrack {
            body,
            format: tagged.format,
            format_id: tagged.format_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_failures_keep_only_safe_codes_and_classify_transient_statuses() {
        for (status, code, retryable) in [
            (502, "upstream_error", true),
            (502, "upstream_timeout", true),
            (503, "upstream_rate_limited", true),
            (429, "upstream_rate_limited", true),
            (403, "track_restricted", false),
            (404, "not_found", false),
            (503, "session_expired", false),
        ] {
            let secret = "https://file.example/audio?signature=secret";
            let error = SourceError::from(ApiError {
                restriction: Some(secret.to_owned()),
                ..ApiError::new(status, code)
            });
            assert_eq!(error.code, code);
            assert_eq!(error.retryable, retryable);
            assert!(!format!("{error:?}").contains(secret));
        }
    }
}
