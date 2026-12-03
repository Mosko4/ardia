use ardia_state::live::github::{SEARCH_AUTHORED, SEARCH_DIRECT, SEARCH_REVIEW};

#[derive(Clone, Copy)]
pub(super) enum GithubSearch {
    Authored,
    Review,
    Direct,
}

impl GithubSearch {
    pub(super) const ALL: [Self; 3] = [Self::Authored, Self::Review, Self::Direct];

    pub(super) fn qualifiers(self) -> &'static str {
        match self {
            Self::Authored => SEARCH_AUTHORED,
            Self::Review => SEARCH_REVIEW,
            Self::Direct => SEARCH_DIRECT,
        }
    }
}
