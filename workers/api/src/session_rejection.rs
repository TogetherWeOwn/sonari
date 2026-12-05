use serde_json::Value;
use worker::Headers;

use crate::{upstream, ApiError};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SessionRejection {
    Conflict,
    Revoked,
}

impl SessionRejection {
    pub(crate) fn from_json(body: &Value) -> Option<Self> {
        let fields = [body, &body["error"]];
        let codes = fields.iter().filter_map(|field| field["code"].as_str());
        let messages = fields.iter().filter_map(|field| field["message"].as_str());
        let mut rejection = None;
        for value in codes.chain(messages) {
            match value
                .trim()
                .trim_end_matches('.')
                .to_ascii_lowercase()
                .as_str()
            {
                "sessionconflict"
                | "session_conflict"
                | "concurrentstreamlimit"
                | "concurrent_stream_limit"
                | "your account is already streaming on another device"
                | "your account is being used on another device" => return Some(Self::Conflict),
                "sessionrevoked"
                | "session_revoked"
                | "sessionterminated"
                | "session_terminated"
                | "your session has been revoked" => {
                    rejection = Some(Self::Revoked);
                }
                _ => {}
            }
        }
        rejection
    }

    pub(crate) fn retry_later(headers: &Headers) -> ApiError {
        let error = ApiError::SESSION_CONFLICT;
        match upstream::retry_hint(headers).filter(|&seconds| seconds > 0) {
            Some(seconds) => error.with_retry_after(u64::from(seconds)),
            None => error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_explicit_session_indicators_are_classified() {
        assert_eq!(
            SessionRejection::from_json(&json!({
                "error": {"code": "SESSION_TERMINATED", "detail": "fixture secret"},
            })),
            Some(SessionRejection::Revoked)
        );
        assert_eq!(
            SessionRejection::from_json(&json!({
                "code": "SessionRevoked",
                "message": "Your account is already streaming on another device.",
            })),
            Some(SessionRejection::Conflict)
        );
        for body in [
            json!({"code": 403, "message": "Access Denied"}),
            json!({"error": {"code": "RequestExpired", "message": "Signature expired"}}),
            json!({"code": "TrackRestrictedByTerritory", "detail": "SessionConflict"}),
        ] {
            assert_eq!(SessionRejection::from_json(&body), None);
        }
    }
}
