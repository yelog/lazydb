//! Result exports are independent of database backups and table-local yanks.
pub(crate) mod encode;
pub(crate) mod file;

use crate::{
    db::{export::ExportPlan, query::ColumnMeta},
    identity::ConnectionIdentity,
    model::{
        execution_target::ExecutionTarget,
        relation_edit::RowValues,
        text_input::{TextInput, TextInputEdit},
    },
};
use encode::{Format, Options};
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq)]
pub enum ExportAction {
    Open {
        file: bool,
    },
    Next(i32),
    Change(i32),
    Edit(TextInputEdit),
    Paste(String),
    Enter,
    Back,
    Scroll(i32),
    ShowProgress,
    CancelJob,
    Progress {
        id: Uuid,
        rows: usize,
        bytes: u64,
    },
    Finished {
        id: Uuid,
        result: Result<String, String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    Row,
    Selection,
    Page,
    All,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum Field {
    Cancel,
    Scope,
    Version,
    Dest,
    Format,
    Headers,
    Null,
    Protect,
    Path,
    Submit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Identity {
    pub tab: Uuid,
    pub revision: u64,
    pub derived: Option<u64>,
    pub index: usize,
    pub generation: u64,
    pub transaction: u64,
    pub edit_revision: Option<u64>,
    pub row: usize,
    pub selection: Option<(usize, usize)>,
    pub columns: Vec<ColumnMeta>,
    pub target: Option<ExecutionTarget>,
    pub connection: Option<ConnectionIdentity>,
    pub label: String,
    pub bound: Option<ExecutionTarget>,
    pub profile: Option<(
        crate::profile::CatalogScope,
        crate::profile::Environment,
        bool,
    )>,
    pub stale: bool,
    pub replay: Result<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    pub(crate) identity: Identity,
    pub(crate) scope: Scope,
    pub(crate) file: bool,
    pub(crate) options: Options,
    pub(crate) dirty: bool,
    pub(crate) local: Option<bool>,
    pub(crate) path: TextInput,
    pub(crate) focus: Field,
    pub(crate) review: bool,
    pub(crate) reviewed_destination: Option<file::Destination>,
    pub(crate) error: Option<String>,
    pub(crate) scroll: usize,
    pub(crate) preview: String,
    pub(crate) detail: String,
    pub(crate) summary: String,
    pub(crate) counts: String,
    pub(crate) issue: Option<String>,
    pub(crate) has_rows: bool,
}

impl Form {
    pub(crate) fn fields(&self) -> Vec<Field> {
        use Field::*;
        if self.review {
            return vec![Cancel, Submit];
        }
        let mut fields = vec![Cancel, Scope];
        if self.dirty {
            fields.push(Version)
        }
        if self.scope != self::Scope::All {
            fields.push(Dest)
        }
        fields.push(Format);
        if self.options.delimited() {
            fields.extend([Headers, Null, Protect])
        }
        if self.file {
            fields.push(Path)
        }
        fields.push(Submit);
        fields
    }

    pub(crate) fn next(&mut self, delta: i32) {
        self.focus = cycle(&self.fields(), self.focus, delta);
        if !self.review {
            self.scroll = 0;
        }
    }

    pub(crate) fn change(&mut self, delta: i32) {
        match self.focus {
            Field::Scope => {
                let mut scopes = vec![];
                if self.identity.selection.is_some() {
                    scopes.push(Scope::Selection)
                } else if self.has_rows {
                    scopes.push(Scope::Row)
                }
                scopes.push(Scope::Page);
                if self.identity.replay.is_ok() {
                    scopes.push(Scope::All)
                }
                self.scope = cycle(&scopes, self.scope, delta);
                if self.scope == Scope::All {
                    self.file = true
                }
            }
            Field::Dest if self.scope != Scope::All => self.file = !self.file,
            Field::Version => self.local = Some(self.local.map_or(delta < 0, |l| !l)),
            Field::Format => {
                let old = self.options.format;
                self.options.format = cycle(&Format::ALL, old, delta);
                if self.path.value() == format!("results.{}", old.extension()) {
                    self.path
                        .set(format!("results.{}", self.options.format.extension()));
                }
            }
            Field::Headers => self.options.headers = !self.options.headers,
            Field::Null => self.options.empty_null = !self.options.empty_null,
            Field::Protect => self.options.protect = !self.options.protect,
            _ => {}
        }
    }
}

fn cycle<T: Copy + PartialEq>(items: &[T], selected: T, delta: i32) -> T {
    let index = items.iter().position(|i| *i == selected).unwrap_or(0);
    items[(index as i64 + i64::from(delta)).rem_euclid(items.len() as i64) as usize]
}

#[derive(Debug, Clone)]
pub(crate) struct Replay {
    pub connection: ConnectionIdentity,
    pub target: ExecutionTarget,
    pub plan: ExportPlan,
}

#[derive(Debug, Clone)]
pub(crate) enum Input {
    Snapshot(Vec<RowValues>),
    Query(Box<Replay>),
}

#[derive(Debug, Clone)]
pub struct Job {
    pub(crate) id: Uuid,
    pub(crate) columns: Vec<ColumnMeta>,
    pub(crate) options: Options,
    pub(crate) input: Input,
    pub(crate) destination: file::Destination,
    pub(crate) cancel: CancellationToken,
}

#[derive(Debug)]
pub(crate) struct Running {
    pub id: Uuid,
    pub cancel: CancellationToken,
    pub path: PathBuf,
    pub rows: usize,
    pub bytes: u64,
    pub start: std::time::Instant,
    pub replay: bool,
}
