//! `tracti-tui`: the terminal UI, built with ratatui.
//!
//! It depends only on the [`TractiApi`] trait, never on the store, so it works
//! the same against the local engine or a remote `tracti serve`, and other interfaces
//! (web, desktop) can be built on the same API. See `docs/dev/architecture.md`.
//!
//! Structure: a worker thread owns the (blocking) API ([`worker`]); the UI
//! thread keeps state and handles keys ([`app`]) and draws it ([`ui`]).

pub mod app;
pub use tracti_view::{fmt, worker};
pub mod ui;

#[cfg(test)]
mod tests;

use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use std::io::stdout;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};
use tracti_model::{TractiApi, UpdateEvent};

pub use tracti_view::RefreshHook;

pub struct TuiOptions {
    /// Release checks, separate from usage refreshes.
    pub update_check: Option<tracti_view::updates::Checks>,
    /// How often to rescan (local) or reload (remote). With live events
    /// these and the events are the only syncs; navigation never syncs.
    pub refresh: Duration,
    /// Run before each periodic or manual refresh (local mode: scan new
    /// log data). Not run on navigation.
    pub before_refresh: Option<RefreshHook>,
    /// Run on a manual refresh (`R`): start a pass of the background loop
    /// (peer pulls, meter polls) now. Must not block.
    pub sync_now: Option<Box<dyn Fn() + Send>>,
}

impl Default for TuiOptions {
    fn default() -> Self {
        TuiOptions {
            update_check: None,
            refresh: Duration::from_secs(10),
            before_refresh: None,
            sync_now: None,
        }
    }
}

/// Minimum spacing of refreshes triggered by update events.
const EVENT_COALESCE: Duration = Duration::from_secs(1);

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(
        stdout(),
        DisableMouseCapture,
        LeaveAlternateScreen,
        ratatui::crossterm::cursor::Show
    );
}

/// Restore the terminal before a panic message prints. Panics on the API
/// worker are caught there and shown in the status line instead, so they
/// leave the terminal alone.
fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().name() == Some(worker::THREAD_NAME) {
            return;
        }
        restore_terminal();
        prev(info);
    }));
}

/// Run the TUI until the user quits. `events` (peer pulls, or a remote server) triggers refreshes
/// as soon as any machine's data changes.
pub fn run(
    api: Box<dyn TractiApi + Send>,
    events: Option<Receiver<UpdateEvent>>,
    opts: TuiOptions,
) -> anyhow::Result<()> {
    let (req_tx, req_rx) = mpsc::channel();
    let (rep_tx, rep_rx) = mpsc::channel();
    let hook = opts.before_refresh;
    let can_rescan = hook.is_some();
    std::thread::Builder::new()
        .name(worker::THREAD_NAME.into())
        .spawn(move || worker::serve(api, hook, req_rx, rep_tx))?;

    install_panic_hook();
    enable_raw_mode()?;
    // Mouse capture for chart hover (drag-select then needs Shift in most
    // terminals).
    if let Err(e) = execute!(stdout(), EnterAlternateScreen, EnableMouseCapture) {
        restore_terminal();
        return Err(e.into());
    }
    #[cfg(unix)]
    let installation = opts
        .update_check
        .as_ref()
        .and_then(|_| tracti_release::install::Installation::current_cli().ok());
    let result = Terminal::new(CrosstermBackend::new(stdout()))
        .map_err(anyhow::Error::from)
        .and_then(|mut terminal| {
            let mut app = app::App::new(events.is_some());
            app.can_rescan = can_rescan;
            #[cfg(unix)]
            {
                app.can_install = installation.is_some();
            }
            app.sync_now = opts.sync_now;
            let result = event_loop(
                &mut terminal,
                &mut app,
                &req_tx,
                &rep_rx,
                events,
                opts.refresh,
                opts.update_check,
            );
            result.map(|()| {
                app.update
                    .filter(|_| app.show_update)
                    .map(|r| (r, app.install_update))
            })
        });
    restore_terminal();
    if let Some((release, install)) = result? {
        #[cfg(unix)]
        if install && let Some(target) = installation {
            use std::os::unix::process::CommandExt;
            eprintln!("Installing {}…", release.tag);
            target
                .prepare(&release, tracti_release::build_channel())?
                .install()?;
            return Err(std::process::Command::new(target.path())
                .args(std::env::args_os().skip(1))
                .exec()
                .into());
        }
        // Leave a selectable URL and instructions in the normal shell buffer.
        println!("{}\n{}", release.url(), app::install_instructions(&release));
    }
    // The worker exits once it sees the closed channels; it is not joined
    // so quitting never waits on a slow scan.
    Ok(())
}

fn send(app: &mut app::App, tx: &Sender<worker::Request>, reqs: Vec<worker::Request>) {
    for r in reqs {
        if r.jobs.is_empty() && !r.rescan {
            continue;
        }
        if tx.send(r).is_err() {
            app.error("the API worker stopped; restart tracti tui");
        }
    }
}

fn event_loop<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut app::App,
    req_tx: &Sender<worker::Request>,
    rep_rx: &Receiver<worker::Reply>,
    mut events: Option<Receiver<UpdateEvent>>,
    refresh_every: Duration,
    mut update_check: Option<tracti_view::updates::Checks>,
) -> anyhow::Result<()>
where
    B::Error: Send + Sync + 'static,
{
    let first = app.startup();
    send(app, req_tx, first);
    let mut last_poll = Instant::now();
    let mut last_event = Instant::now() - EVENT_COALESCE;
    let mut event_dirty = false;
    let mut dirty = true;
    let mut last_draw = Instant::now();
    loop {
        if dirty || last_draw.elapsed() >= Duration::from_secs(1) {
            terminal.draw(|f| ui::draw(f, app))?;
            dirty = false;
            last_draw = Instant::now();
        }

        if event::poll(Duration::from_millis(100))? {
            loop {
                // Resizes and other events just redraw.
                match event::read()? {
                    Event::Key(k) => {
                        let reqs = app.on_key(k);
                        if reqs.iter().any(|r| r.rescan) {
                            last_poll = Instant::now();
                        }
                        send(app, req_tx, reqs);
                        dirty = true;
                    }
                    // Only a change of hovered bucket needs a redraw.
                    Event::Mouse(m) => dirty |= app.on_mouse(m),
                    _ => dirty = true,
                }
                if app.quit || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
        if app.quit {
            return Ok(());
        }

        if let Some(Ok(release)) = update_check.as_mut().and_then(|checks| checks.poll()) {
            app.set_update(release);
            dirty = true;
        }

        for reply in rep_rx.try_iter() {
            let more = app.apply(reply);
            send(app, req_tx, more);
            dirty = true;
        }

        if let Some(rx) = &events {
            loop {
                match rx.try_recv() {
                    Ok(_) => event_dirty = true,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        app.events_live = false;
                        events = None;
                        dirty = true;
                        break;
                    }
                }
            }
        }
        if event_dirty && last_event.elapsed() >= EVENT_COALESCE {
            event_dirty = false;
            last_event = Instant::now();
            let r = app.data_changed();
            send(app, req_tx, r);
            dirty = true;
        }

        let r = app.compute_tick();
        if !r.is_empty() {
            send(app, req_tx, r);
        }

        if last_poll.elapsed() >= refresh_every {
            last_poll = Instant::now();
            // Don't pile up behind a slow scan.
            if !app.scanning {
                let r = app.refresh(true);
                send(app, req_tx, r);
                dirty = true;
            }
        }
    }
}
