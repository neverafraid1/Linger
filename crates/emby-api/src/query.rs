use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Deserializer, de};

use axum::{
    body::Body,
    extract::MatchedPath,
    http::{Method, Request, StatusCode, uri::PathAndQuery},
    middleware::Next,
    response::{IntoResponse, Response},
};
use emby_core::error::AppError;

struct BooleanQueryRoute {
    method: &'static str,
    shape: &'static str,
    parameters: &'static [&'static str],
}

include!(concat!(env!("OUT_DIR"), "/openapi_boolean_query_routes.rs"));

#[derive(Clone, Copy)]
enum IntegerQueryKind {
    Int32,
    Int64,
}

#[derive(Clone, Copy)]
struct IntegerQueryParameter {
    name: &'static str,
    kind: IntegerQueryKind,
}

struct IntegerQueryRoute {
    method: &'static str,
    shape: &'static str,
    parameters: &'static [IntegerQueryParameter],
}

include!(concat!(env!("OUT_DIR"), "/openapi_integer_query_routes.rs"));

include!(concat!(
    env!("OUT_DIR"),
    "/openapi_query_parameter_names.rs"
));

// Emby/Linlang query parameter names not enumerated individually on every
// OpenAPI operation (sorted by ASCII-lowercase key).
const EXTRA_CANONICAL_QUERY_NAMES: &[(&str, &str)] = &[
    ("apikey", "ApiKey"),
    ("deviceid", "DeviceId"),
    ("enablemultipartformdata", "EnableMultipartFormData"),
    ("enabletotalrecordcount", "EnableTotalRecordCount"),
    ("hide", "Hide"),
    ("is4k", "Is4K"),
    ("libraryid", "LibraryId"),
    ("list_item_ids", "ListItemIds"),
];

// The generated table covers documented query parameters. These entries appear
// in Emby's shared `BaseItemsRequest` schema rather than the individual
// operations, but the real server parses them on these routes.
const IMPLEMENTED_BOOLEAN_QUERY_ROUTES: &[BooleanQueryRoute] = &[
    BooleanQueryRoute {
        method: "GET",
        shape: "/Items",
        parameters: &["EnableTotalRecordCount"],
    },
    BooleanQueryRoute {
        method: "GET",
        shape: "/Items/Prefixes",
        parameters: &["EnableTotalRecordCount"],
    },
    BooleanQueryRoute {
        method: "GET",
        shape: "/Users/{}/Items",
        parameters: &["EnableTotalRecordCount"],
    },
    BooleanQueryRoute {
        method: "GET",
        shape: "/Users/{}/Items/Resume",
        parameters: &["EnableTotalRecordCount"],
    },
    BooleanQueryRoute {
        method: "GET",
        shape: "/Users/{}/Suggestions",
        parameters: &["EnableTotalRecordCount"],
    },
    BooleanQueryRoute {
        method: "POST",
        shape: "/Items/{}/RemoteImages/Download",
        parameters: &["Wait"],
    },
    BooleanQueryRoute {
        method: "POST",
        shape: "/Items/{}/PlaybackInfo",
        parameters: &[
            "EnableDirectPlay",
            "EnableDirectStream",
            "EnableTranscoding",
        ],
    },
    BooleanQueryRoute {
        method: "GET",
        shape: "/Webhooks/Sample",
        parameters: &["EnableMultipartFormData"],
    },
];

