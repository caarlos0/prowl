use std::collections::HashSet;

use clap::Parser;
use uncurses::buffer::{Surface, TextBuffer};
use uncurses::color::Profile;
use uncurses::event::{Event, KeyCode, KeyModifiers, MouseButton};
use uncurses::layout::Position;
use uncurses::screen::Screen;
use uncurses::text::Encode;

use super::*;
use crate::changes::{Changes, Tracker};
use crate::cli::{Cli, View};
use crate::fetch::{FetchIssue, FetchScope};
use crate::paint::{
    self, FrameChrome, FrameContent, paint_watch_frame, render_to_string, watch_body,
};
use crate::schedule::Schedule;
use crate::test_support::{merged_row, queue_row, queued_open_row, review_row, ui, watch_frame};
use crate::{Sections, Ui, Visibility, commits, github, merged, nav, prs, reviews, status};

fn mouse_click(
    ui: &mut Ui,
    sections: &Sections,
    screen: &TextBuffer,
    x: u16,
    y: u16,
) -> Option<String> {
    ui.mouse_event(
        screen,
        sections,
        "",
        Some(("5m", false)),
        true,
        &Event::MouseClick(uncurses::event::Mouse::new(
            x,
            y,
            MouseButton::Left,
            KeyModifiers::empty(),
        )),
    )
}

fn link_position(screen: &TextBuffer, url: &str) -> Position {
    (0..screen.height())
        .flat_map(|y| (0..screen.width()).map(move |x| Position::new(x, y)))
        .find(|position| {
            screen
                .cell(*position)
                .unwrap()
                .link()
                .is_some_and(|link| link.url == url)
        })
        .unwrap_or_else(|| panic!("missing link: {url}"))
}

#[test]
fn pause_status_keeps_both_resets_visible_at_80_columns() {
    let reset = chrono::DateTime::from_timestamp(1_700_000_120, 0).unwrap();
    let quotas = [
        github::Quota {
            name: "core",
            used: 2501,
            limit: 5000,
            reset,
        },
        github::Quota {
            name: "graphql",
            used: 2501,
            limit: 5000,
            reset: reset + chrono::TimeDelta::minutes(1),
        },
    ];
    let status = quota_pause_status(&quotas, 50).unwrap();
    let ui = ui(View::Mine);
    let mut canvas = TextBuffer::new(80, 12);
    paint::paint_watch_frame_with_warnings(
        &mut canvas,
        FrameContent {
            sections: &Sections::EMPTY,
            ui: &ui,
            changes: &Changes::default(),
            warnings: &[],
            ascii: true,
        },
        FrameChrome {
            status: &status,
            footer: Some(("5m", false)),
        },
        true,
    );
    let output = canvas.display_with(Profile::Disabled).to_string();
    assert!(
        output.contains("core 2501/5000 used (>50%), resets 2023-11-14T22:15:20Z"),
        "{output}"
    );
    assert!(
        output.contains("graphql 2501/5000 used (>50%), resets 2023-11-14T22:16:20Z"),
        "{output}"
    );
}

#[test]
fn quota_paused_tick_skips_dispatch_and_manual_retries_failed_identity() {
    let (client, fake) = github::fake::client([]);
    let now = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    fake.set_now(now);
    fake.set_response(
        "GET /user",
        403,
        &[
            ("x-ratelimit-limit", "100"),
            ("x-ratelimit-used", "51"),
            ("x-ratelimit-reset", "1700000060"),
        ],
        "error",
    );
    let mut schedule = Schedule::default();
    let paused = !client.exceeded_quotas(50).unwrap().is_empty();
    assert!(schedule.admit(View::Mine, false, paused, true).is_some());
    assert!(client.me().is_err());
    let paused = !client.exceeded_quotas(50).unwrap().is_empty();
    if schedule.admit(View::Mine, false, paused, true).is_some() {
        client.me().unwrap();
    }
    assert_eq!(fake.requests(), ["GET /user"]);
    fake.set_response(
        "GET /user",
        200,
        &[
            ("x-ratelimit-limit", "100"),
            ("x-ratelimit-used", "50"),
            ("x-ratelimit-reset", "1700000060"),
        ],
        r#"{"login":"me"}"#,
    );
    let due = schedule.admit(View::Mine, true, paused, true).unwrap();
    assert!(due.includes(View::Mine) && due.includes(View::Reviews) && due.shipments());
    assert_eq!(client.me().unwrap(), "me");
    assert_eq!(client.exceeded_quotas(50).unwrap(), []);
    assert!(schedule.admit(View::Mine, false, false, true).is_some());
}

#[test]
fn fullscreen_resize_repaints_even_at_the_same_size() {
    // Pins the uncurses contract this code leans on: an explicit resize
    // re-establishes the area whatever the size, because a font or window
    // change can move rendered columns while the cell grid stays put.
    let mut screen = Screen::new(Vec::new(), (10, 2));
    screen.set_fullscreen(true);
    screen.set_str((0, 0), "old", None);
    screen.render().unwrap();
    let first = screen.writer().len();

    screen.resize((10, 2));
    screen.render().unwrap();

    assert!(screen.writer().len() > first);
    let output = String::from_utf8_lossy(screen.writer());
    assert_eq!(output.matches("old").count(), 2);
}

#[test]
fn ctrl_c_quits_while_search_is_open() {
    use uncurses::event::Key;

    let ctrl_c = Event::KeyPress(Key::new(KeyCode::Char('c'), KeyModifiers::CTRL).normalized());
    let q = Event::KeyPress(Key::new(KeyCode::Char('q'), KeyModifiers::empty()).normalized());

    assert_eq!(classify_search(&ctrl_c), SearchAction::Quit);
    assert_eq!(classify_search(&q), SearchAction::Text("q"));
}

#[test]
fn reported_key_repeats_follow_normal_bindings() {
    use uncurses::event::Key;

    let repeat = |code| {
        let mut key = Key::new(code, KeyModifiers::empty()).normalized();
        key.repeat = true;
        Event::KeyPress(key)
    };
    let down = repeat(KeyCode::Char('j'));
    assert!(matches!(classify(&down), Action::Move(nav::Move::Down)));
    assert_eq!(classify_search(&down), SearchAction::Text("j"));
    assert_eq!(
        classify_search(&repeat(KeyCode::Backspace)),
        SearchAction::Backspace
    );
}

