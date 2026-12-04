//! Match candidates: the identifiers a caller needs to line a catalog track up with its own
//! record (ISRC, album UPC, disc/track number, duration, available quality).

use serde::Deserialize;
use serde_json::{json, Value};

use super::track_with_album;
use super::upstream::{Album, Page, Track};

mod text;
pub use text::Credit;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Match {
    /// `track/search` results.
    Tracks,
    /// Every track of one `album/get` release.
    Album,
}

#[derive(Deserialize)]
struct TrackSearch {
    tracks: Option<Page<Track>>,
}

pub fn candidate(track: &Track, album: Option<&Album>) -> Value {
    let full = track_with_album(track, album);
    json!({
        "track_id": full["id"],
        "title": full["title"],
        "version": full["version"],
        "artists": full["artists"],
        "isrc": full["isrc"],
        "upc": full["upc"].as_str().map(canonical_upc),
        "disc_number": full["disc_number"],
        "track_number": full["track_number"],
        "duration": full["duration"],
        "explicit": full["explicit"],
        "album": full["album"],
        "quality": full["quality"],
    })
}

impl Match {
    pub fn normalize(self, body: &str) -> serde_json::Result<Option<Value>> {
        let items: Vec<Value> = match self {
            Self::Tracks => {
                let search: TrackSearch = serde_json::from_str(body)?;
                let Some(tracks) = search.tracks else {
                    return Ok(None);
                };
                tracks
                    .items
                    .iter()
                    .flatten()
                    .map(|track| candidate(track, None))
                    .collect()
            }
            Self::Album => {
                let mut album: Album = serde_json::from_str(body)?;
                // The fetched release is the identity (UPC, title, quality fallback) a UPC
                // lookup asked for, so drop any shorter album copy embedded in a track.
                let mut tracks = album
                    .tracks
                    .take()
                    .and_then(|page| page.items)
                    .unwrap_or_default();
                tracks
                    .iter_mut()
                    .map(|track| {
                        track.album = None;
                        candidate(track, Some(&album))
                    })
                    .collect()
            }
        };
        Ok(Some(json!({ "items": items })))
    }
}

/// Normalise a UPC/EAN/GTIN to the 13-digit form the store uses.
pub fn upc(input: &str) -> Option<String> {
    let digits = input.trim();
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    match digits.len() {
        12 => Some(format!("0{digits}")),
        13 => Some(digits.to_owned()),
        14 if digits.starts_with('0') => Some(digits[1..].to_owned()),
        _ => None,
    }
}

/// Restores the leading zeros of a numeric UPC so it reads as the 13-digit code `upc()` accepts.
fn canonical_upc(value: &str) -> String {
    if value.len() < 13 && !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        format!("{value:0>13}")
    } else {
        value.to_owned()
    }
}

/// Whether two digit strings name the same product code. Upstream may send a UPC as a
/// number, which drops its leading zeros.
pub fn same_upc(upstream: &str, code: &str) -> bool {
    let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    !upstream.is_empty()
        && digits(upstream)
        && digits(code)
        && upstream.trim_start_matches('0') == code.trim_start_matches('0')
}

#[derive(Clone, Copy)]
pub enum Identity<'a> {
    Isrc,
    Upc,
    Credit(&'a Credit),
}

#[derive(Clone, Copy, Default)]
pub struct Preferences {
    pub duration: Option<u32>,
    pub explicit: Option<bool>,
}

impl Preferences {
    fn duration_score(self, duration: Option<u64>) -> (u8, &'static str) {
        let Some(expected) = self.duration.map(u64::from) else {
            return (7, "");
        };
        let Some(actual) = duration.filter(|&value| value > 0) else {
            return (1, "duration unavailable");
        };
        let difference = expected.abs_diff(actual);
        let tolerance = (expected * 3 / 100).clamp(3, 10);
        match difference {
            0..=2 => (7, "duration matches"),
            delta if delta <= tolerance => (5, "duration within tolerance"),
            delta if delta <= tolerance * 2 => (2, "duration differs"),
            _ => (0, "duration differs"),
        }
    }

    fn explicit_score(self, explicit: Option<bool>) -> (u8, &'static str) {
        match (self.explicit, explicit) {
            (None, _) => (3, ""),
            (Some(false), Some(false)) => (3, "clean preference matches"),
            (Some(true), Some(true)) => (3, "explicit preference matches"),
            (Some(_), None) => (1, "explicitness unavailable"),
            (Some(_), Some(_)) => (0, "explicitness differs"),
        }
    }
}

