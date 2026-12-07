pub mod matching;
pub mod me;
pub mod meta;
pub mod tags;
pub mod upstream;

use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};

use self::upstream::{
    Album, Artist, Credits, Dates, Featured, Genre, Genres, Image, Label, Named, Page, Playlist,
    PlaylistImage, Quality, Track,
};
use crate::resolve::Kind;

static TIME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{1,2}:\d{2}$").expect("constant regex is valid"));

fn is_time(token: &str) -> bool {
    let Some((minutes, seconds)) = token.split_once(':') else {
        return false;
    };
    if token.is_ascii() {
        return (1..=2).contains(&minutes.len())
            && seconds.len() == 2
            && minutes
                .bytes()
                .chain(seconds.bytes())
                .all(|byte| byte.is_ascii_digit());
    }
    // Keep Unicode decimal digits without compiling a regex on ordinary catalog requests.
    TIME.is_match(token)
}

#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct Performer {
    pub name: String,
    pub roles: Vec<String>,
}

pub fn performers(input: &str) -> Vec<Performer> {
    let mut credits: Vec<Performer> = Vec::new();
    for entry in input.split(" - ") {
        let mut tokens = entry
            .split(',')
            .map(str::trim)
            .filter(|token| !token.is_empty() && !is_time(token));
        let Some(name) = tokens.next() else {
            continue;
        };
        let index = credits
            .iter()
            .position(|credit| credit.name.eq_ignore_ascii_case(name))
            .unwrap_or_else(|| {
                credits.push(Performer {
                    name: name.into(),
                    roles: Vec::new(),
                });
                credits.len() - 1
            });
        let roles = &mut credits[index].roles;
        for token in tokens {
            if !roles.iter().any(|role| role.eq_ignore_ascii_case(token)) {
                roles.push(token.into());
            }
        }
    }
    credits
}

#[derive(Serialize)]
struct ArtistName<'a> {
    id: Option<String>,
    name: &'a str,
    role: &'static str,
}

fn artists<'a>(credits: &'a Credits, performers: &'a [Performer]) -> Vec<ArtistName<'a>> {
    let mut artists: Vec<ArtistName<'a>> = Vec::new();
    let mut add = |artist: &'a Named, role| {
        let Some(name) = artist.name.as_deref().filter(|name| !name.is_empty()) else {
            return;
        };
        let id = artist.id.as_ref().map(ToString::to_string);
        if let Some(existing) = artists
            .iter_mut()
            .find(|existing| match (&id, &existing.id) {
                (Some(id), Some(existing)) => id == existing,
                _ => existing.name.eq_ignore_ascii_case(name),
            })
        {
            existing.id = existing.id.take().or(id);
            if role == "main" {
                existing.role = role;
            }
        } else {
            artists.push(ArtistName { id, name, role });
        }
    };
    if let Some(main) = credits.performer.as_ref().or(credits.artist.as_ref()) {
        add(main, "main");
    }
    for credit in credits.artists.as_deref().unwrap_or_default() {
        let mut roles = credit.listed_roles().peekable();
        let role = if credit.is_featured == Some(true) {
            Some("featured")
        } else if roles.peek().is_none() {
            Some("main")
        } else {
            artist_role(roles)
        };
        if let Some(role) = role {
            add(&credit.artist, role);
        }
    }
    for credit in performers {
        let Some(role) = artist_role(credit.roles.iter().map(String::as_str)) else {
            continue;
        };
        if !artists
            .iter()
            .any(|existing| existing.name.eq_ignore_ascii_case(&credit.name))
        {
            artists.push(ArtistName {
                id: None,
                name: &credit.name,
                role,
            });
        }
    }
    artists
}

fn artist_role<'a>(roles: impl IntoIterator<Item = &'a str>) -> Option<&'static str> {
    let mut role = None;
    for raw in roles {
        match normalized_role(raw).as_str() {
            "featured" | "featuredartist" | "featuring" => return Some("featured"),
            "main" | "mainartist" => role = Some("main"),
            _ => {}
        }
    }
    role
}

