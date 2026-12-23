use super::*;
use crate::credits::{usage_weight, CreditSnapshot, CreditTable};
use crate::prices::{Edit, Usage};
use ImageModalityState::{Conflict, Known, UnknownModality};

const MODEL: &str = "gpt-image-2";
const TOKENS: Usage = Usage {
    input: 4_000_000,
    cached: 2_000_000,
    output: 1_000_000,
    cache_write: 0,
};
const IMAGE: ImageUsage = ImageUsage {
    state: Known,
    tokens: ImageTokens {
        img_in: Some(2_000_000),
        img_cached: Some(1_000_000),
        img_out: Some(1_000_000),
    },
};

fn prices() -> PriceTable {
    // A synced single-rate price must not shadow published modality rates.
    PriceTable::parse("[[model]]\nmodel='gpt-image-2'\nin=99\nout=99").unwrap()
}

fn cost(prices: &PriceTable, model: &str, image: ImageUsage) -> Charge {
    charge(prices, Some(model), Tier::Standard, 0, TOKENS, Some(image))
}

fn image_charge_with(config: &str, model: &str) -> Charge {
    let mut snapshot = CreditSnapshot::new();
    snapshot.table = Arc::new(CreditTable::parse(config).unwrap());
    crate::images::Bill::new(TOKENS, IMAGE).charge(
        &mut snapshot,
        Some(model),
        Tier::Standard,
        0,
        crate::prices::ResolvedPrice::Unknown,
    )
}

#[test]
fn image_override_discounts_included_credits_and_weight_only() {
    let charge = image_charge_with(
        "[models.gpt-image-2]\ninput=10\ncached=2\noutput=3\nstandard_included=0.5",
        MODEL,
    );
    assert_eq!(charge.included, Some(13.5));
    assert_eq!(charge.purchased, Some(27.));
    assert_eq!(charge.weight, 13.5);
}

#[test]
fn image_credit_alias_uses_builtin_modality_rates() {
    let charge = image_charge_with("[aliases]\nphoto='gpt-image-2'", "PHOTO-2026-04-21");
    assert_eq!(charge.included, Some(1156.25));
    assert_eq!(charge.purchased, Some(1156.25));
    assert_eq!(charge.weight, 1156.25);
}

#[test]
fn modality_rates_and_unpublished_credit_fallback() {
    // One million of each input category and one million image outputs.
    let expected = Charge {
        usd: Some(46.25),
        included: Some(1156.25),
        purchased: Some(1156.25),
        weight: 1156.25,
    };
    for model in [MODEL, "GPT-IMAGE-2-2026-04-21"] {
        assert_eq!(cost(&prices(), model, IMAGE), expected);
        assert_eq!(
            cost(&PriceTable::default(), model, IMAGE),
            Charge {
                usd: None,
                ..expected
            }
        );
    }
    let mixed = Usage {
        output: 2_000_000,
        ..TOKENS
    };
    let c = charge(
        &prices(),
        Some(MODEL),
        Tier::Standard,
        0,
        mixed,
        Some(IMAGE),
    );
    assert_eq!(
        (c.usd, c.included, c.purchased),
        (None, Some(1406.25), Some(1406.25))
    );
    for model in [
        "gpt-image-2.5-flare-2026-09-08",
        "gpt-image-2.5-sunburst",
        "gpt-image-2.6-flare",
        "gpt-image-2.6-sunburst",
    ] {
        assert_eq!(
            cost(&prices(), model, IMAGE),
            Charge {
                usd: Some(46.25),
                weight: 310.,
                ..Default::default()
            }
        );
        assert_eq!(
            usage_weight(Some(model), Tier::Standard, TOKENS, Some(IMAGE)),
            310.
        );
    }
    assert_eq!(
        cost(&prices(), "gpt-image-20", IMAGE),
        Charge {
            weight: 310.,
            ..Default::default()
        }
    );
}

