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
            let (access, denial) = match route.access() {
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
                assert!(
                    operation.get("security").is_none(),
                    "{template} must inherit bearer auth"
                );
            }
        }
    }

    #[test]
    fn openapi_error_codes_and_http_statuses_match_the_worker() {
        let spec = document("Example").unwrap();
        let catalog = spec["x-error-codes"].as_object().unwrap();
        let mut published = BTreeSet::new();
        for (code, error) in catalog {
            let meaning = error["meaning"].as_str().unwrap();
            assert!(!meaning.trim().is_empty(), "{code}");
            let statuses = error["statuses"].as_array().unwrap();
            assert!(!statuses.is_empty(), "{code}");
            for status in statuses {
                let status = u16::try_from(status.as_u64().unwrap()).unwrap();
                assert!(published.insert((code.as_str(), status)), "{code} {status}");
            }
        }
        let implemented: BTreeSet<_> = ApiError::CATALOG.iter().copied().collect();
        assert_eq!(
            implemented.len(),
            ApiError::CATALOG.len(),
            "duplicate error code and status pair"
        );
        assert_eq!(published, implemented);
        assert_eq!(
            spec["components"]["schemas"]["ApiError"]["properties"]["error"]["enum"],
            serde_json::json!(catalog.keys().collect::<Vec<_>>())
        );
    }
}
