//! Synthetic models.dev provider responses. No test requires network access.

use super::{append, other_engine, remote_batch, usage_by};
use crate::{
    Engine,
    pricing::{FeedId, Fetched, PricePollReport},
};
use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use tracti_model::{PriceSource, PricingModel, Provider, TokenCounts, TractiApi};

fn now() -> DateTime<Utc> {
    "2026-12-12T01:00:00Z".parse().unwrap()
}

fn shard(name: &str, id: &str, cost: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "id": name,
        "models": {id: {"id": id,"type": "chat","cost": cost}}
    }))
    .unwrap()
}

impl Engine {
    /// Refresh from a server that sends no ETags.
    fn poll_pricing_with(
        &self,
        force: bool,
        now: DateTime<Utc>,
        fetch: impl Fn(FeedId) -> Result<Vec<u8>, &'static str> + Sync,
    ) -> Result<PricePollReport> {
        self.refresh_pricing(force, now, |p, etag| {
            assert_eq!(etag, None);
            fetch(p).map(|data| Fetched::Body { data, etag: None })
        })
    }
}

fn prices(p: FeedId) -> Result<Vec<u8>, &'static str> {
    Ok(match p {
        FeedId::Anthropic => shard(
            "anthropic",
            "claude-test",
            json!({
                "text":{
                    "input":{"price":1,"cache":{"read":0.1,"write":{"5m":1.25,"1h":2}},
                        "overrides":[{"when":{"context":{"gt":100000}},"price":2,"cache":{"read":0.2,"write":{"5m":2.5,"1h":4}}}]},
                    "output":{"price":5,"overrides":[{"when":{"context":{"gt":100000}},"price":10}]}
                },
                "web_search":{"price":11},
                "multipliers":[{"when":{"batch":{"equals":true}},"factor":{"text":0.5}}]
            }),
        ),
        FeedId::OpenAi => shard(
            "openai",
            "gpt-test",
            json!({
                "text":{
                    "input":{"price":2,"cache":{"read":0.1,"write":{"30m":2.5,"12h":5}},
                        "overrides":[{"when":{"context":{"gt":272000}},"price":4,"cache":{"read":0.2,"write":{"30m":5,"12h":10}}}]},
                    "output":{"price":10,"overrides":[{"when":{"context":{"gt":272000}},"price":15}]}
                }
            }),
        ),
        FeedId::OpenRouter => shard(
            "openrouter",
            "vendor/test",
            json!({"text":{"input":{"price":2,"cache":{"read":0.3}},"output":{"price":7}}}),
        ),
        FeedId::Google => shard(
            "google",
            "gemini-test",
            json!({
                "text":{
                    "input":{"price":3,"cache":{"read":0.15,"storage":4.5},
                        "overrides":[{"when":{"date":{"gte":"2027-01-12"},"not":{"batch":{"equals":true}}},"price":6,"cache":{"read":0.3}}]},
                    "output":{"price":15}
                }
            }),
        ),
    })
}

fn model(engine: &Engine, id: &str) -> PricingModel {
    let mut matches = engine
        .pricing()
        .unwrap()
        .into_iter()
        .flat_map(|f| f.models)
        .filter(|m| m.patterns.iter().any(|pattern| pattern == id));
    let found = matches.next().unwrap_or_else(|| panic!("missing {id}"));
    assert!(matches.next().is_none(), "duplicate {id}");
    found
}

#[test]
fn cache_durations_tiers_and_date_rules_are_distinct() {
    let temp = tempfile::tempdir().unwrap();
    let e = other_engine(temp.path(), "");
    assert!(
        e.poll_pricing_with(false, now(), prices)
            .unwrap()
            .errors
            .is_empty()
    );
    let claude = model(&e, "claude-test");
    assert_eq!(claude.source, PriceSource::ModelsDev);
    assert_eq!(claude.web_search_per_1k, 11.0);
    assert_eq!(claude.long_context_above, Some(100000));
    assert_eq!(claude.rates.cache_write_short, Some(1.25));
    assert_eq!(claude.rates.cache_write_long, Some(2.0));
    let gpt = model(&e, "gpt-test");
    assert_eq!(gpt.long_context_above, Some(272000));
    assert_eq!(gpt.rates.cache_write_short, Some(2.5));
    assert_eq!(gpt.rates.cache_write_long, Some(5.0));
    let long = gpt.long_context.unwrap().rates;
    assert_eq!(long.cache_write_short, Some(5.0));
    assert_eq!(long.cache_write_long, Some(10.0));
    let gemini = model(&e, "gemini-test");
    assert_eq!(gemini.rates.cache_read, Some(0.15));
    assert_eq!(gemini.rates.cache_write_short, None);
    assert!(gemini.long_context.is_none());
    let boundary = "2027-01-12T00:00:00Z".parse().unwrap();
    e.poll_pricing_with(false, boundary, prices).unwrap();
    assert_eq!(model(&e, "gemini-test").rates.cache_read, Some(0.3));
}

