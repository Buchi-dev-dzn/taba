//! `taba ui`: a keyboard-driven terminal UI over the same state as the CLI.
//!
//! Every scope is a collapsible tree of its services, refreshed once per
//! second from the same snapshot code as `taba ps` (in-process, without
//! `ps`'s lease peek, so watching changes nothing). `x` stops or removes
//! through the same functions as `taba stop` / `taba rm`, as the caller
//! resolved like any CLI call (`$TABA_SCOPE`, `$TABA_AGENT`, git worktree),
//! and never with `--force`. `i` on an interactive service (in the list or its
//! log view) suspends the TUI and types into it until Ctrl+]. Quitting
//! never stops anything.
//!
//! Built on ratatui with the crossterm backend (macOS, Linux and Windows
//! terminals). The state and key handling live in `app.rs` and drawing in
//! `view.rs`, both testable without a terminal.

pub mod app;
pub mod view;

use crate::error::{Next, Output, Result, TabaError};
use crate::scope::{self, Caller};
use crate::state::Store;
use app::{Action, App, Effect, Mode, Row};
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use view::Colors;

/// How often state is re-read.
const REFRESH: Duration = Duration::from_secs(1);
/// How often a followed log and a running action are checked.
const FAST: Duration = Duration::from_millis(100);
/// `taba stop`'s default `--timeout`.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// How much of a log is read when it is opened.
const LOG_START: u64 = 1024 * 1024;

pub fn command() -> Result<Option<Output>> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(TabaError::usage(
            "taba ui needs an interactive terminal; programs can read `taba ps --watch --json`",
        )
        .next(Next::run(
            "stream the services as JSON",
            "taba ps --watch --json",
        )));
    }
    let caller = scope::resolve(None, None)?;
    let store = Store::open()?;
    let mut app = App::new(caller.scope.clone());
    refresh(&store, &mut app)?;
    let colors = Colors::detect();
    let mut terminal = match ratatui::try_init() {
        Ok(t) => t,
        Err(e) => {
            ratatui::restore();
            return Err(TabaError::state(format!("cannot set up the terminal: {e}")));
        }
    };
    let res = event_loop(&mut terminal, &mut app, &store, &caller, colors);
    let _ = terminal.show_cursor();
    ratatui::restore();
    res.map(|()| None)
}

/// Re-reads state into `app`.
fn refresh(store: &Store, app: &mut App) -> Result<()> {
    let snap = crate::ps_snapshot(store, None, false)?;
    app.set_rows(Row::from_snapshot(snap), crate::util::now_secs());
    Ok(())
}

/// Runs a confirmed `x` action: the same functions as `taba stop SCOPE/NAME`,
/// `taba rm SCOPE/NAME` and, for a scope line, `taba stop` of each of its
/// services, so ownership checks, leases, borrows and the audit log behave
/// as on the command line. Never forced.
pub fn execute(store: &Store, caller: &Caller, action: &Action) -> Result<Output> {
    match action {
        Action::Stop { scope, name } => crate::stop_services(
            store,
            caller,
            &[(scope.clone(), name.clone())],
            true,
            STOP_TIMEOUT,
            None,
        ),
        Action::Remove { scope, name } => crate::rm_services(store, caller, None, |_| {
            Ok((vec![(scope.clone(), name.clone())], true))
        }),
        Action::StopScope { targets, .. } => {
            crate::stop_services(store, caller, targets, false, STOP_TIMEOUT, None)
        }
    }
}