/// Emby treats query parameters without a value as if they were omitted.
/// Axum's serde extractor otherwise rejects values such as `Limit&Recursive`.
pub async fn omit_empty_query_parameters(mut request: Request<Body>, next: Next) -> Response {
    let Some(query) = request.uri().query() else {
        return next.run(request).await;
    };
    let matched_path = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_owned());
    let normalized =
        match normalize_emby_query_parameters(query, request.method(), matched_path.as_deref()) {
            Ok(query) => query,
            Err(message) => {
                return AppError::PlainText {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message,
                }
                .into_response();
            }
        };
    if normalized == query {
        return next.run(request).await;
    }

    let path_and_query = if normalized.is_empty() {
        request.uri().path().to_string()
    } else {
        format!("{}?{normalized}", request.uri().path())
    };
    if let Ok(path_and_query) = path_and_query.parse::<PathAndQuery>() {
        let mut parts = request.uri().clone().into_parts();
        parts.path_and_query = Some(path_and_query);
        if let Ok(uri) = axum::http::Uri::from_parts(parts) {
            *request.uri_mut() = uri;
        }
    }
    next.run(request).await
}

fn normalize_emby_query_parameters(
    query: &str,
    method: &Method,
    matched_path: Option<&str>,
) -> Result<String, String> {
    // ASP.NET's binder joins repeated numeric values with commas, parses
    // parameter names case-insensitively, and reports a plain-text 500 for
    // malformed or overflowing values. Validate and canonicalize those values
    // before Axum's serde extractor can turn them into a structurally different
    // 400 response.
    let route_shape = matched_path
        .map(strip_emby_route_prefix)
        .map(path_template_shape);
    let is_internal_admin_route = matched_path.is_some_and(|path| {
        path.split('/')
            .any(|segment| segment.eq_ignore_ascii_case("linlang"))
    });
    let boolean_parameters = boolean_query_parameters(method, route_shape.as_deref());
    let integer_parameters = integer_query_parameters(method, route_shape.as_deref());
    let normalized_integers = normalized_integer_query_parameters(query, &integer_parameters)?;
    let mut values = Vec::<String>::new();
    let mut seen_boolean_names = HashSet::new();
    let mut seen_integer_names = HashSet::new();
    let mut seen_canonical_positions = HashMap::<&'static str, usize>::new();

    for part in query.split('&') {
        let Some((raw_name, raw_value)) = part.split_once('=') else {
            continue;
        };
        if raw_name.is_empty() {
            continue;
        }

        let name = decode_form_component(raw_name);
        if raw_value.is_empty() {
            continue;
        }
        if let Some(parameter) = canonical_integer_query_parameter(&integer_parameters, &name) {
            if seen_integer_names.insert(parameter.name)
                && let Some(value) = normalized_integers.get(parameter.name)
            {
                values.push(format!("{}={value}", parameter.name));
            }
            continue;
        }
        let Some(canonical_name) = canonical_boolean_query_parameter(&boolean_parameters, &name)
        else {
            if !is_internal_admin_route
                && let Some(canonical_name) = canonical_query_parameter_name(&name)
            {
                if let Some(&pos) = seen_canonical_positions.get(canonical_name) {
                    // Auth tokens (`ApiKey`) must never be comma-joined into
                    // `token,token` when clients send both `api_key` and `ApiKey`.
                    if canonical_name != "ApiKey" {
                        // Emby's ASP.NET model binder joins repeated string query
                        // parameters with commas regardless of key casing.
                        values[pos].push(',');
                        values[pos].push_str(raw_value);
                    }
                } else {
                    seen_canonical_positions.insert(canonical_name, values.len());
                    values.push(format!("{canonical_name}={raw_value}"));
                }
            } else {
                values.push(part.to_string());
            }
            continue;
        };

        // Emby ignores empty values and keeps the first remaining duplicate,
        // even when the names use different casing.
        if !seen_boolean_names.insert(canonical_name) {
            continue;
        }

        let value = decode_form_component(raw_value);
        let normalized = if value.trim().eq_ignore_ascii_case("true") {
            "true"
        } else if value.trim().eq_ignore_ascii_case("false") {
            "false"
        } else {
            return Err(format!(
                "String '{value}' was not recognized as a valid Boolean."
            ));
        };
        values.push(format!("{canonical_name}={normalized}"));
    }

    Ok(values.join("&"))
}

