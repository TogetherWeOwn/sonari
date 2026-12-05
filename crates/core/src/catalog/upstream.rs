use serde::{Deserialize, Deserializer};

#[derive(Deserialize)]
#[serde(untagged)]
enum NameValue {
    Plain(String),
    Display { display: String },
}

impl From<NameValue> for String {
    fn from(value: NameValue) -> Self {
        match value {
            NameValue::Plain(name) | NameValue::Display { display: name } => name,
        }
    }
}

/// Upstream sends names either as a string or as `{"display": "..."}` (artist page).
fn name<'de, D: Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    NameValue::deserialize(input).map(Into::into)
}

/// Extra search sections must never break the core collections: drop them if malformed.
fn lenient<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(
    input: D,
) -> Result<Option<T>, D::Error> {
    let value = serde_json::Value::deserialize(input)?;
    Ok(T::deserialize(value).ok())
}

fn optional_name<'de, D: Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    Option::<NameValue>::deserialize(input).map(|name| name.map(Into::into))
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum Id {
    Numeric(u64),
    Text(String),
}

impl std::fmt::Display for Id {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Numeric(number) => number.fmt(out),
            Self::Text(text) => out.write_str(text),
        }
    }
}

#[derive(Default, Deserialize)]
pub struct Page<T> {
    pub items: Option<Vec<T>>,
    pub total: Option<u64>,
    pub offset: Option<u64>,
    pub limit: Option<u64>,
}

// One search response carries every section. Each view reads one section and
// lets serde skip the others without building them.

#[derive(Deserialize)]
pub struct AlbumSearch {
    pub albums: Option<Page<Album>>,
}

#[derive(Deserialize)]
pub struct TrackSearch {
    pub tracks: Option<Page<Track>>,
}

#[derive(Deserialize)]
pub struct ArtistSearch {
    pub artists: Option<Page<Artist>>,
}

#[derive(Deserialize)]
pub struct PlaylistSearch {
    pub playlists: Option<Page<Playlist>>,
}

#[derive(Deserialize)]
pub struct StorySearch {
    #[serde(default, deserialize_with = "lenient")]
    pub stories: Option<Page<Story>>,
}

#[derive(Deserialize)]
pub struct PopularSearch {
    #[serde(default, deserialize_with = "lenient")]
    pub most_popular: Option<Page<Popular>>,
}

#[derive(Deserialize)]
pub struct ArtistReleases {
    pub albums: Option<Page<Album>>,
    pub releases: Option<Page<Album>>,
    #[serde(flatten)]
    pub page: Page<Album>,
}

#[derive(Deserialize)]
pub struct Featured {
    pub albums: Page<Album>,
}

#[derive(Deserialize)]
pub struct Genres {
    pub genres: Page<Genre>,
}

#[derive(Deserialize)]
pub struct Image {
    pub small: Option<String>,
    pub thumbnail: Option<String>,
    pub medium: Option<String>,
    pub large: Option<String>,
    pub extralarge: Option<String>,
    pub mega: Option<String>,
    pub original: Option<String>,
    pub max: Option<String>,
    pub full: Option<String>,
    pub back: Option<String>,
    pub hash: Option<String>,
    pub format: Option<String>,
    pub portrait: Option<Box<Image>>,
    pub square: Option<Box<Image>>,
}

#[derive(Deserialize)]
pub struct Named {
    pub id: Option<Id>,
    #[serde(default, deserialize_with = "optional_name")]
    pub name: Option<String>,
}

#[derive(Deserialize)]
pub struct ArtistCredit {
    #[serde(flatten)]
    pub artist: Named,
    pub roles: Option<Vec<String>>,
    pub role: Option<String>,
    pub is_featured: Option<bool>,
}

impl ArtistCredit {
    pub fn listed_roles(&self) -> impl Iterator<Item = &str> {
        self.roles
            .iter()
            .flatten()
            .map(String::as_str)
            .chain(self.role.as_deref())
    }
}

#[derive(Default, Deserialize)]
pub struct Quality {
    pub maximum_bit_depth: Option<u16>,
    pub maximum_sampling_rate: Option<f64>,
    pub hires: Option<bool>,
    pub hires_streamable: Option<bool>,
    pub replaygain_track_gain: Option<f64>,
    pub replaygain_track_peak: Option<f64>,
}

#[derive(Deserialize)]
pub struct Credits {
    pub artist: Option<Named>,
    pub performer: Option<Named>,
    pub artists: Option<Vec<ArtistCredit>>,
    pub composer: Option<Named>,
    pub performers: Option<String>,
}

#[derive(Deserialize)]
pub struct Dates {
    pub release_date_original: Option<String>,
    pub release_date_download: Option<String>,
    pub release_date_stream: Option<String>,
    pub release_date: Option<String>,
    pub dates: Option<ShortDates>,
}

/// Nested release dates used by the artist page and discover containers.
#[derive(Deserialize)]
pub struct ShortDates {
    pub original: Option<String>,
    pub download: Option<String>,
    pub stream: Option<String>,
}

#[derive(Deserialize)]
pub struct Award {
    pub name: Option<String>,
    /// A date string in discover containers, a Unix timestamp in `album/get`.
    pub awarded_at: Option<serde_json::Value>,
}

#[derive(Deserialize)]
pub struct Goodie {
    pub name: Option<String>,
    pub url: Option<String>,
}

