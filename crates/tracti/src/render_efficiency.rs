//! Rendering of efficiency stats.

use crate::fmt;
use crate::render::{Names, right, table, unpriced_models};
use anyhow::Result;
use tracti_model::{EfficiencyRow, EfficiencyTable, ModelShare, TractiApi};

/// Models named in the "top models" column; the rest are counted.
const TOP_MODELS: usize = 2;

/// `claude-opus-5-5-20261001` → `opus-5-5`.
fn short_model(m: &str) -> &str {
    let m = m.strip_prefix("claude-").unwrap_or(m);
    match m.rsplit_once('-') {
        Some((head, tail)) if tail.len() == 8 && tail.chars().all(|c| c.is_ascii_digit()) => head,
        _ => m,
    }
}

fn models(ms: &[ModelShare]) -> String {
    let mut parts: Vec<String> = ms
        .iter()
        .take(TOP_MODELS)
        .map(|m| {
            let pct = if m.share > 0.0 && m.share < 0.005 {
                "<1%".to_string()
            } else {
                format!("{:.0}%", m.share * 100.0)
            };
            format!("{} {pct}", short_model(&m.model))
        })
        .collect();
    if ms.len() > TOP_MODELS {
        parts.push(format!("+{}", ms.len() - TOP_MODELS));
    }
    parts.join(" · ")
}

/// Signed dollars (savings can be negative).
fn signed_usd(v: f64) -> String {
    if v < 0.0 && -v >= 0.005 {
        format!("-{}", fmt::usd(-v))
    } else {
        fmt::usd(v.max(0.0))
    }
}

fn ratio_pct(v: Option<f64>) -> String {
    match v {
        Some(r) if r < 0.1 => format!("{:.1}%", r * 100.0),
        _ => fmt::pct(v),
    }
}

fn cells(mut key: Vec<String>, r: &EfficiencyRow) -> Vec<String> {
    let cost = fmt::cost(&r.cost);
    key.extend([
        r.requests.to_string(),
        if r.unpriced_requests > 0 {
            format!("{cost}*")
        } else {
            cost
        },
        fmt::pct(r.cache_hit_ratio),
        signed_usd(r.cache_savings_usd),
        fmt::pct(r.subagent_cost_share),
        ratio_pct(r.output_ratio),
        models(&r.models),
    ]);
    key
}

pub fn efficiency(engine: &dyn TractiApi, t: &EfficiencyTable) -> Result<()> {
    let names = Names::load(engine)?;
    let dims = &t.query.group_by;
    let mut headers: Vec<String> = dims.iter().map(|d| d.to_string()).collect();
    let first_num = headers.len();
    headers.extend(
        [
            "requests",
            "api cost",
            "cache hit",
            "cache saved",
            "subagent",
            "out/in",
            "top models",
        ]
        .map(String::from),
    );
    let mut tab = table(&headers.iter().map(String::as_str).collect::<Vec<_>>());
    for r in &t.rows {
        let key = dims
            .iter()
            .map(|d| names.dim(*d, r.key.get(d).map_or("", String::as_str)))
            .collect();
        tab.add_row(cells(key, r));
    }
    if first_num == 0 {
        if t.rows.is_empty() {
            tab.add_row(cells(vec![], &t.total));
        }
    } else if t.rows.len() > 1 {
        let mut key = vec![String::new(); first_num];
        key[0] = "TOTAL".into();
        tab.add_row(cells(key, &t.total));
    }
    right(&mut tab, first_num);
    // The models column reads better left-aligned.
    if let Some(c) = tab.column_mut(first_num + 6) {
        c.set_cell_alignment(comfy_table::CellAlignment::Left);
    }
    println!("{tab}");
    if t.rows.is_empty() {
        println!("no usage in this range");
        return Ok(());
    }
    println!(
        "cache saved: API cost avoided by prompt caching (cached and cache-written tokens billed as uncached input instead); negative when cache writes outweigh reads"
    );
    println!(
        "subagent: share of cost spent by subagent and continuation sessions, counted with their root session's project"
    );
    if t.total.estimated_requests > 0 {
        println!(
            "~ {} request(s) include cache tokens with no published price, metered at the standard input rate (estimate)",
            t.total.estimated_requests
        );
    }
    if t.total.unpriced_requests > 0 {
        println!(
            "* {} request(s) use models with no known price{}; they are excluded from cost and savings (see `tracti pricing`)",
            t.total.unpriced_requests,
            unpriced_models(engine, t.query.from, t.query.to, &t.query.filter)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn share(model: &str, share: f64) -> ModelShare {
        ModelShare {
            model: model.into(),
            cost_usd: share,
            share,
        }
    }

    #[test]
    fn formats_models_and_signed_savings() {
        assert_eq!(short_model("claude-opus-5-5-20261001"), "opus-5-5");
        assert_eq!(short_model("gpt-6.2-sol"), "gpt-6.2-sol");
        assert_eq!(
            models(&[
                share("claude-opus-5-5", 0.62),
                share("claude-sonnet-5-5", 0.3),
                share("gpt-6.2-sol", 0.05),
                share("x", 0.03),
            ]),
            "opus-5-5 62% · sonnet-5-5 30% · +2"
        );
        assert_eq!(
            models(&[
                share("claude-opus-5-5", 0.999),
                share("claude-haiku-5-5", 0.001)
            ]),
            "opus-5-5 100% · haiku-5-5 <1%"
        );
        assert_eq!(models(&[]), "");
        assert_eq!(signed_usd(-1.0), "-$1.00");
        assert_eq!(signed_usd(-0.001), "$0");
        assert_eq!(signed_usd(3.42), "$3.42");
        assert_eq!(ratio_pct(Some(0.012)), "1.2%");
        assert_eq!(ratio_pct(Some(0.5)), "50%");
        assert_eq!(ratio_pct(None), "–");
    }
}