fn normalized_role(role: &str) -> String {
    role.chars()
        .filter(|character| !character.is_whitespace() && !matches!(character, '-' | '_'))
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

fn is_composer(role: &str) -> bool {
    normalized_role(role) == "composer"
}

fn credited_composers(credits: &Credits) -> impl Iterator<Item = &Named> {
    credits.composer.iter().chain(
        credits
            .artists
            .iter()
            .flatten()
            .filter(|credit| credit.listed_roles().any(is_composer))
            .map(|credit| &credit.artist),
    )
}

fn performer_composers(performers: &[Performer]) -> impl Iterator<Item = &Performer> {
    performers
        .iter()
        .filter(|credit| credit.roles.iter().any(|role| is_composer(role)))
}

fn composer(credits: &Credits, performers: &[Performer]) -> Option<Value> {
    credited_composers(credits).next().map(named).or_else(|| {
        performer_composers(performers)
            .next()
            .map(|credit| json!({"id": null, "name": credit.name}))
    })
}

fn named(value: &Named) -> Value {
    json!({ "id": value.id.as_ref().map(ToString::to_string), "name": value.name })
}

fn cover(
    small: Option<&str>,
    thumbnail: Option<&str>,
    large: Option<&str>,
    max: Option<&str>,
) -> Value {
    let original = large
        .filter(|url| url.contains("_600"))
        .map(|url| url.replacen("_600", "_org", 1));
    json!({
        "small": small,
        "thumbnail": thumbnail,
        "large": large,
        "max": max.or(original.as_deref()),
    })
}

fn cover_image(image: &Image) -> Value {
    if let Some(square) = image.square.as_deref() {
        return cover(
            square.thumbnail.as_deref(),
            square.thumbnail.as_deref(),
            square.medium.as_deref(),
            square.full.as_deref(),
        );
    }
    if image.hash.is_some() {
        return cover(
            hashed(image, "small").as_deref(),
            hashed(image, "small").as_deref(),
            hashed(image, "large").as_deref(),
            None,
        );
    }
    let mut value = cover(
        image.small.as_deref(),
        image.thumbnail.as_deref(),
        image.large.as_deref(),
        image.max.as_deref().or(image.original.as_deref()),
    );
    if let Some(back) = image.back.as_deref().filter(|url| !url.is_empty()) {
        value["back"] = back.into();
    }
    value
}

/// Artist portraits on the artist page come as `{hash, format}` instead of URLs.
fn hashed(image: &Image, size: &str) -> Option<String> {
    let hash = image.hash.as_deref()?;
    let format = image.format.as_deref().unwrap_or("jpg");
    let safe = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric());
    (safe(hash) && safe(format))
        .then(|| format!("https://static.qobuz.com/images/artists/covers/{size}/{hash}.{format}"))
}

fn artist_images(image: &Image) -> Value {
    let url = |direct: &Option<String>, size| direct.clone().or_else(|| hashed(image, size));
    json!({
        "small": url(&image.small, "small"),
        "medium": url(&image.medium, "medium"),
        "large": url(&image.large, "large"),
        "extralarge": image.extralarge,
        "mega": image.mega,
    })
}

fn playlist_cover(playlist: &Playlist) -> Option<Value> {
    let first = playlist.images.as_deref()?.first()?;
    match first {
        PlaylistImage::Sizes(image) => Some(cover_image(image)),
        PlaylistImage::Url(url) => Some(playlist_cover_urls(playlist, Some(url))),
    }
}

fn first_url(urls: &Option<Vec<String>>) -> Option<&str> {
    urls.as_deref()?.first().map(String::as_str)
}

fn playlist_cover_urls(playlist: &Playlist, fallback: Option<&str>) -> Value {
    cover(
        first_url(&playlist.images150),
        first_url(&playlist.images300),
        first_url(&playlist.images600).or(fallback),
        None,
    )
}

fn quality(
    direct: &Quality,
    rights: Option<&Quality>,
    audio: Option<&Quality>,
    album: Option<&Quality>,
) -> Value {
    let sources = [Some(direct), rights, audio, album];
    json!({
        "max_bit_depth": sources.iter().flatten().find_map(|value| value.maximum_bit_depth),
        "max_sample_rate_khz": sources.iter().flatten().find_map(|value| value.maximum_sampling_rate),
        "hires": sources.iter().flatten().find_map(|value| value.hires),
        "hires_streamable": sources.iter().flatten().find_map(|value| value.hires_streamable),
    })
}

