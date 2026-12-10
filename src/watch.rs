mod probe;
#[cfg(all(test, unix))]
mod resume_tests;

use self::probe::Probing;
use crate::changes::{Changes, Tracker};
use crate::cli::{Cli, View};
use crate::fetch::{FetchIssue, FetchOutcome, FetchScope, FetchScratch, FetchSource};
use crate::github::{self, Client, Repo};
use crate::paint::{DashboardLayout, FrameChrome, FrameContent};
use crate::schedule::{Due, Schedule};
use crate::{
    Sections, Ui, Visibility, cache, clipboard, commits, fetch, model, nav, open, paint, render,
    resume, short_error, timefmt,
};
use anyhow::{Context, Result};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use uncurses::ansi::kitty::KittyKeyboardFlags;
use uncurses::buffer::{Bounded, SurfaceMut};
use uncurses::event::{Event, MouseButton};
use uncurses::layout::Position;
use uncurses::program::{MouseTracking, Program};
use uncurses::terminal::{Stdin, Stdout, Terminal};
use uncurses::text::TextSurface;

const INPUT_POLL_INTERVAL: Duration = Duration::from_millis(60);
static TERMINATION_REQUESTED: AtomicBool = AtomicBool::new(false);

pub(super) fn install_termination_handler() -> Result<()> {
    ctrlc::set_handler(|| TERMINATION_REQUESTED.store(true, Ordering::Release))
        .context("installing termination handler")
}

pub(super) fn termination_requested() -> bool {
    TERMINATION_REQUESTED.load(Ordering::Acquire)
}

/// Which tracker baselines (open PRs, merged PRs) a refresh has replaced with
/// trusted live data. Each baseline arms its own part of the bell.
#[derive(Debug, Default, Clone, Copy)]
struct Armed {
    open: bool,
    merged: bool,
}

/// Diff a refresh against the tracker baseline. The bool says whether the
/// bell should ring: a change rings only once its baseline is armed, and a
/// baseline is armed only by a refresh that replaced it with trusted live
/// data, so changes made while prowl was closed never ring.
fn track_changes(
    prev: &mut Option<Tracker>,
    armed: &mut Armed,
    sections: &Sections,
    issues: &[FetchIssue],
) -> (Changes, bool) {
    let open_issue = issues.iter().any(|issue| issue.scope() == FetchScope::Mine);
    let merged_issue = issues
        .iter()
        .any(|issue| issue.scope() == FetchScope::Merged);
    let mut tracker = Tracker::build(sections.prs.as_deref(), sections.merged.as_deref());
    tracker.preserve_untrusted(prev.as_ref(), open_issue, merged_issue);
    let changes = Tracker::advance(prev, tracker);
    let ring = (armed.open && !changes.status_changed.is_empty())
        || (armed.merged && !changes.newly_merged.is_empty());
    armed.open |= !open_issue;
    armed.merged |= !merged_issue;
    (changes, ring)
}

/// Start an interactive program and restore it if any setup step fails after
/// entering raw mode.
fn start_program(terminal: Terminal<Stdin, Stdout>) -> Result<Program<Stdin, Stdout>> {
    let mut program = Program::new(terminal)?;
    match program.init().and_then(|()| program.hide_cursor()) {
        Ok(()) => Ok(program),
        Err(error) => {
            let _ = program.finish();
            Err(error.into())
        }
    }
}

fn run_once_session(
    program: &mut Program<Stdin, Stdout>,
    cli: &Cli,
    client: &Client,
    repo: &Repo,
) -> Result<Option<FetchOutcome>> {
    // Inline loading frame; raw mode swallows keystrokes so nothing echoes into
    // the output while we wait.
    paint::paint_loading(program.screen_mut())?;

    // Fetch off-thread so `q` stays live during network I/O. `me` and the
    // default branch are resolved here too, so the first round-trip never blocks
    // the abort key.
    let (cli2, client2, repo2) = (cli.clone(), client.clone(), repo.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let fetched = (|| -> Result<FetchOutcome> {
            let me = client2.me()?;
            // Only the selected view: `--once` output has no Tab to switch.
            Ok(fetch::fetch(
                FetchSource {
                    cli: &cli2,
                    client: &client2,
                    repo: &repo2,
                    me: &me,
                },
                &mut None,
                cli2.view == View::Mine,
                cli2.view == View::Reviews,
            ))
        })();
        let _ = tx.send(fetched); // ignored if we already aborted (rx dropped)
    });

    // `None` => the user aborted; `Some(result)` => the fetch finished.
    let fetched = loop {
        if termination_requested() {
            break None;
        }
        match rx.try_recv() {
            Ok(result) => break Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                break Some(Err(anyhow::anyhow!("fetch worker stopped unexpectedly")));
            }
        }
        if program.poll_event(Some(INPUT_POLL_INTERVAL))? {
            let mut aborted = false;
            while let Some(ev) = program.try_read_event()? {
                if let Action::Quit = classify(&ev) {
                    aborted = true;
                }
            }
            if aborted {
                break None;
            }
        }
    };

    match fetched {
        Some(Ok(outcome)) => {
            // Replace the loading frame with the dashboard, then leave it inline.
            let ascii = paint::ascii_mode(cli.ascii, program.screen().color_profile());
            let status = outcome.status();
            let warnings = outcome.warnings();
            let ui = Ui::once(cli);
            let changes = Changes::default();
            paint::render_dashboard(
                program.screen_mut(),
                FrameContent {
                    sections: outcome.sections(),
                    ui: &ui,
                    changes: &changes,
                    warnings: &warnings,
                    ascii,
                },
                FrameChrome {
                    status: &status,
                    footer: None,
                },
                DashboardLayout::Inline,
            )?;
            if outcome.has_errors() {
                Err(anyhow::anyhow!("{status}"))
            } else {
                Ok(Some(outcome))
            }
        }
        Some(Err(error)) => Err(error),
        None => {
            // Aborted: wipe the loading frame so nothing is left behind.
            program.screen_mut().clear();
            program.screen_mut().render()?;
            Ok(None)
        }
    }
}

