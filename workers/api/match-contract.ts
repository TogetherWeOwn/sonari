/** Use exactly one lookup mode. */
export type MatchLookup =
  | { isrc: string; upc?: never; artist?: never; title?: never }
  | { upc: string; isrc?: never; artist?: never; title?: never }
  | { artist: string; title: string; isrc?: never; upc?: never };

export type MatchQuery = MatchLookup & {
  /** Maximum candidates, from 1 to 50. Defaults to 10. */
  limit?: number;
  /** Expected duration in seconds, from 1 to 4294967295. */
  duration?: number;
  /** Prefer explicit (true) or clean (false) versions. */
  explicit?: boolean;
};

export interface MatchCandidate {
  track_id: string;
  title: string;
  version: string | null;
  artists: { id: string | null; name: string; role: "main" | "featured" }[];
  isrc: string | null;
  upc: string | null;
  disc_number: number | null;
  track_number: number | null;
  duration: number | null;
  album: { id: string; title: string } | null;
  quality: {
    max_bit_depth: number | null;
    max_sample_rate_khz: number | null;
    hires: boolean | null;
    hires_streamable: boolean | null;
  };
  explicit: boolean | null;
  confidence: number;
  /** Human-readable explanation of confidence; display only. */
  reason: string;
}

export interface MatchResult {
  items: MatchCandidate[];
}

export type MatchBatchItemErrorCode =
  | "internal_error"
  | "invalid_duration"
  | "invalid_explicit"
  | "invalid_identifier"
  | "invalid_isrc"
  | "invalid_match_query"
  | "invalid_pagination"
  | "invalid_search_query"
  | "invalid_upc"
  | "job_ledger_unavailable"
  | "not_found"
  | "session_expired"
  | "session_upstream_rate_limited"
  | "upstream_authentication_required"
  | "upstream_catalog_timeout"
  | "upstream_circuit_open"
  | "upstream_credentials_unavailable"
  | "upstream_error"
  | "upstream_rate_limited"
  | "upstream_rejected_query"
  | "upstream_unavailable";

export type MatchBatchRequestErrorCode =
  | "body_too_large"
  | "internal_error"
  | "invalid_json"
  | "invalid_match_batch_size"
  | "invalid_request_url"
  | "key_registry_unavailable"
  | "method_not_allowed"
  | "rate_limit_exceeded"
  | "rate_limit_unavailable"
  | "unauthorized";

export interface MatchBatchRequest {
  /** 1 to 50 lookups. */
  items: MatchQuery[];
}

export type MatchBatchItem = MatchResult | {
  error: {
    code: MatchBatchItemErrorCode;
    message: string;
    retryable: boolean;
    request_id: string;
    /** Minimum wait before retrying this lookup, if supplied. */
    retry_after_seconds?: number;
  };
};

export interface MatchBatchResult {
  /** One outcome per input, in request order. */
  items: MatchBatchItem[];
}
