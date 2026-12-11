mod ledger;
mod live;
mod policy;
mod signing;
mod upload;
mod usage;

pub use ledger::*;
pub use live::*;
pub use policy::*;
pub use signing::*;
pub use upload::*;
pub use usage::*;

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::resolve::{resolve_url, valid_id, Kind};

/// The upstream falls back to the best tier it can serve.
pub const QUALITIES: [u8; 4] = [27, 7, 6, 5];
pub const DEFAULT_QUALITY: u8 = 27;
pub const MAX_TRACKS: usize = 200;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    Track,
    Album,
    Playlist,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    #[default]
    Normal,
    Live,
}

#[derive(Debug, PartialEq)]
pub struct CreateRequest {
    pub kind: JobKind,
    pub priority: Priority,
    pub id: String,
    pub quality: u8,
    pub callback_url: Option<String>,
    pub max_retries: Option<u32>,
    pub track_ids: Option<BTreeSet<u64>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CreateError {
    InvalidCallbackUrl,
    InvalidIdentifier,
    InvalidJobType,
    InvalidJson,
    InvalidQuality,
    InvalidMaxRetries,
    InvalidPriority,
    InvalidTrackIds,
    LiveTrackOnly,
    UnknownField,
}

impl CreateRequest {
    pub fn parse(body: &[u8]) -> Result<Self, CreateError> {
        let value: Value = serde_json::from_slice(body).map_err(|_| CreateError::InvalidJson)?;
        let object = value.as_object().ok_or(CreateError::InvalidJson)?;
        if object.keys().any(|key| {
            !matches!(
                key.as_str(),
                "type"
                    | "id"
                    | "quality"
                    | "callback_url"
                    | "max_retries"
                    | "track_ids"
                    | "priority"
            )
        }) {
            return Err(CreateError::UnknownField);
        }
        let kind = match object.get("type").and_then(Value::as_str) {
            Some("track") => JobKind::Track,
            Some("album") => JobKind::Album,
            Some("playlist") => JobKind::Playlist,
            _ => return Err(CreateError::InvalidJobType),
        };
        let priority = match object.get("priority").and_then(Value::as_str) {
            _ if matches!(object.get("priority"), None | Some(Value::Null)) => Priority::Normal,
            Some("normal") => Priority::Normal,
            Some("live") => Priority::Live,
            _ => return Err(CreateError::InvalidPriority),
        };
        if priority == Priority::Live && kind != JobKind::Track {
            return Err(CreateError::LiveTrackOnly);
        }
        let id = match object.get("id") {
            Some(Value::String(id)) => id.clone(),
            Some(Value::Number(id)) => id.to_string(),
            _ => return Err(CreateError::InvalidIdentifier),
        };
        let id = match kind {
            _ if valid_id(&id) => id,
            JobKind::Playlist => {
                resolve_url(&id)
                    .filter(|reference| reference.kind == Kind::Playlist)
                    .ok_or(CreateError::InvalidIdentifier)?
                    .id
            }
            _ => return Err(CreateError::InvalidIdentifier),
        };
        let quality = match object.get("quality") {
            None | Some(Value::Null) => DEFAULT_QUALITY,
            Some(Value::Number(number)) => number
                .as_u64()
                .and_then(|value| u8::try_from(value).ok())
                .ok_or(CreateError::InvalidQuality)?,
            Some(Value::String(text)) => text.parse().map_err(|_| CreateError::InvalidQuality)?,
            Some(_) => return Err(CreateError::InvalidQuality),
        };
        if !QUALITIES.contains(&quality) {
            return Err(CreateError::InvalidQuality);
        }
        let callback_url = match object.get("callback_url") {
            None | Some(Value::Null) => None,
            Some(Value::String(url)) => Some(url.clone()),
            Some(_) => return Err(CreateError::InvalidCallbackUrl),
        };
        let max_retries = match object.get("max_retries") {
            None => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .and_then(|value| u32::try_from(value).ok())
                    .filter(|&value| value <= MAX_JOB_RETRIES)
                    .ok_or(CreateError::InvalidMaxRetries)?,
            ),
        };
        let track_ids = object
            .get("track_ids")
            .map(|value| {
                let items = value
                    .as_array()
                    .filter(|items| {
                        kind == JobKind::Album && (1..=MAX_TRACKS).contains(&items.len())
                    })
                    .ok_or(CreateError::InvalidTrackIds)?;
                let ids = items
                    .iter()
                    .map(|id| {
                        id.as_u64()
                            .or_else(|| {
                                let id = id.as_str()?;
                                id.bytes()
                                    .all(|byte| byte.is_ascii_digit())
                                    .then_some(id)?
                                    .parse()
                                    .ok()
                            })
                            .filter(|&id| id > 0)
                            .ok_or(CreateError::InvalidTrackIds)
                    })
                    .collect::<Result<BTreeSet<_>, _>>()?;
                if ids.len() != items.len() {
                    return Err(CreateError::InvalidTrackIds);
                }
                Ok(ids)
            })
            .transpose()?;
        Ok(Self {
            kind,
            priority,
            id,
            quality,
            callback_url,
            max_retries,
            track_ids,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlannedTrack {
    pub track_id: String,
    pub disc: u32,
    pub number: u32,
    pub title: Option<String>,
    pub isrc: Option<String>,
}

#[derive(Debug, PartialEq)]
pub struct Plan {
    pub title: Option<String>,
    pub upc: Option<String>,
    pub tracks: Vec<PlannedTrack>,
    pub assets: Vec<(AssetKind, String)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanError {
    AlbumHasNoTracks,
    AlbumTooLarge,
    PlaylistHasNoTracks,
    PlaylistTooLarge,
    PlaylistTrackUnavailable,
    TrackNotInAlbum,
    TrackUnavailable,
}

pub fn plan(
    kind: JobKind,
    object: &Value,
    track_ids: Option<&BTreeSet<u64>>,
) -> Result<Plan, PlanError> {
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let planned = |track: &Value| -> Option<PlannedTrack> {
        let track_id = match &track["id"] {
            Value::String(id) => id.clone(),
            Value::Number(id) => id.to_string(),
            _ => return None,
        };
        valid_id(&track_id).then(|| PlannedTrack {
            track_id,
            disc: number(&track["disc_number"]).unwrap_or(1),
            number: number(&track["track_number"]).unwrap_or(0),
            title: text(&track["title"]),
            isrc: text(&track["isrc"]),
        })
    };
    let (tracks, album) = match kind {
        JobKind::Track => (
            vec![planned(object).ok_or(PlanError::TrackUnavailable)?],
            &object["album"],
        ),
        JobKind::Album => {
            let page = &object["tracks"];
            let items = page["items"]
                .as_array()
                .ok_or(PlanError::AlbumHasNoTracks)?;
            let total = page["total"]
                .as_u64()
                .or_else(|| object["tracks_count"].as_u64())
                .unwrap_or(items.len() as u64);
            let incomplete =
                total != items.len() as u64 || page["offset"].as_u64().unwrap_or(0) != 0;
            let tracks = if let Some(ids) = track_ids {
                let mut missing = ids.clone();
                let selected: Vec<_> = items
                    .iter()
                    .filter_map(planned)
                    .filter(|track| {
                        track
                            .track_id
                            .parse::<u64>()
                            .is_ok_and(|id| missing.remove(&id))
                    })
                    .collect();
                if !missing.is_empty() {
                    return Err(if incomplete {
                        PlanError::AlbumTooLarge
                    } else {
                        PlanError::TrackNotInAlbum
                    });
                }
                selected
            } else if incomplete || items.len() > MAX_TRACKS {
                return Err(PlanError::AlbumTooLarge);
            } else {
                items
                    .iter()
                    .map(|track| planned(track).ok_or(PlanError::AlbumTooLarge))
                    .collect::<Result<Vec<_>, _>>()?
            };
            if tracks.is_empty() {
                return Err(PlanError::AlbumHasNoTracks);
            }
            (tracks, object)
        }
        JobKind::Playlist => {
            let items = object["tracks"]["items"]
                .as_array()
                .filter(|items| !items.is_empty())
                .ok_or(PlanError::PlaylistHasNoTracks)?;
            if items.len() > MAX_TRACKS {
                return Err(PlanError::PlaylistTooLarge);
            }
            let tracks = items
                .iter()
                .map(|track| planned(track).ok_or(PlanError::PlaylistTrackUnavailable))
                .collect::<Result<Vec<_>, _>>()?;
            (tracks, &Value::Null)
        }
    };
    let mut assets = Vec::new();
    let cover = &object["cover"];
    if let Some(url) = cover["max"]
        .as_str()
        .or_else(|| cover["large"].as_str())
        .filter(|url| url.starts_with("https://"))
    {
        assets.push((AssetKind::Cover, url.to_owned()));
    }
    for goodie in album["goodies"].as_array().into_iter().flatten() {
        if let Some(url) = goodie["url"]
            .as_str()
            .filter(|url| url.starts_with("https://"))
            .filter(|url| {
                Url::parse(url)
                    .is_ok_and(|parsed| parsed.path().to_ascii_lowercase().ends_with(".pdf"))
            })
        {
            assets.push((AssetKind::Booklet, url.to_owned()));
        }
    }
    Ok(Plan {
        title: text(&object["title"]),
        upc: text(&object["upc"]).or_else(|| text(&album["upc"])),
        tracks,
        assets,
    })
}

fn number(value: &Value) -> Option<u32> {
    value.as_u64().and_then(|value| u32::try_from(value).ok())
}

pub fn valid_file_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

pub fn valid_job_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}

pub fn object_key(job: &str, name: &str) -> String {
    format!("jobs/{job}/{name}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn create_request_validates_every_field() {
        let parsed =
            CreateRequest::parse(br#"{"type":"album","id":"0035100000000","quality":7}"#).unwrap();
        assert_eq!(parsed.kind, JobKind::Album);
        assert_eq!(parsed.quality, 7);
        assert_eq!(parsed.callback_url, None);
        assert_eq!(parsed.max_retries, None);
        let parsed = CreateRequest::parse(
            br#"{"type":"track","id":123,"callback_url":"https://hooks.example/done","max_retries":0}"#,
        )
        .unwrap();
        assert_eq!(parsed.id, "123");
        assert_eq!(parsed.quality, DEFAULT_QUALITY);
        assert_eq!(parsed.max_retries, Some(0));
        assert_eq!(
            parsed.callback_url.as_deref(),
            Some("https://hooks.example/done")
        );
        for body in [
            &br#"{"type":"playlist","id":123}"#[..],
            br#"{"type":"playlist","id":"123"}"#,
            br#"{"type":"playlist","id":"https://open.qobuz.com/playlist/123?share=1"}"#,
        ] {
            let playlist = CreateRequest::parse(body).unwrap();
            assert_eq!(playlist.kind, JobKind::Playlist);
            assert_eq!(playlist.id, "123");
        }
        let live = CreateRequest::parse(br#"{"type":"track","id":"1","priority":"live"}"#).unwrap();
        assert_eq!(live.priority, Priority::Live);
        assert_eq!(parsed.priority, Priority::Normal);
        for (body, error) in [
            (
                &br#"{"type":"album","id":"1","priority":"live"}"#[..],
                CreateError::LiveTrackOnly,
            ),
            (
                br#"{"type":"track","id":"1","priority":"urgent"}"#,
                CreateError::InvalidPriority,
            ),
            (&b"nope"[..], CreateError::InvalidJson),
            (
                br#"{"type":"track","id":"1","max_retries":7}"#,
                CreateError::InvalidMaxRetries,
            ),
            (
                br#"{"type":"track","id":"1","max_retries":-1}"#,
                CreateError::InvalidMaxRetries,
            ),
            (
                br#"{"type":"artist","id":"1"}"#,
                CreateError::InvalidJobType,
            ),
            (
                br#"{"type":"playlist","id":"https://open.qobuz.com/album/1"}"#,
                CreateError::InvalidIdentifier,
            ),
            (
                br#"{"type":"playlist","id":"https://other.example/playlist/1"}"#,
                CreateError::InvalidIdentifier,
            ),
            (
                br#"{"type":"album","id":"../x"}"#,
                CreateError::InvalidIdentifier,
            ),
            (
                br#"{"type":"album","id":"1","quality":8}"#,
                CreateError::InvalidQuality,
            ),
            (
                br#"{"type":"album","id":"1","callback_url":5}"#,
                CreateError::InvalidCallbackUrl,
            ),
            (
                br#"{"type":"album","id":"1","extra":true}"#,
                CreateError::UnknownField,
            ),
        ] {
            assert_eq!(CreateRequest::parse(body), Err(error));
        }
    }

    #[test]
    fn album_plan_lists_tracks_cover_and_booklets() {
        let album = json!({
            "id": "a1", "title": "Synthetic", "upc": "0035100000000",
            "cover": {"max": "https://images.example/a1_org.jpg", "large": "https://images.example/a1_600.jpg"},
            "goodies": [{"name": "Booklet", "url": "https://images.example/booklet.pdf"}, {"url": "http://insecure.example/x.pdf"}],
            "tracks": {"total": 2, "items": [
                {"id": "11", "title": "One", "isrc": "XYABC0100001", "disc_number": 1, "track_number": 1},
                {"id": 12, "title": "Two", "disc_number": 2, "track_number": 1}
            ]}
        });
        let plan = plan(JobKind::Album, &album, None).unwrap();
        assert_eq!(plan.upc.as_deref(), Some("0035100000000"));
        assert_eq!(plan.tracks.len(), 2);
        assert_eq!(plan.tracks[1].track_id, "12");
        assert_eq!(plan.tracks[1].disc, 2);
        assert_eq!(
            plan.assets,
            vec![
                (
                    AssetKind::Cover,
                    "https://images.example/a1_org.jpg".to_owned()
                ),
                (
                    AssetKind::Booklet,
                    "https://images.example/booklet.pdf".to_owned()
                ),
            ]
        );
        let truncated = json!({"tracks": {"total": 3, "items": [{"id": "1"}]}});
        assert_eq!(plan_error(&truncated), PlanError::AlbumTooLarge);
        assert_eq!(
            plan_error(&json!({"tracks": {"items": []}})),
            PlanError::AlbumHasNoTracks
        );
    }

    #[test]
    fn album_plan_matches_booklets_by_url_path() {
        for (url, is_booklet) in [
            ("https://images.example/booklet.pdf?x=y", true),
            ("https://images.example/booklet.pdf#page=2", true),
            ("https://images.example/booklet.PDF", true),
            ("https://images.example/cover.jpg", false),
            ("https://images.example/cover.jpg?file=booklet.pdf", false),
            ("https://images.example/cover.jpg#booklet.pdf", false),
        ] {
            let album = json!({
                "goodies": [{"url": url}],
                "tracks": {"items": [{"id": 11}]},
            });
            let plan = plan(JobKind::Album, &album, None).unwrap();
            let expected: Vec<_> = is_booklet
                .then(|| (AssetKind::Booklet, url.to_owned()))
                .into_iter()
                .collect();
            assert_eq!(plan.assets, expected, "{url}");
        }
    }

    #[test]
    fn partial_album_requires_distinct_album_tracks_and_keeps_release_order() {
        let album = json!({"tracks": {"total": 3, "items": [
            {"id": 11, "disc_number": 1, "track_number": 2},
            {"id": 12, "disc_number": 2, "track_number": 3},
            {"id": 13, "disc_number": 2, "track_number": 4}
        ]}});
        let request =
            CreateRequest::parse(br#"{"type":"album","id":"a1","track_ids":["13",11]}"#).unwrap();
        let partial = plan(request.kind, &album, request.track_ids.as_ref()).unwrap();
        assert_eq!(
            partial
                .tracks
                .iter()
                .map(|track| (track.track_id.as_str(), track.disc, track.number))
                .collect::<Vec<_>>(),
            [("11", 1, 2), ("13", 2, 4)]
        );
        assert_eq!(
            plan(JobKind::Album, &album, Some(&BTreeSet::from([11, 99]))),
            Err(PlanError::TrackNotInAlbum)
        );
        for body in [
            br#"{"type":"album","id":"a1","track_ids":[]}"#.as_slice(),
            br#"{"type":"album","id":"a1","track_ids":null}"#,
            br#"{"type":"album","id":"a1","track_ids":[11,"011"]}"#,
            br#"{"type":"album","id":"a1","track_ids":["+11"]}"#,
            br#"{"type":"album","id":"a1","track_ids":[0]}"#,
            br#"{"type":"track","id":"11","track_ids":[11]}"#,
            br#"{"type":"playlist","id":"11","track_ids":[11]}"#,
        ] {
            assert_eq!(
                CreateRequest::parse(body),
                Err(CreateError::InvalidTrackIds)
            );
        }
        let ids = |count: u64| {
            json!({"type": "album", "id": "a1", "track_ids": (1..=count).collect::<Vec<_>>()})
                .to_string()
        };
        assert!(CreateRequest::parse(ids(MAX_TRACKS as u64).as_bytes()).is_ok());
        assert_eq!(
            CreateRequest::parse(ids(MAX_TRACKS as u64 + 1).as_bytes()),
            Err(CreateError::InvalidTrackIds)
        );
    }

    #[test]
    fn full_album_requires_a_complete_usable_track_list() {
        let short = crate::catalog::Resource::Entity(Kind::Album)
            .normalize(r#"{"id":"a1","title":"Album","tracks_count":2,"tracks":{"items":[{"id":11,"title":"Track"}]}}"#)
            .unwrap()
            .unwrap();
        for album in [
            short,
            json!({"tracks": {"offset": 1, "items": [{"id": 11}]}}),
            json!({"tracks": {"total": 0, "items": [{"id": 11}]}}),
            json!({"tracks": {"total": 2, "items": [{"id": 11}, {"id": ""}]}}),
        ] {
            assert_eq!(plan_error(&album), PlanError::AlbumTooLarge);
            let selected = plan(JobKind::Album, &album, Some(&BTreeSet::from([11]))).unwrap();
            assert_eq!(selected.tracks.len(), 1);
            assert_eq!(selected.tracks[0].track_id, "11");
        }
        let tracks = |count: u64| json!({"tracks": {"total": count, "items": (1..=count).map(|id| json!({"id": id})).collect::<Vec<_>>()}});
        assert_eq!(
            plan(JobKind::Album, &tracks(MAX_TRACKS as u64), None)
                .unwrap()
                .tracks
                .len(),
            MAX_TRACKS
        );
        assert_eq!(
            plan_error(&tracks(MAX_TRACKS as u64 + 1)),
            PlanError::AlbumTooLarge
        );
        assert_eq!(
            plan(JobKind::Playlist, &tracks(MAX_TRACKS as u64 + 1), None),
            Err(PlanError::PlaylistTooLarge)
        );
    }

    fn plan_error(value: &Value) -> PlanError {
        plan(JobKind::Album, value, None).unwrap_err()
    }

    #[test]
    fn track_plan_uses_album_upc() {
        let track = json!({"id": "5", "title": "T", "upc": "0035100000001", "track_number": 3,
            "cover": {"large": "https://images.example/c_600.jpg"}});
        let plan = plan(JobKind::Track, &track, None).unwrap();
        assert_eq!(plan.tracks[0].number, 3);
        assert_eq!(plan.upc.as_deref(), Some("0035100000001"));
        assert_eq!(plan.assets.len(), 1);
    }

    #[test]
    fn names_and_ids_are_restricted() {
        assert!(valid_file_name("01-02.flac"));
        assert!(valid_file_name("booklet-1.pdf"));
        assert!(!valid_file_name("../x"));
        assert!(!valid_file_name(".hidden"));
        assert!(!valid_file_name("a/b"));
        assert!(valid_job_id("0b7d4c6e-1f7a-4a59-9d1e-2c3b4a5d6e7f"));
        assert!(!valid_job_id("0B7D4C6E-1F7A-4A59-9D1E-2C3B4A5D6E7F"));
        assert!(!valid_job_id("0b7d4c6e01f7a-4a59-9d1e-2c3b4a5d6e7f"));
        assert!(!valid_job_id("-b7d4c6e-1f7a-4a59-9d1e-2c3b4a5d6e7f"));
        assert!(!valid_job_id("../../etc"));
    }
}
