use super::*;
use ciallopa_core::CycleShareEvent;
use serde_json::{json, Value};

fn catalog() -> PriceTable {
    PriceTable::parse("[[model]]\nmodel='gpt-6.2-sol'\nin=2\nout=10").unwrap()
}

fn image(model: &str, usage: Value) -> ImageUsage {
    ImageUsage {
        image_model: model.into(),
        source: ImageSource::Direct,
        image: Some(ImageTokens::from_usage(&usage).unwrap()),
        driver: None,
    }
}

fn edit(model: &str) -> ImageUsage {
    image(
        model,
        json!({
            "input_tokens":1100, "output_tokens":4000, "total_tokens":5100,
            "input_tokens_details":{"text_tokens":100,"image_tokens":1000},
            "prompt":"private prompt", "url":"https://example.invalid", "file_id":"file-private",
            "b64_json":"QmFzZTY0", "size":"1024x1024"
        }),
    )
}

#[test]
fn published_rates_and_unpublished_credit_weights() {
    let prices = catalog();
    let generation = image(
        "GPT-Image-2-2026-04-21",
        json!({
            "input_tokens":1000, "input_tokens_details":{"text_tokens":1000},
            "output_tokens":4000
        }),
    );
    assert_eq!(generation.credits(0).included, Some(3.125));
    assert_eq!(generation.cost(&prices, 0), Some(0.125));
    let known = edit("gpt-image-2");
    assert_eq!(
        known.credits(0),
        ImageCredits {
            included: Some(3.2125),
            purchased: Some(3.2125),
            weight: 3.2125
        }
    );
    assert_eq!(known.cost(&prices, 0), Some(0.1285));
    assert_eq!(known.cost(&PriceTable::default(), 0), None);
    for model in [
        "gpt-image-2.5-flare",
        "gpt-image-2.5-sunburst-2026-09-08",
        "gpt-image-2.6-flare",
        "gpt-image-2.6-sunburst",
    ] {
        let img = edit(model);
        assert_eq!(
            img.credits(0),
            ImageCredits {
                weight: 0.855,
                ..Default::default()
            }
        );
        assert_eq!(img.cost(&prices, 0), Some(0.1285));
    }
    for model in ["gpt-image-2-2027-01-01", "gpt-image-2.6-other", "unknown"] {
        assert_eq!(edit(model).cost(&prices, 0), None);
        assert_eq!(edit(model).credits(0).included, None);
    }
}

#[test]
fn explicit_prices_and_credits_override_only_image_billing() {
    let mut prices = catalog();
    let img = edit("gpt-image-2");
    prices
        .edit(
            "GPT-IMAGE-2",
            &prices::Edit::Set {
                input: 10.,
                cache: None,
                out: 100.,
            },
        )
        .unwrap();
    assert_eq!(img.cost(&prices, 0), Some(0.411));
    prices.edit("gpt-image-2", &prices::Edit::Ignore).unwrap();
    assert_eq!(img.row_cost(&prices, 0), (Some(0.), "ignored"));
    let table = crate::credits::CreditTable::parse(
        "[models.gpt-image-2]\ninput=100\ncached=10\noutput=500\n[aliases]\n'gpt-image-2.6-flare'='gpt-image-2'"
    ).unwrap();
    for model in ["gpt-image-2", "gpt-image-2.6-flare"] {
        assert_eq!(
            edit(model).credits_with(&table, 0),
            ImageCredits {
                included: Some(2.11),
                purchased: Some(2.11),
                weight: 2.11
            }
        );
    }
}

