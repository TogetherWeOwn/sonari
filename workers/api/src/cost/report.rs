use std::collections::BTreeMap;

use catalog_core::jobs::{daily_usage_entry, utc_day, R2Inventory, R2Usage, RetainedWatch};
use futures_util::{future::join, stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use worker::*;

use super::CREDENTIAL_REFRESH;
use crate::{catalog_cache::REVALIDATE_EVENT, jobs, routes::Route};

const HOUR: u64 = 3_600_000;
const DAY: u64 = 24 * HOUR;
pub(super) const DATASET_BINDING: &str = "COST_DAILY";
const CPU: &str = "cpu_time_ms";
const COUNTERS: [&str; 6] = [
    "upstream_calls",
    "cache_lookups",
    "cache_hits",
    "r2_class_a_ops",
    "r2_class_b_ops",
    "r2_bytes_written",
];

#[derive(Default, Serialize)]
struct DailyActivity {
    invocations: f64,
    upstream_calls: f64,
    background_upstream_calls: f64,
    cache_lookups: f64,
    cache_hits: f64,
    r2_class_a_ops: f64,
    r2_class_b_ops: f64,
    r2_bytes_written: f64,
    cache_hit_ratio: Option<f64>,
    #[serde(flatten)]
    cpu: Cpu,
}

#[derive(Default, Serialize)]
struct Cpu {
    cpu_samples: Option<u64>,
    cpu_ms_p50: Option<f64>,
    cpu_ms_p95: Option<f64>,
}

impl Cpu {
    fn from_calculations(calculations: &[Calculation]) -> Option<Self> {
        let get = |op| {
            calculations
                .iter()
                .find(|calc| calc.calculation == format!("{op}({CPU})"))
        };
        let median = get("median")?;
        let p95 = get("p95")?;
        match (median.aggregates.as_slice(), p95.aggregates.as_slice()) {
            ([], []) => Some(Self {
                cpu_samples: Some(0),
                ..Self::default()
            }),
            ([p50], [p95]) if p50.count == p95.count => Some(Self {
                cpu_samples: Some(p50.count),
                cpu_ms_p50: p50.value.filter(|_| p50.count > 0),
                cpu_ms_p95: p95.value.filter(|_| p95.count > 0),
            }),
            _ => None,
        }
    }
}

/// Run at 01:00 UTC, allowing the preceding UTC day's logs and traces to arrive.
pub(crate) async fn daily(env: &Env, scheduled_ms: u64) {
    if scheduled_ms / HOUR % 24 != 1 {
        return;
    }
    let end = scheduled_ms / DAY * DAY;
    let start = end.saturating_sub(DAY);
    let day = utc_day(start);
    let (inventory, usage, previous_retained) =
        jobs::daily_r2_report(env, &day, &utc_day(start.saturating_sub(DAY))).await;
    let route_result = match Observability::new(env, start, end) {
        Some(source) => source.routes().await,
        None => None,
    };
    let routes_complete = route_result.is_some();
    let routes = route_result.unwrap_or_default();
    let analytics_complete = env.analytics_engine(DATASET_BINDING).is_ok_and(|dataset| {
        write_points(
            &dataset,
            &day,
            inventory.as_ref(),
            usage,
            previous_retained,
            routes_complete,
            &routes,
        )
        .is_ok()
    });
    console_log!(
        "{}",
        json!({
            "event": "daily_cost",
            "day": day,
            "routes_complete": routes_complete,
            "analytics_complete": analytics_complete,
            "r2": daily_usage_entry(&day, inventory, usage, previous_retained),
            "routes": routes,
        })
    );
}

fn write_points(
    dataset: &AnalyticsEngineDataset,
    day: &str,
    inventory: Option<&R2Inventory>,
    usage: Option<R2Usage>,
    previous_retained: Option<u64>,
    routes_complete: bool,
    routes: &BTreeMap<&str, DailyActivity>,
) -> Result<()> {
    let report = crate::random_id()?;
    let mut route_result = Ok(());
    for (&route, activity) in routes {
        let result = AnalyticsEngineDataPointBuilder::new()
            .indexes([route])
            .blobs([day, route, "route", &report, "v2"])
            .doubles([
                activity.invocations,
                activity.upstream_calls,
                activity.cache_lookups,
                activity.cache_hits,
                activity.r2_class_a_ops,
                activity.r2_class_b_ops,
                activity.r2_bytes_written,
                activity.cache_hit_ratio.unwrap_or(-1.0),
                activity.cpu.cpu_samples.map_or(-1.0, |count| count as f64),
                activity.cpu.cpu_ms_p50.unwrap_or(-1.0),
                activity.cpu.cpu_ms_p95.unwrap_or(-1.0),
                activity.background_upstream_calls,
            ])
            .write_to(dataset);
        route_result = route_result.and(result);
    }
    let totals = inventory.map(R2Inventory::totals);
    let watch = inventory
        .map(|inventory| RetainedWatch::new(inventory.retained_bytes(), previous_retained));
    let summary_result = AnalyticsEngineDataPointBuilder::new()
        .indexes(["summary"])
        .blobs([day, "summary", "summary", &report, "v2"])
        .doubles([
            if routes_complete && route_result.is_ok() {
                1.0
            } else {
                0.0
            },
            totals.map_or(-1.0, |(objects, _)| objects as f64),
            totals.map_or(-1.0, |(_, stored_bytes)| stored_bytes as f64),
            usage.map_or(-1.0, |usage| usage.class_a as f64),
            usage.map_or(-1.0, |usage| usage.class_b as f64),
            usage.map_or(-1.0, |usage| usage.bytes_written as f64),
            watch.map_or(-1.0, |watch| watch.retained_bytes as f64),
            watch
                .and_then(|watch| watch.retained_growth_bytes)
                .map_or(0.0, |growth| growth as f64),
            watch
                .and_then(|watch| watch.retained_growth_bytes)
                .map_or(0.0, |_| 1.0),
            watch.and_then(|watch| watch.days_to_8gb).unwrap_or(-1.0),
        ])
        .write_to(dataset);
    route_result.and(summary_result)
}

// Keep some connection slots free for the runtime.
const CPU_QUERY_CONNECTIONS: usize = 4;

struct Observability {
    endpoint: String,
    token: String,
    script: String,
    start: u64,
    end: u64,
}

#[derive(Deserialize)]
struct QueryResponse {
    success: bool,
    result: QueryResult,
}

#[derive(Deserialize)]
struct QueryResult {
    calculations: Vec<Calculation>,
}

#[derive(Deserialize)]
struct Calculation {
    calculation: String,
    aggregates: Vec<Aggregate>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Aggregate {
    group_key: Option<String>,
    value: Option<f64>,
    count: u64,
}

impl Observability {
    fn new(env: &Env, start: u64, end: u64) -> Option<Self> {
        let account = env.var("COST_ACCOUNT_ID").ok()?.to_string();
        if account.len() != 32 || !account.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some(Self {
            endpoint: format!(
                "https://api.cloudflare.com/client/v4/accounts/{account}/workers/observability/telemetry/query"
            ),
            token: env.secret("COST_ANALYTICS_TOKEN").ok()?.to_string(),
            script: env.var("COST_WORKER_NAME").ok()?.to_string(),
            start,
            end,
        })
    }

    async fn routes(&self) -> Option<BTreeMap<&'static str, DailyActivity>> {
        let mut calculations = vec![json!({"operator": "count"})];
        calculations.extend(COUNTERS.map(|field| calculation("sum", &format!("cost.{field}"))));
        let activity = self.query(json!({
            "filters": [
                filter("$metadata.service", "string", "eq", &self.script),
                {"key": "cost.upstream_calls", "type": "number", "operation": "exists"}
            ],
            "calculations": calculations,
            "groupBys": [{"value": "route", "type": "string"}],
            "limit": 50,
        }));
        let revalidations = self.query(json!({
            "filters": [
                filter("$metadata.service", "string", "eq", &self.script),
                filter("event", "string", "eq", REVALIDATE_EVENT),
                {"key": "route", "type": "string", "operation": "exists"}
            ],
            "calculations": [calculation("sum", "upstream_calls")],
            "groupBys": [{"value": "route", "type": "string"}],
            "limit": 50,
        }));
        let (activity, revalidations) = join(activity, revalidations).await;
        let routes = activity_by_route(activity?, revalidations?)?;
        Some(
            stream::iter(routes)
                .map(|(route, mut activity)| async move {
                    activity.cpu = self.cpu(route).await.unwrap_or_default();
                    (route, activity)
                })
                .buffer_unordered(CPU_QUERY_CONNECTIONS)
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .collect(),
        )
    }

    async fn cpu(&self, route: &str) -> Option<Cpu> {
        let mut filters = vec![
            filter("$metadata.service", "string", "eq", &self.script),
            json!({"key": CPU, "type": "number", "operation": "exists"}),
        ];
        match route {
            "scheduled" | "queue" => {
                filters.push(filter("cloudflare.handler_type", "string", "eq", route));
            }
            "unmatched" | CREDENTIAL_REFRESH => return None,
            route => {
                filters.push(filter("url.path", "string", "regex", &path_pattern(route)));
                for sibling in literal_siblings(route) {
                    for path in [sibling.to_owned(), format!("{sibling}/")] {
                        filters.push(filter("url.path", "string", "neq", &path));
                    }
                }
            }
        }
        let rows = self
            .query(json!({
                "filters": filters,
                "calculations": [calculation("median", CPU), calculation("p95", CPU)],
            }))
            .await?;
        Cpu::from_calculations(&rows)
    }

    async fn query(&self, parameters: Value) -> Option<Vec<Calculation>> {
        let headers = Headers::new();
        headers
            .set("Authorization", &format!("Bearer {}", self.token))
            .ok()?;
        headers.set("Content-Type", "application/json").ok()?;
        let mut init = RequestInit::new();
        init.with_method(Method::Post)
            .with_headers(headers)
            .with_redirect(RequestRedirect::Manual)
            .with_body(Some(
                json!({
                    "queryId": "catalog-daily-cost",
                    "dry": true,
                    "view": "calculations",
                    "timeframe": {"from": self.start, "to": self.end - 1},
                    "parameters": parameters,
                })
                .to_string()
                .into(),
            ));
        let request = Request::new_with_init(&self.endpoint, &init).ok()?;
        let timeout = AbortSignal::from(web_sys::AbortSignal::timeout_with_u32(20_000));
        let mut response = crate::outbound::send(request, &timeout).await.ok()?;
        if response.status_code() != 200 {
            return None;
        }
        let result: QueryResponse = response.json().await.ok()?;
        result.success.then_some(result.result.calculations)
    }
}

fn path_pattern(route: &str) -> String {
    let path = route
        .replace('.', r"\.")
        .replace(":id", "[^/]+")
        .replace(":name", "[^/]+");
    format!("^{path}/?$")
}

/// The fixed paths a route's pattern also matches, such as `/v1/keys/self` for `/v1/keys/:id`. They
/// are routes of their own.
fn literal_siblings(route: &str) -> impl Iterator<Item = &'static str> + '_ {
    Route::templates().iter().copied().filter(move |path| {
        !path.contains('{')
            && *path != route
            && path.split('/').count() == route.split('/').count()
            && path
                .split('/')
                .zip(route.split('/'))
                .all(|(fixed, segment)| segment.starts_with(':') || segment == fixed)
    })
}

fn filter(key: &str, kind: &str, operation: &str, value: &str) -> Value {
    json!({"key": key, "type": kind, "operation": operation, "value": value})
}

fn calculation(operator: &str, key: &str) -> Value {
    json!({"operator": operator, "key": key, "keyType": "number"})
}

fn canonical_route(route: &str) -> Option<&'static str> {
    match route {
        "scheduled" => Some("scheduled"),
        "queue" => Some("queue"),
        CREDENTIAL_REFRESH => Some(CREDENTIAL_REFRESH),
        _ => {
            let name = Route::from_path(route).name();
            (name == route).then_some(name)
        }
    }
}

