use super::*;
use crate::{
    db::query::ResultSet,
    export::{
        ExportAction as Event, Field, Form, Identity, Input, Job, Running, Scope,
        encode::{Encoder, Options},
    },
    model::{
        relation::{RelationLoad, relation_snapshot},
        relation_edit::{EditableRowState, RelationEditSession, RowValues},
    },
};
use std::ops::Range;

const STALE: &str = "Result or selection changed. Close this dialog and review again.";
const NO_ROWS: &str = "Select a completed SQL or table result with columns";

struct Grid<'a> {
    id: Identity,
    data: &'a ResultSet,
    edit: Option<&'a RelationEditSession>,
    preview: Option<&'a std::sync::Arc<crate::db::RelationPreview>>,
    details: String,
    truncated: bool,
}

impl Grid<'_> {
    fn len(&self) -> usize {
        self.edit.map_or(self.data.rows.len(), |s| s.rows.len())
    }
    fn range(&self, scope: Scope) -> Result<Range<usize>, String> {
        let range = match scope {
            Scope::Selection => {
                let (start, end) = self.id.selection.ok_or(STALE)?;
                start..end.saturating_add(1)
            }
            Scope::Row => self.id.row..self.id.row.saturating_add(1),
            Scope::Page => 0..self.len(),
        };
        if range.end > self.len() {
            return Err(STALE.into());
        }
        Ok(range)
    }

    fn counts(&self, scope: Scope) -> Result<(usize, usize), String> {
        let range = self.range(scope)?;
        let mut loaded = range.len();
        let mut local = loaded;
        if let Some(edit) = self.edit {
            for row in &edit.rows[range] {
                match row.state {
                    EditableRowState::InsertDraft | EditableRowState::Inserted => loaded -= 1,
                    EditableRowState::Deleted => local -= 1,
                    _ => {}
                }
            }
        }
        Ok((loaded, local))
    }

    fn rows(&self, form: &Form, limit: usize) -> Result<Vec<RowValues>, String> {
        let local = form.local.unwrap_or(false);
        let mut result = Vec::new();
        for i in self.range(form.scope)? {
            let row = if let Some(edit) = self.edit {
                let row = &edit.rows[i];
                match (&row.state, local) {
                    (EditableRowState::InsertDraft | EditableRowState::Inserted, false)
                    | (EditableRowState::Deleted, true) => {
                        if form.scope != Scope::Page {
                            return Err(format!(
                                "Row {} is absent in this version. Choose another version.",
                                i + 1
                            ));
                        }
                        continue;
                    }
                    (EditableRowState::InsertDraft, true) => {
                        if let Some(col) =
                            (0..self.data.columns.len()).find(|c| !row.supplied_columns.contains(c))
                        {
                            return Err(format!(
                                "Row {}, column {} needs a database default or generated value",
                                i + 1,
                                col + 1
                            ));
                        }
                    }
                    (EditableRowState::Conflict { .. }, true) => {
                        return Err(format!("Resolve conflict on row {} first", i + 1));
                    }
                    _ => {}
                }
                if local { &row.current } else { &row.original }
            } else {
                if result.len() < limit {
                    result.push(if let Some(snapshot) = self.preview {
                        RowValues::from_preview(snapshot, i)
                    } else {
                        self.data.rows[i].clone().into()
                    });
                }
                if result.len() >= limit {
                    break;
                }
                continue;
            };
            if result.len() < limit {
                result.push(row.clone())
            }
        }
        Ok(result)
    }

    fn refresh(&self, form: &mut Form) -> Result<(), String> {
        if form.identity != self.id {
            return Err(STALE.into());
        }
        let (loaded, local) = self.counts(form.scope)?;
        let size = if form.local == Some(true) {
            local
        } else {
            loaded
        };
        form.counts = format!("Loaded {loaded} / Local {local}");
        let range = match form.scope {
            Scope::Row => "Current row",
            Scope::Selection => "Selected",
            Scope::Page => "Loaded page",
        };
        form.summary = if self.truncated {
            format!("TRUNCATED · {range} {size} · no query")
        } else {
            format!("{range} · {size} rows · no query")
        };
        form.preview.clear();
        form.detail = self.details.clone();
        let encoder = Encoder::new(&self.data.columns, form.options);
        if encoder.pairs {
            form.detail
                .push_str("\nJSONL: ordered column/value pairs (duplicate or empty names)")
        }
        if form.dirty && form.local.is_none() {
            return Err("Choose Loaded or Local before exporting".into());
        }
        let sample = self.rows(form, 2)?;
        let mut lines: Vec<_> = encoder.header().into_iter().collect();
        for (i, row) in sample.iter().enumerate() {
            lines.push(encoder.record(row.iter(), i + 1)?);
        }
        form.preview = lines.join("\n").chars().take(500).collect();
        if !form.file && size == 0 {
            return Err("No rows to copy. Choose File.".into());
        }
        Ok(())
    }
}

