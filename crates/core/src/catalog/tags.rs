use super::matching::release_code;
use super::upstream::{Album, Image, Track};
use super::{
    artists, cover_image, credited_composers, performer_composers, performers, replaygain_values,
};
use crate::tagger::Tags;

// A second album lookup supplies disc totals. Check its identity before either
// the tagger or the cover fetch can use anything from that reply.
fn verified_album<'a>(track: &Track, album: Option<&'a Album>) -> Option<&'a Album> {
    let full = album?;
    let Some(embedded) = track.album.as_deref() else {
        // Standalone tagging can be given the album directly.
        return Some(full);
    };
    let original = embedded.upc.as_ref().map(ToString::to_string);
    let extra = full.upc.as_ref().map(ToString::to_string);
    let same_release = match (
        release_code(original.as_deref()),
        release_code(extra.as_deref()),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => embedded.id.to_string() == full.id.to_string(),
    };
    same_release.then_some(full)
}

fn album_upc(album: &Album) -> Option<String> {
    let code = album.upc.as_ref()?.to_string();
    release_code(Some(&code))?;
    Some(code)
}

pub fn track_tags(track: &Track, album: Option<&Album>) -> Tags {
    let album = verified_album(track, album).or(track.album.as_deref());
    let credits = performers(track.credits.performers.as_deref().unwrap_or_default());
    let names = |list: Vec<super::ArtistName<'_>>| -> Vec<String> {
        list.into_iter()
            .map(|artist| artist.name.to_owned())
            .collect()
    };
    let album_artists = album
        .map(|album| {
            let list = artists(&album.credits, &[]);
            let main: Vec<_> = list
                .iter()
                .filter(|artist| artist.role == "main")
                .map(|artist| artist.name.to_owned())
                .collect();
            if main.is_empty() {
                names(list)
            } else {
                main
            }
        })
        .unwrap_or_default();
    let mut track_artists = names(artists(&track.credits, &credits));
    if track_artists.is_empty() {
        track_artists = album_artists.clone();
    }
    let mut composers: Vec<String> = Vec::new();
    for name in credited_composers(&track.credits)
        .filter_map(|credit| credit.name.as_deref())
        .chain(performer_composers(&credits).map(|credit| credit.name.as_str()))
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        if !composers
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(name))
        {
            composers.push(name.to_owned());
        }
    }
    let dates = |pick: fn(&super::upstream::Dates) -> Option<&String>| {
        pick(&track.dates)
            .or_else(|| album.and_then(|album| pick(&album.dates)))
            .cloned()
    };
    let (replaygain_track_gain, replaygain_track_peak) = replaygain_values(track);
    let disc = disc_number(track).and_then(|value| u32::try_from(value).ok());
    let disc_total = album
        .and_then(|album| album.media_count)
        .and_then(|value| u32::try_from(value).ok());
    Tags {
        title: Some(with_version(&track.title, track.version.as_deref())),
        artists: track_artists,
        album: album.map(|album| with_version(&album.title, album.version.as_deref())),
        album_artists,
        composers,
        isrc: track.isrc.clone(),
        // Preserve the selected barcode, including leading zeros lost in a numeric alias.
        upc: track
            .album
            .as_deref()
            .and_then(album_upc)
            .or_else(|| album.and_then(album_upc)),
        label: track
            .label
            .as_ref()
            .or_else(|| album.and_then(|album| album.label.as_ref()))
            .and_then(|label| label.name.clone()),
        copyright: track
            .copyright
            .clone()
            .or_else(|| album.and_then(|album| album.copyright.clone())),
        genre: track
            .genre
            .as_ref()
            .or_else(|| album.and_then(|album| album.genre.as_ref()))
            .and_then(|genre| genre.name.clone()),
        track_number: track
            .track_number
            .or_else(|| track.physical_support.as_ref()?.track_number)
            .and_then(|value| u32::try_from(value).ok()),
        track_total: album.and_then(|album| track_total(album, disc, disc_total)),
        disc_number: disc,
        disc_total,
        date: dates(|dates| dates.release_date_original.as_ref())
            .or_else(|| dates(|dates| dates.release_date_download.as_ref()))
            .or_else(|| dates(|dates| dates.release_date_stream.as_ref())),
        work: track
            .work
            .as_deref()
            .map(str::trim)
            .filter(|work| !work.is_empty())
            .map(str::to_owned),
        replaygain_track_gain,
        replaygain_track_peak,
        cover: None,
    }
}

