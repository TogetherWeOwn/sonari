//! Routes for the extra catalog views (artist page, label list, editorial discovery).

use catalog_core::catalog::{me::Me, meta::Meta, Resource};

use crate::routes::{Call, Query, SEARCH_TTL};
use crate::ApiError;

/// Views that embed editorial playlists re-check visibility every 10 minutes,
/// so a playlist turned private drops out of the shared cache quickly.
const PLAYLIST_VIEW_TTL: u32 = 600;

#[derive(Clone, Copy)]
pub enum Endpoint<'a> {
    SearchCount,
    ArtistPage(&'a str),
    SimilarArtists(&'a str),
    Labels,
    Discover,
    DiscoverFeatured,
    FeaturedTypes,
    FeaturedPlaylists,
    PlaylistTags,
    Me,
    MeFavorites,
    MeFavoriteIds,
    MePlaylists,
    MePurchases,
}

impl<'a> Endpoint<'a> {
    pub fn from_parts(parts: &[&'a str]) -> Option<Self> {
        Some(match parts {
            ["", "v1", "search", "count"] => Self::SearchCount,
            ["", "v1", "artists", id, "page"] => Self::ArtistPage(id),
            ["", "v1", "artists", id, "similar"] => Self::SimilarArtists(id),
            ["", "v1", "labels"] => Self::Labels,
            ["", "v1", "discover"] => Self::Discover,
            ["", "v1", "discover", "featured"] => Self::DiscoverFeatured,
            ["", "v1", "featured", "types"] => Self::FeaturedTypes,
            ["", "v1", "playlists", "featured"] => Self::FeaturedPlaylists,
            ["", "v1", "playlists", "tags"] => Self::PlaylistTags,
            ["", "v1", "me"] => Self::Me,
            ["", "v1", "me", "favorites"] => Self::MeFavorites,
            ["", "v1", "me", "favorites", "ids"] => Self::MeFavoriteIds,
            ["", "v1", "me", "playlists"] => Self::MePlaylists,
            ["", "v1", "me", "purchases"] => Self::MePurchases,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::SearchCount => "/v1/search/count",
            Self::ArtistPage(_) => "/v1/artists/:id/page",
            Self::SimilarArtists(_) => "/v1/artists/:id/similar",
            Self::Labels => "/v1/labels",
            Self::Discover => "/v1/discover",
            Self::DiscoverFeatured => "/v1/discover/featured",
            Self::FeaturedTypes => "/v1/featured/types",
            Self::FeaturedPlaylists => "/v1/playlists/featured",
            Self::PlaylistTags => "/v1/playlists/tags",
            Self::Me => "/v1/me",
            Self::MeFavorites => "/v1/me/favorites",
            Self::MeFavoriteIds => "/v1/me/favorites/ids",
            Self::MePlaylists => "/v1/me/playlists",
            Self::MePurchases => "/v1/me/purchases",
        }
    }

    /// The owner's account data: answered only for the owner key and never cached.
    pub fn owner_only(self) -> bool {
        matches!(
            self,
            Self::Me
                | Self::MeFavorites
                | Self::MeFavoriteIds
                | Self::MePlaylists
                | Self::MePurchases
        )
    }

    pub fn call(self, query: &Query) -> Result<Call, ApiError> {
        let call = |path, view, ttl| Call::new(path, Resource::Meta(view), ttl);
        Ok(match self {
            Self::SearchCount => {
                let mut count = call("catalog/count", Meta::Count, SEARCH_TTL);
                count.arg("query", search_term(query)?);
                count
            }
            Self::ArtistPage(id) => {
                let mut page = call("artist/page", Meta::ArtistPage, 86400);
                page.id("artist_id", id)?;
                page
            }
            Self::SimilarArtists(id) => {
                let mut similar = call("artist/getSimilarArtists", Meta::SimilarArtists, 86400);
                similar.id("artist_id", id)?;
                similar.page(query)?;
                similar
            }
            Self::Labels => {
                let mut labels = call("label/list", Meta::Labels, 86400);
                labels.page(query)?;
                labels
            }
            Self::Discover => call("discover/index", Meta::Discover, PLAYLIST_VIEW_TTL),
            Self::DiscoverFeatured => {
                let mut featured = call(
                    "catalog/getFeatured",
                    Meta::CatalogFeatured,
                    PLAYLIST_VIEW_TTL,
                );
                if let Some(kind) = query.get("type") {
                    let kind = kind.to_ascii_lowercase();
                    if !matches!(kind.as_str(), "albums" | "artists" | "playlists") {
                        return Err(ApiError::bad("invalid_featured_type"));
                    }
                    featured.arg("type", kind);
                }
                featured.page(query)?;
                featured
            }
            Self::FeaturedTypes => call("catalog/getFeaturedTypes", Meta::FeaturedTypes, 21600),
            Self::FeaturedPlaylists => {
                let mut featured = call(
                    "playlist/getFeatured",
                    Meta::FeaturedPlaylists,
                    PLAYLIST_VIEW_TTL,
                );
                let kind = query
                    .get("type")
                    .unwrap_or("editor-picks")
                    .to_ascii_lowercase();
                if !matches!(kind.as_str(), "editor-picks" | "last-created") {
                    return Err(ApiError::bad("invalid_featured_type"));
                }
                featured.arg("type", kind);
                featured.page(query)?;
                featured
            }
            Self::PlaylistTags => call("playlist/getTags", Meta::PlaylistTags, 21600),
            Self::Me => Call::new("user/get", Resource::Me(Me::Profile), 0),
            Self::MeFavoriteIds => Call::new(
                "favorite/getUserFavoriteIds",
                Resource::Me(Me::FavoriteIds),
                0,
            ),
            Self::MeFavorites | Self::MePlaylists | Self::MePurchases => {
                let (path, view, kinds): (_, _, &[&str]) = match self {
                    Self::MeFavorites => (
                        "favorite/getUserFavorites",
                        Me::Favorites,
                        &["albums", "tracks", "artists"],
                    ),
                    Self::MePurchases => (
                        "purchase/getUserPurchases",
                        Me::Purchases,
                        &["albums", "tracks"],
                    ),
                    _ => ("playlist/getUserPlaylists", Me::Playlists, &[]),
                };
                let mut library = Call::new(path, Resource::Me(view), 0);
                if let Some(kind) = query.get("type") {
                    if !kinds.contains(&kind) {
                        return Err(ApiError::bad("invalid_library_type"));
                    }
                    library.arg("type", kind);
                }
                library.page(query)?;
                library
            }
        })
    }
}

pub fn search_term(query: &Query) -> Result<&str, ApiError> {
    let term = query.get("q").unwrap_or_default().trim();
    if term.is_empty() || term.len() > 256 {
        return Err(ApiError::bad("invalid_search_query"));
    }
    Ok(term)
}

/// ISO 3901: country (2 letters), registrant (3 alphanumerics), year + designation (7 digits).
pub fn isrc(term: &str) -> Option<String> {
    let code: String = term
        .chars()
        .filter(|character| *character != '-')
        .collect::<String>()
        .to_ascii_uppercase();
    let bytes = code.as_bytes();
    (bytes.len() == 12
        && bytes[..2].iter().all(u8::is_ascii_uppercase)
        && bytes[2..5].iter().all(u8::is_ascii_alphanumeric)
        && bytes[5..].iter().all(u8::is_ascii_digit))
    .then_some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isrc_accepts_hyphens_and_rejects_other_input() {
        assert_eq!(isrc("us-sm1-99-00543").as_deref(), Some("USSM19900543"));
        assert_eq!(isrc("USSM19900543").as_deref(), Some("USSM19900543"));
        assert_eq!(isrc("USSM1990054"), None);
        assert_eq!(isrc("1SSM19900543"), None);
        assert_eq!(isrc("miles davis"), None);
    }

    #[test]
    fn extra_paths_route_before_entity_ids() {
        assert!(matches!(
            Endpoint::from_parts(&["", "v1", "playlists", "featured"]),
            Some(Endpoint::FeaturedPlaylists)
        ));
        assert!(matches!(
            Endpoint::from_parts(&["", "v1", "artists", "36819", "page"]),
            Some(Endpoint::ArtistPage("36819"))
        ));
        assert!(Endpoint::from_parts(&["", "v1", "playlists", "123"]).is_none());
        let me = Endpoint::from_parts(&["", "v1", "me", "favorites", "ids"]).unwrap();
        assert!(me.owner_only());
        assert!(!Endpoint::Discover.owner_only());
    }
}
