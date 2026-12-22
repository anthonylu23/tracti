//! Settings (⌘,): grouped rows, each a label and its control, as macOS
//! lays them out. Appearance, start range, launch at login, the refresh
//! timer, the machines this one pulls from, and where the data comes from.
//! Changes save to `desktop.toml` at once; machines are kept in tracti's
//! `config.toml`.

use super::Ctx;
use super::widgets::{button, chip, segmented, switch};
use crate::settings::{Appearance, RANGES, REFRESH_CHOICES, range_title};
use crate::state::State;
use crate::theme::{self, Paint};
use rune::{El, col, el, row, text, text_input};
use tracti_model::ProbeState;
use tracti_view::fmt;

const W: f32 = 620.0;

pub fn view(s: &State, c: Ctx) -> El {
    let p = c.p;
    let set = &s.settings;

    let appearance = {
        let at = Appearance::ALL.iter().position(|a| *a == set.appearance);
        let labels: Vec<&str> = Appearance::ALL.iter().map(|a| a.title()).collect();
        segmented(p, "set-appearance", &labels, at, 72.0, |s, i| {
            s.set_appearance(Appearance::ALL[i])
        })
    };
    let start = {
        let at = RANGES.iter().position(|r| *r == set.range());
        let labels: Vec<&str> = RANGES.iter().map(|r| range_title(*r)).collect();
        segmented(p, "set-range", &labels, at, 72.0, |s, i| {
            s.set_start_range(RANGES[i])
        })
    };
    let mut general = vec![
        setting(p, "Appearance", appearance),
        setting(p, "Open on", start),
    ];
    match s.login_item {
        Some(st) if st.is_supported() && st != rune::LoginItemStatus::NotFound => {
            general.push(setting(
                p,
                "Launch at login",
                switch(p, "set-login", "Launch at login", st.is_enabled(), |s| {
                    s.toggle_login_item()
                }),
            ));
        }
        Some(rune::LoginItemStatus::NotFound) => general.push(setting(
            p,
            "Launch at login",
            value(p, "Install tracti.app first (scripts/bundle-mac.sh)"),
        )),
        _ => {}
    }

    let refresh = {
        let at = REFRESH_CHOICES
            .iter()
            .position(|(secs, _)| *secs == set.refresh_secs);
        let labels: Vec<&str> = REFRESH_CHOICES.iter().map(|(_, l)| *l).collect();
        segmented(p, "set-refresh", &labels, at, 64.0, |s, i| {
            s.set_refresh_secs(REFRESH_CHOICES[i].0)
        })
    };
    let last = match s.last_sync {
        Some(t) if t.elapsed().as_secs() < 60 => "Just now".to_string(),
        Some(t) => format!(
            "{} ago",
            fmt::span(chrono::Duration::seconds(t.elapsed().as_secs() as i64))
        ),
        None if s.syncing() => "Syncing…".to_string(),
        None => "Not yet".to_string(),
    };
    let sync = vec![
        setting(p, "Refresh automatically", refresh),
        setting(p, "Last synced", value(p, last)),
    ];

    let mut groups = col().key("settings").w(W.min(c.width)).gap(26.0);
    groups = groups
        .child(group(p, "General", general))
        .child(group(p, "Sync", sync))
        .child(group(p, "Updates", update_rows(s, p)))
        .child(group(p, "Machines", machine_rows(s, p)))
        .child(group(p, "Jobs", jobs_rows(s, p)));
    groups.child(group(p, "Data", data_rows(s, p)))
}