fn release_dates(dates: &Dates, fallback: Option<&Dates>) -> Value {
    let store = |dates: &Dates| {
        dates
            .release_date_download
            .clone()
            .or_else(|| dates.release_date_stream.clone())
            .or_else(|| dates.release_date.clone())
    };
    let original = |dates: &Dates| {
        dates
            .release_date_original
            .clone()
            .or_else(|| dates.dates.as_ref()?.original.clone())
    };
    let store = |dates: &Dates| {
        store(dates).or_else(|| {
            let short = dates.dates.as_ref()?;
            short.download.clone().or_else(|| short.stream.clone())
        })
    };
    json!({
        "original": original(dates).or_else(|| fallback.and_then(original)),
        "store": store(dates).or_else(|| fallback.and_then(store)),
    })
}

pub fn page<T>(page: &Page<T>, normalize: impl Fn(&T) -> Value) -> Value {
    filter_page(page, |item| Some(normalize(item)))
}

fn filter_page<T>(page: &Page<T>, normalize: impl Fn(&T) -> Option<Value>) -> Value {
    let items: Vec<_> = page.items.iter().flatten().filter_map(normalize).collect();
    json!({ "items": items, "total": page.total, "offset": page.offset, "limit": page.limit })
}

pub fn album(album: &Album) -> Value {
    let credits = performers(album.credits.performers.as_deref().unwrap_or_default());
    let tracks = album
        .tracks
        .as_ref()
        .map(|tracks| page(tracks, |track| track_with_album(track, Some(album))));
    let goodies: Vec<_> = album
        .goodies
        .iter()
        .flatten()
        .filter_map(|goodie| {
            let url = goodie.url.as_deref().filter(|url| !url.is_empty())?;
            Some(json!({ "name": goodie.name, "url": url }))
        })
        .collect();
    json!({
        "id": album.id.to_string(),
        "title": album.title,
        "version": album.version,
        "artists": artists(&album.credits, &credits),
        "composer": composer(&album.credits, &credits),
        "performers": credits,
        "upc": album.upc.as_ref().map(ToString::to_string),
        "label": album.label.as_ref().map(named),
        "copyright": album.copyright,
        "genre": album.genre.as_ref().map(named),
        "release_dates": release_dates(&album.dates, None),
        "duration": album.duration,
        "explicit": album.parental_warning,
        "quality": quality(&album.quality, album.rights.as_ref(), album.audio_info.as_ref(), None),
        "cover": album.image.as_ref().map(cover_image),
        "goodies": goodies,
        "awards": album.awards.iter().flatten().map(|award| json!({"name": award.name, "awarded_at": award_date(award.awarded_at.as_ref())})).collect::<Vec<_>>(),
        "tracks_count": album.tracks_count,
        "discs_count": album.media_count,
        "tracks": tracks,
    })
}

/// Award dates arrive as `YYYY-MM-DD` or as a Unix timestamp; always answer `YYYY-MM-DD`.
fn award_date(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(date) => Some(date.clone()),
        Value::Number(seconds) => {
            // Upstream stamps awards at midnight store time (Paris, UTC+1/+2), i.e. 22:00 or
            // 23:00 UTC the day before; shift two hours so the date matches the string form.
            // Civil-from-days (Howard Hinnant), valid for the proleptic Gregorian calendar.
            let days = (seconds.as_i64()? + 7_200).div_euclid(86_400) + 719_468;
            let era = days.div_euclid(146_097);
            let day_of_era = days.rem_euclid(146_097);
            let year_of_era =
                (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
            let day_of_year =
                day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
            let month_index = (5 * day_of_year + 2) / 153;
            let day = day_of_year - (153 * month_index + 2) / 5 + 1;
            let month = if month_index < 10 {
                month_index + 3
            } else {
                month_index - 9
            };
            let year = year_of_era + era * 400 + i64::from(month <= 2);
            Some(format!("{year:04}-{month:02}-{day:02}"))
        }
        _ => None,
    }
}

pub fn track(track: &Track) -> Value {
    track_with_album(track, None)
}