#[test]
fn hourly_refresh_backoff_and_restart_keep_good_prices_per_provider() {
    let temp = tempfile::tempdir().unwrap();
    let e = other_engine(temp.path(), "");
    let calls = AtomicUsize::new(0);
    let counted = |p| {
        calls.fetch_add(1, Ordering::Relaxed);
        prices(p)
    };
    e.poll_pricing_with(false, now(), counted).unwrap();
    drop(e);
    let e = other_engine(temp.path(), "");
    let later = now() + TimeDelta::hours(1);
    e.poll_pricing_with(false, later - TimeDelta::seconds(1), counted)
        .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 4);
    let report = e
        .poll_pricing_with(false, later, |p| match p {
            FeedId::Anthropic => Ok(b"not JSON: private details".to_vec()),
            FeedId::OpenAi => Err("unavailable"),
            FeedId::Google | FeedId::OpenRouter => prices(p),
        })
        .unwrap();
    assert_eq!(report.errors.len(), 2);
    assert_eq!(model(&e, "gpt-test").last_seen, Some(now()));
    assert_eq!(model(&e, "gemini-test").last_seen, Some(later));
    let tables = e.pricing().unwrap();
    let feed = tables
        .iter()
        .find(|t| t.provider == Provider::Claude)
        .unwrap()
        .feed
        .as_ref()
        .unwrap();
    assert_eq!(feed.last_success, Some(now()));
    assert_eq!(feed.last_attempt, Some(later));
    assert_eq!(feed.error.as_deref(), Some("invalid-catalog"));
    assert!(
        !serde_json::to_string(&tables)
            .unwrap()
            .contains("private details")
    );
    e.poll_pricing_with(false, later + TimeDelta::minutes(14), counted)
        .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 4);
    e.poll_pricing_with(false, later + TimeDelta::minutes(15), counted)
        .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 6);
    assert!(
        e.pricing()
            .unwrap()
            .iter()
            .all(|t| t.feed.as_ref().unwrap().error.is_none())
    );
    e.poll_pricing_with(true, later + TimeDelta::minutes(16), counted)
        .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 10);
}