type Running = (JoinHandle<()>, Receiver<Result<Output>>, Action);

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    store: &Store,
    caller: &Caller,
    colors: Colors,
) -> Result<()> {
    let io_err = |e: io::Error| TabaError::state(format!("terminal: {e}"));
    let mut running: Option<Running> = None;
    let mut tail: Option<LogTail> = None;
    let mut next_refresh = Instant::now() + REFRESH;
    loop {
        terminal
            .draw(|f| view::render(f, app, colors))
            .map_err(io_err)?;
        let now = Instant::now();
        let mut wait = next_refresh.saturating_duration_since(now);
        if tail.is_some() || running.is_some() {
            wait = wait.min(FAST);
        }
        // Windows reports key releases too; they are ignored.
        if event::poll(wait).map_err(io_err)?
            && let Event::Key(k) = event::read().map_err(io_err)?
            && k.kind != KeyEventKind::Release
        {
            match app.handle_key(k) {
                Effect::Quit => return Ok(()),
                Effect::Run(action) => {
                    let (tx, rx) = channel();
                    let (caller, a) = (caller.clone(), action.clone());
                    let handle = thread::spawn(move || {
                        let res = Store::open()
                            .map_err(TabaError::from)
                            .and_then(|store| execute(&store, &caller, &a));
                        let _ = tx.send(res);
                    });
                    running = Some((handle, rx, action));
                }
                Effect::OpenLog(path) => tail = Some(LogTail::new(path)),
                Effect::Attach(scope, name) => {
                    // The log view in input mode, as `taba attach SCOPE/NAME`
                    // (never forced), with the TUI suspended until Ctrl+].
                    ratatui::restore();
                    let res =
                        crate::input::attach_from_ui(store, caller, &format!("{scope}/{name}"));
                    *terminal = ratatui::try_init().map_err(io_err)?;
                    terminal.clear().map_err(io_err)?;
                    match res {
                        Ok(()) => {
                            app.notice = Some(app::Notice {
                                text: format!("detached from {scope}/{name}"),
                                error: false,
                            })
                        }
                        Err(e) => {
                            app.notice = Some(app::Notice {
                                text: e.message,
                                error: true,
                            })
                        }
                    }
                    next_refresh = Instant::now();
                }
                Effect::None => {}
            }
        }
        if app.mode != Mode::Logs {
            tail = None;
        }
        if let (Some(t), Some(log)) = (tail.as_mut(), app.log.as_mut()) {
            t.update(store.root(), log);
        }
        if let Some((handle, rx, action)) = running.take() {
            match rx.try_recv() {
                Ok(res) => {
                    app.finish(&action, res);
                    next_refresh = Instant::now();
                }
                Err(_) if handle.is_finished() => {
                    // The worker died without an answer (a panic).
                    app.finish(
                        &action,
                        Err(TabaError::state("the action failed unexpectedly")),
                    );
                    next_refresh = Instant::now();
                }
                Err(_) => running = Some((handle, rx, action)),
            }
        }
        if Instant::now() >= next_refresh {
            if let Err(e) = refresh(store, app) {
                app.set_error(&e);
            }
            next_refresh = Instant::now() + REFRESH;
        }
    }
}

/// Follows a log file like `taba logs -f`: the last [`LOG_START`] bytes
/// first, then whatever is appended.
struct LogTail {
    path: PathBuf,
    reader: Option<crate::rotate::LogReader>,
    /// The last poll restarted at the start of a new (rotated or truncated) file.
    restarted: bool,
}

impl LogTail {
    fn new(path: PathBuf) -> LogTail {
        LogTail {
            path,
            reader: None,
            restarted: false,
        }
    }

    fn update(&mut self, root: &Path, log: &mut app::LogView) {
        match self.poll(root) {
            Ok(Some(bytes)) => {
                log.read_error = None;
                if self.restarted {
                    // An unterminated line from the old file never continues in the new one.
                    log.end_line();
                }
                if !bytes.is_empty() {
                    log.push(&bytes);
                }
            }
            // Publication is transient; leave the view unchanged until the next poll.
            Ok(None) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => log.read_error = Some(e.kind()),
        }
    }

    /// New bytes since the last call, or `None` while rotation is publishing.
    /// A missing log is retried on the next poll.
    fn poll(&mut self, root: &Path) -> io::Result<Option<Vec<u8>>> {
        use crate::rotate::{Chunk, LogReader};
        if self.reader.is_none() {
            let mut reader = LogReader::open(root, &self.path)?;
            reader.tail(root, Some(LOG_START), None)?;
            self.reader = Some(reader);
        }
        let reader = self.reader.as_mut().expect("log file was opened");
        let mut buf = Vec::new();
        let before = reader.pos;
        let chunk = reader.read(root, None, &mut buf)?;
        // `read` resets `pos` to 0 when the file was rotated or truncated.
        self.restarted = reader.pos != before + buf.len() as u64;
        match chunk {
            Chunk::Busy => Ok(None),
            Chunk::Read => Ok(Some(buf)),
            Chunk::Changed => unreachable!("following has no finite window"),
        }
    }
}

#[cfg(test)]
mod tests {
    //! The `x` rules end to end against a real (temporary) state directory:
    //! the TUI's actions go through the CLI's functions, so they are refused
    //! and reported exactly as `taba stop` / `taba rm` would.
    use super::app::tests::key;
    use super::*;
    use crate::scope::ScopeSource;
    use crate::state::Service;
    use ratatui::crossterm::event::KeyCode;
    use std::process::{Command, Stdio};

