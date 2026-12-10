//! prowl — watch a repo's open PRs, merge queue, and recently merged PRs.
//!
//! The crate is split into a small library (this file plus its modules) and a
//! thin binary so the parsing/rendering/change-detection logic can be exercised
//! by offline, fixture-based tests under `tests/`.

#![warn(clippy::pedantic)]
// Pedantic lints that are noise for this small binary crate. Its `pub` items
// exist so the offline fixture tests can reach them, not as a stable public API,
// so most "document/annotate the public surface" lints don't apply.
#![allow(clippy::must_use_candidate)] // internal API; blanket #[must_use] is noise
#![allow(clippy::return_self_not_must_use)] // same, for builder-style methods
#![allow(clippy::missing_errors_doc)] // anyhow Results; the failure modes are self-evident
#![allow(clippy::missing_panics_doc)] // the only panics are non-poisonable mutex locks
#![allow(clippy::struct_excessive_bools)] // clap flag structs are naturally bool-heavy
#![allow(clippy::struct_field_names)] // serde structs mirror GitHub's JSON field names
#![allow(clippy::implicit_hasher)] // internal HashSet params use the one default hasher
#![allow(clippy::needless_pass_by_value)] // by-value serde_json::Value is the ergonomic form
#![allow(clippy::needless_raw_string_hashes)]
// `r#"…"#` is the convention for query blocks
// The few numeric casts are bounded/guarded (surface rows, non-negative display
// seconds); the one size-sensitive calc — the duration parser — uses checked_mul.
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::duration_suboptimal_units)] // tests spell durations in seconds on purpose

pub mod auth;
pub mod cache;
pub mod changes;
pub mod cli;
pub mod clipboard;
mod cmd;
pub mod commits;
mod config;
mod fetch;
pub mod github;
pub mod merged;
pub mod model;
pub mod nav;
pub mod open;
mod paint;
mod paths;
pub mod prs;
pub mod queue;
pub mod render;
mod resume;
pub mod reviews;
mod schedule;
pub mod status;
#[cfg(test)]
mod test_support;
pub mod timefmt;
mod watch;

pub use paint::{paint_watch_frame, render_to_string};

use anyhow::{Context, Result};
use changes::Changes;
use cli::{Cli, View};
use github::{Client, Repo};
use uncurses::terminal::Terminal;

/// A fetched snapshot of every enabled section (`None` = section disabled).
/// Public only so the offline fixture tests and the `demo` example (which
/// renders fake data for the README screenshot) can build one.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Sections {
    pub merged: Option<Vec<merged::MergedRow>>,
    pub queue: Option<Vec<queue::QueueRow>>,
    /// Queue-level estimate: seconds until a newly added entry would merge.
    pub queue_next_eta: Option<i64>,
    pub prs: Option<Vec<prs::PrRow>>,
    pub commits: Option<commits::CommitStats>,
    /// Reviews view: open PRs awaiting / under my review.
    pub reviews: Option<Vec<reviews::ReviewRow>>,
    /// Total open-review PR count when one of the searches hit its 50-row cap.
    #[serde(default)]
    pub reviews_total: Option<usize>,
    /// Reviews view: merged PRs I reviewed.
    pub reviewed_merged: Option<Vec<reviews::ReviewedMergedRow>>,
}

