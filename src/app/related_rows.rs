use super::*;
use crate::{
    commands::{CommandAvailability, CommandContext, CommandId},
    db::relationships::{LookupResult, in_scope, supports_incoming, supports_outgoing},
    model::related_rows::{Picker, RelatedFilter, Source},
};

impl App {
    pub(super) fn related_availability(
        &self,
        id: CommandId,
        context: &CommandContext,
    ) -> Option<CommandAvailability> {
        if !matches!(id, CommandId::RelatedRows | CommandId::ClearRelatedFilter) {
            return None;
        }
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab) else {
            return Some(CommandAvailability::Disabled(
                "Select a row in Relation Data",
            ));
        };
        let result = if Some(tab.id) != context.tab_id
            || self.focus != Focus::Results
            || tab.view != RelationView::Data
            || tab.query.focus.is_some()
        {
            CommandAvailability::Disabled("Select a row in Relation Data")
        } else if relation_has_pending_edits(tab)
            || tab.transaction_state != TransactionState::Idle
            || tab.transaction_snapshot.is_some()
        {
            CommandAvailability::Disabled("Finish edits and transactions first")
        } else if id == CommandId::ClearRelatedFilter {
            if tab
                .related
                .as_ref()
                .is_some_and(|filter| self.session_is_connected(filter.connection))
                && matches!(tab.data, RelationLoad::Ready(_))
                && tab.grid.selection_anchor.is_none()
                && tab
                    .edit
                    .as_ref()
                    .is_none_or(|e| e.mode == RelationGridMode::Browse)
            {
                CommandAvailability::Ready
            } else {
                CommandAvailability::Disabled("Open a related table in browse mode")
            }
        } else if let Err(reason) = self.related_source() {
            CommandAvailability::Disabled(reason)
        } else {
            CommandAvailability::Ready
        };
        Some(result)
    }

    pub(super) fn related_source(&self) -> Result<Source, &'static str> {
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab) else {
            return Err("Select a row in Relation Data");
        };
        let RelationLoad::Ready(snapshot) = &tab.data else {
            return Err("Wait for a successful data load");
        };
        if self.focus != Focus::Results
            || tab.view != RelationView::Data
            || tab.query.focus.is_some()
            || tab.grid.selection_anchor.is_some()
            || tab
                .edit
                .as_ref()
                .is_some_and(|e| e.mode != RelationGridMode::Browse)
            || tab.descriptor.kind != CatalogKind::Table
            || self.active_record_snapshot().is_none()
        {
            return Err("Select a table row in browse mode");
        }
        if tab.transaction_state != TransactionState::Idle
            || tab.transaction_snapshot.is_some()
            || relation_has_pending_edits(tab)
        {
            return Err("Commit or discard relation edits before navigating");
        }
        let profile = self
            .profiles
            .iter()
            .find(|p| p.id == tab.descriptor.key.profile_id)
            .ok_or("Profile unavailable")?;
        if !supports_outgoing(profile.kind) {
            return Err("Driver does not support foreign key navigation");
        }
        if tab.stale_native_identity
            || snapshot.attribution.profile_id != profile.id
            || !self.session_is_connected(snapshot.attribution.connection)
            || snapshot.attribution.scope != profile.catalog_scope
            || !in_scope(&tab.descriptor.qualified_name, &profile.catalog_scope)
        {
            return Err("Source connection, table or scope changed. Refresh first");
        }
        Ok(Source {
            tab: tab.id,
            generation: tab.generation,
            revision: tab.data_revision,
            edit_revision: tab.edit.as_ref().map_or(0, |edit| edit.display_revision),
            catalog_epoch: self
                .explorer
                .normalized
                .profiles
                .get(&profile.id)
                .map(|p| p.catalog_epoch),
            request: tab.next_request_id,
            row: tab.grid.selected_row,
            column: tab.grid.selected_column,
            connection: snapshot.attribution.connection,
            active_connection: self.connection.active_identity(),
            scope: profile.catalog_scope.clone(),
            relation: tab.descriptor.key.object_id.clone(),
            name: tab.descriptor.qualified_name.clone(),
        })
    }

    pub(super) fn open_related_rows(&mut self, resolve: Option<ForeignKeyChoice>) -> Vec<Command> {
        if self.overlay.is_some() {
            return Vec::new();
        }
        let source = match self.related_source() {
            Ok(source) => source,
            Err(message) => {
                self.notify_warning("Related rows", message);
                return Vec::new();
            }
        };
        let incoming = self
            .profiles
            .iter()
            .any(|p| p.id == source.connection.profile_id && supports_incoming(p.kind));
        let mut picker = Box::new(Picker::new(source, incoming));
        picker.resolving = resolve;
        if picker.resolving.is_some() {
            picker.next = None;
        }
        let command = Command::LookupRelationships(picker.load());
        self.overlay = Some(Overlay::RelatedRows(picker));
        vec![command]
    }

    pub(super) fn related_filter(
        &self,
        context: &ForeignKeyNavigationContext,
        choice: &ForeignKeyChoice,
    ) -> Result<RelatedFilter, String> {
        let source = &context.source;
        if !in_scope(&choice.candidate.referenced_relation, &source.scope) {
            return Err("Target outside the selected catalog scope".into());
        }
        let kind = self
            .profiles
            .iter()
            .find(|p| p.id == source.connection.profile_id)
            .ok_or("Profile unavailable")?
            .kind;
        RelatedFilter::build(
            source,
            choice,
            &context.result_columns,
            &context.result_types,
            &context.row_values,
            kind,
        )
    }

    pub(super) fn related_rows_loaded(
        &mut self,
        id: Uuid,
        result: Result<LookupResult, String>,
    ) -> Vec<Command> {
        let Some(Overlay::RelatedRows(current)) = &self.overlay else {
            return Vec::new();
        };
        if current.pending.as_ref().is_none_or(|req| req.id != id) {
            return Vec::new();
        }
        let Some(Overlay::RelatedRows(mut picker)) = self.overlay.take() else {
            unreachable!()
        };
        let lookup = picker.pending.take().unwrap();
        if self.related_source().as_ref() != Ok(&picker.source) {
            return Vec::new();
        }
        let mut commands = Vec::new();
        match (lookup.page, result) {
            (Some((_, request)), Ok(LookupResult::Page(page))) => {
                if !picker.append(request, page) {
                    commands.push(Command::LookupRelationships(picker.load()));
                } else if let Ok(context) = self.active_foreign_key_context() {
                    for choice in &mut picker.choices {
                        choice.disabled = self.related_filter(&context, choice).err();
                    }
                }
            }
            (None, Ok(LookupResult::Target(relation)))
                if relation.profile_id() == picker.source.connection.profile_id
                    && relation.kind == CatalogKind::Table =>
            {
                let Some(candidate) = picker.resolving.take() else {
                    return Vec::new();
                };
                let Ok(context) = self.active_foreign_key_context() else {
                    return Vec::new();
                };
                match self.related_filter(&context, &candidate) {
                    Ok(filter) => {
                        return self.execute_foreign_key_navigation(ForeignKeyNavigationTarget {
                            relation,
                            filter,
                        });
                    }
                    Err(err) => picker.error = Some(err),
                }
            }
            (_, Err(err)) => picker.error = Some(format!("Read failed · {err}")),
            _ => picker.error = Some("Unexpected catalog response".into()),
        }
        self.overlay = Some(Overlay::RelatedRows(picker));
        commands
    }

    pub(super) fn related_picker_action(&mut self, action: Action) -> Vec<Command> {
        let Some(Overlay::RelatedRows(mut picker)) = self.overlay.take() else {
            unreachable!()
        };
        if matches!(action, Action::CancelForeignKeySelector)
            || self.related_source().as_ref() != Ok(&picker.source)
        {
            return Vec::new();
        }
        let count = picker.len_with_more();
        let mut commands = Vec::new();
        match action {
            Action::RelatedRowsSearch(key) => {
                if !picker.searching {
                    picker.searching = true;
                    picker.query.clear();
                } else if let Some(c) = key {
                    if picker.query.len() < 512 {
                        picker.query.push(c);
                    }
                } else {
                    picker.query.pop();
                }
                picker.search();
            }
            Action::MoveForeignKeySelector(delta) if count != 0 => {
                picker.selected =
                    (picker.selected as isize + delta).rem_euclid(count as isize) as usize;
            }
            Action::ConfirmForeignKeySelector if picker.searching => picker.searching = false,
            Action::ConfirmForeignKeySelector | Action::SelectForeignKeySelector(_)
                if picker.pending.is_none() =>
            {
                if let Action::SelectForeignKeySelector(index) = action {
                    picker.selected = index;
                }
                if let Some(choice) = picker
                    .shown
                    .get(picker.selected)
                    .and_then(|&index| picker.choices.get(index))
                {
                    if choice.disabled.is_none() {
                        return self.follow_foreign_key_candidate(choice.clone());
                    }
                } else if picker.next.is_some() || picker.resolving.is_some() {
                    commands.push(Command::LookupRelationships(picker.load()));
                }
            }
            _ => {}
        }
        self.overlay = Some(Overlay::RelatedRows(picker));
        commands
    }

    pub(super) fn clear_related_filter(&mut self) -> Vec<Command> {
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab) else {
            return Vec::new();
        };
        let page = PageRequest::first(tab.pagination.page_size);
        let mut commands = self.load_active_relation_with_page(true, Some(page), false);
        // Keep the original session and applied WHERE. Only the replacement read
        // omits the FK bindings. The grid and exports stay filtered until it succeeds.
        if let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab) {
            for command in &mut commands {
                if let Command::LoadRelatedPreview(request, _) = command {
                    tab.clear_related_request = Some(request.request_id);
                    *command = Command::LoadRelationPreview(request.clone());
                }
            }
        }
        commands
    }
}

