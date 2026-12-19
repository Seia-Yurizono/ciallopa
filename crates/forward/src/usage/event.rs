//! Select only response fields used by the recorder and live attribution.
//! Unknown fields (especially output and tool arguments) go through IgnoredAny.
use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::Value;
use std::borrow::Cow;

#[derive(Default)]
pub(crate) struct Event<'a> {
    pub ty: Option<Cow<'a, str>>,
    pub response: Option<Box<Response<'a>>>,
    // The SSE envelope reader rejects duplicate types. WS historically took the last.
    pub duplicate_type: bool,
}

#[derive(Default)]
pub(crate) struct Response<'a> {
    pub id: Option<Cow<'a, str>>,
    pub model: Option<Cow<'a, str>>,
    pub tier: Option<Cow<'a, str>>,
    pub effort: Option<Cow<'a, str>>,
    pub reason: Option<Cow<'a, str>>,
    pub(super) usage: Option<Tokens>,
    explicit_usage: bool,
}

#[derive(Default, Debug, PartialEq)]
pub(super) struct Tokens {
    pub input: Option<i64>,
    pub output: Option<i64>,
    pub cached: Option<i64>,
    pub write: Option<i64>,
    pub reasoning: Option<i64>,
}

#[derive(serde::Deserialize)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

// Derived struct deserializers reject repeated fields. Keep the same last-value
// semantics as serde_json::Value without buffering the rest of the object.
trait Fields<'de>: Default {
    fn read<M: MapAccess<'de>>(&mut self, key: &str, map: &mut M) -> Result<(), M::Error>;
}

struct Object<T>(T);
impl<'de, T: Fields<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_map(Self(T::default()))
    }
}

impl<'de, T: Fields<'de>> Visitor<'de> for Object<T> {
    type Value = Self;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a response object")
    }

    fn visit_map<M: MapAccess<'de>>(mut self, mut map: M) -> Result<Self, M::Error> {
        while let Some(Text(key)) = map.next_key()? {
            self.0.read(&key, &mut map)?;
        }
        Ok(self)
    }
}

impl<'a> Event<'a> {
    pub(crate) fn parse(text: &'a str) -> Option<Self> {
        serde_json::from_str::<Object<Self>>(text).ok().map(|e| e.0)
    }
}

