use serde_json::Value;
use worker::Response;

use crate::ApiError;

const SPEC: &str = include_str!("../openapi.json");

fn document(title: &str) -> serde_json::Result<Value> {
    let mut document: Value = serde_json::from_str(SPEC)?;
    document["info"]["title"] = title.into();
    Ok(document)
}

pub(crate) fn response(title: &str) -> Result<Response, ApiError> {
    let document = document(title).map_err(|_| ApiError::INTERNAL)?;
    Response::from_json(&document).map_err(|_| ApiError::INTERNAL)
}

#[cfg(test)]
pub(crate) mod contract;
#[cfg(test)]
mod drift;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use crate::routes::{Access, Route};

    use super::*;

    #[test]
    fn openapi_paths_methods_and_access_match_the_router() {
        let spec = document("Example \"catalog\"").unwrap();
        assert_eq!(spec["openapi"], "3.1.0");
        assert_eq!(spec["info"]["title"], "Example \"catalog\"");
        assert_eq!(spec["security"], serde_json::json!([{"bearerAuth": []}]));
        let paths = spec["paths"].as_object().unwrap();
        let routes: BTreeSet<_> = Route::templates().iter().copied().collect();
        assert_eq!(routes.len(), Route::templates().len(), "duplicate route");
        assert_eq!(
            paths.keys().map(String::as_str).collect::<BTreeSet<_>>(),
            routes
        );

        for template in routes {
            let path = template
                .replace("{id}", "__example_id__")
                .replace("{name}", "file.flac");
            let route = Route::from_path(&path);
            assert_eq!(
                route
                    .name()
                    .replace(":id", "{id}")
                    .replace(":name", "{name}"),
                template
            );
            let operations = paths[template].as_object().unwrap();
            let methods: BTreeSet<_> = route
                .methods()
                .iter()
                .map(|method| method.to_ascii_lowercase())
                .collect();
            assert_eq!(
                operations.keys().cloned().collect::<BTreeSet<_>>(),
                methods,
                "{template}"
            );
            if matches!(route, Route::Entity(..)) {
                let url = worker::Url::parse(&format!("https://example.test{path}")).unwrap();
                let (call, _) = route
                    .call(&url)
                    .unwrap_or_else(|error| panic!("{template}: {}", error.code()));
                let paged = call.args.contains_key("extra");
                let parameters = operations["get"]["parameters"].as_array().unwrap();
                for name in ["limit", "offset"] {
                    let published = parameters
                        .iter()
                        .map(|parameter| contract::resolve(&spec, parameter))
                        .any(|parameter| parameter["in"] == "query" && parameter["name"] == name);
                    assert_eq!(
                        published, paged,
                        "openapi.json must list {name} on {template} exactly when it requests an embedded list"
                    );
                }
            }
            let (access, denial) = match route.access() {
                Access::Public => ("public", "405"),
                Access::AnyKey => ("any-key", "401"),
                Access::Catalog => ("catalog", "401"),
                Access::Owner => ("owner", "403"),
                Access::Download => ("download", "403"),
            };
            for method in methods {
                let operation = &operations[&method];
                assert_eq!(operation["x-access"], access, "{template}");
                if method == "head" {
                    let denied = &operation["responses"][denial];
                    assert_eq!(
                        denied["headers"]["X-Error-Code"]["$ref"],
                        "#/components/headers/JobFileErrorCode",
                        "{template} must document the HEAD error code header"
                    );
                    for response in operation["responses"].as_object().unwrap().values() {
                        assert!(
                            response.get("content").is_none(),
                            "{template} HEAD is bodyless"
                        );
                    }
                } else {
                    assert_eq!(
                        operation["responses"][denial]["$ref"],
                        format!("#/components/responses/Error{denial}"),
                        "{template} must document the route's authentication failure"
                    );
                }
                if route.access() == Access::Public {
                    assert_eq!(operation["security"], serde_json::json!([]));
                } else {
                    assert!(
                        operation.get("security").is_none(),
                        "{template} must inherit bearer auth"
                    );
                }
            }
        }
    }

    #[test]
    fn match_batch_publishes_the_single_lookup_result_and_item_errors() {
        let spec = document("Example").unwrap();
        let schemas = &spec["components"]["schemas"];
        let paths = &spec["paths"];
        let result = &paths["/v1/match"]["get"]["responses"]["200"]["content"]["application/json"]
            ["schema"]["$ref"];
        let outcomes = &schemas["MatchBatchResult"]["properties"]["items"]["items"]["oneOf"];
        assert_eq!(&outcomes[0]["$ref"], result);
        assert_eq!(
            outcomes[1]["$ref"],
            "#/components/schemas/MatchBatchItemError"
        );
        let inputs = &schemas["MatchBatchRequest"]["properties"]["items"];
        assert_eq!(inputs["minItems"], 1);
        assert_eq!(inputs["maxItems"], 50);
        assert_eq!(
            inputs["items"]["$ref"],
            "#/components/schemas/MatchBatchLookup"
        );

        let properties = &schemas["MatchBatchLookup"]["properties"];
        let parameters = paths["/v1/match"]["get"]["parameters"].as_array().unwrap();
        for option in ["limit", "duration", "explicit"] {
            let single = parameters
                .iter()
                .find(|parameter| parameter["name"] == option)
                .unwrap();
            let mut batch = properties[option].as_object().unwrap().clone();
            batch.remove("description");
            assert_eq!(
                serde_json::Value::Object(batch),
                single["schema"],
                "{option}"
            );
        }

        let typescript = include_str!("../match-contract.ts");
        let (_, error_types) = typescript
            .split_once("export type MatchBatchItemErrorCode =")
            .unwrap();
        let codes: BTreeSet<_> = error_types
            .split(';')
            .next()
            .unwrap()
            .split('"')
            .skip(1)
            .step_by(2)
            .collect();
        let published: BTreeSet<_> = schemas["MatchBatchItemError"]["properties"]["error"]
            ["properties"]["code"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|code| code.as_str().unwrap())
            .collect();
        assert_eq!(codes, published);
        for code in codes {
            assert!(spec["x-error-codes"].get(code).is_some(), "{code}");
        }
        let http_error = &schemas["ApiError"]["properties"]["error"];
        let item_error = &schemas["MatchBatchItemError"]["properties"]["error"];
        assert_eq!(item_error["required"], http_error["required"]);
        for field in ["message", "request_id"] {
            assert_eq!(
                item_error["properties"][field],
                http_error["properties"][field]
            );
        }
    }

    #[test]
    fn job_contract_unions_match_the_openapi_enums() {
        let spec = document("Example").unwrap();
        let typescript = include_str!("../job-contract.ts");
        let unions: [(&str, &[&str]); 5] = [
            (
                "JobQuality",
                &[
                    "JobSummary/properties/quality",
                    "JobRequest/properties/quality/anyOf/0",
                    "JobRequest/properties/quality/anyOf/1",
                ],
            ),
            (
                "JobStatus",
                &["JobSummary/properties/status", "JobFiles/properties/status"],
            ),
            (
                "JobKind",
                &["JobSummary/properties/type", "JobRequest/properties/type"],
            ),
            (
                "JobPriority",
                &[
                    "JobSummary/properties/priority",
                    "JobRequest/properties/priority/anyOf/0",
                ],
            ),
            (
                "TaskStatus",
                &[
                    "Job/allOf/1/properties/tracks/items/properties/status",
                    "Job/allOf/1/properties/assets/items/properties/status",
                ],
            ),
        ];
        for (name, pointers) in unions {
            let (_, union) = typescript
                .split_once(&format!("type {name} = "))
                .unwrap_or_else(|| panic!("job-contract.ts has no type {name}"));
            let union: BTreeSet<_> = union
                .lines()
                .next()
                .unwrap()
                .split('|')
                .map(|value| value.trim().trim_matches('\'').to_owned())
                .collect();
            for pointer in pointers {
                let published: BTreeSet<_> = spec
                    .pointer(&format!("/components/schemas/{pointer}/enum"))
                    .and_then(Value::as_array)
                    .unwrap_or_else(|| panic!("openapi.json has no enum at {pointer}"))
                    .iter()
                    .map(|value| {
                        value
                            .as_str()
                            .map_or_else(|| value.to_string(), str::to_owned)
                    })
                    .collect();
                assert_eq!(
                    union, published,
                    "job-contract.ts {name} and openapi.json {pointer} must change together"
                );
            }
        }

        for path in ["/v1/jobs", "/v1/jobs/{id}/retry"] {
            let (_, operation) = typescript
                .split_once(&format!("'{path}': {{"))
                .unwrap_or_else(|| panic!("job-contract.ts has no {path}"));
            let operation = operation.split("\n  }\n").next().unwrap();
            // Job creation and retry can return every code published with these statuses.
            for status in [422, 429] {
                let returned = &spec["paths"][path]["post"]["responses"][status.to_string()];
                let published: BTreeSet<_> = spec["x-error-codes"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(_, error)| {
                        !returned.is_null()
                            && error["statuses"]
                                .as_array()
                                .unwrap()
                                .contains(&status.into())
                    })
                    .map(|(code, _)| code.as_str())
                    .collect();
                let listed: BTreeSet<_> = operation
                    .split_once(&format!("{status}: JobApiError<"))
                    .and_then(|(_, codes)| codes.split('>').next())
                    .unwrap_or_default()
                    .split('\'')
                    .skip(1)
                    .step_by(2)
                    .collect();
                assert_eq!(
                    listed, published,
                    "job-contract.ts {path} must list the {status} codes in openapi.json x-error-codes"
                );
            }
        }
    }

    #[test]
    fn every_worker_error_matches_the_openapi_contract() {
        let spec = document("Example").unwrap();
        let catalog = spec["x-error-codes"].as_object().unwrap();
        let mut published = BTreeSet::new();
        for (code, error) in catalog {
            let statuses = error["statuses"].as_array().unwrap();
            assert!(!statuses.is_empty(), "{code}");
            for status in statuses {
                let status = u16::try_from(status.as_u64().unwrap()).unwrap();
                assert!(published.insert((code.as_str(), status)), "{code} {status}");
            }
        }
        let schema = &spec["components"]["schemas"]["ApiError"];
        let codes = serde_json::json!(catalog.keys().collect::<Vec<_>>());
        assert_eq!(
            schema,
            &serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["error"],
                "properties": {
                    "error": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["code", "message", "retryable", "request_id"],
                        "properties": {
                            "code": {"type": "string", "enum": codes},
                            "message": {"type": "string", "minLength": 1},
                            "retryable": {"type": "boolean"},
                            "request_id": {"type": "string", "minLength": 1},
                            "restriction": {
                                "type": "string",
                                "pattern": "^(TrackRestrictedBy[A-Za-z]{1,48}|TrackNotStreamable)$",
                                "description": "Present only with track_restricted when the store named its reason, for example TrackRestrictedByTerritory or TrackRestrictedByFormat."
                            }
                        }
                    }
                }
            })
        );
        let mut implemented = BTreeSet::new();
        for error in ApiError::CATALOG {
            let code = error.code();
            let status = error.status();
            let entry = &catalog[code];
            assert!(implemented.insert((code, status)), "{code} {status}");
            assert!(!entry["meaning"].as_str().unwrap().trim().is_empty());
            assert!(entry["retryable"].is_boolean());
            assert_eq!(
                error.body("contract-request"),
                serde_json::json!({
                    "error": {
                        "code": code,
                        "message": entry["meaning"],
                        "retryable": entry["retryable"],
                        "request_id": "contract-request",
                    },
                }),
                "{code} {status}"
            );
            if matches!(status, 429 | 503) {
                assert!(error.retry_after_header().is_some_and(|delay| delay > 0));
            }
        }
        assert_eq!(published, implemented);
    }

    #[test]
    fn openapi_route_errors_use_the_shared_contract() {
        let spec = document("Example").unwrap();
        for (path, operations) in spec["paths"].as_object().unwrap() {
            for (method, operation) in operations.as_object().unwrap() {
                for (status, response) in operation["responses"].as_object().unwrap() {
                    if !status.starts_with(['4', '5']) {
                        continue;
                    }
                    let resolve = |value: &Value| {
                        value["$ref"]
                            .as_str()
                            .map(|reference| {
                                spec.pointer(reference.strip_prefix('#').unwrap())
                                    .unwrap()
                                    .clone()
                            })
                            .unwrap_or_else(|| value.clone())
                    };
                    let response = resolve(response);
                    let headers = &response["headers"];
                    assert_eq!(
                        headers["X-Request-Id"]["$ref"], "#/components/headers/RequestId",
                        "{method} {path} {status}",
                    );
                    if method == "head" {
                        assert_eq!(
                            headers["X-Error-Code"]["$ref"],
                            "#/components/headers/JobFileErrorCode"
                        );
                        assert!(response.get("content").is_none());
                    } else {
                        assert_eq!(
                            response["content"]["application/json"]["schema"]["$ref"],
                            "#/components/schemas/ApiError",
                            "{method} {path} {status}",
                        );
                    }
                    if matches!(status.as_str(), "429" | "503") {
                        assert_eq!(resolve(&headers["Retry-After"])["required"], true);
                    }
                }
            }
        }
    }
}
