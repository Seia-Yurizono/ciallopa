use crate::errors::{json_error, with_json};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use http::{HeaderMap, HeaderValue, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub(super) const DEFAULT_IMAGE_MODEL: &str = "gpt-image-2";

pub(super) const DIRECT_MODELS: &[&str] = &[
    "gpt-image-1.5",
    DEFAULT_IMAGE_MODEL,
    "gpt-image-2-2026-04-21",
    "gpt-image-2.5",
    "gpt-image-2.5-flare",
    "gpt-image-2.5-sunburst",
    "gpt-image-2.5-flare-2026-09-08",
    "gpt-image-2.5-sunburst-2026-09-08",
    "gpt-image-2.6",
    "gpt-image-2.6-flare",
    "gpt-image-2.6-sunburst",
];

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Generate,
    Edit,
}

#[derive(Default)]
struct Form {
    values: BTreeMap<String, Vec<String>>,
    files: BTreeMap<String, Vec<String>>, // data URLs
}

#[derive(Debug)]
pub(super) struct InvalidRequest {
    param: Option<String>,
    message: String,
}

impl InvalidRequest {
    fn body(message: impl Into<String>) -> Self {
        Self {
            param: None,
            message: message.into(),
        }
    }

    pub(super) fn param(param: &str, message: impl Into<String>) -> Self {
        Self {
            param: Some(param.into()),
            message: message.into(),
        }
    }
}

impl IntoResponse for InvalidRequest {
    fn into_response(self) -> Response {
        let status = StatusCode::BAD_REQUEST;
        let Some(param) = self.param else {
            return json_error(status, "invalid_request_error", &self.message);
        };
        with_json(
            status,
            json!({"error": {
                "type": "invalid_request_error", "param": param, "message": self.message
            }}),
        )
    }
}

pub(super) fn parse(headers: &HeaderMap, body: &[u8]) -> Result<Value, InvalidRequest> {
    let ct = headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if ct.to_ascii_lowercase().starts_with("multipart/") {
        let form = parse_multipart(ct, body)
            .map_err(|e| InvalidRequest::body(format!("parse multipart form failed: {e}")))?;
        return multipart_to_json(form);
    }
    serde_json::from_slice::<Map<String, Value>>(body)
        .map(Value::Object)
        .map_err(|_| InvalidRequest::body("invalid OpenAI image request JSON"))
}

pub(super) fn text<'a>(body: &'a Value, key: &str) -> Option<&'a str> {
    body.get(key)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(super) fn requested_model(body: &Value) -> Result<&str, InvalidRequest> {
    match body.get("model") {
        None | Some(Value::String(_)) => Ok(text(body, "model").unwrap_or(DEFAULT_IMAGE_MODEL)),
        Some(_) => Err(InvalidRequest::param("model", "model must be a string")),
    }
}

fn sniff_mime(b: &[u8]) -> &'static str {
    if b.starts_with(b"\x89PNG") {
        "image/png"
    } else if b.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if b.len() > 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        "image/webp"
    } else if b.starts_with(b"GIF8") {
        "image/gif"
    } else {
        "application/octet-stream"
    }
}

/// Minimal RFC 7578 multipart/form-data parser (fields + files, in memory).
fn parse_multipart(ct: &str, body: &[u8]) -> Result<Form, String> {
    let boundary = ct
        .split(';')
        .filter_map(|p| p.trim().split_once('='))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("boundary"))
        .map(|(_, v)| v.trim().trim_matches('"').to_string())
        .filter(|b| !b.is_empty())
        .ok_or("multipart boundary is required")?;
    let delim = format!("--{boundary}");
    let d = delim.as_bytes();
    let find = |hay: &[u8], from: usize, n: &[u8]| -> Option<usize> {
        hay.get(from..)?
            .windows(n.len())
            .position(|w| w == n)
            .map(|p| p + from)
    };
    let mut f = Form::default();
    let mut pos = find(body, 0, d).ok_or("missing first boundary")? + d.len();
    loop {
        if body.get(pos..pos + 2) == Some(b"--") {
            break;
        }
        let part_start = pos + 2; // CRLF after boundary
        let next = find(body, part_start, d).ok_or("unterminated multipart body")?;
        let mut part = body.get(part_start..next).ok_or("bad part")?;
        if part.ends_with(b"\r\n") {
            part = &part[..part.len() - 2];
        }
        let hdr_end = find(part, 0, b"\r\n\r\n").ok_or("bad part headers")?;
        let head = String::from_utf8_lossy(&part[..hdr_end]);
        let data = &part[hdr_end + 4..];
        let (mut name, mut filename, mut ctype) = (String::new(), None, None);
        for line in head.split("\r\n") {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            if k.trim().eq_ignore_ascii_case("content-disposition") {
                for p in v.split(';').map(str::trim) {
                    if let Some(x) = p.strip_prefix("name=") {
                        name = x.trim_matches('"').trim().to_string();
                    } else if let Some(x) = p.strip_prefix("filename=") {
                        filename = Some(x.trim_matches('"').to_string());
                    }
                }
            } else if k.trim().eq_ignore_ascii_case("content-type") {
                ctype = Some(v.trim().to_string());
            }
        }
        if filename.is_some() {
            if name == "image[]" {
                name = "image".into();
            }
            let mime = ctype.unwrap_or_else(|| sniff_mime(data).to_string());
            let mut url = format!("data:{mime};base64,");
            base64::engine::general_purpose::STANDARD.encode_string(data, &mut url);
            f.files.entry(name).or_default().push(url);
        } else {
            f.values
                .entry(name)
                .or_default()
                .push(String::from_utf8_lossy(data).into_owned());
        }
        pos = next + d.len();
    }
    Ok(f)
}

