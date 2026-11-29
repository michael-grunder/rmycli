mod editor;
mod render;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::io::{self, Write};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::{
    cursor,
    event::{
        self, Event as TerminalEvent, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers, ModifierKeyCode,
    },
    queue,
    style::{
        Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor,
    },
    terminal::{
        self, BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate,
    },
};

use self::editor::{Editor, HistorySearch, Pending, apply_caps_lock};
use self::render::{
    Help, Popup, Screen, display_width, draw_input, draw_line, fit, safe,
    safe_display_width, viewport, wrap,
};
use crate::{
    config::Theme,
    estimate, hints, history, input,
    metadata::Catalog,
    prompt::{Prompt, Rendered},
    scan::{Discovery, Limits},
    session::{Config, Session},
    worker::{Assistance, Event, Execution, Workers},
};

/// How long to wait for terminal input between worker-event checks.
const POLL_INTERVAL: Duration = Duration::from_millis(40);
/// Quick replies replace the submitted line directly. Only commands that
/// outlast this delay get an intermediate prompt with a busy status.
const BUSY_PROMPT_DELAY: Duration = Duration::from_millis(200);

pub struct Options {
    pub limits: Limits,
    pub reply_threshold: u64,
    pub yes: bool,
    pub history_per_server: bool,
    pub size_hints: bool,
    pub size_hint_threshold: u64,
    pub keys_hints: crate::config::KeysHints,
    pub tick_ms: u64,
    /// How often to refresh hints from cheap counts such as `SCARD`/`DBSIZE`.
    pub size_refresh: Option<Duration>,
    /// How often to refresh hints that need a full `SCAN MATCH` pass.
    pub scan_refresh: Option<Duration>,
    pub prompt: Prompt,
    pub alternate_prefix: char,
    pub safe_reads: crate::safe_read::Settings,
    pub theme: Theme,
    pub navigation: Arc<crate::navigation::Navigation>,
}

/// What a line's size hint measures, kept so refreshes can repeat it.
enum SizeProbe {
    /// The line has no hint, or its kind of hint is disabled.
    None,
    Keys(Vec<u8>),
    Sized {
        command: String,
        args: Vec<Vec<u8>>,
        keys: Vec<Vec<u8>>,
    },
}

/// The size hint requested for the current line and its refresh state.
struct SizeRequest {
    line: String,
    probe: SizeProbe,
    /// A request is outstanding; refreshes never overlap.
    pending: bool,
    /// When the last request finished; the next refresh waits from here.
    finished: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Ready,
    Busy,
    Stateful,
    Subscribed,
    Streaming,
    Disconnected,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SafeMode {
    Off,
    Once,
    Sticky,
}

struct App {
    editor: Editor,
    catalog: Catalog,
    workers: Workers,
    config: Config,
    client_id: Option<i64>,
    mode: Mode,
    output: VecDeque<(String, bool)>,
    clear: bool,
    status: String,
    popup: Option<Popup>,
    help: Option<Help>,
    history_search: Option<HistorySearch>,
    scan: Option<Discovery>,
    listing: Option<Arc<AtomicBool>>,
    control_keys: [bool; 2],
    prefix_pending: bool,
    safe_mode: SafeMode,
    jump_draft: Option<(String, usize)>,
    server_candidates: Option<Vec<String>>,
    known_servers: Vec<crate::navigation::Endpoint>,
    completion_span: Range<usize>,
    pending: Pending,
    /// The line a size hint was last requested for; cleared on invalidation.
    size_requested: Option<SizeRequest>,
    /// A `[N members]` reply-size hint and the line it describes.
    size_hint: Option<(String, estimate::SizeHint)>,
    /// While set, hide the prompt during startup or below a submitted command.
    busy_until: Option<Instant>,
    options: Options,
}

pub fn run(session: Session, options: Options) -> io::Result<()> {
    let config = session.config.clone();
    let mut editor = Editor::default();
    if let Some(dir) = xdg::BaseDirectories::new().get_config_home() {
        match history::Store::open(
            dir.join("rmycli_history"),
            config.info.addr(),
            options.history_per_server,
        ) {
            Ok((store, history)) => {
                editor.history = history;
                editor.history_store = Some(store);
            }
            Err(error) => eprintln!("Warning: cannot load history: {error}"),
        }
    }
    let workers = Workers::start(session);
    let mut app = App {
        editor,
        catalog: Catalog::bundled(),
        workers,
        config,
        client_id: None,
        mode: Mode::Busy,
        output: VecDeque::new(),
        clear: false,
        status: "Loading server command metadata…".into(),
        popup: None,
        help: None,
        history_search: None,
        scan: None,
        listing: None,
        control_keys: [false; 2],
        prefix_pending: false,
        safe_mode: SafeMode::Off,
        jump_draft: None,
        server_candidates: None,
        known_servers: Vec::new(),
        completion_span: 0..0,
        pending: Pending::default(),
        size_requested: None,
        size_hint: None,
        busy_until: Some(Instant::now() + BUSY_PROMPT_DELAY),
        options,
    };
    let result = run_app(&mut app);
    app.workers.invalidate();
    // shortcut: save on exit; add checkpoints if crash recovery is needed.
    if let Some(store) = &app.editor.history_store
        && let Err(error) = store.save()
    {
        eprintln!("Warning: cannot save history: {error}");
    }
    result
}

fn run_app(app: &mut App) -> io::Result<()> {
    let prompts = app
        .config
        .auth_store
        .as_ref()
        .map(crate::auth::Store::prompt_channel)
        .transpose()?;
    let mut screen = Screen::enter()?;
    let mut dirty = true;
    loop {
        if let Some(request) = prompts
            .as_ref()
            .and_then(|receiver| receiver.try_recv().ok())
        {
            screen.clear_input(&mut io::stdout())?;
            io::stdout().flush()?;
            let answer = crate::secret::master_passphrase(request.create);
            screen.row = cursor::position()?.1;
            let _ = request.reply.send(answer);
            dirty = true;
        }
        let mut backlog = true;
        for _ in 0..64 {
            let Ok(event) = app.workers.events.try_recv() else {
                backlog = false;
                break;
            };
            let batch = matches!(event, Event::Output(_));
            app.on_worker(event);
            dirty = true;
            // Give terminal input a turn between batches of streamed keys.
            if batch
                && app
                    .listing
                    .as_ref()
                    .is_some_and(|cancelled| !cancelled.load(Ordering::Relaxed))
            {
                break;
            }
        }
        let now = Instant::now();
        dirty |= app.tick(now);
        app.request_size_hint(now);
        if dirty {
            app.draw(&mut screen, &mut io::stdout(), terminal::size()?)?;
            dirty = false;
        }
        // Queued events only need input checked, not a full poll interval.
        let timeout = if backlog {
            Duration::ZERO
        } else {
            app.busy_until.map_or(POLL_INTERVAL, |deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(POLL_INTERVAL)
            })
        };
        if event::poll(timeout)? {
            match event::read()? {
                TerminalEvent::Key(key) => {
                    if app.on_key(key) {
                        let (width, height) = terminal::size()?;
                        screen.write_output(
                            &mut io::stdout(),
                            [(
                                format!(
                                    "{}{}",
                                    app.options
                                        .prompt
                                        .render(&app.config.info, "", false)
                                        .text,
                                    app.editor.line
                                ),
                                false,
                            )],
                            usize::from(width.saturating_sub(1).max(1)),
                            height,
                        )?;
                        return Ok(());
                    }
                }
                TerminalEvent::FocusLost | TerminalEvent::FocusGained => {
                    app.control_keys = [false; 2];
                    app.prefix_pending = false;
                }
                TerminalEvent::Paste(text) => {
                    app.paste(&text);
                }
                TerminalEvent::Resize(_, height) => {
                    // The terminal can reflow existing output on resize.
                    screen.row =
                        cursor::position()?.1.min(height.saturating_sub(1));
                }
                TerminalEvent::Mouse(_) => {}
            }
            dirty = true;
        }
    }
}

