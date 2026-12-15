//! Machine-to-machine sync on the engine: [`Engine::export`] builds the
//! next batch of this machine's own rows; [`Engine::ingest`] stores a batch
//! pulled from a peer.

use crate::Engine;
use anyhow::{Result, ensure};
use chrono::Utc;
use tracti_model::{DetectedAccount, Provider, SYNC_PROTOCOL, SyncAccount, SyncBatch, SyncCursor};

/// `tracti` version, reported to peers and by `status`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub use tracti_model::DEFAULT_PAGE;

impl Engine {
    /// This machine, as it describes itself to pullers.
    pub fn machine_info(&self) -> tracti_model::MachineInfo {
        tracti_model::MachineInfo {
            name: self.machine.clone(),
            hostname: self.hostname.clone(),
            os: std::env::consts::OS.to_string(),
            version: VERSION.to_string(),
        }
    }

    /// The answer to a probe: who this machine is, with no rows.
    pub fn hello_batch(&self) -> SyncBatch {
        SyncBatch {
            protocol: SYNC_PROTOCOL,
            machine: self.machine_info(),
            db_id: self.db_id.clone(),
            ..Default::default()
        }
    }

    /// The next batch of this machine's own rows changed after `cursor` (at
    /// most `limit` per table), plus every allocation edit it knows of. `batch.upto` is the cursor for the next
    /// call; `batch.more` says whether it would return more rows.
    pub fn export(&self, cursor: &SyncCursor, limit: usize) -> Result<SyncBatch> {
        let limit = limit.max(1);
        let store = &self.store;
        let me = self.machine.as_str();
        let events = store.export_events(me, cursor.events, limit)?;
        let mut sessions = store.export_sessions(me, cursor.sessions, limit)?;
        // Older rows can predate opt-out. Preserve their cursor positions.
        if !self.config.privacy.session_titles {
            for (_, (session, _)) in &mut sessions {
                session.title = None;
            }
        }
        let meters = store.export_meters(me, cursor.meters, limit)?;
        let mappings = store.export_mappings(me, cursor.mappings, limit)?;
        let allocations = store.export_allocations(cursor.allocations, limit)?;
        let plans = store.export_plans(me, cursor.plans, limit)?;
        let launches = store.export_launches(me, cursor.launches, limit)?;
        let more = [
            events.len(),
            sessions.len(),
            meters.len(),
            mappings.len(),
            allocations.len(),
            launches.len(),
            plans.len(),
        ]
        .iter()
        .any(|&n| n >= limit);
        let upto = SyncCursor {
            events: events.last().map_or(cursor.events, |r| r.0),
            sessions: sessions.last().map_or(cursor.sessions, |r| r.0),
            meters: meters.last().map_or(cursor.meters, |r| r.0),
            mappings: mappings.last().map_or(cursor.mappings, |r| r.0),
            allocations: allocations.last().map_or(cursor.allocations, |r| r.0),
            plans: plans.last().map_or(cursor.plans, |r| r.0),
            launches: launches.last().map_or(cursor.launches, |r| r.0),
        };
        let (events, event_sources) = events.into_iter().map(|r| r.1).unzip();
        let (sessions, session_sources) = sessions.into_iter().map(|r| r.1).unzip();
        Ok(SyncBatch {
            protocol: SYNC_PROTOCOL,
            machine: self.machine_info(),
            db_id: self.db_id.clone(),
            reset: false,
            accounts: store.export_accounts(me)?,
            mappings: mappings.into_iter().map(|r| r.1).collect(),
            events,
            event_sources,
            sessions,
            session_sources,
            meters: meters.into_iter().map(|r| r.1).collect(),
            allocations: allocations.into_iter().map(|r| r.1).collect(),
            plans: plans.into_iter().map(|r| r.1).collect(),
            launches: launches.into_iter().map(|r| r.1).collect(),
            system: None,
            upto,
            more,
        })
    }

    /// Store a resource sample of this machine (see
    /// [`tracti_collect::system::Sampler`]).
    pub fn record_system(&mut self, sample: &tracti_model::SystemSample) -> Result<()> {
        let me = self.machine.clone();
        self.store.tx(|tx| tx.put_system_sample(&me, sample))
    }

