use super::*;
use crate::db::catalog::{CatalogEntry, ColumnMetadata};
use crate::model::cell_editor::{CellEditorBuffer, CellEditorPresence};
use crate::model::relation_edit::{PendingMetadataSave, YankLayout};

const NOT_NULL_ERROR: &str = "This column is NOT NULL";

enum MetadataPurpose {
    Save,
    Paste,
}

impl App {
    fn active_relation_is_tidb(&self) -> bool {
        matches!(self.tabs.get(self.active_tab), Some(WorkspaceTab::Relation(tab))
            if self.profiles.iter().any(|profile| profile.id == tab.descriptor.key.profile_id && profile.kind == DatabaseKind::TiDb))
    }

    pub(super) fn relation_session_mut(&mut self) -> Option<&mut RelationEditSession> {
        if self.active_relation_is_tidb() {
            return None;
        }
        self.tabs
            .get_mut(self.active_tab)
            .and_then(|tab| match tab {
                WorkspaceTab::Sql(tab)
                    if tab.result_view == ResultView::Data && tab.result_write.is_none() =>
                {
                    tab.result_edit.as_mut().map(|session| &mut session.edit)
                }
                WorkspaceTab::Relation(tab) if tab.view == RelationView::Data => tab
                    .edit
                    .as_mut()
                    .filter(|edit| edit.pending_mongodb_delete.is_none()),
                _ => None,
            })
    }

    fn active_mongo_relation_delete_pending(&self) -> bool {
        self.tabs.get(self.active_tab).is_some_and(|tab| {
            matches!(tab, WorkspaceTab::Relation(tab)
                if tab.edit.as_ref().is_some_and(|edit| edit.pending_mongodb_delete.is_some()))
        })
    }

    fn relation_capabilities(&self) -> Option<crate::db::mutation::RelationMutationCapabilities> {
        let WorkspaceTab::Relation(tab) = self.tabs.get(self.active_tab)? else {
            return None;
        };
        let RelationLoad::Ready(ddl) = &tab.ddl else {
            return None;
        };
        Some(crate::db::mutation::relation_mutation_capabilities(
            self.relation_profile(tab)?.kind,
            &crate::db::mutation::metadata_fingerprint(&ddl.value),
        ))
    }

    fn relation_profile(&self, tab: &RelationTab) -> Option<&ConnectionProfile> {
        self.profiles
            .iter()
            .find(|profile| profile.id == tab.descriptor.key.profile_id)
    }