#[test]
fn search_uses_produced_text_instead_of_key_codes() {
    use uncurses::event::Key;

    for (code, text) in [
        (KeyCode::Space, " "),
        (KeyCode::Char('R'), "R"),
        (KeyCode::Char('!'), "!"),
    ] {
        let event = Event::KeyPress(Key::new(code, KeyModifiers::empty()).normalized());
        assert_eq!(classify_search(&event), SearchAction::Text(text));
    }

    for text in ["!", "e\u{301}", "enter", "backspace", "esc"] {
        let mut key = Key::new(KeyCode::Char('1'), KeyModifiers::SHIFT);
        key.text = Some(text.to_owned());
        let event = Event::KeyPress(key.normalized());
        assert_eq!(classify_search(&event), SearchAction::Text(text));
    }
}

#[test]
fn search_matches_commands_and_ignores_non_text_keys() {
    use uncurses::event::Key;

    for (code, modifiers, expected) in [
        (
            KeyCode::Backspace,
            KeyModifiers::empty(),
            SearchAction::Backspace,
        ),
        (KeyCode::Escape, KeyModifiers::empty(), SearchAction::Esc),
        (
            KeyCode::Char('z'),
            KeyModifiers::CTRL,
            SearchAction::Suspend,
        ),
        (KeyCode::Char('x'), KeyModifiers::ALT, SearchAction::None),
        (KeyCode::Space, KeyModifiers::CTRL, SearchAction::None),
        (KeyCode::Up, KeyModifiers::empty(), SearchAction::None),
    ] {
        let event = Event::KeyPress(Key::new(code, modifiers).normalized());
        assert_eq!(classify_search(&event), expected, "{event:?}");
    }
}

#[test]
fn shift_enter_opens_a_section_but_only_applies_an_active_search() {
    use uncurses::event::Key;

    let enter = Event::KeyPress(Key::new(KeyCode::Enter, KeyModifiers::empty()).normalized());
    let shift_enter = Event::KeyPress(Key::new(KeyCode::Enter, KeyModifiers::SHIFT).normalized());
    assert!(matches!(classify(&enter), Action::Open), "{enter:?}");
    assert!(
        matches!(classify(&shift_enter), Action::OpenSection),
        "{shift_enter:?}"
    );
    assert_eq!(classify_search(&enter), SearchAction::Enter);
    assert_eq!(classify_search(&shift_enter), SearchAction::Enter);
    let keypad_enter = Event::KeyPress("kpenter".parse::<Key>().unwrap());
    let shifted_keypad_enter = Event::KeyPress("shift+kpenter".parse::<Key>().unwrap());
    assert!(matches!(classify(&keypad_enter), Action::Open));
    assert!(matches!(
        classify(&shifted_keypad_enter),
        Action::OpenSection
    ));
    assert_eq!(classify_search(&keypad_enter), SearchAction::Enter);
    assert_eq!(classify_search(&shifted_keypad_enter), SearchAction::Enter);
    for modifiers in [
        KeyModifiers::CTRL,
        KeyModifiers::ALT,
        KeyModifiers::CTRL | KeyModifiers::SHIFT,
    ] {
        let event = Event::KeyPress(Key::new(KeyCode::Enter, modifiers).normalized());
        assert!(matches!(classify(&event), Action::None), "{event:?}");
        assert_eq!(classify_search(&event), SearchAction::None);
    }
}

#[test]
fn read_keys_are_distinct_from_refresh_and_search_text() {
    use uncurses::event::Key;

    let read = Event::KeyPress(Key::new(KeyCode::Char('r'), KeyModifiers::empty()).normalized());
    let refresh = Event::KeyPress(Key::new(KeyCode::Char('r'), KeyModifiers::CTRL).normalized());
    assert!(matches!(classify(&read), Action::MarkRead));
    assert!(matches!(classify(&refresh), Action::Refresh));
    assert_eq!(classify_search(&read), SearchAction::Text("r"));
    assert_eq!(classify_search(&refresh), SearchAction::None);
    for modifiers in [
        KeyModifiers::empty(),
        KeyModifiers::SHIFT,
        KeyModifiers::CAPS_LOCK,
    ] {
        let read_all = Event::KeyPress(Key::new(KeyCode::Char('R'), modifiers).normalized());
        assert!(
            matches!(classify(&read_all), Action::MarkAllRead),
            "{read_all:?}"
        );
        assert_eq!(classify_search(&read_all), SearchAction::Text("R"));
    }
}

#[test]
fn mark_read_clears_only_the_selected_visible_pr() {
    let sections = Sections {
        prs: Some(vec![queued_open_row(1)]),
        queue: Some(vec![queue_row(1, true, true), queue_row(2, false, false)]),
        merged: Some(vec![merged_row(3), merged_row(4)]),
        ..Sections::EMPTY
    };
    let mut ui = ui(View::Mine);
    let visible = Visibility::all(&sections);
    let mut unread = Changes {
        status_changed: [1, 2].into(),
        newly_merged: [3, 4].into(),
    };
    // The queued open PR is deduplicated: index 2 is the first merged PR.
    ui.selected = Some(2);
    let frame = watch_frame(&sections, &ui, 120, 2);
    assert!(
        frame
            .display_with(Profile::Disabled)
            .to_string()
            .contains("merged-3")
    );
    assert_eq!(
        ui.copy_text(&sections, visible, "{url}", false),
        Some(("https://merged/3".into(), 1))
    );
    assert_eq!(
        ui.copy_text(&sections, visible, "{url}", true),
        Some(("- https://merged/3\n- https://merged/4".into(), 2))
    );
    ui.mark_read(&sections, visible, &mut unread, false);
    assert_eq!(unread.status_changed, [1, 2].into());
    assert_eq!(unread.newly_merged, [4].into());
    assert_eq!(ui.selected, Some(2));

    ui.selected = Some(0);
    ui.mark_read(&sections, visible, &mut unread, false);
    assert_eq!(unread.status_changed, [2].into());
    assert_eq!(unread.newly_merged, [4].into());

    ui.search = "merged-4".into();
    let mut filtered = None;
    let shown = ui.shown(&sections, &mut filtered);
    ui.mark_read(shown, Visibility::all(shown), &mut unread, false);
    assert_eq!(unread.status_changed, [2].into());
    assert!(unread.newly_merged.is_empty());
}

