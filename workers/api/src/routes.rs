use std::collections::BTreeMap;

use catalog_core::catalog::{meta::Meta, Resource};
use catalog_core::resolve::{resolve_url, valid_id, CatalogRef, Kind};
use worker::Url;

use crate::meta::{isrc, search_term, Endpoint};
pub use catalog_core::jobs::Access;

use crate::ApiError;

#[derive(Clone, Copy)]
pub enum Route<'a> {
    Health,
    Search,
    Entity(Kind, &'a str),
    ArtistReleases(&'a str),
    TrackFile(&'a str),
    TrackDownload(&'a str),
    Genres,
    Featured,
    Resolve,
    SessionStatus,
    TlsTrace,
    Meta(Endpoint<'a>),
    Match,
    Jobs,
    Job(&'a str),
    JobFiles(&'a str),
    JobFile(&'a str, &'a str),
    Unknown,
}

impl<'a> Route<'a> {
    pub fn from_path(path: &'a str) -> Self {
        let path = path.strip_suffix('/').unwrap_or(path);
        let parts: Vec<_> = path.split('/').collect();
        if let Some(endpoint) = Endpoint::from_parts(&parts) {
            return Self::Meta(endpoint);
        }
        match parts.as_slice() {
            ["", "health"] => Self::Health,
            ["", "v1", "search"] => Self::Search,
            ["", "v1", "genres"] => Self::Genres,
            ["", "v1", "featured"] => Self::Featured,
            ["", "v1", "resolve"] => Self::Resolve,
            ["", "v1", "match"] => Self::Match,
            ["", "v1", "session", "status"] => Self::SessionStatus,
            ["", "v1", "ops", "tls"] => Self::TlsTrace,
            ["", "v1", "artists", id, "albums"] => Self::ArtistReleases(id),
            ["", "v1", "tracks", id, "file"] => Self::TrackFile(id),
            ["", "v1", "tracks", id, "download"] => Self::TrackDownload(id),
            ["", "v1", "jobs"] => Self::Jobs,
            ["", "v1", "jobs", id] => Self::Job(id),
            ["", "v1", "jobs", id, "files"] => Self::JobFiles(id),
            ["", "v1", "jobs", id, "files", name] => Self::JobFile(id, name),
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
            Self::TrackDownload(_) => "/v1/tracks/:id/download",
            Self::Genres => "/v1/genres",
            Self::Featured => "/v1/featured",
            Self::Resolve => "/v1/resolve",
            Self::SessionStatus => "/v1/session/status",
            Self::TlsTrace => "/v1/ops/tls",
            Self::Meta(endpoint) => endpoint.name(),
            Self::Match => "/v1/match",
            Self::Jobs => "/v1/jobs",
            Self::Job(_) => "/v1/jobs/:id",
            Self::JobFiles(_) => "/v1/jobs/:id/files",
            Self::JobFile(..) => "/v1/jobs/:id/files/:name",
        }
    }

    pub fn access(self) -> Access {
        match self {
            Self::SessionStatus | Self::TlsTrace => Access::Owner,
            Self::Meta(endpoint) if endpoint.owner_only() => Access::Owner,
            Self::TrackFile(_)
            | Self::TrackDownload(_)
            | Self::Jobs
            | Self::Job(_)
            | Self::JobFiles(_)
            | Self::JobFile(..) => Access::Download,
            _ => Access::Catalog,
        }
    }

    pub fn method(self) -> &'static str {
        match self {
            Self::Jobs => "POST",
            _ => "GET",
        }
    }

    pub fn call(self, url: &Url) -> Result<(Call, Option<CatalogRef>), ApiError> {
        let query = Query::parse(url)?;
        let mut resolved = None;
        let call = match self {
            Self::Search => {
                let term = search_term(&query)?;
                let (path, resource, term) = match query.get("type").unwrap_or("album") {
                    "album" => ("catalog/search", Resource::Search(Kind::Album), term.into()),
                    "track" => ("catalog/search", Resource::Search(Kind::Track), term.into()),
                    "artist" => (
                        "catalog/search",
                        Resource::Search(Kind::Artist),
                        term.into(),
                    ),
                    "playlist" => (
                        "catalog/search",
                        Resource::Search(Kind::Playlist),
                        term.into(),
                    ),
                    "story" => ("catalog/search", Resource::Meta(Meta::Stories), term.into()),
                    "popular" => (
                        "catalog/search",
                        Resource::Meta(Meta::MostPopular {
                            offset: query.number("offset", 0)? as usize,
                            limit: query.number("limit", 25)? as usize,
                        }),
                        term.into(),
                    ),
                    "isrc" => (
                        "track/search",
                        Resource::Search(Kind::Track),
                        isrc(term).ok_or(ApiError::bad("invalid_isrc"))?,
                    ),
                    _ => return Err(ApiError::bad("invalid_search_type")),
                };
                let mut call = Call::new(path, resource, 600);
                call.arg("query", term);
                call.page(&query)?;
                if let Resource::Meta(Meta::MostPopular { .. }) = resource {
                    // The popular list only comes back at offset 0; the Worker pages it.
                    call.arg("offset", "0");
                    call.arg("limit", "1");
                }
                call
            }
            Self::Meta(endpoint) => endpoint.call(&query)?,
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
            Self::Health
            | Self::SessionStatus
            | Self::TlsTrace
            | Self::TrackFile(_)
            | Self::Match
            | Self::TrackDownload(_)
            | Self::Jobs
            | Self::Job(_)
            | Self::JobFiles(_)
            | Self::JobFile(..)
            | Self::Unknown => return Err(ApiError::NOT_FOUND),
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

    pub fn number(&self, key: &str, default: u32) -> Result<u32, ApiError> {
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
    pub fn new(path: &'static str, resource: Resource, ttl: u32) -> Self {
        Self {
            path,
            resource,
            ttl,
            args: BTreeMap::new(),
        }
    }

    pub(crate) fn entity(kind: Kind, id: &str, query: &Query) -> Result<Self, ApiError> {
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

    pub fn id(&mut self, key: &'static str, value: &str) -> Result<(), ApiError> {
        if !valid_id(value) {
            return Err(ApiError::bad("invalid_identifier"));
        }
        self.arg(key, value);
        Ok(())
    }

    pub fn arg(&mut self, key: &'static str, value: impl Into<String>) {
        self.args.insert(key, value.into());
    }

    pub fn page(&mut self, query: &Query) -> Result<(), ApiError> {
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
        key.set_path(&format!("/.catalog-cache/v3/{}", self.path));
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
        if let Resource::Meta(view) = self.resource {
            key.query_pairs_mut().append_pair("view", view.name());
        }
        if let Resource::Meta(Meta::MostPopular { offset, limit }) = self.resource {
            key.query_pairs_mut()
                .append_pair("window", &format!("{offset}-{limit}"));
        }
        key.into()
    }
}

#[cfg(test)]
mod tests {
    use super::{Access, Route};

    #[test]
    fn job_routes_need_the_download_scope() {
        let cases = [
            ("/v1/jobs", "/v1/jobs", "POST"),
            ("/v1/jobs/abc", "/v1/jobs/:id", "GET"),
            ("/v1/jobs/abc/files", "/v1/jobs/:id/files", "GET"),
            (
                "/v1/jobs/abc/files/01-01.flac",
                "/v1/jobs/:id/files/:name",
                "GET",
            ),
        ];
        for (path, name, method) in cases {
            let route = Route::from_path(path);
            assert_eq!(route.name(), name);
            assert_eq!(route.access(), Access::Download, "{path}");
            assert_eq!(route.method(), method);
        }
        assert_eq!(
            Route::from_path("/v1/session/status").access(),
            Access::Owner
        );
        let tls = Route::from_path("/v1/ops/tls");
        assert_eq!((tls.name(), tls.access()), ("/v1/ops/tls", Access::Owner));
        assert_eq!(Route::from_path("/v1/albums/1").access(), Access::Catalog);
        assert_eq!(Route::from_path("/v1/jobs/a/files/b/c").name(), "unmatched");
    }
}
