use std::collections::HashSet;

use super::{LiveItem, LiveState};

impl LiveState {
    pub fn reconcile_hidden_github_rest(
        &mut self,
        folder: &str,
        fetched_ids: &HashSet<String>,
        succeeded: bool,
        now: i64,
    ) {
        if succeeded && let Some(items) = self.hidden.get_mut(folder) {
            for item in items.iter_mut().filter(|it| !fetched_ids.contains(&it.id)) {
                if let Some(expiry) = item
                    .pr
                    .as_mut()
                    .and_then(|pr| pr.github_rest_expires_at.as_mut())
                {
                    *expiry = (*expiry).min(now);
                }
            }
        }
        if let Some(items) = self.repo_hidden.get_mut(folder) {
            items.retain(|it| {
                !it.is_github_rest()
                    || fetched_ids.contains(&it.id)
                    || (!succeeded && it.github_rest_fresh(now))
            });
        }
    }

    pub(super) fn retain_github_rest_rows(&mut self, keep: impl Fn(&LiveItem) -> bool) {
        for (folder, items) in &mut self.items {
            let mut dropped = HashSet::new();
            items.retain(|it| {
                if it.is_github_rest() && !keep(it) {
                    dropped.insert(it.id.clone());
                    return false;
                }
                true
            });
            if !dropped.is_empty()
                && let Some(unread) = self.unread.get_mut(folder)
            {
                unread.retain(|id| !dropped.contains(id));
            }
        }
        for items in self.repo_hidden.values_mut() {
            items.retain(|it| !it.is_github_rest() || keep(it));
        }
    }
}
