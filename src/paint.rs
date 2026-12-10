use crate::changes::Changes;
use crate::cli::{Cli, View};
use crate::fetch::FetchScope;
use crate::{
    Sections, Ui, Visibility, commits, merged, nav, prs, queue, render, reviews, status, timefmt,
};
use anyhow::Result;
use std::borrow::Cow;
use std::io::Write;
use std::time::Duration;
use uncurses::buffer::{Bounded, SurfaceMut, TextBuffer};
use uncurses::color::{Color, Profile};
use uncurses::layout::Position;
use uncurses::screen::Screen;
use uncurses::style::Style;
use uncurses::terminal::{Stdin, Stdout, Terminal};
use uncurses::text::{Encode, TextSurface};

#[derive(Clone, Copy)]
pub(super) struct FrameContent<'a> {
    pub(super) sections: &'a Sections,
    pub(super) ui: &'a Ui,
    pub(super) changes: &'a Changes,
    pub(super) warnings: &'a [FetchScope],
    pub(super) ascii: bool,
}

#[derive(Clone, Copy)]
struct SectionPaint<'a> {
    frame: FrameContent<'a>,
    visible: Visibility,
}

#[derive(Clone, Copy)]
pub(super) struct FrameChrome<'a> {
    pub(super) status: &'a str,
    pub(super) footer: Option<(&'a str, bool)>,
}

#[derive(Clone, Copy)]
struct BottomLayout {
    refresh_state: render::RefreshState,
    show_help: bool,
    more: bool,
    top: u16,
}

#[derive(Clone, Copy)]
pub(super) enum DashboardLayout {
    Inline,
    Pinned { paused: bool },
}

pub(super) fn bottom_height(
    ui: &Ui,
    status: &str,
    footer: Option<(&str, bool)>,
    show_help: bool,
) -> usize {
    let search = usize::from(!ui.search.is_empty() || ui.searching);
    let footer = usize::from(footer.is_some());
    let blocks = search + usize::from(!status.is_empty()) + footer;
    let help = if show_help {
        render::help_height(ui.view)
    } else {
        0
    };
    let content_lines = search + status.lines().count() + footer;
    let gaps = (blocks + usize::from(show_help)).saturating_sub(1);
    content_lines + help + gaps
}

/// One section of a view: its header, its row count, and its table (absent
/// when the section has no rows, so a dim placeholder is painted instead).
struct SectionSpec<'a> {
    title: &'a str,
    accent: Color,
    count: String,
    note: Option<String>,
    empty: &'a str,
    table: Option<render::Table>,
}

fn table_state(s: &impl TextSurface, tables: &[&render::Table]) -> (render::TableAlignment, bool) {
    let alignment = render::table_alignment(s, tables);
    let compact = tables
        .iter()
        .any(|table| render::table_is_compact_aligned(s, table, &alignment));
    (alignment, compact)
}

/// Paint `sections` from row `top` with shared column alignment. `selected`
/// indexes rows across the sections in order; the selected row is reported
/// here and highlighted by `paint_body` once the whole body is painted.
/// Returns the next free row, the selected screen row, whether the width hid
/// information, and the selection index left past the last section.
fn paint_sections(
    s: &mut impl TextSurface,
    sections: &[SectionSpec],
    mut selected: Option<usize>,
    ascii: bool,
    top: u16,
    row_positions: &mut Vec<u16>,
) -> (u16, Option<u16>, bool, Option<usize>) {
    let tables: Vec<&render::Table> = sections.iter().filter_map(|x| x.table.as_ref()).collect();
    let (alignment, compact) = table_state(s, &tables);
    let mut y = top;
    let mut caret = None;
    for section in sections {
        let rows = section.table.as_ref().map_or(0, |table| table.rows.len());
        // Data rows start below the section header and the table's own header.
        let first = y + 2;
        row_positions.extend((0..rows).map(|local| first + local as u16));
        selected = match selected {
            Some(local) if local < rows => {
                caret = Some(first + local as u16);
                None
            }
            other => other.map(|index| index - rows),
        };
        y = render::paint_header(
            s,
            section.title,
            section.accent,
            Some(&section.count),
            section.note.as_deref(),
            ascii,
            y,
        );
        y = match &section.table {
            Some(table) => render::paint_table_aligned(s, table, &alignment, ascii, y),
            None => render::paint_dim_at(s, section.empty, render::ROW_INDENT, y),
        } + 1;
    }
    (y, caret, compact, selected)
}

