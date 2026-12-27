use super::*;
use crate::model::explain::{Event, Output, Request, State, View};
use std::sync::Arc;

impl App {
    fn prepare_explain(&self) -> Result<View, String> {
        let tab = self
            .active_console_opt()
            .ok_or("Open a SQL console first")?;
        let target = tab
            .execution_target
            .clone()
            .ok_or("Choose a target with Space d first")?;
        let profile = self
            .profiles
            .iter()
            .find(|p| p.id == target.profile_id)
            .ok_or("Missing connection")?;
        let dialect = match profile.kind {
            DatabaseKind::Sqlite => SqlDialect::Sqlite,
            DatabaseKind::Postgres => SqlDialect::Postgres,
            _ => return Err("Estimated plans are available for SQLite and PostgreSQL".into()),
        };
        if tab.has_result_changes()
            || tab.transaction_state != TransactionState::Idle
            || tab.transaction_mode != TransactionMode::Auto
        {
            return Err(
                "Finish result edits and leave manual transactions before explaining SQL".into(),
            );
        }
        let connection = self
            .sessions
            .get(&target)
            .map(|s| s.identity)
            .or_else(|| {
                (self.connection.target.as_ref() == Some(&target))
                    .then(|| self.connection.active_identity())
                    .flatten()
            })
            .ok_or("Connect the console target first")?;
        let scope = self
            .editor
            .current_scope(tab.id, dialect)
            .ok()
            .flatten()
            .ok_or("Select a single SQL statement")?;
        if !matches!(scope.source, ScopeSource::Contiguous(_)) {
            return Err("Select a contiguous SQL statement".into());
        }
        sql::explain::statement(&scope.sql, dialect)?;
        let mut draft = sql::ExecutionDraft::new(
            tab.id,
            tab.generation,
            connection,
            target,
            tab.transaction_generation,
            self.editor.revision(tab.id).unwrap_or_default(),
            scope.kind,
            scope.source,
            scope.sql,
            dialect,
            tab.transaction_mode,
            tab.transaction_state,
        );
        draft.history_mode = crate::config::SqlHistoryMode::Off;
        let context = self
            .execution_context(&draft)
            .ok_or("Missing execution context")?;
        let state = if draft
            .requires_confirmation(self.confirmation_policy == ConfirmationPolicy::Always)
        {
            State::Review { accept: false }
        } else {
            State::Waiting
        };
        Ok(View {
            context,
            state,
            request: Request {
                id: Uuid::new_v4(),
                draft,
                cancel: Default::default(),
            },
            raw: false,
            offset: 0,
        })
    }

    fn validate_plan(&self, view: &View) -> Result<(), String> {
        let draft = &view.request.draft;
        self.validate_draft(draft)?;
        if self
            .active_console_opt()
            .is_none_or(|t| t.id != draft.console_id || t.has_result_changes())
            || self.execution_context(draft).as_ref() != Some(&view.context)
            || view
                .context
                .bound_connection
                .is_some_and(|c| c != draft.connection)
            || !self.scope_matches(draft)
        {
            return Err("SQL selection or target changed. Request a new plan".into());
        }
        Ok(())
    }