    /// Store a batch pulled from a peer, under the machine it names.
    /// Idempotent. Returns the rows it carried.
    ///
    /// Events are priced with this engine's price book. Directory mappings
    /// are stored as reported, with this engine's `[[rules]]` applied on
    /// top. A batch naming this machine is refused: its own rows come from
    /// its own logs.
    pub fn ingest(&mut self, batch: &SyncBatch) -> Result<usize> {
        ensure!(
            batch.protocol == SYNC_PROTOCOL,
            "the peer speaks sync protocol {}, this machine {SYNC_PROTOCOL}: install the same tracti version on both",
            batch.protocol
        );
        let machine = batch.machine.name.as_str();
        ensure!(!machine.is_empty(), "the peer sent an empty machine name");
        ensure!(
            machine != self.machine,
            "the peer calls itself `{machine}`, which is this machine's name: give one of them another [machine] name"
        );
        ensure!(
            batch.event_sources.is_empty() || batch.event_sources.len() == batch.events.len(),
            "event account sources do not match the events in this batch"
        );
        ensure!(
            batch.session_sources.is_empty() || batch.session_sources.len() == batch.sessions.len(),
            "session account sources do not match the sessions in this batch"
        );
        let now = Utc::now();
        let labels: Vec<Option<String>> = batch
            .accounts
            .iter()
            .map(|a| self.account_label(a.provider, &a.account_id))
            .collect();
        let strip_titles = !self.config.privacy.session_titles;
        let resolver = &self.resolver;
        let info = &batch.machine;
        self.store.tx_shared(|tx| {
            let pricing = self.current_prices()?;
            tx.touch_machine(machine, &info.hostname, now)?;
            tx.set_machine_info(machine, &info.os, &info.version, Some(now))?;
            // Not counted in the rows returned: a resource sample comes
            // with every pull and is not new usage.
            if let Some(s) = &batch.system {
                tx.put_system_sample(machine, s)?;
            }
            for (a, label) in batch.accounts.iter().zip(&labels) {
                store_account(tx, a, label.as_deref(), machine, now)?;
            }
            for p in &batch.plans {
                tx.insert_plan(&p.account, machine, p.observed_at)?;
            }
            tx.merge_events(
                &batch.events,
                machine,
                Some(&batch.event_sources),
                |p, model, t| pricing.cost(p, model, t),
            )?;
            for (i, s) in batch.sessions.iter().enumerate() {
                let source = batch.session_sources.get(i).copied().unwrap_or_default();
                if strip_titles && s.title.is_some() {
                    let mut s = s.clone();
                    s.title = None;
                    tx.merge_session(&s, machine, source)?;
                } else {
                    tx.merge_session(s, machine, source)?;
                }
            }
            for m in &batch.meters {
                tx.insert_meter(m, machine)?;
            }
            for m in &batch.mappings {
                let effective = crate::effective_mapping(
                    resolver,
                    machine,
                    &m.cwd,
                    m.project.as_ref(),
                    m.method,
                );
                tx.set_mapping(
                    machine,
                    &m.cwd,
                    (m.project.as_ref(), m.method),
                    (effective.0.as_ref(), effective.1),
                )?;
            }
            if !batch.mappings.is_empty() {
                tx.prune_projects()?;
            }
            for a in &batch.allocations {
                tx.merge_allocation(a)?;
            }
            for l in &batch.launches {
                tx.insert_launch(l, machine)?;
            }
            Ok(())
        })?;
        self.fill_accounts(machine)?;
        if !batch.sessions.is_empty() {
            self.store.tx(|tx| tx.update_session_roots())?;
        }
        Ok(batch.rows())
    }

    /// Usage with no recorded owner belongs to the machine's only login for
    /// that tool, if it has exactly one.
    pub(crate) fn fill_accounts(&mut self, machine: &str) -> Result<()> {
        for provider in Provider::ALL {
            if let Some(acct) = self.store.sole_account(provider, machine)? {
                self.store.tx(|tx| {
                    tx.fill_missing_account(provider, machine, &acct)
                        .map(|_| ())
                })?;
            }
        }
        Ok(())
    }
}

fn store_account(
    tx: &tracti_store::Tx<'_>,
    a: &SyncAccount,
    label: Option<&str>,
    machine: &str,
    now: chrono::DateTime<Utc>,
) -> Result<()> {
    if a.detected {
        let d = DetectedAccount {
            provider: a.provider,
            account_id: a.account_id.clone(),
            plan: a.plan.clone(),
            tier: a.tier.clone(),
            source: a
                .source
                .clone()
                .unwrap_or_else(|| format!("pulled from {machine}")),
        };
        tx.upsert_account(&d, machine, label, now)
    } else {
        tx.link_account_machine(a.provider, &a.account_id, machine)
    }
}