fn multipart_to_json(
    Form {
        mut values,
        mut files,
    }: Form,
) -> Result<Value, InvalidRequest> {
    let mut out = Map::new();
    for (param, file_id, url) in [
        ("mask", "mask[file_id]", "mask[image_url]"),
        ("markup", "markup[file_id]", "markup[image_url]"),
    ] {
        let refs = [
            ("image_url", files.remove(param).unwrap_or_default()),
            ("file_id", values.remove(file_id).unwrap_or_default()),
            ("image_url", values.remove(url).unwrap_or_default()),
        ];
        let count: usize = refs.iter().map(|(_, v)| v.len()).sum();
        if count > 1 || values.contains_key(param) {
            return Err(InvalidRequest::param(
                param,
                "provide a single file, file_id, or image_url",
            ));
        }
        for (key, mut items) in refs {
            if let Some(value) = items.pop() {
                if value.trim().is_empty() {
                    return Err(InvalidRequest::param(
                        param,
                        "image reference must not be empty",
                    ));
                }
                let reference = Map::from_iter([(key.into(), form_string(value))]);
                out.insert(param.into(), Value::Object(reference));
            }
        }
    }

    let svg = values.remove("svg");
    let svg_model = values.remove("svg[model]");
    let svg_effort = values.remove("svg[reasoning][effort]");
    if svg.is_some() || svg_model.is_some() || svg_effort.is_some() {
        let mut svg = match svg {
            Some(v) => serde_json::from_str::<Map<String, Value>>(&single("svg", v)?)
                .map_err(|_| InvalidRequest::param("svg", "svg must be a JSON object"))?,
            None => Map::new(),
        };
        if let Some(v) = svg_model {
            svg.insert("model".into(), form_string(single("svg[model]", v)?));
        }
        if let Some(v) = svg_effort {
            let reasoning = svg
                .entry("reasoning")
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .ok_or_else(|| InvalidRequest::param("svg", "svg.reasoning must be an object"))?;
            reasoning.insert(
                "effort".into(),
                form_string(single("svg[reasoning][effort]", v)?),
            );
        }
        out.insert("svg".into(), Value::Object(svg));
    }

    for (key, mut vals) in values {
        if key.is_empty() {
            continue;
        }
        let value = match key.as_str() {
            "n" | "output_compression" | "partial_images" | "frame_count" | "frame_duration_ms" => {
                let n: i64 = single(&key, vals)?
                    .trim()
                    .parse()
                    .map_err(|_| InvalidRequest::param(&key, "expected an integer"))?;
                Value::from(n)
            }
            "stream" => {
                let stream: bool = single(&key, vals)?
                    .trim()
                    .to_ascii_lowercase()
                    .parse()
                    .map_err(|_| InvalidRequest::param(&key, "expected true or false"))?;
                Value::Bool(stream)
            }
            _ if vals.len() == 1 => form_string(vals.remove(0)),
            _ => Value::Array(vals.into_iter().map(form_string).collect()),
        };
        out.insert(key, value);
    }

    if let Some(images) = files.remove("image") {
        let mut items = match out.remove("images") {
            Some(Value::Array(a)) => a,
            _ => vec![],
        };
        items.extend(
            images.into_iter().map(|url| {
                Value::Object(Map::from_iter([("image_url".into(), Value::String(url))]))
            }),
        );
        out.insert("images".into(), Value::Array(items));
    }
    Ok(Value::Object(out))
}