#[test]
fn missing_ambiguous_and_impossible_splits_never_use_text_rates() {
    let fallback = Charge {
        weight: 310.,
        ..Default::default()
    };
    for state in [UnknownModality, Conflict] {
        assert_eq!(
            cost(&prices(), MODEL, ImageUsage { state, ..IMAGE }),
            fallback
        );
    }
    let mut image = IMAGE;
    image.tokens.img_cached = None;
    assert_eq!(image.normalized(TOKENS).state, UnknownModality);
    assert_eq!(cost(&prices(), MODEL, image), fallback);
    for (input, cached, expected) in [(0, 2, 0), (4, 2, 2), (2, 0, 0), (2, 4, 2)] {
        image.tokens.img_in = Some(input);
        let normalized = image.normalized(Usage {
            input: 4,
            cached,
            ..TOKENS
        });
        assert_eq!(
            (normalized.state, normalized.tokens.img_cached),
            (Known, Some(expected))
        );
    }
    for (input, cached, output) in [
        (-1, 0, 1),
        (5, 1, 1),
        (1, 2, 1),
        (4, 3, 1),
        (3, 0, 1),
        (1, -1, 1),
        (1, 1, 2),
        (1, 1, -1),
    ] {
        let bad = ImageUsage {
            state: Known,
            tokens: ImageTokens {
                img_in: Some(input * 1_000_000),
                img_cached: Some(cached * 1_000_000),
                img_out: Some(output * 1_000_000),
            },
        };
        assert_eq!(bad.normalized(TOKENS).state, Conflict);
        assert_eq!(cost(&prices(), MODEL, bad), fallback);
    }
}

fn request(ms: i64, state: ImageModalityState) -> Record {
    let mut row = Record::new(ms << SEQ_BITS, Transport::Sse, "images");
    row.model = Some("alias".into());
    row.resp_model = Some(MODEL.into());
    row.account = Some("acct".into());
    row.key = Some("mine".into());
    row.status = 200;
    row.input_tokens = Some(TOKENS.input);
    row.output_tokens = Some(TOKENS.output);
    row.cached_tokens = Some(TOKENS.cached);
    row.image_usage = Some(ImageUsage { state, ..IMAGE });
    row
}

#[tokio::test]
async fn historical_records_rollup_and_cycles_use_current_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(dir.path())).unwrap();
    let base = now_ms() - 1000;
    let mut first = request(base, Known);
    first.quota = Some(QuotaObs {
        p_pct: Some(10.),
        p_reset: Some(base / 1000 + 3600),
        ..Default::default()
    });
    let mut over = request(base + 1, Known);
    over.quota = Some(QuotaObs {
        p_pct: Some(100.),
        p_reset: Some(base / 1000 + 3600),
        ..Default::default()
    });
    assert!(r.record(first.clone()));
    assert!(r.record(over));
    r.flush_blocking().unwrap();
    let mut table = prices();
    r.set_prices(table.clone());
    let q = SummaryQuery::default();
    assert_eq!(
        r.summary(q.clone()).await.unwrap().total.cost_usd,
        Some(92.5)
    );
    let c = crate::schema::open_ro(r.path()).unwrap();
    let acct = crate::filter::label_id(&c, "acct").unwrap().unwrap();
    let cycle = crate::cycles::load_cycle(
        &c,
        &table,
        &mut CreditSnapshot::new(),
        acct,
        WindowKind::Primary,
        None,
        0..i64::MAX,
    )
    .unwrap();
    assert_eq!(
        (cycle.capacity().credits_used, cycle.over_credits()),
        (1156.25, Some(1156.25))
    );
    assert_eq!(
        (cycle.api_cost(), cycle.over_api_cost()),
        (Some(46.25), Some(46.25))
    );

    // Pin the same price table and cache while replacing the credit snapshot.
    let cache = crate::summary::Cache::default();
    let summary = |rates: &mut CreditSnapshot| {
        crate::summary::query(&c, &q, &r.prices(), rates, Some(&cache), true).unwrap()
    };
    assert_eq!(
        summary(&mut CreditSnapshot::new()).total.credits,
        Some(2312.5)
    );
    let mut snapshot = CreditSnapshot::new();
    snapshot.table = Arc::new(CreditTable::parse(
        "[aliases]\n'gpt-image-2.6-flare'='gpt-image-2'\n[models.gpt-image-2]\ninput=10\ncached=2\noutput=3"
    ).unwrap());
    let summary = summary(&mut snapshot);
    assert_eq!(
        snapshot.weight(
            Some("gpt-image-2.6-flare"),
            Tier::Standard,
            TOKENS,
            Some(IMAGE)
        ),
        27.
    );
    assert_eq!(summary.total.credits, Some(54.));
    assert_eq!(
        snapshot.weight(Some(MODEL), Tier::Standard, TOKENS, Some(IMAGE)),
        27.
    );
    table
        .edit(
            MODEL,
            &Edit::Set {
                input: 2.,
                cache: Some(1.),
                out: 4.,
            },
        )
        .unwrap();
    r.set_prices(table.clone());
    assert_eq!(
        r.summary(q.clone()).await.unwrap().total.cost_usd,
        Some(20.)
    );
    let row = r.record_by_id(first.id).await.unwrap().unwrap();
    assert_eq!((row.cost_usd, row.price_status), (Some(10.), "ok"));
    let unknown = ImageUsage {
        state: UnknownModality,
        ..IMAGE
    };
    let conflict = ImageUsage {
        state: Conflict,
        ..IMAGE
    };
    assert_eq!(cost(&table, MODEL, unknown).usd, Some(10.));
    assert_eq!(cost(&table, MODEL, conflict).usd, None);
    assert_eq!(
        snapshot.weight(Some(MODEL), Tier::Standard, TOKENS, Some(unknown)),
        27.
    );
    assert_eq!(
        snapshot.weight(Some(MODEL), Tier::Standard, TOKENS, Some(conflict)),
        310.
    );
    table.edit(MODEL, &Edit::Ignore).unwrap();
    assert_eq!(cost(&table, MODEL, conflict).usd, None);
    r.set_prices(table);
    assert_eq!(r.summary(q).await.unwrap().total.cost_usd, Some(0.));
    let row = r.record_by_id(first.id).await.unwrap().unwrap();
    assert_eq!((row.cost_usd, row.price_status), (Some(0.), "ignored"));
    r.shutdown();
}

