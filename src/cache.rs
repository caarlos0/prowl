//! On-disk cache of the last fetched data, so the watch dashboard can paint
//! instantly on startup (then refresh). Stored per repo under the user's cache
//! dir (`$XDG_CACHE_HOME/prowl`, `%LOCALAPPDATA%\prowl`, or `~/.cache/prowl`).

use crate::Sections;
use crate::cli::OpenSort;
use crate::github::Repo;
use crate::paths;
use crate::prs;
use crate::timefmt;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Bump when the cached data model changes; older versions need explicit support.
const VERSION: u32 = 20;
const MAX_TEMP_ATTEMPTS: usize = 32;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A loaded cache entry.
#[derive(Deserialize)]
pub(crate) struct Cached {
    version: u32,
    required: bool,
    pub(crate) sections: Sections,
}

/// Borrowed view used to write the cache without cloning the sections.
#[derive(Serialize)]
struct CacheRef<'a> {
    version: u32,
    required: bool,
    saved_at: &'a str,
    sections: &'a Sections,
}

fn cache_file(repo: &Repo) -> Option<PathBuf> {
    Some(paths::cache_dir()?.join(format!("{}_{}.json", repo.owner, repo.name)))
}

/// Load the cached sections for `repo`, if any (and matching the layout).
pub(crate) fn load(repo: &Repo, required: bool, sort_open: OpenSort) -> Option<Cached> {
    let bytes = std::fs::read(cache_file(repo)?).ok()?;
    parse(&bytes, required, sort_open)
}

fn parse(bytes: &[u8], required: bool, sort_open: OpenSort) -> Option<Cached> {
    let mut cached: Cached = serde_json::from_slice(bytes).ok()?;
    if !compatible(&cached, required) {
        return None;
    }
    if let Some(rows) = &mut cached.sections.prs {
        prs::sort_rows(rows, sort_open);
    }
    Some(cached)
}

fn compatible(cached: &Cached, required: bool) -> bool {
    cached.version == VERSION && cached.required == required
}

fn temp_file_path(dir: &Path, pid: u32, seq: u64) -> PathBuf {
    dir.join(format!(".prowl-cache-{pid}-{seq}.tmp"))
}

fn create_temp_file(dir: &Path, counter: &AtomicU64) -> io::Result<(PathBuf, File)> {
    let pid = std::process::id();
    let mut last_err = None;
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let seq = counter.fetch_add(1, Ordering::Relaxed);
        let tmp_path = temp_file_path(dir, pid, seq);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&tmp_path) {
            Ok(file) => return Ok((tmp_path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique temp cache file",
        )
    }))
}

fn write_atomic_with_counter(path: &Path, bytes: &[u8], counter: &AtomicU64) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;

    let (tmp_path, mut file) = create_temp_file(dir, counter)?;
    let write_result = (|| -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_with_counter(path, bytes, &TEMP_COUNTER)
}

