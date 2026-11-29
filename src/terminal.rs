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
        KeyEventState, KeyModifiers, ModifierKeyCode,
    },
    execute, queue,
    style::{
        Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor,
        SetForegroundColor,
    },
    terminal::{
        self, BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate,
    },
};
use unicode_width::UnicodeWidthChar;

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

struct Screen {
    row: u16,
}
impl Screen {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let (column, row) = match cursor::position() {
            Ok(position) => position,
            Err(error) => {
                let _ = terminal::disable_raw_mode();
                return Err(error);
            }
        };
        let mut screen = Self { row };
        // Preserve any unterminated shell output before starting our prompt.
        if column != 0 {
            execute!(io::stdout(), Print("\r\n"))?;
            screen.row = (row + 1).min(terminal::size()?.1.saturating_sub(1));
        }
        execute!(
            io::stdout(),
            event::EnableBracketedPaste,
            event::EnableFocusChange,
            event::PushKeyboardEnhancementFlags(
                event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | event::KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                    // All-keys mode reports base keys; without alternates,
                    // Shift+a would arrive as `a` and Shift+2 as `2`.
                    | event::KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                    | event::KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
            )
        )?;
        Ok(screen)
    }

    fn clear_input(&self, out: &mut impl Write) -> io::Result<()> {
        queue!(
            out,
            ResetColor,
            cursor::MoveTo(0, self.row),
            Clear(ClearType::FromCursorDown)
        )
    }

    fn write_output(
        &mut self,
        out: &mut impl Write,
        lines: impl IntoIterator<Item = (String, bool)>,
        width: usize,
        height: u16,
    ) -> io::Result<()> {
        self.clear_input(out)?;
        for (text, bold) in lines {
            if bold {
                queue!(out, SetAttribute(Attribute::Bold))?;
            }
            for line in wrap(&text, width) {
                queue!(out, Print(fit(&line, width)), Print("\r\n"))?;
                self.row = (self.row + 1).min(height.saturating_sub(1));
            }
            if bold {
                queue!(out, SetAttribute(Attribute::NormalIntensity))?;
            }
        }
        Ok(())
    }

    /// Make room below the prompt only when assistance is visible. Newlines
    /// scroll real output into terminal scrollback without overwriting it.
    fn reserve(
        &mut self,
        out: &mut impl Write,
        rows: usize,
        height: u16,
    ) -> io::Result<()> {
        let rows = u16::try_from(rows).unwrap_or(height).min(height);
        let scroll = (self.row + rows).saturating_sub(height);
        if scroll > 0 {
            queue!(out, cursor::MoveTo(0, height.saturating_sub(1)))?;
            for _ in 0..scroll {
                queue!(out, Print("\r\n"))?;
            }
            self.row -= scroll;
        }
        Ok(())
    }
}
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            ResetColor,
            cursor::MoveTo(0, self.row),
            Clear(ClearType::FromCursorDown),
            cursor::Show,
            event::PopKeyboardEnhancementFlags,
            event::DisableFocusChange,
            event::DisableBracketedPaste
        );
        let _ = terminal::disable_raw_mode();
    }
}

#[derive(Default)]
struct Editor {
    line: String,
    cursor: usize,
    history: VecDeque<String>,
    history_store: Option<history::Store>,
    history_index: Option<usize>,
    draft: String,
}

impl Editor {
    fn insert(&mut self, text: &str) {
        self.line.insert_str(self.cursor, text);
        self.cursor += text.len();
    }
    fn replace(&mut self, span: Range<usize>, text: &str) {
        self.line.replace_range(span.clone(), text);
        self.cursor = span.start + text.len();
    }
    fn left(&mut self) {
        self.cursor = self.line[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
    }
    fn right(&mut self) {
        self.cursor += self.line[self.cursor..]
            .chars()
            .next()
            .map_or(0, char::len_utf8);
    }
    fn edit(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char(c) => self.insert(&c.to_string()),
            KeyCode::Left => self.left(),
            KeyCode::Right => self.right(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.line.len(),
            KeyCode::Up => self.history(true),
            KeyCode::Down => self.history(false),
            KeyCode::Backspace if self.cursor > 0 => {
                let end = self.cursor;
                self.left();
                self.line.drain(self.cursor..end);
            }
            KeyCode::Delete if self.cursor < self.line.len() => {
                self.line.remove(self.cursor);
            }
            _ => {}
        }
    }

    fn remember(&mut self) {
        if history::persistable(&self.line)
            && self.history.back() != Some(&self.line)
        {
            self.history.push_back(self.line.clone());
            if let Some(store) = &mut self.history_store {
                store.remember(&self.line);
            }
        }
        if self.history.len() > history::LIMIT {
            self.history.pop_front();
        }
        self.history_index = None;
    }
    fn history(&mut self, up: bool) {
        if self.history.is_empty() {
            return;
        }
        if self.history_index.is_none() {
            self.draft.clone_from(&self.line);
        }
        let index = self.history_index.unwrap_or(self.history.len());
        let index = if up {
            index.saturating_sub(1)
        } else {
            (index + 1).min(self.history.len())
        };
        self.line = self.history.get(index).unwrap_or(&self.draft).clone();
        self.history_index = (index < self.history.len()).then_some(index);
        self.cursor = self.line.len();
    }
}

struct HistorySearch {
    query: Editor,
    popup: Popup,
}

impl HistorySearch {
    fn status(&self) -> String {
        format!(
            "{} matches • Ctrl-R/↓ next • ↑ previous • Enter recall • Esc/Ctrl-C cancel • 'term exact",
            self.popup.candidates.len()
        )
    }

    fn refresh(&mut self, history: &VecDeque<String>) {
        self.popup.candidates = history::search(history, &self.query.line);
        self.popup.selected = 0;
    }
}

struct Popup {
    candidates: Vec<String>,
    selected: usize,
    span: Range<usize>,
}

impl Popup {
    const fn cycle(&mut self, reverse: bool) {
        let len = self.candidates.len();
        self.selected = if reverse {
            (self.selected + len - 1) % len
        } else {
            (self.selected + 1) % len
        };
    }
    fn accept(self, editor: &mut Editor) {
        editor.replace(self.span, &self.candidates[self.selected]);
    }

    fn layout(
        &self,
        anchor: usize,
        row: usize,
        screen_width: usize,
        available: usize,
    ) -> PopupLayout {
        let rows = self
            .candidates
            .len()
            .min(8)
            .min(available.saturating_sub(2));
        let longest = self
            .candidates
            .iter()
            .map(|s| display_width(&safe(s)))
            .max()
            .unwrap_or(0);
        let width = (longest + 4).max(14).min(screen_width);
        PopupLayout {
            x: anchor.min(screen_width.saturating_sub(width)),
            y: row,
            width,
            rows,
            first: self
                .selected
                .saturating_sub(rows / 2)
                .min(self.candidates.len().saturating_sub(rows)),
        }
    }

    fn draw(
        &self,
        out: &mut impl Write,
        anchor: usize,
        row: usize,
        screen_width: usize,
        available: usize,
    ) -> io::Result<()> {
        let area = self.layout(anchor, row, screen_width, available);
        if area.rows == 0 || area.width < 4 {
            return Ok(());
        }
        let title =
            format!(" {}/{} ", self.selected + 1, self.candidates.len());
        let title = fit(&title, area.width - 2);
        let border = format!(
            "┌{title}{}┐",
            "─".repeat(area.width - 2 - display_width(&title))
        );
        popup_line(out, area.x, area.y, &border, false)?;
        for offset in 0..area.rows {
            let index = area.first + offset;
            let label = fit(&safe(&self.candidates[index]), area.width - 4);
            let padding = " ".repeat(area.width - 4 - display_width(&label));
            popup_line(
                out,
                area.x,
                area.y + offset + 1,
                &format!("│ {label}{padding} │"),
                index == self.selected,
            )?;
        }
        popup_line(
            out,
            area.x,
            area.y + area.rows + 1,
            &format!("└{}┘", "─".repeat(area.width - 2)),
            false,
        )?;
        queue!(out, ResetColor)
    }
}

#[derive(Debug)]
struct PopupLayout {
    x: usize,
    y: usize,
    width: usize,
    rows: usize,
    first: usize,
}

struct Help {
    lines: Vec<String>,
    offset: usize,
}

impl Help {
    fn lines(&self, width: usize) -> Vec<String> {
        self.lines
            .iter()
            .flat_map(|line| wrap(line, width))
            .collect()
    }

