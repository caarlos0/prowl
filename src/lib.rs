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
pub mod github;
pub mod merged;
pub mod model;
pub mod nav;
pub mod open;
mod paths;
pub mod prs;
pub mod queue;
pub mod render;
mod resume;
#[cfg(all(test, unix))]
mod resume_tests;
pub mod reviews;
pub mod status;
pub mod timefmt;

use anyhow::{Context, Result};
use changes::{Changes, Tracker};
#[cfg(test)]
use clap::Parser;
use cli::{Cli, View};
use github::{Client, Repo};
use std::borrow::Cow;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use uncurses::ansi::kitty::KittyKeyboardFlags;
use uncurses::ansi::mode::Mode;
use uncurses::buffer::{Bounded, SurfaceMut, TextBuffer};
use uncurses::color::{Color, Profile};
use uncurses::event::{Event, MouseButton};
#[cfg(test)]
use uncurses::event::{KeyCode, KeyModifiers};
use uncurses::layout::Position;
use uncurses::program::{Capabilities, MouseTracking, Probe, Program};
use uncurses::screen::Screen;
use uncurses::style::Style;
use uncurses::terminal::{Stdin, Stdout, Terminal};
use uncurses::text::{Encode, TextSurface};

const INPUT_POLL_INTERVAL: Duration = Duration::from_millis(60);
/// How long teardown waits for unread probe replies, so they do not reach the
/// shell as typed input.
const PROBE_DRAIN: Duration = Duration::from_millis(300);
static TERMINATION_REQUESTED: AtomicBool = AtomicBool::new(false);