fn partial_note(warnings: &[FetchScope], scope: FetchScope) -> Option<String> {
    warnings
        .contains(&scope)
        .then(|| "partial data".to_string())
}

/// The Mine view: My open PRs, Merge Queue, My merged PRs, then My Shipments.
/// Each enabled section shows its header and full count.
/// Empty sections show a dim placeholder. Returns the next free row, the
/// selected row, if any, and whether the width hid information.
fn paint_mine(
    s: &mut impl TextSurface,
    input: SectionPaint<'_>,
    top: u16,
    row_positions: &mut Vec<u16>,
) -> (u16, Option<u16>, bool) {
    let FrameContent {
        sections,
        ui,
        changes,
        warnings,
        ascii,
    } = input.frame;
    let visible = input.visible;
    let show_branch = ui.branch;
    let queue_rows = sections.queue.as_deref().filter(|_| visible.queue);
    let mut specs = Vec::new();
    if let Some(rows) = sections.prs.as_deref().filter(|_| visible.prs) {
        let rows = match queue_rows.filter(|queue| !queue.is_empty()) {
            Some(queue) => Cow::Owned(prs::without_queued(rows.to_vec(), queue)),
            None => Cow::Borrowed(rows),
        };
        specs.push(SectionSpec {
            title: "My open PRs",
            accent: status::GREEN,
            count: rows.len().to_string(),
            note: partial_note(warnings, FetchScope::Mine),
            empty: "No open PRs.",
            table: (!rows.is_empty())
                .then(|| prs::to_table(&rows, ascii, &changes.status_changed, show_branch)),
        });
    }
    if let Some(rows) = queue_rows {
        // The queue-level ETA (time until a newly added entry would merge) rides
        // alongside the header as a dim note.
        let eta = sections.queue_next_eta.map(|secs| {
            format!(
                "~{} to merge",
                timefmt::eta(Duration::from_secs(secs.max(0) as u64))
            )
        });
        let note = match (eta, warnings.contains(&FetchScope::Queue)) {
            (Some(eta), true) => Some(format!("{eta}; partial data")),
            (eta, false) => eta,
            (None, true) => Some("partial data".to_string()),
        };
        specs.push(SectionSpec {
            title: "Merge Queue",
            accent: status::PEACH,
            count: rows.len().to_string(),
            note,
            empty: "No merge queue.",
            table: (!rows.is_empty()).then(|| queue::to_table(rows, ascii, show_branch)),
        });
    }
    if let Some(rows) = sections.merged.as_deref().filter(|_| visible.merged) {
        specs.push(SectionSpec {
            title: "My merged PRs",
            accent: status::MAUVE,
            count: rows.len().to_string(),
            note: partial_note(warnings, FetchScope::Merged),
            empty: "No recent merged PRs.",
            table: (!rows.is_empty())
                .then(|| merged::to_table(rows, ascii, &changes.newly_merged, show_branch)),
        });
    }
    let (mut y, mut caret, compact, ship_sel) =
        paint_sections(s, &specs, ui.selected, ascii, top, row_positions);
    if visible.shipments
        && let Some(stats) = &sections.commits
    {
        let (next, ship_caret) = paint_commits(s, stats, ship_sel, ascii, y, row_positions);
        y = next + 1;
        caret = caret.or(ship_caret);
    }
    (y, caret, compact)
}