impl App {
    fn log(&mut self, lines: impl IntoIterator<Item = String>) {
        self.output
            .extend(lines.into_iter().map(|line| (line, false)));
    }

    /// Reveal the busy prompt once a command outlasts its grace period.
    /// Returns whether the screen needs a redraw.
    fn tick(&mut self, now: Instant) -> bool {
        if self.busy_until.is_some_and(|deadline| now >= deadline) {
            self.busy_until = None;
            return true;
        }
        false
    }

    fn invalidate(&mut self) {
        self.workers.invalidate();
        self.popup = None;
        self.server_candidates = None;
        self.help = None;
        self.scan = None;
        self.pending = Pending::default();
        self.size_requested = None;
        self.size_hint = None;
        self.status.clear();
    }

    /// Ask the worker to size the reply of the command being typed, then
    /// refresh it periodically. Keys come from server key specs; only the
    /// counting probe is command specific.
    fn request_size_hint(&mut self, now: Instant) {
        if !self.options.size_hints
            || self.mode != Mode::Ready
            || self.history_search.is_some()
        {
            return;
        }
        let line = &self.editor.line;
        let request = match &self.size_requested {
            Some(request) if request.line == *line => {
                if !self.refresh_due(request, now) {
                    return;
                }
                self.send_size_probe(request, false);
                self.size_requested.as_mut().expect("matched above")
            }
            _ => {
                let request = SizeRequest {
                    line: line.clone(),
                    probe: self.size_probe(line),
                    pending: false,
                    finished: None,
                };
                self.send_size_probe(&request, true);
                self.size_requested.insert(request)
            }
        };
        request.pending = !matches!(request.probe, SizeProbe::None);
    }

    /// Cheap counts and `SCAN MATCH` passes refresh on separate intervals,
    /// measured from when the previous request finished.
    fn refresh_due(&self, request: &SizeRequest, now: Instant) -> bool {
        let interval = match &request.probe {
            SizeProbe::None => None,
            SizeProbe::Keys(pattern) if pattern != b"*" => {
                self.options.scan_refresh
            }
            SizeProbe::Keys(_) | SizeProbe::Sized { .. } => {
                self.options.size_refresh
            }
        };
        // A hidden hint (cursor inside the line) is not worth refreshing.
        !request.pending
            && self.editor.cursor == request.line.len()
            && interval.zip(request.finished).is_some_and(
                |(interval, finished)| {
                    now.saturating_duration_since(finished) >= interval
                },
            )
    }

    fn size_probe(&self, line: &str) -> SizeProbe {
        let parsed = input::parse(line);
        if parsed.error.is_some() {
            return SizeProbe::None;
        }
        let args: Vec<_> = parsed.words.into_iter().map(|w| w.bytes).collect();
        if let [command, pattern] = args.as_slice()
            && command.eq_ignore_ascii_case(b"KEYS")
        {
            return if self.options.keys_hints.enabled {
                SizeProbe::Keys(pattern.clone())
            } else {
                SizeProbe::None
            };
        }
        self.catalog
            .resolve(&args)
            .and_then(|(command, _)| {
                estimate::sized(&command.name)
                    .then(|| command.accessed_keys(&args))
                    .flatten()
                    .map(|keys| (command.name.clone(), keys))
            })
            .map_or(SizeProbe::None, |(command, keys)| SizeProbe::Sized {
                command,
                args,
                keys,
            })
    }

    /// `progress` shows running counts; refreshes replace the old hint only
    /// once the new count is final.
    fn send_size_probe(&self, request: &SizeRequest, progress: bool) {
        let generation = self.workers.current();
        let config = self.config.clone();
        let line = request.line.clone();
        let assistance = match &request.probe {
            SizeProbe::None => return,
            SizeProbe::Keys(pattern) => Assistance::KeysHint {
                generation,
                config,
                line,
                pattern: pattern.clone(),
                count: self.options.keys_hints.count,
                tick: Duration::from_millis(
                    self.options
                        .keys_hints
                        .tick_ms
                        .unwrap_or(self.options.tick_ms),
                ),
                progress,
            },
            SizeProbe::Sized {
                command,
                args,
                keys,
            } => Assistance::SizeHint {
                generation,
                config,
                line,
                command: command.clone(),
                args: args.clone(),
                keys: keys.clone(),
            },
        };
        let _ = self.workers.assistance.send(assistance);
    }