pub fn cover_urls(track: &Track, album: Option<&Album>) -> Vec<String> {
    let image: Option<&Image> = track
        .image
        .as_ref()
        .or_else(|| verified_album(track, album)?.image.as_ref())
        .or_else(|| track.album.as_ref().and_then(|album| album.image.as_ref()));
    let Some(image) = image else {
        return Vec::new();
    };
    let cover = cover_image(image);
    let mut urls: Vec<String> = Vec::new();
    for size in ["max", "large"] {
        if let Some(url) = cover[size].as_str() {
            if !urls.iter().any(|existing| existing == url) {
                urls.push(url.to_owned());
            }
        }
    }
    urls
}

fn disc_number(track: &Track) -> Option<u64> {
    track
        .media_number
        .or_else(|| track.physical_support.as_ref()?.media_number)
}

fn with_version(title: &str, version: Option<&str>) -> String {
    shown_title(title, version).0
}

/// The title a tag shows, and the version it leaves out because the title already names it.
pub(crate) fn shown_title<'a>(title: &str, version: Option<&'a str>) -> (String, Option<&'a str>) {
    match version.map(str::trim).filter(|version| !version.is_empty()) {
        Some(version) if !title.to_lowercase().contains(&version.to_lowercase()) => {
            (format!("{title} ({version})"), None)
        }
        hidden => (title.to_owned(), hidden),
    }
}