    fn draw(
        &self,
        out: &mut impl Write,
        row: usize,
        width: usize,
        available: usize,
    ) -> io::Result<()> {
        if width < 4 || available < 3 {
            return Ok(());
        }
        let lines = self.lines(width - 4);
        let rows = lines.len().min(12).min(available - 2);
        let first = self.offset.min(lines.len().saturating_sub(rows));
        let title = fit(
            &format!(
                " Help {}/{} • F1/Esc close • PgUp/PgDn ",
                first + 1,
                lines.len()
            ),
            width - 2,
        );
        popup_line(
            out,
            0,
            row,
            &format!(
                "┌{title}{}┐",
                "─".repeat(width - 2 - display_width(&title))
            ),
            false,
        )?;
        for (index, line) in lines[first..first + rows].iter().enumerate() {
            let line = fit(line, width - 4);
            popup_line(
                out,
                0,
                row + index + 1,
                &format!(
                    "│ {line}{} │",
                    " ".repeat(width - 4 - display_width(&line))
                ),
                false,
            )?;
        }
        popup_line(
            out,
            0,
            row + rows + 1,
            &format!("└{}┘", "─".repeat(width - 2)),
            false,
        )?;
        queue!(out, ResetColor)
    }
}

fn popup_line(
    out: &mut impl Write,
    x: usize,
    y: usize,
    text: &str,
    selected: bool,
) -> io::Result<()> {
    queue!(
        out,
        cursor::MoveTo(
            u16::try_from(x).unwrap_or(0),
            u16::try_from(y).unwrap_or(0)
        ),
        SetBackgroundColor(if selected {
            Color::DarkCyan
        } else {
            Color::DarkGrey
        }),
        SetForegroundColor(Color::White),
        Print(text)
    )
}

#[derive(Default)]
struct Pending {
    args: Option<Vec<Vec<u8>>>,
    confirmation: Option<u64>,
}

impl Pending {
    fn decide(&mut self, yes: bool) -> Option<Vec<Vec<u8>>> {
        self.confirmation = None;
        let args = self.args.take();
        if yes { args } else { None }
    }
}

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
        dirty |= app.tick(Instant::now());
        app.request_size_hint(Instant::now());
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
            if cancelled.load(Ordering::Relaxed) || !lines.is_empty() {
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
        let kind = self
            .catalog
            .resolve(&ctx.args)
            .and_then(|(command, _)| hints::key_type(&command.name));
        let probe =
            self.catalog
                .resolve(&ctx.args)
                .and_then(|(command, words)| {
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
        vec![
            format!("{state} • {} commands • database {}",
                self.catalog.commands.len(), self.config.info.redis_settings().db()),
            "HELP command: full command help; HELP @group: command list".into(),
            "Tab / Shift-Tab: cycle; Enter: accept candidate (press again to execute)".into(),
            format!("Ctrl+{}, s / S: toggle safe mode for one command / until toggled off",
                self.options.alternate_prefix.to_ascii_uppercase()),
            format!("Ctrl+{}, s, Enter (or Ctrl+Enter): safe KEYS, set/hash reads, and list/sorted-set rank ranges; Ctrl-C stops without disconnecting",
                self.options.alternate_prefix.to_ascii_uppercase()),
            format!("Safe reads: native replies up to {} items; batches of {} above that (SCAN COUNT is a hint)", self.options.safe_reads.threshold, self.options.safe_reads.batch_size),
            format!("Ctrl+{}, {}: choose a server; Esc restores the draft", self.options.alternate_prefix.to_ascii_uppercase(), self.options.navigation.settings.shortcut),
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

    fn hint_color(&self, line: &str) -> Color {
        let args = input::parse(line)
            .words
            .into_iter()
            .map(|word| word.bytes)
            .collect::<Vec<_>>();
        self.catalog
            .resolve(&args)
            .map_or(self.options.theme.inline_hint, |(command, _)| {
                self.options.theme.hint_color(&command.name)
            })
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
            && display_width(&safe(status_text))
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
        let hint = if search.is_some() {
            String::new()
        } else if inline_status {
            status_text.clone()
        } else {
            self.catalog.inline_hint(&editor.line, editor.cursor)
        };
        let used = display_width(&line);
        let hint = fit(&safe(&hint), width.saturating_sub(used));
        let color = self.hint_color(&editor.line);
        queue!(out, SetForegroundColor(color), Print(&hint), ResetColor)?;
        self.draw_size_hint(out, used + display_width(&hint), width)?;
        let panel_row = input_row + 1 + status.len();
        if let Some(help) = &self.help {
            help.draw(out, panel_row, width, panel_rows)?;
        } else if let Some(popup) = popup {
            let anchor = if search.is_some() {
                0
            } else {
                column.saturating_sub(display_width(&safe(
                    &editor.line[popup.span.start..editor.cursor],
                )))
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

/// With all keys reported as escape codes, the terminal sends the base key and
/// a Caps Lock flag rather than the typed character.
fn apply_caps_lock(mut key: KeyEvent) -> KeyEvent {
    if key.state.contains(KeyEventState::CAPS_LOCK)
        && !key.modifiers.contains(KeyModifiers::CONTROL)
        && let KeyCode::Char(c) = key.code
    {
        key.code = KeyCode::Char(c.to_uppercase().next().unwrap_or(c));
    }
    key
}

fn draw_input(
    out: &mut impl Write,
    row: usize,
    line: &str,
    start: usize,
    prompt: &Rendered,
) -> io::Result<()> {
    queue!(out, cursor::MoveTo(0, u16::try_from(row).unwrap_or(0)))?;
    let mut printed = 0;
    for (range, color, italic) in &prompt.styles {
        let end = range.end.saturating_sub(start).min(line.len());
        if end > printed {
            queue!(out, SetForegroundColor(*color))?;
            if *italic {
                queue!(out, SetAttribute(Attribute::Italic))?;
            }
            queue!(out, Print(&line[printed..end]))?;
            if *italic {
                queue!(out, SetAttribute(Attribute::NoItalic))?;
            }
            printed = end;
        }
    }
    // Prompt styles must never leak into the command or its inline hint.
    queue!(
        out,
        SetForegroundColor(Color::White),
        Print(&line[printed..])
    )
}

fn display_width(text: &str) -> usize {
    text.chars().map(|c| c.width().unwrap_or(0)).sum()
}

/// Clip without wrapping or splitting a Unicode character.
fn fit(text: &str, width: usize) -> String {
    let mut used = 0;
    text.chars()
        .take_while(|c| {
            used += c.width().unwrap_or(0);
            used <= width
        })
        .collect()
}

fn draw_line(
    out: &mut impl Write,
    row: usize,
    line: &str,
    color: Color,
) -> io::Result<()> {
    queue!(
        out,
        cursor::MoveTo(0, u16::try_from(row).unwrap_or(0)),
        SetForegroundColor(color),
        Print(line)
    )
}

fn safe(text: &str) -> String {
    input::escape_controls(text)
}

fn truncate(text: &str, width: usize) -> String {
    wrap(text, width).into_iter().next().unwrap_or_default()
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut result = vec![String::new()];
    let mut used = 0;
    for c in safe(text).chars() {
        let size = c.width().unwrap_or(0);
        if used + size > width && used > 0 {
            result.push(String::new());
            used = 0;
        }
        if let Some(line) = result.last_mut() {
            line.push(c);
        }
        used += size;
    }
    result
}

fn viewport(line: &str, cursor: usize, width: usize) -> (String, usize, usize) {
    let mut start = 0;
    let mut column: usize = display_width(&safe(&line[..cursor]));
    for (index, c) in line[..cursor].char_indices() {
        if column < width {
            break;
        }
        column = column.saturating_sub(display_width(&safe(&c.to_string())));
        start = index + c.len_utf8();
    }
    (truncate(&line[start..], width), column, start)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prompt_uses_user_endpoint_and_nonzero_database_without_password() {
        use redis::IntoConnectionInfo;

        for (url, expected) in [
            ("redis://127.0.0.1", "default@127.0.0.1:6379> "),
            ("redis://127.0.0.1:7000", "default@127.0.0.1:7000> "),
            ("redis://localhost:7000/12", "default@localhost:7000[12]> "),
            ("redis://:secret@localhost", "default@localhost:6379> "),
            (
                "rediss://alice:secret@redis.example:6380/2",
                "alice@redis.example:6380[2]> ",
            ),
        ] {
            assert_eq!(
                Prompt::try_from("{user}@{address}{database}> ".to_owned())
                    .unwrap()
                    .render(&url.into_connection_info().unwrap(), "", false)
                    .text,
                expected
            );
        }
        let socket = redis::ConnectionAddr::Unix("/tmp/redis.sock".into())
            .into_connection_info()
            .unwrap();
        assert_eq!(
            Prompt::try_from("{user}@{address}{database}> ".to_owned())
                .unwrap()
                .render(&socket, "", false)
                .text,
            "default@/tmp/redis.sock> "
        );
    }

    #[test]
    fn colored_prompt_clipping_keeps_width_and_resets_before_input() {
        use redis::IntoConnectionInfo;
        let info = "redis://localhost".into_connection_info().unwrap();
        #[expect(
            clippy::literal_string_with_formatting_args,
            reason = "these placeholders are parsed by Prompt, not format!"
        )]
        let template = "{color:cyan}你{color:green}❯ ";
        let prompt = Prompt::try_from(template.to_owned())
            .unwrap()
            .render(&info, "", false);
        let text = format!("{}abcd", prompt.text);
        for (width, expected, expected_column, expected_color) in [
            (9, "你❯ abcd", 8, Color::Cyan),
            (8, "❯ abcd", 6, Color::Green),
            (6, " abcd", 5, Color::Green),
            (4, "bcd", 3, Color::White),
        ] {
            let (line, column, start) = viewport(&text, text.len(), width);
            assert_eq!(line, expected);
            assert_eq!(column, expected_column);
            let mut out = Vec::new();
            draw_input(&mut out, 0, &line, start, &prompt).unwrap();
            let out = String::from_utf8(out).unwrap();
            assert!(out.starts_with(&format!(
                "{}{}",
                cursor::MoveTo(0, 0),
                SetForegroundColor(expected_color)
            )));
            assert!(out.ends_with(&format!(
                "{}{}",
                SetForegroundColor(Color::White),
                if width == 4 { "bcd" } else { "abcd" }
            )));
        }
    }

    #[test]
    fn empty_and_short_custom_prompts_handle_ctrl_and_transcript() {
        for template in ["", "❯", "{ctrl}"] {
            let (mut app, _executed) = test_app();
            app.options.prompt = Prompt::try_from(template.to_owned()).unwrap();
            app.control_keys = [true, false];
            let expected = if template == "{ctrl}" {
                "[Ctrl]"
            } else {
                template
            };
            assert_eq!(app.input_prompt().text, expected);
            let mut screen = std::mem::ManuallyDrop::new(Screen { row: 0 });
            for size in [(1, 1), (4, 2), (80, 24)] {
                app.draw(&mut screen, &mut Vec::new(), size).unwrap();
            }
            app.start_execution(Execution::Run(vec![
                b"GET".to_vec(),
                b"a".to_vec(),
            ]));
            assert_eq!(
                app.output.back().unwrap().0,
                if template == "{ctrl}" {
                    "GET a".into()
                } else {
                    format!("{template}GET a")
                }
            );
        }
    }

    #[test]
    fn unicode_clipping() {
        assert_eq!(fit("你好abcdef", 5), "你好a");
        assert_eq!(fit("key start stop", 0), "");
    }

    #[test]
    fn popup_fits_below_input_and_scrolls_with_selection() {
        let popup = Popup {
            candidates: (0..30).map(|n| format!("列表:{n}")).collect(),
            selected: 29,
            span: 0..0,
        };
        for (anchor, row, width) in [(12, 20, 80), (19, 5, 20), (2, 2, 4)] {
            let area = popup.layout(anchor, row, width, 10);
            assert!(area.x + area.width <= width);
            assert_eq!(area.y, row);
            assert!(area.rows + 2 <= 10);
            if area.rows > 0 {
                assert!(area.first <= popup.selected);
                assert!(popup.selected < area.first + area.rows);
            }
        }
        let area = popup.layout(12, 20, 80, 10);
        assert_eq!(area.x, 12);
        assert_eq!(area.rows, 8);
        let mut rendered = Vec::new();
        popup.draw(&mut rendered, 12, 20, 80, 10).unwrap();
        let rendered = String::from_utf8(rendered).unwrap();
        assert!(rendered.contains("┌ 30/30 "));
        assert!(rendered.contains("列表:29"));
    }
    #[test]
    fn accepting_popup_only_changes_input_and_preserves_suffix() {
        let mut editor = Editor {
            line: "LRANGE li 0 -1".into(),
            cursor: 9,
            ..Editor::default()
        };
        let mut popup = Popup {
            candidates: vec!["list:a".into(), "list:b".into()],
            selected: 0,
            span: 7..9,
        };
        popup.cycle(true);
        popup.accept(&mut editor);
        assert_eq!(editor.line, "LRANGE list:b 0 -1");
        assert_eq!(editor.cursor, 13);
    }
    #[test]
    fn declining_confirmation_never_returns_a_command() {
        let mut pending = Pending {
            args: Some(vec![b"LRANGE".to_vec()]),
            confirmation: Some(1_000_000),
        };
        assert!(pending.decide(false).is_none());
        assert!(pending.args.is_none());
        assert!(pending.decide(true).is_none());
    }
    #[test]
    fn utf8_editing_viewport_and_terminal_escape_safety() {
        let mut editor = Editor::default();
        editor.insert("你好 key");
        editor.left();
        editor.insert("é");
        assert_eq!(editor.line, "你好 keéy");
        let (line, column, _) = viewport("你好abcdef", 12, 6);
        assert!(column < 6);
        assert_ne!(line, "");
        assert!(!safe("a\x1b[2J").contains('\x1b'));
    }

    #[test]
    fn server_shortcut_restores_draft_and_respects_session_guards() {
        let (mut app, mut executed) = test_app();
        Arc::get_mut(&mut app.options.navigation)
            .unwrap()
            .settings
            .shortcut = 'j';
        app.editor.cursor = 3;
        let prefix = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
        let jump = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
        app.on_key(prefix);
        app.on_key(jump);
        assert_eq!(app.editor.line, "\\connect ");
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.editor.line, "GET a");
        assert_eq!(app.editor.cursor, 3);
        assert!(executed.try_recv().is_err());
        for mode in [Mode::Stateful, Mode::Subscribed] {
            app.mode = mode;
            app.on_key(prefix);
            app.on_key(jump);
            assert!(app.jump_draft.is_none());
            assert_eq!(app.editor.line, "GET a");
            assert!(executed.try_recv().is_err());
        }
        app.mode = Mode::Ready;
        app.on_key(prefix);
        app.on_key(jump);
        app.editor.insert("host 7000");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.editor.line, "GET a");
        assert_eq!(app.editor.cursor, 3);
        let Execution::Connect { args, .. } = executed.try_recv().unwrap()
        else {
            panic!("expected switch")
        };
        assert_eq!(args, ["host", "7000"]);
    }

    #[test]
    fn local_connect_never_sends_to_redis_and_blocks_stateful_switches() {
        for command in
            ["\\connect 'qa instance'", "\\c host 7001", "\\connect -"]
        {
            let (mut app, mut executed) = test_app();
            app.editor.line = command.into();
            app.editor.cursor = command.len();
            assert!(!app.submit(false));
            assert!(matches!(
                executed.try_recv().unwrap(),
                Execution::Connect { .. }
            ));
        }
        for mode in [Mode::Stateful, Mode::Subscribed] {
            let (mut app, mut executed) = test_app();
            app.mode = mode;
            app.editor.line = "\\connect qa".into();
            app.editor.cursor = app.editor.line.len();
            app.submit(false);
            assert!(executed.try_recv().is_err());
            assert_eq!(app.editor.line, "\\connect qa");
        }
    }

    #[test]
    fn server_completion_preserves_quoting_suffix_and_never_executes() {
        let (mut app, mut executed) = test_app();
        app.editor.line = "MIGRATE 'ho' 7001 '' 0 5000 KEYS key".into();
        app.editor.cursor = "MIGRATE 'ho".len();
        app.complete(false);
        app.on_worker(Event::Servers {
            generation: app.workers.current(),
            peers: vec![
                crate::navigation::Endpoint::parse("host:7001").unwrap(),
            ],
            known: Vec::new(),
        });
        assert_eq!(app.editor.line, "MIGRATE 'host' 7001 '' 0 5000 KEYS key");
        assert!(executed.try_recv().is_err());
        app.editor.line = "\\connect ".into();
        app.editor.cursor = app.editor.line.len();
        app.complete(false);
        app.on_worker(Event::Servers {
            generation: app.workers.current(),
            peers: vec![
                crate::navigation::Endpoint::parse("host:7001").unwrap(),
                crate::navigation::Endpoint::parse("host:7002").unwrap(),
            ],
            known: Vec::new(),
        });
        assert!(app.popup.is_some());
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(executed.try_recv().is_err());
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            executed.try_recv().unwrap(),
            Execution::Connect { .. }
        ));
    }

    #[test]
    fn server_lists_confirm_threshold_and_discard_stale_results() {
        let (mut app, mut executed) = test_app();
        app.editor.line = "MIGRATE ".into();
        app.editor.cursor = app.editor.line.len();
        app.options.limits.threshold = 1;
        let peers = vec![
            crate::navigation::Endpoint::parse("a:7000").unwrap(),
            crate::navigation::Endpoint::parse("b:7000").unwrap(),
        ];
        app.complete(false);
        app.on_worker(Event::Servers {
            generation: app.workers.current(),
            peers: peers.clone(),
            known: Vec::new(),
        });
        assert!(app.server_candidates.is_some());
        assert!(app.popup.is_none());
        app.on_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert_eq!(app.editor.line, "MIGRATE ");
        app.complete(false);
        app.on_worker(Event::Servers {
            generation: app.workers.current(),
            peers: peers.clone(),
            known: Vec::new(),
        });
        app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(app.popup.is_some());
        let stale = app.workers.current();
        app.on_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE));
        app.on_worker(Event::Servers {
            generation: stale,
            peers,
            known: Vec::new(),
        });
        assert!(app.popup.is_none());
        assert_eq!(app.editor.line, "MIGRATE z");
        assert!(executed.try_recv().is_err());
    }

