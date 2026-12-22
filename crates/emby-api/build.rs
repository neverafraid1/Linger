use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
};

use serde_json::Value;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("manifest directory"));
    let openapi_path = manifest_dir.join("../..").join("openapi.json");
    println!("cargo:rerun-if-changed={}", openapi_path.display());

    let source = fs::read_to_string(&openapi_path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", openapi_path.display()));
    let openapi: Value = serde_json::from_str(&source)
        .unwrap_or_else(|error| panic!("cannot parse {}: {error}", openapi_path.display()));
    let output_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let generated = render_boolean_query_routes(&openapi);
    let output_path = output_dir.join("openapi_boolean_query_routes.rs");
    fs::write(output_path, generated).expect("write generated OpenAPI boolean query routes");

    let generated = render_integer_query_routes(&openapi);
    let output_path = output_dir.join("openapi_integer_query_routes.rs");
    fs::write(output_path, generated).expect("write generated OpenAPI integer query routes");

    let generated = render_query_parameter_names(&openapi);
    let output_path = output_dir.join("openapi_query_parameter_names.rs");
    fs::write(output_path, generated).expect("write generated OpenAPI query parameter names");

    let routes_dir = manifest_dir.join("src").join("routes");
    let generated = render_registered_api_routes(&routes_dir);
    let output_path = output_dir.join("registered_api_routes.rs");
    fs::write(output_path, generated).expect("write generated registered API routes");

    // Strip excluded paths and minify the OpenAPI document at build time so
    // the server binary serves static bytes directly without a 3.4 MB runtime
    // parse + duplicate heap allocation.
    let mut public_openapi = openapi;
    if let Some(paths) = public_openapi
        .get_mut("paths")
        .and_then(Value::as_object_mut)
    {
        for excluded in [
            "/Items/{Id}/ClearChapterImage",
            "/Items/{Id}/ClearIntro",
            "/Items/{Id}/ClearMediaInfo",
            "/Items/{Id}/DeletePerson",
            "/Items/{ItemId}/Lock",
            "/Library/VirtualFolders/Copy",
        ] {
            paths.remove(excluded);
        }
    }
    let minified =
        serde_json::to_string(&public_openapi).expect("serialize minified OpenAPI document");
    fs::write(output_dir.join("openapi_public.json"), minified)
        .expect("write minified public OpenAPI document");
}

fn render_boolean_query_routes(openapi: &Value) -> String {
    let mut routes = Vec::new();
    let components = openapi
        .pointer("/components/parameters")
        .and_then(Value::as_object);

    for (path, path_item) in openapi
        .pointer("/paths")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let path_parameters = path_item
            .get("parameters")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for (method, operation) in path_item
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(method, _)| is_http_method(method))
        {
            let mut names = BTreeSet::new();
            for parameter in path_parameters.clone().chain(
                operation
                    .get("parameters")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten(),
            ) {
                let parameter = resolve_parameter(parameter, components);
                if parameter.get("in").and_then(Value::as_str) != Some("query")
                    || parameter.pointer("/schema/type").and_then(Value::as_str) != Some("boolean")
                {
                    continue;
                }
                if let Some(name) = parameter.get("name").and_then(Value::as_str) {
                    names.insert(name);
                }
            }
            if !names.is_empty() {
                routes.push((method.to_ascii_uppercase(), path.clone(), names));
            }
        }
    }

    routes.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let mut output =
        String::from("// @generated from openapi.json by build.rs. Do not edit manually.\n");
    output.push_str("const OPENAPI_BOOLEAN_QUERY_ROUTES: &[BooleanQueryRoute] = &[\n");
    for (method, path, names) in routes {
        output.push_str("    BooleanQueryRoute { method: ");
        output.push_str(&format!("{method:?}"));
        output.push_str(", shape: ");
        output.push_str(&format!("{:?}", route_shape(&path)));
        output.push_str(", parameters: &[\n");
        for name in names {
            output.push_str("        ");
            output.push_str(&format!("{name:?}"));
            output.push_str(",\n");
        }
        output.push_str("    ] },\n");
    }
    output.push_str("];\n");
    output
}

