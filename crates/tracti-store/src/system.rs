//! Machines' resource samples (`system_latest`, `system_points`): the
//! newest full sample per machine and 24 hours of compact history points.
//! A local cache: this machine's own samples plus those that arrived with
//! pulls. Not part of the synchronized tables (a peer's current sample
//! travels in its export instead), so never passed on.

use crate::{Store, Tx, from_ms, ms};
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use rusqlite::params;
use std::collections::BTreeMap;
use tracti_model::{MachineSystem, SYSTEM_HISTORY_HOURS, SystemPoint, SystemSample};

impl Tx<'_> {
    /// Store `machine`'s sample: it becomes the latest unless a newer one
    /// is stored, adds a history point, and points past the retention are
    /// dropped. Storing the same sample twice changes nothing.
    pub fn put_system_sample(&self, machine: &str, s: &SystemSample) -> Result<()> {
        let at = ms(s.at);
        let c = self.conn();
        c.execute(
            "INSERT INTO system_latest (machine, at_ms, sample) VALUES (?1, ?2, ?3)
             ON CONFLICT(machine) DO UPDATE SET at_ms = excluded.at_ms, sample = excluded.sample
             WHERE excluded.at_ms >= system_latest.at_ms",
            params![machine, at, serde_json::to_string(s)?],
        )?;
        let p = s.point();
        c.execute(
            "INSERT OR REPLACE INTO system_points
               (machine, at_ms, cpu_pct, mem_pct, gpu_pct, cpu_temp, gpu_temp)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                machine,
                at,
                p.cpu_pct,
                p.mem_pct,
                p.gpu_pct,
                p.cpu_temp_c,
                p.gpu_temp_c
            ],
        )?;
        let cutoff = ms(Utc::now() - Duration::hours(SYSTEM_HISTORY_HOURS));
        c.execute(
            "DELETE FROM system_points WHERE at_ms < ?1",
            params![cutoff],
        )?;
        Ok(())
    }
}

impl Store {
    /// The latest sample of every machine that reported one (or of
    /// `machine` only), with its points since `history_from`, by machine.
    pub fn system(
        &self,
        machine: Option<&str>,
        history_from: Option<DateTime<Utc>>,
    ) -> Result<Vec<MachineSystem>> {
        let mut out: BTreeMap<String, MachineSystem> = BTreeMap::new();
        let mut stmt = self.conn.prepare(
            "SELECT machine, sample FROM system_latest
             WHERE ?1 IS NULL OR machine = ?1 ORDER BY machine",
        )?;
        let rows = stmt.query_map(params![machine], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (m, json) = row?;
            // A sample this build cannot read (a newer shape) is skipped.
            let latest = serde_json::from_str::<SystemSample>(&json).ok();
            out.insert(
                m.clone(),
                MachineSystem {
                    machine: m,
                    latest,
                    history: Vec::new(),
                },
            );
        }
        if let Some(from) = history_from {
            let mut stmt = self.conn.prepare(
                "SELECT machine, at_ms, cpu_pct, mem_pct, gpu_pct, cpu_temp, gpu_temp
                 FROM system_points
                 WHERE at_ms >= ?1 AND (?2 IS NULL OR machine = ?2)
                 ORDER BY machine, at_ms",
            )?;
            let rows = stmt.query_map(params![ms(from), machine], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    SystemPoint {
                        at: from_ms(r.get(1)?),
                        cpu_pct: r.get(2)?,
                        mem_pct: r.get(3)?,
                        gpu_pct: r.get(4)?,
                        cpu_temp_c: r.get(5)?,
                        gpu_temp_c: r.get(6)?,
                    },
                ))
            })?;
            for row in rows {
                let (m, p) = row?;
                out.entry(m.clone())
                    .or_insert_with(|| MachineSystem {
                        machine: m,
                        latest: None,
                        history: Vec::new(),
                    })
                    .history
                    .push(p);
            }
        }
        Ok(out.into_values().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracti_model::{CpuStats, MemStats};

    fn sample(at: DateTime<Utc>, cpu: f32) -> SystemSample {
        SystemSample {
            at,
            cpu: CpuStats {
                usage_pct: Some(cpu),
                ..Default::default()
            },
            memory: MemStats {
                used: 1,
                total: 2,
                ..Default::default()
            },
            disk: None,
            gpus: Vec::new(),
            uptime_secs: Some(5),
        }
    }

    #[test]
    fn latest_history_and_retention() {
        let mut s = Store::open_in_memory().unwrap();
        let now = Utc::now();
        let old = now - Duration::hours(SYSTEM_HISTORY_HOURS + 1);
        let put =
            |s: &mut Store, m: &str, x: &SystemSample| s.tx(|t| t.put_system_sample(m, x)).unwrap();
        put(&mut s, "a", &sample(old, 1.0));
        put(&mut s, "a", &sample(now - Duration::minutes(2), 20.0));
        put(&mut s, "a", &sample(now, 30.0));
        // The same sample again (a repeated pull) adds nothing.
        put(&mut s, "a", &sample(now, 30.0));
        // An older sample arriving late does not replace the latest.
        put(&mut s, "a", &sample(now - Duration::minutes(1), 25.0));
        put(&mut s, "b", &sample(now, 50.0));

        let all = s.system(None, Some(now - Duration::hours(48))).unwrap();
        assert_eq!(all.len(), 2);
        let a = &all[0];
        assert_eq!(a.machine, "a");
        assert_eq!(a.latest.as_ref().unwrap().cpu.usage_pct, Some(30.0));
        // The point past retention was pruned; the rest in time order.
        let cpu: Vec<_> = a.history.iter().map(|p| p.cpu_pct.unwrap()).collect();
        assert_eq!(cpu, [20.0, 25.0, 30.0]);
        assert_eq!(a.history[0].mem_pct, Some(50.0));

        let only_b = s.system(Some("b"), None).unwrap();
        assert_eq!(only_b.len(), 1);
        assert!(only_b[0].history.is_empty());
        assert!(s.system(Some("zzz"), None).unwrap().is_empty());
    }
}