fn normalized_integer_query_parameters(
    query: &str,
    parameters: &[IntegerQueryParameter],
) -> Result<HashMap<&'static str, String>, String> {
    let mut encountered = Vec::<IntegerQueryParameter>::new();
    for part in query.split('&') {
        let Some((raw_name, _)) = part.split_once('=') else {
            continue;
        };
        let name = decode_form_component(raw_name);
        let Some(parameter) = canonical_integer_query_parameter(parameters, &name) else {
            continue;
        };
        if !encountered
            .iter()
            .any(|existing| existing.name == parameter.name)
        {
            encountered.push(parameter);
        }
    }

    let mut normalized = HashMap::new();
    for parameter in encountered {
        let values = query
            .split('&')
            .filter_map(|part| part.split_once('='))
            .filter(|(raw_name, raw_value)| {
                decode_form_component(raw_name).eq_ignore_ascii_case(parameter.name)
                    && !raw_value.is_empty()
            })
            .map(|(_, raw_value)| decode_form_component(raw_value))
            .collect::<Vec<_>>();
        if values.is_empty() {
            continue;
        }
        let joined = values.join(",");
        let value = normalize_integer_query_value(&joined, parameter.kind)?;
        normalized.insert(parameter.name, value);
    }
    Ok(normalized)
}

fn normalize_integer_query_value(value: &str, kind: IntegerQueryKind) -> Result<String, String> {
    let parsed_value = value.trim();
    match kind {
        IntegerQueryKind::Int32 => parsed_value
            .parse::<i32>()
            .map(|value| value.to_string())
            .map_err(|error| match error.kind() {
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                    "Value was either too large or too small for an Int32.".into()
                }
                _ => format!("The input string '{value}' was not in a correct format."),
            }),
        IntegerQueryKind::Int64 => parsed_value
            .parse::<i64>()
            .map(|value| value.to_string())
            .map_err(|error| match error.kind() {
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                    "Value was either too large or too small for an Int64.".into()
                }
                _ => format!("The input string '{value}' was not in a correct format."),
            }),
    }
}

fn canonical_query_parameter_name(value: &str) -> Option<&'static str> {
    let lower = value.to_ascii_lowercase();
    if let Ok(index) =
        OPENAPI_QUERY_PARAMETER_NAMES.binary_search_by_key(&lower.as_str(), |(key, _)| *key)
    {
        return Some(OPENAPI_QUERY_PARAMETER_NAMES[index].1);
    }
    if let Ok(index) =
        EXTRA_CANONICAL_QUERY_NAMES.binary_search_by_key(&lower.as_str(), |(key, _)| *key)
    {
        return Some(EXTRA_CANONICAL_QUERY_NAMES[index].1);
    }
    None
}

fn canonical_boolean_query_parameter(
    parameters: &[&'static str],
    value: &str,
) -> Option<&'static str> {
    parameters
        .iter()
        .copied()
        .find(|name| name.eq_ignore_ascii_case(value))
}

fn canonical_integer_query_parameter(
    parameters: &[IntegerQueryParameter],
    value: &str,
) -> Option<IntegerQueryParameter> {
    parameters
        .iter()
        .copied()
        .find(|parameter| parameter.name.eq_ignore_ascii_case(value))
}

fn query_spec_method(method: &Method) -> &str {
    if *method == Method::HEAD {
        "GET"
    } else {
        method.as_str()
    }
}

fn boolean_query_parameters(method: &Method, shape: Option<&str>) -> Vec<&'static str> {
    let Some(shape) = shape else {
        return Vec::new();
    };
    let spec_method = query_spec_method(method);
    OPENAPI_BOOLEAN_QUERY_ROUTES
        .iter()
        .chain(IMPLEMENTED_BOOLEAN_QUERY_ROUTES)
        .filter(|route| route.method == spec_method && route.shape == shape)
        .flat_map(|route| route.parameters.iter().copied())
        .collect()
}

