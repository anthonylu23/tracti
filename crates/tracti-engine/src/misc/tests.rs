//! The calibration and misc estimate on synthetic meters.

use super::*;

const MIN: i64 = 60_000;
const T0: i64 = 1_800_000_000_000;

/// Deterministic pseudo-random numbers in [0, 1).
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// What happens in one step of a simulated window.
#[derive(Default, Clone, Copy)]
struct Step {
    /// Local API-equivalent cost.
    usd: f64,
    /// Claude Code plan points not seen locally (cloud, untracked machine).
    untracked: f64,
    /// Chat plan points (a separate surface for Claude; plain misc otherwise).
    chat: f64,
}

#[derive(Default)]
struct Sim {
    rows: Vec<ReadingRow>,
    costs: Vec<(i64, f64)>,
}

struct Truth {
    used: f64,
    misc: f64,
    cost: f64,
}

impl Sim {
    /// One window instance starting at `start` (ms): `steps` events every
    /// `every` minutes, each followed by a reading. The plan meter is
    /// `factor × cost + untracked + chat`, rounded down to `precision`;
    /// with `surfaces`, Claude Code and chat shares are also read (whole
    /// percents).
    #[allow(clippy::too_many_arguments)]
    fn window(
        &mut self,
        start: i64,
        window_min: u64,
        steps: usize,
        every: i64,
        factor: f64,
        precision: f64,
        surfaces: bool,
        mut step: impl FnMut(usize) -> Step,
    ) -> Truth {
        let resets = start + window_min as i64 * MIN;
        let (mut code, mut chat, mut cost) = (0.0, 0.0, 0.0);
        let floor = |v: f64, p: f64| ((v / p) + 1e-9).floor() * p;
        for k in 0..steps {
            let t = start + 1000 + k as i64 * every * MIN;
            let s = step(k);
            cost += s.usd;
            code += factor * s.usd + s.untracked;
            chat += s.chat;
            if s.usd > 0.0 {
                self.costs.push((t, s.usd));
            }
            // Codex/Claude reset times jitter by up to a few seconds.
            let jitter = (k % 3) as i64 * 1000;
            let mut read = |scope: &str, v: f64| {
                self.rows.push(ReadingRow {
                    scope: scope.into(),
                    observed_at: t + 10,
                    used_percent: v.min(100.0),
                    resets_at: Some(resets + jitter),
                    plan: Some("max".into()),
                })
            };
            read("", floor(code + chat, precision));
            if surfaces {
                read("surface:claude_code", floor(code, 1.0));
                read("surface:chat", floor(chat, 1.0));
            }
        }
        Truth {
            used: code + chat,
            misc: code + chat - factor * cost,
            cost,
        }
    }

    fn analyze(&mut self, provider: Provider, window_min: u64, now: i64) -> Analysis {
        self.costs.sort_by_key(|c| c.0);
        analyze(
            provider,
            "acct",
            window_min,
            &self.rows,
            Costs::new(&self.costs),
            now,
        )
    }
}

fn last_estimate(a: &Analysis, provider: Provider, window_min: u64, now: i64) -> MiscEstimate {
    a.estimate(
        provider,
        "acct",
        window_min,
        a.plan_wide.last().unwrap(),
        now,
    )
}

fn close(a: f64, b: f64, rel: f64) -> bool {
    (a - b).abs() <= rel * b.abs()
}

#[test]
fn pure_local_usage_leaves_no_misc() {
    let mut rng = Lcg(1);
    let mut sim = Sim::default();
    let f = 12.0;
    let mut truth = None;
    for w in 0..4 {
        let start = T0 + w * 6 * 60 * MIN;
        truth = Some(sim.window(start, 300, 60, 4, f, 1.0, false, |_| Step {
            usd: 0.02 + 0.2 * rng.next(),
            ..Default::default()
        }));
    }
    let truth = truth.unwrap();
    let now = T0 + 3 * 6 * 60 * MIN + 241 * MIN;
    let a = sim.analyze(Provider::Codex, 300, now);
    let c = a.calibration.clone().expect("enough evidence");
    assert_eq!(c.scope, "");
    assert_eq!(c.windows, 4);
    assert!(c.samples >= 20, "{c:?}");
    // The 25th percentile of noise-only ratios sits a little below the
    // factor; it stays close and its band covers it.
    assert!(close(c.percent_per_usd, f, 0.12), "{c:?}");
    assert!(c.low <= f && f <= c.high * 1.02, "{c:?}");
    let e = last_estimate(&a, Provider::Codex, 300, now);
    assert!((e.local_cost_usd - truth.cost).abs() < 1e-6);
    assert_eq!(e.used_percent, truth.used.floor());
    assert!(e.misc_percent.unwrap() <= 0.12 * truth.used, "{e:?}");
    assert_eq!(e.misc_low, Some(0.0));
    assert_ne!(e.confidence, Confidence::None);
}