    struct Home {
        dir: PathBuf,
        store: Store,
        spawned: Vec<crate::proc::Spawned>,
    }

    impl Home {
        fn new(test: &str) -> Home {
            let dir = std::env::temp_dir().join(format!("taba-ui-{}-{test}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let store = Store::at(dir.clone());
            Home {
                dir,
                store,
                spawned: Vec::new(),
            }
        }

        fn caller(&self, scope: &str) -> Caller {
            Caller {
                scope: Some(scope.into()),
                source: Some(ScopeSource::Flag),
                worktree: None,
                branch: None,
                agent: "human".into(),
                agent_pid: None,
                cwd: self.dir.clone(),
            }
        }

        /// A service record; `running` starts a real detached process.
        fn add(&mut self, scope: &str, name: &str, running: bool) {
            self.add_fixture(scope, name, running.then_some("60"));
        }

        fn add_fixture(&mut self, scope: &str, name: &str, ticks: Option<&str>) {
            let (pid, pgid, start_time) = if let Some(ticks) = ticks {
                let mut cmd = if cfg!(windows) {
                    let mut c = Command::new("ping");
                    c.args(["-n", ticks, "127.0.0.1"]);
                    c
                } else {
                    let mut c = Command::new("sleep");
                    c.arg(ticks);
                    c
                };
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                let sp = crate::proc::spawn_detached(cmd).expect("spawn");
                self.spawned.push(sp);
                (sp.pid, sp.pgid, sp.start_time)
            } else {
                (999_999, 999_999, 1)
            };
            let log_path = self.store.log_path(scope, name);
            std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
            std::fs::write(&log_path, "hello\n").unwrap();
            self.store
                .put(&Service {
                    scope: scope.into(),
                    name: name.into(),
                    command: vec!["sleep".into()],
                    cwd: self.dir.clone(),
                    port: None,
                    pid,
                    pgid,
                    start_time,
                    log_path,
                    command_template: None,
                    port_request: None,
                    instance: None,
                    started_by: None,
                    ready: None,
                    service_ttl_secs: None,
                    service_expires_at: None,
                    moves: Vec::new(),
                    stop_requested_at: None,
                    env_keys: Vec::new(),
                    env_hash: None,
                    wait_request: None,
                    discovered_ports: Vec::new(),
                    input: None,
                    dev_kind: None,
                })
                .unwrap();
        }

        /// An app as `scope` sees it.
        fn app(&self, scope: &str) -> App {
            let mut app = App::new(Some(scope.into()));
            refresh(&self.store, &mut app).unwrap();
            app
        }

        /// Selects `target`, presses `x` then `y`, runs the action as
        /// `caller_scope`, and records the outcome.
        fn x(&self, app: &mut App, target: app::Item, caller_scope: &str) -> Action {
            // Unfold the item's scope, then select the item.
            let (app::Item::Service(s, _) | app::Item::Scope(s)) = &target;
            app.cursor = Some(app::Item::Scope(s.clone()));
            app.handle_key(key(KeyCode::Right));
            assert!(app.items().contains(&target), "{target:?} not shown");
            app.cursor = Some(target);
            self.confirm_x(app, caller_scope)
        }

        fn confirm_x(&self, app: &mut App, caller_scope: &str) -> Action {
            app.handle_key(key(KeyCode::Char('x')));
            let Effect::Run(action) = app.handle_key(key(KeyCode::Char('y'))) else {
                panic!("x did not ask to run anything: {:?}", app.notice);
            };
            let res = execute(&self.store, &self.caller(caller_scope), &action);
            app.finish(&action, res);
            refresh(&self.store, app).unwrap();
            action
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            for sp in &self.spawned {
                if crate::proc::group_is_ours(sp.pid, sp.pgid, sp.start_time) {
                    let _ = crate::proc::stop_group(
                        sp.pid,
                        sp.pgid,
                        sp.start_time,
                        Duration::from_millis(200),
                    );
                }
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn svc(s: &str, n: &str) -> app::Item {
        app::Item::Service(s.into(), n.into())
    }

    #[test]
    fn keyboard_stop_keeps_selection_for_logs_and_removal() {
        let mut h = Home::new("stop");
        h.add("mine", "web", true);
        let mut app = h.app("mine");
        assert_eq!(app.rows[0].status, "running");
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.cursor, Some(svc("mine", "web")));
        app.handle_key(key(KeyCode::Char('x')));
        assert!(matches!(app.mode, Mode::Confirm(Action::Stop { .. })));
        assert_eq!(app.handle_key(key(KeyCode::Esc)), Effect::None);
        assert_eq!(app.mode, Mode::Normal);
        refresh(&h.store, &mut app).unwrap();
        assert_eq!(app.rows[0].status, "running");
        let action = h.confirm_x(&mut app, "mine");
        assert_eq!(
            action,
            Action::Stop {
                scope: "mine".into(),
                name: "web".into()
            }
        );
        let notice = app.notice.clone().unwrap();
        assert!(!notice.error, "{notice:?}");
        assert!(notice.text.starts_with("mine/web: stopped"), "{notice:?}");
        wait_for_exit(&h.store, &mut app);
        assert!(app.reasons.is_empty());
        assert_eq!(app.cursor, Some(svc("mine", "web")));
        let Effect::OpenLog(path) = app.handle_key(key(KeyCode::Char('l'))) else {
            panic!("retained log did not open");
        };
        LogTail::new(path.clone()).update(h.store.root(), app.log.as_mut().unwrap());
        assert_eq!(app.log.as_ref().unwrap().all_lines(), ["hello"]);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.cursor, Some(svc("mine", "web")));
        app.handle_key(key(KeyCode::Char('x')));
        assert!(matches!(app.mode, Mode::Confirm(Action::Remove { .. })));
        assert_eq!(app.handle_key(key(KeyCode::Esc)), Effect::None);
        assert!(path.is_file());
        assert!(h.store.get("mine", "web").unwrap().is_some());
        assert!(matches!(
            h.confirm_x(&mut app, "mine"),
            Action::Remove { .. }
        ));
        assert!(app.rows.is_empty());
        assert!(!path.exists());
    }

    fn wait_for_exit(store: &Store, app: &mut App) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !app.rows[0].is_exited() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
            refresh(store, app).unwrap();
        }
        assert!(app.rows[0].is_exited());
    }