fn track_total(album: &Album, disc: Option<u32>, discs: Option<u32>) -> Option<u32> {
    let listed = album.tracks.as_ref().and_then(|page| page.items.as_ref());
    let complete = listed.is_some_and(|items| {
        album
            .tracks_count
            .is_none_or(|count| items.len() as u64 >= count)
    });
    if let (Some(items), true) = (listed, complete) {
        let on_disc = items
            .iter()
            .filter(|item| disc_number(item).unwrap_or(1) == u64::from(disc.unwrap_or(1)))
            .count();
        return u32::try_from(on_disc).ok().filter(|&count| count > 0);
    }
    if discs.unwrap_or(1) <= 1 {
        album
            .tracks_count
            .and_then(|count| u32::try_from(count).ok())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(body: &str) -> Track {
        serde_json::from_str(body).unwrap()
    }

    #[test]
    fn maps_store_metadata_to_tags() {
        let track = track(
            r#"{
            "id": 22, "title": "Synthetic track", "version": "Remastered", "isrc": "XYABC0100001",
            "track_number": 4, "media_number": 2,
            "performer": {"id": 5, "name": "Performer"},
            "composer": {"id": 7, "name": "Writer"},
            "performers": "Performer, MainArtist - Guest, FeaturedArtist - Writer, Composer",
            "copyright": "2021 Track rights",
            "release_date_original": "2021-01-01",
            "work": " Suite No. 1 ",
            "audio_info": {"replaygain_track_gain": -5.93, "replaygain_track_peak": 0.987654},
            "album": {
                "id": "a1", "title": "Synthetic release", "upc": "0035100000000",
                "artist": {"id": 5, "name": "Performer"},
                "label": {"id": 9, "name": "Example Label"},
                "genre": {"id": 3, "name": "Jazz"},
                "copyright": "2021 Album rights",
                "tracks_count": 12, "media_count": 2,
                "image": {"large": "https://images.example/x_600.jpg"}
            }
        }"#,
        );
        let tags = track_tags(&track, None);
        assert_eq!(tags.title.as_deref(), Some("Synthetic track (Remastered)"));
        assert_eq!(tags.artists, ["Performer", "Guest"]);
        assert_eq!(tags.album.as_deref(), Some("Synthetic release"));
        assert_eq!(tags.album_artists, ["Performer"]);
        assert_eq!(tags.composers, ["Writer"]);
        assert_eq!(tags.isrc.as_deref(), Some("XYABC0100001"));
        assert_eq!(tags.upc.as_deref(), Some("0035100000000"));
        assert_eq!(tags.label.as_deref(), Some("Example Label"));
        assert_eq!(tags.copyright.as_deref(), Some("2021 Track rights"));
        assert_eq!(tags.genre.as_deref(), Some("Jazz"));
        assert_eq!((tags.track_number, tags.disc_number), (Some(4), Some(2)));
        assert_eq!(tags.disc_total, Some(2));
        assert_eq!(
            tags.track_total, None,
            "album total is not a per-disc total"
        );
        assert_eq!(tags.date.as_deref(), Some("2021-01-01"));
        assert_eq!(tags.work.as_deref(), Some("Suite No. 1"));
        assert_eq!(tags.replaygain_track_gain, Some(-5.93));
        assert_eq!(tags.replaygain_track_peak, Some(0.987654));
        assert_eq!(
            cover_urls(&track, None),
            [
                "https://images.example/x_org.jpg",
                "https://images.example/x_600.jpg"
            ]
        );
    }

    #[test]
    fn supplemental_album_must_match_before_it_supplies_tags_or_artwork() {
        use serde_json::json;

        let track = track(
            r#"{
            "id": 2, "title": "B", "media_number": 2, "track_number": 1,
            "album": {"id": "a", "title": "Original", "upc": "0000007100024", "media_count": 2,
                      "image": {"large": "https://images.example/original.jpg"}}
        }"#,
        );
        let original = track_tags(&track, None);
        let artwork = cover_urls(&track, None);
        assert_eq!(original.album.as_deref(), Some("Original"));
        assert_eq!(original.track_total, None);
        assert_eq!(artwork, ["https://images.example/original.jpg"]);
        for (id, upc, verified) in [
            ("other", json!(null), false),
            ("a", json!("0000007100031"), false),
            ("a", json!(" 0000007100031 "), false),
            ("other", json!("0000007100031"), false),
            ("other", json!("0000"), false),
            ("a", json!(null), true),
            ("a", json!("0000"), true),
            ("a", json!(0), true),
            ("a", json!(""), true),
            ("a", json!("   "), true),
            ("a", json!("bogus"), true),
            ("alias", json!(" 7100024 "), true),
        ] {
            let album: Album = serde_json::from_value(json!({
                "id": id, "title": "Full album", "upc": upc, "media_count": 2,
                "tracks": {"items": [{"id": 2, "title": "B", "media_number": 2}]},
                "image": {"large": "https://images.example/full.jpg"}
            }))
            .unwrap();
            let tags = track_tags(&track, Some(&album));
            let covers = cover_urls(&track, Some(&album));
            assert_eq!(tags.upc.as_deref(), Some("0000007100024"), "{id} {upc}");
            if verified {
                assert_eq!(tags.album.as_deref(), Some("Full album"));
                assert_eq!(tags.track_total, Some(1));
                assert_eq!(covers, ["https://images.example/full.jpg"]);
            } else {
                assert_eq!(tags, original, "{id} {upc:?}");
                assert_eq!(covers, artwork, "{id} {upc:?}");
            }
        }
    }

    #[test]
    fn counts_tracks_per_disc_from_a_full_album() {
        let track = track(r#"{"id": 2, "title": "B", "media_number": 2, "track_number": 1}"#);
        let album: Album = serde_json::from_str(
            r#"{"id": "a", "title": "Album (Deluxe)", "version": "Deluxe", "tracks_count": 3, "media_count": 2,
                "tracks": {"items": [
                    {"id": 1, "title": "A", "media_number": 1},
                    {"id": 2, "title": "B", "media_number": 2},
                    {"id": 3, "title": "C", "media_number": 2}
                ]}}"#,
        )
        .unwrap();
        let tags = track_tags(&track, Some(&album));
        assert_eq!(tags.track_total, Some(2));

        let physical: Track = serde_json::from_str(
            r#"{"id": 3, "title": "C", "physical_support": {"media_number": 2, "track_number": 2}}"#,
        )
        .unwrap();
        let tags = track_tags(&physical, Some(&album));
        assert_eq!((tags.track_number, tags.disc_number), (Some(2), Some(2)));
        assert_eq!(tags.track_total, Some(2));
        assert_eq!(tags.album.as_deref(), Some("Album (Deluxe)"));

        let single: Album = serde_json::from_str(
            r#"{"id": "s", "title": "S", "tracks_count": 9, "media_count": 1}"#,
        )
        .unwrap();
        assert_eq!(track_tags(&track, Some(&single)).track_total, Some(9));
    }
}
