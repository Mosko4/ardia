use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ardia_state::live::github::{SEARCH_AUTHORED, SEARCH_DIRECT, SEARCH_REVIEW};

use super::*;
use crate::net::stub::{StubTransport, json as reply};

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../../apps/browser/src/state/live/fixtures/github-classic-pat.json"
    ))
    .expect("synthetic GitHub provider replay")
}

fn restricted_hit() -> Value {
    fixture()["rest"]["items"][0].clone()
}

fn refusal(org: &str) -> Value {
    let mut error = fixture()["graphql"]["errors"][0].clone();
    error["message"] = json!(format!(
        "`{org}` forbids access via a personal access token (classic). Please use a GitHub App, OAuth App, or a personal access token with fine-grained permissions."
    ));
    error
}

fn searched(nodes: Value) -> Value {
    json!({"data": {"search": {"nodes": nodes}}})
}

fn rest_page(items: Vec<Value>) -> Value {
    json!({"total_count": items.len(), "incomplete_results": false, "items": items})
}

fn full_pr() -> Value {
    json!({
        "id": "PR_VISIBLE", "state": "OPEN", "number": 31, "title": "Full GraphQL PR",
        "url": "https://github.com/restricted-org/browser/pull/31",
        "repository": {"nameWithOwner": "restricted-org/browser"},
        "headRefName": "feature", "baseRefName": "main", "additions": 17,
        "updatedAt": "2026-11-24T08:09:10Z"
    })
}

fn classic_refusal() -> Reply {
    reply(200, json!({"errors": [refusal("restricted-org")]}))
}

fn recovered_page() -> Reply {
    reply(200, fixture()["rest"].clone())
}

fn rest_replies<const N: usize>(replies: [Reply; N]) -> impl Fn() -> Reply {
    let replies = Mutex::new(VecDeque::from(replies));
    move || replies.lock().pop_front().expect("unexpected REST search")
}

fn body(body: Option<&[u8]>) -> Value {
    serde_json::from_slice(body.expect("GraphQL request body")).expect("GraphQL JSON")
}

fn assert_rest_request(url: &str, query: &str) {
    let url = url::Url::parse(url).expect("REST URL");
    assert_eq!(url.path(), "/github/search/issues");
    let params: HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(params.len(), 4);
    assert_eq!(params["q"], query);
    assert_eq!(params["sort"], "updated");
    assert_eq!(params["order"], "desc");
    assert_eq!(params["per_page"], "100");
}

struct Harness {
    _dir: tempfile::TempDir,
    secrets: SecretStore,
    endpoints: Endpoints,
    transport: Arc<StubTransport>,
    folder: LiveFolder,
}

impl Harness {
    fn new(handler: impl Fn(&str, &str, Option<&[u8]>) -> Reply + Send + Sync + 'static) -> Self {
        let dir = tempfile::tempdir().expect("test dir");
        Self {
            secrets: SecretStore::isolated(dir.path().to_path_buf()),
            _dir: dir,
            endpoints: Endpoints {
                mock: Some("http://stub".into()),
            },
            transport: StubTransport::new(Box::new(handler)),
            folder: serde_json::from_value(json!({
                "id": "f", "profileId": "p", "kind": "pullRequests",
                "name": "PRs", "sources": ["github"],
                "filters": {"authored": true, "reviewRequests": true}
            }))
            .expect("folder"),
        }
    }

    fn searches(
        graphql: impl Fn(&str) -> Option<Reply> + Send + Sync + 'static,
        rest: impl Fn(&str) -> Reply + Send + Sync + 'static,
    ) -> Self {
        Self::listing(graphql, rest, false)
    }

    fn authored_rest(rest: impl Fn() -> Reply + Send + Sync + 'static) -> Self {
        Self::searches(
            |query| (query == SEARCH_AUTHORED).then(classic_refusal),
            move |_| rest(),
        )
    }

    fn listing(
        graphql: impl Fn(&str) -> Option<Reply> + Send + Sync + 'static,
        rest: impl Fn(&str) -> Reply + Send + Sync + 'static,
        visible_pr: bool,
    ) -> Self {
        Self::new(move |method, url, payload| {
            if method == "GET" {
                return rest(url);
            }
            assert_eq!(method, "POST");
            let request = body(payload);
            if visible_pr && request["variables"]["ids"].is_array() {
                assert_eq!(request["variables"]["ids"], json!(["PR_VISIBLE"]));
                return reply(200, json!({"data": {"nodes": [full_pr()]}}));
            }
            let query = request["variables"]["q"].as_str().expect("listing search");
            assert!([SEARCH_AUTHORED, SEARCH_REVIEW, SEARCH_DIRECT].contains(&query));
            graphql(query).unwrap_or_else(|| reply(200, searched(json!([]))))
        })
    }