    pub(super) fn explain(&mut self, event: Event) -> Vec<Command> {
        let mut start = false;
        let mut view = if matches!(event, Event::Open) {
            if self.overlay.is_some() || self.omni.is_some() {
                return vec![];
            }
            match self.prepare_explain() {
                Ok(v) => {
                    start = matches!(v.state, State::Waiting);
                    Box::new(v)
                }
                Err(message) => {
                    self.notify_warning("Explain", message);
                    return vec![];
                }
            }
        } else {
            if !matches!(self.overlay, Some(Overlay::Explain(_))) {
                return vec![];
            }
            let Some(Overlay::Explain(v)) = self.overlay.take() else {
                unreachable!()
            };
            v
        };
        match event {
            Event::Back => {
                view.request.cancel.cancel();
                return vec![];
            }
            Event::Accept if matches!(view.state, State::Review { accept: false }) => return vec![],
            Event::Accept if matches!(view.state, State::Review { accept: true }) => {
                start = true;
                view.state = State::Waiting;
                view.offset = 0;
            }
            Event::Toggle => match &mut view.state {
                State::Review { accept } => *accept = !*accept,
                State::Loaded(data) if data.plan.is_some() => {
                    view.raw = !view.raw;
                    view.offset = 0;
                }
                _ => {}
            },
            Event::Scroll { delta, width } => {
                let count = crate::ui::explain::line_count(&view, width);
                view.offset = view
                    .offset
                    .min(count.saturating_sub(1))
                    .saturating_add_signed(delta as isize)
                    .min(count.saturating_sub(1));
            }
            Event::Finished(id, result)
                if id == view.request.id && matches!(view.state, State::Waiting) =>
            {
                let draft = &view.request.draft;
                view.state = match self.validate_plan(&view).and(result) {
                    Err(msg) => State::Error(msg),
                    Ok(outcome) => {
                        if let [set] = outcome.result_sets.as_slice()
                            && !set.rows.is_empty()
                        {
                            let plan = if !outcome.stats.truncated {
                                let sql = sql::explain::statement(&draft.sql, draft.dialect)
                                    .unwrap_or_default();
                                crate::ui::query_plan::Plan::detect(draft.dialect, &sql, set, None)
                            } else {
                                None
                            };
                            view.raw = plan.is_none();
                            State::Loaded(Arc::new(Output {
                                truncated: outcome.stats.truncated,
                                plan,
                                headings: set.columns.iter().map(|c| c.name.clone()).collect(),
                                rows: set
                                    .rows
                                    .iter()
                                    .map(|r| r.iter().map(|c| c.clipboard_text()).collect())
                                    .collect(),
                            }))
                        } else {
                            State::Error("No query plan returned".into())
                        }
                    }
                }
            }
            _ => {}
        }
        if let Err(message) = self.validate_plan(&view) {
            view.request.cancel.cancel();
            self.notify_warning("Explain", message);
            return vec![];
        }
        let commands = if start {
            vec![Command::Explain(Box::new(view.request.clone()))]
        } else {
            vec![]
        };
        self.overlay = Some(Overlay::Explain(view));
        commands
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::tests::connected_query_app,
        db::{
            DatabaseConnection,
            query::{ColumnMeta, QueryOutcome, QueryStats, ResultSet},
            value::CellValue,
        },
        profile::import_connection_url,
    };
    fn results() -> App {
        let (mut app, tab_id, generation) = connected_query_app("SELECT 42 LIMIT 20");
        let connection = app.connection.active_identity().unwrap();
        app.update(Action::QueryFinished {
            tab_id,
            generation,
            connection,
            outcome: outcome("id", "42"),
        });
        app.confirmation_policy = ConfirmationPolicy::RiskyOnly;
        app.focus = Focus::Editor;
        app
    }
    fn outcome(name: &str, value: &str) -> QueryOutcome {
        QueryOutcome {
            result_sets: vec![ResultSet {
                columns: vec![ColumnMeta {
                    name: name.into(),
                    type_name: "text".into(),
                }],
                rows: vec![vec![CellValue::Text(value.into())]],
                affected_rows: 0,
            }],
            stats: QueryStats::new(std::time::Duration::ZERO, std::time::Duration::ZERO, 1),
        }
    }
    #[test]
    fn explain_command_keeps_successful_result_and_does_not_record_or_run_sql() {
        let mut app = results();
        let snapshot = app.active_console().outcome.clone();
        let revision = app.active_editor_revision();
        app.update(Action::OpenOmni);
        app.update(Action::OmniPaste(">Explain Current SQL".into()));
        let cmds = app.update(Action::OmniConfirm);
        let [Command::Explain(req)] = cmds.as_slice() else {
            panic!("unexpected commands {cmds:?} / {:?}", app.overlay)
        };
        assert_eq!(req.draft.history_mode, crate::config::SqlHistoryMode::Off);
        assert_eq!(req.draft.sql, "SELECT 42 LIMIT 20");
        let value = outcome("QUERY PLAN", "Result  (cost=0.00..0.01 rows=1 width=4)");
        assert!(
            app.update(Action::Explain(Event::Finished(
                req.id,
                Ok(Box::new(value))
            )))
            .is_empty()
        );
        assert!(
            matches!(&app.overlay,Some(Overlay::Explain(v)) if !v.raw && matches!(v.state,State::Loaded(_)))
        );
        app.update(Action::Explain(Event::Toggle));
        assert!(matches!(&app.overlay,Some(Overlay::Explain(v)) if v.raw));
        app.update(Action::Explain(Event::Scroll {
            delta: 8,
            width: 40,
        }));
        assert!(matches!(&app.overlay,Some(Overlay::Explain(v)) if v.offset >= 2));
        app.update(Action::Explain(Event::Back));
        assert!(app.overlay.is_none());
        assert_eq!(app.active_console().outcome, snapshot);
        assert_eq!(app.active_editor_revision(), revision);
    }
    #[test]
    fn explain_confirmation_is_cancel_first_revalidates_and_rejects_late_responses() {
        let mut app = results();
        app.confirmation_policy = ConfirmationPolicy::Always;
        assert!(app.update(Action::Explain(Event::Open)).is_empty());
        assert!(
            matches!(&app.overlay,Some(Overlay::Explain(v)) if matches!(v.state,State::Review{accept:false}))
        );
        assert!(app.update(Action::Explain(Event::Accept)).is_empty());
        assert!(app.overlay.is_none());
        app.update(Action::Explain(Event::Open));
        app.update(Action::Explain(Event::Toggle));
        app.profiles[0].read_only = !app.profiles[0].read_only;
        assert!(app.update(Action::Explain(Event::Accept)).is_empty());
        assert!(app.overlay.is_none());
        app.update(Action::Explain(Event::Open));
        app.update(Action::Explain(Event::Toggle));
        let cmds = app.update(Action::Explain(Event::Accept));
        let [Command::Explain(req)] = cmds.as_slice() else {
            panic!("no plan request")
        };
        app.update(Action::Explain(Event::Back));
        assert!(req.cancel.is_cancelled());
        app.update(Action::Explain(Event::Finished(req.id, Err("late".into()))));
        assert!(app.overlay.is_none());
        app.active_console_mut().transaction_state = TransactionState::Active;
        assert!(app.update(Action::Explain(Event::Open)).is_empty());
        assert!(app.overlay.is_none());
    }
    #[tokio::test]
    async fn sqlite_file_uses_only_estimates_and_honors_index_changes() {
        let dir = tempfile::tempdir().unwrap();
        let profile = import_connection_url(
            &format!("sqlite://{}", dir.path().join("plan.db").display()),
            None,
        )
        .unwrap()
        .profile;
        let db = DatabaseConnection::connect(&profile, None).await.unwrap();
        db.execute("CREATE TABLE orders(id INTEGER PRIMARY KEY, customer_id INTEGER)")
            .await
            .unwrap();
        let DatabaseConnection::Sqlite(adapter) = &db else {
            unreachable!()
        };
        let stmt = sql::explain::statement(
            "SELECT id FROM orders WHERE customer_id=42 LIMIT 20",
            SqlDialect::Sqlite,
        )
        .unwrap();
        for (i, expected) in ["SCAN orders", "idx_orders_customer"]
            .into_iter()
            .enumerate()
        {
            if i != 0 {
                db.execute("CREATE INDEX idx_orders_customer ON orders(customer_id)")
                    .await
                    .unwrap();
            }
            let o = adapter.estimate(&stmt, &Default::default()).await.unwrap();
            let set = &o.result_sets[0];
            assert!(set.rows[0][3].clipboard_text().contains(expected));
            assert!(
                crate::ui::query_plan::Plan::detect(SqlDialect::Sqlite, &stmt, set, None).is_some()
            );
        }
    }
    #[tokio::test]
    async fn memory_plan_keeps_the_same_schema_and_restores_query_only_after_failure() {
        let profile = import_connection_url("sqlite://:memory:", None)
            .unwrap()
            .profile;
        let db = DatabaseConnection::connect(&profile, None).await.unwrap();
        db.execute("CREATE TABLE items(id INTEGER)").await.unwrap();
        let DatabaseConnection::Sqlite(adapter) = &db else {
            unreachable!()
        };
        let cancel = Default::default();
        adapter
            .estimate("EXPLAIN QUERY PLAN SELECT * FROM items", &cancel)
            .await
            .unwrap();
        assert!(
            adapter
                .estimate("EXPLAIN QUERY PLAN SELECT * FROM missing", &cancel)
                .await
                .is_err()
        );
        assert!(
            adapter
                .estimate("EXPLAIN QUERY PLAN SELECT 1; DROP TABLE items", &cancel)
                .await
                .is_err()
        );
        db.execute("INSERT INTO items VALUES(1)").await.unwrap();
    }
    #[tokio::test]
    async fn postgres_estimate_preserves_role_and_text_format() {
        let Ok(url) = std::env::var("LAZYDB_TEST_EXPORT_POSTGRES_URL") else {
            return;
        };
        let imported = import_connection_url(&url, None).unwrap();
        let db =
            DatabaseConnection::connect(&imported.profile, imported.transient_password.as_ref())
                .await
                .unwrap();
        let DatabaseConnection::Postgres(adapter) = &db else {
            unreachable!()
        };
        let stmt = sql::explain::statement("SELECT 42 LIMIT 20", SqlDialect::Postgres).unwrap();
        let o = adapter.estimate(&stmt, &Default::default()).await.unwrap();
        assert!(
            crate::ui::query_plan::Plan::detect(
                SqlDialect::Postgres,
                &stmt,
                &o.result_sets[0],
                None
            )
            .is_some()
        );
        db.execute("CREATE TEMP TABLE pg_class (id INTEGER)")
            .await
            .unwrap();
        let shadow =
            sql::explain::statement("SELECT * FROM pg_class", SqlDialect::Postgres).unwrap();
        let error = adapter
            .estimate(&shadow, &Default::default())
            .await
            .unwrap_err();
        assert!(error.contains("TEMP schema"), "{error}");
    }
}
