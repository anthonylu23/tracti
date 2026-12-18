//! Prepare a reviewable offline snapshot with the same reader as the app.
//! Usage: cargo run -p tracti-engine --example pricing_snapshot -- OUTPUT_DIR

use anyhow::{Context, Result, ensure};
use std::path::PathBuf;
use tracti_engine::pricing::{ModelPrice, PriceFile};
use tracti_engine::{Engine, EngineOptions, PriceBook};
use tracti_model::TractiApi;

fn main() -> Result<()> {
    let out = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .context("pass an output directory")?,
    );
    let dir = tempfile::tempdir()?;
    let engine = Engine::open(EngineOptions {
        db: Some(dir.path().join("snapshot.db")),
        config: Some(dir.path().join("empty.toml")),
        machine: Some("snapshot".into()),
        ..Default::default()
    })?;
    let report = engine.poll_pricing(true)?;
    ensure!(
        report.errors.is_empty(),
        "failed to refresh {:?}",
        report.errors
    );
    let base = PriceBook::builtin();
    std::fs::create_dir_all(&out)?;
    for table in engine.pricing()? {
        let feed = table.feed.context("expected a catalog table")?;
        let mut meta = base
            .files()
            .iter()
            .find(|f| f.meta.source.as_deref() == Some(&feed.url))
            .context("missing provider")?
            .meta
            .clone();
        meta.as_of = Some(
            feed.last_success
                .context("no successful refresh")?
                .date_naive()
                .to_string(),
        );
        meta.source = Some(feed.url);
        let mut models: Vec<ModelPrice> = Vec::new();
        for row in table.models {
            // Keep the offline list restricted to models with published hit
            // prices. Online refreshes can also serve incomplete models.
            if row.rates.cache_read.is_none()
                || row
                    .long_context
                    .as_ref()
                    .is_some_and(|t| t.rates.cache_read.is_none())
            {
                continue;
            }
            let search =
                (row.web_search_per_1k != meta.web_search_per_1k).then_some(row.web_search_per_1k);
            if let Some(m) = models.iter_mut().find(|m| {
                m.rates == row.rates
                    && m.long_context == row.long_context
                    && m.web_search_per_1k == search
            }) {
                m.patterns.extend(row.patterns);
            } else {
                models.push(ModelPrice {
                    patterns: row.patterns,
                    rates: row.rates,
                    long_context: row.long_context,
                    web_search_per_1k: search,
                });
            }
        }
        for m in &mut models {
            m.patterns.sort();
        }
        models.sort_by(|a, b| a.patterns.cmp(&b.patterns));
        let file = match meta
            .source
            .as_deref()
            .and_then(|url| url.rsplit('/').next())
        {
            Some("anthropic.json") => "anthropic.toml",
            Some("openai.json") => "openai.toml",
            Some("google.json") => "google.toml",
            Some("openrouter.json") => "openrouter.toml",
            _ => anyhow::bail!("unrecognized pricing feed"),
        };
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../pricing");
        let existing = std::fs::read_to_string(root.join(file))?;
        let (header, _) = existing
            .split_once("[meta]")
            .context("missing table header")?;
        let text = toml::to_string(&PriceFile { meta, models })?;
        std::fs::write(out.join(file), format!("{header}{text}"))?;
    }
    Ok(())
}
