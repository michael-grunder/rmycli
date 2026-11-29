use crossterm::event::KeyEventState;

use super::editor::*;
use super::render::*;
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
    let Execution::Connect { args, .. } = executed.try_recv().unwrap() else {
        panic!("expected switch")
    };
    assert_eq!(args, ["host", "7000"]);
}

#[test]
fn local_connect_never_sends_to_redis_and_blocks_stateful_switches() {
    for command in ["\\connect 'qa instance'", "\\c host 7001", "\\connect -"] {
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
        peers: vec![crate::navigation::Endpoint::parse("host:7001").unwrap()],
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
            names: std::collections::BTreeSet::from([b"unrelated".to_vec()]),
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
        app.on_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(app.history_search.as_ref().unwrap().query.line, "GET a");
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
                    let (line, _, start) = viewport(&text, text.len(), width);
                    let mut out = Vec::new();
                    draw_input(&mut out, 0, &line, start, &prompt).unwrap();
                    let out = String::from_utf8(out).unwrap();
                    let visible =
                        ranges.iter().filter(|range| range.end > start).count();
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
        app.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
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
            !app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL,))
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
    for control in [ModifierKeyCode::LeftControl, ModifierKeyCode::RightControl]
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
    for control in [ModifierKeyCode::LeftControl, ModifierKeyCode::RightControl]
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
    let Execution::Safe { cancelled, .. } = executed.try_recv().unwrap() else {
        panic!("expected alternate KEYS");
    };
    // Editing the next command must not cancel a running listing.
    app.on_key(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::NONE));
    assert!(!cancelled.load(Ordering::Relaxed));
    assert!(
        !app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL,))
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
    assert!(text.contains("\x1b[1m-> invalidate: (nil)\r\n\x1b[22mPONG\r\n"));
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

        assert!(!app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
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
        assert!(!submitted[echoed + 1..].contains("default@localhost:6379> "));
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
    assert!(!app.tick(started + BUSY_PROMPT_DELAY + Duration::from_secs(1)));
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
    assert!(!app.tick(deadline.checked_sub(Duration::from_millis(1)).unwrap()));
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
    for line in ["KEYS", "KEYS ", "KEYS \"s*", "KEYS s* extra", r"KEYS s\x"] {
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
    let Assistance::KeysHint { generation, .. } = requests.try_recv().unwrap()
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
    let Ok(Assistance::SizeHint { command, keys, .. }) = requests.try_recv()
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
        let finished = app.size_requested.as_ref().unwrap().finished.unwrap();
        app.request_size_hint(finished + Duration::from_millis(interval - 1));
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
                !app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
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

#[test]
fn safe_read_summary_distinguishes_notices_from_errors() {
    let (mut app, _) = test_app();
    app.listing = Some(Arc::new(AtomicBool::new(false)));
    app.on_worker(Event::Executed {
        lines: vec!["Authentication succeeded, notice only".into()],
        config: app.config.clone(),
        allowed: true,
        streaming: false,
        subscribed: false,
        client_id: None,
        connected: true,
    });
    assert_eq!(app.output.back().unwrap().0, "(safe read complete)");

    app.listing = Some(Arc::new(AtomicBool::new(false)));
    app.on_worker(Event::Executed {
        lines: vec!["(error) Server changed during scan".into()],
        config: app.config.clone(),
        allowed: true,
        streaming: false,
        subscribed: false,
        client_id: None,
        connected: true,
    });
    assert_eq!(
        app.output.back().unwrap().0,
        "(safe read stopped; partial results)"
    );
}