fn integer_query_parameters(method: &Method, shape: Option<&str>) -> Vec<IntegerQueryParameter> {
    let Some(shape) = shape else {
        return Vec::new();
    };
    let spec_method = query_spec_method(method);
    OPENAPI_INTEGER_QUERY_ROUTES
        .iter()
        .filter(|route| route.method == spec_method && route.shape == shape)
        .flat_map(|route| route.parameters.iter().copied())
        .collect()
}

fn strip_emby_route_prefix(path: &str) -> &str {
    path.strip_prefix("/emby")
        .filter(|rest| rest.starts_with('/'))
        .unwrap_or(path)
}

fn path_template_shape(path: &str) -> String {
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

fn decode_form_component(value: &str) -> String {
    let form_value = value.replace('+', " ");
    urlencoding::decode(&form_value)
        .unwrap_or_else(|_| value.into())
        .into_owned()
}

/// Parses a nullable signed integer query parameter through the same path used
/// by Emby's ASP.NET binder. Query keys are case-insensitive, repeated values
/// are joined with commas, and a non-empty malformed value is a plain-text 500
/// rather than Axum's extractor-generated 400.
pub fn parse_emby_optional_i32_query_parameter(
    query: Option<&str>,
    parameter: &str,
) -> Result<Option<i32>, AppError> {
    let joined = query
        .into_iter()
        .flat_map(|query| query.split('&'))
        .filter_map(|part| part.split_once('='))
        .filter_map(|(raw_name, raw_value)| {
            (decode_form_component(raw_name).eq_ignore_ascii_case(parameter)
                && !raw_value.is_empty())
            .then(|| decode_form_component(raw_value))
        })
        .collect::<Vec<_>>()
        .join(",");
    let value = joined.trim();
    if value.is_empty() {
        return Ok(None);
    }
    value
        .parse::<i32>()
        .map(Some)
        .map_err(|_| AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("The input string '{joined}' was not in a correct format."),
        })
}

/// Returns the raw query values as Emby's model binder exposes them to string
/// parameters: key matching is case-insensitive and repeated values are
/// comma-joined.  Unlike numeric helpers, an explicit empty value remains a
/// value because callers such as `ManifestSubtitles` distinguish it from an
/// omitted parameter.
pub fn parse_emby_string_query_parameter(query: Option<&str>, parameter: &str) -> Option<String> {
    let values = query
        .into_iter()
        .flat_map(|query| query.split('&'))
        .filter_map(|part| part.split_once('='))
        .filter(|(raw_name, _)| decode_form_component(raw_name).eq_ignore_ascii_case(parameter))
        .map(|(_, raw_value)| decode_form_component(raw_value))
        .collect::<Vec<_>>();
    (!values.is_empty()).then(|| values.join(","))
}

/// Applies Emby's query-result count semantics after pagination. A positive
/// page that starts beyond the result set reports zero, while `Limit=0`
/// remains a count-only request and retains the real total.
pub fn emby_paged_total_record_count(
    enable_total_record_count: Option<bool>,
    start_index: Option<i64>,
    limit: Option<i64>,
    total: i32,
    returned_items: usize,
) -> i32 {
    if enable_total_record_count == Some(false) {
        return 0;
    }
    if returned_items == 0 && start_index.unwrap_or(0) > 0 && limit.unwrap_or(1) > 0 {
        0
    } else {
        total
    }
}

pub fn empty_i64_as_none<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    parse_optional_number::<i64, D>(deserializer)
}

pub fn empty_i32_as_none<'de, D>(deserializer: D) -> Result<Option<i32>, D::Error>
where
    D: Deserializer<'de>,
{
    parse_optional_number::<i32, D>(deserializer)
}

pub fn empty_u32_as_none<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: Deserializer<'de>,
{
    parse_optional_number::<u32, D>(deserializer)
}

