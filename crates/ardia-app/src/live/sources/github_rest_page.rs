use std::collections::{HashMap, HashSet};
use std::time::Instant;

use ardia_state::live::github as gh;
use ardia_state::live::{GITHUB_REST_MEMBERSHIP_MS, LiveError};
use parking_lot::Mutex;
use serde_json::Value;

use super::github_search::GithubSearch;
use super::{
    GithubAuth, GithubClient, GithubListing, LIST_SHARED_MS, Net, RestObservation, bearer,
    elapsed_from, github_generation_guard, graphql_errors, is_rate_limit_reply, quota_reset_at,
    retry_after_at,
};
use crate::net::{Reply, encode};

struct GithubRestPage {
    complete: bool,
    open: Vec<(String, RestObservation)>,
    closed: HashSet<String>,
}

impl GithubRestPage {
    fn from_reply(reply: &Reply, at: i64) -> Option<Self> {
        if reply.status != 200 {
            return None;
        }
        let response = reply.json()?;
        let items = response.get("items")?.as_array()?;
        let reported_complete = response.get("incomplete_results").and_then(Value::as_bool)
            == Some(false)
            && response
                .get("total_count")
                .and_then(Value::as_u64)
                .is_some_and(|total| total <= items.len() as u64);
        let more_in_link = reply.header("link").is_some_and(|link| {
            link.split('>')
                .skip(1)
                .filter_map(|tail| tail.split('<').next())
                .flat_map(|params| params.split(';').skip(1))
                .filter_map(|param| param.split_once('='))
                .any(|(name, value)| {
                    name.trim() == "rel"
                        && value
                            .trim()
                            .trim_end_matches(',')
                            .trim_end()
                            .trim_matches('"')
                            .split_ascii_whitespace()
                            .any(|rel| rel == "next")
                })
        });
        let partial_sso = reply.header("x-github-sso").is_some();
        let complete = reported_complete && !more_in_link && !partial_sso;
        let mut closed = HashSet::new();
        let mut open = Vec::new();
        for raw in items {
            let Some(id) = raw
                .get("node_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            if raw.get("state").and_then(Value::as_str) == Some("closed")
                && raw.get("pull_request").is_some_and(Value::is_object)
            {
                closed.insert(id.to_owned());
            } else if let Some(mut item) = gh::rest_pr_item(raw)
                && let Some(pr) = item.pr.as_mut()
            {
                pr.github_rest_expires_at = Some(at.saturating_add(GITHUB_REST_MEMBERSHIP_MS));
                open.push((id.to_owned(), RestObservation { at, item }));
            }
        }
        Some(Self {
            complete,
            open,
            closed,
        })
    }

    fn confirms_org(&self, org: &str, closed: &HashSet<String>) -> bool {
        self.complete
            && self
                .open
                .iter()
                .filter(|(id, _)| !closed.contains(id))
                .any(|(_, observed)| {
                    observed
                        .item
                        .pr
                        .as_ref()
                        .and_then(|pr| pr.repo.split_once('/'))
                        .is_some_and(|(owner, _)| owner.eq_ignore_ascii_case(org))
                })
    }
}

impl GithubClient {
    fn read_rest_search(
        &mut self,
        net: &Net,
        stored: Option<(&Mutex<GithubAuth>, u64)>,
        search: GithubSearch,
        now: i64,
        sent: &mut bool,
    ) -> Result<Option<GithubRestPage>, LiveError> {
        if self.rest_pause.is_some_and(|pause| pause.retry_at > now)
            || self.rest_quota_until.is_some_and(|reset| reset > now)
        {
            return Ok(None);
        }

        let qualifiers = search
            .qualifiers()
            .strip_suffix(" sort:updated-desc")
            .unwrap_or(search.qualifiers());
        let url = format!(
            "{}?q={}&sort=updated&order=desc&per_page=100",
            net.endpoints.github_rest_search(),
            encode(qualifiers)
        );
        let headers = [
            (
                "Authorization",
                bearer(self.token.as_deref().unwrap_or_default()),
            ),
            ("Accept", "application/vnd.github+json".to_owned()),
        ];
        drop(github_generation_guard(stored)?);
        if !*sent {
            ardia_telemetry::counts::count("live_github_rest_fallbacks");
            *sent = true;
        }
        let started = Instant::now();
        let reply = net.transport.send("GET", &url, &headers, None).ok();
        let at = elapsed_from(now, started);
        let page = reply
            .as_ref()
            .and_then(|reply| GithubRestPage::from_reply(reply, at));
        if page.is_none() {
            ardia_telemetry::counts::count("live_github_rest_failed");
        }

        let _guard = github_generation_guard(stored)?;
        if let Some(reply) = reply.as_ref() {
            let retry_after = retry_after_at(reply, at);
            let quota_exhausted = reply.header("x-ratelimit-remaining").map(str::trim) == Some("0");
            self.rest_quota_until = quota_exhausted.then(|| quota_reset_at(reply, at)).flatten();
            if page.is_some() {
                self.rest_pause = None;
            }
            if retry_after.is_some()
                || (quota_exhausted && self.rest_quota_until.is_none())
                || (page.is_none() && is_rate_limit_reply(reply, true))
            {
                self.rest_pause = Some(Self::next_pause(
                    self.rest_pause,
                    retry_after.max(self.rest_quota_until),
                    at,
                ));
            }
        }
        Ok(page)
    }

