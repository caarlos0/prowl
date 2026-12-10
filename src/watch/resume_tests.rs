use super::*;
use clap::Parser;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStringExt;
use std::process::Stdio;
use uncurses::ansi::program_resume::TOKEN_ENV;
use uncurses::color::Profile;
use uncurses::event::{Key, KeyModifiers, Mouse};
use uncurses::layout::Position;

const TOKEN: &str = "test-resume-token-123456789";

fn lifecycle_test_name() -> String {
    let module = module_path!()
        .split_once("::")
        .map_or(module_path!(), |(_, rest)| rest);
    format!("{module}::lifecycle")
}

#[test]
fn watch_queries_only_used_capabilities() {
    let output = child_output("probe-queries");
    for query in [
        "\x1b[6n",
        "\x1b[?u",
        "\x1b[?2026$p",
        "\x1b[?2027$p",
        "\x1b[?2048$p",
        "\x1bP+q524742\x1b\\",
        "\x1bP+q5463\x1b\\",
        "\x1b[c",
    ] {
        assert!(output.contains(query), "missing {query:?}: {output:?}");
    }
    for query in ["\x1b[>q", "\x1b[?4m"] {
        assert!(!output.contains(query), "unexpected {query:?}: {output:?}");
    }
    // Bracketed paste prevents pasted shortcuts from acting as key presses.
    assert!(output.contains("\x1b[?2004h"));
}

#[test]
fn narrow_watch_skips_the_width_probe() {
    let output = child_output("narrow-probe");
    assert!(!output.contains("\x1b[6n"), "{output:?}");
}

#[test]
fn watch_skips_color_queries_when_color_is_disabled() {
    let output = child_output("no-color-probe");
    for query in ["\x1bP+q524742\x1b\\", "\x1bP+q5463\x1b\\"] {
        assert!(!output.contains(query), "unexpected {query:?}: {output:?}");
    }
    assert!(output.contains("\x1b[?2026$p"));
}

#[test]
fn lifecycle() {
    if let Ok(case) = std::env::var("PROWL_RESUME_TEST") {
        run_child(&case);
        return;
    }

    for (case, reports, clears) in [
        ("q", 1, 1),
        ("Q", 1, 1),
        ("esc", 1, 1),
        ("ctrl+c", 1, 1),
        ("search", 1, 1),
        ("search-esc", 1, 0),
        ("filter-esc", 1, 0),
        ("tab", 2, 0),
        ("mouse", 2, 0),
        ("resume", 2, 0),
        ("capabilities", 1, 0),
        ("drain-capabilities", 1, 0),
        ("quit-before-resize", 1, 1),
        ("resume-before-resize", 2, 1),
        ("apple-color", 1, 0),
        ("signal", 1, 0),
        ("error", 1, 0),
        ("invalid", 1, 1),
        ("oversize", 1, 1),
        ("bad-token", 0, 0),
        ("bad-token-utf8", 0, 0),
        ("no-token", 0, 0),
        ("once", 0, 0),
        ("once-apple-color", 0, 0),
    ] {
        let output = child_output(case);
        assert_eq!(
            output.matches(":argv=").count(),
            reports,
            "{case}: {output:?}"
        );
        assert_eq!(
            output.matches(":clear=1:mac=").count(),
            clears,
            "{case}: {output:?}"
        );
        assert!(!output.contains(TOKEN), "{case}: token exposed");
        if case == "drain-capabilities" {
            assert!(!output.contains("\x1b[?2048h"), "{case}: {output:?}");
        }
        if case == "once-apple-color" {
            assert!(output.contains("38;2;180;190;254"), "{case}: {output:?}");
        }
        if matches!(
            case,
            "invalid" | "oversize" | "bad-token" | "bad-token-utf8"
        ) {
            assert!(
                output.contains("warning: program resume unavailable"),
                "{case}: {output:?}"
            );
        }
        if matches!(case, "tab" | "mouse") {
            assert!(output.contains("cmV2aWV3cw=="), "{case}: {output:?}");
        }
        // Only the watch probes the terminal; its batch ends with Primary DA.
        assert_eq!(
            output.contains("\x1b[c"),
            !case.starts_with("once"),
            "{case}: {output:?}"
        );
    }
}

