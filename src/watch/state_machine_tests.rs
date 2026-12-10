use super::{Armed, track_changes};
use crate::changes::{Changes, Tracker};
use crate::cli::{Cli, View};
use crate::commits::{Bucket, CommitStats, Count, Release, ReleaseRef};
use crate::fetch::{
    self, FetchIssue, FetchOutcome, FetchScope, FetchScratch, FetchSource, TestIssue,
};
use crate::github::{Repo, fake};
use crate::merged::{MergedRow, ReleaseStatus};
use crate::prs::PrRow;
use crate::queue::QueueRow;
use crate::reviews::{ReviewRow, ReviewedMergedRow};
use crate::schedule::{Due, Schedule};
use crate::status::Status;
use crate::test_support::{merged_row, queue_row, queued_open_row, review_row};
use crate::{Sections, timefmt};
use clap::Parser;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

const BASE_TS: &str = "2026-06-19T12:00:00Z";

#[derive(Clone, Debug)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9e37_79b9_7f4a_7c15))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        usize::try_from(self.next_u64() % (upper as u64)).expect("upper fits usize")
    }

    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.range(den) < num
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Profile {
    Full,
    MergedOnlyMetadata,
    ShipmentsOnly,
    NoShipments,
}

impl Profile {
    fn from_rng(rng: &mut Rng) -> Self {
        match rng.range(4) {
            0 => Self::Full,
            1 => Self::MergedOnlyMetadata,
            2 => Self::ShipmentsOnly,
            _ => Self::NoShipments,
        }
    }

    fn show_mine(self) -> bool {
        matches!(self, Self::Full | Self::NoShipments)
    }

    fn show_queue(self) -> bool {
        matches!(self, Self::Full | Self::NoShipments)
    }

    fn show_merged(self) -> bool {
        matches!(self, Self::Full | Self::MergedOnlyMetadata)
    }

    fn show_shipments(self) -> bool {
        matches!(self, Self::Full | Self::ShipmentsOnly)
    }

