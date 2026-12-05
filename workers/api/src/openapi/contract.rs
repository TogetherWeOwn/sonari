//! Test-only strict view of the published spec. Every documented object is closed so a
//! response that adds, drops or retypes a field fails, while the published document stays
//! open for additive changes on the caller side.

use std::sync::LazyLock;

use serde_json::{Map, Value};

static COMPONENTS: LazyLock<Value> = LazyLock::new(|| {
    let mut spec = super::document("Example").unwrap();
    let source = spec.clone();
    flatten_all_of(&mut spec, &source);
    close_objects(&mut spec);
    spec
});

fn resolve<'a>(spec: &'a Value, schema: &'a Value) -> &'a Value {
    match schema["$ref"].as_str() {
        Some(reference) => resolve(
            spec,
            spec.pointer(reference.strip_prefix('#').unwrap())
                .unwrap_or_else(|| panic!("unresolved {reference}")),
        ),
        None => schema,
    }
}

/// Merges `allOf` object parts so closing each object cannot reject a sibling part's fields.
fn flatten_all_of(node: &mut Value, spec: &Value) {
    match node {
        Value::Object(object) => {
            if let Some(Value::Array(parts)) = object.remove("allOf") {
                let mut properties = Map::new();
                let mut required = Vec::new();
                for part in &parts {
                    let mut part = resolve(spec, part).clone();
                    flatten_all_of(&mut part, spec);
                    assert_eq!(part["type"], "object", "allOf parts must be objects");
                    assert!(part.get("additionalProperties").is_none());
                    properties.extend(part["properties"].as_object().unwrap().clone());
                    required.extend(part["required"].as_array().cloned().unwrap_or_default());
                }
                object.insert("type".into(), "object".into());
                object.insert("properties".into(), properties.into());
                object.insert("required".into(), required.into());
            }
            object
                .values_mut()
                .for_each(|value| flatten_all_of(value, spec));
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|value| flatten_all_of(value, spec)),
        _ => {}
    }
}

fn close_objects(node: &mut Value) {
    match node {
        Value::Object(object) => {
            let object_type = match object.get("type") {
                Some(Value::String(kind)) => kind == "object",
                Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "object"),
                _ => false,
            };
            if object_type
                && object.get("properties").is_some_and(Value::is_object)
                && !object.contains_key("additionalProperties")
            {
                object.insert("additionalProperties".into(), false.into());
            }
            object.values_mut().for_each(close_objects);
        }
        Value::Array(items) => items.iter_mut().for_each(close_objects),
        _ => {}
    }
}

/// Fails unless `body` is exactly what the spec documents for this operation's JSON response.
pub(crate) fn assert_response(method: &str, path: &str, status: u16, body: &Value) {
    let spec = &*COMPONENTS;
    let operation = &spec["paths"][path][method];
    assert!(operation.is_object(), "{method} {path} is not documented");
    let response = resolve(spec, &operation["responses"][status.to_string()]);
    let schema = &response["content"]["application/json"]["schema"];
    assert!(
        schema.is_object(),
        "{method} {path} {status} documents no JSON body"
    );
    let mut root = schema.clone();
    root["$schema"] = "https://json-schema.org/draft/2020-12/schema".into();
    root["components"] = spec["components"].clone();
    let validator = jsonschema::options()
        .should_validate_formats(true)
        .build(&root)
        .unwrap_or_else(|error| panic!("{method} {path} {status} schema: {error}"));
    let errors: Vec<_> = validator
        .iter_errors(body)
        .map(|error| format!("{} at {}", error, error.instance_path()))
        .collect();
    assert!(
        errors.is_empty(),
        "{method} {path} {status} drifted from the spec:\n{}\nbody: {body:#}",
        errors.join("\n")
    );
}
