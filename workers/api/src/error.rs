use catalog_core::{
    jobs::{CreateError, PlanError},
    session::SessionError,
};
use serde_json::{json, Value};
use worker::{Response, Result};

#[derive(Clone)]
pub(crate) struct ApiError {
    status: u16,
    code: &'static str,
    restriction: Option<String>,
    retry_after: Option<u64>,
}

// New HTTP errors must be declared here. The contract test compares this
// inventory with the error codes and statuses in the published document.
macro_rules! errors {
    ($($name:ident => ($status:literal, $code:literal)),+ $(,)?) => {
        impl ApiError {
            $(pub(crate) const $name: Self = Self {
                status: $status,
                code: $code,
                restriction: None,
                retry_after: None,
            };)+

            #[cfg(test)]
            pub(crate) const CATALOG: &'static [(&'static str, u16)] = &[$(($code, $status)),+];
        }
    };
}

errors! {
    ALBUM_HAS_NO_TRACKS => (422, "album_has_no_tracks"),
    ALBUM_TOO_LARGE => (422, "album_too_large"),
    BODY_TOO_LARGE => (413, "body_too_large"),
    CALLBACK_NOT_REDELIVERABLE => (409, "callback_not_redeliverable"),
    CALLBACK_REDELIVERY_FORBIDDEN => (403, "callback_url_not_allowed"),
    CALLBACK_URL_NOT_ALLOWED => (400, "callback_url_not_allowed"),
    CANARY_KEY_UNAVAILABLE => (503, "canary_key_unavailable"),
    CANARY_RESPONSE_MISMATCH => (503, "canary_response_mismatch"),
    CANARY_STORAGE_UNAVAILABLE => (503, "canary_storage_unavailable"),
    DUPLICATE_QUERY_PARAMETER => (400, "duplicate_query_parameter"),
    FILE_UNAVAILABLE => (502, "file_unavailable"),
    FILES_EXPIRED => (410, "files_expired"),
    FORBIDDEN => (403, "forbidden"),
    INTERNAL => (500, "internal_error"),
    INVALID_CALLBACK_URL => (400, "invalid_callback_url"),
    INVALID_CATALOG_URL => (400, "invalid_catalog_url"),
    INVALID_DURATION => (400, "invalid_duration"),
    INVALID_EXPLICIT => (400, "invalid_explicit"),
    INVALID_FEATURED_TYPE => (400, "invalid_featured_type"),
    INVALID_IDENTIFIER => (400, "invalid_identifier"),
    INVALID_ISRC => (400, "invalid_isrc"),
    INVALID_JOB_TYPE => (400, "invalid_job_type"),
    INVALID_JSON => (400, "invalid_json"),
    INVALID_LIBRARY_TYPE => (400, "invalid_library_type"),
    INVALID_MATCH_QUERY => (400, "invalid_match_query"),
    INVALID_MAX_RETRIES => (400, "invalid_max_retries"),
    INVALID_PAGINATION => (400, "invalid_pagination"),
    INVALID_QUALITY => (400, "invalid_quality"),
    INVALID_REQUEST_URL => (400, "invalid_request_url"),
    INVALID_SEARCH_QUERY => (400, "invalid_search_query"),
    INVALID_SEARCH_TYPE => (400, "invalid_search_type"),
    INVALID_UPC => (400, "invalid_upc"),
    INVALID_USAGE_RANGE => (400, "invalid_usage_range"),
    INVALID_USAGE_SELECTOR => (400, "invalid_usage_selector"),
    CALLBACK_SECRET_NOT_CONFIGURED => (404, "callback_secret_not_configured"),
    CANNOT_REVOKE_CURRENT_OWNER => (409, "cannot_revoke_current_owner"),
    IDEMPOTENCY_CONFLICT => (409, "idempotency_conflict"),
    INVALID_IDEMPOTENCY_KEY => (400, "invalid_idempotency_key"),
    INVALID_KEY_ID => (400, "invalid_key_id"),
    INVALID_KEY_LABEL => (400, "invalid_key_label"),
    INVALID_OVERLAP => (400, "invalid_overlap"),
    KEY_NOT_FOUND => (404, "key_not_found"),
    KEY_REGISTRY_UNAVAILABLE => (503, "key_registry_unavailable"),
    KEY_ROTATION_IN_PROGRESS => (409, "key_rotation_in_progress"),
    JOB_LEDGER_UNAVAILABLE => (503, "job_ledger_unavailable"),
    JOBS_IN_FLIGHT_LIMIT => (429, "jobs_in_flight_limit"),
    LENGTH_REQUIRED => (411, "length_required"),
    LINK_INVALID_OR_EXPIRED => (403, "link_invalid_or_expired"),
    METHOD_NOT_ALLOWED => (405, "method_not_allowed"),
    NOT_FOUND => (404, "not_found"),
    PLAYLIST_HAS_NO_TRACKS => (422, "playlist_has_no_tracks"),
    PLAYLIST_PAGINATION_INVALID => (502, "playlist_pagination_invalid"),
    PLAYLIST_TOO_LARGE => (422, "playlist_too_large"),
    PLAYLIST_TRACK_UNAVAILABLE => (422, "playlist_track_unavailable"),
    QUERY_TOO_LONG => (400, "query_too_long"),
    QUEUE_UNAVAILABLE => (503, "queue_unavailable"),
    RATE_LIMIT_EXCEEDED => (429, "rate_limit_exceeded"),
    RATE_LIMIT_UNAVAILABLE => (503, "rate_limit_unavailable"),
    SESSION_EXPIRED => (503, "session_expired"),
    SESSION_UNAVAILABLE => (503, "session_unavailable"),
    SESSION_UNCONFIGURED => (503, "session_unconfigured"),
    SESSION_UPSTREAM_ERROR => (502, "session_upstream_error"),
    SESSION_UPSTREAM_RATE_LIMITED => (503, "session_upstream_rate_limited"),
    STORAGE_UNAVAILABLE => (503, "storage_unavailable"),
    TRACK_RESTRICTED => (403, "track_restricted"),
    TRACK_UNAVAILABLE => (422, "track_unavailable"),
    TRANSFERS_BUSY => (503, "transfers_busy"),
    UNAUTHORIZED => (401, "unauthorized"),
    UNKNOWN_FIELD => (400, "unknown_field"),
    UNSUPPORTED_FILE => (502, "unsupported_file"),
    UPSTREAM_AUTHENTICATION_REQUIRED => (502, "upstream_authentication_required"),
    UPSTREAM_CATALOG_TIMEOUT => (503, "upstream_catalog_timeout"),
    UPSTREAM_CIRCUIT_OPEN => (503, "upstream_circuit_open"),
    CREDENTIALS => (503, "upstream_credentials_unavailable"),
    UPSTREAM => (502, "upstream_error"),
    UPSTREAM_RATE_LIMITED => (503, "upstream_rate_limited"),
    UPSTREAM_REJECTED_QUERY => (400, "upstream_rejected_query"),
    UPSTREAM_TIMEOUT => (502, "upstream_timeout"),
    UPSTREAM_UNAVAILABLE => (503, "upstream_unavailable"),
}