fn track_with_album(track: &Track, parent: Option<&Album>) -> Value {
    let album = track.album.as_deref().or(parent);
    let credits = performers(track.credits.performers.as_deref().unwrap_or_default());
    let mut track_artists = artists(&track.credits, &credits);
    if track_artists.is_empty() {
        if let Some(album) = album {
            track_artists = artists(&album.credits, &[]);
        }
    }
    json!({
        "id": track.id.to_string(),
        "title": track.title,
        "version": track.version,
        "artists": track_artists,
        "composer": composer(&track.credits, &credits),
        "performers": credits,
        "isrc": track.isrc,
        "work": track.work,
        "upc": album.and_then(|album| album.upc.as_ref()).map(ToString::to_string),
        "album": album.map(|album| json!({ "id": album.id.to_string(), "title": album.title })),
        "label": track.label.as_ref().or_else(|| album.and_then(|album| album.label.as_ref())).map(named),
        "copyright": track.copyright.as_ref().or_else(|| album.and_then(|album| album.copyright.as_ref())),
        "genre": track.genre.as_ref().or_else(|| album.and_then(|album| album.genre.as_ref())).map(named),
        "track_number": track.track_number.or_else(|| track.physical_support.as_ref()?.track_number),
        "disc_number": track.media_number.or_else(|| track.physical_support.as_ref()?.media_number),
        "release_dates": release_dates(&track.dates, album.map(|album| &album.dates)),
        "duration": track.duration,
        "explicit": track.parental_warning,
        "quality": quality(&track.quality, track.rights.as_ref(), track.audio_info.as_ref(), album.map(|album| &album.quality)),
        "cover": track.image.as_ref().or_else(|| album.and_then(|album| album.image.as_ref())).map(cover_image),
        "replaygain": replaygain(track),
    })
}

/// `(track gain, track peak)`, preferring `audio_info` over the quality block.
fn replaygain_values(track: &Track) -> (Option<f64>, Option<f64>) {
    let sources = [track.audio_info.as_ref(), Some(&track.quality)];
    (
        sources
            .iter()
            .flatten()
            .find_map(|value| value.replaygain_track_gain),
        sources
            .iter()
            .flatten()
            .find_map(|value| value.replaygain_track_peak),
    )
}

fn replaygain(track: &Track) -> Value {
    let (track_gain, track_peak) = replaygain_values(track);
    json!({ "track_gain": track_gain, "track_peak": track_peak })
}

pub fn artist(artist: &Artist) -> Value {
    let image = artist.image.as_ref().or(artist.images.as_ref());
    json!({
        "id": artist.id.to_string(),
        "name": artist.name,
        "cover": image.map(|image| cover_image(image.portrait.as_deref().unwrap_or(image))),
        "images": image.map(|image| artist_images(image.portrait.as_deref().unwrap_or(image))),
        "biography": artist.biography.as_ref().map(|bio| json!({
            "summary": bio.summary,
            "content": bio.content,
            "source": bio.source,
            "language": bio.language,
        })),
        "similar_artist_ids": artist.similar_artist_ids.as_ref().map(|ids| ids.iter().map(ToString::to_string).collect::<Vec<_>>()),
        "albums_count": artist.albums_count,
        "albums": artist.albums.as_ref().map(|albums| page(albums, album)),
    })
}

pub fn playlist(playlist: &Playlist) -> Value {
    let cover = playlist
        .image
        .as_ref()
        .map(cover_image)
        .or_else(|| playlist_cover(playlist))
        .or_else(|| {
            (playlist.images150.is_some()
                || playlist.images300.is_some()
                || playlist.images600.is_some())
            .then(|| playlist_cover_urls(playlist, None))
        });
    json!({
        "id": playlist.id.to_string(),
        "title": playlist.name,
        "is_public": public(playlist),
        "owner": playlist.owner.as_ref().map(named),
        "description": playlist.description,
        "cover": cover,
        "duration": playlist.duration,
        "tracks_count": playlist.tracks_count,
        "tracks": playlist.tracks.as_ref().map(|tracks| page(tracks, track)),
    })
}

