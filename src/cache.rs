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
use std::path::PathBuf;

/// Bump when the cached data model changes; older versions need explicit support.
const VERSION: u32 = 20;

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

/// Write the current sections to the cache (best-effort; failures are ignored).
pub(crate) fn save(repo: &Repo, required: bool, sections: &Sections) {
    let Some(path) = cache_file(repo) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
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
    if std::fs::write(&path, bytes).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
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
}