/// Write the current sections to the cache (best-effort; failures are ignored).
pub(crate) fn save(repo: &Repo, required: bool, sections: &Sections) {
    let Some(path) = cache_file(repo) else {
        return;
    };
    let saved_at = timefmt::now_hms();
    let data = CacheRef {
        version: VERSION,
        required,
        saved_at: &saved_at,
        sections,
    };
    let Ok(bytes) = serde_json::to_vec(&data) else {
        return;
    };
    let _ = write_atomic(&path, &bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_mode_must_match_required_flag() {
        let cached = Cached {
            version: VERSION,
            required: true,
            sections: Sections::EMPTY,
        };
        assert!(compatible(&cached, true));
        assert!(!compatible(&cached, false));
    }

    #[test]
    fn cached_open_prs_follow_the_current_sort_not_the_saved_order() {
        let mut data: crate::model::MineData =
            crate::github::parse_graphql(include_bytes!("../tests/fixtures/mine.json")).unwrap();
        for (node, created) in data.search.nodes.iter_mut().zip([
            "2026-01-01T00:00:00Z",
            "2026-01-03T00:00:00Z",
            "2026-01-02T00:00:00Z",
        ]) {
            node.created_at = Some(created.into());
        }
        let sections = Sections {
            prs: Some(prs::build_rows(data.search.nodes, OpenSort::Updated)),
            ..Sections::EMPTY
        };
        let encoded = serde_json::to_vec(&CacheRef {
            version: VERSION,
            required: false,
            saved_at: "12:00:00",
            sections: &sections,
        })
        .unwrap();

        for &sort in <OpenSort as clap::ValueEnum>::value_variants() {
            let loaded = parse(&encoded, false, sort).unwrap();
            let mut expected = sections.prs.clone().unwrap();
            prs::sort_rows(&mut expected, sort);
            assert_eq!(loaded.sections.prs.as_deref(), Some(expected.as_slice()));
        }

        let created = parse(&encoded, false, OpenSort::Created).unwrap();
        let rows = created.sections.prs.as_ref().unwrap();
        assert_eq!(
            rows.iter().map(|row| row.number).collect::<Vec<_>>(),
            [5323, 6656, 6475]
        );
        assert_eq!(rows[0].created_at.as_deref(), Some("2026-01-03T00:00:00Z"));
        let encoded = serde_json::to_vec(&CacheRef {
            version: VERSION,
            required: false,
            saved_at: "12:00:00",
            sections: &created.sections,
        })
        .unwrap();
        let updated = parse(&encoded, false, OpenSort::Updated).unwrap();
        assert_eq!(updated.sections.prs, sections.prs);
        assert!(parse(&encoded, true, OpenSort::Created).is_none());
    }

    #[test]
    fn cached_approval_states_round_trip() {
        let data: crate::model::MineData =
            crate::github::parse_graphql(include_bytes!("../tests/fixtures/mine.json")).unwrap();
        let mut rows = prs::build_rows(data.search.nodes, OpenSort::Updated);
        for (row, approval) in rows.iter_mut().zip(crate::status::APPROVAL_ORDER) {
            row.approval = approval;
        }
        let sections = Sections {
            prs: Some(rows),
            ..Sections::EMPTY
        };
        let encoded = serde_json::to_vec(&CacheRef {
            version: VERSION,
            required: false,
            saved_at: "12:00:00",
            sections: &sections,
        })
        .unwrap();
        let cached = parse(&encoded, false, OpenSort::Updated).unwrap();
        assert_eq!(cached.sections.prs, sections.prs);
    }

    #[test]
    fn cached_review_cap_round_trips() {
        let sections = Sections {
            reviews_total: Some(154),
            ..Sections::EMPTY
        };
        let encoded = serde_json::to_vec(&CacheRef {
            version: VERSION,
            required: false,
            saved_at: "12:00:00",
            sections: &sections,
        })
        .unwrap();
        let cached = parse(&encoded, false, OpenSort::Updated).unwrap();
        assert_eq!(cached.sections.reviews_total, Some(154));
    }

    #[test]
    fn older_cache_versions_are_invalidated() {
        for version in [17, 18, 19] {
            let encoded = serde_json::to_vec(&CacheRef {
                version,
                required: false,
                saved_at: "12:00:00",
                sections: &Sections::EMPTY,
            })
            .unwrap();
            for &sort in <OpenSort as clap::ValueEnum>::value_variants() {
                assert!(parse(&encoded, false, sort).is_none(), "version {version}");
            }
        }
    }

    #[test]
    fn cached_release_status_and_commit_stats_variants_round_trip() {
        let merged = vec![
            crate::merged::MergedRow {
                number: 1,
                title: "shipped".into(),
                branch: "b/1".into(),
                url: "https://example.com/pull/1".into(),
                release: crate::merged::ReleaseStatus::Shipped(crate::commits::ReleaseRef {
                    tag: "v1.0.0".into(),
                    url: "https://example.com/releases/tag/v1.0.0".into(),
                }),
                merged_at: Some("2026-06-19T00:00:00Z".into()),
            },
            crate::merged::MergedRow {
                number: 2,
                title: "unshipped".into(),
                branch: "b/2".into(),
                url: "https://example.com/pull/2".into(),
                release: crate::merged::ReleaseStatus::Unshipped,
                merged_at: Some("2026-06-18T00:00:00Z".into()),
            },
            crate::merged::MergedRow {
                number: 3,
                title: "unknown".into(),
                branch: "b/3".into(),
                url: "https://example.com/pull/3".into(),
                release: crate::merged::ReleaseStatus::Unknown,
                merged_at: Some("2026-06-17T00:00:00Z".into()),
            },
        ];

        for commits in [
            Some(crate::commits::CommitStats::Unavailable),
            Some(crate::commits::CommitStats::Available {
                upcoming: Some(crate::commits::Bucket {
                    count: crate::commits::Count {
                        mine: 3,
                        capped: false,
                    },
                    url: "https://example.com/compare/v1.0.0...main".into(),
                }),
                releases: vec![
                    crate::commits::Release {
                        tag: "v1.0.0".into(),
                        count: Some(crate::commits::Count {
                            mine: 5,
                            capped: true,
                        }),
                        url: "https://example.com/releases/tag/v1.0.0".into(),
                        published_at: Some("2026-06-10T00:00:00Z".into()),
                    },
                    crate::commits::Release {
                        tag: "v0.9.0".into(),
                        count: None,
                        url: "https://example.com/releases/tag/v0.9.0".into(),
                        published_at: None,
                    },
                ],
            }),
            Some(crate::commits::CommitStats::Available {
                upcoming: None,
                releases: Vec::new(),
            }),
        ] {
            let sections = Sections {
                merged: Some(merged.clone()),
                commits,
                ..Sections::EMPTY
            };
            let encoded = serde_json::to_vec(&CacheRef {
                version: VERSION,
                required: false,
                saved_at: "12:00:00",
                sections: &sections,
            })
            .unwrap();
            let cached = parse(&encoded, false, OpenSort::Updated).unwrap();
            assert_eq!(cached.sections.merged, sections.merged);
            assert_eq!(cached.sections.commits, sections.commits);
        }
    }

    #[test]
    fn cached_queue_preserves_missing_check_counts() {
        let data: crate::model::QueueData =
            crate::github::parse_graphql(include_bytes!("../tests/fixtures/queue_populated.json"))
                .unwrap();
        let mut nodes = crate::model::queue_nodes(data);
        nodes[0].missing_required_checks = 2;
        let sections = Sections {
            queue: Some(crate::queue::build_rows(nodes, "me")),
            ..Sections::EMPTY
        };
        for required in [false, true] {
            let encoded = serde_json::to_vec(&CacheRef {
                version: VERSION,
                required,
                saved_at: "12:00:00",
                sections: &sections,
            })
            .unwrap();
            let cached = parse(&encoded, required, OpenSort::Updated).unwrap();
            assert_eq!(cached.sections.queue, sections.queue);
        }
    }

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "prowl-cache-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn dir_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn golden_prs() -> Vec<crate::prs::PrRow> {
        use crate::prs::PrRow;
        use crate::status::{Approval, Checks, Status};

        vec![
            PrRow {
                number: 301,
                is_draft: true,
                title: "Open PR with conflicts".into(),
                branch: "feat/open-conflicts".into(),
                approval: Approval::RequiredApproved,
                conflicts: true,
                status: Some(Status::Conflicts),
                checks: Checks {
                    fail: 1,
                    running: 2,
                    pass: 5,
                },
                unresolved: 3,
                unresolved_capped: true,
                queue: Some((2, "QUEUED".into())),
                url: "https://github.com/owner/repo/pull/301".into(),
                updated_at: Some("2026-04-04T12:00:00Z".into()),
                created_at: Some("2026-04-01T08:00:00Z".into()),
            },
            PrRow {
                number: 302,
                is_draft: false,
                title: "Open PR with failing checks".into(),
                branch: "fix/open-fail".into(),
                approval: Approval::Approved,
                conflicts: false,
                status: Some(Status::Fail),
                checks: Checks {
                    fail: 2,
                    running: 1,
                    pass: 4,
                },
                unresolved: 1,
                unresolved_capped: false,
                queue: None,
                url: "https://github.com/owner/repo/pull/302".into(),
                updated_at: Some("2026-04-03T12:00:00Z".into()),
                created_at: Some("2026-04-02T08:00:00Z".into()),
            },
            PrRow {
                number: 303,
                is_draft: false,
                title: "Open PR with pending checks".into(),
                branch: "chore/open-pending".into(),
                approval: Approval::Pending,
                conflicts: false,
                status: Some(Status::Pending),
                checks: Checks {
                    fail: 0,
                    running: 3,
                    pass: 2,
                },
                unresolved: 0,
                unresolved_capped: false,
                queue: Some((1, "MERGEABLE".into())),
                url: "https://github.com/owner/repo/pull/303".into(),
                updated_at: Some("2026-04-02T12:00:00Z".into()),
                created_at: Some("2026-04-03T08:00:00Z".into()),
            },
            PrRow {
                number: 304,
                is_draft: false,
                title: "Open PR with passing checks".into(),
                branch: "docs/open-pass".into(),
                approval: Approval::RequiredApproved,
                conflicts: false,
                status: Some(Status::Pass),
                checks: Checks {
                    fail: 0,
                    running: 0,
                    pass: 6,
                },
                unresolved: 0,
                unresolved_capped: false,
                queue: None,
                url: "https://github.com/owner/repo/pull/304".into(),
                updated_at: Some("2026-04-01T12:00:00Z".into()),
                created_at: Some("2026-04-04T08:00:00Z".into()),
            },
        ]
    }

    fn golden_reviews() -> Vec<crate::reviews::ReviewRow> {
        use crate::reviews::ReviewRow;
        use crate::status::ReviewState;

        vec![
            ReviewRow {
                number: 401,
                is_draft: true,
                title: "Review awaiting".into(),
                branch: "feat/review-awaiting".into(),
                author: "alice".into(),
                url: "https://github.com/owner/repo/pull/401".into(),
                state: ReviewState::Awaiting,
                updated_at: Some("2026-04-04T09:00:00Z".into()),
            },
            ReviewRow {
                number: 402,
                is_draft: false,
                title: "Review re-requested".into(),
                branch: "feat/review-rereview".into(),
                author: "bob".into(),
                url: "https://github.com/owner/repo/pull/402".into(),
                state: ReviewState::ReReview,
                updated_at: Some("2026-04-03T09:00:00Z".into()),
            },
            ReviewRow {
                number: 403,
                is_draft: false,
                title: "Review updated".into(),
                branch: "feat/review-updated".into(),
                author: "carol".into(),
                url: "https://github.com/owner/repo/pull/403".into(),
                state: ReviewState::Updated,
                updated_at: Some("2026-04-02T09:00:00Z".into()),
            },
            ReviewRow {
                number: 404,
                is_draft: false,
                title: "Review completed".into(),
                branch: "feat/review-done".into(),
                author: "dave".into(),
                url: "https://github.com/owner/repo/pull/404".into(),
                state: ReviewState::Reviewed,
                updated_at: Some("2026-04-01T09:00:00Z".into()),
            },
        ]
    }

    fn golden_sections() -> Sections {
        use crate::commits::{Bucket, CommitStats, Count, Release, ReleaseRef};
        use crate::merged::{MergedRow, ReleaseStatus};
        use crate::queue::QueueRow;
        use crate::reviews::ReviewedMergedRow;
        use crate::status::Checks;

        Sections {
            merged: Some(vec![
                MergedRow {
                    number: 101,
                    title: "Merged PR shipped".into(),
                    branch: "feat/merged-shipped".into(),
                    url: "https://github.com/owner/repo/pull/101".into(),
                    release: ReleaseStatus::Shipped(ReleaseRef {
                        tag: "v1.0.0".into(),
                        url: "https://github.com/owner/repo/releases/tag/v1.0.0".into(),
                    }),
                    merged_at: Some("2026-03-31T14:00:00Z".into()),
                },
                MergedRow {
                    number: 102,
                    title: "Merged PR unshipped".into(),
                    branch: "feat/merged-unshipped".into(),
                    url: "https://github.com/owner/repo/pull/102".into(),
                    release: ReleaseStatus::Unshipped,
                    merged_at: Some("2026-04-01T14:00:00Z".into()),
                },
                MergedRow {
                    number: 103,
                    title: "Merged PR unknown".into(),
                    branch: "feat/merged-unknown".into(),
                    url: "https://github.com/owner/repo/pull/103".into(),
                    release: ReleaseStatus::Unknown,
                    merged_at: Some("2026-04-02T14:00:00Z".into()),
                },
            ]),
            queue: Some(vec![QueueRow {
                position: 1,
                number: 201,
                author: "octocat".into(),
                title: "Queued PR title".into(),
                branch: "feat/queue-branch".into(),
                url: "https://github.com/owner/repo/pull/201".into(),
                mine: true,
                enqueued_at: Some("2026-04-01T10:00:00Z".into()),
                build_started_at: Some("2026-04-01T10:05:00Z".into()),
                checks: Checks {
                    fail: 1,
                    running: 2,
                    pass: 3,
                },
                missing_required_checks: 4,
            }]),
            queue_next_eta: Some(420),
            prs: Some(golden_prs()),
            commits: Some(CommitStats::Available {
                upcoming: Some(Bucket {
                    count: Count {
                        mine: 7,
                        capped: true,
                    },
                    url: "https://github.com/owner/repo/compare/v1.0.0...main".into(),
                }),
                releases: vec![Release {
                    tag: "v1.0.0".into(),
                    count: Some(Count {
                        mine: 12,
                        capped: false,
                    }),
                    url: "https://github.com/owner/repo/releases/tag/v1.0.0".into(),
                    published_at: Some("2026-03-31T15:30:00Z".into()),
                }],
            }),
            reviews: Some(golden_reviews()),
            reviews_total: Some(87),
            reviewed_merged: Some(vec![ReviewedMergedRow {
                number: 501,
                title: "Reviewed and merged PR".into(),
                branch: "fix/reviewed-merged".into(),
                author: "eve".into(),
                url: "https://github.com/owner/repo/pull/501".into(),
                merged_at: Some("2026-03-30T18:45:00Z".into()),
            }]),
        }
    }

    #[test]
    fn golden_v20_schema_matches_fixture() {
        use crate::merged::ReleaseStatus;
        use crate::status::{Approval, ReviewState, Status};

        let sections = golden_sections();

        // Exhaustive variant checks: adding a variant to any cached enum fails to compile.
        let mut seen_release = [false; 3];
        for row in sections.merged.as_ref().unwrap() {
            match row.release {
                ReleaseStatus::Shipped(_) => seen_release[0] = true,
                ReleaseStatus::Unshipped => seen_release[1] = true,
                ReleaseStatus::Unknown => seen_release[2] = true,
            }
        }
        assert!(seen_release.into_iter().all(|seen| seen));

        let mut seen_status = [false; 4];
        let mut seen_approval = [false; 3];
        for row in sections.prs.as_ref().unwrap() {
            match row.status.unwrap() {
                Status::Conflicts => seen_status[0] = true,
                Status::Fail => seen_status[1] = true,
                Status::Pending => seen_status[2] = true,
                Status::Pass => seen_status[3] = true,
            }
            match row.approval {
                Approval::RequiredApproved => seen_approval[0] = true,
                Approval::Approved => seen_approval[1] = true,
                Approval::Pending => seen_approval[2] = true,
            }
        }
        assert!(seen_status.into_iter().all(|seen| seen));
        assert!(seen_approval.into_iter().all(|seen| seen));

        let mut seen_review_state = [false; 4];
        for row in sections.reviews.as_ref().unwrap() {
            match row.state {
                ReviewState::Awaiting => seen_review_state[0] = true,
                ReviewState::ReReview => seen_review_state[1] = true,
                ReviewState::Updated => seen_review_state[2] = true,
                ReviewState::Reviewed => seen_review_state[3] = true,
            }
        }
        assert!(seen_review_state.into_iter().all(|seen| seen));

        let fixture_bytes = include_bytes!("../tests/fixtures/cache-v20.json");
        let fixture_value: serde_json::Value = serde_json::from_slice(fixture_bytes).unwrap();
        assert_eq!(fixture_value["version"].as_u64(), Some(u64::from(VERSION)));

        let encoded_value = serde_json::to_value(CacheRef {
            version: VERSION,
            required: true,
            saved_at: "12:34:56",
            sections: &sections,
        })
        .unwrap();
        assert_eq!(encoded_value, fixture_value);

        let decoded: Cached = serde_json::from_slice(fixture_bytes).unwrap();
        let reencoded_value = serde_json::to_value(CacheRef {
            version: decoded.version,
            required: decoded.required,
            saved_at: fixture_value["saved_at"].as_str().unwrap(),
            sections: &decoded.sections,
        })
        .unwrap();
        assert_eq!(reencoded_value, fixture_value);

        let parsed = parse(fixture_bytes, true, OpenSort::Updated).unwrap();
        assert_eq!(parsed.version, VERSION);
        assert!(parsed.required);
        assert_eq!(parsed.sections.merged, sections.merged);
        assert_eq!(parsed.sections.queue, sections.queue);
        assert_eq!(parsed.sections.queue_next_eta, sections.queue_next_eta);
        assert_eq!(parsed.sections.prs, sections.prs);
        assert_eq!(parsed.sections.commits, sections.commits);
        assert_eq!(parsed.sections.reviews, sections.reviews);
        assert_eq!(parsed.sections.reviews_total, sections.reviews_total);
        assert_eq!(parsed.sections.reviewed_merged, sections.reviewed_merged);
    }

    #[test]
    fn write_atomic_first_publish_creates_parent_and_leaves_no_temp_files() {
        let dir = TestTempDir::new();
        let nested = dir.path().join("nested").join("cache");
        let target = nested.join("owner_repo.json");

        write_atomic(&target, br#"{"version":19}"#).unwrap();

        assert_eq!(fs::read(&target).unwrap(), br#"{"version":19}"#);
        assert_eq!(dir_entries(&nested), vec!["owner_repo.json"]);
    }

    #[test]
    fn write_atomic_replaces_existing_file_with_valid_bytes() {
        let dir = TestTempDir::new();
        let target = dir.path().join("owner_repo.json");

        write_atomic(&target, br#"{"version":19,"state":"old"}"#).unwrap();
        write_atomic(&target, br#"{"version":19,"state":"new"}"#).unwrap();

        assert_eq!(
            fs::read(&target).unwrap(),
            br#"{"version":19,"state":"new"}"#
        );
        assert_eq!(dir_entries(dir.path()), vec!["owner_repo.json"]);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_sets_0600_on_created_sibling_and_replaced_legacy_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestTempDir::new();

        // Newly created sibling temp file has 0o600 permissions before rename.
        let counter = AtomicU64::new(0);
        let (tmp_path, file) = create_temp_file(dir.path(), &counter).unwrap();
        let tmp_mode = file.metadata().unwrap().permissions().mode() & 0o777;
        drop(file);
        fs::remove_file(&tmp_path).unwrap();
        assert_eq!(tmp_mode, 0o600);

        // Replacing a legacy world-readable cache file atomically tightens mode to 0o600.
        let target = dir.path().join("owner_repo.json");
        fs::write(&target, b"legacy").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );

        write_atomic(&target, b"private").unwrap();

        assert_eq!(fs::read(&target).unwrap(), b"private");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(dir_entries(dir.path()), vec!["owner_repo.json"]);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_enforces_0600_under_restrictive_umask() {
        use std::os::unix::fs::PermissionsExt;

        if let Some(target) = std::env::var_os("PROWL_TEST_UMASK_TARGET") {
            write_atomic(Path::new(&target), b"under-restrictive-umask").unwrap();
            return;
        }

        let dir = TestTempDir::new();
        let target = dir.path().join("owner_repo.json");
        let output = crate::cmd::command("sh")
            .arg("-c")
            .arg("umask 0477 && exec \"$1\" --exact cache::tests::write_atomic_enforces_0600_under_restrictive_umask")
            .arg("sh")
            .arg(std::env::current_exe().unwrap())
            .env("PROWL_TEST_UMASK_TARGET", &target)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read(&target).unwrap(), b"under-restrictive-umask");
        assert_eq!(dir_entries(dir.path()), vec!["owner_repo.json"]);
    }

    #[test]
    fn write_atomic_handles_already_exists_without_clobbering_colliding_file() {
        let dir = TestTempDir::new();
        let target = dir.path().join("owner_repo.json");
        let counter = AtomicU64::new(0);
        let colliding = temp_file_path(dir.path(), std::process::id(), 0);
        fs::write(&colliding, b"colliding-sentinel").unwrap();

        write_atomic_with_counter(&target, b"fresh-cache", &counter).unwrap();

        assert_eq!(fs::read(&target).unwrap(), b"fresh-cache");
        assert_eq!(fs::read(&colliding).unwrap(), b"colliding-sentinel");
        let mut expected = vec![
            colliding
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            "owner_repo.json".to_string(),
        ];
        expected.sort();
        assert_eq!(dir_entries(dir.path()), expected);
    }

    #[test]
    fn write_atomic_rename_failure_leaves_no_temp_file() {
        let dir = TestTempDir::new();
        let target = dir.path().join("owner_repo.json");
        fs::create_dir(&target).unwrap();
        let child = target.join("keep");
        fs::write(&child, b"existing").unwrap();

        let err = write_atomic(&target, b"should-fail").unwrap_err();
        assert!(err.raw_os_error().is_some() || err.kind() != io::ErrorKind::Other);
        assert!(target.is_dir());
        assert_eq!(fs::read(&child).unwrap(), b"existing");
        assert_eq!(dir_entries(dir.path()), vec!["owner_repo.json"]);
    }
}
