#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    unsafe_code,
    reason = "a counting global allocator needs unsafe, the opt-in timing table prints, and test helpers may panic"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;

use catalog_core::catalog::meta::Meta;
use catalog_core::catalog::Resource;
use catalog_core::resolve::Kind;
use serde_json::{json, Value};

struct Counting;

thread_local! {
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocations<T>(run: impl FnOnce() -> T) -> (T, u64) {
    let before = ALLOCATIONS.with(Cell::get);
    let value = run();
    (value, ALLOCATIONS.with(Cell::get) - before)
}

fn credits(index: usize) -> Value {
    json!({
        "artist": {"id": index, "name": {"display": format!("Performer {index}")}},
        "artists": [
            {"id": index, "name": format!("Performer {index}"), "roles": ["main-artist"]},
            {"id": index + 1, "name": format!("Guest {index}"), "roles": ["featured-artist"]}
        ],
        "composer": {"id": index + 2, "name": format!("Writer {index}")},
        "performers": format!("Performer {index}, MainArtist - Writer {index}, Composer"),
        "maximum_bit_depth": 24, "maximum_sampling_rate": 96.0,
        "hires": true, "hires_streamable": true,
        "release_date_original": "2021-01-01", "release_date_download": "2021-01-01",
        "release_date_stream": "2021-01-01",
        "label": {"id": 10, "name": "Synthetic label"},
        "genre": {"id": 112, "name": "Pop"},
        "copyright": "2021 Synthetic label",
        "parental_warning": false,
        "duration": 3_000,
        "image": {
            "small": format!("https://images.example/{index}_50.jpg"),
            "thumbnail": format!("https://images.example/{index}_100.jpg"),
            "large": format!("https://images.example/{index}_600.jpg")
        }
    })
}

fn album(index: usize) -> Value {
    let mut album = credits(index);
    album["id"] = json!(format!("album{index}"));
    album["title"] = json!(format!("Synthetic release {index}"));
    album["upc"] = json!(format!("{:013}", index));
    album["tracks_count"] = json!(12);
    album["media_count"] = json!(1);
    album
}

fn track(index: usize) -> Value {
    let mut track = credits(index);
    track["id"] = json!(index);
    track["title"] = json!(format!("Synthetic track {index}"));
    track["isrc"] = json!(format!("XX0000000{index:03}"));
    track["track_number"] = json!(1);
    track["media_number"] = json!(1);
    track["album"] = album(index);
    track
}

fn artist(index: usize) -> Value {
    json!({
        "id": index, "name": format!("Performer {index}"), "albums_count": 12,
        "image": {"small": format!("https://images.example/a{index}_50.jpg")}
    })
}

fn playlist(index: usize) -> Value {
    json!({
        "id": index, "name": format!("Synthetic playlist {index}"), "is_public": true,
        "description": "Synthetic", "tracks_count": 40, "duration": 9_000,
        "owner": {"id": 1, "name": "Curator"},
        "images300": [format!("https://images.example/p{index}_300.jpg")]
    })
}

fn page(items: Vec<Value>) -> Value {
    json!({"items": items, "total": 1_000, "offset": 0, "limit": 25})
}

fn search_body() -> String {
    let n = 0..25;
    let popular: Vec<_> = (0..30)
        .map(|index| match index % 3 {
            0 => json!({"type": "albums", "content": album(index)}),
            1 => json!({"type": "tracks", "content": track(index)}),
            _ => json!({"type": "artists", "content": artist(index)}),
        })
        .collect();
    let stories: Vec<_> = (0..10)
        .map(|index| {
            json!({
                "id": index, "title": format!("Story {index}"),
                "description_short": "Synthetic", "image": "https://images.example/s.jpg",
                "display_date": 1_700_000_000, "section_slugs": ["news"],
                "authors": [{"id": 1, "name": "Editor"}]
            })
        })
        .collect();
    json!({
        "query": "synthetic",
        "albums": page(n.clone().map(album).collect()),
        "tracks": page(n.clone().map(track).collect()),
        "artists": page(n.clone().map(artist).collect()),
        "playlists": page(n.map(playlist).collect()),
        "stories": page(stories),
        "most_popular": page(popular),
    })
    .to_string()
}

fn views() -> [(&'static str, Resource); 6] {
    [
        ("album", Resource::Search(Kind::Album)),
        ("track", Resource::Search(Kind::Track)),
        ("artist", Resource::Search(Kind::Artist)),
        ("playlist", Resource::Search(Kind::Playlist)),
        ("story", Resource::Meta(Meta::Stories)),
        (
            "popular",
            Resource::Meta(Meta::MostPopular {
                offset: 0,
                limit: 25,
            }),
        ),
    ]
}

fn only(body: &str, view: Resource) -> String {
    let section = match view {
        Resource::Search(Kind::Album) => "albums",
        Resource::Search(Kind::Track) => "tracks",
        Resource::Search(Kind::Artist) => "artists",
        Resource::Search(Kind::Playlist) => "playlists",
        Resource::Meta(Meta::Stories) => "stories",
        Resource::Meta(Meta::MostPopular { .. }) => "most_popular",
        _ => unreachable!("not a search view"),
    };
    let body: Value = serde_json::from_str(body).unwrap();
    json!({ section: body[section] }).to_string()
}

#[test]
fn search_views_do_not_build_sections_they_do_not_return() {
    let body = search_body();
    for (name, view) in views() {
        let (value, count) = allocations(|| view.normalize(&body).unwrap().unwrap());
        let section = only(&body, view);
        let (_, section_count) = allocations(|| view.normalize(&section).unwrap().unwrap());
        let items = value["items"].as_array().map_or(0, Vec::len);
        assert!(items > 0, "{name}: no items");
        // Allow a little slack for serde's internal buffers.
        assert!(
            count <= section_count + 16,
            "{name}: {count} allocations on the full response, {section_count} on its section"
        );
    }
}

#[test]
fn popular_search_preserves_rank_on_the_last_page() {
    let body = search_body();
    let popular = |offset| Resource::Meta(Meta::MostPopular { offset, limit: 25 });
    let first = popular(0).normalize(&body).unwrap().unwrap();
    assert_eq!(first["items"].as_array().unwrap().len(), 25);
    assert_eq!(first["items"][24]["item"]["id"], "album24");

    let view = popular(25);
    let last = view.normalize(&body).unwrap().unwrap();
    assert_eq!(last["total"], 30);
    assert_eq!(last["offset"], 25);
    assert_eq!(last["limit"], 25);
    let items: Vec<_> = last["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| [&entry["type"], &entry["item"]["id"]])
        .collect();
    assert_eq!(
        items,
        [
            ["track", "25"],
            ["artist", "26"],
            ["album", "album27"],
            ["track", "28"],
            ["artist", "29"],
        ]
    );
    let section = only(&body, view);
    assert_eq!(last, view.normalize(&section).unwrap().unwrap());

    let end = popular(30).normalize(&body).unwrap().unwrap();
    assert_eq!(end["items"], json!([]));
}

#[test]
#[ignore = "benchmark: prints a timing table and asserts nothing on it"]
fn search_normalize_timing_table() {
    const RUNS: u32 = 200;
    let body = search_body();
    println!("search body: {} bytes", body.len());
    println!("| type | items | allocations | section-only allocations | µs per normalize |");
    for (name, view) in views() {
        let (value, count) = allocations(|| view.normalize(&body).unwrap().unwrap());
        let section = only(&body, view);
        let (_, section_count) = allocations(|| view.normalize(&section).unwrap().unwrap());
        let items = value["items"].as_array().map_or(0, Vec::len);
        let started = Instant::now();
        for _ in 0..RUNS {
            std::hint::black_box(view.normalize(std::hint::black_box(&body)).unwrap());
        }
        let micros = started.elapsed().as_micros() / u128::from(RUNS);
        println!("| {name} | {items} | {count} | {section_count} | {micros} |");
    }
}

#[test]
fn a_malformed_section_does_not_break_other_search_views() {
    let mut body: Value = serde_json::from_str(&search_body()).unwrap();
    body["tracks"] = json!({"items": [{"id": true}]});
    body["albums"]["items"][0]["title"] = json!(7);
    let body = body.to_string();
    for (name, view) in views() {
        let result = view.normalize(&body);
        if matches!(name, "track" | "album") {
            assert!(
                result.is_err(),
                "{name}: the requested section is malformed"
            );
        } else {
            assert!(
                result.unwrap().is_some(),
                "{name}: unrelated section broke it"
            );
        }
    }
}