    pub(super) fn rest_listing(
        &mut self,
        net: &Net,
        stored: Option<(&Mutex<GithubAuth>, u64)>,
        responses: &[Value; 3],
        now: i64,
    ) -> Result<GithubListing, LiveError> {
        let started = Instant::now();
        let mut listing = gh::listing_of(&responses[0], &responses[1], &responses[2]);
        let mut sent = false;
        let mut closed = HashSet::new();
        let mut pages = [None, None, None];
        for (search, response) in GithubSearch::ALL.into_iter().zip(responses) {
            let errors = graphql_errors(response);
            let page = if errors
                .iter()
                .any(|error| gh::classic_pat_refusal(error).is_some())
            {
                self.read_rest_search(net, stored, search, elapsed_from(now, started), &mut sent)?
            } else {
                None
            };
            if let Some(page) = &page {
                closed.extend(page.closed.iter().cloned());
            }
            pages[search as usize] = page;
        }

        let _guard = github_generation_guard(stored)?;
        let mut fresh = HashSet::new();
        let mut unresolved_errors = Vec::new();
        for ((search, response), page) in GithubSearch::ALL.into_iter().zip(responses).zip(pages) {
            let errors = graphql_errors(response);
            if let Some(page) = page {
                unresolved_errors.extend(errors.iter().filter(|error| {
                    !gh::classic_pat_refusal(error)
                        .and_then(gh::classic_pat_org)
                        .is_some_and(|org| page.confirms_org(org, &closed))
                }));
                let membership = &mut self.rest_membership[search as usize];
                if page.complete {
                    membership.clear();
                }
                for (id, observation) in
                    page.open.into_iter().filter(|(id, _)| !closed.contains(id))
                {
                    fresh.insert(id.clone());
                    membership.insert(id, observation);
                }
            } else {
                unresolved_errors.extend(errors);
            }
        }

        let at = elapsed_from(now, started);
        let mut reuse_until = at.saturating_add(LIST_SHARED_MS);
        let mut thin: HashMap<String, &RestObservation> = HashMap::new();
        let warning = gh::listing_warning(&unresolved_errors);

        for search in GithubSearch::ALL {
            let membership = &mut self.rest_membership[search as usize];
            membership.retain(|id, observed| {
                !closed.contains(id) && observed.at.saturating_add(GITHUB_REST_MEMBERSHIP_MS) > at
            });
            let mut rows: Vec<_> = membership.iter().collect();
            rows.sort_unstable_by(|(a_id, a), (b_id, b)| {
                b.item
                    .updated_at
                    .cmp(&a.item.updated_at)
                    .then(a_id.cmp(b_id))
            });
            for (id, observed) in rows {
                reuse_until =
                    reuse_until.min(observed.at.saturating_add(GITHUB_REST_MEMBERSHIP_MS));
                let section = match search {
                    GithubSearch::Authored => &mut listing.authored,
                    GithubSearch::Review | GithubSearch::Direct => &mut listing.review,
                };
                if !section.contains(id) {
                    section.push(id.clone());
                }
                if matches!(search, GithubSearch::Direct) {
                    listing.direct.insert(id.clone());
                }
                if !listing.keys.contains_key(id) {
                    let current = thin.entry(id.clone()).or_insert(observed);
                    if (observed.at, observed.item.updated_at)
                        > (current.at, current.item.updated_at)
                    {
                        *current = observed;
                    }
                }
            }
        }
        fresh.retain(|id| thin.contains_key(id));
        ardia_telemetry::counts::add("live_github_rest_recovered", fresh.len() as u64);
        Ok(GithubListing {
            membership: listing,
            warning,
            rest_items: thin
                .into_iter()
                .map(|(id, entry)| (id, entry.item.clone()))
                .collect(),
            fresh_rest_ids: fresh,
            reuse_until,
        })
    }
}