    fn update_config(&mut self, config: Config) {
        if config.info.addr() != self.config.info.addr() {
            if let Some(endpoint) =
                crate::navigation::Endpoint::from_addr(self.config.info.addr())
                && !self.known_servers.contains(&endpoint)
            {
                self.known_servers.push(endpoint);
                if self.known_servers.len() > 100 {
                    self.known_servers.remove(0);
                }
            }
            if let Some(store) = &mut self.editor.history_store {
                match store
                    .switch(config.info.addr(), self.options.history_per_server)
                {
                    Ok(history) => self.editor.history = history,
                    Err(error) => {
                        self.log([format!(
                            "Cannot switch history: {error}; history disabled"
                        )]);
                        self.editor.history_store = None;
                        self.editor.history.clear();
                    }
                }
            }
            self.editor.history_index = None;
            self.editor.draft.clear();
        }
        self.config = config;
    }

    fn restore_jump(&mut self) -> bool {
        if let Some((line, cursor)) = self.jump_draft.take() {
            self.invalidate();
            self.editor.line = line;
            self.editor.cursor = cursor;
            true
        } else {
            false
        }
    }

    fn start_jump(&mut self) {
        if !matches!(self.mode, Mode::Ready | Mode::Disconnected) {
            self.status =
                "Finish MULTI, WATCH, or subscriptions before switching".into();
            return;
        }
        self.invalidate();
        if self.jump_draft.is_none() {
            self.jump_draft =
                Some((self.editor.line.clone(), self.editor.cursor));
        }
        self.editor.line = "\\connect ".into();
        self.editor.cursor = self.editor.line.len();
        self.complete(false);
    }

    fn server_completions(
        &mut self,
        peers: &[crate::navigation::Endpoint],
        known: &[crate::navigation::Endpoint],
    ) {
        let ctx = input::context(&self.editor.line, self.editor.cursor);
        let candidates = self
            .options
            .navigation
            .candidates(&self.editor.line, &ctx, peers, known)
            .into_iter()
            .map(|value| {
                input::quote_like(
                    &value,
                    &self.editor.line[ctx.replace.clone()],
                )
            })
            .collect::<Vec<_>>();
        self.status = if crate::navigation::is_connect(&self.editor.line) {
            "Servers: cluster peers, instances, saved and visited endpoints; --all / --cluster; - goes back"
        } else {
            "MIGRATE destination suggestions; source server must reach the target"
        }.into();
        if candidates.len() > self.options.limits.threshold {
            self.status = format!(
                "{} candidates • Show candidates? [y/N]",
                candidates.len()
            );
            self.server_candidates = Some(candidates);
        } else {
            self.show_candidates(candidates, self.jump_draft.is_none());
        }
    }

    fn on_executed(&mut self, event: Event) {
        let Event::Executed {
            lines,
            config,
            allowed,
            streaming,
            subscribed,
            client_id,
            connected,
        } = event
        else {
            unreachable!()
        };

        let summary = self.listing.take().map(|cancelled| {
            if cancelled.load(Ordering::Relaxed)
                || lines.iter().any(|line| line.starts_with("(error)"))
            {
                "(safe read stopped; partial results)"
            } else {
                "(safe read complete)"
            }
        });
        self.log(lines);
        if let Some(summary) = summary {
            self.log([summary.into()]);
        }
        self.update_config(config);
        self.client_id = client_id;
        self.busy_until = None;
        self.mode = match (connected, streaming, subscribed, allowed) {
            (false, ..) => Mode::Disconnected,
            (_, true, ..) => Mode::Streaming,
            (_, _, true, _) => Mode::Subscribed,
            (_, _, _, true) => Mode::Ready,
            _ => Mode::Stateful,
        };
        self.status = if connected {
            if allowed || streaming {
                String::new()
            } else {
                "Background assistance paused for session state".into()
            }
        } else {
            "Connection lost; command was not retried.".into()
        };
    }

    fn on_worker(&mut self, event: Event) {
        match event {
            Event::Connected {
                catalog,
                config,
                client_id,
            } => {
                self.invalidate();
                self.log(catalog.notices.clone());
                self.status.clear();
                self.busy_until = None;
                self.catalog = *catalog;
                self.update_config(config);
                self.client_id = client_id;
                self.mode = Mode::Ready;
            }
            event @ Event::Executed { .. } => self.on_executed(event),
            Event::Output(lines) => {
                if !self
                    .listing
                    .as_ref()
                    .is_some_and(|cancelled| cancelled.load(Ordering::Relaxed))
                {
                    self.log(lines);
                }
            }
            Event::Push(lines) => {
                self.output
                    .extend(lines.into_iter().map(|line| (line, true)));
            }
            Event::Failed(message) => {
                self.busy_until = None;
                self.status = message;
                self.mode = Mode::Disconnected;
            }
            Event::Servers {
                generation,
                peers,
                known,
            } if generation == self.workers.current() => {
                let mut known = known;
                known.extend(self.known_servers.clone());
                let current = crate::navigation::Endpoint::from_addr(
                    self.config.info.addr(),
                );
                let peers: Vec<_> = peers
                    .into_iter()
                    .filter(|peer| Some(peer) != current.as_ref())
                    .collect();
                known.retain(|endpoint| Some(endpoint) != current.as_ref());
                self.server_completions(&peers, &known);
            }
            Event::Discovered { generation, result }
                if generation == self.workers.current() =>
            {
                self.discovery_result(result);
            }
            Event::SizeHinted {
                generation,
                line,
                hint,
                done,
            } if generation == self.workers.current() => {
                if done
                    && let Some(request) = &mut self.size_requested
                    && request.line == line
                {
                    request.pending = false;
                    request.finished = Some(Instant::now());
                }
                self.size_hint = hint.map(|hint| (line, hint));
            }
            Event::Estimated { generation, count }
                if generation == self.workers.current() =>
            {
                self.estimated(count);
            }
            _ => {}
        }
    }

