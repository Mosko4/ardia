use ardia_state::live::LiveItem;

#[derive(Clone, Debug)]
pub(super) struct RestObservation {
    pub(super) at: i64,
    pub(super) item: LiveItem,
}