    fn net(&self) -> Net<'_> {
        Net {
            transport: self.transport.as_ref(),
            endpoints: &self.endpoints,
            secrets: &self.secrets,
        }
    }

    fn fetch(&self, client: &mut GithubClient, now: i64) -> Vec<LiveItem> {
        client
            .fetch_folder(&self.net(), "tok", &self.folder, true, now)
            .expect("listing")
    }

    fn rest_calls(&self) -> usize {
        self.transport
            .calls
            .lock()
            .iter()
            .filter(|(method, _, _, _)| method == "GET")
            .count()
    }
}

fn ids(items: &[LiveItem]) -> Vec<&str> {
    items.iter().map(|item| item.id.as_str()).collect()
}

fn warning(client: &GithubClient) -> Option<LiveErrorKind> {
    client.warning().map(|error| error.kind)
}

#[test]
fn classic_policy_partial_envelope_preserves_graphql_details_and_recovers_thin_pr() {
    let harness = Harness::listing(
        |query| (query == SEARCH_AUTHORED).then(|| reply(200, fixture()["graphql"].clone())),
        |url| {
            assert_rest_request(url, "is:pr is:open author:@me archived:false");
            recovered_page()
        },
        true,
    );
    let mut client = GithubClient::default();
    let items = harness.fetch(&mut client, 0);
    assert_eq!(ids(&items), ["github:PR_VISIBLE", "github:PR_REST"]);
    assert_eq!(items[0].pr.as_ref().expect("GraphQL PR").additions, 17);
    assert_eq!(items[1].section, Some(PullRequestSection::Authored));
    assert_eq!(items[1].pr.as_ref().expect("REST PR").author, "ghost");
    assert_eq!(warning(&client), None);
    assert_eq!(harness.rest_calls(), 1);
    assert!(
        harness
            .transport
            .calls
            .lock()
            .iter()
            .any(|(method, _, headers, _)| {
                method == "GET"
                    && headers
                        .iter()
                        .any(|(key, value)| key == "Authorization" && value == "Bearer tok")
            })
    );
}

#[test]
fn classic_policy_accepts_null_and_absent_data_only_for_listings() {
    for envelope in [
        json!({"data": null, "errors": [refusal("restricted-org")]}),
        json!({"errors": [refusal("restricted-org")]}),
    ] {
        let harness = Harness::searches(
            move |query| (query == SEARCH_DIRECT).then(|| reply(200, envelope.clone())),
            |url| {
                assert_rest_request(url, SEARCH_DIRECT);
                recovered_page()
            },
        );
        let mut client = GithubClient::default();
        let items = harness.fetch(&mut client, 0);
        assert_eq!(ids(&items), ["github:PR_REST"]);
        assert_eq!(items[0].section, Some(PullRequestSection::Review));
        assert_eq!(warning(&client), None);
    }
}

#[test]
fn saml_only_listing_does_not_call_rest() {
    let harness = Harness::searches(
        |query| {
            (query == SEARCH_REVIEW).then(|| {
                let mut response = searched(json!([]));
                response["errors"] = json!([{
                    "type": "FORBIDDEN", "path": ["search", "nodes", 0],
                    "message": "SAML single sign-on is required"
                }]);
                reply(200, response)
            })
        },
        |_| panic!("unexpected REST search"),
    );
    let mut client = GithubClient::default();
    assert!(harness.fetch(&mut client, 0).is_empty());
    assert_eq!(warning(&client), Some(LiveErrorKind::Sso));
    assert_eq!(harness.rest_calls(), 0);
}

#[test]
fn org_evidence_can_be_a_duplicate_but_does_not_clear_another_org_or_search() {
    for other_org in [false, true] {
        let mut errors = vec![refusal("RESTRICTED-ORG")];
        if other_org {
            errors.push(refusal("missing-org"));
        }
        let mut duplicate = restricted_hit();
        duplicate["node_id"] = json!("PR_VISIBLE");
        duplicate["title"] = json!("REST duplicate");
        let harness = Harness::listing(
            move |query| match query {
                SEARCH_AUTHORED => Some(reply(
                    200,
                    searched(json!([{"id": "PR_VISIBLE", "updatedAt": "t"}])),
                )),
                SEARCH_REVIEW => Some(reply(200, json!({"errors": errors}))),
                _ => None,
            },
            move |url| {
                assert_rest_request(url, "is:pr is:open review-requested:@me archived:false");
                reply(200, rest_page(vec![duplicate.clone()]))
            },
            true,
        );
        let mut client = GithubClient::default();
        let items = harness.fetch(&mut client, 0);
        assert_eq!(ids(&items), ["github:PR_VISIBLE"]);
        assert_eq!(items[0].title, "Full GraphQL PR");
        assert_eq!(items[0].section, Some(PullRequestSection::Authored));
        assert_eq!(
            warning(&client),
            other_org.then_some(LiveErrorKind::TokenBlocked)
        );
    }
}

