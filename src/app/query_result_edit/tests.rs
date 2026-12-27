use super::*;
use crate::{
    app::tests::connected_query_app,
    db::{
        catalog::CatalogId,
        mutation::{MetadataFingerprint, RelationMutation},
        query::{
            QueryEditColumn, QueryEditMetadata, QueryEditTable, QueryOutcome, QueryStats, ResultSet,
        },
    },
};
use std::time::Duration;

const SOURCE: &str = "SELECT id AS task_id, name, cost, upper(name) AS label FROM tasks";

fn outcome(profile_id: Uuid) -> QueryOutcome {
    let mut stats = QueryStats::new(Duration::ZERO, Duration::ZERO, 1);
    let columns = [
        ("task_id", "INT4"),
        ("name", "TEXT"),
        ("cost", "NUMERIC"),
        ("label", "TEXT"),
    ];
    stats.edit = Some(Box::new(QueryEditMetadata {
        tables: vec![QueryEditTable {
            relation: CatalogId::new(
                profile_id,
                CatalogKind::Table,
                ["kms", "public", "tasks", "431"],
            ),
            metadata: MetadataFingerprint {
                relation: "tasks".into(),
                columns: vec![
                    ("id".into(), "integer".into(), false),
                    ("cost".into(), "numeric".into(), true),
                    ("name".into(), "text".into(), false),
                ],
                primary_key: vec!["id".into()],
            },
            key_columns: vec![0],
        }],
        columns: vec![
            Some(QueryEditColumn {
                table: 0,
                column: 0,
                editable: false,
            }),
            Some(QueryEditColumn {
                table: 0,
                column: 2,
                editable: true,
            }),
            Some(QueryEditColumn {
                table: 0,
                column: 1,
                editable: true,
            }),
            None,
        ],
    }));
    QueryOutcome {
        stats,
        result_sets: vec![ResultSet {
            columns: columns
                .into_iter()
                .map(|(name, kind)| ColumnMeta {
                    name: name.into(),
                    type_name: kind.into(),
                })
                .collect(),
            rows: vec![vec![
                CellValue::Integer(7),
                CellValue::Text("task".into()),
                CellValue::Null,
                CellValue::Text("TASK".into()),
            ]],
            affected_rows: 0,
        }],
    }
}

fn editable() -> App {
    let (mut app, tab_id, generation) = connected_query_app(SOURCE);
    let connection = app.connection.active_identity().unwrap();
    app.update(Action::QueryPageFinished {
        tab_id,
        generation,
        connection,
        outcome: outcome(connection.profile_id),
        pagination: ResultPagination::from_page(PageRequest::at(PageSize::Ten, 20), 1),
    });
    app.focus = Focus::Results;
    app.active_console_mut().grid.selected_column = 1;
    assert!(app.active_console().result_edit.is_some());
    app
}

fn stage(app: &mut App) {
    for action in [
        Action::RelationEditCell,
        Action::RelationEditInsert('!'),
        Action::RelationEditConfirm,
    ] {
        assert!(app.update(action).is_empty());
    }
    assert!(app.active_console().has_result_changes());
}

fn commit(app: &mut App) -> RelationMutationRequest {
    app.update(Action::OpenTransactionControl);
    let Some(Overlay::RelationTransactionConfirm(review)) = &app.overlay else {
        panic!("review missing")
    };
    assert!(review.sql.contains("\"public\".\"tasks\""));
    let commands = app.update(Action::ConfirmTransactionExitChoice(
        TransactionExitChoice::Commit,
    ));
    let [Command::RelationMutation { request }] = commands.as_slice() else {
        panic!("expected one update")
    };
    request.clone()
}

fn finish(app: &mut App, request: RelationMutationRequest) -> Vec<Command> {
    let (tab_id, generation, connection) =
        (request.tab_id, request.edit_generation, request.connection);
    let commands = app.update(Action::RelationMutationSucceeded {
        request,
        result: MutationResult::Updated {
            row: vec![],
            version: None,
        },
    });
    assert!(matches!(
        commands.as_slice(),
        [Command::RelationCommit { .. }]
    ));
    assert_eq!(
        app.active_record_snapshot().unwrap().1.get(0),
        Some(&CellValue::Integer(7))
    );
    app.update(Action::RelationCommitted {
        tab_id,
        generation,
        connection,
    })
}