#[test]
fn bursty_misc_is_recovered_within_the_band() {
    let mut rng = Lcg(7);
    let mut sim = Sim::default();
    let f = 2.5;
    let mut truth = None;
    for w in 0..3 {
        let start = T0 + w * 7 * DAY_MS;
        // 40 hours of local coding a week, plus chat-app sessions in a
        // third of those hours.
        truth = Some(sim.window(start, 10080, 40, 60, f, 1.0, false, |k| Step {
            usd: 0.2 + 0.8 * rng.next(),
            chat: if (k / 4) % 3 == 0 { 1.0 } else { 0.0 },
            ..Default::default()
        }));
    }
    let truth = truth.unwrap();
    assert!(truth.misc > 10.0);
    let now = T0 + 2 * 7 * DAY_MS + 41 * 60 * MIN;
    let a = sim.analyze(Provider::Codex, 10080, now);
    let c = a.calibration.clone().unwrap();
    let e = last_estimate(&a, Provider::Codex, 10080, now);
    assert!(close(c.percent_per_usd, f, 0.15), "{c:?}");
    let (m, lo, hi) = (
        e.misc_percent.unwrap(),
        e.misc_low.unwrap(),
        e.misc_high.unwrap(),
    );
    assert!(lo <= m && m <= hi);
    assert!(
        lo <= truth.misc && truth.misc <= hi + 1.0,
        "{e:?} {}",
        truth.misc
    );
    assert!(close(m, truth.misc, 0.3), "{m} vs {}", truth.misc);
}

#[test]
fn whole_percent_readings_make_five_point_stretches() {
    // A meter rising 0.37 points per reading, rounded down: stretches end
    // where it first shows +5, so each one is 5 points and the ratio is
    // close to the factor despite the coarse readings.
    let mut sim = Sim::default();
    sim.window(T0, 300, 100, 1, 3.7, 1.0, false, |_| Step {
        usd: 0.1,
        ..Default::default()
    });
    let rows: Vec<&ReadingRow> = sim.rows.iter().collect();
    assert_eq!(precision(&rows), 1.0);
    let insts = instances(rows.iter().copied(), 300 * MIN);
    assert_eq!(insts.len(), 1, "reset-time jitter is one window");
    let s = samples(&insts[0], &Costs::new(&sim.costs), min_step(1.0));
    assert_eq!(s.len(), 7);
    for x in &s {
        assert_eq!(x.pct, 5.0);
        assert!(close(x.pct / x.usd, 3.7, 0.25), "{x:?}");
    }
}

#[test]
fn stale_and_late_readings_are_ignored() {
    let row = |t: i64, used: f64, resets: i64| ReadingRow {
        scope: String::new(),
        observed_at: T0 + t * MIN,
        used_percent: used,
        resets_at: Some(T0 + resets * MIN),
        plan: None,
    };
    let rows = [
        row(10, 10.0, 300),
        row(11, 12.0, 300),
        row(12, 11.0, 300), // stale copy from another session
        row(13, 13.0, 300),
        row(301, 13.0, 300), // after the reset
        row(305, 1.0, 605),  // next window
    ];
    let insts = instances(rows.iter(), 300 * MIN);
    assert_eq!(insts.len(), 2);
    let used: Vec<f64> = insts[0].points.iter().map(|p| p.used).collect();
    assert_eq!(used, [10.0, 12.0, 12.0, 13.0]);
    assert_eq!(insts[0].start, T0);
    assert_eq!(insts[1].start, T0 + 305 * MIN);
}

#[test]
fn too_little_evidence_gives_no_calibration() {
    let mut sim = Sim::default();
    // 12 points of movement: two 5-point stretches only.
    let truth = sim.window(T0, 300, 12, 5, 10.0, 1.0, false, |_| Step {
        usd: 0.1,
        ..Default::default()
    });
    let now = T0 + 61 * MIN;
    let a = sim.analyze(Provider::Codex, 300, now);
    assert!(a.calibration.is_none());
    let e = last_estimate(&a, Provider::Codex, 300, now);
    assert_eq!(e.confidence, Confidence::None);
    assert_eq!(e.misc_percent, None);
    assert_eq!(e.explained_percent, None);
    assert_eq!(e.used_percent, truth.used.floor());
    assert!((e.local_cost_usd - truth.cost).abs() < 1e-9);
}

