//! Antigravity reports two independent plan windows of each length.
//! Percentage limits apply to each pool. A combined dollar limit uses
//! elapsed time because there is no common reset.

use super::*;

const AGY: Provider = Provider::Antigravity;

impl Engine {
    pub(super) fn evaluate_pools(
        &self,
        a: &Allocation,
        reference: Option<&str>,
        minutes: u64,
        ctx: &mut Ctx,
    ) -> ApiResult<Vec<AllocationStatus>> {
        let now = ctx.now;
        let len = Duration::minutes(minutes as i64);
        let rolling = AllocationStatus {
            allocation: a.clone(),
            pool: None,
            window_start: Some(now - len),
            window_end: Some(now),
            basis: WindowBasis::Rolling,
            account: None,
            used_usd: 0.,
            used_percent: None,
            percent_source: None,
            fraction: None,
            state: AllocState::Unknown,
            note: None,
        };
        let limit = match a.limit {
            Limit::Usd(limit) => {
                let (used_usd, unpriced) = self.cost_since(vec![a.node.clone()], now - len, now)?;
                let (fraction, state) = compare(used_usd, limit);
                let mut note = format!(
                    "Gemini and Claude/GPT reset separately. Combined cost uses a rolling {} window",
                    human_len(minutes)
                );
                if unpriced > 0 {
                    note.push_str(&format!(". {unpriced} unpriced request(s) excluded"));
                }
                return Ok(vec![AllocationStatus {
                    used_usd,
                    fraction,
                    state,
                    note: Some(note),
                    ..rolling
                }]);
            }
            Limit::Percent(limit) => limit,
        };

        let provider_limit = matches!(a.node, NodeId::Provider(AGY));
        let mut out = Vec::new();
        for m in ctx.readings(self)? {
            if m.provider != AGY || m.window_minutes != minutes {
                continue;
            }
            let Some(pool) = QuotaPool::for_meter(AGY, &m.scope) else {
                continue;
            };
            let Some(id) = m.account_id.as_deref() else {
                continue;
            };
            if !provider_limit && Some(id) != reference {
                continue;
            }
            let mut s = self.pool_status(&rolling, m, id, pool, now)?;
            if let Some(used) = s.used_percent {
                (s.fraction, s.state) = compare(used, limit);
            }
            out.push(s);
        }
        // One pool being below its limit says nothing about a second pool
        // with usage but no reading. Look back one window for such usage.
        if provider_limit || out.len() < QuotaPool::for_provider(AGY).len() {
            self.include_unmetered(&rolling, reference, now, &mut out)?;
        }
        if out.is_empty() {
            out.push(AllocationStatus {
                note: Some(format!(
                    "no {} Gemini or Claude/GPT reading for this account",
                    a.window.label()
                )),
                ..rolling
            });
        }
        // Compact views have room for a single result per limit. Keep
        // every pool in the API and show the most urgent result first.
        out.sort_by(|a, b| {
            b.state.severity().cmp(&a.state.severity()).then_with(|| {
                b.used_percent
                    .unwrap_or(0.)
                    .total_cmp(&a.used_percent.unwrap_or(0.))
            })
        });
        Ok(out)
    }

    /// Provider and account allocations use the measured percentage.
    /// For a project or session, only its cost on this login and in this
    /// pool enters the estimate.
    fn pool_status(
        &self,
        rolling: &AllocationStatus,
        m: &MeterWindow,
        id: &str,
        pool: QuotaPool,
        now: DateTime<Utc>,
    ) -> ApiResult<AllocationStatus> {
        let a = &rolling.allocation;
        let minutes = m.window_minutes;
        let len = Duration::minutes(minutes as i64);
        let exact = matches!(a.node, NodeId::Provider(_) | NodeId::Account { .. });
        let account = NodeId::Account {
            provider: AGY,
            account_id: account_key(id),
        };
        let mut s = AllocationStatus {
            account: Some(account.clone()),
            pool: Some(pool),
            ..rolling.clone()
        };
        let idle = m.resets_at.is_none() && m.used_percent == 0.0;
        if let Some(end) = m.resets_at.filter(|&end| end > now && end - len <= now) {
            s.window_start = Some(end - len);
            s.window_end = Some(end);
            s.basis = WindowBasis::Meter;
        } else if idle {
            s.window_start = None;
            s.window_end = None;
            s.basis = WindowBasis::Meter;
        } else {
            s.note = Some(format!(
                "no current {} reading of {account}",
                a.window.label()
            ));
            return Ok(s);
        }

        let mut incomplete = false;
        if let Some(start) = s.window_start {
            let mut filter = vec![account];
            if !exact {
                filter.push(a.node.clone());
            }
            let rows = self
                .usage(&UsageQuery {
                    from: Some(start),
                    to: Some(through(now)),
                    filter,
                    group_by: vec![Dim::Model],
                    ..Default::default()
                })?
                .rows;
            for row in rows {
                match QuotaPool::for_model(AGY, &row.key[&Dim::Model]) {
                    None => incomplete = true,
                    Some(p) if p == pool => {
                        s.used_usd += row.cost.total();
                        incomplete |= row.unpriced_requests > 0;
                    }
                    _ => {}
                }
            }
        }
        if exact || idle {
            s.used_percent = Some(m.used_percent);
            s.percent_source = Some(PercentSource::Meter);
            if incomplete {
                s.note = Some("The meter includes usage with an unknown model or price. The dollar amount is partial".into());
            }
        } else if incomplete {
            s.note = Some(
                "Some requests have no model or price. Their share of this pool is unknown".into(),
            );
        } else if let Some(cal) = self.pool_calibration_at(AGY, id, pool, minutes, now) {
            s.used_percent = Some(s.used_usd * cal.percent_per_usd);
            s.percent_source = Some(PercentSource::Calibration);
        } else {
            s.note = Some(format!(
                "no {} calibration for this window yet",
                pool.label()
            ));
        }
        Ok(s)
    }

    /// A pool with usage and no reading cannot be evaluated. It still
    /// contributes to the aggregate state of the limit.
    fn include_unmetered(
        &self,
        rolling: &AllocationStatus,
        reference: Option<&str>,
        now: DateTime<Utc>,
        out: &mut Vec<AllocationStatus>,
    ) -> ApiResult<()> {
        let a = &rolling.allocation;
        let provider_limit = matches!(a.node, NodeId::Provider(AGY));
        let mut missing = std::collections::BTreeMap::new();
        for row in self.usage_rows(
            &a.node,
            &[Dim::Provider, Dim::Account, Dim::Model],
            rolling.window_start,
            now,
        )? {
            let key = &row.key[&Dim::Account];
            if row.key[&Dim::Provider] != AGY.as_str()
                || (!provider_limit && raw_account(key) != reference)
            {
                continue;
            }
            let Some(pool) = QuotaPool::for_model(AGY, &row.key[&Dim::Model]) else {
                continue;
            };
            let account = NodeId::Account {
                provider: AGY,
                account_id: key.clone(),
            };
            if !out
                .iter()
                .any(|s| s.pool == Some(pool) && s.account.as_ref() == Some(&account))
            {
                *missing.entry((account, pool)).or_insert(0.) += row.cost.total();
            }
        }
        for ((account, pool), used_usd) in missing {
            out.push(AllocationStatus {
                note: Some(format!(
                    "usage but no {} reading for {account}",
                    a.window.label()
                )),
                account: Some(account),
                pool: Some(pool),
                used_usd,
                ..rolling.clone()
            });
        }
        Ok(())
    }
}
