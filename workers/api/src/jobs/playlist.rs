use catalog_core::jobs::{plan, JobKind, Plan, MAX_TRACKS};
use serde_json::Value;
use worker::Env;

use crate::{owner_catalog, routes::Call, ApiError};

const PAGE_SIZE: usize = 100;
const TOO_LARGE: ApiError = ApiError::new(422, "playlist_too_large");
const INVALID_PAGE: ApiError = ApiError::new(502, "playlist_pagination_invalid");

pub(super) async fn load(env: &Env, mut call: Call, request_id: &str) -> Result<Plan, ApiError> {
    call.arg("limit", PAGE_SIZE.to_string());
    // The owner session can read private playlists without using the shared catalog cache.
    load_pages(async |offset| {
        call.arg("offset", offset.to_string());
        owner_catalog(env, &call, request_id).await
    })
    .await
}

async fn load_pages(
    mut fetch_page: impl AsyncFnMut(usize) -> Result<Value, ApiError>,
) -> Result<Plan, ApiError> {
    let mut metadata = fetch_page(0).await?;
    let total = reported_total(&metadata).ok_or(INVALID_PAGE)?;
    let mut items = take_items(&mut metadata, 0, total)?;
    while (items.len() as u64) < total {
        // Advance by the number returned, which can be smaller than the requested limit.
        let offset = items.len();
        let mut page = fetch_page(offset).await?;
        items.extend(take_items(&mut page, offset, total)?);
    }
    metadata["tracks"]["items"] = Value::Array(items);
    plan(JobKind::Playlist, &metadata).map_err(|code| ApiError::new(422, code))
}

fn reported_total(page: &Value) -> Option<u64> {
    page["tracks"]["total"]
        .as_u64()
        .or_else(|| page["tracks_count"].as_u64())
}

fn take_items(page: &mut Value, offset: usize, total: u64) -> Result<Vec<Value>, ApiError> {
    let reported = reported_total(page).unwrap_or(total);
    if reported > MAX_TRACKS as u64 {
        return Err(TOO_LARGE);
    }
    let tracks = &mut page["tracks"];
    if reported != total
        || tracks["offset"]
            .as_u64()
            .is_some_and(|n| n != offset as u64)
    {
        return Err(INVALID_PAGE);
    }
    let items = match tracks.get_mut("items").map(Value::take) {
        Some(Value::Array(items)) => items,
        None | Some(Value::Null) if total == 0 => {
            return Err(ApiError::new(422, "playlist_has_no_tracks"));
        }
        _ => return Err(INVALID_PAGE),
    };
    let end = offset + items.len();
    if end > MAX_TRACKS {
        Err(TOO_LARGE)
    } else if end as u64 > total || (items.is_empty() && (end as u64) < total) {
        Err(INVALID_PAGE)
    } else {
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catalog_core::jobs::{CreateRequest, Job, OWNER};
    use futures_util::FutureExt;
    use serde_json::json;

    fn page(offset: usize, total: usize, ids: impl IntoIterator<Item = usize>) -> Value {
        let items: Vec<_> = ids
            .into_iter()
            .map(|id| json!({"id": id, "track_number": 1, "disc_number": 2}))
            .collect();
        json!({"title": "Playlist", "tracks": {"offset": offset, "total": total, "items": items}})
    }

    fn load(pages: impl IntoIterator<Item = (usize, Value)>) -> Result<Plan, &'static str> {
        let mut pages = pages.into_iter();
        let result = load_pages(async |offset| {
            let (expected, page) = pages.next().expect("unexpected extra fetch");
            assert_eq!(offset, expected);
            Ok(page)
        })
        .now_or_never()
        .expect("fake pages are ready");
        assert!(pages.next().is_none(), "a playlist page was skipped");
        result.map_err(|error| error.code)
    }

    #[test]
    fn joins_short_pages_in_order_and_keeps_repeated_tracks() {
        let mut first = page(0, 5, [14, 12]);
        first["tracks"]["total"] = Value::Null;
        first["tracks_count"] = json!(5);
        first["cover"] = json!({"large": "https://images.example/playlist.jpg"});
        let plan = load([(0, first), (2, page(2, 5, [14])), (3, page(3, 5, [17, 15]))]).unwrap();
        assert_eq!(plan.assets.len(), 1);
        let request = CreateRequest::parse(br#"{"type":"playlist","id":42}"#).unwrap();
        let job = Job::new("j".into(), OWNER.into(), &request, plan, 0);
        let mut stored = serde_json::to_value(&job).unwrap();
        assert_eq!(stored["kind"], "album");
        let restored: Job = serde_json::from_value(stored.clone()).unwrap();
        let detail = restored.detail();
        stored.as_object_mut().unwrap().remove("playlist");
        let legacy: Job = serde_json::from_value(stored).unwrap();
        assert_eq!(legacy.kind(), JobKind::Album);
        assert_eq!(detail["type"], "playlist");
        assert_eq!(detail["title"], "Playlist");
        assert_eq!(detail["progress"]["tracks_total"], 5);
        for (index, id) in ["14", "12", "14", "17", "15"].into_iter().enumerate() {
            assert_eq!(detail["tracks"][index]["track_id"], id);
            assert_eq!(detail["tracks"][index]["track_number"], 1);
            assert_eq!(job.tracks[index].stem, format!("track-{:03}", index + 1));
        }
    }

    #[test]
    fn enforces_the_track_cap_across_pages_before_returning_a_plan() {
        let plan = load([
            (0, page(0, MAX_TRACKS, 0..PAGE_SIZE)),
            (
                PAGE_SIZE,
                page(PAGE_SIZE, MAX_TRACKS, PAGE_SIZE..MAX_TRACKS),
            ),
        ])
        .unwrap();
        assert_eq!(plan.tracks.len(), MAX_TRACKS);
        assert_eq!(
            load([(0, page(0, MAX_TRACKS + 1, [1]))]),
            Err("playlist_too_large")
        );
        for second in [
            page(1, MAX_TRACKS + 1, [2]),
            page(1, MAX_TRACKS, 1..=MAX_TRACKS),
        ] {
            assert_eq!(
                load([(0, page(0, MAX_TRACKS, [1])), (1, second)]),
                Err("playlist_too_large")
            );
        }
    }

    #[test]
    fn refuses_incomplete_or_inconsistent_playlists() {
        for second in [page(1, 2, []), page(0, 2, [1]), page(1, 3, [2])] {
            assert_eq!(
                load([(0, page(0, 2, [1])), (1, second)]),
                Err("playlist_pagination_invalid")
            );
        }
        assert_eq!(load([(0, page(0, 0, []))]), Err("playlist_has_no_tracks"));
        let mut bad = page(1, 2, [2]);
        bad["tracks"]["items"][0]["id"] = Value::Null;
        assert_eq!(
            load([(0, page(0, 2, [1])), (1, bad)]),
            Err("playlist_track_unavailable")
        );
    }
}
