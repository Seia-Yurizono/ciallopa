//! Native JSON requests for both Codex and /v1 Images clients.
use crate::{
    attempt::{send_tracked, Outbound},
    errors,
    http::pump::stream_images,
    reqbody::ReqBody,
    usage::{Started, Tracker},
    AppState, Key,
};
use axum::{
    body::{to_bytes, Body},
    extract::{FromRequest, OriginalUri, Request, State},
    response::{IntoResponse, Response},
};
use ciallopa_core::config::ImagesConfig;
use ciallopa_usage::{Tier, Transport};
use http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use serde::{de, Deserialize};
use std::{borrow::Cow, fmt};

const DEFAULT_MODEL: &str = "gpt-image-2";

pub(crate) fn disabled() -> Response {
    errors::image_request_error(StatusCode::NOT_FOUND, "Images API disabled.", None)
}

pub(crate) fn v1_fallback(st: &AppState, status: StatusCode) -> Response {
    if st.config.load().images.enabled {
        status.into_response()
    } else {
        disabled()
    }
}

pub(crate) async fn handler(
    State(st): State<AppState>,
    key: Key,
    OriginalUri(uri): OriginalUri,
    request: Request,
) -> Response {
    let config = st.config.load();
    let started = request.extensions().get::<Started>().copied();
    let mut headers = request.headers().clone();
    let body = if config.images.enabled {
        match ReqBody::from_request(request, &st).await {
            Ok(req) => Some(req.bytes),
            Err(response) => return response,
        }
    } else {
        None
    };

    let mut tracker = started.and_then(|started| {
        Tracker::start_at(
            &st,
            Transport::Http,
            "images",
            crate::key_label(&key),
            started,
        )
    });
    if let Some(t) = &mut tracker {
        t.headers(&headers);
    }
    let Some(body) = body else {
        return record_error(disabled(), tracker).await;
    };
    let hints = match RequestHints::parse(&headers, &body) {
        Ok(hints) => hints,
        Err(error) => {
            let (message, param) = match error {
                RequestError::Json => ("Images endpoints only support JSON objects.", None),
                RequestError::Model => (
                    "The JSON field 'model' must be a string or null.",
                    Some("model"),
                ),
            };
            let response = errors::image_request_error(StatusCode::BAD_REQUEST, message, param);
            return record_error(response, tracker).await;
        }
    };
    let mut route = crate::session_route(&headers, None, &key);
    route.images = true;
    route.model = hints.model().to_owned();

    let service_tier = hints.service_tier.as_ref().and_then(Hint::text);
    let tier = Tier::from_service_tier(service_tier);
    if let Some(t) = &mut tracker {
        t.rec.model = Some(route.model.clone());
        // Tracker::meta normalizes and bounds the recorded tier label.
        if let Some(tier) = service_tier.map(str::trim).filter(|s| s.len() <= 128) {
            t.meta(Some(&serde_json::json!({"service_tier": tier})));
        }
    }

    let stream = matches!(hints.stream, Some(Hint::Bool(true)));
    let client_path = crate::pq(&uri);
    let path = if let Some(rest) = client_path.strip_prefix("/v1/") {
        normalize_v1_headers(&mut headers, &config.images, stream);
        format!("/codex/{rest}")
    } else {
        client_path.trim_start_matches("/backend-api").to_owned()
    };
    // The image observer reads JSON and SSE directly from the upstream bytes.
    headers.remove(header::ACCEPT_ENCODING);
    let expect_sse = stream || crate::accepts_sse(&headers);
    let outbound = Outbound {
        method: Method::POST,
        path,
        headers,
        body,
        route,
        expect_sse,
        decode_response: false,
        tier,
    };
    match send_tracked(&st, outbound, &mut tracker).await {
        Ok((chosen, info)) => {
            let id = tracker
                .as_ref()
                .filter(|_| !chosen.resp.status().is_success())
                .map(Tracker::record_id);
            let mut response = stream_images(&st, chosen, tracker, expect_sse, info);
            if let Some(id) = id {
                errors::stamp_request_id(&mut response, &id);
            }
            response
        }
        Err(response) => record_error(response, tracker).await,
    }
}

async fn record_error(response: Response, tracker: Option<Tracker>) -> Response {
    let Some(mut tracker) = tracker else {
        return response;
    };
    // The attempt engine already buffers and limits its error responses.
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, crate::limits::ERROR_BODY_LIMIT)
        .await
        .unwrap_or_default();
    tracker.record_response(&parts, &bytes);
    let mut response = Response::from_parts(parts, Body::from(bytes));
    errors::stamp_request_id(&mut response, &tracker.record_id());
    response
}

fn normalize_v1_headers(headers: &mut HeaderMap, config: &ImagesConfig, stream: bool) {
    if !headers.contains_key("originator") {
        if let Ok(originator) = HeaderValue::from_str(&config.default_originator) {
            headers.insert("originator", originator);
        }
    }
    if !headers
        .get(header::USER_AGENT)
        .is_some_and(|ua| ua.as_bytes().starts_with(b"codex"))
    {
        if let Ok(ua) = HeaderValue::from_str(&config.default_user_agent) {
            headers.insert(header::USER_AGENT, ua);
        }
    }
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::ACCEPT,
        HeaderValue::from_static(if stream {
            "text/event-stream"
        } else {
            "application/json"
        }),
    );
}

#[derive(Debug, PartialEq, Eq)]
enum RequestError {
    Json,
    Model,
}