/// The Reviews view: PRs to review (with a per-row review-state glyph), then
/// merged PRs I reviewed. Returns the next free row, the selection caret, and
/// whether the width hid information.
fn paint_reviews(
    s: &mut impl TextSurface,
    input: SectionPaint<'_>,
    top: u16,
    row_positions: &mut Vec<u16>,
) -> (u16, Option<u16>, bool) {
    let FrameContent {
        sections,
        ui,
        warnings,
        ascii,
        ..
    } = input.frame;
    let visible = input.visible;
    let show_branch = ui.branch;
    let mut specs = Vec::new();
    if let Some(rows) = sections.reviews.as_ref().filter(|_| visible.reviews) {
        specs.push(SectionSpec {
            title: "Reviews",
            accent: status::LAVENDER,
            count: sections.reviews_total.map_or_else(
                || rows.len().to_string(),
                |total| format!("{} of {total}", rows.len()),
            ),
            note: partial_note(warnings, FetchScope::Reviews),
            empty: "No PRs to review.",
            table: (!rows.is_empty()).then(|| reviews::open_to_table(rows, ascii, show_branch)),
        });
    }
    if let Some(rows) = sections
        .reviewed_merged
        .as_ref()
        .filter(|_| visible.reviewed_merged)
    {
        specs.push(SectionSpec {
            title: "Reviewed & merged",
            accent: status::MAUVE,
            count: rows.len().to_string(),
            note: partial_note(warnings, FetchScope::ReviewedMerged),
            empty: "No reviewed PRs merged recently.",
            table: (!rows.is_empty()).then(|| reviews::merged_to_table(rows, ascii, show_branch)),
        });
    }
    let (y, caret, compact, _) = paint_sections(s, &specs, ui.selected, ascii, top, row_positions);
    (y, caret, compact)
}

/// Paint the dashboard's body onto `s` from row `top`: the watch-only tab strip
/// and the active view's sections. Rows with unread changes
/// (per `changes`) are flagged with a leading marker. `tabs` is set only while
/// watching, since the view switcher is an interactive affordance. `ascii`
/// selects letters/parens over Nerd Font glyphs/bars; colors are written as
/// styles and downsampled by the surface's `Profile` at encode/render time.
///
/// Returns the next free row, the selection caret, and whether width hid information.
fn paint_body(
    s: &mut impl TextSurface,
    input: SectionPaint<'_>,
    tabs: bool,
    top: u16,
    row_positions: &mut Vec<u16>,
) -> (u16, Option<u16>, bool) {
    let mut y = top;
    if tabs {
        y = render::paint_tabs(s, input.frame.ui.view, input.frame.ascii, y) + 1;
    }
    let (y, caret, compact) = match input.frame.ui.view {
        View::Mine => paint_mine(s, input, y, row_positions),
        View::Reviews => paint_reviews(s, input, y, row_positions),
    };
    // Highlight the selected row once the whole body is painted, so the bar
    // spans the content and covers the hand-laid-out shipments section too.
    if let Some(row) = caret {
        render::highlight_row(s, row);
    }
    (y, caret, compact)
}

/// Paint the bottom block from row `top`: optional one-shot help, search prompt,
/// status, then footer. A blank row separates each part. The watch pins the
/// search prompt, status, and footer to the last screen rows.
///
/// Returns the next free row and, while the search prompt is capturing, where
/// the terminal's own cursor should rest (relative to `s`).
fn paint_bottom(
    s: &mut impl TextSurface,
    input: SectionPaint<'_>,
    chrome: FrameChrome<'_>,
    layout: BottomLayout,
) -> (u16, Option<Position>) {
    let FrameContent {
        sections,
        ui,
        ascii,
        ..
    } = input.frame;
    let mut y = layout.top;
    let mut painted = false;
    let mut caret = None;
    if layout.show_help {
        y = render::paint_help(s, ui.view, ascii, y);
        painted = true;
    }
    if !ui.search.is_empty() || ui.searching {
        if painted {
            y += 1;
        }
        let matches = nav::targets_visible(ui.view, sections, &ui.search, input.visible).len();
        let (next, at) = render::paint_search_prompt(s, &ui.search, matches, ascii, y);
        y = next;
        // Only while the prompt is capturing: with the filter merely applied,
        // the line is a static reminder and the cursor stays hidden.
        caret = ui.searching.then_some(at);
        painted = true;
    }
    if !chrome.status.is_empty() {
        if painted {
            y += 1;
        }
        for line in chrome.status.lines() {
            y = render::paint_dim(s, line, y);
        }
        painted = true;
    }
    if let Some((interval, _)) = chrome.footer {
        if painted {
            y += 1;
        }
        y = render::paint_footer_state(s, interval, layout.refresh_state, layout.more, ascii, y);
    }
    (y, caret)
}