#[test]
fn invalid_or_missing_rows_never_erase_accepted_prices() {
    let temp = tempfile::tempdir().unwrap();
    let e = other_engine(temp.path(), "");
    e.poll_pricing_with(true, now(), prices).unwrap();
    let later = now() + TimeDelta::days(1);
    let report = e
        .poll_pricing_with(false, later, |p| {
            Ok(match p {
                FeedId::Anthropic => shard(
                    "anthropic",
                    "claude-test",
                    json!({
                        "text":{"input":{"price":8},"output":{"price":40}}
                    }),
                ),
                FeedId::OpenAi => prices(FeedId::Anthropic)?,
                FeedId::OpenRouter => prices(p)?,
                FeedId::Google => shard(
                    "google",
                    "gemini-new",
                    json!({
                        "text":{"input":{"price":2},"output":{"price":10}}
                    }),
                ),
            })
        })
        .unwrap();
    assert_eq!(
        report.errors,
        vec![
            (Provider::Claude, "no-valid-prices"),
            (Provider::Codex, "wrong-provider")
        ]
    );
    for id in ["claude-test", "gpt-test", "gemini-test"] {
        assert_eq!(model(&e, id).last_seen, Some(now()));
    }
    let google = e
        .pricing()
        .unwrap()
        .into_iter()
        .find(|t| t.provider == Provider::Antigravity)
        .unwrap();
    let feed = google.feed.unwrap();
    assert_eq!(feed.retained_models, ["gemini-test"]);
    assert_eq!(feed.last_success, Some(later));
    let entry = model(&e, "gemini-new");
    assert_eq!(entry.last_seen, Some(later));
    assert!(entry.rates.cache_read.is_none());
    let cost = e
        .current_prices()
        .unwrap()
        .cost(
            Provider::Antigravity,
            "gemini-new",
            &TokenCounts {
                cache_read: 1_000_000,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(cost.cache_read, 2.0);
    assert!(cost.estimated);
}

#[test]
fn manual_overrides_win_without_contaminating_the_downloaded_catalog() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("rates.toml");
    std::fs::write(
        &path,
        r#"[meta]
provider = "codex"
[[model]]
match = ["gpt-test"]
input = 0.25
cache_read = 0.01
output = 1.25
"#,
    )
    .unwrap();
    let cfg = format!("[pricing]\nauto_refresh=false\nfile={path:?}");
    let e = other_engine(temp.path(), &cfg);
    e.poll_pricing_with(false, now(), prices).unwrap();
    assert!(
        e.pricing()
            .unwrap()
            .iter()
            .filter_map(|t| t.feed.as_ref())
            .all(|f| f.last_attempt.is_none() && !f.auto_refresh)
    );
    e.poll_pricing_with(true, now(), prices).unwrap();
    let custom = model(&e, "gpt-test");
    assert_eq!(custom.source, PriceSource::Override);
    assert_eq!(custom.rates.input, 0.25);
    let book = e.current_prices().unwrap();
    let (_, hosted) = book
        .lookup(Provider::Antigravity, "gpt-test-xhigh")
        .unwrap();
    assert_eq!(hosted.rates, custom.rates);
    drop(e);
    let unmodified = other_engine(temp.path(), "");
    assert_eq!(model(&unmodified, "gpt-test").rates.input, 2.0);
}

#[test]
fn another_engine_picks_up_new_rates_for_scans_pulls_and_efficiency() {
    let temp = tempfile::tempdir().unwrap();
    let mut writer = other_engine(temp.path(), "");
    let updater = other_engine(temp.path(), "");
    let logs = temp.path().join(".claude/projects/test/s.jsonl");
    let line = |id| {
        json!({
            "type":"assistant","sessionId":"s","timestamp":"2026-12-01T00:00:00Z",
            "requestId":id,"message":{"id":id,"model":"claude-test","usage":{
                "input_tokens":50_000,"cache_read_input_tokens":50_000,"output_tokens":10_000
            }}
        })
        .to_string()
    };
    append(&logs, &[line("m1")]);
    writer.scan(false).unwrap();
    assert_eq!(usage_by(&writer, &[]).total.unpriced_requests, 1);
    let cursor = writer.export(&Default::default(), 100).unwrap().upto;
    let report = updater.poll_pricing_with(false, now(), prices).unwrap();
    assert_eq!(report.repriced, 1);
    assert!(writer.export(&cursor, 100).unwrap().events.is_empty());
    let first = usage_by(&writer, &[]).total;
    assert_eq!(first.unpriced_requests, 0);
    assert!((first.cost.total() - 0.105).abs() < 1e-10);
    let savings = writer
        .efficiency(&Default::default())
        .unwrap()
        .total
        .cache_savings_usd;
    assert!((savings - 0.045).abs() < 1e-10);
    append(&logs, &[line("m2")]);
    writer.scan(false).unwrap();
    let mut batch = remote_batch("peer", "s2", "/w", None);
    batch.events[0].model = "claude-test".into();
    batch.events[0].tokens = TokenCounts {
        input: 50_001,
        cache_read: 50_000,
        cache_write_short: 1000,
        cache_write_long: 2000,
        output: 10_000,
        web_search_requests: 1,
        ..Default::default()
    };
    writer.ingest(&batch).unwrap();
    writer.ingest(&batch).unwrap();
    let total = usage_by(&writer, &[]).total;
    assert_eq!(total.requests, 3);
    assert_eq!(total.unpriced_requests, 0);
    assert_eq!(total.estimated_requests, 0);
    assert!(
        (total.cost.total() - (2.0 * 0.105 + 0.100002 + 0.01 + 0.0025 + 0.008 + 0.1 + 0.011)).abs()
            < 1e-10
    );
    let again = updater
        .poll_pricing_with(true, now() + TimeDelta::hours(1), prices)
        .unwrap();
    assert_eq!(
        again.repriced, 0,
        "timestamps alone don't require repricing"
    );
    assert_eq!(writer.reprice().unwrap(), 3);
    assert_eq!(usage_by(&writer, &[]).total, total);
}

#[test]
fn network_io_releases_the_writer_and_a_late_refresh_cannot_overwrite_a_new_one() {
    let temp = tempfile::tempdir().unwrap();
    let mut writer = other_engine(temp.path(), "");
    let updating = other_engine(temp.path(), "");
    let (ready, started) = std::sync::mpsc::channel();
    let (resume, waiting) = std::sync::mpsc::channel();
    let first = std::thread::spawn(move || {
        let waiting = std::sync::Mutex::new(waiting);
        updating
            .poll_pricing_with(false, now(), |p| {
                if p == FeedId::Anthropic {
                    ready.send(()).unwrap();
                    waiting
                        .lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                }
                prices(p)
            })
            .unwrap()
    });
    started
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    // Another process can ingest events, but must not duplicate the download.
    let mut batch = remote_batch("peer", "s", "/w", None);
    batch.events[0].model = "claude-test".into();
    writer.ingest(&batch).unwrap();
    let attempts = AtomicUsize::new(0);
    writer
        .poll_pricing_with(false, now() + TimeDelta::seconds(1), |p| {
            attempts.fetch_add(1, Ordering::Relaxed);
            prices(p)
        })
        .unwrap();
    assert_eq!(attempts.load(Ordering::Relaxed), 0);
    assert!(
        writer
            .poll_pricing_with(true, now() + TimeDelta::seconds(2), prices)
            .unwrap_err()
            .to_string()
            .contains("already in progress")
    );
    let later = now() + TimeDelta::minutes(2);
    assert_eq!(
        writer
            .poll_pricing_with(false, later, prices)
            .unwrap()
            .repriced,
        1
    );
    resume.send(()).unwrap();
    assert_eq!(first.join().unwrap().repriced, 0);
    assert_eq!(model(&writer, "claude-test").last_seen, Some(later));
    assert_eq!(usage_by(&writer, &[]).total.cost.input, 2.0);
}

#[test]
fn failed_reprice_rolls_back_catalog_fingerprint_and_costs() {
    let temp = tempfile::tempdir().unwrap();
    let mut e = other_engine(temp.path(), "");
    let mut batch = remote_batch("peer", "s", "/w", None);
    batch.events[0].model = "claude-test".into();
    e.ingest(&batch).unwrap();
    let before = e.pricing().unwrap();
    let fp = e.store.meta_get(crate::PRICING_FP_KEY).unwrap();
    e.store
        .conn()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_reprice BEFORE UPDATE OF cost_input ON usage_events
        BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
        )
        .unwrap();
    assert!(e.poll_pricing_with(true, now(), prices).is_err());
    assert_eq!(e.pricing().unwrap(), before);
    assert_eq!(e.store.meta_get(crate::PRICING_FP_KEY).unwrap(), fp);
    assert_eq!(usage_by(&e, &[]).total.unpriced_requests, 1);
    e.store
        .conn()
        .execute_batch("DROP TRIGGER fail_reprice")
        .unwrap();
    assert_eq!(
        e.poll_pricing_with(false, now() + TimeDelta::seconds(1), prices)
            .unwrap()
            .repriced,
        1
    );
    assert_eq!(usage_by(&e, &[]).total.unpriced_requests, 0);
}