    fn estimated(&mut self, count: Option<u64>) {
        if estimate::needs_confirmation(
            count,
            self.options.reply_threshold,
            self.options.yes,
        ) {
            self.pending.confirmation = count;
            self.status = format!(
                "Continue? [y/N] May return about {} elements (not bytes; data can change).",
                count.unwrap_or_default()
            );
        } else if let Some(args) = self.pending.decide(true) {
            self.execute(args);
        }
    }

    fn prefix_key(&mut self, key: KeyEvent, prefix: bool) -> bool {
        if self.jump_draft.is_some()
            && (key.code == KeyCode::Esc
                || (key.modifiers.contains(KeyModifiers::CONTROL)
                    && key.code == KeyCode::Char('c')))
        {
            self.restore_jump();
            return true;
        }
        if prefix
            && (key.modifiers - KeyModifiers::SHIFT).is_empty()
            && matches!(key.code, KeyCode::Char('s' | 'S'))
        {
            let mode = if key.code == KeyCode::Char('s') {
                SafeMode::Once
            } else {
                SafeMode::Sticky
            };
            self.safe_mode = if self.safe_mode == mode {
                SafeMode::Off
            } else {
                mode
            };
            return true;
        }
        if prefix
            && key.modifiers.is_empty()
            && key.code
                == KeyCode::Char(self.options.navigation.settings.shortcut)
        {
            self.start_jump();
            return true;
        }
        if key.modifiers == KeyModifiers::CONTROL
            && key.code == KeyCode::Char(self.options.alternate_prefix)
        {
            self.prefix_pending = (key.kind == KeyEventKind::Repeat || !prefix)
                && self.mode != Mode::Busy
                && self.pending.confirmation.is_none()
                && self.scan.is_none()
                && self.server_candidates.is_none()
                && self.help.is_none();
            return true;
        }
        false
    }

