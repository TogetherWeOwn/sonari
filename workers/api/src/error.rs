use catalog_core::{
    jobs::{CreateError, PlanError, SESSION_CONFLICT_CODE},
    session::SessionError,
};
use serde_json::{json, Value};
use worker::{Response, Result};

use crate::track_file::StoreCode;

#[derive(Clone)]
pub(crate) struct ApiError {
    status: u16,
    code: &'static str,
    message: &'static str,
    retryable: bool,
    range: Option<Box<UnsatisfiedRange>>,
    retry_after: Option<u64>,
    restriction: Option<Box<str>>,
}

#[derive(Clone)]
struct UnsatisfiedRange {
    size: u64,
    etag: String,
    last_modified: String,
}

macro_rules! errors {
    ($($name:ident => ($status:literal, $code:expr, $retryable:literal, $message:literal)),+ $(,)?) => {
        impl ApiError {
            $(pub(crate) const $name: Self = Self {
                status: $status,
                code: $code,
                message: $message,
                retryable: $retryable,
                range: None,
                retry_after: None,
                restriction: None,
            };)+

            #[cfg(test)]
            pub(crate) const CATALOG: &'static [Self] = &[$(Self::$name),+];
        }
    };
}

errors! {
    ALBUM_HAS_NO_TRACKS => (422, "album_has_no_tracks", false, "The catalog album contains no usable tracks for a job."),
    ALBUM_TOO_LARGE => (422, "album_too_large", false, "The album is over the 200-track limit or its track list is incomplete."),
    BODY_TOO_LARGE => (413, "body_too_large", false, "The request exceeds the maximum body size for the route."),
    CALLBACK_NOT_REDELIVERABLE => (409, "callback_not_redeliverable", false, "The job has no callback URL or its callback is not in a failed state."),
    CALLBACK_REDELIVERY_FORBIDDEN => (403, "callback_url_not_allowed", false, "The callback URL is outside the key's configured allowlist. Job creation returns 400 and redelivery returns 403."),
    CALLBACK_URL_NOT_ALLOWED => (400, "callback_url_not_allowed", false, "The callback URL is outside the key's configured allowlist. Job creation returns 400 and redelivery returns 403."),
    CANARY_KEY_UNAVAILABLE => (503, "canary_key_unavailable", false, "The dedicated canary credential is unavailable, revoked or invalid."),
    CANARY_RESPONSE_MISMATCH => (503, "canary_response_mismatch", false, "A smoke check did not match its fixture or expected result."),
    CANARY_STORAGE_UNAVAILABLE => (503, "canary_storage_unavailable", true, "A canary fixture could not be stored or read."),
    DUPLICATE_QUERY_PARAMETER => (400, "duplicate_query_parameter", false, "A query parameter name appears more than once."),
    FILE_UNAVAILABLE => (502, "file_unavailable", true, "The upstream file host did not provide the requested audio."),
    FILES_EXPIRED => (410, "files_expired", false, "At least one file recorded for this job is no longer in storage. Create a new job to download it again."),
    FORBIDDEN => (403, "forbidden", false, "The credential is missing, invalid, revoked or lacks the required access for this owner or download operation. Callback redelivery also returns this code when the caller cannot see the job."),
    INTERNAL => (500, "internal_error", false, "The Worker could not complete the request due to an internal failure."),
    INVALID_CALLBACK_URL => (400, "invalid_callback_url", false, "The callback URL is neither a string nor null."),
    INVALID_CATALOG_URL => (400, "invalid_catalog_url", false, "The URL does not identify a supported item on an accepted catalog host."),
    INVALID_CURSOR => (400, "invalid_cursor", false, "Use a cursor returned by the job list."),
    INVALID_DURATION => (400, "invalid_duration", false, "Match duration must be a positive integer in seconds."),
    INVALID_EXPLICIT => (400, "invalid_explicit", false, "The match explicit preference must be true or false."),
    INVALID_FEATURED_TYPE => (400, "invalid_featured_type", false, "The featured collection type is unsupported for this route."),
    INVALID_IDENTIFIER => (400, "invalid_identifier", false, "An identifier or identifier-like filter has an invalid value for this route."),
    INVALID_ISRC => (400, "invalid_isrc", false, "The value is not a valid ISRC."),
    INVALID_JOB_STATUS => (400, "invalid_job_status", false, "Job status must be queued, running, done, partial, failed or cancelled."),
    INVALID_JOB_TYPE => (400, "invalid_job_type", false, "Job type must be track, album or playlist."),
    INVALID_JSON => (400, "invalid_json", false, "The request could not be read as the expected JSON object."),
    INVALID_LIBRARY_TYPE => (400, "invalid_library_type", false, "The requested library filter is unsupported for this route."),
    INVALID_MATCH_BATCH_SIZE => (400, "invalid_match_batch_size", false, "A match batch must contain between 1 and 50 items."),
    INVALID_MATCH_QUERY => (400, "invalid_match_query", false, "Supply exactly one lookup mode, using ISRC, UPC, or artist and title together."),
    INVALID_PRIORITY => (400, "invalid_priority", false, "The job priority must be \"normal\" or \"live\"."),
    INVALID_MAX_RETRIES => (400, "invalid_max_retries", false, "The job retry ceiling must be an integer from zero through six."),
    INVALID_TRACK_IDS => (400, "invalid_track_ids", false, "Supply one to 200 distinct positive track IDs in an array on album jobs only."),
    INVALID_PAGINATION => (400, "invalid_pagination", false, "A numeric pagination value is outside the range accepted by this endpoint or could not be parsed."),
    INVALID_QUALITY => (400, "invalid_quality", false, "The requested quality must be one of 27, 7, 6 or 5."),
    INVALID_RELEASE_TYPE => (400, "invalid_release_type", false, "The release type filter is not a category the catalog lists for artist releases."),
    INVALID_REQUEST_URL => (400, "invalid_request_url", false, "The Worker could not parse the request URL."),
    INVALID_SEARCH_QUERY => (400, "invalid_search_query", false, "A search term is missing, blank or exceeds the endpoint's length limit."),
    INVALID_SEARCH_TYPE => (400, "invalid_search_type", false, "The requested search result type is not supported."),
    INVALID_SINCE => (400, "invalid_since", false, "Use an RFC3339 timestamp for since."),
    INVALID_UPC => (400, "invalid_upc", false, "The value is not a supported UPC, EAN or GTIN."),
    INVALID_USAGE_RANGE => (400, "invalid_usage_range", false, "Usage dates must be ordered YYYY-MM-DD values in the retained UTC window."),
    INVALID_USAGE_SELECTOR => (400, "invalid_usage_selector", false, "Use true or false for all, and omit key when all is true."),
    CALLBACK_SECRET_NOT_CONFIGURED => (404, "callback_secret_not_configured", false, "This policy has no configured callback signing secret and allowlisted URL."),
    CANNOT_REVOKE_CURRENT_OWNER => (409, "cannot_revoke_current_owner", false, "Rotate the current owner credential before revoking it."),
    IDEMPOTENCY_CONFLICT => (409, "idempotency_conflict", false, "The same idempotency key was reused with different request data."),
    INVALID_IDEMPOTENCY_KEY => (400, "invalid_idempotency_key", false, "Send 32 cryptographically random bytes as lowercase hex in Idempotency-Key."),
    INVALID_JOB_IDEMPOTENCY_KEY => (400, "invalid_job_idempotency_key", false, "Send one Idempotency-Key of 1 to 128 visible ASCII characters excluding commas."),
    INVALID_KEY_ID => (400, "invalid_key_id", false, "The credential ID must be the 64 lowercase hex characters returned by inventory."),
    INVALID_KEY_LABEL => (400, "invalid_key_label", false, "The callback policy label must be between 1 and 64 UTF-8 bytes."),
    INVALID_OVERLAP => (400, "invalid_overlap", false, "The overlap must be between 60 and 86,400 seconds for owner keys or 0 and 86,400 for callback secrets."),
    KEY_NOT_FOUND => (404, "key_not_found", false, "No credential or eligible callback policy matches the supplied ID or label."),
    KEY_REGISTRY_UNAVAILABLE => (503, "key_registry_unavailable", true, "The Worker could not check or update the credential registry."),
    KEY_ROTATION_IN_PROGRESS => (409, "key_rotation_in_progress", false, "The previous credential is still in its overlap window."),
    JOB_LEDGER_UNAVAILABLE => (503, "job_ledger_unavailable", true, "The Worker could not access the job ledger."),
    JOB_NOT_CANCELLABLE => (409, "job_not_cancellable", false, "The job has already finished."),
    JOB_NOT_RETRYABLE => (409, "job_not_retryable", false, "Only a finished job with failed or cancelled tracks can start a retry."),
    TRACK_NOT_IN_ALBUM => (422, "track_not_in_album", false, "At least one requested track does not belong to this album."),
    LIVE_FAILED => (410, "live_failed", false, "The live job failed or was cancelled, so its track cannot be streamed."),
    LIVE_JOBS_IN_FLIGHT_LIMIT => (429, "live_jobs_in_flight_limit", true, "This key already has its maximum number of open live jobs."),
    LIVE_STALLED => (503, "live_stalled", true, "No part of the live track arrived in time. Retry after Retry-After."),
    LIVE_TRACK_ONLY => (422, "live_track_only", false, "Only a track job can have live priority."),
    JOBS_IN_FLIGHT_LIMIT => (429, "jobs_in_flight_limit", true, "This key already has its maximum number of active jobs."),
    LENGTH_REQUIRED => (411, "length_required", false, "A valid Content-Length header is required for this request."),
    LINK_INVALID_OR_EXPIRED => (403, "link_invalid_or_expired", false, "The proof for a stored-file GET or HEAD is missing, expired, or invalid for the current key and file. GET provides this code in its error body. HEAD returns status 403 and provides this code in X-Error-Code."),
    METHOD_NOT_ALLOWED => (405, "method_not_allowed", false, "The method is unsupported for the route. Read the Allow header."),
    NOT_FOUND => (404, "not_found", false, "The route, upstream resource or caller-owned job or file could not be found or is not visible to this key."),
    PLAYLIST_HAS_NO_TRACKS => (422, "playlist_has_no_tracks", false, "The playlist has no usable tracks for a job."),
    PLAYLIST_PAGINATION_INVALID => (502, "playlist_pagination_invalid", false, "The upstream playlist pages were inconsistent and a complete playlist could not be built."),
    PLAYLIST_TOO_LARGE => (422, "playlist_too_large", false, "The playlist exceeds the 200-track job limit."),
    PLAYLIST_TRACK_UNAVAILABLE => (422, "playlist_track_unavailable", false, "At least one playlist entry lacks a usable track identifier."),
    QUERY_TOO_LONG => (400, "query_too_long", false, "The encoded query string exceeds 4,096 bytes."),
    QUEUE_UNAVAILABLE => (503, "queue_unavailable", true, "The job could not be queued for processing."),
    RANGE_NOT_SATISFIABLE => (416, "range_not_satisfiable", false, "The requested byte range does not overlap the file. Content-Range contains the file size."),
    RATE_LIMIT_EXCEEDED => (429, "rate_limit_exceeded", true, "This key has exhausted its Worker request budget. Read the Retry-After header."),
    RATE_LIMIT_UNAVAILABLE => (503, "rate_limit_unavailable", true, "The Worker could not check the request budget for the key."),
    SESSION_CONFLICT => (503, SESSION_CONFLICT_CODE, true, "The upstream reported another playback session or interrupted the transfer session."),
    SESSION_EXPIRED => (503, "session_expired", false, "The upstream rejected the owner's session and the Worker could not renew it."),
    SESSION_UNAVAILABLE => (503, "session_unavailable", true, "The owner session could not be established or read at this time."),
    SESSION_UNCONFIGURED => (503, "session_unconfigured", false, "The Worker has no configured owner sign-in."),
    SESSION_UPSTREAM_ERROR => (502, "session_upstream_error", true, "An upstream error prevented the owner session request from completing."),
    SESSION_UPSTREAM_RATE_LIMITED => (503, "session_upstream_rate_limited", true, "The upstream rate-limited the owner session request."),
    START_CLOSED => (410, "start_closed", false, "This start was closed, so it can no longer create a job."),
    START_REQUIRED => (409, "start_required", false, "Services can only create a job with a start. Open one with POST /v1/starts."),
    STORAGE_UNAVAILABLE => (503, "storage_unavailable", true, "The Worker could not read the stored job file."),
    TRACK_RESTRICTED => (403, "track_restricted", false, "The upstream denied playback or download of the track."),
    TRACK_UNAVAILABLE => (422, "track_unavailable", false, "The track metadata cannot be used to create a download job."),
    TRANSFERS_BUSY => (503, "transfers_busy", true, "No transfer slot is ready. Wait for Retry-After before requesting another transfer."),
    UNAUTHORIZED => (401, "unauthorized", false, "The bearer key is missing, invalid, revoked or lacks catalog scope on a catalog operation."),
    UNKNOWN_FIELD => (400, "unknown_field", false, "The job request contains a field outside type, id, quality, callback_url, max_retries, track_ids and priority."),
    UNSUPPORTED_FILE => (502, "unsupported_file", false, "The upstream audio cannot be tagged as FLAC or MP3."),
    UPSTREAM_AUTHENTICATION_REQUIRED => (502, "upstream_authentication_required", false, "The catalog request was rejected because upstream authentication was required."),
    UPSTREAM_CATALOG_TIMEOUT => (503, "upstream_catalog_timeout", true, "The upstream catalog request exceeded its last attempt deadline."),
    UPSTREAM_CIRCUIT_OPEN => (503, "upstream_circuit_open", true, "This Worker isolate has temporarily paused upstream catalog calls after failures."),
    CREDENTIALS => (503, "upstream_credentials_unavailable", true, "Usable upstream credentials were unavailable."),
    UPSTREAM => (502, "upstream_error", true, "The upstream request failed or its response could not be used."),
    UPSTREAM_RATE_LIMITED => (503, "upstream_rate_limited", true, "The upstream throttled the request or the shared upstream pacing clock could not grant a permit in time. Honor Retry-After."),
    UPSTREAM_REJECTED_QUERY => (400, "upstream_rejected_query", false, "The upstream rejected the catalog query."),
    UPSTREAM_TIMEOUT => (502, "upstream_timeout", true, "The upstream file host timed out before starting a queued track transfer."),
    UPSTREAM_UNAVAILABLE => (503, "upstream_unavailable", true, "The upstream catalog returned a server error or could not be reached."),
}