impl App {
    pub(crate) fn selected_export_rows(&self) -> Option<(usize, usize)> {
        let tab = self.tabs.get(self.active_tab)?;
        let grid = match tab {
            WorkspaceTab::Sql(t) if t.result_view == ResultView::Data => self.active_sql_grid()?,
            WorkspaceTab::Relation(t)
                if t.view == RelationView::Data && t.mongodb_documents.is_none() =>
            {
                &t.grid
            }
            _ => return None,
        };
        grid.selected_rows(tab.grid_edit())
    }

    pub(super) fn begin_row_selection(&mut self) {
        if let Some(WorkspaceTab::Relation(t)) = self.tabs.get(self.active_tab)
            && let Some(edit) = &t.edit
        {
            if t.grid.selected_row < edit.rows.len() {
                self.relation_visual_line();
            }
            return;
        }
        if !self.export_grid().is_ok_and(|g| g.id.row < g.len()) {
            return;
        }
        match self.tabs.get_mut(self.active_tab) {
            Some(WorkspaceTab::Sql(t)) => t.grid.selection_anchor = Some(t.grid.selected_row),
            Some(WorkspaceTab::Relation(t)) if t.edit.is_none() => {
                t.grid.selection_anchor = Some(t.grid.selected_row)
            }
            _ => {}
        }
    }

    pub(super) fn end_row_selection(&mut self) {
        match self.tabs.get_mut(self.active_tab) {
            Some(WorkspaceTab::Sql(t)) => t.grid.selection_anchor = None,
            Some(WorkspaceTab::Relation(t)) => t.grid.selection_anchor = None,
            _ => {}
        }
    }

    fn export_grid(&self) -> Result<Grid<'_>, String> {
        let tab = self.tabs.get(self.active_tab).ok_or(NO_ROWS)?;
        let edit = tab.grid_edit();
        if edit.is_some_and(|s| s.has_unfinished_cell_edit() || s.has_pending_work()) {
            return Err("Finish the current edit or write first".into());
        }
        let mut preview = None;
        let mut derived = None;
        let mut bound = None;
        let mut options = DataQueryOptions::default();
        let (
            grid,
            outcome,
            index,
            revision,
            generation,
            transaction,
            target,
            connection,
            object,
            stale,
        ) = match tab {
            WorkspaceTab::Sql(t) if t.result_view == ResultView::Data => {
                if t.query_running() || t.result_write.is_some() {
                    return Err("Wait for the running query or write to finish".into());
                }
                let outcome = t.displayed_result_page().ok_or(NO_ROWS)?.0;
                let draft = if let Some(d) = t.derived.as_ref().filter(|d| d.outcome.is_some()) {
                    options = d.query.clone();
                    derived = Some(d.generation);
                    Some(&d.source.draft)
                } else {
                    t.completed_source.as_deref()
                };
                bound = t.execution_target.clone();
                let original = draft.map(|d| d.target.clone());
                let conn = draft.map(|d| d.connection);
                let label = draft
                    .map(|d| d.sql.clone())
                    .unwrap_or_else(|| t.name.clone());
                (
                    &t.grid,
                    outcome,
                    t.result_index,
                    t.result_revision,
                    t.generation,
                    t.transaction_generation,
                    original,
                    conn,
                    label,
                    t.query_status != QueryStatus::Idle
                        || t.query.error.is_some()
                        || t.derived.as_ref().is_some_and(|d| d.error.is_some()),
                )
            }
            WorkspaceTab::Relation(t)
                if t.view == RelationView::Data && t.mongodb_documents.is_none() =>
            {
                if matches!(t.data, RelationLoad::Loading { .. }) {
                    return Err("Wait for the table page to finish loading".into());
                }
                let snap = relation_snapshot(&t.data).ok_or(NO_ROWS)?;
                preview = Some(&snap.value);
                let profile = self
                    .profiles
                    .iter()
                    .find(|p| p.id == snap.attribution.profile_id);
                let target = profile.and_then(|p| relation_execution_target(t, p));
                let request = t.loaded_request.as_deref();
                if let Some(r) = request {
                    options = r.options.clone()
                }
                let object = request
                    .map(|r| r.relation.object_id.native_path.join("."))
                    .unwrap_or_else(|| t.title().to_owned());
                (
                    &t.grid,
                    &snap.value.result,
                    snap.value.result.result_sets.len().saturating_sub(1),
                    t.data_revision,
                    t.generation,
                    t.transaction_generation,
                    target,
                    Some(snap.attribution.connection),
                    object,
                    !matches!(t.data, RelationLoad::Ready(_)) || t.query.error.is_some(),
                )
            }
            _ => return Err(NO_ROWS.into()),
        };
        let data = outcome
            .result_sets
            .get(index)
            .filter(|s| !s.columns.is_empty())
            .ok_or(NO_ROWS)?;
        let profile = connection.and_then(|c| self.profiles.iter().find(|p| p.id == c.profile_id));
        if profile.is_some_and(|p| {
            p.kind.is_search_rest()
                || matches!(
                    p.kind,
                    DatabaseKind::MongoDb | DatabaseKind::Redis | DatabaseKind::Valkey
                )
        }) {
            return Err(NO_ROWS.into());
        }
        let prefix = if stale { "LAST SUCCESS · " } else { "" };
        let label = if let Some(p) = profile {
            format!("{:?} · {}", p.environment, p.name)
        } else {
            "Offline".into()
        };
        let label = format!(
            "{prefix}{}/{} · {label} · {}",
            index + 1,
            outcome.result_sets.len(),
            target.as_ref().map_or("snapshot", |t| t.database.as_str())
        );
        let mut details = object;
        if let Some(v) = options.where_clause {
            details.push_str(&format!("\nWHERE {v}"))
        }
        if let Some(v) = options.order_by_clause {
            details.push_str(&format!("\nORDER BY {v}"))
        }
        let id = Identity {
            tab: tab.id(),
            revision,
            derived,
            index,
            generation,
            transaction,
            edit_revision: edit.map(|s| s.display_revision),
            row: grid.selected_row,
            selection: grid.selected_rows(edit),
            columns: data.columns.clone(),
            target,
            connection,
            bound,
            label,
            stale,
            profile: profile.map(|p| (p.catalog_scope.clone(), p.environment, p.read_only)),
        };
        Ok(Grid {
            id,
            data,
            edit,
            preview,
            details,
            truncated: outcome.stats.truncated,
        })
    }
}

