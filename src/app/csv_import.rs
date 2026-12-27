use super::{App, relation_has_pending_edits};
use crate::{
    action::Command,
    commands::CommandContext,
    data_ops::csv_import::{
        CHANGED, CsvAction, Input, Mapping, Nulls, Options, Plan, Report, Request, ResultPage,
        Target, Task,
    },
    model::{
        execution_target::ExecutionTarget,
        relation::{RelationLoad, RelationView},
        tab::WorkspaceTab,
        text_input::TextInput,
        transaction::TransactionState,
        workspace::Overlay,
    },
    profile::Environment,
};
use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
use uuid::Uuid;

pub(crate) struct Form {
    context: CommandContext,
    pub target: Target,
    pub path: TextInput,
    pub options: Options,
    pub field: usize,
    pub mapping: Option<Mapping>,
    pub plan: Option<Plan>,
    pub report: Report,
    pub message: String,
    pub pending: Option<Uuid>,
    pub cancelling: bool,
    pub done: bool,
    pub append: bool,
    pub word: Option<String>,
    pub typed: String,
    pub scroll: usize,
    pub filtered: bool,
}

impl Form {
    fn back(&mut self) -> bool {
        self.message.clear();
        self.field = 0;
        self.scroll = 0;
        self.append = false;
        self.typed.clear();
        self.report = Report::default();
        if self.done {
            return true;
        }
        self.plan.take().is_none() && self.mapping.take().is_none()
    }
    fn edit_mapping(&mut self, key: KeyCode) {
        let mapping = self.mapping.as_mut().unwrap();
        let count = mapping.destinations.len();
        match key {
            KeyCode::Up | KeyCode::BackTab | KeyCode::Char('k') => {
                self.field = (self.field + count - 1) % count
            }
            KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => {
                self.field = (self.field + 1) % count
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') => {
                let num = mapping.columns().len() + 1;
                let mut i = mapping.destinations[self.field].map_or(0, |i| i + 1);
                loop {
                    i = (i + if key == KeyCode::Left { num - 1 } else { 1 }) % num;
                    if i == 0 || mapping.columns()[i - 1].supported() {
                        break;
                    }
                }
                mapping.destinations[self.field] = i.checked_sub(1);
                self.message.clear();
                self.report = Report::default();
            }
            _ => return,
        }
        self.scroll = self.field.saturating_sub(3);
    }
}