#[test]
fn mark_read_ignores_absent_selection_and_shipments() {
    let sections = Sections {
        merged: Some(vec![merged_row(1)]),
        commits: Some(commits::CommitStats::Available {
            upcoming: Some(commits::Bucket {
                count: commits::Count {
                    mine: 1,
                    capped: false,
                },
                url: "https://compare/1".into(),
            }),
            releases: vec![],
        }),
        ..Sections::EMPTY
    };
    let visible = Visibility::all(&sections);
    let mut ui = ui(View::Mine);
    let mut unread = Changes {
        newly_merged: [1].into(),
        ..Changes::default()
    };
    for selected in [None, Some(1), Some(2)] {
        ui.selected = selected;
        ui.mark_read(&sections, visible, &mut unread, false);
        assert_eq!(unread.newly_merged, [1].into(), "selected={selected:?}");
    }
    ui.selected = Some(0);
    ui.search = "no matches".into();
    ui.mark_read(&sections, visible, &mut unread, false);
    assert_eq!(unread.newly_merged, [1].into());
}

#[test]
fn mark_all_read_includes_hidden_and_filtered_prs_in_either_view() {
    let sections = Sections {
        prs: Some(vec![queued_open_row(1)]),
        merged: Some(vec![merged_row(2)]),
        ..Sections::EMPTY
    };
    for view in [View::Mine, View::Reviews] {
        let ui = Ui {
            search: "no matches".into(),
            ..ui(view)
        };
        let mut unread = Changes {
            status_changed: [1].into(),
            newly_merged: [2].into(),
        };
        let mut filtered = None;
        let shown = ui.shown(&sections, &mut filtered);
        ui.mark_read(shown, Visibility::default(), &mut unread, true);
        assert!(!unread.any(), "{view:?}: {unread:?}");
    }
}

#[test]
fn unread_marker_survives_selection_help_and_search_until_marked_read() {
    let sections = Sections {
        merged: Some(vec![merged_row(1), merged_row(2)]),
        ..Sections::EMPTY
    };
    let mut unread = Changes {
        newly_merged: [2].into(),
        ..Changes::default()
    };
    let mut ui = ui(View::Mine);
    for selected in [None, Some(1)] {
        ui.selected = selected;
        ui.show_help = selected.is_some();
        let text = render_to_string(&sections, &ui, &unread, None, true, Profile::Disabled);
        let row = text.lines().find(|row| row.contains("merged-2")).unwrap();
        assert!(row.starts_with('>'), "{row}");
    }
    ui.search = "merged-2".into();
    ui.selected = Some(0);
    let mut filtered = None;
    let shown = ui.shown(&sections, &mut filtered);
    let text = render_to_string(shown, &ui, &unread, None, true, Profile::Disabled);
    let row = text.lines().find(|row| row.contains("merged-2")).unwrap();
    assert!(row.starts_with('>'), "{row}");
    ui.mark_read(shown, Visibility::all(shown), &mut unread, false);
    let text = render_to_string(shown, &ui, &unread, None, true, Profile::Disabled);
    let row = text.lines().find(|row| row.contains("merged-2")).unwrap();
    assert!(!row.starts_with('>'), "{row}");
    assert_eq!(ui.selected, Some(0));
}

#[test]
fn copy_formats_selected_links_and_section_lists() {
    let sections = Sections {
        merged: Some(vec![merged_row(1), merged_row(2)]),
        ..Sections::EMPTY
    };
    let ui = Ui {
        selected: Some(1),
        ..ui(View::Mine)
    };
    let visible = Visibility::all(&sections);
    let default = Cli::try_parse_from(["prowl"]).unwrap();
    let markdown = Cli::try_parse_from(["prowl", "--link-format", "[{title}]({url})"]).unwrap();
    for (format, section, expected, count) in [
        (default.link_format.as_str(), false, "https://merged/2", 1),
        (
            default.link_format.as_str(),
            true,
            "- https://merged/1\n- https://merged/2",
            2,
        ),
        (
            markdown.link_format.as_str(),
            false,
            "[merged-2](https://merged/2)",
            1,
        ),
        (
            markdown.link_format.as_str(),
            true,
            "- [merged-1](https://merged/1)\n- [merged-2](https://merged/2)",
            2,
        ),
    ] {
        assert_eq!(
            ui.copy_text(&sections, visible, format, section),
            Some((expected.into(), count)),
            "format={format:?}, section={section}"
        );
    }
    assert_eq!(ui.selected, Some(1));
}

#[test]
fn copy_handles_absent_selection_and_empty_sections() {
    let sections = Sections {
        prs: Some(vec![]),
        merged: Some(vec![merged_row(1)]),
        ..Sections::EMPTY
    };
    let mut ui = ui(View::Mine);
    let visible = Visibility::all(&sections);
    assert_eq!(ui.copy_text(&sections, visible, "{url}", false), None);
    assert_eq!(
        ui.copy_text(&sections, visible, "{url}", true),
        Some(("- https://merged/1".into(), 1))
    );
    ui.selected = Some(1);
    for section in [false, true] {
        assert_eq!(ui.copy_text(&sections, visible, "{url}", section), None);
    }
    ui.selected = Some(0);
    ui.search = "no matches".into();
    for section in [false, true] {
        assert_eq!(ui.copy_text(&sections, visible, "{url}", section), None);
    }
}