fn update_rows(s: &State, p: Paint) -> Vec<El> {
    let updates = &s.updates;
    let check = if let Some(label) = updates.action() {
        button(p, "install-update", label, |s| {
            s.updates.manual(s.settings.include_cli())
        })
    } else if updates.checks.is_some() && !updates.busy() {
        button(p, "check-updates", "Check for Updates", |s| {
            s.updates.request()
        })
    } else {
        el()
    };
    let auto = if updates.supported() || s.settings.auto_update {
        switch(
            p,
            "set-auto-update",
            "Auto-update",
            s.settings.auto_update,
            State::toggle_auto_update,
        )
    } else {
        value(p, "Off")
    };
    let mut rows = vec![
        two_line(
            p,
            &format!("Tracti {}", tracti_release::VERSION),
            &updates.status(),
            if updates.failure.is_some() {
                p.warn
            } else {
                p.muted
            },
            check,
        ),
        two_line(p, "Auto-update", updates.auto_detail(), p.muted, auto),
    ];
    if updates.supported() && updates.installed.is_none() {
        use tracti_model::UpdateChannel::{Development, Stable};
        let channels = [Stable, Development];
        rows.insert(
            1,
            two_line(
                p,
                "Update channel",
                if s.settings.channel == Development {
                    "Builds from main may predate Stable."
                } else {
                    "Published releases."
                },
                p.muted,
                segmented(
                    p,
                    "set-channel",
                    &["Stable", "Development"],
                    channels.iter().position(|c| *c == s.settings.channel),
                    102.0,
                    move |s, i| s.set_channel(channels[i]),
                ),
            ),
        );
    }
    if updates.supported() {
        let detail = match &updates.cli {
            Some(cli) => format!("v{} · {}", cli.version(), cli.path().display()),
            None if !s.settings.include_cli() => {
                "Check and update a supported local CLI alongside the app.".to_string()
            }
            None if updates.busy() => "Looking for a local CLI…".to_string(),
            None => "No supported CLI found in Cargo bin or ~/.local/bin.".to_string(),
        };
        rows.push(two_line(
            p,
            "Include CLI and TUI",
            &detail,
            p.muted,
            switch(
                p,
                "set-include-cli",
                "Include CLI and TUI",
                s.settings.include_cli(),
                State::toggle_include_cli,
            ),
        ));
    }
    if let Some(release) = &updates.available {
        let url = release.url();
        rows.push(setting(
            p,
            "Release notes",
            button(p, "release-notes", "View on GitHub ↗", |_| {}).on_press_tx(
                move |s: &mut State, tx| {
                    if tx.open_url(&url).is_err() {
                        s.error(format!("Open {url} in a browser"));
                    }
                },
            ),
        ));
    }
    rows
}