    #[test]
    fn natural_exit_leaves_a_selected_record() {
        let mut h = Home::new("natural-exit");
        h.add_fixture("mine", "short", Some("2"));
        let mut app = h.app("mine");
        app.handle_key(key(KeyCode::Down));
        wait_for_exit(&h.store, &mut app);
        assert_eq!(app.cursor, Some(svc("mine", "short")));
        assert_eq!(app.action_hints(), Some("x Remove record · l View logs"));
        assert!(h.store.log_path("mine", "short").exists());
    }

    #[test]
    fn x_on_an_exited_service_removes_it() {
        let mut h = Home::new("rm");
        h.add("mine", "old", false);
        let mut app = h.app("mine");
        let action = h.x(&mut app, svc("mine", "old"), "mine");
        assert!(matches!(action, Action::Remove { .. }));
        assert_eq!(
            app.notice.as_ref().unwrap().text,
            "mine/old: removed (record and log)"
        );
        assert!(app.rows.is_empty());
        assert!(h.store.get("mine", "old").unwrap().is_none());
    }

    #[test]
    fn another_scopes_service_is_refused_with_the_cli_reason() {
        let mut h = Home::new("not_owner");
        h.add("theirs", "api", true);
        h.add("theirs", "old", false);
        let mut app = h.app("mine");
        h.x(&mut app, svc("theirs", "api"), "mine");
        let reason = app.reasons["theirs/api"].clone();
        // Exactly what `taba stop theirs/api` prints.
        let cli = crate::stop_services(
            &h.store,
            &h.caller("mine"),
            &[("theirs".into(), "api".into())],
            true,
            STOP_TIMEOUT,
            None,
        )
        .err()
        .unwrap();
        assert_eq!(cli.code, "E_NOT_OWNER");
        assert_eq!(reason, cli.message);
        assert!(reason.contains("taba does not stop another scope's service"));
        assert!(app.notice.as_ref().unwrap().error);
        assert_eq!(app.row("theirs", "api").unwrap().status, "running");
        // Removing another scope's exited service is refused too.
        h.x(&mut app, svc("theirs", "old"), "mine");
        assert!(app.reasons["theirs/old"].contains("taba does not rm another scope's service"));
        assert!(h.store.get("theirs", "old").unwrap().is_some());
    }

