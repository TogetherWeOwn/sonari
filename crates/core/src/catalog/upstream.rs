use serde::Deserialize;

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

#[derive(Deserialize)]
pub struct Search {
    pub albums: Option<Page<Album>>,
    pub tracks: Option<Page<Track>>,
    pub artists: Option<Page<Artist>>,
    pub playlists: Option<Page<Playlist>>,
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
    pub large: Option<String>,
    pub original: Option<String>,
    pub max: Option<String>,
    pub portrait: Option<Box<Image>>,
}

#[derive(Deserialize)]
pub struct Named {
    pub id: Option<Id>,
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
    pub tracks: Option<Page<Track>>,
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
pub struct Artist {
    pub id: Id,
    pub name: String,
    pub image: Option<Image>,
    pub images: Option<Image>,
    pub albums: Option<Page<Album>>,
    pub albums_count: Option<u64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum PlaylistImage {
    Url(String),
    Sizes(Image),
}

#[derive(Deserialize)]
pub struct Playlist {
    pub id: Id,
    pub name: String,
    pub is_public: Option<bool>,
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