#[test]
fn partial_tiers_and_bad_data_cannot_displace_complete_prices() {
    let temp = tempfile::tempdir().unwrap();
    let e = other_engine(temp.path(), "");
    e.poll_pricing_with(false, now(), prices).unwrap();
    let later = now() + TimeDelta::days(1);
    let result = e
        .poll_pricing_with(false, later, |p| {
            let mut response: Value = serde_json::from_slice(&prices(p)?).unwrap();
            match p {
                FeedId::Anthropic => {
                    // Missing long-context cache hit and write prices.
                    response["models"]["claude-test"]["cost"]["text"]["input"]["overrides"][0]
                        .as_object_mut()
                        .unwrap()
                        .remove("cache");
                }
                FeedId::OpenAi => {
                    let models = response["models"].as_object_mut().unwrap();
                    let example = models.remove("gpt-test").unwrap();
                    for (id, field, value) in [
                        ("gpt-test", "/cost/text/output/overrides", json!([])),
                        (
                            "gpt-mismatch",
                            "/cost/text/output/overrides/0/when/context/gt",
                            json!(12000),
                        ),
                        ("gpt-*", "/cost/text/input/price", json!(1)),
                        ("gpt-1", "/cost/text/input/price", json!(-1)),
                        ("gpt-2", "/cost/text/input/cache/read", json!(1000001)),
                        (
                            "gpt-3",
                            "/cost/text/input/overrides/0/when",
                            json!({"currency":"EUR"}),
                        ),
                        ("gpt-4", "/type", json!("embedding")),
                    ] {
                        let mut row = example.clone();
                        row["id"] = json!(id);
                        *row.pointer_mut(field).unwrap() = value;
                        models.insert(id.into(), row);
                    }
                }
                FeedId::OpenRouter => {}
                FeedId::Google => {
                    response["models"]["gemini-test"]["cost"]["text"]["input"]["unit"] =
                        json!("character");
                }
            }
            Ok(serde_json::to_vec(&response).unwrap())
        })
        .unwrap();
    assert_eq!(result.errors.len(), 3);
    for id in ["claude-test", "gpt-test", "gemini-test"] {
        assert_eq!(model(&e, id).last_seen, Some(now()));
    }
    assert!(
        e.current_prices()
            .unwrap()
            .lookup(Provider::Codex, "gpt-unknown")
            .is_none()
    );
}

#[test]
fn damaged_cache_recovers_by_provider_and_rejects_wildcards() {
    let temp = tempfile::tempdir().unwrap();
    let e = other_engine(temp.path(), "");
    e.poll_pricing_with(true, now(), prices).unwrap();
    let key = "pricing:models.dev:v2";
    let mut raw: Value = serde_json::from_str(&e.store.meta_get(key).unwrap().unwrap()).unwrap();
    raw["claude"]["prices"] = json!("damaged");
    raw["codex"]["prices"]["*"] = raw["codex"]["prices"]["gpt-test"].clone();
    raw["codex"]["prices"]["gpt-test"]["rates"]["input"] = json!(-1);
    e.store.meta_set(key, &raw.to_string()).unwrap();
    drop(e);

    let e = other_engine(temp.path(), "");
    let book = e.current_prices().unwrap();
    assert!(book.lookup(Provider::Claude, "claude-test").is_none());
    assert!(book.lookup(Provider::Codex, "gpt-test").is_none());
    assert!(book.lookup(Provider::Codex, "unrelated").is_none());
    assert_eq!(model(&e, "gemini-test").last_seen, Some(now()));
    let later = now() + TimeDelta::minutes(1);
    e.poll_pricing_with(false, later, prices).unwrap();
    assert_eq!(model(&e, "gpt-test").last_seen, Some(later));
    assert_eq!(model(&e, "claude-test").last_seen, Some(later));
    assert_eq!(model(&e, "gemini-test").last_seen, Some(now()));
}

