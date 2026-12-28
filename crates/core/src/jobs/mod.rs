mod guard;
mod ledger;
mod live;
mod policy;
mod signing;
mod ticket;
mod upload;
mod usage;

pub use guard::*;
pub use ledger::*;
pub use live::*;
pub use policy::*;
pub use signing::*;
pub use ticket::*;
pub use upload::*;
pub use usage::*;

use std::collections::{BTreeMap, BTreeSet};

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
    pub printed: Option<Printed>,
    pub isrc: Option<String>,
}

#[derive(Debug, PartialEq)]
pub struct Plan {
    pub title: Option<String>,
    pub printed: Option<Printed>,
    pub upc: Option<String>,
    pub tracks: Vec<PlannedTrack>,
    pub assets: Vec<(AssetKind, String)>,
    /// Only a selection can use an incomplete or inconsistent album listing.
    pub album_incomplete: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanError {
    AlbumHasNoTracks,
    AlbumTooLarge,
    OtherRelease,
    PlaylistHasNoTracks,
    PlaylistTooLarge,
    PlaylistTrackUnavailable,
    TrackNotInAlbum,
    TrackUnavailable,
}

// Decimal IDs compare like track_ids and retained audio keys. Other catalog IDs are opaque.
fn recording_key(id: &str) -> &str {
    if id.bytes().all(|b| b.is_ascii_digit()) {
        id.trim_start_matches('0')
    } else {
        id
    }
}

/// The title delivered tags show. A version the title already names stays apart, because
/// "Alive" from a live edition and "Alive" from a studio edition tag the same.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Printed {
    title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hidden: Option<String>,
}

fn printed_title(object: &Value) -> Option<Printed> {
    let title = object["title"]
        .as_str()
        .filter(|title| !title.trim().is_empty())?;
    let (title, hidden) = crate::catalog::tags::shown_title(title, object["version"].as_str());
    Some(Printed {
        title,
        hidden: hidden.map(str::to_owned),
    })
}

fn album_isrc(code: &str) -> Option<String> {
    crate::catalog::matching::isrc(code.trim())
}

#[derive(Default)]
struct AlbumRecordings {
    codes: BTreeMap<String, String>,
    conflicts: BTreeSet<String>,
}

impl AlbumRecordings {
    fn observe(&mut self, id: &str, code: Option<&str>) {
        let Some(code) = code.and_then(album_isrc) else {
            return;
        };
        let key = recording_key(id);
        if let Some(prior) = self.codes.get(key) {
            if prior != &code {
                self.conflicts.insert(key.to_owned());
            }
        } else {
            self.codes.insert(key.to_owned(), code);
        }
    }
}

fn other_item(kind: JobKind, requested: &str, served: &str) -> bool {
    match kind {
        JobKind::Album => served != requested,
        JobKind::Track | JobKind::Playlist => {
            valid_id(served) && recording_key(served) != recording_key(requested)
        }
    }
}