impl Sections {
    /// Every section disabled — only status, footer, and optional help remain
    /// when a fetch fails before any data arrives.
    pub(crate) const EMPTY: Sections = Sections {
        merged: None,
        queue: None,
        queue_next_eta: None,
        prs: None,
        commits: None,
        reviews: None,
        reviews_total: None,
        reviewed_merged: None,
    };
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Visibility {
    pub(crate) prs: bool,
    pub(crate) queue: bool,
    pub(crate) merged: bool,
    pub(crate) shipments: bool,
    pub(crate) reviews: bool,
    pub(crate) reviewed_merged: bool,
}

impl Visibility {
    pub(crate) fn all(sections: &Sections) -> Self {
        Self {
            prs: sections.prs.is_some(),
            queue: sections.queue.is_some(),
            merged: sections.merged.is_some(),
            shipments: sections.commits.is_some(),
            reviews: sections.reviews.is_some(),
            reviewed_merged: sections.reviewed_merged.is_some(),
        }
    }
}

/// The interactive dashboard state threaded through painting and mutated on each
/// keypress. One-shot output uses the inert [`Ui::once`] form. Public only so the
/// `demo` example (which renders fake data for the README screenshot) can build
/// one.
pub struct Ui {
    /// Active view; starts at `--view`, toggled with Tab.
    pub view: View,
    /// Whether the `?` help legend is shown (starts hidden while watching).
    pub show_help: bool,
    /// Navigation cursor into the active view's (filtered) rows — lazy (`None`
    /// until the user moves it), reset when switching views or changing the
    /// search, and restored by URL after a refresh or resize.
    pub selected: Option<usize>,
    /// Explicit body offset after page keys or the wheel; keyboard movement clears it.
    pub scroll: Option<u16>,
    /// The active search query; empty means no filter is applied.
    pub search: String,
    /// Whether the search prompt is open and capturing text.
    pub searching: bool,
    /// `--branch`: show each PR's head branch.
    pub branch: bool,
}

/// First line of an error, truncated, for the one-line error status.
pub(crate) fn short_error(e: &anyhow::Error) -> String {
    let full = format!("{e:#}");
    let first = full.lines().next().unwrap_or_default();
    if first.chars().count() > 120 {
        format!("{}\u{2026}", first.chars().take(119).collect::<String>())
    } else {
        first.to_string()
    }
}

pub fn run() -> Result<()> {
    let cli = Cli::load()?;
    // Detect interactivity through uncurses' `Terminal` (is the output half a
    // TTY?) and reuse the very same handle to build the watch `Screen` or to
    // encode the one-shot frame. Auth can drive the interactive device flow
    // whenever there's a terminal.
    let terminal = Terminal::stdio();
    let interactive = terminal.is_terminal().1;

    // Authenticate first (this may run the interactive device flow and print
    // prompts, so it must happen before we enter the alternate screen).
    let token = auth::token(cli.login, interactive)?;
    let client = Client::new(token);

    if cli.login {
        let who = client.me().context("verifying the token")?;
        eprintln!("prowl: authenticated as {who}.");
        return Ok(());
    }

    let repo = match &cli.repo {
        Some(slug) => Repo::parse(slug)?,
        None => github::detect_repo()?,
    };

    // Non-interactive (piped, redirected, not a TTY): a blocking fetch, encode
    // the frame to stdout, and exit. No screen, no loading UI.
    if !interactive {
        let me = client.me()?;
        // Only the selected view's sections are fetched (you can't Tab in
        // one-shot output).
        let outcome = fetch::fetch(
            fetch::FetchSource {
                cli: &cli,
                client: &client,
                repo: &repo,
                me: &me,
            },
            &mut None,
            cli.view == View::Mine,
            cli.view == View::Reviews,
        );
        let status = outcome.status();
        let warnings = outcome.warnings();
        if !cli.no_cache && outcome.is_clean() {
            cache::save(&repo, cli.required, outcome.sections());
        }
        paint::render_once(
            &terminal,
            outcome.sections(),
            &cli,
            &Changes::default(),
            &warnings,
            paint::FrameChrome {
                status: &status,
                footer: None,
            },
        )?;
        return if outcome.has_errors() {
            Err(anyhow::anyhow!("{status}"))
        } else {
            Ok(())
        };
    }

    watch::install_termination_handler()?;
    let outcome = if cli.once {
        // An inline screen swallows input while the fetch runs, then leaves the
        // dashboard in the terminal.
        Ok(watch::run_once_interactive(terminal, &cli, &client, &repo))
    } else {
        watch::run_watch(terminal, &cli, &client, &repo)
    };
    match watch::resolve_interactive_exit(outcome, watch::termination_requested())? {
        watch::ExitOutcome::Terminated => std::process::exit(130),
        watch::ExitOutcome::Result(result) => result,
    }
}
