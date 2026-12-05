use serde_json::{json, Value};
use worker::{Response, Result, Url};

const API: &str = "/api.json/0.2/";
const FLAC_URL: &str = "https://audio.example.invalid/fixture.flac";
const FLAC: &[u8] = include_bytes!("../../../../crates/core/src/tagger/testdata/input.flac");
const FIRST_TRACK: u64 = 700_000;

pub(super) fn respond(url: &Url) -> Result<Response> {
    let response = match url.host_str() {
        Some("www.qobuz.com") => api_response(url),
        Some("audio.example.invalid") if url.path() == "/fixture.flac" => {
            worker::console_log!(r#"{{"event":"load_fixture_audio_fetch"}}"#);
            let chunks = FLAC
                .chunks(4096)
                .map(|chunk| Ok::<_, worker::Error>(chunk.to_vec()));
            let mut response = Response::from_stream(futures_util::stream::iter(chunks))?;
            response.headers_mut().set("Content-Type", "audio/flac")?;
            response
                .headers_mut()
                .set("Content-Length", &FLAC.len().to_string())?;
            return Ok(response);
        }
        _ => None,
    };
    match response {
        Some(value) => Response::from_json(&value),
        None => Response::error("No fixture for request", 404),
    }
}

fn api_response(url: &Url) -> Option<Value> {
    let param = |name| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    };
    let track_id = || {
        let id = param("track_id")?
            .parse::<u64>()
            .ok()?
            .checked_sub(FIRST_TRACK)?;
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
            result["tracks"] = json!({
                "items": (1..=3).map(|number| track(id, number, false)).collect::<Vec<_>>(),
                "total": 3,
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
            json!({"user_auth_token": "fixture-user", "user": {"id": 1}})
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
        "tracks_count": 3,
        "media_count": 1,
        "maximum_bit_depth": 16,
        "maximum_sampling_rate": 44.1,
    })
}

fn track(id: u64, number: u64, embed_album: bool) -> Value {
    let isrc_id = if id == 902 { 901 } else { id };
    let mut result = json!({
        "id": FIRST_TRACK + id * 10 + number,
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
