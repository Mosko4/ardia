use super::*;
use crate::net::stub::{StubTransport, json as reply};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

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

fn body(body: Option<&[u8]>) -> Value {
    serde_json::from_slice(body.expect("GraphQL request body")).expect("GraphQL JSON")
}

fn assert_rest_request(method: &str, url: &str, query: &str) {
    assert_eq!(method, "GET");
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
    let harness = Harness::new(|method, url, payload| {
        if method == "GET" {
            assert_rest_request(method, url, "is:pr is:open author:@me archived:false");
            return reply(200, fixture()["rest"].clone());
        }
        let request = body(payload);
        if request["variables"]["q"] == SEARCH_AUTHORED {
            reply(200, fixture()["graphql"].clone())
        } else if request["variables"]["ids"].is_array() {
            assert_eq!(request["variables"]["ids"], json!(["PR_VISIBLE"]));
            reply(200, json!({"data": {"nodes": [full_pr()]}}))
        } else {
            reply(200, searched(json!([])))
        }
    });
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
        let harness = Harness::new(move |method, url, payload| {
            if method == "GET" {
                assert_rest_request(method, url, SEARCH_DIRECT);
                return reply(200, fixture()["rest"].clone());
            }
            let request = body(payload);
            if request["variables"]["q"] == SEARCH_DIRECT {
                reply(200, envelope.clone())
            } else {
                assert!(
                    request["variables"]["q"].is_string(),
                    "thin PR fetched again"
                );
                reply(200, searched(json!([])))
            }
        });
        let mut client = GithubClient::default();
        let items = harness.fetch(&mut client, 0);
        assert_eq!(ids(&items), ["github:PR_REST"]);
        assert_eq!(items[0].section, Some(PullRequestSection::Review));
        assert_eq!(warning(&client), None);
    }
}

#[test]
fn saml_only_listing_does_not_call_rest() {
    let harness = Harness::new(|method, _, payload| {
        assert_eq!(method, "POST");
        let mut response = searched(json!([]));
        if body(payload)["variables"]["q"] == SEARCH_REVIEW {
            response["errors"] = json!([{
                "type": "FORBIDDEN", "path": ["search", "nodes", 0],
                "message": "SAML single sign-on is required"
            }]);
        }
        reply(200, response)
    });
    let mut client = GithubClient::default();
    assert!(harness.fetch(&mut client, 0).is_empty());
    assert_eq!(warning(&client), Some(LiveErrorKind::Sso));
    assert_eq!(harness.rest_calls(), 0);
}