impl App {
    pub(super) fn csv_target(&self, context: &CommandContext) -> Result<Target, &'static str> {
        if context != &self.data_operation_command_context()
            || self.profile_operation_blocks_database_commands()
        {
            return Err("Selection changed. Select the table again");
        }
        let table = context
            .catalog_id
            .as_ref()
            .ok_or("Choose a table in Explorer or Relation Data")?;
        if table.kind != crate::db::catalog::CatalogKind::Table
            || (context.tab_id.is_none()
                && !matches!(self.explorer.selected_id(),
                Some(crate::model::explorer::ExplorerNodeId::Catalog(id)) if id == table))
        {
            return Err("Choose an ordinary table");
        }
        let profile = self
            .profiles
            .iter()
            .find(|p| p.id == table.profile_id())
            .ok_or(CHANGED)?;
        if !self.visible_data_profile_ids().contains(&profile.id) {
            return Err(CHANGED);
        }
        let database = table.native_path.first().ok_or(CHANGED)?;
        let session = self
            .catalog_edit_session(profile.id, Some(database))
            .ok_or("Connect to the selected database before importing")?;
        let target = Target {
            profile: profile.clone(),
            table: table.clone(),
            connection: session.identity,
        };
        target.check(self.data_operations.write_policy)?;
        if let Some(tab_id) = context.tab_id {
            let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab) else {
                return Err(CHANGED);
            };
            if tab.id != tab_id
                || tab.view != RelationView::Data
                || tab.stale_native_identity
                || tab.query.focus.is_some()
                || tab.edit.as_ref().is_some_and(|edit| {
                    !matches!(
                        edit.mode,
                        crate::model::relation_edit::RelationGridMode::Browse
                    )
                })
                || !matches!(&tab.data, RelationLoad::Ready(s) if s.attribution.connection == target.connection)
            {
                return Err("Refresh Relation Data and finish editing before importing");
            }
        }
        for tab in self
            .tabs
            .iter()
            .chain(self.workspaces.values().flat_map(|w| w.tabs.iter()))
        {
            let (same, active) = match tab {
                WorkspaceTab::Relation(t) => (
                    t.descriptor.key.profile_id == profile.id
                        && t.descriptor.key.object_id.native_path.first() == Some(database),
                    t.transaction_state != TransactionState::Idle,
                ),
                WorkspaceTab::Sql(t) => (
                    t.execution_target.as_ref().is_some_and(|target| {
                        target.profile_id == profile.id && target.database == *database
                    }),
                    t.transaction_state != TransactionState::Idle
                        || t.query_running()
                        || t.result_write.is_some(),
                ),
                _ => continue,
            };
            if same
                && (active
                    || tab.grid_edit().is_some_and(|e| {
                        e.has_dirty_rows() || e.has_unfinished_cell_edit() || e.has_pending_work()
                    }))
            {
                return Err(
                    "Finish transactions, running queries and pending edits on this database first",
                );
            }
        }
        if self.data_operations.records.iter().any(|r| {
            self.data_operations.runs.contains_key(&r.id)
                && r.plan
                    .spec
                    .destination
                    .as_ref()
                    .is_some_and(|d| d.profile_id == profile.id)
        }) {
            return Err("Another data task is using this connection");
        }
        Ok(target)
    }

    pub(super) fn open_csv_import(&mut self, context: CommandContext) -> Vec<Command> {
        let Ok(target) = self.csv_target(&context) else {
            return vec![];
        };
        if self.csv_import.is_some() || self.overlay.is_some() {
            return vec![];
        }
        let filtered = self.tabs.iter().any(|t| {
            matches!(
                t, WorkspaceTab::Relation(t) if t.descriptor.key.object_id == target.table
                    && (t.query.submitted.where_clause.is_some() || t.related.is_some())
            )
        });
        self.csv_import = Some(Box::new(Form {
            context,
            target,
            filtered,
            path: TextInput::default(),
            options: Options {
                header: true,
                nulls: Nulls::Plain,
            },
            field: 0,
            mapping: None,
            plan: None,
            report: Report::default(),
            message: String::new(),
            pending: None,
            cancelling: false,
            done: false,
            append: false,
            word: None,
            typed: String::new(),
            scroll: 0,
        }));
        self.overlay = Some(Overlay::CsvImport);
        vec![]
    }

    fn invalidate_csv_table(&mut self, target: &Target) {
        for tab in self
            .tabs
            .iter_mut()
            .chain(self.workspaces.values_mut().flat_map(|w| w.tabs.iter_mut()))
        {
            if let WorkspaceTab::Relation(t) = tab
                && t.descriptor.key.object_id == target.table
                && !relation_has_pending_edits(t)
                && t.transaction_state == TransactionState::Idle
            {
                t.generation = t.generation.saturating_add(1);
                t.loaded_request = None;
                t.short_page_offsets = Default::default();
                t.pagination.total = crate::model::pagination::TotalRows::LowerBound(0);
                t.pagination.has_next = false;
                t.pagination.visible_rows = 0;
                t.data_revision = t.data_revision.saturating_add(1);
                t.data = RelationLoad::Empty;
                t.edit = None;
            }
        }
    }

    pub(super) fn update_csv_import(&mut self, action: CsvAction) -> Vec<Command> {
        let Some(mut form) = self.csv_import.take() else {
            return vec![];
        };
        let mut commands = vec![];
        let mut task = None;
        match action {
            CsvAction::Progress(id, read, processed) if form.pending == Some(id) => {
                form.report.read = read;
                form.report.processed = processed;
            }
            CsvAction::Done(id, result) if form.pending == Some(id) => {
                form.pending = None;
                form.scroll = 0;
                form.field = 0;
                form.message.clear();
                form.cancelling = false;
                let current = self.csv_target(&form.context).as_ref() == Ok(&form.target);
                match result.0 {
                    Ok(ResultPage::Finished {
                        report,
                        committed,
                        message,
                    }) => {
                        form.done = true;
                        form.report = report;
                        form.message = message;
                        if let Some(count) = committed {
                            form.message.push_str(&format!(" · {count} committed"));
                        }
                        if committed != Some(0) {
                            self.invalidate_csv_table(&form.target);
                        }
                    }
                    Err(message) => {
                        form.done = form.plan.is_some();
                        form.message = format!("No writes started · {message}");
                    }
                    _ if !current => {
                        form.done = true;
                        form.message = CHANGED.into();
                    }
                    Ok(ResultPage::Mapping(mapping)) => form.mapping = Some(mapping),
                    Ok(ResultPage::Invalid(report)) => {
                        form.message = format!(
                            "No writes started · {} records checked · {} errors",
                            report.read, report.errors
                        );
                        form.report = report;
                    }
                    Ok(ResultPage::Confirm(plan)) => {
                        form.report.read = plan.rows;
                        form.append = false;
                        form.word = (form.target.profile.environment == Environment::Production)
                            .then(|| {
                                let mut execution =
                                    ExecutionTarget::from_profile(&form.target.profile);
                                execution
                                    .database
                                    .clone_from(&form.target.table.native_path[0]);
                                self.confirmation_word(&execution, false)
                            });
                        form.plan = Some(plan);
                    }
                }
            }
            CsvAction::Paste(text)
                if form.pending.is_none()
                    && form.mapping.is_none()
                    && form.field == 0
                    && !form.done =>
            {
                if text.len() + form.path.value().len() <= 4096
                    && !text.chars().any(char::is_control)
                {
                    form.path.paste(text);
                }
            }
            CsvAction::Key(event)
                if event.kind == KeyEventKind::Press
                    && self.overlay == Some(Overlay::CsvImport) =>
            {
                let key = event.code;
                let cancel = key == KeyCode::Esc
                    || (event.modifiers == KeyModifiers::CONTROL && key == KeyCode::Char('c'));
                if let Some(request_id) = form.pending {
                    if cancel && !form.cancelling {
                        form.cancelling = true;
                        commands.push(Command::CancelDataOperation { request_id });
                    }
                } else if cancel {
                    if form.back() {
                        self.overlay = None;
                        return vec![];
                    }
                } else if key == KeyCode::PageDown {
                    form.scroll = form.scroll.saturating_add(4);
                } else if key == KeyCode::PageUp {
                    form.scroll = form.scroll.saturating_sub(4);
                } else if key == KeyCode::Enter && event.modifiers.is_empty() {
                    if form.done {
                        self.overlay = None;
                        return vec![];
                    }
                    if let Some(plan) = &form.plan {
                        if !form.append {
                            self.overlay = None;
                            return vec![];
                        }
                        if form.word.as_ref().is_some_and(|word| word != &form.typed) {
                            form.message = "Type the exact target shown. Paste is disabled".into();
                        } else {
                            task = Some(Task::Append(plan.clone()));
                        }
                    } else if let Some(mapping) = &form.mapping {
                        task = Some(Task::Validate(mapping.clone()));
                    } else {
                        task = Some(Task::Preview(Input {
                            path: form.path.value().into(),
                            options: form.options,
                        }));
                    }
                } else if !form.done {
                    if form.plan.is_some() {
                        match key {
                            KeyCode::Tab | KeyCode::BackTab => {
                                form.append = !form.append;
                                form.typed.clear();
                                form.message.clear();
                            }
                            KeyCode::Backspace => {
                                form.typed.pop();
                            }
                            KeyCode::Char(ch)
                                if form.append
                                    && form.word.is_some()
                                    && !ch.is_control()
                                    && form.typed.len() < 80
                                    && (event.modifiers & !KeyModifiers::SHIFT).is_empty() =>
                            {
                                form.typed.push(ch)
                            }
                            KeyCode::Down => form.scroll = form.scroll.saturating_add(1),
                            KeyCode::Up => form.scroll = form.scroll.saturating_sub(1),
                            _ => {}
                        }
                    } else if form.mapping.is_some() {
                        form.edit_mapping(key);
                    } else {
                        match key {
                            KeyCode::Tab | KeyCode::Down => form.field = (form.field + 1) % 3,
                            KeyCode::BackTab | KeyCode::Up => form.field = (form.field + 2) % 3,
                            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                                if form.field != 0 =>
                            {
                                if form.field == 1 {
                                    form.options.header = !form.options.header;
                                } else {
                                    form.options.nulls = match form.options.nulls {
                                        Nulls::Plain => Nulls::BackslashN,
                                        Nulls::BackslashN => Nulls::Empty,
                                        Nulls::Empty => Nulls::Plain,
                                    };
                                }
                            }
                            _ if form.field == 0 => {
                                if let Some(edit) =
                                    crate::input::keymap::map_single_line_text_input_edit(event)
                                    && (form.path.value().len() < 4096
                                        || !matches!(key, KeyCode::Char(_)))
                                {
                                    form.path.apply(edit);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
        if let Some(task) = task {
            if self.csv_target(&form.context).as_ref() != Ok(&form.target) {
                form.message = CHANGED.into();
                form.done = true;
            } else {
                let id = Uuid::new_v4();
                form.pending = Some(id);
                form.message.clear();
                form.report = Report::default();
                commands.push(Command::CsvImport(Box::new(Request {
                    id,
                    target: form.target.clone(),
                    policy: self.data_operations.write_policy,
                    task,
                })));
            }
        }
        self.csv_import = Some(form);
        commands
    }
}
