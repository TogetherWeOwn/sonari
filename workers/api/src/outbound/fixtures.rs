use serde_json::{json, Value};
use worker::{Request, Response, Result, Url};

const API: &str = "/api.json/0.2/";
const FLAC_URL: &str = "https://audio.example.invalid/fixture.flac";
const FLAC: &[u8] = include_bytes!("../../../../crates/core/src/tagger/testdata/input.flac");
const FIRST_TRACK: u64 = 700_000;
/// A full-length album whose ledger fails each track's first upload checkpoint.
const FAULT_ALBUM: u64 = 990;
const FAULT_TRACKS: u64 = 16;
const FAULT_FIRST_TRACK: u64 = 800_000;

const COEXIST_USER: &str = "fixture-coexist-user";
const COEXIST_SESSION_PREFIX: &str = "fixture-coexist-session-";
const RETRY_AFTER: &str = "25";

pub(super) fn respond(request: &Request) -> Result<Response> {
    let url = request.url()?;
    let token = request.headers().get("X-User-Auth-Token")?;
    let track = match url.host_str() {
        Some("www.qobuz.com") => coexist_track(&url, &["track/get", "track/getFileUrl"]),
        Some("audio.example.invalid") => coexist_track(&url, &["/fixture.flac"]),
        _ => None,
    };
    if let Some(track) = track {
        return coexist_response(&url, track, token.as_deref());
    }

    let response = match url.host_str() {
        Some("www.qobuz.com") => api_response(&url, token.as_deref()),
        Some("audio.example.invalid") if url.path() == "/fixture.flac" => return audio(),
        _ => None,
    };
    match response {
        Some(value) => Response::from_json(&value),
        None => Response::error("No fixture for request", 404),
    }
}

