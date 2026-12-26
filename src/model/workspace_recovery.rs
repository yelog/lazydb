use crate::{
    model::{
        text_input::{TextInput, TextInputEdit},
        transaction::DeferredIntent,
    },
    persistence::workspace::recovery::{Finish, Report, Response, WorkspaceStatus},
};

#[derive(Clone, Debug, PartialEq)]
pub enum RecoveryAction {
    Open,
    Move(isize),
    Back,
    Enter,
    Copy,
    Retry,
    Preview(Finish),
    Export,
    Edit(TextInputEdit),
    Paste(String),
    Discard,
    Status(WorkspaceStatus),
    Complete(Box<Result<Response, String>>),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RecoveryView {
    pub report: Report,
    pub selected: usize,
    pub detail: bool,
    pub scroll: usize,
    pub busy: bool,
    pub export: Option<TextInput>,
    pub leave: Option<DeferredIntent>,
}
