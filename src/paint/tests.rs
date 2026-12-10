use uncurses::buffer::{Surface, TextBuffer};
use uncurses::color::Profile;
use uncurses::layout::Position;
use uncurses::text::Encode;

use super::*;
use crate::changes::Changes;
use crate::cli::View;
use crate::test_support::{merged_row, queue_row, queued_open_row, review_row, ui, watch_frame};
use crate::{Sections, Ui, Visibility, commits, nav, prs, render, status};

/// Paint a dashboard onto an offscreen buffer and read it back as plain text.
fn body(sections: &Sections, ui: &Ui) -> String {
    let mut canvas = TextBuffer::new(render::OUTPUT_WIDTH as u16, 64);
    let (used, _) = paint_dashboard(
        &mut canvas,
        FrameContent {
            sections,
            ui,
            changes: &Changes::default(),
            warnings: &[],
            ascii: true,
        },
        FrameChrome {
            status: "",
            footer: None,
        },
    );
    canvas.resize(render::OUTPUT_WIDTH as u16, used.max(1));
    canvas.display_with(Profile::Disabled).to_string()
}

#[test]
fn paused_frame_retains_error_search_and_force_footer() {
    let sections = Sections::EMPTY;
    let ui = Ui {
        searching: true,
        search: "test".into(),
        ..ui(View::Mine)
    };
    let status = "error: offline\nauto-refresh paused: core 51/100 used (>50%), resets 2023-11-14T22:15:20Z; ^R forces refresh";
    for height in [7, 12] {
        let mut canvas = TextBuffer::new(120, height);
        let caret = paint_watch_frame_with_warnings(
            &mut canvas,
            FrameContent {
                sections: &sections,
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
        let text = canvas.display_with(Profile::Disabled).to_string();
        assert!(text.contains("error: offline"), "{text}");
        assert!(text.contains("auto-refresh paused:"), "{text}");
        assert!(text.contains("^R force"), "{text}");
        assert!(caret.is_some(), "{text}");
    }
}

#[test]
fn staging_buffers_inherit_the_terminal_width_policy() {
    use uncurses::text::WidthMode;

    let screen = TextBuffer::new(1, 1)
        .with_width_mode(WidthMode::Grapheme)
        .with_eaw_wide(true);
    let staged = staging_buffer(&screen, 10, 2);

    assert_eq!(staged.width_mode(), WidthMode::Grapheme);
    assert!(staged.eaw_wide());
}

#[test]
fn disabled_profiles_force_ascii_content() {
    assert!(ascii_mode(false, Profile::Disabled));
    assert!(ascii_mode(true, Profile::TrueColor));
    assert!(!ascii_mode(false, Profile::TrueColor));
}

#[test]
fn bottom_height_matches_painted_blocks() {
    for view in [View::Mine, View::Reviews] {
        for bits in 0u8..32 {
            let mut ui = ui(view);
            ui.show_help = bits & 1 != 0;
            if bits & 2 != 0 {
                ui.search = "query".into();
            }
            ui.searching = bits & 4 != 0;
            let status = match (bits & 8 != 0, bits & 16 != 0) {
                (true, true) => "error: offline\nerror: stale",
                (true, false) => "error: offline",
                (false, _) => "",
            };
            let footer = (bits & 16 != 0).then_some(("5m", false));
            let mut canvas = TextBuffer::new(120, 16);
            let (used, _) = paint_bottom(
                &mut canvas,
                SectionPaint {
                    frame: FrameContent {
                        sections: &Sections::EMPTY,
                        ui: &ui,
                        changes: &Changes::default(),
                        warnings: &[],
                        ascii: true,
                    },
                    visible: Visibility::default(),
                },
                FrameChrome { status, footer },
                BottomLayout {
                    refresh_state: render::RefreshState::Normal,
                    show_help: ui.show_help,
                    more: false,
                    top: 0,
                },
            );
            assert_eq!(
                bottom_height(&ui, status, footer, ui.show_help),
                usize::from(used),
                "{view:?}, help/search/searching/status/footer bits={bits:05b}"
            );
        }
    }
}

#[test]
fn short_terminals_keep_every_section_available_for_scrolling() {
    let sections = Sections {
        prs: Some(
            (101..=130)
                .map(|n| {
                    let mut row = queued_open_row(n);
                    row.queue = None;
                    row
                })
                .collect(),
        ),
        queue: Some((1..=30).map(|n| queue_row(n, false, false)).collect()),
        merged: Some((31..=40).map(merged_row).collect()),
        commits: Some(commits::CommitStats::Available {
            upcoming: Some(commits::Bucket {
                count: commits::Count {
                    mine: 1,
                    capped: false,
                },
                url: "https://compare/upcoming".into(),
            }),
            releases: vec![],
        }),
        ..Sections::EMPTY
    };
    let mut ui = ui(View::Mine);
    let targets = nav::targets_visible(ui.view, &sections, "", Visibility::all(&sections));
    assert_eq!(targets.len(), 71);
    for (index, target) in targets.iter().enumerate() {
        ui.selected = nav::moved(nav::Move::Down, ui.selected, targets.len(), 4);
        assert_eq!(ui.selected, Some(index));
        let frame = watch_frame(&sections, &ui, 120, 8);
        let text = frame.display_with(Profile::Disabled).to_string();
        assert!(text.contains(target.title), "{index}: {text}");
        assert!(text.lines().last().unwrap().contains("^R refresh"));
        assert!(!text.contains("Terminal too small"));
        assert!(!text.contains("hidden"));
    }
}

#[test]
fn empty_sections_still_show_their_headers_then_a_placeholder() {
    let sections = Sections {
        prs: Some(vec![]),
        queue: Some(vec![]),
        merged: Some(vec![]),
        ..Sections::EMPTY
    };
    let body = body(&sections, &ui(View::Mine));

    // Each section header is present even though it has no rows...
    assert!(body.contains("My open PRs (0)"));
    assert!(body.contains("Merge Queue (0)"));
    assert!(body.contains("My merged PRs (0)"));
    // ...and the placeholder follows the header on the next line.
    let after = |title: &str, msg: &str| {
        let h = body.find(title).expect("header present");
        let p = body.find(msg).expect("placeholder present");
        assert!(p > h, "placeholder for {title} should follow its header");
    };
    after("My open PRs (0)", "No open PRs.");
    after("Merge Queue (0)", "No merge queue.");
    after("My merged PRs (0)", "No recent merged PRs.");

    // ...indented to the row gutter, so it lines up with a section's rows.
    for msg in ["No open PRs.", "No merge queue.", "No recent merged PRs."] {
        let line = body
            .lines()
            .find(|l| l.contains(msg))
            .expect("placeholder line");
        assert_eq!(
            line,
            format!("{}{msg}", " ".repeat(render::ROW_INDENT as usize))
        );
    }
}

#[test]
fn queue_header_shows_next_eta() {
    let sections = Sections {
        queue: Some(vec![]),
        queue_next_eta: Some(11 * 60),
        ..Sections::EMPTY
    };
    let body = body(&sections, &ui(View::Mine));
    assert!(body.contains("Merge Queue (0)"));
    assert!(body.contains("~11m to merge"));
}

#[test]
fn reviews_view_renders_its_own_sections() {
    let sections = Sections {
        reviews: Some(vec![]),
        reviewed_merged: Some(vec![]),
        ..Sections::EMPTY
    };
    let body = body(&sections, &ui(View::Reviews));
    // The Reviews view shows its two headers (not the Mine ones).
    assert!(body.contains("Reviews (0)"));
    assert!(body.contains("Reviewed & merged (0)"));
    assert!(!body.contains("My open PRs"));
}

#[test]
fn reviews_header_shows_capped_total() {
    let sections = Sections {
        reviews: Some(vec![review_row(7)]),
        reviews_total: Some(154),
        ..Sections::EMPTY
    };
    let body = body(&sections, &ui(View::Reviews));
    assert!(body.contains("Reviews (1 of 154)"));
}

#[test]
fn help_scrolls_with_the_body_without_hiding_sections() {
    let sections = Sections {
        prs: Some(vec![]),
        queue: Some(vec![]),
        merged: Some(vec![]),
        commits: Some(commits::CommitStats::unavailable()),
        ..Sections::EMPTY
    };
    let ui = Ui {
        show_help: true,
        ..ui(View::Mine)
    };
    let canvas = watch_frame(&sections, &ui, 120, 8);
    let text = canvas.display_with(Profile::Disabled).to_string();
    assert!(text.starts_with("Help"));
    assert!(text.lines().last().unwrap().contains("^R refresh"));
    assert!(!text.contains("+ resize for more"));
    let canvas = watch_frame(&sections, &ui, 120, 40);
    let text = canvas.display_with(Profile::Disabled).to_string();
    for header in [
        "Help",
        "My open PRs",
        "Merge Queue",
        "My merged PRs",
        "Commit stats unavailable.",
    ] {
        assert!(text.contains(header), "{header}: {text}");
    }
}

#[test]
fn narrow_and_short_frames_clip_instead_of_rejecting_the_dashboard() {
    let sections = Sections {
        queue: Some((1..=40).map(|n| queue_row(n, false, false)).collect()),
        ..Sections::EMPTY
    };
    let ui = Ui {
        selected: Some(39),
        ..ui(View::Mine)
    };
    for width in [1, 4, 12, 23, 24, 40] {
        for height in [1, 2, 8, 40] {
            let canvas = watch_frame(&sections, &ui, width, height);
            let text = canvas.display_with(Profile::Disabled).to_string();
            assert!(
                !text.contains("Terminal too small"),
                "{width}x{height}: {text}"
            );
            assert_eq!(canvas.height(), height);
            assert!(
                text.lines().last().unwrap().starts_with(['^', '+']),
                "{width}x{height}: {text}"
            );
            if height >= 2 {
                assert!(
                    (0..height - 1).any(|y| canvas.cell(Position::new(0, y)).unwrap().style().bg
                        == Some(status::SURFACE)),
                    "{width}x{height}: {text}"
                );
            }
        }
        let mut canvas = TextBuffer::new(width, 64);
        let (used, _) = paint_dashboard(
            &mut canvas,
            FrameContent {
                sections: &sections,
                ui: &ui,
                changes: &Changes::default(),
                warnings: &[],
                ascii: true,
            },
            FrameChrome {
                status: "",
                footer: None,
            },
        );
        assert_eq!(used, 43);
        let text = canvas.display_with(Profile::Disabled).to_string();
        assert!(text.starts_with(&"Merge Queue"[..usize::from(width).min(11)]));
        assert!(!text.contains("Terminal too small"));
    }
}

#[test]
fn one_shot_output_keeps_all_rows_and_help_at_full_height() {
    let sections = Sections {
        queue: Some((1..=40).map(|n| queue_row(n, false, false)).collect()),
        merged: Some((41..=50).map(merged_row).collect()),
        reviews: Some((1..=40).map(review_row).collect()),
        ..Sections::EMPTY
    };
    for view in [View::Mine, View::Reviews] {
        let ui = Ui {
            show_help: true,
            ..ui(view)
        };
        let targets = nav::targets_visible(view, &sections, "", Visibility::all(&sections));
        let text = render_to_string(
            &sections,
            &ui,
            &Changes::default(),
            None,
            true,
            Profile::Disabled,
        );
        for target in targets {
            assert!(text.contains(target.title), "{view:?}: {}", target.title);
        }
        assert!(text.contains("Help"));
        assert!(text.contains("g/G first/last"));
        assert!(!text.contains("hidden"));
        assert!(!text.contains("Terminal too small"));
        assert!(text.lines().count() > 40);
    }
}

#[test]
fn search_status_and_footer_stay_pinned_in_both_views() {
    let sections = Sections {
        queue: Some((1..=40).map(|n| queue_row(n, false, false)).collect()),
        reviews: Some((1..=40).map(review_row).collect()),
        ..Sections::EMPTY
    };
    for view in [View::Mine, View::Reviews] {
        let ui = Ui {
            search: "other".into(),
            searching: true,
            selected: Some(39),
            ..ui(view)
        };
        let shown = nav::filter(&sections, &ui.search);
        for height in [6, 8, 20] {
            let mut canvas = TextBuffer::new(120, height);
            let caret = paint_watch_frame(
                &mut canvas,
                &shown,
                &ui,
                &Changes::default(),
                "error: offline",
                Some(("5m", true)),
                true,
            );
            let text = canvas.display_with(Profile::Disabled).to_string();
            let lines: Vec<_> = text.lines().collect();
            assert!(lines[usize::from(height - 5)].contains("/other  (40 matches)"));
            assert!(lines[usize::from(height - 3)].contains("error: offline"));
            assert!(lines[usize::from(height - 1)].contains("^R refreshing"));
            assert_eq!(caret, Some(Position::new(6, height - 5)));
            assert!(
                (0..height - 5).any(|y| canvas.cell(Position::new(0, y)).unwrap().style().bg
                    == Some(status::SURFACE))
            );
        }
        for width in [1, 4, 12] {
            for height in 1..=8 {
                let mut canvas = TextBuffer::new(width, height);
                let caret = paint_watch_frame(
                    &mut canvas,
                    &shown,
                    &ui,
                    &Changes::default(),
                    "error: offline",
                    Some(("5m", false)),
                    true,
                );
                if let Some(caret) = caret {
                    assert!(
                        caret.x < width && caret.y < height,
                        "{width}x{height}: {caret:?}"
                    );
                }
                assert_eq!(caret.is_some(), height >= 5);
            }
        }
    }
}

#[test]
fn selection_highlights_the_chosen_row() {
    let pr = |n: i64| prs::PrRow {
        number: n,
        is_draft: false,
        title: format!("pr {n}"),
        branch: format!("b/{n}"),
        approval: crate::status::Approval::Approved,
        conflicts: false,
        status: None,
        checks: crate::status::Checks::default(),
        unresolved: 0,
        unresolved_capped: false,
        queue: None,
        url: format!("https://pr/{n}"),
        updated_at: None,
        created_at: None,
    };
    let sections = Sections {
        prs: Some(vec![pr(1), pr(2)]),
        ..Sections::EMPTY
    };

    // The rows carrying the selection background, and their text.
    let highlighted = |ui: &Ui| -> Vec<String> {
        let w = render::OUTPUT_WIDTH as u16;
        let mut canvas = TextBuffer::new(w, 64);
        paint_dashboard(
            &mut canvas,
            FrameContent {
                sections: &sections,
                ui,
                changes: &Changes::default(),
                warnings: &[],
                ascii: true,
            },
            FrameChrome {
                status: "",
                footer: None,
            },
        );
        let text: Vec<String> = canvas
            .display_with(Profile::Disabled)
            .to_string()
            .lines()
            .map(str::to_string)
            .collect();
        (0..64u16)
            .filter(|&y| {
                // Edge to edge: the bar covers *every* cell of the row, so
                // it reads as one solid line rather than stopping at the
                // text — `all`, not `any`.
                (0..w).all(|x| {
                    canvas
                        .cell(uncurses::layout::Position::new(x, y))
                        .is_some_and(|c| c.style().bg == Some(crate::status::SURFACE))
                })
            })
            .map(|y| text.get(y as usize).cloned().unwrap_or_default())
            .collect()
    };

    // No selection -> nothing is highlighted (the glanceable default).
    assert_eq!(highlighted(&ui(View::Mine)), Vec::<String>::new());

    // Selecting the second row highlights exactly that row, whole: the bar
    // reaches the leading marker column, which the caret used to occupy.
    let sel = highlighted(&Ui {
        selected: Some(1),
        ..ui(View::Mine)
    });
    assert_eq!(sel.len(), 1, "expected one highlighted row, got {sel:?}");
    assert!(sel[0].contains("#2"), "wrong row highlighted: {:?}", sel[0]);
}