impl<'de> Fields<'de> for Event<'de> {
    fn read<M: MapAccess<'de>>(&mut self, key: &str, map: &mut M) -> Result<(), M::Error> {
        match key {
            "type" => {
                self.duplicate_type |= self.ty.is_some();
                self.ty = Some(map.next_value::<Text>()?.0);
            }
            "response" => {
                self.response = map
                    .next_value::<Option<Object<Response>>>()?
                    .map(|v| Box::new(v.0));
            }
            _ => {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

impl<'de> Fields<'de> for Response<'de> {
    fn read<M: MapAccess<'de>>(&mut self, key: &str, map: &mut M) -> Result<(), M::Error> {
        #[derive(serde::Deserialize)]
        struct Reasoning<'a> {
            #[serde(borrow)]
            effort: Option<Text<'a>>,
        }
        #[derive(serde::Deserialize)]
        struct Incomplete<'a> {
            #[serde(borrow)]
            reason: Option<Text<'a>>,
        }
        #[derive(serde::Deserialize)]
        struct Tools {
            image_gen: Option<Object<Tokens>>,
        }
        match key {
            "id" => self.id = map.next_value::<Option<Text>>()?.map(|s| s.0),
            "model" => self.model = map.next_value::<Option<Text>>()?.map(|s| s.0),
            "service_tier" => self.tier = map.next_value::<Option<Text>>()?.map(|s| s.0),
            "reasoning" => {
                self.effort = map
                    .next_value::<Option<Reasoning>>()?
                    .and_then(|r| Some(r.effort?.0))
            }
            "incomplete_details" => {
                self.reason = map
                    .next_value::<Option<Incomplete>>()?
                    .and_then(|r| Some(r.reason?.0))
            }
            // An explicit null still takes precedence over the tool fallback.
            "usage" => {
                self.explicit_usage = true;
                self.usage = Some(
                    map.next_value::<Option<Object<Tokens>>>()?
                        .map(|u| u.0)
                        .unwrap_or_default(),
                )
            }
            "tool_usage" if !self.explicit_usage => {
                self.usage = map
                    .next_value::<Option<Tools>>()?
                    .and_then(|tools| Some(tools.image_gen?.0));
            }
            _ => {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

impl<'de> Fields<'de> for Tokens {
    fn read<M: MapAccess<'de>>(&mut self, key: &str, map: &mut M) -> Result<(), M::Error> {
        #[derive(serde::Deserialize, Default)]
        struct Input {
            cached_tokens: Option<i64>,
            cache_write_tokens: Option<i64>,
        }
        #[derive(serde::Deserialize)]
        struct Output {
            reasoning_tokens: Option<i64>,
        }
        match key {
            "input_tokens" => self.input = map.next_value()?,
            "output_tokens" => self.output = map.next_value()?,
            "input_tokens_details" => {
                let details = map.next_value::<Option<Input>>()?.unwrap_or_default();
                self.cached = details.cached_tokens;
                self.write = details.cache_write_tokens;
            }
            "output_tokens_details" => {
                self.reasoning = map
                    .next_value::<Option<Output>>()?
                    .and_then(|d| d.reasoning_tokens);
            }
            _ => {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

impl Tokens {
    pub(super) fn from_value(u: &Value) -> Self {
        let n = |p: &str| u.pointer(p).and_then(Value::as_i64);
        Self {
            input: n("/input_tokens"),
            output: n("/output_tokens"),
            cached: n("/input_tokens_details/cached_tokens"),
            write: n("/input_tokens_details/cache_write_tokens"),
            reasoning: n("/output_tokens_details/reasoning_tokens"),
        }
    }
}

impl<'a> Response<'a> {
    // Structured errors and envelopes with a mistyped field retain permissive
    // field-by-field extraction. Never reject an otherwise usable observation.
    pub(super) fn from_value(r: &'a Value) -> Self {
        let field = |p: &str| r.pointer(p).and_then(Value::as_str).map(Cow::Borrowed);
        Self {
            explicit_usage: r.get("usage").is_some(),
            id: field("/id"),
            model: field("/model"),
            tier: field("/service_tier"),
            effort: field("/reasoning/effort"),
            reason: field("/incomplete_details/reason"),
            usage: r
                .get("usage")
                .or_else(|| r.pointer("/tool_usage/image_gen"))
                .map(Tokens::from_value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_metadata_and_usage_match_the_structured_view() {
        for fields in [
            r#""usage":{"input_tokens":0,"output_tokens":-2,"input_tokens_details":{"cached_tokens":4,"cache_write_tokens":5},"output_tokens_details":{"reasoning_tokens":6}}"#,
            r#""tool_usage":{"image_gen":{"input_tokens":10}},"usage":null"#,
            r#""usage":{"input_tokens":1,"input_tokens":2},"tool_usage":{"image_gen":{"input_tokens":10}}"#,
            r#""tool_usage":{"image_gen":{"output_tokens":1}},"tool_usage":{"image_gen":{"output_tokens":2}}"#,
        ] {
            let text = format!(
                r#"{{"type":"response.done","response":{{"id":"resp-1","model":"m\u0031","service_tier":"fast","reasoning":{{"effort":"low"}},{fields}}}}}"#
            );
            let view = Event::parse(&text).unwrap();
            assert!(matches!(view.ty, Some(Cow::Borrowed("response.done"))));
            let r = view.response.unwrap();
            assert!(matches!(r.id, Some(Cow::Borrowed("resp-1"))));
            assert!(matches!(r.effort, Some(Cow::Borrowed("low"))));
            assert_eq!(r.model.as_deref(), Some("m1"));
            let tree: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(r.usage, Response::from_value(&tree["response"]).usage);
        }
    }
}
