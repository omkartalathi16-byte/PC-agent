use super::*;
use json::Parser;

#[test]
fn desktop_apps_get_the_tools_through_the_bridge() {
    use crate::bridge::answer;
    let down = |_: &str| Err("not running".to_string());
    let tools = answer(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#, &down).expect("an answer");
    assert!(tools.contains("powershell") && tools.contains("find_files") && tools.contains("readOnlyHint") && !tools.contains('\n'));
    assert_eq!(answer(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#, &down), None);
    let call = r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"see","arguments":{}}}"#;
    let failed = answer(call, &down).expect("an answer");
    assert!(failed.contains("not running") && failed.contains("\"id\":7") && failed.contains("\"isError\":true"));
    assert_eq!(answer(call, &|_| Ok("passed on".into())).as_deref(), Some("passed on"));
    assert!(answer("nonsense", &down).expect("an answer").contains("-32700"));
}

#[test]
fn json_round_trip() {
    let text = r#"{"command":"echo \"hi\"\nbye","timeout_secs":30,"append":true,"items":[1,null,"x"]}"#;
    let value = Parser::parse(text).expect("parse");
    assert_eq!(value.get("command").and_then(|v| v.as_str()), Some("echo \"hi\"\nbye"));
    assert_eq!(value.get("timeout_secs").and_then(|v| v.as_u64()), Some(30));
    assert!(value.flag("append"));
    assert_eq!(value, Parser::parse(&value.dump()).expect("reparse"));
}

#[test]
fn json_unicode_and_garbage() {
    let value = Parser::parse(r#"{"a":"\u00e9\ud83d\ude00 é😀"}"#).expect("parse");
    assert_eq!(value.get("a").and_then(|v| v.as_str()), Some("é😀 é😀"));
    assert!(Parser::parse("{not json").is_err());
    assert!(Parser::parse("{} extra").is_err());
    assert!(Parser::parse(&"[".repeat(100_000)).is_err(), "deep nesting must not crash the agent");
}

#[test]
fn json_keeps_negative_coordinates() {
    let v = Parser::parse(r#"{"x":-1280,"y":"40"}"#).expect("parse");
    assert_eq!(v.get("x").and_then(|v| v.as_i64()), Some(-1280));
    assert_eq!(v.get("y").and_then(|v| v.as_i64()), Some(40));
}

#[test]
fn token_compare() {
    assert!(token_matches("secret-token-123", "secret-token-123"));
    assert!(!token_matches("secret-token-124", "secret-token-123"));
    assert!(!token_matches("short", "secret-token-123"));
    assert!(!token_matches("", "secret-token-123"));
}

#[test]
fn url_decoding_and_base64() {
    assert_eq!(http::url_decode("C%3A%5CUsers%5COmkar+Test"), "C:\\Users\\Omkar Test");
    assert_eq!(http::url_decode("100%"), "100%");
    assert_eq!(base64(b"hello"), "aGVsbG8=");
}

#[test]
fn typed_text_stays_out_of_the_audit_log() {
    let body = Parser::parse(r#"{"steps":[{"do":"type","on":"Password","text":"hunter2"},{"do":"click","on":"Sign in"}]}"#).expect("parse");
    assert_eq!(steps_summary(&body), "type Password | click Sign in");
}

#[test]
fn files_are_found_by_name() {
    let root = env::temp_dir().join(format!("pc-agent-find-{}", std::process::id()));
    for d in ["a/deep/er", "node_modules/x", "Time Sheets 2026"] {
        fs::create_dir_all(root.join(d)).expect("folder");
    }
    for f in ["a/deep/er/My TimeSheet Dec.XLSX", "a/timesheet.txt", "node_modules/x/timesheet.xlsx", "other.xlsx"] {
        fs::write(root.join(f), "x").expect("file");
    }
    let ask = |name: &str| files::find(name, root.to_str(), 30, Duration::from_secs(5)).expect("an answer");
    let one = ask("*.xlsx timesheet");
    assert!(one.starts_with("1 found") && one.contains("My TimeSheet Dec.XLSX | 1 bytes | just now"), "{one}");
    let any = ask("time sheet");
    assert!(any.starts_with("3 found") && any.contains("Time Sheets 2026 | folder"), "{any}");
    assert!(ask("other|deep").starts_with("2 found") && ask("nowhere").contains("NOTE nothing has"));
    // Named as the folder, a private one is searched like any other.
    let inside = files::find("timesheet", root.join("node_modules").to_str(), 30, Duration::from_secs(5)).expect("an answer");
    assert!(inside.starts_with("1 found"), "{inside}");
    assert!(files::find(" * ", None, 30, Duration::from_secs(5)).is_err() && files::find("x", Some("Q:\\no"), 30, Duration::from_secs(5)).is_err());
    let _ = fs::remove_dir_all(root);
}

fn run(shell: &str, command: &str, secs: u64, session: Option<&str>) -> exec::ExecResult {
    exec::run(&exec::Task { shell, command, cwd: None, timeout_secs: secs, max_output: 30_000, session }).expect("exec")
}

#[test]
fn exec_echo() {
    let r = run("default", "echo agent-ok", 20, None);
    assert_eq!((r.exit_code, r.stdout.as_str(), r.timed_out), (Some(0), "agent-ok", false));
}

#[test]
fn exec_timeout_kills() {
    let r = run("default", if cfg!(windows) { "Start-Sleep -Seconds 30" } else { "sleep 30" }, 1, None);
    assert!(r.timed_out && r.duration_ms < 4000, "took {} ms", r.duration_ms);
}

#[cfg(windows)]
mod on_windows {
    use super::*;

    #[test]
    fn start_menu_is_readable() {
        let start = std::time::Instant::now();
        let all = crate::win::start_menu();
        println!("{} entries in {} ms", all.len(), start.elapsed().as_millis());
        assert!(all.len() > 5 && all.iter().all(|(name, id)| !name.is_empty() && !id.is_empty()));
    }

    #[test]
    fn window_names_match_whole_words() {
        use crate::act::has_word;
        assert!(has_word("Muse", "muse") && has_word("New chat - Muse", "muse") && has_word("Muse: Zoë", "zoë"));
        assert!(!has_word("The Museum - Chrome", "muse") && !has_word("amuse", "muse") && !has_word("", "muse"));
        assert!(has_word("amuse muse", "muse"), "a later match counts");
    }

    #[test]
    fn timeout_also_stops_child_programs() {
        // The limit includes PowerShell's own start when none is waiting.
        let r = run("default", "ping -n 30 127.0.0.1", 6, None);
        assert!(r.timed_out && r.duration_ms < 9000, "took {} ms", r.duration_ms);
        assert!(r.stdout.contains("127.0.0.1"), "partial output is kept");
    }

    #[test]
    fn background_programs_do_not_hold_the_call_open() {
        for (shell, command) in [("cmd", "start /b ping -n 8 127.0.0.1"), ("", "cmd /c start /b ping -n 8 127.0.0.1")] {
            let r = run(shell, command, 20, None);
            assert!(!r.timed_out && r.duration_ms < 5000, "{command} took {} ms", r.duration_ms);
        }
    }

    #[test]
    fn text_quotes_and_long_lines_survive() {
        assert_eq!(run("", "Write-Output 'é ü ✓ 日本'", 20, None).stdout, "é ü ✓ 日本");
        assert_eq!(run("", "cmd /c echo é ü ✓", 20, None).stdout, "é ü ✓");
        let r = run("cmd", r#"dir /b "C:\Program Files""#, 20, None);
        assert!(r.exit_code == Some(0) && r.stdout.contains("Common Files"), "{} {}", r.stdout, r.stderr);
        assert_eq!(run("", "'x' * 3000", 20, None).stdout.trim(), "x".repeat(3000), "long lines must not be wrapped");
    }

    #[test]
    fn exit_codes_are_honest() {
        for (command, code) in [
            ("cmd /c exit 5", 5),
            ("exit 7", 7),
            ("Get-Item C:\\nope_xyz", 1),
            ("throw 'boom'", 1),
            ("if (", 1),
            ("cmd /c exit 5; 'done'", 0),
            ("# only a comment", 0),
        ] {
            let r = run("", command, 20, None);
            assert_eq!(r.exit_code, Some(code), "{command}: out={} err={}", r.stdout, r.stderr);
        }
        assert!(run("", "Get-Item C:\\nope_xyz; 'done'", 20, None).stderr.contains("nope_xyz"));
        assert!(run("", "throw 'boom'", 20, None).stderr.contains("boom"));
    }

    #[test]
    fn sessions_remember_and_plain_commands_do_not() {
        run("", "$keep = 41; Set-Location C:\\Windows", 20, Some("t1"));
        assert_eq!(run("", "\"$($keep + 1) $PWD\"", 20, Some("t1")).stdout, "42 C:\\Windows");
        assert_eq!(run("", "\"[$keep]\"", 20, None).stdout, "[]");
        let dead = run("", "exit 3", 20, Some("t1"));
        assert!(dead.exit_code == Some(3) && dead.stderr.contains("ended"));
        assert_eq!(run("", "\"[$keep]\"", 20, Some("t1")).stdout, "[]");
    }

    #[test]
    fn long_output_keeps_both_ends() {
        let r = exec::run(&exec::Task { shell: "", command: "1..5000", cwd: None, timeout_secs: 30, max_output: 600, session: None }).expect("exec");
        assert!(r.stdout.starts_with("1\n2\n") && r.stdout.ends_with("5000") && r.stdout.len() < 800);
    }

    #[test]
    fn unknown_shell_is_an_error() {
        assert!(exec::run(&exec::Task { shell: "fish", command: "x", cwd: None, timeout_secs: 5, max_output: 100, session: None }).is_err());
    }

    #[test]
    fn keys_are_parsed_by_layout() {
        assert_eq!(input::parse_keys("ctrl+s"), Ok((vec![0x11], 0x53)));
        assert_eq!(input::parse_keys("ctrl+shift+t"), Ok((vec![0x11, 0x10], 0x54)));
        assert_eq!(input::parse_keys("f5"), Ok((vec![], 0x74)));
        assert_eq!(input::parse_keys("Enter"), Ok((vec![], 0x0D)));
        // "." used to send Delete and "-" used to send Insert.
        assert_ne!(input::parse_keys(".").map(|k| k.1), Ok(0x2E));
        assert_ne!(input::parse_keys("-").map(|k| k.1), Ok(0x2D));
        assert!(input::parse_keys("ctrl++").is_ok() && input::parse_keys("+").is_ok());
        assert!(input::parse_keys("hyper+x").is_err() && input::parse_keys("banana").is_err());
    }

    fn el(id: u32, role: &'static str, name: &str) -> uia::El {
        uia::El { id, role, name: name.into(), w: 50, h: 20, enabled: true, ..Default::default() }
    }

    #[test]
    fn controls_are_chosen_by_meaning_not_by_luck() {
        let els = [
            el(1, "text", "Send us feedback"),
            el(2, "button", "Send"),
            el(3, "button", "Send later"),
            el(4, "edit", "Subject"),
            el(5, "button", "Delete"),
            el(6, "button", "Delete"),
        ];
        let id = |on: &str, text| uia::choose(&els, on, text).map(|e| e.id);
        assert_eq!(id("send", false), Ok(2));
        assert_eq!(id("@e3", false), Ok(3));
        assert_eq!(id("subj", true), Ok(4));
        let twice = id("Delete", false).expect_err("two buttons share this name");
        assert!(twice.contains("e5") && twice.contains("e6"));
        assert!(id("Archive", false).expect_err("missing").contains("Closest"));
        let mut low = el(7, "edit", "Write to us");
        low.y = 900;
        assert_eq!(uia::choose(&[els[3].clone(), low], "text box", true).map(|e| e.id), Ok(7));
        assert!(id("e99", false).is_err() && id("", false).is_err());
    }

    #[test]
    fn a_name_used_twice_means_the_inner_control() {
        let mut els = [
            el(1, "combobox", "File name:"),
            el(2, "edit", "File name:"),
            el(3, "listitem", "Triangle"),
            el(4, "button", "Triangle"),
            el(5, "text", "I clicked menuitem File and it opened"),
            el(6, "menuitem", "File"),
        ];
        els[0].w = 200;
        els[2].w = 200;
        let id = |on: &str, text| uia::choose(&els, on, text).map(|e| e.id);
        assert_eq!(id("File name", true), Ok(2));
        assert_eq!(id("Triangle", false), Ok(4));
        assert_eq!(id("menuitem File", false), Ok(6));
        assert_eq!(id("listitem Triangle", false), Ok(3));
    }

    #[test]
    fn file_lists_take_one_line_per_file() {
        let mut row = el(1, "listitem", "notes.txt");
        row.w = 400;
        let cell = |id, value: &str| uia::El { value: value.into(), ..el(id, "edit", "column") };
        let mut search = el(9, "edit", "Search");
        (search.focusable, search.y) = (true, 300);
        // Explorer calls the first cell not focusable and the others focusable.
        let mut date = cell(3, "\u{200e}24-12-2026");
        date.focusable = true;
        let shown = uia::useful(vec![row, cell(2, "notes.txt"), date, cell(4, "1 KB"), search], (0, 0, 800, 600), false);
        assert_eq!(shown.len(), 2);
        assert_eq!(shown[0].value, "24-12-2026, 1 KB");
        // A text box in a list entry on a web page stays a text box.
        let mut page = el(1, "listitem", "Buy milk");
        page.w = 400;
        let mut field = el(2, "edit", "Edit todo");
        (field.focusable, field.value) = (true, "Buy milk".into());
        assert_eq!(uia::useful(vec![page, field], (0, 0, 800, 600), false).len(), 2);
    }

    #[test]
    fn pasting_puts_the_clipboard_back() {
        use crate::clipboard::{copied_text, paste};
        let before = copied_text();
        let mut seen = None;
        // Reading the clipboard stands in for an app that pastes.
        let taken = paste("line one\nline two", || { seen = copied_text(); Ok(()) }, || true);
        assert_eq!((taken, seen.as_deref()), (Ok(Some(true)), Some("line one\r\nline two")));
        assert_eq!(copied_text(), before);
        assert_eq!(paste("x", || Err("lost focus".into()), || true), Err("lost focus".into()));
        assert_eq!(copied_text(), before);
    }

    #[test]
    fn bad_steps_explain_themselves() {
        let ask = |t: &str| act::run_steps(&Parser::parse(t).expect("json"));
        for t in [r#"{"steps":[]}"#, r#"{"steps":[{"on":"x"}],"see":false}"#, r#"{"steps":[{"do":"dance"}],"see":false}"#] {
            let r = ask(t);
            assert!(!r.ok && r.text.contains("click"), "{}", r.text);
        }
        let r = ask(r#"[{"do":"run","command":"'hi'"},{"do":"run","command":"exit 4"},{"do":"run","command":"'never'"}]"#);
        assert!(!r.ok && r.text.contains("1 ok run") && r.text.contains("exit code 4") && r.text.contains("1 later step"), "{}", r.text);
    }

    /// Runs on a real desktop (GitHub's Windows machine in CI).
    #[test]
    fn live_window_list_and_screenshot() {
        let t0 = Instant::now();
        let windows = win::list(true).len();
        let list_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let t0 = Instant::now();
        let shot = shot::take(None, 1024).map(|s| s.jpeg.len());
        let shot_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(win::desktop_blocked().is_some() || shot.as_ref().map(|b| *b > 500).unwrap_or(false), "{shot:?}");
        let report = format!("windows={windows} list_ms={list_ms:.1} screenshot_ms={shot_ms:.1}");
        println!("{report}");
        if let Ok(summary) = env::var("GITHUB_STEP_SUMMARY") {
            if let Ok(mut f) = OpenOptions::new().append(true).open(summary) {
                let _ = writeln!(f, "### pc-agent eyes timing\n\n`{report}`");
            }
        }
    }
}