#[derive(Deserialize)]
pub struct Album {
    pub id: Id,
    pub title: String,
    pub version: Option<String>,
    #[serde(flatten)]
    pub credits: Credits,
    #[serde(flatten)]
    pub quality: Quality,
    #[serde(flatten)]
    pub dates: Dates,
    pub rights: Option<Quality>,
    pub audio_info: Option<Quality>,
    pub upc: Option<Id>,
    pub label: Option<Named>,
    pub copyright: Option<String>,
    pub genre: Option<Named>,
    pub duration: Option<u64>,
    pub parental_warning: Option<bool>,
    pub image: Option<Image>,
    pub goodies: Option<Vec<Goodie>>,
    pub awards: Option<Vec<Award>>,
    pub tracks: Option<Page<Track>>,
    #[serde(alias = "track_count")]
    pub tracks_count: Option<u64>,
    pub media_count: Option<u64>,
}

#[derive(Deserialize)]
pub struct Track {
    pub id: Id,
    pub title: String,
    pub version: Option<String>,
    #[serde(flatten)]
    pub credits: Credits,
    #[serde(flatten)]
    pub quality: Quality,
    #[serde(flatten)]
    pub dates: Dates,
    pub rights: Option<Quality>,
    pub audio_info: Option<Quality>,
    pub isrc: Option<String>,
    pub work: Option<String>,
    pub physical_support: Option<PhysicalSupport>,
    pub label: Option<Named>,
    pub copyright: Option<String>,
    pub genre: Option<Named>,
    pub track_number: Option<u64>,
    pub media_number: Option<u64>,
    pub duration: Option<u64>,
    pub parental_warning: Option<bool>,
    pub image: Option<Image>,
    pub album: Option<Box<Album>>,
}

#[derive(Deserialize)]
pub struct PhysicalSupport {
    pub media_number: Option<u64>,
    pub track_number: Option<u64>,
}

#[derive(Deserialize)]
pub struct Artist {
    pub id: Id,
    #[serde(deserialize_with = "name")]
    pub name: String,
    pub image: Option<Image>,
    pub images: Option<Image>,
    pub albums: Option<Page<Album>>,
    pub albums_count: Option<u64>,
    pub biography: Option<Biography>,
    pub similar_artist_ids: Option<Vec<Id>>,
}

#[derive(Deserialize)]
pub struct Biography {
    pub summary: Option<String>,
    pub content: Option<String>,
    pub source: Option<String>,
    pub language: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum PlaylistImage {
    Url(String),
    Sizes(Box<Image>),
}

#[derive(Deserialize)]
pub struct Playlist {
    pub id: Id,
    pub name: String,
    pub is_public: Option<bool>,
    pub rights: Option<PlaylistRights>,
    pub owner: Option<Named>,
    pub description: Option<String>,
    pub duration: Option<u64>,
    pub tracks_count: Option<u64>,
    pub tracks: Option<Page<Track>>,
    pub image: Option<Image>,
    pub images: Option<Vec<PlaylistImage>>,
    pub images150: Option<Vec<String>>,
    pub images300: Option<Vec<String>>,
    pub images600: Option<Vec<String>>,
}

#[derive(Deserialize)]
pub struct PlaylistRights {
    pub public: Option<bool>,
}

#[derive(Deserialize)]
pub struct Label {
    pub id: Id,
    pub name: String,
    pub description: Option<String>,
    pub image: Option<Image>,
    pub albums: Option<Page<Album>>,
    pub albums_count: Option<u64>,
}

#[derive(Deserialize)]
pub struct Genre {
    pub id: Id,
    pub name: String,
    pub parent_id: Option<Id>,
    pub image: Option<Image>,
    pub color: Option<String>,
}

/// `{has_more, items}` lists used by the artist page and discover containers.
#[derive(Deserialize)]
pub struct Listing<T> {
    pub has_more: Option<bool>,
    pub items: Option<Vec<T>>,
}

#[derive(Deserialize)]
pub struct Story {
    pub id: Id,
    pub title: String,
    pub description_short: Option<String>,
    pub authors: Option<Vec<Named>>,
    pub image: Option<String>,
    pub display_date: Option<i64>,
    pub section_slugs: Option<Vec<String>>,
}

#[derive(Deserialize)]
pub struct Popular {
    #[serde(rename = "type")]
    pub kind: String,
    pub content: serde_json::Value,
}

#[derive(Deserialize)]
pub struct ArtistPage {
    #[serde(flatten)]
    pub artist: Artist,
    pub top_tracks: Option<Vec<Track>>,
    pub last_release: Option<Album>,
    pub releases: Option<Vec<ReleaseGroup>>,
    pub similar_artists: Option<Listing<Artist>>,
    pub tracks_appears_on: Option<Vec<Track>>,
}

#[derive(Deserialize)]
pub struct ReleaseGroup {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(flatten)]
    pub list: Listing<Album>,
}

#[derive(Deserialize)]
pub struct Tag {
    #[serde(alias = "featured_tag_id")]
    pub id: Option<Id>,
    pub slug: Option<String>,
    pub name: Option<String>,
    pub name_json: Option<String>,
    pub color: Option<String>,
}

#[derive(Deserialize)]
pub struct FeaturedType {
    pub slug: String,
    pub name: Option<String>,
    pub description: Option<String>,
}

#[derive(Deserialize)]
pub struct Container<T> {
    pub data: Listing<T>,
}

#[derive(Deserialize)]
pub struct DiscoverContainers {
    pub new_releases: Option<Container<Album>>,
    pub album_of_the_week: Option<Container<Album>>,
    pub press_awards: Option<Container<Album>>,
    pub ideal_discography: Option<Container<Album>>,
    pub qobuzissims: Option<Container<Album>>,
    pub most_streamed: Option<Container<Album>>,
    pub playlists: Option<Container<Playlist>>,
    pub playlists_tags: Option<Container<Tag>>,
}
