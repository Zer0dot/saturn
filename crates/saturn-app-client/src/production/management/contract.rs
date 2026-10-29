use crate::production::configuration::sections::SectionSession;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::production) enum ManagementIntent {
    Open,
    Terminate(Vec<String>),
    Restore(Vec<String>),
    EditAvatar(String),
    RetryFailed,
    StopAll,
    ClearPending,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::production) struct ManagementCommitted {
    pub session: SectionSession,
    pub selected_at_request: Option<String>,
    pub affected_ids: Vec<String>,
}
