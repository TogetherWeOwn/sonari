use std::collections::BTreeMap;

use catalog_core::catalog::{meta::Meta, Resource};
use catalog_core::jobs::hex;
use catalog_core::resolve::{resolve_url, valid_id, CatalogRef, Kind};
use sha2::{Digest, Sha256};
use worker::Url;

use crate::matching;
use crate::meta::{isrc, search_term, Endpoint};
use crate::release_types;
pub use catalog_core::jobs::Access;

use crate::ApiError;

pub(crate) const SEARCH_TTL: u32 = 600;

#[derive(Clone, Copy)]
pub enum Route<'a> {
    Health,
    Search,
    OpenApi,
    Entity(Kind, &'a str),
    ArtistReleases(&'a str),
    TrackFile(&'a str),
    TrackDownload(&'a str),
    Genres,
    Featured,
    Resolve,
    SessionStatus,
    TlsTrace,
    Canary,
    Meta(Endpoint<'a>),
    Match,
    MatchBatch,
    KeySelf,
    KeyUsage,
    Usage,
    KeyList,
    KeyRotate,
    KeyRevoke(&'a str),
    CallbackRotate,
    Jobs,
    Job(&'a str),
    JobRetry(&'a str),
    JobRedeliver(&'a str),
    JobFiles(&'a str),
    JobFile(&'a str, &'a str),
    JobLive(&'a str),
    Unknown,
}

macro_rules! routes {
    ($([$($segment:tt),+] => $route:expr),+ $(,)?) => {
        impl<'a> Route<'a> {
            pub fn from_path(path: &'a str) -> Self {
                let path = path.strip_suffix('/').unwrap_or(path);
                let parts: Vec<_> = path.split('/').collect();
                match parts.as_slice() {
                    $(["", "v1", $($segment),+] => $route,)+
                    ["", "health"] => Self::Health,
                    _ => Self::Unknown,
                }
            }

            pub fn templates() -> &'static [&'static str] {
                &["/health", $(concat!("/v1", $("/", routes!(@segment $segment)),+)),+]
            }
        }
    };
    (@segment $fixed:literal) => { $fixed };
    (@segment $param:ident) => { concat!("{", stringify!($param), "}") };
}

routes! {
    ["search"] => Self::Search,
    ["search", "count"] => Self::Meta(Endpoint::SearchCount),
    ["openapi.json"] => Self::OpenApi,
    ["genres"] => Self::Genres,
    ["featured"] => Self::Featured,
    ["featured", "types"] => Self::Meta(Endpoint::FeaturedTypes),
    ["resolve"] => Self::Resolve,
    ["match"] => Self::Match,
    ["match", "batch"] => Self::MatchBatch,
    ["keys", "self"] => Self::KeySelf,
    ["keys", "usage"] => Self::KeyUsage,
    ["usage"] => Self::Usage,
    ["keys"] => Self::KeyList,
    ["keys", "rotate"] => Self::KeyRotate,
    ["keys", "callback", "rotate"] => Self::CallbackRotate,
    ["keys", id] => Self::KeyRevoke(id),
    ["session", "status"] => Self::SessionStatus,
    ["ops", "smoke-canary"] => Self::Canary,
    ["ops", "tls"] => Self::TlsTrace,
    ["artists", id, "albums"] => Self::ArtistReleases(id),
    ["artists", id, "page"] => Self::Meta(Endpoint::ArtistPage(id)),
    ["artists", id, "similar"] => Self::Meta(Endpoint::SimilarArtists(id)),
    ["tracks", id, "file"] => Self::TrackFile(id),
    ["tracks", id, "download"] => Self::TrackDownload(id),
    ["jobs"] => Self::Jobs,
    ["jobs", id] => Self::Job(id),
    ["jobs", id, "retry"] => Self::JobRetry(id),
    ["jobs", id, "callback", "redeliver"] => Self::JobRedeliver(id),
    ["jobs", id, "files"] => Self::JobFiles(id),
    ["jobs", id, "files", name] => Self::JobFile(id, name),
    ["jobs", id, "live"] => Self::JobLive(id),
    ["discover"] => Self::Meta(Endpoint::Discover),
    ["discover", "featured"] => Self::Meta(Endpoint::DiscoverFeatured),
    ["labels"] => Self::Meta(Endpoint::Labels),
    ["playlists", "featured"] => Self::Meta(Endpoint::FeaturedPlaylists),
    ["playlists", "tags"] => Self::Meta(Endpoint::PlaylistTags),
    ["me"] => Self::Meta(Endpoint::Me),
    ["me", "favorites"] => Self::Meta(Endpoint::MeFavorites),
    ["me", "favorites", "ids"] => Self::Meta(Endpoint::MeFavoriteIds),
    ["me", "playlists"] => Self::Meta(Endpoint::MePlaylists),
    ["me", "purchases"] => Self::Meta(Endpoint::MePurchases),
    ["albums", id] => Self::Entity(Kind::Album, id),
    ["tracks", id] => Self::Entity(Kind::Track, id),
    ["artists", id] => Self::Entity(Kind::Artist, id),
    ["playlists", id] => Self::Entity(Kind::Playlist, id),
    ["labels", id] => Self::Entity(Kind::Label, id),
}

impl<'a> Route<'a> {
    pub fn name(self) -> &'static str {
        match self {
            Self::Health => "/health",
            Self::Search => "/v1/search",
            Self::OpenApi => "/v1/openapi.json",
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
            Self::Canary => "/v1/ops/smoke-canary",
            Self::Meta(endpoint) => endpoint.name(),
            Self::Match => "/v1/match",
            Self::MatchBatch => "/v1/match/batch",
            Self::KeySelf => "/v1/keys/self",
            Self::KeyUsage => "/v1/keys/usage",
            Self::Usage => "/v1/usage",
            Self::KeyList => "/v1/keys",
            Self::KeyRotate => "/v1/keys/rotate",
            Self::KeyRevoke(_) => "/v1/keys/:id",
            Self::CallbackRotate => "/v1/keys/callback/rotate",
            Self::Jobs => "/v1/jobs",
            Self::Job(_) => "/v1/jobs/:id",
            Self::JobRetry(_) => "/v1/jobs/:id/retry",
            Self::JobRedeliver(_) => "/v1/jobs/:id/callback/redeliver",
            Self::JobFiles(_) => "/v1/jobs/:id/files",
            Self::JobFile(..) => "/v1/jobs/:id/files/:name",
            Self::JobLive(_) => "/v1/jobs/:id/live",
        }
    }

    pub fn access(self) -> Access {
        match self {
            Self::SessionStatus
            | Self::TlsTrace
            | Self::KeyUsage
            | Self::Canary
            | Self::KeyList
            | Self::KeyRotate
            | Self::KeyRevoke(_)
            | Self::CallbackRotate => Access::Owner,
            Self::OpenApi | Self::KeySelf | Self::Usage => Access::AnyKey,
            Self::Meta(endpoint) => endpoint.access(),
            Self::TrackFile(_)
            | Self::TrackDownload(_)
            | Self::Jobs
            | Self::Job(_)
            | Self::JobRetry(_)
            | Self::JobRedeliver(_)
            | Self::JobFiles(_)
            | Self::JobFile(..)
            | Self::JobLive(_) => Access::Download,
            Self::Health => Access::Public,
            Self::Search
            | Self::Entity(..)
            | Self::ArtistReleases(_)
            | Self::Genres
            | Self::Featured
            | Self::Resolve
            | Self::Match
            | Self::MatchBatch
            | Self::Unknown => Access::Catalog,
        }
    }

    pub fn methods(self) -> &'static [&'static str] {
        match self {
            Self::Jobs => &["GET", "POST"],
            Self::JobRetry(_)
            | Self::JobRedeliver(_)
            | Self::Canary
            | Self::KeyRotate
            | Self::CallbackRotate
            | Self::MatchBatch => &["POST"],
            Self::KeyRevoke(_) => &["DELETE"],
            Self::Job(_) => &["GET", "DELETE"],
            Self::JobFile(..) => &["GET", "HEAD"],
            _ => &["GET"],
        }
    }

    pub fn catalog_request(self, url: &Url) -> Result<CatalogRequest, ApiError> {
        if matches!(self, Self::Match) {
            return Ok(CatalogRequest::Match(matching::Lookup::parse(url)?));
        }
        let (call, resolved) = self.call(url)?;
        Ok(CatalogRequest::Upstream(call, resolved))
    }

    pub fn call(self, url: &Url) -> Result<(Call, Option<CatalogRef>), ApiError> {
        let query = Query::parse(url)?;
        let mut resolved = None;
        let call = match self {
            Self::Search => {
                let term = search_term(&query)?;
                let kind = query.get("type").unwrap_or("album").to_ascii_lowercase();
                let (path, resource, term) = match kind.as_str() {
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
                        isrc(term).ok_or(ApiError::INVALID_ISRC)?,
                    ),
                    _ => return Err(ApiError::INVALID_SEARCH_TYPE),
                };
                let mut call = Call::new(path, resource, SEARCH_TTL);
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
                call.id(Kind::Artist, id)?;
                call.page(&query)?;
                if let Some(release_type) = query.get("release_type") {
                    call.arg("release_type", release_types::parse(release_type)?);
                }
                call
            }
            Self::Genres => {
                let mut call = Call::new("genre/list", Resource::Genres, 21600);
                if let Some(id) = query.get("parent_id") {
                    call.id(ParentGenre, id)?;
                }
                call
            }
            Self::Featured => {
                let mut call = Call::new("album/getFeatured", Resource::Featured, 21600);
                let kind = query
                    .get("type")
                    .unwrap_or("new-releases")
                    .to_ascii_lowercase();
                if !FEATURED_ALBUM_TYPES.contains(&kind.as_str()) {
                    return Err(ApiError::INVALID_FEATURED_TYPE);
                }
                call.arg("type", kind);
                call.page(&query)?;
                call
            }
            Self::Resolve => {
                let reference = query
                    .get("url")
                    .filter(|url| url.len() <= 2048)
                    .and_then(resolve_url)
                    .ok_or(ApiError::INVALID_CATALOG_URL)?;
                let call = Call::entity(reference.kind, &reference.id, &query)?;
                resolved = Some(reference);
                call
            }
            Self::Health
            | Self::OpenApi
            | Self::SessionStatus
            | Self::TlsTrace
            | Self::Canary
            | Self::TrackFile(_)
            | Self::Match
            | Self::MatchBatch
            | Self::TrackDownload(_)
            | Self::KeySelf
            | Self::KeyUsage
            | Self::Usage
            | Self::KeyList
            | Self::KeyRotate
            | Self::KeyRevoke(_)
            | Self::CallbackRotate
            | Self::Jobs
            | Self::Job(_)
            | Self::JobRedeliver(_)
            | Self::JobRetry(_)
            | Self::JobFiles(_)
            | Self::JobFile(..)
            | Self::JobLive(_)
            | Self::Unknown => return Err(ApiError::NOT_FOUND),
        };
        Ok((call, resolved))
    }
}

/// Featured album categories the upstream accepts.
const FEATURED_ALBUM_TYPES: [&str; 6] = [
    "most-streamed",
    "best-sellers",
    "new-releases",
    "press-awards",
    "editor-picks",
    "most-featured",
];

pub(crate) enum CatalogRequest {
    Upstream(Call, Option<CatalogRef>),
    Match(matching::Lookup),
}

impl CatalogRequest {
    pub fn cache_entry(&self, url: &Url, caller_hash: &[u8; 32]) -> Option<(String, u32)> {
        match self {
            Self::Upstream(call, _) if call.ttl > 0 => {
                Some((call.cache_key(url, caller_hash), call.ttl))
            }
            Self::Match(lookup) => Some((lookup.cache_key(url, caller_hash), SEARCH_TTL)),
            Self::Upstream(..) => None,
        }
    }
}

pub(crate) struct Query(BTreeMap<String, String>);

impl Query {
    pub(crate) fn parse(url: &Url) -> Result<Self, ApiError> {
        if url.query().is_some_and(|query| query.len() > 4096) {
            return Err(ApiError::QUERY_TOO_LONG);
        }
        let mut values = BTreeMap::new();
        for (key, value) in url.query_pairs() {
            if values
                .insert(key.into_owned(), value.into_owned())
                .is_some()
            {
                return Err(ApiError::DUPLICATE_QUERY_PARAMETER);
            }
        }
        Ok(Self(values))
    }

    pub(crate) fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    pub fn number(&self, key: &str, default: u32) -> Result<u32, ApiError> {
        self.get(key)
            .map(|value| value.parse().map_err(|_| ApiError::INVALID_PAGINATION))
            .unwrap_or(Ok(default))
    }
}

#[diagnostic::on_unimplemented(
    message = "`Call::id` takes the entity an identifier names, not `{Self}`",
    note = "a category is not an identifier: parse it against its allow-list, then send it with `Call::arg`"
)]
pub trait IdKey {
    fn key(self) -> &'static str;
}

impl IdKey for Kind {
    fn key(self) -> &'static str {
        match self {
            Kind::Album => "album_id",
            Kind::Track => "track_id",
            Kind::Artist => "artist_id",
            Kind::Playlist => "playlist_id",
            Kind::Label => "label_id",
            Kind::Genre => "genre_id",
        }
    }
}

pub struct ParentGenre;

impl IdKey for ParentGenre {
    fn key(self) -> &'static str {
        "parent_id"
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
        let (endpoint, extra, ttl) = match kind {
            Kind::Album => ("album/get", None, 86400),
            Kind::Track => ("track/get", None, 86400),
            Kind::Artist => ("artist/get", Some("albums"), 86400),
            Kind::Playlist => ("playlist/get", Some("tracks"), 600),
            Kind::Label => ("label/get", Some("albums"), 86400),
            Kind::Genre => ("genre/get", None, 21600),
        };
        let mut call = Self::new(endpoint, Resource::Entity(kind), ttl);
        call.id(kind, id)?;
        // An embedded list arrives as one upstream page; let callers walk the rest.
        if let Some(extra) = extra {
            call.arg("extra", extra);
            call.page(query)?;
        }
        Ok(call)
    }

    pub fn id(&mut self, key: impl IdKey, value: &str) -> Result<(), ApiError> {
        if !valid_id(value) {
            return Err(ApiError::INVALID_IDENTIFIER);
        }
        self.arg(key.key(), value);
        Ok(())
    }

    pub fn arg(&mut self, key: &'static str, value: impl Into<String>) {
        self.args.insert(key, value.into());
    }

    pub fn page(&mut self, query: &Query) -> Result<(), ApiError> {
        let limit = query.number("limit", 25)?;
        let offset = query.number("offset", 0)?;
        if !(1..=100).contains(&limit) {
            return Err(ApiError::INVALID_PAGINATION);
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

    /// The key of the store's own answer, for endpoints whose answer serves more than one view.
    pub fn answer_key(&self, url: &Url, caller_hash: &[u8; 32]) -> Option<String> {
        matches!(
            self.path,
            "catalog/search" | "track/search" | "album/search" | "album/get"
        )
        .then(|| {
            let path = format!("{}/answer", self.path);
            cache_key(url, caller_hash, &path, &self.args)
        })
    }

    fn cache_key(&self, url: &Url, caller_hash: &[u8; 32]) -> String {
        let mut args = self.args.clone();
        if let Resource::Search(kind) = self.resource {
            let kind = match kind {
                Kind::Album => "album",
                Kind::Track => "track",
                Kind::Artist => "artist",
                Kind::Playlist => "playlist",
                Kind::Label | Kind::Genre => unreachable!("unsupported search kind"),
            };
            args.insert("type", kind.to_owned());
        }
        if let Resource::Meta(view) = self.resource {
            args.insert("view", view.name().to_owned());
        }
        if let Resource::Meta(Meta::MostPopular { offset, limit }) = self.resource {
            args.insert("window", format!("{offset}-{limit}"));
        }
        cache_key(url, caller_hash, self.path, &args)
    }
}

pub(crate) fn cache_key(
    url: &Url,
    caller_hash: &[u8; 32],
    path: &str,
    args: &BTreeMap<&str, String>,
) -> String {
    let mut key = url.clone();
    key.set_path(path);
    key.set_query(None);
    key.set_fragment(None);
    let _ = key.set_username("");
    let _ = key.set_password(None);
    key.query_pairs_mut().extend_pairs(args);

    let mut digest = Sha256::new();
    digest.update(caller_hash);
    digest.update(key.as_str().as_bytes());
    key.set_path(&format!("/.catalog-cache/v4/{}", hex(&digest.finalize())));
    key.set_query(None);
    key.into()
}

#[cfg(test)]
mod tests {
    use super::{Access, CatalogRequest, Route, Url};

    const CALLER: [u8; 32] = [1; 32];

    fn cache_entry(path: &str, caller_hash: &[u8; 32]) -> Option<(String, u32)> {
        let url = Url::parse(&format!("https://example.test{path}")).unwrap();
        Route::from_path(url.path())
            .catalog_request(&url)
            .unwrap_or_else(|error| panic!("{path}: {}", error.code()))
            .cache_entry(&url, caller_hash)
    }

    fn cache_key(path: &str) -> String {
        cache_entry(path, &CALLER)
            .expect("catalog route has a cache entry")
            .0
    }

    #[test]
    fn featured_albums_reject_unknown_types_before_any_upstream_call() {
        let request = |path: &str| {
            let url = Url::parse(&format!("https://example.test{path}")).unwrap();
            Route::from_path(url.path()).catalog_request(&url)
        };
        for kind in [
            "most-streamed",
            "best-sellers",
            "new-releases",
            "press-awards",
            "editor-picks",
            "most-featured",
            "Best-Sellers",
        ] {
            assert!(
                request(&format!("/v1/featured?type={kind}")).is_ok(),
                "{kind}"
            );
        }
        assert!(request("/v1/featured").is_ok());
        for kind in [
            "bogus",
            "albums",
            "new_releases",
            "",
            "a%2Fb",
            "new-releases%20",
        ] {
            let error = request(&format!("/v1/featured?type={kind}")).err();
            assert_eq!(
                error.map(|e| (e.status(), e.code())),
                Some((400, "invalid_featured_type")),
                "{kind}"
            );
        }
    }

    #[test]
    fn artist_releases_keep_the_release_type_for_the_category_check() {
        let request = |path: &str| {
            let url = Url::parse(&format!("https://example.test{path}")).unwrap();
            Route::from_path(url.path()).catalog_request(&url)
        };
        for kind in ["album", "epSingle", "bogus"] {
            let Ok(CatalogRequest::Upstream(call, _)) =
                request(&format!("/v1/artists/7/albums?release_type={kind}"))
            else {
                panic!("{kind}");
            };
            assert_eq!(
                call.args.get("release_type").map(String::as_str),
                Some(kind)
            );
        }
        let Ok(CatalogRequest::Upstream(call, _)) = request("/v1/artists/7/albums") else {
            panic!("no filter");
        };
        assert!(!call.args.contains_key("release_type"));
        for kind in ["a%2Fb", "", "x%20y"] {
            let error = request(&format!("/v1/artists/7/albums?release_type={kind}")).err();
            assert_eq!(
                error.map(|e| (e.status(), e.code())),
                Some((400, "invalid_identifier")),
                "{kind}"
            );
        }
    }

    #[test]
    fn views_of_one_store_answer_share_it_within_one_api_key() {
        let answer = |path: &str, caller_hash: &[u8; 32]| {
            let url = Url::parse(&format!("https://example.test{path}")).unwrap();
            match Route::from_path(url.path()).catalog_request(&url) {
                Ok(CatalogRequest::Upstream(call, _)) => call.answer_key(&url, caller_hash),
                _ => panic!("{path}"),
            }
        };
        let albums = answer("/v1/search?q=music&type=album", &CALLER);
        assert!(albums.is_some());
        for kind in ["track", "artist", "playlist", "story"] {
            let path = format!("/v1/search?q=music&type={kind}");
            assert_eq!(answer(&path, &CALLER), albums, "{kind}");
        }
        for path in [
            "/v1/search?q=other&type=album",
            "/v1/search?q=music&type=album&offset=25",
            "/v1/search?q=music&type=album&limit=5",
            "/v1/search?q=music&type=popular",
        ] {
            assert_ne!(answer(path, &CALLER), albums, "{path}");
        }
        assert_ne!(answer("/v1/search?q=music&type=album", &[2; 32]), albums);
        assert_eq!(
            answer("/v1/search?q=music&type=popular&offset=5", &CALLER),
            answer("/v1/search?q=music&type=popular&limit=5", &CALLER)
        );
        assert_eq!(answer("/v1/tracks/1", &CALLER), None);
    }

    #[test]
    fn catalog_gets_have_the_expected_ttl() {
        let cases = [
            ("/v1/search?q=music", 600),
            ("/v1/search/count?q=music", 600),
            ("/v1/match?isrc=USSM19900543", 600),
            ("/v1/albums/a1", 86400),
            ("/v1/tracks/1", 86400),
            ("/v1/artists/1", 86400),
            ("/v1/artists/1/albums", 86400),
            ("/v1/artists/1/page", 86400),
            ("/v1/artists/1/similar", 86400),
            ("/v1/labels", 86400),
            ("/v1/labels/1", 86400),
            ("/v1/playlists/1", 600),
            ("/v1/playlists/featured", 600),
            ("/v1/playlists/tags", 21600),
            ("/v1/genres", 21600),
            ("/v1/featured", 21600),
            ("/v1/featured/types", 21600),
            ("/v1/discover", 600),
            ("/v1/discover/featured", 600),
            ("/v1/resolve?url=https://play.qobuz.com/album/a1", 86400),
            ("/v1/resolve?url=https://play.qobuz.com/track/1", 86400),
            ("/v1/resolve?url=https://play.qobuz.com/artist/1", 86400),
            ("/v1/resolve?url=https://play.qobuz.com/label/1", 86400),
            ("/v1/resolve?url=https://play.qobuz.com/playlist/1", 600),
            ("/v1/resolve?url=https://play.qobuz.com/genre/1", 21600),
        ];
        for (path, ttl) in cases {
            let route = Route::from_path(path.split('?').next().unwrap());
            assert_eq!(route.methods(), ["GET"], "{path}");
            assert_eq!(route.access(), Access::Catalog, "{path}");
            assert_eq!(
                cache_entry(path, &CALLER).map(|(_, ttl)| ttl),
                Some(ttl),
                "{path}"
            );
        }
    }

    #[test]
    fn private_and_non_catalog_routes_have_no_cache_entry() {
        for path in [
            "/health",
            "/v1/jobs",
            "/v1/jobs/job1",
            "/v1/jobs/job1/retry",
            "/v1/jobs/job1/callback/redeliver",
            "/v1/jobs/job1/files",
            "/v1/jobs/job1/files/01-01.flac",
            "/v1/jobs/job1/live",
            "/v1/tracks/1/file",
            "/v1/tracks/1/download",
            "/v1/me",
            "/v1/me/favorites",
            "/v1/me/favorites/ids",
            "/v1/me/playlists",
            "/v1/me/purchases",
            "/v1/ops/tls",
            "/v1/session/status",
        ] {
            let url = Url::parse(&format!("https://example.test{path}")).unwrap();
            let request = Route::from_path(url.path()).catalog_request(&url);
            assert!(
                request
                    .ok()
                    .and_then(|request| request.cache_entry(&url, &CALLER))
                    .is_none(),
                "{path}"
            );
        }
    }

    #[test]
    fn cache_keys_partition_each_lookup_by_credential_and_hide_query_text() {
        for path in [
            "/v1/match?isrc=USSM19900543",
            "/v1/match?upc=886443927087",
            "/v1/search?type=isrc&q=USSM19900543",
            "/v1/search?type=track&q=Example+Song",
            "/v1/search?type=album&q=Example+Song",
        ] {
            let key = cache_key(path);
            assert_ne!(key, cache_entry(path, &[2; 32]).unwrap().0, "{path}");
            let digest = key
                .strip_prefix("https://example.test/.catalog-cache/v4/")
                .unwrap();
            assert_eq!(digest.len(), 64, "{path}");
            assert!(
                digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "{path}"
            );
            assert_ne!(digest, super::hex(&CALLER), "{path}");
        }
    }

    #[test]
    fn cache_keys_sort_and_canonicalize_only_recognized_inputs() {
        let canonical = "/v1/search?q=Example+Song&type=album";
        assert_eq!(
            cache_key(canonical),
            cache_key("/v1/search/?type=ALBUM&offset=00&q=%20Example%20Song&unused=caller&limit=025#fragment")
        );
        assert_ne!(
            cache_key(canonical),
            cache_key("/v1/search?q=Example+Song&type=track")
        );
        assert_ne!(cache_key(canonical), cache_key("/v1/search?q=example+song"));
        assert_ne!(cache_key("/v1/albums/a1"), cache_key("/v1/albums/A1"));
        assert_eq!(
            cache_key("/v1/search?type=isrc&q=us-sm1-99-00543"),
            cache_key("/v1/search?q=USSM19900543&type=isrc")
        );
        assert_ne!(
            cache_key("/v1/search?type=popular&q=music&offset=0"),
            cache_key("/v1/search?type=popular&q=music&offset=1")
        );
        assert_eq!(
            cache_key("/v1/resolve?url=https://play.qobuz.com/album/a1%3Fshare%3D1"),
            cache_key("/v1/albums/a1")
        );
    }

    #[test]
    fn label_and_artist_albums_page_like_playlist_tracks() {
        for path in ["/v1/labels/80905", "/v1/playlists/1", "/v1/artists/2"] {
            let (call, _) = Route::from_path(path)
                .call(
                    &Url::parse(&format!("https://example.test{path}?limit=2&offset=40")).unwrap(),
                )
                .unwrap_or_else(|error| panic!("{path}: {}", error.code()));
            assert_eq!(call.args["limit"], "2", "{path}");
            assert_eq!(call.args["offset"], "40", "{path}");
            assert_eq!(
                cache_key(&format!("{path}?offset=0&limit=25")),
                cache_key(path),
                "{path}"
            );
            assert_ne!(
                cache_key(path),
                cache_key(&format!("{path}?offset=25")),
                "{path}"
            );
            for invalid in ["limit=0", "limit=101", "offset=-1"] {
                let url = Url::parse(&format!("https://example.test{path}?{invalid}")).unwrap();
                assert_eq!(
                    Route::from_path(path)
                        .call(&url)
                        .err()
                        .map(|error| error.code()),
                    Some("invalid_pagination"),
                    "{path}?{invalid}"
                );
            }
        }
        assert_eq!(
            cache_key("/v1/resolve?url=https://play.qobuz.com/label/1"),
            cache_key("/v1/labels/1")
        );
        assert_eq!(
            cache_key("/v1/resolve?url=https://play.qobuz.com/label/1&offset=25"),
            cache_key("/v1/labels/1?offset=25")
        );
        assert_eq!(
            cache_key("/v1/resolve?url=https://play.qobuz.com/artist/1&offset=30&limit=2"),
            cache_key("/v1/artists/1?offset=30&limit=2")
        );
    }

    #[test]
    fn match_keys_use_validated_queries_and_keep_modes_distinct() {
        let isrc = cache_key("/v1/match?limit=010&isrc=us-sm1-99-00543");
        assert_eq!(isrc, cache_key("/v1/match?isrc=USSM19900543&unused=caller"));
        assert_ne!(isrc, cache_key("/v1/match?isrc=USSM19900543&limit=11"));
        assert_ne!(isrc, cache_key("/v1/search?type=isrc&q=USSM19900543"));
        assert_eq!(
            cache_key("/v1/match?upc=886443927087"),
            cache_key("/v1/match?limit=10&upc=00886443927087")
        );
        assert_eq!(
            cache_key("/v1/match?artist=Two+Words&title=One"),
            cache_key("/v1/match?title=%20One%20&artist=Two%20Words&limit=10")
        );
        assert_ne!(
            cache_key("/v1/match?artist=Two+Words&title=One"),
            cache_key("/v1/match?artist=Two&title=Words+One")
        );
        assert_ne!(
            cache_key("/v1/match?artist=Prince&title=Take+Me+%28With+U%29"),
            cache_key("/v1/match?artist=Prince&title=Take+Me")
        );
        let canonical = cache_key("/v1/match?artist=Bjork&title=Joga&duration=200&explicit=false");
        assert_eq!(
            canonical,
            cache_key("/v1/match?title=J%C3%B3ga+%282011+Remaster%29+%5BClean%5D&artist=BJ%C3%96RK+ft.+Guest&duration=0200")
        );
        for variant in [
            "artist=Bjork&title=Joga&duration=201&explicit=false",
            "artist=Bjork&title=Joga&duration=200",
            "artist=Bjork&title=Joga&duration=200&explicit=true",
            "artist=Bjork&title=Joga+%28Live%29&duration=200&explicit=false",
        ] {
            assert_ne!(canonical, cache_key(&format!("/v1/match?{variant}")));
        }
        for query in [
            "isrc=USSM19900543&isrc=USSM19900543",
            "isrc=USSM19900543&limit=0",
            "isrc=USSM19900543&upc=886443927087",
            "isrc=USSM19900543&duration=0",
            "isrc=USSM19900543&duration=1.5",
            "isrc=USSM19900543&explicit=maybe",
        ] {
            let url = Url::parse(&format!("https://example.test/v1/match?{query}")).unwrap();
            assert!(Route::Match.catalog_request(&url).is_err(), "{query}");
        }
    }

    #[test]
    fn job_routes_need_the_download_scope() {
        let cases = [
            ("/v1/jobs", "/v1/jobs", &["GET", "POST"][..]),
            ("/v1/jobs/abc", "/v1/jobs/:id", &["GET", "DELETE"][..]),
            ("/v1/jobs/abc/retry", "/v1/jobs/:id/retry", &["POST"][..]),
            (
                "/v1/jobs/abc/callback/redeliver",
                "/v1/jobs/:id/callback/redeliver",
                &["POST"][..],
            ),
            ("/v1/jobs/abc/files", "/v1/jobs/:id/files", &["GET"][..]),
            (
                "/v1/jobs/abc/files/01-01.flac",
                "/v1/jobs/:id/files/:name",
                &["GET", "HEAD"][..],
            ),
            ("/v1/jobs/abc/live", "/v1/jobs/:id/live", &["GET"][..]),
        ];
        for (path, name, methods) in cases {
            let route = Route::from_path(path);
            assert_eq!(route.name(), name);
            assert_eq!(route.access(), Access::Download, "{path}");
            assert_eq!(route.methods(), methods);
        }
        assert_eq!(
            Route::from_path("/v1/session/status").access(),
            Access::Owner
        );
        let tls = Route::from_path("/v1/ops/tls");
        assert_eq!((tls.name(), tls.access()), ("/v1/ops/tls", Access::Owner));
        assert_eq!(Route::from_path("/v1/albums/1").access(), Access::Catalog);
        let unknown = Route::from_path("/v1/jobs/a/files/b/c");
        assert_eq!(
            (unknown.name(), unknown.access()),
            ("unmatched", Access::Catalog)
        );
    }
}