#[test]
fn only_complete_current_rest_pages_with_matching_org_evidence_clear_warning() {
    for scenario in [
        "empty",
        "unrelated",
        "timeout",
        "next",
        "total",
        "sso",
        "unknown-org",
        "unknown-coverage",
        "saml",
        "fine-grained",
        "unrelated-error",
    ] {
        let mut hit = restricted_hit();
        if scenario == "unrelated" {
            hit["repository_url"] = json!("https://api.github.com/repos/other-org/browser");
        }
        let mut page = rest_page((scenario != "empty").then_some(hit).into_iter().collect());
        match scenario {
            "timeout" => page["incomplete_results"] = json!(true),
            "unknown-coverage" => {
                page.as_object_mut()
                    .expect("REST page")
                    .remove("incomplete_results");
            }
            "total" => page["total_count"] = json!(101),
            _ => {}
        }
        let mut response = reply(200, page);
        let header = match scenario {
            "next" => Some((
                "link",
                "<https://api.github.com/search/issues?page=2>; rel=\"next\"",
            )),
            "sso" => Some(("x-github-sso", "partial-results; organizations=123")),
            _ => None,
        };
        if let Some((name, value)) = header {
            response.headers.insert(name.into(), value.into());
        }
        let mut errors = vec![refusal("restricted-org")];
        match scenario {
            "unknown-org" => errors[0]["message"] = json!("This organization forbids access via a personal access token (classic)."),
            "saml" => errors.push(json!({"type": "FORBIDDEN", "message": "SAML is required"})),
            "fine-grained" => errors.push(json!({"type": "FORBIDDEN", "path": ["search", "nodes", 0], "message": "A fine-grained token exceeded its lifetime limit"})),
            "unrelated-error" => errors.push(json!({"type": "OTHER", "message": "Separate GraphQL error"})),
            _ => {}
        }
        let harness = Harness::searches(
            move |query| (query == SEARCH_AUTHORED).then(|| reply(200, json!({"errors": errors}))),
            move |_| response.clone(),
        );
        let mut client = GithubClient::default();
        let items = harness.fetch(&mut client, 0);
        assert_eq!(items.len(), usize::from(scenario != "empty"), "{scenario}");
        assert_eq!(
            warning(&client),
            Some(match scenario {
                "saml" => LiveErrorKind::Sso,
                "unrelated-error" => LiveErrorKind::Other,
                _ => LiveErrorKind::TokenBlocked,
            }),
            "{scenario}"
        );
        assert_eq!(harness.rest_calls(), 1);
    }
}

#[test]
fn rest_cooldown_preserves_membership_without_holding_graphql_or_counting_cached_rows() {
    let _telemetry = crate::telemetry::test_client::start_isolated(true);
    let mut limited = reply(429, json!({"message": "API rate limit exceeded"}));
    limited.headers.extend([
        ("retry-after".into(), "40".into()),
        ("x-ratelimit-limit".into(), "30".into()),
        ("x-ratelimit-remaining".into(), "0".into()),
        ("x-ratelimit-reset".into(), "90".into()),
    ]);
    let harness =
        Harness::authored_rest(rest_replies([recovered_page(), limited, recovered_page()]));
    let mut client = GithubClient::default();
    for (now, expected_warning, rest_calls) in [
        (0, None, 1),
        (1_000, Some(LiveErrorKind::TokenBlocked), 2),
        (60_000, Some(LiveErrorKind::TokenBlocked), 2),
        (91_000, None, 3),
    ] {
        assert_eq!(ids(&harness.fetch(&mut client, now)), ["github:PR_REST"]);
        assert_eq!(warning(&client), expected_warning);
        assert_eq!(harness.rest_calls(), rest_calls);
        assert_eq!(client.paused_until(now), None);
        assert!(!client.was_held());
    }
    assert_eq!(harness.transport.calls.lock().len(), 15);
    let counts = ardia_telemetry::counts::take(ardia_telemetry::consent_now().as_ref());
    for (field, expected) in [
        ("live_github_rest_fallbacks", 3),
        ("live_github_rest_recovered", 2),
        ("live_github_rest_failed", 1),
    ] {
        assert_eq!(
            counts.get(field).and_then(Value::as_u64),
            Some(expected),
            "{field}"
        );
    }
}

