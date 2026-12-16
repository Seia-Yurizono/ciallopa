//! Passive image observation. Only validated usage snapshots survive a frame.
use crate::sse::{Frame, Framer};
use crate::usage::End;
use bytes::Bytes;
use ciallopa_core::catalog::ErrorCode;
use ciallopa_usage::{
    detail::CAPTURE_CAP, observation::clean_id, prices::Usage, ImageModalityState, ImageTokens,
    ImageUsage,
};
use serde::{de, Deserialize};
use std::borrow::Cow;

fn image_url(url: &str) -> bool {
    let url = url.trim();
    if let Some(data) = url.strip_prefix("data:image/") {
        return data
            .split_once(";base64,")
            .is_some_and(|(format, payload)| {
                let encoded = payload.trim_end_matches('=');
                let padding = payload.len() - encoded.len();
                !format.trim().is_empty()
                    && !encoded.is_empty()
                    && padding <= 2
                    && (padding == 0 || payload.len().is_multiple_of(4))
                    && encoded.len() % 4 != 1
                    && encoded
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
            });
    }
    url.split_once("://").is_some_and(|(scheme, rest)| {
        (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
            && !rest.starts_with('/')
            && reqwest::Url::parse(url).is_ok_and(|u| u.has_host())
    })
}

// Serde lends unescaped strings directly from the input. Discard even an
// escaped string as soon as the deserializer lends its scratch buffer.
struct Present<const URL: bool>(bool);

impl<'de, const URL: bool> Deserialize<'de> for Present<URL> {
    fn deserialize<D: de::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Check<const URL: bool>;
        impl<const URL: bool> de::Visitor<'_> for Check<URL> {
            type Value = Present<URL>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an image string")
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(Present(if URL {
                    image_url(value)
                } else {
                    !value.trim().is_empty()
                }))
            }
        }
        d.deserialize_str(Check::<URL>)
    }
}

#[derive(Deserialize)]
struct Output {
    b64_json: Option<Present<false>>,
    url: Option<Present<true>>,
}

fn any_output<'de, D: de::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    struct Rows;
    impl<'de> de::Visitor<'de> for Rows {
        type Value = bool;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("image data array")
        }
        fn visit_seq<A: de::SeqAccess<'de>>(self, mut rows: A) -> Result<bool, A::Error> {
            let mut found = false;
            while let Some(row) = rows.next_element::<Output>()? {
                found |= row.b64_json.is_some_and(|v| v.0) || row.url.is_some_and(|v| v.0);
            }
            Ok(found)
        }
    }
    d.deserialize_seq(Rows)
}

#[derive(Deserialize)]
struct ImageReply<'a> {
    #[serde(rename = "type")]
    kind: Option<&'a str>,
    model: Option<&'a str>,
    service_tier: Option<&'a str>,
    #[serde(default, deserialize_with = "any_output")]
    data: bool,
    b64_json: Option<Present<false>>,
    url: Option<Present<true>>,
    usage: Option<Counts>,
    error: Option<de::IgnoredAny>,
}

#[derive(Deserialize, Default)]
struct Split {
    text_tokens: Option<i64>,
    image_tokens: Option<i64>,
}

impl Split {
    fn image(&self, total: i64, missing: Option<i64>) -> Option<Option<i64>> {
        let image = match (self.image_tokens, self.text_tokens) {
            (None, None) => return Some(missing),
            (Some(i), _) => i,
            (_, Some(t)) => total.checked_sub(t)?,
        };
        ((0..=total).contains(&image) && self.text_tokens.is_none_or(|n| n == total - image))
            .then_some(Some(image))
    }
}

#[derive(Deserialize, Default)]
struct Input {
    text_tokens: Option<i64>,
    image_tokens: Option<i64>,
    cached_tokens: Option<i64>,
    cached_tokens_details: Option<Split>,
    #[serde(default)]
    cache_write_tokens: i64,
}

#[derive(Deserialize)]
struct Counts {
    input_tokens: i64,
    output_tokens: i64,
    total_tokens: Option<i64>,
    #[serde(default)]
    input_tokens_details: Input,
    #[serde(default)]
    output_tokens_details: Split,
    cached_tokens: Option<i64>,
    cached_tokens_details: Option<Split>,
}

