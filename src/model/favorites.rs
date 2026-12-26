use uuid::Uuid;

use super::{
    sql_history_view::SqlHistoryState,
    text_input::{TextInput, TextInputEdit},
};
use crate::persistence::favorites::{Location, Plan, Response};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FavoriteAction {
    OpenSave,
    Back,
    Enter,
    ToggleLocation,
    ToggleBuffer,
    Edit(TextInputEdit),
    Paste(String),
    Refresh,
    Complete(Uuid, Box<Result<Response, String>>),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SaveFavorite {
    pub(crate) name: TextInput,
    pub(crate) project: bool,
    pub(crate) source: &'static str,
    pub(crate) statement: Option<String>,
    pub(crate) buffer: Option<String>,
    pub(crate) full_buffer: bool,
    pub(crate) history: Option<SqlHistoryState>,
    pub(crate) review: Option<Plan>,
    pub(crate) pending: Option<Uuid>,
    pub(crate) error: Option<String>,
}

impl SaveFavorite {
    pub(crate) fn location(&self) -> Location {
        if self.project {
            Location::Project
        } else {
            Location::Personal
        }
    }

    pub(crate) fn sql(&self) -> Option<&str> {
        if self.full_buffer {
            self.buffer.as_deref()
        } else {
            self.statement.as_deref()
        }
        .filter(|s| !s.trim().is_empty())
    }
}
