use std::collections::HashSet;

use ardia_state::live::{LiveError, LiveItem};

#[derive(Clone, Default)]
pub(super) struct SourceListing {
    pub(super) items: Vec<LiveItem>,
    pub(super) warning: Option<LiveError>,
    pub(super) display_only: HashSet<String>,
}
