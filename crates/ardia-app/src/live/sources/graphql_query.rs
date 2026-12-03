#[derive(Clone, Copy)]
pub(super) enum GraphqlQuery<'a> {
    Listing(&'a str),
    Other(&'a str),
}