#[derive(Deserialize)]
struct RequestHints<'a> {
    #[serde(borrow)]
    model: Option<Hint<'a>>,
    #[serde(borrow)]
    service_tier: Option<Hint<'a>>,
    #[serde(borrow)]
    stream: Option<Hint<'a>>,
}

impl<'a> RequestHints<'a> {
    fn parse(headers: &HeaderMap, body: &'a [u8]) -> Result<Self, RequestError> {
        let multipart = headers
            .get_all(header::CONTENT_TYPE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| {
                value
                    .trim_start()
                    .get(.."multipart/".len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("multipart/"))
            });
        if multipart {
            return Err(RequestError::Json);
        }
        let json = std::str::from_utf8(body).map_err(|_| RequestError::Json)?;
        // Serde also accepts a positional array for structs. Images requires an object.
        if !json.trim_ascii_start().starts_with('{') {
            return Err(RequestError::Json);
        }
        let hints: Self = serde_json::from_str(json).map_err(|_| RequestError::Json)?;
        if hints
            .model
            .as_ref()
            .is_some_and(|model| model.text().is_none())
        {
            return Err(RequestError::Model);
        }
        Ok(hints)
    }

    fn model(&self) -> &str {
        self.model
            .as_ref()
            .and_then(Hint::text)
            .filter(|model| !model.trim().is_empty())
            .unwrap_or(DEFAULT_MODEL)
    }
}

// Only these three fields are inspected. Serde skips unknown values, and unescaped hints
// borrow from the request. Non-string models are distinguished from malformed JSON.
enum Hint<'a> {
    Text(Cow<'a, str>),
    Bool(bool),
    Other,
}

impl Hint<'_> {
    fn text(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s),
            _ => None,
        }
    }
}

impl<'de: 'a, 'a> Deserialize<'de> for Hint<'a> {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HintVisitor;

        impl<'de> de::Visitor<'de> for HintVisitor {
            type Value = Hint<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value")
            }

            fn visit_borrowed_str<E: de::Error>(self, s: &'de str) -> Result<Self::Value, E> {
                Ok(Hint::Text(Cow::Borrowed(s)))
            }

            fn visit_str<E: de::Error>(self, s: &str) -> Result<Self::Value, E> {
                Ok(Hint::Text(Cow::Owned(s.to_owned())))
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(Hint::Bool(value))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(Hint::Other)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(Hint::Other)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(Hint::Other)
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<de::IgnoredAny>()?.is_some() {}
                Ok(Hint::Other)
            }

            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<de::IgnoredAny, de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(Hint::Other)
            }
        }

        deserializer.deserialize_any(HintVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_supplies_missing_client_headers_and_defaults_to_json() {
        let config = ImagesConfig::default();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/event-stream"),
        );
        normalize_v1_headers(&mut headers, &config, false);
        assert_eq!(headers["originator"], config.default_originator);
        assert_eq!(headers[header::USER_AGENT], config.default_user_agent);
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        assert_eq!(headers[header::ACCEPT], "application/json");
    }

    #[test]
    fn extracts_borrowed_hints_and_skips_image_payloads() {
        let large = "X".repeat(1024 * 1024);
        let raw = format!(
            r#"{{"images":[{{"image_url":"{large}"}}],"mask":"{large}","model":"gpt-image-3","service_tier":"fast","stream":true}}"#
        );
        let hints = RequestHints::parse(&HeaderMap::new(), raw.as_bytes()).unwrap();
        assert!(matches!(
            hints.model,
            Some(Hint::Text(Cow::Borrowed("gpt-image-3")))
        ));
        assert!(matches!(
            hints.service_tier,
            Some(Hint::Text(Cow::Borrowed("fast")))
        ));
        assert!(matches!(hints.stream, Some(Hint::Bool(true))));
    }

    #[test]
    fn defaults_only_missing_null_or_blank_models() {
        for body in [
            r#"{}"#,
            r#"{"model":null}"#,
            r#"{"model":""}"#,
            r#"{"model":" \t "}"#,
        ] {
            let hints = RequestHints::parse(&HeaderMap::new(), body.as_bytes()).unwrap();
            assert_eq!(hints.model(), "gpt-image-2");
        }
        let hints = RequestHints::parse(
            &HeaderMap::new(),
            br#"{"model":"gpt-image-\u0033","service_tier":"f\u0061st"}"#,
        )
        .unwrap();
        assert_eq!(hints.model(), "gpt-image-3");
        assert_eq!(
            hints.service_tier.as_ref().and_then(Hint::text),
            Some("fast")
        );
    }

    #[test]
    fn distinguishes_invalid_json_and_non_string_models() {
        for body in [
            "[]",
            "null",
            "{}{}",
            r#"{"model":tru}"#,
            r#"{"images":["\q"]}"#,
            r#"{"model":"gpt-image-3","#,
        ] {
            assert_eq!(
                RequestHints::parse(&HeaderMap::new(), body.as_bytes()).err(),
                Some(RequestError::Json)
            );
        }
        for body in [
            r#"{"model":false}"#,
            r#"{"model":7}"#,
            r#"{"model":[]}"#,
            r#"{"model":{"id":"gpt-image-3"}}"#,
        ] {
            assert_eq!(
                RequestHints::parse(&HeaderMap::new(), body.as_bytes()).err(),
                Some(RequestError::Model)
            );
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("Multipart/Form-Data; boundary=x"),
        );
        assert_eq!(
            RequestHints::parse(&headers, b"{}").err(),
            Some(RequestError::Json)
        );
    }
}
