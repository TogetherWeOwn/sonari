//! Extra catalog views: stories, popular results, counts, the artist page,
//! label lists and editorial discovery.

use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use super::upstream::{
    Album, Artist, ArtistPage, Container, DiscoverContainers, FeaturedType, Label, Listing, Page,
    Playlist, Popular, PopularSearch, Story, StorySearch, Tag, Track,
};
use super::{album, artist, filter_page, label, page, playlist, public, track};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Meta {
    Stories,
    /// Upstream always sends its top 30; keep the first `limit`.
    /// Upstream sends its ranked list (up to 30) only at offset 0, so page it here.
    MostPopular {
        offset: usize,
        limit: usize,
    },
    Count,
    ArtistPage,
    SimilarArtists,
    Labels,
    Discover,
    CatalogFeatured,
    FeaturedTypes,
    FeaturedPlaylists,
    PlaylistTags,
}

#[derive(Deserialize)]
struct Total {
    total: Option<u64>,
}

#[derive(Deserialize)]
struct Similar {
    artists: Page<Artist>,
}

#[derive(Deserialize)]
struct Labels {
    labels: Page<Label>,
}

#[derive(Deserialize)]
struct Discover {
    containers: DiscoverContainers,
}

#[derive(Deserialize)]
struct CatalogFeatured {
    albums: Option<Page<Album>>,
    artists: Option<Page<Artist>>,
    playlists: Option<Page<Playlist>>,
}

#[derive(Deserialize)]
struct FeaturedTypes {
    types: Vec<FeaturedType>,
}

#[derive(Deserialize)]
struct FeaturedPlaylists {
    playlists: Page<Playlist>,
}

#[derive(Deserialize)]
struct Tags {
    tags: Vec<Tag>,
}

/// Public catalog collections whose totals `/v1/search/count` may report. Playlist totals
/// are left out: under the owner sign-in they could count the owner's private playlists.
const COUNTED: [&str; 3] = ["albums", "tracks", "artists"];

impl Meta {
    /// Distinguishes views that share one upstream call in the cache key.
    pub fn name(self) -> &'static str {
        match self {
            Self::Stories => "stories",
            Self::MostPopular { .. } => "most_popular",
            Self::Count => "count",
            Self::ArtistPage => "artist_page",
            Self::SimilarArtists => "similar_artists",
            Self::Labels => "labels",
            Self::Discover => "discover",
            Self::CatalogFeatured => "catalog_featured",
            Self::FeaturedTypes => "featured_types",
            Self::FeaturedPlaylists => "featured_playlists",
            Self::PlaylistTags => "playlist_tags",
        }
    }

    pub fn normalize(self, body: &str) -> serde_json::Result<Option<Value>> {
        fn from<T: DeserializeOwned>(
            body: &str,
            normalize: impl FnOnce(T) -> Option<Value>,
        ) -> serde_json::Result<Option<Value>> {
            serde_json::from_str(body).map(normalize)
        }
        match self {
            Self::Stories => from(body, |value: StorySearch| {
                value.stories.map(|stories| page(&stories, story))
            }),
            Self::MostPopular { offset, limit } => from(body, |value: PopularSearch| {
                let mut results = value.most_popular?;
                let items = results.items.take().unwrap_or_default();
                results.total = Some(items.len() as u64);
                results.items = Some(items.into_iter().skip(offset).take(limit).collect());
                results.offset = Some(offset as u64);
                results.limit = Some(limit as u64);
                Some(filter_page(&results, popular))
            }),
            Self::Count => from(body, |value: BTreeMap<String, Total>| {
                let totals: BTreeMap<_, _> = value
                    .into_iter()
                    .filter(|(kind, _)| COUNTED.contains(&kind.as_str()))
                    .map(|(kind, count)| (kind, count.total))
                    .collect();
                Some(json!(totals))
            }),
            Self::ArtistPage => from(body, |value: ArtistPage| Some(artist_page(&value))),
            Self::SimilarArtists => from(body, |value: Similar| Some(page(&value.artists, artist))),
            Self::Labels => from(body, |value: Labels| Some(page(&value.labels, label))),
            Self::Discover => from(body, |value: Discover| Some(discover(&value.containers))),
            Self::CatalogFeatured => from(body, |value: CatalogFeatured| {
                Some(json!({
                    "albums": value.albums.as_ref().map(|items| page(items, album)),
                    "artists": value.artists.as_ref().map(|items| page(items, artist)),
                    "playlists": value.playlists.as_ref().map(public_playlists),
                }))
            }),
            Self::FeaturedTypes => from(body, |value: FeaturedTypes| {
                let items: Vec<_> = value
                    .types
                    .iter()
                    .map(|kind| json!({"slug": kind.slug, "name": kind.name, "description": kind.description}))
                    .collect();
                Some(json!({ "items": items }))
            }),
            Self::FeaturedPlaylists => from(body, |value: FeaturedPlaylists| {
                Some(public_playlists(&value.playlists))
            }),
            Self::PlaylistTags => from(body, |value: Tags| {
                Some(json!({ "items": value.tags.iter().map(tag).collect::<Vec<_>>() }))
            }),
        }
    }
}