fn render_integer_query_routes(openapi: &Value) -> String {
    let mut routes = Vec::new();
    let components = openapi
        .pointer("/components/parameters")
        .and_then(Value::as_object);

    for (path, path_item) in openapi
        .pointer("/paths")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let path_parameters = path_item
            .get("parameters")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for (method, operation) in path_item
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(method, _)| is_http_method(method))
        {
            let mut parameters = BTreeSet::new();
            for parameter in path_parameters.clone().chain(
                operation
                    .get("parameters")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten(),
            ) {
                let parameter = resolve_parameter(parameter, components);
                if parameter.get("in").and_then(Value::as_str) != Some("query")
                    || parameter.pointer("/schema/type").and_then(Value::as_str) != Some("integer")
                {
                    continue;
                }
                let Some(name) = parameter.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let kind = match parameter.pointer("/schema/format").and_then(Value::as_str) {
                    Some("int64") => "Int64",
                    _ => "Int32",
                };
                parameters.insert((name, kind));
            }
            if !parameters.is_empty() {
                routes.push((method.to_ascii_uppercase(), path.clone(), parameters));
            }
        }
    }

    routes.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let mut output =
        String::from("// @generated from openapi.json by build.rs. Do not edit manually.\n");
    output.push_str("const OPENAPI_INTEGER_QUERY_ROUTES: &[IntegerQueryRoute] = &[\n");
    for (method, path, parameters) in routes {
        output.push_str("    IntegerQueryRoute { method: ");
        output.push_str(&format!("{method:?}"));
        output.push_str(", shape: ");
        output.push_str(&format!("{:?}", route_shape(&path)));
        output.push_str(", parameters: &[\n");
        for (name, kind) in parameters {
            output.push_str("        IntegerQueryParameter { name: ");
            output.push_str(&format!("{name:?}"));
            output.push_str(", kind: IntegerQueryKind::");
            output.push_str(kind);
            output.push_str(" },\n");
        }
        output.push_str("    ] },\n");
    }
    output.push_str("];\n");
    output
}

fn render_query_parameter_names(openapi: &Value) -> String {
    let mut names = BTreeMap::<String, String>::new();
    let components = openapi
        .pointer("/components/parameters")
        .and_then(Value::as_object);

    for (_path, path_item) in openapi
        .pointer("/paths")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let path_parameters = path_item
            .get("parameters")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for (_method, operation) in path_item
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(method, _)| is_http_method(method))
        {
            for parameter in path_parameters.clone().chain(
                operation
                    .get("parameters")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten(),
            ) {
                let parameter = resolve_parameter(parameter, components);
                if parameter.get("in").and_then(Value::as_str) != Some("query") {
                    continue;
                }
                if let Some(name) = parameter.get("name").and_then(Value::as_str) {
                    names
                        .entry(name.to_ascii_lowercase())
                        .or_insert_with(|| name.to_string());
                }
            }
        }
    }

    let mut output =
        String::from("// @generated from openapi.json by build.rs. Do not edit manually.\n");
    output.push_str("const OPENAPI_QUERY_PARAMETER_NAMES: &[(&str, &str)] = &[\n");
    for (lower, canonical) in names {
        output.push_str(&format!("    ({lower:?}, {canonical:?}),\n"));
    }
    output.push_str("];\n");
    output
}

fn resolve_parameter<'a>(
    parameter: &'a Value,
    components: Option<&'a serde_json::Map<String, Value>>,
) -> &'a Value {
    let Some(reference) = parameter.get("$ref").and_then(Value::as_str) else {
        return parameter;
    };
    let Some(name) = reference.strip_prefix("#/components/parameters/") else {
        return parameter;
    };
    components
        .and_then(|parameters| parameters.get(name))
        .unwrap_or(parameter)
}

fn is_http_method(value: &str) -> bool {
    matches!(
        value,
        "get" | "put" | "post" | "delete" | "options" | "head" | "patch" | "trace"
    )
}

fn route_shape(path: &str) -> String {
    let mut shape = String::with_capacity(path.len());
    let mut chars = path.trim_end_matches('/').chars();
    while let Some(ch) = chars.next() {
        if ch != '{' {
            shape.push(ch);
            continue;
        }
        shape.push_str("{}");
        for placeholder in chars.by_ref() {
            if placeholder == '}' {
                break;
            }
        }
    }
    shape
}

fn render_registered_api_routes(routes_dir: &Path) -> String {
    let mut files = Vec::new();
    collect_route_source_files(routes_dir, &mut files);
    files.sort();

    // Deduplicate case-insensitively while preferring the PascalCase canonical
    // route (e.g. `/Videos/{id}/stream` over `/videos/{id}/stream`).
    let mut canonical_by_lower: BTreeMap<String, String> = BTreeMap::new();
    for file in files {
        println!("cargo:rerun-if-changed={}", file.display());
        let source = fs::read_to_string(&file)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", file.display()));
        for route in extract_route_literals(&source) {
            let key = route.to_ascii_lowercase();
            canonical_by_lower
                .entry(key)
                .and_modify(|existing| {
                    if prefer_canonical_route(&route, existing) {
                        *existing = route.clone();
                    }
                })
                .or_insert(route);
        }
    }

    let mut routes: Vec<String> = canonical_by_lower.into_values().collect();
    routes.sort();

    let mut output =
        String::from("// @generated from src/routes by build.rs. Do not edit manually.\n");
    output.push_str("const REGISTERED_API_ROUTES: &[&str] = &[\n");
    for route in routes {
        output.push_str("    ");
        output.push_str(&format!("{route:?}"));
        output.push_str(",\n");
    }
    output.push_str("];\n");
    output
}