pub(super) fn run_once_interactive(
    terminal: Terminal<Stdin, Stdout>,
    cli: &Cli,
    client: &Client,
    repo: &Repo,
) -> Result<()> {
    let mut program = start_program(terminal)?;
    let result = run_once_session(&mut program, cli, client, repo);
    // Always finish, but preserve a session error if teardown also failed.
    let finish = program.finish();
    let sections = result?;
    finish?;
    if let Some(outcome) = sections
        && outcome.is_clean()
        && !cli.no_cache
    {
        cache::save(repo, cli.required, outcome.sections());
    }
    Ok(())
}

pub(super) enum ExitOutcome {
    Result(Result<()>),
    Terminated,
}

pub(super) fn resolve_interactive_exit(
    outcome: Result<Result<()>>,
    terminated: bool,
) -> Result<ExitOutcome> {
    let result = outcome?;
    if terminated {
        Ok(ExitOutcome::Terminated)
    } else {
        Ok(ExitOutcome::Result(result))
    }
}

fn run_watch_lifecycle<T>(
    start: impl FnOnce() -> Result<T>,
    run: impl FnOnce(&mut T) -> Result<()>,
    stop: impl FnOnce(T) -> Result<()>,
) -> Result<Result<()>> {
    // `stop` always runs, so `Program::finish` restores the terminal after
    // a clean quit or an error from the event loop.
    let mut app = start()?;
    let result = run(&mut app);
    stop(app)?;
    Ok(result)
}

pub(super) fn run_watch(
    terminal: Terminal<Stdin, Stdout>,
    cli: &Cli,
    client: &Client,
    repo: &Repo,
) -> Result<Result<()>> {
    run_watch_lifecycle(
        || App::start(terminal, cli, client, repo),
        App::run,
        App::stop,
    )
}

/// What a keypress or resize means to the watch loop in normal (non-search) mode.
enum Action {
    /// Ignore (an unbound key, or a non-input event).
    None,
    /// `q`/`Ctrl-C`: quit.
    Quit,
    /// `Ctrl-R`: refresh now.
    Refresh,
    /// `r`: mark the selected PR as read.
    MarkRead,
    /// `R`: mark all PRs as read.
    MarkAllRead,
    /// `?`: toggle the help legend.
    ToggleHelp,
    /// `Tab`: switch to the other view.
    SwitchView,
    /// `Enter`: open the selected row in the browser.
    Open,
    /// `Shift+Enter`: open every link in the section the cursor is in.
    OpenSection,
    /// `y`: copy the selected row's link.
    Copy,
    /// `Y`: copy every link in the section the cursor is in.
    CopySection,
    /// `/`: open the search prompt.
    Search,
    /// `Esc`: clear an applied filter, or quit when there is none.
    Cancel,
    /// A movement key: move the selection cursor.
    Move(nav::Move),
    /// Page up or down without changing the selected link.
    Scroll(bool),
    /// `Ctrl-Z`: suspend to the shell, then resume.
    Suspend,
    /// The terminal was resized to these cell dimensions.
    Resize(u16, u16),
}

/// A keystroke while the search prompt is open (raw text input, unlike the
/// semantic [`Action`]s of normal mode).
#[derive(Debug, PartialEq, Eq)]
enum SearchAction<'a> {
    /// Ignore (an unbound key, or a non-input event).
    None,
    /// Produced text to append to the query.
    Text(&'a str),
    /// Backspace: drop the last query character.
    Backspace,
    /// Enter: apply the filter and leave the prompt.
    Enter,
    /// Esc: clear the filter and leave the prompt.
    Esc,
    /// `Ctrl-C`: quit, including while the prompt is open.
    Quit,
    /// `Ctrl-Z`: suspend to the shell, then resume.
    Suspend,
    Scroll(bool),
    /// The terminal was resized to these cell dimensions.
    Resize(u16, u16),
}

/// Classify an event into a normal-mode [`Action`]. In raw mode the signal keys
/// arrive as ordinary key events, so `ctrl+c`/`ctrl+z` are matched here rather
/// than through signal handlers. `Key::matches` is case-sensitive, so the
/// case-insensitive bindings list both forms.
fn classify(ev: &Event) -> Action {
    match ev {
        Event::KeyPress(k) => {
            if k.matches_any(["q", "Q", "ctrl+c"]) {
                Action::Quit
            } else if k.matches("esc") {
                Action::Cancel
            } else if k.matches("ctrl+r") {
                Action::Refresh
            } else if k.matches("R") {
                Action::MarkAllRead
            } else if k.matches("r") {
                Action::MarkRead
            } else if k.matches("?") {
                Action::ToggleHelp
            } else if k.matches("tab") {
                Action::SwitchView
            } else if k.matches("shift+enter") {
                Action::OpenSection
            } else if k.matches("enter") {
                Action::Open
            } else if k.matches("y") {
                Action::Copy
            } else if k.matches("Y") {
                Action::CopySection
            } else if k.matches("/") {
                Action::Search
            } else if k.matches("ctrl+z") {
                Action::Suspend
            } else if k.matches_any(["j", "down"]) {
                Action::Move(nav::Move::Down)
            } else if k.matches_any(["k", "up"]) {
                Action::Move(nav::Move::Up)
            } else if k.matches("g") {
                Action::Move(nav::Move::Top)
            } else if k.matches("G") {
                Action::Move(nav::Move::Bottom)
            } else if k.matches("ctrl+d") {
                Action::Move(nav::Move::HalfDown)
            } else if k.matches("ctrl+u") {
                Action::Move(nav::Move::HalfUp)
            } else if k.matches("pageup") {
                Action::Scroll(false)
            } else if k.matches("pagedown") {
                Action::Scroll(true)
            } else {
                Action::None
            }
        }
        Event::Resize(ws) => Action::Resize(ws.col, ws.row),
        _ => Action::None,
    }
}