/// Visibility from both upstream flags: any `false` wins, so conflicting flags read as private.
fn public(playlist: &Playlist) -> Option<bool> {
    let rights = playlist.rights.as_ref().and_then(|rights| rights.public);
    match (playlist.is_public, rights) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), _) | (_, Some(true)) => Some(true),
        (None, None) => None,
    }
}

pub fn label(label: &Label) -> Value {
    json!({
        "id": label.id.to_string(),
        "name": label.name,
        "description": label.description,
        "cover": label.image.as_ref().map(cover_image),
        "albums_count": label.albums_count,
        "albums": label.albums.as_ref().map(|albums| page(albums, album)),
    })
}

pub fn genre(genre: &Genre) -> Value {
    json!({
        "id": genre.id.to_string(),
        "name": genre.name,
        "parent_id": genre.parent_id.as_ref().map(ToString::to_string),
        "cover": genre.image.as_ref().map(cover_image),
        "color": genre.color,
    })
}

#[derive(Clone, Copy)]
pub enum Resource {
    Search(Kind),
    Entity(Kind),
    ArtistReleases,
    Genres,
    Featured,
    Meta(meta::Meta),
    Match(matching::Match),
    Me(me::Me),
}

impl Resource {
    pub fn normalize(self, body: &str) -> serde_json::Result<Option<Value>> {
        fn from<T: serde::de::DeserializeOwned>(
            body: &str,
            normalize: impl FnOnce(T) -> Option<Value>,
        ) -> serde_json::Result<Option<Value>> {
            serde_json::from_str(body).map(normalize)
        }
        match self {
            Self::Search(Kind::Album) => from(body, |search: upstream::AlbumSearch| {
                search.albums.as_ref().map(|results| page(results, album))
            }),
            Self::Search(Kind::Track) => from(body, |search: upstream::TrackSearch| {
                search.tracks.as_ref().map(|results| page(results, track))
            }),
            Self::Search(Kind::Artist) => from(body, |search: upstream::ArtistSearch| {
                search.artists.as_ref().map(|results| page(results, artist))
            }),
            Self::Search(Kind::Playlist) => from(body, |search: upstream::PlaylistSearch| {
                search.playlists.as_ref().map(|results| {
                    let mut page = filter_page(results, |entry| {
                        (public(entry) == Some(true)).then(|| playlist(entry))
                    });
                    // Upstream counts before private entries are dropped, so its
                    // total could reveal that a hidden match exists.
                    page["total"] = Value::Null;
                    page
                })
            }),
            Self::Search(Kind::Label | Kind::Genre) => Ok(None),
            Self::Entity(Kind::Album) => from(body, |value| Some(album(&value))),
            Self::Entity(Kind::Track) => from(body, |value| Some(track(&value))),
            Self::Entity(Kind::Artist) => from(body, |value| Some(artist(&value))),
            Self::Entity(Kind::Playlist) => from(body, |value| Some(playlist(&value))),
            Self::Entity(Kind::Label) => from(body, |value| Some(label(&value))),
            Self::Entity(Kind::Genre) => from(body, |value| Some(genre(&value))),
            Self::ArtistReleases => from(body, |value: upstream::ArtistReleases| {
                value
                    .releases
                    .or(value.albums)
                    .or_else(|| value.page.items.is_some().then_some(value.page))
                    .map(|albums| page(&albums, album))
            }),
            Self::Genres => from(body, |value: Genres| Some(page(&value.genres, genre))),
            Self::Featured => from(body, |value: Featured| Some(page(&value.albums, album))),
            Self::Meta(view) => view.normalize(body),
            Self::Match(view) => view.normalize(body),
            Self::Me(view) => view.normalize(body),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn album_and_tracks_normalize_credits_and_keep_identifiers() {
        let input = r#"{
            "id": "test1", "title": "Synthetic release", "version": "Live",
            "artist": {"id": 5, "name": "Performer"},
            "artists": [
                {"id": 5, "name": "Performer", "roles": ["main-artist"]},
                {"id": 6, "name": "Guest", "roles": ["featured-artist", "lyricist"]},
                {"id": 7, "name": "Writer", "roles": ["composer"]}
            ],
            "performers": "0:21, Performer, 2:30, ١٢:٣٤, Piano - Performer, piano, Writer - Guest, FeaturedArtist",
            "upc": "0035100000000", "maximum_bit_depth": 24, "maximum_sampling_rate": 96,
            "release_date_original": "2021-01-01", "release_date_download": "2022-01-01",
            "image": {"small": "https://images.example/example_50.jpg", "large": "https://images.example/example_600.jpg"},
            "goodies": [{"name": "Booklet", "url": "https://images.example/booklet.pdf"}],
            "parental_warning": false, "hires": true,
            "tracks": {"items": [{"id": 22, "title": "Synthetic track", "isrc": "XYABC0100001", "media_number": 2, "track_number": 1}]},
            "upstream_only": "private"
        }"#;
        let result = Resource::Entity(Kind::Album)
            .normalize(input)
            .unwrap()
            .unwrap();
        assert_eq!(result["upc"], "0035100000000");
        assert_eq!(result["artists"].as_array().unwrap().len(), 2);
        assert_eq!(result["artists"][0]["role"], "main");
        assert_eq!(result["composer"]["id"], "7");
        assert_eq!(
            result["artists"][1],
            json!({"id": "6", "name": "Guest", "role": "featured"})
        );
        assert_eq!(result["performers"][0]["roles"], json!(["Piano", "Writer"]));
        assert_eq!(
            result["cover"]["max"],
            "https://images.example/example_org.jpg"
        );
        assert_eq!(result["explicit"], false);
        assert!(result.get("upstream_only").is_none());
        let track = &result["tracks"]["items"][0];
        assert_eq!(track["id"], "22");
        assert_eq!(track["disc_number"], 2);
        assert_eq!(track["isrc"], "XYABC0100001");
        assert_eq!(track["quality"]["max_bit_depth"], 24);
        assert_eq!(track["release_dates"]["store"], "2022-01-01");
    }

    #[test]
    fn track_keeps_replaygain_work_and_back_cover() {
        let input = r#"{
            "id": 5, "title": "Synthetic track", "work": "Suite No. 1",
            "audio_info": {"replaygain_track_gain": -5.93, "replaygain_track_peak": 1},
            "album": {"id": "a1", "title": "Record", "image": {"large": "https://images.example/r_600.jpg", "back": "https://images.example/r_back.jpg"}}
        }"#;
        let result = Resource::Entity(Kind::Track)
            .normalize(input)
            .unwrap()
            .unwrap();
        assert_eq!(result["work"], "Suite No. 1");
        assert_eq!(
            result["replaygain"],
            json!({"track_gain": -5.93, "track_peak": 1.0})
        );
        assert_eq!(result["cover"]["back"], "https://images.example/r_back.jpg");
    }