#[test]
fn cached_modalities_and_output_split() {
    let prices = catalog();
    let mut usage = json!({
        "input_tokens":2000, "output_tokens":4000,
        "input_tokens_details":{"text_tokens":1000,"image_tokens":1000,"cached_tokens":1000,
            "cached_tokens_details":{"text_tokens":400,"image_tokens":600}}
    });
    let mut img = image("gpt-image-2", usage.clone());
    let split_only = json!({
        "input_tokens":2000,"output_tokens":4000,
        "input_tokens_details":{"text_tokens":1000,"image_tokens":1000},
        "cached_tokens_details":{"text_tokens":400,"image_tokens":600}
    });
    assert_eq!(ImageTokens::from_usage(&split_only), img.image);
    assert_eq!(img.credits(0).included, Some(3.1975));
    assert_eq!(img.cost(&prices, 0), Some(0.133));
    img.source = ImageSource::Responses;
    assert_eq!(img.cost(&prices, 0), Some(0.1279));
    assert_eq!(
        image("gpt-image-2.5-flare", usage.clone()).cost(&prices, 0),
        Some(0.133)
    );
    assert_eq!(
        image("gpt-image-2.6-flare", usage.clone()).cost(&prices, 0),
        Some(0.1279)
    );

    usage["output_tokens_details"] = json!({"image_tokens":3000,"text_tokens":1000});
    let text = image("gpt-image-2", usage.clone());
    assert_eq!(text.credits(0).purchased, Some(2.6975));
    assert_eq!(text.cost(&prices, 0), None);
    usage
        .as_object_mut()
        .unwrap()
        .remove("output_tokens_details");
    usage["input_tokens_details"]
        .as_object_mut()
        .unwrap()
        .remove("cached_tokens_details");
    let mut ambiguous = image("gpt-image-2", usage);
    assert_eq!(
        ambiguous.credits(0),
        ImageCredits {
            weight: 0.855,
            ..Default::default()
        }
    );
    assert_eq!(ambiguous.cost(&prices, 0), Some(0.133));
    ambiguous.source = ImageSource::Responses;
    assert_eq!(ambiguous.cost(&prices, 0), None);
}

#[test]
fn invalid_counts_are_not_normalized_or_inferred_from_size() {
    for bad in [
        json!({"count":1,"size":"1024x1024"}),
        json!({"input_tokens":-1,"output_tokens":10}),
        json!({"input_tokens":1,"output_tokens":10,"total_tokens":10}),
        json!({"input_tokens":1,"output_tokens":10,"input_tokens_details":{"image_tokens":2}}),
        json!({"input_tokens":1,"output_tokens":10,"output_tokens_details":{"image_tokens":8,"text_tokens":1}}),
        json!({"input_tokens":1,"output_tokens":10,"cached_tokens":2}),
        json!({"input_tokens":1,"output_tokens":10,"input_tokens_details":{"text_tokens":1,"cached_tokens":1,"cached_tokens_details":{"image_tokens":1}}}),
        json!({"input_tokens":1,"output_tokens":i64::MAX}),
    ] {
        assert_eq!(ImageTokens::from_usage(&bad), None, "{bad}");
    }
    let unknown = image("gpt-image-2", json!({"input_tokens":10,"output_tokens":1}));
    assert_eq!(unknown.credits(0).included, None);
    assert_eq!(unknown.cost(&catalog(), 0), None);
}

#[test]
fn driver_is_priced_independently_unless_it_already_contains_images() {
    let mut img = edit("gpt-image-2");
    img.source = ImageSource::Responses;
    let mut usage = json!({"input_tokens":1_000_000,"output_tokens":1_000});
    let driver = |u: &Value| DriverUsage::from_usage("gpt-6.2-sol", Tier::Ultrafast, u).unwrap();
    img.driver = Some(driver(&usage));
    // The driver contributes 301.5 included or 150.75 purchased (promo), and $12.06.
    let charge = img.credits(0);
    assert_eq!(charge.included, Some(304.7125));
    assert_eq!(charge.purchased, Some(153.9625));
    assert_eq!(charge.weight, 304.7125);
    assert!((img.cost(&catalog(), 0).unwrap() - 12.1885).abs() < 1e-9);
    assert_eq!(img.totals().unwrap().input, 1_001_100);
    img.image_model = "gpt-image-2.6-flare".into();
    assert_eq!(img.credits(0).included, None);
    assert_eq!(img.credits(0).weight, 302.355);
    img.image_model = "gpt-image-2".into();
    for field in ["input_tokens_details", "output_tokens_details"] {
        usage[field] = json!({"image_tokens":1});
        img.driver = Some(driver(&usage));
        assert_eq!(
            img.credits(0),
            ImageCredits {
                weight: 3.2125,
                ..Default::default()
            }
        );
        assert_eq!(img.cost(&catalog(), 0), None);
        assert_eq!(img.totals().unwrap().input, 1100);
        let stored = serde_json::to_string(&img).unwrap();
        assert_eq!(serde_json::from_str::<ImageUsage>(&stored).unwrap(), img);
        usage.as_object_mut().unwrap().remove(field);
    }
}