#[tokio::test]
async fn text_output_only_excludes_its_own_request_from_image_usd() {
    use crate::rollup::HOUR;
    let dir = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(dir.path())).unwrap();
    let base = (now_ms() / HOUR - 1) * HOUR;
    r.set_prices(prices());
    assert!(r.record(request(base, Known)));
    let mut mixed = request(base + 1, Known);
    mixed.output_tokens = Some(2_000_000);
    assert!(r.record(mixed));
    // A different key in this hour has the same model and token counts.
    let mut other = request(base + 2, Known);
    other.key = Some("other".into());
    assert!(r.record(other));
    r.flush_blocking().unwrap();
    let q = SummaryQuery {
        from_ms: base,
        to_ms: base + HOUR - 1,
        filters: Filters {
            key: vec!["mine".into()],
            exact_key: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let c = crate::schema::open_ro(r.path()).unwrap();
    let raw = crate::summary::query(&c, &q, &r.prices(), &mut CreditSnapshot::new(), None, false)
        .unwrap();
    assert_eq!(
        (
            raw.total.cost_usd,
            raw.total.unknown_price,
            raw.total.credits
        ),
        (Some(46.25), 1, Some(2562.5))
    );
    assert_eq!(r.summary(q.clone()).await.unwrap(), raw);
    let usage = r
        .account_usage_24h(q.from_ms, q.to_ms, false)
        .await
        .unwrap();
    assert_eq!(usage["acct"].cost_usd, Some(92.5));
    r.shutdown();
}

#[tokio::test]
async fn record_rows_expose_the_normalized_image_split() {
    let dir = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(dir.path())).unwrap();
    r.set_prices(prices());
    let base = now_ms() - 1000;
    let mut partial = request(base + 2, UnknownModality);
    partial.image_usage = Some(ImageUsage {
        state: UnknownModality,
        tokens: ImageTokens {
            img_cached: None,
            ..IMAGE.tokens
        },
    });
    let mut text = request(base + 4, Known);
    text.image_usage = None;
    for row in [
        request(base, Known),
        partial,
        request(base + 3, Conflict),
        text,
    ] {
        assert!(r.record(row));
    }
    r.flush_blocking().unwrap();
    let row = |ms: i64| {
        let r = &r;
        async move { r.record_by_id(ms << SEQ_BITS).await.unwrap().unwrap() }
    };
    let known = row(base).await;
    assert_eq!(
        known.image_usage,
        Some(crate::RecordImageUsage {
            input: Some(2_000_000),
            cached: Some(1_000_000),
            output: Some(1_000_000),
            state: 1,
        })
    );
    assert_eq!((known.cost_usd, known.price_status), (Some(46.25), "ok"));
    let json = serde_json::to_value(&known).unwrap();
    assert_eq!(json["image_usage"]["state"], 1);
    let unknown = row(base + 2).await;
    assert_eq!(
        unknown.image_usage.map(|u| (u.cached, u.state)),
        Some((None, 2))
    );
    assert_eq!(unknown.price_status, "unknown_price");
    // Conflicting snapshots keep their stored counts but are never priced.
    let conflict = row(base + 3).await;
    assert_eq!(
        conflict.image_usage.map(|u| (u.input, u.output, u.state)),
        Some((Some(2_000_000), Some(1_000_000), 3))
    );
    assert_eq!(conflict.price_status, "unknown_price");
    let text = serde_json::to_value(row(base + 4).await).unwrap();
    assert!(text.get("image_usage").is_none(), "{text}");
    r.shutdown();
}
