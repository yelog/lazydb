use std::{collections::HashSet, panic::AssertUnwindSafe, sync::Arc, time::Duration};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use futures_util::FutureExt;
use lazydb::{
    action::{Action, CatalogSearchOwner},
    app::App,
    db::{DatabaseConnection, transaction::RelationMutationCategory, value::CellValue},
    input::keymap::Keymap,
    model::{
        omni::OmniItemId,
        relation::RelationSnapshot,
        relation_edit::RelationGridMode,
        tab::WorkspaceTab,
        transaction::TransactionExitChoice,
        workspace::{Focus, Overlay},
    },
    persistence::{profiles::ProfileStore, secrets::NativeSecretStore},
    profile::{CatalogScope, DatabaseKind, import_connection_url},
    runtime::Runtime,
};
use tokio::{sync::mpsc, time::timeout};
use uuid::Uuid;

struct Console {
    app: App,
    keys: Keymap,
    runtime: Runtime,
    events: mpsc::UnboundedReceiver<Action>,
}

impl Console {
    fn dispatch(&mut self, action: Action) {
        for command in self.app.update(action) {
            self.runtime.dispatch(command);
        }
    }

    async fn until(&mut self, expected: &str, done: impl Fn(&Action) -> bool) {
        timeout(Duration::from_secs(15), async {
            loop {
                let event = self.events.recv().await.expect("runtime event");
                let reached = done(&event);
                if !reached {
                    match &event {
                        Action::ConnectionFailed { message, .. }
                        | Action::CatalogSearchFailed {
                            owner: CatalogSearchOwner::Omni,
                            message,
                            ..
                        }
                        | Action::RelationFailed { message, .. }
                        | Action::QueryFailed { message, .. }
                        | Action::QueryPageFailed { message, .. }
                        | Action::DerivedQueryPageFailed { message, .. }
                        | Action::RelationTransactionStartFailed { message, .. }
                        | Action::RelationMutationFailed { message, .. }
                        | Action::RelationCommitFailed { message, .. }
                        | Action::RelationRollbackFailed { message, .. } => {
                            panic!("{expected}: {message}")
                        }
                        _ => {}
                    }
                }
                self.dispatch(event);
                if reached {
                    break;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("Timed out waiting for {expected}"));
    }

    fn press(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        let action = self
            .keys
            .map(KeyEvent::new(code, modifiers), &self.app)
            .unwrap_or_else(|| panic!("Unmapped {modifiers:?} {code:?}"));
        self.dispatch(action);
    }

    fn edit(&mut self, column: usize, text: &str) {
        self.app.active_console_mut().grid.selected_column = column;
        self.press(KeyCode::Char('e'), KeyModifiers::NONE);
        assert!(matches!(
            self.app
                .active_console()
                .result_edit
                .as_ref()
                .unwrap()
                .edit
                .mode,
            RelationGridMode::EditCell(_)
        ));
        self.press(KeyCode::End, KeyModifiers::NONE);
        self.press(KeyCode::Char('u'), KeyModifiers::CONTROL);
        for ch in text.chars() {
            self.press(KeyCode::Char(ch), KeyModifiers::NONE);
        }
        self.press(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            self.app
                .active_console()
                .result_edit
                .as_ref()
                .unwrap()
                .edit
                .mode,
            RelationGridMode::Browse
        ));
    }

    fn commit(&mut self) {
        self.press(KeyCode::Char('s'), KeyModifiers::CONTROL);
        let Some(Overlay::RelationTransactionConfirm(review)) = &self.app.overlay else {
            panic!("Ctrl-S should open result review");
        };
        assert_eq!(review.sql.matches("UPDATE ").count(), 2);
        assert!(review.sql.contains(r#""jobs" SET "title""#));
        assert!(review.sql.contains(r#""config" SET "body""#));
        self.press(KeyCode::Left, KeyModifiers::NONE);
        self.press(KeyCode::Left, KeyModifiers::NONE);
        self.press(KeyCode::Enter, KeyModifiers::NONE);
    }
}

#[tokio::test]
async fn postgres_console_commits_joined_cells_and_rolls_back_the_batch_on_conflict() {
    let Ok(url) = std::env::var("LAZYDB_TEST_POSTGRES_URL") else {
        eprintln!("skipping PostgreSQL console edits: LAZYDB_TEST_POSTGRES_URL is not set");
        return;
    };
    let imported = import_connection_url(&url, Some("result-edit")).unwrap();
    let observer =
        DatabaseConnection::connect(&imported.profile, imported.transient_password.as_ref())
            .await
            .unwrap();
    let database = observer.probe().await.unwrap().database;
    let schema = format!("lazydb_result_{}", Uuid::new_v4().simple());
    let mut profile = imported.profile;
    let id = profile.id;
    profile.catalog_scope =
        CatalogScope::for_profile(DatabaseKind::Postgres, &database, Some(&schema));
    profile.database = Some(database.clone());
    profile.default_schema = Some(schema.clone());
    let temp = tempfile::TempDir::new().unwrap();
    let (tx, events) = mpsc::unbounded_channel();
    let mut console = Console {
        app: App::new(vec![profile.clone()]),
        keys: Keymap::default(),
        runtime: Runtime::new(
            vec![profile],
            HashSet::new(),
            imported
                .transient_password
                .into_iter()
                .map(|password| (id, password))
                .collect(),
            None,
            ProfileStore::new(temp.path().join("connections.toml")),
            Arc::new(NativeSecretStore),
            tx,
        ),
        events,
    };

    observer
        .execute(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let result = AssertUnwindSafe(edit_joined_cells(&mut console, &observer, &schema, id))
        .catch_unwind()
        .await;
    console.runtime.shutdown().await;
    observer
        .execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
    observer.close().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

async fn edit_joined_cells(
    console: &mut Console,
    observer: &DatabaseConnection,
    schema: &str,
    id: Uuid,
) {
    observer
        .execute(&format!(
            "CREATE TABLE {schema}.config (id CHAR(4) PRIMARY KEY, body TEXT);
             CREATE TABLE {schema}.jobs (id INT PRIMARY KEY, config_id CHAR(4), title TEXT);
             INSERT INTO {schema}.config VALUES ('A101', 'original'), ('A', 'original');
             INSERT INTO {schema}.jobs VALUES (15, 'A101', 'first'), (16, 'A101', 'second');"
        ))
        .await
        .unwrap();
    let sql = format!(
        "SELECT j.id AS job_id, j.title AS label, t.id AS config_id, t.body,
                EXISTS (SELECT 1 FROM {schema}.jobs other
                        WHERE other.id=j.id AND other.title='saved') AS changed
         FROM {schema}.jobs j JOIN {schema}.config t ON j.config_id=t.id ORDER BY j.id"
    );
    console.dispatch(Action::NewConsole);
    assert!(
        console
            .app
            .active_console()
            .execution_target
            .as_ref()
            .is_some_and(
                |target| target.profile_id == id && target.schema.as_deref() == Some(schema)
            )
    );
    console.dispatch(Action::RequestConnect(id));
    console
        .until("connection", |event| {
            matches!(event, Action::ConnectionSucceeded { .. })
        })
        .await;
    console.dispatch(Action::ReplaceEditor(sql.clone()));
    console.dispatch(Action::RunActiveSql);
    console
        .until("query", |event| {
            matches!(event, Action::QueryPageFinished { .. })
        })
        .await;
    console.dispatch(Action::Focus(Focus::Results));
    let session = console
        .app
        .active_console()
        .result_edit
        .as_ref()
        .expect("editable JOIN result");
    assert_eq!(session.editable_column_count(), 2);
    assert!(session.editable_cell(0, 0).is_err());
    assert!(session.editable_cell(0, 4).is_err());
    console.edit(1, "saved");
    console.edit(3, "shared");
    let session = console.app.active_console().result_edit.as_ref().unwrap();
    assert_eq!(
        session.edit.rows[1].current[3],
        CellValue::Text("shared".into())
    );
    assert_eq!(
        observer.execute(&sql).await.unwrap().result_sets[0].rows[0][1].clipboard_text(),
        "first"
    );
    console.commit();
    console
        .until("commit", |event| {
            matches!(event, Action::RelationCommitted { .. })
        })
        .await;
    console
        .until("refresh", |event| {
            matches!(event, Action::QueryPageFinished { .. })
        })
        .await;
    let refreshed = console.app.active_console().outcome.as_ref().unwrap();
    let rows = &refreshed.result_sets[0].rows;
    assert_eq!(rows[0][1].clipboard_text(), "saved");
    assert_eq!(rows[0][4], CellValue::Boolean(true));
    assert_eq!(rows[1][1].clipboard_text(), "second");
    assert!(rows.iter().all(|row| row[3].clipboard_text() == "shared"));
    let other = observer
        .execute(&format!("SELECT body FROM {schema}.config WHERE id = 'A'"))
        .await
        .unwrap();
    assert_eq!(other.result_sets[0].rows[0][0].clipboard_text(), "original");
    assert_eq!(console.app.active_editor_text().unwrap(), sql);

    // Let another session change only the second target. The jobs UPDATE
    // must succeed inside the transaction but leave no trace after rollback.
    console.dispatch(Action::Focus(Focus::Results));
    console.edit(1, "discarded");
    console.edit(3, "conflict");
    observer
        .execute(&format!(
            "UPDATE {schema}.config SET body='external' WHERE id='A101'"
        ))
        .await
        .unwrap();
    console.commit();
    console
        .until("first update", |event| {
            matches!(
                event,
                Action::RelationMutationSucceeded {request, ..}
                    if request.metadata.relation == "jobs"
            )
        })
        .await;
    console
        .until("second update conflict", |event| {
            matches!(
                event,
                Action::RelationMutationFailed {request, diagnostic: Some(diagnostic), ..}
                    if request.metadata.relation == "config"
                        && diagnostic.category == RelationMutationCategory::Conflict
            )
        })
        .await;
    console
        .until("rollback", |event| {
            matches!(event, Action::RelationRolledBack { .. })
        })
        .await;
    let committed = observer.execute(&sql).await.unwrap();
    let row = &committed.result_sets[0].rows[0];
    assert_eq!(row[1].clipboard_text(), "saved");
    assert_eq!(row[3].clipboard_text(), "external");
    assert_eq!(
        console
            .app
            .active_console()
            .result_edit
            .as_ref()
            .unwrap()
            .change_count(),
        2
    );

    console.press(KeyCode::Char('s'), KeyModifiers::CONTROL);
    console.dispatch(Action::ConfirmTransactionExitChoice(
        TransactionExitChoice::Rollback,
    ));
    edit_filtered_table(console, schema).await;
    open_new_table_from_search(console, observer, schema, id).await;
}

async fn open_new_table_from_search(
    console: &mut Console,
    observer: &DatabaseConnection,
    schema: &str,
    profile: Uuid,
) {
    // Create after connecting, so the table cannot be in the initial catalog.
    let name = format!("new_{}", Uuid::new_v4().simple());
    observer
        .execute(&format!(
            "CREATE TABLE {schema}.{name} (id INT PRIMARY KEY);
                          INSERT INTO {schema}.{name} VALUES (42)"
        ))
        .await
        .unwrap();
    console.press(KeyCode::F(2), KeyModifiers::NONE);
    console.dispatch(Action::OmniPaste(name.clone()));
    console
        .until("server search", |event| {
            matches!(
                event,
                Action::CatalogSearchSucceeded {
                    owner: CatalogSearchOwner::Omni,
                    ..
                }
            )
        })
        .await;
    let Some(OmniItemId::Catalog(hit)) = console.app.omni.as_ref().unwrap().selected.clone() else {
        panic!("the server result should be selectable")
    };
    assert!(
        console.app.explorer.normalized.profiles[&profile]
            .catalog
            .get(&hit)
            .is_none()
    );
    console.press(KeyCode::Enter, KeyModifiers::NONE);
    console.until("open server result", |event| matches!(event,
        Action::RelationSucceeded {request, snapshot}
            if request.relation.object_id == hit && matches!(snapshot.as_ref(), RelationSnapshot::Preview(_))
    )).await;
    let WorkspaceTab::Relation(tab) = &console.app.tabs[console.app.active_tab] else {
        panic!("expected the table tab")
    };
    assert_eq!(tab.descriptor.qualified_name.object, name);
    assert_eq!(tab.pagination.visible_rows, 1);
}

async fn edit_filtered_table(console: &mut Console, schema: &str) {
    let sql = format!("SELECT id AS task, title AS label FROM {schema}.jobs ORDER BY id");
    console.dispatch(Action::ReplaceEditor(sql.clone()));
    console.dispatch(Action::RunActiveSql);
    console
        .until("single table", |event| {
            matches!(event, Action::QueryPageFinished { .. })
        })
        .await;
    console.dispatch(Action::Focus(Focus::Results));
    let tab = console.app.active_console_mut();
    assert_eq!(tab.result_edit.as_ref().unwrap().editable_column_count(), 1);
    tab.query.where_input.set("task = 16");
    tab.query.order_by_input.set("label DESC");
    console.dispatch(Action::SubmitDataQuery);
    console
        .until("filtered result", |event| {
            matches!(event, Action::DerivedQueryPageFinished { .. })
        })
        .await;
    console.app.active_console_mut().grid.selected_column = 1;
    console.press(KeyCode::Backspace, KeyModifiers::NONE);
    console.press(KeyCode::Char('u'), KeyModifiers::NONE);
    let session = console.app.active_console().result_edit.as_ref().unwrap();
    assert_eq!(session.change_count(), 0);
    assert_eq!(session.edit.rows[0].current[1].clipboard_text(), "second");
    console.press(KeyCode::Char('r'), KeyModifiers::CONTROL);
    console.press(KeyCode::Char('s'), KeyModifiers::CONTROL);
    let Some(Overlay::RelationTransactionConfirm(review)) = &console.app.overlay else {
        panic!("expected a NULL update");
    };
    assert!(review.sql.contains(r#""title" = NULL"#));
    console.dispatch(Action::ConfirmTransactionExitChoice(
        TransactionExitChoice::Commit,
    ));
    console
        .until("filtered refresh", |event| {
            matches!(event, Action::DerivedQueryPageFinished { .. })
        })
        .await;
    let tab = console.app.active_console_mut();
    let rows = &tab.displayed_result_page().unwrap().0.result_sets[0].rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][1], CellValue::Null);
    tab.query.where_input.set("");
    tab.query.order_by_input.set("");
    console.dispatch(Action::SubmitDataQuery);
    console
        .until("unfiltered refresh", |event| {
            matches!(event, Action::QueryPageFinished { .. })
        })
        .await;
    let tab = console.app.active_console();
    let rows = &tab.displayed_result_page().unwrap().0.result_sets[0].rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][1].clipboard_text(), "saved");
    assert_eq!(rows[1][1], CellValue::Null);
    assert_eq!(console.app.active_editor_text().unwrap(), sql);
}