/// The machines this one pulls from, and finding more: on the tailnet, in
/// `~/.ssh/config`, or typed in. Each is checked over SSH before it is
/// offered.
fn machine_rows(s: &State, p: Paint) -> Vec<El> {
    let Some(st) = s.header.as_ref().map(|h| &h.status) else {
        return vec![setting(p, "Machines", value(p, "Loading…"))];
    };
    if s.is_remote() {
        return vec![setting(
            p,
            "Machines",
            value(p, format!("Managed on {}", st.machine)),
        )];
    }
    let f = &s.peers;
    let now = chrono::Utc::now();
    let mut rows = Vec::new();

    // Configured peers: those pulled (or tried), then any the last search
    // found configured but not yet tried.
    let mut configured: Vec<(String, String, String, rune::Color)> = Vec::new();
    for peer in &st.peers {
        let (state, color) = match (&peer.last_error, peer.last_pull) {
            (Some(_), _) => ("Unreachable".to_string(), p.warn),
            (None, Some(t)) => (
                format!("Pulled {} ago", fmt::ago_short(Some(t), now)),
                p.muted,
            ),
            (None, None) => ("Never pulled".to_string(), p.muted),
        };
        let name = peer.machine.clone().unwrap_or_else(|| peer.peer.clone());
        configured.push((peer.peer.clone(), name, state, color));
    }
    for c in f.candidates.iter().flatten().filter(|c| c.configured) {
        if !configured.iter().any(|(t, ..)| *t == c.target) {
            configured.push((
                c.target.clone(),
                c.label.clone(),
                "Not pulled yet".into(),
                p.muted,
            ));
        }
    }
    if configured.is_empty() {
        rows.push(setting(
            p,
            "No other machines yet",
            value(p, "Find them below, or type an address"),
        ));
    }
    for (i, (target, name, state, color)) in configured.into_iter().enumerate() {
        let busy = f.busy(&target);
        let detail = if name == target {
            state
        } else {
            format!("{target} · {state}")
        };
        let action = if busy {
            value(p, "Removing…")
        } else {
            let t = target.clone();
            chip(p, format!("peer-rm-{i}"), "Remove", false, move |s| {
                s.remove_peer(t.clone())
            })
        };
        rows.push(two_line(p, &name, &detail, color, action));
    }

    // Finding more.
    let find = if f.searching {
        value(p, "Looking and checking…")
    } else {
        button(
            p,
            "peers-find",
            if f.candidates.is_some() {
                "Look again"
            } else {
                "Find machines"
            },
            |s| s.find_peers(),
        )
    };
    let found_note = match &f.candidates {
        None => "On your tailnet and in ~/.ssh/config".to_string(),
        Some(c) => match c.iter().filter(|c| !c.configured).count() {
            0 => "Nothing new found".to_string(),
            1 => "1 machine found".to_string(),
            n => format!("{n} machines found"),
        },
    };
    rows.push(
        row()
            .h(44.0)
            .px(14.0)
            .gap(16.0)
            .items_center()
            .justify_between()
            .child(
                text(found_note)
                    .font(theme::BODY)
                    .color(p.text)
                    .truncate()
                    .min_w(0.0),
            )
            .child(find),
    );
    rows.push(setting(
        p,
        "Include shared, tagged and offline nodes",
        switch(
            p,
            "peers-all",
            "Include shared, tagged and offline nodes",
            f.all,
            |s| s.toggle_all_peers(),
        ),
    ));
    for (i, c) in f
        .candidates
        .iter()
        .flatten()
        .filter(|c| !c.configured)
        .enumerate()
    {
        let (detail, color) = match &c.probe {
            Some(pr) => {
                let state = tracti_view::peers::state(pr);
                let note = tracti_view::peers::note(c);
                let line = if note.is_empty() {
                    format!("{} · {state}", c.target)
                } else {
                    format!("{} · {state}: {note}", c.target)
                };
                let color = if pr.state == ProbeState::Ready {
                    p.muted
                } else {
                    p.warn
                };
                (line, color)
            }
            None => (c.target.clone(), p.muted),
        };
        let ready = c
            .probe
            .as_ref()
            .is_some_and(|p| p.state == ProbeState::Ready);
        let actions = if f.busy(&c.target) {
            value(p, "Adding…")
        } else {
            let (t1, t2) = (c.target.clone(), c.target.clone());
            row()
                .gap(6.0)
                .items_center()
                .child(chip(p, format!("peer-edit-{i}"), "Edit", false, move |s| {
                    s.edit_address(&t1)
                }))
                .child(button(
                    p,
                    &format!("peer-add-{i}"),
                    if ready { "Add" } else { "Add anyway" },
                    move |s| s.add_peer(t2.clone()),
                ))
        };
        rows.push(two_line(p, &c.label, &detail, color, actions));
    }

    // An address typed in: check it, then add it.
    let field = row()
        .key("peers-address-field")
        .w(230.0)
        .h(28.0)
        .px(8.0)
        .items_center()
        .radius(6.0)
        .fill(p.control_track)
        .child(
            text_input(&f.address, theme::BODY)
                .key("peers-address")
                .label("Address")
                .placeholder("user@host or ssh alias", p.muted)
                .single_line()
                .color(p.text)
                .grow(1.0)
                .on_edit(|s: &mut State| &mut s.peers.address)
                .on_submit(|s: &mut State, _| s.check_address()),
        );
    let mut controls = row().gap(8.0).items_center().child(field);
    if f.checking {
        controls = controls.child(value(p, "Checking…"));
    } else {
        controls = controls
            .child(button(p, "peers-check", "Check", |s| s.check_address()))
            .child(button(p, "peers-add-address", "Add", |s| s.add_address()));
    }
    rows.push(setting(p, "Address", controls));
    if let Some((input, pr)) = &f.checked {
        let mut line = format!("{}: {}", input.ssh, tracti_view::peers::state(pr));
        let more = tracti_view::peers::hint(pr.state, &input.ssh).or_else(|| pr.detail.clone());
        if let Some(m) = more {
            line = format!("{line} · {m}");
        }
        let color = if pr.state == ProbeState::Ready {
            p.accent
        } else {
            p.warn
        };
        rows.push(
            row()
                .key("peers-checked")
                .min_h(36.0)
                .px(14.0)
                .py(8.0)
                .items_center()
                .child(text(line).font(theme::BODY).color(color).wrap().min_w(0.0)),
        );
    }
    if let Some(e) = &f.error {
        rows.push(
            row()
                .key("peers-error")
                .min_h(36.0)
                .px(14.0)
                .py(8.0)
                .items_center()
                .child(
                    text(fmt::one_line(e))
                        .font(theme::BODY)
                        .color(p.warn)
                        .wrap()
                        .min_w(0.0),
                ),
        );
    }
    rows
}