impl ApiError {
    pub(crate) fn code(&self) -> &'static str {
        self.code
    }

    pub(crate) fn status(&self) -> u16 {
        self.status
    }

    pub(crate) fn retryable(&self) -> bool {
        self.retryable
    }

    pub(crate) fn retry_after(&self) -> Option<u64> {
        self.retry_after
    }

    pub(crate) fn with_retry_after(mut self, seconds: u64) -> Self {
        self.retry_after = Some(seconds);
        self
    }

    pub(crate) fn restriction(&self) -> Option<&str> {
        self.restriction.as_deref()
    }

    pub(crate) fn track_restricted(restriction: Option<&StoreCode>) -> Self {
        Self {
            restriction: restriction.map(|code| Box::from(code.as_str())),
            ..Self::TRACK_RESTRICTED
        }
    }

    pub(crate) fn range_not_satisfiable(size: u64, etag: String, last_modified: String) -> Self {
        Self {
            range: Some(Box::new(UnsatisfiedRange {
                size,
                etag,
                last_modified,
            })),
            ..Self::RANGE_NOT_SATISFIABLE
        }
    }

    pub(crate) fn retry_after_header(&self) -> Option<u64> {
        let seconds = self.retry_after.or(match self.status {
            429 => Some(60),
            503 if self.code == Self::SESSION_EXPIRED.code => {
                Some(crate::session::EXPIRED_BACKOFF_SECONDS)
            }
            503 => Some(5),
            _ => None,
        });
        seconds.map(|seconds| seconds.max(1))
    }

    pub(crate) fn body(&self, request_id: &str) -> Value {
        let mut body = json!({
            "error": {
                "code": self.code,
                "message": self.message,
                "retryable": self.retryable(),
                "request_id": request_id,
            }
        });
        if let Some(restriction) = &self.restriction {
            body["error"]["restriction"] = json!(restriction);
        }
        body
    }

    pub(crate) fn response(
        &self,
        request_id: &str,
        head: bool,
        methods: &[&str],
    ) -> Result<Response> {
        let builder = Response::builder().with_status(self.status);
        let mut response = if head {
            builder.with_header("X-Error-Code", self.code)?.empty()
        } else {
            builder.from_json(&self.body(request_id))?
        };
        let headers = response.headers_mut();
        match self.status {
            401 => headers.set("WWW-Authenticate", "Bearer")?,
            405 => headers.set("Allow", &methods.join(", "))?,
            _ => {}
        }
        if let Some(seconds) = self.retry_after_header() {
            headers.set("Retry-After", &seconds.to_string())?;
        }
        if let Some(range) = &self.range {
            headers.set("Content-Range", &format!("bytes */{}", range.size))?;
            headers.set("Accept-Ranges", "bytes")?;
            headers.set("ETag", &range.etag)?;
            headers.set("Last-Modified", &range.last_modified)?;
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
            CreateError::InvalidPriority => Self::INVALID_PRIORITY,
            CreateError::LiveTrackOnly => Self::LIVE_TRACK_ONLY,
            CreateError::InvalidQuality => Self::INVALID_QUALITY,
            CreateError::InvalidTrackIds => Self::INVALID_TRACK_IDS,
            CreateError::UnknownField => Self::UNKNOWN_FIELD,
        }
    }
}

impl From<PlanError> for ApiError {
    fn from(error: PlanError) -> Self {
        match error {
            PlanError::AlbumHasNoTracks => Self::ALBUM_HAS_NO_TRACKS,
            PlanError::AlbumTooLarge => Self::ALBUM_TOO_LARGE,
            PlanError::OtherRelease => Self::UPSTREAM,
            PlanError::PlaylistHasNoTracks => Self::PLAYLIST_HAS_NO_TRACKS,
            PlanError::PlaylistTooLarge => Self::PLAYLIST_TOO_LARGE,
            PlanError::PlaylistTrackUnavailable => Self::PLAYLIST_TRACK_UNAVAILABLE,
            PlanError::TrackNotInAlbum => Self::TRACK_NOT_IN_ALBUM,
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
            SessionError::RateLimited { retry_after } => retry_after
                .map_or(Self::SESSION_UPSTREAM_RATE_LIMITED, |seconds| {
                    Self::SESSION_UPSTREAM_RATE_LIMITED.with_retry_after(u64::from(seconds))
                }),
        }
    }
}