fn row_fingerprint(tab: &RelationTab, index: usize) -> Option<u64> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let RelationLoad::Ready(snapshot) = &tab.data else {
        return None;
    };
    let result = snapshot.value.result.result_sets.last()?;
    let mut hash = DefaultHasher::new();
    for (i, column) in result.columns.iter().enumerate() {
        column.name.hash(&mut hash);
        column.type_name.hash(&mut hash);
        let value = match &tab.edit {
            Some(edit) => edit.rows.get(index)?.current.get(i)?,
            None => result.rows.get(index)?.get(i)?,
        };
        hash_record_cell_value(value, &mut hash);
    }
    Some(hash.finish())
}

impl App {
    pub(super) fn related_origin(&self) -> crate::model::navigation::WorkspaceLocation {
        let tab = &self.tabs[self.active_tab];
        let mut origin = crate::model::navigation::WorkspaceLocation::from_tab(
            self.active_workspace_profile,
            tab,
        );
        if let WorkspaceTab::Relation(t) = tab
            && let Some(column) = self
                .relation_result()
                .and_then(|r| r.columns.get(t.grid.selected_column))
            && let Some(fingerprint) = row_fingerprint(t, t.grid.selected_row)
        {
            origin.relation = Some(Box::new(crate::model::navigation::RelationPosition {
                page: t.pagination.offset,
                revision: t.data_revision,
                edit_revision: t.edit.as_ref().map_or(0, |e| e.display_revision),
                row: t.grid.selected_row,
                column: column.name.clone(),
                row_offset: t.grid.row_offset,
                column_offset: t.grid.column_offset,
                fingerprint,
            }));
        }
        origin
    }