/// Editorial views are cached for every key, so a playlist must be explicitly public.
fn listed(entry: &Playlist) -> Option<Value> {
    (public(entry) == Some(true)).then(|| playlist(entry))
}

fn public_playlists(playlists: &Page<Playlist>) -> Value {
    filter_page(playlists, listed)
}

fn story(story: &Story) -> Value {
    let authors: Vec<_> = story
        .authors
        .iter()
        .flatten()
        .filter_map(|author| author.name.as_deref())
        .collect();
    json!({
        "id": story.id.to_string(),
        "title": story.title,
        "summary": story.description_short.as_deref().filter(|text| !text.is_empty()),
        "authors": authors,
        "image": story.image,
        "published_at": story.display_date,
        "sections": story.section_slugs,
    })
}

fn popular(entry: &Popular) -> Option<Value> {
    fn item<T: DeserializeOwned>(
        content: &Value,
        normalize: impl Fn(&T) -> Value,
    ) -> Option<Value> {
        T::deserialize(content).ok().map(|value| normalize(&value))
    }
    let (kind, value) = match entry.kind.as_str() {
        "albums" => ("album", item::<Album>(&entry.content, album)?),
        "tracks" => ("track", item::<Track>(&entry.content, track)?),
        "artists" => ("artist", item::<Artist>(&entry.content, artist)?),
        _ => return None,
    };
    Some(json!({ "type": kind, "item": value }))
}

fn listing<T>(list: &Listing<T>, normalize: impl Fn(&T) -> Option<Value>) -> Value {
    let items: Vec<_> = list.items.iter().flatten().filter_map(normalize).collect();
    json!({ "items": items, "has_more": list.has_more })
}

fn artist_page(value: &ArtistPage) -> Value {
    let tracks =
        |tracks: &Option<Vec<Track>>| tracks.iter().flatten().map(track).collect::<Vec<_>>();
    let releases: Vec<_> = value
        .releases
        .iter()
        .flatten()
        .map(|group| {
            let mut list = listing(&group.list, |entry| Some(album(entry)));
            list["type"] = group.kind.as_str().into();
            list
        })
        .collect();
    let mut result = artist(&value.artist);
    result["top_tracks"] = tracks(&value.top_tracks).into();
    result["appears_on"] = tracks(&value.tracks_appears_on).into();
    result["last_release"] = value.last_release.as_ref().map(album).into();
    result["releases"] = releases.into();
    result["similar_artists"] = value
        .similar_artists
        .as_ref()
        .map(|list| listing(list, |entry| Some(artist(entry))))
        .into();
    result
}

fn tag(tag: &Tag) -> Value {
    let localized = tag
        .name_json
        .as_deref()
        .and_then(|names| serde_json::from_str::<BTreeMap<String, String>>(names).ok())
        .and_then(|names| names.get("en").cloned());
    json!({
        "id": tag.id.as_ref().map(ToString::to_string),
        "slug": tag.slug,
        "name": tag.name.clone().or(localized),
        "color": tag.color.as_deref().filter(|color| !color.is_empty()),
    })
}