/// Classify an event while the search prompt is open: printable characters
/// extend the query, everything else is an edit/exit key. `q` remains a
/// searchable character, while `Ctrl-C` quits and Esc closes the prompt.
fn classify_search(ev: &Event) -> SearchAction<'_> {
    match ev {
        Event::KeyPress(k) => {
            if let Some(text) = k.text.as_deref() {
                SearchAction::Text(text)
            } else if k.matches("backspace") {
                SearchAction::Backspace
            } else if k.matches_any(["enter", "shift+enter"]) {
                SearchAction::Enter
            } else if k.matches("esc") {
                SearchAction::Esc
            } else if k.matches("ctrl+c") {
                SearchAction::Quit
            } else if k.matches("ctrl+z") {
                SearchAction::Suspend
            } else if k.matches("pageup") {
                SearchAction::Scroll(false)
            } else if k.matches("pagedown") {
                SearchAction::Scroll(true)
            } else {
                SearchAction::None
            }
        }
        Event::Resize(ws) => SearchAction::Resize(ws.col, ws.row),
        _ => SearchAction::None,
    }
}

/// What the watch loop should do after handling a batch of input.
enum Flow {
    /// Keep waiting / keep fetching.
    Continue,
    /// `Ctrl-R` was pressed: refresh now.
    Refresh,
    /// A quit key was pressed: leave the loop (the caller tears the screen down).
    Quit,
}

impl Ui {
    /// The non-interactive form used by `--once` / piped output: the `--view`
    /// sections, the help legend per `--no-help`, no selection and no search.
    pub fn once(cli: &Cli) -> Ui {
        Ui {
            view: cli.view,
            show_help: !cli.no_help,
            selected: None,
            scroll: None,
            search: String::new(),
            searching: false,
            branch: cli.branch,
        }
    }

    /// The sections to paint: `good` filtered by the active search, or `good`
    /// itself when there's no query. `buf` owns the filtered copy if one is made,
    /// so the returned reference stays valid for the caller.
    fn shown<'a>(&self, good: &'a Sections, buf: &'a mut Option<Sections>) -> &'a Sections {
        if self.search.is_empty() {
            good
        } else {
            buf.insert(nav::filter(good, &self.search))
        }
    }

    fn selected_url(&self, good: &Sections) -> Option<String> {
        let selected = self.selected?;
        let mut filtered = None;
        let shown = self.shown(good, &mut filtered);
        nav::targets_visible(self.view, shown, &self.search, Visibility::all(shown))
            .get(selected)
            .map(|target| target.url.to_string())
    }

    fn restore_selection(&mut self, good: &Sections, url: Option<&str>) {
        self.selected = url.and_then(|url| {
            let mut filtered = None;
            let shown = self.shown(good, &mut filtered);
            nav::target_index(self.view, shown, &self.search, Visibility::all(shown), url)
        });
    }

    fn scroll_page(&mut self, down: bool, body_h: u16, available: u16, selected_row: Option<u16>) {
        self.scroll_by(down, available.max(1), body_h, available, selected_row);
    }

    fn scroll_by(
        &mut self,
        down: bool,
        step: u16,
        body_h: u16,
        available: u16,
        selected_row: Option<u16>,
    ) {
        let max = body_h.saturating_sub(available);
        let offset = self
            .scroll
            .unwrap_or_else(|| render::body_scroll_offset(body_h, available, selected_row))
            .min(max);
        self.scroll = Some(if down {
            offset.saturating_add(step).min(max)
        } else {
            offset.saturating_sub(step)
        });
    }

    /// Apply a watch-frame mouse event. Return the exact painted hyperlink,
    /// if any, for the caller to open.
    pub fn mouse_event(
        &mut self,
        screen: &impl TextSurface,
        sections: &Sections,
        status: &str,
        footer: Option<(&str, bool)>,
        ascii: bool,
        event: &Event,
    ) -> Option<String> {
        let (mouse, down) = match event {
            Event::MouseWheel(mouse) if mouse.button == MouseButton::WheelUp => {
                (mouse, Some(false))
            }
            Event::MouseWheel(mouse) if mouse.button == MouseButton::WheelDown => {
                (mouse, Some(true))
            }
            Event::MouseClick(mouse) if mouse.button == MouseButton::Left => (mouse, None),
            _ => return None,
        };
        let bounds = screen.bounds();
        let available = bounds
            .height
            .saturating_sub(paint::bottom_height(self, status, footer, false) as u16);
        let mut filtered = None;
        let shown = self.shown(sections, &mut filtered);
        let changes = Changes::default();
        let (_, height, selected, _, rows) = paint::watch_body(
            screen,
            FrameContent {
                sections: shown,
                ui: self,
                changes: &changes,
                warnings: &[],
                ascii,
            },
        );
        if let Some(down) = down {
            self.scroll_by(down, 3, height, available, selected);
            return None;
        }
        if mouse.x >= bounds.width || mouse.y >= available {
            return None;
        }
        let offset = self
            .scroll
            .unwrap_or_else(|| render::body_scroll_offset(height, available, selected))
            .min(height.saturating_sub(available));
        let y = mouse.y + offset;
        if y >= height {
            return None;
        }
        let tab_row = if self.show_help {
            render::help_height(self.view) as u16 + 1
        } else {
            0
        };
        if y == tab_row {
            if let Some(view) = render::tab_at(screen, self.view, ascii, mouse.x) {
                self.view = view;
                self.selected = None;
                self.scroll = None;
                self.searching = false;
            }
            return None;
        }
        if let Some(index) = rows.iter().position(|row| *row == y) {
            self.selected = Some(index);
            self.scroll = Some(offset);
            self.searching = false;
        }
        screen
            .cell(Position::new(mouse.x, mouse.y))
            .and_then(|cell| cell.link())
            .map(|link| link.url.clone())
    }