fn child_output(case: &str) -> String {
    let mut master = -1;
    let mut slave = -1;
    let mut size = libc::winsize {
        ws_row: 24,
        ws_col: if case == "narrow-probe" { 2 } else { 100 },
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty initializes both descriptors; the pointers remain valid for the call.
    let result = unsafe {
        libc::openpty(
            &raw mut master,
            &raw mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut size,
        )
    };
    assert_eq!(result, 0, "openpty: {}", std::io::Error::last_os_error());
    // SAFETY: successful openpty returns owned, distinct descriptors.
    let mut master = unsafe { std::fs::File::from_raw_fd(master) };
    // SAFETY: this is the owned slave descriptor returned by openpty.
    let slave = unsafe { std::fs::File::from_raw_fd(slave) };
    let mut command = crate::cmd::command(std::env::current_exe().unwrap());
    let selector = lifecycle_test_name();
    command
        .args(["--exact", &selector, "--nocapture"])
        .env("PROWL_RESUME_TEST", case)
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave));
    match case {
        "no-token" => {
            command.env_remove(TOKEN_ENV);
        }
        "bad-token" => {
            command.env(TOKEN_ENV, "short");
        }
        "bad-token-utf8" => {
            command.env(TOKEN_ENV, std::ffi::OsString::from_vec(vec![0xff]));
        }
        _ => {
            command.env(TOKEN_ENV, TOKEN);
        }
    }
    if matches!(case, "apple-color" | "once-apple-color") {
        command
            .env("TERM_PROGRAM", "Apple_Terminal")
            .env("TERM_PROGRAM_VERSION", "470")
            .env("TERM", "xterm")
            .env_remove("COLORTERM")
            .env_remove("NO_COLOR");
    }
    if matches!(case, "probe-queries" | "capabilities" | "no-color-probe") {
        command
            .env("TERM", "xterm-256color")
            .env_remove("TERM_PROGRAM")
            .env_remove("COLORTERM")
            .env_remove("NO_COLOR")
            .env_remove("CI")
            .env_remove("WT_SESSION")
            .env_remove("GOOGLE_CLOUD_SHELL");
    }
    if case == "no-color-probe" {
        command.env("NO_COLOR", "1");
    }
    let mut child = command.spawn().unwrap();
    drop(command);
    let mut bytes = Vec::new();
    if matches!(
        case,
        "drain-capabilities" | "quit-before-resize" | "resume-before-resize"
    ) {
        read_until(&mut master, &mut bytes, b"\x1b[c");
        master.write_all(b"\x1b[?2048;2$y\x1b[?62;1c").unwrap();
        if case == "quit-before-resize" {
            master.write_all(b"q").unwrap();
        } else if case == "resume-before-resize" {
            read_until(&mut master, &mut bytes, b"\x1b[?2048h");
            master.write_all(b"\x1b[48;24;100;0;0t").unwrap();
        }
        if case != "drain-capabilities" {
            read_until(&mut master, &mut bytes, b"DRAIN_RESIZE_TEST");
            master.write_all(b"\x1b[48;24;100;0;0t").unwrap();
        }
    }
    match master.read_to_end(&mut bytes) {
        Ok(_) => {}
        Err(error) if error.raw_os_error() == Some(libc::EIO) => {}
        Err(error) => panic!("reading PTY for {case}: {error}"),
    }
    let status = child.wait().unwrap();
    let output = String::from_utf8_lossy(&bytes).into_owned();
    assert!(status.success(), "{case}: {status}, {output:?}");
    output
}

fn read_until(master: &mut std::fs::File, bytes: &mut Vec<u8>, marker: &[u8]) {
    while !bytes.ends_with(marker) {
        let mut byte = [0];
        master.read_exact(&mut byte).unwrap();
        bytes.push(byte[0]);
    }
}

