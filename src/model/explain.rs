use crate::{
    db::query::QueryOutcome, model::workspace::ExecutionContext, sql::ExecutionDraft,
    ui::query_plan::Plan,
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Open,
    Toggle,
    Accept,
    Back,
    Scroll { delta: i32, width: u16 },
    Finished(Uuid, Result<Box<QueryOutcome>, String>),
}

#[derive(Clone, Debug)]
pub struct Request {
    pub(crate) id: Uuid,
    pub(crate) draft: ExecutionDraft,
    pub(crate) cancel: CancellationToken,
}

impl PartialEq for Request {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.draft == other.draft
    }
}
impl Eq for Request {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Output {
    pub headings: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub plan: Option<Plan>,
    pub truncated: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Review { accept: bool },
    Waiting,
    Loaded(Arc<Output>),
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    pub(crate) request: Request,
    pub(crate) context: ExecutionContext,
    pub(crate) state: State,
    pub(crate) raw: bool,
    pub(crate) offset: usize,
}