impl App {
    fn export_form(&self, file: bool) -> Result<Form, String> {
        let grid = self.export_grid()?;
        let scope = if grid.id.selection.is_some() {
            Scope::Selection
        } else if file || grid.len() == 0 {
            Scope::Page
        } else {
            Scope::Row
        };
        let dirty = grid.edit.is_some_and(RelationEditSession::has_dirty_rows);
        let mut form = Form {
            identity: grid.id.clone(),
            scope,
            file,
            options: Options::new(file),
            dirty,
            local: None,
            path: if file { "results.csv" } else { "results.tsv" }.into(),
            focus: Field::Cancel,
            error: None,
            scroll: 0,
            preview: String::new(),
            detail: String::new(),
            summary: String::new(),
            counts: String::new(),
            issue: None,
            has_rows: grid.len() > 0,
        };
        form.issue = grid.refresh(&mut form).err();
        Ok(form)
    }

    pub(super) fn copy_selected_rows(&mut self, headers: bool) -> Vec<Command> {
        let mut form = match self.export_form(false) {
            Ok(f) => f,
            Err(e) => {
                self.notify_warning("Copy rows", e);
                return Vec::new();
            }
        };
        form.options.headers = headers;
        if form.dirty {
            self.overlay = Some(Overlay::ResultExport(Box::new(form)));
            return Vec::new();
        }
        // If the clipboard is full, keep the selection and exact preview
        // so the user can switch to a file without changing the payload.
        form.issue = self.export_grid().and_then(|g| g.refresh(&mut form)).err();
        self.submit_export(form)
    }

    fn submit_export(&mut self, mut form: Form) -> Vec<Command> {
        let result = self.prepare_export(&form);
        match result {
            Ok(Command::Export(job)) => {
                self.export_job = Some(Running {
                    id: job.id,
                    cancel: job.cancel.clone(),
                    path: job.destination.path.clone(),
                    rows: 0,
                    bytes: 0,
                    start: std::time::Instant::now(),
                });
                self.overlay = Some(Overlay::ExportProgress);
                vec![Command::Export(job)]
            }
            Ok(command) => vec![command],
            Err(e) => {
                form.error = Some(e);
                form.focus = Field::Cancel;
                form.scroll = 0;
                self.overlay = Some(Overlay::ResultExport(Box::new(form)));
                Vec::new()
            }
        }
    }

