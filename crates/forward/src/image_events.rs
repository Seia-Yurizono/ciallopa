//! Bounded passive observation. Only token counts survive a completed frame.
use ciallopa_usage::{detail::CAPTURE_CAP, ImageSource, ImageTokens, ImageUsage};
use serde_json::Value;

fn has_image(row: &Value) -> bool {
    if row["b64_json"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
    {
        return true;
    }
    let Some(url) = row["url"].as_str().map(str::trim) else {
        return false;
    };
    if let Some(data) = url.strip_prefix("data:image/") {
        return data
            .split_once(";base64,")
            .is_some_and(|(fmt, image)| !fmt.trim().is_empty() && !image.trim().is_empty());
    }
    reqwest::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.has_host())
}

pub fn json(bytes: &[u8], model: &str) -> Option<ImageUsage> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    value["data"]
        .as_array()?
        .iter()
        .any(has_image)
        .then_some(())?;
    direct(&value, model)
}

fn direct(value: &Value, model: &str) -> Option<ImageUsage> {
    let image = ImageTokens::from_usage(&value["usage"])?;
    Some(ImageUsage {
        image_model: value["model"]
            .as_str()
            .and_then(ciallopa_usage::observation::clean_id)
            .unwrap_or_else(|| model.into()),
        source: ImageSource::Direct,
        image: Some(image),
        driver: None,
    })
}

pub(crate) struct ImageEvents {
    framer: crate::sse::Framer,
    pending: Option<ImageUsage>,
    failed: bool,
    limited: bool,
}

impl Default for ImageEvents {
    fn default() -> Self {
        Self {
            framer: crate::sse::Framer::image_errors(crate::http::pump::JSON_MAX),
            pending: None,
            failed: false,
            limited: false,
        }
    }
}

pub(crate) struct ImageError {
    pub message: String,
    pub event: Vec<u8>,
}

impl ImageEvents {
    #[cfg(test)]
    fn feed(&mut self, chunk: &[u8]) -> Option<ImageError> {
        self.observe(chunk, "gpt-image-2")
    }

    pub fn finish(&mut self) -> Option<ImageUsage> {
        if self
            .framer
            .finish()
            .is_some_and(|tail| !tail.trim_ascii().is_empty())
        {
            return None;
        }
        self.pending.take()
    }

    pub fn observe(&mut self, chunk: &[u8], model: &str) -> Option<ImageError> {
        if self.failed {
            return None;
        }
        for chunk in chunk.chunks(CAPTURE_CAP) {
            for frame in self.framer.push(bytes::Bytes::copy_from_slice(chunk)) {
                let crate::sse::Frame::Event(event) = frame else {
                    // An unobservable frame could supersede earlier usage or be an error.
                    self.limited = true;
                    self.pending = None;
                    continue;
                };
                let Some(data) = crate::sse::data(&event) else {
                    continue;
                };
                let ty = crate::usage::event_type(&data);
                let name = std::str::from_utf8(&event)
                    .ok()?
                    .split(['\r', '\n'])
                    .filter_map(|line| line.strip_prefix("event:"))
                    .next_back()
                    .map(str::trim);
                if name == Some("error") || ty.as_deref() == Some("error") {
                    self.failed = true;
                    self.pending = None;
                    let json = (event.len() <= CAPTURE_CAP)
                        .then(|| serde_json::from_str::<Value>(&data).ok())
                        .flatten();
                    let message = json
                        .as_ref()
                        .and_then(|v| v.pointer("/error/message").or_else(|| v.get("message")))
                        .and_then(Value::as_str)
                        .unwrap_or("upstream image error event")
                        .chars()
                        .take(4096)
                        .collect();
                    return Some(ImageError {
                        message,
                        event: event[..event.len().min(CAPTURE_CAP)].to_vec(),
                    });
                }
                if self.limited
                    || !matches!(
                        ty.as_deref().or(name),
                        Some("image_generation.completed" | "image_edit.completed")
                    )
                {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<Value>(&data) else {
                    continue;
                };
                if !has_image(&value) {
                    continue;
                }
                let Some(mut usage) = direct(&value, model) else {
                    continue;
                };
                // Repeated snapshots are request totals. Allow cumulative growth,
                // but never price regressing or contradictory counts as exact.
                if let Some(prev) = &self.pending {
                    if let (Some(a), Some(b)) = (prev.image, usage.image.as_mut()) {
                        b.conflicting = a.conflicting
                            || prev.image_model != usage.image_model
                            || !cumulative(a, *b);
                    }
                }
                self.pending = Some(usage);
            }
        }
        None
    }
}

fn cumulative(a: ImageTokens, b: ImageTokens) -> bool {
    let grows =
        |before: i64, after: i64, total_delta: i64| (0..=total_delta).contains(&(after - before));
    let input = b.input - a.input;
    grows(a.cached, b.cached, input)
        && grows(a.image_output, b.image_output, b.output - a.output)
        && a.image_input
            .zip(b.image_input)
            .is_none_or(|(x, y)| grows(x, y, input))
        && a.image_cached
            .zip(b.image_cached)
            .is_none_or(|(x, y)| grows(x, y, b.cached - a.cached))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_json_requires_a_usable_row() {
        for (url, valid) in [
            ("https://example.test/image.png", true),
            ("data:image/png;base64,YQ==", true),
            ("data:image/png;base64,", false),
            ("javascript:void(0)", false),
            (" ", false),
        ] {
            let body=serde_json::json!({"data":[{"b64_json":" "},{"url":url}],"usage":{"input_tokens":0,"output_tokens":100}}).to_string();
            assert_eq!(json(body.as_bytes(), "gpt-image-2").is_some(), valid);
            assert!(json(&body.as_bytes()[..body.len() - 1], "gpt-image-2").is_none());
        }
    }

    #[test]
    fn snapshots_keep_only_the_last_valid_total_and_conflicts_lose_exact_cost() {
        let frame = |output| {
            format!("data: {{\"type\":\"image_generation.completed\",\"b64_json\":\"YQ==\",\"usage\":{{\"input_tokens\":0,\"output_tokens\":{output}}}}}\n\n")
        };
        for (first, exact, weight) in [(50, Some(0.075), 0.075), (150, None, 0.02)] {
            let mut observer = ImageEvents::default();
            let wire = frame(first) + &frame(100) + &frame(-1);
            for chunk in wire.as_bytes().chunks(7) {
                assert!(observer.feed(chunk).is_none());
            }
            let usage = observer.finish().expect("valid snapshot");
            let credits = usage.credits(0);
            assert_eq!((credits.included, credits.weight), (exact, weight));
            if exact.is_none() {
                let prices = ciallopa_usage::prices::PriceTable::parse(
                    "[[model]]\nmodel='gpt-image-2'\nin=1\nout=10",
                )
                .expect("prices");
                assert_eq!(usage.cost(&prices, 0), None);
            }
        }
        for tail in ["event: error\ndata: {}\n\n", "data: {"] {
            let mut observer = ImageEvents::default();
            observer.feed(format!("{}{tail}", frame(100)).as_bytes());
            assert!(observer.finish().is_none());
        }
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
            framer: crate::sse::Framer::image_errors(CAPTURE_CAP),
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