#[test]
fn draft_uses_projected_values_and_blocks_replacement_until_review() {
    let mut app = editable();
    let id = app.active_console().id;
    stage(&mut app);
    assert!(
        matches!(app.update(Action::CopyGridCell).as_slice(),[Command::WriteClipboard(copy)] if copy.text.contains('!'))
    );
    app.update(Action::RelationUndo);
    assert!(!app.active_console().has_result_changes());
    app.update(Action::RelationRedo);
    for action in [
        Action::RunActiveSql,
        Action::ResultPreviousPage,
        Action::SetResultPageSize(PageSize::OneHundred),
        Action::CycleDataColumnSort(0),
        Action::FocusDataQueryInput(DataQueryInput::Where),
        Action::SetTransactionMode(TransactionMode::Manual),
    ] {
        assert!(app.update(action).is_empty());
        assert!(app.active_console().has_result_changes());
    }
    assert!(app.bind_console_target(id, None).is_empty());
    assert!(app.active_console().execution_target.is_some());
    assert_eq!(app.active_console().transaction_mode, TransactionMode::Auto);
    assert!(app.active_console().query.focus.is_none());
    assert_eq!(app.active_console().query.order_by_input.value(), "");
    app.update(Action::CloseTab(id));
    assert!(matches!(
        app.overlay,
        Some(Overlay::RelationTransactionConfirm(_))
    ));
    app.update(Action::ConfirmTransactionExitChoice(
        TransactionExitChoice::Rollback,
    ));
    assert!(app.tabs.iter().all(|t| t.id() != id));
}

#[test]
fn save_uses_original_primary_key_and_refreshes_the_executed_page() {
    let mut app = editable();
    app.active_console_mut()
        .last_execution
        .as_mut()
        .unwrap()
        .draft
        .history_mode = crate::config::SqlHistoryMode::Off;
    stage(&mut app);
    app.update(Action::ReplaceEditor("SELECT 42".into()));
    let request = commit(&mut app);
    let RelationMutation::UpdateCell(update) = &request.operation else {
        panic!()
    };
    assert_eq!(update.column, 2);
    assert_eq!(update.row.values, [CellValue::Integer(7)]);
    assert_eq!(update.original, CellValue::Text("task".into()));
    assert!(app.update(Action::RunActiveSql).is_empty());
    let commands = finish(&mut app, request);
    assert!(
        matches!(commands.as_slice(), [Command::RunQueryPage {history_mode: crate::config::SqlHistoryMode::Off, source_sql, page, ..}]
        if source_sql == SOURCE && page.offset == 20 && page.size == PageSize::Ten)
    );
    assert!(app.active_console().result_edit.is_none());
    assert!(app.active_console().outcome.is_none());
}

#[test]
fn conflict_rolls_back_and_keeps_draft_but_ignores_stale_replies() {
    let mut app = editable();
    stage(&mut app);
    let request = commit(&mut app);
    let mut stale = request.clone();
    stale.edit_generation += 1;
    assert!(
        app.update(Action::RelationMutationFailed {
            request: stale,
            message: "stale".into(),
            diagnostic: None
        })
        .is_empty()
    );
    let (tab_id, generation, connection) =
        (request.tab_id, request.edit_generation, request.connection);
    let commands = app.update(Action::RelationMutationFailed {
        request,
        message: "conflict".into(),
        diagnostic: None,
    });
    assert!(matches!(
        commands.as_slice(),
        [Command::RelationRollback { .. }]
    ));
    assert!(
        app.update(Action::RelationCommitted {
            tab_id,
            generation,
            connection,
        })
        .is_empty()
    );
    assert_eq!(
        app.active_console().result_write,
        Some(ResultWrite::RollingBack)
    );
    app.update(Action::RelationRolledBack {
        tab_id,
        generation,
        connection,
    });
    assert!(app.active_console().has_result_changes());
    app.update(Action::RelationUndo);
    assert!(!app.active_console().has_result_changes());
}