    #[test]
    fn a_borrowed_service_is_refused() {
        let mut h = Home::new("borrowed");
        h.add("mine", "db", true);
        // Scope `other` borrows mine/db (its lease record is created live).
        let cfg = crate::config::Config::load(h.store.root()).unwrap();
        crate::borrows::cmd(
            &h.store,
            &cfg,
            &h.caller("other"),
            crate::borrows::Request {
                target: "mine/db".into(),
                check: false,
                exclusive: false,
                ttl: None,
                wait: 0.0,
                command: Vec::new(),
                json: true,
            },
        )
        .unwrap();
        let mut app = h.app("mine");
        assert_eq!(app.rows[0].borrowers, ["other"]);
        h.x(&mut app, svc("mine", "db"), "mine");
        assert_eq!(app.reasons["mine/db"], "mine/db is borrowed by other");
        assert_eq!(app.rows[0].status, "running");
    }

    #[test]
    fn x_on_a_scope_stops_each_service_and_reports_refusals_per_row() {
        let mut h = Home::new("scope");
        h.add("theirs", "a", true);
        h.add("theirs", "b", true);
        let mut app = h.app("mine");
        let action = h.x(&mut app, app::Item::Scope("theirs".into()), "mine");
        assert!(matches!(action, Action::StopScope { .. }));
        assert!(app.reasons["theirs/a"].starts_with("theirs/a belongs to scope theirs"));
        assert!(app.reasons["theirs/b"].starts_with("theirs/b belongs to scope theirs"));
        let n = app.notice.clone().unwrap();
        assert!(
            n.error && n.text.contains("2 of 2 service(s) were not stopped"),
            "{n:?}"
        );
        assert!(app.rows.iter().all(|r| r.status == "running"));
    }

    #[test]
    fn log_tail_reads_and_follows() {
        let h = Home::new("tail");
        let root = &h.dir;
        let path = h.store.log_path("test", "x");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut t = LogTail::new(path.clone());
        let mut log = app::LogView::default();
        t.update(root, &mut log);
        assert_eq!(log.read_error, Some(io::ErrorKind::NotFound));
        std::fs::write(&path, "").unwrap();
        t.update(root, &mut log);
        assert_eq!(log.read_error, None);
        assert!(log.all_lines().is_empty());
        std::fs::write(&path, "one\n").unwrap();
        t.update(root, &mut log);
        assert_eq!(log.all_lines(), ["one"]);
        assert!(t.poll(root).unwrap().unwrap().is_empty());
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(b"two\n").unwrap();
        drop(f);
        t.update(root, &mut log);
        assert_eq!(log.all_lines(), ["one", "two"]);
        let _lock = h.store.lock().unwrap();
        assert!(
            crate::rotate::copy_truncate(root, &path, 1, Instant::now() + Duration::from_secs(5))
                .unwrap()
        );
        std::fs::write(&path, "a longer new log\n").unwrap();
        t.update(root, &mut log);
        assert_eq!(log.read_error, None);
        assert_eq!(log.all_lines(), ["one", "two", "a longer new log"]);
        assert!(t.poll(root).unwrap().unwrap().is_empty());
        std::fs::write(&path, "short\n").unwrap(); // truncated without rotation
        assert_eq!(t.poll(root).unwrap().unwrap(), b"short\n");
    }

    #[test]
    fn log_tail_does_not_join_lines_across_rotation() {
        let h = Home::new("tail-rotate");
        let root = &h.dir;
        let path = h.store.log_path("test", "x");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut t = LogTail::new(path.clone());
        let mut log = app::LogView::default();
        std::fs::write(&path, "old one\nold par").unwrap();
        t.update(root, &mut log);
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(b"tial").unwrap(); // same generation: still one line
        drop(f);
        t.update(root, &mut log);
        assert_eq!(log.all_lines(), ["old one", "old partial"]);
        {
            let _lock = h.store.lock().unwrap();
            assert!(
                crate::rotate::copy_truncate(
                    root,
                    &path,
                    1,
                    Instant::now() + Duration::from_secs(5)
                )
                .unwrap()
            );
        }
        assert_eq!(
            std::fs::read(crate::rotate::rotated(&path)).unwrap(),
            b"old one\nold partial"
        );
        std::fs::write(&path, "new first\nnew second\n").unwrap();
        t.update(root, &mut log);
        assert_eq!(
            log.all_lines(),
            ["old one", "old partial", "new first", "new second"]
        );
    }
}