impl ApiError {
    pub(crate) fn code(&self) -> &'static str {
        self.code
    }

    pub(crate) fn status(&self) -> u16 {
        self.status
    }

    pub(crate) fn retry_after(&self) -> Option<u64> {
        self.retry_after
    }

    pub(crate) fn with_retry_after(mut self, seconds: u64) -> Self {
        self.retry_after = Some(seconds);
        self
    }

    #[cfg(test)]
    pub(crate) fn restriction(&self) -> Option<&str> {
        self.restriction.as_deref()
    }

    pub(crate) fn with_restriction(mut self, reason: String) -> Self {
        self.restriction = Some(reason);
        self
    }

    pub(crate) fn body(&self, request_id: &str) -> Value {
        let mut body = json!({"error": self.code, "request_id": request_id});
        if let Some(reason) = &self.restriction {
            body["restriction"] = json!(reason);
        }
        body
    }

    pub(crate) fn response(&self, request_id: &str) -> Result<Response> {
        let mut response = Response::from_json(&self.body(request_id))?.with_status(self.status);
        match self.status {
            401 => response.headers_mut().set("WWW-Authenticate", "Bearer")?,
            405 => response.headers_mut().set("Allow", "GET")?,
            _ => {}
        }
        if let Some(seconds) = self.retry_after.or((self.status == 429).then_some(60)) {
            response
                .headers_mut()
                .set("Retry-After", &seconds.to_string())?;
        }
        Ok(response)
    }
}

impl From<CreateError> for ApiError {
    fn from(error: CreateError) -> Self {
        match error {
            CreateError::InvalidCallbackUrl => Self::INVALID_CALLBACK_URL,
            CreateError::InvalidIdentifier => Self::INVALID_IDENTIFIER,
            CreateError::InvalidJobType => Self::INVALID_JOB_TYPE,
            CreateError::InvalidJson => Self::INVALID_JSON,
            CreateError::InvalidMaxRetries => Self::INVALID_MAX_RETRIES,
            CreateError::InvalidQuality => Self::INVALID_QUALITY,
            CreateError::UnknownField => Self::UNKNOWN_FIELD,
        }
    }
}

impl From<PlanError> for ApiError {
    fn from(error: PlanError) -> Self {
        match error {
            PlanError::AlbumHasNoTracks => Self::ALBUM_HAS_NO_TRACKS,
            PlanError::AlbumTooLarge => Self::ALBUM_TOO_LARGE,
            PlanError::PlaylistHasNoTracks => Self::PLAYLIST_HAS_NO_TRACKS,
            PlanError::PlaylistTooLarge => Self::PLAYLIST_TOO_LARGE,
            PlanError::PlaylistTrackUnavailable => Self::PLAYLIST_TRACK_UNAVAILABLE,
            PlanError::TrackUnavailable => Self::TRACK_UNAVAILABLE,
        }
    }
}

impl From<SessionError> for ApiError {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::Expired => Self::SESSION_EXPIRED,
            SessionError::Unconfigured => Self::SESSION_UNCONFIGURED,
            SessionError::Unavailable => Self::SESSION_UNAVAILABLE,
            SessionError::Upstream => Self::SESSION_UPSTREAM_ERROR,
            SessionError::RateLimited => Self::SESSION_UPSTREAM_RATE_LIMITED,
        }
    }
}