#[test]
fn claude_surfaces_fit_on_claude_code_and_split_misc() {
    let mut rng = Lcg(3);
    let mut sim = Sim::default();
    let f = 0.4;
    let mut truth = None;
    for w in 0..2 {
        let start = T0 + w * 7 * DAY_MS;
        // 0.1 % plan readings every 5 min; heavy chat in some hours.
        truth = Some(sim.window(start, 10080, 1500, 5, f, 0.1, true, |k| Step {
            usd: 0.05 + 0.2 * rng.next(),
            chat: if (k / 50) % 4 == 0 { 0.12 } else { 0.0 },
            untracked: if k % 10 == 0 { 0.02 } else { 0.0 },
        }));
    }
    let truth = truth.unwrap();
    let now = T0 + 7 * DAY_MS + 1500 * 5 * MIN + MIN;
    let a = sim.analyze(Provider::Claude, 10080, now);
    let c = a.calibration.clone().unwrap();
    assert_eq!(c.scope, CODE_SCOPE);
    // Claude Code share has a little untracked use: the median sits just
    // above the factor.
    assert!(close(c.percent_per_usd, f, 0.1), "{c:?}");
    let e = last_estimate(&a, Provider::Claude, 10080, now);
    assert_eq!(e.surfaces[0].surface, "claude_code");
    assert_eq!(e.surfaces[1].surface, "chat");
    let chat = e.surfaces[1].percent;
    assert_eq!(e.other_surfaces_percent, Some(chat));
    let m = e.misc_percent.unwrap();
    assert!(m >= chat, "chat is misc by definition");
    assert!(
        (m - truth.misc).abs() <= 3.0,
        "{m} vs {} ({e:?})",
        truth.misc
    );
    assert!(e.untracked_code_percent.unwrap() <= 5.0);
}

#[test]
fn surfaces_without_calibration_bound_misc_from_below() {
    let mut sim = Sim::default();
    sim.window(T0, 10080, 10, 60, 0.4, 0.1, true, |_| Step {
        usd: 0.1,
        chat: 1.0,
        ..Default::default()
    });
    let now = T0 + 11 * 60 * MIN;
    let a = sim.analyze(Provider::Claude, 10080, now);
    assert!(a.calibration.is_none());
    let e = last_estimate(&a, Provider::Claude, 10080, now);
    assert_eq!(e.misc_percent, None);
    assert_eq!(e.misc_low, Some(10.0));
    assert_eq!(e.confidence, Confidence::None);
}

#[test]
fn engine_answers_misc_and_calibration_from_the_store() {
    use chrono::TimeZone;
    use tracti_model::{Cost, MeterReading, TokenCounts, UsageEvent};
    use tracti_store::PricedEvent;

    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::open(crate::EngineOptions {
        db: Some(dir.path().join("tracti.db")),
        config: Some(dir.path().join("config.toml")),
        roots: Some(tracti_collect::Roots::under(dir.path())),
        machine: Some("box".into()),
    })
    .unwrap();

    let mut rng = Lcg(11);
    let mut sim = Sim::default();
    for w in 0..3 {
        sim.window(T0 + w * 6 * 60 * MIN, 300, 50, 5, 8.0, 1.0, false, |_| {
            Step {
                usd: 0.05 + 0.1 * rng.next(),
                ..Default::default()
            }
        });
    }
    let at = |v: i64| Utc.timestamp_millis_opt(v).unwrap();
    engine
        .store
        .tx(|tx| {
            for r in &sim.rows {
                tx.insert_meter(
                    &MeterReading {
                        provider: Provider::Codex,
                        account_id: Some("acct".into()),
                        window_minutes: 300,
                        scope: r.scope.clone(),
                        used_percent: r.used_percent,
                        resets_at: r.resets_at.map(at),
                        observed_at: at(r.observed_at),
                        plan: r.plan.clone(),
                        source: "codex_log".into(),
                    },
                    "box",
                )?;
            }
            let events: Vec<PricedEvent> = sim
                .costs
                .iter()
                .enumerate()
                .map(|(i, (t, usd))| PricedEvent {
                    event: UsageEvent {
                        key: format!("codex:{i}"),
                        provider: Provider::Codex,
                        session_id: "s".into(),
                        account_id: Some("acct".into()),
                        ts: at(*t),
                        model: "gpt".into(),
                        tokens: TokenCounts::default(),
                    },
                    cost: Some(Cost {
                        output: *usd,
                        ..Default::default()
                    }),
                })
                .collect();
            tx.upsert_events(&events, "box")?;
            Ok(())
        })
        .unwrap();

    let now = at(T0 + 2 * 6 * 60 * MIN + 251 * MIN);
    let c = engine
        .calibration_at(Provider::Codex, "acct", 300, now)
        .unwrap();
    assert!(close(c.percent_per_usd, 8.0, 0.15), "{c:?}");
    assert!(
        engine
            .calibration_at(Provider::Codex, "acct", 10080, now)
            .is_none()
    );

    let q = MiscQuery {
        past_windows: 1,
        ..Default::default()
    };
    let m = engine.misc_at(&q, now).unwrap();
    assert_eq!(m.len(), 2);
    assert!(m[0].resets_at > m[1].resets_at, "newest first");
    assert!(m.iter().all(|e| e.calibration.is_some()));
    let other = MiscQuery {
        provider: Some(Provider::Claude),
        ..Default::default()
    };
    assert!(engine.misc_at(&other, now).unwrap().is_empty());
}