    pub(crate) fn relation_column_entry<'a>(
        &'a self,
        tab: &'a RelationTab,
        name: &str,
    ) -> Option<&'a CatalogEntry> {
        let key = &tab.descriptor.key;
        if let RelationLoad::Ready(ddl) = &tab.ddl
            && ddl.value.relation.id == key.object_id
            && crate::model::relation::relation_snapshot(&tab.data)
                .is_some_and(|data| data.attribution.connection == ddl.attribution.connection)
        {
            return ddl.value.children.entries.iter().find(|entry| {
                entry.kind == CatalogKind::Column && entry.qualified_name.object == name
            });
        }
        self.explorer
            .completion_indexes
            .get(&key.profile_id)?
            .relation_columns(&key.object_id)
            .find(|entry| entry.qualified_name.object == name)
    }

    fn relation_operation_available<T>(
        capability: &crate::db::mutation::MutationCapability<T>,
    ) -> bool {
        matches!(
            capability,
            crate::db::mutation::MutationCapability::Available(_)
        )
    }

    pub(crate) fn relation_cell_clear_available(&self) -> bool {
        if let Some(tab) = self.active_console_opt() {
            return self.focus == Focus::Results && self.query_cell_available(tab).is_ok();
        }
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab) else {
            return false;
        };
        self.focus == Focus::Results
            && tab.view == RelationView::Data
            && tab.descriptor.kind == CatalogKind::Table
            && tab.query.focus.is_none()
            && tab.mongodb_documents.is_none()
            && !tab.stale_native_identity
            && !matches!(tab.data, RelationLoad::Loading { .. })
            && tab.transaction_state == TransactionState::Idle
            && tab.edit.as_ref().is_some_and(|edit| {
                matches!(edit.mode, RelationGridMode::Browse)
                    && !edit.has_pending_work()
                    && edit.rows.get(tab.grid.selected_row).is_some_and(|row| {
                        !matches!(row.state, EditableRowState::Deleted)
                            && tab.grid.selected_column < row.current.len()
                    })
            })
            && self.relation_profile(tab).is_none_or(|profile| {
                !profile.read_only && crate::db::capabilities::supports_grid_mutations(profile.kind)
            })
    }

    pub(super) fn relation_edit_cell(&mut self, clear_to_null: bool) -> Vec<Command> {
        if clear_to_null && (self.overlay.is_some() || !self.relation_cell_clear_available()) {
            return Vec::new();
        }
        if self.active_relation_is_tidb() {
            return Vec::new();
        }
        if let Some(tab) = self.active_console_opt() {
            if self.focus != Focus::Results || self.overlay.is_some() {
                return Vec::new();
            }
            if let Err(reason) = self.query_cell_available(tab) {
                self.notify_warning("Result set", reason);
                return Vec::new();
            }
            let row = tab.grid.selected_row;
            let column = tab.grid.selected_column;
            if clear_to_null {
                self.apply_relation_cell(row, column, Ok(Some(CellValue::Null)));
                return Vec::new();
            }
            let session = tab.result_edit.as_ref().expect("editable result");
            let value = &session.edit.rows[row].current[column];
            let description = self
                .active_sql_result()
                .and_then(|result| result.columns.get(column))
                .and_then(|column| {
                    crate::model::cell_editor::classify_column_type(
                        DatabaseKind::Postgres,
                        &column.type_name,
                    )
                });
            let input = CellEditorBuffer::from_value(value, description);
            self.open_grid_cell(row, column, input);
            return Vec::new();
        }
        if self.active_relation_is_mongodb() {
            return self.relation_edit_document();
        }
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab) else {
            return Vec::new();
        };
        let row = tab.grid.selected_row;
        let column = tab.grid.selected_column;
        let Some(record) = tab.edit.as_ref().and_then(|edit| edit.rows.get(row)) else {
            return Vec::new();
        };
        let Some(value) = record.current.get(column) else {
            return Vec::new();
        };
        let meta = self
            .relation_result()
            .and_then(|result| result.columns.get(column));
        let is_insert = matches!(record.state, EditableRowState::InsertDraft);
        if !is_insert
            && self
                .relation_capabilities()
                .as_ref()
                .is_some_and(|capabilities| {
                    !Self::relation_operation_available(&capabilities.update)
                })
        {
            self.notify_warning(
                "Relation edit",
                "Existing rows require a primary key for grid updates",
            );
            return Vec::new();
        }
        if meta.is_some_and(|column| column.type_name.eq_ignore_ascii_case("GEOMETRY"))
            || matches!(value, CellValue::MySqlGeometry { .. })
        {
            self.notify_warning(
                "Relation edit",
                "MariaDB geometry values are preview-only and cannot be edited yet",
            );
            return Vec::new();
        }
        if matches!(value, CellValue::Unsupported { .. }) {
            self.notify_warning("Relation edit", "This cell type is not editable");
            return Vec::new();
        }
        if clear_to_null {
            self.apply_relation_cell(row, column, Ok(Some(CellValue::Null)));
            return Vec::new();
        }
        let description = self
            .relation_profile(tab)
            .zip(meta)
            .and_then(|(profile, column)| {
                crate::model::cell_editor::classify_column_type(profile.kind, &column.type_name)
            });
        let input = if is_insert && !record.supplied_columns.contains(&column) {
            description.map_or_else(CellEditorBuffer::unprovided, |description| {
                CellEditorBuffer::typed_unprovided(description.kind)
            })
        } else {
            CellEditorBuffer::from_value(value, description)
        };
        self.open_grid_cell(row, column, input);
        Vec::new()
    }

    fn open_grid_cell(&mut self, row: usize, column: usize, input: CellEditorBuffer) {
        if let Some(edit) = self.relation_session_mut() {
            edit.mode = RelationGridMode::EditCell(Box::new(CellEditorState {
                row,
                column,
                input,
                error: None,
            }));
        }
    }

    /// Opens the document modal on the row under the cursor of a MongoDB
    /// collection.
    ///
    /// Nothing is written here: the modal only plans a replacement. Every
    /// refusal below leaves the page and the command stream untouched.
    fn relation_edit_document(&mut self) -> Vec<Command> {
        if self.active_mongo_relation_delete_pending() {
            return Vec::new();
        }
        let row = self.active_grid_row();
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab) else {
            return Vec::new();
        };
        if tab.view != RelationView::Data {
            return Vec::new();
        }
        // The tab's own profile decides whether this connection may write, not
        // whichever connection happens to be selected right now.
        let Some(profile) = self
            .profiles
            .iter()
            .find(|profile| profile.id == tab.descriptor.key.profile_id)
        else {
            self.notify_warning(
                "Relation edit",
                "The connection profile is no longer available",
            );
            return Vec::new();
        };
        let read_only = profile.read_only;
        let Some(document) = tab
            .mongodb_documents
            .as_ref()
            .and_then(|documents| documents.get(row))
        else {
            self.notify_warning(
                "Relation edit",
                "There is no document at the cursor to edit",
            );
            return Vec::new();
        };
        let Some(namespace) = crate::db::mongodb::types::MongoNamespace::from_native_path(
            &tab.descriptor.key.object_id.native_path,
        ) else {
            self.notify_warning("Relation edit", "This relation is not a MongoDB collection");
            return Vec::new();
        };
        let mut state = match DocumentEditorState::new(row, &namespace, document) {
            Ok(state) => state,
            Err(message) => {
                self.notify_warning("Relation edit", message);
                return Vec::new();
            }
        };
        if read_only {
            state.error = Some(MONGODB_READ_ONLY_MESSAGE.to_owned());
        }
        if let Some(edit) = self
            .tabs
            .get_mut(self.active_tab)
            .and_then(|tab| match tab {
                WorkspaceTab::Relation(tab) => tab.edit.as_mut(),
                _ => None,
            })
        {
            edit.mode = RelationGridMode::EditDocument(Box::new(state));
        }
        Vec::new()
    }

    /// Writes the error into the open document modal, if it is still open.
    fn mongo_document_error(&mut self, message: &str) {
        if let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab)
            && let Some(edit) = tab.edit.as_mut()
            && let RelationGridMode::EditDocument(state) = &mut edit.mode
        {
            state.saving = false;
            state.error = Some(message.to_owned());
        }
    }

    /// Validates the document modal and plans exactly one bounded replacement.
    ///
    /// Nothing is mutated here, so every refusal leaves the open modal and the
    /// command stream untouched. The write is addressed by the `_id` the
    /// document was loaded with: the editor text can change every other field,
    /// but a text that drops or changes `_id`, an invalid Canonical EJSON text
    /// and a row that is no longer on the page are all rejected.
    fn plan_mongo_document_replacement(&self) -> Result<MongoDocumentReplacement, String> {
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab) else {
            return Err("the document modal is no longer open".to_owned());
        };
        // The tab's own profile decides whether this connection may write.
        let profile = self
            .profiles
            .iter()
            .find(|profile| profile.id == tab.descriptor.key.profile_id)
            .ok_or_else(|| "the connection profile is no longer available".to_owned())?;
        if profile.kind != DatabaseKind::MongoDb {
            return Err("This relation is not a MongoDB collection".to_owned());
        }
        if profile.read_only {
            return Err(MONGODB_READ_ONLY_MESSAGE.to_owned());
        }
        let Some(RelationGridMode::EditDocument(state)) = tab.edit.as_ref().map(|edit| &edit.mode)
        else {
            return Err("the document modal is no longer open".to_owned());
        };
        if state.saving {
            return Err("the document is already being replaced".to_owned());
        }
        let document = tab
            .mongodb_documents
            .as_ref()
            .and_then(|documents| documents.get(state.row))
            .ok_or_else(|| {
                "There is no document at the cursor to replace; reload the page".to_owned()
            })?;
        if document.bson.get("_id") != Some(&state.id) {
            return Err("the document changed since the modal opened; reload the page".to_owned());
        }
        let replacement = state.replacement_document()?;
        if replacement.get("_id") != Some(&state.id) {
            return Err("the replacement document must keep the original _id".to_owned());
        }
        let connection = match &tab.data {
            RelationLoad::Ready(snapshot) => Some(snapshot.attribution.connection),
            _ => None,
        }
        .filter(|connection| self.connection_identity_is_live(*connection))
        .ok_or_else(|| "the document page is no longer live; reload the collection".to_owned())?;
        let namespace = crate::db::mongodb::types::MongoNamespace::from_native_path(
            &tab.descriptor.key.object_id.native_path,
        )
        .ok_or_else(|| "This relation is not a MongoDB collection".to_owned())?;
        Ok(MongoDocumentReplacement {
            tab_id: tab.id,
            tab_generation: tab.generation,
            connection,
            namespace,
            id: state.id.clone(),
            expected: state.expected.clone(),
            replacement,
        })
    }

    /// Saves the document modal as one replacement bounded to its `_id`.
    fn mongo_relation_document_save(&mut self) -> Vec<Command> {
        let replacement = match self.plan_mongo_document_replacement() {
            Ok(replacement) => replacement,
            Err(message) => {
                self.mongo_document_error(&message);
                return Vec::new();
            }
        };
        let unchanged_ejson = self
            .tabs
            .get(self.active_tab)
            .and_then(|tab| match tab {
                WorkspaceTab::Relation(tab) => tab.edit.as_ref(),
                _ => None,
            })
            .is_some_and(|edit| {
                matches!(
                    &edit.mode,
                    RelationGridMode::EditDocument(state)
                        if state.view == DocumentEditorView::Ejson
                )
            });
        if unchanged_ejson && replacement.expected == replacement.replacement {
            if let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab)
                && let Some(edit) = tab.edit.as_mut()
            {
                edit.mode = RelationGridMode::Browse;
            }
            self.notify_info("Relation", "No document changes to save");
            return Vec::new();
        }
        if let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab)
            && let Some(edit) = tab.edit.as_mut()
            && let RelationGridMode::EditDocument(state) = &mut edit.mode
        {
            state.error = None;
            state.saving = true;
        }
        vec![Command::ReplaceMongoRelationDocument {
            tab_id: replacement.tab_id,
            tab_generation: replacement.tab_generation,
            connection: replacement.connection,
            namespace: replacement.namespace,
            id: replacement.id,
            expected: replacement.expected,
            replacement: replacement.replacement,
        }]
    }

    /// Applies the answer to a planned document replacement.
    ///
    /// A result whose tab generation no longer matches, or whose `_id` is not
    /// the document the open modal edits, belongs to a page that was already
    /// replaced: it is dropped instead of closing or reloading anything.
    pub(super) fn mongo_relation_document_result(&mut self, action: Action) -> Vec<Command> {
        let (tab_id, tab_generation, id, failure) = match action {
            Action::MongoRelationDocumentReplaced {
                tab_id,
                tab_generation,
                id,
            } => (tab_id, tab_generation, id, None),
            Action::MongoRelationDocumentReplaceFailed {
                tab_id,
                tab_generation,
                id,
                message,
            } => (tab_id, tab_generation, id, Some(message)),
            _ => return Vec::new(),
        };
        let Some(index) = self.tabs.iter().position(|tab| tab.id() == tab_id) else {
            return Vec::new();
        };
        let current = match self.tabs.get(index) {
            Some(WorkspaceTab::Relation(tab)) => {
                tab.generation == tab_generation
                    && matches!(
                        tab.edit.as_ref().map(|edit| &edit.mode),
                        Some(RelationGridMode::EditDocument(state)) if state.id == id
                    )
            }
            _ => false,
        };
        if !current {
            return Vec::new();
        }
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(index) else {
            return Vec::new();
        };
        if let Some(message) = failure {
            if let Some(edit) = tab.edit.as_mut()
                && let RelationGridMode::EditDocument(state) = &mut edit.mode
            {
                state.saving = false;
                state.error = Some(message);
            }
            return Vec::new();
        }
        let collection = tab.descriptor.title.clone();
        if let Some(edit) = tab.edit.as_mut() {
            edit.mode = RelationGridMode::Browse;
        }
        let page = crate::model::pagination::PageRequest::at(
            tab.pagination.page_size,
            tab.pagination.offset,
        );
        self.notify_success("Relation", format!("Document replaced in {collection}"));
        if index != self.active_tab {
            return Vec::new();
        }
        self.load_active_relation_with_page(true, Some(page), false)
    }

    /// Plans the commit of every row a MongoDB relation marked for deletion.
    ///
    /// Nothing is mutated here, so every refusal leaves the grid, the marks and
    /// the command stream untouched. Each marked row contributes the `_id` its
    /// grid row was loaded with, so the write can only ever remove those
    /// documents. `Ok(None)` means the commit had nothing marked, which is not a
    /// refusal: it writes and says nothing.
    pub(super) fn plan_mongo_document_deletions(
        &self,
        tab: &RelationTab,
    ) -> Result<Option<MongoDocumentDeletions>, String> {
        // The tab's own profile decides whether this connection may write.
        let profile = self
            .profiles
            .iter()
            .find(|profile| profile.id == tab.descriptor.key.profile_id)
            .ok_or_else(|| "the connection profile is no longer available".to_owned())?;
        if profile.kind != DatabaseKind::MongoDb {
            return Err("This relation is not a MongoDB collection".to_owned());
        }
        let edit = tab
            .edit
            .as_ref()
            .ok_or_else(|| "the relation tab has no editable rows".to_owned())?;
        if edit.pending_mongodb_delete.is_some() {
            return Err("Wait for the document deletion to finish".to_owned());
        }
        let marked = edit
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| matches!(row.state, EditableRowState::Deleted))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        // Only a deletion is a grid write this tab can commit: a collection's
        // field edits belong to the document modal, and a grid insert has no
        // document behind its row. This is checked before the empty set so an
        // insert with nothing marked is refused visibly instead of silently.
        if edit.rows.iter().any(|row| {
            !matches!(
                row.state,
                EditableRowState::Clean | EditableRowState::Deleted
            )
        }) {
            return Err(MONGODB_GRID_WRITE_MESSAGE.to_owned());
        }
        if marked.is_empty() {
            return Ok(None);
        }
        if profile.read_only {
            return Err(MONGODB_READ_ONLY_MESSAGE.to_owned());
        }
        let documents = tab
            .mongodb_documents
            .as_ref()
            .filter(|documents| documents.len() == edit.rows.len())
            .ok_or_else(|| {
                "the document page no longer matches the grid; reload the collection".to_owned()
            })?;
        let documents = marked
            .into_iter()
            .map(|index| {
                documents
                    .get(index)
                    .filter(|document| document.bson.contains_key("_id"))
                    .map(|document| document.bson.clone())
                    .ok_or_else(|| {
                        "a marked document has no _id, so it cannot be deleted".to_owned()
                    })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let connection = match &tab.data {
            RelationLoad::Ready(snapshot) => Some(snapshot.attribution.connection),
            _ => None,
        }
        .filter(|connection| self.connection_identity_is_live(*connection))
        .ok_or_else(|| "the document page is no longer live; reload the collection".to_owned())?;
        let namespace = crate::db::mongodb::types::MongoNamespace::from_native_path(
            &tab.descriptor.key.object_id.native_path,
        )
        .ok_or_else(|| "This relation is not a MongoDB collection".to_owned())?;
        Ok(Some(MongoDocumentDeletions {
            tab_id: tab.id,
            tab_generation: tab.generation,
            connection,
            namespace,
            documents,
        }))
    }

    /// Commits the rows a MongoDB relation marked for deletion as one write
    /// bounded to their `_id`s.
    fn mongo_relation_documents_delete(&mut self) -> Vec<Command> {
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab) else {
            return Vec::new();
        };
        let deletions = match self.plan_mongo_document_deletions(tab) {
            Ok(deletions) => deletions,
            Err(message) => {
                self.notify_warning("Relation", message);
                return Vec::new();
            }
        };
        let Some(deletions) = deletions else {
            // Nothing is marked for deletion: the save writes nothing and says
            // nothing, instead of complaining about a page with no changes.
            return Vec::new();
        };
        let request_id = Uuid::new_v4();
        if let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab)
            && let Some(edit) = tab.edit.as_mut()
        {
            edit.pending_mongodb_delete = Some(request_id);
            edit.mongodb_delete_notice = None;
            edit.mode = RelationGridMode::Busy;
        }
        vec![Command::DeleteMongoRelationDocuments {
            tab_id: deletions.tab_id,
            tab_generation: deletions.tab_generation,
            request_id,
            connection: deletions.connection,
            namespace: deletions.namespace,
            documents: deletions.documents,
        }]
    }

    /// Applies the answer to a committed document deletion.
    ///
    /// A result whose tab or tab generation no longer matches the page the
    /// commit was planned on belongs to a relation that was already replaced,
    /// so it is dropped instead of notifying, clearing marks or reloading
    /// anything.
    pub(super) fn mongo_relation_document_delete_result(&mut self, action: Action) -> Vec<Command> {
        let (tab_id, tab_generation, request_id, ids, failure) = match action {
            Action::MongoRelationDocumentDeleted {
                tab_id,
                tab_generation,
                request_id,
                ids,
            } => (tab_id, tab_generation, request_id, ids, None),
            Action::MongoRelationDocumentDeleteFailed {
                tab_id,
                tab_generation,
                request_id,
                ids,
                message,
            } => (tab_id, tab_generation, request_id, ids, Some(message)),
            _ => return Vec::new(),
        };
        let Some(index) = self.tabs.iter().position(|tab| tab.id() == tab_id) else {
            return Vec::new();
        };
        let current = matches!(
            self.tabs.get(index),
            Some(WorkspaceTab::Relation(tab)) if tab.generation == tab_generation
                && tab.edit.as_ref().is_some_and(|edit| edit.pending_mongodb_delete == Some(request_id))
        );
        if !current {
            return Vec::new();
        }
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(index) else {
            return Vec::new();
        };
        if let Some(message) = failure {
            if let Some(edit) = tab.edit.as_mut() {
                edit.pending_mongodb_delete = None;
                edit.mongodb_delete_notice = Some(message.clone());
                edit.mode = RelationGridMode::Browse;
            }
            if self
                .resolving_deferred
                .as_ref()
                .is_some_and(|prompt| prompt.target == DeferredTransactionTarget::Relation(tab_id))
            {
                self.resolving_deferred = None;
            }
            self.notify_error("Relation", message);
            return Vec::new();
        }
        let collection = tab.descriptor.title.clone();
        let page = crate::model::pagination::PageRequest::at(
            tab.pagination.page_size,
            tab.pagination.offset,
        );
        let deleted = ids.len();
        // Clear the marks and release the old preview, including unmarked rows.
        // A background tab or a failed refresh might not receive another page.
        tab.edit = Some(RelationEditSession::default());
        let mut commands = [
            pending_relation_request(&tab.data),
            pending_relation_request(&tab.ddl),
        ]
        .into_iter()
        .flatten()
        .map(Command::CancelRelationRequest)
        .collect::<Vec<_>>();
        // The grid, raw documents and inferred structure form one snapshot.
        // Drop all of it even on background tabs or while DDL is selected.
        tab.generation = tab.generation.saturating_add(1);
        tab.data = RelationLoad::Empty;
        tab.mongodb_documents = None;
        tab.ddl = RelationLoad::Empty;
        tab.ddl_refresh_needed = true;
        self.notify_success(
            "Relation",
            if deleted == 1 {
                format!("Document deleted from {collection}")
            } else {
                format!("{deleted} documents deleted from {collection}")
            },
        );
        if self
            .resolving_deferred
            .as_ref()
            .is_some_and(|prompt| prompt.target == DeferredTransactionTarget::Relation(tab_id))
        {
            let prompt = self
                .resolving_deferred
                .take()
                .expect("matching deferred deletion");
            commands.extend(self.continue_deferred(prompt.intent));
            return commands;
        }
        if index == self.active_tab {
            commands.extend(self.load_active_relation_with_page(true, Some(page), false));
        }
        commands
    }

    pub(super) fn relation_edit_insert(&mut self, character: char) {
        if let Some(edit) = self.relation_session_mut() {
            match &mut edit.mode {
                RelationGridMode::EditCell(state) => {
                    if state
                        .input
                        .apply_text_edit(crate::model::text_input::TextInputEdit::Insert(character))
                    {
                        state.error = None;
                    }
                }
                RelationGridMode::EditDocument(state) => match state.view {
                    // One keystroke belongs to one surface: the EJSON text or
                    // the one focused field.
                    DocumentEditorView::Ejson => {
                        state
                            .input
                            .apply(crate::model::text_input::TextInputEdit::Insert(character));
                    }
                    DocumentEditorView::Fields => {
                        state.edit_field_text(crate::model::text_input::TextInputEdit::Insert(
                            character,
                        ));
                    }
                },
                _ => {}
            }
        }
    }

    /// Switches the document modal between the EJSON text and the field list.
    pub(super) fn relation_document_toggle_view(&mut self) {
        if let Some(edit) = self.relation_session_mut()
            && let RelationGridMode::EditDocument(state) = &mut edit.mode
        {
            state.view = match state.view {
                DocumentEditorView::Ejson => DocumentEditorView::Fields,
                DocumentEditorView::Fields => DocumentEditorView::Ejson,
            };
            state.field_edit = None;
            state.field_error = None;
        }
    }

    /// Moves the list cursor or applies a scalar draft before switching fields.
    pub(super) fn relation_document_field_move(&mut self, delta: isize) {
        if let Some(edit) = self.relation_session_mut()
            && let RelationGridMode::EditDocument(state) = &mut edit.mode
            && let Err(message) = state.navigate_field_edit(delta)
        {
            state.field_error = Some(message);
        }
    }

    /// Opens the selected field in its own modal, or reports why that field
    /// cannot be edited (`_id` is immutable).
    pub(super) fn relation_document_field_begin_edit(&mut self) {
        if let Some(edit) = self.relation_session_mut()
            && let RelationGridMode::EditDocument(state) = &mut edit.mode
            && state.view == DocumentEditorView::Fields
        {
            state.begin_field_edit();
        }
    }

    /// Applies the open field editor back into the document text.
    ///
    /// Only the EJSON text changes; the write still happens through the same
    /// bounded replacement the whole-document save uses. The multi-line field
    /// editor goes through this same path, so an array is parsed with the
    /// field's own BSON type before it reaches the document text.
    pub(super) fn relation_document_field_apply(&mut self) {
        if let Some(edit) = self.relation_session_mut()
            && let RelationGridMode::EditDocument(state) = &mut edit.mode
            && let Some(field) = state.field_edit.clone()
        {
            match state.apply_field(&field.name, field.input.value()) {
                Ok(()) => {
                    state.field_edit = None;
                    state.field_error = None;
                }
                Err(message) => state.field_error = Some(message),
            }
        }
    }

    /// Leaves the field editor without changing the document text.
    pub(super) fn relation_document_field_cancel(&mut self) {
        if let Some(edit) = self.relation_session_mut()
            && let RelationGridMode::EditDocument(state) = &mut edit.mode
        {
            state.field_edit = None;
            state.field_error = None;
        }
    }

    /// Re-indents the open multi-line field value, reporting a refusal next to
    /// the field so the editor stays open.
    pub(super) fn relation_document_field_format(&mut self) {
        if let Some(edit) = self.relation_session_mut()
            && let RelationGridMode::EditDocument(state) = &mut edit.mode
        {
            match state.format_field_edit() {
                Ok(()) => state.field_error = None,
                Err(message) => state.field_error = Some(message),
            }
        }
    }

    /// Moves the multi-line field cursor by whole lines.
    pub(super) fn relation_document_field_move_line(&mut self, delta: isize) {
        if let Some(edit) = self.relation_session_mut()
            && let RelationGridMode::EditDocument(state) = &mut edit.mode
        {
            state.move_field_edit_line(delta);
        }
    }

    pub(super) fn relation_json_buffer(
        &self,
        tab_id: uuid::Uuid,
        row_id: crate::model::relation_edit::EditableRowId,
        column: usize,
    ) -> Option<&crate::model::cell_editor::JsonBuffer> {
        let edit = self
            .tabs
            .get(self.active_tab)
            .filter(|tab| tab.id() == tab_id)?
            .grid_edit()?;
        let RelationGridMode::EditCell(state) = &edit.mode else {
            return None;
        };
        if state.column != column || edit.rows.get(state.row)?.id != row_id {
            return None;
        }
        state.input.json_buffer()
    }

    pub(super) fn relation_json_buffer_mut(
        &mut self,
        tab_id: uuid::Uuid,
        row_id: crate::model::relation_edit::EditableRowId,
        column: usize,
    ) -> Option<&mut crate::model::cell_editor::JsonBuffer> {
        let edit = self
            .tabs
            .get_mut(self.active_tab)
            .filter(|tab| tab.id() == tab_id)?
            .grid_edit_mut()?;
        let RelationGridMode::EditCell(state) = &mut edit.mode else {
            return None;
        };
        if state.column != column || edit.rows.get(state.row)?.id != row_id {
            return None;
        }
        state.input.json_buffer_mut()
    }

    pub(super) fn relation_edit_apply_text_edit(
        &mut self,
        edit: crate::model::text_input::TextInputEdit,
    ) {
        if let Some(edit_session) = self.relation_session_mut() {
            match &mut edit_session.mode {
                RelationGridMode::EditCell(state) => {
                    if state.input.apply_text_edit(edit) {
                        state.error = None;
                    }
                }
                RelationGridMode::EditDocument(state) => match state.view {
                    DocumentEditorView::Ejson => {
                        if state.input.apply(edit) {
                            state.error = None;
                        }
                    }
                    DocumentEditorView::Fields => {
                        state.edit_field_text(edit);
                    }
                },
                _ => {}
            }
        }
    }

    pub(super) fn relation_edit_json_move(&mut self, direction: isize) {
        if let Some(edit_session) = self.relation_session_mut() {
            match &mut edit_session.mode {
                RelationGridMode::EditCell(state) => {
                    if let Some(json) = state.input.json_buffer_mut() {
                        if direction < 0 {
                            json.move_up();
                        } else {
                            json.move_down();
                        }
                    }
                }
                RelationGridMode::EditDocument(state) => {
                    if direction < 0 {
                        state.input.move_up();
                    } else {
                        state.input.move_down();
                    }
                }
                _ => {}
            }
        }
    }

    pub(super) fn relation_edit_json_format(&mut self) {
        if let Some(edit) = self.relation_session_mut() {
            match &mut edit.mode {
                RelationGridMode::EditCell(state) => {
                    if let Some(json) = state.input.json_buffer_mut() {
                        if let Ok(formatted) = json.format() {
                            state.input.replace_json_value(formatted);
                            state.error = None;
                        } else {
                            state.error = json.validate().err().map(|error| {
                                format!("{} at {}:{}", error.message, error.line, error.column)
                            });
                        }
                    }
                }
                RelationGridMode::EditDocument(state) => {
                    if let Ok(formatted) = state.input.format() {
                        state.input.replace_value(formatted);
                        state.error = None;
                    } else {
                        state.error = state.input.validate().err().map(|error| {
                            format!("{} at {}:{}", error.message, error.line, error.column)
                        });
                    }
                }
                _ => {}
            }
        }
    }

    pub(super) fn relation_edit_boolean(
        &mut self,
        operation: impl FnOnce(&mut crate::model::cell_editor::CellEditorBuffer),
    ) {
        if let Some(edit) = self.relation_session_mut()
            && let RelationGridMode::EditCell(state) = &mut edit.mode
        {
            operation(&mut state.input);
            state.error = None;
        }
    }

    pub(super) fn relation_edit_presence(
        &mut self,
        presence: crate::model::cell_editor::CellEditorPresence,
    ) {
        if let Some(edit) = self.relation_session_mut()
            && let RelationGridMode::EditCell(state) = &mut edit.mode
        {
            match presence {
                crate::model::cell_editor::CellEditorPresence::Null => state.input.set_null(),
                crate::model::cell_editor::CellEditorPresence::Value => {
                    state.input.activate_value()
                }
                crate::model::cell_editor::CellEditorPresence::Unprovided => {
                    state.input.set_unprovided()
                }
            }
            state.error = None;
        }
    }

    pub(super) fn relation_edit_restore_default(&mut self) {
        if let Some(edit) = self.relation_session_mut()
            && let RelationGridMode::EditCell(state) = &mut edit.mode
            && edit.rows.get(state.row).is_some_and(|row| {
                matches!(
                    row.state,
                    crate::model::relation_edit::EditableRowState::InsertDraft
                )
            })
        {
            state.input.set_unprovided();
            state.error = None;
        }
    }

    pub(super) fn relation_edit_confirm(&mut self) -> Vec<Command> {
        if self.active_relation_is_tidb() {
            return Vec::new();
        }
        if self.tabs.get(self.active_tab).is_some_and(|tab| {
            matches!(
                tab,
                WorkspaceTab::Relation(tab)
                    if tab
                        .edit
                        .as_ref()
                        .is_some_and(|edit| edit.has_unfinished_document_edit())
            )
        }) {
            return self.mongo_relation_document_save();
        }
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return Vec::new();
        };
        let Some(edit) = tab.grid_edit() else {
            return Vec::new();
        };
        let RelationGridMode::EditCell(state) = &edit.mode else {
            return Vec::new();
        };
        let Some(current) = edit
            .rows
            .get(state.row)
            .and_then(|row| row.current.get(state.column))
        else {
            return Vec::new();
        };
        let (result, empty, database_kind) = match tab {
            WorkspaceTab::Sql(_) => (
                self.active_sql_result(),
                self.query_result_empty_value(state),
                None,
            ),
            WorkspaceTab::Relation(tab) => (
                self.relation_result(),
                self.relation_empty_value(tab, state),
                self.relation_profile(tab).map(|profile| profile.kind),
            ),
            _ => return Vec::new(),
        };
        let Some(column) = result.and_then(|result| result.columns.get(state.column)) else {
            return Vec::new();
        };
        let input = &state.input;
        let value = if let Some(empty) = empty {
            empty.map(Some).map_err(str::to_owned)
        } else if input.presence == CellEditorPresence::Value
            && matches!(
                input.content,
                crate::model::cell_editor::CellEditorContent::Text(_)
            )
        {
            let text = input.value().unwrap_or_default();
            // PostgreSQL NUMERIC is decoded as decimal text, not a binary
            // float. Keep all digits when the draft is bound back to SQLx.
            match column.type_name.as_str() {
                "NUMERIC" | "DECIMAL" if matches!(tab, WorkspaceTab::Sql(_)) => text
                    .parse::<sqlx::types::BigDecimal>()
                    .map(|_| Some(CellValue::Text(text.to_owned())))
                    .map_err(|_| "invalid decimal number".to_owned()),
                "INTERVAL" if matches!(tab, WorkspaceTab::Sql(_)) => {
                    Ok(Some(CellValue::Text(text.to_owned())))
                }
                _ => {
                    parse_relation_value(text, current, &column.type_name, database_kind).map(Some)
                }
            }
        } else {
            input.value_for_presence()
        };
        self.apply_relation_cell(state.row, state.column, value);
        Vec::new()
    }

    fn relation_column_metadata<'a>(
        &'a self,
        tab: &'a RelationTab,
        column: usize,
    ) -> Option<&'a ColumnMetadata> {
        let name = &self.relation_result()?.columns.get(column)?.name;
        match &self.relation_column_entry(tab, name)?.metadata {
            CatalogMetadata::Column(metadata) => Some(metadata),
            _ => None,
        }
    }

    pub(crate) fn relation_empty_value(
        &self,
        tab: &RelationTab,
        state: &CellEditorState,
    ) -> Option<Result<CellValue, &'static str>> {
        if state.input.presence != CellEditorPresence::Value || state.input.value() != Some("") {
            return None;
        }
        let current = tab
            .edit
            .as_ref()?
            .rows
            .get(state.row)?
            .current
            .get(state.column)?;
        let column = self.relation_result()?.columns.get(state.column)?;
        let metadata = self.relation_column_metadata(tab, state.column);
        let type_name = metadata
            .map(|meta| meta.native_type.as_str())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&column.type_name);
        let value = state.input.empty_value(type_name, current);
        Some(match (value, metadata) {
            (CellValue::Null, None) => {
                Err("Nullability unknown. Use Alt-N to set NULL explicitly.")
            }
            (CellValue::Null, Some(meta)) if !meta.nullable => Err(NOT_NULL_ERROR),
            (value, _) => Ok(value),
        })
    }

    pub(crate) fn query_result_empty_value(
        &self,
        state: &CellEditorState,
    ) -> Option<Result<CellValue, &'static str>> {
        if state.input.presence != CellEditorPresence::Value || state.input.value() != Some("") {
            return None;
        }
        let tab = self.active_console_opt()?;
        let session = tab.result_edit.as_ref()?;
        let current = session
            .edit
            .rows
            .get(state.row)?
            .current
            .get(state.column)?;
        let (_, type_name, nullable) = tab.result_source_column(state.column)?;
        let value = state.input.empty_value(type_name, current);
        Some(if value == CellValue::Null && !nullable {
            Err(NOT_NULL_ERROR)
        } else {
            Ok(value)
        })
    }

    fn apply_relation_cell(
        &mut self,
        row: usize,
        column: usize,
        value: Result<Option<CellValue>, String>,
    ) {
        let not_null = match self.tabs.get(self.active_tab) {
            Some(WorkspaceTab::Relation(tab)) => self
                .relation_column_metadata(tab, column)
                .is_some_and(|meta| !meta.nullable),
            Some(WorkspaceTab::Sql(tab)) => tab
                .result_source_column(column)
                .is_some_and(|(_, _, nullable)| !nullable),
            _ => return,
        };
        let value = if matches!(value, Ok(Some(CellValue::Null))) && not_null {
            Err(NOT_NULL_ERROR.into())
        } else {
            value
        };
        if let Some(tab) = self
            .tabs
            .get_mut(self.active_tab)
            .and_then(WorkspaceTab::as_console_mut)
        {
            let Some(session) = tab
                .result_edit
                .as_mut()
                .filter(|_| tab.result_write.is_none())
            else {
                return;
            };
            match value {
                Ok(Some(value)) => {
                    if session
                        .edit
                        .rows
                        .get(row)
                        .and_then(|r| r.current.get(column))
                        == Some(&value)
                        || session.update_cell(row, column, value)
                    {
                        session.edit.mode = RelationGridMode::Browse;
                    } else {
                        let message =
                            "Unsupported value or conflicting edits to the same source field";
                        if let RelationGridMode::EditCell(state) = &mut session.edit.mode {
                            state.error = Some(message.into());
                        } else {
                            self.notify_warning("Result set", message);
                        }
                    }
                }
                Err(message) => {
                    if let RelationGridMode::EditCell(state) = &mut session.edit.mode {
                        state.error = Some(message);
                    } else {
                        self.notify_warning("Result set", message);
                    }
                }
                Ok(None) => {}
            }
            return;
        }
        let Some(edit) = self.relation_session_mut() else {
            return;
        };
        let Some(record) = edit.rows.get(row) else {
            return;
        };
        match value {
            Err(message) => {
                if let RelationGridMode::EditCell(state) = &mut edit.mode {
                    state.error = Some(message);
                } else {
                    self.notify_warning("Relation edit", message);
                }
                return;
            }
            Ok(None) => {
                if !matches!(record.state, EditableRowState::InsertDraft) {
                    return;
                }
                edit.restore_unprovided(row, column);
            }
            Ok(Some(value)) => {
                let unprovided = matches!(record.state, EditableRowState::InsertDraft)
                    && !record.supplied_columns.contains(&column);
                if (unprovided || record.current.get(column) != Some(&value))
                    && !edit.update_cell(row, column, value)
                {
                    return;
                }
            }
        }
        edit.mode = RelationGridMode::Browse;
    }

    fn relation_write_session(&self) -> Option<(ConnectionIdentity, ExecutionTarget)> {
        let WorkspaceTab::Relation(tab) = self.tabs.get(self.active_tab)? else {
            return None;
        };
        let snapshot = crate::model::relation::relation_snapshot(&tab.data)?;
        let owner = snapshot.attribution.connection;
        if owner.profile_id != tab.descriptor.key.profile_id
            || self.profile_operation_blocks_database_commands()
        {
            return None;
        }
        if self.database_command_identity() == Some(owner) {
            return Some((owner, self.connection.target.clone()?));
        }
        let session = self.sessions.get_by_identity(owner)?;
        (session.status == crate::model::session::SessionStatus::Connected)
            .then(|| (owner, session.target.clone()))
    }

    pub(super) fn relation_commit_for_tab(
        &mut self,
        commit: bool,
        tab_id: Option<Uuid>,
    ) -> Vec<Command> {
        let Some(tab_id) = tab_id else {
            return self.relation_commit(commit);
        };
        let Some(index) = self.tabs.iter().position(|tab| tab.id() == tab_id) else {
            return Vec::new();
        };
        let previous = self.active_tab;
        self.active_tab = index;
        let commands = self.relation_commit(commit);
        self.active_tab = previous;
        commands
    }

    pub(super) fn relation_commit(&mut self, commit: bool) -> Vec<Command> {
        if self.active_mongo_relation_delete_pending() {
            return Vec::new();
        }
        if commit
            && self
                .tabs
                .get(self.active_tab)
                .is_some_and(|tab| matches!(tab, WorkspaceTab::Relation(tab) if tab.transaction_state == TransactionState::Idle))
        {
            if self.tabs.get(self.active_tab).is_some_and(|tab| {
                matches!(tab, WorkspaceTab::Relation(tab) if tab.edit.as_ref().is_none_or(|edit| !edit.has_dirty_rows()))
            }) {
                // A MongoDB relation's commit is the staged document delete. With
                // nothing marked there is nothing to write and nothing to say.
                if !self.active_relation_is_mongodb() {
                    self.notify_info("Relation", "No pending relation changes");
                }
                return Vec::new();
            }
            return self.relation_save();
        }
        let connection = self.relation_write_session().map(|(identity, _)| identity);
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab) else {
            return Vec::new();
        };
        if !commit && tab.transaction_state == TransactionState::Idle {
            if let Some(edit) = tab.edit.as_mut() {
                edit.discard_changes();
            }
            return Vec::new();
        }
        let Some(connection) = connection else {
            return Vec::new();
        };
        if !matches!(
            tab.transaction_state,
            TransactionState::Active | TransactionState::Aborted
        ) {
            return Vec::new();
        }
        if commit && tab.transaction_state == TransactionState::Aborted {
            self.notify_warning(
                "Relation",
                "Roll back the aborted relation transaction before committing",
            );
            return Vec::new();
        }
        tab.transaction_state = if commit {
            TransactionState::Committing
        } else {
            TransactionState::RollingBack
        };
        if commit {
            vec![Command::RelationCommit {
                tab_id: tab.id,
                generation: tab.transaction_generation,
                connection,
            }]
        } else {
            vec![Command::RelationRollback {
                tab_id: tab.id,
                generation: tab.transaction_generation,
                connection,
            }]
        }
    }

    fn relation_save(&mut self) -> Vec<Command> {
        if self.active_relation_is_tidb() {
            return Vec::new();
        }
        use crate::db::mutation::{
            DeleteRowMutation, InsertRowMutation, RelationMutation, RelationMutationRequest,
            RowLocator, UpdateCellMutation,
        };

        // A MongoDB relation commits what the delete key marked: one bounded
        // bulk delete addressed by the `_id`s the marked rows were loaded with.
        // A collection reports no SQL columns and no primary key, so the keyless
        // guard below must never see it, and no grid mutation may ever be built
        // from its rows.
        if self.active_relation_is_mongodb() {
            return self.mongo_relation_documents_delete();
        }

        let Some((connection, _)) = self.relation_write_session() else {
            self.notify_warning(
                "Relation",
                "Reconnect the relation's session before saving its edits",
            );
            return Vec::new();
        };
        if self.tabs.get(self.active_tab).is_some_and(
            |tab| matches!(tab, WorkspaceTab::Relation(tab) if tab.stale_native_identity),
        ) {
            return Vec::new();
        }
        if !self.tabs.get(self.active_tab).is_some_and(
            |tab| matches!(tab, WorkspaceTab::Relation(tab) if matches!(tab.ddl, RelationLoad::Ready(_))),
        ) {
            return self.load_relation_metadata(connection, MetadataPurpose::Save);
        }
        let database_kind = self
            .profiles
            .iter()
            .find(|profile| profile.id == connection.profile_id)
            .map(|profile| profile.kind);
        let is_postgres = database_kind == Some(crate::profile::DatabaseKind::Postgres);
        let allow_keyless_insert = self
            .tabs
            .get(self.active_tab)
            .and_then(|tab| match tab {
                WorkspaceTab::Relation(tab) => match &tab.ddl {
                    RelationLoad::Ready(ddl) => Some(
                        crate::db::mutation::relation_mutation_capabilities(
                            database_kind?,
                            &crate::db::mutation::metadata_fingerprint(&ddl.value),
                        )
                        .allows_keyless_insert(),
                    ),
                    _ => None,
                },
                _ => None,
            })
            .unwrap_or(false);
        let Some((keyless, has_insert, has_existing_mutation, has_unversioned_delete)) =
            self.tabs.get(self.active_tab).and_then(|tab| {
                let WorkspaceTab::Relation(tab) = tab else {
                    return None;
                };
                let edit = tab.edit.as_ref()?;
                let metadata = match &tab.ddl {
                    RelationLoad::Ready(ddl) => {
                        crate::db::mutation::metadata_fingerprint(&ddl.value)
                    }
                    _ => return None,
                };
                Some((
                    metadata.primary_key.is_empty(),
                    edit.rows.iter().any(|row| {
                        matches!(
                            row.state,
                            crate::model::relation_edit::EditableRowState::InsertDraft
                        )
                    }),
                    edit.rows.iter().any(|row| {
                        matches!(
                            row.state,
                            crate::model::relation_edit::EditableRowState::Updated { .. }
                                | crate::model::relation_edit::EditableRowState::Deleted
                        )
                    }),
                    is_postgres
                        && edit.rows.iter().any(|row| {
                            matches!(
                                row.state,
                                crate::model::relation_edit::EditableRowState::Deleted
                            ) && row.version.is_none()
                        }),
                ))
            })
        else {
            return self.load_relation_metadata(connection, MetadataPurpose::Save);
        };
        if keyless && has_existing_mutation {
            self.notify_warning(
                "Relation",
                "Cannot update or delete existing rows without a primary key; no changes were saved",
            );
            return Vec::new();
        }
        if has_unversioned_delete {
            self.notify_warning(
                "Relation",
                "Cannot delete PostgreSQL rows without a captured row version; refresh the relation first",
            );
            return Vec::new();
        }
        if keyless && has_insert && !allow_keyless_insert {
            self.notify_warning(
                "Relation",
                "Grid inserts without a primary key are not supported for this database driver",
            );
            return Vec::new();
        }
        let Some((mut requests, snapshot)) =
            self.relation_context(|tab, edit, columns, metadata, target, scope| {
                let pk_columns = metadata
                    .primary_key
                    .iter()
                    .map(|name| {
                        metadata
                            .columns
                            .iter()
                            .position(|(column, _, _)| column == name)
                    })
                    .collect::<Option<Vec<_>>>();
                if columns.is_empty() {
                    return None;
                }
                let result_column_names = columns
                    .iter()
                    .map(|column| column.name.clone())
                    .collect::<Vec<_>>();
                let mapping =
                    crate::db::mutation::relation_column_mapping(&metadata, &result_column_names)?;
                let request = |row_id, operation| RelationMutationRequest {
                    tab_id: tab.id,
                    tab_generation: tab.generation,
                    edit_generation: tab.transaction_generation.saturating_add(1),
                    row_id,
                    connection,
                    target: target.clone(),
                    relation: tab.descriptor.key.object_id.clone(),
                    relation_key: tab.descriptor.key.clone(),
                    scope: scope.clone(),
                    metadata: metadata.clone(),
                    operation,
                };
                let mut requests = Vec::new();
                let mut deleted = Vec::new();
                for row in &edit.rows {
                    match &row.state {
                        crate::model::relation_edit::EditableRowState::Updated {
                            changed_columns,
                        } => {
                            let pk_columns = pk_columns.as_ref()?;
                            let mut changed_columns =
                                changed_columns.iter().copied().collect::<Vec<_>>();
                            changed_columns.sort_by_key(|column| {
                                mapping.metadata_column_for_result(*column).is_some_and(
                                    |metadata_column| pk_columns.contains(&metadata_column),
                                )
                            });
                            for column in changed_columns {
                                let metadata_column = mapping.metadata_column_for_result(column)?;
                                requests.push(request(
                                    row.id,
                                    RelationMutation::UpdateCell(UpdateCellMutation {
                                        row: RowLocator {
                                            columns: pk_columns.clone(),
                                            values: pk_columns
                                                .iter()
                                                .filter_map(|index| {
                                                    mapping
                                                        .result_column_for_metadata(*index)
                                                        .and_then(|result_column| {
                                                            row.original.get(result_column).cloned()
                                                        })
                                                })
                                                .collect(),
                                        },
                                        column: metadata_column,
                                        // The grid stores result positions. Only the mutation
                                        // target needs conversion to a metadata position.
                                        original: row.original.get(column)?.clone(),
                                        value: input_value(row.current.get(column)?),
                                    }),
                                ));
                            }
                        }
                        crate::model::relation_edit::EditableRowState::InsertDraft => {
                            if metadata.primary_key.is_empty() && !allow_keyless_insert {
                                return None;
                            }
                            let planned =
                                crate::db::relation_plan::plan_insert(row, &metadata, &mapping)?;
                            requests.push(request(
                                row.id,
                                RelationMutation::InsertRow(InsertRowMutation {
                                    columns: planned.columns,
                                    values: planned.values,
                                }),
                            ));
                        }
                        crate::model::relation_edit::EditableRowState::Deleted => {
                            let pk_columns = pk_columns.as_ref()?;
                            deleted.push(DeleteRowMutation {
                                row_id: row.id,
                                row: RowLocator {
                                    columns: pk_columns.clone(),
                                    values: pk_columns
                                        .iter()
                                        .filter_map(|index| {
                                            mapping.result_column_for_metadata(*index).and_then(
                                                |result_column| {
                                                    row.original.get(result_column).cloned()
                                                },
                                            )
                                        })
                                        .collect(),
                                },
                                original: mapping
                                    .metadata_to_result()
                                    .iter()
                                    .filter_map(|result_column| {
                                        row.original.get(*result_column).cloned()
                                    })
                                    .collect(),
                                version: row.version,
                            });
                        }
                        _ => {}
                    }
                }
                if let Some(first) = deleted.first() {
                    requests.push(request(first.row_id, RelationMutation::DeleteRows(deleted)));
                }
                let snapshot = (!requests.is_empty()
                    && tab.transaction_state == TransactionState::Idle)
                    .then(|| edit.clone());
                Some((requests, snapshot))
            })
        else {
            self.notify_warning("Relation", "Relation metadata is not ready for saving");
            return Vec::new();
        };
        if requests.is_empty() {
            return Vec::new();
        }
        let review_sql = self.tabs.get(self.active_tab).and_then(|tab| match tab {
            WorkspaceTab::Relation(tab) => {
                let edit = tab.edit.as_ref()?;
                let columns = self.relation_result().map(|result| {
                    result
                        .columns
                        .iter()
                        .map(|column| column.name.clone())
                        .collect::<Vec<_>>()
                })?;
                let primary_key_columns = match &tab.ddl {
                    RelationLoad::Ready(ddl) => {
                        crate::db::mutation::metadata_fingerprint(&ddl.value).primary_key
                    }
                    _ => Vec::new(),
                };
                Some(crate::model::relation_review::preview_sql_for_relation(
                    edit,
                    &tab.descriptor.qualified_name,
                    self.profiles
                        .iter()
                        .find(|profile| profile.id == tab.descriptor.key.profile_id)
                        .map(|profile| profile.kind)
                        .unwrap_or(DatabaseKind::Sqlite),
                    &columns,
                    &primary_key_columns,
                ))
            }
            _ => None,
        });
        if let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab) {
            tab.transaction_review_sql = review_sql.filter(|sql| !sql.is_empty());
        }
        let first = requests.remove(0);
        if let Some(edit) = self.relation_session_mut() {
            edit.pending_save = requests.into();
        }
        let mut first = first;
        if self
            .activate_relation_transaction(&mut first, snapshot)
            .is_none()
        {
            return Vec::new();
        }
        vec![Command::RelationMutation { request: first }]
    }

    fn load_relation_metadata(
        &mut self,
        connection: ConnectionIdentity,
        purpose: MetadataPurpose,
    ) -> Vec<Command> {
        let save_target = match purpose {
            MetadataPurpose::Save => {
                let Some(target) = self.active_tab_id().and_then(|id| self.review_target(id))
                else {
                    return Vec::new();
                };
                if target.read_only || target.connection != Some(connection) {
                    self.notify_warning("Relation", "The table connection is no longer writable");
                    return Vec::new();
                }
                Some(target)
            }
            MetadataPurpose::Paste => None,
        };
        let console_id = self
            .active_console_opt()
            .map_or(Uuid::nil(), |console| console.id);
        let Some(profile) = self
            .profiles
            .iter()
            .find(|profile| profile.id == connection.profile_id)
        else {
            return Vec::new();
        };
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab) else {
            return Vec::new();
        };
        if tab.descriptor.key.profile_id != connection.profile_id {
            self.notify_warning("Relation", "Relation belongs to a different connection");
            return Vec::new();
        }
        if !relation_is_in_scope(tab, &profile.catalog_scope) {
            self.notify_warning("Relation", "Relation is outside the active catalog scope");
            return Vec::new();
        }
        let Some(edit) = tab.edit.as_mut() else {
            return Vec::new();
        };
        let request_id = match &tab.ddl {
            RelationLoad::Loading { request, .. } => request.request_id,
            _ => tab.next_request_id,
        };
        let message = if let Some(target) = save_target {
            // Capture the reviewed rows without any earlier pending save flag.
            // The DDL callback also takes the pending save before checking the snapshot.
            edit.save_after_metadata_load = None;
            edit.paste_after_metadata_load = None;
            edit.save_after_metadata_load = Some(PendingMetadataSave {
                request_id,
                transaction_generation: tab.transaction_generation,
                target,
                edit_snapshot: edit.review_snapshot(),
            });
            RELATION_METADATA_SAVE_MESSAGE
        } else {
            edit.paste_after_metadata_load =
                Some((request_id, tab.grid.selected_row, edit.display_revision));
            "Checking table columns before pasting drafts"
        };
        if matches!(tab.ddl, RelationLoad::Loading { .. }) {
            self.notify_info("Relation", message);
            return Vec::new();
        }
        let request = RelationRequest {
            tab_id: tab.id,
            console_id,
            tab_generation: tab.generation,
            request_id: tab.next_request_id,
            connection,
            relation: tab.descriptor.key.clone(),
            kind: RelationRequestKind::Ddl,
            scope: profile.catalog_scope.clone(),
            options: tab.query.submitted.clone(),
            page: crate::model::pagination::PageRequest::at(
                tab.pagination.page_size,
                tab.pagination.offset,
            ),
        };
        tab.next_request_id = tab.next_request_id.saturating_add(1);
        let previous = match std::mem::replace(&mut tab.ddl, RelationLoad::Empty) {
            RelationLoad::Ready(snapshot) => Some(snapshot),
            RelationLoad::Loading { previous, .. }
            | RelationLoad::Failed { previous, .. }
            | RelationLoad::Cancelled { previous } => previous,
            RelationLoad::Empty => None,
        };
        tab.ddl = RelationLoad::Loading {
            request: request.clone(),
            previous,
        };
        self.notify_info("Relation", message);
        vec![Command::LoadRelationDdl(request)]
    }

    pub(super) fn relation_transaction_started(
        &mut self,
        tab_id: Uuid,
        generation: u64,
        _connection: ConnectionIdentity,
    ) {
        if let Some(WorkspaceTab::Relation(tab)) = self.tabs.iter_mut().find(|t| t.id() == tab_id)
            && tab.transaction_generation == generation
        {
            tab.transaction_state = TransactionState::Active;
        }
    }

    pub(super) fn relation_transaction_failed(
        &mut self,
        tab_id: Uuid,
        generation: u64,
        connection: ConnectionIdentity,
        message: String,
    ) {
        if self
            .tabs
            .iter()
            .any(|tab| matches!(tab, WorkspaceTab::Sql(tab) if tab.id == tab_id))
        {
            self.grid_transaction_finished(
                tab_id,
                generation,
                connection,
                crate::model::tab::ResultWrite::Updating,
                Some((message, false)),
            );
            return;
        }
        if let Some(WorkspaceTab::Relation(tab)) = self.tabs.iter_mut().find(|t| t.id() == tab_id)
            && tab.transaction_generation == generation
        {
            tab.transaction_state = TransactionState::Idle;
            if let Some(edit) = tab.edit.as_mut() {
                edit.mode = RelationGridMode::Browse;
                edit.pending_save.clear();
                edit.pending_mutation_history = None;
            }
            if self
                .resolving_deferred
                .is_some_and(|prompt| prompt.target == DeferredTransactionTarget::Relation(tab_id))
            {
                self.resolving_deferred = None;
            }
            tab.transaction_snapshot = None;
        }
        self.notify_error("Relation", &message);
    }

    pub(super) fn relation_mutation_result(
        &mut self,
        request: crate::db::mutation::RelationMutationRequest,
        result: Result<
            crate::db::mutation::MutationResult,
            (
                String,
                Option<crate::db::transaction::RelationMutationDiagnostic>,
            ),
        >,
    ) -> Vec<Command> {
        if self
            .tabs
            .iter()
            .any(|tab| matches!(tab, WorkspaceTab::Sql(tab) if tab.id == request.tab_id))
        {
            return self.result_mutation_finished(request, result.map_err(|(message, _)| message));
        }
        let Some(WorkspaceTab::Relation(tab)) =
            self.tabs.iter_mut().find(|t| t.id() == request.tab_id)
        else {
            return Vec::new();
        };
        let Some(edit) = tab.edit.as_mut() else {
            return Vec::new();
        };
        match result {
            Ok(crate::db::mutation::MutationResult::Updated { row, version }) => {
                if edit.pending_mutation_history.is_some() {
                    edit.complete_mutation();
                } else {
                    let mut inverse = request.clone();
                    if let crate::db::mutation::RelationMutation::UpdateCell(update) =
                        &request.operation
                    {
                        let new_original = row
                            .get(update.column)
                            .cloned()
                            .unwrap_or_else(|| update.original.clone());
                        let new_locator = update
                            .row
                            .columns
                            .iter()
                            .zip(&update.row.values)
                            .map(|(column, value)| {
                                if *column == update.column {
                                    row.get(*column).cloned().unwrap_or_else(|| value.clone())
                                } else {
                                    value.clone()
                                }
                            })
                            .collect();
                        inverse.operation = crate::db::mutation::RelationMutation::UpdateCell(
                            crate::db::mutation::UpdateCellMutation {
                                row: crate::db::mutation::RowLocator {
                                    columns: update.row.columns.clone(),
                                    values: new_locator,
                                },
                                column: update.column,
                                original: new_original,
                                value: input_value(&update.original),
                            },
                        );
                    }
                    edit.record_mutation(RelationMutationHistory {
                        forward: request.clone(),
                        inverse,
                    });
                }
                if let Some(r) = edit.rows.iter_mut().find(|r| r.id == request.row_id) {
                    r.current = row.into();
                    r.original = r.current.clone();
                    r.version = version;
                    r.state = crate::model::relation_edit::EditableRowState::Clean;
                }
            }
            Ok(crate::db::mutation::MutationResult::Deleted { .. }) => {
                if edit.pending_mutation_history.is_none() {
                    edit.record_mutation(RelationMutationHistory {
                        forward: request.clone(),
                        inverse: request.clone(),
                    });
                }
                if let crate::db::mutation::RelationMutation::DeleteRows(rows) = &request.operation
                {
                    for mutation in rows {
                        if let Some(row) =
                            edit.rows.iter_mut().find(|row| row.id == mutation.row_id)
                        {
                            row.state = crate::model::relation_edit::EditableRowState::Deleted;
                        }
                    }
                }
            }
            Ok(crate::db::mutation::MutationResult::Inserted { row, version }) => {
                if let Some(r) = edit.rows.iter_mut().find(|r| r.id == request.row_id) {
                    r.mark_inserted(row, version);
                }
                if edit.pending_mutation_history.is_none() {
                    edit.record_mutation(RelationMutationHistory {
                        forward: request.clone(),
                        inverse: request.clone(),
                    });
                }
            }
            Err((message, diagnostic)) => {
                if self.resolving_deferred.is_some_and(|prompt| {
                    prompt.target == DeferredTransactionTarget::Relation(tab.id)
                }) {
                    self.resolving_deferred = None;
                }
                edit.pending_mutation_history = None;
                edit.pending_save.clear();
                let ids = match &request.operation {
                    crate::db::mutation::RelationMutation::DeleteRows(rows) => rows
                        .iter()
                        .filter_map(|mutation| {
                            edit.rows
                                .iter()
                                .find(|row| row.id == mutation.row_id)
                                .map(|row| row.id)
                        })
                        .collect::<Vec<_>>(),
                    _ => vec![request.row_id],
                };
                for id in ids {
                    if let Some(r) = edit.rows.iter_mut().find(|r| r.id == id) {
                        let is_conflict = diagnostic.as_ref().is_some_and(|detail| {
                            matches!(
                                detail.category,
                                crate::db::transaction::RelationMutationCategory::Conflict
                            )
                        }) || (diagnostic.is_none()
                            && message.to_ascii_lowercase().contains("conflict"));
                        if is_conflict {
                            r.mark_conflict(message.clone());
                        }
                    }
                }
                tab.transaction_state = TransactionState::Aborted;
                tab.transaction_state = TransactionState::RollingBack;
                let tab_id = tab.id;
                let generation = tab.transaction_generation;
                let _ = tab;
                self.notify_error("Relation", message);
                return vec![Command::RelationRollback {
                    tab_id,
                    generation,
                    connection: request.connection,
                }];
            }
        }
        if let Some(next) = edit.pending_save.pop_front() {
            return vec![Command::RelationMutation { request: next }];
        }
        if tab.transaction_state == TransactionState::Active {
            tab.transaction_state = TransactionState::Committing;
            return vec![Command::RelationCommit {
                tab_id: tab.id,
                generation: tab.transaction_generation,
                connection: request.connection,
            }];
        }
        Vec::new()
    }

    pub(super) fn relation_transaction_finished(
        &mut self,
        tab_id: Uuid,
        generation: u64,
        _connection: ConnectionIdentity,
        success: bool,
        error: Option<(String, bool)>,
    ) -> Vec<Command> {
        let mut committed = false;
        let mut matched = false;
        if let Some(WorkspaceTab::Relation(tab)) = self.tabs.iter_mut().find(|t| t.id() == tab_id) {
            if tab.transaction_generation != generation {
                return Vec::new();
            }
            matched = true;
            if let Some(edit) = tab.edit.as_mut() {
                edit.mode = RelationGridMode::Browse;
            }
            if success {
                if tab.transaction_state == TransactionState::RollingBack {
                    tab.edit = tab.transaction_snapshot.take();
                } else if tab.transaction_state == TransactionState::Committing
                    && let Some(edit) = tab.edit.as_mut()
                {
                    edit.commit_changes();
                    committed = true;
                }
                tab.transaction_snapshot = None;
                tab.transaction_review_sql = None;
                tab.transaction_state = TransactionState::Idle;
            } else {
                tab.transaction_state = if error.as_ref().is_some_and(|(_, unknown)| *unknown) {
                    TransactionState::OutcomeUnknown
                } else {
                    TransactionState::Active
                };
            }
        }
        if let Some((ref message, _)) = error {
            self.notify_error("Relation", message.as_str());
        } else if committed {
            if self.connection.error.as_deref() == Some(RELATION_METADATA_SAVE_MESSAGE) {
                self.connection.error = None;
            }
            self.notify_success("Relation", "Relation changes committed");
        }
        if matched
            && self
                .resolving_deferred
                .is_some_and(|prompt| prompt.target == DeferredTransactionTarget::Relation(tab_id))
        {
            let prompt = self.resolving_deferred.take().expect("matching relation");
            if success {
                return self.continue_deferred(prompt.intent);
            }
        }
        Vec::new()
    }

    pub(super) fn relation_edit_cancel(&mut self) {
        if let Some(edit) = self.relation_session_mut() {
            edit.mode = RelationGridMode::Browse;
        }
    }

    pub(super) fn relation_visual_line(&mut self) {
        if self.active_console_opt().is_some() {
            return;
        }
        let row = self.active_grid_row();
        if let Some(edit) = self.relation_session_mut() {
            edit.mode = RelationGridMode::VisualLine { anchor: row };
        }
    }

    fn active_grid_row(&self) -> usize {
        self.tabs
            .get(self.active_tab)
            .and_then(|tab| match tab {
                WorkspaceTab::Relation(tab) => Some(tab.grid.selected_row),
                _ => None,
            })
            .unwrap_or(0)
    }

    pub(super) fn relation_delete_current(&mut self) -> Vec<Command> {
        let row = self.active_grid_row();
        self.relation_delete_range(row..=row)
    }
    pub(super) fn relation_delete_selected(&mut self) -> Vec<Command> {
        let row = self.active_grid_row();
        let Some((start, end)) = self.tabs.get(self.active_tab).and_then(|tab| match tab {
            WorkspaceTab::Relation(tab) => tab.edit.as_ref()?.visual_range(row),
            _ => None,
        }) else {
            return Vec::new();
        };
        let commands = self.relation_delete_range(start..=end);
        if let Some(edit) = self.relation_session_mut() {
            edit.mode = RelationGridMode::Browse;
        }
        commands
    }

    fn relation_delete_range(&mut self, range: std::ops::RangeInclusive<usize>) -> Vec<Command> {
        if self.active_console_opt().is_some() {
            return Vec::new();
        }
        if self.active_relation_is_tidb() {
            return Vec::new();
        }
        let contains_existing_row = self
            .tabs
            .get(self.active_tab)
            .and_then(|tab| match tab {
                WorkspaceTab::Relation(tab) => tab.edit.as_ref().map(|edit| {
                    range.clone().any(|index| {
                        edit.rows.get(index).is_some_and(|row| {
                            !matches!(
                                row.state,
                                crate::model::relation_edit::EditableRowState::InsertDraft
                            )
                        })
                    })
                }),
                _ => None,
            })
            .unwrap_or(false);
        if contains_existing_row
            // A MongoDB relation stages the mark and commits it as a bounded
            // `_id` delete, so a collection's missing primary key never refuses
            // the grid delete. A SQL table keeps the guard it always had, because
            // its delete really is a write by primary key.
            && !self.active_relation_is_mongodb()
            && self
                .relation_capabilities()
                .as_ref()
                .is_some_and(|capabilities| {
                    !Self::relation_operation_available(&capabilities.delete)
                })
        {
            self.notify_warning(
                "Relation edit",
                "Existing rows require a primary key for grid deletes",
            );
            return Vec::new();
        }
        if let Some(edit) = self.relation_session_mut() {
            edit.delete_rows(range);
        };
        Vec::new()
    }

    fn relation_context<T>(
        &self,
        f: impl FnOnce(
            &RelationTab,
            &RelationEditSession,
            &[crate::db::query::ColumnMeta],
            crate::db::mutation::MetadataFingerprint,
            ExecutionTarget,
            crate::profile::CatalogScope,
        ) -> Option<T>,
    ) -> Option<T> {
        let (connection, target) = self.relation_write_session()?;
        let WorkspaceTab::Relation(tab) = self.tabs.get(self.active_tab)? else {
            return None;
        };
        let edit = tab.edit.as_ref()?;
        let scope = self
            .profiles
            .iter()
            .find(|profile| profile.id == connection.profile_id)?
            .catalog_scope
            .clone();
        let metadata = match &tab.ddl {
            RelationLoad::Ready(ddl) => crate::db::mutation::metadata_fingerprint(&ddl.value),
            _ => return None,
        };
        let columns = &self.relation_result()?.columns;
        f(tab, edit, columns, metadata, target, scope)
    }

    fn activate_relation_transaction(
        &mut self,
        request: &mut crate::db::mutation::RelationMutationRequest,
        snapshot: Option<RelationEditSession>,
    ) -> Option<()> {
        let connection = request.connection;
        let WorkspaceTab::Relation(tab) = self.tabs.get_mut(self.active_tab)? else {
            return None;
        };
        if matches!(
            tab.transaction_state,
            TransactionState::Aborted | TransactionState::OutcomeUnknown
        ) {
            self.notify_warning(
                "Relation",
                "Transaction outcome must be resolved before mutating",
            );
            return None;
        }
        if !matches!(
            tab.transaction_state,
            TransactionState::Idle | TransactionState::Active
        ) {
            self.notify_warning(
                "Relation",
                "Wait for the relation transaction to finish before mutating",
            );
            return None;
        }
        if tab.transaction_state == TransactionState::Idle {
            tab.transaction_snapshot = snapshot;
            tab.transaction_generation = tab.transaction_generation.saturating_add(1);
        }
        request.edit_generation = tab.transaction_generation;
        tab.transaction_state = TransactionState::Active;
        if let Some(edit) = tab.edit.as_mut() {
            edit.mode = RelationGridMode::Busy;
        }
        request.connection = connection;
        Some(())
    }

    fn relation_yank_layout(&self, tab: &RelationTab, kind: DatabaseKind) -> Option<YankLayout> {
        let columns = self.relation_result()?.columns.clone();
        let metadata = match &tab.ddl {
            RelationLoad::Ready(ddl) => {
                let names = columns
                    .iter()
                    .map(|col| col.name.clone())
                    .collect::<Vec<_>>();
                Some((
                    crate::db::mutation::metadata_fingerprint(&ddl.value),
                    crate::db::relation_plan::generated_columns(&ddl.value, kind, &names),
                ))
            }
            _ => None,
        };
        Some(YankLayout {
            relation: tab.descriptor.key.clone(),
            columns,
            metadata,
        })
    }

    pub(super) fn relation_yank(&mut self, selected: bool) {
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab) else {
            return;
        };
        let Some(profile) = self.relation_profile(tab) else {
            return;
        };
        if !crate::db::capabilities::supports_grid_mutations(profile.kind) {
            return;
        }
        let Some(layout) = self.relation_yank_layout(tab, profile.kind) else {
            return;
        };
        let row = tab.grid.selected_row;
        let Some(edit) = self.relation_session_mut() else {
            return;
        };
        let range = if selected {
            edit.visual_range(row)
        } else {
            Some((row, row))
        };
        let Some((start, end)) = range else {
            return;
        };
        if edit.yank_rows(start..=end) {
            edit.yank_layout = Some(layout);
            let count = edit.yank.len();
            let rows = if count == 1 { "row" } else { "rows" };
            let hint = if selected {
                " · V to exit selection"
            } else {
                ""
            };
            self.notify_success(
                "Relation",
                format!("Copied {count} {rows} to this table{hint}"),
            );
        }
    }

    pub(super) fn relation_paste(&mut self) -> Vec<Command> {
        const STALE: &str = "Table structure changed. Refresh and copy the rows again";
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab) else {
            return Vec::new();
        };
        let Some(profile) = self.relation_profile(tab) else {
            self.notify_warning("Relation", "Table connection is unavailable");
            return Vec::new();
        };
        let kind = profile.kind;
        if profile.read_only {
            self.notify_warning("Relation", "This profile is read-only");
            return Vec::new();
        }
        if tab.descriptor.kind != CatalogKind::Table
            || !crate::db::capabilities::supports_grid_mutations(kind)
        {
            self.notify_warning("Relation", "Grid inserts are unavailable for this table");
            return Vec::new();
        }
        let Some(edit) = tab.edit.as_ref() else {
            return Vec::new();
        };
        if tab.view != RelationView::Data
            || tab.transaction_state != TransactionState::Idle
            || !matches!(edit.mode, RelationGridMode::Browse)
            || edit.has_pending_work()
            || tab.query.focus.is_some()
            || self.overlay.is_some()
        {
            return Vec::new();
        }
        if edit.yank.is_empty() {
            self.notify_info("Relation", "No copied rows in this table");
            return Vec::new();
        }
        let Some((connection, _)) = self.relation_write_session() else {
            self.notify_warning("Relation", "Reconnect the table before pasting rows");
            return Vec::new();
        };
        let Some(layout) = self.relation_yank_layout(tab, kind) else {
            return Vec::new();
        };
        if tab.stale_native_identity
            || !matches!(tab.data, RelationLoad::Ready(_))
            || !relation_is_in_scope(tab, &profile.catalog_scope)
            || edit.yank_layout.as_ref().is_none_or(|previous| {
                previous.relation != layout.relation
                    || previous.columns != layout.columns
                    || (previous.metadata.is_some() && previous.metadata != layout.metadata)
            })
        {
            self.notify_warning("Relation", STALE);
            return Vec::new();
        }
        let (RelationLoad::Ready(ddl), Some((metadata, generated))) = (&tab.ddl, &layout.metadata)
        else {
            return self.load_relation_metadata(connection, MetadataPurpose::Paste);
        };
        let columns = layout
            .columns
            .iter()
            .map(|column| column.name.clone())
            .collect::<Vec<_>>();
        if ddl.attribution.connection != connection
            || ddl.value.relation.id != layout.relation.object_id
            || crate::db::mutation::relation_column_mapping(metadata, &columns).is_none()
        {
            self.notify_warning("Relation", STALE);
            return Vec::new();
        }
        if !Self::relation_operation_available(
            &crate::db::mutation::relation_mutation_capabilities(kind, metadata).insert,
        ) {
            self.notify_warning(
                "Relation",
                "This driver cannot return inserted rows reliably",
            );
            return Vec::new();
        }
        let ddl = std::sync::Arc::clone(&ddl.value);
        let position = tab.grid.selected_row.saturating_add(1).min(edit.rows.len());
        let count = edit.yank.len();
        let Some(edit) = self.relation_session_mut() else {
            return Vec::new();
        };
        if !edit.paste_rows(position, columns.len(), generated) {
            self.notify_warning(
                "Relation",
                "Copied rows have incompatible columns or unsupported values",
            );
            return Vec::new();
        }
        edit.yank_layout = Some(layout);
        let end = position + count;
        let warnings = crate::model::relation_review::insert_warnings_for_rows(
            &edit.rows[position..end],
            &ddl,
            kind,
            &columns,
        );
        let message = if count == 1 {
            format!("Added draft row {end} · no database changes")
        } else {
            format!(
                "Added {count} draft rows ({}–{end}) · no database changes",
                position + 1
            )
        };
        if warnings.is_empty() {
            self.notify_success("Relation", message);
        } else {
            self.notify_warning("Relation", format!("{message} · {}", warnings.join(" · ")));
        }
        Vec::new()
    }
    pub(super) fn relation_insert_row(&mut self) -> Vec<Command> {
        if self.active_relation_is_tidb() || self.active_mongo_relation_delete_pending() {
            return Vec::new();
        }
        if self
            .relation_capabilities()
            .as_ref()
            .is_some_and(|capabilities| !Self::relation_operation_available(&capabilities.insert))
        {
            self.notify_warning(
                "Relation edit",
                "This database driver cannot return inserted grid rows reliably",
            );
            return Vec::new();
        }
        let row = self.active_grid_row();
        let columns = self.relation_result().map_or(0, |r| r.columns.len());
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab) else {
            return Vec::new();
        };
        let Some(edit) = tab.edit.as_mut() else {
            return Vec::new();
        };
        edit.insert_row(row, vec![crate::db::value::CellValue::Null; columns]);
        tab.grid.selected_row = row;
        tab.grid.selected_column = 0;
        // Drop the tab/edit borrow before reopening through the canonical cell path.
        let _ = tab;
        self.relation_edit_cell(false)
    }
    pub(super) fn relation_undo(&mut self) -> Vec<Command> {
        if let Some(WorkspaceTab::Sql(tab)) = self.tabs.get_mut(self.active_tab) {
            if let Some(session) = tab.result_edit.as_mut()
                && tab.result_view == ResultView::Data
                && tab.query.focus.is_none()
                && matches!(session.edit.mode, RelationGridMode::Browse)
            {
                session.undo();
            }
            return Vec::new();
        }
        if self.active_mongo_relation_delete_pending() {
            return Vec::new();
        }
        if let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab)
            && tab.transaction_state == TransactionState::Idle
        {
            if let Some(edit) = tab.edit.as_mut() {
                edit.undo();
            }
            return Vec::new();
        }
        self.relation_history_command(PendingMutationHistory::Undo)
    }
    pub(super) fn relation_redo(&mut self) -> Vec<Command> {
        if let Some(WorkspaceTab::Sql(tab)) = self.tabs.get_mut(self.active_tab) {
            if let Some(session) = tab.result_edit.as_mut()
                && tab.result_view == ResultView::Data
                && tab.query.focus.is_none()
                && matches!(session.edit.mode, RelationGridMode::Browse)
            {
                session.redo();
            }
            return Vec::new();
        }
        if self.active_mongo_relation_delete_pending() {
            return Vec::new();
        }
        if let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab)
            && tab.transaction_state == TransactionState::Idle
        {
            if let Some(edit) = tab.edit.as_mut() {
                edit.redo();
            }
            return Vec::new();
        }
        self.relation_history_command(PendingMutationHistory::Redo)
    }

    fn relation_history_command(&mut self, direction: PendingMutationHistory) -> Vec<Command> {
        let Some(connection) = self.database_command_identity() else {
            return Vec::new();
        };
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab) else {
            return Vec::new();
        };
        if matches!(
            tab.transaction_state,
            TransactionState::Aborted | TransactionState::OutcomeUnknown
        ) {
            self.notify_warning(
                "Relation",
                "Transaction outcome must be resolved before mutating",
            );
            return Vec::new();
        }
        if tab.transaction_state != TransactionState::Active {
            self.notify_warning("Relation", "Relation transaction is not active");
            return Vec::new();
        }
        let Some(edit) = tab.edit.as_mut() else {
            return Vec::new();
        };
        let Some(mut request) = edit.pending_mutation(direction) else {
            return Vec::new();
        };
        request.connection = connection;
        request.tab_generation = tab.generation;
        request.edit_generation = tab.transaction_generation;
        vec![Command::RelationMutation { request }]
    }
}