    fn shipments_enabled(self) -> bool {
        self.show_shipments() || self.show_merged()
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum CacheMode {
    Cold,
    CachedPopulated,
    CachedEmptyOpen,
    CachedMissingMerged,
}

impl CacheMode {
    fn from_rng(rng: &mut Rng) -> Self {
        match rng.range(4) {
            0 => Self::Cold,
            1 => Self::CachedPopulated,
            2 => Self::CachedEmptyOpen,
            _ => Self::CachedMissingMerged,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ScopeOutcome {
    Ok,
    Partial,
    Err,
}

impl ScopeOutcome {
    fn from_rng(rng: &mut Rng) -> Self {
        match rng.range(10) {
            0..=5 => Self::Ok,
            6..=7 => Self::Partial,
            _ => Self::Err,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ScanOutcome {
    Complete {
        capped: bool,
        untagged: bool,
    },
    WholeError,
    UpcomingError {
        compare_url_known: bool,
        same_url: bool,
        untagged: bool,
    },
    CountErrors {
        failed_mask: u8,
        same_tags: bool,
        same_urls: bool,
        with_upcoming_err: bool,
    },
    MetadataError {
        stale: bool,
    },
}

impl ScanOutcome {
    fn from_rng(rng: &mut Rng) -> Self {
        match rng.range(8) {
            0..=2 => Self::Complete {
                capped: rng.chance(1, 3),
                untagged: rng.chance(1, 4),
            },
            3 => Self::WholeError,
            4 => Self::UpcomingError {
                compare_url_known: rng.chance(2, 3),
                same_url: rng.chance(1, 2),
                untagged: rng.chance(1, 2),
            },
            5..=6 => {
                let mask = u8::try_from(1 + rng.range(3)).expect("mask fits u8");
                Self::CountErrors {
                    failed_mask: mask,
                    same_tags: rng.chance(2, 3),
                    same_urls: rng.chance(2, 3),
                    with_upcoming_err: rng.chance(1, 2),
                }
            }
            _ => Self::MetadataError {
                stale: rng.chance(1, 2),
            },
        }
    }
}

#[derive(Clone, Debug)]
struct Step {
    active: View,
    manual: bool,
    paused: bool,
    mine: ScopeOutcome,
    queue: ScopeOutcome,
    merged: ScopeOutcome,
    reviews: ScopeOutcome,
    reviewed_merged: ScopeOutcome,
    scan: ScanOutcome,
    mutation_seed: u64,
}

impl Step {
    fn random(rng: &mut Rng) -> Self {
        let correlated_err = rng.chance(1, 10);
        Self {
            active: if rng.chance(1, 2) {
                View::Mine
            } else {
                View::Reviews
            },
            manual: rng.chance(1, 5),
            paused: rng.chance(1, 4),
            mine: if correlated_err {
                ScopeOutcome::Err
            } else {
                ScopeOutcome::from_rng(rng)
            },
            queue: if correlated_err {
                ScopeOutcome::Err
            } else {
                ScopeOutcome::from_rng(rng)
            },
            merged: if correlated_err {
                ScopeOutcome::Err
            } else {
                ScopeOutcome::from_rng(rng)
            },
            reviews: if correlated_err {
                ScopeOutcome::Err
            } else {
                ScopeOutcome::from_rng(rng)
            },
            reviewed_merged: if correlated_err {
                ScopeOutcome::Err
            } else {
                ScopeOutcome::from_rng(rng)
            },
            scan: ScanOutcome::from_rng(rng),
            mutation_seed: rng.next_u64(),
        }
    }

    fn clean(active: View, manual: bool, paused: bool, mutation_seed: u64) -> Self {
        Self {
            active,
            manual,
            paused,
            mine: ScopeOutcome::Ok,
            queue: ScopeOutcome::Ok,
            merged: ScopeOutcome::Ok,
            reviews: ScopeOutcome::Ok,
            reviewed_merged: ScopeOutcome::Ok,
            scan: ScanOutcome::Complete {
                capped: false,
                untagged: false,
            },
            mutation_seed,
        }
    }
}

#[derive(Clone, Debug)]
struct World {
    open_prs: Vec<PrRow>,
    queue: Vec<QueueRow>,
    queue_eta: Option<i64>,
    merged: Vec<MergedRow>,
    releases: Vec<Release>,
    upcoming: Option<Bucket>,
    release_epoch: usize,
    reviews: Vec<ReviewRow>,
    reviews_total: Option<usize>,
    reviewed_merged: Vec<ReviewedMergedRow>,
}

fn pr_row(number: i64, status: Option<Status>) -> PrRow {
    let mut row = queued_open_row(number);
    row.status = status;
    row.queue = None;
    row
}

fn reviewed_merged_row(number: i64) -> ReviewedMergedRow {
    ReviewedMergedRow {
        number,
        title: format!("rev-merged-{number}"),
        branch: String::new(),
        author: "other".into(),
        url: format!("https://rev-merged/{number}"),
        merged_at: Some("2026-06-19T11:00:00Z".into()),
    }
}

fn release_ref(tag: &str) -> ReleaseRef {
    ReleaseRef {
        tag: tag.to_string(),
        url: format!("https://github.com/o/r/releases/tag/{tag}"),
    }
}

fn make_releases(epoch: usize, count_base: usize, capped: bool) -> Vec<Release> {
    let t1 = format!("v1.{epoch}.1");
    let t0 = format!("v1.{epoch}.0");
    vec![
        Release {
            tag: t1.clone(),
            count: Some(Count {
                mine: count_base + 1,
                capped,
            }),
            url: format!("https://github.com/o/r/releases/tag/{t1}"),
            published_at: Some("2026-06-19T10:00:00Z".into()),
        },
        Release {
            tag: t0.clone(),
            count: Some(Count {
                mine: count_base,
                capped: false,
            }),
            url: format!("https://github.com/o/r/releases/tag/{t0}"),
            published_at: Some("2026-06-18T10:00:00Z".into()),
        },
    ]
}

fn make_upcoming(tag: &str, count: usize, capped: bool) -> Bucket {
    Bucket {
        count: Count {
            mine: count,
            capped,
        },
        url: format!("https://github.com/o/r/compare/{tag}...main"),
    }
}

fn random_status(rng: &mut Rng) -> Option<Status> {
    match rng.range(4) {
        0 => Some(Status::Pending),
        1 => Some(Status::Pass),
        2 => Some(Status::Fail),
        _ => None,
    }
}

impl World {
    fn initial() -> Self {
        let releases = make_releases(0, 2, false);
        let upcoming = Some(make_upcoming(&releases[0].tag, 1, false));
        let mut m10 = merged_row(10);
        m10.release = ReleaseStatus::Shipped(release_ref(&releases[0].tag));
        let m11 = merged_row(11);
        Self {
            open_prs: vec![
                pr_row(1, Some(Status::Pending)),
                pr_row(2, Some(Status::Pass)),
            ],
            queue: vec![queue_row(1, true, true)],
            queue_eta: Some(120),
            merged: vec![m10, m11],
            releases,
            upcoming,
            release_epoch: 0,
            reviews: vec![review_row(20)],
            reviews_total: None,
            reviewed_merged: vec![reviewed_merged_row(30)],
        }
    }

    fn mutate(&mut self, seed: u64) {
        let mut rng = Rng::new(seed);
        // Open PR mutations: status flip, add/remove, reorder, or empty.
        match rng.range(5) {
            0 => {
                if let Some(first) = self.open_prs.first_mut() {
                    first.status = random_status(&mut rng);
                }
            }
            1 => {
                let id = i64::try_from(1 + rng.range(5)).expect("id fits i64");
                if let Some(pos) = self.open_prs.iter().position(|r| r.number == id) {
                    self.open_prs.remove(pos);
                } else {
                    self.open_prs.push(pr_row(id, random_status(&mut rng)));
                }
            }
            2 => self.open_prs.reverse(),
            3 => self.open_prs.clear(),
            _ => {}
        }

        // Queue mutation.
        if rng.chance(1, 2) {
            let n = i64::try_from(1 + rng.range(4)).expect("n fits i64");
            self.queue = if rng.chance(1, 4) {
                Vec::new()
            } else {
                vec![queue_row(n, rng.chance(1, 2), rng.chance(1, 2))]
            };
            self.queue_eta = rng.chance(1, 2).then(|| 60 * n);
        }

        // Merged PR mutations: newly merged, eviction, reappearance.
        match rng.range(4) {
            0 => {
                let id = i64::try_from(10 + rng.range(6)).expect("id fits i64");
                if !self.merged.iter().any(|r| r.number == id) {
                    self.merged.push(merged_row(id));
                }
            }
            1 => {
                if !self.merged.is_empty() {
                    self.merged.remove(0);
                }
            }
            2 => self.merged.clear(),
            _ => {}
        }

        // Reviews mutation.
        if rng.chance(1, 2) {
            let n = i64::try_from(20 + rng.range(5)).expect("n fits i64");
            self.reviews = if rng.chance(1, 4) {
                Vec::new()
            } else {
                vec![review_row(n)]
            };
            self.reviews_total = rng.chance(1, 3).then_some(55);
        }
        if rng.chance(1, 2) {
            let n = i64::try_from(30 + rng.range(5)).expect("n fits i64");
            self.reviewed_merged = if rng.chance(1, 4) {
                Vec::new()
            } else {
                vec![reviewed_merged_row(n)]
            };
        }
    }

    fn cached_sections(&self, profile: Profile, mode: CacheMode) -> Option<Sections> {
        if mode == CacheMode::Cold {
            return None;
        }
        let prs = profile.show_mine().then(|| {
            if mode == CacheMode::CachedEmptyOpen {
                Vec::new()
            } else {
                self.open_prs.clone()
            }
        });
        let merged = (profile.show_merged() && mode != CacheMode::CachedMissingMerged)
            .then(|| self.merged.clone());
        Some(Sections {
            prs,
            queue: profile.show_queue().then(|| self.queue.clone()),
            queue_next_eta: profile.show_queue().then_some(self.queue_eta).flatten(),
            merged,
            commits: profile.show_shipments().then(|| CommitStats::Available {
                upcoming: self.upcoming.clone(),
                releases: self.releases.clone(),
            }),
            reviews: Some(self.reviews.clone()),
            reviews_total: self.reviews_total,
            reviewed_merged: Some(self.reviewed_merged.clone()),
        })
    }
}

struct Materialized {
    outcome: FetchOutcome,
    raw_sections: Sections,
    raw_issues: Vec<TestIssue>,
    scan_attempted: bool,
}

struct ScanOutput {
    commits: Option<CommitStats>,
    fresh_tag: Option<String>,
    complete: bool,
}

fn materialize_fetch(world: &mut World, profile: Profile, due: Due, step: &Step) -> Materialized {
    let mut sections = Sections::EMPTY;
    let mut issues = Vec::new();
    let mine_due = due.includes(View::Mine);
    let show_shipments_scan = mine_due && due.shipments() && profile.show_shipments();
    let mut scan_attempted = show_shipments_scan;

    // 1. Shipment scan (emitted before GraphQL issues, matching fetch.rs).
    let mut scan_out = if show_shipments_scan {
        materialize_shipments_scan(world, profile, &step.scan, &mut issues)
    } else {
        ScanOutput {
            commits: None,
            fresh_tag: None,
            complete: false,
        }
    };
    sections.commits = scan_out.commits.take();

    // 2. Mine GraphQL sections (Queue, Mine, Merged).
    if mine_due {
        materialize_mine_graphql(MineBuildCtx {
            world,
            profile,
            shipments_due: due.shipments(),
            step,
            sections: &mut sections,
            issues: &mut issues,
            scan_out: &mut scan_out,
            scan_attempted: &mut scan_attempted,
        });
    }

    // 3. Reviews GraphQL sections.
    if due.includes(View::Reviews) {
        materialize_reviews_graphql(world, step, &mut sections, &mut issues);
    }

    let raw_sections = clone_sections(&sections);
    let outcome = FetchOutcome::test_outcome(sections, issues.clone(), scan_attempted);
    Materialized {
        outcome,
        raw_sections,
        raw_issues: issues,
        scan_attempted,
    }
}

struct MineBuildCtx<'a> {
    world: &'a mut World,
    profile: Profile,
    shipments_due: bool,
    step: &'a Step,
    sections: &'a mut Sections,
    issues: &'a mut Vec<TestIssue>,
    scan_out: &'a mut ScanOutput,
    scan_attempted: &'a mut bool,
}

fn materialize_mine_graphql(ctx: MineBuildCtx<'_>) {
    if ctx.profile.show_queue() {
        match ctx.step.queue {
            ScopeOutcome::Ok => {
                ctx.sections.queue = Some(ctx.world.queue.clone());
                ctx.sections.queue_next_eta = ctx.world.queue_eta;
            }
            ScopeOutcome::Partial => {
                ctx.sections.queue = Some(ctx.world.queue.clone());
                ctx.sections.queue_next_eta = ctx.world.queue_eta;
                ctx.issues.push(TestIssue::GraphqlPartial(
                    FetchScope::Queue,
                    "partial queue",
                ));
            }
            ScopeOutcome::Err => {
                ctx.issues
                    .push(TestIssue::GraphqlError(FetchScope::Queue, "queue err"));
            }
        }
    }

    if ctx.profile.show_mine() {
        match ctx.step.mine {
            ScopeOutcome::Ok => ctx.sections.prs = Some(ctx.world.open_prs.clone()),
            ScopeOutcome::Partial => {
                ctx.sections.prs = Some(ctx.world.open_prs.clone());
                ctx.issues
                    .push(TestIssue::GraphqlPartial(FetchScope::Mine, "partial mine"));
            }
            ScopeOutcome::Err => {
                ctx.issues
                    .push(TestIssue::GraphqlError(FetchScope::Mine, "mine err"));
            }
        }
    }

    if ctx.profile.show_merged() {
        match ctx.step.merged {
            ScopeOutcome::Ok | ScopeOutcome::Partial => {
                if ctx.step.merged == ScopeOutcome::Partial {
                    ctx.issues.push(TestIssue::GraphqlPartial(
                        FetchScope::Merged,
                        "partial merged",
                    ));
                }
                if ctx.shipments_due && !ctx.profile.show_shipments() {
                    *ctx.scan_attempted = true;
                    materialize_metadata_only_scan(
                        ctx.world,
                        &ctx.step.scan,
                        ctx.issues,
                        &mut ctx.scan_out.fresh_tag,
                        &mut ctx.scan_out.complete,
                    );
                }
                ctx.sections.merged = Some(build_merged_rows(
                    &ctx.world.merged,
                    ctx.scan_out.fresh_tag.as_deref(),
                    ctx.scan_out.complete,
                ));
            }
            ScopeOutcome::Err => {
                ctx.issues
                    .push(TestIssue::GraphqlError(FetchScope::Merged, "merged err"));
            }
        }
    }
}

fn materialize_reviews_graphql(
    world: &World,
    step: &Step,
    sections: &mut Sections,
    issues: &mut Vec<TestIssue>,
) {
    match step.reviews {
        ScopeOutcome::Ok => {
            sections.reviews = Some(world.reviews.clone());
            sections.reviews_total = world.reviews_total;
        }
        ScopeOutcome::Partial => {
            sections.reviews = Some(world.reviews.clone());
            sections.reviews_total = world.reviews_total;
            issues.push(TestIssue::GraphqlPartial(
                FetchScope::Reviews,
                "partial reviews",
            ));
        }
        ScopeOutcome::Err => {
            issues.push(TestIssue::GraphqlError(FetchScope::Reviews, "reviews err"));
        }
    }
    match step.reviewed_merged {
        ScopeOutcome::Ok => sections.reviewed_merged = Some(world.reviewed_merged.clone()),
        ScopeOutcome::Partial => {
            sections.reviewed_merged = Some(world.reviewed_merged.clone());
            issues.push(TestIssue::GraphqlPartial(
                FetchScope::ReviewedMerged,
                "partial rev-merged",
            ));
        }
        ScopeOutcome::Err => {
            issues.push(TestIssue::GraphqlError(
                FetchScope::ReviewedMerged,
                "rev-merged err",
            ));
        }
    }
}

fn materialize_shipments_scan(
    world: &mut World,
    profile: Profile,
    scan: &ScanOutcome,
    issues: &mut Vec<TestIssue>,
) -> ScanOutput {
    match *scan {
        ScanOutcome::Complete { capped, untagged } => {
            materialize_complete_scan(world, capped, untagged)
        }
        ScanOutcome::WholeError => {
            issues.push(TestIssue::ShipmentScanError("http 500"));
            if profile.show_merged() {
                issues.push(TestIssue::ReleaseMetadataError {
                    stale: false,
                    message: "http 500",
                });
            }
            ScanOutput {
                commits: Some(CommitStats::Unavailable),
                fresh_tag: None,
                complete: false,
            }
        }
        ScanOutcome::UpcomingError {
            compare_url_known,
            same_url,
            untagged,
        } => materialize_upcoming_error(world, compare_url_known, same_url, untagged, issues),
        ScanOutcome::CountErrors {
            failed_mask,
            same_tags,
            same_urls,
            with_upcoming_err,
        } => materialize_count_errors(
            world,
            profile,
            (failed_mask, same_tags, same_urls, with_upcoming_err),
            issues,
        ),
        ScanOutcome::MetadataError { stale } => {
            if !profile.show_merged() {
                issues.push(TestIssue::ShipmentScanError("scan err"));
                return ScanOutput {
                    commits: Some(CommitStats::Unavailable),
                    fresh_tag: None,
                    complete: false,
                };
            }
            issues.push(TestIssue::ReleaseMetadataError {
                stale,
                message: "metadata err",
            });
            ScanOutput {
                commits: Some(CommitStats::Available {
                    upcoming: world.upcoming.clone(),
                    releases: world.releases.clone(),
                }),
                fresh_tag: None,
                complete: false,
            }
        }
    }
}

fn materialize_complete_scan(world: &mut World, capped: bool, untagged: bool) -> ScanOutput {
    world.release_epoch += 1;
    if untagged {
        let upcoming = Some(Bucket {
            count: Count {
                mine: 1 + (world.release_epoch % 2),
                capped,
            },
            url: "https://github.com/o/r/commits/main".into(),
        });
        world.releases = Vec::new();
        world.upcoming = upcoming.clone();
        return ScanOutput {
            commits: Some(CommitStats::Available {
                upcoming,
                releases: Vec::new(),
            }),
            fresh_tag: None,
            complete: true,
        };
    }
    let releases = make_releases(world.release_epoch, 2 + (world.release_epoch % 3), capped);
    let upcoming = Some(make_upcoming(
        &releases[0].tag,
        1 + (world.release_epoch % 2),
        capped,
    ));
    let fresh_tag = Some(releases[0].tag.clone());
    world.releases = releases.clone();
    world.upcoming = upcoming.clone();
    ScanOutput {
        commits: Some(CommitStats::Available { upcoming, releases }),
        fresh_tag,
        complete: true,
    }
}

fn materialize_upcoming_error(
    world: &mut World,
    compare_url_known: bool,
    same_url: bool,
    untagged: bool,
    issues: &mut Vec<TestIssue>,
) -> ScanOutput {
    if untagged {
        let url = compare_url_known.then(|| {
            if same_url {
                "https://github.com/o/r/commits/main".to_string()
            } else {
                "https://github.com/o/r/commits/develop".to_string()
            }
        });
        issues.push(TestIssue::UpcomingError {
            compare_url: url,
            message: "upcoming err",
        });
        return ScanOutput {
            commits: Some(CommitStats::Available {
                upcoming: None,
                releases: Vec::new(),
            }),
            fresh_tag: None,
            complete: true,
        };
    }
    if !same_url || world.releases.is_empty() {
        world.release_epoch += 1;
        world.releases = make_releases(world.release_epoch, 3, false);
    }
    let url = compare_url_known.then(|| {
        format!(
            "https://github.com/o/r/compare/{}...main",
            world.releases[0].tag
        )
    });
    issues.push(TestIssue::UpcomingError {
        compare_url: url,
        message: "upcoming err",
    });
    ScanOutput {
        commits: Some(CommitStats::Available {
            upcoming: None,
            releases: world.releases.clone(),
        }),
        fresh_tag: Some(world.releases[0].tag.clone()),
        complete: true,
    }
}

fn materialize_count_errors(
    world: &mut World,
    profile: Profile,
    opts: (u8, bool, bool, bool),
    issues: &mut Vec<TestIssue>,
) -> ScanOutput {
    let (failed_mask, same_tags, same_urls, with_upcoming_err) = opts;
    if !same_tags || world.releases.is_empty() {
        world.release_epoch += 1;
        world.releases = make_releases(world.release_epoch, 4, false);
    }
    let mut releases = world.releases.clone();
    if !same_urls && let Some(first) = releases.first_mut() {
        first.url = format!("{}/alt", first.url);
    }
    let upcoming = if with_upcoming_err {
        issues.push(TestIssue::UpcomingError {
            compare_url: Some(format!(
                "https://github.com/o/r/compare/{}...main",
                releases[0].tag
            )),
            message: "upcoming rate limited",
        });
        None
    } else {
        Some(make_upcoming(&releases[0].tag, 2, false))
    };
    for (idx, rel) in releases.iter_mut().enumerate() {
        if (failed_mask & (1 << idx)) != 0 {
            rel.count = None;
            issues.push(TestIssue::ReleaseCountError {
                tag: rel.tag.clone(),
                message: "rate limited",
            });
        }
    }
    if profile.show_merged() {
        issues.push(TestIssue::ReleaseMetadataError {
            stale: true,
            message: "rate limited",
        });
    }
    let fresh_tag = ((failed_mask & 1) == 0).then(|| releases[0].tag.clone());
    ScanOutput {
        commits: Some(CommitStats::Available { upcoming, releases }),
        fresh_tag,
        complete: false,
    }
}

fn materialize_metadata_only_scan(
    world: &mut World,
    scan: &ScanOutcome,
    issues: &mut Vec<TestIssue>,
    fresh_tag: &mut Option<String>,
    complete: &mut bool,
) {
    match *scan {
        ScanOutcome::Complete { .. } => {
            world.release_epoch += 1;
            world.releases = make_releases(world.release_epoch, 2, false);
            *fresh_tag = Some(world.releases[0].tag.clone());
            *complete = true;
        }
        ScanOutcome::MetadataError { stale } => {
            issues.push(TestIssue::ReleaseMetadataError {
                stale,
                message: "meta err",
            });
            *complete = false;
        }
        _ => {
            issues.push(TestIssue::ReleaseMetadataError {
                stale: false,
                message: "meta scan err",
            });
            *complete = false;
        }
    }
}

fn build_merged_rows(
    base: &[MergedRow],
    fresh_tag: Option<&str>,
    complete: bool,
) -> Vec<MergedRow> {
    base.iter()
        .map(|row| {
            let mut row = row.clone();
            row.release = match fresh_tag {
                Some(tag) if row.number % 2 == 0 => ReleaseStatus::Shipped(release_ref(tag)),
                _ if complete => ReleaseStatus::Unshipped,
                _ => ReleaseStatus::Unknown,
            };
            row
        })
        .collect()
}

fn clone_sections(s: &Sections) -> Sections {
    Sections {
        merged: s.merged.clone(),
        queue: s.queue.clone(),
        queue_next_eta: s.queue_next_eta,
        prs: s.prs.clone(),
        commits: s.commits.clone(),
        reviews: s.reviews.clone(),
        reviews_total: s.reviews_total,
        reviewed_merged: s.reviewed_merged.clone(),
    }
}

struct Sut {
    schedule: Schedule,
    last_good: Option<Sections>,
    fetch_issues: Vec<FetchIssue>,
    prev: Option<Tracker>,
    armed: Armed,
    unread: Changes,
}

impl Sut {
    fn new(cached: Option<Sections>) -> Self {
        let prev = cached
            .as_ref()
            .map(|s| Tracker::build(s.prs.as_deref(), s.merged.as_deref()));
        Self {
            schedule: Schedule::default(),
            last_good: cached,
            fetch_issues: Vec::new(),
            prev,
            armed: Armed::default(),
            unread: Changes::default(),
        }
    }
}

#[derive(Clone, Copy)]
struct Stamp {
    round: u64,
    tick: i64,
}

struct Oracle {
    // Storage
    sections: Sections,
    has_sections: bool,
    issues: Vec<(FetchScope, String)>,
    // Bell
    open_snap: Option<HashMap<i64, Option<Status>>>,
    merged_snap: Option<HashSet<i64>>,
    open_armed: bool,
    merged_armed: bool,
    // Cadence
    refresh: u64,
    mine_refreshes: u64,
    last_mine: Option<u64>,
    last_reviews: Option<u64>,
    shipments_at_mine_refresh: Option<u64>,
    // Freshness
    mine_age: Option<Stamp>,
    reviews_age: Option<Stamp>,
    mine_data: Option<Stamp>,
    shipments: Option<Stamp>,
}

impl Oracle {
    fn new(cached: Option<&Sections>) -> Self {
        let open_snap = cached.and_then(|s| {
            s.prs
                .as_ref()
                .map(|rows| rows.iter().map(|r| (r.number, r.status)).collect())
        });
        let merged_snap = cached.and_then(|s| {
            s.merged
                .as_ref()
                .map(|rows| rows.iter().map(|r| r.number).collect())
        });
        Self {
            sections: cached.map_or(Sections::EMPTY, clone_sections),
            has_sections: cached.is_some(),
            issues: Vec::new(),
            open_snap,
            merged_snap,
            open_armed: false,
            merged_armed: false,
            refresh: 0,
            mine_refreshes: 0,
            last_mine: None,
            last_reviews: None,
            shipments_at_mine_refresh: None,
            mine_age: None,
            reviews_age: None,
            mine_data: None,
            shipments: None,
        }
    }

    fn expected_admit(&mut self, step: &Step, shipments_enabled: bool) -> Option<Due> {
        if !(self.refresh == 0 || step.manual || !step.paused) {
            return None;
        }
        self.refresh += 1;
        let mine = step.active == View::Mine
            || step.manual
            || self.last_mine.is_none_or(|l| self.refresh - l >= 2);
        let reviews = step.active == View::Reviews
            || step.manual
            || self.last_reviews.is_none_or(|l| self.refresh - l >= 2);
        let next_m = self.mine_refreshes + u64::from(mine);
        let shipments = shipments_enabled
            && mine
            && (step.manual
                || self
                    .shipments_at_mine_refresh
                    .is_none_or(|s| next_m - s >= 2));
        Some(Due::new(mine, reviews, shipments))
    }

    fn apply_refresh(
        &mut self,
        due: Due,
        tick: i64,
        raw: &Sections,
        raw_issues: &[TestIssue],
        scan_attempted: bool,
    ) -> (Changes, bool) {
        self.record_cadence_and_freshness(due, tick, raw, raw_issues, scan_attempted);
        self.reconcile_storage_and_issues(due, raw, raw_issues);
        self.advance_bell()
    }

    fn record_cadence_and_freshness(
        &mut self,
        due: Due,
        tick: i64,
        raw: &Sections,
        raw_issues: &[TestIssue],
        scan_attempted: bool,
    ) {
        let stamp = Stamp {
            round: self.refresh,
            tick,
        };
        let mine_hard_err = raw_issues.iter().any(|i| is_view_hard_err(i, View::Mine));
        let reviews_hard_err = raw_issues
            .iter()
            .any(|i| is_view_hard_err(i, View::Reviews));
        let scan_hard_err = raw_issues.iter().any(is_scan_hard_err);
        let fresh_shipments = match &raw.commits {
            Some(CommitStats::Available { upcoming, releases }) => {
                upcoming.is_some()
                    || releases.iter().any(|release| release.count.is_some())
                    || !scan_hard_err
            }
            Some(CommitStats::Unavailable) | None => false,
        };
        let mine_has_data =
            raw.prs.is_some() || raw.queue.is_some() || raw.merged.is_some() || fresh_shipments;
        let reviews_has_data = raw.reviews.is_some() || raw.reviewed_merged.is_some();

        if due.includes(View::Mine) && mine_has_data {
            self.mine_data = Some(stamp);
        }
        if due.includes(View::Mine) {
            self.mine_refreshes += 1;
        }
        if due.includes(View::Mine) && !mine_hard_err {
            self.last_mine = Some(self.refresh);
            if mine_has_data {
                self.mine_age = Some(stamp);
            }
        }
        if due.includes(View::Reviews) && !reviews_hard_err {
            self.last_reviews = Some(self.refresh);
            if reviews_has_data {
                self.reviews_age = Some(stamp);
            }
        }
        if due.shipments() && scan_attempted && !scan_hard_err {
            self.shipments = Some(stamp);
            self.shipments_at_mine_refresh = Some(self.mine_refreshes);
        }
    }

    fn reconcile_storage_and_issues(&mut self, due: Due, raw: &Sections, raw_issues: &[TestIssue]) {
        let mut prev = if self.has_sections {
            clone_sections(&self.sections)
        } else {
            Sections::EMPTY
        };
        let mut next = clone_sections(raw);

        if !due.shipments() {
            next.commits = prev.commits.take();
            let shipped = shipped_map(prev.merged.as_deref());
            if let Some(rows) = &mut next.merged {
                for row in rows {
                    if let Some(rel) = shipped.get(&row.number) {
                        row.release = ReleaseStatus::Shipped(rel.clone());
                    }
                }
            }
        }
        if !due.includes(View::Mine) {
            next.merged = prev.merged.take();
            next.queue = prev.queue.take();
            next.queue_next_eta = prev.queue_next_eta.take();
            next.prs = prev.prs.take();
        }
        if !due.includes(View::Reviews) {
            next.reviews = prev.reviews.take();
            next.reviews_total = prev.reviews_total.take();
            next.reviewed_merged = prev.reviewed_merged.take();
        }

        let mut fresh_lines = Vec::new();
        for issue in raw_issues {
            fresh_lines.push(reconcile_one_issue(issue, &mut next, &mut prev));
        }

        let carried: Vec<_> = self
            .issues
            .iter()
            .filter(|(scope, _)| {
                !due.includes(scope_view(*scope)) || (!due.shipments() && is_scan_scope(*scope))
            })
            .cloned()
            .collect();
        fresh_lines.extend(carried);
        fresh_lines.sort_by_key(|(scope, _)| scope_view(*scope) == View::Reviews);

        self.sections = next;
        self.has_sections = true;
        self.issues = fresh_lines;
    }

    fn advance_bell(&mut self) -> (Changes, bool) {
        let open_issue = self.issues.iter().any(|(s, _)| *s == FetchScope::Mine);
        let merged_issue = self.issues.iter().any(|(s, _)| *s == FetchScope::Merged);

        let next_open = if open_issue {
            self.open_snap.clone()
        } else {
            self.sections
                .prs
                .as_ref()
                .map(|rows| rows.iter().map(|r| (r.number, r.status)).collect())
        };
        let next_merged = if merged_issue {
            self.merged_snap.clone()
        } else {
            self.sections
                .merged
                .as_ref()
                .map(|rows| rows.iter().map(|r| r.number).collect())
        };

        let status_changed = match (&next_open, &self.open_snap) {
            (Some(curr), Some(prev)) => curr
                .iter()
                .filter(|(n, st)| matches!(prev.get(n), Some(p) if p != *st))
                .map(|(n, _)| *n)
                .collect(),
            _ => HashSet::new(),
        };
        let newly_merged = match (&next_merged, &self.merged_snap) {
            (Some(curr), Some(prev)) => curr.difference(prev).copied().collect(),
            _ => HashSet::new(),
        };

        let ring = (self.open_armed && !status_changed.is_empty())
            || (self.merged_armed && !newly_merged.is_empty());
        self.open_snap = next_open;
        self.merged_snap = next_merged;
        self.open_armed |= !open_issue;
        self.merged_armed |= !merged_issue;

        (
            Changes {
                status_changed,
                newly_merged,
            },
            ring,
        )
    }

    fn expected_age_note(&self, view: View, now_tick: i64) -> Option<String> {
        let (shown, other) = match view {
            View::Mine => (self.mine_age?, self.reviews_age?),
            View::Reviews => (self.reviews_age?, self.mine_age?),
        };
        if shown.round >= other.round {
            return None;
        }
        Some(format_age(now_tick - shown.tick))
    }

    fn expected_shipments_age_note(&self, now_tick: i64) -> Option<String> {
        let scan = self.shipments?;
        let mine = self.mine_data?;
        if scan.round >= mine.round {
            return None;
        }
        Some(format_age(now_tick - scan.tick))
    }
}

fn format_age(mins: i64) -> String {
    if mins <= 0 {
        "updated just now".into()
    } else {
        format!("updated {mins}m ago")
    }
}

fn scope_view(scope: FetchScope) -> View {
    match scope {
        FetchScope::Reviews | FetchScope::ReviewedMerged => View::Reviews,
        _ => View::Mine,
    }
}

fn is_scan_scope(scope: FetchScope) -> bool {
    matches!(
        scope,
        FetchScope::Upcoming | FetchScope::Shipments | FetchScope::ReleaseMetadata
    )
}

fn is_view_hard_err(issue: &TestIssue, view: View) -> bool {
    matches!(issue, TestIssue::GraphqlError(scope, _) if scope_view(*scope) == view)
}

fn is_scan_hard_err(issue: &TestIssue) -> bool {
    matches!(
        issue,
        TestIssue::UpcomingError { .. }
            | TestIssue::ShipmentScanError(_)
            | TestIssue::ReleaseCountError { .. }
            | TestIssue::ReleaseMetadataError { .. }
    )
}

fn shipped_map(rows: Option<&[MergedRow]>) -> HashMap<i64, ReleaseRef> {
    rows.into_iter()
        .flatten()
        .filter_map(|row| row.release.shipped().map(|rel| (row.number, rel.clone())))
        .collect()
}

fn reconcile_one_issue(
    issue: &TestIssue,
    next: &mut Sections,
    prev: &mut Sections,
) -> (FetchScope, String) {
    match issue {
        TestIssue::GraphqlPartial(scope, msg) => (
            *scope,
            format!("warning: {} partial data: {msg}", scope.label()),
        ),
        TestIssue::GraphqlError(scope, msg) => reconcile_graphql_error(*scope, msg, next, prev),
        TestIssue::ShipmentScanError(msg) => {
            let mut stale = false;
            if !matches!(next.commits, Some(CommitStats::Available { .. }))
                && prev.commits.as_ref().is_some_and(CommitStats::is_available)
            {
                next.commits = prev.commits.take();
                stale = matches!(
                    &next.commits,
                    Some(CommitStats::Available { upcoming, releases })
                        if upcoming.is_some() || releases.iter().any(|r| r.count.is_some())
                );
            }
            (
                FetchScope::Shipments,
                error_line(FetchScope::Shipments, stale, msg),
            )
        }
        TestIssue::ReleaseCountError { tag, message } => {
            let stale = if let Some(CommitStats::Available { releases, .. }) = next.commits.as_mut()
            {
                oracle_retain_release_count(releases, prev.commits.as_ref(), tag)
            } else {
                false
            };
            let full_msg = format!("{tag}: {message}");
            (
                FetchScope::Shipments,
                error_line(FetchScope::Shipments, stale, &full_msg),
            )
        }
        TestIssue::UpcomingError {
            compare_url,
            message,
        } => reconcile_upcoming_error(compare_url.as_deref(), message, next, prev),
        TestIssue::ReleaseMetadataError { stale, message } => {
            reconcile_metadata_error(*stale, message, next, prev)
        }
    }
}

fn reconcile_graphql_error(
    scope: FetchScope,
    msg: &str,
    next: &mut Sections,
    prev: &mut Sections,
) -> (FetchScope, String) {
    let stale = match scope {
        FetchScope::Mine => retain_opt(&mut next.prs, &mut prev.prs),
        FetchScope::Queue => {
            let s = retain_opt(&mut next.queue, &mut prev.queue);
            if s {
                next.queue_next_eta = prev.queue_next_eta.take();
            }
            s
        }
        FetchScope::Merged => retain_opt(&mut next.merged, &mut prev.merged),
        FetchScope::Reviews => {
            let s = retain_opt(&mut next.reviews, &mut prev.reviews);
            if s {
                next.reviews_total = prev.reviews_total.take();
            }
            s
        }
        FetchScope::ReviewedMerged => {
            retain_opt(&mut next.reviewed_merged, &mut prev.reviewed_merged)
        }
        _ => unreachable!("non-GraphQL scope in GraphqlError"),
    };
    (scope, error_line(scope, stale, msg))
}

fn reconcile_upcoming_error(
    compare_url: Option<&str>,
    message: &str,
    next: &mut Sections,
    prev: &mut Sections,
) -> (FetchScope, String) {
    let mut stale = false;
    if let Some(CommitStats::Available { upcoming, .. }) = next.commits.as_mut() {
        *upcoming = None;
        if let Some(CommitStats::Available {
            upcoming: Some(bucket),
            ..
        }) = prev.commits.as_ref()
            && compare_url == Some(bucket.url.as_str())
        {
            *upcoming = Some(bucket.clone());
            stale = true;
        }
    } else if next.commits.is_none()
        && let Some(CommitStats::Available { releases, .. }) = prev.commits.take()
    {
        next.commits = Some(CommitStats::Available {
            upcoming: None,
            releases,
        });
    }
    (
        FetchScope::Upcoming,
        error_line(FetchScope::Upcoming, stale, message),
    )
}

fn reconcile_metadata_error(
    stale: bool,
    message: &str,
    next: &mut Sections,
    prev: &Sections,
) -> (FetchScope, String) {
    let shipped = shipped_map(prev.merged.as_deref());
    let is_stale = stale || !shipped.is_empty();
    if let Some(rows) = &mut next.merged {
        for row in rows {
            if !matches!(row.release, ReleaseStatus::Shipped(_)) {
                row.release = shipped
                    .get(&row.number)
                    .map_or(ReleaseStatus::Unknown, |rel| {
                        ReleaseStatus::Shipped(rel.clone())
                    });
            }
        }
    }
    (
        FetchScope::ReleaseMetadata,
        error_line(FetchScope::ReleaseMetadata, is_stale, message),
    )
}

fn oracle_retain_release_count(
    fresh: &mut [Release],
    previous: Option<&CommitStats>,
    tag: &str,
) -> bool {
    let Some(CommitStats::Available {
        releases: prev_releases,
        ..
    }) = previous
    else {
        return false;
    };
    let same_tags = fresh.len() == prev_releases.len()
        && fresh.iter().zip(prev_releases).all(|(f, p)| f.tag == p.tag);
    if !same_tags {
        return false;
    }
    let Some((rel, old)) = fresh
        .iter_mut()
        .zip(prev_releases)
        .find(|(r, _)| r.tag == tag && r.count.is_none())
    else {
        return false;
    };
    if old.url != rel.url || old.count.is_none() {
        return false;
    }
    rel.count = old.count;
    true
}

fn retain_opt<T>(fresh: &mut Option<T>, prev: &mut Option<T>) -> bool {
    if let Some(data) = prev.take() {
        *fresh = Some(data);
        true
    } else {
        false
    }
}

fn error_line(scope: FetchScope, stale: bool, msg: &str) -> String {
    format!(
        "error: {} {}: {msg}",
        scope.label(),
        if stale { "stale" } else { "unavailable" }
    )
}

struct TraceCtx {
    name: String,
    seed: u64,
    profile: Profile,
    cache_mode: CacheMode,
    history: Vec<String>,
}

impl TraceCtx {
    fn format_failure(&self, step_idx: usize, detail: &str) -> String {
        let mut out = format!(
            "state-machine invariant failed: name={} seed={} profile={:?} cache={:?} step={step_idx}\n{detail}\nhistory:\n",
            self.name, self.seed, self.profile, self.cache_mode
        );
        for line in &self.history {
            let _ = writeln!(out, "  {line}");
        }
        out
    }
}

fn assert_storage(oracle: &Oracle, sut: &Sut, ctx: &TraceCtx, step_idx: usize) {
    assert_eq!(
        sut.last_good.is_some(),
        oracle.has_sections,
        "{}",
        ctx.format_failure(step_idx, "last_good presence mismatch")
    );
    if let Some(actual) = &sut.last_good {
        assert_eq!(
            actual.prs,
            oracle.sections.prs,
            "{}",
            ctx.format_failure(step_idx, "prs storage mismatch")
        );
        assert_eq!(
            actual.queue,
            oracle.sections.queue,
            "{}",
            ctx.format_failure(step_idx, "queue storage mismatch")
        );
        assert_eq!(
            actual.queue_next_eta,
            oracle.sections.queue_next_eta,
            "{}",
            ctx.format_failure(step_idx, "queue_next_eta mismatch")
        );
        assert_eq!(
            actual.merged,
            oracle.sections.merged,
            "{}",
            ctx.format_failure(step_idx, "merged storage mismatch")
        );
        assert_eq!(
            actual.commits,
            oracle.sections.commits,
            "{}",
            ctx.format_failure(step_idx, "commits storage mismatch")
        );
        assert_eq!(
            actual.reviews,
            oracle.sections.reviews,
            "{}",
            ctx.format_failure(step_idx, "reviews storage mismatch")
        );
        assert_eq!(
            actual.reviews_total,
            oracle.sections.reviews_total,
            "{}",
            ctx.format_failure(step_idx, "reviews_total mismatch")
        );
        assert_eq!(
            actual.reviewed_merged,
            oracle.sections.reviewed_merged,
            "{}",
            ctx.format_failure(step_idx, "reviewed_merged storage mismatch")
        );
    }
    let actual_lines: Vec<String> = sut.fetch_issues.iter().map(FetchIssue::line).collect();
    let expected_lines: Vec<String> = oracle.issues.iter().map(|(_, l)| l.clone()).collect();
    assert_eq!(
        actual_lines,
        expected_lines,
        "{}",
        ctx.format_failure(step_idx, "issues mismatch")
    );
}

fn assert_bell(
    oracle: &Oracle,
    sut: &Sut,
    actual: (&Changes, bool),
    expected: (&Changes, bool),
    ctx: &TraceCtx,
    step_idx: usize,
) {
    assert_eq!(
        actual.0.status_changed,
        expected.0.status_changed,
        "{}",
        ctx.format_failure(step_idx, "status_changed mismatch")
    );
    assert_eq!(
        actual.0.newly_merged,
        expected.0.newly_merged,
        "{}",
        ctx.format_failure(step_idx, "newly_merged mismatch")
    );
    assert_eq!(
        actual.1,
        expected.1,
        "{}",
        ctx.format_failure(step_idx, "bell ring mismatch")
    );
    assert_eq!(
        sut.armed.open,
        oracle.open_armed,
        "{}",
        ctx.format_failure(step_idx, "armed.open mismatch")
    );
    assert_eq!(
        sut.armed.merged,
        oracle.merged_armed,
        "{}",
        ctx.format_failure(step_idx, "armed.merged mismatch")
    );
}

fn assert_cadence(
    oracle: &Oracle,
    sut: &Sut,
    actual_due: Option<Due>,
    expected_due: Option<Due>,
    ctx: &TraceCtx,
    step_idx: usize,
) {
    assert_eq!(
        actual_due,
        expected_due,
        "{}",
        ctx.format_failure(step_idx, "admit Due mismatch")
    );
    assert_eq!(
        sut.schedule.last_success_round(View::Mine),
        oracle.last_mine,
        "{}",
        ctx.format_failure(step_idx, "last_success_round(Mine) mismatch")
    );
    assert_eq!(
        sut.schedule.last_success_round(View::Reviews),
        oracle.last_reviews,
        "{}",
        ctx.format_failure(step_idx, "last_success_round(Reviews) mismatch")
    );
    assert_eq!(
        sut.schedule.shipments_at_mine_refresh(),
        oracle.shipments_at_mine_refresh,
        "{}",
        ctx.format_failure(step_idx, "shipments_at_mine_refresh mismatch")
    );
}

fn assert_freshness(
    oracle: &Oracle,
    sut: &Sut,
    now: chrono::DateTime<chrono::Utc>,
    tick: i64,
    ctx: &TraceCtx,
    step_idx: usize,
) {
    for view in [View::Mine, View::Reviews] {
        assert_eq!(
            sut.schedule.age_note(view, now),
            oracle.expected_age_note(view, tick),
            "{}",
            ctx.format_failure(step_idx, &format!("age_note({view:?}) mismatch"))
        );
    }
    assert_eq!(
        sut.schedule.shipments_age_note(now),
        oracle.expected_shipments_age_note(tick),
        "{}",
        ctx.format_failure(step_idx, "shipments_age_note mismatch")
    );
}

fn run_trace(name: &str, seed: u64, profile: Profile, cache_mode: CacheMode, steps: &[Step]) {
    let start = timefmt::parse_ts(BASE_TS).expect("valid base timestamp");
    let mut world = World::initial();
    let cached = world.cached_sections(profile, cache_mode);
    let mut oracle = Oracle::new(cached.as_ref());
    let mut sut = Sut::new(cached);
    let mut ctx = TraceCtx {
        name: name.to_string(),
        seed,
        profile,
        cache_mode,
        history: Vec::with_capacity(steps.len()),
    };

    for (idx, step) in steps.iter().enumerate() {
        let tick = i64::try_from(idx).expect("idx fits i64");
        let now = start + chrono::TimeDelta::minutes(tick);
        world.mutate(step.mutation_seed);

        let expected_due = oracle.expected_admit(step, profile.shipments_enabled());
        let actual_due = sut.schedule.admit(
            step.active,
            step.manual,
            step.paused,
            profile.shipments_enabled(),
        );

        let mut actual_changes = Changes::default();
        let mut actual_ring = false;
        let mut expected_changes = Changes::default();
        let mut expected_ring = false;

        if let Some(due) = actual_due {
            let mat = materialize_fetch(&mut world, profile, due, step);
            let facts = mat.outcome.refresh_facts();
            sut.schedule.record(due, facts, now);
            let (sections, issues) = mat
                .outcome
                .merge(
                    sut.last_good.take(),
                    std::mem::take(&mut sut.fetch_issues),
                    due,
                )
                .into_parts();
            let (changes, ring) = track_changes(&mut sut.prev, &mut sut.armed, &sections, &issues);
            sut.unread.extend(changes.clone());
            sut.last_good = Some(sections);
            sut.fetch_issues = issues;
            actual_changes = changes;
            actual_ring = ring;

            let (exp_c, exp_r) = oracle.apply_refresh(
                due,
                tick,
                &mat.raw_sections,
                &mat.raw_issues,
                mat.scan_attempted,
            );
            expected_changes = exp_c;
            expected_ring = exp_r;
        }

        ctx.history.push(format!(
            "t={tick} active={:?} manual={} paused={} due={actual_due:?} scan={:?} ring={actual_ring}",
            step.active, step.manual, step.paused, step.scan
        ));

        assert_cadence(&oracle, &sut, actual_due, expected_due, &ctx, idx);
        assert_storage(&oracle, &sut, &ctx, idx);
        assert_bell(
            &oracle,
            &sut,
            (&actual_changes, actual_ring),
            (&expected_changes, expected_ring),
            &ctx,
            idx,
        );
        assert_freshness(&oracle, &sut, now, tick, &ctx, idx);
    }
}

fn with_seeded_tail(prefix: Vec<Step>, seed: u64) -> Vec<Step> {
    let mut rng = Rng::new(seed);
    let target = 10 + rng.range(21);
    let mut steps = prefix;
    while steps.len() < target {
        steps.push(Step::random(&mut rng));
    }
    steps
}

#[test]
fn seeded_state_machine_256_seeds() {
    for seed in 0..256u64 {
        let mut rng = Rng::new(seed);
        let profile = Profile::from_rng(&mut rng);
        let cache_mode = CacheMode::from_rng(&mut rng);
        let len = 10 + rng.range(21);
        let steps: Vec<Step> = (0..len).map(|_| Step::random(&mut rng)).collect();
        run_trace("seeded", seed, profile, cache_mode, &steps);
    }
}

#[test]
fn witness_116_mine_round_counting_and_rest_only() {
    let prefix = vec![
        Step::clean(View::Mine, false, false, 101),
        Step {
            mine: ScopeOutcome::Err,
            ..Step::clean(View::Mine, false, false, 102)
        },
        Step {
            scan: ScanOutcome::WholeError,
            ..Step::clean(View::Mine, false, false, 103)
        },
        Step::clean(View::Reviews, false, false, 104),
    ];
    run_trace(
        "witness_116",
        116,
        Profile::Full,
        CacheMode::Cold,
        &with_seeded_tail(prefix, 116),
    );
}

#[test]
fn witness_b5dbced_independent_arming_and_cached_baseline() {
    let prefix = vec![
        Step {
            mine: ScopeOutcome::Ok,
            merged: ScopeOutcome::Partial,
            ..Step::clean(View::Mine, false, false, 201)
        },
        Step {
            mine: ScopeOutcome::Partial,
            merged: ScopeOutcome::Ok,
            ..Step::clean(View::Mine, false, false, 202)
        },
        Step {
            queue: ScopeOutcome::Err,
            reviews: ScopeOutcome::Err,
            scan: ScanOutcome::WholeError,
            ..Step::clean(View::Mine, false, false, 203)
        },
        Step::clean(View::Mine, false, true, 204),
        Step::clean(View::Reviews, true, true, 205),
    ];
    run_trace(
        "witness_b5dbced",
        500,
        Profile::Full,
        CacheMode::CachedPopulated,
        &with_seeded_tail(prefix, 500),
    );
}

#[test]
fn witness_0bc5741_and_123_scan_failure_and_retention() {
    let prefix = vec![
        Step::clean(View::Mine, false, false, 301),
        Step {
            merged: ScopeOutcome::Err,
            ..Step::clean(View::Mine, false, false, 302)
        },
        Step {
            scan: ScanOutcome::WholeError,
            ..Step::clean(View::Mine, true, false, 303)
        },
        Step::clean(View::Mine, false, false, 304),
    ];
    run_trace(
        "witness_0bc5741_123_full",
        123,
        Profile::Full,
        CacheMode::CachedPopulated,
        &with_seeded_tail(prefix.clone(), 123),
    );
    run_trace(
        "witness_0bc5741_123_meta",
        124,
        Profile::MergedOnlyMetadata,
        CacheMode::Cold,
        &with_seeded_tail(prefix, 124),
    );
}

#[test]
fn witness_125_rate_limit_range_identity() {
    let prefix = vec![
        Step::clean(View::Mine, false, false, 401),
        Step {
            scan: ScanOutcome::CountErrors {
                failed_mask: 0b01,
                same_tags: true,
                same_urls: true,
                with_upcoming_err: true,
            },
            ..Step::clean(View::Mine, true, false, 402)
        },
        Step {
            scan: ScanOutcome::CountErrors {
                failed_mask: 0b10,
                same_tags: false,
                same_urls: false,
                with_upcoming_err: true,
            },
            ..Step::clean(View::Mine, true, false, 403)
        },
        Step {
            scan: ScanOutcome::UpcomingError {
                compare_url_known: false,
                same_url: true,
                untagged: false,
            },
            ..Step::clean(View::Mine, true, false, 404)
        },
    ];
    run_trace(
        "witness_125",
        125,
        Profile::Full,
        CacheMode::Cold,
        &with_seeded_tail(prefix, 125),
    );
}

#[test]
fn witness_unavailable_mine_age_note() {
    let cold_prefix = vec![
        Step {
            scan: ScanOutcome::WholeError,
            ..Step::clean(View::Reviews, false, false, 501)
        },
        Step::clean(View::Reviews, false, false, 502),
        Step::clean(View::Mine, false, true, 503),
    ];
    run_trace(
        "witness_unavail_mine_cold",
        501,
        Profile::ShipmentsOnly,
        CacheMode::Cold,
        &with_seeded_tail(cold_prefix, 501),
    );

    let warm_prefix = vec![
        Step::clean(View::Reviews, false, false, 601),
        Step::clean(View::Mine, false, false, 602),
        Step {
            scan: ScanOutcome::WholeError,
            ..Step::clean(View::Mine, false, false, 603)
        },
        Step::clean(View::Reviews, false, false, 604),
    ];
    run_trace(
        "witness_unavail_mine_warm",
        601,
        Profile::ShipmentsOnly,
        CacheMode::Cold,
        &with_seeded_tail(warm_prefix, 601),
    );

    let untagged_prefix = vec![
        Step {
            scan: ScanOutcome::Complete {
                capped: false,
                untagged: true,
            },
            ..Step::clean(View::Reviews, false, false, 701)
        },
        Step::clean(View::Mine, false, false, 702),
        Step {
            scan: ScanOutcome::UpcomingError {
                compare_url_known: true,
                same_url: true,
                untagged: true,
            },
            ..Step::clean(View::Mine, false, false, 703)
        },
        Step::clean(View::Reviews, false, false, 704),
    ];
    run_trace(
        "witness_unavail_mine_untagged_upcoming",
        701,
        Profile::ShipmentsOnly,
        CacheMode::Cold,
        &with_seeded_tail(untagged_prefix, 701),
    );

    let all_counts_failed_prefix = vec![
        Step::clean(View::Reviews, false, false, 801),
        Step::clean(View::Mine, false, false, 802),
        Step {
            scan: ScanOutcome::CountErrors {
                failed_mask: 0b11,
                same_tags: true,
                same_urls: true,
                with_upcoming_err: true,
            },
            ..Step::clean(View::Mine, false, false, 803)
        },
        Step::clean(View::Reviews, false, false, 804),
    ];
    run_trace(
        "witness_unavail_mine_all_counts_failed",
        801,
        Profile::ShipmentsOnly,
        CacheMode::Cold,
        &with_seeded_tail(all_counts_failed_prefix, 801),
    );
}

#[test]
fn fake_client_cold_shipments_only_rest_failure_never_dates_mine() {
    let cli = Cli::parse_from(["prowl", "--only", "shipments"]);
    assert!(cli.show_shipments());
    assert!(!cli.show_mine() && !cli.show_queue() && !cli.show_merged());

    let reviews_body = r#"{"data":{"requested":{"issueCount":0,"nodes":[]},"reviewed":{"issueCount":0,"nodes":[]},"reviewedMerged":{"nodes":[]}}}"#;
    let (client, fake) = fake::client([("POST /graphql".to_string(), reviews_body.to_string())]);
    fake.set_response_on_call(
        "GET /repos/o/r/releases?per_page=50&page=1",
        1,
        500,
        &[],
        r#"{"message":"injected releases failure"}"#,
    );
    let repo = Repo {
        owner: "o".into(),
        name: "r".into(),
    };
    let mut default_branch = Some("main".to_string());
    let mut unapplied_releases = None;
    let mut schedule = Schedule::default();
    let mut last_good = None;
    let mut fetch_issues = Vec::new();
    let mut prev = None;
    let mut armed = Armed::default();

    let start = timefmt::parse_ts(BASE_TS).expect("valid base timestamp");
    let source = FetchSource {
        cli: &cli,
        client: &client,
        repo: &repo,
        me: "me",
    };

    // Tick 1: cold start on Reviews, shipments REST fails with HTTP 500.
    let d1 = schedule
        .admit(View::Reviews, false, false, true)
        .expect("tick 1 admitted");
    let out1 = fetch::fetch_scheduled_with_context_memo(
        source,
        FetchScratch {
            default_branch: &mut default_branch,
            unapplied_releases: &mut unapplied_releases,
            memo: None,
        },
        d1,
    );
    let f1 = out1.refresh_facts();
    assert!(f1.mine_ok && !f1.mine_data_updated && !f1.shipment_scan_ok && f1.reviews_ok);
    schedule.record(d1, f1, start);
    let (s1, i1) = out1
        .merge(last_good.take(), std::mem::take(&mut fetch_issues), d1)
        .into_parts();
    let (_, ring1) = track_changes(&mut prev, &mut armed, &s1, &i1);
    assert!(!ring1);
    last_good = Some(s1);
    fetch_issues = i1;

    // Tick 2 (+1m): still on Reviews, only Reviews is due.
    let t2 = start + chrono::TimeDelta::minutes(1);
    let d2 = schedule
        .admit(View::Reviews, false, false, true)
        .expect("tick 2 admitted");
    assert!(!d2.includes(View::Mine) && d2.includes(View::Reviews));
    let out2 = fetch::fetch_scheduled_with_context_memo(
        source,
        FetchScratch {
            default_branch: &mut default_branch,
            unapplied_releases: &mut unapplied_releases,
            memo: None,
        },
        d2,
    );
    let f2 = out2.refresh_facts();
    schedule.record(d2, f2, t2);
    let (s2, i2) = out2
        .merge(last_good.take(), std::mem::take(&mut fetch_issues), d2)
        .into_parts();
    let (_, ring2) = track_changes(&mut prev, &mut armed, &s2, &i2);
    assert!(!ring2);

    // Switching to Mine must NOT report "updated 1m ago" for unavailable data.
    assert_eq!(schedule.age_note(View::Mine, t2), None);
    assert_eq!(schedule.age_note(View::Reviews, t2), None);
    assert_eq!(schedule.shipments_at_mine_refresh(), None);
}

#[test]
fn fake_client_untagged_shipments_only_upcoming_failure_keeps_earlier_mine_age() {
    let cli = Cli::parse_from(["prowl", "--only", "shipments"]);
    let reviews_body = r#"{"data":{"requested":{"issueCount":0,"nodes":[]},"reviewed":{"issueCount":0,"nodes":[]},"reviewedMerged":{"nodes":[]}}}"#;
    let commits_body = r#"[{"author":{"login":"me"},"commit":{"message":"feat (#1)"}}]"#;
    let commits_path = "GET /repos/o/r/commits?sha=main&author=me&per_page=100&page=1";
    let (client, fake) = fake::client([
        (
            "GET /repos/o/r/releases?per_page=50&page=1".to_string(),
            "[]".to_string(),
        ),
        (commits_path.to_string(), commits_body.to_string()),
        ("POST /graphql".to_string(), reviews_body.to_string()),
    ]);
    // Second commits call (tick 3) fails with HTTP 500 while releases stays empty.
    fake.set_response_on_call(
        commits_path,
        2,
        500,
        &[],
        r#"{"message":"injected upcoming failure"}"#,
    );

    let repo = Repo {
        owner: "o".into(),
        name: "r".into(),
    };
    let source = FetchSource {
        cli: &cli,
        client: &client,
        repo: &repo,
        me: "me",
    };
    let mut default_branch = Some("main".to_string());
    let mut unapplied_releases = None;
    let mut schedule = Schedule::default();
    let mut last_good = None;
    let mut fetch_issues = Vec::new();
    let start = timefmt::parse_ts(BASE_TS).expect("valid base timestamp");
    let at = |mins: i64| start + chrono::TimeDelta::minutes(mins);

    // Tick 1 (Reviews active): untagged repo upcoming succeeds -> Mine dated at t=0.
    // Tick 2 (Mine active): shipments not due -> no fresh Mine data.
    // Tick 3 (Mine active): shipments due, upcoming fails (Available { None, [] }) -> retains stale bucket, must not redate Mine.
    // Tick 4 (Reviews active): Reviews-only tick -> Mine age stays anchored to t=0 ("updated 3m ago").
    for (mins, active, expect_mine_updated) in [
        (0, View::Reviews, true),
        (1, View::Mine, false),
        (2, View::Mine, false),
        (3, View::Reviews, false),
    ] {
        let due = schedule
            .admit(active, false, false, true)
            .expect("tick admitted");
        let outcome = fetch::fetch_scheduled_with_context_memo(
            source,
            FetchScratch {
                default_branch: &mut default_branch,
                unapplied_releases: &mut unapplied_releases,
                memo: None,
            },
            due,
        );
        let facts = outcome.refresh_facts();
        assert_eq!(facts.mine_data_updated, expect_mine_updated, "mins={mins}");
        schedule.record(due, facts, at(mins));
        let (sections, issues) = outcome
            .merge(last_good.take(), std::mem::take(&mut fetch_issues), due)
            .into_parts();
        last_good = Some(sections);
        fetch_issues = issues;
    }

    assert_eq!(
        schedule.age_note(View::Mine, at(3)).as_deref(),
        Some("updated 3m ago")
    );
    assert_eq!(schedule.shipments_at_mine_refresh(), Some(1));
    assert!(matches!(
        last_good.as_ref().and_then(|s| s.commits.as_ref()),
        Some(CommitStats::Available {
            upcoming: Some(bucket),
            releases,
        }) if bucket.count.mine == 1 && releases.is_empty()
    ));
    assert!(
        fetch_issues
            .iter()
            .any(|i| i.line().starts_with("error: My Shipments upcoming stale:"))
    );
}