fn collect_route_source_files(dir: &Path, out: &mut Vec<PathBuf>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    let entries = fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("cannot read directory {}: {error}", dir.display()));
    for entry in entries {
        let entry = entry.expect("directory entry");
        let path = entry.path();
        if path.is_dir() {
            collect_route_source_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs")
            && path.file_name().and_then(|name| name.to_str()) != Some("tests.rs")
        {
            out.push(path);
        }
    }
}

fn extract_route_literals(source: &str) -> Vec<String> {
    // Exclude trailing inline `#[cfg(test)] mod ... {` blocks, while keeping
    // files that declare `#[cfg(test)] mod tests;` or test-only imports at top.
    let active = strip_inline_test_module(source);
    let cleaned = strip_line_comments(active);
    let bytes = cleaned.as_bytes();
    let mut routes = Vec::new();
    let mut index = 0;

    while let Some(offset) = cleaned[index..].find(".route(") {
        let mut cursor = index + offset + ".route(".len();
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor < bytes.len() && bytes[cursor] == b'"' {
            cursor += 1;
            let start = cursor;
            while cursor < bytes.len() && bytes[cursor] != b'"' {
                if bytes[cursor] == b'\\' {
                    cursor += 2;
                } else {
                    cursor += 1;
                }
            }
            if cursor < bytes.len() {
                let candidate = &cleaned[start..cursor];
                if candidate.starts_with('/') {
                    routes.push(candidate.to_string());
                }
            }
        }
        index = cursor.max(index + offset + 1);
    }

    routes
}

fn strip_inline_test_module(source: &str) -> &str {
    let mut search_from = 0;
    while let Some(offset) = source[search_from..].find("#[cfg(test)]") {
        let pos = search_from + offset;
        let after = source[pos + "#[cfg(test)]".len()..].trim_start();
        if let Some(after_mod) = after.strip_prefix("mod ") {
            let line_end = after_mod.find('\n').unwrap_or(after_mod.len());
            if after_mod[..line_end].contains('{') {
                return &source[..pos];
            }
        }
        search_from = pos + "#[cfg(test)]".len();
    }
    source
}

fn strip_line_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    for line in source.lines() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with("//") {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

fn prefer_canonical_route(candidate: &str, existing: &str) -> bool {
    let candidate_upper = candidate.bytes().filter(u8::is_ascii_uppercase).count();
    let existing_upper = existing.bytes().filter(u8::is_ascii_uppercase).count();
    candidate_upper > existing_upper || (candidate_upper == existing_upper && candidate < existing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_query_boolean_routes_only() {
        let openapi = serde_json::json!({
            "paths": {
                "/Items": {
                    "get": {
                        "parameters": [
                            { "in": "query", "name": "IsFolder", "schema": { "type": "boolean" } },
                            { "in": "query", "name": "Limit", "schema": { "type": "integer" } }
                        ]
                    }
                }
            }
        });
        let output = render_boolean_query_routes(&openapi);
        assert!(output.contains("IsFolder"));
        assert!(!output.contains("Limit"));
    }

    #[test]
    fn renders_integer_query_routes_with_their_wire_width() {
        let openapi = serde_json::json!({
            "paths": {
                "/Items": {
                    "get": {
                        "parameters": [
                            { "in": "query", "name": "Limit", "schema": { "type": "integer", "format": "int32" } },
                            { "in": "query", "name": "PositionTicks", "schema": { "type": "integer", "format": "int64" } },
                            { "in": "query", "name": "Recursive", "schema": { "type": "boolean" } }
                        ]
                    }
                }
            }
        });
        let output = render_integer_query_routes(&openapi);
        assert!(output.contains("Limit"));
        assert!(output.contains("IntegerQueryKind::Int32"));
        assert!(output.contains("PositionTicks"));
        assert!(output.contains("IntegerQueryKind::Int64"));
        assert!(!output.contains("Recursive"));
    }

    #[test]
    fn route_shapes_ignore_placeholder_names_but_keep_literal_segments() {
        assert_eq!(
            route_shape("/Videos/{Id}/stream.{Container}"),
            "/Videos/{}/stream.{}"
        );
        assert_ne!(route_shape("/Videos/{Id}/AdditionalParts"), "/Videos/{}/{}");
    }
}