    pub(super) fn restore_related_position(
        &mut self,
        position: &crate::model::navigation::RelationPosition,
    ) {
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab) else {
            return;
        };
        self.focus = Focus::Results;
        tab.view = RelationView::Data;
        if let RelationLoad::Ready(snapshot) = &tab.data
            && !relation_has_pending_edits(tab)
            && let Some(result) = snapshot.value.result.result_sets.last()
            && let Some(column) = result
                .columns
                .iter()
                .position(|c| c.name == position.column)
        {
            let unchanged = tab.pagination.offset == position.page
                && tab.data_revision == position.revision
                && tab.edit.as_ref().map_or(0, |e| e.display_revision) == position.edit_revision;
            let row =
                if unchanged && row_fingerprint(tab, position.row) == Some(position.fingerprint) {
                    Some(position.row)
                } else {
                    // A reordered page may still contain the same row. Only restore
                    // a unique match, never an ordinal from a different snapshot.
                    let count = tab
                        .edit
                        .as_ref()
                        .map_or(result.rows.len(), |e| e.rows.len());
                    let mut hits = (0..count)
                        .filter(|&i| row_fingerprint(tab, i) == Some(position.fingerprint));
                    hits.next().filter(|_| hits.next().is_none())
                };
            if let Some(row) = row {
                tab.grid.selected_row = row;
                tab.grid.selected_column = column;
                tab.grid.row_offset = position.row_offset.min(row);
                tab.grid.column_offset = position.column_offset.min(column);
                return;
            }
        }
        self.notify_warning(
            "Navigation",
            "Original row changed or is no longer on this page. Kept the current position",
        );
    }
}