fn activity_by_route(
    calculations: Vec<Calculation>,
    revalidations: Vec<Calculation>,
) -> Option<BTreeMap<&'static str, DailyActivity>> {
    let mut routes: BTreeMap<_, DailyActivity> = BTreeMap::new();
    let mut completed_calculations = 0;
    for calc in calculations {
        let field = calc
            .calculation
            .strip_prefix("sum(cost.")
            .and_then(|v| v.strip_suffix(')'));
        if calc.calculation != "count" && !field.is_some_and(|field| COUNTERS.contains(&field)) {
            continue;
        }
        completed_calculations += 1;
        for data in calc.aggregates {
            let route = canonical_route(data.group_key.as_deref()?)?;
            let activity = routes.entry(route).or_default();
            let value = data.value?;
            match field {
                None => activity.invocations = value,
                Some("upstream_calls") => activity.upstream_calls = value,
                Some("cache_lookups") => activity.cache_lookups = value,
                Some("cache_hits") => activity.cache_hits = value,
                Some("r2_class_a_ops") => activity.r2_class_a_ops = value,
                Some("r2_class_b_ops") => activity.r2_class_b_ops = value,
                Some("r2_bytes_written") => activity.r2_bytes_written = value,
                _ => return None,
            }
        }
    }
    if completed_calculations != COUNTERS.len() + 1 {
        return None;
    }
    let background = revalidations
        .into_iter()
        .find(|calc| calc.calculation == "sum(upstream_calls)")?;
    for data in background.aggregates {
        let route = canonical_route(data.group_key.as_deref()?)?;
        routes.entry(route).or_default().background_upstream_calls = data.value?;
    }
    for activity in routes.values_mut() {
        if activity.cache_lookups > 0.0 {
            activity.cache_hit_ratio = Some(activity.cache_hits / activity.cache_lookups);
        }
    }
    Some(routes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_separates_revalidations_from_invocations_and_cache_lookups() {
        let rows = serde_json::from_value(json!([
            {"calculation": "count", "aggregates": [
                {"groupKey": "/v1/tracks/:id", "value": 8, "count": 8},
                {"groupKey": "queue", "value": 1, "count": 1},
                {"groupKey": CREDENTIAL_REFRESH, "value": 1, "count": 1}
            ]},
            {"calculation": "sum(cost.upstream_calls)", "aggregates": [
                {"groupKey": "/v1/tracks/:id", "value": 3, "count": 8},
                {"groupKey": CREDENTIAL_REFRESH, "value": 2, "count": 1}
            ]},
            {"calculation": "sum(cost.cache_lookups)", "aggregates": [
                {"groupKey": "/v1/tracks/:id", "value": 4, "count": 8}
            ]},
            {"calculation": "sum(cost.cache_hits)", "aggregates": [
                {"groupKey": "/v1/tracks/:id", "value": 3, "count": 8}
            ]},
            {"calculation": "sum(cost.r2_class_a_ops)", "aggregates": []},
            {"calculation": "sum(cost.r2_class_b_ops)", "aggregates": []},
            {"calculation": "sum(cost.r2_bytes_written)", "aggregates": []}
        ]))
        .unwrap();
        let revalidations = serde_json::from_value(json!([
            {"calculation": "sum(upstream_calls)", "aggregates": [
                {"groupKey": "/v1/tracks/:id", "value": 5, "count": 2},
                {"groupKey": "/v1/albums/:id", "value": 2, "count": 1}
            ]}
        ]))
        .unwrap();
        let activity = activity_by_route(rows, revalidations).unwrap();
        let tracks = &activity["/v1/tracks/:id"];
        assert_eq!(tracks.invocations, 8.0);
        assert_eq!(tracks.upstream_calls, 3.0);
        assert_eq!(tracks.background_upstream_calls, 5.0);
        assert_eq!(tracks.cache_lookups, 4.0);
        assert_eq!(tracks.cache_hits, 3.0);
        assert_eq!(tracks.cache_hit_ratio, Some(0.75));
        let albums = &activity["/v1/albums/:id"];
        assert_eq!(albums.background_upstream_calls, 2.0);
        assert_eq!(albums.invocations, 0.0);
        assert_eq!(albums.cache_hit_ratio, None);
        assert_eq!(activity["queue"].background_upstream_calls, 0.0);
        assert_eq!(activity["queue"].cache_hit_ratio, None);
        assert_eq!(activity[CREDENTIAL_REFRESH].upstream_calls, 2.0);
    }

    #[test]
    fn canonical_routes_exclude_raw_paths() {
        assert_eq!(
            canonical_route("/v1/jobs/private-id/files/private-name"),
            None
        );
    }

    #[test]
    fn a_parameterized_route_leaves_out_the_fixed_routes_its_pattern_matches() {
        let siblings = |route| literal_siblings(route).collect::<Vec<_>>();
        assert_eq!(
            siblings("/v1/keys/:id"),
            ["/v1/keys/self", "/v1/keys/usage", "/v1/keys/rotate"]
        );
        assert_eq!(
            siblings("/v1/playlists/:id"),
            ["/v1/playlists/featured", "/v1/playlists/tags"]
        );
        for route in ["/v1/keys/self", "/v1/jobs/:id", "/v1/jobs/:id/files"] {
            assert!(siblings(route).is_empty(), "{route}");
        }
        assert_eq!(
            path_pattern("/v1/jobs/:id/files/:name"),
            "^/v1/jobs/[^/]+/files/[^/]+/?$"
        );
        assert_eq!(path_pattern("/v1/openapi.json"), r"^/v1/openapi\.json/?$");
    }

    #[test]
    fn cpu_percentiles_retain_sample_coverage() {
        let rows = serde_json::from_value::<Vec<Calculation>>(json!([
            {"calculation": "median(cpu_time_ms)", "aggregates": [{"value": 6, "count": 9}]},
            {"calculation": "p95(cpu_time_ms)", "aggregates": [{"value": 27, "count": 9}]}
        ]))
        .unwrap();
        let cpu = Cpu::from_calculations(&rows).unwrap();
        assert_eq!(cpu.cpu_samples, Some(9));
        assert_eq!(cpu.cpu_ms_p50, Some(6.0));
        assert_eq!(cpu.cpu_ms_p95, Some(27.0));
    }
}