pub fn plan(
    kind: JobKind,
    requested: &str,
    object: &Value,
    track_ids: Option<&BTreeSet<u64>>,
) -> Result<Plan, PlanError> {
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let id = |value: &Value| match value {
        Value::String(id) => Some(id.clone()),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    };
    let planned = |track: &Value| -> Option<PlannedTrack> {
        let track_id = id(&track["id"])?;
        valid_id(&track_id).then(|| PlannedTrack {
            track_id,
            disc: number(&track["disc_number"]).unwrap_or(1),
            number: number(&track["track_number"]).unwrap_or(0),
            title: text(&track["title"]),
            printed: printed_title(track),
            isrc: text(&track["isrc"]),
        })
    };
    if id(&object["id"]).is_some_and(|served| other_item(kind, requested, &served)) {
        return Err(PlanError::OtherRelease);
    }
    let (tracks, album, album_incomplete) = match kind {
        JobKind::Track => (
            vec![planned(object).ok_or(PlanError::TrackUnavailable)?],
            &object["album"],
            false,
        ),
        JobKind::Album => {
            let page = &object["tracks"];
            let items = page["items"]
                .as_array()
                .ok_or(PlanError::AlbumHasNoTracks)?;
            let discs = object["discs_count"].as_u64();
            let single_disc = discs.unwrap_or(1) == 1
                && items
                    .iter()
                    .all(|track| number(&track["disc_number"]).unwrap_or(1) <= 1);
            let position = |track: &Value| {
                let disc = if single_disc && track["disc_number"].is_null() {
                    1
                } else {
                    number(&track["disc_number"])?
                };
                let slot = number(&track["track_number"])?;
                (disc > 0 && slot > 0 && discs.is_none_or(|count| u64::from(disc) <= count))
                    .then_some((disc, slot))
            };
            let mut positions = BTreeMap::new();
            let mut seen_discs = BTreeSet::new();
            let mut recordings = AlbumRecordings::default();
            for track in items {
                if let Some(key) = position(track) {
                    seen_discs.insert(key.0);
                    *positions.entry(key).or_insert(0) += 1;
                }
                if let Some(id) = id(&track["id"]) {
                    recordings.observe(&id, track["isrc"].as_str());
                }
            }
            let incomplete = positions.len() != items.len()
                || discs.is_some_and(|count| count != seen_discs.len() as u64)
                || !recordings.conflicts.is_empty()
                || page["offset"].as_u64().unwrap_or(0) != 0
                || [page["total"].as_u64(), object["tracks_count"].as_u64()]
                    .into_iter()
                    .flatten()
                    .any(|count| count != items.len() as u64);
            let album_track = |item: &Value| {
                let mut track = planned(item)?;
                let key = recording_key(&track.track_id);
                if recordings.conflicts.contains(key) {
                    return None;
                }
                // Every occurrence must check the same recording, even if only one lists its code.
                if track.isrc.as_deref().and_then(album_isrc).is_none() {
                    track.isrc = recordings.codes.get(key).cloned().or(track.isrc);
                }
                Some(track)
            };
            let tracks = if let Some(ids) = track_ids {
                let mut missing = ids.clone();
                let selected: Vec<_> = items
                    .iter()
                    .filter(|track| position(track).and_then(|key| positions.get(&key)) == Some(&1))
                    .filter_map(album_track)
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
                    .map(|track| album_track(track).ok_or(PlanError::AlbumTooLarge))
                    .collect::<Result<Vec<_>, _>>()?
            };
            if tracks.is_empty() {
                return Err(PlanError::AlbumHasNoTracks);
            }
            (tracks, object, incomplete)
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
            (tracks, &Value::Null, false)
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
        printed: printed_title(object),
        upc: text(&object["upc"]).or_else(|| text(&album["upc"])),
        tracks,
        assets,
        album_incomplete,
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
        let plan = plan(JobKind::Album, "a1", &album, None).unwrap();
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
                "tracks": {"items": [{"id": 11, "track_number": 1}]},
            });
            let plan = plan(JobKind::Album, "a1", &album, None).unwrap();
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
        let partial = plan(
            request.kind,
            &request.id,
            &album,
            request.track_ids.as_ref(),
        )
        .unwrap();
        assert_eq!(
            partial
                .tracks
                .iter()
                .map(|track| (track.track_id.as_str(), track.disc, track.number))
                .collect::<Vec<_>>(),
            [("11", 1, 2), ("13", 2, 4)]
        );
        assert_eq!(album_incomplete(&album, &[11, 13]), false);
        assert_eq!(
            plan(
                JobKind::Album,
                "a1",
                &album,
                Some(&BTreeSet::from([11, 99]))
            ),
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
    fn selecting_every_track_checks_recording_ids_even_when_the_album_and_upc_match() {
        let mut album = json!({
            "id": "820001", "upc": "0000000820001", "tracks": {"total": 2, "items": [
                {"id": 82011, "title": "Signal", "isrc": "ZZSYN2601001", "disc_number": 1, "track_number": 1},
                {"id": 82012, "title": "Signal", "isrc": "ZZSYN2601002", "disc_number": 2, "track_number": 1}
            ]}
        });
        let selected = |album: &Value, body: &[u8]| {
            let request = CreateRequest::parse(body).unwrap();
            plan(request.kind, &request.id, album, request.track_ids.as_ref())
        };
        let original = br#"{"type":"album","id":"820001","quality":6,"track_ids":[82011,82012]}"#;
        assert_eq!(
            positions(&selected(&album, original).unwrap()),
            [("82011", 1, 1), ("82012", 2, 1)]
        );

        album["tracks"]["items"][1]["id"] = json!(82022);
        album["tracks"]["items"][1]["isrc"] = json!("ZZSYN2602002");
        assert_eq!(selected(&album, original), Err(PlanError::TrackNotInAlbum));
        let current = br#"{"type":"album","id":"820001","quality":6,"track_ids":[82011,82022]}"#;
        let full = br#"{"type":"album","id":"820001","quality":6}"#;
        let listed = selected(&album, full).unwrap();
        assert_eq!(listed, selected(&album, current).unwrap());
        assert_eq!(positions(&listed), [("82011", 1, 1), ("82022", 2, 1)]);
    }

    #[test]
    fn full_album_requires_a_complete_usable_track_list() {
        let short = crate::catalog::Resource::Entity(Kind::Album)
            .normalize(r#"{"id":"a1","title":"Album","tracks_count":2,"tracks":{"items":[{"id":11,"title":"Track","track_number":1}]}}"#)
            .unwrap()
            .unwrap();
        for album in [
            short,
            json!({"discs_count": 3, "tracks": {"items": [
                {"id": 11, "disc_number": 1, "track_number": 7},
                {"id": 12, "disc_number": 3, "track_number": 9}
            ]}}),
            json!({"tracks_count": 2, "tracks": {"total": 1, "items": [{"id": 11, "track_number": 1}]}}),
            json!({"tracks": {"offset": 1, "items": [{"id": 11, "track_number": 1}]}}),
            json!({"tracks": {"total": 0, "items": [{"id": 11, "track_number": 1}]}}),
            json!({"tracks": {"total": 2, "items": [{"id": 11, "track_number": 1}, {"id": ""}]}}),
        ] {
            assert_eq!(plan_error(&album), PlanError::AlbumTooLarge);
            let selected = plan(JobKind::Album, "a1", &album, Some(&BTreeSet::from([11]))).unwrap();
            assert_eq!(selected.tracks.len(), 1);
            assert_eq!(selected.tracks[0].track_id, "11");
            assert_eq!(album_incomplete(&album, &[11]), true, "{album}");
        }
        let unusable = json!({"tracks": {"items": [
            {"id": 11, "track_number": 1}, {"id": "", "track_number": 2}
        ]}});
        assert_eq!(plan_error(&unusable), PlanError::AlbumTooLarge);
        let tracks = |count: u64| json!({"tracks": {"total": count, "items": (1..=count).map(|id| json!({"id": id, "track_number": id})).collect::<Vec<_>>()}});
        assert_eq!(
            plan(JobKind::Album, "a1", &tracks(MAX_TRACKS as u64), None)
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
            plan(
                JobKind::Playlist,
                "p1",
                &tracks(MAX_TRACKS as u64 + 1),
                None
            ),
            Err(PlanError::PlaylistTooLarge)
        );
    }

    fn echo_harbor(edition: u8) -> Value {
        let (id, upc, tracks) = match edition {
            1 => (
                "7100001",
                "0000007100017",
                &[(71011, 1, 1), (71012, 1, 2), (71013, 1, 3)][..],
            ),
            _ => (
                "7100002",
                "0000007100024",
                &[
                    (71021, 1, 1),
                    (71022, 1, 2),
                    (71023, 1, 3),
                    (71024, 2, 1),
                    (71025, 2, 2),
                ][..],
            ),
        };
        let titles = [
            "Tidewater",
            "Harbor Lights",
            "Undertow",
            "Lantern",
            "Harbor Lights",
        ];
        json!({"id": id, "title": "Echo Harbor", "upc": upc, "tracks": {"total": tracks.len(), "items":
            tracks.iter().zip(titles).enumerate().map(|(index, (&(id, disc, number), title))| json!({
                "id": id, "title": title, "isrc": format!("ZZSYN26{:05}", index + 1),
                "disc_number": disc, "track_number": number,
            })).collect::<Vec<_>>()}})
    }

    fn positions(plan: &Plan) -> Vec<(&str, u32, u32)> {
        plan.tracks
            .iter()
            .map(|track| (track.track_id.as_str(), track.disc, track.number))
            .collect()
    }

    #[test]
    fn album_plan_refuses_a_reply_for_another_edition() {
        let first = echo_harbor(1);
        assert_eq!(
            plan(JobKind::Album, "7100002", &first, None),
            Err(PlanError::OtherRelease)
        );
        assert_eq!(
            plan(
                JobKind::Album,
                "7100002",
                &first,
                Some(&BTreeSet::from([71012]))
            ),
            Err(PlanError::OtherRelease)
        );
        let second = plan(JobKind::Album, "7100002", &echo_harbor(2), None).unwrap();
        assert_eq!(positions(&second)[4], ("71025", 2, 2));
    }

    #[test]
    fn track_and_playlist_plans_refuse_a_reply_for_another_item() {
        for kind in [JobKind::Track, JobKind::Playlist] {
            let served = |requested: &str, id: Value| {
                let reply =
                    json!({"id": id, "title": "Undertow", "tracks": {"items": [{"id": 71011}]}});
                plan(kind, requested, &reply, None).map(|plan| plan.tracks.len())
            };
            for other in [json!(71025), json!("71025")] {
                assert_eq!(
                    served("71013", other),
                    Err(PlanError::OtherRelease),
                    "{kind:?}"
                );
            }
            for (requested, same) in [("71013", json!("071013")), ("071013", json!(71013))] {
                assert_eq!(served(requested, same), Ok(1), "{kind:?}");
            }
        }
    }

    #[test]
    fn a_repeated_album_id_cannot_select_between_conflicting_recordings() {
        let mut album = echo_harbor(2);
        album["tracks"]["items"][4]["id"] = json!("071022");
        album["tracks"]["items"][4]["isrc"] = json!(" ZZSYN2600005 ");
        for _ in 0..2 {
            let select = |ids: Option<&BTreeSet<u64>>| plan(JobKind::Album, "7100002", &album, ids);
            assert_eq!(select(None), Err(PlanError::AlbumTooLarge));
            assert_eq!(
                select(Some(&BTreeSet::from([71022]))),
                Err(PlanError::AlbumTooLarge)
            );
            let safe = select(Some(&BTreeSet::from([71024]))).unwrap();
            assert!(safe.album_incomplete);
            assert_eq!(positions(&safe), [("71024", 2, 1)]);
            album["tracks"]["items"].as_array_mut().unwrap().reverse();
        }
        for code in [json!(" zz-syn-26-00002 "), Value::Null] {
            album["tracks"]["items"][4]["isrc"] = code;
            let full = plan(JobKind::Album, "7100002", &album, None).unwrap();
            assert_eq!(full.tracks.len(), 5);
            assert!(!full.album_incomplete);
            assert_eq!(
                full.tracks[4].isrc.as_deref().and_then(album_isrc),
                Some("ZZSYN2600002".into())
            );
        }
        album["tracks"]["items"].as_array_mut().unwrap().reverse();
        let selection = plan(
            JobKind::Album,
            "7100002",
            &album,
            Some(&BTreeSet::from([71022])),
        )
        .unwrap();
        assert_eq!(selection.tracks[0].isrc.as_deref(), Some("ZZSYN2600002"));
    }

    #[test]
    fn only_unambiguous_positions_can_be_selected_from_a_colliding_album() {
        let mut album = echo_harbor(2);
        album["tracks"]["items"][4]["disc_number"] = json!(1);
        let select = |id| {
            plan(
                JobKind::Album,
                "7100002",
                &album,
                Some(&BTreeSet::from([id])),
            )
        };
        assert_eq!(
            plan(JobKind::Album, "7100002", &album, None),
            Err(PlanError::AlbumTooLarge)
        );
        for id in [71022, 71025] {
            assert_eq!(select(id), Err(PlanError::AlbumTooLarge));
        }
        let subset = select(71024).unwrap();
        assert!(subset.album_incomplete);
        assert_eq!(positions(&subset), [("71024", 2, 1)]);
    }

    #[test]
    fn multi_disc_album_plan_refuses_a_track_without_a_position() {
        for field in ["disc_number", "track_number"] {
            let mut album = echo_harbor(2);
            album["tracks"]["items"][4][field] = Value::Null;
            assert_eq!(
                plan(JobKind::Album, "7100002", &album, None),
                Err(PlanError::AlbumTooLarge),
                "{field}"
            );
            assert_eq!(
                plan(
                    JobKind::Album,
                    "7100002",
                    &album,
                    Some(&BTreeSet::from([71025]))
                ),
                Err(PlanError::AlbumTooLarge),
                "{field}"
            );
        }
        let mut single = echo_harbor(1);
        for track in single["tracks"]["items"].as_array_mut().unwrap() {
            track["disc_number"] = Value::Null;
        }
        let single = plan(JobKind::Album, "7100001", &single, None).unwrap();
        assert_eq!(
            positions(&single),
            [("71011", 1, 1), ("71012", 1, 2), ("71013", 1, 3)]
        );
    }

    fn plan_error(value: &Value) -> PlanError {
        plan(JobKind::Album, "a1", value, None).unwrap_err()
    }

    fn album_incomplete(album: &Value, track_ids: &[u64]) -> Value {
        let body = json!({"type": "album", "id": "a1", "track_ids": track_ids}).to_string();
        let request = CreateRequest::parse(body.as_bytes()).unwrap();
        let plan = plan(request.kind, &request.id, album, request.track_ids.as_ref()).unwrap();
        let job = Job::new("j".into(), "owner".into(), &request, plan, 0);
        job.summary()["album_incomplete"].clone()
    }

    #[test]
    fn track_plan_uses_album_upc() {
        let track = json!({"id": "5", "title": "T", "upc": "0035100000001", "track_number": 3,
            "cover": {"large": "https://images.example/c_600.jpg"}});
        let plan = plan(JobKind::Track, "5", &track, None).unwrap();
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