fn run_child(case: &str) {
    let cli = Cli::try_parse_from(["prowl", "--no-cache"]).unwrap();
    let repo = Repo::parse("owner/project").unwrap();
    let (client, _) = github::fake::client([]);
    if case == "once-apple-color" {
        once_apple_color(&repo);
        return;
    }
    if case == "once" {
        let _ = run_once_interactive(Terminal::stdio(), &cli, &client, &repo);
        return;
    }
    let mut app = App::start(Terminal::stdio(), &cli, &client, &repo).unwrap();
    match case {
        "q" | "Q" | "esc" | "ctrl+c" => assert_quit(&mut app, case),
        "search" => {
            app.ui.searching = true;
            assert!(matches!(
                app.handle_event(&Event::KeyPress("ctrl+c".parse::<Key>().unwrap()))
                    .unwrap(),
                Flow::Quit
            ));
        }
        "search-esc" => {
            app.ui.searching = true;
            assert!(matches!(
                app.handle_event(&Event::KeyPress("esc".parse::<Key>().unwrap()))
                    .unwrap(),
                Flow::Continue
            ));
        }
        "filter-esc" => {
            app.ui.search = "filter".into();
            assert!(matches!(
                app.handle_event(&Event::KeyPress("esc".parse::<Key>().unwrap()))
                    .unwrap(),
                Flow::Continue
            ));
        }
        "tab" => {
            app.handle_event(&Event::KeyPress("tab".parse::<Key>().unwrap()))
                .unwrap();
            assert_eq!(app.ui.view, View::Reviews);
        }
        "mouse" => {
            app.enter_alt().unwrap();
            app.redraw().unwrap();
            let click =
                Event::MouseClick(Mouse::new(12, 0, MouseButton::Left, KeyModifiers::empty()));
            app.handle_event(&click).unwrap();
            assert_eq!(app.ui.view, View::Reviews);
            app.handle_event(&click).unwrap();
        }
        "resume" => {
            app.program.pause().unwrap();
            app.resume_after_suspend().unwrap();
        }
        "capabilities" => assert_capabilities(&mut app),
        "drain-capabilities" => assert_drained(&mut app),
        "quit-before-resize" => quit_before_resize(&mut app),
        "resume-before-resize" => resume_before_resize(&mut app),
        "apple-color" => assert_apple_color(&mut app),
        "signal" => {
            TERMINATION_REQUESTED.store(true, Ordering::Release);
            app.run().unwrap();
        }
        "error" => {
            app.enter_alt().unwrap();
            // SAFETY: duplicate stdout so the test can restore it after forcing a write error.
            let saved = unsafe { libc::dup(libc::STDOUT_FILENO) };
            assert!(saved >= 0);
            // SAFETY: stdout is restored before the test harness writes again.
            assert_eq!(unsafe { libc::close(libc::STDOUT_FILENO) }, 0);
            let result = app.handle_event(&Event::KeyPress("?".parse::<Key>().unwrap()));
            // SAFETY: saved is an open duplicate of stdout; restore and release it.
            assert_eq!(
                unsafe { libc::dup2(saved, libc::STDOUT_FILENO) },
                libc::STDOUT_FILENO
            );
            // SAFETY: saved is owned by this test and no longer needed.
            assert_eq!(unsafe { libc::close(saved) }, 0);
            assert!(result.is_err());
        }
        "invalid" | "oversize" => invalid_report(&mut app, case, &repo),
        "bad-token" | "bad-token-utf8" | "no-token" | "probe-queries" | "narrow-probe"
        | "no-color-probe" => {}
        _ => panic!("unknown case: {case}"),
    }
    app.stop().unwrap();
}