fn termination_requested() -> bool {
    TERMINATION_REQUESTED.load(Ordering::Acquire)
}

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
    const EMPTY: Sections = Sections {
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

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum FetchScope {
    Mine,
    Queue,
    Merged,
    Upcoming,
    Shipments,
    ReleaseMetadata,
    Reviews,
    ReviewedMerged,
}

impl FetchScope {
    fn label(self) -> &'static str {
        match self {
            Self::Mine => "My PRs",
            Self::Queue => "Merge Queue",
            Self::Merged => "My Merged PRs",
            Self::Upcoming => "My Shipments upcoming",
            Self::Shipments => "My Shipments",
            Self::ReleaseMetadata => "Merged release metadata",
            Self::Reviews => "Reviews",
            Self::ReviewedMerged => "Reviewed & merged",
        }
    }

    fn view(self) -> View {
        match self {
            Self::Mine
            | Self::Queue
            | Self::Merged
            | Self::Upcoming
            | Self::Shipments
            | Self::ReleaseMetadata => View::Mine,
            Self::Reviews | Self::ReviewedMerged => View::Reviews,
        }
    }

    fn is_shipment_scan(self) -> bool {
        matches!(
            self,
            Self::Upcoming | Self::Shipments | Self::ReleaseMetadata
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ShipmentFailure {
    Scan,
    ReleaseCount { tag: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FetchErrorTarget {
    Mine,
    Queue,
    Merged,
    Upcoming { compare_url: Option<String> },
    Shipments(ShipmentFailure),
    ReleaseMetadata,
    Reviews,
    ReviewedMerged,
}

impl FetchErrorTarget {
    fn scope(&self) -> FetchScope {
        match self {
            Self::Mine => FetchScope::Mine,
            Self::Queue => FetchScope::Queue,
            Self::Merged => FetchScope::Merged,
            Self::Upcoming { .. } => FetchScope::Upcoming,
            Self::Shipments(_) => FetchScope::Shipments,
            Self::ReleaseMetadata => FetchScope::ReleaseMetadata,
            Self::Reviews => FetchScope::Reviews,
            Self::ReviewedMerged => FetchScope::ReviewedMerged,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FetchIssueKind {
    Warning(FetchScope),
    Error {
        stale: bool,
        target: FetchErrorTarget,
    },
}

#[derive(Debug)]
struct FetchIssue {
    kind: FetchIssueKind,
    message: String,
}

impl FetchIssue {
    fn new(target: FetchErrorTarget, error: &anyhow::Error) -> Self {
        Self {
            kind: FetchIssueKind::Error {
                stale: false,
                target,
            },
            message: short_error(error).replace(['\n', '\r'], " "),
        }
    }

    fn partial(scope: FetchScope, errors: &[github::GqlError]) -> Self {
        let mut messages = Vec::new();
        for error in errors {
            let message = error.message.replace(['\n', '\r'], " ");
            if !messages.contains(&message) {
                messages.push(message);
            }
        }
        Self {
            kind: FetchIssueKind::Warning(scope),
            message: messages.join("; "),
        }
    }

    fn scope(&self) -> FetchScope {
        match &self.kind {
            FetchIssueKind::Warning(scope) => *scope,
            FetchIssueKind::Error { target, .. } => target.scope(),
        }
    }

    fn warning_scope(&self) -> Option<FetchScope> {
        match self.kind {
            FetchIssueKind::Warning(scope) => Some(scope),
            FetchIssueKind::Error { .. } => None,
        }
    }

    fn is_error(&self) -> bool {
        matches!(self.kind, FetchIssueKind::Error { .. })
    }

    #[cfg(test)]
    fn is_warning(&self) -> bool {
        matches!(self.kind, FetchIssueKind::Warning(_))
    }

    #[cfg(test)]
    fn is_stale(&self) -> bool {
        matches!(self.kind, FetchIssueKind::Error { stale: true, .. })
    }

    fn line(&self) -> String {
        match &self.kind {
            FetchIssueKind::Warning(scope) => {
                format!("warning: {} partial data: {}", scope.label(), self.message)
            }
            FetchIssueKind::Error { stale, target } => format!(
                "error: {} {}: {}",
                target.scope().label(),
                if *stale { "stale" } else { "unavailable" },
                self.message
            ),
        }
    }
}

struct FetchOutcome {
    sections: Sections,
    issues: Vec<FetchIssue>,
    shipment_scan: bool,
}

#[derive(Default)]
struct FetchedReviewSections {
    reviews: Option<Vec<reviews::ReviewRow>>,
    reviews_total: Option<usize>,
    reviewed_merged: Option<Vec<reviews::ReviewedMergedRow>>,
}

#[derive(Clone, Copy)]
struct PrSectionsToFetch<'a> {
    mine: bool,
    queue: bool,
    merged: Option<model::MergedSearch<'a>>,
    reviews: bool,
}

impl<'a> PrSectionsToFetch<'a> {
    fn for_due(
        cli: &Cli,
        due: Due,
        merged_query: Option<&'a str>,
        default_branch: Option<&'a str>,
    ) -> Self {
        Self {
            mine: due.mine && cli.show_mine(),
            queue: due.mine && cli.show_queue(),
            merged: merged_query
                .zip(default_branch)
                .map(|(query, expected_base)| {
                    model::MergedSearch::new(query, expected_base, cli.merged_limit)
                }),
            reviews: due.reviews,
        }
    }
}

#[derive(Default)]
struct FetchedMineSections {
    prs: Option<Vec<prs::PrRow>>,
    queue: Option<Vec<queue::QueueRow>>,
    queue_next_eta: Option<i64>,
    merged_nodes: Option<Vec<model::MergedNode>>,
}

impl FetchOutcome {
    fn status(&self) -> String {
        self.issues
            .iter()
            .map(FetchIssue::line)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn warnings(&self) -> Vec<FetchScope> {
        self.issues
            .iter()
            .filter_map(FetchIssue::warning_scope)
            .collect()
    }

    fn has_errors(&self) -> bool {
        self.issues.iter().any(FetchIssue::is_error)
    }

    fn has_fresh_mine_data(&self) -> bool {
        self.sections.merged.is_some()
            || self.sections.queue.is_some()
            || self.sections.prs.is_some()
            || self
                .sections
                .commits
                .as_ref()
                .is_some_and(commits::CommitStats::is_available)
    }

    fn reconcile(mut self, previous: Option<Sections>) -> Self {
        let mut previous = previous.unwrap_or(Sections::EMPTY);
        for issue in &mut self.issues {
            let FetchIssueKind::Error { stale, target } = &mut issue.kind else {
                continue;
            };
            match target {
                FetchErrorTarget::Mine => {
                    retain(&mut self.sections.prs, &mut previous.prs, stale);
                }
                FetchErrorTarget::Queue => {
                    retain(&mut self.sections.queue, &mut previous.queue, stale);
                    if *stale {
                        self.sections.queue_next_eta = previous.queue_next_eta.take();
                    }
                }
                FetchErrorTarget::Merged => {
                    retain(&mut self.sections.merged, &mut previous.merged, stale);
                }
                FetchErrorTarget::Shipments(failure) => {
                    if let Some(commits::CommitStats::Available { releases, .. }) =
                        self.sections.commits.as_mut()
                    {
                        *stale = match failure {
                            ShipmentFailure::ReleaseCount { tag } => {
                                retain_release_count(releases, previous.commits.as_ref(), tag)
                            }
                            ShipmentFailure::Scan => false,
                        };
                    } else if previous
                        .commits
                        .as_ref()
                        .is_some_and(commits::CommitStats::is_available)
                    {
                        self.sections.commits = previous.commits.take();
                        *stale = matches!(
                            &self.sections.commits,
                            Some(commits::CommitStats::Available { upcoming, releases })
                                if upcoming.is_some()
                                    || releases.iter().any(|release| release.count.is_some())
                        );
                    }
                }
                FetchErrorTarget::Upcoming { compare_url } => {
                    reconcile_upcoming(
                        &mut self.sections.commits,
                        &mut previous.commits,
                        compare_url.as_deref(),
                        stale,
                    );
                }
                FetchErrorTarget::ReleaseMetadata => {
                    let releases: std::collections::HashMap<_, _> = previous
                        .merged
                        .iter()
                        .flatten()
                        .filter_map(|row| {
                            row.release.shipped().map(|release| (row.number, release))
                        })
                        .collect();
                    *stale |= !releases.is_empty();
                    if let Some(rows) = &mut self.sections.merged {
                        for row in rows {
                            if !matches!(row.release, merged::ReleaseStatus::Shipped(_)) {
                                row.release = releases
                                    .get(&row.number)
                                    .map_or(merged::ReleaseStatus::Unknown, |release| {
                                        merged::ReleaseStatus::Shipped((*release).clone())
                                    });
                            }
                        }
                    }
                }
                FetchErrorTarget::Reviews => {
                    retain(&mut self.sections.reviews, &mut previous.reviews, stale);
                    if *stale {
                        self.sections.reviews_total = previous.reviews_total.take();
                    }
                }
                FetchErrorTarget::ReviewedMerged => {
                    retain(
                        &mut self.sections.reviewed_merged,
                        &mut previous.reviewed_merged,
                        stale,
                    );
                }
            }
        }
        self
    }

    /// Combine a watch refresh with the previous data. The sections and issues
    /// of views this refresh skipped carry over unchanged; fetched sections are
    /// reconciled as usual.
    fn merge(
        mut self,
        previous: Option<Sections>,
        previous_issues: Vec<FetchIssue>,
        due: Due,
    ) -> Self {
        let mut previous = previous.unwrap_or(Sections::EMPTY);
        if !due.shipments {
            self.sections.commits = previous.commits.take();
            let releases: std::collections::HashMap<_, _> = previous
                .merged
                .iter()
                .flatten()
                .filter_map(|row| row.release.shipped().map(|release| (row.number, release)))
                .collect();
            if let Some(rows) = &mut self.sections.merged {
                for row in rows {
                    if let Some(release) = releases.get(&row.number) {
                        row.release = merged::ReleaseStatus::Shipped((*release).clone());
                    }
                }
            }
        }
        if !due.mine {
            self.sections.merged = previous.merged.take();
            self.sections.queue = previous.queue.take();
            self.sections.queue_next_eta = previous.queue_next_eta.take();
            self.sections.prs = previous.prs.take();
        }
        if !due.reviews {
            self.sections.reviews = previous.reviews.take();
            self.sections.reviews_total = previous.reviews_total.take();
            self.sections.reviewed_merged = previous.reviewed_merged.take();
        }
        let mut merged = self.reconcile(Some(previous));
        merged
            .issues
            .extend(previous_issues.into_iter().filter(|issue| {
                let scope = issue.scope();
                !due.includes(scope.view()) || (!due.shipments && scope.is_shipment_scan())
            }));
        // Keep the fetch order (Mine before Reviews) on every refresh.
        merged
            .issues
            .sort_by_key(|issue| issue.scope().view() == View::Reviews);
        merged
    }
}

/// When a view was last fetched: the refresh round and the wall-clock time.
#[derive(Clone, Copy)]
struct Fetched {
    refresh: u64,
    at: chrono::DateTime<chrono::Utc>,
}

/// The views one watch refresh fetches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Due {
    mine: bool,
    reviews: bool,
    shipments: bool,
}

impl Due {
    fn includes(self, view: View) -> bool {
        match view {
            View::Mine => self.mine,
            View::Reviews => self.reviews,
        }
    }
}

/// The watch refresh cadence. The active view is fetched on every refresh, the
/// inactive view on every [`Self::INACTIVE_EVERY`]th, and `Ctrl-R` fetches both.
/// A view that was never fetched is always due.
#[derive(Default)]
struct Schedule {
    refresh: u64,
    mine_refreshes: u64,
    shipments_at_mine_refresh: Option<u64>,
    mine: Option<Fetched>,
    mine_data: Option<Fetched>,
    reviews: Option<Fetched>,
    shipments: Option<Fetched>,
}

fn updated_note(at: chrono::DateTime<chrono::Utc>, now: chrono::DateTime<chrono::Utc>) -> String {
    let age = timefmt::relative_age(now, at);
    if age == "now" {
        "updated just now".to_string()
    } else {
        format!("updated {age} ago")
    }
}

impl Schedule {
    const INACTIVE_EVERY: u64 = 2;
    const SHIPMENTS_EVERY: u64 = 2;

    fn admit(&mut self, active: View, manual: bool, paused: bool, shipments: bool) -> Option<Due> {
        (self.refresh == 0 || manual || !paused).then(|| self.next(active, manual, shipments))
    }

    fn last(&self, view: View) -> Option<Fetched> {
        match view {
            View::Mine => self.mine,
            View::Reviews => self.reviews,
        }
    }

    /// Start the next refresh and select the views it fetches.
    fn next(&mut self, active: View, manual: bool, shipments_enabled: bool) -> Due {
        self.refresh += 1;
        let due = |view| {
            view == active
                || manual
                || self
                    .last(view)
                    .is_none_or(|last| self.refresh - last.refresh >= Self::INACTIVE_EVERY)
        };
        let mine = due(View::Mine);
        let next_mine_refresh = self.mine_refreshes + u64::from(mine);
        Due {
            mine,
            reviews: due(View::Reviews),
            shipments: shipments_enabled
                && mine
                && (manual
                    || self
                        .shipments_at_mine_refresh
                        .is_none_or(|last| next_mine_refresh - last >= Self::SHIPMENTS_EVERY)),
        }
    }

    /// Record a completed refresh of the `due` views. A view with a failed
    /// section keeps its previous time, so the next refresh retries it. A
    /// partial-data warning still delivered data, so it counts as fetched. The
    /// shipment scan is REST and tracked separately, so its failure does not
    /// age the Mine view.
    fn record(
        &mut self,
        due: Due,
        issues: &[FetchIssue],
        at: chrono::DateTime<chrono::Utc>,
        shipment_scan: bool,
        mine_data_updated: bool,
    ) {
        let fetched = Some(Fetched {
            refresh: self.refresh,
            at,
        });
        let succeeded = |view| {
            due.includes(view)
                && !issues.iter().any(|i| {
                    let scope = i.scope();
                    i.is_error() && scope.view() == view && !scope.is_shipment_scan()
                })
        };
        if due.mine && mine_data_updated {
            self.mine_data = fetched;
        }
        if due.mine {
            self.mine_refreshes += 1;
        }
        if succeeded(View::Mine) {
            self.mine = fetched;
        }
        if succeeded(View::Reviews) {
            self.reviews = fetched;
        }
        if due.shipments
            && shipment_scan
            && !issues
                .iter()
                .any(|i| i.is_error() && i.scope().is_shipment_scan())
        {
            self.shipments = fetched;
            self.shipments_at_mine_refresh = Some(self.mine_refreshes);
        }
    }

    /// The age of `view`'s data, when it is older than the other view's.
    fn age_note(&self, view: View, now: chrono::DateTime<chrono::Utc>) -> Option<String> {
        let shown = self.last(view)?;
        let other = self.last(view.toggle())?;
        if shown.refresh >= other.refresh {
            return None;
        }
        Some(updated_note(shown.at, now))
    }

    fn shipments_age_note(&self, now: chrono::DateTime<chrono::Utc>) -> Option<String> {
        let shipments = self.shipments?;
        let mine = self.mine_data?;
        if shipments.refresh >= mine.refresh {
            return None;
        }
        Some(updated_note(shipments.at, now))
    }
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

fn reconcile_upcoming(
    current: &mut Option<commits::CommitStats>,
    previous: &mut Option<commits::CommitStats>,
    compare_url: Option<&str>,
    stale: &mut bool,
) {
    if let Some(commits::CommitStats::Available { upcoming, .. }) = current.as_mut() {
        *upcoming = None;
        let kept = previous.as_ref().and_then(|previous| match previous {
            commits::CommitStats::Available {
                upcoming: Some(bucket),
                ..
            } if compare_url == Some(bucket.url.as_str()) => Some(bucket),
            _ => None,
        });
        if let Some(bucket) = kept {
            *upcoming = Some(bucket.clone());
            *stale = true;
        }
    } else if current.is_none()
        && let Some(commits::CommitStats::Available { releases, .. }) = previous.take()
    {
        *current = Some(commits::CommitStats::Available {
            upcoming: None,
            releases,
        });
    }
}

/// Fills the uncounted release `tag` from the previous stats. Counts are reused
/// only when both scans show the same releases in the same order, so a changed
/// `--include-pre-releases` or a new release never reuses a stale range.
fn retain_release_count(
    fresh_releases: &mut [commits::Release],
    previous: Option<&commits::CommitStats>,
    tag: &str,
) -> bool {
    let Some(commits::CommitStats::Available {
        releases: previous_releases,
        ..
    }) = previous
    else {
        return false;
    };
    let same_tags = fresh_releases.len() == previous_releases.len()
        && fresh_releases
            .iter()
            .zip(previous_releases)
            .all(|(fresh, previous)| fresh.tag == previous.tag);
    if !same_tags {
        return false;
    }
    let Some((release, old)) = fresh_releases
        .iter_mut()
        .zip(previous_releases)
        .find(|(release, _)| release.tag == tag && release.count.is_none())
    else {
        return false;
    };
    if old.url != release.url || old.count.is_none() {
        return false;
    }
    release.count = old.count;
    true
}

fn retain<T>(fresh: &mut Option<T>, previous: &mut Option<T>, stale: &mut bool) {
    if let Some(data) = previous.take() {
        *fresh = Some(data);
        *stale = true;
    }
}

fn graphql_section<T, U>(
    target: FetchErrorTarget,
    result: Result<model::GraphqlData<T>>,
    map: impl FnOnce(T) -> U,
    issues: &mut Vec<FetchIssue>,
) -> Option<U> {
    match result {
        Ok(response) => {
            if !response.errors.is_empty() {
                issues.push(FetchIssue::partial(target.scope(), &response.errors));
            }
            Some(map(response.data))
        }
        Err(error) => {
            issues.push(FetchIssue::new(target, &error));
            None
        }
    }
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

fn bottom_height(ui: &Ui, status: &str, footer: Option<(&str, bool)>, show_help: bool) -> usize {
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

fn fetch_merged_release_map(
    cli: &Cli,
    client: &Client,
    repo: &Repo,
    me: &str,
    nodes: &[model::MergedNode],
    issues: &mut Vec<FetchIssue>,
) -> commits::ReleaseMap {
    let prs: Vec<_> = nodes
        .iter()
        .take(cli.merged_limit)
        .map(|node| node.number)
        .collect();
    match commits::fetch_release_map(client, repo, me, cli.include_pre_releases, &prs) {
        Ok((map, errors)) => {
            release_errors(errors, issues, false, false);
            map
        }
        Err(error) => {
            issues.push(FetchIssue::new(FetchErrorTarget::ReleaseMetadata, &error));
            commits::ReleaseMap::incomplete()
        }
    }
}

/// Fetch the sections for the requested views. `want_mine` covers the Mine view
/// (open PRs, queue, merged, shipments, honoring `--only`); `want_reviews`
/// covers the Reviews view (PRs to review, reviewed-and-merged). The watch asks
/// for the views its [`Schedule`] says are due; `--once` fetches just one.
fn fetch(
    cli: &Cli,
    client: &Client,
    repo: &Repo,
    me: &str,
    default_branch: &mut Option<String>,
    want_mine: bool,
    want_reviews: bool,
) -> FetchOutcome {
    fetch_scheduled(
        cli,
        client,
        repo,
        me,
        default_branch,
        Due {
            mine: want_mine,
            reviews: want_reviews,
            shipments: true,
        },
    )
}

fn fetch_scheduled(
    cli: &Cli,
    client: &Client,
    repo: &Repo,
    me: &str,
    default_branch: &mut Option<String>,
    due: Due,
) -> FetchOutcome {
    fetch_scheduled_with_context_memo(cli, client, repo, me, default_branch, &mut None, due, None)
}

/// `unapplied_releases` holds the release map of a shipment scan whose merged
/// search failed, so the next merged rows use it instead of waiting a scan.
#[allow(clippy::too_many_arguments)]
fn fetch_scheduled_with_context_memo(
    cli: &Cli,
    client: &Client,
    repo: &Repo,
    me: &str,
    default_branch: &mut Option<String>,
    unapplied_releases: &mut Option<commits::ReleaseMap>,
    due: Due,
    required_context_memo: Option<&mut model::RequiredContextMemo>,
) -> FetchOutcome {
    let mut issues = Vec::new();
    let shipments = due.mine && due.shipments && cli.show_shipments();
    let merged_due = due.mine && cli.show_merged();
    let mut shipment_scan = shipments;
    let branch_error = if shipments || merged_due {
        resolve_default_branch(client, repo, default_branch, merged_due)
    } else {
        None
    };
    let default_branch = default_branch.as_deref();

    let (commit_stats, mut release_map) =
        fetch_release_data(cli, client, repo, me, default_branch, due, &mut issues);
    if let (Some(branch), Some(stats)) = (default_branch, &commit_stats) {
        set_upcoming_url(&mut issues, repo, stats, branch);
    }
    if let Some(error) = &branch_error {
        if commit_stats
            .as_ref()
            .is_some_and(commits::CommitStats::is_available)
        {
            issues.push(FetchIssue::new(
                FetchErrorTarget::Upcoming { compare_url: None },
                error,
            ));
        }
        if merged_due {
            issues.push(FetchIssue::new(FetchErrorTarget::Merged, error));
        }
    }

    let merged_query = default_branch.filter(|_| merged_due).map(|branch| {
        model::merged_search(repo, me, &timefmt::since_date(&cli.merged_window), branch)
    });
    let requested = PrSectionsToFetch::for_due(cli, due, merged_query.as_deref(), default_branch);
    let (fetched_reviews, mine_sections) = fetch_pr_sections(
        cli,
        client,
        repo,
        me,
        requested,
        &mut issues,
        required_context_memo,
    );
    let merged_nodes = mine_sections.merged_nodes;
    if due.mine
        && due.shipments
        && !cli.show_shipments()
        && let Some(nodes) = merged_nodes.as_deref()
    {
        shipment_scan = true;
        release_map = fetch_merged_release_map(cli, client, repo, me, nodes, &mut issues);
    }
    let merged = apply_merged_releases(
        merged_nodes,
        release_map,
        unapplied_releases,
        shipment_scan,
        cli.show_merged(),
        cli.merged_limit,
        &mut issues,
    );
    FetchOutcome {
        sections: Sections {
            merged,
            queue: mine_sections.queue,
            queue_next_eta: mine_sections.queue_next_eta,
            prs: mine_sections.prs,
            commits: commit_stats,
            reviews: fetched_reviews.reviews,
            reviews_total: fetched_reviews.reviews_total,
            reviewed_merged: fetched_reviews.reviewed_merged,
        },
        issues,
        shipment_scan,
    }
}

fn apply_merged_releases(
    merged_nodes: Option<Vec<model::MergedNode>>,
    mut release_map: commits::ReleaseMap,
    unapplied_releases: &mut Option<commits::ReleaseMap>,
    shipment_scan: bool,
    show_merged: bool,
    merged_limit: usize,
    issues: &mut [FetchIssue],
) -> Option<Vec<merged::MergedRow>> {
    let saved = unapplied_releases.take();
    if let Some(nodes) = merged_nodes {
        if !shipment_scan {
            if let Some(map) = saved {
                release_map = map;
            }
        } else if !release_map.is_complete()
            && let Some(mut map) = saved
        {
            let used = nodes.iter().any(|node| map.get(&node.number).is_some());
            map.extend(release_map);
            release_map = map;
            if used {
                for issue in issues {
                    if let FetchIssueKind::Error {
                        stale,
                        target: FetchErrorTarget::ReleaseMetadata,
                    } = &mut issue.kind
                    {
                        *stale = true;
                    }
                }
            }
        }
        Some(merged::build_rows(nodes, merged_limit, &release_map))
    } else {
        if shipment_scan && show_merged {
            if !release_map.is_complete()
                && let Some(mut map) = saved
            {
                map.extend(release_map);
                release_map = map;
            }
            *unapplied_releases = Some(release_map);
        } else {
            *unapplied_releases = saved;
        }
        None
    }
}

fn fetch_pr_sections(
    cli: &Cli,
    client: &Client,
    repo: &Repo,
    me: &str,
    requested: PrSectionsToFetch<'_>,
    issues: &mut Vec<FetchIssue>,
    memo: Option<&mut model::RequiredContextMemo>,
) -> (FetchedReviewSections, FetchedMineSections) {
    if requested.reviews && (requested.mine || requested.queue || requested.merged.is_some()) {
        fetch_mine_reviews_sections(cli, client, repo, me, requested, issues, memo)
    } else {
        let reviews = fetch_review_sections(cli, client, repo, me, requested.reviews, issues);
        let mine = fetch_mine_sections(cli, client, repo, me, requested, issues, memo);
        (reviews, mine)
    }
}

fn fetch_mine_sections(
    cli: &Cli,
    client: &Client,
    repo: &Repo,
    me: &str,
    sections: PrSectionsToFetch<'_>,
    issues: &mut Vec<FetchIssue>,
    mut required_context_memo: Option<&mut model::RequiredContextMemo>,
) -> FetchedMineSections {
    let mut context_cache = model::RequiredContextCache::default();
    if (sections.mine && sections.queue)
        || (sections.merged.is_some() && (sections.mine || sections.queue))
    {
        return fetch_combined_mine_sections(
            cli,
            client,
            repo,
            me,
            sections,
            &mut context_cache,
            issues,
            required_context_memo,
        );
    }

    let fetched = model::MineSectionResults {
        queue: sections.queue.then(|| {
            model::fetch_queue_with_context_memo(
                client,
                repo,
                cli.required,
                &mut context_cache,
                required_context_memo.as_deref_mut(),
            )
        }),
        mine: sections.mine.then(|| {
            model::fetch_my_prs_with_context_memo(
                client,
                repo,
                me,
                cli.sort_open,
                cli.no_draft,
                cli.required,
                &mut context_cache,
                required_context_memo,
            )
        }),
        merged: sections
            .merged
            .map(|search| model::fetch_merged_with_errors(client, search)),
    };
    map_mine_section_results(cli, me, fetched, issues)
}

#[allow(clippy::too_many_arguments)]
fn fetch_combined_mine_sections(
    cli: &Cli,
    client: &Client,
    repo: &Repo,
    me: &str,
    sections: PrSectionsToFetch<'_>,
    context_cache: &mut model::RequiredContextCache,
    issues: &mut Vec<FetchIssue>,
    memo: Option<&mut model::RequiredContextMemo>,
) -> FetchedMineSections {
    match model::fetch_mine_sections_with_context_memo(
        client,
        repo,
        me,
        context_cache,
        model::MineSectionRequest {
            sort: cli.sort_open,
            no_draft: cli.no_draft,
            required_only: cli.required,
            include_mine: sections.mine,
            include_queue: sections.queue,
            merged: sections.merged,
        },
        memo,
    ) {
        Ok(fetched) => map_mine_section_results(cli, me, fetched, issues),
        Err(error) => failed_mine_sections(sections, &error, issues),
    }
}

fn map_mine_section_results(
    cli: &Cli,
    me: &str,
    fetched: model::MineSectionResults,
    issues: &mut Vec<FetchIssue>,
) -> FetchedMineSections {
    let queue = fetched.queue.and_then(|result| {
        graphql_section(
            FetchErrorTarget::Queue,
            result,
            |(nodes, eta)| (queue::build_rows(nodes, me), eta),
            issues,
        )
    });
    let prs = fetched.mine.and_then(|result| {
        graphql_section(
            FetchErrorTarget::Mine,
            result,
            |nodes| {
                let rows = prs::build_rows(nodes, cli.sort_open);
                if cli.no_draft {
                    prs::without_drafts(rows)
                } else {
                    rows
                }
            },
            issues,
        )
    });
    let merged_nodes = fetched.merged.and_then(|result| {
        graphql_section(FetchErrorTarget::Merged, result, |nodes| nodes, issues)
    });
    let (queue, eta) = queue.map_or((None, None), |(rows, eta)| (Some(rows), eta));
    FetchedMineSections {
        prs,
        queue,
        queue_next_eta: eta,
        merged_nodes,
    }
}

fn failed_mine_sections(
    sections: PrSectionsToFetch<'_>,
    error: &anyhow::Error,
    issues: &mut Vec<FetchIssue>,
) -> FetchedMineSections {
    if sections.queue {
        issues.push(FetchIssue::new(FetchErrorTarget::Queue, error));
    }
    if sections.mine {
        issues.push(FetchIssue::new(FetchErrorTarget::Mine, error));
    }
    if sections.merged.is_some() {
        issues.push(FetchIssue::new(FetchErrorTarget::Merged, error));
    }
    FetchedMineSections::default()
}

fn resolve_default_branch(
    client: &Client,
    repo: &Repo,
    branch: &mut Option<String>,
    for_merged: bool,
) -> Option<anyhow::Error> {
    if branch.is_some() {
        return None;
    }
    let resolved = if for_merged {
        client.default_branch_with_fallback(repo)
    } else {
        client.default_branch(repo)
    };
    match resolved {
        Ok(resolved) => {
            *branch = Some(resolved);
            None
        }
        Err(error) => Some(error.context("resolving the default branch")),
    }
}

fn fetch_release_data(
    cli: &Cli,
    client: &Client,
    repo: &Repo,
    me: &str,
    default_branch: Option<&str>,
    due: Due,
    issues: &mut Vec<FetchIssue>,
) -> (Option<commits::CommitStats>, commits::ReleaseMap) {
    // Shipment counts also supply merged-row release annotations.
    if due.mine && due.shipments && cli.show_shipments() {
        match commits::fetch(client, repo, me, default_branch, cli.include_pre_releases) {
            Ok((stats, release_map, errors)) => {
                release_errors(errors, issues, true, cli.show_merged());
                (Some(stats), release_map)
            }
            Err(error) => {
                issues.push(FetchIssue::new(
                    FetchErrorTarget::Shipments(ShipmentFailure::Scan),
                    &error,
                ));
                if cli.show_merged() {
                    issues.push(FetchIssue::new(FetchErrorTarget::ReleaseMetadata, &error));
                }
                (
                    Some(commits::CommitStats::unavailable()),
                    commits::ReleaseMap::incomplete(),
                )
            }
        }
    } else if due.mine && !due.shipments {
        (None, commits::ReleaseMap::incomplete())
    } else {
        (None, commits::ReleaseMap::new())
    }
}

fn set_upcoming_url(
    issues: &mut [FetchIssue],
    repo: &Repo,
    stats: &commits::CommitStats,
    branch: &str,
) {
    let latest = match stats {
        commits::CommitStats::Available { releases, .. } => {
            releases.first().map(|release| release.tag.as_str())
        }
        commits::CommitStats::Unavailable => None,
    };
    let url = commits::upcoming_url(repo, latest, branch);
    for issue in issues {
        if let FetchIssueKind::Error {
            target: FetchErrorTarget::Upcoming { compare_url },
            ..
        } = &mut issue.kind
        {
            *compare_url = Some(url.clone());
        }
    }
}

fn release_errors(
    errors: Vec<commits::FetchError>,
    issues: &mut Vec<FetchIssue>,
    shipments: bool,
    report_metadata: bool,
) {
    let mut metadata_issue = None;
    for error in errors {
        match error {
            commits::FetchError::Upcoming(error) => {
                issues.push(FetchIssue::new(
                    FetchErrorTarget::Upcoming { compare_url: None },
                    &error,
                ));
            }
            commits::FetchError::Release { tag, error } => {
                let mut issue = if shipments {
                    FetchIssue::new(
                        FetchErrorTarget::Shipments(ShipmentFailure::ReleaseCount {
                            tag: tag.clone(),
                        }),
                        &error,
                    )
                } else {
                    let mut issue = FetchIssue::new(FetchErrorTarget::ReleaseMetadata, &error);
                    issue.kind = FetchIssueKind::Error {
                        stale: true,
                        target: FetchErrorTarget::ReleaseMetadata,
                    };
                    issue
                };
                issue.message = format!("{tag}: {}", issue.message);
                if report_metadata {
                    metadata_issue.get_or_insert_with(|| {
                        let mut issue = FetchIssue::new(FetchErrorTarget::ReleaseMetadata, &error);
                        issue.message = format!("{tag}: {}", issue.message);
                        issue.kind = FetchIssueKind::Error {
                            stale: true,
                            target: FetchErrorTarget::ReleaseMetadata,
                        };
                        issue
                    });
                }
                issues.push(issue);
            }
        }
    }
    if let Some(issue) = metadata_issue {
        issues.push(issue);
    }
}

fn fetch_review_sections(
    cli: &Cli,
    client: &Client,
    repo: &Repo,
    me: &str,
    want_reviews: bool,
    issues: &mut Vec<FetchIssue>,
) -> FetchedReviewSections {
    if !want_reviews {
        return FetchedReviewSections::default();
    }

    let since = timefmt::since_date(&cli.merged_window);
    match model::fetch_reviews_and_merged(
        client,
        repo,
        me,
        cli.review_scope.qualifier(),
        &since,
        cli.merged_limit,
    ) {
        Ok(fetched) => map_reviews_and_merged(cli, fetched, issues),
        Err(error) => failed_review_sections(&error, issues),
    }
}

fn map_reviews_and_merged(
    cli: &Cli,
    fetched: model::ReviewsAndMerged,
    issues: &mut Vec<FetchIssue>,
) -> FetchedReviewSections {
    let reviews = graphql_section(
        FetchErrorTarget::Reviews,
        fetched.reviews,
        |data| {
            let total = data.is_capped().then(|| data.total_count());
            let rows = reviews::build_open_rows(data);
            let rows = if cli.no_draft {
                reviews::without_drafts(rows)
            } else {
                rows
            };
            (rows, total)
        },
        issues,
    );
    let (reviews, reviews_total) =
        reviews.map_or((None, None), |(rows, total)| (Some(rows), total));
    let reviewed_merged = graphql_section(
        FetchErrorTarget::ReviewedMerged,
        fetched.reviewed_merged,
        |nodes| reviews::build_merged_rows(nodes, cli.merged_limit),
        issues,
    );
    FetchedReviewSections {
        reviews,
        reviews_total,
        reviewed_merged,
    }
}

fn failed_review_sections(
    error: &anyhow::Error,
    issues: &mut Vec<FetchIssue>,
) -> FetchedReviewSections {
    issues.push(FetchIssue::new(FetchErrorTarget::Reviews, error));
    issues.push(FetchIssue::new(FetchErrorTarget::ReviewedMerged, error));
    FetchedReviewSections::default()
}

fn fetch_mine_reviews_sections(
    cli: &Cli,
    client: &Client,
    repo: &Repo,
    me: &str,
    sections: PrSectionsToFetch<'_>,
    issues: &mut Vec<FetchIssue>,
    memo: Option<&mut model::RequiredContextMemo>,
) -> (FetchedReviewSections, FetchedMineSections) {
    let since = timefmt::since_date(&cli.merged_window);
    let mut context_cache = model::RequiredContextCache::default();
    match model::fetch_mine_queue_reviews_with_context_memo(
        client,
        repo,
        me,
        cli.sort_open,
        cli.required,
        &mut context_cache,
        model::WatchQueryOptions {
            requested_qualifier: cli.review_scope.qualifier(),
            since: &since,
            merged_limit: cli.merged_limit,
            no_draft: cli.no_draft,
            include_mine: sections.mine,
            include_queue: sections.queue,
            mine_merged: sections.merged,
        },
        memo,
    ) {
        Ok(fetched) => (
            map_reviews_and_merged(cli, fetched.reviews, issues),
            map_mine_section_results(cli, me, fetched.mine, issues),
        ),
        Err(error) => (
            failed_review_sections(&error, issues),
            failed_mine_sections(sections, &error, issues),
        ),
    }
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
#[allow(clippy::too_many_arguments)]
fn paint_mine(
    s: &mut impl TextSurface,
    sections: &Sections,
    changes: &Changes,
    warnings: &[FetchScope],
    selected: Option<usize>,
    ascii: bool,
    show_branch: bool,
    visible: Visibility,
    top: u16,
    row_positions: &mut Vec<u16>,
) -> (u16, Option<u16>, bool) {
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
        paint_sections(s, &specs, selected, ascii, top, row_positions);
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
#[allow(clippy::too_many_arguments)]
fn paint_reviews(
    s: &mut impl TextSurface,
    sections: &Sections,
    warnings: &[FetchScope],
    selected: Option<usize>,
    ascii: bool,
    show_branch: bool,
    visible: Visibility,
    top: u16,
    row_positions: &mut Vec<u16>,
) -> (u16, Option<u16>, bool) {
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
    let (y, caret, compact, _) = paint_sections(s, &specs, selected, ascii, top, row_positions);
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
#[allow(clippy::too_many_arguments)]
fn paint_body(
    s: &mut impl TextSurface,
    sections: &Sections,
    ui: &Ui,
    changes: &Changes,
    warnings: &[FetchScope],
    ascii: bool,
    tabs: bool,
    visible: Visibility,
    top: u16,
    row_positions: &mut Vec<u16>,
) -> (u16, Option<u16>, bool) {
    let mut y = top;
    if tabs {
        y = render::paint_tabs(s, ui.view, ascii, y) + 1;
    }
    let (y, caret, compact) = match ui.view {
        View::Mine => paint_mine(
            s,
            sections,
            changes,
            warnings,
            ui.selected,
            ascii,
            ui.branch,
            visible,
            y,
            row_positions,
        ),
        View::Reviews => paint_reviews(
            s,
            sections,
            warnings,
            ui.selected,
            ascii,
            ui.branch,
            visible,
            y,
            row_positions,
        ),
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
#[allow(clippy::too_many_arguments)]
fn paint_bottom(
    s: &mut impl TextSurface,
    sections: &Sections,
    ui: &Ui,
    status: &str,
    footer: Option<(&str, bool)>,
    refresh_state: render::RefreshState,
    ascii: bool,
    show_help: bool,
    visible: Visibility,
    more: bool,
    top: u16,
) -> (u16, Option<Position>) {
    let mut y = top;
    let mut painted = false;
    let mut caret = None;
    if show_help {
        y = render::paint_help(s, ui.view, ascii, y);
        painted = true;
    }
    if !ui.search.is_empty() || ui.searching {
        if painted {
            y += 1;
        }
        let matches = nav::targets_visible(ui.view, sections, &ui.search, visible).len();
        let (next, at) = render::paint_search_prompt(s, &ui.search, matches, ascii, y);
        y = next;
        // Only while the prompt is capturing: with the filter merely applied,
        // the line is a static reminder and the cursor stays hidden.
        caret = ui.searching.then_some(at);
        painted = true;
    }
    if !status.is_empty() {
        if painted {
            y += 1;
        }
        for line in status.lines() {
            y = render::paint_dim(s, line, y);
        }
        painted = true;
    }
    if let Some((interval, _)) = footer {
        if painted {
            y += 1;
        }
        y = render::paint_footer_state(s, interval, refresh_state, more, ascii, y);
    }
    (y, caret)
}

#[derive(Clone, Copy)]
struct RenderMessages<'a> {
    warnings: &'a [FetchScope],
    status: &'a str,
}

/// Paint the body and then the bottom block right under it, as one unpinned
/// run of rows. Used for one-shot and piped output, and for the inline
/// interactive frame — anywhere the dashboard is as tall as its content rather
/// than laid out for a screen of a known height.
fn paint_dashboard(
    s: &mut impl TextSurface,
    sections: &Sections,
    ui: &Ui,
    changes: &Changes,
    messages: RenderMessages<'_>,
    footer: Option<(&str, bool)>,
    ascii: bool,
) -> (u16, Option<Position>) {
    let visible = Visibility::all(sections);
    let (y, _, compact) = paint_body(
        s,
        sections,
        ui,
        changes,
        messages.warnings,
        ascii,
        footer.is_some(),
        visible,
        0,
        &mut Vec::new(),
    );
    let (used, caret) = paint_bottom(
        s,
        sections,
        ui,
        messages.status,
        footer,
        if footer.is_some_and(|(_, refreshing)| refreshing) {
            render::RefreshState::Refreshing
        } else {
            render::RefreshState::Normal
        },
        ascii,
        ui.show_help,
        visible,
        compact,
        y,
    );
    (used, caret)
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
fn paint_loading(screen: &mut Screen<Stdout>) -> Result<()> {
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

fn ascii_mode(explicit: bool, profile: Profile) -> bool {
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

fn watch_body(
    screen: &impl TextSurface,
    sections: &Sections,
    ui: &Ui,
    changes: &Changes,
    warnings: &[FetchScope],
    ascii: bool,
) -> (TextBuffer, u16, Option<u16>, bool, Vec<u16>) {
    let mut body = staging_buffer(
        screen,
        screen.bounds().width,
        height_bound(sections, ui).max(1),
    );
    let top = if ui.show_help {
        render::paint_help(&mut body, ui.view, ascii, 0) + 1
    } else {
        0
    };
    let mut row_positions = Vec::new();
    let (body_h, selected, compact) = paint_body(
        &mut body,
        sections,
        ui,
        changes,
        warnings,
        ascii,
        true,
        Visibility::all(sections),
        top,
        &mut row_positions,
    );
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
        sections,
        ui,
        changes,
        &[],
        status,
        footer,
        false,
        ascii,
    )
}

#[allow(clippy::too_many_arguments)]
fn paint_watch_frame_with_warnings(
    screen: &mut impl TextSurface,
    sections: &Sections,
    ui: &Ui,
    changes: &Changes,
    warnings: &[FetchScope],
    status: &str,
    footer: Option<(&str, bool)>,
    paused: bool,
    ascii: bool,
) -> Option<Position> {
    let bounds = screen.bounds();
    let visible = Visibility::all(sections);
    let (mut body, body_h, selected, compact, _) =
        watch_body(screen, sections, ui, changes, warnings, ascii);
    let bottom_h = bottom_height(ui, status, footer, false) as u16;
    let mut bottom = staging_buffer(screen, bounds.width, bottom_h.max(1));
    let (bottom_h, caret) = paint_bottom(
        &mut bottom,
        sections,
        ui,
        status,
        footer,
        if footer.is_some_and(|(_, refreshing)| refreshing) {
            render::RefreshState::Refreshing
        } else if paused {
            render::RefreshState::Paused
        } else {
            render::RefreshState::Normal
        },
        ascii,
        false,
        visible,
        compact,
        0,
    );
    let offset = ui.scroll.unwrap_or_else(|| {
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
/// `pinned` is the watch layout: the screen is the whole terminal, the bottom
/// block (search prompt, error line, footer) is glued to its last rows,
/// and the body scrolls to the selected row. Unpinned
/// — the inline interactive one-shot — the screen is instead sized to the
/// dashboard's own height and the two are painted as one run of rows.
///
/// Returns the search caret's resting cell, if the prompt is capturing.
#[allow(clippy::too_many_arguments)]
fn render_dashboard(
    screen: &mut Screen<Stdout>,
    sections: &Sections,
    ui: &Ui,
    changes: &Changes,
    warnings: &[FetchScope],
    status: &str,
    footer: Option<(&str, bool)>,
    paused: bool,
    ascii: bool,
    pinned: bool,
) -> Result<Option<Position>> {
    let caret = if pinned {
        // The managed area already fills the alternate screen: it is fitted on
        // entry and refitted on every resize event, so there is nothing to do
        // per frame. Refitting here would only re-query the terminal size on
        // every redraw (and, before uncurses 0.0.2, force a clear + full
        // repaint — the flicker this replaced).
        screen.clear();
        paint_watch_frame_with_warnings(
            screen, sections, ui, changes, warnings, status, footer, paused, ascii,
        )
    } else {
        let w = screen.width().max(1);
        // Inline output keeps its full height, even on a short terminal.
        screen.resize((
            w,
            (height_bound(sections, ui) + bottom_bound(ui, status)).max(1),
        ));
        screen.clear();
        let (used, caret) = paint_dashboard(
            screen,
            sections,
            ui,
            changes,
            RenderMessages { warnings, status },
            footer,
            ascii,
        );
        screen.resize((w, used.max(1)));
        caret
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
        sections,
        ui,
        changes,
        RenderMessages {
            warnings: &[],
            status: "",
        },
        footer,
        ascii,
        profile,
    )
}

fn render_to_string_with_warnings(
    sections: &Sections,
    ui: &Ui,
    changes: &Changes,
    messages: RenderMessages<'_>,
    footer: Option<(&str, bool)>,
    ascii: bool,
    profile: Profile,
) -> String {
    let w = render::OUTPUT_WIDTH as u16;
    let mut canvas = TextBuffer::new(
        w,
        height_bound(sections, ui) + bottom_bound(ui, messages.status),
    );
    // One-shot output never searches, so there is no caret to place.
    let (used, _) = paint_dashboard(&mut canvas, sections, ui, changes, messages, footer, ascii);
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
fn render_once(
    terminal: &Terminal<Stdin, Stdout>,
    sections: &Sections,
    cli: &Cli,
    changes: &Changes,
    warnings: &[FetchScope],
    status: &str,
    footer: Option<(&str, bool)>,
) -> Result<()> {
    let profile = Profile::detect_from(terminal.env(), terminal.is_terminal().1);
    let ascii = ascii_mode(cli.ascii, profile);
    // One-shot output has no interaction: no tabs, no selection, no search; the
    // help legend follows `--no-help` instead of the `?` toggle.
    let ui = Ui::once(cli);
    let painted = render_to_string_with_warnings(
        sections,
        &ui,
        changes,
        RenderMessages { warnings, status },
        footer,
        ascii,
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

/// The terminal capability probe. Its replies arrive as ordinary input
/// events; the record is applied once, when the batch's final Primary DA reply
/// completes it.
struct Probing {
    caps: Capabilities,
    pending: bool,
    pending_resizes: usize,
}

impl Probing {
    fn start(program: &mut Program<Stdin, Stdout>) -> std::io::Result<Self> {
        let mut probe = Probe::new(program.env());
        probe.eaw_width = program.screen().width() >= 3;
        probe.terminal_name = false;
        probe.modify_other_keys = false;
        if matches!(
            program.screen().color_profile(),
            Profile::Disabled | Profile::Ascii
        ) {
            probe.termcap = Some(Vec::new());
        }

        let screen = program.screen_mut();
        let caps = probe.query_capabilities(screen, true)?;
        if probe.eaw_width {
            if let Some(position) = screen.tracked_cursor() {
                screen.set_tracked_cursor(Position::new(0, position.y));
            }
            screen.invalidate();
        }
        screen.flush()?;
        Ok(Self {
            caps,
            pending: true,
            pending_resizes: 0,
        })
    }

    fn observe(&mut self, event: &Event) -> bool {
        if matches!(event, Event::Resize(_)) {
            self.pending_resizes = self.pending_resizes.saturating_sub(1);
        }
        self.caps.record(event);
        let complete = self.pending && matches!(event, Event::PrimaryDeviceAttributes(_));
        if complete {
            self.pending = false;
        }
        complete
    }

    fn expect_resize(&mut self, program: &Program<Stdin, Stdout>) {
        if program.state().mode(Mode::IN_BAND_RESIZE) == Some(true) {
            self.pending_resizes += 1;
        }
    }

    /// Record `event`. Returns true when it completes the batch and the record
    /// was applied, so the caller can repaint text measured with the old width
    /// policy.
    fn record(
        &mut self,
        program: &mut Program<Stdin, Stdout>,
        event: &Event,
    ) -> std::io::Result<bool> {
        if !self.observe(event) {
            return Ok(false);
        }
        program.apply_defaults(&self.caps)?;
        self.expect_resize(program);
        Ok(true)
    }

    /// Read the outstanding replies for up to [`PROBE_DRAIN`] before teardown.
    fn drain(&mut self, program: &mut Program<Stdin, Stdout>) -> std::io::Result<()> {
        let deadline = Instant::now() + PROBE_DRAIN;
        while (self.pending || self.pending_resizes > 0)
            && let Some(timeout) = deadline.checked_duration_since(Instant::now())
            && program.poll_event(Some(timeout))?
        {
            while let Some(event) = program.try_read_event()? {
                self.observe(&event);
            }
        }
        Ok(())
    }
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
    paint_loading(program.screen_mut())?;

    // Fetch off-thread so `q` stays live during network I/O. `me` and the
    // default branch are resolved here too, so the first round-trip never blocks
    // the abort key.
    let (cli2, client2, repo2) = (cli.clone(), client.clone(), repo.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let fetched = (|| -> Result<FetchOutcome> {
            let me = client2.me()?;
            // Only the selected view: `--once` output has no Tab to switch.
            Ok(fetch(
                &cli2,
                &client2,
                &repo2,
                &me,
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
            let ascii = ascii_mode(cli.ascii, program.screen().color_profile());
            let status = outcome.status();
            let warnings = outcome.warnings();
            render_dashboard(
                program.screen_mut(),
                &outcome.sections,
                &Ui::once(cli),
                &Changes::default(),
                &warnings,
                &status,
                None,
                false,
                ascii,
                false,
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

fn run_once_interactive(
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
        && outcome.issues.is_empty()
        && !cli.no_cache
    {
        cache::save(repo, cli.required, &outcome.sections);
    }
    Ok(())
}

/// Paint the "My Shipments" section onto `s` at row `top`: my commit counts for
/// the next (unreleased) version and the last few stable releases, one labelled
/// row each with the labels right-aligned so the colons and counts line up. Each
/// label links out — the upcoming one to the compare log, each release to its
/// release page — and shipped releases also show how long ago they were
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

/// First line of an error, truncated, for the one-line error status.
fn short_error(e: &anyhow::Error) -> String {
    let full = format!("{e:#}");
    let first = full.lines().next().unwrap_or_default();
    if first.chars().count() > 120 {
        format!("{}\u{2026}", first.chars().take(119).collect::<String>())
    } else {
        first.to_string()
    }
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
            .saturating_sub(bottom_height(self, status, footer, false) as u16);
        let mut filtered = None;
        let shown = self.shown(sections, &mut filtered);
        let (_, height, selected, _, rows) =
            watch_body(screen, shown, self, &Changes::default(), &[], ascii);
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

/// Entry point: authenticate, resolve repo + user, then render once or watch.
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
        let outcome = fetch(
            &cli,
            &client,
            &repo,
            &me,
            &mut None,
            cli.view == View::Mine,
            cli.view == View::Reviews,
        );
        let status = outcome.status();
        let warnings = outcome.warnings();
        if !cli.no_cache && outcome.issues.is_empty() {
            cache::save(&repo, cli.required, &outcome.sections);
        }
        render_once(
            &terminal,
            &outcome.sections,
            &cli,
            &Changes::default(),
            &warnings,
            &status,
            None,
        )?;
        return if outcome.has_errors() {
            Err(anyhow::anyhow!("{status}"))
        } else {
            Ok(())
        };
    }

    ctrlc::set_handler(|| TERMINATION_REQUESTED.store(true, Ordering::Release))
        .context("installing termination handler")?;
    let result = if cli.once {
        // An inline screen swallows input while the fetch runs, then leaves the
        // dashboard in the terminal.
        run_once_interactive(terminal, &cli, &client, &repo)
    } else {
        // `stop` always runs, so `Program::finish` restores the terminal after
        // a clean quit or an error from the event loop.
        let mut app = App::start(terminal, &cli, &client, &repo)?;
        let result = app.run();
        app.stop()?;
        result
    };
    if termination_requested() {
        std::process::exit(130);
    }
    result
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
            None => paint_loading(self.program.screen_mut())?,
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

    /// Paint the current dashboard via [`render_dashboard`], drawing the last
    /// good sections (or an empty frame, so a first-fetch error still shows its
    /// error line + footer) with unread changes highlighted.
    fn redraw(&mut self) -> Result<()> {
        let good = self.last_good.as_ref().unwrap_or(&Sections::EMPTY);
        let mut buf = None;
        let sections = self.ui.shown(good, &mut buf);
        let ascii = ascii_mode(self.cli.ascii, self.program.screen().color_profile());
        let status = self.status();
        let warnings: Vec<_> = self
            .fetch_issues
            .iter()
            .filter_map(FetchIssue::warning_scope)
            .collect();
        let caret = render_dashboard(
            self.program.screen_mut(),
            sections,
            &self.ui,
            &self.unread,
            &warnings,
            &status,
            Some((self.eta.as_str(), self.refreshing)),
            !self.paused_quotas.is_empty(),
            ascii,
            // Pinning lays the frame out for a screen of a known height, which
            // is only true once we own the alternate screen.
            self.in_alt,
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
                let outcome = fetch_scheduled_with_context_memo(
                    &cli,
                    &client,
                    &repo,
                    &me,
                    &mut default_branch,
                    &mut unapplied_releases,
                    due,
                    Some(&mut required_context_memo),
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
                    self.schedule.record(
                        due,
                        &outcome.issues,
                        chrono::Utc::now(),
                        outcome.shipment_scan,
                        outcome.has_fresh_mine_data(),
                    );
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
        let ascii = ascii_mode(self.cli.ascii, screen.color_profile());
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
        let ascii = ascii_mode(self.cli.ascii, screen.color_profile());
        let (_, body_h, selected, _, _) =
            watch_body(screen, sections, &self.ui, &self.unread, &[], ascii);
        let status = self.status();
        let bottom_h = bottom_height(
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
        let outcome = outcome.merge(
            self.last_good.take(),
            std::mem::take(&mut self.fetch_issues),
            due,
        );
        let FetchOutcome {
            sections, issues, ..
        } = outcome;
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
mod tests {
    use super::*;
    use std::collections::HashSet;
    use uncurses::buffer::Surface;
    use uncurses::text::Encode;

    #[test]
    fn quota_admission_preserves_schedule_and_manual_forces_both_views() {
        let mut schedule = Schedule::default();
        assert!(schedule.admit(View::Mine, false, true, true).is_some());
        let count = schedule.refresh;
        assert!(schedule.admit(View::Mine, false, true, true).is_none());
        assert_eq!(schedule.refresh, count);
        let due = schedule.admit(View::Mine, true, true, true).unwrap();
        assert!(due.mine && due.reviews && due.shipments);
        assert_eq!(schedule.refresh, count + 1);
        assert!(schedule.admit(View::Mine, false, false, true).is_some());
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
        paint_watch_frame_with_warnings(
            &mut canvas,
            &Sections::EMPTY,
            &ui,
            &Changes::default(),
            &[],
            &status,
            Some(("5m", false)),
            true,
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
        let count = schedule.refresh;
        if schedule.admit(View::Mine, false, paused, true).is_some() {
            client.me().unwrap();
        }
        assert_eq!(fake.requests(), ["GET /user"]);
        assert_eq!(schedule.refresh, count);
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
        assert!(due.mine && due.reviews && due.shipments);
        assert_eq!(client.me().unwrap(), "me");
        assert_eq!(client.exceeded_quotas(50).unwrap(), []);
        assert!(schedule.admit(View::Mine, false, false, true).is_some());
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
                &sections,
                &ui,
                &Changes::default(),
                &[],
                status,
                Some(("5m", false)),
                true,
                true,
            );
            let text = canvas.display_with(Profile::Disabled).to_string();
            assert!(text.contains("error: offline"), "{text}");
            assert!(text.contains("auto-refresh paused:"), "{text}");
            assert!(text.contains("^R force"), "{text}");
            assert!(caret.is_some(), "{text}");
        }
    }

    /// Paint a dashboard onto an offscreen buffer and read it back as plain text.
    fn body(sections: &Sections, ui: &Ui) -> String {
        let mut canvas = TextBuffer::new(render::OUTPUT_WIDTH as u16, 64);
        let (used, _) = paint_dashboard(
            &mut canvas,
            sections,
            ui,
            &Changes::default(),
            RenderMessages {
                warnings: &[],
                status: "",
            },
            None,
            true,
        );
        canvas.resize(render::OUTPUT_WIDTH as u16, used.max(1));
        canvas.display_with(Profile::Disabled).to_string()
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
    fn disabled_profiles_force_ascii_content() {
        assert!(ascii_mode(false, Profile::Disabled));
        assert!(ascii_mode(true, Profile::TrueColor));
        assert!(!ascii_mode(false, Profile::TrueColor));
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
        let shift_enter =
            Event::KeyPress(Key::new(KeyCode::Enter, KeyModifiers::SHIFT).normalized());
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

        let read =
            Event::KeyPress(Key::new(KeyCode::Char('r'), KeyModifiers::empty()).normalized());
        let refresh =
            Event::KeyPress(Key::new(KeyCode::Char('r'), KeyModifiers::CTRL).normalized());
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

    /// A `Ui` for the given view with nothing selected and no filter.
    fn ui(view: View) -> Ui {
        Ui {
            view,
            show_help: false,
            selected: None,
            scroll: None,
            search: String::new(),
            searching: false,
            branch: false,
        }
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
                    &Sections::EMPTY,
                    &ui,
                    status,
                    footer,
                    render::RefreshState::Normal,
                    true,
                    ui.show_help,
                    Visibility::default(),
                    false,
                    0,
                );
                assert_eq!(
                    bottom_height(&ui, status, footer, ui.show_help),
                    usize::from(used),
                    "{view:?}, help/search/searching/status/footer bits={bits:05b}"
                );
            }
        }
    }

    fn queue_row(n: i64, mine: bool, building: bool) -> queue::QueueRow {
        queue::QueueRow {
            position: n,
            number: n,
            author: if mine { "me" } else { "other" }.into(),
            title: format!("queue-{n}"),
            branch: String::new(),
            url: format!("https://queue/{n}"),
            mine,
            enqueued_at: None,
            build_started_at: None,
            checks: status::Checks {
                running: u64::from(building),
                ..status::Checks::default()
            },
            missing_required_checks: 0,
        }
    }

    fn queued_open_row(n: i64) -> prs::PrRow {
        prs::PrRow {
            number: n,
            is_draft: false,
            title: format!("open-queued-{n}"),
            branch: String::new(),
            approval: status::Approval::Approved,
            conflicts: false,
            status: None,
            checks: status::Checks::default(),
            unresolved: 0,
            unresolved_capped: false,
            queue: Some((n, "QUEUED".into())),
            url: format!("https://open/{n}"),
            updated_at: None,
            created_at: None,
        }
    }

    fn merged_row(n: i64) -> merged::MergedRow {
        merged::MergedRow {
            number: n,
            title: format!("merged-{n}"),
            branch: String::new(),
            url: format!("https://merged/{n}"),
            release: merged::ReleaseStatus::Unshipped,
            merged_at: None,
        }
    }

    fn review_row(n: i64) -> reviews::ReviewRow {
        reviews::ReviewRow {
            number: n,
            title: format!("review-{n:02}"),
            branch: String::new(),
            author: "other".into(),
            url: format!("https://review/{n}"),
            state: status::ReviewState::Awaiting,
            is_draft: false,
            updated_at: None,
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
    fn shipment_age_tracks_fresh_mine_data_after_a_partial_refresh() {
        let start = timefmt::parse_ts("2026-01-10T12:00:00Z").unwrap();
        let mut schedule = Schedule::default();
        let first = schedule.next(View::Mine, false, true);
        schedule.record(first, &[], start, true, true);
        assert_eq!(schedule.shipments_age_note(start), None);

        let second = schedule.next(View::Mine, false, true);
        assert!(!second.shipments);
        let updated = start + chrono::TimeDelta::minutes(5);
        let partial = FetchOutcome {
            sections: Sections {
                merged: Some(Vec::new()),
                ..Sections::EMPTY
            },
            issues: vec![FetchIssue::new(
                FetchErrorTarget::Mine,
                &anyhow::anyhow!("open PR request failed"),
            )],
            shipment_scan: false,
        };
        schedule.record(
            second,
            &partial.issues,
            updated,
            partial.shipment_scan,
            partial.has_fresh_mine_data(),
        );
        let partial = partial.merge(Some(Sections::EMPTY), Vec::new(), second);

        assert_eq!(schedule.mine.map(|fetched| fetched.refresh), Some(1));
        assert_eq!(schedule.mine_data.map(|fetched| fetched.refresh), Some(2));
        assert!(partial.sections.merged.is_some());
        assert_eq!(
            schedule.shipments_age_note(updated).as_deref(),
            Some("updated 5m ago")
        );
        assert!(
            schedule.next(View::Mine, false, true).shipments,
            "a failed Mine section must not stop the every-second-refresh cadence"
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

    fn watch_frame(sections: &Sections, ui: &Ui, width: u16, rows: u16) -> TextBuffer {
        let mut canvas = TextBuffer::new(width, rows);
        paint_watch_frame(
            &mut canvas,
            sections,
            ui,
            &Changes::default(),
            "",
            Some(("5m", false)),
            true,
        );
        canvas
    }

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
        let caret = paint_watch_frame_with_warnings(
            &mut screen,
            shown,
            &ui,
            &Changes::default(),
            &[],
            status,
            Some(("5m", false)),
            true,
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
                let mouse =
                    uncurses::event::Mouse::new(x, 0, MouseButton::Left, KeyModifiers::empty());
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
            let (body, height, selected, _, _) =
                watch_body(&screen, &sections, &ui, &Changes::default(), &[], true);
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
    fn capped_reviews_fetch_shows_total_in_one_post() {
        let mut response: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/reviews.json")).unwrap();
        let request_template = response["data"]["requested"]["nodes"][0].clone();
        response["data"]["requested"]["issueCount"] = 117.into();
        response["data"]["requested"]["nodes"] = serde_json::Value::Array(
            (1..=50)
                .map(|number| {
                    let mut node = request_template.clone();
                    node["number"] = number.into();
                    node
                })
                .collect(),
        );
        response["data"]["reviewed"]["issueCount"] = 37.into();
        response["data"]["reviewedMerged"] = serde_json::json!({ "nodes": [] });
        response["data"]
            .as_object_mut()
            .unwrap()
            .remove("mineMerged");

        let cli = Cli::try_parse_from(["prowl", "--view", "reviews"]).unwrap();
        let (client, fake) =
            github::fake::client([("POST /graphql".to_string(), response.to_string())]);
        let outcome = fetch(
            &cli,
            &client,
            &Repo::parse("o/r").unwrap(),
            "me",
            &mut None,
            false,
            true,
        );
        assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
        assert_eq!(fake.requests(), ["POST /graphql"]);
        assert_eq!(outcome.sections.reviews_total, Some(154));
        let rows = outcome.sections.reviews.as_ref().unwrap();
        assert_eq!(rows.len(), 52);
        assert!(body(&outcome.sections, &ui(View::Reviews)).contains("Reviews (52 of 154)"));
    }

    #[test]
    fn uncapped_reviews_fetch_shows_plain_count() {
        let mut response: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/reviews.json")).unwrap();
        response["data"]["reviewedMerged"] = serde_json::json!({ "nodes": [] });
        let cli = Cli::try_parse_from(["prowl", "--view", "reviews"]).unwrap();
        let (client, _) =
            github::fake::client([("POST /graphql".to_string(), response.to_string())]);
        let outcome = fetch(
            &cli,
            &client,
            &Repo::parse("o/r").unwrap(),
            "me",
            &mut None,
            false,
            true,
        );
        assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
        assert_eq!(outcome.sections.reviews_total, None);
        assert!(body(&outcome.sections, &ui(View::Reviews)).contains("Reviews (4)"));
    }

    #[test]
    fn reviews_keep_rows_when_a_nodes_reviews_field_errors() {
        let repo = Repo::parse("o/r").unwrap();
        let reviews_only = || {
            let mut response: serde_json::Value =
                serde_json::from_str(include_str!("../tests/fixtures/reviews.json")).unwrap();
            response["data"]["reviewedMerged"] = serde_json::json!({ "nodes": [] });
            (
                [(GRAPHQL.to_string(), response.to_string())].to_vec(),
                Cli::try_parse_from(["prowl", "--view", "reviews"]).unwrap(),
                false,
            )
        };
        let combined = || {
            let routes = tagged_watch();
            let (_, body) = routes.iter().find(|(route, _)| route == GRAPHQL).unwrap();
            let mut response: serde_json::Value = serde_json::from_str(body).unwrap();
            let mut nodes = response["data"]["requested"]["nodes"].clone();
            for node in nodes.as_array_mut().unwrap() {
                let number = node["number"].as_i64().unwrap();
                node["number"] = (number + 100).into();
            }
            response["data"]["reviewed"] = serde_json::json!({ "issueCount": 3, "nodes": nodes });
            let routes = routes
                .into_iter()
                .map(|(route, body)| {
                    if route == GRAPHQL {
                        (route, response.to_string())
                    } else {
                        (route, body)
                    }
                })
                .collect();
            (routes, Cli::try_parse_from(["prowl"]).unwrap(), true)
        };

        for (search, state) in [
            ("requested", status::ReviewState::Awaiting),
            ("reviewed", status::ReviewState::Reviewed),
        ] {
            for (routes, cli, want_mine) in [reviews_only(), combined()] {
                let mut response: serde_json::Value = serde_json::from_str(
                    &routes.iter().find(|(route, _)| route == GRAPHQL).unwrap().1,
                )
                .unwrap();
                let total = response["data"]["requested"]["nodes"]
                    .as_array()
                    .unwrap()
                    .len()
                    + response["data"]["reviewed"]["nodes"]
                        .as_array()
                        .unwrap()
                        .len();
                let number = response["data"][search]["nodes"][1]["number"]
                    .as_i64()
                    .unwrap();
                response["data"][search]["nodes"][1]["reviews"] = serde_json::Value::Null;
                response["errors"] = serde_json::json!([{
                    "message": "reviews unavailable",
                    "path": [search, "nodes", 1, "reviews"]
                }]);
                let routes: Vec<_> = routes
                    .into_iter()
                    .map(|(route, body)| {
                        if route == GRAPHQL {
                            (route, response.to_string())
                        } else {
                            (route, body)
                        }
                    })
                    .collect();
                let (client, fake) = github::fake::client(routes);
                let outcome = fetch(
                    &cli,
                    &client,
                    &repo,
                    "me",
                    &mut Some("main".to_string()),
                    want_mine,
                    true,
                );

                assert_eq!(outcome.issues.len(), 1, "{search}: {:?}", outcome.issues);
                assert_eq!(outcome.issues[0].scope(), FetchScope::Reviews);
                assert!(outcome.issues[0].is_warning(), "{search}: not stale");
                assert!(outcome.issues[0].message.contains("reviews unavailable"));
                let rows = outcome.sections.reviews.as_ref().expect("rows kept");
                assert_eq!(rows.len(), total, "{search}");
                let row = rows.iter().find(|row| row.number == number).unwrap();
                assert_eq!(row.state, state, "{search}");
                assert_eq!(
                    fake.requests()
                        .iter()
                        .filter(|request| request.as_str() == GRAPHQL)
                        .count(),
                    1
                );
            }
        }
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
                        (0..height - 1).any(|y| canvas
                            .cell(Position::new(0, y))
                            .unwrap()
                            .style()
                            .bg
                            == Some(status::SURFACE)),
                        "{width}x{height}: {text}"
                    );
                }
            }
            let mut canvas = TextBuffer::new(width, 64);
            let (used, _) = paint_dashboard(
                &mut canvas,
                &sections,
                &ui,
                &Changes::default(),
                RenderMessages {
                    warnings: &[],
                    status: "",
                },
                None,
                true,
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
            let mut filtered = None;
            let shown = ui.shown(&sections, &mut filtered);
            for height in [6, 8, 20] {
                let mut canvas = TextBuffer::new(120, height);
                let caret = paint_watch_frame(
                    &mut canvas,
                    shown,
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
                        shown,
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
                &sections,
                ui,
                &Changes::default(),
                RenderMessages {
                    warnings: &[],
                    status: "",
                },
                None,
                true,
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

    const RELEASES: &str = "GET /repos/o/r/releases?per_page=50&page=1";
    const GRAPHQL: &str = "POST /graphql";

    fn release(tag: &str) -> serde_json::Value {
        serde_json::json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "published_at": "2026-01-01T00:00:00Z",
        })
    }

    fn commit(login: &str, message: &str) -> serde_json::Value {
        serde_json::json!({ "author": { "login": login }, "commit": { "message": message } })
    }

    /// One GraphQL answer for the PR queries: each node parses as an open,
    /// merged, or review PR, and the queue is null.
    fn graphql(numbers: &[i64]) -> (String, String) {
        let nodes: Vec<_> = numbers
            .iter()
            .map(|n| {
                serde_json::json!({
                    "number": n,
                    "title": format!("PR {n}"),
                    "url": format!("https://github.com/o/r/pull/{n}"),
                    "baseRefName": "main",
                    "mergedAt": format!("2026-01-0{n}T00:00:00Z"),
                    "isDraft": false,
                    "reviewThreads": { "totalCount": 0, "nodes": [] },
                    "commits": { "nodes": [] },
                    "reviews": { "nodes": [] },
                })
            })
            .collect();
        let data = serde_json::json!({ "data": {
            "search": { "nodes": nodes, "pageInfo": { "hasNextPage": false, "endCursor": null } },
            "repository": { "mergeQueue": null },
            "requested": { "issueCount": nodes.len(), "nodes": nodes },
            "reviewed": { "issueCount": 0, "nodes": [] },
            "reviewedMerged": { "nodes": nodes },
            "mineMerged": { "nodes": nodes, "pageInfo": { "hasNextPage": false, "endCursor": null } },
        }});
        (GRAPHQL.to_string(), data.to_string())
    }

    fn mixed_branch_server() -> (Client, github::fake::Fake) {
        let (client, fake) = github::fake::client([
            (
                "GET /repos/o/r".into(),
                r#"{"default_branch":"release/stable"}"#.into(),
            ),
            (RELEASES.into(), "[]".into()),
        ]);
        let empty: serde_json::Value = serde_json::from_str(&graphql(&[]).1).unwrap();
        fake.set_graphql_responder(move |body| {
            let vars = &body["variables"];
            let (alias, query) = if vars["includeMineMerged"] == true {
                ("mineMerged", &vars["mineMerged"])
            } else {
                ("search", &vars["q"])
            };
            let mut answer = empty.clone();
            if let Some(query) = query.as_str()
                && query.contains("is:merged")
            {
                let filtered = query.contains(r#"base:"release/stable""#);
                let mut nodes = Vec::new();
                for (number, title, base) in [
                    (42, "fix: patch the legacy branch", "legacy"),
                    (41, "feat: ship to the default branch", "release/stable"),
                ] {
                    if !filtered || number == 41 {
                        nodes.push(serde_json::json!({
                            "number": number,
                            "title": title,
                            "url": format!("https://github.com/o/r/pull/{number}"),
                            "baseRefName": base,
                            "mergedAt": format!("2026-12-10T00:00:{:02}Z", number - 40),
                        }));
                    }
                }
                if vars["mergedLimit"] == 1 || body["query"].as_str().unwrap().contains("first: 1,")
                {
                    nodes.truncate(1);
                }
                answer["data"][alias]["nodes"] = nodes.into();
            }
            assert!(
                !vars["reviewedMerged"]
                    .as_str()
                    .unwrap_or("")
                    .contains("base:")
            );
            answer.to_string()
        });
        (client, fake)
    }

    #[test]
    fn mine_merged_filters_the_default_branch_before_the_result_limit() {
        let repo = Repo::parse("o/r").unwrap();
        for (sections, watch) in [
            ("merged", false),
            ("mine,merged", false),
            ("queue,merged", false),
            ("merged", true),
        ] {
            let cli =
                Cli::try_parse_from(["prowl", "--only", sections, "--merged-limit", "1"]).unwrap();
            let (client, fake) = mixed_branch_server();
            let mut branch = None;
            for _ in 0..2 {
                let outcome = fetch(&cli, &client, &repo, "me", &mut branch, true, watch);
                assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
                let [merged] = outcome.sections.merged.as_deref().unwrap() else {
                    panic!("expected exactly one merged PR");
                };
                assert_eq!(merged.number, 41, "{sections}, watch={watch}");
            }
            assert_eq!(
                fake.requests()
                    .iter()
                    .filter(|r| *r == "GET /repos/o/r")
                    .count(),
                1
            );
        }
    }

    fn case_variant_merged_server(
        seen_continuations: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) -> (Client, github::fake::Fake) {
        let (client, fake) = github::fake::client([
            (
                "GET /repos/o/r".into(),
                r#"{"default_branch":"main"}"#.into(),
            ),
            (RELEASES.into(), "[]".into()),
        ]);
        let empty: serde_json::Value = serde_json::from_str(&graphql(&[]).1).unwrap();
        fake.set_graphql_responder(move |body| {
            let vars = &body["variables"];
            let query_text = body["query"].as_str().unwrap();
            let mut answer = empty.clone();
            if vars["reviewedMerged"].is_string() {
                assert!(!vars["reviewedMerged"].as_str().unwrap().contains("base:"));
                answer["data"]["reviewedMerged"] = serde_json::json!({
                    "nodes": [{
                        "number": 99,
                        "title": "feat: reviewed on uppercase base",
                        "url": "https://github.com/o/r/pull/99",
                        "baseRefName": "MAIN",
                        "mergedAt": "2026-12-10T00:00:05Z",
                        "author": { "login": "erin" },
                    }]
                });
            }
            let (alias, search_q) = if vars["includeMineMerged"] == true {
                ("mineMerged", vars["mineMerged"].as_str().unwrap())
            } else {
                ("search", vars["q"].as_str().unwrap())
            };
            if search_q.contains("is:merged") {
                assert!(search_q.contains(r#"base:"main""#));
                match vars["after"].as_str() {
                    None => {
                        answer["data"][alias] = serde_json::json!({
                            "pageInfo": { "hasNextPage": true, "endCursor": "c1" },
                            "nodes": [{
                                "number": 42,
                                "title": "fix: merged into MAIN",
                                "url": "https://github.com/o/r/pull/42",
                                "baseRefName": "MAIN",
                                "mergedAt": "2026-12-10T00:00:02Z",
                            }],
                        });
                    }
                    Some("c1") => {
                        seen_continuations
                            .lock()
                            .unwrap()
                            .push(query_text.to_string());
                        answer["data"][alias] = serde_json::json!({
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [{
                                "number": 41,
                                "title": "feat: merged into main",
                                "url": "https://github.com/o/r/pull/41",
                                "baseRefName": "main",
                                "mergedAt": "2026-12-10T00:00:01Z",
                            }],
                        });
                    }
                    other => panic!("unexpected cursor: {other:?}"),
                }
            }
            answer.to_string()
        });
        (client, fake)
    }

    #[test]
    fn mine_merged_filters_case_variant_base_ref_and_paginates_at_limit_one() {
        let repo = Repo::parse("o/r").unwrap();
        for (sections, watch) in [
            ("merged", false),
            ("mine,merged", false),
            ("queue,merged", false),
            ("merged", true),
        ] {
            let cli =
                Cli::try_parse_from(["prowl", "--only", sections, "--merged-limit", "1"]).unwrap();
            let seen_continuations = std::sync::Arc::default();
            let (client, fake) =
                case_variant_merged_server(std::sync::Arc::clone(&seen_continuations));
            let mut branch = None;
            let outcome = fetch(&cli, &client, &repo, "me", &mut branch, true, watch);
            assert!(
                outcome.issues.is_empty(),
                "{sections}, watch={watch}: {:?}",
                outcome.issues
            );
            let [merged] = outcome.sections.merged.as_deref().unwrap() else {
                panic!("expected exactly one merged PR for {sections}, watch={watch}");
            };
            assert_eq!(merged.number, 41, "{sections}, watch={watch}");
            let continuations = seen_continuations.lock().unwrap();
            assert_eq!(continuations.len(), 1, "{sections}, watch={watch}");
            assert!(continuations[0].contains("first: 100,"));
            assert_eq!(
                fake.requests()
                    .iter()
                    .filter(|r| r.as_str() == GRAPHQL)
                    .count(),
                2,
                "{sections}, watch={watch}"
            );
            if watch {
                let reviewed = outcome.sections.reviewed_merged.as_deref().unwrap();
                assert_eq!(reviewed.len(), 1);
                assert_eq!(reviewed[0].number, 99);
            }
        }
    }

    #[test]
    fn batched_merged_continuation_error_keeps_sibling_sections_and_stale_merged_rows() {
        let cli = Cli::try_parse_from(["prowl", "--merged-limit", "1"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (client, fake) = github::fake::client([
            (
                "GET /repos/o/r".into(),
                r#"{"default_branch":"main"}"#.into(),
            ),
            (RELEASES.into(), "[]".into()),
        ]);
        let base_resp: serde_json::Value = serde_json::from_str(&graphql(&[10]).1).unwrap();
        let fail_continuation = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_flag = std::sync::Arc::clone(&fail_continuation);
        fake.set_graphql_responder(move |body| {
            if body["variables"]["after"].as_str() == Some("c1") {
                return serde_json::json!({
                    "data": null,
                    "errors": [{ "message": "continuation boom" }]
                })
                .to_string();
            }
            let mut answer = base_resp.clone();
            answer["data"]["mineMerged"] = if fail_flag.load(std::sync::atomic::Ordering::SeqCst) {
                serde_json::json!({
                    "pageInfo": { "hasNextPage": true, "endCursor": "c1" },
                    "nodes": [{
                        "number": 42, "title": "case-variant PR",
                        "url": "https://github.com/o/r/pull/42", "baseRefName": "MAIN",
                        "mergedAt": "2026-12-10T00:00:02Z",
                    }],
                })
            } else {
                serde_json::json!({
                    "pageInfo": { "hasNextPage": false, "endCursor": null },
                    "nodes": [{
                        "number": 41, "title": "default-branch PR",
                        "url": "https://github.com/o/r/pull/41", "baseRefName": "main",
                        "mergedAt": "2026-12-10T00:00:01Z",
                    }],
                })
            };
            answer.to_string()
        });

        let mut branch = Some("main".to_string());
        let mut releases = None;
        let due = Due {
            mine: true,
            reviews: true,
            shipments: false,
        };
        let first = fetch_scheduled_with_context_memo(
            &cli,
            &client,
            &repo,
            "me",
            &mut branch,
            &mut releases,
            due,
            None,
        );
        assert!(first.issues.is_empty(), "{:?}", first.issues);
        assert_eq!(first.sections.merged.as_deref().unwrap()[0].number, 41);

        fail_continuation.store(true, std::sync::atomic::Ordering::SeqCst);
        let second = fetch_scheduled_with_context_memo(
            &cli,
            &client,
            &repo,
            "me",
            &mut branch,
            &mut releases,
            due,
            None,
        );
        assert_eq!(second.sections.prs.as_deref().unwrap()[0].number, 10);
        assert_eq!(
            second.sections.reviewed_merged.as_deref().unwrap()[0].number,
            10
        );
        assert!(second.sections.merged.is_none());
        assert_eq!(second.issues.len(), 1);
        assert_eq!(second.issues[0].scope(), FetchScope::Merged);

        let merged = second.merge(Some(first.sections), Vec::new(), due);
        let stale = merged.sections.merged.as_deref().unwrap();
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].number, 41);
    }

    /// Releases v2 and v1: PR 3 is unreleased, PR 2 shipped in v2, PR 1 in v1.
    fn tagged_with_merged(numbers: &[i64]) -> Vec<(String, String)> {
        let routes = [
            (RELEASES, serde_json::json!([release("v2"), release("v1")])),
            (
                "GET /repos/o/r/compare/v2...main",
                serde_json::json!({ "total_commits": 2, "commits": [
                    commit("me", "feat: three (#3)"),
                    commit("other", "fix: theirs (#9)"),
                ]}),
            ),
            (
                "GET /repos/o/r/compare/v1...v2",
                serde_json::json!({ "total_commits": 1, "commits": [commit("me", "feat: two (#2)")] }),
            ),
            (
                "GET /repos/o/r/commits?sha=v1&author=me&per_page=100&page=1",
                serde_json::json!([commit("me", "feat: one (#1)")]),
            ),
        ];
        routes
            .into_iter()
            .map(|(route, body)| (route.to_string(), body.to_string()))
            .chain([graphql(numbers)])
            .collect()
    }

    fn tagged_watch_with_merged(numbers: &[i64]) -> Vec<(String, String)> {
        tagged_with_merged(numbers)
    }

    fn tagged() -> Vec<(String, String)> {
        tagged_with_merged(&[3, 2, 1])
    }

    fn tagged_watch() -> Vec<(String, String)> {
        tagged_with_merged(&[3, 2, 1])
    }

    /// No releases, so the upcoming count pages through every commit of mine.
    fn untagged() -> Vec<(String, String)> {
        let page = |n| format!("GET /repos/o/r/commits?sha=main&author=me&per_page=100&page={n}");
        vec![
            (RELEASES.to_string(), "[]".to_string()),
            (
                page(1),
                serde_json::Value::from(vec![commit("me", "chore: old"); 100]).to_string(),
            ),
            (
                page(2),
                serde_json::json!([commit("me", "feat: one (#1)")]).to_string(),
            ),
            graphql(&[1]),
        ]
    }

    fn fetch_offline(args: &[&str], routes: Vec<(String, String)>) -> (Sections, Vec<String>) {
        let cli = Cli::try_parse_from(args).unwrap();
        let (client, fake) = github::fake::client(routes);
        let repo = Repo::parse("o/r").unwrap();
        let outcome = fetch(
            &cli,
            &client,
            &repo,
            "me",
            &mut Some("main".to_string()),
            true,
            false,
        );
        assert!(outcome.issues.is_empty());
        (outcome.sections, fake.requests())
    }

    /// A server holding twelve PRs of mine, `drafts` of them drafts, that pages
    /// five at a time and skips drafts only when `honors_draft` and the search
    /// asks for `draft:false`.
    fn mine_server(
        drafts: &'static [i64],
        honors_draft: bool,
        searches: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) -> impl Fn(&serde_json::Value) -> String + Send + Sync + 'static {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/mine_no_rollup.json")).unwrap();
        move |body| {
            let variables = &body["variables"];
            let q = variables["q"].as_str().unwrap();
            searches.lock().unwrap().push(q.to_string());
            let skip_drafts = honors_draft && q.contains("draft:false");
            let all: Vec<_> = (1..=12_i64)
                .filter(|number| !(skip_drafts && drafts.contains(number)))
                .map(|number| {
                    let mut node = fixture["data"]["search"]["nodes"][0].clone();
                    node["number"] = number.into();
                    node["isDraft"] = drafts.contains(&number).into();
                    node
                })
                .collect();
            let start = variables["after"]
                .as_str()
                .map_or(0, |cursor| cursor.parse().unwrap());
            let end = (start + 5).min(all.len());
            serde_json::json!({ "data": { "search": {
                "pageInfo": { "hasNextPage": end < all.len(), "endCursor": end.to_string() },
                "nodes": &all[start..end],
            }}})
            .to_string()
        }
    }

    #[test]
    fn no_draft_asks_the_search_to_skip_drafts_and_saves_pages() {
        const DRAFTS: &[i64] = &[2, 5, 8, 11];
        let repo = Repo::parse("o/r").unwrap();
        let run = |args: &[&str], honors_draft: bool| {
            let cli = Cli::try_parse_from(args).unwrap();
            let searches = std::sync::Arc::default();
            let (client, fake) = github::fake::client([]);
            fake.set_graphql_responder(mine_server(
                DRAFTS,
                honors_draft,
                std::sync::Arc::clone(&searches),
            ));
            let outcome = fetch(&cli, &client, &repo, "me", &mut None, true, false);
            assert!(outcome.issues.is_empty());
            let numbers: Vec<_> = outcome
                .sections
                .prs
                .unwrap()
                .iter()
                .map(|row| row.number)
                .collect();
            let searches = searches.lock().unwrap().clone();
            (numbers, fake.requests().len(), searches)
        };

        let (all, all_requests, all_searches) = run(&["prowl", "--only", "mine"], true);
        assert_eq!(all.len(), 12);
        assert_eq!(all_requests, 3);
        assert!(all_searches.iter().all(|q| !q.contains("draft")));

        let args = ["prowl", "--only", "mine", "--no-draft"];
        let (ready, requests, searches) = run(&args, true);
        let (filtered_client_side, ignored_requests, _) = run(&args, false);
        assert_eq!(ready, [12, 10, 9, 7, 6, 4, 3, 1]);
        assert_eq!(filtered_client_side, ready);
        assert_eq!(requests, 2);
        assert_eq!(ignored_requests, 3);
        assert!(
            searches.iter().all(|q| q.contains(" draft:false ")),
            "{searches:?}"
        );

        let (combined, combined_requests, combined_searches) =
            run(&["prowl", "--only", "mine,queue", "--no-draft"], true);
        assert_eq!(combined, ready);
        assert_eq!(combined_requests, requests);
        assert_eq!(combined_searches.len(), searches.len());
        assert!(
            combined_searches
                .iter()
                .all(|q| q.contains(" draft:false ")),
            "{combined_searches:?}"
        );
    }

    #[test]
    fn no_draft_keeps_draft_filter_in_combined_watch_pages() {
        const DRAFTS: &[i64] = &[2, 5, 8, 11];
        let cli = Cli::try_parse_from(["prowl", "--no-draft"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let searches = std::sync::Arc::default();
        let (client, fake) = github::fake::client([]);
        let mine = mine_server(DRAFTS, true, std::sync::Arc::clone(&searches));
        fake.set_graphql_responder(move |body| {
            let mut response: serde_json::Value = serde_json::from_str(&mine(body)).unwrap();
            if body["variables"].get("requested").is_some() {
                response["data"]["requested"] = serde_json::json!({ "issueCount": 0, "nodes": [] });
                response["data"]["reviewed"] = serde_json::json!({ "issueCount": 0, "nodes": [] });
                response["data"]["reviewedMerged"] = serde_json::json!({ "nodes": [] });
                response["data"]["mineMerged"] = serde_json::json!({
                    "nodes": [],
                    "pageInfo": { "hasNextPage": false, "endCursor": null },
                });
            }
            response.to_string()
        });

        let outcome = fetch_scheduled(
            &cli,
            &client,
            &repo,
            "me",
            &mut Some("main".into()),
            Due {
                mine: true,
                reviews: true,
                shipments: false,
            },
        );

        assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
        let numbers: Vec<_> = outcome
            .sections
            .prs
            .unwrap()
            .iter()
            .map(|row| row.number)
            .collect();
        assert_eq!(numbers, [12, 10, 9, 7, 6, 4, 3, 1]);
        let searches = searches.lock().unwrap();
        assert_eq!(searches.len(), 2);
        assert_eq!(fake.requests().len(), 2);
        assert!(
            searches.iter().all(|q| q.contains(" draft:false ")),
            "{searches:?}"
        );
    }

    #[test]
    fn mine_partial_graphql_error_keeps_rows_and_warns_without_extra_requests() {
        let cli = Cli::try_parse_from(["prowl", "--only", "mine"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let body = include_str!("../tests/fixtures/mine_no_rollup.json");
        let (client, fake) = github::fake::client([(GRAPHQL.to_string(), body.to_string())]);

        let outcome = fetch(&cli, &client, &repo, "me", &mut None, true, false);

        assert_eq!(fake.requests(), [GRAPHQL]);
        assert_eq!(
            outcome.sections.prs.as_ref().unwrap()[0].number,
            123,
            "usable data must survive the GraphQL error"
        );
        assert!(!outcome.has_errors());
        assert!(
            outcome.status().contains("warning: My PRs partial data"),
            "{}",
            outcome.status()
        );
        let warnings = outcome.warnings();
        let once = render_to_string_with_warnings(
            &outcome.sections,
            &Ui::once(&cli),
            &Changes::default(),
            RenderMessages {
                warnings: &warnings,
                status: &outcome.status(),
            },
            None,
            true,
            Profile::Disabled,
        );
        assert!(
            once.lines()
                .any(|line| line.contains("My open PRs") && line.contains("partial data")),
            "{once}"
        );
        let mut watch = TextBuffer::new(120, 12);
        let mut ui = Ui::once(&cli);
        ui.show_help = false;
        paint_watch_frame_with_warnings(
            &mut watch,
            &outcome.sections,
            &ui,
            &Changes::default(),
            &warnings,
            &outcome.status(),
            None,
            false,
            true,
        );
        let watch = watch.display_with(Profile::Disabled).to_string();
        assert!(
            watch
                .lines()
                .any(|line| line.contains("My open PRs") && line.contains("partial data")),
            "{watch}"
        );
    }

    #[test]
    fn clean_mine_graphql_response_has_no_partial_warning() {
        let cli = Cli::try_parse_from(["prowl", "--only", "mine"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let mut response: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/mine_no_rollup.json")).unwrap();
        response.as_object_mut().unwrap().remove("errors");
        let (client, fake) = github::fake::client([(GRAPHQL.to_string(), response.to_string())]);

        let outcome = fetch(&cli, &client, &repo, "me", &mut None, true, false);

        assert!(outcome.issues.is_empty());
        assert_eq!(fake.requests(), [GRAPHQL]);
        let output = render_to_string_with_warnings(
            &outcome.sections,
            &Ui::once(&cli),
            &Changes::default(),
            RenderMessages {
                warnings: &outcome.warnings(),
                status: &outcome.status(),
            },
            None,
            true,
            Profile::Disabled,
        );
        assert!(!output.contains("partial data"), "{output}");
    }

    #[test]
    fn mine_partial_graphql_error_does_not_hide_a_typed_parse_failure() {
        let cli = Cli::try_parse_from(["prowl", "--only", "mine"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let mut response: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/mine_no_rollup.json")).unwrap();
        response["data"]["search"]
            .as_object_mut()
            .unwrap()
            .remove("pageInfo");
        let (client, fake) = github::fake::client([(GRAPHQL.to_string(), response.to_string())]);

        let outcome = fetch(&cli, &client, &repo, "me", &mut None, true, false);

        assert!(outcome.has_errors());
        assert!(outcome.sections.prs.is_none());
        assert!(outcome.status().contains("unavailable"));
        assert_eq!(fake.requests(), [GRAPHQL]);
    }

    #[test]
    fn combined_request_failure_reports_every_included_section() {
        let cli = Cli::try_parse_from(["prowl"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (client, fake) = github::fake::client(tagged_watch());
        fake.set_response_on_call(
            GRAPHQL,
            1,
            500,
            &[],
            r#"{"message":"injected request failure"}"#,
        );
        let outcome = fetch(
            &cli,
            &client,
            &repo,
            "me",
            &mut Some("main".to_string()),
            true,
            true,
        );
        let requests = fake.requests();
        let posts = requests.iter().filter(|r| r.as_str() == GRAPHQL).count();
        assert_eq!(posts, 1, "{requests:?}");
        assert_eq!(
            outcome
                .issues
                .iter()
                .map(FetchIssue::scope)
                .collect::<Vec<_>>(),
            [
                FetchScope::Reviews,
                FetchScope::ReviewedMerged,
                FetchScope::Queue,
                FetchScope::Mine,
                FetchScope::Merged,
            ]
        );
        assert!(
            outcome
                .issues
                .iter()
                .all(|issue| issue.message.contains("500") && !issue.is_stale())
        );
        assert_eq!(outcome.status().lines().count(), outcome.issues.len());
        assert!(outcome.sections.merged.is_none());
        assert!(outcome.sections.queue.is_none());
        assert!(outcome.sections.prs.is_none());
        assert!(outcome.sections.reviews.is_none());
        assert!(outcome.sections.reviewed_merged.is_none());
        assert!(outcome.sections.commits.is_some());
    }

    #[test]
    fn combined_mine_and_queue_routes_field_errors_independently() {
        for (path, expected_scope) in [
            (
                serde_json::json!(["repository", "mergeQueue"]),
                FetchScope::Queue,
            ),
            (serde_json::json!(["search"]), FetchScope::Mine),
        ] {
            let routes = tagged_watch();
            let (_, body) = routes.iter().find(|(route, _)| route == GRAPHQL).unwrap();
            let mut response: serde_json::Value = serde_json::from_str(body).unwrap();
            response["errors"] = serde_json::json!([{
                "message": "injected field error",
                "path": path
            }]);
            match expected_scope {
                FetchScope::Queue => {
                    response["data"]["repository"]["mergeQueue"] = serde_json::Value::Null;
                }
                FetchScope::Mine => response["data"]["search"] = serde_json::Value::Null,
                _ => unreachable!(),
            }
            let (client, fake) = github::fake::client(routes);
            fake.set_response_on_call(GRAPHQL, 1, 200, &[], &response.to_string());

            let outcome = fetch(
                &Cli::try_parse_from(["prowl"]).unwrap(),
                &client,
                &Repo::parse("o/r").unwrap(),
                "me",
                &mut Some("main".to_string()),
                true,
                true,
            );

            assert_eq!(outcome.issues.len(), 1);
            assert_eq!(outcome.issues[0].scope(), expected_scope);
            assert!(outcome.issues[0].message.contains("injected field error"));
            assert_eq!(
                outcome.sections.queue.is_some(),
                expected_scope != FetchScope::Queue
            );
            assert_eq!(
                outcome.sections.prs.is_some(),
                expected_scope != FetchScope::Mine
            );
            assert!(outcome.sections.merged.is_some());
            assert!(outcome.sections.reviews.is_some());
            assert!(outcome.sections.reviewed_merged.is_some());
            assert_eq!(
                fake.requests()
                    .iter()
                    .filter(|request| request.as_str() == GRAPHQL)
                    .count(),
                1
            );
        }
    }

    #[test]
    fn combined_mine_and_queue_reports_both_field_errors() {
        let routes = tagged_watch();
        let (_, body) = routes.iter().find(|(route, _)| route == GRAPHQL).unwrap();
        let mut response: serde_json::Value = serde_json::from_str(body).unwrap();
        response["errors"] = serde_json::json!([
            {
                "message": "Mine field failed",
                "path": ["search"]
            },
            {
                "message": "Queue field failed",
                "path": ["repository", "mergeQueue"]
            }
        ]);
        response["data"]["search"] = serde_json::Value::Null;
        response["data"]["repository"]["mergeQueue"] = serde_json::Value::Null;
        let (client, fake) = github::fake::client(routes);
        fake.set_response_on_call(GRAPHQL, 1, 200, &[], &response.to_string());

        let outcome = fetch(
            &Cli::try_parse_from(["prowl"]).unwrap(),
            &client,
            &Repo::parse("o/r").unwrap(),
            "me",
            &mut Some("main".to_string()),
            true,
            true,
        );

        assert_eq!(
            outcome
                .issues
                .iter()
                .map(FetchIssue::scope)
                .collect::<Vec<_>>(),
            [FetchScope::Queue, FetchScope::Mine]
        );
        assert!(
            outcome.issues[0].message.contains("Queue field failed"),
            "{}",
            outcome.issues[0].message
        );
        assert!(
            outcome.issues[1].message.contains("Mine field failed"),
            "{}",
            outcome.issues[1].message
        );
        assert!(outcome.sections.queue.is_none());
        assert!(outcome.sections.prs.is_none());
        assert!(outcome.sections.merged.is_some());
        assert!(outcome.sections.reviews.is_some());
        assert!(outcome.sections.reviewed_merged.is_some());
        assert_eq!(
            fake.requests()
                .iter()
                .filter(|request| request.as_str() == GRAPHQL)
                .count(),
            1
        );
    }

    #[test]
    fn combined_watch_honors_only_mine_without_fetching_queue_rows() {
        let cli = Cli::try_parse_from(["prowl", "--only", "mine"]).unwrap();
        let (client, fake) = github::fake::client(tagged_watch());
        let outcome = fetch(
            &cli,
            &client,
            &Repo::parse("o/r").unwrap(),
            "me",
            &mut Some("main".to_string()),
            true,
            true,
        );

        assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
        assert!(outcome.sections.prs.is_some());
        assert!(outcome.sections.queue.is_none());
        assert!(outcome.sections.merged.is_none());
        assert_eq!(
            fake.requests()
                .iter()
                .filter(|request| request.as_str() == GRAPHQL)
                .count(),
            1
        );
    }

    #[test]
    fn combined_watch_with_only_queue_sends_one_request_without_mine() {
        for only in ["queue", "queue,shipments"] {
            for active in [View::Mine, View::Reviews] {
                let cli = Cli::try_parse_from(["prowl", "--only", only]).unwrap();
                let repo = Repo::parse("o/r").unwrap();
                let routes = tagged_watch();
                let graphql = routes
                    .iter()
                    .find(|(route, _)| route == GRAPHQL)
                    .unwrap()
                    .1
                    .clone();
                let (client, fake) = github::fake::client(routes);
                let variables = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let seen = std::sync::Arc::clone(&variables);
                fake.set_graphql_responder(move |body| {
                    seen.lock().unwrap().push(body["variables"].clone());
                    graphql.clone()
                });
                let start = timefmt::parse_ts("2026-01-10T12:00:00Z").unwrap();
                let mut schedule = Schedule::default();
                let mut branch = Some("main".to_string());
                let mut posts = Vec::new();

                for tick in 0..6 {
                    let due = schedule.next(active, false, cli.show_shipments());
                    let sent = fake.requests().len();
                    let outcome = fetch_scheduled(&cli, &client, &repo, "me", &mut branch, due);
                    posts.push(shipment_request_counts(&fake.requests()[sent..]).1);
                    assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
                    assert_eq!(outcome.sections.queue.is_some(), due.mine);
                    assert_eq!(outcome.sections.reviews.is_some(), due.reviews);
                    assert_eq!(outcome.sections.reviewed_merged.is_some(), due.reviews);
                    assert!(outcome.sections.prs.is_none());
                    assert!(outcome.sections.merged.is_none());
                    schedule.record(
                        due,
                        &outcome.issues,
                        start + chrono::TimeDelta::minutes(5 * tick),
                        outcome.shipment_scan,
                        outcome.has_fresh_mine_data(),
                    );
                }

                println!("QUEUE_WATCH only={only} active={active:?} POST={posts:?}");
                assert_eq!(posts, [1; 6], "{only}, {active:?}");
                let variables = variables.lock().unwrap();
                assert_eq!(variables.len(), 6);
                for tick in [0, 2, 4] {
                    assert_eq!(variables[tick]["includeMine"], false);
                    assert_eq!(variables[tick]["includeMineMerged"], false);
                    assert_eq!(variables[tick]["includeQueue"], true);
                    assert_eq!(variables[tick]["includeDefaultBranchRef"], true);
                    assert!(variables[tick].get("requested").is_some());
                }
            }
        }
    }

    #[test]
    fn combined_watch_with_only_queue_scopes_errors_to_their_sections() {
        let cli = Cli::try_parse_from(["prowl", "--only", "queue"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        for scope in [FetchScope::Reviews, FetchScope::Queue] {
            let routes = tagged_watch();
            let (_, body) = routes.iter().find(|(route, _)| route == GRAPHQL).unwrap();
            let mut response: serde_json::Value = serde_json::from_str(body).unwrap();
            let path = if scope == FetchScope::Reviews {
                response["data"]["repository"]["mergeQueue"] = serde_json::json!({
                    "entries": { "nodes": [{
                        "position": 1,
                        "pullRequest": {
                            "number": 4,
                            "title": "Queued PR",
                            "url": "https://github.com/o/r/pull/4"
                        }
                    }] }
                });
                serde_json::json!(["requested", "nodes", 0, "title"])
            } else {
                serde_json::json!(["repository", "mergeQueue"])
            };
            response["errors"] = serde_json::json!([{
                "message": "injected alias error",
                "path": path
            }]);
            let (client, fake) = github::fake::client(routes);
            fake.set_response_on_call(GRAPHQL, 1, 200, &[], &response.to_string());

            let outcome = fetch(&cli, &client, &repo, "me", &mut None, true, true);
            assert_eq!(outcome.issues.len(), 1, "{:?}", outcome.issues);
            assert_eq!(outcome.issues[0].scope(), scope);
            assert_eq!(outcome.issues[0].is_warning(), scope == FetchScope::Reviews);
            assert!(outcome.issues[0].message.contains("injected alias error"));
            assert_eq!(
                outcome.sections.queue.as_ref().map(Vec::len),
                (scope != FetchScope::Queue).then_some(1)
            );
            assert_eq!(outcome.sections.reviews.as_ref().unwrap().len(), 3);
            assert_eq!(outcome.sections.reviewed_merged.as_ref().unwrap().len(), 3);
            assert_eq!(fake.requests(), [GRAPHQL]);
        }

        let (client, fake) = github::fake::client(tagged_watch());
        fake.set_response_on_call(GRAPHQL, 1, 502, &[], "bad gateway");
        let outcome = fetch(&cli, &client, &repo, "me", &mut None, true, true);

        let scopes: Vec<_> = outcome.issues.iter().map(FetchIssue::scope).collect();
        assert_eq!(scopes.len(), 3, "{scopes:?}");
        for scope in [
            FetchScope::Queue,
            FetchScope::Reviews,
            FetchScope::ReviewedMerged,
        ] {
            assert!(scopes.contains(&scope), "{scopes:?}");
        }
        assert!(outcome.issues.iter().all(FetchIssue::is_error));
        assert!(outcome.sections.queue.is_none());
        assert!(outcome.sections.reviews.is_none());
        assert!(outcome.sections.reviewed_merged.is_none());
        assert_eq!(fake.requests(), [GRAPHQL]);
    }

    #[test]
    fn combined_watch_with_only_queue_preserves_required_checks() {
        for required_only in [false, true] {
            let mut cli = Cli::try_parse_from(["prowl", "--only", "queue"]).unwrap();
            cli.required = required_only;
            let (client, fake) =
                github::fake::client([required_rules_graphql("ref-1", &["test", "lint"])]);
            let outcome = fetch(
                &cli,
                &client,
                &Repo::parse("o/r").unwrap(),
                "me",
                &mut None,
                true,
                true,
            );

            assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
            let queue = outcome.sections.queue.unwrap();
            assert_eq!(queue.len(), 1);
            assert_eq!(
                queue[0].checks,
                status::Checks {
                    fail: u64::from(!required_only),
                    running: 1,
                    pass: 1,
                }
            );
            assert_eq!(queue[0].missing_required_checks, 1);
            assert_eq!(
                queue[0].build_started_at.as_deref(),
                Some(if required_only {
                    "2026-08-28T10:00:00Z"
                } else {
                    "2026-08-28T09:00:00Z"
                })
            );
            assert!(outcome.sections.reviews.is_some());
            assert_eq!(fake.requests(), [GRAPHQL, GRAPHQL]);
        }
    }

    #[test]
    fn combined_mine_and_queue_keep_data_with_partial_field_errors() {
        for scope in [FetchScope::Mine, FetchScope::Queue] {
            let routes = tagged_watch();
            let (_, body) = routes.iter().find(|(route, _)| route == GRAPHQL).unwrap();
            let mut response: serde_json::Value = serde_json::from_str(body).unwrap();
            let path = match scope {
                FetchScope::Mine => {
                    response["data"]["search"]["nodes"][0]["reviewDecision"] =
                        serde_json::Value::Null;
                    serde_json::json!(["search", "nodes", 0, "reviewDecision"])
                }
                FetchScope::Queue => {
                    response["data"]["repository"]["mergeQueue"] = serde_json::json!({
                        "nextEntryEstimatedTimeToMerge": null,
                        "entries": { "nodes": [{
                            "position": 1,
                            "enqueuedAt": "2026-01-01T00:00:00Z",
                            "headCommit": null,
                            "pullRequest": {
                                "number": 42,
                                "title": "Queued PR",
                                "url": "https://github.com/o/r/pull/42"
                            }
                        }]}
                    });
                    serde_json::json!(["repository", "mergeQueue", "nextEntryEstimatedTimeToMerge"])
                }
                _ => unreachable!(),
            };
            response["errors"] = serde_json::json!([{
                "message": "injected partial field error",
                "path": path
            }]);
            let (client, fake) = github::fake::client(routes);
            fake.set_response_on_call(GRAPHQL, 1, 200, &[], &response.to_string());

            let outcome = fetch(
                &Cli::try_parse_from(["prowl"]).unwrap(),
                &client,
                &Repo::parse("o/r").unwrap(),
                "me",
                &mut Some("main".to_string()),
                true,
                true,
            );

            assert_eq!(outcome.issues.len(), 1);
            assert_eq!(outcome.issues[0].scope(), scope);
            assert!(outcome.issues[0].is_warning());
            assert!(!outcome.issues[0].is_stale());
            assert!(
                outcome.issues[0]
                    .message
                    .contains("injected partial field error"),
                "{}",
                outcome.issues[0].message
            );
            match scope {
                FetchScope::Mine => assert_eq!(outcome.sections.prs.as_ref().unwrap().len(), 3),
                FetchScope::Queue => {
                    assert_eq!(outcome.sections.queue.as_ref().unwrap().len(), 1);
                }
                _ => unreachable!(),
            }
            assert_eq!(
                fake.requests()
                    .iter()
                    .filter(|request| request.as_str() == GRAPHQL)
                    .count(),
                1
            );
        }
    }

    #[test]
    fn cold_shipment_failure_is_reported_without_empty_stats() {
        let cli = Cli::try_parse_from(["prowl", "--only", "shipments"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (client, fake) = github::fake::client(tagged());
        fake.set_response(
            RELEASES,
            500,
            &[],
            r#"{"message":"injected release failure"}"#,
        );

        let outcome = fetch(
            &cli,
            &client,
            &repo,
            "me",
            &mut Some("main".to_string()),
            true,
            false,
        );

        assert_eq!(
            outcome.sections.commits,
            Some(commits::CommitStats::Unavailable)
        );
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].scope(), FetchScope::Shipments);
        assert!(outcome.status().contains("My Shipments unavailable"));
    }

    #[test]
    fn hidden_release_failure_is_reported_without_hiding_merged_rows() {
        let cli = Cli::try_parse_from(["prowl", "--only", "merged"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (client, fake) = github::fake::client(tagged());
        fake.set_response(
            RELEASES,
            500,
            &[],
            r#"{"message":"injected release failure"}"#,
        );

        let outcome = fetch(
            &cli,
            &client,
            &repo,
            "me",
            &mut Some("main".to_string()),
            true,
            false,
        );

        assert_eq!(fake.requests(), [GRAPHQL, RELEASES]);
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].scope(), FetchScope::ReleaseMetadata);
        assert!(
            outcome
                .status()
                .contains("Merged release metadata unavailable")
        );
        assert_eq!(
            shipped(&outcome.sections),
            [(3, None), (2, None), (1, None)]
        );
        let rows = outcome.sections.merged.as_ref().unwrap();
        assert!(
            rows.iter()
                .all(|row| row.release == merged::ReleaseStatus::Unknown)
        );
        let table = merged::to_table(rows, true, &HashSet::new(), false);
        assert!(table.rows.iter().all(|row| row[4].text == "?"));
    }

    #[test]
    fn partial_release_failure_keeps_successes_and_marks_unknown_rows() {
        let cli = Cli::try_parse_from(["prowl"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (client, fake) = github::fake::client(tagged_watch());
        fake.set_response(
            "GET /repos/o/r/compare/v1...v2",
            500,
            &[],
            r#"{"message":"injected release failure"}"#,
        );

        let outcome = fetch(
            &cli,
            &client,
            &repo,
            "me",
            &mut Some("main".to_string()),
            true,
            true,
        );

        let Some(commits::CommitStats::Available { releases, .. }) =
            outcome.sections.commits.as_ref()
        else {
            panic!("expected available commit stats");
        };
        assert_eq!(
            releases
                .iter()
                .map(|release| release.count.is_some())
                .collect::<Vec<_>>(),
            [false, true]
        );
        assert_eq!(
            shipped(&outcome.sections),
            [(3, None), (2, None), (1, Some("v1".into()))]
        );
        assert!(outcome.status().contains("My Shipments unavailable"));
        assert!(!outcome.status().contains("My Shipments stale"));
        assert!(outcome.status().contains("Merged release metadata stale"));
        let rows = outcome.sections.merged.as_ref().unwrap();
        assert_eq!(rows[0].release, merged::ReleaseStatus::Unknown);
        assert_eq!(rows[1].release, merged::ReleaseStatus::Unknown);
        assert!(rows[2].release.shipped().is_some());
        let table = merged::to_table(rows, true, &HashSet::new(), false);
        assert_eq!(table.rows[0][4].text, "?");
        assert_eq!(table.rows[1][4].text, "?");
        assert_eq!(table.rows[2][4].text, "v1");
        assert!(
            !outcome.issues.is_empty(),
            "partial outcomes must not be cached"
        );
        assert!(
            fake.requests()
                .contains(&"GET /repos/o/r/commits?sha=v1&author=me&per_page=100&page=1".into())
        );
    }

    #[test]
    fn capped_release_range_is_successful_across_watch_refreshes_and_once() {
        const CAPPED: &str = r#"{"total_commits":300,"commits":[{"author":{"login":"me"},"commit":{"message":"feat: two (#2)"}}]}"#;
        const REQUESTS: [&str; 5] = [
            RELEASES,
            "GET /repos/o/r/compare/v2...main",
            "GET /repos/o/r/compare/v1...v2",
            "GET /repos/o/r/commits?sha=v1&author=me&per_page=100&page=1",
            GRAPHQL,
        ];
        let cli = Cli::try_parse_from(["prowl"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (client, fake) = github::fake::client(tagged_watch());
        fake.set_response("GET /repos/o/r/compare/v1...v2", 200, &[], CAPPED);
        let mut branch = Some("main".to_string());

        for _ in 0..2 {
            let outcome = fetch(&cli, &client, &repo, "me", &mut branch, true, true);

            assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
            assert!(!outcome.has_errors());
            let Some(commits::CommitStats::Available { releases, .. }) =
                outcome.sections.commits.as_ref()
            else {
                panic!("expected available commit stats");
            };
            assert_eq!(
                releases[0].count,
                Some(commits::Count {
                    mine: 1,
                    capped: true,
                })
            );
            assert_eq!(
                shipped(&outcome.sections),
                [(3, None), (2, Some("v2".into())), (1, Some("v1".into()))]
            );
            let rows = outcome.sections.merged.as_ref().unwrap();
            assert_eq!(rows[0].release, merged::ReleaseStatus::Unknown);
            let table = merged::to_table(rows, true, &HashSet::new(), false);
            assert_eq!(table.rows[0][4].text, "?");
        }

        assert_eq!(
            fake.requests(),
            REQUESTS
                .into_iter()
                .chain(REQUESTS)
                .map(str::to_string)
                .collect::<Vec<_>>()
        );

        let (client, fake) = github::fake::client(tagged_watch());
        fake.set_response("GET /repos/o/r/compare/v1...v2", 200, &[], CAPPED);
        let outcome = fetch(
            &cli,
            &client,
            &repo,
            "me",
            &mut Some("main".to_string()),
            true,
            false,
        );
        assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
        assert!(!outcome.has_errors());
    }

    #[test]
    fn hidden_release_range_failure_keeps_known_annotations_and_marks_unknown_rows() {
        let cli = Cli::try_parse_from(["prowl", "--only", "merged"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (client, fake) = github::fake::client(tagged());
        fake.set_response(
            "GET /repos/o/r/compare/v1...v2",
            500,
            &[],
            r#"{"message":"injected release failure"}"#,
        );

        let outcome = fetch(
            &cli,
            &client,
            &repo,
            "me",
            &mut Some("main".to_string()),
            true,
            false,
        );

        assert_eq!(
            fake.requests(),
            [
                GRAPHQL,
                RELEASES,
                "GET /repos/o/r/compare/v1...v2",
                "GET /repos/o/r/commits?sha=v1&author=me&per_page=100&page=1",
            ]
        );
        assert!(outcome.status().contains("Merged release metadata stale"));
        let rows = outcome.sections.merged.as_ref().unwrap();
        assert_eq!(rows[0].release, merged::ReleaseStatus::Unknown);
        assert_eq!(rows[1].release, merged::ReleaseStatus::Unknown);
        assert_eq!(rows[2].release.shipped().unwrap().tag, "v1");
    }

    #[test]
    fn failed_refresh_keeps_stale_sections_and_updates_successful_ones() {
        let cli = Cli::try_parse_from(["prowl"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (client, _) = github::fake::client(tagged_watch());
        let mut branch = Some("main".to_string());
        let baseline = fetch(&cli, &client, &repo, "me", &mut branch, true, true);
        assert!(baseline.issues.is_empty());
        let mut previous = baseline.sections;
        previous.queue_next_eta = Some(42);
        previous.reviews_total = Some(154);
        for row in previous.prs.as_mut().unwrap() {
            row.title = "old snapshot".to_string();
        }
        let previous_merged = serde_json::to_value(&previous.merged).unwrap();

        let (client, fake) = github::fake::client(tagged_watch());
        fake.set_response_on_call(
            GRAPHQL,
            1,
            500,
            &[],
            r#"{"message":"injected combined request failure"}"#,
        );
        let current =
            fetch(&cli, &client, &repo, "me", &mut branch, true, true).reconcile(Some(previous));

        assert_eq!(current.issues.len(), 5);
        assert_eq!(
            current
                .issues
                .iter()
                .map(FetchIssue::scope)
                .collect::<Vec<_>>(),
            [
                FetchScope::Reviews,
                FetchScope::ReviewedMerged,
                FetchScope::Queue,
                FetchScope::Mine,
                FetchScope::Merged,
            ]
        );
        assert!(current.issues.iter().all(FetchIssue::is_stale));
        assert!(current.sections.merged.is_some());
        assert_eq!(current.sections.queue_next_eta, Some(42));
        assert_eq!(current.sections.reviews_total, Some(154));
        assert!(
            current
                .sections
                .prs
                .as_ref()
                .unwrap()
                .iter()
                .all(|row| row.title == "old snapshot"),
            "the combined request failure must retain the previous My PRs data"
        );
        assert!(current.sections.reviews.is_some());
        assert!(current.sections.reviewed_merged.is_some());
        assert!(current.status().contains("Merge Queue stale"));
        assert!(current.status().contains("My PRs stale"));
        assert!(current.status().contains("My Merged PRs stale"));
        assert!(current.status().contains("Reviews stale"));
        assert!(current.status().contains("Reviewed & merged stale"));
        assert_eq!(
            serde_json::to_value(&current.sections.merged).unwrap(),
            previous_merged
        );
    }

    #[test]
    fn shipment_failure_keeps_available_stats_and_release_annotations() {
        let cli = Cli::try_parse_from(["prowl"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (client, _) = github::fake::client(tagged_watch());
        let mut branch = Some("main".to_string());
        let baseline = fetch(&cli, &client, &repo, "me", &mut branch, true, true);
        assert!(baseline.issues.is_empty());
        let previous = baseline.sections;
        let shipped_before = shipped(&previous);

        let (client, fake) = github::fake::client(tagged_watch());
        fake.set_response(
            RELEASES,
            500,
            &[],
            r#"{"message":"injected release failure"}"#,
        );
        let current =
            fetch(&cli, &client, &repo, "me", &mut branch, true, true).reconcile(Some(previous));

        assert_eq!(current.issues.len(), 2);
        assert!(current.issues.iter().all(FetchIssue::is_stale));
        assert!(
            current
                .sections
                .commits
                .as_ref()
                .is_some_and(commits::CommitStats::is_available),
            "successful shipment data must be retained"
        );
        assert_eq!(shipped(&current.sections), shipped_before);
        assert_eq!(current.status().lines().count(), 2);
    }

    const UPCOMING: &str = "GET /repos/o/r/compare/v2...main";
    const V2: &str = "GET /repos/o/r/compare/v1...v2";
    const V1: &str = "GET /repos/o/r/commits?sha=v1&author=me&per_page=100&page=1";

    fn limit_core(fake: &github::fake::Fake, request: &str) {
        let reset = (chrono::Utc::now() + chrono::TimeDelta::hours(1))
            .timestamp()
            .to_string();
        fake.set_response(
            request,
            403,
            &[
                ("x-ratelimit-resource", "core"),
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-reset", &reset),
            ],
            r#"{"message":"API rate limit exceeded"}"#,
        );
    }

    /// One watch refresh of `--only shipments` merged over the previous one.
    fn refresh_shipments(client: &Client, previous: Option<Sections>) -> FetchOutcome {
        let cli = Cli::try_parse_from(["prowl", "--only", "shipments"]).unwrap();
        let due = Due {
            mine: true,
            reviews: false,
            shipments: true,
        };
        fetch_scheduled(
            &cli,
            client,
            &Repo::parse("o/r").unwrap(),
            "me",
            &mut Some("main".to_string()),
            due,
        )
        .merge(previous, Vec::new(), due)
    }

    fn bucket_counts(sections: &Sections) -> (Option<usize>, Vec<Option<usize>>) {
        let Some(commits::CommitStats::Available { upcoming, releases }) =
            sections.commits.as_ref()
        else {
            panic!("expected available commit stats");
        };
        (
            upcoming.as_ref().map(|bucket| bucket.count.mine),
            releases
                .iter()
                .map(|release| release.count.map(|count| count.mine))
                .collect(),
        )
    }

    fn new_requests(fake: &github::fake::Fake, sent: usize) -> Vec<String> {
        fake.requests()[sent..].to_vec()
    }

    #[test]
    fn rate_limit_midway_keeps_previous_buckets() {
        let (client, fake) = github::fake::client(tagged_watch());
        let baseline = refresh_shipments(&client, None);
        assert!(baseline.issues.is_empty());
        assert_eq!(
            bucket_counts(&baseline.sections),
            (Some(1), vec![Some(1); 2])
        );
        assert_eq!(fake.requests(), [RELEASES, UPCOMING, V2, V1]);

        limit_core(&fake, UPCOMING);
        let sent = fake.requests().len();
        let limited = refresh_shipments(&client, Some(baseline.sections));
        assert_eq!(new_requests(&fake, sent), [RELEASES, UPCOMING]);
        assert_eq!(
            bucket_counts(&limited.sections),
            (Some(1), vec![Some(1); 2])
        );
        assert_eq!(limited.issues.len(), 3);
        assert!(limited.issues.iter().all(FetchIssue::is_stale));
        assert!(limited.status().contains("My Shipments upcoming stale"));
        assert!(limited.status().contains("My Shipments stale: v2"));

        let sent = fake.requests().len();
        let cooldown = refresh_shipments(&client, Some(limited.sections));
        assert_eq!(fake.requests().len(), sent);
        assert_eq!(
            bucket_counts(&cooldown.sections),
            (Some(1), vec![Some(1); 2])
        );
        assert!(cooldown.issues.iter().all(FetchIssue::is_stale));
    }

    #[test]
    fn cached_start_with_midway_limit_keeps_cached_buckets() {
        let (client, _) = github::fake::client(tagged_watch());
        let cached = refresh_shipments(&client, None).sections;

        let (client, fake) = github::fake::client(tagged_watch());
        limit_core(&fake, UPCOMING);
        let outcome = refresh_shipments(&client, Some(cached));

        assert_eq!(fake.requests(), [RELEASES, UPCOMING]);
        assert_eq!(
            bucket_counts(&outcome.sections),
            (Some(1), vec![Some(1); 2])
        );
        assert!(outcome.issues.iter().all(FetchIssue::is_stale));
    }

    #[test]
    fn failed_release_range_keeps_only_its_previous_count() {
        let (client, fake) = github::fake::client(tagged_watch());
        let baseline = refresh_shipments(&client, None);
        fake.set_response(
            UPCOMING,
            200,
            &[],
            &serde_json::json!({ "total_commits": 2, "commits": [
                commit("me", "feat: three (#3)"),
                commit("me", "feat: four (#4)"),
            ]})
            .to_string(),
        );
        fake.set_response(V2, 502, &[], r#"{"message":"bad gateway"}"#);
        fake.set_response(
            V1,
            200,
            &[],
            &serde_json::json!([commit("me", "feat: one (#1)"), commit("me", "chore: init")])
                .to_string(),
        );

        let sent = fake.requests().len();
        let outcome = refresh_shipments(&client, Some(baseline.sections));

        assert_eq!(new_requests(&fake, sent), [RELEASES, UPCOMING, V2, V1]);
        assert_eq!(
            bucket_counts(&outcome.sections),
            (Some(2), vec![Some(1), Some(2)])
        );
        assert_eq!(outcome.issues.len(), 1);
        assert!(outcome.issues[0].is_stale());
        assert!(outcome.status().contains("My Shipments stale: v2"));
    }

    #[test]
    fn cold_start_with_midway_limit_is_unavailable_not_stale() {
        let (client, fake) = github::fake::client(tagged_watch());
        limit_core(&fake, UPCOMING);
        let outcome = refresh_shipments(&client, None);

        assert_eq!(fake.requests(), [RELEASES, UPCOMING]);
        assert_eq!(bucket_counts(&outcome.sections), (None, vec![None; 2]));
        assert!(outcome.has_errors());
        assert!(outcome.status().contains("My Shipments unavailable"));
        assert!(!outcome.status().contains("stale"), "{}", outcome.status());

        let cooldown = refresh_shipments(&client, Some(outcome.sections));
        assert_eq!(fake.requests(), [RELEASES, UPCOMING]);
        assert_eq!(bucket_counts(&cooldown.sections), (None, vec![None; 2]));
        assert!(cooldown.status().contains("My Shipments unavailable"));
        assert!(
            !cooldown.status().contains("stale"),
            "{}",
            cooldown.status()
        );
    }

    #[test]
    fn upcoming_is_kept_only_for_the_same_compare_url() {
        let (client, fake) = github::fake::client(tagged_watch());
        let baseline = refresh_shipments(&client, None);
        let releases = serde_json::json!([release("v3"), release("v2"), release("v1")]);
        fake.set_response(RELEASES, 200, &[], &releases.to_string());
        limit_core(&fake, "GET /repos/o/r/compare/v3...main");

        let sent = fake.requests().len();
        let outcome = refresh_shipments(&client, Some(baseline.sections));

        assert_eq!(
            new_requests(&fake, sent),
            [RELEASES, "GET /repos/o/r/compare/v3...main"]
        );
        assert_eq!(bucket_counts(&outcome.sections), (None, vec![None; 3]));
        assert!(!outcome.status().contains("stale"), "{}", outcome.status());
        assert!(
            outcome
                .status()
                .contains("My Shipments upcoming unavailable")
        );
    }

    #[test]
    fn changed_tag_list_does_not_reuse_previous_counts() {
        let (client, fake) = github::fake::client(tagged_watch());
        let baseline = refresh_shipments(&client, None);
        let releases = serde_json::json!([release("v2"), release("v1.5")]);
        fake.set_response(RELEASES, 200, &[], &releases.to_string());
        fake.set_response(
            "GET /repos/o/r/compare/v1.5...v2",
            502,
            &[],
            r#"{"message":"bad gateway"}"#,
        );
        fake.set_response(
            "GET /repos/o/r/commits?sha=v1.5&author=me&per_page=100&page=1",
            200,
            &[],
            &serde_json::json!([commit("me", "feat: one (#1)")]).to_string(),
        );

        let outcome = refresh_shipments(&client, Some(baseline.sections));

        assert_eq!(
            bucket_counts(&outcome.sections),
            (Some(1), vec![None, Some(1)])
        );
        assert_eq!(outcome.issues.len(), 1);
        assert!(!outcome.issues[0].is_stale());
        assert!(outcome.status().contains("My Shipments unavailable: v2"));
    }

    #[test]
    fn failed_default_branch_lookup_does_not_keep_the_upcoming_bucket() {
        let (client, fake) = github::fake::client(tagged_watch());
        let cached = refresh_shipments(&client, None).sections;
        assert_eq!(bucket_counts(&cached), (Some(1), vec![Some(1); 2]));
        fake.set_response(
            "GET /repos/o/r",
            500,
            &[],
            r#"{"message":"temporary failure"}"#,
        );

        let cli = Cli::try_parse_from(["prowl", "--only", "shipments"]).unwrap();
        let due = Due {
            mine: true,
            reviews: false,
            shipments: true,
        };
        let outcome = fetch_scheduled(
            &cli,
            &client,
            &Repo::parse("o/r").unwrap(),
            "me",
            &mut None,
            due,
        )
        .merge(Some(cached), Vec::new(), due);

        assert_eq!(bucket_counts(&outcome.sections), (None, vec![Some(1); 2]));
        assert!(
            outcome
                .status()
                .contains("My Shipments upcoming unavailable"),
            "{}",
            outcome.status()
        );
        assert!(!outcome.status().contains("stale"), "{}", outcome.status());
    }

    fn shipment_request_counts(requests: &[String]) -> (usize, usize) {
        let gets = requests
            .iter()
            .filter(|request| request.starts_with("GET "))
            .count();
        (gets, requests.len() - gets)
    }

    /// Four watch refreshes through the real schedule, fetch, and merge. The
    /// GraphQL fixture changes on every refresh, so a skipped view must keep the
    /// rows of the refresh that last fetched it.
    #[test]
    fn inactive_view_refreshes_every_second_interval() {
        let cli = Cli::try_parse_from(["prowl"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let start = timefmt::parse_ts("2026-01-10T12:00:00Z").unwrap();
        let fetch_views = |client: &Client, due| {
            let mut branch = Some("main".to_string());
            fetch_scheduled(&cli, client, &repo, "me", &mut branch, due)
        };
        let render = |sections: &Sections, view| {
            render_to_string(
                sections,
                &ui(view),
                &Changes::default(),
                None,
                true,
                Profile::Disabled,
            )
        };
        for active in [View::Mine, View::Reviews] {
            let inactive = active.toggle();
            let (client, fake) = github::fake::client(tagged_watch());
            let mut schedule = Schedule::default();
            let mut last_good = None;
            let mut issues = Vec::new();
            let mut inactive_shown = String::new();
            for (tick, manual, numbers, inactive_due, shipments_due) in [
                (1, false, &[3, 2, 1][..], true, true),
                (2, false, &[2, 1][..], false, false),
                (3, false, &[1][..], true, active == View::Mine),
                (4, true, &[3][..], true, true),
            ] {
                let label = format!("{active:?} active, refresh {tick}");
                let routes = tagged_with_merged(numbers);
                let graphql = &routes.iter().find(|(route, _)| route == GRAPHQL).unwrap().1;
                fake.set_response(GRAPHQL, 200, &[], graphql);
                let (base_client, base_fake) = github::fake::client(routes.clone());
                let base = fetch_views(
                    &base_client,
                    Due {
                        mine: true,
                        reviews: true,
                        shipments: true,
                    },
                );
                let before = shipment_request_counts(&base_fake.requests());

                let sent = fake.requests().len();
                let due = schedule.next(active, manual, true);
                let outcome = fetch_views(&client, due);
                let after = shipment_request_counts(&fake.requests()[sent..]);
                let now = start + chrono::TimeDelta::minutes(5 * tick);
                schedule.record(
                    due,
                    &outcome.issues,
                    now,
                    outcome.shipment_scan,
                    outcome.has_fresh_mine_data(),
                );
                let outcome = outcome.merge(last_good.take(), std::mem::take(&mut issues), due);
                println!(
                    "TICK_COUNTS {label}: before GET={} POST={} after GET={} POST={}",
                    before.0, before.1, after.0, after.1
                );

                assert!(due.includes(active), "{label}: {due:?}");
                assert_eq!(due.includes(inactive), inactive_due, "{label}: {due:?}");
                assert_eq!(before, (4, 1), "{label}");
                assert_eq!(due.shipments, shipments_due, "{label}: {due:?}");
                let expected_posts = usize::from(due.mine || due.reviews);
                let expected_after = (if due.shipments { before.0 } else { 0 }, expected_posts);
                assert_eq!(after, expected_after, "{label}");
                assert!(outcome.issues.is_empty(), "{label}: {:?}", outcome.issues);
                assert_eq!(
                    render(&outcome.sections, active),
                    render(&base.sections, active),
                    "{label}: active view output"
                );

                let sent = fake.requests().len();
                let shown = render(&outcome.sections, inactive);
                assert_eq!(fake.requests().len(), sent, "{label}: Tab requested");
                if inactive_due {
                    assert_eq!(shown, render(&base.sections, inactive), "{label}");
                    assert_eq!(schedule.age_note(inactive, now), None, "{label}");
                } else {
                    assert_eq!(shown, inactive_shown, "{label}: retained rows");
                    assert!(shown.contains("#3"), "{label}: {shown}");
                    assert_eq!(
                        schedule.age_note(inactive, now).as_deref(),
                        Some("updated 5m ago"),
                        "{label}"
                    );
                }
                assert_eq!(schedule.age_note(active, now), None, "{label}");
                inactive_shown = shown;
                last_good = Some(outcome.sections);
                issues = outcome.issues;
            }
            assert!(schedule.next(inactive, false, true).includes(inactive));
        }
    }

    #[test]
    fn skipped_reviews_view_keeps_its_capped_total() {
        let refresh = |reviews_due| {
            let previous = Sections {
                reviews: Some(Vec::new()),
                reviews_total: Some(154),
                ..Sections::EMPTY
            };
            FetchOutcome {
                sections: Sections {
                    reviews: Some(Vec::new()),
                    ..Sections::EMPTY
                },
                issues: Vec::new(),
                shipment_scan: false,
            }
            .merge(
                Some(previous),
                Vec::new(),
                Due {
                    mine: true,
                    reviews: reviews_due,
                    shipments: false,
                },
            )
            .sections
            .reviews_total
        };

        assert_eq!(refresh(false), Some(154));
        assert_eq!(refresh(true), None);
    }

    #[test]
    fn skipped_view_keeps_its_errors_in_fetch_order() {
        let error = anyhow::anyhow!("boom");
        let queue = FetchIssue {
            kind: FetchIssueKind::Error {
                stale: true,
                target: FetchErrorTarget::Queue,
            },
            message: format!("{error:#}"),
        };
        let previous = vec![
            queue,
            FetchIssue::new(FetchErrorTarget::ReviewedMerged, &error),
        ];
        let outcome = FetchOutcome {
            sections: Sections::EMPTY,
            issues: vec![FetchIssue::new(FetchErrorTarget::Reviews, &error)],
            shipment_scan: false,
        }
        .merge(
            None,
            previous,
            Due {
                mine: false,
                reviews: true,
                shipments: false,
            },
        );

        assert_eq!(
            outcome.status(),
            "error: Merge Queue stale: boom\nerror: Reviews unavailable: boom"
        );
    }

    #[test]
    fn failed_view_keeps_its_age_and_is_retried() {
        let start = timefmt::parse_ts("2026-01-10T12:00:00Z").unwrap();
        let at = |tick: i64| start + chrono::TimeDelta::minutes(5 * tick);
        let failed = [FetchIssue::new(
            FetchErrorTarget::ReviewedMerged,
            &anyhow::anyhow!("boom"),
        )];
        let mut schedule = Schedule::default();
        for tick in 1..=2 {
            let due = schedule.next(View::Mine, false, false);
            schedule.record(due, &[], at(tick), false, false);
        }

        let due = schedule.next(View::Mine, false, false);
        assert!(due.reviews, "{due:?}");
        schedule.record(due, &failed, at(3), false, false);

        assert_eq!(
            schedule.age_note(View::Reviews, at(3)).as_deref(),
            Some("updated 10m ago")
        );
        let due = schedule.next(View::Mine, false, false);
        assert!(due.reviews, "retry after the failure: {due:?}");
    }

    #[test]
    fn partial_view_counts_as_fetched() {
        let start = timefmt::parse_ts("2026-01-10T12:00:00Z").unwrap();
        let at = |tick: i64| start + chrono::TimeDelta::minutes(5 * tick);
        let partial = [FetchIssue {
            kind: FetchIssueKind::Warning(FetchScope::ReviewedMerged),
            message: "denied".to_string(),
        }];
        let mut schedule = Schedule::default();
        let due = schedule.next(View::Mine, false, false);
        assert!(due.reviews, "{due:?}");
        schedule.record(due, &partial, at(1), false, false);

        assert_eq!(schedule.age_note(View::Reviews, at(1)), None);
        let due = schedule.next(View::Mine, false, false);
        assert!(!due.reviews, "partial data is not retried: {due:?}");
    }

    #[test]
    fn shipment_scans_retry_until_an_attempt_succeeds() {
        let at = timefmt::parse_ts("2026-01-10T12:00:00Z").unwrap();
        let mut schedule = Schedule::default();

        let due = schedule.next(View::Mine, false, true);
        assert!(due.shipments);
        schedule.record(due, &[], at, false, false);

        let due = schedule.next(View::Mine, false, true);
        assert!(due.shipments, "a skipped scan must stay due");
        let failure = [FetchIssue::new(
            FetchErrorTarget::Shipments(ShipmentFailure::Scan),
            &anyhow::anyhow!("rate limit"),
        )];
        schedule.record(due, &failure, at, true, false);

        assert!(
            schedule.next(View::Mine, false, true).shipments,
            "a failed scan must be retried"
        );
    }

    #[test]
    fn one_shot_renders_each_section_error() {
        let cli = Cli::try_parse_from(["prowl", "--only", "mine"]).unwrap();
        let status = "error: My PRs unavailable: first\nerror: Merge Queue stale: second";
        let output = render_to_string_with_warnings(
            &Sections::EMPTY,
            &Ui::once(&cli),
            &Changes::default(),
            RenderMessages {
                warnings: &[],
                status,
            },
            None,
            true,
            Profile::Disabled,
        );

        assert!(output.contains("error: My PRs unavailable: first"));
        assert!(output.contains("error: Merge Queue stale: second"));
    }

    fn required_rules_graphql(mine_ref: &str, required: &[&str]) -> (String, String) {
        let (_, body) = graphql(&[1]);
        let mut response: serde_json::Value = serde_json::from_str(&body).unwrap();
        let rollup = serde_json::json!({ "contexts": {
            "pageInfo": { "hasNextPage": false, "endCursor": null },
            "checkRunCountsByState": [
                { "state": "SUCCESS", "count": 1 },
                { "state": "FAILURE", "count": 1 }
            ],
            "statusContextCountsByState": [],
            "nodes": [
                {
                    "__typename": "CheckRun", "required": true, "name": "test",
                    "status": "COMPLETED", "conclusion": "SUCCESS",
                    "startedAt": "2026-08-28T10:00:00Z"
                },
                {
                    "__typename": "CheckRun", "required": false, "name": "optional",
                    "status": "COMPLETED", "conclusion": "FAILURE",
                    "startedAt": "2026-08-28T09:00:00Z"
                }
            ]
        } });
        let pr = &mut response["data"]["search"]["nodes"][0];
        pr["baseRef"] = serde_json::json!({ "id": mine_ref });
        pr["commits"] = serde_json::json!({ "nodes": [{ "commit": {
            "id": "PR_HEAD", "statusCheckRollup": rollup
        } }] });
        response["data"]["repository"]["mergeQueue"] = serde_json::json!({
            "entries": { "nodes": [{
                "position": 1,
                "headCommit": { "id": "QUEUE_HEAD", "statusCheckRollup": rollup },
                "pullRequest": {
                    "number": 2, "title": "queued", "url": "https://github.com/o/r/pull/2",
                    "baseRef": { "id": "ref-1" }
                }
            }] }
        });
        response["data"]["repository"]["defaultBranchRef"] = serde_json::json!({
            "id": "ref-1",
            "refUpdateRule": { "requiredStatusCheckContexts": required },
            "rules": {
                "pageInfo": { "hasNextPage": false, "endCursor": null },
                "nodes": []
            }
        });
        response["data"]["r0"] = serde_json::json!({
            "refUpdateRule": { "requiredStatusCheckContexts": required },
            "rules": {
                "pageInfo": { "hasNextPage": false, "endCursor": null },
                "nodes": []
            }
        });
        response["data"]["c0"] = serde_json::json!({ "statusCheckRollup": rollup });
        (GRAPHQL.to_string(), response.to_string())
    }

    fn required_context_memo_graphql(
        mine_ref: &str,
        required: &[&str],
        reported: &[&str],
        pr_head: &str,
        queue_head: &str,
        integration_id: i64,
    ) -> String {
        let (_, body) = required_rules_graphql(mine_ref, required);
        let mut response: serde_json::Value = serde_json::from_str(&body).unwrap();
        let check_runs: Vec<_> = reported
            .iter()
            .map(|name| {
                serde_json::json!({
                    "__typename": "CheckRun",
                    "required": true,
                    "name": name,
                    "status": "COMPLETED",
                    "conclusion": "SUCCESS",
                    "startedAt": "2026-08-28T10:00:00Z"
                })
            })
            .collect();
        response["data"]["c0"]["statusCheckRollup"]["contexts"]["nodes"] =
            serde_json::json!(check_runs);
        response["data"]["search"]["nodes"][0]["commits"]["nodes"][0]["commit"]["id"] =
            serde_json::json!(pr_head);
        response["data"]["repository"]["mergeQueue"]["entries"]["nodes"][0]["headCommit"]["id"] =
            serde_json::json!(queue_head);

        let required_status_checks: Vec<_> = required
            .iter()
            .map(|context| {
                serde_json::json!({
                    "context": context,
                    "integrationId": integration_id
                })
            })
            .collect();
        let rules = serde_json::json!([{
            "parameters": {
                "__typename": "RequiredStatusChecksParameters",
                "requiredStatusChecks": required_status_checks
            }
        }]);
        response["data"]["repository"]["defaultBranchRef"]["rules"]["nodes"] = rules.clone();
        response["data"]["r0"]["rules"]["nodes"] = rules;
        serde_json::to_string(&response).unwrap()
    }

    const CHECK_RUN_COUNTS: &str = "checkRunCountsByState";
    const STATUS_CONTEXT_COUNTS: &str = "statusContextCountsByState";

    fn set_rollup_counts(
        body: &str,
        field: &str,
        pr: Option<&[(&str, u64)]>,
        queue: Option<&[(&str, u64)]>,
    ) -> String {
        let counts = |states: &[(&str, u64)]| {
            let counts: Vec<_> = states
                .iter()
                .map(|(state, count)| serde_json::json!({ "state": state, "count": count }))
                .collect();
            serde_json::json!(counts)
        };
        let mut response: serde_json::Value = serde_json::from_str(body).unwrap();
        if let Some(pr) = pr {
            response["data"]["search"]["nodes"][0]["commits"]["nodes"][0]["commit"]["statusCheckRollup"]
                ["contexts"][field] = counts(pr);
        }
        if let Some(queue) = queue {
            response["data"]["repository"]["mergeQueue"]["entries"]["nodes"][0]["headCommit"]["statusCheckRollup"]
                ["contexts"][field] = counts(queue);
        }
        response.to_string()
    }

    fn assert_context_memo_matches_uncached(
        cli: &Cli,
        body: &str,
        cached: &FetchOutcome,
        want_reviews: bool,
    ) -> usize {
        let repo = Repo::parse("o/r").unwrap();
        let (client, fake) = github::fake::client([]);
        fake.set_response(GRAPHQL, 200, &[], body);
        let outcome = fetch(cli, &client, &repo, "me", &mut None, true, want_reviews);
        assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
        assert_eq!(
            serde_json::to_value(&cached.sections).unwrap(),
            serde_json::to_value(&outcome.sections).unwrap()
        );
        fake.requests().len()
    }

    #[test]
    fn required_rules_follow_the_production_refresh_lifetime() {
        let repo = Repo::parse("o/r").unwrap();
        for (case, mine_ref, per_refresh) in [("shared", "ref-1", 3), ("disjoint", "ref-2", 4)] {
            for required_only in [false, true] {
                let mut cli = Cli::try_parse_from(["prowl", "--only", "mine,queue"]).unwrap();
                cli.required = required_only;
                let mut branch = None;
                let (client, fake) = github::fake::client([]);
                for (index, required) in [&["test", "lint"][..], &["test", "lint", "security"][..]]
                    .into_iter()
                    .enumerate()
                {
                    let refresh = index + 1;
                    let (_, body) = required_rules_graphql(mine_ref, required);
                    fake.set_response(GRAPHQL, 200, &[], &body);
                    let missing = (required.len() - 1) as u64;
                    let expected = status::Checks {
                        fail: u64::from(!required_only),
                        running: missing,
                        pass: 1,
                    };
                    let outcome = fetch(&cli, &client, &repo, "me", &mut branch, true, false);
                    assert!(
                        outcome.issues.is_empty(),
                        "{case}, {required_only}: {:?}",
                        outcome.issues
                    );
                    let sections = outcome.sections;
                    let prs = sections.prs.unwrap();
                    let queue = sections.queue.unwrap();
                    assert_eq!(prs.len(), 1);
                    assert_eq!(queue.len(), 1);
                    assert_eq!(prs[0].checks, expected, "{case}, {required_only}");
                    assert_eq!(queue[0].checks, expected, "{case}, {required_only}");
                    assert_eq!(queue[0].missing_required_checks, missing);
                    assert_eq!(
                        queue[0].build_started_at.as_deref(),
                        Some(if required_only {
                            "2026-08-28T10:00:00Z"
                        } else {
                            "2026-08-28T09:00:00Z"
                        })
                    );
                    let requests = fake.requests();
                    println!(
                        "RULE_REFRESH {case} required={required_only} expected_rules={} refresh={refresh} POST={} checks={:?}",
                        required.len(),
                        requests.len(),
                        prs[0].checks
                    );
                    assert_eq!(requests, vec![GRAPHQL; per_refresh * refresh], "{case}");
                    assert!(branch.is_none());
                }
            }
        }
    }

    #[test]
    fn watch_context_memo_skips_stuck_required_check_with_same_counts() {
        let repo = Repo::parse("o/r").unwrap();
        let cli = Cli::try_parse_from(["prowl", "--only", "mine,queue"]).unwrap();
        for want_reviews in [false, true] {
            for (reported, want_posts) in [
                (&["test"][..], [3, 1, 1, 1]),
                (&["test", "lint"], [3, 1, 1, 1]),
            ] {
                let (client, fake) = github::fake::client([]);
                let body = required_context_memo_graphql(
                    "ref-1",
                    &["test", "lint"],
                    reported,
                    "PR_HEAD",
                    "QUEUE_HEAD",
                    1,
                );
                fake.set_response(GRAPHQL, 200, &[], &body);
                let mut memo = model::RequiredContextMemo::default();
                let mut posts = Vec::new();
                for _ in 0..4 {
                    let before = fake.requests().len();
                    let outcome = fetch_scheduled_with_context_memo(
                        &cli,
                        &client,
                        &repo,
                        "me",
                        &mut None,
                        &mut None,
                        Due {
                            mine: true,
                            reviews: want_reviews,
                            shipments: false,
                        },
                        Some(&mut memo),
                    );
                    assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
                    let missing = u64::from(reported.len() < 2);
                    assert_eq!(
                        outcome.sections.queue.as_ref().unwrap()[0].missing_required_checks,
                        missing
                    );
                    assert_eq!(
                        outcome.sections.prs.as_ref().unwrap()[0].checks.running,
                        missing
                    );
                    posts.push(fake.requests().len() - before);
                }
                println!(
                    "STUCK_REFRESH reviews={want_reviews} reported={reported:?} POST={posts:?}"
                );
                assert_eq!(posts, want_posts);
            }
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn watch_context_memo_skips_only_complete_unchanged_targets() {
        let repo = Repo::parse("o/r").unwrap();
        for (case, initial_ref, cold_posts, warm_posts, want_reviews) in [
            ("shared", "ref-1", 3, 1, false),
            ("disjoint", "ref-2", 4, 2, false),
            ("shared combined views", "ref-1", 3, 1, true),
            ("disjoint combined views", "ref-2", 4, 2, true),
        ] {
            let cli = Cli::try_parse_from(["prowl", "--only", "mine,queue"]).unwrap();
            let (client, fake) = github::fake::client([]);
            let mut memo = model::RequiredContextMemo::default();
            let mut previous_posts = 0;
            let mut refresh =
                |cli: &Cli, body: &str, expected_posts: usize, cold_posts: usize, label: &str| {
                    if expected_posts != 0 {
                        let body = body.to_owned();
                        fake.set_graphql_responder(move |request| {
                            let mut response: serde_json::Value =
                                serde_json::from_str(&body).unwrap();
                            if !request["query"].as_str().unwrap().contains("integrationId") {
                                for check in response["data"]["repository"]["defaultBranchRef"]
                                    ["rules"]["nodes"][0]["parameters"]["requiredStatusChecks"]
                                    .as_array_mut()
                                    .unwrap()
                                {
                                    check.as_object_mut().unwrap().remove("integrationId");
                                }
                            }
                            response.to_string()
                        });
                    }
                    let outcome = fetch_scheduled_with_context_memo(
                        cli,
                        &client,
                        &repo,
                        "me",
                        &mut None,
                        &mut None,
                        Due {
                            mine: expected_posts != 0,
                            reviews: want_reviews && expected_posts != 0,
                            shipments: false,
                        },
                        Some(&mut memo),
                    );
                    assert!(outcome.issues.is_empty(), "{label}: {:?}", outcome.issues);
                    let requests = fake.requests();
                    let request_count = requests.len() - previous_posts;
                    previous_posts = requests.len();
                    println!("MEMO_REFRESH {case} {label} POST={request_count}");
                    assert_eq!(request_count, expected_posts, "{label}");
                    let cold_count = if expected_posts == 0 {
                        0
                    } else {
                        assert_context_memo_matches_uncached(cli, body, &outcome, want_reviews)
                    };
                    assert_eq!(cold_count, cold_posts, "{label}: uncached request count");
                    outcome
                };

            for index in 0..3 {
                let body = required_context_memo_graphql(
                    initial_ref,
                    &["test"],
                    &["test"],
                    "PR_HEAD",
                    "QUEUE_HEAD",
                    1,
                );
                let expected_posts = if index == 0 { cold_posts } else { warm_posts };
                let outcome = refresh(
                    &cli,
                    &body,
                    expected_posts,
                    cold_posts,
                    &format!("steady-{}", index + 1),
                );
                assert_eq!(outcome.sections.prs.as_ref().unwrap()[0].checks.running, 0);
                assert_eq!(
                    outcome.sections.queue.as_ref().unwrap()[0].missing_required_checks,
                    0
                );
                if index == 1 {
                    refresh(&cli, &body, 0, 0, "inactive-view skip");
                    let changed = set_rollup_counts(
                        &body,
                        CHECK_RUN_COUNTS,
                        Some(&[("SUCCESS", 3)]),
                        Some(&[("FAILURE", 3)]),
                    );
                    let outcome = refresh(
                        &cli,
                        &changed,
                        warm_posts,
                        cold_posts,
                        "complete target with changed counts",
                    );
                    assert_eq!(outcome.sections.prs.as_ref().unwrap()[0].checks.running, 0);
                }
            }

            let body = required_context_memo_graphql(
                initial_ref,
                &["test"],
                &["test"],
                "PR_HEAD_NEW",
                "QUEUE_HEAD",
                1,
            );
            refresh(&cli, &body, warm_posts + 1, cold_posts, "new PR head");

            let body = required_context_memo_graphql(
                initial_ref,
                &["test"],
                &["test"],
                "PR_HEAD_NEW",
                "QUEUE_HEAD",
                1,
            );
            let mut response: serde_json::Value = serde_json::from_str(&body).unwrap();
            response["data"]["search"]["nodes"][0]["number"] = serde_json::json!(99);
            refresh(
                &cli,
                &serde_json::to_string(&response).unwrap(),
                warm_posts + 1,
                cold_posts,
                "new PR number",
            );

            let body = required_context_memo_graphql(
                initial_ref,
                &["test"],
                &["test"],
                "PR_HEAD",
                "QUEUE_HEAD",
                1,
            );
            refresh(
                &cli,
                &body,
                warm_posts + 1,
                cold_posts,
                "reappeared PR head",
            );

            let body = required_context_memo_graphql(
                initial_ref,
                &["test"],
                &["test"],
                "PR_HEAD",
                "QUEUE_REBUILD",
                1,
            );
            refresh(&cli, &body, warm_posts + 1, cold_posts, "queue rebuild");

            let body = required_context_memo_graphql(
                "retargeted-ref",
                &["test"],
                &["test"],
                "PR_HEAD",
                "QUEUE_REBUILD",
                1,
            );
            refresh(&cli, &body, 3, 4, "base retarget");

            let body = required_context_memo_graphql(
                "retargeted-ref",
                &["test", "lint"],
                &["test", "lint"],
                "PR_HEAD",
                "QUEUE_REBUILD",
                1,
            );
            refresh(&cli, &body, 4, 4, "added required context");

            let body = required_context_memo_graphql(
                "retargeted-ref",
                &["test", "lint"],
                &["test", "lint"],
                "PR_HEAD",
                "QUEUE_REBUILD",
                2,
            );
            refresh(&cli, &body, 4, 4, "changed integration");

            let body = required_context_memo_graphql(
                "retargeted-ref",
                &["test", "lint"],
                &["test"],
                "PR_HEAD_MISSING",
                "QUEUE_MISSING",
                2,
            );
            let missing = refresh(&cli, &body, 4, 4, "missing required context");
            assert_eq!(missing.sections.prs.as_ref().unwrap()[0].checks.running, 1);
            let assert_missing = |outcome: &FetchOutcome, missing: u64| {
                assert_eq!(
                    outcome.sections.prs.as_ref().unwrap()[0].checks.running,
                    missing
                );
                assert_eq!(
                    outcome.sections.queue.as_ref().unwrap()[0].missing_required_checks,
                    missing
                );
            };
            let outcome = refresh(&cli, &body, 2, 4, "missing context with same counts");
            assert_missing(&outcome, 1);
            let outcome = refresh(&cli, &body, 2, 4, "missing context with same counts again");
            assert_missing(&outcome, 1);

            let reordered = set_rollup_counts(
                &body,
                CHECK_RUN_COUNTS,
                Some(&[("FAILURE", 1), ("SUCCESS", 1)]),
                Some(&[("FAILURE", 1), ("SUCCESS", 1)]),
            );
            let outcome = refresh(&cli, &reordered, 2, 4, "reordered counts");
            assert_missing(&outcome, 1);
            let pr_changed =
                set_rollup_counts(&body, CHECK_RUN_COUNTS, Some(&[("SUCCESS", 2)]), None);
            let outcome = refresh(&cli, &pr_changed, 3, 4, "PR count change");
            assert_missing(&outcome, 1);
            let outcome = refresh(&cli, &pr_changed, 2, 4, "PR count change settled");
            assert_missing(&outcome, 1);
            let queue_changed =
                set_rollup_counts(&pr_changed, CHECK_RUN_COUNTS, None, Some(&[("FAILURE", 2)]));
            let outcome = refresh(&cli, &queue_changed, 3, 4, "queue count change");
            assert_missing(&outcome, 1);
            let outcome = refresh(&cli, &queue_changed, 2, 4, "queue count change settled");
            assert_missing(&outcome, 1);

            let mut status_reported: serde_json::Value =
                serde_json::from_str(&queue_changed).unwrap();
            status_reported["data"]["c0"]["statusCheckRollup"]["contexts"]["nodes"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "__typename": "StatusContext",
                    "required": true,
                    "context": "lint",
                    "state": "SUCCESS"
                }));
            let status_reported = set_rollup_counts(
                &status_reported.to_string(),
                STATUS_CONTEXT_COUNTS,
                Some(&[("SUCCESS", 1)]),
                Some(&[("SUCCESS", 1)]),
            );
            let outcome = refresh(&cli, &status_reported, 4, 4, "status context reported");
            assert_missing(&outcome, 0);
            let outcome = refresh(&cli, &status_reported, 2, 4, "status context memoized");
            assert_missing(&outcome, 0);

            let body = required_context_memo_graphql(
                "retargeted-ref",
                &["test", "lint", "security"],
                &["test"],
                "PR_HEAD_MISSING",
                "QUEUE_MISSING",
                2,
            );
            let body = set_rollup_counts(
                &body,
                CHECK_RUN_COUNTS,
                Some(&[("SUCCESS", 2)]),
                Some(&[("FAILURE", 2)]),
            );
            let outcome = refresh(&cli, &body, 4, 4, "added required context while missing");
            assert_missing(&outcome, 2);

            let body = required_context_memo_graphql(
                "retargeted-ref",
                &["test", "lint"],
                &["test", "lint"],
                "PR_HEAD_MISSING",
                "QUEUE_MISSING",
                2,
            );
            let body = set_rollup_counts(
                &body,
                CHECK_RUN_COUNTS,
                Some(&[("SUCCESS", 3)]),
                Some(&[("FAILURE", 3)]),
            );
            let outcome = refresh(&cli, &body, 4, 4, "missing context reported");
            assert_missing(&outcome, 0);
            let outcome = refresh(&cli, &body, 2, 4, "reported context memoized");
            assert_missing(&outcome, 0);

            let mut required_cli = cli.clone();
            required_cli.required = true;
            let body = required_context_memo_graphql(
                "retargeted-ref",
                &["test"],
                &["test"],
                "PR_HEAD",
                "QUEUE_REBUILD",
                2,
            );
            refresh(&required_cli, &body, 4, 4, "--required");
        }
    }

    fn assert_refresh_matches(
        sections: &Sections,
        refreshed: FetchOutcome,
        before: &[String],
        after: &[String],
        branch_gets: usize,
        name: &str,
    ) {
        assert!(
            refreshed.issues.is_empty(),
            "{name}: {:?}",
            refreshed.issues
        );
        assert_eq!(
            serde_json::to_value(sections).unwrap(),
            serde_json::to_value(&refreshed.sections).unwrap(),
            "{name}"
        );
        assert_eq!(
            &after[before.len()..],
            &before[1 + branch_gets..],
            "{name}: refresh must reuse the resolved branch"
        );
    }

    #[test]
    fn required_rules_are_seeded_by_the_first_mine_request() {
        let cli = Cli::try_parse_from(["prowl", "--only", "mine"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (_, body) = required_rules_graphql("ref-1", &["test", "lint"]);
        let (client, fake) = github::fake::client([]);
        fake.set_response(GRAPHQL, 200, &[], &body);

        let outcome = fetch(&cli, &client, &repo, "me", &mut None, true, false);

        assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
        assert_eq!(outcome.sections.prs.unwrap()[0].checks.running, 1);
        assert_eq!(
            fake.requests(),
            [GRAPHQL, GRAPHQL],
            "Mine's inline default rules plus one commit-context request"
        );
    }

    #[test]
    fn unprotected_default_branch_needs_no_rules_request() {
        let cli = Cli::try_parse_from(["prowl", "--only", "mine"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (_, body) = required_rules_graphql("ref-1", &[]);
        let mut response: serde_json::Value = serde_json::from_str(&body).unwrap();
        response["data"]["repository"]["defaultBranchRef"]["refUpdateRule"] =
            serde_json::Value::Null;
        let (client, fake) = github::fake::client([]);
        fake.set_response(GRAPHQL, 200, &[], &response.to_string());

        let outcome = fetch(&cli, &client, &repo, "me", &mut None, true, false);

        assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
        assert_eq!(fake.requests(), [GRAPHQL]);
    }

    #[test]
    fn empty_sections_do_not_paginate_default_branch_rules() {
        let repo = Repo::parse("o/r").unwrap();
        for args in [["prowl", "--only", "mine"], ["prowl", "--only", "queue"]] {
            let cli = Cli::try_parse_from(args).unwrap();
            let (_, body) = required_rules_graphql("ref-1", &["test"]);
            let mut response: serde_json::Value = serde_json::from_str(&body).unwrap();
            response["data"]["search"]["nodes"] = serde_json::json!([]);
            response["data"]["repository"]["mergeQueue"]["entries"]["nodes"] =
                serde_json::json!([]);
            response["data"]["repository"]["defaultBranchRef"]["rules"]["pageInfo"] =
                serde_json::json!({ "hasNextPage": true, "endCursor": "NEXT" });
            let (client, fake) = github::fake::client([]);
            fake.set_response(GRAPHQL, 200, &[], &response.to_string());

            let outcome = fetch(&cli, &client, &repo, "me", &mut None, true, false);

            assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
            assert_eq!(fake.requests(), [GRAPHQL], "{args:?}");
        }
    }

    fn assert_merged_before_release_scan(name: &str, requests: &[String]) {
        let merged_search = requests
            .iter()
            .position(|request| request == GRAPHQL)
            .unwrap();
        let release_scan = requests
            .iter()
            .position(|request| request.starts_with("GET /repos/o/r/releases"))
            .unwrap();
        assert!(merged_search < release_scan, "{name}: {requests:?}");
    }

    #[test]
    fn default_branch_startup_requests() {
        let cases: &[(&str, &[&str], bool, usize, usize)] = &[
            ("once_reviews", &["--view", "reviews"], false, 1, 1),
            ("once_queue", &["--only", "queue"], false, 1, 1),
            ("once_mine", &["--only", "mine"], false, 1, 1),
            ("once_merged", &["--only", "merged"], false, 5, 1),
            ("once_shipments", &["--only", "shipments"], false, 6, 0),
            ("once_mine_view", &[], false, 6, 1),
            ("once_mine_merged", &["--only", "mine,merged"], false, 5, 1),
            (
                "once_queue_merged",
                &["--only", "queue,merged"],
                false,
                5,
                1,
            ),
            ("watch_mine_view", &[], true, 6, 1),
            ("watch_reviews", &["--view", "reviews"], true, 6, 1),
            ("watch_mine_only", &["--only", "mine"], true, 1, 1),
        ];
        let repo = Repo::parse("o/r").unwrap();
        for &(name, args, watch, expected_gets, posts) in cases {
            let cli =
                Cli::try_parse_from(std::iter::once("prowl").chain(args.iter().copied())).unwrap();
            let mut routes = if cli.show_merged() {
                tagged_watch()
            } else {
                tagged()
            };
            routes.push(("GET /user".to_string(), r#"{"login":"me"}"#.to_string()));
            routes.push((
                "GET /repos/o/r".to_string(),
                r#"{"default_branch":"trunk"}"#.to_string(),
            ));
            retarget_trunk(&mut routes);
            let (client, fake) = github::fake::client(routes);
            let me = client.me().unwrap();
            let mut branch = None;
            let want_mine = watch || cli.view == View::Mine;
            let want_reviews = watch || cli.view == View::Reviews;
            let outcome = fetch(
                &cli,
                &client,
                &repo,
                &me,
                &mut branch,
                want_mine,
                want_reviews,
            );
            assert!(outcome.issues.is_empty(), "{name}: {:?}", outcome.issues);
            let sections = outcome.sections;
            let requests = fake.requests();
            let gets = requests.iter().filter(|r| r.starts_with("GET ")).count();
            let graphql_count = requests.iter().filter(|r| r.as_str() == GRAPHQL).count();
            println!("REQUEST_COUNTS {name}: GET={gets} POST={graphql_count}");
            assert_eq!(gets, expected_gets, "{name}: {requests:?}");
            assert_eq!(graphql_count, posts, "{name}: {requests:?}");
            if matches!(
                name,
                "once_merged" | "once_mine_merged" | "once_queue_merged"
            ) {
                assert_merged_before_release_scan(name, &requests);
            }
            let branch_gets = usize::from(sections.commits.is_some() || sections.merged.is_some());
            assert_eq!(
                requests
                    .iter()
                    .filter(|r| r.as_str() == "GET /repos/o/r")
                    .count(),
                branch_gets,
                "{name}: {requests:?}"
            );
            if let Some(stats) = &sections.commits {
                let commits::CommitStats::Available { upcoming, .. } = stats else {
                    panic!("{name}: expected available commit stats: {requests:?}");
                };
                let expected = commits::Bucket {
                    count: commits::Count {
                        mine: 1,
                        capped: false,
                    },
                    url: "https://github.com/o/r/compare/v2...trunk".to_string(),
                };
                assert_eq!(upcoming.as_ref(), Some(&expected), "{name}");
            }
            let refreshed = fetch(
                &cli,
                &client,
                &repo,
                &me,
                &mut branch,
                want_mine,
                want_reviews,
            );
            let after = fake.requests();
            assert_refresh_matches(&sections, refreshed, &requests, &after, branch_gets, name);
        }
    }

    #[test]
    fn watch_without_reviews_includes_mine_merged_in_the_mine_request() {
        let cli = Cli::try_parse_from(["prowl"]).unwrap();
        let (client, fake) = github::fake::client(tagged_watch());
        let outcome = fetch(
            &cli,
            &client,
            &Repo::parse("o/r").unwrap(),
            "me",
            &mut Some("main".to_string()),
            true,
            false,
        );

        assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
        assert!(outcome.sections.merged.is_some());
        assert!(outcome.sections.reviews.is_none());
        assert!(outcome.sections.reviewed_merged.is_none());
        assert_eq!(
            fake.requests()
                .iter()
                .filter(|request| request.as_str() == GRAPHQL)
                .count(),
            1
        );
    }

    /// A client whose REST core quota is exhausted, so `GET /user` is refused
    /// until an hour from now, while GraphQL answers the identity query and the
    /// section queries. The counter tracks identity queries.
    fn core_limited() -> (
        Client,
        github::fake::Fake,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let (client, fake) = github::fake::client(tagged());
        let reset = (chrono::Utc::now() + chrono::TimeDelta::hours(1))
            .timestamp()
            .to_string();
        fake.set_response(
            "GET /user",
            403,
            &[
                ("x-ratelimit-resource", "core"),
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-reset", &reset),
            ],
            r#"{"message":"API rate limit exceeded"}"#,
        );
        let identities = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = identities.clone();
        let sections = graphql(&[3, 2, 1]).1;
        fake.set_graphql_responder(move |body| {
            let query = body["query"].as_str().unwrap();
            if query == "query { viewer { login } }" {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                r#"{"data":{"viewer":{"login":"me"}}}"#.to_string()
            } else if query.contains("defaultBranchRef { name }") {
                r#"{"data":{"repository":{"defaultBranchRef":{"name":"main"}}}}"#.to_string()
            } else {
                sections.clone()
            }
        });
        (client, fake, identities)
    }

    #[test]
    fn core_limited_startup_renders_fresh_sections_through_graphql() {
        let repo = Repo::parse("o/r").unwrap();
        for (args, want_mine) in [
            (&["prowl", "--only", "mine"][..], true),
            (&["prowl", "--view", "reviews"][..], false),
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            let (client, fake, identities) = core_limited();
            let me = client.me().unwrap();
            assert_eq!(me, "me");
            let mut branch = None;
            let outcome = fetch(
                &cli,
                &client,
                &repo,
                &me,
                &mut branch,
                want_mine,
                !want_mine,
            );
            assert!(outcome.issues.is_empty(), "{args:?}: {:?}", outcome.issues);
            assert_eq!(outcome.sections.prs.is_some(), want_mine, "{args:?}");
            assert_eq!(outcome.sections.reviews.is_some(), !want_mine, "{args:?}");

            let before = fake.requests().len();
            let refreshed = fetch(
                &cli,
                &client,
                &repo,
                &me,
                &mut branch,
                want_mine,
                !want_mine,
            );
            assert!(refreshed.issues.is_empty(), "{args:?}");
            let requests = fake.requests();
            assert_eq!(requests[0], "GET /user", "{args:?}");
            assert!(
                requests[1..].iter().all(|request| request == GRAPHQL),
                "{args:?}: {requests:?}"
            );
            assert_eq!(
                identities.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{args:?}"
            );
            assert!(requests.len() > before, "{args:?}: {requests:?}");
        }
    }

    #[test]
    fn core_limited_shipments_stay_unavailable_without_rest() {
        let cli = Cli::try_parse_from(["prowl", "--only", "mine,shipments"]).unwrap();
        let (client, fake, _) = core_limited();
        let me = client.me().unwrap();
        let outcome = fetch(
            &cli,
            &client,
            &Repo::parse("o/r").unwrap(),
            &me,
            &mut None,
            true,
            false,
        );
        assert_eq!(outcome.sections.prs.as_ref().map(Vec::len), Some(3));
        assert!(
            outcome
                .sections
                .commits
                .as_ref()
                .is_none_or(|stats| !stats.is_available())
        );
        assert!(
            outcome
                .issues
                .iter()
                .any(|issue| issue.message.contains("core rate limit")),
            "{:?}",
            outcome.issues
        );
        let requests = fake.requests();
        assert_eq!(requests[0], "GET /user");
        assert!(
            requests[1..].iter().all(|request| request == GRAPHQL),
            "{requests:?}"
        );
    }

    #[test]
    fn failed_shipment_fetch_keeps_cached_upcoming() {
        let cli = Cli::try_parse_from(["prowl"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (cached, _) = fetch_offline(&["prowl"], tagged());
        assert!(matches!(
            cached.commits.as_ref(),
            Some(commits::CommitStats::Available {
                upcoming: Some(_),
                ..
            })
        ));

        let (client, fake, _) = core_limited();
        let me = client.me().unwrap();
        let due = Schedule::default().next(View::Mine, false, true);
        let outcome = fetch_scheduled(&cli, &client, &repo, &me, &mut None, due).merge(
            Some(cached),
            Vec::new(),
            due,
        );

        assert_eq!(
            outcome
                .issues
                .iter()
                .map(FetchIssue::scope)
                .collect::<Vec<_>>(),
            [FetchScope::Shipments, FetchScope::ReleaseMetadata]
        );
        assert!(matches!(
            outcome.sections.commits.as_ref(),
            Some(commits::CommitStats::Available {
                upcoming: Some(_),
                ..
            })
        ));
        assert_eq!(outcome.sections.merged.as_ref().map(Vec::len), Some(3));
        assert!(!outcome.status().contains("upcoming unavailable"));
        assert_eq!(fake.requests(), ["GET /user", GRAPHQL, GRAPHQL, GRAPHQL]);
    }

    #[test]
    fn default_branch_lookup_failure_leaves_only_branch_dependent_data_unavailable() {
        let cli = Cli::try_parse_from(["prowl"]).unwrap();
        let (client, fake) = github::fake::client(tagged());
        let due = Schedule::default().next(View::Mine, false, true);
        let outcome = fetch_scheduled(
            &cli,
            &client,
            &Repo::parse("o/r").unwrap(),
            "me",
            &mut None,
            due,
        );

        assert_eq!(
            outcome
                .issues
                .iter()
                .map(FetchIssue::scope)
                .collect::<Vec<_>>(),
            [FetchScope::Upcoming, FetchScope::Merged]
        );
        assert!(outcome.sections.merged.is_none());
        assert!(outcome.sections.prs.is_some());
        assert!(outcome.sections.reviews.is_some());
        assert!(outcome.sections.commits.as_ref().unwrap().is_available());
        assert_eq!(fake.requests()[0], "GET /repos/o/r");

        let (previous, _) = fetch_offline(&["prowl"], tagged());
        let merged = previous.merged.clone();
        let reconciled = outcome.reconcile(Some(previous));
        assert_eq!(reconciled.sections.merged, merged);
        assert!(
            reconciled
                .issues
                .iter()
                .any(|issue| issue.scope() == FetchScope::Merged && issue.is_stale())
        );
    }

    #[test]
    fn one_shot_reviews_request_failure_reports_both_sections() {
        let cli = Cli::try_parse_from(["prowl", "--view", "reviews"]).unwrap();
        let (client, fake) = github::fake::client(tagged());
        fake.set_response_on_call(
            GRAPHQL,
            1,
            500,
            &[],
            r#"{"message":"injected request failure"}"#,
        );
        let outcome = fetch(
            &cli,
            &client,
            &Repo::parse("o/r").unwrap(),
            "me",
            &mut Some("main".to_string()),
            false,
            true,
        );

        assert_eq!(
            outcome
                .issues
                .iter()
                .map(FetchIssue::scope)
                .collect::<Vec<_>>(),
            [FetchScope::Reviews, FetchScope::ReviewedMerged]
        );
        assert!(outcome.sections.reviews.is_none());
        assert!(outcome.sections.reviewed_merged.is_none());
        assert_eq!(
            fake.requests()
                .iter()
                .filter(|request| request.as_str() == GRAPHQL)
                .count(),
            1
        );
    }

    #[test]
    fn watch_merged_results_match_the_one_shot_views() {
        let repo = Repo::parse("o/r").unwrap();
        let mut branch = Some("main".to_string());
        let cli = Cli::try_parse_from(["prowl"]).unwrap();
        let (client, fake) = github::fake::client(tagged_watch());
        let watch = fetch(&cli, &client, &repo, "me", &mut branch, true, true);
        assert!(watch.issues.is_empty());
        let watch_posts = fake
            .requests()
            .iter()
            .filter(|request| request.as_str() == GRAPHQL)
            .count();

        let mine_cli = Cli::try_parse_from(["prowl", "--only", "merged"]).unwrap();
        let (client, mine_fake) = github::fake::client(tagged());
        let mine = fetch(
            &mine_cli,
            &client,
            &repo,
            "me",
            &mut Some("main".to_string()),
            true,
            false,
        );
        assert!(mine.issues.is_empty());
        let mine_posts = mine_fake
            .requests()
            .iter()
            .filter(|request| request.as_str() == GRAPHQL)
            .count();

        let reviews_cli = Cli::try_parse_from(["prowl", "--view", "reviews"]).unwrap();
        let (client, reviews_fake) = github::fake::client(tagged());
        let reviews = fetch(
            &reviews_cli,
            &client,
            &repo,
            "me",
            &mut Some("main".to_string()),
            false,
            true,
        );
        assert!(reviews.issues.is_empty());
        let reviews_posts = reviews_fake
            .requests()
            .iter()
            .filter(|request| request.as_str() == GRAPHQL)
            .count();

        assert_eq!(
            serde_json::to_value(&watch.sections.merged).unwrap(),
            serde_json::to_value(&mine.sections.merged).unwrap()
        );
        let render_merged = |sections: &Sections| {
            let sections = Sections {
                merged: sections.merged.clone(),
                queue: None,
                queue_next_eta: None,
                prs: None,
                commits: None,
                reviews: None,
                reviews_total: None,
                reviewed_merged: None,
            };
            render_to_string(
                &sections,
                &Ui::once(&mine_cli),
                &Changes::default(),
                None,
                true,
                Profile::Disabled,
            )
        };
        assert_eq!(
            render_merged(&watch.sections),
            render_merged(&mine.sections)
        );
        assert_eq!(
            serde_json::to_value(&watch.sections.reviewed_merged).unwrap(),
            serde_json::to_value(&reviews.sections.reviewed_merged).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&watch.sections.reviews).unwrap(),
            serde_json::to_value(&reviews.sections.reviews).unwrap()
        );
        assert_eq!((watch_posts, mine_posts, reviews_posts), (1, 1, 1));
    }

    #[test]
    fn watch_alias_errors_only_fail_their_sections() {
        for (alias, scope) in [
            ("mineMerged", FetchScope::Merged),
            ("requested", FetchScope::Reviews),
            ("reviewed", FetchScope::Reviews),
            ("reviewedMerged", FetchScope::ReviewedMerged),
        ] {
            let routes = tagged_watch();
            let (_, body) = routes.iter().find(|(route, _)| route == GRAPHQL).unwrap();
            let mut response: serde_json::Value = serde_json::from_str(body).unwrap();
            response["data"][alias] = serde_json::Value::Null;
            response["errors"] = serde_json::json!([{
                "message": "Search unavailable",
                "path": [alias]
            }]);
            let partial = response.to_string();
            let (client, fake) = github::fake::client(routes);
            fake.set_response_on_call(GRAPHQL, 1, 200, &[], &partial);
            let outcome = fetch(
                &Cli::try_parse_from(["prowl"]).unwrap(),
                &client,
                &Repo::parse("o/r").unwrap(),
                "me",
                &mut Some("main".to_string()),
                true,
                true,
            );

            assert_eq!(outcome.issues.len(), 1, "{:?}", outcome.issues);
            assert_eq!(outcome.issues[0].scope(), scope);
            assert_eq!(
                outcome.issues[0].message,
                "GraphQL error: Search unavailable"
            );
            assert_eq!(
                outcome.sections.merged.is_none(),
                scope == FetchScope::Merged
            );
            assert_eq!(
                outcome.sections.reviews.is_none(),
                scope == FetchScope::Reviews
            );
            assert_eq!(
                outcome.sections.reviewed_merged.is_none(),
                scope == FetchScope::ReviewedMerged
            );
            assert!(outcome.sections.prs.is_some());
            assert!(outcome.sections.queue.is_some());
            assert_eq!(
                fake.requests()
                    .iter()
                    .filter(|request| request.as_str() == GRAPHQL)
                    .count(),
                1
            );
        }
    }

    #[test]
    fn default_branch_shipment_sources() {
        let cases = [
            (
                "tagged_main",
                tagged(),
                Some("main"),
                6,
                1,
                "compare/v2...main",
            ),
            (
                "untagged_main",
                untagged(),
                Some("main"),
                5,
                101,
                "commits/main",
            ),
            (
                "untagged_trunk",
                untagged(),
                Some("trunk"),
                5,
                101,
                "commits/trunk",
            ),
        ];
        let cli = Cli::try_parse_from(["prowl", "--only", "shipments"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        for (name, mut routes, resolved, gets, mine, path) in cases {
            routes.push(("GET /user".to_string(), r#"{"login":"me"}"#.to_string()));
            if let Some(branch) = resolved {
                routes.push((
                    "GET /repos/o/r".to_string(),
                    serde_json::json!({ "default_branch": branch }).to_string(),
                ));
                for (route, _) in &mut routes {
                    *route = route.replace("sha=main", &format!("sha={branch}"));
                }
            }
            let (client, fake) = github::fake::client(routes);
            let me = client.me().unwrap();
            let mut branch = None;
            let outcome = fetch(&cli, &client, &repo, &me, &mut branch, true, false);
            assert!(outcome.issues.is_empty(), "{name}: {:?}", outcome.issues);
            let sections = outcome.sections;
            let requests = fake.requests();
            println!("REQUEST_COUNTS {name}: GET={} POST=0", requests.len());
            println!(
                "SECTIONS {name}: {}",
                serde_json::to_string(&sections).unwrap()
            );
            assert_eq!(requests.len(), gets, "{name}: {requests:?}");
            assert!(
                requests.iter().all(|r| r.starts_with("GET ")),
                "{name}: {requests:?}"
            );
            let Some(commits::CommitStats::Available { upcoming, .. }) = sections.commits.as_ref()
            else {
                panic!("{name}: expected available commit stats: {requests:?}");
            };
            assert_eq!(
                *upcoming,
                Some(commits::Bucket {
                    count: commits::Count {
                        mine,
                        capped: false
                    },
                    url: format!("https://github.com/o/r/{path}"),
                }),
                "{name}"
            );
            let refreshed = fetch(&cli, &client, &repo, &me, &mut branch, true, false);
            assert!(
                refreshed.issues.is_empty(),
                "{name}: {:?}",
                refreshed.issues
            );
            assert_eq!(
                serde_json::to_value(&sections).unwrap(),
                serde_json::to_value(&refreshed.sections).unwrap(),
                "{name}"
            );
            assert_eq!(&fake.requests()[requests.len()..], &requests[2..], "{name}");
        }
    }

    fn retarget_trunk(routes: &mut [(String, String)]) {
        for (route, body) in routes {
            *route = route.replace("...main", "...trunk");
            if route == GRAPHQL {
                *body = body.replace(r#""baseRefName":"main""#, r#""baseRefName":"trunk""#);
            }
        }
    }

    #[test]
    fn failed_default_branch_lookup_retries_without_guessing() {
        let cli = Cli::try_parse_from(["prowl"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let mut routes = tagged();
        retarget_trunk(&mut routes);
        routes.push((
            "GET /repos/o/r".to_string(),
            r#"{"default_branch":"trunk"}"#.to_string(),
        ));
        routes.push((
            "GET /repos/o/r/compare/v2...trunk".to_string(),
            serde_json::json!({
                "total_commits": 2,
                "commits": [
                    commit("me", "feat: four (#4)"),
                    commit("me", "feat: five (#5)"),
                ]
            })
            .to_string(),
        ));
        let (client, fake) = github::fake::client(routes);
        fake.set_response_on_call(
            "GET /repos/o/r",
            1,
            500,
            &[],
            r#"{"message":"temporary failure"}"#,
        );
        let mut branch = None;
        let first = fetch(&cli, &client, &repo, "me", &mut branch, true, false);
        let first_requests = fake.requests();
        let counts = |requests: &[String]| {
            (
                requests
                    .iter()
                    .filter(|request| request.starts_with("GET "))
                    .count(),
                requests
                    .iter()
                    .filter(|request| request.as_str() == GRAPHQL)
                    .count(),
                requests
                    .iter()
                    .filter(|request| request.as_str() == "GET /repos/o/r")
                    .count(),
            )
        };

        assert_eq!(branch, None);
        assert_eq!(first.issues.len(), 2);
        assert_eq!(first.issues[0].scope(), FetchScope::Upcoming);
        assert_eq!(first.issues[1].scope(), FetchScope::Merged);
        assert!(first.sections.merged.is_none());
        assert!(first.status().contains("upcoming unavailable"));
        assert_eq!(
            bucket_counts(&first.sections),
            (None, vec![Some(1), Some(1)])
        );
        assert!(
            first_requests
                .iter()
                .all(|request| !request.contains("...main") && !request.contains("sha=main")),
            "{first_requests:?}"
        );
        assert_eq!(counts(&first_requests), (4, 1, 1));
        let rendered = body(&first.sections, &Ui::once(&cli));
        assert!(rendered.contains("upcoming"));
        assert!(rendered.contains("unavailable"));

        let recovered = fetch(&cli, &client, &repo, "me", &mut branch, true, false);
        let all_requests = fake.requests();
        let refresh_requests = &all_requests[first_requests.len()..];
        assert!(recovered.issues.is_empty(), "{:?}", recovered.issues);
        assert_eq!(branch.as_deref(), Some("trunk"));
        let commits::CommitStats::Available {
            upcoming: Some(upcoming),
            ..
        } = recovered.sections.commits.as_ref().unwrap()
        else {
            panic!("expected available commit stats with upcoming");
        };
        assert_eq!(upcoming.count.mine, 2);
        assert_eq!(upcoming.url, "https://github.com/o/r/compare/v2...trunk");
        assert_eq!(
            shipped(&recovered.sections),
            [(3, None), (2, Some("v2".into())), (1, Some("v1".into()))]
        );
        assert!(
            refresh_requests
                .iter()
                .all(|request| !request.contains("...main") && !request.contains("sha=main")),
            "{refresh_requests:?}"
        );
        assert_eq!(counts(refresh_requests), (5, 1, 1));
        assert_eq!(counts(&all_requests), (9, 2, 2));
    }

    fn shipped(sections: &Sections) -> Vec<(i64, Option<String>)> {
        sections
            .merged
            .iter()
            .flatten()
            .map(|row| (row.number, row.release.shipped().map(|r| r.tag.clone())))
            .collect()
    }

    #[test]
    fn hidden_shipments_fetch_requests() {
        let (sections, requests) = fetch_offline(&["prowl", "--only", "merged"], tagged());
        assert_eq!(
            requests,
            [
                GRAPHQL,
                RELEASES,
                "GET /repos/o/r/compare/v1...v2",
                "GET /repos/o/r/commits?sha=v1&author=me&per_page=100&page=1",
            ]
        );
        assert_eq!(
            shipped(&sections),
            [
                (3, None),
                (2, Some("v2".to_string())),
                (1, Some("v1".to_string())),
            ]
        );
        assert!(sections.commits.is_none());

        let (sections, requests) = fetch_offline(&["prowl", "--only", "merged"], untagged());
        assert_eq!(requests, [GRAPHQL, RELEASES]);
        assert_eq!(shipped(&sections), [(1, None)]);
        assert!(sections.commits.is_none());
    }

    #[test]
    fn hidden_shipments_scan_only_until_displayed_prs_are_mapped() {
        let (sections, requests) =
            fetch_offline(&["prowl", "--only", "merged"], tagged_with_merged(&[]));
        assert_eq!(requests, [GRAPHQL]);
        assert_eq!(shipped(&sections), Vec::<(i64, Option<String>)>::new());

        let (sections, requests) = fetch_offline(
            &["prowl", "--only", "merged", "--merged-limit", "0"],
            tagged_with_merged(&[2]),
        );
        assert_eq!(requests, [GRAPHQL]);
        assert_eq!(shipped(&sections), Vec::<(i64, Option<String>)>::new());

        let (sections, requests) =
            fetch_offline(&["prowl", "--only", "merged"], tagged_with_merged(&[2]));
        assert_eq!(
            requests,
            [GRAPHQL, RELEASES, "GET /repos/o/r/compare/v1...v2",]
        );
        assert_eq!(shipped(&sections), [(2, Some("v2".to_string()))]);

        let (sections, requests) =
            fetch_offline(&["prowl", "--only", "merged"], tagged_with_merged(&[3]));
        assert_eq!(
            requests,
            [
                GRAPHQL,
                RELEASES,
                "GET /repos/o/r/compare/v1...v2",
                "GET /repos/o/r/commits?sha=v1&author=me&per_page=100&page=1",
            ]
        );
        assert_eq!(shipped(&sections), [(3, None)]);
    }

    #[test]
    fn hidden_shipments_watch_reuses_the_batched_merged_rows() {
        let args = ["prowl", "--only", "merged"];
        let cli = Cli::try_parse_from(args).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        for numbers in [&[][..], &[2][..], &[3][..]] {
            let (once, requests) = fetch_offline(&args, tagged_with_merged(numbers));
            let routes = tagged_with_merged(numbers);
            let graphql = routes
                .iter()
                .find(|(route, _)| route == GRAPHQL)
                .unwrap()
                .1
                .clone();
            let (client, fake) = github::fake::client(routes);
            let variables = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = std::sync::Arc::clone(&variables);
            fake.set_graphql_responder(move |body| {
                seen.lock().unwrap().push(body["variables"].clone());
                graphql.clone()
            });
            let watch = fetch(
                &cli,
                &client,
                &repo,
                "me",
                &mut Some("main".to_string()),
                true,
                true,
            );

            assert!(watch.issues.is_empty(), "{:?}", watch.issues);
            assert_eq!(fake.requests(), requests);
            let variables = variables.lock().unwrap();
            assert_eq!(variables.len(), 1);
            assert_eq!(variables[0]["includeMine"], false);
            assert_eq!(variables[0]["includeQueue"], false);
            assert_eq!(variables[0]["includeDefaultBranchRef"], false);
            assert_eq!(variables[0]["includeMineMerged"], true);
            assert!(variables[0].get("requested").is_some());
            assert_eq!(
                serde_json::to_value(&watch.sections.merged).unwrap(),
                serde_json::to_value(&once.merged).unwrap()
            );
            assert_eq!(watch.sections.reviewed_merged.unwrap().len(), numbers.len());
        }
    }

    #[test]
    fn skipped_release_scan_preserves_known_tags_and_marks_new_prs_unknown() {
        let cli = Cli::try_parse_from(["prowl", "--only", "merged"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (client, fake) = github::fake::client(tagged_watch_with_merged(&[2]));
        let start = timefmt::parse_ts("2026-01-10T12:00:00Z").unwrap();
        let mut schedule = Schedule::default();
        let mut branch = Some("main".to_string());

        let first_due = schedule.next(View::Mine, false, true);
        assert!(first_due.shipments);
        let first = fetch_scheduled(&cli, &client, &repo, "me", &mut branch, first_due);
        assert!(first.shipment_scan);
        schedule.record(
            first_due,
            &first.issues,
            start + chrono::TimeDelta::minutes(5),
            first.shipment_scan,
            first.has_fresh_mine_data(),
        );
        let first = first.merge(None, Vec::new(), first_due);
        assert_eq!(shipped(&first.sections), [(2, Some("v2".to_string()))]);

        let updated = tagged_watch_with_merged(&[3, 2]);
        let graphql = &updated
            .iter()
            .find(|(route, _)| route == GRAPHQL)
            .unwrap()
            .1;
        fake.set_response(GRAPHQL, 200, &[], graphql);
        let sent = fake.requests().len();
        let second_due = schedule.next(View::Mine, false, true);
        assert!(!second_due.shipments);
        let second = fetch_scheduled(&cli, &client, &repo, "me", &mut branch, second_due);
        assert!(!second.shipment_scan);
        assert_eq!(fake.requests()[sent..], [GRAPHQL]);
        schedule.record(
            second_due,
            &second.issues,
            start + chrono::TimeDelta::minutes(10),
            second.shipment_scan,
            second.has_fresh_mine_data(),
        );
        let second = second.merge(Some(first.sections), first.issues, second_due);
        let rows = second.sections.merged.as_ref().unwrap();
        let shipped_pr = rows.iter().find(|row| row.number == 2).unwrap();
        assert_eq!(shipped_pr.release.shipped().unwrap().tag, "v2");
        let new_pr = rows.iter().find(|row| row.number == 3).unwrap();
        assert_eq!(new_pr.release, merged::ReleaseStatus::Unknown);
        assert_eq!(
            merged::to_table(rows, true, &HashSet::new(), false)
                .rows
                .iter()
                .find(|row| row[2].text == "#3")
                .unwrap()[4]
                .text,
            "?"
        );
        assert_eq!(
            schedule
                .shipments_age_note(start + chrono::TimeDelta::minutes(10))
                .as_deref(),
            Some("updated 5m ago")
        );
    }

    #[test]
    fn failed_shipment_scan_with_failed_mine_does_not_age_shipments() {
        let cli = Cli::try_parse_from(["prowl", "--only", "mine,merged,shipments"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (client, fake) = github::fake::client(tagged_watch_with_merged(&[3, 2, 1]));
        let start = timefmt::parse_ts("2026-01-10T12:00:00Z").unwrap();
        let mut schedule = Schedule::default();
        let mut branch = Some("main".to_string());
        let mut previous = None;
        let mut previous_issues = Vec::new();
        let mut dues = Vec::new();
        let mut notes = Vec::new();

        for tick in 1..=4 {
            match tick {
                2 => fake.set_response(GRAPHQL, 500, &[], r#"{"message":"graphql down"}"#),
                3 => fake.set_response(RELEASES, 500, &[], r#"{"message":"rest down"}"#),
                _ => {}
            }
            let due = schedule.next(View::Mine, false, true);
            dues.push(due.shipments);
            let outcome = fetch_scheduled(&cli, &client, &repo, "me", &mut branch, due);
            let now = start + chrono::TimeDelta::minutes(5 * tick);
            schedule.record(
                due,
                &outcome.issues,
                now,
                outcome.shipment_scan,
                outcome.has_fresh_mine_data(),
            );
            if tick == 3 {
                assert!(!outcome.has_fresh_mine_data());
            }
            notes.push(schedule.shipments_age_note(now));
            let merged = outcome.merge(previous.take(), previous_issues, due);
            previous = Some(merged.sections);
            previous_issues = merged.issues;
        }

        assert_eq!(dues, [true, false, true, true]);
        assert_eq!(notes, [None, None, None, None]);
    }

    #[test]
    fn shown_shipments_fetch_requests() {
        let (sections, requests) = fetch_offline(&["prowl"], tagged());
        assert_eq!(
            requests,
            [
                RELEASES,
                "GET /repos/o/r/compare/v2...main",
                "GET /repos/o/r/compare/v1...v2",
                "GET /repos/o/r/commits?sha=v1&author=me&per_page=100&page=1",
                GRAPHQL,
            ]
        );
        assert_eq!(
            shipped(&sections),
            [
                (3, None),
                (2, Some("v2".to_string())),
                (1, Some("v1".to_string())),
            ]
        );
        let count = |mine| commits::Count {
            mine,
            capped: false,
        };
        let Some(commits::CommitStats::Available { upcoming, releases }) = sections.commits else {
            panic!("expected available commit stats");
        };
        assert_eq!(
            upcoming,
            Some(commits::Bucket {
                count: count(1),
                url: "https://github.com/o/r/compare/v2...main".to_string(),
            })
        );
        let releases: Vec<_> = releases
            .iter()
            .map(|r| (r.tag.as_str(), r.count.unwrap()))
            .collect();
        assert_eq!(releases, [("v2", count(1)), ("v1", count(1))]);

        let (sections, requests) = fetch_offline(&["prowl"], untagged());
        assert_eq!(
            requests,
            [
                RELEASES,
                "GET /repos/o/r/commits?sha=main&author=me&per_page=100&page=1",
                "GET /repos/o/r/commits?sha=main&author=me&per_page=100&page=2",
                GRAPHQL,
            ]
        );
        assert_eq!(shipped(&sections), [(1, None)]);
        let Some(commits::CommitStats::Available { upcoming, releases }) = sections.commits else {
            panic!("expected available commit stats");
        };
        assert_eq!(
            upcoming,
            Some(commits::Bucket {
                count: count(101),
                url: "https://github.com/o/r/commits/main".to_string(),
            })
        );
        assert_eq!(releases, []);
    }

    fn with_errors(numbers: &[i64], errors: serde_json::Value) -> String {
        let (_, body) = graphql(numbers);
        let mut value: serde_json::Value = serde_json::from_str(&body).unwrap();
        value["errors"] = errors;
        value.to_string()
    }

    fn queue_error() -> serde_json::Value {
        serde_json::json!([{ "type": "FORBIDDEN", "message": "queue boom",
            "path": ["repository", "mergeQueue"] }])
    }

    fn gets(requests: &[String]) -> usize {
        requests
            .iter()
            .filter(|request| request.starts_with("GET "))
            .count()
    }

    #[test]
    fn failing_queue_does_not_starve_shipment_scan() {
        let cli = Cli::try_parse_from(["prowl"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let start = timefmt::parse_ts("2026-01-10T12:00:00Z").unwrap();
        let mut per_refresh = Vec::new();
        for queue_fails in [false, true] {
            let (client, fake) = github::fake::client(tagged_watch());
            let mut schedule = Schedule::default();
            let mut branch = Some("main".to_string());
            let mut counts = Vec::new();
            for tick in 1..=7 {
                if tick >= 2 && queue_fails {
                    fake.set_response(GRAPHQL, 200, &[], &with_errors(&[3, 2, 1], queue_error()));
                }
                let sent = fake.requests().len();
                let due = schedule.next(View::Mine, false, true);
                let outcome = fetch_scheduled(&cli, &client, &repo, "me", &mut branch, due);
                assert_eq!(
                    outcome
                        .issues
                        .iter()
                        .any(|issue| issue.scope() == FetchScope::Queue && issue.is_error()),
                    tick >= 2 && queue_fails
                );
                schedule.record(
                    due,
                    &outcome.issues,
                    start + chrono::TimeDelta::minutes(5 * tick),
                    outcome.shipment_scan,
                    outcome.has_fresh_mine_data(),
                );
                counts.push(gets(&fake.requests()[sent..]));
            }
            per_refresh.push(counts);
        }
        assert_eq!(per_refresh[0], [4, 0, 4, 0, 4, 0, 4]);
        assert_eq!(per_refresh[1], per_refresh[0]);
    }

    #[test]
    fn shipment_only_failure_keeps_fresh_mine_view_current() {
        let cli = Cli::try_parse_from(["prowl"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let start = timefmt::parse_ts("2026-01-10T12:00:00Z").unwrap();
        let (client, fake) = github::fake::client(tagged_watch());
        let mut schedule = Schedule::default();
        let mut branch = Some("main".to_string());
        let mut last = None;
        let mut issues = Vec::new();
        for tick in 1..=3 {
            if tick == 3 {
                fake.set_response(RELEASES, 500, &[], r#"{"message":"rest down"}"#);
                fake.set_response(GRAPHQL, 200, &[], &graphql(&[1]).1);
            }
            let due = schedule.next(View::Mine, false, true);
            let outcome = fetch_scheduled(&cli, &client, &repo, "me", &mut branch, due);
            let now = start + chrono::TimeDelta::minutes(5 * tick);
            schedule.record(
                due,
                &outcome.issues,
                now,
                outcome.shipment_scan,
                outcome.has_fresh_mine_data(),
            );
            let merged = outcome.merge(last.take(), std::mem::take(&mut issues), due);
            if tick == 3 {
                assert!(due.mine && due.reviews && due.shipments, "{due:?}");
                let prs: Vec<_> = merged
                    .sections
                    .prs
                    .as_ref()
                    .unwrap()
                    .iter()
                    .map(|row| row.number)
                    .collect();
                assert_eq!(prs, [1]);
                assert!(merged.issues.iter().all(|i| i.scope().is_shipment_scan()));
                assert!(!merged.issues.is_empty());
                assert_eq!(schedule.mine.map(|fetched| fetched.refresh), Some(3));
                assert_eq!(schedule.age_note(View::Mine, now), None);
                assert_eq!(
                    schedule.shipments_age_note(now).as_deref(),
                    Some("updated 10m ago")
                );
            }
            issues = merged.issues;
            last = Some(merged.sections);
        }
    }

    #[test]
    fn enqueued_pr_stays_visible_while_the_queue_is_stale() {
        let cli = Cli::try_parse_from(["prowl", "--only", "mine,queue"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (client, fake) = github::fake::client(tagged_watch());
        let due = Due {
            mine: true,
            reviews: false,
            shipments: false,
        };
        let first = fetch_scheduled(&cli, &client, &repo, "me", &mut None, due);
        assert!(first.issues.is_empty(), "{:?}", first.issues);
        let first = first.merge(None, Vec::new(), due);

        let mut body: serde_json::Value =
            serde_json::from_str(&with_errors(&[3], queue_error())).unwrap();
        body["data"]["search"]["nodes"][0]["mergeQueueEntry"] =
            serde_json::json!({ "position": 1, "state": "QUEUED" });
        fake.set_response(GRAPHQL, 200, &[], &body.to_string());
        let second = fetch_scheduled(&cli, &client, &repo, "me", &mut None, due).merge(
            Some(first.sections),
            first.issues,
            due,
        );
        assert_eq!(
            second.status(),
            "error: Merge Queue stale: GraphQL error: queue boom"
        );

        let shown = render_to_string(
            &second.sections,
            &ui(View::Mine),
            &Changes::default(),
            None,
            true,
            Profile::Disabled,
        );
        assert!(shown.contains("My open PRs (1)"), "{shown}");
        let visible = Visibility::all(&second.sections);
        let targets = nav::targets_visible(View::Mine, &second.sections, "", visible);
        assert!(targets.iter().any(|target| target.number == Some(3)));
    }

    #[test]
    fn queue_only_request_fails_like_the_combined_one_on_a_missing_queue() {
        let repo = Repo::parse("o/r").unwrap();
        let bodies = [
            serde_json::json!({
                "data": { "repository": null },
                "errors": [{ "type": "NOT_FOUND", "path": ["repository"],
                    "message": "Could not resolve to a Repository with the name 'o/r'." }]
            }),
            serde_json::json!({
                "data": { "repository": { "mergeQueue": null } },
                "errors": [{ "type": "FORBIDDEN", "path": ["repository", "mergeQueue"],
                    "message": "queue boom" }]
            }),
        ];
        for body in bodies {
            let mut observed = Vec::new();
            for args in [
                &["prowl", "--only", "queue"][..],
                &["prowl", "--only", "mine,queue"][..],
            ] {
                let cli = Cli::try_parse_from(args).unwrap();
                let (client, fake) = github::fake::client([]);
                fake.set_response(GRAPHQL, 200, &[], &body.to_string());
                let outcome = fetch(&cli, &client, &repo, "me", &mut None, true, false);
                let queue_issue = outcome
                    .issues
                    .iter()
                    .find(|issue| issue.scope() == FetchScope::Queue)
                    .map(FetchIssue::is_warning);
                observed.push((
                    outcome.has_errors(),
                    queue_issue,
                    outcome.sections.queue.is_some(),
                ));
            }
            assert_eq!(observed[0], (true, Some(false), false), "{body}");
            assert_eq!(observed[0], observed[1], "{body}");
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
        let warning = FetchIssue::partial(
            FetchScope::Mine,
            &[
                serde_json::from_value::<github::GqlError>(serde_json::json!({
                    "message": "reviewThreads timeout",
                    "path": ["search", "nodes", 0, "reviewThreads"],
                }))
                .unwrap(),
            ],
        );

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
        let warning = || {
            FetchIssue::partial(
                FetchScope::Merged,
                &[
                    serde_json::from_value::<github::GqlError>(serde_json::json!({
                        "message": "search timeout",
                        "path": ["mineMerged"],
                    }))
                    .unwrap(),
                ],
            )
        };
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
    fn failed_merged_search_keeps_the_scan_release_map_for_the_next_rows() {
        let cli = Cli::try_parse_from(["prowl"]).unwrap();
        let repo = Repo::parse("o/r").unwrap();
        let (client, fake) = github::fake::client(tagged_watch());
        let mut failed: serde_json::Value = serde_json::from_str(&graphql(&[3, 2, 1]).1).unwrap();
        failed["data"]["mineMerged"] = serde_json::Value::Null;
        failed["errors"] =
            serde_json::json!([{ "message": "merged boom", "path": ["mineMerged"] }]);
        fake.set_response(GRAPHQL, 200, &[], &failed.to_string());
        let mut schedule = Schedule::default();
        let mut branch = Some("main".to_string());
        let mut releases = None;
        let mut last = None;
        let mut issues = Vec::new();
        for (tick, scan) in [(1, true), (2, false)] {
            if tick == 2 {
                fake.set_response(GRAPHQL, 200, &[], &graphql(&[3, 2, 1]).1);
            }
            let sent = fake.requests().len();
            let due = schedule.next(View::Mine, false, true);
            assert_eq!(due.shipments, scan, "refresh {tick}");
            let out = fetch_scheduled_with_context_memo(
                &cli,
                &client,
                &repo,
                "me",
                &mut branch,
                &mut releases,
                due,
                None,
            );
            assert_eq!(gets(&fake.requests()[sent..]) > 0, scan, "refresh {tick}");
            schedule.record(
                due,
                &out.issues,
                chrono::Utc::now(),
                out.shipment_scan,
                out.has_fresh_mine_data(),
            );
            let out = out.merge(last.take(), std::mem::take(&mut issues), due);
            issues = out.issues;
            last = Some(out.sections);
        }
        let rows = last.unwrap().merged.unwrap();
        let cells: Vec<_> = merged::to_table(&rows, true, &HashSet::new(), false)
            .rows
            .iter()
            .map(|r| (r[2].text.clone(), r[4].text.clone()))
            .collect();
        let expected = [("#3", "\u{2014}"), ("#2", "v2"), ("#1", "v1")]
            .map(|(pr, release)| (pr.to_string(), release.to_string()));
        assert_eq!(cells, expected);
        assert!(releases.is_none());
    }

    struct ScanWatch {
        cli: Cli,
        repo: Repo,
        client: Client,
        fake: github::fake::Fake,
        schedule: Schedule,
        branch: Option<String>,
        releases: Option<commits::ReleaseMap>,
        last: Option<Sections>,
        issues: Vec<FetchIssue>,
    }

    impl ScanWatch {
        fn new(routes: Vec<(String, String)>) -> Self {
            let (client, fake) = github::fake::client(routes);
            Self {
                cli: Cli::try_parse_from(["prowl"]).unwrap(),
                repo: Repo::parse("o/r").unwrap(),
                client,
                fake,
                schedule: Schedule::default(),
                branch: Some("main".to_string()),
                releases: None,
                last: None,
                issues: Vec::new(),
            }
        }

        fn merged_search_fails(&self, numbers: &[i64]) {
            let mut failed: serde_json::Value = serde_json::from_str(&graphql(numbers).1).unwrap();
            failed["data"]["mineMerged"] = serde_json::Value::Null;
            failed["errors"] =
                serde_json::json!([{ "message": "merged boom", "path": ["mineMerged"] }]);
            self.fake
                .set_response(GRAPHQL, 200, &[], &failed.to_string());
        }

        fn merged_search_works(&self, numbers: &[i64]) {
            self.fake
                .set_response(GRAPHQL, 200, &[], &graphql(numbers).1);
        }

        fn rest_down(&self, route: &str) {
            self.fake
                .set_response(route, 500, &[], r#"{"message":"rest down"}"#);
        }

        fn tick(&mut self, scan: bool) {
            let due = self.schedule.next(View::Mine, false, true);
            assert_eq!(due.shipments, scan);
            let out = fetch_scheduled_with_context_memo(
                &self.cli,
                &self.client,
                &self.repo,
                "me",
                &mut self.branch,
                &mut self.releases,
                due,
                None,
            );
            self.schedule.record(
                due,
                &out.issues,
                chrono::Utc::now(),
                out.shipment_scan,
                out.has_fresh_mine_data(),
            );
            let out = out.merge(self.last.take(), std::mem::take(&mut self.issues), due);
            self.issues = out.issues;
            self.last = Some(out.sections);
        }

        fn cells(&self) -> Vec<(String, String)> {
            let rows = self.last.as_ref().unwrap().merged.as_ref().unwrap();
            merged::to_table(rows, true, &HashSet::new(), false)
                .rows
                .iter()
                .map(|r| (r[2].text.clone(), r[4].text.clone()))
                .collect()
        }

        fn metadata_is_stale(&self) -> bool {
            self.issues
                .iter()
                .any(|issue| issue.scope() == FetchScope::ReleaseMetadata && issue.is_stale())
        }
    }

    fn cells(rows: [(&str, &str); 3]) -> Vec<(String, String)> {
        rows.map(|(pr, release)| (pr.to_string(), release.to_string()))
            .to_vec()
    }

    #[test]
    fn failed_scan_keeps_the_saved_release_map() {
        // A degraded scan must not drop the tags of an earlier scan whose merged
        // search failed; #3 is unknown because the scan could not confirm it.
        let expected = cells([("#3", "?"), ("#2", "v2"), ("#1", "v1")]);

        let mut watch = ScanWatch::new(tagged_watch());
        watch.merged_search_fails(&[3, 2, 1]);
        watch.tick(true);
        watch.tick(false);
        watch.rest_down(RELEASES);
        watch.merged_search_works(&[3, 2, 1]);
        watch.tick(true);
        assert_eq!(watch.cells(), expected);
        assert!(watch.metadata_is_stale());

        let mut watch = ScanWatch::new(tagged_watch());
        watch.merged_search_fails(&[3, 2, 1]);
        watch.tick(true);
        watch.tick(false);
        watch.rest_down(RELEASES);
        watch.tick(true);
        watch.merged_search_works(&[3, 2, 1]);
        watch.tick(true);
        assert_eq!(watch.cells(), expected);
        assert!(watch.metadata_is_stale());
    }

    #[test]
    fn empty_saved_release_map_does_not_mark_metadata_stale() {
        let mut watch = ScanWatch::new(tagged_watch());
        watch.merged_search_fails(&[3, 2, 1]);
        watch.rest_down(RELEASES);
        watch.tick(true);
        watch.merged_search_works(&[3, 2, 1]);
        watch.tick(true);

        assert_eq!(
            watch.cells(),
            cells([("#3", "?"), ("#2", "?"), ("#1", "?")])
        );
        assert!(!watch.metadata_is_stale());
    }

    #[test]
    fn partial_scan_overlays_fresh_entries_on_the_saved_release_map() {
        let mut watch = ScanWatch::new(tagged_watch());
        watch.merged_search_fails(&[4, 2, 1]);
        watch.tick(true);
        watch.tick(false);

        watch.rest_down("GET /repos/o/r/compare/v1...v2");
        watch.fake.set_response(
            "GET /repos/o/r/commits?sha=v1&author=me&per_page=100&page=1",
            200,
            &[],
            &serde_json::json!([
                commit("me", "feat: one (#1)"),
                commit("me", "feat: four (#4)")
            ])
            .to_string(),
        );
        watch.merged_search_works(&[4, 2, 1]);
        watch.tick(true);

        assert_eq!(
            watch.cells(),
            cells([("#4", "v1"), ("#2", "v2"), ("#1", "v1")])
        );
        assert!(watch.metadata_is_stale());
    }
}