    fn test_app() -> (App, tokio::sync::mpsc::UnboundedReceiver<Execution>) {
        use redis::IntoConnectionInfo;
        use std::sync::{Arc, atomic::AtomicU64, mpsc};
        let (execution, executed) = tokio::sync::mpsc::unbounded_channel();
        let (assistance, _assisted) = mpsc::channel();
        let (_events, events) = mpsc::channel();
        let app = App {
            editor: Editor {
                line: "GET a".into(),
                cursor: 5,
                ..Editor::default()
            },
            catalog: Catalog::bundled(),
            workers: Workers {
                execution,
                assistance,
                events,
                generation: Arc::new(AtomicU64::new(0)),
                cancel: Arc::new(tokio::sync::Notify::new()),
            },
            config: Config {
                auth_store: None,
                binary_auth: false,
                tls: None,
                info: ("localhost", 6379).into_connection_info().unwrap(),
                timeout: Duration::from_secs(1),
                connect_timeout: Some(Duration::from_secs(1)),
                name: None,
                cluster: crate::session::ClusterMode::Auto,
                output: crate::output::Options::default(),
                show_pushes: false,
            },
            client_id: None,
            mode: Mode::Ready,
            output: VecDeque::new(),
            clear: false,
            status: String::new(),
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
            completion_span: 4..5,
            pending: Pending {
                args: Some(vec![b"GET".to_vec(), b"a".to_vec()]),
                confirmation: None,
            },
            size_requested: None,
            size_hint: None,
            busy_until: None,
            options: Options {
                limits: Limits::default(),
                reply_threshold: 100,
                yes: false,
                history_per_server: true,
                alternate_prefix: 'x',
                safe_reads: crate::safe_read::Settings::default(),
                size_hints: true,
                size_hint_threshold: 10_000,
                keys_hints: crate::config::KeysHints::default(),
                tick_ms: 100,
                size_refresh: Some(Duration::from_millis(500)),
                scan_refresh: Some(Duration::from_millis(5000)),
                prompt: Prompt::try_from(
                    "{user}@{address}{database}{ctrl}> ".to_owned(),
                )
                .unwrap(),
                theme: Theme::default(),
                navigation: Arc::new(crate::navigation::Navigation {
                    settings: crate::navigation::Settings::default(),
                    instances: std::collections::BTreeMap::new(),
                    resp: 2,
                }),
            },
        };
        (app, executed)
    }