#[derive(Debug)]
pub(crate) struct PendingImageUsage {
    pub usage: Usage,
    pub image: ImageUsage,
    pub model: Option<String>,
    pub tier: Option<String>,
}

impl ImageReply<'_> {
    fn pending(self) -> Option<PendingImageUsage> {
        let c = self.usage?;
        let (input, output) = (c.input_tokens, c.output_tokens);
        let total = input.checked_add(output)?;
        let d = c.input_tokens_details;
        let cache_write = d.cache_write_tokens;
        let splits = [d.cached_tokens_details, c.cached_tokens_details];
        let cached = d
            .cached_tokens
            .or(c.cached_tokens)
            .or_else(|| {
                splits
                    .iter()
                    .flatten()
                    .find_map(|s| s.text_tokens?.checked_add(s.image_tokens?))
            })
            .unwrap_or(0);
        if output < 0
            || !(0..=input).contains(&cached)
            || !(0..=input - cached).contains(&cache_write)
            || c.total_tokens.is_some_and(|n| n != total)
            || c.cached_tokens.is_some_and(|n| n != cached)
        {
            return None;
        }
        let img_in = Split {
            image_tokens: d.image_tokens,
            text_tokens: d.text_tokens,
        }
        .image(input, (input == 0).then_some(0))?;
        let img_out = c.output_tokens_details.image(output, Some(output))?;
        // Only a unique feasible split can be inferred from the cache total.
        let (lo, hi) = img_in.map_or((0, cached), |i| {
            ((i - (input - cached)).max(0), i.min(cached))
        });
        let mut img_cached = (lo == hi).then_some(lo);
        for split in splits.into_iter().flatten() {
            if let Some(n) = split.image(cached, None)? {
                if !(lo..=hi).contains(&n) || img_cached.is_some_and(|v| v != n) {
                    return None;
                }
                img_cached = Some(n);
            }
        }
        let state = if img_in.is_some() && img_cached.is_some() {
            ImageModalityState::Known
        } else {
            ImageModalityState::UnknownModality
        };
        Some(PendingImageUsage {
            usage: Usage {
                input,
                output,
                cached,
                cache_write,
            },
            image: ImageUsage {
                tokens: ImageTokens {
                    img_in,
                    img_cached,
                    img_out,
                },
                state,
            },
            model: self.model.and_then(clean_id),
            tier: self
                .service_tier
                .and_then(clean_id)
                .filter(|t| !t.eq_ignore_ascii_case("auto")),
        })
    }
}

pub(crate) fn missing() -> End {
    End::Failed {
        code: ErrorCode::ImageOutputMissing.as_str().into(),
        source: crate::errors::SRC_STREAM,
        message: None,
    }
}

pub(crate) fn json(bytes: &[u8]) -> Result<Option<PendingImageUsage>, End> {
    if !bytes.trim_ascii_start().starts_with(b"{") {
        return Err(missing());
    }
    let reply: ImageReply = serde_json::from_slice(bytes).map_err(|_| missing())?;
    if !reply.data || reply.error.is_some() {
        return Err(missing());
    }
    Ok(reply.pending())
}

impl PendingImageUsage {
    fn cumulative(&self, next: &Self, requested: &str) -> bool {
        let (a, b) = (self.usage, next.usage);
        let (x, y) = (self.image.tokens, next.image.tokens);
        let grows = |old: Option<i64>, new: Option<i64>, delta: i64| {
            old.zip(new)
                .is_none_or(|(i, j)| (0..=delta).contains(&(j - i)))
        };
        let input = b.input - a.input;
        let cached = b.cached - a.cached;
        let output = b.output - a.output;
        self.image.state != ImageModalityState::Conflict
            && self.model.as_deref().unwrap_or(requested)
                == next.model.as_deref().unwrap_or(requested)
            && (0..=input).contains(&cached)
            && (0..=input - cached).contains(&(b.cache_write - a.cache_write))
            && output >= 0
            && grows(x.img_out, y.img_out, output)
            && grows(x.img_in, y.img_in, input)
            && grows(x.img_cached, y.img_cached, cached)
            && grows(
                x.img_in.zip(x.img_cached).map(|(i, c)| i - c),
                y.img_in.zip(y.img_cached).map(|(i, c)| i - c),
                input - cached,
            )
    }
}

