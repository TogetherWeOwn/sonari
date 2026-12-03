//! The owner's own account data: profile, favorites, playlists and purchases.
//! Only allow-listed fields leave here; contact details and sign-in data never do.

use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::upstream::{Album, Artist, Id, Page, Playlist, Track};
use super::{album, artist, page, playlist, track};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Me {
    Profile,
    Favorites,
    FavoriteIds,
    Playlists,
    Purchases,
}

#[derive(Deserialize)]
struct Profile {
    id: Id,
    display_name: Option<String>,
    country_code: Option<String>,
    language_code: Option<String>,
    subscription: Option<Map<String, Value>>,
    credential: Option<Credential>,
    store_features: Option<BTreeMap<String, Value>>,
}

#[derive(Deserialize)]
struct Credential {
    label: Option<String>,
    description: Option<String>,
    parameters: Option<Map<String, Value>>,
}

#[derive(Deserialize)]
struct Library {
    albums: Option<Page<Album>>,
    tracks: Option<Page<Track>>,
    artists: Option<Page<Artist>>,
}

#[derive(Deserialize)]
struct Playlists {
    playlists: Page<Playlist>,
}

/// Copies only the listed keys, and only when they hold a scalar, so a nested
/// object or array can never carry unexpected data out.
fn pick(source: Option<&Map<String, Value>>, keys: &[&str]) -> Value {
    let Some(source) = source else {
        return Value::Null;
    };
    let picked: Map<_, _> = keys
        .iter()
        .filter_map(|key| {
            let value = source.get(*key)?;
            matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_))
                .then(|| (key.to_string(), value.clone()))
        })
        .collect();
    Value::Object(picked)
}

/// Format group ids are small integers; anything else is dropped.
fn format_groups(source: Option<&Map<String, Value>>) -> Option<Vec<u64>> {
    let ids = source?.get("included_format_group_ids")?.as_array()?;
    Some(ids.iter().filter_map(Value::as_u64).collect())
}

/// Store flags the API reports; other upstream keys are dropped.
const STORE_FEATURES: [&str; 8] = [
    "download",
    "streaming",
    "editorial",
    "club",
    "wallet",
    "weeklyq",
    "autoplay",
    "music_import",
];