/// Paint the body and then the bottom block right under it, as one unpinned
/// run of rows. Used for one-shot and piped output, and for the inline
/// interactive frame — anywhere the dashboard is as tall as its content rather
/// than laid out for a screen of a known height.
fn paint_dashboard(
    s: &mut impl TextSurface,
    content: FrameContent<'_>,
    chrome: FrameChrome<'_>,
) -> (u16, Option<Position>) {
    let input = SectionPaint {
        frame: content,
        visible: Visibility::all(content.sections),
    };
    let (y, _, compact) = paint_body(s, input, chrome.footer.is_some(), 0, &mut Vec::new());
    let refresh_state = if chrome.footer.is_some_and(|(_, refreshing)| refreshing) {
        render::RefreshState::Refreshing
    } else {
        render::RefreshState::Normal
    };
    paint_bottom(
        s,
        input,
        chrome,
        BottomLayout {
            refresh_state,
            show_help: content.ui.show_help,
            more: compact,
            top: y,
        },
    )
}

/// A safe upper bound on the dashboard body's height, used to size a surface
/// before it is cropped to the painted height.
fn height_bound(s: &Sections, ui: &Ui) -> u16 {
    // Tabs + search + error + footer + slack.
    let mut n = 10usize;
    match ui.view {
        View::Mine => {
            n += s.prs.as_ref().map_or(0, |r| r.len() + 3);
            n += s.queue.as_ref().map_or(0, |r| r.len() + 3);
            n += s.merged.as_ref().map_or(0, |r| r.len() + 3);
            // Header + one label row per bucket (upcoming + each release).
            n += match &s.commits {
                None => 0,
                Some(commits::CommitStats::Unavailable) => 4,
                Some(commits::CommitStats::Available { releases, .. }) => releases.len() + 4,
            };
        }
        View::Reviews => {
            n += s.reviews.as_ref().map_or(0, |r| r.len() + 3);
            n += s.reviewed_merged.as_ref().map_or(0, |r| r.len() + 3);
        }
    }
    if ui.show_help {
        n += render::help_height(ui.view) + 1;
    }
    n as u16
}

/// Paint the one-row `Loading...` startup frame (a single dim line) and render it.
/// Shared by the watch's first paint when there's no cache and by interactive
/// `--once`, so both show the identical loading frame.
pub(super) fn paint_loading(screen: &mut Screen<Stdout>) -> Result<()> {
    screen.resize((screen.width().max(1), 1));
    screen.clear();
    render::paint_dim(screen, "Loading...", 0);
    screen.render()?;
    Ok(())
}

fn staging_buffer(surface: &impl TextSurface, width: u16, height: u16) -> TextBuffer {
    TextBuffer::new(width, height)
        .with_width_mode(surface.width_mode())
        .with_eaw_wide(surface.eaw_wide())
}

pub(super) fn ascii_mode(explicit: bool, profile: Profile) -> bool {
    explicit || profile == Profile::Disabled
}

/// A safe upper bound on the bottom block's height (search prompt, error line,
/// footer, help legend, and the blank row between each).
fn bottom_bound(ui: &Ui, status: &str) -> u16 {
    let mut n = 6usize;
    if ui.show_help {
        n += render::help_height(ui.view) + 1;
    }
    n += status.lines().count().saturating_sub(1);
    n as u16
}