/// The Jobs view's orchestrator and its credential. The address is saved
/// here (else `jobs.toml`'s is used, and the row says so). A credential is
/// typed into a masked field and handed to the shared library's save; the
/// row then says only whether one is saved, never what it is.
fn jobs_rows(s: &State, p: Paint) -> Vec<El> {
    use crate::jobs::{Credential, Source};
    use tracti_view::jobs::clean;
    let j = &s.jobs;
    let field = row()
        .key("jobs-orchestrator-field")
        .w(230.0)
        .h(28.0)
        .px(8.0)
        .items_center()
        .radius(6.0)
        .fill(p.control_track)
        .child(
            text_input(&j.field, theme::BODY)
                .key("jobs-orchestrator-input")
                .label("Orchestrator")
                .placeholder("https://host:7879", p.muted)
                .single_line()
                .color(p.text)
                .grow(1.0)
                .on_edit(|s: &mut State| &mut s.jobs.field)
                .on_submit(|s: &mut State, _| s.save_jobs_orchestrator()),
        );
    let controls = row().gap(8.0).items_center().child(field).child(button(
        p,
        "jobs-orchestrator-save",
        "Save",
        |s| s.save_jobs_orchestrator(),
    ));
    let detail = match j.source() {
        Source::Flag => format!(
            "This run uses {} (--jobs).",
            clean(j.url.as_deref().unwrap_or_default())
        ),
        Source::Setting => "Saved in this app.".to_string(),
        Source::Shared => "From jobs.toml, as the CLI uses.".to_string(),
        Source::None => "None: the tracti serve that runs the queue.".to_string(),
    };
    let mut rows = vec![two_line(p, "Orchestrator", &detail, p.muted, controls)];

    // The credential for the orchestrator in use.
    let Some(url) = j.url.as_deref().map(clean) else {
        return rows;
    };
    let (state, color) = match &j.credential_state {
        Credential::Saved => (format!("Saved for {url}."), p.muted),
        Credential::Missing => (
            format!(
                "None saved for {url} · {} there prints its registration line",
                tracti_view::jobs::REGISTRATION_COMMAND
            ),
            p.warn,
        ),
        Credential::Checking => (format!("Checking for {url}…"), p.muted),
        Credential::Unknown => (format!("For {url}."), p.muted),
        Credential::Problem(m) => (format!("{url}: {m}"), p.warn),
    };
    let field = row()
        .key("jobs-credential-field")
        .w(230.0)
        .h(28.0)
        .px(8.0)
        .items_center()
        .radius(6.0)
        .fill(p.control_track)
        .child(
            text_input(&j.credential.0, theme::BODY)
                .key("jobs-credential-input")
                .label("Credential")
                .placeholder("Paste the registration line", p.muted)
                .single_line()
                .secure()
                .color(p.text)
                .grow(1.0)
                .on_edit(|s: &mut State| &mut s.jobs.credential.0)
                .on_submit(|s: &mut State, _| s.save_jobs_credential()),
        );
    let controls = row().gap(8.0).items_center().child(field).child(button(
        p,
        "jobs-credential-save",
        "Save",
        |s| s.save_jobs_credential(),
    ));
    rows.push(two_line(p, "Credential", &state, color, controls));
    if let Some(e) = &j.credential_error {
        rows.push(
            row()
                .key("jobs-credential-error")
                .min_h(36.0)
                .px(14.0)
                .py(8.0)
                .items_center()
                .child(
                    text(format!("Not saved: {e}"))
                        .font(theme::BODY)
                        .color(p.danger)
                        .wrap()
                        .min_w(0.0),
                ),
        );
    }
    rows
}

