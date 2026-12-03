use std::collections::BTreeMap;

use catalog_core::catalog::Resource;
use catalog_core::resolve::{resolve_url, valid_id, CatalogRef, Kind};
use worker::Url;

use crate::ApiError;

#[derive(Clone, Copy)]
pub enum Route<'a> {
    Health,
    Search,
    Entity(Kind, &'a str),
    ArtistReleases(&'a str),
    TrackFile(&'a str),
    Genres,
    Featured,
    Resolve,
    SessionStatus,
    Unknown,
}

impl<'a> Route<'a> {
    pub fn from_path(path: &'a str) -> Self {
        let path = path.strip_suffix('/').unwrap_or(path);
        let parts: Vec<_> = path.split('/').collect();
        match parts.as_slice() {
            ["", "health"] => Self::Health,
            ["", "v1", "search"] => Self::Search,
            ["", "v1", "genres"] => Self::Genres,
            ["", "v1", "featured"] => Self::Featured,
            ["", "v1", "resolve"] => Self::Resolve,
            ["", "v1", "session", "status"] => Self::SessionStatus,
            ["", "v1", "artists", id, "albums"] => Self::ArtistReleases(id),
            ["", "v1", "tracks", id, "file"] => Self::TrackFile(id),
            ["", "v1", collection, id] => match *collection {
                "albums" => Self::Entity(Kind::Album, id),
                "tracks" => Self::Entity(Kind::Track, id),
                "artists" => Self::Entity(Kind::Artist, id),
                "playlists" => Self::Entity(Kind::Playlist, id),
                "labels" => Self::Entity(Kind::Label, id),
                _ => Self::Unknown,
            },
            _ => Self::Unknown,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Health => "/health",
            Self::Search => "/v1/search",
            Self::Entity(Kind::Album, _) => "/v1/albums/:id",
            Self::Entity(Kind::Track, _) => "/v1/tracks/:id",
            Self::Entity(Kind::Artist, _) => "/v1/artists/:id",
            Self::Entity(Kind::Playlist, _) => "/v1/playlists/:id",
            Self::Entity(Kind::Label, _) => "/v1/labels/:id",
            Self::Entity(Kind::Genre, _) | Self::Unknown => "unmatched",
            Self::ArtistReleases(_) => "/v1/artists/:id/albums",
            Self::TrackFile(_) => "/v1/tracks/:id/file",
            Self::Genres => "/v1/genres",
            Self::Featured => "/v1/featured",
            Self::Resolve => "/v1/resolve",
            Self::SessionStatus => "/v1/session/status",
        }
    }

    pub fn requires_owner(self) -> bool {
        matches!(self, Self::SessionStatus | Self::TrackFile(_))
    }

    pub fn call(self, url: &Url) -> Result<(Call, Option<CatalogRef>), ApiError> {
        let query = Query::parse(url)?;
        let mut resolved = None;
        let call = match self {
            Self::Search => {
                let kind = match query.get("type").unwrap_or("album") {
                    "album" => Kind::Album,
                    "track" => Kind::Track,
                    "artist" => Kind::Artist,
                    "playlist" => Kind::Playlist,
                    _ => return Err(ApiError::bad("invalid_search_type")),
                };
                let term = query.get("q").unwrap_or_default().trim();
                if term.is_empty() || term.len() > 256 {
                    return Err(ApiError::bad("invalid_search_query"));
                }
                let mut call = Call::new("catalog/search", Resource::Search(kind), 600);
                call.arg("query", term);
                call.page(&query)?;
                call
            }
            Self::Entity(kind, id) => Call::entity(kind, id, &query)?,
            Self::ArtistReleases(id) => {
                let mut call = Call::new("artist/getReleasesList", Resource::ArtistReleases, 86400);
                call.id("artist_id", id)?;
                call.page(&query)?;
                if let Some(release_type) = query.get("release_type") {
                    call.id("release_type", release_type)?;
                }
                call
            }
            Self::Genres => {
                let mut call = Call::new("genre/list", Resource::Genres, 21600);
                if let Some(id) = query.get("parent_id") {
                    call.id("parent_id", id)?;
                }
                call
            }
            Self::Featured => {
                let mut call = Call::new("album/getFeatured", Resource::Featured, 21600);
                call.id("type", query.get("type").unwrap_or("new-releases"))?;
                call.page(&query)?;
                call
            }
            Self::Resolve => {
                let reference = query
                    .get("url")
                    .filter(|url| url.len() <= 2048)
                    .and_then(resolve_url)
                    .ok_or_else(|| ApiError::bad("invalid_catalog_url"))?;
                let call = Call::entity(reference.kind, &reference.id, &query)?;
                resolved = Some(reference);
                call
            }
            Self::Health | Self::SessionStatus | Self::TrackFile(_) | Self::Unknown => {
                return Err(ApiError::NOT_FOUND)
            }
        };
        Ok((call, resolved))
    }
}

pub(crate) struct Query(BTreeMap<String, String>);

impl Query {
    pub(crate) fn parse(url: &Url) -> Result<Self, ApiError> {
        if url.query().is_some_and(|query| query.len() > 4096) {
            return Err(ApiError::bad("query_too_long"));
        }
        let mut values = BTreeMap::new();
        for (key, value) in url.query_pairs() {
            if values
                .insert(key.into_owned(), value.into_owned())
                .is_some()
            {
                return Err(ApiError::bad("duplicate_query_parameter"));
            }
        }
        Ok(Self(values))
    }

    pub(crate) fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    fn number(&self, key: &str, default: u32) -> Result<u32, ApiError> {
        self.get(key)
            .map(|value| {
                value
                    .parse()
                    .map_err(|_| ApiError::bad("invalid_pagination"))
            })
            .unwrap_or(Ok(default))
    }
}

pub struct Call {
    pub path: &'static str,
    pub resource: Resource,
    pub ttl: u32,
    pub args: BTreeMap<&'static str, String>,
}

impl Call {
    fn new(path: &'static str, resource: Resource, ttl: u32) -> Self {
        Self {
            path,
            resource,
            ttl,
            args: BTreeMap::new(),
        }
    }

    fn entity(kind: Kind, id: &str, query: &Query) -> Result<Self, ApiError> {
        let (endpoint, key, extra, ttl) = match kind {
            Kind::Album => ("album/get", "album_id", None, 86400),
            Kind::Track => ("track/get", "track_id", None, 86400),
            Kind::Artist => ("artist/get", "artist_id", Some("albums"), 86400),
            Kind::Playlist => ("playlist/get", "playlist_id", Some("tracks"), 600),
            Kind::Label => ("label/get", "label_id", Some("albums"), 86400),
            Kind::Genre => ("genre/get", "genre_id", None, 21600),
        };
        let mut call = Self::new(endpoint, Resource::Entity(kind), ttl);
        call.id(key, id)?;
        if let Some(extra) = extra {
            call.arg("extra", extra);
        }
        if kind == Kind::Playlist {
            call.page(query)?;
        }
        Ok(call)
    }

    fn id(&mut self, key: &'static str, value: &str) -> Result<(), ApiError> {
        if !valid_id(value) {
            return Err(ApiError::bad("invalid_identifier"));
        }
        self.arg(key, value);
        Ok(())
    }

    fn arg(&mut self, key: &'static str, value: impl Into<String>) {
        self.args.insert(key, value.into());
    }

    fn page(&mut self, query: &Query) -> Result<(), ApiError> {
        let limit = query.number("limit", 25)?;
        let offset = query.number("offset", 0)?;
        if !(1..=100).contains(&limit) {
            return Err(ApiError::bad("invalid_pagination"));
        }
        self.arg("limit", limit.to_string());
        self.arg("offset", offset.to_string());
        Ok(())
    }

    pub fn upstream_url(&self, app_id: &str) -> Result<Url, ApiError> {
        let mut url = Url::parse("https://www.qobuz.com/api.json/0.2/")
            .and_then(|base| base.join(self.path))
            .map_err(|_| ApiError::INTERNAL)?;
        url.query_pairs_mut().extend_pairs(&self.args);
        url.query_pairs_mut().append_pair("app_id", app_id);
        Ok(url)
    }

    pub fn cache_key(&self, url: &Url) -> String {
        let mut key = url.clone();
        key.set_path(&format!("/.catalog-cache/v1/{}", self.path));
        key.set_query(None);
        key.set_fragment(None);
        key.query_pairs_mut().extend_pairs(&self.args);
        if let Resource::Search(kind) = self.resource {
            let kind = match kind {
                Kind::Album => "album",
                Kind::Track => "track",
                Kind::Artist => "artist",
                Kind::Playlist => "playlist",
                Kind::Label | Kind::Genre => unreachable!("unsupported search kind"),
            };
            key.query_pairs_mut().append_pair("type", kind);
        }
        key.into()
    }
}