    fn prepare_export(&self, form: &Form) -> Result<Command, String> {
        let grid = self.export_grid()?;
        if grid.id != form.identity {
            return Err(STALE.into());
        }
        if form.dirty && form.local.is_none() {
            return Err("Choose a version before exporting".into());
        }
        if !form.file {
            let rows = grid.rows(form, usize::MAX)?;
            let encoder = Encoder::new(&grid.data.columns, form.options);
            let limit = match self.export_clipboard.backend {
                crate::config::ClipboardBackend::System => 16 * 1024 * 1024,
                crate::config::ClipboardBackend::Off => {
                    return Err("Clipboard disabled. Choose File.".into());
                }
                crate::config::ClipboardBackend::Osc52 => (self.export_clipboard.max_bytes / 4) * 3,
            };
            let text = crate::export::file::clipboard(&encoder, &rows, limit)?;
            return Ok(Command::WriteClipboard(ClipboardPayload {
                description: format!("{} rows as {}", rows.len(), form.options.format.label()),
                text,
                sensitive: true,
            }));
        }
        if self.export_job.is_some() {
            return Err("Another file export is running".into());
        }
        let path = form.path.value();
        let destination = crate::export::file::destination(std::path::Path::new(path))?;
        let input = Input::Snapshot(grid.rows(form, usize::MAX)?);
        Ok(Command::Export(Box::new(Job {
            id: Uuid::new_v4(),
            columns: grid.data.columns.clone(),
            options: form.options,
            input,
            destination,
            cancel: Default::default(),
        })))
    }

    pub(super) fn update_export(&mut self, event: Event) -> Vec<Command> {
        match event {
            Event::Open { file } => {
                if self.overlay.is_some() {
                    return Vec::new();
                }
                match self.export_form(file) {
                    Ok(form) => self.overlay = Some(Overlay::ResultExport(Box::new(form))),
                    Err(e) => self.notify_warning("Export", e),
                }
            }
            Event::ShowProgress => {
                if self.export_job.is_some() {
                    self.overlay = Some(Overlay::ExportProgress)
                } else {
                    self.notify_info("Export", "No export running")
                }
            }
            Event::CancelJob => {
                if matches!(self.overlay, Some(Overlay::ExportProgress))
                    && let Some(job) = self.export_job.as_ref()
                {
                    job.cancel.cancel();
                }
            }
            Event::Progress { id, rows, bytes } => {
                if let Some(job) = self.export_job.as_mut().filter(|j| j.id == id) {
                    job.rows = rows;
                    job.bytes = bytes;
                }
            }
            Event::Finished { id, result } => {
                if self.export_job.as_ref().is_none_or(|j| j.id != id) {
                    return Vec::new();
                }
                self.export_job = None;
                if matches!(self.overlay, Some(Overlay::ExportProgress)) {
                    self.overlay = None
                }
                match result {
                    Ok(msg) => {
                        self.notify_success("Export", crate::security::sanitize_terminal_text(&msg))
                    }
                    Err(e) => {
                        self.notify_warning("Export", crate::security::sanitize_terminal_text(&e))
                    }
                }
            }
            Event::Back if matches!(self.overlay, Some(Overlay::ExportProgress)) => {
                self.overlay = None
            }
            _ => {
                if !matches!(self.overlay, Some(Overlay::ResultExport(_))) {
                    return Vec::new();
                }
                let Some(Overlay::ResultExport(mut form)) = self.overlay.take() else {
                    unreachable!()
                };
                form.error = None;
                match event {
                    Event::Back | Event::Enter
                        if event == Event::Back || form.focus == Field::Cancel =>
                    {
                        return Vec::new();
                    }
                    Event::Next(delta) => form.next(delta),
                    Event::Scroll(delta) => {
                        form.scroll = form.scroll.saturating_add_signed(delta as isize)
                    }
                    Event::Enter if form.focus == Field::Submit => {
                        return self.submit_export(*form);
                    }
                    Event::Change(delta) => form.change(delta),
                    Event::Enter if form.focus == Field::Path => form.focus = Field::Submit,
                    Event::Enter => form.change(1),
                    Event::Edit(edit) if form.focus == Field::Path => {
                        form.path.apply(edit);
                    }
                    Event::Paste(ref text) if form.focus == Field::Path => {
                        if text.chars().any(char::is_control) {
                            form.error = Some("Invalid control character in file name".into())
                        } else {
                            form.path.paste(text)
                        }
                    }
                    _ => {}
                }
                if matches!(event, Event::Change(_) | Event::Enter) {
                    form.issue = self.export_grid().and_then(|g| g.refresh(&mut form)).err();
                }
                self.overlay = Some(Overlay::ResultExport(form));
            }
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests;