/// A name over a line of detail, and its actions on the right.
fn two_line(p: Paint, name: &str, detail: &str, color: rune::Color, actions: El) -> El {
    row()
        .min_h(52.0)
        .px(14.0)
        .py(7.0)
        .gap(16.0)
        .items_center()
        .justify_between()
        .child(
            col()
                .gap(2.0)
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text(name.to_string())
                        .font(theme::BODY)
                        .color(p.text)
                        .truncate()
                        .min_w(0.0),
                )
                .child(
                    text(detail.to_string())
                        .font(theme::SMALL)
                        .color(color)
                        .wrap()
                        .min_w(0.0),
                ),
        )
        .child(actions)
}

/// Where the data comes from, this machine and its peers.
fn data_rows(s: &State, p: Paint) -> Vec<El> {
    let mut rows = Vec::new();
    let Some(st) = s.header.as_ref().map(|h| &h.status) else {
        return vec![setting(p, "Source", value(p, s.source.clone()))];
    };
    let remote = st.source == tracti_model::DataSource::Server;
    rows.push(setting(
        p,
        if remote { "Server" } else { "Database" },
        value(p, s.source.clone()),
    ));
    rows.push(setting(p, "This machine", value(p, st.machine.clone())));
    if !remote && let Some(path) = tracti_engine::config::default_config_path() {
        rows.push(setting(
            p,
            "Config file",
            value(p, path.display().to_string()),
        ));
    }
    rows.push(setting(
        p,
        "Version",
        value(p, tracti_release::VERSION.to_string()),
    ));
    rows
}

fn value(p: Paint, s: impl Into<String>) -> El {
    text(s.into())
        .font(theme::BODY)
        .color(p.muted)
        .truncate()
        .min_w(0.0)
}

/// One row: the label on the left, the control on the right.
fn setting(p: Paint, label: &str, control: El) -> El {
    row()
        .h(44.0)
        .px(14.0)
        .gap(16.0)
        .items_center()
        .justify_between()
        .child(
            text(label.to_string())
                .font(theme::BODY)
                .color(p.text)
                .nowrap(),
        )
        .child(control)
}

/// A titled group: rows on a card, hairlines between them.
fn group(p: Paint, title: &str, rows: Vec<El>) -> El {
    let n = rows.len();
    let mut card = col()
        .key(format!("group-{}", title.to_lowercase().replace(' ', "-")))
        .py(2.0)
        .radius(10.0)
        .fill(p.card)
        .border(1.0, p.card_border);
    for (i, r) in rows.into_iter().enumerate() {
        card = card.child(r);
        if i + 1 < n {
            card = card.child(el().h(1.0).mx(14.0).fill(p.separator));
        }
    }
    col()
        .gap(8.0)
        .child(text(title.to_string()).font(theme::HEADING).color(p.muted))
        .child(card)
}