fn single(param: &str, mut values: Vec<String>) -> Result<String, InvalidRequest> {
    if values.len() != 1 {
        return Err(InvalidRequest::param(param, "expected a single value"));
    }
    Ok(values.remove(0))
}

fn form_string(value: String) -> Value {
    let trimmed = value.trim();
    if trimmed.len() == value.len() {
        Value::String(value)
    } else {
        Value::String(trimmed.into())
    }
}

/// CPA `codexBuildOpenAIImageTool` (JSON) / multipart variant.
pub(super) fn build_tool(kind: Kind, model: &str, body: &Value) -> Map<String, Value> {
    let mut t = Map::new();
    t.insert("type".into(), json!("image_generation"));
    t.insert(
        "action".into(),
        json!(if kind == Kind::Edit {
            "edit"
        } else {
            "generate"
        }),
    );
    t.insert("model".into(), json!(model));
    let mut fields = vec!["size", "quality", "background", "output_format"];
    if kind == Kind::Edit {
        fields.push("input_fidelity");
    }
    fields.push("moderation");
    for k in fields {
        if let Some(v) = text(body, k) {
            t.insert(k.into(), json!(v));
        }
    }
    for k in ["output_compression", "partial_images"] {
        if let Some(v) = body.get(k).and_then(Value::as_i64) {
            t.insert(k.into(), json!(v));
        }
    }
    t
}

/// CPA `codexBuildImagesResponsesRequest`.
pub(super) fn responses_request(
    main_model: &str,
    prompt: &str,
    mut content: Vec<Value>,
    tool: Map<String, Value>,
) -> Value {
    content.insert(0, json!({"type": "input_text", "text": prompt}));
    let mut request = json!({
        "instructions": "",
        "stream": true,
        "reasoning": {"effort": "medium", "summary": "auto"},
        "parallel_tool_calls": true,
        "include": ["reasoning.encrypted_content"],
        "model": main_model,
        "store": false,
        "tool_choice": {"type": "image_generation"},
        "input": [{"type": "message", "role": "user"}],
    });
    request["tools"] = Value::Array(vec![Value::Object(tool)]);
    request["input"][0]["content"] = Value::Array(content);
    request
}

pub(super) fn out_headers(
    cfg: &ciallopa_core::config::ImagesConfig,
    client: &HeaderMap,
    accept_sse: bool,
) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in client.iter() {
        if matches!(
            k.as_str(),
            "content-type" | "content-encoding" | "content-length" | "accept" | "accept-encoding"
        ) {
            continue;
        }
        h.append(k.clone(), v.clone());
    }
    if !h.contains_key("originator") {
        if let Ok(v) = HeaderValue::from_str(&cfg.default_originator) {
            h.insert("originator", v);
        }
    }
    if !client
        .get(http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|u| u.starts_with("codex"))
    {
        if let Ok(v) = HeaderValue::from_str(&cfg.default_user_agent) {
            h.insert(http::header::USER_AGENT, v);
        }
    }
    h.insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    h.insert(
        http::header::ACCEPT,
        HeaderValue::from_static(if accept_sse {
            "text/event-stream"
        } else {
            "application/json"
        }),
    );
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_images_do_not_request_compressed_usage_json() {
        let mut client = HeaderMap::new();
        client.insert(
            "accept-encoding",
            HeaderValue::from_static("gzip, deflate, br"),
        );
        let headers = out_headers(&Default::default(), &client, false);
        assert!(!headers.contains_key("accept-encoding"));
        assert_eq!(headers["accept"], "application/json");
    }

    #[test]
    fn edit_form_to_json() {
        let mut f = Form::default();
        f.values.insert("prompt".into(), vec!["p".into()]);
        f.values.insert("n".into(), vec!["2".into()]);
        f.values.insert("stream".into(), vec!["TRUE".into()]);
        f.files
            .insert("image".into(), vec!["data:image/png;base64,AA==".into()]);
        f.files
            .insert("mask".into(), vec!["data:image/png;base64,BB==".into()]);
        let j = multipart_to_json(f).unwrap();
        assert_eq!(j["n"], 2);
        assert_eq!(j["stream"], true);
        assert_eq!(j["images"][0]["image_url"], "data:image/png;base64,AA==");
        assert_eq!(j["mask"]["image_url"], "data:image/png;base64,BB==");
    }
}