#[test]
fn org_evidence_can_be_a_duplicate_but_does_not_clear_another_org_or_search() {
    for other_org in [false, true] {
        let harness = Harness::new(move |method, url, payload| {
            if method == "GET" {
                assert_rest_request(
                    method,
                    url,
                    "is:pr is:open review-requested:@me archived:false",
                );
                let mut duplicate = restricted_hit();
                duplicate["node_id"] = json!("PR_VISIBLE");
                duplicate["title"] = json!("REST duplicate");
                return reply(200, rest_page(vec![duplicate]));
            }
            let request = body(payload);
            if request["variables"]["q"] == SEARCH_AUTHORED {
                reply(
                    200,
                    searched(json!([{"id": "PR_VISIBLE", "updatedAt": "t"}])),
                )
            } else if request["variables"]["q"] == SEARCH_REVIEW {
                let mut errors = vec![refusal("RESTRICTED-ORG")];
                if other_org {
                    errors.push(refusal("missing-org"));
                }
                reply(200, json!({"errors": errors}))
            } else if request["variables"]["ids"].is_array() {
                assert_eq!(request["variables"]["ids"], json!(["PR_VISIBLE"]));
                reply(200, json!({"data": {"nodes": [full_pr()]}}))
            } else {
                reply(200, searched(json!([])))
            }
        });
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
        let harness = Harness::new(move |method, _, payload| {
            if method == "GET" {
                let mut hit = restricted_hit();
                if scenario == "unrelated" {
                    hit["repository_url"] = json!("https://api.github.com/repos/other-org/browser");
                }
                let mut page = rest_page(if scenario == "empty" {
                    vec![]
                } else {
                    vec![hit]
                });
                if scenario == "timeout" {
                    page["incomplete_results"] = json!(true);
                }
                if scenario == "unknown-coverage" {
                    page.as_object_mut()
                        .expect("REST page")
                        .remove("incomplete_results");
                }
                if scenario == "total" {
                    page["total_count"] = json!(101);
                }
                let mut response = reply(200, page);
                if scenario == "next" {
                    response.headers.insert(
                        "link".into(),
                        "<https://api.github.com/search/issues?page=2>; rel=\"next\"".into(),
                    );
                }
                if scenario == "sso" {
                    response.headers.insert(
                        "x-github-sso".into(),
                        "partial-results; organizations=123".into(),
                    );
                }
                return response;
            }
            if body(payload)["variables"]["q"] == SEARCH_AUTHORED {
                let mut errors = vec![refusal("restricted-org")];
                match scenario {
                    "unknown-org" => errors[0]["message"] = json!("This organization forbids access via a personal access token (classic)."),
                    "saml" => errors.push(json!({"type": "FORBIDDEN", "message": "SAML is required"})),
                    "fine-grained" => errors.push(json!({"type": "FORBIDDEN", "path": ["search", "nodes", 0], "message": "A fine-grained token exceeded its lifetime limit"})),
                    "unrelated-error" => errors.push(json!({"type": "OTHER", "message": "Separate GraphQL error"})),
                    _ => {}
                }
                return reply(200, json!({"errors": errors}));
            }
            reply(200, searched(json!([])))
        });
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
    let requests = Arc::new(AtomicUsize::new(0));
    let reads = requests.clone();
    let harness = Harness::new(move |method, _, payload| {
        if method == "GET" {
            return match reads.fetch_add(1, Ordering::Relaxed) {
                0 | 2 => reply(200, fixture()["rest"].clone()),
                1 => {
                    let mut response = reply(429, json!({"message": "API rate limit exceeded"}));
                    response.headers.insert("retry-after".into(), "40".into());
                    response
                        .headers
                        .insert("x-ratelimit-limit".into(), "30".into());
                    response
                        .headers
                        .insert("x-ratelimit-remaining".into(), "0".into());
                    response
                        .headers
                        .insert("x-ratelimit-reset".into(), "90".into());
                    response
                }
                _ => panic!("unexpected REST search"),
            };
        }
        if body(payload)["variables"]["q"] == SEARCH_AUTHORED {
            reply(200, json!({"errors": [refusal("restricted-org")]}))
        } else {
            reply(200, searched(json!([])))
        }
    });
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
        let reads = AtomicUsize::new(0);
        let harness = Harness::new(move |method, _, payload| {
            if method == "GET" {
                return match reads.fetch_add(1, Ordering::Relaxed) {
                    0 => reply(200, fixture()["rest"].clone()),
                    1 if closed => {
                        let mut hit = restricted_hit();
                        hit["state"] = json!("closed");
                        let mut page = rest_page(vec![hit]);
                        page["incomplete_results"] = json!(true);
                        reply(200, page)
                    }
                    _ => reply(502, json!({})),
                };
            }
            if body(payload)["variables"]["q"] == SEARCH_AUTHORED {
                reply(200, json!({"errors": [refusal("restricted-org")]}))
            } else {
                reply(200, searched(json!([])))
            }
        });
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
    let harness = Harness::new(move |method, _, payload| {
        if method == "GET" {
            return match reads.fetch_add(1, Ordering::Relaxed) {
                0 => reply(200, fixture()["rest"].clone()),
                1 => {
                    callback_auth
                        .try_lock()
                        .expect("auth must stay unlocked during HTTP")
                        .bump_generation();
                    reply(200, fixture()["rest"].clone())
                }
                _ => reply(502, json!({})),
            };
        }
        if body(payload)["variables"]["q"] == SEARCH_AUTHORED {
            reply(200, json!({"errors": [refusal("restricted-org")]}))
        } else {
            reply(200, searched(json!([])))
        }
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
fn a_search_that_stops_reporting_the_classic_refusal_forgets_its_rest_membership() {
    let round = AtomicUsize::new(0);
    let harness = Harness::new(move |method, _, payload| {
        if method == "GET" {
            return if round.load(Ordering::Relaxed) == 1 {
                reply(200, fixture()["rest"].clone())
            } else {
                reply(503, json!({}))
            };
        }
        if body(payload)["variables"]["q"] == SEARCH_AUTHORED
            && round.fetch_add(1, Ordering::Relaxed) != 1
        {
            return reply(200, json!({"errors": [refusal("restricted-org")]}));
        }
        reply(200, searched(json!([])))
    });
    let mut client = GithubClient::default();
    assert_eq!(ids(&harness.fetch(&mut client, 0)), ["github:PR_REST"]);
    assert!(harness.fetch(&mut client, 1_000).is_empty());
    assert_eq!(warning(&client), None);
    assert!(harness.fetch(&mut client, 2_000).is_empty());
    assert_eq!(warning(&client), Some(LiveErrorKind::TokenBlocked));
    assert_eq!(harness.rest_calls(), 2);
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
fn clean_search_response_invalidates_retention_even_if_a_later_search_fails() {
    let round = AtomicUsize::new(0);
    let harness = Harness::new(move |method, _, payload| {
        if method == "GET" {
            return if round.load(Ordering::Relaxed) == 1 {
                reply(200, fixture()["rest"].clone())
            } else {
                reply(502, json!({}))
            };
        }
        let request = body(payload);
        if request["variables"]["q"] == SEARCH_AUTHORED
            && round.fetch_add(1, Ordering::Relaxed) != 1
        {
            return reply(200, json!({"errors": [refusal("restricted-org")]}));
        }
        if request["variables"]["q"] == SEARCH_REVIEW && round.load(Ordering::Relaxed) == 2 {
            return reply(502, json!({}));
        }
        reply(200, searched(json!([])))
    });
    let mut client = GithubClient::default();
    assert_eq!(ids(&harness.fetch(&mut client, 0)), ["github:PR_REST"]);
    assert!(
        client
            .fetch_folder(&harness.net(), "tok", &harness.folder, true, 1_000)
            .is_err()
    );
    let items = client
        .fetch_folder(&harness.net(), "tok", &harness.folder, false, 2_000)
        .expect("old listing invalidated after clean search");
    assert!(items.is_empty());
    assert_eq!(warning(&client), Some(LiveErrorKind::TokenBlocked));
    assert_eq!(harness.rest_calls(), 2);
}

#[test]
fn partial_rest_adds_new_hits_and_a_complete_page_replaces_prior_membership() {
    let reads = AtomicUsize::new(0);
    let harness = Harness::new(move |method, _, payload| {
        if method == "GET" {
            let round = reads.fetch_add(1, Ordering::Relaxed);
            let mut hit = restricted_hit();
            if round != 0 {
                hit["node_id"] = json!("PR_ADDED");
            }
            let mut page = rest_page(vec![hit]);
            page["incomplete_results"] = json!(round == 1);
            return reply(200, page);
        }
        if body(payload)["variables"]["q"] == SEARCH_AUTHORED {
            reply(200, json!({"errors": [refusal("restricted-org")]}))
        } else {
            reply(200, searched(json!([])))
        }
    });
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