/// Adds a heuristic confidence from 0 to 100 and an explanation, then orders candidates.
/// Upstream relevance and track order break ties. UPC confidence identifies the release.
pub fn rank(items: &mut [Value], identity: Identity<'_>, preferences: Preferences) {
    for item in items.iter_mut() {
        let (points, mut reasons, explicit) = match identity {
            Identity::Isrc => (90, vec!["ISRC matches"], text::explicit(item)),
            Identity::Upc => (90, vec!["release UPC matches"], text::explicit(item)),
            Identity::Credit(credit) => credit.score(item),
        };
        let (duration_points, duration_reason) =
            preferences.duration_score(item["duration"].as_u64());
        let (explicit_points, explicit_reason) = preferences.explicit_score(explicit);
        reasons.extend(
            [duration_reason, explicit_reason]
                .into_iter()
                .filter(|reason| !reason.is_empty()),
        );
        item["confidence"] = (points + duration_points + explicit_points).into();
        item["reason"] = reasons.join(", ").into();
    }
    items.sort_by_key(|item| std::cmp::Reverse(item["confidence"].as_u64()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn album_candidates_carry_upc_and_positions() {
        let body = r#"{"id": "al1", "title": "Record", "upc": "0886443927087",
            "maximum_bit_depth": 24, "maximum_sampling_rate": 88.2, "hires_streamable": true,
            "tracks": {"items": [
                {"id": 1, "title": "One", "isrc": "XYABC0100001", "media_number": 1, "track_number": 1, "duration": 200},
                {"id": 2, "title": "Two", "isrc": "XYABC0100002", "media_number": 2, "track_number": 1, "duration": 300}
            ]}}"#;
        let result = Match::Album.normalize(body).unwrap().unwrap();
        let second = &result["items"][1];
        assert_eq!(second["track_id"], "2");
        assert_eq!(second["upc"], "0886443927087");
        assert_eq!(second["disc_number"], 2);
        assert_eq!(second["duration"], 300);
        assert_eq!(second["album"], json!({"id": "al1", "title": "Record"}));
        assert_eq!(second["quality"]["max_bit_depth"], 24);
        assert!(second.get("performers").is_none());
    }

    #[test]
    fn track_candidates_use_the_embedded_album() {
        let body = r#"{"tracks": {"items": [{"id": 9, "title": "Hit", "isrc": "USABC1300001",
            "media_number": 1, "track_number": 8, "duration": 369, "maximum_bit_depth": 24,
            "album": {"id": "a9", "title": "Album", "upc": "0886443973442"}}]}}"#;
        let result = Match::Tracks.normalize(body).unwrap().unwrap();
        assert_eq!(result["items"][0]["upc"], "0886443973442");
        assert_eq!(result["items"][0]["track_number"], 8);
    }

    #[test]
    fn album_candidates_keep_the_fetched_release_identity() {
        let body = r#"{"id": "al1", "title": "Record", "upc": 12345678905,
            "maximum_bit_depth": 24, "maximum_sampling_rate": 88.2, "hires_streamable": true,
            "tracks": {"items": [{"id": 1, "title": "One", "album": {"id": "al1", "title": "Record (short)"}}]}}"#;
        let result = Match::Album.normalize(body).unwrap().unwrap();
        let item = &result["items"][0];
        assert_eq!(item["upc"], "0012345678905");
        assert_eq!(
            upc(item["upc"].as_str().unwrap()).as_deref(),
            Some("0012345678905")
        );
        assert_eq!(item["album"]["title"], "Record");
        assert_eq!(item["quality"]["max_bit_depth"], 24);
        assert_eq!(item["quality"]["hires_streamable"], true);
    }

    #[test]
    fn same_upc_ignores_dropped_leading_zeros() {
        assert!(same_upc("12345678905", "0012345678905"));
        assert!(same_upc("0886443927087", "0886443927087"));
        assert!(!same_upc("12345678906", "0012345678905"));
        assert!(!same_upc("", "0000000000000"));
        assert!(!same_upc("12a", "0012"));
    }

    #[test]
    fn upc_accepts_upc_a_ean_and_gtin14() {
        assert_eq!(upc("886443927087").as_deref(), Some("0886443927087"));
        assert_eq!(upc("3618116394219").as_deref(), Some("3618116394219"));
        assert_eq!(upc("03618116394219").as_deref(), Some("3618116394219"));
        assert_eq!(upc("13618116394219"), None);
        assert_eq!(upc("36181163942x9"), None);
    }

    #[test]
    fn rank_prefers_exact_title_then_artist() {
        let mut items = vec![
            json!({"title": "Get Lucky (Cover)", "artists": [{"name": "Other"}]}),
            json!({"title": "Get Lucky", "artists": [{"name": "Someone"}]}),
            json!({"title": "get lucky", "artists": [{"name": "Daft Punk feat. Guest"}]}),
        ];
        rank(
            &mut items,
            Identity::Credit(&Credit::new("daft punk", "Get Lucky")),
            Preferences::default(),
        );
        assert_eq!(items[0]["artists"][0]["name"], "Daft Punk feat. Guest");
        assert_eq!(items[1]["artists"][0]["name"], "Someone");
    }

    #[test]
    fn rank_credits_whole_artist_names_only() {
        let mut items = vec![
            json!({"title": "Song", "artists": [{"name": "Queens of the Stone Age"}]}),
            json!({"title": "Song", "artists": [{"name": "Queen & Guest"}]}),
            json!({"title": "Song", "artists": [{"name": "Queen"}]}),
        ];
        rank(
            &mut items,
            Identity::Credit(&Credit::new("Queen", "song")),
            Preferences::default(),
        );
        assert_eq!(items[0]["artists"][0]["name"], "Queen");
        assert_eq!(items[1]["artists"][0]["name"], "Queen & Guest");
        assert_eq!(items[2]["artists"][0]["name"], "Queens of the Stone Age");
    }
}
