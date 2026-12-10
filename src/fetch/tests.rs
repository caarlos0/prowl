use std::collections::HashSet;

use clap::Parser;
use uncurses::buffer::TextBuffer;
use uncurses::color::Profile;
use uncurses::text::Encode;

use super::*;
use crate::changes::Changes;
use crate::cli::{Cli, View};
use crate::github::{self, Client, Repo};
use crate::paint::{
    FrameChrome, FrameContent, paint_watch_frame_with_warnings, render_to_string,
    render_to_string_with_warnings,
};
use crate::schedule::{Due, Schedule};
use crate::test_support::ui;
use crate::{Sections, Ui, Visibility, commits, merged, model, nav, status, timefmt};

const RELEASES: &str = "GET /repos/o/r/releases?per_page=50&page=1";

fn body(sections: &Sections, ui: &Ui) -> String {
    render_to_string(
        sections,
        ui,
        &Changes::default(),
        None,
        true,
        Profile::Disabled,
    )
}

fn fetch(
    cli: &Cli,
    client: &Client,
    repo: &Repo,
    me: &str,
    default_branch: &mut Option<String>,
    want_mine: bool,
    want_reviews: bool,
) -> FetchOutcome {
    super::fetch(
        FetchSource {
            cli,
            client,
            repo,
            me,
        },
        default_branch,
        want_mine,
        want_reviews,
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
    super::fetch_scheduled(
        FetchSource {
            cli,
            client,
            repo,
            me,
        },
        default_branch,
        due,
    )
}

#[test]
fn capped_reviews_fetch_shows_total_in_one_post() {
    let mut response: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/fixtures/reviews.json")).unwrap();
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
        serde_json::from_str(include_str!("../../tests/fixtures/reviews.json")).unwrap();
    response["data"]["reviewedMerged"] = serde_json::json!({ "nodes": [] });
    let cli = Cli::try_parse_from(["prowl", "--view", "reviews"]).unwrap();
    let (client, _) = github::fake::client([("POST /graphql".to_string(), response.to_string())]);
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
            serde_json::from_str(include_str!("../../tests/fixtures/reviews.json")).unwrap();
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
            let mut response: serde_json::Value =
                serde_json::from_str(&routes.iter().find(|(route, _)| route == GRAPHQL).unwrap().1)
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
            if vars["mergedLimit"] == 1 || body["query"].as_str().unwrap().contains("first: 1,") {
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
        let (client, fake) = case_variant_merged_server(std::sync::Arc::clone(&seen_continuations));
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
    let due = Due::new(true, true, false);
    let first = fetch_scheduled_with_context_memo(
        FetchSource {
            cli: &cli,
            client: &client,
            repo: &repo,
            me: "me",
        },
        FetchScratch {
            default_branch: &mut branch,
            unapplied_releases: &mut releases,
            memo: None,
        },
        due,
    );
    assert!(first.issues.is_empty(), "{:?}", first.issues);
    assert_eq!(first.sections.merged.as_deref().unwrap()[0].number, 41);

    fail_continuation.store(true, std::sync::atomic::Ordering::SeqCst);
    let second = fetch_scheduled_with_context_memo(
        FetchSource {
            cli: &cli,
            client: &client,
            repo: &repo,
            me: "me",
        },
        FetchScratch {
            default_branch: &mut branch,
            unapplied_releases: &mut releases,
            memo: None,
        },
        due,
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
        serde_json::from_str(include_str!("../../tests/fixtures/mine_no_rollup.json")).unwrap();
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
        Due::new(true, true, false),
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
    let body = include_str!("../../tests/fixtures/mine_no_rollup.json");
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
    let status = outcome.status();
    let once = render_to_string_with_warnings(
        FrameContent {
            sections: &outcome.sections,
            ui: &Ui::once(&cli),
            changes: &Changes::default(),
            warnings: &warnings,
            ascii: true,
        },
        FrameChrome {
            status: &status,
            footer: None,
        },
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
        FrameContent {
            sections: &outcome.sections,
            ui: &ui,
            changes: &Changes::default(),
            warnings: &warnings,
            ascii: true,
        },
        FrameChrome {
            status: &status,
            footer: None,
        },
        false,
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
        serde_json::from_str(include_str!("../../tests/fixtures/mine_no_rollup.json")).unwrap();
    response.as_object_mut().unwrap().remove("errors");
    let (client, fake) = github::fake::client([(GRAPHQL.to_string(), response.to_string())]);

    let outcome = fetch(&cli, &client, &repo, "me", &mut None, true, false);

    assert!(outcome.issues.is_empty());
    assert_eq!(fake.requests(), [GRAPHQL]);
    let warnings = outcome.warnings();
    let status = outcome.status();
    let output = render_to_string_with_warnings(
        FrameContent {
            sections: &outcome.sections,
            ui: &Ui::once(&cli),
            changes: &Changes::default(),
            warnings: &warnings,
            ascii: true,
        },
        FrameChrome {
            status: &status,
            footer: None,
        },
        Profile::Disabled,
    );
    assert!(!output.contains("partial data"), "{output}");
}

#[test]
fn mine_partial_graphql_error_does_not_hide_a_typed_parse_failure() {
    let cli = Cli::try_parse_from(["prowl", "--only", "mine"]).unwrap();
    let repo = Repo::parse("o/r").unwrap();
    let mut response: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/fixtures/mine_no_rollup.json")).unwrap();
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
                assert_eq!(outcome.sections.queue.is_some(), due.includes(View::Mine));
                assert_eq!(
                    outcome.sections.reviews.is_some(),
                    due.includes(View::Reviews)
                );
                assert_eq!(
                    outcome.sections.reviewed_merged.is_some(),
                    due.includes(View::Reviews)
                );
                assert!(outcome.sections.prs.is_none());
                assert!(outcome.sections.merged.is_none());
                schedule.record(
                    due,
                    outcome.refresh_facts(),
                    start + chrono::TimeDelta::minutes(5 * tick),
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
                response["data"]["search"]["nodes"][0]["reviewDecision"] = serde_json::Value::Null;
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

    let Some(commits::CommitStats::Available { releases, .. }) = outcome.sections.commits.as_ref()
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
    let due = Due::new(true, false, true);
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
    let Some(commits::CommitStats::Available { upcoming, releases }) = sections.commits.as_ref()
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
    let due = Due::new(true, false, true);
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
            let base = fetch_views(&base_client, Due::new(true, true, true));
            let before = shipment_request_counts(&base_fake.requests());

            let sent = fake.requests().len();
            let due = schedule.next(active, manual, true);
            let outcome = fetch_views(&client, due);
            let after = shipment_request_counts(&fake.requests()[sent..]);
            let now = start + chrono::TimeDelta::minutes(5 * tick);
            schedule.record(due, outcome.refresh_facts(), now);
            let outcome = outcome.merge(last_good.take(), std::mem::take(&mut issues), due);
            println!(
                "TICK_COUNTS {label}: before GET={} POST={} after GET={} POST={}",
                before.0, before.1, after.0, after.1
            );

            assert!(due.includes(active), "{label}: {due:?}");
            assert_eq!(due.includes(inactive), inactive_due, "{label}: {due:?}");
            assert_eq!(before, (4, 1), "{label}");
            assert_eq!(due.shipments(), shipments_due, "{label}: {due:?}");
            let expected_posts =
                usize::from(due.includes(View::Mine) || due.includes(View::Reviews));
            let expected_after = (if due.shipments() { before.0 } else { 0 }, expected_posts);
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
            Due::new(true, reviews_due, false),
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
    .merge(None, previous, Due::new(false, true, false));

    assert_eq!(
        outcome.status(),
        "error: Merge Queue stale: boom\nerror: Reviews unavailable: boom"
    );
}

#[test]
fn one_shot_renders_each_section_error() {
    let cli = Cli::try_parse_from(["prowl", "--only", "mine"]).unwrap();
    let status = "error: My PRs unavailable: first\nerror: Merge Queue stale: second";
    let output = render_to_string_with_warnings(
        FrameContent {
            sections: &Sections::EMPTY,
            ui: &Ui::once(&cli),
            changes: &Changes::default(),
            warnings: &[],
            ascii: true,
        },
        FrameChrome {
            status,
            footer: None,
        },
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
                    FetchSource {
                        cli: &cli,
                        client: &client,
                        repo: &repo,
                        me: "me",
                    },
                    FetchScratch {
                        default_branch: &mut None,
                        unapplied_releases: &mut None,
                        memo: Some(&mut memo),
                    },
                    Due::new(true, want_reviews, false),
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
            println!("STUCK_REFRESH reviews={want_reviews} reported={reported:?} POST={posts:?}");
            assert_eq!(posts, want_posts);
        }
    }
}

#[derive(Clone, Copy)]
struct MemoCase {
    name: &'static str,
    initial_ref: &'static str,
    cold_posts: usize,
    warm_posts: usize,
    want_reviews: bool,
}

struct MemoRefresh {
    case: MemoCase,
    repo: Repo,
    client: Client,
    fake: github::fake::Fake,
    memo: model::RequiredContextMemo,
    previous_posts: usize,
}

impl MemoRefresh {
    fn new(case: MemoCase) -> Self {
        let (client, fake) = github::fake::client([]);
        Self {
            case,
            repo: Repo::parse("o/r").unwrap(),
            client,
            fake,
            memo: model::RequiredContextMemo::default(),
            previous_posts: 0,
        }
    }

    fn run(
        &mut self,
        cli: &Cli,
        body: &str,
        expected_posts: usize,
        cold_posts: usize,
        label: &str,
    ) -> FetchOutcome {
        if expected_posts != 0 {
            let body = body.to_owned();
            self.fake.set_graphql_responder(move |request| {
                let mut response: serde_json::Value = serde_json::from_str(&body).unwrap();
                if !request["query"].as_str().unwrap().contains("integrationId") {
                    for check in response["data"]["repository"]["defaultBranchRef"]["rules"]
                            ["nodes"][0]["parameters"]["requiredStatusChecks"]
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
            FetchSource {
                cli,
                client: &self.client,
                repo: &self.repo,
                me: "me",
            },
            FetchScratch {
                default_branch: &mut None,
                unapplied_releases: &mut None,
                memo: Some(&mut self.memo),
            },
            Due::new(
                expected_posts != 0,
                self.case.want_reviews && expected_posts != 0,
                false,
            ),
        );
        assert!(outcome.issues.is_empty(), "{label}: {:?}", outcome.issues);
        let requests = self.fake.requests();
        let request_count = requests.len() - self.previous_posts;
        self.previous_posts = requests.len();
        println!(
            "MEMO_REFRESH {} {label} POST={request_count}",
            self.case.name
        );
        assert_eq!(request_count, expected_posts, "{label}");
        let cold_count = if expected_posts == 0 {
            0
        } else {
            assert_context_memo_matches_uncached(cli, body, &outcome, self.case.want_reviews)
        };
        assert_eq!(cold_count, cold_posts, "{label}: uncached request count");
        outcome
    }
}

fn assert_missing(outcome: &FetchOutcome, missing: u64) {
    assert_eq!(
        outcome.sections.prs.as_ref().unwrap()[0].checks.running,
        missing
    );
    assert_eq!(
        outcome.sections.queue.as_ref().unwrap()[0].missing_required_checks,
        missing
    );
}

fn steady_refreshes(runner: &mut MemoRefresh, cli: &Cli) {
    let case = runner.case;
    for index in 0..3 {
        let body = required_context_memo_graphql(
            case.initial_ref,
            &["test"],
            &["test"],
            "PR_HEAD",
            "QUEUE_HEAD",
            1,
        );
        let expected_posts = if index == 0 {
            case.cold_posts
        } else {
            case.warm_posts
        };
        let outcome = runner.run(
            cli,
            &body,
            expected_posts,
            case.cold_posts,
            &format!("steady-{}", index + 1),
        );
        assert_missing(&outcome, 0);
        if index == 1 {
            runner.run(cli, &body, 0, 0, "inactive-view skip");
            let changed = set_rollup_counts(
                &body,
                CHECK_RUN_COUNTS,
                Some(&[("SUCCESS", 3)]),
                Some(&[("FAILURE", 3)]),
            );
            let outcome = runner.run(
                cli,
                &changed,
                case.warm_posts,
                case.cold_posts,
                "complete target with changed counts",
            );
            assert_eq!(outcome.sections.prs.as_ref().unwrap()[0].checks.running, 0);
        }
    }
}

fn invalidation_refreshes(runner: &mut MemoRefresh, cli: &Cli) {
    let case = runner.case;
    let body = required_context_memo_graphql(
        case.initial_ref,
        &["test"],
        &["test"],
        "PR_HEAD_NEW",
        "QUEUE_HEAD",
        1,
    );
    runner.run(
        cli,
        &body,
        case.warm_posts + 1,
        case.cold_posts,
        "new PR head",
    );

    let mut response: serde_json::Value = serde_json::from_str(&body).unwrap();
    response["data"]["search"]["nodes"][0]["number"] = serde_json::json!(99);
    runner.run(
        cli,
        &serde_json::to_string(&response).unwrap(),
        case.warm_posts + 1,
        case.cold_posts,
        "new PR number",
    );

    let body = required_context_memo_graphql(
        case.initial_ref,
        &["test"],
        &["test"],
        "PR_HEAD",
        "QUEUE_HEAD",
        1,
    );
    runner.run(
        cli,
        &body,
        case.warm_posts + 1,
        case.cold_posts,
        "reappeared PR head",
    );

    let body = required_context_memo_graphql(
        case.initial_ref,
        &["test"],
        &["test"],
        "PR_HEAD",
        "QUEUE_REBUILD",
        1,
    );
    runner.run(
        cli,
        &body,
        case.warm_posts + 1,
        case.cold_posts,
        "queue rebuild",
    );

    let body = required_context_memo_graphql(
        "retargeted-ref",
        &["test"],
        &["test"],
        "PR_HEAD",
        "QUEUE_REBUILD",
        1,
    );
    runner.run(cli, &body, 3, 4, "base retarget");

    let body = required_context_memo_graphql(
        "retargeted-ref",
        &["test", "lint"],
        &["test", "lint"],
        "PR_HEAD",
        "QUEUE_REBUILD",
        1,
    );
    runner.run(cli, &body, 4, 4, "added required context");

    let body = required_context_memo_graphql(
        "retargeted-ref",
        &["test", "lint"],
        &["test", "lint"],
        "PR_HEAD",
        "QUEUE_REBUILD",
        2,
    );
    runner.run(cli, &body, 4, 4, "changed integration");
}

fn incomplete_context_refreshes(runner: &mut MemoRefresh, cli: &Cli) {
    let body = required_context_memo_graphql(
        "retargeted-ref",
        &["test", "lint"],
        &["test"],
        "PR_HEAD_MISSING",
        "QUEUE_MISSING",
        2,
    );
    let missing = runner.run(cli, &body, 4, 4, "missing required context");
    assert_eq!(missing.sections.prs.as_ref().unwrap()[0].checks.running, 1);
    let outcome = runner.run(cli, &body, 2, 4, "missing context with same counts");
    assert_missing(&outcome, 1);
    let outcome = runner.run(cli, &body, 2, 4, "missing context with same counts again");
    assert_missing(&outcome, 1);

    let reordered = set_rollup_counts(
        &body,
        CHECK_RUN_COUNTS,
        Some(&[("FAILURE", 1), ("SUCCESS", 1)]),
        Some(&[("FAILURE", 1), ("SUCCESS", 1)]),
    );
    let outcome = runner.run(cli, &reordered, 2, 4, "reordered counts");
    assert_missing(&outcome, 1);
    let pr_changed = set_rollup_counts(&body, CHECK_RUN_COUNTS, Some(&[("SUCCESS", 2)]), None);
    let outcome = runner.run(cli, &pr_changed, 3, 4, "PR count change");
    assert_missing(&outcome, 1);
    let outcome = runner.run(cli, &pr_changed, 2, 4, "PR count change settled");
    assert_missing(&outcome, 1);
    let queue_changed =
        set_rollup_counts(&pr_changed, CHECK_RUN_COUNTS, None, Some(&[("FAILURE", 2)]));
    let outcome = runner.run(cli, &queue_changed, 3, 4, "queue count change");
    assert_missing(&outcome, 1);
    let outcome = runner.run(cli, &queue_changed, 2, 4, "queue count change settled");
    assert_missing(&outcome, 1);

    let mut status_reported: serde_json::Value = serde_json::from_str(&queue_changed).unwrap();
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
    let outcome = runner.run(cli, &status_reported, 4, 4, "status context reported");
    assert_missing(&outcome, 0);
    let outcome = runner.run(cli, &status_reported, 2, 4, "status context memoized");
    assert_missing(&outcome, 0);
}

fn rule_and_mode_refreshes(runner: &mut MemoRefresh, cli: &Cli) {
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
    let outcome = runner.run(cli, &body, 4, 4, "added required context while missing");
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
    let outcome = runner.run(cli, &body, 4, 4, "missing context reported");
    assert_missing(&outcome, 0);
    let outcome = runner.run(cli, &body, 2, 4, "reported context memoized");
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
    runner.run(&required_cli, &body, 4, 4, "--required");
}

#[test]
fn watch_context_memo_skips_only_complete_unchanged_targets() {
    let cli = Cli::try_parse_from(["prowl", "--only", "mine,queue"]).unwrap();
    for case in [
        MemoCase {
            name: "shared",
            initial_ref: "ref-1",
            cold_posts: 3,
            warm_posts: 1,
            want_reviews: false,
        },
        MemoCase {
            name: "disjoint",
            initial_ref: "ref-2",
            cold_posts: 4,
            warm_posts: 2,
            want_reviews: false,
        },
        MemoCase {
            name: "shared combined views",
            initial_ref: "ref-1",
            cold_posts: 3,
            warm_posts: 1,
            want_reviews: true,
        },
        MemoCase {
            name: "disjoint combined views",
            initial_ref: "ref-2",
            cold_posts: 4,
            warm_posts: 2,
            want_reviews: true,
        },
    ] {
        let mut runner = MemoRefresh::new(case);
        steady_refreshes(&mut runner, &cli);
        invalidation_refreshes(&mut runner, &cli);
        incomplete_context_refreshes(&mut runner, &cli);
        rule_and_mode_refreshes(&mut runner, &cli);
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
    response["data"]["repository"]["defaultBranchRef"]["refUpdateRule"] = serde_json::Value::Null;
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
        response["data"]["repository"]["mergeQueue"]["entries"]["nodes"] = serde_json::json!([]);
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
    assert!(first_due.shipments());
    let first = fetch_scheduled(&cli, &client, &repo, "me", &mut branch, first_due);
    assert!(first.shipment_scan);
    schedule.record(
        first_due,
        first.refresh_facts(),
        start + chrono::TimeDelta::minutes(5),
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
    assert!(!second_due.shipments());
    let second = fetch_scheduled(&cli, &client, &repo, "me", &mut branch, second_due);
    assert!(!second.shipment_scan);
    assert_eq!(fake.requests()[sent..], [GRAPHQL]);
    schedule.record(
        second_due,
        second.refresh_facts(),
        start + chrono::TimeDelta::minutes(10),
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
        dues.push(due.shipments());
        let outcome = fetch_scheduled(&cli, &client, &repo, "me", &mut branch, due);
        let now = start + chrono::TimeDelta::minutes(5 * tick);
        schedule.record(due, outcome.refresh_facts(), now);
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
                outcome.refresh_facts(),
                start + chrono::TimeDelta::minutes(5 * tick),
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
        schedule.record(due, outcome.refresh_facts(), now);
        let merged = outcome.merge(last.take(), std::mem::take(&mut issues), due);
        if tick == 3 {
            assert!(
                due.includes(View::Mine) && due.includes(View::Reviews) && due.shipments(),
                "{due:?}"
            );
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
            assert_eq!(schedule.last_success_round(View::Mine), Some(3));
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
    let due = Due::new(true, false, false);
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
fn failed_merged_search_keeps_the_scan_release_map_for_the_next_rows() {
    let cli = Cli::try_parse_from(["prowl"]).unwrap();
    let repo = Repo::parse("o/r").unwrap();
    let (client, fake) = github::fake::client(tagged_watch());
    let mut failed: serde_json::Value = serde_json::from_str(&graphql(&[3, 2, 1]).1).unwrap();
    failed["data"]["mineMerged"] = serde_json::Value::Null;
    failed["errors"] = serde_json::json!([{ "message": "merged boom", "path": ["mineMerged"] }]);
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
        assert_eq!(due.shipments(), scan, "refresh {tick}");
        let out = fetch_scheduled_with_context_memo(
            FetchSource {
                cli: &cli,
                client: &client,
                repo: &repo,
                me: "me",
            },
            FetchScratch {
                default_branch: &mut branch,
                unapplied_releases: &mut releases,
                memo: None,
            },
            due,
        );
        assert_eq!(gets(&fake.requests()[sent..]) > 0, scan, "refresh {tick}");
        schedule.record(due, out.refresh_facts(), chrono::Utc::now());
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
        assert_eq!(due.shipments(), scan);
        let out = fetch_scheduled_with_context_memo(
            FetchSource {
                cli: &self.cli,
                client: &self.client,
                repo: &self.repo,
                me: "me",
            },
            FetchScratch {
                default_branch: &mut self.branch,
                unapplied_releases: &mut self.releases,
                memo: None,
            },
            due,
        );
        self.schedule
            .record(due, out.refresh_facts(), chrono::Utc::now());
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