fn once_apple_color(repo: &Repo) {
    let cli = Cli::try_parse_from(["prowl", "--no-cache", "--once", "--view", "reviews"]).unwrap();
    let (client, _) = github::fake::client([
        ("GET /user".to_string(), r#"{"login":"me"}"#.to_string()),
        (
            "POST /graphql".to_string(),
            r#"{"data":{"requested":{"issueCount":0,"nodes":[]},"reviewed":{"issueCount":0,"nodes":[]},"reviewedMerged":{"nodes":[]}}}"#.to_string(),
        ),
    ]);
    run_once_interactive(Terminal::stdio(), &cli, &client, repo).unwrap();
}

fn assert_drained(app: &mut App<'_>) {
    app.probing.drain(&mut app.program).unwrap();
    assert!(!app.probing.awaiting_reply());
}

fn assert_quit(app: &mut App<'_>, key: &str) {
    assert!(matches!(
        app.handle_event(&Event::KeyPress(key.parse::<Key>().unwrap()))
            .unwrap(),
        Flow::Quit
    ));
}

fn assert_apple_color(app: &mut App<'_>) {
    assert_eq!(app.program.screen().color_profile(), Profile::TrueColor);
    app.handle_event(&Event::PrimaryDeviceAttributes(vec![Some(1), Some(2)]))
        .unwrap();
    assert_eq!(app.program.screen().color_profile(), Profile::TrueColor);
}

fn assert_capabilities(app: &mut App<'_>) {
    use uncurses::ansi::mode::{Mode, ModeSetting};
    use uncurses::text::WidthMode;

    assert!(!app.program.screen().synchronized_output());
    assert!(!app.program.screen().eaw_wide());
    assert_eq!(app.program.screen().width_mode(), WidthMode::Wc);
    assert_eq!(app.program.screen().color_profile(), Profile::Ansi256);
    for event in [
        Event::CursorPosition {
            position: Position::new(2, 0),
            page: 0,
        },
        Event::ModeReport {
            mode: Mode::SYNCHRONIZED_OUTPUT,
            setting: ModeSetting::Reset,
        },
        Event::ModeReport {
            mode: Mode::UNICODE_CORE,
            setting: ModeSetting::Reset,
        },
        Event::Termcap {
            recognized: true,
            entries: vec![("RGB".into(), None)],
        },
    ] {
        app.handle_event(&event).unwrap();
    }
    assert!(!app.program.screen().synchronized_output());
    assert!(!app.program.screen().eaw_wide());
    assert_eq!(app.program.screen().width_mode(), WidthMode::Wc);
    assert_eq!(app.program.screen().color_profile(), Profile::Ansi256);
    app.handle_event(&Event::KittyKeyboardEnhancements(
        KittyKeyboardFlags::empty(),
    ))
    .unwrap();
    assert_eq!(
        app.program.state().kitty_keyboard(),
        Some(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    app.handle_event(&Event::PrimaryDeviceAttributes(vec![Some(62)]))
        .unwrap();
    assert!(app.program.screen().synchronized_output());
    assert!(app.program.screen().eaw_wide());
    assert_eq!(app.program.screen().width_mode(), WidthMode::Grapheme);
    assert_eq!(app.program.screen().color_profile(), Profile::TrueColor);

    app.handle_event(&Event::ModeReport {
        mode: Mode::BACKARROW_KEY,
        setting: ModeSetting::Set,
    })
    .unwrap();
    assert_eq!(
        app.probing.capabilities().mode(Mode::BACKARROW_KEY),
        Some(ModeSetting::Set)
    );
}

fn quit_before_resize(app: &mut App<'_>) {
    let mut quit = false;
    while !quit {
        assert!(
            app.program
                .poll_event(Some(Duration::from_secs(2)))
                .unwrap()
        );
        while let Some(event) = app.program.try_read_event().unwrap() {
            if matches!(app.handle_event(&event).unwrap(), Flow::Quit) {
                quit = true;
                break;
            }
        }
    }
    drain_resize(app);
}

fn resume_before_resize(app: &mut App<'_>) {
    while app.probing.awaiting_replies_or_resize() {
        assert!(
            app.program
                .poll_event(Some(Duration::from_secs(2)))
                .unwrap()
        );
        while let Some(event) = app.program.try_read_event().unwrap() {
            app.handle_event(&event).unwrap();
        }
    }
    app.program.pause().unwrap();
    app.resume_after_suspend().unwrap();
    assert!(matches!(
        app.handle_event(&Event::KeyPress("q".parse::<Key>().unwrap()))
            .unwrap(),
        Flow::Quit
    ));
    drain_resize(app);
}

fn drain_resize(app: &mut App<'_>) {
    eprintln!("DRAIN_RESIZE_TEST");
    app.probing.drain(&mut app.program).unwrap();
    assert!(
        !app.program
            .poll_event(Some(Duration::from_millis(100)))
            .unwrap(),
        "the resize report was not drained"
    );
}

fn invalid_report(app: &mut App<'_>, case: &str, repo: &Repo) {
    let arg = if case == "invalid" {
        String::new()
    } else {
        "x".repeat(3000)
    };
    let report_repo = if case == "invalid" {
        Repo {
            owner: "owner".into(),
            name: "bad\nproject".into(),
        }
    } else {
        repo.clone()
    };
    app.resume = Some(
        resume::Resume::from_parts(
            "/usr/bin/prowl".into(),
            "/work".into(),
            [arg.into()],
            &report_repo,
        )
        .unwrap(),
    );
    app.report_resume();
    assert!(app.resume_warning);
    assert!(matches!(
        app.handle_event(&Event::KeyPress("?".parse::<Key>().unwrap()))
            .unwrap(),
        Flow::Continue
    ));
}