fn discover(containers: &DiscoverContainers) -> Value {
    let albums = |container: &Option<Container<Album>>| {
        container
            .as_ref()
            .map(|container| listing(&container.data, |entry| Some(album(entry))))
    };
    json!({
        "new_releases": albums(&containers.new_releases),
        "album_of_the_week": albums(&containers.album_of_the_week),
        "press_awards": albums(&containers.press_awards),
        "ideal_discography": albums(&containers.ideal_discography),
        "qobuzissimes": albums(&containers.qobuzissims),
        "most_streamed": albums(&containers.most_streamed),
        "playlists": containers.playlists.as_ref().map(|container| listing(&container.data, listed)),
        "playlist_tags": containers.playlists_tags.as_ref().map(|container| listing(&container.data, |entry| Some(tag(entry)))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stories_and_popular_results_come_from_search() {
        let body = r#"{
            "stories": {"total": 1, "items": [{"id": "S1", "title": "Story", "description_short": "",
                "authors": [{"id": "a", "name": "Writer"}], "image": "https://images.example/s.jpg", "display_date": 1700000000}]},
            "most_popular": {"total": 3, "items": [
                {"type": "artists", "content": {"id": 9, "name": "Example", "image": {"small": "https://images.example/a.jpg"}}},
                {"type": "albums", "content": {"id": "x1", "title": "Record"}},
                {"type": "articles", "content": {"id": 1}}
            ]}
        }"#;
        let stories = Meta::Stories.normalize(body).unwrap().unwrap();
        assert_eq!(stories["items"][0]["authors"], json!(["Writer"]));
        assert_eq!(stories["items"][0]["summary"], Value::Null);
        let first = Meta::MostPopular {
            offset: 0,
            limit: 1,
        }
        .normalize(body)
        .unwrap()
        .unwrap();
        assert_eq!(first["items"].as_array().unwrap().len(), 1);
        assert_eq!(first["limit"], 1);
        let second = Meta::MostPopular {
            offset: 1,
            limit: 1,
        }
        .normalize(body)
        .unwrap()
        .unwrap();
        assert_eq!(second["items"][0]["item"]["id"], "x1");
        assert_eq!(second["total"], 3);
        let popular = Meta::MostPopular {
            offset: 0,
            limit: 3,
        }
        .normalize(body)
        .unwrap()
        .unwrap();
        let items = popular["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["type"], "artist");
        assert_eq!(
            items[0]["item"]["images"]["small"],
            "https://images.example/a.jpg"
        );
        assert_eq!(items[1]["item"]["id"], "x1");
    }

    #[test]
    fn malformed_extra_sections_do_not_break_core_search() {
        let body = r#"{"albums": {"items": [{"id": "a1", "title": "Record"}]},
            "stories": {"items": [{"id": "S1", "title": "Story", "image": {"url": "x"}}]}}"#;
        let albums = crate::catalog::Resource::Search(crate::resolve::Kind::Album)
            .normalize(body)
            .unwrap()
            .unwrap();
        assert_eq!(albums["items"][0]["id"], "a1");
        assert_eq!(Meta::Stories.normalize(body).unwrap(), None);
    }

    #[test]
    fn count_returns_totals_per_collection() {
        let result = Meta::Count
            .normalize(r#"{"albums":{"total":1000},"artists":{"total":189},"saved":{"total":3}}"#)
            .unwrap()
            .unwrap();
        assert_eq!(result, json!({"albums": 1000, "artists": 189}));
    }

    #[test]
    fn artist_page_reads_display_names_and_nested_fields() {
        let body = r#"{
            "id": 7, "name": {"display": "Example Duo"},
            "biography": {"content": "Bio", "source": null, "language": "en"},
            "images": {"portrait": {"hash": "abc123", "format": "jpg"}},
            "similar_artists": {"has_more": true, "items": [{"id": 8, "name": {"display": "Peer"}, "images": {"portrait": {"hash": "def456", "format": "jpg"}}}]},
            "top_tracks": [{"id": 1, "title": "Hit", "isrc": "XYABC0100001", "work": null,
                "artist": {"id": 7, "name": {"display": "Example Duo"}},
                "composer": {"id": 3, "name": {"display": "Writer"}},
                "audio_info": {"maximum_bit_depth": 24, "maximum_sampling_rate": 88.2},
                "physical_support": {"media_number": 1, "track_number": 8},
                "album": {"id": "al1", "title": "Record", "image": {"large": "https://images.example/r_600.jpg"}}}],
            "last_release": null,
            "releases": [{"type": "album", "has_more": false, "items": [{"id": "al1", "title": "Record",
                "artists": [{"id": 7, "name": "Example Duo", "roles": ["main-artist"]}], "track_count": 12,
                "dates": {"original": "2013-05-17", "download": "2013-05-20"}}]}]
        }"#;
        let page = Meta::ArtistPage.normalize(body).unwrap().unwrap();
        assert_eq!(page["name"], "Example Duo");
        assert_eq!(
            page["images"]["large"],
            "https://static.qobuz.com/images/artists/covers/large/abc123.jpg"
        );
        assert_eq!(page["biography"]["content"], "Bio");
        let hit = &page["top_tracks"][0];
        assert_eq!(hit["artists"][0]["name"], "Example Duo");
        assert_eq!(hit["composer"]["name"], "Writer");
        assert_eq!(hit["track_number"], 8);
        assert_eq!(hit["quality"]["max_bit_depth"], 24);
        assert_eq!(hit["cover"]["max"], "https://images.example/r_org.jpg");
        let release = &page["releases"][0];
        assert_eq!(release["type"], "album");
        assert_eq!(release["items"][0]["tracks_count"], 12);
        assert_eq!(
            release["items"][0]["release_dates"]["original"],
            "2013-05-17"
        );
        assert_eq!(release["items"][0]["release_dates"]["store"], "2013-05-20");
        assert_eq!(page["similar_artists"]["items"][0]["name"], "Peer");
        assert_eq!(page["similar_artists"]["has_more"], true);
    }

    #[test]
    fn discover_keeps_editorial_containers_and_public_playlists() {
        let body = r#"{"containers": {
            "press_awards": {"id": "pressAwards", "data": {"has_more": true, "items": [{"id": "p1", "title": "Awarded",
                "awards": [{"id": 1, "name": "Editor's Choice", "awarded_at": "2026-12-01"}]}]}},
            "playlists": {"id": "playlists", "data": {"has_more": false, "items": [
                {"id": 1, "name": "Open", "rights": {"public": true}, "image": {"square": {"thumbnail": "t", "medium": "m", "full": "f"}}},
                {"id": 2, "name": "Closed", "rights": {"public": false}},
                {"id": 3, "name": "Unknown"},
                {"id": 4, "name": "Conflicting", "is_public": true, "rights": {"public": false}}
            ]}},
            "playlists_tags": {"id": "playlistsTags", "data": {"has_more": false, "items": [{"id": 51, "slug": "hi-res", "name": "Hi-Res"}]}}
        }}"#;
        let result = Meta::Discover.normalize(body).unwrap().unwrap();
        assert_eq!(
            result["press_awards"]["items"][0]["awards"][0]["name"],
            "Editor's Choice"
        );
        assert_eq!(result["playlists"]["items"].as_array().unwrap().len(), 1);
        assert_eq!(result["playlists"]["items"][0]["cover"]["max"], "f");
        assert_eq!(result["playlist_tags"]["items"][0]["slug"], "hi-res");
        assert_eq!(result["new_releases"], Value::Null);
    }

    #[test]
    fn tags_fall_back_to_localized_names() {
        let body = r#"{"tags": [{"featured_tag_id": "51", "slug": "hi-res", "color": "", "name_json": "{\"en\":\"Hi-Res\",\"fr\":\"Hi-Res\"}"}]}"#;
        let result = Meta::PlaylistTags.normalize(body).unwrap().unwrap();
        assert_eq!(
            result["items"][0],
            json!({"id": "51", "slug": "hi-res", "name": "Hi-Res", "color": null})
        );
    }
}