impl Me {
    pub fn name(self) -> &'static str {
        match self {
            Self::Profile => "me",
            Self::Favorites => "me_favorites",
            Self::FavoriteIds => "me_favorite_ids",
            Self::Playlists => "me_playlists",
            Self::Purchases => "me_purchases",
        }
    }

    pub fn normalize(self, body: &str) -> serde_json::Result<Option<Value>> {
        fn from<T: DeserializeOwned>(
            body: &str,
            normalize: impl FnOnce(T) -> Value,
        ) -> serde_json::Result<Option<Value>> {
            serde_json::from_str(body).map(|value| Some(normalize(value)))
        }
        match self {
            Self::Profile => from(body, |user: Profile| {
                let credential = user.credential.as_ref();
                json!({
                    "id": user.id.to_string(),
                    "display_name": user.display_name,
                    "country_code": user.country_code,
                    "language_code": user.language_code,
                    "subscription": pick(user.subscription.as_ref(), &["offer", "periodicity", "start_date", "end_date", "is_canceled"]),
                    "plan": credential.map(|credential| json!({
                        "label": credential.label,
                        "description": credential.description,
                        "features": credential.parameters.as_ref().map(|parameters| {
                            let mut features = pick(Some(parameters), &[
                                "lossy_streaming", "lossless_streaming", "hires_streaming",
                                "hires_purchases_streaming", "offline_streaming",
                            ]);
                            features["included_format_group_ids"] = json!(format_groups(Some(parameters)));
                            features
                        }),
                    })),
                    "store_features": user.store_features.map(|features| {
                        features
                            .into_iter()
                            .filter(|(key, value)| value.is_boolean() && STORE_FEATURES.contains(&key.as_str()))
                            .collect::<BTreeMap<_, _>>()
                    }),
                })
            }),
            Self::Favorites | Self::Purchases => from(body, |library: Library| {
                json!({
                    "albums": library.albums.as_ref().map(|items| page(items, album)),
                    "tracks": library.tracks.as_ref().map(|items| page(items, track)),
                    "artists": library.artists.as_ref().map(|items| page(items, artist)),
                })
            }),
            Self::FavoriteIds => from(body, |ids: BTreeMap<String, Value>| {
                let ids: BTreeMap<_, _> = ["albums", "tracks", "artists", "labels"]
                    .into_iter()
                    .map(|kind| {
                        let list: Vec<String> = ids
                            .get(kind)
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(|id| match id {
                                Value::String(id) => Some(id.clone()),
                                Value::Number(id) => Some(id.to_string()),
                                _ => None,
                            })
                            .collect();
                        (kind, list)
                    })
                    .collect();
                json!(ids)
            }),
            // The owner's own playlists, including private ones. Upstream may name the
            // owner by sign-in login, so the owner block is dropped.
            Self::Playlists => from(body, |value: Playlists| {
                page(&value.playlists, |entry| {
                    let mut item = playlist(entry);
                    item["owner"] = Value::Null;
                    item
                })
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIVATE: [&str; 5] = [
        "owner@example.test",
        "owner-login",
        "1990-01-01",
        "99999",
        "https://avatar.example/owner.png",
    ];

    #[test]
    fn profile_keeps_only_allow_listed_fields() {
        let body = r#"{
            "id": 42, "publicId": "pub", "email": "owner@example.test", "login": "owner-login",
            "display_name": "Owner", "country_code": "US", "language_code": "en",
            "birthdate": "1990-01-01", "zipcode": "99999", "avatar": "https://avatar.example/owner.png",
            "subscription": {"offer": "studio", "periodicity": {"email": "owner@example.test"}, "end_date": "2027-01-01", "household_size_max": 1},
            "credential": {"id": 1, "label": "Studio", "description": "Studio plan",
                "parameters": {"hires_streaming": true, "lossy_streaming": ["owner-login"],
                    "included_format_group_ids": [1, 2, "owner-login", {"login": "owner-login"}, 4], "color_scheme": {"logo": "x"}}},
            "store_features": {"download": true, "streaming": true, "opt_in": "owner@example.test", "owner-login": true}
        }"#;
        let profile = Me::Profile.normalize(body).unwrap().unwrap();
        let text = profile.to_string();
        for private in PRIVATE {
            assert!(!text.contains(private), "{private} leaked");
        }
        assert_eq!(profile["id"], "42");
        assert_eq!(profile["subscription"]["offer"], "studio");
        assert!(profile["subscription"].get("household_size_max").is_none());
        assert!(profile["subscription"].get("periodicity").is_none());
        assert_eq!(profile["plan"]["features"]["hires_streaming"], true);
        assert!(profile["plan"]["features"].get("lossy_streaming").is_none());
        assert_eq!(
            profile["plan"]["features"]["included_format_group_ids"],
            json!([1, 2, 4])
        );
        assert!(profile["plan"]["features"].get("color_scheme").is_none());
        assert_eq!(
            profile["store_features"],
            json!({"download": true, "streaming": true})
        );
    }

    #[test]
    fn library_views_drop_the_upstream_user_block() {
        let body = r#"{
            "albums": {"total": 1, "items": [{"id": "a1", "title": "Record"}]},
            "tracks": {"total": 0, "items": []},
            "user": {"id": 42, "login": "owner@example.test"}
        }"#;
        for view in [Me::Favorites, Me::Purchases] {
            let result = view.normalize(body).unwrap().unwrap();
            assert!(!result.to_string().contains("owner@example.test"));
            assert_eq!(result["albums"]["items"][0]["id"], "a1");
            assert_eq!(result["artists"], Value::Null);
        }
        let playlists = Me::Playlists
            .normalize(r#"{"user": {"login": "owner@example.test"}, "playlists": {"total": 1, "items": [{"id": 3, "name": "Mine", "is_public": false, "owner": {"id": 42, "name": "owner@example.test"}}]}}"#)
            .unwrap()
            .unwrap();
        assert!(!playlists.to_string().contains("owner@example.test"));
        assert_eq!(playlists["items"][0]["is_public"], false);
    }

    #[test]
    fn favorite_ids_are_strings_per_collection() {
        let result = Me::FavoriteIds
            .normalize(r#"{"albums": ["a1"], "tracks": [5, 6], "artists": [], "awards": [1]}"#)
            .unwrap()
            .unwrap();
        assert_eq!(
            result,
            json!({"albums": ["a1"], "tracks": ["5", "6"], "artists": [], "labels": []})
        );
    }
}