    #[test]
    fn config_completion_confirms_large_lists_and_only_edits_the_name() {
        let (mut app, mut executed) = test_app();
        let (assistance, requests) = std::sync::mpsc::channel();
        app.workers.assistance = assistance;
        app.editor.line = "config set 'slowlog-*' 128".into();
        app.editor.cursor = "config set 'slowlog-*".len();
        app.options.limits.threshold = 1;

        app.mode = Mode::Stateful;
        app.complete(false);
        assert!(requests.try_recv().is_err());
        app.mode = Mode::Ready;
        app.complete(false);
        let Assistance::ConfigNames {
            generation,
            pattern,
            ..
        } = requests.try_recv().unwrap()
        else {
            panic!("expected CONFIG lookup")
        };
        assert_eq!(pattern, b"slowlog-*");
        app.on_worker(Event::Discovered {
            generation,
            result: Ok(Discovery {
                names: [
                    b"slowlog-max-len".to_vec(),
                    b"slowlog-log-slower-than".to_vec(),
                ]
                .into(),
                complete: true,
                ..Discovery::default()
            }),
        });
        assert!(app.popup.is_none());
        assert!(app.status.contains("2 matches"));
        app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.editor.line, "config set 'slowlog-max-len' 128");
        assert!(executed.try_recv().is_err());
    }

    #[test]
    fn history_search_recalls_without_executing_and_ignores_stale_work() {
        let (mut app, mut executed) = test_app();
        app.editor.line.clear();
        app.editor.cursor = 0;
        app.editor.history = ["GET user:1", "GET upper:2", "GET user:3"]
            .map(String::from)
            .into();
        app.on_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert!(app.pending.args.is_none());
        app.paste("gusr");
        let search = app.history_search.as_ref().unwrap();
        assert_eq!(search.popup.candidates, ["GET user:3", "GET user:1"]);
        app.on_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(app.history_search.as_ref().unwrap().popup.selected, 1);
        app.on_worker(Event::Estimated {
            generation: 0,
            count: Some(1),
        });
        app.on_worker(Event::Discovered {
            generation: 0,
            result: Ok(Discovery {
                names: std::collections::BTreeSet::from(
                    [b"unrelated".to_vec()],
                ),
                complete: true,
                ..Discovery::default()
            }),
        });
        assert!(app.popup.is_none());
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        assert!(app.history_search.is_none());
        assert_eq!(app.editor.line, "GET user:1");
        assert_eq!(app.editor.cursor, app.editor.line.len());
        assert!(executed.try_recv().is_err());
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let Execution::Run(args) = executed.try_recv().unwrap() else {
            panic!("expected recalled command");
        };
        assert_eq!(args, [b"GET".to_vec(), b"user:1".to_vec()]);
    }

    #[test]
    fn history_search_cancel_preserves_draft_cursor_and_running_command() {
        for key in [
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            let (mut app, mut executed) = test_app();
            app.editor.cursor = 2;
            app.editor.history_index = Some(0);
            app.editor.draft = "original".into();
            app.mode = Mode::Busy;
            let cancelled = Arc::new(AtomicBool::new(false));
            app.listing = Some(cancelled.clone());
            app.on_key(KeyEvent::new(
                KeyCode::Char('r'),
                KeyModifiers::CONTROL,
            ));
            assert_eq!(
                app.history_search.as_ref().unwrap().query.line,
                "GET a"
            );
            app.paste("different\nquery");
            app.on_key(key);
            assert!(app.history_search.is_none());
            assert_eq!(app.editor.line, "GET a");
            assert_eq!(app.editor.cursor, 2);
            assert_eq!(app.editor.history_index, Some(0));
            assert_eq!(app.editor.draft, "original");
            assert!(!cancelled.load(Ordering::Relaxed));
            assert!(app.mode == Mode::Busy);
            assert!(executed.try_recv().is_err());
        }
    }

    #[test]
    fn history_query_editing_empty_results_and_key_releases_are_safe() {
        let (mut app, mut executed) = test_app();
        app.editor.history.push_back("GET café".into());
        app.on_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.paste("'cfé");
        assert_eq!(
            app.history_search.as_ref().unwrap().popup.candidates,
            Vec::<String>::new()
        );
        for code in [KeyCode::Enter, KeyCode::Tab, KeyCode::Up, KeyCode::Down] {
            app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        }
        assert!(app.history_search.is_some());
        app.on_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(
            app.history_search.as_ref().unwrap().popup.candidates,
            ["GET café"]
        );
        app.on_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(app.history_search.as_ref().unwrap().query.line, "cf");
        app.on_key(KeyEvent::new_with_kind(
            KeyCode::Enter,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        assert!(app.history_search.is_some());
        assert!(executed.try_recv().is_err());
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.editor.line, "GET café");
    }

    #[test]
    fn history_search_draws_safely_across_pushes_and_resizes() {
        let (mut app, mut executed) = test_app();
        app.editor.history.push_back("GET a\x1b[2J".into());
        app.on_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        app.on_worker(Event::Push(vec!["-> invalidate: 'key'".into()]));
        let mut screen = std::mem::ManuallyDrop::new(Screen { row: 23 });
        for size in [(80, 24), (20, 6), (4, 2), (1, 1), (80, 24)] {
            let mut rendered = Vec::new();
            app.draw(&mut screen, &mut rendered, size).unwrap();
            let text = String::from_utf8(rendered).unwrap();
            assert!(!text.contains("\x1b[2J"));
            assert!(screen.row < size.1);
            if size.0 == 80 {
                assert!(text.contains("history> GET a"));
                assert!(text.contains("1 matches"));
                assert!(text.contains(r"GET a\u{1b}[2J"));
            }
        }
        assert_eq!(app.editor.line, "GET a");
        assert!(executed.try_recv().is_err());
    }

    #[test]
    fn prefix_scans_once_with_configured_binding_and_preserves_bytes() {
        for letter in ['x', 'g'] {
            let (mut app, mut executed) = test_app();
            app.options.alternate_prefix = letter;
            app.editor.line = r#"KEYS "a b\x00\xff*""#.into();
            let prefix =
                KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL);
            assert!(!app.on_key(prefix));
            assert!(app.input_prompt().text.contains("[Prefix]"));
            app.control_keys = [true, false];
            assert!(app.input_prompt().text.contains("[Prefix]"));
            assert!(!app.input_prompt().text.contains("[Ctrl]"));
            assert!(executed.try_recv().is_err());
            for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
                app.on_key(KeyEvent::new_with_kind(
                    prefix.code,
                    prefix.modifiers,
                    kind,
                ));
                assert!(app.prefix_pending);
            }
            app.on_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
            assert!(app.input_prompt().text.contains("[safe]"));
            app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            let Execution::Safe { request, .. } = executed.try_recv().unwrap()
            else {
                panic!("expected alternate KEYS");
            };
            assert_eq!(request.args[1], b"a b\0\xff*");
            assert!(!app.prefix_pending);
            assert!(!app.input_prompt().text.contains("[Prefix]"));
            assert!(!app.input_prompt().text.contains("[Ctrl]"));
            app.mode = Mode::Ready;
            app.editor.line = "KEYS *".into();
            app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(matches!(executed.try_recv(), Ok(Execution::Run(_))));
        }
    }

    #[test]
    fn prefix_enter_does_not_enable_safe_mode() {
        let (mut app, mut executed) = test_app();
        app.editor.line = "KEYS *".into();
        app.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let Execution::Run(args) = executed.try_recv().unwrap() else {
            panic!("expected ordinary KEYS");
        };
        assert_eq!(args, [b"KEYS".to_vec(), b"*".to_vec()]);
        assert!(app.safe_mode == SafeMode::Off);
    }

    #[test]
    fn safe_mode_survives_editing_completion_and_invalid_submissions() {
        let (mut app, mut executed) = test_app();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        app.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        app.on_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE));
        app.paste(" more");
        assert_eq!(app.editor.line, "GET a! more");
        app.popup = Some(Popup {
            candidates: vec!["another".into()],
            selected: 0,
            span: 4..app.editor.line.len(),
        });
        app.on_key(enter);
        assert_eq!(app.editor.line, "GET another");
        assert!(app.safe_mode == SafeMode::Once);
        assert!(executed.try_recv().is_err());
        for line in ["", "KEYS \"unfinished", "KEYS", "KEYS a b", "CLEAR"] {
            app.editor.line = line.into();
            app.on_key(enter);
            assert!(app.safe_mode == SafeMode::Once, "{line}");
            assert!(executed.try_recv().is_err());
        }
        app.editor.line = "GET another".into();
        app.on_key(enter);
        assert!(matches!(executed.try_recv(), Ok(Execution::Run(_))));
        assert!(app.safe_mode == SafeMode::Off);
    }

    #[test]
    fn safe_indicator_italics_follow_state_and_survive_clipping() {
        let (mut app, _executed) = test_app();
        app.options.prompt =
            Prompt::try_from("[safe]你{ctrl}❯{ctrl}".to_owned()).unwrap();
        for history in [false, true] {
            if history {
                app.prefix_pending = false;
                app.on_key(KeyEvent::new(
                    KeyCode::Char('r'),
                    KeyModifiers::CONTROL,
                ));
            }
            for mode in [SafeMode::Off, SafeMode::Once, SafeMode::Sticky] {
                app.safe_mode = mode;
                for prefix in [false, true] {
                    app.prefix_pending = prefix;
                    let prompt = app.input_prompt();
                    let ranges = prompt
                        .styles
                        .iter()
                        .filter(|(_, _, italic)| *italic)
                        .map(|(range, _, _)| range.clone())
                        .collect::<Vec<_>>();
                    let expected = if mode != SafeMode::Sticky || prefix {
                        vec![]
                    } else if history {
                        std::iter::once(7..13).collect()
                    } else {
                        vec![9..15, 18..24]
                    };
                    assert_eq!(ranges, expected);
                    for range in &ranges {
                        assert_eq!(&prompt.text[range.clone()], "[safe]");
                    }
                    let text = format!("{}GET key", prompt.text);
                    for width in 1..=40 {
                        let (line, _, start) =
                            viewport(&text, text.len(), width);
                        let mut out = Vec::new();
                        draw_input(&mut out, 0, &line, start, &prompt).unwrap();
                        let out = String::from_utf8(out).unwrap();
                        let visible = ranges
                            .iter()
                            .filter(|range| range.end > start)
                            .count();
                        assert_eq!(out.matches("\x1b[3m").count(), visible);
                        assert_eq!(out.matches("\x1b[23m").count(), visible);
                        for range in &ranges {
                            if range.end > start {
                                let indicator =
                                    &text[range.start.max(start)..range.end];
                                assert!(out.contains(&format!(
                                    "\x1b[3m{indicator}\x1b[23m"
                                )));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn safe_mode_toggles_and_sticky_mode_survives_commands() {
        let prefix = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
        let once = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE);
        for modifiers in [KeyModifiers::NONE, KeyModifiers::SHIFT] {
            let (mut app, mut executed) = test_app();
            let sticky = KeyEvent::new(KeyCode::Char('S'), modifiers);
            for (key, expected) in [
                (once, SafeMode::Once),
                (once, SafeMode::Off),
                (once, SafeMode::Once),
                (sticky, SafeMode::Sticky),
                (once, SafeMode::Once),
                (sticky, SafeMode::Sticky),
                (sticky, SafeMode::Off),
                (sticky, SafeMode::Sticky),
            ] {
                app.on_key(prefix);
                app.on_key(key);
                assert!(app.safe_mode == expected);
                assert_eq!(app.editor.line, "GET a");
                assert!(executed.try_recv().is_err());
            }
            assert!(app.input_prompt().text.contains("[safe]"));
            for line in ["KEYS *", "GET a", "KEYS foo:*"] {
                app.mode = Mode::Ready;
                app.editor.line = line.into();
                app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                let request = executed.try_recv().unwrap();
                if line.starts_with("KEYS") {
                    assert!(matches!(request, Execution::Safe { .. }));
                } else {
                    assert!(matches!(request, Execution::Run(_)));
                }
                assert!(app.safe_mode == SafeMode::Sticky);
            }
            app.mode = Mode::Ready;
            app.on_key(prefix);
            app.on_key(sticky);
            app.editor.line = "KEYS *".into();
            app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(matches!(executed.try_recv(), Ok(Execution::Run(_))));
        }
    }

    #[test]
    fn safe_reads_use_worker_planning_instead_of_reply_confirmation() {
        for line in [
            "LRANGE list:a 0 -1",
            "smembers set:a",
            "HGETALL hash:a",
            "HKEYS hash:a",
            "HVALS hash:a",
            "ZRANGE z:a 0 -1 WITHSCORES",
            "ZREVRANGE z:a 0 -1",
        ] {
            let (mut app, mut executed) = test_app();
            app.safe_mode = SafeMode::Once;
            app.editor.line = line.into();
            app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            let Execution::Safe { request, .. } = executed.try_recv().unwrap()
            else {
                panic!("expected safe read for {line}");
            };
            assert_eq!(
                request.args,
                input::parse(line)
                    .words
                    .into_iter()
                    .map(|w| w.bytes)
                    .collect::<Vec<_>>()
            );
            assert!(app.pending.args.is_none());
            assert!(app.safe_mode == SafeMode::Off);
        }
    }

    #[test]
    fn safe_mode_survives_server_selection_and_rejected_scans() {
        for safe_mode in [SafeMode::Once, SafeMode::Sticky] {
            let (mut app, mut executed) = test_app();
            app.safe_mode = safe_mode;
            app.on_key(KeyEvent::new(
                KeyCode::Char('x'),
                KeyModifiers::CONTROL,
            ));
            app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
            assert_eq!(app.editor.line, "\\connect ");
            app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            assert_eq!(app.editor.line, "GET a");
            assert!(app.safe_mode == safe_mode);
            for mode in [Mode::Stateful, Mode::Subscribed, Mode::Disconnected] {
                app.mode = mode;
                app.editor.line = "KEYS *".into();
                app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                assert!(executed.try_recv().is_err());
                assert!(app.safe_mode == safe_mode);
            }
        }
    }

    #[test]
    fn prefix_cancels_on_other_keys_and_paste() {
        let prefix = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
        for key in [
            prefix,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
        ] {
            let (mut app, mut executed) = test_app();
            app.on_key(prefix);
            app.on_key(key);
            assert!(!app.prefix_pending);
            assert!(executed.try_recv().is_err());
            if key.code == KeyCode::Char('!') {
                assert_eq!(app.editor.line, "GET a!");
            }
            if key.code == KeyCode::Char('a') {
                assert_eq!(app.editor.cursor, 0);
            }
        }
        let (mut app, _) = test_app();
        app.on_key(prefix);
        app.paste("!");
        assert!(!app.prefix_pending);
        assert_eq!(app.editor.line, "GET a!");
    }

    #[test]
    fn prefix_preserves_popup_confirmation_and_session_guards() {
        let prefix = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let (mut app, mut executed) = test_app();
        app.popup = Some(Popup {
            candidates: vec!["another".into()],
            selected: 0,
            span: 4..5,
        });
        app.on_key(prefix);
        app.on_key(enter);
        assert_eq!(app.editor.line, "GET another");
        assert!(!app.prefix_pending);
        assert!(executed.try_recv().is_err());

        app.pending.args = Some(vec![b"LRANGE".to_vec()]);
        app.pending.confirmation = Some(1000);
        app.on_key(prefix);
        assert!(!app.prefix_pending);
        assert_eq!(app.pending.confirmation, Some(1000));
        app.on_key(enter);
        assert!(executed.try_recv().is_err());

        for mode in [
            Mode::Busy,
            Mode::Stateful,
            Mode::Subscribed,
            Mode::Streaming,
        ] {
            let (mut app, mut executed) = test_app();
            app.mode = mode;
            app.editor.line = "KEYS *".into();
            app.on_key(prefix);
            app.on_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
            app.on_key(enter);
            assert!(executed.try_recv().is_err());
            assert!(!app.prefix_pending);
        }
        let (mut app, mut executed) = test_app();
        app.on_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        app.on_key(prefix);
        assert!(!app.prefix_pending);
        assert!(app.history_search.is_some());
        assert!(executed.try_recv().is_err());
    }

    #[test]
    fn ctrl_enter_scans_keys_and_preserves_pattern_bytes() {
        for (line, pattern) in [
            ("keys *", b"*".as_slice()),
            ("KeYs foo:*", b"foo:*"),
            (r#"KEYS "a b\x00\xff*""#, b"a b\0\xff*"),
            (r#"KEYS """#, b""),
        ] {
            let (mut app, mut executed) = test_app();
            app.editor.line = line.into();
            app.editor.cursor = line.len();
            assert!(
                !app.on_key(KeyEvent::new(
                    KeyCode::Enter,
                    KeyModifiers::CONTROL,
                ))
            );
            let Execution::Safe { request, cancelled } =
                executed.try_recv().unwrap()
            else {
                panic!("expected alternate KEYS");
            };
            assert_eq!(request.args[1], pattern);
            assert!(!cancelled.load(Ordering::Relaxed));
            assert!(app.mode == Mode::Busy);
            assert_eq!(app.editor.line, "");
            assert_eq!(app.editor.history.back().unwrap(), line);
        }
        for (line, modifiers) in [
            ("KEYS *", KeyModifiers::NONE),
            ("KEYS MixedCase:*", KeyModifiers::SHIFT),
            ("GET key", KeyModifiers::CONTROL),
        ] {
            let (mut app, mut executed) = test_app();
            app.editor.line = line.into();
            app.on_key(KeyEvent::new(KeyCode::Enter, modifiers));
            assert!(matches!(executed.try_recv(), Ok(Execution::Run(_))));
        }
    }

    #[test]
    fn control_press_and_release_change_only_the_prompt() {
        for control in
            [ModifierKeyCode::LeftControl, ModifierKeyCode::RightControl]
        {
            let (mut app, mut executed) = test_app();
            app.editor.line = "KEYS MixedCase:*".into();
            app.editor.cursor = 5;
            app.popup = Some(Popup {
                candidates: vec!["MixedCase:1".into()],
                selected: 0,
                span: 5..16,
            });
            let generation = app.workers.current();
            let mut screen = std::mem::ManuallyDrop::new(Screen { row: 7 });
            for kind in [
                KeyEventKind::Press,
                KeyEventKind::Repeat,
                KeyEventKind::Release,
            ] {
                assert!(!app.on_key(KeyEvent::new_with_kind(
                    KeyCode::Modifier(control),
                    KeyModifiers::CONTROL,
                    kind,
                )));
                let mut rendered = Vec::new();
                app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
                let text = String::from_utf8(rendered).unwrap();
                let expected = if kind == KeyEventKind::Release {
                    "default@localhost:6379> KEYS MixedCase:*"
                } else {
                    "default@localhost:6379[Ctrl]> KEYS MixedCase:*"
                };
                let expected = expected.replace(
                    "> KEYS",
                    &format!("> {}KEYS", SetForegroundColor(Color::White)),
                );
                assert!(text.contains(&expected), "{text:?}");
                assert_eq!(app.editor.cursor, 5);
                assert!(app.popup.is_some());
                assert_eq!(app.workers.current(), generation);
                assert!(executed.try_recv().is_err());
            }
        }
    }

    #[test]
    fn both_controls_and_lost_releases_do_not_leave_the_indicator_stuck() {
        let (mut app, _) = test_app();
        for control in
            [ModifierKeyCode::LeftControl, ModifierKeyCode::RightControl]
        {
            app.on_key(KeyEvent::new(
                KeyCode::Modifier(control),
                KeyModifiers::CONTROL,
            ));
        }
        app.on_key(KeyEvent::new_with_kind(
            KeyCode::Modifier(ModifierKeyCode::LeftControl),
            KeyModifiers::CONTROL,
            KeyEventKind::Release,
        ));
        assert_eq!(app.control_keys, [false, true]);
        app.on_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SHIFT));
        assert_eq!(app.control_keys, [false, false]);
        assert_eq!(app.editor.line, "GET aX");
    }

    #[test]
    fn key_releases_never_edit_submit_confirm_or_exit() {
        let (mut app, mut executed) = test_app();
        for code in [KeyCode::Enter, KeyCode::Char('d'), KeyCode::Char('c')] {
            assert!(!app.on_key(KeyEvent::new_with_kind(
                code,
                KeyModifiers::CONTROL,
                KeyEventKind::Release,
            )));
        }
        app.on_key(KeyEvent::new_with_kind(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        assert_eq!(app.editor.line, "GET a");
        assert!(executed.try_recv().is_err());
        assert!(app.pending.args.is_some());
        // Legacy terminals report chords without modifier key-up events.
        app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(app.control_keys, [false; 2]);
        assert_eq!(app.editor.cursor, 0);
    }

    #[test]
    fn caps_lock_uppercases_typed_text_but_not_control_chords() {
        let (mut app, _) = test_app();
        app.editor = Editor::default();
        let mut key = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE);
        key.state = KeyEventState::CAPS_LOCK;
        app.on_key(key);
        assert_eq!(app.editor.line, "G");
        key.code = KeyCode::Char('u');
        key.modifiers = KeyModifiers::CONTROL;
        app.on_key(key);
        assert_eq!(app.editor.line, "");
    }

    #[test]
    fn leading_byte_escapes_are_commands_not_local_controls() {
        for (line, command) in [
            (r"\x47ET key", b"GET".to_vec()),
            (r"\unknown key", br"\unknown".to_vec()),
        ] {
            let (mut app, mut executed) = test_app();
            app.editor.line = line.into();
            app.editor.cursor = line.len();
            assert!(!app.submit(false));
            let Execution::Run(args) = executed.try_recv().unwrap() else {
                panic!("expected a Redis command");
            };
            assert_eq!(args, [command, b"key".to_vec()]);
        }
    }

    #[test]
    fn alternate_keys_rejects_bad_arguments_and_stateful_sessions() {
        for (line, mode) in [
            ("KEYS", Mode::Ready),
            ("KEYS a b", Mode::Ready),
            ("KEYS \"unfinished", Mode::Ready),
            ("KEYS *", Mode::Stateful),
            ("KEYS *", Mode::Subscribed),
            ("KEYS *", Mode::Disconnected),
        ] {
            let (mut app, mut executed) = test_app();
            app.editor.line = line.into();
            app.mode = mode;
            app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
            assert!(executed.try_recv().is_err());
            assert!(app.listing.is_none());
            assert_ne!(app.status, "");
        }
    }

    #[tokio::test]
    async fn monitor_hides_prompt_and_ctrl_c_cancels_without_client_id() {
        let (mut app, _) = test_app();
        app.editor.line.clear();
        app.editor.cursor = 0;
        app.on_worker(Event::Executed {
            lines: vec!["OK".into()],
            config: app.config.clone(),
            allowed: false,
            streaming: true,
            subscribed: false,
            client_id: None,
            connected: true,
        });
        assert_eq!(app.status, "");
        app.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        app.paste("PING");
        assert_eq!(app.editor.line, "");
        app.on_worker(Event::Output(vec![
            "123.456 [0 client] \"PING\" \"\\n\"".into(),
            "terminal control: \x1b[31m".into(),
        ]));
        let mut screen = std::mem::ManuallyDrop::new(Screen { row: 7 });
        let mut rendered = Vec::new();
        app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
        let text = String::from_utf8(rendered).unwrap();
        assert!(text.contains("123.456 [0 client] \"PING\" \"\\n\"\r\n"));
        assert!(text.contains(r"terminal control: \u{1b}[31m"));
        assert!(!text.contains("default@"));
        assert!(!text.contains("Background assistance"));
        assert!(!text.contains("\x1b[31m"));
        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        tokio::time::timeout(
            Duration::from_millis(100),
            app.workers.cancel.notified(),
        )
        .await
        .expect("Ctrl-C must cancel even without CLIENT ID permission");
        assert_eq!(app.status, "");
        app.on_worker(Event::Connected {
            catalog: Box::new(Catalog::bundled()),
            config: app.config.clone(),
            client_id: None,
        });
        let mut rendered = Vec::new();
        app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
        assert!(
            String::from_utf8(rendered)
                .unwrap()
                .contains("default@localhost:6379>")
        );
    }

    #[test]
    fn disconnected_prompt_accepts_a_new_command() {
        let (mut app, mut executed) = test_app();
        app.mode = Mode::Disconnected;
        app.editor.line = "PING".into();
        app.editor.cursor = 4;
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(executed.try_recv().unwrap(), Execution::Run(args) if args == [b"PING"])
        );
    }

    #[test]
    fn ctrl_enter_accepts_completion_without_executing() {
        let (mut app, mut executed) = test_app();
        app.editor.line = "KEYS foo".into();
        app.popup = Some(Popup {
            candidates: vec!["foo:*".into()],
            selected: 0,
            span: 5..8,
        });
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        assert_eq!(app.editor.line, "KEYS foo:*");
        assert!(executed.try_recv().is_err());
    }

    #[test]
    fn ctrl_c_exits_only_when_idle() {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let (mut app, _executed) = test_app();
        app.editor.insert("GET key");
        assert!(app.on_key(ctrl_c));
        for mode in [Mode::Subscribed, Mode::Busy] {
            let (mut app, _executed) = test_app();
            app.mode = mode;
            assert!(!app.on_key(ctrl_c));
        }
    }

    #[test]
    fn subscribed_prompt_submits_commands_and_ctrl_c_unsubscribes() {
        for line in ["GET key", "PING", "SUBSCRIBE second third"] {
            let (mut app, mut executed) = test_app();
            app.on_worker(Event::Executed {
                lines: vec![],
                config: app.config.clone(),
                allowed: false,
                streaming: false,
                subscribed: true,
                client_id: Some(42),
                connected: true,
            });
            assert!(app.mode == Mode::Subscribed);
            app.editor.line = line.into();
            app.editor.cursor = line.len();
            app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            let Execution::Run(args) = executed.try_recv().unwrap() else {
                panic!("expected command while subscribed");
            };
            assert_eq!(
                args,
                input::parse(line)
                    .words
                    .into_iter()
                    .map(|word| word.bytes)
                    .collect::<Vec<_>>()
            );
        }
        let (mut app, mut executed) = test_app();
        app.mode = Mode::Subscribed;
        app.client_id = None;
        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let Execution::Run(args) = executed.try_recv().unwrap() else {
            panic!("expected unsubscribe");
        };
        assert_eq!(args, [b"UNSUBSCRIBE"]);
        assert_eq!(app.editor.line, "GET a");
        assert!(app.mode == Mode::Busy);
        app.on_worker(Event::Executed {
            lines: vec![],
            config: app.config.clone(),
            allowed: true,
            streaming: false,
            subscribed: false,
            client_id: None,
            connected: true,
        });
        assert!(app.mode == Mode::Ready);
    }

    #[test]
    fn ctrl_c_stops_scan_output_and_keeps_the_prompt_connected() {
        let (mut app, mut executed) = test_app();
        app.editor.line = "KEYS *".into();
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        let Execution::Safe { cancelled, .. } = executed.try_recv().unwrap()
        else {
            panic!("expected alternate KEYS");
        };
        // Editing the next command must not cancel a running listing.
        app.on_key(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::NONE));
        assert!(!cancelled.load(Ordering::Relaxed));
        assert!(
            !app.on_key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))
        );
        assert!(cancelled.load(Ordering::Relaxed));
        let count = app.output.len();
        app.on_worker(Event::Output(vec!["discard buffered key".into()]));
        assert_eq!(app.output.len(), count);
        app.on_worker(Event::Executed {
            lines: vec![],
            config: app.config.clone(),
            allowed: true,
            streaming: false,
            subscribed: false,
            client_id: Some(42),
            connected: true,
        });
        assert!(app.mode == Mode::Ready);
        assert!(app.listing.is_none());
        assert!(app.output.back().unwrap().0.contains("partial results"));
        assert_eq!(app.editor.line, "P");
        app.editor.insert("ING");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let Execution::Run(args) = executed.try_recv().unwrap() else {
            panic!("expected next command");
        };
        assert_eq!(args, [b"PING"]);
    }

    #[test]
    fn inline_prompt_starts_at_cursor_and_output_is_written_once() {
        let (mut app, _) = test_app();
        // No terminal mode was entered, so this fixture needs no cleanup.
        let mut screen = std::mem::ManuallyDrop::new(Screen { row: 7 });
        let mut rendered = Vec::new();
        app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
        let text = String::from_utf8(rendered).unwrap();
        assert_eq!(screen.row, 7);
        assert!(text.contains("\x1b[8;1H"));
        assert!(!text.contains("\x1b[2J"));
        assert!(!text.contains("\x1b[?1049h"));
        assert!(!text.contains("Connected"));
        assert!(!text.contains("F1"));

        app.log(["default@localhost:6379> PING".into(), "PONG".into()]);
        let mut rendered = Vec::new();
        app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
        assert_eq!(screen.row, 9);
        assert!(String::from_utf8(rendered).unwrap().contains("PONG\r\n"));
        assert!(app.output.is_empty());
        let mut rendered = Vec::new();
        app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
        assert_eq!(screen.row, 9);
        assert!(!String::from_utf8(rendered).unwrap().contains("PONG"));
    }

    #[test]
    fn push_output_is_bold_and_preserves_the_draft_and_cursor() {
        let (mut app, mut executed) = test_app();
        app.editor = Editor::default();
        app.editor.insert("GET draft");
        app.editor.left();
        let cursor = app.editor.cursor;
        app.on_worker(Event::Push(vec![
            "-> invalidate: 'key'".into(),
            "-> invalidate: (nil)".into(),
        ]));
        app.log(["PONG".into()]);
        let mut screen = std::mem::ManuallyDrop::new(Screen { row: 7 });
        let mut rendered = Vec::new();
        app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
        let text = String::from_utf8(rendered).unwrap();
        assert!(text.contains("\x1b[1m-> invalidate: 'key'\r\n\x1b[22m"));
        assert!(
            text.contains("\x1b[1m-> invalidate: (nil)\r\n\x1b[22mPONG\r\n")
        );
        assert!(text.contains("GET draft"));
        assert_eq!(app.editor.line, "GET draft");
        assert_eq!(app.editor.cursor, cursor);
        assert_eq!(screen.row, 10);
        assert!(executed.try_recv().is_err());
    }

    #[test]
    fn submission_and_reply_emit_complete_frames_without_old_hints() {
        #[derive(Default)]
        struct FrameWriter {
            frames: Vec<String>,
            flushes: usize,
        }
        impl Write for FrameWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let frame = String::from_utf8(bytes.to_vec()).unwrap();
                // Each write must keep clearing, scrolling, and repainting
                // inside one synchronized update, even across newlines.
                assert!(frame.starts_with("\x1b[?2026h"));
                assert!(frame.ends_with("\x1b[?25h\x1b[?2026l"));
                self.frames.push(frame);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }

        for row in [7, 23] {
            let (mut app, mut executed) = test_app();
            let mut screen = std::mem::ManuallyDrop::new(Screen { row });
            let mut out = FrameWriter::default();
            app.editor.line = "PING".into();
            app.editor.cursor = 4;
            let hint = app.catalog.inline_hint("PING", 4);
            assert_ne!(hint, "");
            app.draw(&mut screen, &mut out, (80, 24)).unwrap();
            assert!(out.frames[0].contains(&hint));

            assert!(
                !app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            );
            let Execution::Run(args) = executed.try_recv().unwrap() else {
                panic!("expected command execution");
            };
            assert_eq!(args, [b"PING".to_vec()]);
            app.draw(&mut screen, &mut out, (80, 24)).unwrap();
            let submitted = &out.frames[1];
            assert!(!submitted.contains(&hint));
            let echoed =
                submitted.find("default@localhost:6379> PING\r\n").unwrap();
            assert!(submitted.find("\x1b[J").unwrap() < echoed);
            // A quick reply must not follow a transient prompt or status.
            assert!(
                !submitted[echoed + 1..].contains("default@localhost:6379> ")
            );
            assert!(!submitted.contains("Executing"));
            assert!(!app.tick(Instant::now()));

            app.on_worker(Event::Executed {
                lines: vec!["PONG".into()],
                config: app.config.clone(),
                allowed: true,
                streaming: false,
                subscribed: false,
                client_id: None,
                connected: true,
            });
            app.draw(&mut screen, &mut out, (80, 24)).unwrap();
            let reply = &out.frames[2];
            assert!(
                reply.find("PONG\r\n").unwrap()
                    < reply.find("default@localhost:6379> ").unwrap()
            );
            assert!(!reply.contains(&hint));
            assert!(!reply.contains("Executing"));
            assert_eq!(screen.row, (row + 2).min(23));
            assert!(!app.tick(Instant::now() + BUSY_PROMPT_DELAY));
            assert_eq!(out.frames.len(), 3);
            assert_eq!(out.flushes, 3);
        }
    }

    #[test]
    fn slow_commands_show_the_busy_prompt_after_a_delay() {
        let (mut app, _executed) = test_app();
        let mut screen = std::mem::ManuallyDrop::new(Screen { row: 7 });
        let started = Instant::now();
        assert!(!app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        let mut rendered = Vec::new();
        app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
        assert!(!String::from_utf8(rendered).unwrap().contains("Executing"));

        assert!(!app.tick(started));
        assert!(app.tick(started + BUSY_PROMPT_DELAY + Duration::from_secs(1)));
        assert!(
            !app.tick(started + BUSY_PROMPT_DELAY + Duration::from_secs(1))
        );
        let mut rendered = Vec::new();
        app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
        let text = String::from_utf8(rendered).unwrap();
        assert!(text.contains("default@localhost:6379> "));
        assert!(text.contains("Executing"));
        assert!(app.mode == Mode::Busy);
    }

    #[test]
    fn typing_while_busy_reveals_the_prompt_immediately() {
        let (mut app, _executed) = test_app();
        let mut screen = std::mem::ManuallyDrop::new(Screen { row: 7 });
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        let mut rendered = Vec::new();
        app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
        assert!(String::from_utf8(rendered).unwrap().contains(&format!(
            "default@localhost:6379> {}x",
            SetForegroundColor(Color::White)
        )));
    }

    #[test]
    fn startup_hides_loading_status_until_ready_or_delay_expires() {
        let (mut app, _) = test_app();
        app.editor = Editor::default();
        app.mode = Mode::Busy;
        app.status = "Loading server command metadata…".into();
        let deadline = Instant::now() + BUSY_PROMPT_DELAY;
        app.busy_until = Some(deadline);
        let mut screen = std::mem::ManuallyDrop::new(Screen { row: 7 });
        let mut rendered = Vec::new();
        app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
        let text = String::from_utf8(rendered).unwrap();
        assert!(!text.contains("default@localhost:6379>"));
        assert!(!text.contains("Loading"));

        app.on_worker(Event::Connected {
            catalog: Box::new(Catalog::bundled()),
            config: app.config.clone(),
            client_id: None,
        });
        assert!(app.busy_until.is_none());
        assert!(!app.tick(deadline));
        let mut rendered = Vec::new();
        app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
        let text = String::from_utf8(rendered).unwrap();
        assert!(text.contains("default@localhost:6379>"));
        assert!(!text.contains("Loading"));

        app.mode = Mode::Busy;
        app.status = "Loading server command metadata…".into();
        app.busy_until = Some(deadline);
        assert!(
            !app.tick(deadline.checked_sub(Duration::from_millis(1)).unwrap())
        );
        assert!(app.tick(deadline));
        let mut rendered = Vec::new();
        app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
        let text = String::from_utf8(rendered).unwrap();
        assert!(text.contains("Loading server command metadata"));
    }

    #[test]
    fn keys_hints_preserve_patterns_and_inherit_tick_settings() {
        let (mut app, _) = test_app();
        let (assistance, requests) = std::sync::mpsc::channel();
        app.workers.assistance = assistance;
        app.options.tick_ms = 250;
        app.options.keys_hints.count = 123;
        for (line, pattern) in [
            ("keys *", b"*".as_slice()),
            ("KEYS s*", b"s*"),
            ("KEYS \"s *\"", b"s *"),
            (r"KEYS 's\*'", b"s\\*"),
            (r"KEYS s\xff*", b"s\xff*"),
            ("KEYS ''", b""),
        ] {
            app.invalidate();
            app.editor.line = line.into();
            app.request_size_hint(Instant::now());
            let Assistance::KeysHint {
                pattern: sent,
                count,
                tick,
                ..
            } = requests.try_recv().unwrap()
            else {
                panic!("expected KEYS hint for {line}");
            };
            assert_eq!(sent, pattern);
            assert_eq!(count, 123);
            assert_eq!(tick, Duration::from_millis(250));
            app.request_size_hint(Instant::now());
            assert!(requests.try_recv().is_err());
        }
        app.invalidate();
        app.options.keys_hints.tick_ms = Some(20);
        app.request_size_hint(Instant::now());
        assert!(
            matches!(requests.try_recv(), Ok(Assistance::KeysHint { tick, .. }) if tick == Duration::from_millis(20))
        );
        for line in ["KEYS", "KEYS ", "KEYS \"s*", "KEYS s* extra", r"KEYS s\x"]
        {
            app.invalidate();
            app.editor.line = line.into();
            app.request_size_hint(Instant::now());
            assert!(requests.try_recv().is_err(), "{line}");
        }
        app.editor.line = "KEYS s*".into();
        for mode in [
            Mode::Busy,
            Mode::Stateful,
            Mode::Streaming,
            Mode::Subscribed,
            Mode::Disconnected,
        ] {
            app.invalidate();
            app.mode = mode;
            app.request_size_hint(Instant::now());
            assert!(requests.try_recv().is_err());
        }
        app.mode = Mode::Ready;
        for (all, keys) in [(false, true), (true, false)] {
            app.invalidate();
            app.options.size_hints = all;
            app.options.keys_hints.enabled = keys;
            app.request_size_hint(Instant::now());
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn keys_hint_edits_cancel_and_clear_old_progress() {
        let (mut app, mut executed) = test_app();
        let (assistance, requests) = std::sync::mpsc::channel();
        app.workers.assistance = assistance;
        app.editor.line = "KEYS s".into();
        app.editor.cursor = app.editor.line.len();
        app.request_size_hint(Instant::now());
        let Assistance::KeysHint { generation, .. } =
            requests.try_recv().unwrap()
        else {
            panic!("expected KEYS hint");
        };
        let hinted = |line: &str| Event::SizeHinted {
            generation,
            line: line.into(),
            hint: Some(estimate::SizeHint {
                count: 2,
                label: "[~2/500 keys; scanning]".into(),
            }),
            done: false,
        };
        app.on_worker(hinted("KEYS s"));
        let mut rendered = Vec::new();
        app.draw_size_hint(&mut rendered, 0, 80).unwrap();
        assert!(
            String::from_utf8(rendered)
                .unwrap()
                .contains("[~2/500 keys; scanning]")
        );
        app.on_key(KeyEvent::new(KeyCode::Char('*'), KeyModifiers::NONE));
        assert_ne!(app.workers.current(), generation);
        assert!(app.size_hint.is_none());
        app.on_worker(hinted("KEYS s"));
        assert!(app.size_hint.is_none());
        app.request_size_hint(Instant::now());
        assert!(
            matches!(requests.try_recv(), Ok(Assistance::KeysHint { pattern, .. }) if pattern == b"s*")
        );
        assert!(executed.try_recv().is_err(), "hints never execute KEYS");
    }

    #[test]
    fn size_hints_request_once_per_line_and_render_only_when_current() {
        let (mut app, _) = test_app();
        let (assistance, requests) = std::sync::mpsc::channel();
        app.workers.assistance = assistance;
        app.editor.line = "SUNION a \"b c\"".into();
        app.editor.cursor = app.editor.line.len();
        app.request_size_hint(Instant::now());
        let Ok(Assistance::SizeHint { command, keys, .. }) =
            requests.try_recv()
        else {
            panic!("expected a size hint request");
        };
        assert_eq!(command, "SUNION");
        assert_eq!(keys, [b"a".to_vec(), b"b c".to_vec()]);
        app.request_size_hint(Instant::now());
        assert!(requests.try_recv().is_err(), "same line requests once");
        for (line, mode) in [
            ("SUNIONSTORE d a", Mode::Ready),
            ("SET k v", Mode::Ready),
            ("SMEMBERS s", Mode::Stateful),
        ] {
            app.invalidate();
            app.mode = mode;
            app.editor.line = line.into();
            app.request_size_hint(Instant::now());
            assert!(requests.try_recv().is_err(), "{line}");
        }
        app.mode = Mode::Ready;
        app.editor.line = "SUNION a b".into();
        app.editor.cursor = app.editor.line.len();
        let hinted = |generation| Event::SizeHinted {
            generation,
            line: "SUNION a b".into(),
            hint: Some(estimate::SizeHint {
                count: 7,
                label: "[≤7 members]".into(),
            }),
            done: true,
        };
        app.on_worker(hinted(app.workers.current() + 1));
        assert!(app.size_hint.is_none(), "stale results are ignored");
        app.on_worker(hinted(app.workers.current()));
        let mut screen = std::mem::ManuallyDrop::new(Screen { row: 7 });
        let render = |app: &mut App, screen: &mut Screen| {
            let mut rendered = Vec::new();
            app.draw(screen, &mut rendered, (80, 24)).unwrap();
            String::from_utf8(rendered).unwrap()
        };
        assert!(render(&mut app, &mut screen).contains("[≤7 members]"));
        app.editor.line.push('c');
        app.editor.cursor += 1;
        assert!(!render(&mut app, &mut screen).contains("members]"));
    }

    fn finish_size_hint(app: &mut App, label: &str) {
        let line = app.editor.line.clone();
        app.on_worker(Event::SizeHinted {
            generation: app.workers.current(),
            line,
            hint: Some(estimate::SizeHint {
                count: 1,
                label: label.into(),
            }),
            done: true,
        });
    }

    #[test]
    fn size_hints_refresh_after_finishing_without_overlap() {
        let (mut app, _) = test_app();
        let (assistance, requests) = std::sync::mpsc::channel();
        app.workers.assistance = assistance;
        app.options.size_refresh = Some(Duration::from_millis(500));
        app.editor.line = "SMEMBERS s".into();
        app.editor.cursor = app.editor.line.len();
        let start = Instant::now();
        app.request_size_hint(start);
        assert!(matches!(
            requests.try_recv(),
            Ok(Assistance::SizeHint { .. })
        ));
        let later = start + Duration::from_secs(10);
        app.request_size_hint(later);
        assert!(
            requests.try_recv().is_err(),
            "in-flight requests never stack"
        );
        finish_size_hint(&mut app, "[1 members]");
        let finished = app.size_requested.as_ref().unwrap().finished.unwrap();
        app.request_size_hint(finished + Duration::from_millis(499));
        assert!(requests.try_recv().is_err(), "waits the full interval");
        app.request_size_hint(finished + Duration::from_millis(500));
        assert!(matches!(
            requests.try_recv(),
            Ok(Assistance::SizeHint { .. })
        ));
        assert!(
            app.size_hint
                .as_ref()
                .is_some_and(|(_, hint)| { hint.label == "[1 members]" }),
            "the old hint stays until the refresh has a value"
        );
        app.request_size_hint(later + Duration::from_secs(10));
        assert!(requests.try_recv().is_err());
        finish_size_hint(&mut app, "[2 members]");
        assert_eq!(app.size_hint.as_ref().unwrap().1.label, "[2 members]");

        // Hidden hints are not refreshed, and edits restart the cycle.
        app.editor.cursor = 0;
        app.request_size_hint(later + Duration::from_secs(60));
        assert!(requests.try_recv().is_err());
        app.on_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        app.request_size_hint(Instant::now());
        assert!(matches!(
            requests.try_recv(),
            Ok(Assistance::SizeHint { keys, .. }) if keys == [b"sx".to_vec()]
        ));
        assert!(app.size_requested.as_ref().unwrap().finished.is_none());
    }

    #[test]
    fn keys_hints_refresh_on_scan_or_count_intervals_without_progress() {
        let (mut app, _) = test_app();
        let (assistance, requests) = std::sync::mpsc::channel();
        app.workers.assistance = assistance;
        app.options.size_refresh = Some(Duration::from_millis(500));
        app.options.scan_refresh = Some(Duration::from_millis(5000));
        for (line, interval) in [("KEYS s*", 5000), ("KEYS *", 500)] {
            app.invalidate();
            app.editor.line = line.into();
            app.editor.cursor = app.editor.line.len();
            app.request_size_hint(Instant::now());
            assert!(matches!(
                requests.try_recv(),
                Ok(Assistance::KeysHint { progress: true, .. })
            ));
            // Running counts do not finish the request.
            app.on_worker(Event::SizeHinted {
                generation: app.workers.current(),
                line: line.into(),
                hint: None,
                done: false,
            });
            assert!(app.size_requested.as_ref().unwrap().pending);
            finish_size_hint(&mut app, "[~1 keys]");
            let finished =
                app.size_requested.as_ref().unwrap().finished.unwrap();
            app.request_size_hint(
                finished + Duration::from_millis(interval - 1),
            );
            assert!(requests.try_recv().is_err(), "{line}");
            app.request_size_hint(finished + Duration::from_millis(interval));
            assert!(
                matches!(
                    requests.try_recv(),
                    Ok(Assistance::KeysHint {
                        progress: false,
                        ..
                    })
                ),
                "{line}"
            );
        }
    }

    #[test]
    fn disabled_refresh_intervals_never_repeat_requests() {
        let (mut app, _) = test_app();
        let (assistance, requests) = std::sync::mpsc::channel();
        app.workers.assistance = assistance;
        app.options.size_refresh = None;
        app.options.scan_refresh = None;
        for line in ["SMEMBERS s", "KEYS *", "KEYS s*"] {
            app.invalidate();
            app.editor.line = line.into();
            app.editor.cursor = app.editor.line.len();
            app.request_size_hint(Instant::now());
            assert!(requests.try_recv().is_ok(), "{line}");
            finish_size_hint(&mut app, "[1 members]");
            app.request_size_hint(Instant::now() + Duration::from_secs(3600));
            assert!(requests.try_recv().is_err(), "{line}");
        }
        // Lines without hints never schedule refreshes either.
        app.options.size_refresh = Some(Duration::ZERO);
        app.invalidate();
        app.editor.line = "SET k v".into();
        app.editor.cursor = app.editor.line.len();
        app.request_size_hint(Instant::now());
        app.request_size_hint(Instant::now() + Duration::from_secs(1));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn size_hint_colors_use_count_and_configured_threshold() {
        let (mut app, _) = test_app();
        app.editor.line = "SUNION a b".into();
        app.editor.cursor = app.editor.line.len();
        app.options.size_hint_threshold = 7;
        app.options.theme.size_hint = Color::Blue;
        app.options.theme.size_hint_warning = Color::Yellow;
        for (count, color) in [
            (0, Color::Blue),
            (6, Color::Blue),
            (7, Color::Yellow),
            (8, Color::Yellow),
        ] {
            let label = format!("[≤{count} members]");
            app.on_worker(Event::SizeHinted {
                generation: app.workers.current(),
                line: app.editor.line.clone(),
                hint: Some(estimate::SizeHint {
                    count,
                    label: label.clone(),
                }),
                done: true,
            });
            let mut rendered = Vec::new();
            app.draw_size_hint(&mut rendered, 0, 80).unwrap();
            assert_eq!(
                String::from_utf8(rendered).unwrap(),
                format!(
                    "{}{} {label}{}{}",
                    SetForegroundColor(color),
                    SetAttribute(Attribute::Italic),
                    SetAttribute(Attribute::NoItalic),
                    ResetColor,
                )
            );
        }
        app.options.size_hint_threshold = 0;
        app.size_hint.as_mut().unwrap().1.count = 0;
        app.size_hint.as_mut().unwrap().1.label = "[≤0 members]".into();
        let mut rendered = Vec::new();
        app.draw_size_hint(&mut rendered, 0, 80).unwrap();
        assert!(
            String::from_utf8(rendered)
                .unwrap()
                .starts_with(&SetForegroundColor(Color::Yellow).to_string())
        );
    }

    #[test]
    fn disabled_size_hints_skip_requests_and_rendering() {
        let (mut app, _) = test_app();
        let (assistance, requests) = std::sync::mpsc::channel();
        app.workers.assistance = assistance;
        app.options.size_hints = false;
        app.editor.line = "SMEMBERS s".into();
        app.editor.cursor = app.editor.line.len();
        app.request_size_hint(Instant::now());
        assert!(requests.try_recv().is_err());
        assert!(app.size_requested.is_none());
        app.on_worker(Event::SizeHinted {
            generation: app.workers.current(),
            line: app.editor.line.clone(),
            hint: Some(estimate::SizeHint {
                count: 5_000_000,
                label: "[5000000 members]".into(),
            }),
            done: true,
        });
        let mut rendered = Vec::new();
        app.draw_size_hint(&mut rendered, 0, 80).unwrap();
        assert_eq!(rendered, [] as [u8; 0]);
    }

    #[test]
    fn short_status_on_empty_input_does_not_scroll_the_prompt() {
        let (mut app, _) = test_app();
        app.editor.line.clear();
        app.editor.cursor = 0;
        app.status = "Loading server command metadata…".into();
        let mut screen = std::mem::ManuallyDrop::new(Screen { row: 23 });
        let mut rendered = Vec::new();
        app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
        assert_eq!(screen.row, 23);
        let text = String::from_utf8(rendered).unwrap();
        assert!(text.contains("Loading server command metadata"));
        assert!(!text.contains("\r\n"));
    }

    #[test]
    fn assistance_scrolls_only_as_needed_and_clears_when_dismissed() {
        let (mut app, mut executed) = test_app();
        let mut screen = std::mem::ManuallyDrop::new(Screen { row: 23 });
        app.on_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        assert!(app.help.is_some());
        let mut rendered = Vec::new();
        app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
        assert!(screen.row < 23);
        let row = screen.row;
        let text = String::from_utf8(rendered).unwrap();
        assert!(text.contains("┌ Help"));
        assert!(!text.contains("\x1b[2J"));
        assert!(text.contains("\r\n"));
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let mut rendered = Vec::new();
        app.draw(&mut screen, &mut rendered, (80, 24)).unwrap();
        let text = String::from_utf8(rendered).unwrap();
        assert_eq!(screen.row, row);
        assert!(text.contains("\x1b[J"));
        assert!(!text.contains("┌"));
        assert!(!text.contains("\r\n"));
        assert_eq!(app.editor.line, "GET a");
        assert!(executed.try_recv().is_err());
    }

    #[test]
    fn help_is_on_demand_scrollable_and_never_executes_input() {
        let (mut app, mut executed) = test_app();
        app.on_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        let help = app.help.as_ref().unwrap();
        assert!(help.lines.iter().any(|line| line.contains("Connected")));
        assert!(help.lines.iter().any(|line| line.contains("Ctrl-D")));
        assert!(app.output.is_empty());
        app.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(app.help.as_ref().unwrap().offset, 10);
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.help.is_none());
        assert_eq!(app.editor.line, "GET a");
        assert!(executed.try_recv().is_err());
    }

    #[test]
    fn small_and_resized_terminals_keep_the_prompt_in_bounds() {
        let (mut app, _) = test_app();
        let mut screen = std::mem::ManuallyDrop::new(Screen { row: 23 });
        app.on_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        app.status = "Continue? [y/N] May return many elements".into();
        for size in [(20, 6), (4, 2), (1, 1), (80, 24)] {
            let mut rendered = Vec::new();
            app.draw(&mut screen, &mut rendered, size).unwrap();
            assert!(screen.row < size.1);
            assert!(String::from_utf8(rendered).unwrap().contains("\x1b[?25h"));
        }
        app.status.clear();
        for size in [(5, 10), (6, 10)] {
            app.draw(&mut screen, &mut Vec::new(), size).unwrap();
        }
    }

    #[test]
    fn clear_is_local_and_preserves_session_and_history() {
        for mode in [
            Mode::Ready,
            Mode::Stateful,
            Mode::Subscribed,
            Mode::Disconnected,
        ] {
            for line in ["clear", "CLEAR", "  ClEaR  ", "\"clear\""] {
                let (mut app, mut executed) = test_app();
                app.mode = mode;
                app.editor.line = line.into();
                app.editor.cursor = line.len();
                app.editor.history.push_back("PING".into());
                app.log(["PONG".into()]);
                app.status = "Old status".into();
                app.config.info = app.config.info.clone().set_redis_settings(
                    app.config.info.redis_settings().clone().set_db(2),
                );

                assert!(
                    !app.on_key(KeyEvent::new(
                        KeyCode::Enter,
                        KeyModifiers::NONE
                    ))
                );

                assert!(app.output.is_empty());
                assert!(app.clear);
                assert_eq!(app.editor.line, "");
                assert_eq!(app.editor.cursor, 0);
                assert_eq!(app.editor.history, ["PING", line]);
                assert_eq!(app.status, "");
                assert!(app.pending.args.is_none());
                assert!(app.mode == mode);
                assert_eq!(app.config.info.redis_settings().db(), 2);
                assert!(executed.try_recv().is_err());
            }
        }
    }

    #[test]
    fn clear_with_arguments_is_sent_to_redis() {
        let (mut app, mut executed) = test_app();
        app.editor.line = "clear key".into();
        app.editor.cursor = app.editor.line.len();
        app.log(["PONG".into()]);

        assert!(!app.submit(false));

        assert_eq!(app.output.front().unwrap().0, "PONG");
        let Execution::Run(args) = executed.try_recv().unwrap() else {
            panic!("expected a Redis command");
        };
        assert_eq!(args, [b"clear".to_vec(), b"key".to_vec()]);
    }

    #[test]
    fn editing_invalidates_scan_results_and_pending_execution() {
        let (mut app, mut executed) = test_app();
        app.on_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
        app.on_worker(Event::Discovered {
            generation: 0,
            result: Ok(Discovery {
                names: std::collections::BTreeSet::from([b"a-key".to_vec()]),
                complete: true,
                ..Discovery::default()
            }),
        });
        app.on_worker(Event::Estimated {
            generation: 0,
            count: Some(1),
        });
        assert_eq!(app.editor.line, "GET ab");
        assert!(app.popup.is_none());
        assert!(app.pending.args.is_none());
        assert!(executed.try_recv().is_err());
    }
}