#[test]
fn open_and_copy_include_every_offscreen_search_match() {
    let sections = Sections {
        queue: Some((0..=3).map(|n| queue_row(n, n == 0, false)).collect()),
        ..Sections::EMPTY
    };
    let ui = Ui {
        search: "other".into(),
        selected: Some(1),
        ..ui(View::Mine)
    };
    let mut filtered = None;
    let shown = ui.shown(&sections, &mut filtered);
    let visible = Visibility::all(shown);
    assert_eq!(
        ui.copy_text(shown, visible, "[{title}]({url})", true),
        Some((
            "- [queue-1](https://queue/1)\n- [queue-2](https://queue/2)\n- [queue-3](https://queue/3)".into(),
            3,
        ))
    );
    assert_eq!(
        ui.copy_text(shown, visible, "[{title}]({url})", false),
        Some(("[queue-2](https://queue/2)".into(), 1))
    );
    for (section, expected) in [
        (false, vec!["https://queue/2"]),
        (
            true,
            vec!["https://queue/1", "https://queue/2", "https://queue/3"],
        ),
    ] {
        let mut opened = Vec::new();
        ui.open_links(shown, visible, section, |url| {
            opened.push(url.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(opened, expected, "section={section}");
    }
}

#[test]
fn open_links_use_the_selected_row_or_section_in_render_order() {
    let sections = Sections {
        prs: Some(vec![]),
        queue: Some(vec![queue_row(1, true, false), queue_row(2, false, false)]),
        merged: Some(vec![merged_row(3), merged_row(4)]),
        ..Sections::EMPTY
    };
    let visible = Visibility::all(&sections);
    for (selected, section, expected) in [
        (None, false, vec![]),
        (None, true, vec!["https://queue/1", "https://queue/2"]),
        (Some(1), false, vec!["https://queue/2"]),
        (Some(1), true, vec!["https://queue/1", "https://queue/2"]),
        (Some(2), true, vec!["https://merged/3", "https://merged/4"]),
        (Some(4), true, vec![]),
    ] {
        let ui = Ui {
            selected,
            ..ui(View::Mine)
        };
        let mut opened = Vec::new();
        ui.open_links(&sections, visible, section, |url| {
            opened.push(url.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(opened, expected, "selected={selected:?}, section={section}");
        assert_eq!(ui.selected, selected);
    }
}

#[test]
fn open_section_supports_reviews_and_shipments() {
    let sections = Sections {
        reviewed_merged: Some(
            (1..=2)
                .map(|n| reviews::ReviewedMergedRow {
                    number: n,
                    title: format!("reviewed-{n}"),
                    branch: String::new(),
                    author: "other".into(),
                    url: format!("https://reviewed/{n}"),
                    merged_at: None,
                })
                .collect(),
        ),
        commits: Some(commits::CommitStats::Available {
            upcoming: Some(commits::Bucket {
                count: commits::Count {
                    mine: 1,
                    capped: false,
                },
                url: "https://compare/upcoming".into(),
            }),
            releases: vec![commits::Release {
                tag: "v1".into(),
                count: Some(commits::Count {
                    mine: 1,
                    capped: false,
                }),
                url: "https://releases/v1".into(),
                published_at: None,
            }],
        }),
        ..Sections::EMPTY
    };
    for (view, expected) in [
        (
            View::Mine,
            vec!["https://compare/upcoming", "https://releases/v1"],
        ),
        (
            View::Reviews,
            vec!["https://reviewed/1", "https://reviewed/2"],
        ),
    ] {
        let mut opened = Vec::new();
        ui(view)
            .open_links(&sections, Visibility::all(&sections), true, |url| {
                opened.push(url.to_string());
                Ok(())
            })
            .unwrap();
        assert_eq!(opened, expected, "{view:?}");
    }
}

#[test]
fn open_section_stops_at_the_first_failure_and_identifies_the_link() {
    let sections = Sections {
        merged: Some((1..=3).map(merged_row).collect()),
        ..Sections::EMPTY
    };
    let mut attempted = Vec::new();
    let error = ui(View::Mine)
        .open_links(&sections, Visibility::all(&sections), true, |url| {
            attempted.push(url.to_string());
            if attempted.len() == 2 {
                Err(std::io::Error::other("opener unavailable"))
            } else {
                Ok(())
            }
        })
        .unwrap_err();
    assert_eq!(attempted, ["https://merged/1", "https://merged/2"]);
    assert_eq!(
        format!("{error:#}"),
        "opening https://merged/2: opener unavailable"
    );
}

#[test]
fn open_section_with_no_matches_does_not_open_any_links() {
    let sections = Sections {
        merged: Some(vec![merged_row(1)]),
        ..Sections::EMPTY
    };
    let ui = Ui {
        search: "no matches".into(),
        ..ui(View::Mine)
    };
    ui.open_links(&sections, Visibility::all(&sections), true, |url| {
        panic!("unexpected open: {url}")
    })
    .unwrap();
}

#[test]
fn mouse_selects_rows_in_both_views_including_narrow_frames() {
    let sections = Sections {
        prs: Some(vec![queued_open_row(1)]),
        queue: Some(vec![queue_row(1, true, false), queue_row(2, false, false)]),
        merged: Some(vec![merged_row(3)]),
        reviews: Some(vec![review_row(4)]),
        reviewed_merged: Some(vec![reviews::ReviewedMergedRow {
            number: 5,
            title: "reviewed".into(),
            branch: String::new(),
            author: "other".into(),
            url: "https://reviewed/5".into(),
            merged_at: None,
        }]),
        ..Sections::EMPTY
    };
    for view in [View::Mine, View::Reviews] {
        let mut ui = ui(view);
        ui.show_help = true;
        let screen = watch_frame(&sections, &ui, 120, 40);
        let targets = nav::targets_visible(view, &sections, "", Visibility::all(&sections));
        for (index, target) in targets.iter().enumerate() {
            let position = link_position(&screen, target.url);
            for width in [120, 1] {
                let narrow = TextBuffer::new(width, 40);
                assert_eq!(
                    mouse_click(&mut ui, &sections, &narrow, width - 1, position.y),
                    None
                );
                assert_eq!(ui.selected, Some(index));
                assert_eq!(ui.selected_url(&sections).as_deref(), Some(target.url));
            }
            assert_eq!(
                mouse_click(&mut ui, &sections, &screen, position.x, position.y).as_deref(),
                Some(target.url)
            );
        }
    }
}

#[test]
fn mouse_opens_release_cells_instead_of_the_pr_and_skips_url_less_shipments() {
    let mut row = merged_row(1);
    row.release = merged::ReleaseStatus::Shipped(commits::ReleaseRef {
        tag: "v1".into(),
        url: "https://release/v1".into(),
    });
    let sections = Sections {
        merged: Some(vec![row]),
        commits: Some(commits::CommitStats::Available {
            upcoming: None,
            releases: vec![commits::Release {
                tag: "v1".into(),
                count: Some(commits::Count {
                    mine: 1,
                    capped: false,
                }),
                url: "https://release/v1".into(),
                published_at: None,
            }],
        }),
        ..Sections::EMPTY
    };
    let mut ui = ui(View::Mine);
    let screen = watch_frame(&sections, &ui, 120, 20);
    let release = link_position(&screen, "https://release/v1");
    assert_eq!(
        mouse_click(&mut ui, &sections, &screen, release.x, release.y).as_deref(),
        Some("https://release/v1")
    );
    assert_eq!(
        ui.selected_url(&sections).as_deref(),
        Some("https://merged/1")
    );
    let text = screen.display_with(Profile::Disabled).to_string();
    let upcoming = text
        .lines()
        .position(|line| line.contains("upcoming"))
        .unwrap() as u16;
    assert_eq!(mouse_click(&mut ui, &sections, &screen, 20, upcoming), None);
    assert_eq!(ui.selected, Some(0));
    assert_eq!(
        mouse_click(&mut ui, &sections, &screen, 119, upcoming + 1),
        None
    );
    assert_eq!(ui.selected, Some(1));
    assert_eq!(
        ui.selected_url(&sections).as_deref(),
        Some("https://release/v1")
    );
}

#[test]
fn mouse_opens_the_displayed_link_after_a_width_policy_change() {
    use uncurses::text::WidthMode;

    let sections = Sections {
        commits: Some(commits::CommitStats::Available {
            upcoming: Some(commits::Bucket {
                count: commits::Count {
                    mine: 1,
                    capped: false,
                },
                url: "https://upcoming".into(),
            }),
            releases: vec![commits::Release {
                tag: "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}v1".into(),
                count: Some(commits::Count {
                    mine: 1,
                    capped: false,
                }),
                url: "https://release/v1".into(),
                published_at: None,
            }],
        }),
        ..Sections::EMPTY
    };
    let mut ui = ui(View::Mine);
    let mut screen = watch_frame(&sections, &ui, 120, 20);
    assert_eq!(screen.width_mode(), WidthMode::Wc);
    let position = link_position(&screen, "https://upcoming");
    let last = Position::new(position.x + 7, position.y);
    assert_eq!(screen.cell(last).unwrap().content(), "g");

    screen.set_width_mode(WidthMode::Grapheme);

    assert_eq!(
        mouse_click(&mut ui, &sections, &screen, last.x, last.y).as_deref(),
        Some("https://upcoming")
    );
    assert_eq!(
        mouse_click(&mut ui, &sections, &screen, position.x - 1, position.y),
        None
    );
}

#[test]
fn mouse_scroll_and_click_follow_the_filtered_viewport_not_the_pinned_footer() {
    let sections = Sections {
        merged: Some((1..=30).map(merged_row).collect()),
        ..Sections::EMPTY
    };
    let mut ui = Ui {
        search: "merged-2".into(),
        searching: true,
        selected: Some(0),
        ..ui(View::Mine)
    };
    let screen = TextBuffer::new(120, 8);
    let wheel = |button| {
        Event::MouseWheel(uncurses::event::Mouse::new(
            0,
            7,
            button,
            KeyModifiers::empty(),
        ))
    };
    ui.mouse_event(
        &screen,
        &sections,
        "",
        Some(("5m", false)),
        true,
        &wheel(MouseButton::WheelDown),
    );
    assert!(ui.scroll.is_some_and(|offset| offset > 0));
    assert_eq!(ui.selected, Some(0));
    assert!(ui.searching);
    let mut filtered = None;
    let shown = ui.shown(&sections, &mut filtered);
    let frame = watch_frame(shown, &ui, 120, 8);
    let text = frame.display_with(Profile::Disabled).to_string();
    let (y, line) = text
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("merged-2"))
        .unwrap();
    let number = line
        .split_whitespace()
        .next()
        .unwrap()
        .trim_start_matches('#');
    let url = format!("https://merged/{number}");
    let position = link_position(&frame, &url);
    assert_eq!(usize::from(position.y), y);
    let offset = ui.scroll;
    assert_eq!(
        mouse_click(&mut ui, &sections, &frame, 119, position.y),
        None
    );
    assert_eq!(ui.selected_url(&sections), Some(url));
    assert_eq!(ui.scroll, offset);
    assert!(!ui.searching);
    let selected = ui.selected;
    for (x, y) in [(0, 7), (120, 0), (0, 8)] {
        assert_eq!(mouse_click(&mut ui, &sections, &frame, x, y), None);
        assert_eq!(ui.selected, selected);
    }

    for _ in 0..20 {
        ui.mouse_event(
            &screen,
            &sections,
            "",
            Some(("5m", false)),
            true,
            &wheel(MouseButton::WheelUp),
        );
    }
    assert_eq!(ui.scroll, Some(0));
    assert_eq!(ui.selected, selected);
}

#[test]
fn paused_status_keeps_mouse_hit_testing_aligned() {
    let sections = Sections {
        merged: Some(vec![merged_row(2)]),
        ..Sections::EMPTY
    };
    let mut ui = Ui {
        search: "merged-2".into(),
        searching: true,
        ..ui(View::Mine)
    };
    let status = "error: offline\nauto-refresh paused: core 51/100 used (>50%), resets 2023-11-14T22:15:20Z; ^R forces refresh";
    let mut filtered = None;
    let shown = ui.shown(&sections, &mut filtered);
    let mut screen = TextBuffer::new(120, 12);
    let caret = paint::paint_watch_frame_with_warnings(
        &mut screen,
        FrameContent {
            sections: shown,
            ui: &ui,
            changes: &Changes::default(),
            warnings: &[],
            ascii: true,
        },
        FrameChrome {
            status,
            footer: Some(("5m", false)),
        },
        true,
    );
    assert!(caret.is_some());
    let position = link_position(&screen, "https://merged/2");
    let click = |x, y| {
        Event::MouseClick(uncurses::event::Mouse::new(
            x,
            y,
            MouseButton::Left,
            KeyModifiers::empty(),
        ))
    };
    assert_eq!(
        ui.mouse_event(
            &screen,
            &sections,
            status,
            Some(("5m", false)),
            true,
            &click(position.x, position.y)
        )
        .as_deref(),
        Some("https://merged/2")
    );
    assert_eq!(ui.selected, Some(0));
    assert_eq!(
        ui.mouse_event(
            &screen,
            &sections,
            status,
            Some(("5m", false)),
            true,
            &click(0, 11)
        ),
        None
    );
    assert_eq!(ui.selected, Some(0));
}

#[test]
fn mouse_tabs_use_painted_labels_and_ignore_gaps_and_releases() {
    for ascii in [false, true] {
        let screen = TextBuffer::new(120, 20);
        let mut ui = ui(View::Mine);
        let event = |x, release| {
            let mouse = uncurses::event::Mouse::new(x, 0, MouseButton::Left, KeyModifiers::empty());
            if release {
                Event::MouseRelease(mouse)
            } else {
                Event::MouseClick(mouse)
            }
        };
        ui.mouse_event(&screen, &Sections::EMPTY, "", None, ascii, &event(9, true));
        assert_eq!(ui.view, View::Mine);
        ui.mouse_event(&screen, &Sections::EMPTY, "", None, ascii, &event(8, false));
        assert_eq!(ui.view, View::Mine);
        ui.selected = Some(0);
        ui.mouse_event(
            &screen,
            &Sections::EMPTY,
            "",
            None,
            ascii,
            &event(10, false),
        );
        assert_eq!(ui.view, View::Reviews);
        assert_eq!(ui.selected, None);
        assert_eq!(ui.scroll, None);
        ui.mouse_event(&screen, &Sections::EMPTY, "", None, ascii, &event(0, false));
        assert_eq!(ui.view, View::Mine);
    }
}

#[test]
fn page_keys_scroll_in_normal_and_search_modes() {
    use uncurses::event::Key;

    for (code, down) in [(KeyCode::PageUp, false), (KeyCode::PageDown, true)] {
        let event = Event::KeyPress(Key::new(code, KeyModifiers::empty()).normalized());
        assert!(matches!(classify(&event), Action::Scroll(value) if value == down));
        assert_eq!(classify_search(&event), SearchAction::Scroll(down));
    }
}

#[test]
fn page_scrolling_reaches_every_help_line_and_empty_section_without_targets() {
    let sections = Sections {
        prs: Some(vec![]),
        queue: Some(vec![]),
        merged: Some(vec![]),
        reviews: Some(vec![]),
        reviewed_merged: Some(vec![]),
        ..Sections::EMPTY
    };
    for view in [View::Mine, View::Reviews] {
        let mut ui = ui(view);
        ui.show_help = true;
        assert_eq!(
            nav::targets_visible(view, &sections, "", Visibility::all(&sections)).len(),
            0
        );
        let screen = TextBuffer::new(120, 6);
        let (body, height, selected, _, _) = watch_body(
            &screen,
            FrameContent {
                sections: &sections,
                ui: &ui,
                changes: &Changes::default(),
                warnings: &[],
                ascii: true,
            },
        );
        let expected = body.display_with(Profile::Disabled).to_string();
        let mut seen = HashSet::new();
        for _ in 0..height {
            let frame = watch_frame(&sections, &ui, 120, 6);
            let text = frame.display_with(Profile::Disabled).to_string();
            let lines: Vec<_> = text.lines().collect();
            assert!(lines.last().unwrap().starts_with("^R refresh"));
            seen.extend(
                lines[..lines.len() - 1]
                    .iter()
                    .map(|line| line.trim_end().to_string()),
            );
            ui.scroll_page(true, height, 5, selected);
        }
        for line in expected.lines().filter(|line| !line.trim().is_empty()) {
            assert!(seen.contains(line.trim_end()), "{view:?}: missing {line:?}");
        }
        for _ in 0..height {
            ui.scroll_page(false, height, 5, selected);
        }
        assert_eq!(ui.scroll, Some(0));
        let frame = watch_frame(&sections, &ui, 120, 6);
        assert!(
            frame
                .display_with(Profile::Disabled)
                .to_string()
                .starts_with("Help")
        );
    }
}

#[test]
fn manual_scroll_preserves_selection_and_clamps_after_resize() {
    let sections = Sections {
        prs: Some(vec![queued_open_row(1)]),
        ..Sections::EMPTY
    };
    let mut ui = ui(View::Mine);
    ui.show_help = true;
    ui.selected = Some(0);
    ui.scroll_page(true, 40, 5, Some(20));
    assert_eq!(ui.scroll, Some(23));
    assert_eq!(ui.selected, Some(0));
    ui.scroll_page(false, 10, 5, Some(20));
    assert_eq!(ui.scroll, Some(0));
    let frame = watch_frame(&sections, &ui, 120, 6);
    assert!(
        frame
            .display_with(Profile::Disabled)
            .to_string()
            .starts_with("Help")
    );
    assert_eq!(ui.selected, Some(0));
    ui.scroll_page(true, 3, 5, None);
    assert_eq!(ui.scroll, Some(0));
    ui.scroll_page(true, 3, 0, None);
    assert_eq!(ui.scroll, Some(1));
}

#[test]
fn scrolling_queue_accounts_for_search_status_and_selection() {
    let sections = Sections {
        queue: Some((0..=40).map(|n| queue_row(n, n == 0, n == 0)).collect()),
        ..Sections::EMPTY
    };
    let ui = Ui {
        search: "other".into(),
        searching: true,
        selected: Some(39),
        ..ui(View::Mine)
    };
    let mut filtered = None;
    let shown = ui.shown(&sections, &mut filtered);
    let footer = Some(("5m", true));
    let status = "error: offline";
    let visible = Visibility::all(shown);
    let expected: Vec<_> = (1..=40).map(|n| format!("https://queue/{n}")).collect();
    let targets = nav::targets_visible(View::Mine, shown, &ui.search, visible);
    assert_eq!(nav::urls(targets), expected);
    let section = nav::section_at_visible(View::Mine, shown, &ui.search, 39, visible);
    assert_eq!(nav::urls(section), expected);
    assert_eq!(
        nav::target_index(View::Mine, shown, &ui.search, visible, "https://queue/40"),
        Some(39)
    );
    assert_eq!(
        nav::target_index(View::Mine, shown, &ui.search, visible, "https://queue/7"),
        Some(6)
    );

    let mut screen = TextBuffer::new(120, 8);
    let caret = paint_watch_frame(
        &mut screen,
        shown,
        &ui,
        &Changes::default(),
        status,
        footer,
        true,
    );
    let text = screen.display_with(Profile::Disabled).to_string();
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 8);
    assert!(lines[..3].iter().any(|line| line.contains("queue-40")));
    assert!(lines[3].contains("/other  (40 matches)"));
    assert!(lines[5].contains(status));
    assert!(lines[7].contains("^R refreshing"));
    assert_eq!(caret, Some(Position::new(6, 3)));
    let selected = lines
        .iter()
        .position(|line| line.contains("queue-40"))
        .unwrap() as u16;
    assert_eq!(
        screen.cell(Position::new(0, selected)).unwrap().style().bg,
        Some(status::SURFACE)
    );
}

#[test]
fn queue_order_and_targets_do_not_depend_on_terminal_size() {
    let sections = Sections {
        prs: Some(vec![]),
        queue: Some(vec![
            queue_row(1, false, true),
            queue_row(2, true, false),
            queue_row(3, true, true),
            queue_row(4, false, false),
            queue_row(5, false, false),
        ]),
        ..Sections::EMPTY
    };

    for height in 2..=20 {
        let mut ui = ui(View::Mine);
        let targets = nav::targets_visible(ui.view, &sections, "", Visibility::all(&sections));
        assert_eq!(
            nav::urls(targets.clone()),
            [
                "https://queue/1",
                "https://queue/2",
                "https://queue/3",
                "https://queue/4",
                "https://queue/5"
            ]
        );
        for (index, target) in targets.iter().enumerate() {
            ui.selected = Some(index);
            let canvas = watch_frame(&sections, &ui, 120, height);
            let text = canvas.display_with(Profile::Disabled).to_string();
            assert!(
                text.contains(target.title),
                "height={height}, index={index}: {text}"
            );
            assert!(!text.contains("+ resize for more"));
        }
    }
}

#[test]
fn queue_dedup_remains_consistent_in_short_frames() {
    let sections = Sections {
        prs: Some((1..=4).map(queued_open_row).collect()),
        queue: Some((1..=4).map(|n| queue_row(n, true, false)).collect()),
        ..Sections::EMPTY
    };
    let visible = Visibility::all(&sections);
    assert_eq!(
        nav::targets_visible(View::Mine, &sections, "", visible).len(),
        4
    );
    let ui = Ui {
        selected: Some(3),
        ..ui(View::Mine)
    };
    let canvas = watch_frame(&sections, &ui, 120, 8);
    let text = canvas.display_with(Profile::Disabled).to_string();
    assert!(text.contains("queue-4"));
    assert!(!text.contains("open-queued-"));
}

#[test]
fn disabled_queue_keeps_queued_pr_in_open_section() {
    let sections = Sections {
        prs: Some(vec![prs::PrRow {
            number: 1,
            is_draft: false,
            title: "queued".into(),
            branch: "feature/queued".into(),
            approval: status::Approval::Approved,
            conflicts: false,
            status: None,
            checks: status::Checks::default(),
            unresolved: 0,
            unresolved_capped: false,
            queue: Some((1, "QUEUED".into())),
            url: "https://pr/1".into(),
            updated_at: None,
            created_at: None,
        }]),
        ..Sections::EMPTY
    };
    let ui = Ui {
        selected: Some(0),
        ..ui(View::Mine)
    };
    let canvas = watch_frame(&sections, &ui, 120, 3);
    let text = canvas.display_with(Profile::Disabled).to_string();
    assert!(text.contains("queued"));
    assert_eq!(
        ui.copy_text(&sections, Visibility::all(&sections), "{url}", false),
        Some(("https://pr/1".into(), 1))
    );
}

#[test]
fn reviews_scroll_to_every_open_and_merged_row() {
    let sections = Sections {
        reviews: Some((1..=30).map(review_row).collect()),
        reviewed_merged: Some(
            (31..=40)
                .map(|n| reviews::ReviewedMergedRow {
                    number: n,
                    title: format!("reviewed-{n:02}"),
                    branch: String::new(),
                    author: "other".into(),
                    url: format!("https://reviewed/{n}"),
                    merged_at: None,
                })
                .collect(),
        ),
        ..Sections::EMPTY
    };
    let mut ui = ui(View::Reviews);
    let visible = Visibility::all(&sections);
    let targets = nav::targets_visible(ui.view, &sections, "", visible);
    assert_eq!(targets.len(), 40);
    for movement in [nav::Move::Down, nav::Move::Up] {
        ui.selected = if movement == nav::Move::Up {
            Some(39)
        } else {
            None
        };
        for _ in 0..40 {
            ui.selected = nav::moved(movement, ui.selected, targets.len(), 4);
            let selected = ui.selected.unwrap();
            let canvas = watch_frame(&sections, &ui, 120, 8);
            let text = canvas.display_with(Profile::Disabled).to_string();
            assert!(text.contains(targets[selected].title), "{selected}: {text}");
            assert!(text.lines().last().unwrap().contains("^R refresh"));
            assert_eq!(
                ui.copy_text(&sections, visible, "{url}", false),
                Some((targets[selected].url.into(), 1))
            );
        }
    }
    ui.selected = nav::moved(nav::Move::Bottom, None, targets.len(), 4);
    let mut opened = Vec::new();
    ui.open_links(&sections, visible, true, |url| {
        opened.push(url.to_string());
        Ok(())
    })
    .unwrap();
    assert_eq!(opened.len(), 10);
    assert_eq!(opened.last().unwrap(), "https://reviewed/40");
    assert_eq!(
        ui.copy_text(&sections, visible, "{url}", true).unwrap().1,
        10
    );
    ui.search = "reviewed-40".into();
    ui.selected = Some(0);
    let mut filtered = None;
    let shown = ui.shown(&sections, &mut filtered);
    let canvas = watch_frame(shown, &ui, 120, 8);
    let text = canvas.display_with(Profile::Disabled).to_string();
    assert!(text.contains("reviewed-40"));
    assert!(text.contains("(1 match)"));
}

#[test]
fn resize_refresh_and_filter_keep_selection_attached_to_the_url() {
    let mut sections = Sections {
        merged: Some((1..=30).map(merged_row).collect()),
        reviews: Some((1..=30).map(review_row).collect()),
        ..Sections::EMPTY
    };
    for view in [View::Mine, View::Reviews] {
        let mut ui = Ui {
            selected: Some(29),
            ..ui(view)
        };
        let url = ui.selected_url(&sections).unwrap();
        let expected_targets =
            nav::targets_visible(view, &sections, "", Visibility::all(&sections));
        for (width, height) in [(120, 40), (120, 8), (12, 2), (1, 2), (80, 16)] {
            ui.restore_selection(&sections, Some(&url));
            let canvas = watch_frame(&sections, &ui, width, height);
            assert_eq!(ui.selected, Some(29));
            assert_eq!(ui.selected_url(&sections).as_deref(), Some(url.as_str()));
            assert_eq!(
                nav::targets_visible(view, &sections, "", Visibility::all(&sections)),
                expected_targets
            );
            assert!(
                (0..height - 1).any(|y| canvas.cell(Position::new(0, y)).unwrap().style().bg
                    == Some(status::SURFACE))
            );
        }
        match view {
            View::Mine => sections.merged.as_mut().unwrap().insert(0, merged_row(99)),
            View::Reviews => sections.reviews.as_mut().unwrap().insert(0, review_row(99)),
        }
        ui.restore_selection(&sections, Some(&url));
        assert_eq!(ui.selected, Some(30));
        assert_eq!(
            ui.copy_text(&sections, Visibility::all(&sections), "{url}", false),
            Some((url.clone(), 1))
        );
        let canvas = watch_frame(&sections, &ui, 120, 8);
        assert!(
            canvas
                .display_with(Profile::Disabled)
                .to_string()
                .contains("-30")
        );

        ui.search = "30".into();
        ui.selected = None;
        let mut filtered = None;
        let shown = ui.shown(&sections, &mut filtered);
        assert_eq!(
            nav::targets_visible(view, shown, &ui.search, Visibility::all(shown)).len(),
            1
        );
        ui.restore_selection(&sections, Some(&url));
        assert_eq!(ui.selected, Some(0));
        assert_eq!(ui.selected_url(&sections).as_deref(), Some(url.as_str()));
        ui.search = "no matches".into();
        ui.restore_selection(&sections, Some(&url));
        assert_eq!(ui.selected, None);
    }
}

#[test]
fn movement_keys_reach_both_ends_and_half_pages_in_both_views() {
    use uncurses::event::Key;

    let sections = Sections {
        merged: Some((1..=30).map(merged_row).collect()),
        reviews: Some((1..=30).map(review_row).collect()),
        ..Sections::EMPTY
    };
    for view in [View::Mine, View::Reviews] {
        let mut ui = ui(view);
        for (code, modifiers, expected) in [
            (KeyCode::Char('G'), KeyModifiers::empty(), 29),
            (KeyCode::Char('g'), KeyModifiers::empty(), 0),
            (KeyCode::Char('d'), KeyModifiers::CTRL, 4),
            (KeyCode::Char('u'), KeyModifiers::CTRL, 0),
            (KeyCode::Down, KeyModifiers::empty(), 1),
            (KeyCode::Up, KeyModifiers::empty(), 0),
            (KeyCode::Char('j'), KeyModifiers::empty(), 1),
            (KeyCode::Char('k'), KeyModifiers::empty(), 0),
        ] {
            let event = Event::KeyPress(Key::new(code, modifiers).normalized());
            let Action::Move(movement) = classify(&event) else {
                panic!("{event:?} is not a movement");
            };
            ui.selected = nav::moved(movement, ui.selected, 30, 4);
            assert_eq!(ui.selected, Some(expected), "{view:?}: {event:?}");
            let canvas = watch_frame(&sections, &ui, 120, 8);
            let text = canvas.display_with(Profile::Disabled).to_string();
            let targets = nav::targets_visible(view, &sections, "", Visibility::all(&sections));
            assert!(
                text.contains(targets[expected].title),
                "{view:?}: {event:?}: {text}"
            );
        }
    }
}

#[test]
fn cached_start_stays_silent_for_offline_changes_after_a_partial_refresh() {
    let sections = |status| {
        let mut row = queued_open_row(1);
        row.queue = None;
        row.status = Some(status);
        Sections {
            prs: Some(vec![row]),
            merged: Some(Vec::new()),
            ..Sections::EMPTY
        }
    };
    let cached = sections(status::Status::Pending);
    let mut prev = Some(Tracker::build(
        cached.prs.as_deref(),
        cached.merged.as_deref(),
    ));
    let mut armed = Armed::default();
    let warning = FetchIssue::test_warning(FetchScope::Mine, "reviewThreads timeout");

    let passing = sections(status::Status::Pass);
    let (_, first) = track_changes(&mut prev, &mut armed, &passing, &[warning]);
    let (changes, second) = track_changes(&mut prev, &mut armed, &passing, &[]);
    assert!(!first && !second);
    assert!(changes.any(), "the offline change is still flagged unread");
    assert!(armed.open && armed.merged, "{armed:?}");

    let failing = sections(status::Status::Fail);
    let (_, ring) = track_changes(&mut prev, &mut armed, &failing, &[]);
    assert!(ring, "a later real change still rings");
}

#[test]
fn repeated_merged_warning_does_not_silence_open_pr_bell() {
    let sections = |status| {
        let mut row = queued_open_row(1);
        row.queue = None;
        row.status = Some(status);
        Sections {
            prs: Some(vec![row]),
            merged: Some(Vec::new()),
            ..Sections::EMPTY
        }
    };
    let warning = || FetchIssue::test_warning(FetchScope::Merged, "search timeout");
    let mut prev = None;
    let mut armed = Armed::default();

    let pending = sections(status::Status::Pending);
    let (_, first) = track_changes(&mut prev, &mut armed, &pending, &[warning()]);
    let passing = sections(status::Status::Pass);
    let (changes, second) = track_changes(&mut prev, &mut armed, &passing, &[warning()]);
    assert!(!first, "the first refresh is silent");
    assert_eq!(changes.status_changed, HashSet::from([1]));
    assert!(second, "open PR change rings: {armed:?}");
    assert!(!armed.merged, "merged baseline stays unarmed");
}

#[test]
fn watch_startup_and_teardown_errors_take_precedence_over_termination() {
    let stop_err = resolve_interactive_exit(
        run_watch_lifecycle(
            || Ok(()),
            |()| Ok(()),
            |()| Err(anyhow::anyhow!("teardown failed")),
        ),
        true,
    );
    assert_eq!(
        stop_err.err().map(|e| e.to_string()).as_deref(),
        Some("teardown failed")
    );

    let start_err = resolve_interactive_exit(
        run_watch_lifecycle(
            || Err::<(), _>(anyhow::anyhow!("startup failed")),
            |()| Ok(()),
            |()| Ok(()),
        ),
        true,
    );
    assert_eq!(
        start_err.err().map(|e| e.to_string()).as_deref(),
        Some("startup failed")
    );

    let terminated = resolve_interactive_exit(
        run_watch_lifecycle(
            || Ok(()),
            |()| Err(anyhow::anyhow!("loop error")),
            |()| Ok(()),
        ),
        true,
    );
    assert!(matches!(terminated, Ok(ExitOutcome::Terminated)));

    let loop_err = resolve_interactive_exit(
        run_watch_lifecycle(
            || Ok(()),
            |()| Err(anyhow::anyhow!("loop error")),
            |()| Ok(()),
        ),
        false,
    );
    assert!(matches!(loop_err, Ok(ExitOutcome::Result(Err(_)))));
}
