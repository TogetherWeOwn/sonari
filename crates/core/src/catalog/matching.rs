use serde::Deserialize;
use serde_json::{json, Value};

use super::track_with_album;
use super::upstream::{Album, Page, Track};

mod text;
pub use text::Credit;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Match {
    Tracks,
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
                let fetched_upc = album.upc.as_ref().map(ToString::to_string);
                let fetched_has_code = release_code(fetched_upc.as_deref()).is_some();
                let mut tracks = album
                    .tracks
                    .take()
                    .and_then(|page| page.items)
                    .unwrap_or_default();
                tracks
                    .iter_mut()
                    .filter_map(|track| {
                        let embedded_upc = match track.album.take() {
                            Some(embedded) => {
                                if !same_release(&embedded, &album) {
                                    return None;
                                }
                                embedded
                                    .upc
                                    .as_ref()
                                    .map(ToString::to_string)
                                    .filter(|code| release_code(Some(code)).is_some())
                            }
                            None => None,
                        };
                        let mut item = candidate(track, Some(&album));
                        if !fetched_has_code {
                            if let Some(code) = embedded_upc {
                                item["upc"] = canonical_upc(&code).into();
                            }
                        }
                        Some(item)
                    })
                    .collect()
            }
        };
        Ok(Some(json!({ "items": items })))
    }
}

