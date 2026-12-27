use catalog_core::catalog::matching::{rank, Credit, Identity, Match, Preferences, Upc};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
struct Case {
    name: String,
    artist: String,
    title: String,
    duration: Option<u32>,
    explicit: Option<bool>,
    tracks: Vec<Value>,
    order: Vec<String>,
    reason: String,
}

#[test]
fn golden_match_quality() {
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("fixtures/match-quality.json")).unwrap();
    for case in cases {
        let body = json!({"tracks": {"items": case.tracks}}).to_string();
        let mut response = Match::Tracks.normalize(&body).unwrap().unwrap();
        let candidates = response["items"].as_array_mut().unwrap();
        let credit = Credit::new(&case.artist, &case.title);
        let preferences = Preferences {
            duration: case.duration,
            explicit: case.explicit.or(credit.explicit()),
        };
        rank(candidates, Identity::Credit(&credit), preferences);
        let ids: Vec<_> = candidates
            .iter()
            .map(|item| item["track_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, case.order, "{}", case.name);
        assert!(
            candidates[0]["reason"]
                .as_str()
                .unwrap()
                .contains(&case.reason),
            "{}",
            case.name
        );
        let scores: Vec<_> = candidates
            .iter()
            .map(|item| item["confidence"].as_u64().unwrap())
            .collect();
        assert!((90..=100).contains(&scores[0]), "{}", case.name);
        assert!(
            scores.windows(2).all(|pair| pair[0] >= pair[1]),
            "{}",
            case.name
        );
    }
}

#[test]
fn retrieval_drops_reissue_noise_and_can_search_for_a_specific_recording() {
    let credit = Credit::new(
        "DAFT PUNK (feat. Guest)",
        "Get Lucky (Live) [2013 Remaster]",
    );
    assert_eq!(credit.search_term(), "daft punk get lucky");
    assert_eq!(credit.fallback_term(), "daft punk get lucky live");
    let credit = Credit::new("Sleeping With Sirens", "Signal (Part II)");
    assert_eq!(credit.search_term(), "sleeping with sirens signal part ii");
    assert_eq!(credit.fallback_term(), "sleeping signal part ii");
}

#[test]
fn identifier_lookup_keeps_order_without_track_preferences() {
    let candidates = [
        json!({"duration": 500, "explicit": true}),
        json!({"duration": 201, "explicit": false}),
    ];
    let code = Upc::parse("0035100000004").unwrap();
    for (identity, reason) in [
        (Identity::Upc(&code), "release UPC matches"),
        (Identity::Isrc, "ISRC matches"),
    ] {
        let mut items = candidates.to_vec();
        rank(&mut items, identity, Preferences::default());
        assert_eq!(items[0]["duration"], 500);
        assert_eq!(items[0]["confidence"], 100);
        assert_eq!(items[0]["reason"], reason);
        rank(
            &mut items,
            identity,
            Preferences {
                duration: Some(200),
                explicit: Some(false),
            },
        );
        assert_eq!(items[0]["duration"], 201);
        assert_eq!(items[0]["confidence"], 100);
        assert_eq!(
            items[0]["reason"],
            format!("{reason}, duration matches, clean preference matches")
        );
    }
}