    fn targets<'a>(
        &self,
        shown: &'a Sections,
        visible: Visibility,
        section: bool,
    ) -> Vec<nav::Target<'a>> {
        if section {
            return nav::section_at_visible(
                self.view,
                shown,
                &self.search,
                self.selected.unwrap_or_default(),
                visible,
            );
        }
        let targets = nav::targets_visible(self.view, shown, &self.search, visible);
        self.selected
            .and_then(|index| targets.get(index).copied())
            .into_iter()
            .collect()
    }

    fn copy_text(
        &self,
        shown: &Sections,
        visible: Visibility,
        format: &str,
        section: bool,
    ) -> Option<(String, usize)> {
        let targets = self.targets(shown, visible, section);
        if targets.is_empty() {
            return None;
        }
        let text = targets
            .iter()
            .map(|target| {
                let link = target.format(format);
                if section { format!("- {link}") } else { link }
            })
            .collect::<Vec<_>>()
            .join("\n");
        Some((text, targets.len()))
    }

    fn open_links(
        &self,
        shown: &Sections,
        visible: Visibility,
        section: bool,
        mut open: impl FnMut(&str) -> std::io::Result<()>,
    ) -> Result<()> {
        for target in self.targets(shown, visible, section) {
            open(target.url).with_context(|| format!("opening {}", target.url))?;
        }
        Ok(())
    }

    fn mark_read(&self, shown: &Sections, visible: Visibility, unread: &mut Changes, all: bool) {
        if all {
            *unread = Changes::default();
        } else if let Some(selected) = self.selected
            && let Some(number) = nav::targets_visible(self.view, shown, &self.search, visible)
                .get(selected)
                .and_then(|target| target.number)
        {
            unread.mark_read(number);
        }
    }
}

