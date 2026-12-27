use super::*;

impl App {
    fn temporary_documents(&self, intent: DeferredIntent) -> Vec<(Uuid, u64)> {
        self.sql_editors
            .iter()
            .filter(|record| {
                record.temporary
                    && match intent {
                        DeferredIntent::Quit | DeferredIntent::Restart => true,
                        DeferredIntent::CloseTab(id) => record.id == id,
                        DeferredIntent::CloseOtherTabs(keep) => record.id != keep,
                        _ => false,
                    }
            })
            .filter(|r| !self.editor_text(r.id).is_ok_and(|text| text.is_empty()))
            .map(|r| (r.id, self.editor.revision(r.id).unwrap_or_default()))
            .collect()
    }

    pub(super) fn guard_temporary_drafts(&mut self, intent: DeferredIntent) -> bool {
        if matches!(self.overlay, Some(Overlay::TemporaryClose { .. })) {
            return true;
        }
        let documents = self.temporary_documents(intent);
        if documents.is_empty() {
            return false;
        }
        self.overlay = Some(Overlay::TemporaryClose {
            intent,
            documents,
            preview: false,
            saving: None,
        });
        true
    }

    pub(super) fn resolve_temporary_close(&mut self, action: Action) -> Vec<Command> {
        let Some(Overlay::TemporaryClose { saving: None, .. }) = &self.overlay else {
            return vec![];
        };
        let Some(Overlay::TemporaryClose {
            intent,
            documents,
            preview,
            ..
        }) = self.overlay.take()
        else {
            return vec![];
        };
        if action == Action::CancelTemporaryClose
            || documents != self.temporary_documents(intent)
            || self.review_before_leaving(intent)
        {
            return vec![];
        }
        if action == Action::DiscardTemporary && !preview {
            return self.finish_reviewed_leave(intent);
        }
        let mut saving = None;
        let mut commands = vec![];
        if preview && action == Action::SaveTemporaryCopy {
            if self.workspace_status.sql_issue.is_some()
                || self.pending_workspace_recovery.is_some()
            {
                self.notify_warning(
                    "TEMP",
                    "Workspace unavailable. TEMP kept open. Retry workspace recovery first.",
                );
                return vec![];
            }
            let Ok(texts) = documents
                .iter()
                .map(|(id, _)| self.editor_text(*id))
                .collect::<Result<Vec<_>, _>>()
            else {
                self.notify_error("TEMP", "Cannot read the temporary draft. TEMP kept open.");
                return vec![];
            };
            // The save queue coalesces revisions, so subsequent snapshots must
            // also contain the explicitly approved copies until acknowledged.
            let copies = texts
                .into_iter()
                .map(|sql| self.create_sql_editor_with_text(self.next_console_name(), None, &sql))
                .collect();
            commands.push(self.persist_workspace_command());
            saving = Some((self.workspace_save.current_revision, copies));
        }
        self.overlay = Some(Overlay::TemporaryClose {
            intent,
            documents,
            preview: true,
            saving,
        });
        commands
    }

    pub(super) fn finish_temporary_copy(&mut self, revision: u64, sql_saved: bool) -> Vec<Command> {
        let Some(Overlay::TemporaryClose {
            saving: Some((requested, _)),
            ..
        }) = &self.overlay
        else {
            return vec![];
        };
        if revision < *requested {
            return vec![];
        }
        let Some(Overlay::TemporaryClose {
            intent,
            documents,
            saving: Some((_, copies)),
            ..
        }) = self.overlay.take()
        else {
            return vec![];
        };
        if !sql_saved || self.workspace_status.sql_issue.is_some() {
            for copy in copies {
                self.forget_temporary_session(copy);
                self.tabs.retain(|t| t.id() != copy);
            }
            self.notify_warning("TEMP", "Ordinary save not confirmed. TEMP kept open.");
            return vec![];
        }
        if !self.workspace_save.is_acknowledged(revision) {
            // SQL committed before MongoDB failed. Removing these copies
            // would turn the next autosave into an unintended deletion.
            self.notify_warning(
                "TEMP",
                "Ordinary SQL copies saved. MongoDB save failed. TEMP kept open.",
            );
            return vec![];
        }
        if documents != self.temporary_documents(intent) || self.review_before_leaving(intent) {
            return vec![];
        }
        self.finish_reviewed_leave(intent)
    }

    // Remove all in-memory projections without ever requesting file deletion.
    pub(super) fn forget_temporary_session(&mut self, id: Uuid) {
        if let Some(tab) = self
            .tabs
            .iter()
            .find(|tab| tab.id() == id)
            .and_then(WorkspaceTab::as_console)
        {
            self.editor.close_console(tab.output_editor_id);
        }
        self.editor.close_console(id);
        self.sql_editors.retain(|record| record.id != id);
        for workspace in self.workspaces.values_mut() {
            workspace.sql_editors.retain(|record| record.id != id);
            workspace.sql.retain(|(editor, _)| *editor != id);
            workspace.tabs.retain(|tab| tab.id() != id);
            if workspace.active_tab_id == Some(id) {
                workspace.active_tab_id = workspace.tabs.first().map(WorkspaceTab::id);
            }
        }
        for interaction in self.suspended_interactions.values_mut() {
            if interaction.tab_id == Some(id) {
                interaction.tab_id = None;
            }
        }
        self.pending_executions.remove(&id);
        if self
            .pending_editor_target_switch
            .is_some_and(|(owner, _, _)| owner == id)
        {
            self.pending_editor_target_switch = None;
        }
        if self
            .pending_return_location
            .as_ref()
            .is_some_and(|loc| loc.tab_id == id)
        {
            self.pending_return_location = None;
        }
        self.navigation_history.forget(id);
        if self.sql_editor_list.selected_id == Some(id) {
            self.sql_editor_list = Default::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvim_delivery_is_temporary_unbound_and_does_not_replace_or_execute() {
        let (mut app, original, _) = crate::app::tests::connected_query_app("SELECT 42 LIMIT 20");
        assert!(app.active_console().query_running());
        let id = app.active_console().id;
        assert_eq!(id, original);
        let count = app.tabs.len();
        app.update(Action::OpenOmni);
        assert!(!app.accept_editor_draft("SELECT 'blocked'", None));
        app.update(Action::OmniCancel);
        assert!(app.accept_editor_draft("SELECT '中文';\nSELECT 2;", Some("orders.sql")));
        let temp = app.active_console();
        assert!(
            app.sql_editors
                .iter()
                .any(|r| r.id == temp.id && r.name.ends_with("orders.sql"))
        );
        assert!(app.is_temporary_console(temp.id));
        assert_eq!(app.tabs.len(), count + 1);
        assert!(
            temp.execution_target.is_none()
                && temp.last_execution.is_none()
                && !temp.query_running()
        );
        assert_eq!(app.editor_text(id).unwrap(), "SELECT 42 LIMIT 20");
        assert_eq!(
            app.active_editor_text().unwrap(),
            "SELECT '中文';\nSELECT 2;"
        );
        assert!(app.accept_editor_draft("SELECT 3;", Some("../not-a-filename")));
        assert!(
            !app.sql_editors
                .iter()
                .any(|r| r.name.contains("not-a-filename"))
        );
    }
}