    #[test]
    fn award_dates_accept_strings_and_timestamps() {
        assert_eq!(
            award_date(Some(&json!(1730156400))).as_deref(),
            Some("2024-10-29")
        );
        // 2024-07-01 00:00 CEST.
        assert_eq!(
            award_date(Some(&json!(1719784800))).as_deref(),
            Some("2024-07-01")
        );
        assert_eq!(award_date(Some(&json!(0))).as_deref(), Some("1970-01-01"));
        assert_eq!(
            award_date(Some(&json!("2026-12-01"))).as_deref(),
            Some("2026-12-01")
        );
        assert_eq!(award_date(Some(&json!(true))), None);
    }

    #[test]
    fn search_omits_explicitly_private_playlists() {
        let input = r#"{"playlists": {"items": [
            {"id": 41, "name": "Public", "is_public": true},
            {"id": 42, "name": "Private", "is_public": false},
            {"id": 43, "name": "Unknown"},
            {"id": 44, "name": "Conflicting", "is_public": true, "rights": {"public": false}}
        ], "total": 4}}"#;
        let result = Resource::Search(Kind::Playlist)
            .normalize(input)
            .unwrap()
            .unwrap();
        let items = result["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], "41");
        assert!(result["total"].is_null());
    }

    #[test]
    fn search_selects_the_requested_collection() {
        let result = Resource::Search(Kind::Artist)
            .normalize(r#"{"albums":{"items":[]},"artists":{"items":[{"id":42,"name":"Example"}],"total":1}}"#)
            .unwrap().unwrap();
        assert_eq!(result["total"], 1);
        assert_eq!(result["items"][0]["name"], "Example");
    }
}