fn quota_pause_status(quotas: &[github::Quota], threshold: u8) -> Option<String> {
    if quotas.is_empty() {
        return None;
    }
    let resources = quotas
        .iter()
        .map(|quota| {
            format!(
                "{} {}/{} used (>{threshold}%), resets {}",
                quota.name,
                quota.used,
                quota.limit,
                quota.reset.format("%Y-%m-%dT%H:%M:%SZ")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some(format!(
        "auto-refresh paused: {resources}\n^R forces refresh"
    ))
}

/// The interactive watch, following the uncurses example `App` pattern: it owns
/// the `Screen` and all dashboard state. `start` brings the terminal up, `run`
/// drives the refresh + event loop (returning `Ok(())` when a quit key is
/// pressed), and `stop` tears it back down with `Program::finish`. The caller
/// always calls `stop`, so the terminal is restored on every path.
struct App<'a> {
    program: Program<Stdin, Stdout>,
    probing: Probing,
    cli: &'a Cli,
    client: &'a Client,
    repo: &'a Repo,
    me: String,
    default_branch: Option<String>,
    unapplied_releases: Option<commits::ReleaseMap>,
    required_context_memo: model::RequiredContextMemo,
    /// The constant next-refresh ETA shown in the key-hint footer.
    eta: String,
    /// Change-detection baseline and the latest combined section data.
    prev: Option<Tracker>,
    last_good: Option<Sections>,
    /// Unread changes stay marked until acknowledged, for this session only.
    unread: Changes,
    /// The interactive dashboard state: view, help visibility, selection, search.
    ui: Ui,
    /// A transient action message, such as a copy confirmation or open error.
    last_status: String,
    /// Section errors remain visible until the next refresh resolves them.
    fetch_issues: Vec<FetchIssue>,
    /// Which views each refresh fetches, and when each was last fetched.
    schedule: Schedule,
    paused_quotas: Vec<github::Quota>,
    /// Whether a fetch is in flight, so the footer can say `^R refreshing`.
    refreshing: bool,
    /// Which baselines arm the bell. Changes in a baseline that no refresh
    /// has yet replaced with trusted data are silent (they still highlight).
    armed: Armed,
    /// Whether we've switched from the inline loading frame to the alternate
    /// screen. The watch starts inline and enters the alt screen once the first
    /// fetch lands (or immediately when there's a cache to paint).
    in_alt: bool,
    /// Whether the terminal cursor is currently shown. `show_cursor`/
    /// `hide_cursor` always emit, so track the state and only toggle on a
    /// change — the cursor is shown solely while the search prompt captures.
    cursor_shown: bool,
    resume: Option<resume::Resume>,
    resume_warning: bool,
}

impl<'a> App<'a> {
    /// Bring the terminal up (raw mode, hidden cursor) from the supplied
    /// `Terminal` — the screen keeps the terminal's detected color profile. The
    /// loading frame shows **inline**; the alt screen is entered once the first
    /// fetch lands (or immediately when there's a cache to paint), so loading
    /// looks like ordinary command output before the dashboard takes over.
    fn start(
        terminal: Terminal<Stdin, Stdout>,
        cli: &'a Cli,
        client: &'a Client,
        repo: &'a Repo,
    ) -> Result<Self> {
        let mut program = start_program(terminal)?;
        // Only the watch probes: its full-screen frames use synchronized output
        // and the terminal's width policy. Inline `--once` output needs neither.
        let probing = match Probing::start(&mut program) {
            Ok(probing) => probing,
            Err(error) => {
                let _ = program.finish();
                return Err(error.into());
            }
        };

        let mut app = App {
            eta: timefmt::eta(cli.interval.dur),
            program,
            probing,
            cli,
            client,
            repo,
            me: String::new(),
            default_branch: None,
            unapplied_releases: None,
            required_context_memo: model::RequiredContextMemo::default(),
            prev: None,
            last_good: None,
            unread: Changes::default(),
            ui: Ui {
                view: cli.view,
                show_help: false,
                selected: None,
                scroll: None,
                search: String::new(),
                searching: false,
                branch: cli.branch,
            },
            last_status: String::new(),
            fetch_issues: Vec::new(),
            schedule: Schedule::default(),
            paused_quotas: Vec::new(),
            refreshing: false,
            armed: Armed::default(),
            in_alt: false,
            cursor_shown: false,
            resume: None,
            resume_warning: false,
        };

        // If the very first paint fails, restore the terminal before bailing
        // (`stop` handles both the inline and alt-screen states).
        if let Err(e) = app.paint_startup() {
            let _ = app.stop();
            return Err(e);
        }
        if app.program.supports_program_resume() {
            if let Ok(resume) = resume::Resume::capture(repo) {
                app.resume = Some(resume);
                app.report_resume();
            } else {
                app.resume_warning = true;
                app.clear_resume();
            }
        } else if std::env::var_os(uncurses::ansi::program_resume::TOKEN_ENV)
            .is_some_and(|token| !token.is_empty() && token.to_str().is_none())
        {
            app.resume_warning = true;
        }
        Ok(app)
    }

    fn report_resume(&mut self) {
        if let Some(resume) = &self.resume
            && resume.report(&mut self.program, self.ui.view).is_err()
        {
            self.resume_warning = true;
        }
    }

    fn clear_resume(&mut self) {
        if self.program.clear_program_resume().is_err() {
            self.resume_warning = true;
        }
    }

    /// The initial cache/loading paint, seeding change-detection from the cache
    /// so the first live refresh highlights what changed while prowl was away.
    fn paint_startup(&mut self) -> Result<()> {
        match (!self.cli.no_cache)
            .then(|| cache::load(self.repo, self.cli.required, self.cli.sort_open))
            .flatten()
        {
            Some(c) => {
                self.prev = Some(Tracker::build(
                    c.sections.prs.as_deref(),
                    c.sections.merged.as_deref(),
                ));
                self.last_good = Some(c.sections);
                // Cached data is real content, so go straight to the alt screen.
                self.enter_alt()?;
                self.redraw()?;
            }
            None => paint::paint_loading(self.program.screen_mut())?,
        }
        Ok(())
    }

    /// Switch from the inline loading frame to the alternate screen, once. The
    /// inline frame is dropped to zero rows and flushed first, so taking over the
    /// screen leaves the terminal as it was before prowl ran.
    fn enter_alt(&mut self) -> Result<()> {
        if !self.in_alt {
            let w = self.program.screen().width().max(1);
            self.program.screen_mut().resize((w, 0));
            self.program.screen_mut().render()?;
            self.program.enter_alt_screen()?;
            // The one place `autoresize` is the right tool: we now own the
            // whole window, and it is the only call that queries the terminal
            // for its row count — which we need, having just collapsed the
            // managed area to zero rows. Resize events carry their own size.
            self.program.autoresize()?;
            self.program.enable_mouse(MouseTracking::empty())?;
            self.in_alt = true;
        }
        Ok(())
    }

    /// Paint the current dashboard via [`paint::render_dashboard`], drawing the
    /// last good sections (or an empty frame, so a first-fetch error still
    /// shows its error line + footer) with unread changes highlighted.
    fn redraw(&mut self) -> Result<()> {
        let good = self.last_good.as_ref().unwrap_or(&Sections::EMPTY);
        let mut buf = None;
        let sections = self.ui.shown(good, &mut buf);
        let ascii = paint::ascii_mode(self.cli.ascii, self.program.screen().color_profile());
        let status = self.status();
        let warnings: Vec<_> = self
            .fetch_issues
            .iter()
            .filter_map(FetchIssue::warning_scope)
            .collect();
        // Pinning lays the frame out for a screen of a known height, which
        // is only true once we own the alternate screen.
        let layout = if self.in_alt {
            DashboardLayout::Pinned {
                paused: !self.paused_quotas.is_empty(),
            }
        } else {
            DashboardLayout::Inline
        };
        let caret = paint::render_dashboard(
            self.program.screen_mut(),
            FrameContent {
                sections,
                ui: &self.ui,
                changes: &self.unread,
                warnings: &warnings,
                ascii,
            },
            FrameChrome {
                status: &status,
                footer: Some((self.eta.as_str(), self.refreshing)),
            },
            layout,
        )?;
        // Reveal the cursor only once it's parked in the prompt, so it never
        // blinks at a stale cell.
        let want = caret.is_some();
        if want != self.cursor_shown {
            if want {
                self.program.show_cursor()?;
            } else {
                self.program.hide_cursor()?;
            }
            self.cursor_shown = want;
        }
        Ok(())
    }

    /// Drive the watch: loop fetch → paint → wait, returning `Ok(())` when the
    /// user presses a quit key. A `Ctrl-R` during the wait refreshes both views.
    fn run(&mut self) -> Result<()> {
        let mut manual = false;
        loop {
            if termination_requested() {
                return Ok(());
            }
            if self.update_quota()? {
                self.repaint_last()?;
            }
            let due = self.schedule.admit(
                self.ui.view,
                manual,
                !self.paused_quotas.is_empty(),
                self.cli.show_shipments() || self.cli.show_merged(),
            );
            if let Some(due) = due
                && let Flow::Quit = self.fetch_responsive(due)?
            {
                return Ok(());
            }
            match self.wait_interval()? {
                Flow::Quit => return Ok(()),
                flow => manual = matches!(flow, Flow::Refresh),
            }
        }
    }

    fn update_quota(&mut self) -> Result<bool> {
        let quotas = self.client.exceeded_quotas(self.cli.max_quota_usage)?;
        let changed = self.paused_quotas != quotas;
        self.paused_quotas = quotas;
        Ok(changed)
    }

    /// Tear the terminal back down. The consuming `Program::finish` is the
    /// idiomatic teardown: it exits the alternate screen, shows the cursor, and
    /// leaves raw mode.
    fn stop(mut self) -> Result<()> {
        let drained = self.probing.drain(&mut self.program);
        let result = self.program.finish();
        if self.resume_warning {
            let _ = writeln!(
                std::io::stderr(),
                "prowl: warning: program resume unavailable"
            );
        }
        result?;
        Ok(drained?)
    }

    /// Fetch on a detached background thread while the main thread keeps polling
    /// input, so quit/`?`/resize stay live and no network I/O ever blocks the UI.
    /// The result arrives over a channel; pressing quit returns immediately and
    /// abandons the in-flight request (the thread is reaped at process exit).
    /// Resolve `me` and the default branch here so the first round-trip never
    /// freezes input. `Ctrl-R` is ignored while a fetch is in flight.
    fn fetch_responsive(&mut self, due: Due) -> Result<Flow> {
        // The footer says `^R refreshing` (with `^R` dimmed) for the duration.
        self.refreshing = true;
        self.repaint_last()?;
        let flow = self.fetch_loop(due);
        self.refreshing = false;
        flow
    }

    /// The fetch + input-poll loop itself; [`Self::fetch_responsive`] wraps it to
    /// keep the `refreshing` footer state balanced on every exit path.
    fn fetch_loop(&mut self, due: Due) -> Result<Flow> {
        let (cli, client, repo) = (self.cli.clone(), self.client.clone(), self.repo.clone());
        let mut me = self.me.clone();
        let mut default_branch = self.default_branch.clone();
        let mut unapplied_releases = self.unapplied_releases.clone();
        let mut required_context_memo = self.required_context_memo.clone();
        let resolve = me.is_empty();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let fetched = (|| {
                if resolve {
                    me = client.me()?;
                }
                let outcome = fetch::fetch_scheduled_with_context_memo(
                    FetchSource {
                        cli: &cli,
                        client: &client,
                        repo: &repo,
                        me: &me,
                    },
                    FetchScratch {
                        default_branch: &mut default_branch,
                        unapplied_releases: &mut unapplied_releases,
                        memo: Some(&mut required_context_memo),
                    },
                    due,
                );
                Ok((
                    me,
                    default_branch,
                    unapplied_releases,
                    required_context_memo,
                    outcome,
                ))
            })();
            let _ = tx.send(fetched); // ignored if we already quit (rx dropped)
        });

        loop {
            if termination_requested() {
                return Ok(Flow::Quit);
            }
            match rx.try_recv() {
                Ok(Ok((
                    me,
                    default_branch,
                    unapplied_releases,
                    required_context_memo,
                    outcome,
                ))) => {
                    self.me = me;
                    self.default_branch = default_branch;
                    self.unapplied_releases = unapplied_releases;
                    self.required_context_memo = required_context_memo;
                    // Cleared before painting, so the result frame already shows
                    // the plain `^R refresh` hint again.
                    self.refreshing = false;
                    self.update_quota()?;
                    let facts = outcome.refresh_facts();
                    self.schedule.record(due, facts, chrono::Utc::now());
                    self.apply(outcome, due)?;
                    return Ok(Flow::Continue);
                }
                Ok(Err(e)) => {
                    self.refreshing = false;
                    self.update_quota()?;
                    self.show_error(e)?;
                    return Ok(Flow::Continue);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return Ok(Flow::Continue),
            }
            if self.program.poll_event(Some(INPUT_POLL_INTERVAL))? {
                while let Some(ev) = self.program.try_read_event()? {
                    if let Flow::Quit = self.handle_event(&ev)? {
                        return Ok(Flow::Quit);
                    }
                }
            }
        }
    }

    /// Wait out the refresh interval, staying responsive: `Ctrl-R` returns
    /// [`Flow::Refresh`] to refresh now, `?` toggles help, quit/suspend/resize
    /// are honored, other keys are discarded.
    fn wait_interval(&mut self) -> Result<Flow> {
        let deadline = Instant::now() + self.cli.interval.dur;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if termination_requested() {
                return Ok(Flow::Quit);
            }
            if !self
                .program
                .poll_event(Some(remaining.min(INPUT_POLL_INTERVAL)))?
            {
                continue;
            }
            while let Some(ev) = self.program.try_read_event()? {
                match self.handle_event(&ev)? {
                    Flow::Continue => {}
                    flow => return Ok(flow),
                }
            }
        }
        Ok(Flow::Continue)
    }

    /// Apply an input event's side effects (navigation, view switch, search,
    /// open, suspend, help toggle, resize repaint) and report the control flow it
    /// implies. While the search prompt is open every keystroke is text, so it is
    /// routed to [`Self::handle_search_event`] instead.
    fn handle_event(&mut self, ev: &Event) -> Result<Flow> {
        if self.probing.record(&mut self.program, ev)? {
            // The adopted width policy can change how the frame measures text.
            self.repaint_last()?;
            return Ok(Flow::Continue);
        }
        if matches!(ev, Event::KittyKeyboardEnhancements(_)) {
            self.program
                .set_kitty_keyboard(Some(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES))?;
            return Ok(Flow::Continue);
        }
        if self.in_alt && matches!(ev, Event::MouseClick(_) | Event::MouseWheel(_)) {
            self.handle_mouse(ev)?;
            return Ok(Flow::Continue);
        }
        if self.ui.searching {
            return self.handle_search_event(ev);
        }
        match classify(ev) {
            Action::Quit => {
                self.clear_resume();
                return Ok(Flow::Quit);
            }
            Action::Refresh => return Ok(Flow::Refresh),
            Action::Suspend => self.suspend()?,
            Action::ToggleHelp => {
                self.ui.show_help = !self.ui.show_help;
                self.ui.selected = None;
                self.ui.scroll = None;
                self.repaint_last()?;
            }
            Action::SwitchView => {
                // Selection indices don't carry across views, so start fresh.
                self.ui.view = self.ui.view.toggle();
                self.ui.selected = None;
                self.ui.scroll = None;
                self.report_resume();
                self.repaint_last()?;
            }
            Action::Search => {
                self.ui.searching = true;
                self.ui.selected = None;
                self.ui.scroll = None;
                self.repaint_last()?;
            }
            Action::Cancel => {
                // Esc clears an applied filter; with none to clear, it quits.
                if self.ui.search.is_empty() {
                    self.clear_resume();
                    return Ok(Flow::Quit);
                }
                self.ui.search.clear();
                self.ui.selected = None;
                self.ui.scroll = None;
                self.repaint_last()?;
            }
            Action::Open => self.open_links(false)?,
            Action::OpenSection => self.open_links(true)?,
            Action::Copy => self.copy_links(false)?,
            Action::CopySection => self.copy_links(true)?,
            Action::MarkRead => self.mark_read(false)?,
            Action::MarkAllRead => self.mark_read(true)?,
            Action::Move(m) => {
                let len = self.target_count();
                let next = nav::moved(m, self.ui.selected, len, self.half_page());
                if next != self.ui.selected || self.ui.scroll.is_some() {
                    self.ui.selected = next;
                    self.ui.scroll = None;
                    self.repaint_last()?;
                }
            }
            Action::Scroll(down) => self.scroll_page(down)?,
            Action::Resize(w, h) => {
                let selected = self.selected_url();
                // The event already carries the new size, so resize to it
                // directly rather than re-querying the terminal. Only the alt
                // screen is the whole window: inline (the loading frame) the
                // managed area keeps its own height and just follows the width.
                let h = if self.in_alt {
                    h
                } else {
                    self.program.screen().height()
                };
                self.program.screen_mut().resize((w, h));
                self.restore_selection(selected.as_deref());
                self.repaint_last()?;
            }
            Action::None => {}
        }
        Ok(Flow::Continue)
    }

    fn handle_mouse(&mut self, ev: &Event) -> Result<()> {
        let old_view = self.ui.view;
        let good = self.last_good.as_ref().unwrap_or(&Sections::EMPTY);
        let screen = self.program.screen();
        let ascii = paint::ascii_mode(self.cli.ascii, screen.color_profile());
        let status = self.status();
        let url = self.ui.mouse_event(
            screen,
            good,
            &status,
            Some((self.eta.as_str(), self.refreshing)),
            ascii,
            ev,
        );
        if self.ui.view != old_view {
            self.report_resume();
        }
        if let Some(url) = url
            && let Err(error) = open::url(&url)
        {
            self.last_status = format!("error: open failed: opening {url}: {error}");
        }
        self.repaint_last()
    }

    /// Apply a keystroke while the search prompt is open. Typing filters live
    /// (resetting the cursor), Enter applies the filter and closes the prompt,
    /// Esc clears the filter and closes it.
    fn handle_search_event(&mut self, ev: &Event) -> Result<Flow> {
        match classify_search(ev) {
            SearchAction::Text(text) => {
                self.ui.search.push_str(text);
                self.ui.selected = None;
                self.ui.scroll = None;
            }
            SearchAction::Backspace => {
                self.ui.search.pop();
                self.ui.selected = None;
                self.ui.scroll = None;
            }
            SearchAction::Enter => {
                self.ui.searching = false;
            }
            SearchAction::Esc => {
                self.ui.search.clear();
                self.ui.searching = false;
                self.ui.scroll = None;
            }
            SearchAction::Quit => {
                self.clear_resume();
                return Ok(Flow::Quit);
            }
            SearchAction::Suspend => return self.suspend().map(|()| Flow::Continue),
            SearchAction::Scroll(down) => return self.scroll_page(down).map(|()| Flow::Continue),
            // The prompt only opens while watching, so we own the alt screen
            // and the frame is the whole window.
            SearchAction::Resize(w, h) => {
                self.program.screen_mut().resize((w, h));
            }
            SearchAction::None => return Ok(Flow::Continue),
        }
        self.repaint_last()?;
        Ok(Flow::Continue)
    }

    /// Suspend to the shell (Ctrl-Z) and repaint on resume — the canvas may not
    /// survive the stop, so don't rely on `resume`'s flush. `SIGTSTP` is Unix
    /// job control, so elsewhere Ctrl-Z just repaints.
    fn suspend(&mut self) -> Result<()> {
        #[cfg(unix)]
        {
            self.program.suspend()?;
            self.resume_after_suspend()?;
        }
        self.repaint_last()
    }

    #[cfg(unix)]
    fn resume_after_suspend(&mut self) -> Result<()> {
        self.program.resume()?;
        self.probing.expect_resize(&self.program);
        self.report_resume();
        Ok(())
    }

    /// How many rows the selection cursor can visit in the active view, with the
    /// current filter applied.
    fn target_count(&self) -> usize {
        let Some(good) = &self.last_good else {
            return 0;
        };
        let mut filtered = None;
        let shown = self.ui.shown(good, &mut filtered);
        let visible = Visibility::all(shown);
        nav::targets_visible(self.ui.view, shown, &self.ui.search, visible).len()
    }

    fn selected_url(&self) -> Option<String> {
        self.ui.selected_url(self.last_good.as_ref()?)
    }

    fn restore_selection(&mut self, url: Option<&str>) {
        self.ui
            .restore_selection(self.last_good.as_ref().unwrap_or(&Sections::EMPTY), url);
    }

    /// The half-page movement step: half the terminal window's rows.
    fn half_page(&self) -> usize {
        usize::from(self.program.screen().height() / 2).max(1)
    }

    fn scroll_page(&mut self, down: bool) -> Result<()> {
        if !self.in_alt {
            return Ok(());
        }
        let good = self.last_good.as_ref().unwrap_or(&Sections::EMPTY);
        let mut filtered = None;
        let sections = self.ui.shown(good, &mut filtered);
        let screen = self.program.screen();
        let ascii = paint::ascii_mode(self.cli.ascii, screen.color_profile());
        let (_, body_h, selected, _, _) = paint::watch_body(
            screen,
            FrameContent {
                sections,
                ui: &self.ui,
                changes: &self.unread,
                warnings: &[],
                ascii,
            },
        );
        let status = self.status();
        let bottom_h = paint::bottom_height(
            &self.ui,
            &status,
            Some((self.eta.as_str(), self.refreshing)),
            false,
        ) as u16;
        let available = screen.height().saturating_sub(bottom_h);
        self.ui.scroll_page(down, body_h, available, selected);
        self.repaint_last()
    }

    /// Copy the selected link (`y`) or its whole section as a list (`Y`).
    fn copy_links(&mut self, section: bool) -> Result<()> {
        let Some(good) = &self.last_good else {
            return Ok(());
        };
        let mut filtered = None;
        let shown = self.ui.shown(good, &mut filtered);
        let visible = Visibility::all(shown);
        let Some((text, n)) = self
            .ui
            .copy_text(shown, visible, &self.cli.link_format, section)
        else {
            return Ok(());
        };
        let plural = if n == 1 { "" } else { "s" };
        self.last_status = match clipboard::copy(&text) {
            Ok(()) => format!("copied {n} link{plural}"),
            Err(e) => format!("error: copy failed: {e}"),
        };
        self.repaint_last()
    }

    /// Open the selected row or section. Stop at the first failure and show it
    /// in the dim error line; no targets leaves the screen as is.
    fn open_links(&mut self, section: bool) -> Result<()> {
        let Some(good) = &self.last_good else {
            return Ok(());
        };
        let mut filtered = None;
        let shown = self.ui.shown(good, &mut filtered);
        let visible = Visibility::all(shown);
        if let Err(e) = self.ui.open_links(shown, visible, section, open::url) {
            self.last_status = format!("error: open failed: {e:#}");
            self.ui.selected = None;
            self.repaint_last()?;
        }
        Ok(())
    }

    fn mark_read(&mut self, all: bool) -> Result<()> {
        let good = self.last_good.as_ref().unwrap_or(&Sections::EMPTY);
        let mut filtered = None;
        let shown = self.ui.shown(good, &mut filtered);
        let visible = Visibility::all(shown);
        self.ui.mark_read(shown, visible, &mut self.unread, all);
        self.repaint_last()
    }

    /// Render a successful fetch: diff against the previous snapshot, paint, ring
    /// the bell on a change (once armed), and cache the result. Views the
    /// refresh skipped keep their previous sections and errors.
    fn apply(&mut self, outcome: FetchOutcome, due: Due) -> Result<()> {
        let selected = self.selected_url();
        let (sections, issues) = outcome
            .merge(
                self.last_good.take(),
                std::mem::take(&mut self.fetch_issues),
                due,
            )
            .into_parts();
        let (changes, bell) = track_changes(&mut self.prev, &mut self.armed, &sections, &issues);
        self.unread.extend(changes);

        self.last_status.clear();
        self.fetch_issues = issues;
        self.last_good = Some(sections);
        // Responsive queue membership can change as checks start or finish.
        // Keep the same URL selected instead of reusing its old numeric index.
        self.restore_selection(selected.as_deref());
        self.enter_alt()?;
        self.redraw()?;

        if bell && self.cli.bell && !self.cli.no_bell {
            let _ = self.program.beep();
        }
        if self.fetch_issues.is_empty()
            && !self.cli.no_cache
            && let Some(good) = &self.last_good
        {
            cache::save(self.repo, self.cli.required, good);
        }
        Ok(())
    }

    fn status(&self) -> String {
        let now = chrono::Utc::now();
        let shipment_label = match (
            self.ui.view == View::Mine,
            self.cli.show_shipments(),
            self.cli.show_merged(),
        ) {
            (true, true, true) => Some("My Shipments and merged release metadata"),
            (true, true, false) => Some("My Shipments"),
            (true, false, true) => Some("Merged release metadata"),
            _ => None,
        };
        let shipment_age = shipment_label
            .zip(self.schedule.shipments_age_note(now))
            .map(|(label, age)| format!("{label} {age}"));
        self.fetch_issues
            .iter()
            .map(FetchIssue::line)
            .chain(self.schedule.age_note(self.ui.view, now))
            .chain(shipment_age)
            .chain(
                self.resume_warning
                    .then(|| "warning: program resume unavailable".to_string()),
            )
            .chain((!self.last_status.is_empty()).then(|| self.last_status.clone()))
            .chain(quota_pause_status(
                &self.paused_quotas,
                self.cli.max_quota_usage,
            ))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Render a failed fetch: keep the last good data, add a dim error line, and
    /// do not ring. With no data yet, just the error line and footer show.
    fn show_error(&mut self, e: anyhow::Error) -> Result<()> {
        self.last_status = format!("error: {}", short_error(&e));
        self.enter_alt()?;
        self.ui.selected = None;
        self.redraw()
    }

    /// Repaint the dashboard, including an initial error without cached data.
    /// Leave the inline loading frame alone until the alternate screen is active.
    fn repaint_last(&mut self) -> Result<()> {
        if self.in_alt {
            self.redraw()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod state_machine_tests;
#[cfg(test)]
mod tests;