pub(super) fn watch_body(
    screen: &impl TextSurface,
    content: FrameContent<'_>,
) -> (TextBuffer, u16, Option<u16>, bool, Vec<u16>) {
    let mut body = staging_buffer(
        screen,
        screen.bounds().width,
        height_bound(content.sections, content.ui).max(1),
    );
    let top = if content.ui.show_help {
        render::paint_help(&mut body, content.ui.view, content.ascii, 0) + 1
    } else {
        0
    };
    let mut row_positions = Vec::new();
    let input = SectionPaint {
        frame: content,
        visible: Visibility::all(content.sections),
    };
    let (body_h, selected, compact) = paint_body(&mut body, input, true, top, &mut row_positions);
    (body, body_h, selected, compact, row_positions)
}

/// Paint a watch frame with a scrollable body and a pinned bottom block.
/// The caller must clear the surface first.
pub fn paint_watch_frame(
    screen: &mut impl TextSurface,
    sections: &Sections,
    ui: &Ui,
    changes: &Changes,
    status: &str,
    footer: Option<(&str, bool)>,
    ascii: bool,
) -> Option<Position> {
    paint_watch_frame_with_warnings(
        screen,
        FrameContent {
            sections,
            ui,
            changes,
            warnings: &[],
            ascii,
        },
        FrameChrome { status, footer },
        false,
    )
}

pub(super) fn paint_watch_frame_with_warnings(
    screen: &mut impl TextSurface,
    content: FrameContent<'_>,
    chrome: FrameChrome<'_>,
    paused: bool,
) -> Option<Position> {
    let bounds = screen.bounds();
    let input = SectionPaint {
        frame: content,
        visible: Visibility::all(content.sections),
    };
    let (mut body, body_h, selected, compact, _) = watch_body(screen, content);
    let bottom_h = bottom_height(content.ui, chrome.status, chrome.footer, false) as u16;
    let mut bottom = staging_buffer(screen, bounds.width, bottom_h.max(1));
    let refresh_state = if chrome.footer.is_some_and(|(_, refreshing)| refreshing) {
        render::RefreshState::Refreshing
    } else if paused {
        render::RefreshState::Paused
    } else {
        render::RefreshState::Normal
    };
    let (bottom_h, caret) = paint_bottom(
        &mut bottom,
        input,
        chrome,
        BottomLayout {
            refresh_state,
            show_help: false,
            more: compact,
            top: 0,
        },
    );
    let offset = content.ui.scroll.unwrap_or_else(|| {
        render::body_scroll_offset(body_h, bounds.height.saturating_sub(bottom_h), selected)
    });
    let (top, cut) = render::compose_scrolled(
        screen,
        &mut body,
        body_h,
        &mut bottom,
        bottom_h,
        bounds.height,
        offset,
    );
    caret
        .filter(|p| p.y >= cut)
        .map(|p| Position::new(p.x.min(bounds.width.saturating_sub(1)), top + p.y - cut))
}

/// Paint the dashboard onto a `Screen` and render it.
///
/// `DashboardLayout::Pinned` is the watch layout: the screen is the whole
/// terminal, the bottom block (search prompt, error line, footer) is glued to
/// its last rows, and the body scrolls to the selected row.
/// `DashboardLayout::Inline` — the inline interactive one-shot — sizes the
/// screen to the dashboard's own height and paints both as one run of rows.
///
/// Returns the search caret's resting cell, if the prompt is capturing.
pub(super) fn render_dashboard(
    screen: &mut Screen<Stdout>,
    content: FrameContent<'_>,
    chrome: FrameChrome<'_>,
    layout: DashboardLayout,
) -> Result<Option<Position>> {
    let caret = match layout {
        DashboardLayout::Pinned { paused } => {
            // The managed area already fills the alternate screen: it is fitted on
            // entry and refitted on every resize event, so there is nothing to do
            // per frame. Refitting here would only re-query the terminal size on
            // every redraw (and, before uncurses 0.0.2, force a clear + full
            // repaint — the flicker this replaced).
            screen.clear();
            paint_watch_frame_with_warnings(screen, content, chrome, paused)
        }
        DashboardLayout::Inline => {
            let w = screen.width().max(1);
            // Inline output keeps its full height, even on a short terminal.
            screen.resize((
                w,
                (height_bound(content.sections, content.ui)
                    + bottom_bound(content.ui, chrome.status))
                .max(1),
            ));
            screen.clear();
            let (used, caret) = paint_dashboard(screen, content, chrome);
            screen.resize((w, used.max(1)));
            caret
        }
    };
    // Steer the terminal's own cursor to the prompt, so the search line gets a
    // real (blinking, shape-honoring) cursor instead of a painted stand-in.
    match caret {
        Some(pos) => screen.set_cursor_position(pos),
        None => screen.clear_cursor_position(),
    }
    screen.render()?;
    Ok(caret)
}