fn parse_optional_number<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
    D: Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    let Some(value) = raw
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    value.parse::<T>().map(Some).map_err(de::Error::custom)
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use emby_core::error::AppError;

    use super::{
        emby_paged_total_record_count, normalize_emby_query_parameters,
        parse_emby_optional_i32_query_parameter, parse_emby_string_query_parameter,
    };

    #[test]
    fn removes_valueless_parameters_like_emby() {
        assert_eq!(
            normalize_emby_query_parameters(
                "Recursive&Limit&StartIndex=0&Fields=Overview",
                &Method::GET,
                Some("/Items"),
            )
            .unwrap(),
            "StartIndex=0&Fields=Overview"
        );
    }

    #[test]
    fn preserves_encoded_and_non_empty_values() {
        assert_eq!(
            normalize_emby_query_parameters(
                "SearchTerm=DOTA%20Dragon%27s%20Blood&Limit=10",
                &Method::GET,
                Some("/Items"),
            )
            .unwrap(),
            "SearchTerm=DOTA%20Dragon%27s%20Blood&Limit=10"
        );
    }

    #[test]
    fn normalizes_boolean_names_values_and_duplicates_like_emby() {
        assert_eq!(
            normalize_emby_query_parameters(
                "HasSubtitles=&hassubtitles=TRUE&IsFolder=+false+&isfolder=true&SearchTerm=DOTA",
                &Method::GET,
                Some("/Items"),
            )
            .unwrap(),
            "HasSubtitles=true&IsFolder=false&SearchTerm=DOTA"
        );
    }

    #[test]
    fn normalizes_integer_names_values_and_empty_duplicates_like_emby() {
        assert_eq!(
            normalize_emby_query_parameters(
                "lImIt=%2B12&StartIndex=+2+&limit=",
                &Method::GET,
                Some("/Items"),
            )
            .unwrap(),
            "Limit=12&StartIndex=2"
        );
        assert_eq!(
            normalize_emby_query_parameters(
                "Limit=&lImIt=12",
                &Method::GET,
                Some("/Users/{user_id}/Items"),
            )
            .unwrap(),
            "Limit=12"
        );
    }

    #[test]
    fn rejects_repeated_and_malformed_integer_values_with_emby_literals() {
        assert_eq!(
            normalize_emby_query_parameters("Limit=1&limit=2", &Method::GET, Some("/Items"),)
                .unwrap_err(),
            "The input string '1,2' was not in a correct format."
        );
        assert_eq!(
            normalize_emby_query_parameters("StartIndex=wat", &Method::GET, Some("/Items"),)
                .unwrap_err(),
            "The input string 'wat' was not in a correct format."
        );
        assert_eq!(
            normalize_emby_query_parameters("Limit=+wat+", &Method::GET, Some("/Items"),)
                .unwrap_err(),
            "The input string ' wat ' was not in a correct format."
        );
        assert_eq!(
            normalize_emby_query_parameters("Limit=+++", &Method::GET, Some("/Items"),)
                .unwrap_err(),
            "The input string '   ' was not in a correct format."
        );
    }

    #[test]
    fn rejects_integer_overflow_using_the_openapi_wire_width() {
        assert_eq!(
            normalize_emby_query_parameters("Limit=2147483648", &Method::GET, Some("/Items"),)
                .unwrap_err(),
            "Value was either too large or too small for an Int32."
        );
        assert_eq!(
            normalize_emby_query_parameters(
                "Size=9223372036854775808",
                &Method::GET,
                Some("/Playback/BitrateTest"),
            )
            .unwrap_err(),
            "Value was either too large or too small for an Int64."
        );
        assert_eq!(
            normalize_emby_query_parameters(
                "sIzE=9223372036854775807",
                &Method::GET,
                Some("/Playback/BitrateTest"),
            )
            .unwrap(),
            "Size=9223372036854775807"
        );
    }

    #[test]
    fn paged_total_matches_emby_count_only_and_past_end_rules() {
        assert_eq!(
            emby_paged_total_record_count(None, Some(42), Some(1), 42, 0),
            0
        );
        assert_eq!(
            emby_paged_total_record_count(None, Some(42), Some(1), 42, 1),
            42
        );
        assert_eq!(
            emby_paged_total_record_count(None, Some(42), Some(0), 42, 0),
            42
        );
        assert_eq!(
            emby_paged_total_record_count(None, Some(42), Some(-1), 42, 0),
            42
        );
        assert_eq!(
            emby_paged_total_record_count(Some(false), None, None, 42, 1),
            0
        );
    }

    #[test]
    fn rejects_invalid_boolean_values_with_emby_literal() {
        assert_eq!(
            normalize_emby_query_parameters("EnableImages=wat", &Method::GET, Some("/Items"))
                .unwrap_err(),
            "String 'wat' was not recognized as a valid Boolean."
        );
    }

    #[test]
    fn scopes_boolean_parsing_to_the_matched_emby_route() {
        assert_eq!(
            normalize_emby_query_parameters(
                "wait=True",
                &Method::POST,
                Some("/emby/Items/{id}/RemoteImages/Download"),
            )
            .unwrap(),
            "Wait=true"
        );
        assert_eq!(
            normalize_emby_query_parameters("IsFolder=wat", &Method::GET, Some("/System/Info"))
                .unwrap(),
            "IsFolder=wat"
        );
        assert_eq!(
            normalize_emby_query_parameters(
                "IsFolder=wat&IsFavorite=wat",
                &Method::GET,
                Some("/Items/Counts"),
            )
            .unwrap_err(),
            "String 'wat' was not recognized as a valid Boolean."
        );
    }

    #[test]
    fn matches_embedded_path_placeholders() {
        assert_eq!(
            normalize_emby_query_parameters(
                "Static=TRUE",
                &Method::GET,
                Some("/Videos/{id}/stream.{container}"),
            )
            .unwrap(),
            "Static=true"
        );
        assert_eq!(
            normalize_emby_query_parameters(
                "StartTimeTicks=wat",
                &Method::GET,
                Some("/Videos/{id}/stream.{container}"),
            )
            .unwrap_err(),
            "The input string 'wat' was not in a correct format."
        );
    }

    #[test]
    fn does_not_apply_catch_all_stream_parameters_to_literal_routes() {
        assert_eq!(
            normalize_emby_query_parameters(
                "StartTimeTicks=wat&Static=wat",
                &Method::GET,
                Some("/Videos/{id}/AdditionalParts"),
            )
            .unwrap(),
            "StartTimeTicks=wat&Static=wat"
        );
    }

    #[test]
    fn only_post_playback_info_parses_playback_capability_bools() {
        assert_eq!(
            normalize_emby_query_parameters(
                "EnableDirectPlay=wat",
                &Method::GET,
                Some("/Items/{id}/PlaybackInfo"),
            )
            .unwrap(),
            "EnableDirectPlay=wat"
        );
        assert_eq!(
            normalize_emby_query_parameters(
                "enabledirectplay=+FALSE+",
                &Method::POST,
                Some("/Items/{id}/PlaybackInfo"),
            )
            .unwrap(),
            "EnableDirectPlay=false"
        );
        assert_eq!(
            normalize_emby_query_parameters(
                "EnableTranscoding=wat",
                &Method::POST,
                Some("/Items/{id}/PlaybackInfo"),
            )
            .unwrap_err(),
            "String 'wat' was not recognized as a valid Boolean."
        );
    }

    #[test]
    fn normalizes_undocumented_shared_count_flag_on_matching_routes() {
        for path in [
            "/Items",
            "/Items/Prefixes",
            "/Users/{user_id}/Items",
            "/Users/{user_id}/Items/Resume",
            "/Users/{user_id}/Suggestions",
        ] {
            assert_eq!(
                normalize_emby_query_parameters(
                    "enabletotalrecordcount=+FALSE+",
                    &Method::GET,
                    Some(path),
                )
                .unwrap(),
                "EnableTotalRecordCount=false"
            );
        }
        assert_eq!(
            normalize_emby_query_parameters(
                "EnableTotalRecordCount=wat",
                &Method::GET,
                Some("/Users/{user_id}/Items/{id}"),
            )
            .unwrap(),
            "EnableTotalRecordCount=wat"
        );
    }

    #[test]
    fn optional_i32_parameter_matches_emby_case_and_duplicate_rules() {
        assert_eq!(
            parse_emby_optional_i32_query_parameter(Some("width=+10"), "Width").unwrap(),
            Some(10)
        );
        assert_eq!(
            parse_emby_optional_i32_query_parameter(Some("Width="), "Width").unwrap(),
            None
        );

        let error = parse_emby_optional_i32_query_parameter(Some("Width=320&width=wat"), "Width")
            .unwrap_err();
        match error {
            AppError::PlainText { status, message } => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(
                    message,
                    "The input string '320,wat' was not in a correct format."
                );
            }
            other => panic!("expected plain-text error, got {other:?}"),
        }
    }

    #[test]
    fn canonicalizes_string_query_parameter_names_case_insensitively() {
        assert_eq!(
            normalize_emby_query_parameters(
                "parentId=42&sortBy=CommunityRating%2CSortName&sortOrder=descending&includeItemTypes=Movie&fields=Overview&Fields=Genres",
                &Method::GET,
                Some("/Users/{user_id}/Items/Latest"),
            )
            .unwrap(),
            "ParentId=42&SortBy=CommunityRating%2CSortName&SortOrder=descending&IncludeItemTypes=Movie&Fields=Overview,Genres"
        );
        // Internal Linlang admin routes keep their raw parameter names verbatim.
        assert_eq!(
            normalize_emby_query_parameters(
                "parentId=42&limit=5",
                &Method::GET,
                Some("/linlang/admin/jobs"),
            )
            .unwrap(),
            "parentId=42&limit=5"
        );
    }

    #[test]
    fn string_parameter_keeps_empty_values_and_joins_duplicates_like_emby() {
        assert_eq!(
            parse_emby_string_query_parameter(
                Some("manifestsubtitles=vtt&ManifestSubtitles=srt"),
                "ManifestSubtitles",
            )
            .as_deref(),
            Some("vtt,srt")
        );
        assert_eq!(
            parse_emby_string_query_parameter(Some("ManifestSubtitles="), "ManifestSubtitles")
                .as_deref(),
            Some("")
        );
        assert_eq!(
            parse_emby_string_query_parameter(Some("Other=value"), "ManifestSubtitles"),
            None
        );
    }

    #[test]
    fn repeated_api_key_is_not_comma_joined_and_head_uses_get_param_specs() {
        // Repeated api_key / ApiKey parameters must NOT be comma-joined into `tok,tok`.
        let normalized = normalize_emby_query_parameters(
            "apikey=tok123&ApiKey=tok123&limit=10",
            &Method::GET,
            Some("/Items"),
        )
        .unwrap();
        assert_eq!(
            normalized, "ApiKey=tok123&Limit=10",
            "Duplicate ApiKey must keep a single token instead of comma-joining"
        );

        // HEAD requests must apply the GET route's boolean & integer normalization specs.
        assert_eq!(
            normalize_emby_query_parameters(
                "Static=TRUE",
                &Method::HEAD,
                Some("/Videos/{id}/stream.{container}"),
            )
            .unwrap(),
            "Static=true",
            "HEAD must normalize boolean parameters using GET route specs"
        );
        assert!(
            normalize_emby_query_parameters(
                "StartTimeTicks=wat",
                &Method::HEAD,
                Some("/Videos/{id}/stream.{container}"),
            )
            .is_err(),
            "HEAD must validate integer parameters using GET route specs"
        );
    }
}