#[test]
fn unknown_commit_outcome_invalidates_the_page_and_prevents_a_retry() {
    let mut app = editable();
    stage(&mut app);
    let request = commit(&mut app);
    let (tab_id, generation, connection) =
        (request.tab_id, request.edit_generation, request.connection);
    app.update(Action::RelationMutationSucceeded {
        request,
        result: MutationResult::Updated {
            row: vec![],
            version: None,
        },
    });
    assert_eq!(
        app.active_console().result_write,
        Some(ResultWrite::Committing)
    );
    assert!(
        app.update(Action::RelationCommitFailed {
            tab_id,
            generation,
            connection,
            message: "lost connection".into(),
            unknown: true,
        })
        .is_empty()
    );
    assert!(app.active_console().displayed_result_page().is_none());
    assert!(app.active_console().result_edit.is_none());
    assert!(app.update(Action::OpenTransactionControl).is_empty());
    assert!(app.overlay.is_none());
}

#[test]
fn keys_computed_columns_manual_mode_and_stale_connections_never_write() {
    let mut app = editable();
    for column in [0, 3] {
        app.active_console_mut().grid.selected_column = column;
        app.update(Action::RelationEditCell);
        assert!(!app.active_console().has_result_changes());
    }
    app.active_console_mut().grid.selected_column = 1;
    app.active_console_mut().transaction_mode = TransactionMode::Manual;
    app.update(Action::RelationEditCell);
    assert!(!app.active_console().has_result_changes());
    app.active_console_mut().transaction_mode = TransactionMode::Auto;
    stage(&mut app);
    for read_only in [true, false] {
        app.update(Action::OpenTransactionControl);
        app.profiles[0].read_only = read_only;
        if !read_only {
            app.active_console_mut().execution_connection = None;
        }
        assert!(
            app.update(Action::ConfirmTransactionExitChoice(
                TransactionExitChoice::Commit
            ))
            .is_empty()
        );
        assert!(app.active_console().has_result_changes());
    }
}

#[test]
fn filtered_commit_reloads_only_the_displayed_query_then_refetches_base_on_clear() {
    let mut app = editable();
    app.active_console_mut()
        .query
        .where_input
        .set("task_id > 0");
    app.active_console_mut()
        .query
        .order_by_input
        .set("name DESC");
    let query = app.update(Action::SubmitDataQuery);
    let [
        Command::RunDerivedQueryPage {
            tab_id,
            source_generation,
            derived_generation,
            connection,
            target,
            ..
        },
    ] = query.as_slice()
    else {
        panic!("expected derived query")
    };
    let accept = |source, derived| Action::DerivedQueryPageFinished {
        tab_id: *tab_id,
        source_generation: source,
        derived_generation: derived,
        connection: *connection,
        target: target.clone(),
        outcome: outcome(connection.profile_id),
        pagination: ResultPagination::from_page(PageRequest::at(PageSize::Ten, 10), 1),
    };
    app.update(accept(*source_generation, *derived_generation));
    stage(&mut app);
    let request = commit(&mut app);
    let refresh = finish(&mut app, request);
    let [
        Command::RunDerivedQueryPage {
            source_generation,
            derived_generation,
            where_clause,
            order_by_clause,
            page,
            ..
        },
    ] = refresh.as_slice()
    else {
        panic!("expected same derived query")
    };
    assert_eq!(where_clause, "task_id > 0");
    assert_eq!(order_by_clause, "name DESC");
    assert_eq!(page.offset, 10);
    app.update(accept(*source_generation, *derived_generation));
    assert!(app.active_console().result_edit.is_some());
    app.active_console_mut().query.where_input.set("");
    app.active_console_mut().query.order_by_input.set("");
    assert!(
        matches!(app.update(Action::SubmitDataQuery).as_slice(), [Command::RunQueryPage {source_sql,..}] if source_sql==SOURCE)
    );
}

#[test]
fn not_null_is_enforced_and_numeric_keeps_all_digits() {
    let mut app = editable();
    app.update(Action::RelationClearCell);
    assert!(!app.active_console().has_result_changes());
    app.active_console_mut().grid.selected_column = 2;
    app.update(Action::RelationEditCell);
    let value = "12345678901234567890.123456789";
    app.update(Action::RelationEditPaste(value.into()));
    app.update(Action::RelationEditConfirm);
    assert_eq!(
        app.active_record_snapshot().unwrap().1.get(2),
        Some(&CellValue::Text(value.into()))
    );
}