fn audio() -> Result<Response> {
    worker::console_log!(r#"{{"event":"load_fixture_audio_fetch"}}"#);
    let chunks = FLAC
        .chunks(4096)
        .map(|chunk| Ok::<_, worker::Error>(chunk.to_vec()));
    let mut response = Response::from_stream(futures_util::stream::iter(chunks))?;
    response.headers_mut().set("Content-Type", "audio/flac")?;
    response
        .headers_mut()
        .set("Content-Length", &FLAC.len().to_string())?;
    Ok(response)
}

fn coexist_track(url: &Url, endpoints: &[&str]) -> Option<u64> {
    if !endpoints.contains(&url.path().strip_prefix(API).unwrap_or(url.path())) {
        return None;
    }
    let (_, value) = url.query_pairs().find(|(key, _)| key == "track_id")?;
    let id = value.parse::<u64>().ok()?;
    (id >= 10_000_000_000_000 && (1..=4).contains(&(id % 10))).then_some(id)
}

fn coexist_response(url: &Url, id: u64, token: Option<&str>) -> Result<Response> {
    let mode = id % 10;
    let until = id / 10;
    let active = crate::now_ms() < until;
    match url.path().strip_prefix(API).unwrap_or(url.path()) {
        "track/get" => {
            let mut info = track(1, 1, true);
            info["id"] = json!(id);
            info["isrc"] = json!(format!("ZZCOX26{:05}", id % 100_000));
            Response::from_json(&info)
        }
        "track/getFileUrl" if mode == 1 && active => {
            let mut response =
                Response::from_json(&json!({"code": "SessionConflict"}))?.with_status(409);
            response.headers_mut().set("Retry-After", RETRY_AFTER)?;
            Ok(response)
        }
        "track/getFileUrl" => {
            // Both the player and Worker represent the same simulated account.
            // The account stays signed in when the Worker renews its stale token.
            let issued = token
                .and_then(|token| token.strip_prefix(COEXIST_SESSION_PREFIX))
                .and_then(|stamp| stamp.parse::<u64>().ok())
                .unwrap_or_default();
            if issued == 0 || mode == 4 || (mode == 2 && !active && issued < until) {
                return Ok(
                    Response::from_json(&json!({"code": "SessionRevoked"}))?.with_status(401)
                );
            }
            Response::from_json(
                &json!({"url": format!("{FLAC_URL}?track_id={id}"), "format_id": 6}),
            )
        }
        "/fixture.flac" if (mode == 2 && active) || mode == 3 => {
            let body =
                br#"{"error":{"code":"SessionTerminated","detail":"fixture-private-diagnostic"}}"#;
            let chunks = futures_util::stream::iter([Ok::<_, worker::Error>(body.to_vec())]);
            let mut response = Response::from_stream(chunks)?.with_status(403);
            response
                .headers_mut()
                .set("Content-Type", "application/json")?;
            response.headers_mut().set("Retry-After", RETRY_AFTER)?;
            Ok(response)
        }
        "/fixture.flac" => audio(),
        _ => Response::error("No fixture for request", 404),
    }
}

/// Whether the ledger should simulate a restart for this job.
pub(crate) fn ledger_fault(catalog_id: &str) -> bool {
    catalog_id == format!("load{FAULT_ALBUM:03}")
}

fn track_count(album: u64) -> u64 {
    if album == FAULT_ALBUM {
        FAULT_TRACKS
    } else {
        3
    }
}

fn track_number(album: u64, number: u64) -> u64 {
    if album == FAULT_ALBUM {
        FAULT_FIRST_TRACK + number
    } else {
        FIRST_TRACK + album * 10 + number
    }
}

fn api_response(url: &Url, token: Option<&str>) -> Option<Value> {
    let param = |name| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    };
    let track_id = || {
        let id = param("track_id")?.parse::<u64>().ok()?;
        if let Some(number) = id
            .checked_sub(FAULT_FIRST_TRACK)
            .filter(|number| (1..=FAULT_TRACKS).contains(number))
        {
            return Some((FAULT_ALBUM, number));
        }
        let id = id.checked_sub(FIRST_TRACK)?;
        let (album, number) = (id / 10, id % 10);
        ((1..=999).contains(&album) && (1..=3).contains(&number)).then_some((album, number))
    };
    Some(match url.path().strip_prefix(API)? {
        "catalog/search" | "track/search" => {
            json!({"tracks": {"items": [track(1, 1, true)], "total": 1}})
        }
        "album/get" => {
            let id = param("album_id")?
                .strip_prefix("load")?
                .parse::<u64>()
                .ok()?;
            if !(1..=999).contains(&id) {
                return None;
            }
            let mut result = album(id);
            let count = track_count(id);
            result["tracks"] = json!({
                "items": (1..=count).map(|number| track(id, number, false)).collect::<Vec<_>>(),
                "total": count,
            });
            result
        }
        "track/get" => {
            let (id, number) = track_id()?;
            track(id, number, true)
        }
        "track/getFileUrl" => {
            track_id()?;
            worker::console_log!(r#"{{"event":"load_fixture_sign_fetch"}}"#);
            json!({"url": FLAC_URL, "format_id": 6})
        }
        "user/login" => {
            worker::console_log!(r#"{{"event":"load_fixture_login"}}"#);
            let token = if token.is_some_and(|token| {
                token == COEXIST_USER || token.starts_with(COEXIST_SESSION_PREFIX)
            }) {
                format!("{COEXIST_SESSION_PREFIX}{}", crate::now_ms())
            } else {
                "fixture-user".into()
            };
            json!({"user_auth_token": token, "user": {"id": 1}})
        }
        "user/get" => json!({"id": 1}),
        _ => return None,
    })
}

fn album(id: u64) -> Value {
    let upc_id = if id == 904 { 903 } else { id };
    json!({
        "id": format!("load{id:03}"),
        "title": format!("Load fixture album {id}"),
        "upc": format!("9900000000{upc_id:03}"),
        "tracks_count": track_count(id),
        "media_count": 1,
        "maximum_bit_depth": 16,
        "maximum_sampling_rate": 44.1,
    })
}

fn track(id: u64, number: u64, embed_album: bool) -> Value {
    let isrc_id = if id == 902 { 901 } else { id };
    let mut result = json!({
        "id": track_number(id, number),
        "title": format!("Load fixture track {number}"),
        "isrc": format!("ZZTST26{isrc_id:03}{number:02}"),
        "track_number": number,
        "media_number": 1,
        "duration": 120,
        "performer": {"name": "Load fixture artist"},
        "maximum_bit_depth": 16,
        "maximum_sampling_rate": 44.1,
    });
    if embed_album {
        result["album"] = album(id);
    }
    result
}
