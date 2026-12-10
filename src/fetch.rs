use crate::cli::{Cli, View};
use crate::github::{self, Client, Repo};
use crate::schedule::{Due, RefreshFacts};
use crate::{Sections, commits, merged, model, prs, queue, reviews, short_error, timefmt};
use anyhow::Result;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum FetchScope {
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
    pub(super) fn label(self) -> &'static str {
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
pub(super) struct FetchIssue {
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

    pub(super) fn scope(&self) -> FetchScope {
        match &self.kind {
            FetchIssueKind::Warning(scope) => *scope,
            FetchIssueKind::Error { target, .. } => target.scope(),
        }
    }

    pub(super) fn warning_scope(&self) -> Option<FetchScope> {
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

    pub(super) fn line(&self) -> String {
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

    #[cfg(test)]
    pub(super) fn test_warning(scope: FetchScope, message: &str) -> Self {
        Self {
            kind: FetchIssueKind::Warning(scope),
            message: message.replace(['\n', '\r'], " "),
        }
    }
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TestIssue {
    GraphqlPartial(FetchScope, &'static str),
    GraphqlError(FetchScope, &'static str),
    UpcomingError {
        compare_url: Option<String>,
        message: &'static str,
    },
    ShipmentScanError(&'static str),
    ReleaseCountError {
        tag: String,
        message: &'static str,
    },
    ReleaseMetadataError {
        stale: bool,
        message: &'static str,
    },
}

#[cfg(test)]
impl From<TestIssue> for FetchIssue {
    fn from(issue: TestIssue) -> Self {
        match issue {
            TestIssue::GraphqlPartial(scope, message) => FetchIssue::test_warning(scope, message),
            TestIssue::GraphqlError(scope, message) => {
                let target = match scope {
                    FetchScope::Mine => FetchErrorTarget::Mine,
                    FetchScope::Queue => FetchErrorTarget::Queue,
                    FetchScope::Merged => FetchErrorTarget::Merged,
                    FetchScope::Reviews => FetchErrorTarget::Reviews,
                    FetchScope::ReviewedMerged => FetchErrorTarget::ReviewedMerged,
                    FetchScope::Upcoming | FetchScope::Shipments | FetchScope::ReleaseMetadata => {
                        panic!("GraphqlError expects a GraphQL scope, got {scope:?}")
                    }
                };
                FetchIssue::new(target, &anyhow::anyhow!("{message}"))
            }
            TestIssue::UpcomingError {
                compare_url,
                message,
            } => FetchIssue::new(
                FetchErrorTarget::Upcoming { compare_url },
                &anyhow::anyhow!("{message}"),
            ),
            TestIssue::ShipmentScanError(message) => FetchIssue::new(
                FetchErrorTarget::Shipments(ShipmentFailure::Scan),
                &anyhow::anyhow!("{message}"),
            ),
            TestIssue::ReleaseCountError { tag, message } => {
                let mut issue = FetchIssue::new(
                    FetchErrorTarget::Shipments(ShipmentFailure::ReleaseCount { tag: tag.clone() }),
                    &anyhow::anyhow!("{message}"),
                );
                issue.message = format!("{tag}: {}", issue.message);
                issue
            }
            TestIssue::ReleaseMetadataError { stale, message } => FetchIssue {
                kind: FetchIssueKind::Error {
                    stale,
                    target: FetchErrorTarget::ReleaseMetadata,
                },
                message: message.replace(['\n', '\r'], " "),
            },
        }
    }
}

pub(super) struct FetchOutcome {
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
        let mine_due = due.includes(View::Mine);
        Self {
            mine: mine_due && cli.show_mine(),
            queue: mine_due && cli.show_queue(),
            merged: merged_query
                .zip(default_branch)
                .map(|(query, expected_base)| {
                    model::MergedSearch::new(query, expected_base, cli.merged_limit)
                }),
            reviews: due.includes(View::Reviews),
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

#[derive(Clone, Copy)]
pub(super) struct FetchSource<'a> {
    pub(super) cli: &'a Cli,
    pub(super) client: &'a Client,
    pub(super) repo: &'a Repo,
    pub(super) me: &'a str,
}

pub(super) struct FetchScratch<'a> {
    pub(super) default_branch: &'a mut Option<String>,
    pub(super) unapplied_releases: &'a mut Option<commits::ReleaseMap>,
    pub(super) memo: Option<&'a mut model::RequiredContextMemo>,
}

impl FetchOutcome {
    pub(super) fn sections(&self) -> &Sections {
        &self.sections
    }

    pub(super) fn is_clean(&self) -> bool {
        self.issues.is_empty()
    }

    pub(super) fn status(&self) -> String {
        self.issues
            .iter()
            .map(FetchIssue::line)
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(super) fn warnings(&self) -> Vec<FetchScope> {
        self.issues
            .iter()
            .filter_map(FetchIssue::warning_scope)
            .collect()
    }

    pub(super) fn has_errors(&self) -> bool {
        self.issues.iter().any(FetchIssue::is_error)
    }

    #[cfg(test)]
    pub(super) fn test_outcome(
        sections: Sections,
        issues: impl IntoIterator<Item = TestIssue>,
        shipment_scan: bool,
    ) -> Self {
        Self {
            sections,
            issues: issues.into_iter().map(FetchIssue::from).collect(),
            shipment_scan,
        }
    }

    fn has_fresh_shipment_data(&self) -> bool {
        match &self.sections.commits {
            Some(commits::CommitStats::Available { upcoming, releases }) => {
                upcoming.is_some()
                    || releases.iter().any(|release| release.count.is_some())
                    || !self
                        .issues
                        .iter()
                        .any(|i| i.is_error() && i.scope().is_shipment_scan())
            }
            Some(commits::CommitStats::Unavailable) | None => false,
        }
    }

    fn has_fresh_mine_data(&self) -> bool {
        self.sections.merged.is_some()
            || self.sections.queue.is_some()
            || self.sections.prs.is_some()
            || self.has_fresh_shipment_data()
    }

    fn has_fresh_reviews_data(&self) -> bool {
        self.sections.reviews.is_some() || self.sections.reviewed_merged.is_some()
    }

    pub(super) fn refresh_facts(&self) -> RefreshFacts {
        let view_ok = |view| {
            !self.issues.iter().any(|i| {
                let scope = i.scope();
                i.is_error() && scope.view() == view && !scope.is_shipment_scan()
            })
        };
        RefreshFacts {
            mine_ok: view_ok(View::Mine),
            reviews_ok: view_ok(View::Reviews),
            shipment_scan_ok: self.shipment_scan
                && !self
                    .issues
                    .iter()
                    .any(|i| i.is_error() && i.scope().is_shipment_scan()),
            mine_data_updated: self.has_fresh_mine_data(),
            reviews_data_updated: self.has_fresh_reviews_data(),
        }
    }

    pub(super) fn into_parts(self) -> (Sections, Vec<FetchIssue>) {
        (self.sections, self.issues)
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
    pub(super) fn merge(
        mut self,
        previous: Option<Sections>,
        previous_issues: Vec<FetchIssue>,
        due: Due,
    ) -> Self {
        let mut previous = previous.unwrap_or(Sections::EMPTY);
        if !due.shipments() {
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
        if !due.includes(View::Mine) {
            self.sections.merged = previous.merged.take();
            self.sections.queue = previous.queue.take();
            self.sections.queue_next_eta = previous.queue_next_eta.take();
            self.sections.prs = previous.prs.take();
        }
        if !due.includes(View::Reviews) {
            self.sections.reviews = previous.reviews.take();
            self.sections.reviews_total = previous.reviews_total.take();
            self.sections.reviewed_merged = previous.reviewed_merged.take();
        }
        let mut merged = self.reconcile(Some(previous));
        merged
            .issues
            .extend(previous_issues.into_iter().filter(|issue| {
                let scope = issue.scope();
                !due.includes(scope.view()) || (!due.shipments() && scope.is_shipment_scan())
            }));
        // Keep the fetch order (Mine before Reviews) on every refresh.
        merged
            .issues
            .sort_by_key(|issue| issue.scope().view() == View::Reviews);
        merged
    }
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

fn fetch_merged_release_map(
    source: FetchSource<'_>,
    nodes: &[model::MergedNode],
    issues: &mut Vec<FetchIssue>,
) -> commits::ReleaseMap {
    let prs: Vec<_> = nodes
        .iter()
        .take(source.cli.merged_limit)
        .map(|node| node.number)
        .collect();
    match commits::fetch_release_map(
        source.client,
        source.repo,
        source.me,
        source.cli.include_pre_releases,
        &prs,
    ) {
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
/// for the views its [`crate::schedule::Schedule`] says are due; `--once`
/// fetches just one.
pub(super) fn fetch(
    source: FetchSource<'_>,
    default_branch: &mut Option<String>,
    want_mine: bool,
    want_reviews: bool,
) -> FetchOutcome {
    fetch_scheduled(
        source,
        default_branch,
        Due::new(want_mine, want_reviews, true),
    )
}

pub(super) fn fetch_scheduled(
    source: FetchSource<'_>,
    default_branch: &mut Option<String>,
    due: Due,
) -> FetchOutcome {
    fetch_scheduled_with_context_memo(
        source,
        FetchScratch {
            default_branch,
            unapplied_releases: &mut None,
            memo: None,
        },
        due,
    )
}

/// `scratch.unapplied_releases` holds the release map of a shipment scan whose
/// merged search failed, so the next merged rows use it instead of waiting a
/// scan.
pub(super) fn fetch_scheduled_with_context_memo(
    source: FetchSource<'_>,
    scratch: FetchScratch<'_>,
    due: Due,
) -> FetchOutcome {
    let mut issues = Vec::new();
    let mine_due = due.includes(View::Mine);
    let shipments = mine_due && due.shipments() && source.cli.show_shipments();
    let merged_due = mine_due && source.cli.show_merged();
    let mut shipment_scan = shipments;
    let branch_error = if shipments || merged_due {
        resolve_default_branch(
            source.client,
            source.repo,
            scratch.default_branch,
            merged_due,
        )
    } else {
        None
    };
    let default_branch = scratch.default_branch.as_deref();

    let (commit_stats, mut release_map) =
        fetch_release_data(source, default_branch, due, &mut issues);
    if let (Some(branch), Some(stats)) = (default_branch, &commit_stats) {
        set_upcoming_url(&mut issues, source.repo, stats, branch);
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
        model::merged_search(
            source.repo,
            source.me,
            &timefmt::since_date(&source.cli.merged_window),
            branch,
        )
    });
    let requested =
        PrSectionsToFetch::for_due(source.cli, due, merged_query.as_deref(), default_branch);
    let (fetched_reviews, mine_sections) =
        fetch_pr_sections(source, requested, &mut issues, scratch.memo);
    let merged_nodes = mine_sections.merged_nodes;
    if mine_due
        && due.shipments()
        && !source.cli.show_shipments()
        && let Some(nodes) = merged_nodes.as_deref()
    {
        shipment_scan = true;
        release_map = fetch_merged_release_map(source, nodes, &mut issues);
    }
    let merged = apply_merged_releases(
        merged_nodes,
        release_map,
        scratch.unapplied_releases,
        shipment_scan,
        source.cli.show_merged(),
        source.cli.merged_limit,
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
    source: FetchSource<'_>,
    requested: PrSectionsToFetch<'_>,
    issues: &mut Vec<FetchIssue>,
    memo: Option<&mut model::RequiredContextMemo>,
) -> (FetchedReviewSections, FetchedMineSections) {
    if requested.reviews && (requested.mine || requested.queue || requested.merged.is_some()) {
        fetch_mine_reviews_sections(source, requested, issues, memo)
    } else {
        let reviews = fetch_review_sections(source, requested.reviews, issues);
        let mine = fetch_mine_sections(source, requested, issues, memo);
        (reviews, mine)
    }
}

fn mine_query_options(cli: &Cli) -> model::MineQueryOptions {
    model::MineQueryOptions {
        sort: cli.sort_open,
        no_draft: cli.no_draft,
        required_only: cli.required,
    }
}

fn fetch_mine_sections(
    source: FetchSource<'_>,
    sections: PrSectionsToFetch<'_>,
    issues: &mut Vec<FetchIssue>,
    mut required_context_memo: Option<&mut model::RequiredContextMemo>,
) -> FetchedMineSections {
    let mut context_cache = model::RequiredContextCache::default();
    if (sections.mine && sections.queue)
        || (sections.merged.is_some() && (sections.mine || sections.queue))
    {
        return fetch_combined_mine_sections(
            source,
            sections,
            &mut context_cache,
            issues,
            required_context_memo,
        );
    }

    let fetched = model::MineSectionResults {
        queue: sections.queue.then(|| {
            model::fetch_queue_with_context_memo(
                source.client,
                source.repo,
                source.cli.required,
                &mut context_cache,
                required_context_memo.as_deref_mut(),
            )
        }),
        mine: sections.mine.then(|| {
            model::fetch_my_prs_with_context_memo(
                source.client,
                source.repo,
                source.me,
                mine_query_options(source.cli),
                &mut context_cache,
                required_context_memo,
            )
        }),
        merged: sections
            .merged
            .map(|search| model::fetch_merged_with_errors(source.client, search)),
    };
    map_mine_section_results(source.cli, source.me, fetched, issues)
}

fn fetch_combined_mine_sections(
    source: FetchSource<'_>,
    sections: PrSectionsToFetch<'_>,
    context_cache: &mut model::RequiredContextCache,
    issues: &mut Vec<FetchIssue>,
    memo: Option<&mut model::RequiredContextMemo>,
) -> FetchedMineSections {
    match model::fetch_mine_sections_with_context_memo(
        source.client,
        source.repo,
        source.me,
        context_cache,
        model::MineSectionRequest {
            mine: mine_query_options(source.cli),
            include_mine: sections.mine,
            include_queue: sections.queue,
            merged: sections.merged,
        },
        memo,
    ) {
        Ok(fetched) => map_mine_section_results(source.cli, source.me, fetched, issues),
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
    source: FetchSource<'_>,
    default_branch: Option<&str>,
    due: Due,
    issues: &mut Vec<FetchIssue>,
) -> (Option<commits::CommitStats>, commits::ReleaseMap) {
    // Shipment counts also supply merged-row release annotations.
    let mine_due = due.includes(View::Mine);
    if mine_due && due.shipments() && source.cli.show_shipments() {
        match commits::fetch(
            source.client,
            source.repo,
            source.me,
            default_branch,
            source.cli.include_pre_releases,
        ) {
            Ok((stats, release_map, errors)) => {
                release_errors(errors, issues, true, source.cli.show_merged());
                (Some(stats), release_map)
            }
            Err(error) => {
                issues.push(FetchIssue::new(
                    FetchErrorTarget::Shipments(ShipmentFailure::Scan),
                    &error,
                ));
                if source.cli.show_merged() {
                    issues.push(FetchIssue::new(FetchErrorTarget::ReleaseMetadata, &error));
                }
                (
                    Some(commits::CommitStats::unavailable()),
                    commits::ReleaseMap::incomplete(),
                )
            }
        }
    } else if mine_due && !due.shipments() {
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
    source: FetchSource<'_>,
    want_reviews: bool,
    issues: &mut Vec<FetchIssue>,
) -> FetchedReviewSections {
    if !want_reviews {
        return FetchedReviewSections::default();
    }

    let since = timefmt::since_date(&source.cli.merged_window);
    match model::fetch_reviews_and_merged(
        source.client,
        source.repo,
        source.me,
        source.cli.review_scope.qualifier(),
        &since,
        source.cli.merged_limit,
    ) {
        Ok(fetched) => map_reviews_and_merged(source.cli, fetched, issues),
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
    source: FetchSource<'_>,
    sections: PrSectionsToFetch<'_>,
    issues: &mut Vec<FetchIssue>,
    memo: Option<&mut model::RequiredContextMemo>,
) -> (FetchedReviewSections, FetchedMineSections) {
    let since = timefmt::since_date(&source.cli.merged_window);
    let mut context_cache = model::RequiredContextCache::default();
    match model::fetch_mine_queue_reviews_with_context_memo(
        source.client,
        source.repo,
        source.me,
        &mut context_cache,
        model::WatchQueryOptions {
            requested_qualifier: source.cli.review_scope.qualifier(),
            since: &since,
            merged_limit: source.cli.merged_limit,
            mine: mine_query_options(source.cli),
            include_mine: sections.mine,
            include_queue: sections.queue,
            mine_merged: sections.merged,
        },
        memo,
    ) {
        Ok(fetched) => (
            map_reviews_and_merged(source.cli, fetched.reviews, issues),
            map_mine_section_results(source.cli, source.me, fetched.mine, issues),
        ),
        Err(error) => (
            failed_review_sections(&error, issues),
            failed_mine_sections(sections, &error, issues),
        ),
    }
}

#[cfg(test)]
mod tests;