/// Paint a whole dashboard onto an offscreen [`TextBuffer`] sized to its content
/// and encode it, `profile` deciding how much styling survives (`Disabled` drops
/// SGR and hyperlinks, so piped output is plain). What `--once` writes to the
/// terminal, and what the `demo` example renders fake data through, so the
/// README screenshot can't drift from the real layout.
pub fn render_to_string(
    sections: &Sections,
    ui: &Ui,
    changes: &Changes,
    footer: Option<(&str, bool)>,
    ascii: bool,
    profile: Profile,
) -> String {
    render_to_string_with_warnings(
        FrameContent {
            sections,
            ui,
            changes,
            warnings: &[],
            ascii,
        },
        FrameChrome { status: "", footer },
        profile,
    )
}

pub(super) fn render_to_string_with_warnings(
    content: FrameContent<'_>,
    chrome: FrameChrome<'_>,
    profile: Profile,
) -> String {
    let w = render::OUTPUT_WIDTH as u16;
    let mut canvas = TextBuffer::new(
        w,
        height_bound(content.sections, content.ui) + bottom_bound(content.ui, chrome.status),
    );
    // One-shot output never searches, so there is no caret to place.
    let (used, _) = paint_dashboard(&mut canvas, content, chrome);
    canvas.resize(w, used.max(1));

    let mut out = Vec::new();
    canvas
        .encode_with(&mut out, profile)
        .expect("encoding to a Vec cannot fail");
    String::from_utf8(out).expect("uncurses encodes valid UTF-8")
}