#[test]
fn changing_a_bundled_price_does_not_change_its_alias_or_sync_revision() {
    let temp = tempfile::tempdir().unwrap();
    let mut e = other_engine(temp.path(), "");
    let id = "claude-fable-5";
    let alias = "claude-mythos-5";
    let original = model(&e, alias).rates;
    let mut batch = remote_batch("peer", "s", "/w", None);
    batch.events[0].model = id.into();
    batch.events[0].tokens = TokenCounts {
        cache_read: 1_000_000,
        ..Default::default()
    };
    e.ingest(&batch).unwrap();
    let revision = || {
        e.store
            .conn()
            .query_row("SELECT rev FROM usage_events", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
    };
    let before = revision();
    let fetch = |provider| {
        if provider != FeedId::Anthropic {
            return prices(provider);
        }
        Ok(shard(
            "anthropic",
            id,
            json!({"text":{
            "input":{"price":2,"cache":{"read":0.2,"write":{"5m":2.5,"1h":4}}},
            "output":{"price":10}
        }, "web_search":{"price":10}}),
        ))
    };
    let report = e.poll_pricing_with(false, now(), fetch).unwrap();
    assert!(report.errors.is_empty());
    assert_eq!(report.repriced, 1);
    assert_eq!(usage_by(&e, &[]).total.cost.cache_read, 0.2);
    assert_eq!(model(&e, id).source, PriceSource::ModelsDev);
    assert_eq!(model(&e, alias).rates, original);
    assert_eq!(model(&e, alias).source, PriceSource::Bundled);
    assert_eq!(revision(), before);
    let later = now() + TimeDelta::days(1);
    let mut broken: Value = serde_json::from_slice(&fetch(FeedId::Anthropic).unwrap()).unwrap();
    broken["models"][id]["cost"]["text"]["input"]["cache"]
        .as_object_mut()
        .unwrap()
        .remove("read");
    let report = e
        .poll_pricing_with(false, later, |p| {
            if p == FeedId::Anthropic {
                Ok(serde_json::to_vec(&broken).unwrap())
            } else {
                prices(p)
            }
        })
        .unwrap();
    assert_eq!(report.errors, vec![(Provider::Claude, "no-valid-prices")]);
    assert_eq!(report.repriced, 0);
    assert_eq!(usage_by(&e, &[]).total.cost.cache_read, 0.2);
    assert_eq!(revision(), before);
}

#[test]
fn a_running_writer_cannot_mix_overrides_after_another_client_reprices() {
    let temp = tempfile::tempdir().unwrap();
    let mut writer = other_engine(temp.path(), "");
    let mut batch = remote_batch("peer", "s", "/w", None);
    batch.events[0].model = "claude-test".into();
    batch.events[0].tokens = TokenCounts {
        cache_read: 1_000_000,
        ..Default::default()
    };
    writer.ingest(&batch).unwrap();
    assert_eq!(usage_by(&writer, &[]).total.unpriced_requests, 1);

    let path = temp.path().join("override.toml");
    std::fs::write(
        &path,
        r#"[meta]
provider = "claude"
[[model]]
match = ["claude-test"]
input = 2.0
cache_read = 0.6
output = 7.0
"#,
    )
    .unwrap();
    let reader = other_engine(temp.path(), &format!("[pricing]\nfile={path:?}"));
    assert_eq!(usage_by(&reader, &[]).total.cost.cache_read, 0.6);
    batch.events[0].key.push_str("-more");
    writer.ingest(&batch).unwrap();
    let total = usage_by(&reader, &[]).total;
    assert_eq!(total.cost.cache_read, 1.2);
    assert_eq!(total.unpriced_requests, 0);
    assert_eq!(model(&writer, "claude-test").source, PriceSource::Override);
    assert!(
        (writer
            .efficiency(&Default::default())
            .unwrap()
            .total
            .cache_savings_usd
            - 2.8)
            .abs()
            < 1e-10
    );

    // Even when the original background updater obtains new network prices,
    // both connections must use the override which priced the existing rows.
    let offline = writer
        .poll_pricing_with(true, now(), |_| Err("unavailable"))
        .unwrap();
    assert_eq!(offline.errors.len(), 4);
    assert_eq!(offline.repriced, 0);
    assert_eq!(usage_by(&reader, &[]).total.cost.cache_read, 1.2);
    writer
        .poll_pricing_with(true, now() + TimeDelta::seconds(5), prices)
        .unwrap();
    assert_eq!(usage_by(&reader, &[]).total.cost.cache_read, 1.2);
    assert_eq!(model(&reader, "claude-test").rates.cache_read, Some(0.6));
    let reopened = other_engine(temp.path(), "");
    // Both requests exceed the downloaded 100k tier, including cache hits.
    assert_eq!(usage_by(&reopened, &[]).total.cost.cache_read, 0.4);
    assert_eq!(model(&writer, "claude-test").source, PriceSource::ModelsDev);
}

#[test]
fn flat_writes_never_replace_timed_prices_or_imply_a_long_write_rate() {
    let temp = tempfile::tempdir().unwrap();
    let e = other_engine(temp.path(), "");
    let old = model(&e, "claude-opus-5-5").rates;
    let report = e
        .poll_pricing_with(true, now(), |p| {
            let (name, id) = match p {
                FeedId::Anthropic => ("anthropic", "claude-opus-5-5"),
                FeedId::OpenAi => ("openai", "gpt-flat"),
                FeedId::Google | FeedId::OpenRouter => return prices(p),
            };
            Ok(shard(
                name,
                id,
                json!({"text":{
            "input":{"price":1,"cache":{"read":0.1,"write":1.25}},
            "output":{"price":5}
        }, "web_search":{"price":10}}),
            ))
        })
        .unwrap();
    assert_eq!(report.errors, vec![(Provider::Claude, "no-valid-prices")]);
    assert_eq!(model(&e, "claude-opus-5-5").rates, old);
    let rates = model(&e, "gpt-flat").rates;
    assert_eq!(rates.cache_write_short, Some(1.25));
    assert_eq!(rates.cache_write_long, None);
    let cost = e
        .current_prices()
        .unwrap()
        .cost(
            Provider::Codex,
            "gpt-flat",
            &TokenCounts {
                cache_write_long: 1_000_000,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(cost.estimated);
    assert_eq!(cost.cache_write, 1.0);
}

#[test]
fn latest_applicable_date_wins_independently_of_array_order() {
    let temp = tempfile::tempdir().unwrap();
    let e = other_engine(temp.path(), "");
    e.poll_pricing_with(true, now(), |p| {
        if p != FeedId::Google {
            return prices(p);
        }
        Ok(shard(
            "google",
            "gemini-dates",
            json!({"text":{
                "input":{"price":1,"overrides":[
                    {"when":{"date":{"gte":"2026-12-12"}},"price":4},
                    {"when":{"date":{"gte":"2027-01-12"}},"price":5},
                    {"when":{"date":{"gte":"2026-01-12"}},"price":2}
                ]},
                "output":{"price":20}
            }}),
        ))
    })
    .unwrap();
    assert_eq!(model(&e, "gemini-dates").rates.input, 4.0);
}

#[test]
fn retired_codex_models_stay_priced_offline_and_after_catalog_refresh() {
    let temp = tempfile::tempdir().unwrap();
    let engine = other_engine(temp.path(), "");
    for online in [false, true] {
        if online {
            engine.poll_pricing_with(true, now(), prices).unwrap();
        }
        for id in [
            "gpt-5",
            "gpt-5-codex",
            "gpt-5.1-codex",
            "gpt-5.1-codex-max",
            "gpt-5.2-codex",
        ] {
            let row = model(&engine, id);
            assert_eq!(row.source, PriceSource::Bundled);
            let expected = if id == "gpt-5.2-codex" {
                (1.75, Some(0.175), 14.0)
            } else {
                (1.25, Some(0.125), 10.0)
            };
            assert_eq!(
                (row.rates.input, row.rates.cache_read, row.rates.output),
                expected
            );
        }
        let glm = model(&engine, "z-ai/glm-5.3");
        assert_eq!(glm.rates.cache_read, Some(0.0689));
    }
}

#[test]
fn router_prices_are_exact_isolated_and_retained_independently() {
    let temp = tempfile::tempdir().unwrap();
    let e = other_engine(temp.path(), "");
    let report = e
        .poll_pricing_with(true, now(), |id| {
            if id != FeedId::OpenRouter {
                return prices(id);
            }
            let mut shard: Value = serde_json::from_slice(&prices(id)?).unwrap();
            for key in [
                "gpt-test",
                "vendor/*",
                "../x",
                "vendor/",
                "/test",
                "a/b/c",
                "bad id/test",
            ] {
                let mut row = shard["models"]["vendor/test"].clone();
                row["id"] = json!(key);
                shard["models"][key] = row;
            }
            Ok(serde_json::to_vec(&shard).unwrap())
        })
        .unwrap();
    assert!(report.errors.is_empty());
    let tables = e.pricing().unwrap();
    let router = tables
        .iter()
        .find(|t| t.feed.as_ref().unwrap().url.ends_with("/openrouter.json"))
        .unwrap();
    assert_eq!(router.provider, Provider::Codex);
    let downloaded: Vec<_> = router
        .models
        .iter()
        .filter(|m| m.source == PriceSource::ModelsDev)
        .flat_map(|m| m.patterns.iter().map(String::as_str))
        .collect();
    assert_eq!(downloaded, ["vendor/test"]);
    assert_eq!(model(&e, "gpt-test").rates.cache_read, Some(0.1));
    let book = e.current_prices().unwrap();
    let cost = book
        .cost(
            Provider::Codex,
            "vendor/test",
            &TokenCounts {
                cache_read: 1_000_000,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(cost.cache_read, 0.3);
    assert!(!cost.estimated);
    for id in [
        "vendor/test-high",
        "vendor/test-20261217",
        "vendor/other",
        "test",
    ] {
        assert!(book.lookup(Provider::Codex, id).is_none());
    }

    let later = now() + TimeDelta::days(1);
    let report = e
        .poll_pricing_with(false, later, |id| {
            if id == FeedId::OpenRouter {
                prices(FeedId::OpenAi)
            } else {
                prices(id)
            }
        })
        .unwrap();
    assert_eq!(report.errors, vec![(Provider::Codex, "wrong-provider")]);
    drop(e);
    let reopened = other_engine(temp.path(), "");
    assert_eq!(model(&reopened, "vendor/test").last_seen, Some(now()));
    assert_eq!(model(&reopened, "gpt-test").last_seen, Some(later));
    reopened
        .poll_pricing_with(false, later + TimeDelta::minutes(15), |id| {
            assert_eq!(id, FeedId::OpenRouter);
            prices(id)
        })
        .unwrap();
    assert_eq!(
        model(&reopened, "vendor/test").last_seen,
        Some(later + TimeDelta::minutes(15))
    );
}

#[test]
fn upgrade_keeps_the_three_old_feeds_and_only_fetches_the_new_one() {
    let temp = tempfile::tempdir().unwrap();
    let e = other_engine(temp.path(), "");
    e.poll_pricing_with(true, now(), prices).unwrap();
    let key = "pricing:models.dev:v2";
    let mut raw: Value = serde_json::from_str(&e.store.meta_get(key).unwrap().unwrap()).unwrap();
    raw.as_object_mut().unwrap().remove("openrouter").unwrap();
    e.store.meta_set(key, &raw.to_string()).unwrap();
    let base = "pricing:base:v1";
    let mut files: Value = serde_json::from_str(&e.store.meta_get(base).unwrap().unwrap()).unwrap();
    let files = files.as_array_mut().unwrap();
    files.pop();
    // On older versions the fourth slot could hold a local override.
    files.push(json!({"meta":{"provider":"codex"}, "model":[
        {"match":["gpt-test"], "input":3.0, "output":12.0, "cache_read":0.2}
    ]}));
    e.store
        .meta_set(base, &serde_json::to_string(files).unwrap())
        .unwrap();
    assert_eq!(model(&e, "gpt-test").source, PriceSource::Override);
    drop(e);

    let e = other_engine(temp.path(), "");
    let later = now() + TimeDelta::minutes(1);
    e.poll_pricing_with(false, later, |id| {
        if id != FeedId::OpenRouter {
            return Err("unexpected-refresh");
        }
        prices(id)
    })
    .unwrap();
    for id in ["gpt-test", "claude-test", "gemini-test"] {
        assert_eq!(model(&e, id).last_seen, Some(now()));
    }
    assert!(
        e.pricing()
            .unwrap()
            .iter()
            .all(|t| t.feed.as_ref().unwrap().error.is_none())
    );
    assert_eq!(model(&e, "vendor/test").last_seen, Some(later));
}

/// Answers like models.dev: 304 when the ETag matches, else the catalog.
/// Counts full downloads.
struct Server {
    etag: &'static str,
    downloads: AtomicUsize,
}

impl Server {
    fn new(etag: &'static str) -> Self {
        Server {
            etag,
            downloads: AtomicUsize::new(0),
        }
    }

    fn get(&self, p: FeedId, etag: Option<&str>) -> Result<Fetched, &'static str> {
        if etag == Some(self.etag) {
            return Ok(Fetched::Unchanged);
        }
        self.downloads.fetch_add(1, Ordering::Relaxed);
        Ok(Fetched::Body {
            data: prices(p)?,
            etag: Some(self.etag.into()),
        })
    }

    /// Poll once and return the number of downloads it took.
    fn poll(&self, e: &Engine, force: bool, now: DateTime<Utc>) -> usize {
        let before = self.downloads.load(Ordering::Relaxed);
        let report = e
            .refresh_pricing(force, now, |p, etag| self.get(p, etag))
            .unwrap();
        assert!(report.errors.is_empty());
        self.downloads.load(Ordering::Relaxed) - before
    }
}

fn feed(e: &Engine, provider: Provider) -> tracti_model::PricingFeed {
    let mut tables = e.pricing().unwrap().into_iter();
    tables
        .find(|t| t.provider == provider)
        .unwrap()
        .feed
        .unwrap()
}

#[test]
fn unchanged_catalogs_are_confirmed_without_a_download() {
    let temp = tempfile::tempdir().unwrap();
    let e = other_engine(temp.path(), "");
    let old = Server::new("\"a\"");
    assert_eq!(old.poll(&e, false, now()), 4);
    let before = e.pricing().unwrap();

    let later = now() + TimeDelta::hours(1);
    assert_eq!(old.poll(&e, false, later), 0);
    let status = feed(&e, Provider::Claude);
    assert_eq!(status.last_attempt, Some(later));
    assert_eq!(status.last_success, Some(later));
    assert!(status.retained_models.is_empty());
    assert_eq!(model(&e, "claude-test").last_seen, Some(later));
    let rates = |tables: &[tracti_model::PricingTable]| {
        let models = tables.iter().flat_map(|t| &t.models);
        models
            .map(|m| (m.patterns.clone(), m.rates))
            .collect::<Vec<_>>()
    };
    assert_eq!(rates(&e.pricing().unwrap()), rates(&before));

    // A new ETag, or an explicit refresh, downloads.
    let new = Server::new("\"b\"");
    assert_eq!(new.poll(&e, false, later + TimeDelta::hours(1)), 4);
    assert_eq!(new.poll(&e, false, later + TimeDelta::hours(2)), 0);
    assert_eq!(new.poll(&e, true, later + TimeDelta::hours(2)), 4);
}

#[test]
fn a_new_model_is_priced_at_the_next_hourly_check() {
    let temp = tempfile::tempdir().unwrap();
    let mut e = other_engine(temp.path(), "");
    Server::new("\"a\"").poll(&e, false, now());
    let mut batch = remote_batch("peer", "s", "/w", None);
    batch.events[0].model = "claude-new".into();
    e.ingest(&batch).unwrap();
    assert_eq!(usage_by(&e, &[]).total.unpriced_requests, 1);

    let later = now() + TimeDelta::hours(1);
    let report = e
        .refresh_pricing(false, later, |p, etag| {
            assert_eq!(etag, Some("\"a\""));
            if p != FeedId::Anthropic {
                return Ok(Fetched::Unchanged);
            }
            let mut shard: Value = serde_json::from_slice(&prices(p)?).unwrap();
            let mut row = shard["models"]["claude-test"].clone();
            row["id"] = json!("claude-new");
            shard["models"]["claude-new"] = row;
            Ok(Fetched::Body {
                data: serde_json::to_vec(&shard).unwrap(),
                etag: Some("\"b\"".into()),
            })
        })
        .unwrap();
    assert_eq!(report.repriced, 1);
    assert_eq!(usage_by(&e, &[]).total.unpriced_requests, 0);
}

#[test]
fn an_unchanged_catalog_is_downloaded_again_when_its_dated_rates_can_change() {
    let temp = tempfile::tempdir().unwrap();
    let e = other_engine(temp.path(), "");
    let server = Server::new("\"a\"");
    let midnight: DateTime<Utc> = "2027-01-12T00:00:00Z".parse().unwrap();
    server.poll(&e, false, midnight - TimeDelta::hours(3));
    assert_eq!(server.poll(&e, false, midnight - TimeDelta::hours(1)), 0);
    assert_eq!(model(&e, "gemini-test").rates.input, 3.0);
    assert_eq!(server.poll(&e, false, midnight), 4);
    assert_eq!(model(&e, "gemini-test").rates.input, 6.0);
}

#[test]
fn an_unchanged_catalog_clears_an_error_but_keeps_retained_quotes_marked() {
    let temp = tempfile::tempdir().unwrap();
    let e = other_engine(temp.path(), "");
    let server = Server::new("\"a\"");
    server.poll(&e, false, now());
    // The next version of the Google catalog drops gemini-test.
    let second = now() + TimeDelta::hours(1);
    e.refresh_pricing(false, second, |p, etag| {
        if p != FeedId::Google {
            return server.get(p, etag);
        }
        Ok(Fetched::Body {
            data: shard(
                "google",
                "gemini-new",
                json!({"text":{"input":{"price":2},"output":{"price":10}}}),
            ),
            etag: Some("\"a\"".into()),
        })
    })
    .unwrap();
    let third = second + TimeDelta::hours(1);
    e.refresh_pricing(false, third, |_, _| Err("unavailable"))
        .unwrap();
    assert!(feed(&e, Provider::Antigravity).error.is_some());

    let fourth = third + TimeDelta::minutes(15);
    assert_eq!(server.poll(&e, false, fourth), 0);
    let google = feed(&e, Provider::Antigravity);
    assert_eq!(google.error, None);
    assert_eq!(google.last_success, Some(fourth));
    assert_eq!(google.retained_models, ["gemini-test"]);
    assert_eq!(model(&e, "gemini-test").last_seen, Some(now()));
    assert_eq!(model(&e, "gemini-new").last_seen, Some(fourth));
}

#[test]
fn damaged_quotes_and_new_baselines_are_downloaded_again() {
    let temp = tempfile::tempdir().unwrap();
    let e = other_engine(temp.path(), "");
    let server = Server::new("\"a\"");
    server.poll(&e, false, now());
    let key = "pricing:models.dev:v2";
    let mut raw: Value = serde_json::from_str(&e.store.meta_get(key).unwrap().unwrap()).unwrap();
    let mut bad = raw["claude"]["prices"]["claude-test"].clone();
    bad["rates"]["input"] = json!(-1);
    raw["claude"]["prices"]["claude-bad"] = bad;
    e.store.meta_set(key, &raw.to_string()).unwrap();
    let second = now() + TimeDelta::hours(1);
    assert_eq!(server.poll(&e, false, second), 1);

    let path = temp.path().join("rates.toml");
    std::fs::write(&path, "[meta]\nprovider = \"codex\"\n").unwrap();
    let cfg = format!("[pricing]\nfile={path:?}");
    let third = second + TimeDelta::hours(1);
    // Another client changes the baseline while the request is in flight.
    let opened = std::sync::Once::new();
    e.refresh_pricing(false, third, |_, etag| {
        assert!(etag.is_some());
        opened.call_once(|| drop(other_engine(temp.path(), &cfg)));
        Ok(Fetched::Unchanged)
    })
    .unwrap();
    assert_eq!(feed(&e, Provider::Claude).last_attempt, Some(second));
    assert_eq!(server.poll(&e, false, third + TimeDelta::seconds(1)), 4);
}
