use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::future::Future;

use catalog_core::jobs::{daily_usage_entry, utc_day, R2Inventory, R2Usage, RetainedWatch};
use futures_util::{future::join, stream, StreamExt};
use serde::{Deserialize, Serialize, Serializer};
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReportRoute {
    Http(&'static str),
    Scheduled,
    Queue,
    CredentialRefresh,
    Unmatched,
}

impl ReportRoute {
    const NON_HTTP: [Self; 4] = [
        Self::Scheduled,
        Self::Queue,
        Self::CredentialRefresh,
        Self::Unmatched,
    ];

    fn group_limit() -> usize {
        Route::templates().len() + Self::NON_HTTP.len()
    }

    fn parse(route: &str) -> Option<Self> {
        match route {
            "scheduled" => Some(Self::Scheduled),
            "queue" => Some(Self::Queue),
            CREDENTIAL_REFRESH => Some(Self::CredentialRefresh),
            "unmatched" => Some(Self::Unmatched),
            _ => {
                let name = Route::from_path(route).name();
                (name == route).then_some(Self::Http(name))
            }
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Http(route) => route,
            Self::Scheduled => "scheduled",
            Self::Queue => "queue",
            Self::CredentialRefresh => CREDENTIAL_REFRESH,
            Self::Unmatched => "unmatched",
        }
    }
}

impl Ord for ReportRoute {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl PartialOrd for ReportRoute {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Serialize for ReportRoute {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

fn write_points(
    dataset: &AnalyticsEngineDataset,
    day: &str,
    inventory: Option<&R2Inventory>,
    usage: Option<R2Usage>,
    previous_retained: Option<u64>,
    routes_complete: bool,
    routes: &BTreeMap<ReportRoute, DailyActivity>,
) -> Result<()> {
    let report = crate::random_id()?;
    let mut route_result = Ok(());
    for (&route, activity) in routes {
        let route = route.as_str();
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

    async fn routes(&self) -> Option<BTreeMap<ReportRoute, DailyActivity>> {
        collect_routes(&self.script, self.start, self.end, |body| self.query(body)).await
    }

    async fn query(&self, body: Value) -> Option<Vec<Calculation>> {
        let headers = Headers::new();
        headers
            .set("Authorization", &format!("Bearer {}", self.token))
            .ok()?;
        headers.set("Content-Type", "application/json").ok()?;
        let mut init = RequestInit::new();
        init.with_method(Method::Post)
            .with_headers(headers)
            .with_redirect(RequestRedirect::Manual)
            .with_body(Some(body.to_string().into()));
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

fn query_body(start: u64, end: u64, mut parameters: Value, limit: Option<usize>) -> Value {
    let mut body = json!({
        "queryId": "catalog-daily-cost",
        "dry": true,
        "view": "calculations",
        "timeframe": {"from": start, "to": end.saturating_sub(1)},
    });
    if let Some(limit) = limit {
        body["limit"] = json!(limit);
        parameters["limit"] = json!(limit);
    }
    body["parameters"] = parameters;
    body
}

async fn collect_routes<F, Fut>(
    script: &str,
    start: u64,
    end: u64,
    query: F,
) -> Option<BTreeMap<ReportRoute, DailyActivity>>
where
    F: Fn(Value) -> Fut,
    Fut: Future<Output = Option<Vec<Calculation>>>,
{
    let limit = Some(ReportRoute::group_limit());
    let mut calculations = vec![json!({"operator": "count"})];
    calculations.extend(COUNTERS.map(|field| calculation("sum", &format!("cost.{field}"))));
    let activity = query(query_body(
        start,
        end,
        json!({
            "filters": [
                filter("$metadata.service", "string", "eq", script),
                {"key": "cost.upstream_calls", "type": "number", "operation": "exists"}
            ],
            "calculations": calculations,
            "groupBys": [{"value": "route", "type": "string"}],
        }),
        limit,
    ));
    let revalidations = query(query_body(
        start,
        end,
        json!({
            "filters": [
                filter("$metadata.service", "string", "eq", script),
                filter("event", "string", "eq", REVALIDATE_EVENT),
                {"key": "route", "type": "string", "operation": "exists"}
            ],
            "calculations": [calculation("sum", "upstream_calls")],
            "groupBys": [{"value": "route", "type": "string"}],
        }),
        limit,
    ));
    let (activity, revalidations) = join(activity, revalidations).await;
    let routes = activity_by_route(activity?, revalidations?)?;
    let query = &query;
    Some(
        stream::iter(routes)
            .map(|(route, mut activity)| async move {
                activity.cpu = match cpu_parameters(script, route) {
                    Some(parameters) => query(query_body(start, end, parameters, None))
                        .await
                        .and_then(|rows| Cpu::from_calculations(&rows))
                        .unwrap_or_default(),
                    None => Cpu::default(),
                };
                (route, activity)
            })
            .buffer_unordered(CPU_QUERY_CONNECTIONS)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect(),
    )
}

fn cpu_parameters(script: &str, route: ReportRoute) -> Option<Value> {
    let mut filters = vec![
        filter("$metadata.service", "string", "eq", script),
        json!({"key": CPU, "type": "number", "operation": "exists"}),
    ];
    match route {
        ReportRoute::Scheduled | ReportRoute::Queue => {
            filters.push(filter(
                "cloudflare.handler_type",
                "string",
                "eq",
                route.as_str(),
            ));
        }
        ReportRoute::Unmatched | ReportRoute::CredentialRefresh => return None,
        ReportRoute::Http(path) => {
            filters.push(filter("url.path", "string", "regex", &path_pattern(path)));
            for sibling in literal_siblings(path) {
                for excluded in [sibling.to_owned(), format!("{sibling}/")] {
                    filters.push(filter("url.path", "string", "neq", &excluded));
                }
            }
        }
    }
    Some(json!({
        "filters": filters,
        "calculations": [calculation("median", CPU), calculation("p95", CPU)],
    }))
}

const REGEX_META: &str = r"\.+*?()|[]{}^$";

fn path_pattern(route: &str) -> String {
    let mut path = String::with_capacity(route.len());
    for (index, segment) in route.split('/').enumerate() {
        if index > 0 {
            path.push('/');
        }
        if segment.starts_with(':') {
            path.push_str("[^/]+");
        } else {
            for ch in segment.chars() {
                if REGEX_META.contains(ch) {
                    path.push('\\');
                }
                path.push(ch);
            }
        }
    }
    format!("^{path}/?$")
}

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

fn activity_by_route(
    calculations: Vec<Calculation>,
    revalidations: Vec<Calculation>,
) -> Option<BTreeMap<ReportRoute, DailyActivity>> {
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
            let route = ReportRoute::parse(data.group_key.as_deref()?)?;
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
        let route = ReportRoute::parse(data.group_key.as_deref()?)?;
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
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::future::ready;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::cost::Activity;

    const SCRIPT: &str = "catalog-api";
    const START: u64 = DAY;
    const END: u64 = 2 * DAY;
    const CLOUDFLARE_DEFAULT_TOP_LIMIT: usize = 50;
    const CLOUDFLARE_DEFAULT_PARAM_LIMIT: usize = 10;
    const CLOUDFLARE_MAX_LIMIT: usize = 2000;

    fn parse_limit(container: &Value, default: usize) -> usize {
        let Some(value) = container.get("limit") else {
            return default;
        };
        let limit = value
            .as_u64()
            .unwrap_or_else(|| panic!("limit must be a non-negative integer, got {value}"))
            as usize;
        assert!(
            limit <= CLOUDFLARE_MAX_LIMIT,
            "limit {limit} exceeds Cloudflare max {CLOUDFLARE_MAX_LIMIT}"
        );
        limit
    }

    struct SyntheticTelemetry {
        records: Vec<Value>,
        queries: RefCell<Vec<Value>>,
    }

    impl SyntheticTelemetry {
        fn new() -> Self {
            Self {
                records: Vec::new(),
                queries: RefCell::new(Vec::new()),
            }
        }

        fn push_request(&mut self, service: &str, path: &str, cpu_ms: f64) {
            let route = Route::from_path(path).name();
            self.records.push(json!({
                "$metadata.service": service,
                "route": route,
                "cost": Activity::default().fields(),
            }));
            self.records.push(json!({
                "$metadata.service": service,
                "cloudflare.handler_type": "fetch",
                "url.path": path,
                "cpu_time_ms": cpu_ms,
            }));
        }

        fn push_handler(&mut self, service: &str, handler: &str, cpu_ms: f64) {
            self.records.push(json!({
                "$metadata.service": service,
                "event": "cost_activity",
                "route": handler,
                "cost": Activity::default().fields(),
            }));
            self.records.push(json!({
                "$metadata.service": service,
                "cloudflare.handler_type": handler,
                "cpu_time_ms": cpu_ms,
            }));
        }

        fn push_activity_only(&mut self, service: &str, route: &str, upstream_calls: u64) {
            let mut cost = Activity::default().fields();
            cost["upstream_calls"] = json!(upstream_calls);
            self.records.push(json!({
                "$metadata.service": service,
                "event": "cost_activity",
                "route": route,
                "cost": cost,
            }));
        }

        fn push_non_cpu_trace(&mut self, service: &str, path: Option<&str>, handler: &str) {
            let mut record = json!({
                "$metadata.service": service,
                "cloudflare.handler_type": handler,
            });
            if let Some(path) = path {
                record["url.path"] = json!(path);
            }
            self.records.push(record);
        }

        fn push_event_with_upstream_calls(
            &mut self,
            service: &str,
            event: &str,
            route: &str,
            upstream_calls: u64,
        ) {
            self.records.push(json!({
                "$metadata.service": service,
                "event": event,
                "route": route,
                "upstream_calls": upstream_calls,
            }));
        }

        fn query(&self, body: Value) -> Option<Vec<Calculation>> {
            assert_eq!(body["queryId"], "catalog-daily-cost");
            assert_eq!(body["dry"], true);
            assert_eq!(body["view"], "calculations");
            assert_eq!(body["timeframe"], json!({"from": START, "to": END - 1}));
            self.queries.borrow_mut().push(body.clone());
            let parameters = &body["parameters"];
            let filters = compile_filters(parameters["filters"].as_array().unwrap());
            let matching: Vec<&Value> = self
                .records
                .iter()
                .filter(|record| filters.iter().all(|item| item.matches(record)))
                .collect();
            let group_key = parameters
                .get("groupBys")
                .and_then(Value::as_array)
                .and_then(|groups| groups.first())
                .map(|group| group["value"].as_str().unwrap());
            let mut groups: BTreeMap<Option<String>, Vec<&Value>> = BTreeMap::new();
            if let Some(field) = group_key {
                let top_limit = parse_limit(&body, CLOUDFLARE_DEFAULT_TOP_LIMIT);
                let param_limit = parse_limit(parameters, CLOUDFLARE_DEFAULT_PARAM_LIMIT);
                for record in matching {
                    if let Some(key) = field_value(record, field).and_then(Value::as_str) {
                        groups.entry(Some(key.to_owned())).or_default().push(record);
                    }
                }
                groups = groups
                    .into_iter()
                    .take(top_limit.min(param_limit))
                    .collect();
            } else if !matching.is_empty() {
                groups.insert(None, matching);
            }
            let calculations = parameters["calculations"]
                .as_array()
                .unwrap()
                .iter()
                .map(|calc| evaluate_calculation(calc, &groups))
                .collect();
            Some(calculations)
        }

        fn cpu_queries(&self) -> Vec<(String, Vec<CompiledFilter>)> {
            self.queries
                .borrow()
                .iter()
                .map(|body| &body["parameters"])
                .filter(|params| params.get("groupBys").is_none())
                .map(|params| {
                    let filters = params["filters"].as_array().unwrap();
                    let label = filters
                        .iter()
                        .find_map(
                            |item| match (item["key"].as_str(), item["operation"].as_str()) {
                                (Some("url.path"), Some("regex"))
                                | (Some("cloudflare.handler_type"), Some("eq")) => {
                                    item["value"].as_str().map(str::to_owned)
                                }
                                _ => None,
                            },
                        )
                        .unwrap_or_else(|| panic!("CPU query missing route selector: {params}"));
                    (label, compile_filters(filters))
                })
                .collect()
        }

        fn grouped_queries(&self) -> Vec<Value> {
            self.queries
                .borrow()
                .iter()
                .filter(|body| body["parameters"].get("groupBys").is_some())
                .cloned()
                .collect()
        }

        fn collect(&self) -> BTreeMap<ReportRoute, DailyActivity> {
            let mut future = pin!(collect_routes(SCRIPT, START, END, |body| ready(
                self.query(body)
            )));
            let mut cx = Context::from_waker(Waker::noop());
            match future.as_mut().poll(&mut cx) {
                Poll::Ready(Some(routes)) => routes,
                Poll::Ready(None) => panic!("daily report collection returned None"),
                Poll::Pending => panic!("offline daily report suspended"),
            }
        }
    }

    enum CompiledFilter {
        StringExists(String),
        NumberExists(String),
        StringEq(String, String),
        StringNeq(String, String),
        StringRegex(String, jsonschema::Validator),
    }

    impl CompiledFilter {
        fn matches(&self, record: &Value) -> bool {
            match self {
                Self::StringExists(key) => field_value(record, key).is_some_and(Value::is_string),
                Self::NumberExists(key) => field_value(record, key).is_some_and(Value::is_number),
                Self::StringEq(key, expected) => field_value(record, key)
                    .and_then(Value::as_str)
                    .is_some_and(|actual| actual == expected),
                Self::StringNeq(key, excluded) => field_value(record, key)
                    .and_then(Value::as_str)
                    .is_some_and(|actual| actual != excluded),
                Self::StringRegex(key, validator) => {
                    field_value(record, key).is_some_and(|actual| validator.is_valid(actual))
                }
            }
        }
    }

    fn compile_filters(filters: &[Value]) -> Vec<CompiledFilter> {
        filters
            .iter()
            .map(|item| {
                let key = item["key"].as_str().unwrap().to_owned();
                let kind = item["type"].as_str().unwrap();
                let op = item["operation"].as_str().unwrap();
                match (kind, op) {
                    ("string", "exists") => CompiledFilter::StringExists(key),
                    ("number", "exists") => CompiledFilter::NumberExists(key),
                    ("string", "eq") => {
                        CompiledFilter::StringEq(key, item["value"].as_str().unwrap().to_owned())
                    }
                    ("string", "neq") => {
                        CompiledFilter::StringNeq(key, item["value"].as_str().unwrap().to_owned())
                    }
                    ("string", "regex") => {
                        let pattern = item["value"].as_str().unwrap();
                        for unsupported in ["(?=", "(?!", "(?<=", "(?<!"] {
                            assert!(
                                !pattern.contains(unsupported),
                                "CPU filter regex {pattern:?} uses {unsupported}, which Cloudflare RE2 rejects"
                            );
                        }
                        let validator = jsonschema::options()
                            .build(&json!({"type": "string", "pattern": pattern}))
                            .unwrap_or_else(|error| {
                                panic!("invalid CPU filter regex {pattern:?}: {error}")
                            });
                        CompiledFilter::StringRegex(key, validator)
                    }
                    _ => panic!("unsupported observability filter: {item}"),
                }
            })
            .collect()
    }

    fn field_value<'a>(record: &'a Value, key: &str) -> Option<&'a Value> {
        if let Some(direct) = record.get(key) {
            return Some(direct);
        }
        let mut current = record;
        for part in key.split('.') {
            current = current.get(part)?;
        }
        Some(current)
    }

    fn evaluate_calculation(
        calc: &Value,
        groups: &BTreeMap<Option<String>, Vec<&Value>>,
    ) -> Calculation {
        let operator = calc["operator"].as_str().unwrap();
        let key = calc.get("key").and_then(Value::as_str);
        let name = match (operator, key) {
            ("count", None) => "count".to_owned(),
            (op, Some(key)) => format!("{op}({key})"),
            _ => panic!("unsupported observability calculation: {calc}"),
        };
        let mut aggregates = Vec::new();
        for (group_key, records) in groups {
            let count = records.len() as u64;
            let value = match operator {
                "count" => Some(count as f64),
                "sum" => {
                    let key = key.unwrap();
                    let sum: f64 = records
                        .iter()
                        .filter_map(|record| field_value(record, key).and_then(Value::as_f64))
                        .sum();
                    Some(sum)
                }
                "median" | "p95" => {
                    let key = key.unwrap();
                    let mut values: Vec<f64> = records
                        .iter()
                        .filter_map(|record| field_value(record, key).and_then(Value::as_f64))
                        .collect();
                    values.sort_by(f64::total_cmp);
                    let rank = if operator == "median" { 0.50 } else { 0.95 };
                    percentile(&values, rank)
                }
                _ => panic!("unsupported observability calculation: {calc}"),
            };
            aggregates.push(Aggregate {
                group_key: group_key.clone(),
                value,
                count,
            });
        }
        Calculation {
            calculation: name,
            aggregates,
        }
    }

    fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
        if sorted.is_empty() {
            return None;
        }
        let index = ((sorted.len() as f64 * p).ceil() as usize)
            .saturating_sub(1)
            .min(sorted.len() - 1);
        Some(sorted[index])
    }

    fn route(name: &str) -> ReportRoute {
        ReportRoute::parse(name).unwrap_or_else(|| panic!("invalid route {name:?}"))
    }

    struct RouteCase {
        route: &'static str,
        requests: &'static [(&'static str, usize)],
        cpu_ms: f64,
    }

    #[test]
    fn daily_report_keeps_static_key_and_playlist_routes_out_of_parameterized_cpu_groups() {
        let mut telemetry = SyntheticTelemetry::new();
        let cases = [
            RouteCase {
                route: "/v1/keys/:id",
                requests: &[
                    ("/v1/keys/k01", 10),
                    ("/v1/keys/self2", 1),
                    ("/v1/keys/usage-1", 1),
                    ("/v1/keys/rotate-key", 1),
                    ("/v1/keys/k14/", 2),
                ],
                cpu_ms: 220.0,
            },
            RouteCase {
                route: "/v1/keys/self",
                requests: &[("/v1/keys/self", 2), ("/v1/keys/self/", 2)],
                cpu_ms: 240.0,
            },
            RouteCase {
                route: "/v1/keys/usage",
                requests: &[("/v1/keys/usage", 2), ("/v1/keys/usage/", 2)],
                cpu_ms: 250.0,
            },
            RouteCase {
                route: "/v1/keys/rotate",
                requests: &[("/v1/keys/rotate", 1), ("/v1/keys/rotate/", 1)],
                cpu_ms: 210.0,
            },
            RouteCase {
                route: "/v1/keys",
                requests: &[("/v1/keys", 2), ("/v1/keys/", 2)],
                cpu_ms: 200.0,
            },
            RouteCase {
                route: "/v1/keys/callback/rotate",
                requests: &[
                    ("/v1/keys/callback/rotate", 1),
                    ("/v1/keys/callback/rotate/", 1),
                ],
                cpu_ms: 230.0,
            },
            RouteCase {
                route: "/v1/playlists/:id",
                requests: &[
                    ("/v1/playlists/42", 8),
                    ("/v1/playlists/featured-2", 1),
                    ("/v1/playlists/tags-2", 1),
                    ("/v1/playlists/43/", 2),
                    // Ends in the path of another route.
                    ("/v1/playlists/health", 1),
                ],
                cpu_ms: 400.0,
            },
            RouteCase {
                route: "/v1/playlists/featured",
                requests: &[
                    ("/v1/playlists/featured", 2),
                    ("/v1/playlists/featured/", 2),
                ],
                cpu_ms: 380.0,
            },
            RouteCase {
                route: "/v1/playlists/tags",
                requests: &[("/v1/playlists/tags", 2), ("/v1/playlists/tags/", 2)],
                cpu_ms: 390.0,
            },
            RouteCase {
                route: "/health",
                requests: &[("/health", 2), ("/health/", 2)],
                cpu_ms: 5.0,
            },
            RouteCase {
                route: "/v1/openapi.json",
                requests: &[("/v1/openapi.json", 2), ("/v1/openapi.json/", 2)],
                cpu_ms: 350.0,
            },
        ];

        let mut expected_http_samples = 0u64;
        for case in &cases {
            for &(path, count) in case.requests {
                assert_eq!(Route::from_path(path).name(), case.route, "{path}");
                for _ in 0..count {
                    telemetry.push_request(SCRIPT, path, case.cpu_ms);
                    expected_http_samples += 1;
                }
            }
        }
        telemetry.push_request(SCRIPT, "/v1/openapiXjson", 999.0);
        telemetry.push_request(SCRIPT, "/v1/keys/self/extra", 999.0);
        telemetry.push_handler(SCRIPT, "scheduled", 12.0);
        telemetry.push_handler(SCRIPT, "scheduled", 12.0);
        telemetry.push_handler(SCRIPT, "queue", 85.0);
        telemetry.push_handler(SCRIPT, "queue", 85.0);
        telemetry.push_handler(SCRIPT, "queue", 85.0);
        telemetry.push_activity_only(SCRIPT, CREDENTIAL_REFRESH, 2);
        telemetry.push_request("other-worker", "/v1/keys/self", 9999.0);
        telemetry.push_request("other-worker", "/v1/keys/k99", 9999.0);

        let report = telemetry.collect();

        let mut observed_http_samples = 0u64;
        for case in &cases {
            let activity = &report[&route(case.route)];
            let expected: u64 = case.requests.iter().map(|&(_, count)| count as u64).sum();
            assert_eq!(
                activity.invocations, expected as f64,
                "{} invocations",
                case.route
            );
            assert_eq!(
                activity.cpu.cpu_samples,
                Some(expected),
                "{} cpu_samples inflated or missing; fix CPU filters in workers/api/src/cost/report.rs",
                case.route
            );
            assert_eq!(
                activity.cpu.cpu_ms_p50,
                Some(case.cpu_ms),
                "{} p50",
                case.route
            );
            assert_eq!(
                activity.cpu.cpu_ms_p95,
                Some(case.cpu_ms),
                "{} p95",
                case.route
            );
            observed_http_samples += activity.cpu.cpu_samples.unwrap();
        }
        assert_eq!(observed_http_samples, expected_http_samples);

        assert_eq!(report[&ReportRoute::Scheduled].cpu.cpu_samples, Some(2));
        assert_eq!(report[&ReportRoute::Scheduled].cpu.cpu_ms_p50, Some(12.0));
        assert_eq!(report[&ReportRoute::Queue].cpu.cpu_samples, Some(3));
        assert_eq!(report[&ReportRoute::Queue].cpu.cpu_ms_p50, Some(85.0));
        assert_eq!(report[&ReportRoute::Unmatched].invocations, 2.0);
        assert_eq!(report[&ReportRoute::Unmatched].cpu.cpu_samples, None);
        assert_eq!(report[&ReportRoute::CredentialRefresh].invocations, 1.0);
        assert_eq!(
            report[&ReportRoute::CredentialRefresh].cpu.cpu_samples,
            None
        );

        let serialized = serde_json::to_value(&report).unwrap();
        assert_eq!(serialized["/v1/keys/:id"]["cpu_samples"], 15);
        assert_eq!(serialized["/v1/keys/self"]["cpu_samples"], 4);
        assert_eq!(serialized["/v1/keys/usage"]["cpu_samples"], 4);
        assert_eq!(serialized["/v1/keys/rotate"]["cpu_samples"], 2);
        assert_eq!(serialized["/v1/playlists/:id"]["cpu_samples"], 13);
        assert_eq!(serialized["/health"]["cpu_samples"], 4);
        assert_eq!(serialized["/v1/playlists/featured"]["cpu_samples"], 4);
        assert_eq!(serialized["/v1/playlists/tags"]["cpu_samples"], 4);
        assert_eq!(serialized["/v1/openapi.json"]["cpu_samples"], 4);
    }

    #[test]
    fn every_route_template_attributes_each_request_to_one_cpu_group() {
        let mut telemetry = SyntheticTelemetry::new();
        let mut expected_routes = Vec::new();
        for (index, &template) in Route::templates().iter().enumerate() {
            let path = template
                .replace("{id}", "example-id")
                .replace("{name}", "file.flac");
            let route_name = Route::from_path(&path).name();
            let parsed = ReportRoute::parse(route_name).unwrap_or_else(|| {
                panic!("template {template} produced non-canonical route {route_name}")
            });
            let cpu_ms = (index as f64 + 1.0) * 10.0;
            telemetry.push_request(SCRIPT, &path, cpu_ms);
            telemetry.push_request(SCRIPT, &format!("{path}/"), cpu_ms);
            expected_routes.push((parsed, path, cpu_ms));
        }
        telemetry.push_handler(SCRIPT, "scheduled", 901.0);
        telemetry.push_handler(SCRIPT, "queue", 902.0);
        telemetry.push_request(SCRIPT, "/v1/openapiXjson", 999.0);
        telemetry.push_activity_only(SCRIPT, CREDENTIAL_REFRESH, 1);

        let report = telemetry.collect();
        let mut expected_keys: BTreeSet<ReportRoute> = expected_routes
            .iter()
            .map(|(parsed, _, _)| *parsed)
            .collect();
        expected_keys.extend([
            ReportRoute::Scheduled,
            ReportRoute::Queue,
            ReportRoute::CredentialRefresh,
            ReportRoute::Unmatched,
        ]);
        assert!(
            expected_keys.len() > CLOUDFLARE_DEFAULT_TOP_LIMIT,
            "route count must exceed Cloudflare's default limit of {CLOUDFLARE_DEFAULT_TOP_LIMIT}"
        );
        let actual_keys: BTreeSet<ReportRoute> = report.keys().copied().collect();
        assert_eq!(
            actual_keys, expected_keys,
            "daily report dropped groups; check ReportRoute::group_limit and query limits in workers/api/src/cost/report.rs"
        );
        let grouped_queries = telemetry.grouped_queries();
        assert_eq!(grouped_queries.len(), 2);
        for query in &grouped_queries {
            assert_eq!(query["limit"], json!(expected_keys.len()));
            assert_eq!(query["parameters"]["limit"], json!(expected_keys.len()));
        }
        let cpu_queries = telemetry.cpu_queries();
        assert_eq!(
            cpu_queries.len(),
            expected_routes.len() + 2,
            "daily report must emit one CPU query per HTTP route plus scheduled and queue"
        );

        for (parsed, path, cpu_ms) in &expected_routes {
            let activity = &report[parsed];
            assert_eq!(
                activity.cpu.cpu_samples,
                Some(2),
                "{} must attribute bare and trailing-slash requests once each",
                parsed.as_str()
            );
            assert_eq!(activity.cpu.cpu_ms_p50, Some(*cpu_ms), "{path}");
            assert_eq!(activity.cpu.cpu_ms_p95, Some(*cpu_ms), "{path}");
        }

        let matched_labels = |record: &Value| -> Vec<&str> {
            cpu_queries
                .iter()
                .filter(|(_, filters)| filters.iter().all(|item| item.matches(record)))
                .map(|(label, _)| label.as_str())
                .collect()
        };

        for (parsed, path, _) in &expected_routes {
            for variant in [path.as_str(), &format!("{path}/")] {
                let record = json!({
                    "$metadata.service": SCRIPT,
                    "cloudflare.handler_type": "fetch",
                    "url.path": variant,
                    "cpu_time_ms": 1.0,
                });
                let matched = matched_labels(&record);
                assert_eq!(
                    matched.len(),
                    1,
                    "path {variant:?} ({}) matched {matched:?} instead of one CPU query; update CPU filters in workers/api/src/cost/report.rs",
                    parsed.as_str()
                );
            }
        }

        for unmatched in [
            "/",
            "/v1/openapiXjson",
            "/v1/unknown",
            "/v1/keys/self/extra",
            "/v1/keys/self//",
            "/v1/playlists/featured/extra",
            "/V1/keys/k01",
            "/HEALTH",
        ] {
            let record = json!({
                "$metadata.service": SCRIPT,
                "cloudflare.handler_type": "fetch",
                "url.path": unmatched,
                "cpu_time_ms": 1.0,
            });
            let matched = matched_labels(&record);
            assert!(
                matched.is_empty(),
                "unmatched path {unmatched:?} matched CPU queries {matched:?}; fix CPU filters in workers/api/src/cost/report.rs"
            );
        }

        for handler in ["scheduled", "queue"] {
            let record = json!({
                "$metadata.service": SCRIPT,
                "cloudflare.handler_type": handler,
                "cpu_time_ms": 1.0,
            });
            assert_eq!(matched_labels(&record), vec![handler]);
        }
    }

    #[test]
    fn cpu_filters_match_generic_params_and_escape_regex_metacharacters() {
        let params =
            cpu_parameters(SCRIPT, ReportRoute::Http("/v1/items/:slug/v1+2.json")).unwrap();
        let filters = compile_filters(params["filters"].as_array().unwrap());
        let matches = |path: &str| {
            let record = json!({
                "$metadata.service": SCRIPT,
                "url.path": path,
                "cpu_time_ms": 1.0,
            });
            filters.iter().all(|item| item.matches(&record))
        };
        assert!(matches("/v1/items/abc/v1+2.json"));
        assert!(matches("/v1/items/abc/v1+2.json/"));
        assert!(!matches("/v1/items/abc/v112.json"));
        assert!(!matches("/v1/items/abc/v1+2Xjson"));
    }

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
        let tracks = &activity[&route("/v1/tracks/:id")];
        assert_eq!(tracks.invocations, 8.0);
        assert_eq!(tracks.upstream_calls, 3.0);
        assert_eq!(tracks.background_upstream_calls, 5.0);
        assert_eq!(tracks.cache_lookups, 4.0);
        assert_eq!(tracks.cache_hits, 3.0);
        assert_eq!(tracks.cache_hit_ratio, Some(0.75));
        let albums = &activity[&route("/v1/albums/:id")];
        assert_eq!(albums.background_upstream_calls, 2.0);
        assert_eq!(albums.invocations, 0.0);
        assert_eq!(albums.cache_hit_ratio, None);
        assert_eq!(activity[&ReportRoute::Queue].background_upstream_calls, 0.0);
        assert_eq!(activity[&ReportRoute::Queue].cache_hit_ratio, None);
        assert_eq!(
            activity[&ReportRoute::CredentialRefresh].upstream_calls,
            2.0
        );
    }

    #[test]
    fn canonical_routes_exclude_raw_paths() {
        assert_eq!(
            ReportRoute::parse("/v1/jobs/private-id/files/private-name"),
            None
        );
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

    #[test]
    fn daily_report_matches_cpu_paths_case_sensitively() {
        let mut telemetry = SyntheticTelemetry::new();
        telemetry.push_request(SCRIPT, "/v1/keys/k01", 220.0);
        telemetry.push_request(SCRIPT, "/health", 5.0);
        telemetry.push_request(SCRIPT, "/V1/keys/k01", 999.0);
        telemetry.push_request(SCRIPT, "/HEALTH", 999.0);
        assert_eq!(Route::from_path("/V1/keys/k01").name(), "unmatched");
        assert_eq!(Route::from_path("/HEALTH").name(), "unmatched");

        let report = telemetry.collect();
        let keys = &report[&route("/v1/keys/:id")];
        assert_eq!(keys.cpu.cpu_samples, Some(1));
        assert_eq!(keys.cpu.cpu_ms_p50, Some(220.0));
        assert_eq!(keys.cpu.cpu_ms_p95, Some(220.0));
        let health = &report[&route("/health")];
        assert_eq!(health.cpu.cpu_samples, Some(1));
        assert_eq!(health.cpu.cpu_ms_p50, Some(5.0));
        assert_eq!(report[&ReportRoute::Unmatched].invocations, 2.0);
        assert_eq!(report[&ReportRoute::Unmatched].cpu.cpu_samples, None);
    }

    #[test]
    fn daily_report_excludes_records_without_cpu_time_from_cpu_samples() {
        let mut telemetry = SyntheticTelemetry::new();
        telemetry.push_request(SCRIPT, "/v1/keys/k01", 220.0);
        telemetry.push_non_cpu_trace(SCRIPT, Some("/v1/keys/k01"), "fetch");
        telemetry.push_handler(SCRIPT, "scheduled", 12.0);
        telemetry.push_non_cpu_trace(SCRIPT, None, "scheduled");
        telemetry.push_activity_only(SCRIPT, "/health", 0);
        telemetry.push_non_cpu_trace(SCRIPT, Some("/health"), "fetch");

        let report = telemetry.collect();
        let keys = &report[&route("/v1/keys/:id")];
        assert_eq!(keys.cpu.cpu_samples, Some(1));
        assert_eq!(keys.cpu.cpu_ms_p50, Some(220.0));
        assert_eq!(keys.cpu.cpu_ms_p95, Some(220.0));
        let scheduled = &report[&ReportRoute::Scheduled];
        assert_eq!(scheduled.cpu.cpu_samples, Some(1));
        assert_eq!(scheduled.cpu.cpu_ms_p50, Some(12.0));
        let health = &report[&route("/health")];
        assert_eq!(health.cpu.cpu_samples, Some(0));
        assert_eq!(health.cpu.cpu_ms_p50, None);
        assert_eq!(health.cpu.cpu_ms_p95, None);
    }

    #[test]
    fn daily_report_collects_revalidations_across_routes_and_ignores_other_events() {
        let mut telemetry = SyntheticTelemetry::new();
        telemetry.push_request(SCRIPT, "/v1/tracks/1", 10.0);
        telemetry.push_request(SCRIPT, "/v1/albums/2", 20.0);
        telemetry.push_event_with_upstream_calls(SCRIPT, REVALIDATE_EVENT, "/v1/tracks/:id", 2);
        telemetry.push_event_with_upstream_calls(SCRIPT, REVALIDATE_EVENT, "/v1/tracks/:id", 3);
        telemetry.push_event_with_upstream_calls(SCRIPT, REVALIDATE_EVENT, "/v1/albums/:id", 4);
        telemetry.push_event_with_upstream_calls(SCRIPT, REVALIDATE_EVENT, "/v1/artists/:id", 1);
        telemetry.push_event_with_upstream_calls(SCRIPT, "other_event", "/v1/tracks/:id", 99);
        telemetry.push_event_with_upstream_calls(
            "other-worker",
            REVALIDATE_EVENT,
            "/v1/tracks/:id",
            50,
        );

        let report = telemetry.collect();
        assert_eq!(
            report[&route("/v1/tracks/:id")].background_upstream_calls,
            5.0
        );
        assert_eq!(
            report[&route("/v1/albums/:id")].background_upstream_calls,
            4.0
        );
        assert_eq!(
            report[&route("/v1/artists/:id")].background_upstream_calls,
            1.0
        );
    }
}