    fn on_key(&mut self, key: KeyEvent) -> bool {
        let key = apply_caps_lock(key);
        self.update_control(key);
        if key.kind == KeyEventKind::Release
            || (self.mode == Mode::Streaming
                && !(key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('c' | 'd' | 'l'))))
            || matches!(key.code, KeyCode::Modifier(_))
        {
            return false;
        }
        // Typing ahead or cancelling should show the full prompt and status.
        self.busy_until = None;
        let prefix = std::mem::take(&mut self.prefix_pending);
        if self.history_search.is_some() {
            return self.search_key(key);
        }
        if self.prefix_key(key, prefix) {
            return false;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && key.code != KeyCode::Enter
        {
            match key.code {
                KeyCode::Char('r') => {
                    self.start_history_search();
                    return false;
                }
                KeyCode::Char('c') if self.cancel() => return false,
                KeyCode::Char('c' | 'd') => {
                    if let Some(cancelled) = &self.listing {
                        cancelled.store(true, Ordering::Relaxed);
                    }
                    self.workers.invalidate();
                    return true;
                }
                KeyCode::Char('a') => {
                    self.invalidate();
                    self.editor.cursor = 0;
                    return false;
                }
                KeyCode::Char('e') => {
                    self.invalidate();
                    self.editor.cursor = self.editor.line.len();
                    return false;
                }
                KeyCode::Char('u') => {
                    self.invalidate();
                    self.editor.line.drain(..self.editor.cursor);
                    self.editor.cursor = 0;
                    return false;
                }
                KeyCode::Char('k') => {
                    self.invalidate();
                    self.editor.line.truncate(self.editor.cursor);
                    return false;
                }
                KeyCode::Char('l') => {
                    self.output.clear();
                    self.help = None;
                    self.popup = None;
                    self.clear = true;
                    return false;
                }
                _ => return false,
            }
        }
        if self.confirm_key(key.code) || self.help_key(key.code) {
            return false;
        }
        let alternate = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.complete(key.code == KeyCode::BackTab);
            }
            KeyCode::Enter => {
                if let Some(popup) = self.popup.take() {
                    popup.accept(&mut self.editor);
                    self.invalidate();
                } else if self.mode != Mode::Busy {
                    return self.submit(alternate);
                }
            }
            KeyCode::Esc => self.invalidate(),
            KeyCode::F(1) => self.show_editor_help(),
            code => {
                self.invalidate();
                self.editor.edit(code);
            }
        }
        false
    }

    fn start_history_search(&mut self) {
        self.invalidate();
        let mut search = HistorySearch {
            query: Editor {
                line: self.editor.line.clone(),
                cursor: self.editor.line.len(),
                ..Editor::default()
            },
            popup: Popup {
                candidates: Vec::new(),
                selected: 0,
                span: 0..0,
            },
        };
        search.refresh(&self.editor.history);
        self.history_search = Some(search);
    }

    fn paste(&mut self, text: &str) {
        self.prefix_pending = false;
        if self.mode == Mode::Streaming {
            return;
        }
        self.busy_until = None;
        // Pasting never submits commands, including embedded newlines.
        let text = text.replace(['\r', '\n'], " ");
        if let Some(search) = &mut self.history_search {
            search.query.insert(&text);
            search.refresh(&self.editor.history);
        } else {
            self.invalidate();
            self.editor.insert(&text);
        }
    }

    fn search_key(&mut self, key: KeyEvent) -> bool {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc
            || (control && key.code == KeyCode::Char('c'))
        {
            self.history_search = None;
            return false;
        }
        if control && key.code == KeyCode::Char('d') {
            self.history_search = None;
            return self.on_key(key);
        }
        let search = self.history_search.as_mut().unwrap();
        if key.code == KeyCode::Enter {
            if let Some(line) =
                search.popup.candidates.get(search.popup.selected)
            {
                self.editor.line.clone_from(line);
                self.editor.cursor = line.len();
                self.editor.history_index = None;
                self.history_search = None;
            }
            return false;
        }
        let cycle = match key.code {
            KeyCode::Char('r' | 'n') if control => Some(false),
            KeyCode::Char('p') if control => Some(true),
            KeyCode::Down | KeyCode::Tab => Some(false),
            KeyCode::Up | KeyCode::BackTab => Some(true),
            _ => None,
        };
        if let Some(reverse) = cycle {
            if !search.popup.candidates.is_empty() {
                search.popup.cycle(reverse);
            }
            return false;
        }
        if control {
            match key.code {
                KeyCode::Char('a') => search.query.cursor = 0,
                KeyCode::Char('e') => {
                    search.query.cursor = search.query.line.len();
                }
                KeyCode::Char('u') => {
                    search.query.line.drain(..search.query.cursor);
                    search.query.cursor = 0;
                }
                KeyCode::Char('k') => {
                    search.query.line.truncate(search.query.cursor);
                }
                _ => return false,
            }
        } else {
            search.query.edit(key.code);
        }
        search.refresh(&self.editor.history);
        false
    }

    fn update_control(&mut self, key: KeyEvent) {
        let index = match key.code {
            KeyCode::Modifier(ModifierKeyCode::LeftControl) => Some(0),
            KeyCode::Modifier(ModifierKeyCode::RightControl) => Some(1),
            _ => None,
        };
        if let Some(index) = index {
            self.control_keys[index] = key.kind != KeyEventKind::Release;
            self.busy_until = None;
        } else if !key.modifiers.contains(KeyModifiers::CONTROL) {
            // Recover if a release was lost while the terminal lacked focus.
            self.control_keys = [false; 2];
        }
    }

    /// Interrupts active work; returns false when idle so Ctrl-C exits.
    fn cancel(&mut self) -> bool {
        self.invalidate();
        if let Some(cancelled) = &self.listing {
            cancelled.store(true, Ordering::Relaxed);
            self.status =
                "Stopping safe read after the current request…".into();
        } else if self.mode == Mode::Subscribed {
            self.mode = Mode::Busy;
            self.status = "Unsubscribing…".into();
            let _ = self
                .workers
                .execution
                .send(Execution::Run(vec![b"UNSUBSCRIBE".to_vec()]));
        } else if matches!(self.mode, Mode::Busy | Mode::Streaming) {
            self.workers.cancel.notify_one();
            self.mode = Mode::Busy;
            self.status.clear();
            self.busy_until = Some(Instant::now() + BUSY_PROMPT_DELAY);
        } else {
            return false;
        }
        true
    }

    fn help_key(&mut self, code: KeyCode) -> bool {
        let Some(help) = &mut self.help else {
            return false;
        };
        match code {
            KeyCode::Esc | KeyCode::F(1) | KeyCode::Enter => self.help = None,
            KeyCode::PageUp => help.offset = help.offset.saturating_sub(10),
            KeyCode::Up => help.offset = help.offset.saturating_sub(1),
            KeyCode::PageDown => help.offset = help.offset.saturating_add(10),
            KeyCode::Down => help.offset = help.offset.saturating_add(1),
            _ => {
                self.help = None;
                return false;
            }
        }
        true
    }

    fn confirm_key(&mut self, code: KeyCode) -> bool {
        if let Some(candidates) = self.server_candidates.take() {
            if matches!(code, KeyCode::Char('y' | 'Y')) {
                self.show_candidates(candidates, false);
            } else {
                self.invalidate();
            }
            return true;
        }
        if self.pending.confirmation.is_some() {
            if matches!(code, KeyCode::Char('y' | 'Y')) {
                if let Some(args) = self.pending.decide(true) {
                    self.execute(args);
                }
            } else if matches!(
                code,
                KeyCode::Char('n' | 'N') | KeyCode::Enter | KeyCode::Esc
            ) {
                self.pending.decide(false);
                self.status = "Not executed".into();
            }
            return true;
        }
        if self.scan.is_some() {
            match code {
                KeyCode::Char('y' | 'Y') => {
                    if let Some(state) = self.scan.take() {
                        self.status = state.count_description();
                        self.show_candidates(
                            self.quote_candidates(state.names),
                            false,
                        );
                    }
                }
                KeyCode::Char('c' | 'C') => {
                    if let Some(state) = self.scan.take() {
                        if state.complete || state.hard_limit {
                            self.scan = Some(state);
                        } else {
                            self.request_scan(state);
                        }
                    }
                }
                KeyCode::Char('n' | 'N') | KeyCode::Enter | KeyCode::Esc => {
                    self.invalidate();
                }
                _ => {
                    self.invalidate();
                    return false;
                }
            }
            return true;
        }
        false
    }

    fn complete(&mut self, reverse: bool) {
        if let Some(popup) = &mut self.popup {
            popup.cycle(reverse);
            return;
        }
        self.invalidate();
        let ctx = input::context(&self.editor.line, self.editor.cursor);
        self.completion_span = ctx.replace.clone();
        if crate::navigation::completes(&self.editor.line, &ctx) {
            if self.mode == Mode::Ready
                && (crate::navigation::is_connect(&self.editor.line)
                    || ctx.index <= 2)
            {
                self.status =
                    "Looking up servers… Esc or editing cancels".into();
                let _ = self.workers.assistance.send(Assistance::Servers {
                    generation: self.workers.current(),
                    config: self.config.clone(),
                    discover_cluster: self
                        .options
                        .navigation
                        .settings
                        .discover_cluster,
                });
            } else {
                self.server_completions(&[], &self.known_servers.clone());
            }
            return;
        }
        if let Some(pattern) = hints::config_parameter_pattern(&ctx) {
            if self.mode == Mode::Ready {
                self.status = "Looking up configuration parameters…".into();
                let _ = self.workers.assistance.send(Assistance::ConfigNames {
                    generation: self.workers.current(),
                    config: self.config.clone(),
                    pattern,
                });
            } else {
                self.status =
                    "Configuration lookup paused for session state".into();
            }
            return;
        }
        let literals = self.catalog.literals(&ctx);
        if self
            .catalog
            .resolve(&ctx.args)
            .is_some_and(|(command, words)| {
                command.key_position(&ctx, words)
                    || (literals.is_empty() && command.needs_probe(&ctx, words))
            })
        {
            if self.mode == Mode::Ready {
                self.request_scan(Discovery::default());
            } else {
                self.status = "Key discovery paused while the session is busy or stateful".into();
            }
        } else {
            let candidates = literals.iter().map(|v| input::quote(v)).collect();
            self.show_candidates(candidates, true);
        }
    }

    fn request_scan(&mut self, state: Discovery) {
        let ctx = input::context(&self.editor.line, self.editor.cursor);
        let resolved = self.catalog.resolve(&ctx.args);
        let kind =
            resolved.and_then(|(command, _)| hints::key_type(&command.name));
        let probe = resolved.and_then(|(command, words)| {
            (!command.key_position(&ctx, words)
                && command.needs_probe(&ctx, words))
            .then(|| (ctx.args.clone(), ctx.index))
        });
        self.status = "Discovering keys… Esc or editing cancels".into();
        let mut limits = self.options.limits.clone();
        // Each explicit continuation permits another threshold-sized page.
        limits.threshold = limits.threshold.saturating_add(state.names.len());
        let _ = self.workers.assistance.send(Assistance::Scan {
            generation: self.workers.current(),
            config: self.config.clone(),
            prefix: ctx.prefix,
            kind,
            state,
            limits,
            probe,
        });
    }

    fn discovery_result(&mut self, result: Result<Discovery, String>) {
        let state = match result {
            Ok(state) if state.cancelled => return,
            Ok(state) => state,
            Err(message) => {
                self.status = message;
                return;
            }
        };
        self.status = format!("{} {}", state.count_description(), state.notice);
        if state.complete && state.names.len() <= self.options.limits.threshold
        {
            self.show_candidates(self.quote_candidates(state.names), true);
        } else {
            self.status.push_str(if state.complete || state.hard_limit {
                " • Show candidates? [y/N]"
            } else {
                " • [y] show available [c] continue scan [N] cancel"
            });
            self.scan = Some(state);
        }
    }

    fn quote_candidates(
        &self,
        names: std::collections::BTreeSet<Vec<u8>>,
    ) -> Vec<String> {
        let original = &self.editor.line[self.completion_span.clone()];
        names
            .into_iter()
            .map(|name| input::quote_like(&name, original))
            .collect()
    }

    fn show_candidates(&mut self, candidates: Vec<String>, unique: bool) {
        match candidates.len() {
            0 => self.status.push_str(" • No candidates available"),
            1 if unique => {
                self.editor
                    .replace(self.completion_span.clone(), &candidates[0]);
            }
            _ => {
                self.popup = Some(Popup {
                    candidates,
                    selected: 0,
                    span: self.completion_span.clone(),
                });
            }
        }
    }

    fn submit(&mut self, alternate: bool) -> bool {
        let parsed = input::parse(&self.editor.line);
        if let Some(error) = parsed.error {
            self.status = error;
            return false;
        }
        let mut args: Vec<_> =
            parsed.words.into_iter().map(|w| w.bytes).collect();
        if args.is_empty() {
            return false;
        }
        // Local backslash commands are editor controls, not Redis arguments.
        // A leading \xHH is byte-escaped input; parsing already validated it.
        if let Some(local) =
            self.editor.line.split_whitespace().next().filter(|word| {
                word.starts_with('\\') && !word.starts_with("\\x")
            })
        {
            args[0] = local.as_bytes().to_vec();
        }
        if matches!(args[0].as_slice(), b"\\quit" | b"\\q")
            || (args.len() == 1
                && (args[0].eq_ignore_ascii_case(b"QUIT")
                    || args[0].eq_ignore_ascii_case(b"EXIT")))
        {
            return true;
        }
        if args.len() == 1 && args[0].eq_ignore_ascii_case(b"CLEAR") {
            self.invalidate();
            self.editor.remember();
            self.editor.line.clear();
            self.editor.cursor = 0;
            self.output.clear();
            self.clear = true;
            return false;
        }
        if self.mode == Mode::Streaming {
            self.status = "Ctrl-C stops the stream".into();
            return false;
        }
        self.invalidate();
        if matches!(args[0].as_slice(), b"\\connect" | b"\\c") {
            self.connect_command(args);
            return false;
        }
        if self.jump_draft.is_some() {
            self.status =
                "Use \\connect to choose a server, or Esc to restore the draft"
                    .into();
            return false;
        }
        if args[0] == b"\\auth" {
            self.auth_command(&args);
            return false;
        }
        if args[0] == b"\\reconnect" {
            self.mode = Mode::Busy;
            self.status = "Reconnecting…".into();
            self.editor.line.clear();
            self.editor.cursor = 0;
            let _ = self.workers.execution.send(Execution::Reconnect);
            return false;
        }
        if args[0].eq_ignore_ascii_case(b"HELP") || args[0] == b"\\help" {
            self.local_help(&args);
            return false;
        }
        if alternate || self.safe_mode != SafeMode::Off {
            match crate::safe_read::Request::new(&args, self.options.safe_reads)
            {
                Ok(Some(request)) => {
                    self.safe_command(request);
                    return false;
                }
                Err(error) => {
                    self.status = error;
                    return false;
                }
                Ok(None) => {}
            }
        }
        if self.mode == Mode::Ready
            && !self.options.yes
            && args[0].eq_ignore_ascii_case(b"LRANGE")
        {
            self.pending.args = Some(args.clone());
            self.status = "Estimating reply size… Esc cancels".into();
            let _ = self.workers.assistance.send(Assistance::Estimate {
                generation: self.workers.current(),
                config: self.config.clone(),
                args,
            });
        } else {
            self.execute(args);
        }
        false
    }

    fn safe_command(&mut self, request: crate::safe_read::Request) {
        if self.mode != Mode::Ready {
            self.status =
                "Safe reads are unavailable during MULTI, WATCH, or subscriptions"
                    .into();
            return;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.listing = Some(Arc::clone(&cancelled));
        self.start_execution(Execution::Safe { request, cancelled });
        self.status =
            "Safe read… Ctrl-C stops after the current request".into();
    }

    fn connect_command(&mut self, args: Vec<Vec<u8>>) {
        if !matches!(self.mode, Mode::Ready | Mode::Disconnected) {
            self.status =
                "Finish MULTI, WATCH, or subscriptions before switching".into();
            return;
        }
        if args.len() == 1
            || (args.len() == 2
                && matches!(args[1].as_slice(), b"--all" | b"--cluster"))
        {
            self.editor.line.push(' ');
            self.editor.cursor = self.editor.line.len();
            self.complete(false);
            return;
        }
        let Ok(args) = args
            .into_iter()
            .skip(1)
            .map(String::from_utf8)
            .collect::<Result<Vec<_>, _>>()
        else {
            self.status = "Connection targets must be UTF-8".into();
            return;
        };
        self.start_execution(Execution::Connect {
            args,
            navigation: Arc::clone(&self.options.navigation),
        });
        self.restore_jump();
        self.status = "Connecting… Ctrl-C cancels; current connection is retained on failure".into();
    }

    fn auth_command(&mut self, args: &[Vec<u8>]) {
        let action = match args.get(1).map(Vec::as_slice) {
            Some(b"lock") if args.len() == 2 => crate::auth::Action::Lock,
            Some(b"unlock") if args.len() == 2 => crate::auth::Action::Unlock,
            Some(b"passwd") if args.len() == 2 => crate::auth::Action::Passwd,
            _ => {
                self.status = "Usage: \\auth lock|unlock|passwd".into();
                return;
            }
        };
        self.start_execution(Execution::Auth(action));
    }

    fn execute(&mut self, args: Vec<Vec<u8>>) {
        self.start_execution(Execution::Run(args));
    }

    fn start_execution(&mut self, request: Execution) {
        if self.safe_mode == SafeMode::Once
            && matches!(&request, Execution::Run(_) | Execution::Safe { .. })
        {
            self.safe_mode = SafeMode::Off;
        }
        self.editor.remember();
        self.log([format!(
            "{}{}",
            self.options
                .prompt
                .render(&self.config.info, "", false)
                .text,
            if history::persistable(&self.editor.line) {
                self.editor.line.as_str()
            } else {
                "[credential command omitted]"
            }
        )]);
        self.editor.line.clear();
        self.editor.cursor = 0;
        self.mode = Mode::Busy;
        self.status = "Executing… Ctrl-C closes this connection".into();
        self.busy_until = Some(Instant::now() + BUSY_PROMPT_DELAY);
        let _ = self.workers.execution.send(request);
    }

    fn local_help(&mut self, args: &[Vec<u8>]) {
        if args.len() == 1 {
            self.help = Some(Help {
                lines: self.editor_help(),
                offset: 0,
            });
        } else if args[1].starts_with(b"@") {
            let group =
                String::from_utf8_lossy(&args[1][1..]).to_ascii_lowercase();
            let lines = self
                .catalog
                .commands
                .values()
                .filter(|c| c.docs["group"].as_str() == Some(group.as_str()))
                .map(|c| format!("{} {}", c.name, c.grammar.syntax))
                .collect::<Vec<_>>();
            self.log(lines);
        } else {
            let line = args[1..]
                .iter()
                .map(|a| input::quote(a))
                .collect::<Vec<_>>()
                .join(" ");
            self.log(self.catalog.help(&input::context(&line, line.len())));
        }
        self.editor.line.clear();
        self.editor.cursor = 0;
    }

    fn show_editor_help(&mut self) {
        let ctx = input::context(&self.editor.line, self.editor.cursor);
        let mut lines = self.editor_help();
        if !self.editor.line.trim().is_empty() {
            let mut command = self.catalog.help(&ctx);
            command.push(String::new());
            command.extend(lines);
            lines = command;
        }
        self.popup = None;
        self.help = Some(Help { lines, offset: 0 });
    }

    fn editor_help(&self) -> Vec<String> {
        let state = match self.mode {
            Mode::Ready | Mode::Stateful => "Connected",
            Mode::Busy => "Busy",
            Mode::Streaming => "Streaming",
            Mode::Subscribed => "Subscribed",
            Mode::Disconnected => "Disconnected",
        };
        let prefix = self.options.alternate_prefix.to_ascii_uppercase();
        vec![
            format!("{state} • {} commands • database {}",
                self.catalog.commands.len(), self.config.info.redis_settings().db()),
            "HELP command: full command help; HELP @group: command list".into(),
            "Tab / Shift-Tab: cycle; Enter: accept candidate (press again to execute)".into(),
            format!("Ctrl+{prefix}, s / S: toggle safe mode for one command / until toggled off"),
            format!("Ctrl+{prefix}, s, Enter (or Ctrl+Enter): safe KEYS, set/hash reads, and list/sorted-set rank ranges; Ctrl-C stops without disconnecting"),
            format!("Safe reads: native replies up to {} items; batches of {} above that (SCAN COUNT is a hint)", self.options.safe_reads.threshold, self.options.safe_reads.batch_size),
            format!("Ctrl+{prefix}, {}: choose a server; Esc restores the draft", self.options.navigation.settings.shortcut),
            "\\connect (or \\c) [--all|--cluster] name|host:port|host port|-: switch server; - goes back".into(),
            "Ctrl-C while subscribed: UNSUBSCRIBE from all ordinary channels; keep the connection".into(),
            "Ctrl-R: fuzzy history search; 'term: exact substring; Enter: recall; Esc/Ctrl-C: restore draft".into(),
            "Esc: cancel completion; arrows / Ctrl-A/E/U/K: edit; Up/Down: history".into(),
            "F1: command and editor help; PgUp/PgDn: scroll help; Ctrl-D or \\quit: exit".into(),
            "CLEAR or Ctrl-L: clear the screen; terminal scrollback retains output".into(),
            "\\auth lock|unlock|passwd: manage the encrypted credential store".into(),
            "\\reconnect: new connection and refreshed metadata; Ctrl-C: close active connection, or exit when idle".into(),
        ]
    }

    fn draw(
        &mut self,
        screen: &mut Screen,
        out: &mut impl Write,
        (width, height): (u16, u16),
    ) -> io::Result<()> {
        if width == 0 || height == 0 {
            return Ok(());
        }
        // Stdout is line buffered: writing replies directly can flush a
        // redraw halfway through. Build the complete frame before emitting it.
        let mut frame = Vec::new();
        self.draw_frame(screen, &mut frame, (width, height))?;
        out.write_all(&frame)?;
        out.flush()
    }

    fn input_prompt(&self) -> Rendered {
        let indicator = if self.prefix_pending {
            "[Prefix]"
        } else if self.safe_mode != SafeMode::Off {
            "[safe]"
        } else if self.control_keys.contains(&true) {
            "[Ctrl]"
        } else {
            ""
        };
        let italic = !self.prefix_pending && self.safe_mode == SafeMode::Sticky;
        if self.history_search.is_some() {
            return Rendered {
                text: format!("history{indicator}> "),
                styles: if italic {
                    vec![
                        (0..7, Color::Reset, false),
                        (7..7 + indicator.len(), Color::Reset, true),
                    ]
                } else {
                    vec![]
                },
            };
        }
        self.options
            .prompt
            .render(&self.config.info, indicator, italic)
    }

    fn draw_frame(
        &mut self,
        screen: &mut Screen,
        out: &mut impl Write,
        (width, height): (u16, u16),
    ) -> io::Result<()> {
        let width = usize::from(width.saturating_sub(1).max(1));
        screen.row = screen.row.min(height - 1);
        queue!(out, BeginSynchronizedUpdate, cursor::Hide)?;
        if self.clear {
            queue!(out, ResetColor, Clear(ClearType::All))?;
            screen.row = 0;
            self.clear = false;
        }
        screen.write_output(out, self.output.drain(..), width, height)?;
        if self.busy_until.is_some() || self.mode == Mode::Streaming {
            // Like a shell, leave the cursor below the submitted command so a
            // quick reply never follows a transient prompt and busy status.
            return queue!(
                out,
                cursor::MoveTo(0, screen.row),
                cursor::Show,
                EndSynchronizedUpdate
            );
        }
        let search = self.history_search.as_ref();
        let editor = search.map_or(&self.editor, |search| &search.query);
        let popup =
            search.map_or(self.popup.as_ref(), |search| Some(&search.popup));
        let search_status = search.map(HistorySearch::status);
        let status_text = search_status.as_ref().unwrap_or(&self.status);
        let prompt = self.input_prompt();
        let inline_status = editor.line.is_empty()
            && popup.is_none()
            && self.help.is_none()
            && safe_display_width(status_text)
                <= width.saturating_sub(display_width(&prompt.text));
        let available = usize::from(height - 1);
        let status = if status_text.is_empty() || inline_status {
            Vec::new()
        } else {
            wrap(status_text, width)
                .into_iter()
                .take(available)
                .collect()
        };
        let panel_available = available.saturating_sub(status.len());
        let panel_rows = if width < 4 || panel_available < 3 {
            0
        } else if let Some(help) = &mut self.help {
            let count = help.lines(width - 4).len();
            let rows = count.min(12).min(panel_available - 2);
            help.offset = help.offset.min(count.saturating_sub(rows));
            rows + 2
        } else {
            popup.map_or(0, |popup| {
                popup.candidates.len().min(8).min(panel_available - 2) + 2
            })
        };
        screen.reserve(out, 1 + status.len() + panel_rows, height)?;
        let input_row = usize::from(screen.row);
        let (line, column, start) = viewport(
            &format!("{}{}", prompt.text, editor.line),
            prompt.text.len() + editor.cursor,
            width,
        );
        draw_input(out, input_row, &line, start, &prompt)?;
        let (hint, color) = self.inline_hint(
            search.is_some(),
            inline_status,
            status_text,
            editor,
        );
        let used = display_width(&line);
        let hint = fit(&safe(&hint), width.saturating_sub(used));
        queue!(out, SetForegroundColor(color), Print(&hint), ResetColor)?;
        self.draw_size_hint(out, used + display_width(&hint), width)?;
        let panel_row = input_row + 1 + status.len();
        if let Some(help) = &self.help {
            help.draw(out, panel_row, width, panel_rows)?;
        } else if let Some(popup) = popup {
            let anchor = if search.is_some() {
                0
            } else {
                let start = popup.span.start.min(editor.cursor);
                column.saturating_sub(safe_display_width(
                    &editor.line[start..editor.cursor],
                ))
            };
            popup.draw(out, anchor, panel_row, width, panel_rows)?;
        }
        for (offset, line) in status.iter().enumerate() {
            draw_line(out, input_row + 1 + offset, line, Color::Green)?;
        }
        queue!(
            out,
            ResetColor,
            cursor::MoveTo(
                u16::try_from(column).unwrap_or(0),
                u16::try_from(input_row).unwrap_or(0)
            ),
            cursor::Show,
            EndSynchronizedUpdate
        )
    }

    fn inline_hint(
        &self,
        searching: bool,
        inline_status: bool,
        status_text: &str,
        editor: &Editor,
    ) -> (String, Color) {
        if searching {
            return (String::new(), self.options.theme.inline_hint);
        }
        if inline_status {
            return (status_text.to_owned(), self.options.theme.inline_hint);
        }
        self.catalog
            .inline_hint_with_command(&editor.line, editor.cursor)
            .map_or_else(
                || (String::new(), self.options.theme.inline_hint),
                |(command, hint)| {
                    (hint, self.options.theme.hint_color(&command.name))
                },
            )
    }

    /// Accented `[N members]` after the argument hint, for the current line.
    fn draw_size_hint(
        &self,
        out: &mut impl Write,
        used: usize,
        width: usize,
    ) -> io::Result<()> {
        let Some((line, size)) = &self.size_hint else {
            return Ok(());
        };
        // Empty lines never have one, so inline status cannot collide.
        if !self.options.size_hints
            || self.mode != Mode::Ready
            || self.history_search.is_some()
            || *line != self.editor.line
            || self.editor.cursor != line.len()
        {
            return Ok(());
        }
        let color = if size.count >= self.options.size_hint_threshold {
            self.options.theme.size_hint_warning
        } else {
            self.options.theme.size_hint
        };
        let size = fit(&format!(" {}", size.label), width.saturating_sub(used));
        queue!(
            out,
            SetForegroundColor(color),
            SetAttribute(Attribute::Italic),
            Print(size),
            SetAttribute(Attribute::NoItalic),
            ResetColor
        )
    }
}