/// ISO 3901: country (2 letters), registrant (3 alphanumerics), year + designation (7 digits).
pub fn isrc(term: &str) -> Option<String> {
    let mut code = term.replace('-', "");
    code.make_ascii_uppercase();
    let bytes = code.as_bytes();
    (bytes.len() == 12
        && bytes[..2].iter().all(u8::is_ascii_uppercase)
        && bytes[2..5].iter().all(u8::is_ascii_alphanumeric)
        && bytes[5..].iter().all(u8::is_ascii_digit))
    .then_some(code)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Upc(String);

impl Upc {
    /// Normalise a UPC/EAN/GTIN to the 13-digit form the store uses.
    pub fn parse(input: &str) -> Option<Self> {
        let digits = input.trim();
        if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let normalized = match digits.len() {
            12 => format!("0{digits}"),
            13 => digits.to_owned(),
            14 if digits.starts_with('0') => digits[1..].to_owned(),
            _ => return None,
        };
        Some(Self(normalized))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn allows(&self, value: &Value) -> bool {
        let Some(expected) = release_code(Some(&self.0)) else {
            return false;
        };
        match value {
            Value::Null => true,
            Value::String(text) => release_code(Some(text)).is_none_or(|served| served == expected),
            Value::Number(number) => number.as_u64().is_some_and(|digits| {
                let text = digits.to_string();
                release_code(Some(&text)).is_none_or(|served| served == expected)
            }),
            _ => false,
        }
    }
}

fn canonical_upc(value: &str) -> String {
    let trimmed = value.trim();
    if !trimmed.is_empty() && trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        if trimmed.len() < 13 {
            format!("{trimmed:0>13}")
        } else {
            trimmed.to_owned()
        }
    } else {
        value.to_owned()
    }
}

fn same_release(embedded: &Album, fetched: &Album) -> bool {
    let embedded_upc = embedded.upc.as_ref().map(ToString::to_string);
    let fetched_upc = fetched.upc.as_ref().map(ToString::to_string);
    match (
        release_code(embedded_upc.as_deref()),
        release_code(fetched_upc.as_deref()),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => {
            let fetched_id = fetched.id.to_string();
            !fetched_id.is_empty() && embedded.id.to_string() == fetched_id
        }
    }
}

/// A catalog barcode may have lost leading zeros. Empty and all-zero codes prove nothing.
pub(crate) fn release_code(upc: Option<&str>) -> Option<&str> {
    upc.map(|s| s.trim().trim_start_matches('0'))
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

/// Upstream may send a UPC as a number, which drops its leading zeros.
pub fn same_upc(upstream: &str, code: &str) -> bool {
    release_code(Some(upstream))
        .zip(release_code(Some(code)))
        .is_some_and(|(a, b)| a == b)
}

#[derive(Clone, Copy)]
pub enum Identity<'a> {
    Isrc,
    Upc(&'a Upc),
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

pub fn rank(items: &mut Vec<Value>, identity: Identity<'_>, preferences: Preferences) {
    if let Identity::Upc(code) = identity {
        items.retain(|item| code.allows(&item["upc"]));
    }
    for item in items.iter_mut() {
        let (points, mut reasons, explicit) = match identity {
            Identity::Isrc => (90, vec!["ISRC matches"], text::explicit(item)),
            Identity::Upc(_) => (90, vec!["release UPC matches"], text::explicit(item)),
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
            Upc::parse(item["upc"].as_str().unwrap())
                .as_ref()
                .map(Upc::as_str),
            Some("0012345678905")
        );
        assert_eq!(item["album"]["title"], "Record");
        assert_eq!(item["quality"]["max_bit_depth"], 24);
        assert_eq!(item["quality"]["hires_streamable"], true);
    }

    #[test]
    fn same_upc_handles_leading_zeros_padding_and_unusable_codes() {
        assert!(same_upc("12345678905", "0012345678905"));
        assert!(same_upc("0886443927087", "0886443927087"));
        assert!(same_upc(" 0886443927087 ", "0886443927087"));
        assert!(same_upc("0886443927087", " 886443927087 "));
        assert!(same_upc("03618116394219", "3618116394219"));
        assert!(!same_upc("12345678906", "0012345678905"));
        assert!(!same_upc("", "0000000000000"));
        assert!(!same_upc("0000000000000", "0000000000000"));
        assert!(!same_upc("0", "0000000000000"));
        assert!(!same_upc("0000000000000", ""));
        assert!(!same_upc("12a", "0012"));
    }

    #[test]
    fn upc_accepts_upc_a_ean_and_gtin14() {
        assert_eq!(
            Upc::parse("886443927087").as_ref().map(Upc::as_str),
            Some("0886443927087")
        );
        assert_eq!(
            Upc::parse("3618116394219").as_ref().map(Upc::as_str),
            Some("3618116394219")
        );
        assert_eq!(
            Upc::parse("03618116394219").as_ref().map(Upc::as_str),
            Some("3618116394219")
        );
        assert_eq!(Upc::parse("13618116394219"), None);
        assert_eq!(Upc::parse("36181163942x9"), None);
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

    #[test]
    fn upc_rank_drops_other_releases_and_preserves_later_valid_candidates() {
        let requested = Upc::parse("035100000004").unwrap();
        let mut mixed = vec![
            json!({"track_id": "wrong-str", "upc": "0035100000011", "duration": 200, "explicit": false}),
            json!({"track_id": "wrong-padded", "upc": " 35100000011 ", "duration": 200, "explicit": false}),
            json!({"track_id": "wrong-num", "upc": 35100000011u64, "duration": 200, "explicit": false}),
            json!({"track_id": "wrong-neg", "upc": -1, "duration": 200, "explicit": false}),
            json!({"track_id": "wrong-bool", "upc": true, "duration": 200, "explicit": false}),
            json!({"track_id": "valid-exact", "upc": "0035100000004", "duration": 240, "explicit": true}),
            json!({"track_id": "valid-null", "upc": null, "duration": 201, "explicit": false}),
            json!({"track_id": "valid-zero", "upc": "0000000000000", "duration": 205, "explicit": false}),
            json!({"track_id": "valid-empty", "upc": "", "duration": 209, "explicit": false}),
            json!({"track_id": "valid-junk", "upc": "n/a", "duration": 215, "explicit": false}),
            json!({"track_id": "valid-padded", "upc": " 35100000004 ", "duration": 200, "explicit": false}),
            json!({"track_id": "valid-num", "upc": 35100000004u64, "duration": 202, "explicit": false}),
        ];

        let mut default_order = mixed.clone();
        rank(
            &mut default_order,
            Identity::Upc(&requested),
            Preferences::default(),
        );
        let default_ids: Vec<_> = default_order
            .iter()
            .map(|item| item["track_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            default_ids,
            vec![
                "valid-exact",
                "valid-null",
                "valid-zero",
                "valid-empty",
                "valid-junk",
                "valid-padded",
                "valid-num",
            ]
        );
        assert!(default_order
            .iter()
            .all(|item| item["reason"] == "release UPC matches" && item["confidence"] == 100));

        rank(
            &mut mixed,
            Identity::Upc(&requested),
            Preferences {
                duration: Some(200),
                explicit: Some(false),
            },
        );
        let ranked_ids: Vec<_> = mixed
            .iter()
            .map(|item| item["track_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ranked_ids,
            vec![
                "valid-null",
                "valid-padded",
                "valid-num",
                "valid-zero",
                "valid-empty",
                "valid-junk",
                "valid-exact",
            ]
        );
        assert_eq!(mixed[0]["confidence"], 100);
        assert_eq!(
            mixed[0]["reason"],
            "release UPC matches, duration matches, clean preference matches"
        );
    }

    #[test]
    fn upc_rank_returns_empty_for_all_mismatched_listings_and_all_zero_queries() {
        let requested = Upc::parse("035100000004").unwrap();
        let wrong_album = r#"{"id": "al2", "title": "Other Release", "upc": "0035100000011",
            "tracks": {"items": [
                {"id": 1, "title": "One", "duration": 200},
                {"id": 2, "title": "Two", "duration": 205}
            ]}}"#;
        let mut items = Match::Album.normalize(wrong_album).unwrap().unwrap()["items"]
            .as_array()
            .unwrap()
            .clone();
        rank(
            &mut items,
            Identity::Upc(&requested),
            Preferences::default(),
        );
        assert!(items.is_empty());

        let zero = Upc::parse("000000000000").unwrap();
        let mut controls = vec![
            json!({"track_id": "1", "upc": "0000000000000"}),
            json!({"track_id": "2", "upc": null}),
            json!({"track_id": "3", "upc": "0035100000004"}),
        ];
        rank(&mut controls, Identity::Upc(&zero), Preferences::default());
        assert!(controls.is_empty());
    }

    #[test]
    fn album_normalize_drops_foreign_embedded_tracks_and_keeps_later_valid_controls() {
        let mixed = r#"{"id": "al1", "title": "Record", "upc": " 886443927087 ",
            "maximum_bit_depth": 24, "maximum_sampling_rate": 88.2, "hires_streamable": true,
            "tracks": {"items": [
                {"id": 1, "title": "Foreign UPC", "duration": 200, "album": {"id": "al2", "title": "Other", "upc": "0035100000011"}},
                {"id": 2, "title": "Same ID Wrong UPC", "duration": 200, "album": {"id": "al1", "title": "Record", "upc": " 0035100000011 "}},
                {"id": 3, "title": "Foreign ID", "duration": 200, "album": {"id": "al2", "title": "Other"}},
                {"id": 4, "title": "Foreign ID Zero UPC", "duration": 200, "album": {"id": "al2", "title": "Other", "upc": "0000000000000"}},
                {"id": 5, "title": "Valid Stub", "duration": 210, "album": {"id": "al1", "title": "Record (short)"}},
                {"id": 6, "title": "Valid Inherited", "duration": 220},
                {"id": 7, "title": "Valid Padded UPC", "duration": 230, "album": {"id": "al1", "title": "Record (short)", "upc": " 886443927087 "}},
                {"id": 8, "title": "Valid Alias UPC", "duration": 240, "album": {"id": "al9", "title": "Record (alias)", "upc": 886443927087}},
                {"id": 9, "title": "Valid Same ID Zero UPC", "duration": 250, "album": {"id": "al1", "title": "Record (short)", "upc": "0000000000000"}}
            ]}}"#;
        let requested = Upc::parse("886443927087").unwrap();
        let mut items = Match::Album.normalize(mixed).unwrap().unwrap()["items"]
            .as_array()
            .unwrap()
            .clone();
        rank(
            &mut items,
            Identity::Upc(&requested),
            Preferences::default(),
        );
        let ids: Vec<_> = items
            .iter()
            .map(|item| item["track_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["5", "6", "7", "8", "9"]);
        for item in &items {
            assert_eq!(item["upc"], "0886443927087");
            assert_eq!(item["album"], json!({"id": "al1", "title": "Record"}));
            assert_eq!(item["quality"]["max_bit_depth"], 24);
        }

        let all_mismatched = r#"{"id": "al1", "title": "Record", "upc": "0886443927087",
            "tracks": {"items": [
                {"id": 1, "title": "Other A", "album": {"id": "al2", "title": "Other", "upc": "0035100000011"}},
                {"id": 2, "title": "Other B", "album": {"id": "al3", "title": "Third"}}
            ]}}"#;
        let empty = Match::Album.normalize(all_mismatched).unwrap().unwrap();
        assert!(empty["items"].as_array().unwrap().is_empty());

        let empty_ids = r#"{"id": "", "title": "Record", "upc": null,
            "tracks": {"items": [
                {"id": 1, "title": "Ambiguous", "album": {"id": "", "title": "Other"}}
            ]}}"#;
        let dropped = Match::Album.normalize(empty_ids).unwrap().unwrap();
        assert!(dropped["items"].as_array().unwrap().is_empty());
    }

    #[test]
    fn album_normalize_preserves_embedded_upc_when_outer_upc_is_unusable() {
        let body = r#"{"id": "al1", "title": "Record", "upc": "0000000000000",
            "tracks": {"items": [
                {"id": 1, "title": "Conflicting Embedded UPC", "duration": 200, "album": {"id": "al1", "title": "Record", "upc": "0035100000011"}},
                {"id": 2, "title": "Foreign ID", "duration": 200, "album": {"id": "al2", "title": "Other"}},
                {"id": 3, "title": "Valid Same ID Stub", "duration": 210, "album": {"id": "al1", "title": "Record (short)"}},
                {"id": 4, "title": "Valid Embedded UPC", "duration": 220, "album": {"id": "al1", "title": "Record", "upc": 35100000004}}
            ]}}"#;
        let requested = Upc::parse("035100000004").unwrap();
        let mut items = Match::Album.normalize(body).unwrap().unwrap()["items"]
            .as_array()
            .unwrap()
            .clone();
        rank(
            &mut items,
            Identity::Upc(&requested),
            Preferences::default(),
        );
        let ids: Vec<_> = items
            .iter()
            .map(|item| item["track_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["3", "4"]);
        assert_eq!(items[0]["upc"], "0000000000000");
        assert_eq!(items[1]["upc"], "0035100000004");
    }
}