#[test]
fn rest_cache_expires_and_closed_rows_remove_membership_before_expiry() {
    for closed in [false, true] {
        let failure = reply(502, json!({}));
        let second = if closed {
            let mut hit = restricted_hit();
            hit["state"] = json!("closed");
            let mut page = rest_page(vec![hit]);
            page["incomplete_results"] = json!(true);
            reply(200, page)
        } else {
            failure.clone()
        };
        let harness = Harness::authored_rest(rest_replies([recovered_page(), second, failure]));
        let mut client = GithubClient::default();
        assert_eq!(ids(&harness.fetch(&mut client, 0)), ["github:PR_REST"]);
        assert_eq!(
            harness.fetch(&mut client, 119_000).len(),
            usize::from(!closed)
        );
        let items = client
            .fetch_folder(&harness.net(), "tok", &harness.folder, false, 121_000)
            .expect("expired REST row");
        assert!(items.is_empty());
        assert_eq!(warning(&client), Some(LiveErrorKind::TokenBlocked));
    }
}

#[test]
fn account_replacement_during_rest_discards_response_and_does_not_reuse_old_membership() {
    let auth = Arc::new(Mutex::new(GithubAuth::default()));
    let callback_auth = auth.clone();
    let reads = AtomicUsize::new(0);
    let harness = Harness::authored_rest(move || match reads.fetch_add(1, Ordering::Relaxed) {
        0 => recovered_page(),
        1 => {
            callback_auth
                .try_lock()
                .expect("auth must stay unlocked during HTTP")
                .bump_generation();
            recovered_page()
        }
        _ => reply(502, json!({})),
    });
    let net = harness.net();
    let state = LiveState::default();
    let mut client = GithubClient::default();
    harness
        .secrets
        .set(&harness.endpoints.account(LiveSourceId::Github), "first");
    let items = client
        .fetch_folder_stored(&auth, &net, &state, &harness.folder, true, 0)
        .expect("first account");
    assert_eq!(ids(&items), ["github:PR_REST"]);
    let error = client
        .fetch_folder_stored(&auth, &net, &state, &harness.folder, true, 1_000)
        .expect_err("stale account");
    assert_eq!(error.kind, LiveErrorKind::SignedOut);
    harness.secrets.set(
        &harness.endpoints.account(LiveSourceId::Github),
        "replacement",
    );
    let items = client
        .fetch_folder_stored(&auth, &net, &state, &harness.folder, true, 2_000)
        .expect("replacement account");
    assert!(items.is_empty());
}

#[test]
fn rest_item_mapping_matches_the_typescript_reference() {
    let raw = restricted_hit();
    let item = gh::rest_pr_item(&raw).expect("mapped open pull request");
    assert_eq!(item.id, "github:PR_REST");
    assert_eq!(item.source, LiveSourceId::Github);
    assert_eq!(
        item.url,
        "https://github.com/restricted-org/browser/pull/27"
    );
    assert_eq!(item.title, "REST-only draft");
    assert_eq!(item.subtitle, "restricted-org/browser #27");
    assert_eq!(item.updated_at, 1_795_507_750_000);
    let pr = item.pr.expect("PR metadata");
    assert_eq!(pr.number, 27);
    assert_eq!(pr.repo, "restricted-org/browser");
    assert_eq!(pr.author, "ghost");
    assert_eq!(pr.author_avatar, None);
    assert!(pr.draft);
    assert_eq!(pr.comments, 3);
    assert!(pr.head_ref.is_empty());
    assert!(pr.base_ref.is_empty());
    assert_eq!(pr.review, None);
    assert!(pr.checks.is_empty());
    assert_eq!((pr.additions, pr.deletions, pr.changed_files), (0, 0, 0));

    let mut old = raw.clone();
    let fields = old.as_object_mut().expect("REST fields");
    fields.remove("draft");
    fields.remove("comments");
    fields.insert("node_id".into(), json!("PR_OLD"));
    fields.insert("updated_at".into(), json!("invalid"));
    fields.insert(
        "user".into(),
        json!({"login": "octo", "avatar_url": "https://avatars.githubusercontent.com/u/1"}),
    );
    let item = gh::rest_pr_item(&old).expect("mapped older pull request");
    assert_eq!(item.id, "github:PR_OLD");
    assert_eq!(item.updated_at, 0);
    let pr = item.pr.expect("PR metadata");
    assert_eq!(pr.author, "octo");
    assert_eq!(
        pr.author_avatar.as_deref(),
        Some("https://avatars.githubusercontent.com/u/1")
    );
    assert!(!pr.draft);
    assert_eq!(pr.comments, 0);

    for (field, value) in [
        ("node_id", json!("")),
        (
            "repository_url",
            json!("https://api.github.com/repos/restricted-org/"),
        ),
        ("pull_request", Value::Null),
        ("state", json!("closed")),
    ] {
        let mut invalid = raw.clone();
        invalid[field] = value;
        assert!(gh::rest_pr_item(&invalid).is_none(), "{field}");
    }
}