// Scan event name and data together. The normal single data line borrows the
// frame. Only multiline SSE needs a contiguous JSON buffer for from_slice.
fn fields(event: &[u8]) -> Option<(Option<&str>, Cow<'_, [u8]>)> {
    let mut name = None;
    let mut data = None;
    for line in std::str::from_utf8(event).ok()?.split(['\r', '\n']) {
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => name = Some(value.trim()),
            "data" => match &mut data {
                None => data = Some(Cow::Borrowed(value.as_bytes())),
                Some(buf) => {
                    if let Cow::Borrowed(first) = buf {
                        let mut joined = Vec::with_capacity(event.len());
                        joined.extend_from_slice(first);
                        *buf = Cow::Owned(joined);
                    }
                    let joined = buf.to_mut();
                    joined.push(b'\n');
                    joined.extend_from_slice(value.as_bytes());
                }
            },
            _ => {}
        }
    }
    Some((name, data?))
}

pub(crate) struct ImageEvents {
    framer: Framer,
    pending: Option<PendingImageUsage>,
    pub content: bool,
    complete: bool,
    pub failed: bool,
    limited: bool,
}

impl Default for ImageEvents {
    fn default() -> Self {
        Self {
            framer: Framer::image_errors(crate::http::pump::JSON_MAX),
            pending: None,
            content: false,
            complete: false,
            failed: false,
            limited: false,
        }
    }
}

pub(crate) struct ImageError {
    pub message: String,
    pub event: Bytes,
}

impl ImageEvents {
    pub fn finish(&mut self) -> Result<Option<PendingImageUsage>, End> {
        if self.failed {
            return Ok(None); // The explicit error has already been recorded.
        }
        if self.limited {
            return Err(End::ObservationIncomplete);
        }
        if self
            .framer
            .finish()
            .is_some_and(|tail| !tail.trim_ascii().is_empty())
        {
            return Err(End::Failed {
                code: ErrorCode::StreamTruncated.as_str().into(),
                source: crate::errors::SRC_STREAM,
                message: None,
            });
        }
        if !self.complete {
            return Err(missing());
        }
        Ok(self.pending.take())
    }

    pub fn observe(&mut self, chunk: Bytes, model: &str) -> Option<ImageError> {
        if self.failed {
            return None;
        }
        for frame in self.framer.push(chunk) {
            let Frame::Event(event) = frame else {
                self.limited = true;
                self.pending = None;
                continue;
            };
            let Some((name, data)) = fields(&event) else {
                continue;
            };
            let reply = serde_json::from_slice::<ImageReply>(&data).ok();
            // A malformed usage object must not hide an explicit error envelope.
            let fallback = if reply.is_none() {
                std::str::from_utf8(&data)
                    .ok()
                    .and_then(crate::usage::event_type)
            } else {
                None
            };
            let kind = reply
                .as_ref()
                .and_then(|r| r.kind)
                .or(fallback.as_deref())
                .or(name);
            if name == Some("error")
                || kind == Some("error")
                || reply.as_ref().is_some_and(|r| r.error.is_some())
            {
                self.failed = true;
                self.pending = None;
                let message = (event.len() <= CAPTURE_CAP)
                    .then(|| {
                        let v: serde_json::Value = serde_json::from_slice(&data).ok()?;
                        Some(
                            v.pointer("/error/message")
                                .or_else(|| v.get("message"))?
                                .as_str()?
                                .chars()
                                .take(4096)
                                .collect(),
                        )
                    })
                    .flatten()
                    .unwrap_or_else(|| "upstream image error event".into());
                return Some(ImageError {
                    message,
                    event: event.slice(..event.len().min(CAPTURE_CAP)),
                });
            }
            let Some(reply) = reply else { continue };
            if !reply.data
                && !reply.b64_json.as_ref().is_some_and(|v| v.0)
                && !reply.url.as_ref().is_some_and(|v| v.0)
            {
                continue;
            }
            match kind {
                Some("image_generation.partial_image" | "image_edit.partial_image") => {
                    self.content = true
                }
                Some("image_generation.completed" | "image_edit.completed") => {
                    self.content = true;
                    self.complete = true;
                    if self.limited {
                        continue;
                    }
                    if let Some(mut next) = reply.pending() {
                        if self
                            .pending
                            .as_ref()
                            .is_some_and(|p| !p.cumulative(&next, model))
                        {
                            next.image.state = ImageModalityState::Conflict;
                        }
                        self.pending = Some(next);
                    }
                }
                _ => {}
            }
        }
        None
    }