#[tokio::test]
async fn stored_images_agree_across_records_key_totals_history_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let config = cfg(dir.path());
    let recorder = Recorder::open(&config).unwrap();
    recorder.set_prices(catalog());
    let start = (now_ms() / 1000 - 5) * 1000;
    let reset = start / 1000 + 3600;
    let quota = |pct, reset| QuotaObs {
        p_pct: Some(pct),
        p_reset: Some(reset),
        p_window_min: Some(10080),
        ..Default::default()
    };
    let mut checkpoint = serde_json::Map::new();
    for (n, key, model, pct) in [
        (0, "known", "gpt-image-2", 50.),
        (1, "unknown", "gpt-image-2.6-flare", 50.),
        (2, "purchased", "gpt-image-2", 100.),
    ] {
        checkpoint.insert(
            key.into(),
            json!({
                "window_minutes":10080,"baseline_started_ms":start,"baseline_used_pct":0.,
                "fresh_reset":false,"resets_at_ms":reset*1000,"key_credits":{"earlier":4.}
            }),
        );
        let mut row = Record::new(recorder.ids.next_at(start + n), Transport::Http, "images");
        row.status = 200;
        row.account = Some(key.into());
        row.key = Some(key.into());
        row.model = Some(model.into());
        row.resp_model = Some("gpt-6.2-sol".into());
        row.service_tier = Some("ultrafast".into());
        row.input_tokens = Some(1_000_000);
        row.image_usage = Some(Box::new(edit(model)));
        row.quota = Some(quota(pct, reset));
        assert!(recorder.record(row.clone()));
        row.image_usage = None;
        assert!(recorder.record(row)); // duplicate id cannot overwrite the breakdown
    }
    recorder.flush_blocking().unwrap();
    let open = recorder
        .quota_history(Some("unknown"), 0, now_ms())
        .await
        .unwrap();
    assert_eq!(open[0].cycles[0].credits_used, None);
    assert_eq!(open[0].cycles[0].api_cost_usd, Some(0.1285));
    recorder
        .kv_set(
            "cycle_share_state_v2",
            &Value::Object(checkpoint).to_string(),
        )
        .unwrap();
    for key in ["known", "unknown", "purchased"] {
        assert!(recorder.observe_quota_with_id(
            recorder.ids.next_at(start + 2000),
            key,
            "manual",
            quota(0., reset + 604800)
        ));
    }
    recorder.shutdown();
    let c = schema::open_ro(&config.path).unwrap();
    let stored: String = c
        .query_row(
            "SELECT image_usage FROM requests ORDER BY id LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stored).unwrap(),
        json!({
            "image_model":"gpt-image-2", "source":"direct",
            "image":{"input":1100,"output":4000,"image_input":1000,"image_output":4000,"image_cached":0}
        })
    );
    drop(c);

    let r = Recorder::open(&config).unwrap();
    r.set_prices(catalog());
    let summary = r
        .summary(SummaryQuery {
            group_by: vec![Dim::Key],
            bucket_day: Some(0),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(summary.total.count, 3);
    assert_eq!(summary.total.unknown_credits, 1);
    assert_eq!(summary.total.credits, Some(6.425));
    assert_eq!(summary.total.input_tokens, 3300);
    assert_eq!(summary.total.output_tokens, 12000);
    assert_eq!(summary.buckets.unwrap()[0].cost_usd, Some(0.3855));
    for group in summary.groups {
        let key = group.group["key"].as_deref().unwrap();
        let unknown = key == "unknown";
        let expected = (!unknown).then_some(3.2125);
        assert_eq!(group.credits, expected);
        assert_eq!(group.cost_usd, Some(0.1285));
        let h = r.quota_history(Some(key), 0, now_ms()).await.unwrap();
        let closed = h[0].cycles.iter().find(|c| !c.open).unwrap();
        if key == "purchased" {
            assert_eq!(closed.over_credits, expected);
            assert_eq!(closed.over_api_usd, Some(0.1285));
        } else {
            assert_eq!(closed.credits_used, expected);
            assert_eq!(closed.api_cost_usd, Some(0.1285));
        }
        let restored = r.load_cycle_shares([key.to_owned()]).await.unwrap();
        assert_eq!(restored[0].1.baseline.key_credits["earlier"], 4.);
        let events: Vec<_> = restored[0]
            .1
            .events
            .iter()
            .filter_map(|e| match e {
                CycleShareEvent::Usage {
                    request_id,
                    label,
                    weight,
                    ..
                } => Some((request_id.unwrap(), label, *weight)),
                _ => None,
            })
            .collect();
        assert_eq!(events.len(), 1);
        let (id, label, weight) = events[0];
        assert_eq!(label, key);
        assert_eq!(weight, expected.unwrap_or(0.855));
        let row = r.record_by_id(id).await.unwrap().unwrap();
        assert_eq!(row.cost_usd, Some(0.1285));
        assert_eq!(row.image_usage, Some(edit(row.model.as_deref().unwrap())));
    }
    r.shutdown();
}