#[test]
fn empty_refs_cannot_start_or_extend_a_stack() {
    let mut parent = full_pr();
    parent["headRefName"] = json!("");
    let mut child = full_pr();
    child["id"] = json!("PR_CHILD");
    child["baseRefName"] = json!("");
    let items = gh::with_stacks(
        [parent, child]
            .iter()
            .filter_map(|pr| gh::pr_item(pr, Some(PullRequestSection::Authored)))
            .collect(),
    );
    assert_eq!(items.len(), 2);
    assert!(
        items
            .iter()
            .all(|item| item.pr.as_ref().expect("PR").stack.is_none())
    );
}

#[test]
fn classic_refusal_envelopes_still_error_for_viewer_requests() {
    let harness = Harness::new(|method, _, payload| {
        assert_eq!(method, "POST");
        assert_eq!(body(payload)["query"], gh::VIEWER_QUERY);
        reply(200, json!({"errors": [refusal("restricted-org")]}))
    });
    assert_eq!(
        GithubClient::default()
            .viewer(&harness.net(), "tok", 0)
            .expect_err("viewer has no data")
            .kind,
        LiveErrorKind::Other
    );
}

#[test]
fn clean_search_invalidates_rest_membership_even_if_a_later_search_fails() {
    for later_search_fails in [false, true] {
        let round = AtomicUsize::new(0);
        let harness = Harness::searches(
            move |query| match query {
                SEARCH_AUTHORED => {
                    (round.fetch_add(1, Ordering::Relaxed) != 1).then(classic_refusal)
                }
                SEARCH_REVIEW if later_search_fails && round.load(Ordering::Relaxed) == 2 => {
                    Some(reply(502, json!({})))
                }
                _ => None,
            },
            {
                let rest = rest_replies([recovered_page(), reply(502, json!({}))]);
                move |_| rest()
            },
        );
        let mut client = GithubClient::default();
        assert_eq!(ids(&harness.fetch(&mut client, 0)), ["github:PR_REST"]);
        let clean = client.fetch_folder(&harness.net(), "tok", &harness.folder, true, 1_000);
        if later_search_fails {
            assert!(clean.is_err());
        } else {
            assert!(clean.expect("clean listing").is_empty());
            assert_eq!(warning(&client), None);
        }
        let items = client
            .fetch_folder(
                &harness.net(),
                "tok",
                &harness.folder,
                !later_search_fails,
                2_000,
            )
            .expect("old listing invalidated after clean search");
        assert!(items.is_empty());
        assert_eq!(warning(&client), Some(LiveErrorKind::TokenBlocked));
        assert_eq!(harness.rest_calls(), 2);
    }
}

#[test]
fn partial_rest_adds_new_hits_and_a_complete_page_replaces_prior_membership() {
    let mut hit = restricted_hit();
    hit["node_id"] = json!("PR_ADDED");
    let complete = rest_page(vec![hit]);
    let mut incomplete = complete.clone();
    incomplete["incomplete_results"] = json!(true);
    let harness = Harness::authored_rest(rest_replies([
        recovered_page(),
        reply(200, incomplete),
        reply(200, complete),
    ]));
    let mut client = GithubClient::default();
    assert_eq!(ids(&harness.fetch(&mut client, 0)), ["github:PR_REST"]);
    assert_eq!(
        ids(&harness.fetch(&mut client, 1_000)),
        ["github:PR_ADDED", "github:PR_REST"]
    );
    assert_eq!(warning(&client), Some(LiveErrorKind::TokenBlocked));
    assert_eq!(ids(&harness.fetch(&mut client, 2_000)), ["github:PR_ADDED"]);
    assert_eq!(warning(&client), None);
    assert_eq!(harness.rest_calls(), 3);
}