    #[cfg(test)]
    fn feed(&mut self, chunk: &[u8]) -> Option<ImageError> {
        self.observe(Bytes::from(chunk.to_vec()), "gpt-image-2")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(output: i64) -> String {
        format!("data: {{\"type\":\"image_generation.completed\",\"b64_json\":\"X\",\"usage\":{{\"input_tokens\":0,\"output_tokens\":{output}}}}}\n\n")
    }

    #[test]
    fn borrowed_json_and_edit_frames_require_usable_output() {
        for (url, valid) in [
            ("https://example.test/a", true),
            ("http://example.test", true),
            ("http:///a", false),
            ("data:image/png;base64,YQ==", true),
            ("data:image/png;base64, ", false),
            ("data:image/png;base64,!!!", false),
            ("data:image/;base64,X", false),
            ("file:///a", false),
            (" ", false),
        ] {
            let body = format!(
                r#"{{"data":[{{"b64_json":" "}},{{"url":"{url}"}}],"usage":{{"input_tokens":0,"output_tokens":10}}}}"#
            );
            assert_eq!(json(body.as_bytes()).is_ok(), valid, "{url}");
            assert!(json(&body.as_bytes()[..body.len() - 1]).is_err());
            let mut events = ImageEvents::default();
            events.feed(
                format!("event: image_edit.completed\ndata: {{\"url\":\"{url}\"}}\n\n").as_bytes(),
            );
            assert_eq!(events.finish().is_ok(), valid, "{url}");
            let mut events = ImageEvents::default();
            events.feed(format!("event: image_generation.completed\ndata: {body}\n\n").as_bytes());
            assert_eq!(events.finish().ok().flatten().is_some(), valid, "{url}");
        }
        let large = "A".repeat(5 << 20);
        let body = format!(
            r#"{{"data":[{{"b64_json":"{large}"}}],"usage":{{"input_tokens":1,"output_tokens":10}}}}"#
        );
        let parsed = json(body.as_bytes()).ok().flatten().expect("valid usage");
        assert_eq!(parsed.image.state, ImageModalityState::UnknownModality);
        let wire = Bytes::from(format!(
            "data: {{\"type\":\"image_edit.completed\",\"b64_json\":\"{large}\"}}\n\n"
        ));
        let (_, data) = fields(&wire).expect("data line");
        assert!(matches!(data, Cow::Borrowed(_)));
        assert_eq!(data.as_ptr(), wire[6..].as_ptr());
        let mut events = ImageEvents::default();
        assert!(events.observe(wire.clone(), "m").is_none());
        assert!(events.content && events.finish().is_ok());
    }

    #[test]
    fn multiline_edit_frame_keeps_image_and_usage_together() {
        let wire = Bytes::from(format!(
            "event: image_edit.completed\ndata: {{\"b64_json\":\"{}\",\ndata: \"usage\":{{\"input_tokens\":0,\"output_tokens\":42}}}}\n\n",
            "A".repeat(5 << 20)
        ));
        let mut events = ImageEvents::default();
        assert!(events.observe(wire, "m").is_none());
        let pending = events.finish().ok().flatten().expect("edit usage");
        assert_eq!(pending.image.tokens.img_out, Some(42));
    }

    #[test]
    fn cache_bounds_and_consistent_totals() {
        for (details, state, cached) in [
            (
                r#"{"text_tokens":10,"cached_tokens":5}"#,
                Some(ImageModalityState::Known),
                Some(0),
            ),
            (
                r#"{"text_tokens":4,"cached_tokens":5}"#,
                Some(ImageModalityState::UnknownModality),
                None,
            ),
            (
                r#"{"image_tokens":6,"cached_tokens":5,"cached_tokens_details":{"text_tokens":1}}"#,
                Some(ImageModalityState::Known),
                Some(4),
            ),
            (
                r#"{"image_tokens":6,"cached_tokens_details":{"text_tokens":1,"image_tokens":4}}"#,
                Some(ImageModalityState::Known),
                Some(4),
            ),
            (r#"{"text_tokens":6,"image_tokens":5}"#, None, None),
            (
                r#"{"image_tokens":6,"cached_tokens":5,"cached_tokens_details":{"image_tokens":0}}"#,
                None,
                None,
            ),
            (r#"{"cached_tokens":11}"#, None, None),
        ] {
            let body = format!(
                r#"{{"data":[{{"b64_json":"X"}}],"usage":{{"input_tokens":10,"output_tokens":100,"input_tokens_details":{details}}}}}"#
            );
            let parsed = json(body.as_bytes()).ok().flatten();
            assert_eq!(parsed.as_ref().map(|p| p.image.state), state, "{details}");
            assert_eq!(parsed.and_then(|p| p.image.tokens.img_cached), cached);
        }
    }

    #[test]
    fn cumulative_snapshots_never_sum_or_recover_from_conflict() {
        for (first, state) in [
            (50, ImageModalityState::Known),
            (100, ImageModalityState::Known),
            (150, ImageModalityState::Conflict),
        ] {
            let mut events = ImageEvents::default();
            for part in (frame(first) + &frame(100) + &frame(101) + &frame(-1))
                .as_bytes()
                .chunks(7)
            {
                events.feed(part);
            }
            let pending = events.finish().ok().flatten().expect("valid usage");
            assert_eq!(pending.usage.output, 101);
            assert_eq!(pending.image.state, state);
        }
    }

    #[test]
    fn late_failures_discard_pending_usage() {
        for tail in [
            "data: {",
            "event: error\ndata: {}\n\n",
            "data: {\"type\":\"error\"}\n\n",
            "data: {\"type\":\"error\",\"usage\":{}}\n\n",
        ] {
            let mut events = ImageEvents::default();
            events.feed((frame(100) + tail).as_bytes());
            assert!(events.finish().ok().flatten().is_none());
        }
        let mut events = ImageEvents {
            framer: Framer::image_errors(256),
            ..Default::default()
        };
        events.feed((frame(100) + &"A".repeat(257) + "\n\n" + &frame(150)).as_bytes());
        assert!(matches!(events.finish(), Err(End::ObservationIncomplete)));
    }

    #[test]
    fn error_fields_survive_every_chunk_boundary_and_line_ending() {
        for end in ["\n", "\r\n", "\r"] {
            for event in [
                format!(
                    "event: error{end}data: {{\"error\":{{\"message\":\"failed\"}}}}{end}{end}"
                ),
                format!("data: {{\"type\":\"error\",{end}data: \"message\":\"failed\"}}{end}{end}"),
            ] {
                for split in 0..=event.len() {
                    let mut observer = ImageEvents::default();
                    let error = observer
                        .feed(&event.as_bytes()[..split])
                        .or_else(|| observer.feed(&event.as_bytes()[split..]));
                    assert_eq!(error.map(|e| e.message).as_deref(), Some("failed"));
                }
            }
        }
    }

    #[test]
    fn oversize_skips_the_whole_event_and_resumes_at_its_boundary() {
        let mut observer = ImageEvents {
            framer: Framer::image_errors(CAPTURE_CAP),
            ..Default::default()
        };
        let big = format!(
            "data: {}\nevent: error\ndata: {{\"type\":\"error\"}}\n",
            "A".repeat(CAPTURE_CAP)
        );
        for chunk in big.as_bytes().chunks(71) {
            assert!(observer.feed(chunk).is_none());
        }
        assert!(
            observer.feed(b"\n").is_none(),
            "do not classify the tail of an oversized event"
        );
        assert!(observer
            .feed(b"data: {\"metadata\":{\"type\":\"error\"},\"note\":\"error\"}\n\n")
            .is_none());
        assert!(
            observer.feed(b"event: error\n\n").is_none(),
            "SSE dispatch needs a data field"
        );
        assert!(observer.feed(b"data: {\"type\":\"error\"}\n\n").is_some());
    }
}
