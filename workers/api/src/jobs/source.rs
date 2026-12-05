//! Job audio streams and errors safe to store in the ledger.

use catalog_core::tagger::{Format, Tags};
use futures_util::stream::LocalBoxStream;
use futures_util::StreamExt;
use worker::Url;

use crate::routes::Query;
use crate::{download, ApiError};

pub(crate) type Chunks = LocalBoxStream<'static, Result<Vec<u8>, SourceError>>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SourceError {
    pub code: &'static str,
    pub retryable: bool,
    pub retry_after: u32,
    /// The recognized store reason for a `track_restricted` failure.
    pub restriction: Option<String>,
}

impl SourceError {
    pub fn retryable(code: &'static str) -> Self {
        Self {
            code,
            retryable: true,
            retry_after: 0,
            restriction: None,
        }
    }

    pub fn fatal(code: &'static str) -> Self {
        Self {
            code,
            retryable: false,
            retry_after: 0,
            restriction: None,
        }
    }

    pub fn from_upstream(error: ApiError) -> Self {
        // The API's static code is the only value that crosses into the job ledger.
        // Job retries have their own policy. Keep only the explicit upstream hint.
        Self {
            code: error.code(),
            retryable: matches!(error.status(), 408 | 429 | 500..=599)
                && !matches!(error.code(), "session_expired" | "unsupported_file"),
            retry_after: error
                .retry_after()
                .unwrap_or_default()
                .min(u64::from(catalog_core::jobs::MAX_RETRY_AFTER_SECONDS))
                as u32,
            restriction: error.restriction().map(str::to_owned),
        }
    }
}

/// A fully tagged audio file as a byte stream of unknown length.
pub(crate) struct TaggedTrack {
    pub body: Chunks,
    pub format: Format,
    pub format_id: u8,
    pub tags_complete: bool,
    /// Digest of the tags written into `body`. Stored with the retained file.
    pub tags_fingerprint: String,
}

impl TaggedTrack {
    pub(super) async fn tag(
        body: Chunks,
        format_id: u8,
        tags: Tags,
        tags_complete: bool,
        stream_error: &'static str,
    ) -> Result<Self, SourceError> {
        let tags_fingerprint = tags.fingerprint();
        let source = body
            .map(|chunk| chunk.map_err(|_| worker::Error::RustError("audio read failed".into())));
        let (format, body) = download::start(source, tags)
            .await
            .map_err(SourceError::from_upstream)?;
        let body = body
            .map(move |chunk| chunk.map_err(|_| SourceError::retryable(stream_error)))
            .boxed_local();
        Ok(Self {
            body,
            format,
            format_id,
            tags_complete,
            tags_fingerprint,
        })
    }
}

pub(super) fn job_query() -> Result<Query, SourceError> {
    let lookup =
        Url::parse("https://jobs.internal/").map_err(|_| SourceError::fatal("internal_error"))?;
    Query::parse(&lookup).map_err(|_| SourceError::fatal("internal_error"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_failures_keep_safe_codes_and_bounded_retry_hints() {
        for (api_error, retryable) in [
            (ApiError::UPSTREAM, true),
            (ApiError::UPSTREAM_TIMEOUT, true),
            (ApiError::UPSTREAM_RATE_LIMITED, true),
            (ApiError::SESSION_CONFLICT, true),
            (ApiError::RATE_LIMIT_EXCEEDED, true),
            (ApiError::TRACK_RESTRICTED, false),
            (ApiError::NOT_FOUND, false),
            (ApiError::SESSION_EXPIRED, false),
        ] {
            let code = api_error.code();
            let error = SourceError::from_upstream(api_error.with_retry_after(999));
            assert_eq!(error.code, code);
            assert_eq!(error.retryable, retryable);
            assert_eq!(error.retry_after, 300);
            assert_eq!(error.restriction, None);
        }
        let error = SourceError::from_upstream(ApiError::track_restricted(Some(
            "TrackRestrictedByTerritory",
        )));
        assert_eq!(error.code, "track_restricted");
        assert!(!error.retryable);
        assert_eq!(
            error.restriction.as_deref(),
            Some("TrackRestrictedByTerritory")
        );
    }
}
