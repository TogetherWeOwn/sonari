use serde::Serialize;
use url::Url;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Album,
    Track,
    Artist,
    Playlist,
    Label,
    Genre,
}

impl Kind {
    pub fn from_path(name: &str) -> Option<Self> {
        match name {
            "album" | "albums" => Some(Self::Album),
            "track" | "tracks" => Some(Self::Track),
            "artist" | "artists" | "interpreter" | "interprete" | "interpr%C3%A8te" => {
                Some(Self::Artist)
            }
            "playlist" | "playlists" => Some(Self::Playlist),
            "label" | "labels" => Some(Self::Label),
            "genre" | "genres" => Some(Self::Genre),
            _ => None,
        }
    }
}

#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct CatalogRef {
    #[serde(rename = "type")]
    pub kind: Kind,
    pub id: String,
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub fn resolve_url(input: &str) -> Option<CatalogRef> {
    let url = Url::parse(input).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !matches!(
            url.host_str(),
            Some("qobuz.com" | "www.qobuz.com" | "play.qobuz.com" | "open.qobuz.com")
        )
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let parts: Vec<_> = url
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect();
    let parts = match parts.as_slice() {
        [locale, rest @ ..] if is_locale(locale) => rest,
        parts => parts,
    };
    let (kind, id) = match parts {
        [kind, id] | [kind, _, id] => (Kind::from_path(kind)?, *id),
        [kind, _, "download-streaming-albums", id] => (Kind::from_path(kind)?, *id),
        _ => return None,
    };
    if !valid_id(id) {
        return None;
    }
    Some(CatalogRef {
        kind,
        id: id.into(),
    })
}

fn is_locale(part: &str) -> bool {
    let mut pieces = part.split('-');
    let language = |piece: &str| piece.len() == 2 && piece.bytes().all(|b| b.is_ascii_alphabetic());
    pieces.next().is_some_and(language)
        && pieces.next().is_some_and(language)
        && pieces.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_store_and_player_links() {
        for (url, kind, id) in [
            (
                "https://www.qobuz.com/us-en/album/some-name/abc21?share=1",
                Kind::Album,
                "abc21",
            ),
            (
                "https://www.qobuz.com/fr-fr/interpreter/name/999",
                Kind::Artist,
                "999",
            ),
            ("https://play.qobuz.com/track/777", Kind::Track, "777"),
            (
                "https://open.qobuz.com/playlist/888/",
                Kind::Playlist,
                "888",
            ),
            (
                "https://www.qobuz.com/gb-en/label/name/download-streaming-albums/123",
                Kind::Label,
                "123",
            ),
        ] {
            assert_eq!(
                resolve_url(url),
                Some(CatalogRef {
                    kind,
                    id: id.into()
                })
            );
        }
    }

    #[test]
    fn rejects_urls_outside_catalog() {
        for url in [
            "https://play.qobuz.com.invalid/album/1",
            "https://play.qobuz.com@invalid.com/album/1",
            "https://name@play.qobuz.com/album/1",
            "https://play.qobuz.com:444/album/1",
            "https://open.qobuz.com/discover/1",
            "https://open.qobuz.com/album/a%2Fb",
        ] {
            assert_eq!(resolve_url(url), None, "{url}");
        }
    }
}