/// Render the dashboard once into an offscreen [`TextBuffer`] sized to its content,
/// then encode it to the terminal's output with the **detected** color profile
/// (plain when piped) and exit. Used by `--once` and non-TTY output.
pub(super) fn render_once(
    terminal: &Terminal<Stdin, Stdout>,
    sections: &Sections,
    cli: &Cli,
    changes: &Changes,
    warnings: &[FetchScope],
    chrome: FrameChrome<'_>,
) -> Result<()> {
    let profile = Profile::detect_from(terminal.env(), terminal.is_terminal().1);
    let ascii = ascii_mode(cli.ascii, profile);
    // One-shot output has no interaction: no tabs, no selection, no search; the
    // help legend follows `--no-help` instead of the `?` toggle.
    let ui = Ui::once(cli);
    let painted = render_to_string_with_warnings(
        FrameContent {
            sections,
            ui: &ui,
            changes,
            warnings,
            ascii,
        },
        chrome,
        profile,
    );

    // A closed downstream pipe (`prowl --once | head`) is a clean exit, not an
    // error worth printing.
    let mut out = terminal.output();
    let write = out
        .write_all(painted.as_bytes())
        .and_then(|()| out.write_all(b"\n"))
        .and_then(|()| out.flush());
    match write {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Paint the "My Shipments" section: one row per bucket (upcoming + each
/// release), with the label, commit count, and relative age since the tag was
/// published, aligned into a trailing column. Returns the next row and the row
/// the selection caret was painted on, if any.
fn paint_commits(
    s: &mut impl TextSurface,
    stats: &commits::CommitStats,
    selected: Option<usize>,
    ascii: bool,
    top: u16,
    row_positions: &mut Vec<u16>,
) -> (u16, Option<u16>) {
    let commits::CommitStats::Available { upcoming, releases } = stats else {
        // The shipments rows lead with a 2-column gutter, not a table's marker
        // and glyph cells, so the placeholder follows that instead.
        return (
            render::paint_dim_at(s, "Commit stats unavailable.", 2, top),
            None,
        );
    };
    let count = |c: &commits::Count| format!("{}{}", c.mine, if c.capped { "+" } else { "" });

    // Total commits by me across everything shown (upcoming + the releases); a
    // `+` if any bucket hit the compare API's window and is a lower bound.
    let (total, capped) = upcoming
        .iter()
        .map(|b| &b.count)
        .chain(releases.iter().filter_map(|release| release.count.as_ref()))
        .fold((0usize, false), |(n, capped), c| {
            (n + c.mine, capped || c.capped)
        });
    let total = format!("{total}{}", if capped { "+" } else { "" });
    let mut y = render::paint_header(
        s,
        "My Shipments",
        status::BLUE,
        Some(&total),
        None,
        ascii,
        top,
    );

    // Each row: the upcoming (unreleased) version first (no publish age), then
    // the shipped releases newest-first with their relative publish age. A row
    // with a URL renders its label as a link to it.
    let value = |c: Option<&commits::Count>| match c {
        Some(c) => count(c),
        None => "unavailable".to_string(),
    };
    let mut rows: Vec<(String, Option<String>, String, Option<String>)> = vec![(
        "upcoming".to_string(),
        upcoming.as_ref().map(|b| b.url.clone()),
        value(upcoming.as_ref().map(|bucket| &bucket.count)),
        None,
    )];
    for r in releases {
        rows.push((
            r.tag.clone(),
            Some(r.url.clone()),
            value(r.count.as_ref()),
            r.published_at.as_deref().map(|p| timefmt::age_of(Some(p))),
        ));
    }

    // Right-align the labels and pad the counts to shared widths, so the colons,
    // counts, and publish ages each line up in a readable column.
    let label_w = rows
        .iter()
        .map(|(l, ..)| s.str_width(l) as usize)
        .max()
        .unwrap_or(0);
    let value_w = rows
        .iter()
        .map(|(.., v, _)| s.str_width(v) as usize)
        .max()
        .unwrap_or(0);

    // The selection index counts only navigable (URL-bearing) rows; the sole
    // url-less row is a commit-less "upcoming", which then shifts the rendered
    // caret row down by one.
    let sel_row = selected.map(|k| if upcoming.is_some() { k } else { k + 1 });

    let mut caret = None;
    for (i, (label, url, value, age)) in rows.iter().enumerate() {
        if url.is_some() {
            row_positions.push(y);
        }
        // The first row is the upcoming (unreleased) version; set it apart in
        // italics. The label links to the bucket's log/release page.
        let style = if i == 0 && !ascii {
            Style::new().italic()
        } else {
            Style::new()
        };
        let cell = match url {
            Some(url) => render::Cell::link_styled(label.clone(), url.clone(), style),
            None => render::Cell::styled(label.clone(), style),
        };
        // A 2-column leading gutter keeps the labels aligned; the selected row
        // is reported here and highlighted by `paint_body` once the body is done.
        if Some(i) == sel_row {
            caret = Some(y);
        }
        let x = (2 + label_w - s.str_width(label) as usize) as u16;
        let p = s.set_str((x, y), &cell.text, cell.pen.clone());
        let p = s.set_str((p.x, y), &format!(": {value}"), None);
        if let Some(age) = age {
            let x = p.x + (value_w - s.str_width(value) as usize + 3) as u16;
            s.set_str((x, y), age, Style::new().faint());
        }
        y += 1;
    }
    (y, caret)
}

#[cfg(test)]
mod tests;
