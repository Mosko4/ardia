use std::collections::{HashMap, HashSet};
use std::time::Instant;

use ardia_state::live::github::{self as gh, Listing};
use ardia_state::live::{LiveError, LiveErrorKind, LiveItem, LiveState};
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::github_search::GithubSearch;
use super::{
    GithubAuth, GithubClient, GraphqlQuery, Net, elapsed_from, github_generation_guard,
    graphql_errors,
};

#[derive(Clone, Debug)]
pub(super) struct GithubListing {
    pub(super) membership: Listing,
    pub(super) warning: Option<LiveError>,
    pub(super) rest_items: HashMap<String, LiveItem>,
    pub(super) fresh_rest_ids: HashSet<String>,
    pub(super) reuse_until: i64,
}

impl GithubClient {
    pub(super) fn listing(
        &mut self,
        net: &Net,
        stored: Option<(&Mutex<GithubAuth>, &LiveState, u64)>,
        interactive: bool,
        now: i64,
    ) -> Result<GithubListing, LiveError> {
        let generation = stored.map(|(auth, _, generation)| (auth, generation));
        drop(github_generation_guard(generation)?);
        let started = Instant::now();
        if let Some(listing) = &self.list
            && !interactive
            && now < listing.reuse_until
        {
            return Ok(listing.clone());
        }
        let search_query = gh::search_query();
        let mut search = |search: GithubSearch, query: &str| -> Result<Value, LiveError> {
            let response = self.graphql(
                net,
                stored,
                interactive,
                elapsed_from(now, started),
                GraphqlQuery::Listing(query),
                json!({ "q": search.qualifiers() }),
            )?;
            let membership = &mut self.rest_membership[search as usize];
            if !membership.is_empty()
                && !graphql_errors(&response)
                    .iter()
                    .any(|error| gh::classic_pat_refusal(error).is_some())
            {
                let _guard = github_generation_guard(generation)?;
                membership.clear();
                self.list = None;
            }
            Ok(response)
        };
        let authored = search(GithubSearch::Authored, &search_query)?;
        let review = search(GithubSearch::Review, &search_query)?;
        let direct = search(GithubSearch::Direct, &gh::direct_query())?;
        let listing = self.rest_listing(
            net,
            generation,
            &[authored, review, direct],
            elapsed_from(now, started),
        )?;
        let _guard = github_generation_guard(generation)?;
        if listing.warning.as_ref().is_some_and(|warning| {
            matches!(
                warning.kind,
                LiveErrorKind::TokenBlocked | LiveErrorKind::Sso
            )
        }) {
            ardia_telemetry::counts::count("live_github_blocked_listings");
        }
        self.details
            .retain(|id, _| listing.membership.keys.contains_key(id));
        self.list = Some(listing.clone());
        Ok(listing)
    }

    pub fn is_retained_rest_item(&self, item: &LiveItem) -> bool {
        item.is_github_rest()
            && self.list.as_ref().is_none_or(|listing| {
                item.id
                    .strip_prefix("github:")
                    .is_none_or(|id| !listing.fresh_rest_ids.contains(id))
            })
    }

    pub fn warning(&self) -> Option<LiveError> {
        self.list
            .as_ref()
            .and_then(|listing| listing.warning.clone())
    }
}
