use std::{fs, sync::Arc};

use super::*;
use crate::profile::import_connection_url;
use sqlx::{Connection, Executor, SqliteConnection};
use tempfile::TempDir;

struct Fixture {
    temp: TempDir,
    store: DataJobStore,
    target: Target,
    db: DatabaseConnection,
}
impl Fixture {
    async fn sqlite(ddl: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("db.sqlite");
        let p = import_connection_url(&format!("sqlite://{}", file.display()), Some("CSV"))
            .unwrap()
            .profile;
        let db = DatabaseConnection::connect(&p, None).await.unwrap();
        db.execute(ddl).await.unwrap();
        let id = CatalogId::new(
            p.id,
            CatalogKind::Table,
            [file.to_str().unwrap(), "main", "items"],
        );
        Self::new(temp, p, db, id)
    }
    fn new(temp: TempDir, p: ConnectionProfile, db: DatabaseConnection, table: CatalogId) -> Self {
        Self {
            store: DataJobStore::new(temp.path().join("jobs")),
            temp,
            target: Target {
                connection: ConnectionIdentity {
                    profile_id: p.id,
                    generation: 17,
                },
                table,
                profile: p,
            },
            db,
        }
    }
    fn input(&self, data: impl AsRef<[u8]>) -> Input {
        let path = self.temp.path().join("private-customers.csv");
        fs::write(&path, data).unwrap();
        Input {
            path,
            options: Options {
                header: true,
                nulls: Nulls::BackslashN,
            },
        }
    }
    fn request(&self, task: Task) -> Request {
        Request {
            id: Uuid::new_v4(),
            policy: WritePolicy::All,
            target: self.target.clone(),
            task,
        }
    }
    async fn task(&self, task: Task) -> Result<ResultPage, String> {
        run(
            self.request(task),
            self.db.clone(),
            self.store.clone(),
            CancellationToken::new(),
            Arc::new(|_, _| {}),
            || async { true },
        )
        .await
    }
    async fn map(&self, data: &str) -> Mapping {
        let ResultPage::Mapping(map) = self.task(Task::Preview(self.input(data))).await.unwrap()
        else {
            panic!()
        };
        map
    }
    async fn plan(&self, data: &str) -> Plan {
        let ResultPage::Confirm(plan) = self
            .task(Task::Validate(self.map(data).await))
            .await
            .unwrap()
        else {
            panic!()
        };
        plan
    }
    async fn observer(&self) -> SqliteConnection {
        SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new()
                .filename(self.target.profile.sqlite_path.as_ref().unwrap()),
        )
        .await
        .unwrap()
    }
    async fn count(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM items")
            .fetch_one(&mut self.observer().await)
            .await
            .unwrap()
    }
}

#[test]
fn quote_bits_bom_crlf_and_strict_encoding() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("a.csv");
    fs::write(
        &path,
        "\u{feff}\\N,\"\\N\",\"\",,NULL,\"a,\"\"b\r\nc\",00042, x \r\n",
    )
    .unwrap();
    for mode in [Nulls::Plain, Nulls::BackslashN, Nulls::Empty] {
        let mut r = Reader::open(&path, None).unwrap();
        let stop = Stop {
            token: CancellationToken::new(),
            start: Instant::now(),
        };
        let opts = Options {
            header: false,
            nulls: mode,
        };
        let row = r.next(opts, &stop).unwrap().unwrap();
        assert_eq!((row.start, row.end), (1, 2));
        assert_eq!(
            row.values[0].as_deref(),
            (mode != Nulls::BackslashN).then_some(r"\N")
        );
        assert_eq!(row.values[1].as_deref(), Some(r"\N"));
        assert_eq!(row.values[2].as_deref(), Some(""));
        assert_eq!(
            row.values[3].as_deref(),
            (mode != Nulls::Empty).then_some("")
        );
        assert_eq!(
            row.values[4..],
            [
                Some("NULL".into()),
                Some("a,\"b\r\nc".into()),
                Some("00042".into()),
                Some(" x ".into())
            ]
        );
        assert!(r.next(opts, &stop).unwrap().is_none());
        assert!(r.finish(&path).unwrap().bom);
    }
    for data in [b"\xff".as_slice(), b"\"a\"b", b"\"a", b"a\0b", b"a\rb"] {
        fs::write(&path, data).unwrap();
        let mut reader = Reader::open(&path, None).unwrap();
        assert!(
            reader
                .next(
                    Options {
                        header: false,
                        nulls: Nulls::Plain
                    },
                    &Stop {
                        token: CancellationToken::new(),
                        start: Instant::now()
                    }
                )
                .is_err()
        );
    }
}

#[test]
fn crlf_counts_towards_the_record_limit() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("limit.csv");
    let field = "a".repeat(256 * 1024);
    let options = Options {
        header: false,
        nulls: Nulls::Plain,
    };
    let stop = Stop {
        token: CancellationToken::new(),
        start: Instant::now(),
    };
    for extra in [0, 1] {
        // Four fields, three commas, and the two-byte CRLF terminator.
        let last = &field[..field.len() - 5 + extra];
        let csv = format!("{field},{field},{field},{last}\r\n");
        assert_eq!(csv.len(), 1024 * 1024 + extra);
        fs::write(&path, csv).unwrap();
        let mut reader = Reader::open(&path, None).unwrap();
        let result = reader.next(options, &stop);
        if extra == 0 {
            assert_eq!(result.unwrap().unwrap().values.len(), 4);
        } else {
            assert!(matches!(result, Err(message) if message.contains("over 1 MiB")));
        }
    }
}

#[tokio::test]
async fn manual_mapping_preflight_and_missing_fields_do_not_write() {
    let f = Fixture::sqlite("CREATE TABLE items(n INTEGER NOT NULL, code TEXT NOT NULL)").await;
    let mut mapping = f.map("n,n,code\n1,2,x").await;
    assert_eq!(mapping.destinations, vec![None, None, Some(1)]);
    assert!(
        f.task(Task::Validate(mapping.clone()))
            .await
            .unwrap_err()
            .contains("Required")
    );
    mapping.destinations[0] = Some(1);
    assert!(
        f.task(Task::Validate(mapping))
            .await
            .unwrap_err()
            .contains("Duplicate")
    );
    let mut input = f.input("not-int,\"a\nb\"\r\n9223372036854775808,\\N\n1,x,y");
    input.options.header = false;
    let ResultPage::Mapping(mut mapping) = f.task(Task::Preview(input)).await.unwrap() else {
        panic!()
    };
    assert_eq!(mapping.destinations, vec![None, None]);
    mapping.destinations = vec![Some(0), Some(1)];
    let ResultPage::Invalid(report) = f.task(Task::Validate(mapping)).await.unwrap() else {
        panic!()
    };
    assert_eq!((report.read, report.errors), (3, 4));
    assert!(report.examples[0].contains("lines 1–2: column 1"));
    assert_eq!(f.count().await, 0);
    assert!(!f.store.directory().exists());
}

#[tokio::test]
async fn sqlite_prepared_insert_omits_defaults_and_generated_columns() {
    let f=Fixture::sqlite("CREATE TABLE items(id INTEGER PRIMARY KEY, code TEXT NOT NULL UNIQUE, n INTEGER NOT NULL, val TEXT, other TEXT DEFAULT 'ok', upper_code TEXT AS (upper(code)))").await;
    let p = f
        .plan("id,code,n,val,upper_code\n42,00002,9223372036854775807,\\N,x\n7,a;--b,-8,\"\\N\",y")
        .await;
    assert_eq!(
        p.mapping.destinations,
        vec![None, Some(1), Some(2), Some(3), None]
    );
    assert_eq!(f.count().await, 0);
    let page = f.task(Task::Append(p.clone())).await.unwrap();
    assert!(
        matches!(
            page,
            ResultPage::Finished {
                committed: Some(2),
                ..
            }
        ),
        "{page:?}"
    );
    let rows: Vec<(i64, String, i64, Option<String>, String, String)> =
        sqlx::query_as("SELECT * FROM items ORDER BY id")
            .fetch_all(&mut f.observer().await)
            .await
            .unwrap();
    assert_eq!(
        rows[0],
        (
            1,
            "00002".into(),
            i64::MAX,
            None,
            "ok".into(),
            "00002".into()
        )
    );
    assert_eq!(rows[1].3.as_deref(), Some(r"\N"));
    assert!(f.task(Task::Append(p.clone())).await.is_err());
    let log = fs::read_to_string(
        f.store
            .directory()
            .join("csv")
            .join(format!("{}.json", p.id)),
    )
    .unwrap();
    assert!(
        log.contains("Committed")
            && !log.contains("private-customers")
            && !log.contains("a;--b")
            && !log.contains("items")
    );
}

#[tokio::test]
async fn sqlite_deferred_fk_and_mid_batch_rejection_rollback() {
    let f=Fixture::sqlite("CREATE TABLE parents(k TEXT PRIMARY KEY); CREATE TABLE items(code TEXT UNIQUE, parent TEXT REFERENCES parents(k) DEFERRABLE INITIALLY DEFERRED)").await;
    for input in ["code\na\nb\na\nc", "code,parent\nx,missing"] {
        let page = f.task(Task::Append(f.plan(input).await)).await.unwrap();
        assert!(
            matches!(
                page,
                ResultPage::Finished {
                    committed: Some(0),
                    ..
                }
            ),
            "{page:?}"
        );
        assert_eq!(f.count().await, 0);
    }
}

#[tokio::test]
async fn file_replacement_drift_access_and_resource_locks_are_rechecked() {
    let f = Fixture::sqlite("CREATE TABLE items(code TEXT UNIQUE)").await;
    let p = f.plan("code\nx").await;
    let file = &p.mapping.input.path;
    fs::rename(file, f.temp.path().join("old")).unwrap();
    fs::write(file, "code\nx").unwrap();
    assert!(matches!(
        f.task(Task::Append(p)).await.unwrap(),
        ResultPage::Finished {
            committed: Some(0),
            ..
        }
    ));
    let p = f.plan("code\nx").await;
    let _lock = f
        .store
        .lock_resource(&f.target.resource().unwrap())
        .unwrap();
    assert!(
        f.task(Task::Append(p.clone()))
            .await
            .unwrap_err()
            .contains("Another")
    );
    drop(_lock);
    let mut denied = f.request(Task::Append(p.clone()));
    denied.policy = WritePolicy::Deny;
    assert!(
        run(
            denied,
            f.db.clone(),
            f.store.clone(),
            CancellationToken::new(),
            Arc::new(|_, _| {}),
            || async { true }
        )
        .await
        .is_err()
    );
    f.observer()
        .await
        .execute("ALTER TABLE items ADD COLUMN tag TEXT DEFAULT 'new'")
        .await
        .unwrap();
    assert!(matches!(
        f.task(Task::Append(p)).await.unwrap(),
        ResultPage::Finished {
            committed: Some(0),
            ..
        }
    ));
    assert_eq!(f.count().await, 0);
}

#[tokio::test]
async fn cancellation_after_128_records_and_second_session_visibility() {
    let f = Fixture::sqlite("CREATE TABLE items(code TEXT)").await;
    let token = CancellationToken::new();
    let cancel = token.clone();
    let p = f.plan(&format!("code\n{}", "x\n".repeat(1000))).await;
    let progress = Arc::new(move |_, n| {
        if n == 128 {
            cancel.cancel();
        }
    });
    let page = run(
        f.request(Task::Append(p)),
        f.db.clone(),
        f.store.clone(),
        token,
        progress,
        || async { true },
    )
    .await
    .unwrap();
    assert!(
        matches!(
            page,
            ResultPage::Finished {
                committed: Some(0),
                report: Report { processed: 128, .. },
                ..
            }
        ),
        "{page:?}"
    );
    let p = f.plan("code\na\nb").await;
    let page = run(
        f.request(Task::Append(p)),
        f.db.clone(),
        f.store.clone(),
        CancellationToken::new(),
        Arc::new(|_, _| {}),
        || async { f.count().await == 0 },
    )
    .await
    .unwrap();
    assert!(matches!(
        page,
        ResultPage::Finished {
            committed: Some(2),
            ..
        }
    ));
    assert_eq!(f.count().await, 2);
}

#[tokio::test]
async fn unacknowledged_commit_is_reported_after_restart_not_replayed() {
    let f = Fixture::sqlite("CREATE TABLE items(code TEXT)").await;
    let mut p = f.plan("code\nx\ny\nz").await;
    let ResultPage::Confirm(stale) = f.task(Task::Validate(p.mapping.clone())).await.unwrap()
    else {
        panic!()
    };
    p.lose_commit_receipt = true;
    let result = f.task(Task::Append(p.clone())).await.unwrap();
    assert!(matches!(
        result,
        ResultPage::Finished {
            committed: None,
            ..
        }
    ));
    let error = f.task(Task::Append(stale)).await.unwrap_err();
    assert!(error.contains("Review a new preview"));
    assert!(f.task(Task::Append(p)).await.is_err());
    assert_eq!(f.map("code\nx").await.unresolved, 3);
    let mut reopened = f.target.clone();
    reopened.profile.id = Uuid::new_v4();
    reopened.table.connection_id = reopened.profile.id;
    reopened.connection.profile_id = reopened.profile.id;
    assert_eq!(journal::unresolved(&f.store, &reopened).unwrap().0, 3);
    reopened.table.native_path[2] = "other".to_owned();
    assert_eq!(journal::unresolved(&f.store, &reopened).unwrap().0, 0);
    assert_eq!(f.count().await, 3);
}

#[tokio::test]
async fn changed_unacknowledged_tasks_with_equal_row_counts_require_a_new_preview() {
    let f = Fixture::sqlite("CREATE TABLE items(code TEXT)").await;
    let first = f.plan("code\nx").await;
    let second = f.plan("code\ny").await;
    let mut journal = journal::Journal::start(&f.store, &first).unwrap();
    journal.save(journal::Status::Committing).unwrap();
    let reviewed = f.plan("code\nz").await;
    assert_eq!(reviewed.mapping.unresolved, 1);
    journal.save(journal::Status::Committed).unwrap();
    journal::Journal::start(&f.store, &second)
        .unwrap()
        .save(journal::Status::Committing)
        .unwrap();
    let error = f.task(Task::Append(reviewed)).await.unwrap_err();
    assert!(error.contains("Review a new preview"));
    assert_eq!(f.count().await, 0);
    let refreshed = f.plan("code\nz").await;
    assert_eq!(refreshed.mapping.unresolved, 1);
    assert!(matches!(
        f.task(Task::Append(refreshed)).await.unwrap(),
        ResultPage::Finished {
            committed: Some(1),
            ..
        }
    ));
}

#[tokio::test]
async fn postgres_ordinary_table_typed_bindings_and_rollback() {
    let Ok(url) = std::env::var("LAZYDB_TEST_POSTGRES_URL") else {
        return;
    };
    let imported = import_connection_url(&url, Some("csv")).unwrap();
    let db = DatabaseConnection::connect(&imported.profile, imported.transient_password.as_ref())
        .await
        .unwrap();
    let name = format!("p2_csv_{}", Uuid::new_v4().simple());
    let mut observer = sqlx::PgConnection::connect(&url).await.unwrap();
    db.execute(&format!(
        "CREATE TABLE public.{name}(
            id bigint GENERATED ALWAYS AS IDENTITY,
            code varchar(24) CONSTRAINT {name}_pk PRIMARY KEY,
            n bigint, small smallint, qty integer, active boolean,
            message text DEFAULT 'ok', computed text GENERATED ALWAYS AS (upper(code)) STORED)"
    ))
    .await
    .unwrap();
    let oid: i64 =
        sqlx::query_scalar("SELECT oid::bigint FROM pg_catalog.pg_class WHERE relname=$1")
            .bind(&name)
            .fetch_one(&mut observer)
            .await
            .unwrap();
    let p = imported.profile;
    let id = CatalogId::new(
        p.id,
        CatalogKind::Table,
        [
            p.database.clone().unwrap(),
            "public".into(),
            name.clone(),
            oid.to_string(),
        ],
    );
    let f = Fixture::new(tempfile::tempdir().unwrap(), p, db, id);
    let plan = f
        .plan(concat!(
            "code,n,small,qty,active\n",
            "0001,9223372036854775807,\\N,\\N,true\n",
            "0002,\\N,-32768,2147483647,false"
        ))
        .await;
    let result = f.task(Task::Append(plan)).await.unwrap();
    let duplicate = f
        .task(Task::Append(f.plan("code\n0003\n0001").await))
        .await
        .unwrap();
    // Dropping a primary key leaves the column NOT NULL. The reviewed key
    // must still be checked before appending a record that now could repeat.
    let reviewed = f.plan("code\n0001").await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE public.{name} DROP CONSTRAINT {name}_pk"
    )))
    .execute(&mut observer)
    .await
    .unwrap();
    let drift = f.task(Task::Append(reviewed)).await.unwrap();
    type PgRow = (
        String,
        Option<i64>,
        Option<i16>,
        Option<i32>,
        bool,
        String,
        String,
    );
    let values: Vec<PgRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT code,n,small,qty,active,message,computed FROM public.{name} ORDER BY id"
    )))
    .fetch_all(&mut observer)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE public.{name}")))
        .execute(&mut observer)
        .await
        .unwrap();
    assert!(
        matches!(
            result,
            ResultPage::Finished {
                committed: Some(2),
                ..
            }
        ),
        "{result:?}"
    );
    assert!(
        matches!(
            duplicate,
            ResultPage::Finished {
                committed: Some(0),
                ..
            }
        ),
        "{duplicate:?}"
    );
    assert!(
        matches!(&drift, ResultPage::Finished { committed: Some(0), message, .. } if message.contains(CHANGED)),
        "{drift:?}"
    );
    assert_eq!(values.len(), 2);
    assert_eq!(
        values[0],
        (
            "0001".into(),
            Some(i64::MAX),
            None,
            None,
            true,
            "ok".into(),
            "0001".into()
        )
    );
    assert_eq!(
        values[1],
        (
            "0002".into(),
            None,
            Some(i16::MIN),
            Some(i32::MAX),
            false,
            "ok".into(),
            "0002".into()
        )
    );
}

#[tokio::test]
async fn csv_tui_production_requires_exact_manual_confirmation_and_rechecks_profile() {
    use crate::{
        action::{Action, Command},
        app::App,
        commands::{CommandAvailability, CommandId},
        input::keymap::{Keymap, map_paste},
        model::{
            execution_target::ExecutionTarget,
            explorer::ExplorerNodeId,
            omni::OmniItemId,
            workspace::{ConnectionStatus, Focus, Overlay},
        },
        profile::Environment,
    };
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};

    let mut f = Fixture::sqlite("CREATE TABLE items(code TEXT)").await;
    f.target.profile.environment = Environment::Production;
    f.target.profile.name = "生产连接".repeat(20);
    let p = f.target.profile.clone();
    let mut app = App::new(vec![p.clone()]);
    app.connection.profile_id = Some(p.id);
    app.connection.generation = f.target.connection.generation;
    app.connection.target = Some(ExecutionTarget::from_profile(&p));
    app.connection.status = ConnectionStatus::Connected;
    app.explorer.normalized.selected = Some(ExplorerNodeId::Catalog(f.target.table.clone()));
    app.focus = Focus::Explorer;
    app.update(Action::OpenOmni);
    app.update(Action::OmniPaste(">Import CSV".into()));
    let item = app.omni.as_ref().unwrap().selected_item().unwrap();
    assert_eq!(item.id, OmniItemId::Command(CommandId::ImportCsv));
    assert_eq!(item.availability, CommandAvailability::Ready);
    app.update(Action::OmniConfirm);
    assert_eq!(app.overlay, Some(Overlay::CsvImport));
    let mut keymap = Keymap::default();
    let press = |app: &mut App, keymap: &mut Keymap, code| {
        let event = KeyEvent::new(code, KeyModifiers::NONE);
        let action = keymap.map(event, app).unwrap();
        app.update(action)
    };
    let path = f.input("code\nx").path;
    for a in map_paste(path.display().to_string(), &app) {
        app.update(a);
    }
    for _ in 0..2 {
        let mut commands = press(&mut app, &mut keymap, KeyCode::Enter);
        let Command::CsvImport(request) = commands.pop().unwrap() else {
            panic!()
        };
        let id = request.id;
        let page = f.task(request.task).await.unwrap();
        app.update(Action::CsvImport(CsvAction::Done(
            Uuid::new_v4(),
            Box::new(Completion(Err("stale".into()))),
        )));
        assert_eq!(app.csv_import.as_ref().unwrap().pending, Some(id));
        app.update(Action::CsvImport(CsvAction::Done(
            id,
            Box::new(Completion(Ok(page))),
        )));
    }
    let form = app.csv_import.as_ref().unwrap();
    assert!(!form.append);
    let word = form.word.clone().unwrap();
    for (w, h) in [(45, 14), (112, 38)] {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &app))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("IMPORT CSV") && text.contains("Production"));
    }
    // The connection name alone is wider than three lines at 45 columns.
    // Both the qualified table and the database must be reachable by paging.
    let mut narrow = Terminal::new(TestBackend::new(45, 14)).unwrap();
    let mut details = String::new();
    for _ in 0..5 {
        narrow.draw(|frame| crate::ui::render(frame, &app)).unwrap();
        let screen = narrow
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(screen.contains("Production"));
        details.extend(
            screen
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '.'),
        );
        press(&mut app, &mut keymap, KeyCode::PageDown);
    }
    assert!(details.contains("main.items") && details.contains("db.sqlite"));
    press(&mut app, &mut keymap, KeyCode::Tab);
    for a in map_paste(word.clone(), &app) {
        app.update(a);
    }
    assert!(press(&mut app, &mut keymap, KeyCode::Enter).is_empty());
    for c in word.chars() {
        press(&mut app, &mut keymap, KeyCode::Char(c));
    }
    let mut repeated = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    repeated.kind = KeyEventKind::Repeat;
    assert!(keymap.map(repeated, &app).is_none());
    app.profiles[0].read_only = true;
    assert!(press(&mut app, &mut keymap, KeyCode::Enter).is_empty());
    assert!(app.csv_import.as_ref().unwrap().done);
    assert_eq!(f.count().await, 0);
}

#[tokio::test]
async fn sqlite_busy_commit_rolls_back_without_an_unknown_outcome() {
    let f = Fixture::sqlite("CREATE TABLE items(code TEXT)").await;
    let mut reader = f.observer().await;
    reader.execute("PRAGMA journal_mode=DELETE").await.unwrap();
    let plan = f.plan("code\nx").await;
    // A shared lock permits BEGIN IMMEDIATE and INSERT but blocks COMMIT.
    reader.execute("BEGIN").await.unwrap();
    reader.execute("SELECT * FROM items").await.unwrap();
    let result = f.task(Task::Append(plan)).await.unwrap();
    reader.execute("ROLLBACK").await.unwrap();
    assert!(
        matches!(&result, ResultPage::Finished {
            committed: Some(0),
            report: Report { processed: 1, .. },
            message,
        } if message.contains("busy") && message.contains("Rolled back")),
        "{result:?}"
    );
    assert_eq!(f.count().await, 0);
    assert_eq!(f.map("code\nx").await.unresolved, 0);
}

#[tokio::test]
async fn sqlite_busy_timeout_and_invalid_target_do_not_start_writing() {
    let f = Fixture::sqlite("CREATE TABLE items(code TEXT)").await;
    let p = f.plan("code\nx").await;
    let mut lock = f.observer().await;
    lock.execute("BEGIN IMMEDIATE").await.unwrap();
    let e = f.task(Task::Append(p)).await.unwrap_err();
    assert!(e.contains("lock"));
    lock.execute("ROLLBACK").await.unwrap();
    assert_eq!(f.count().await, 0);
    let f = Fixture::sqlite("CREATE VIEW items AS SELECT 1 AS code").await;
    assert!(f.task(Task::Preview(f.input("code\nx"))).await.is_err());
    for schema in ["temp", "attached"] {
        let mut target = f.target.clone();
        target.table.native_path[1] = schema.into();
        assert!(target.check(WritePolicy::All).is_err());
    }
}

#[tokio::test]
async fn journal_write_fails_before_commit_and_does_not_log_bound_values() {
    let f = Fixture::sqlite("CREATE TABLE items(code TEXT)").await;
    let data = format!("code\n{}", "sensitive_value\n".repeat(129));
    let p = f.plan(&data).await;
    let dir = f.store.directory().join("csv");
    let during = Arc::new(move |_, n| {
        if n == 128 {
            fs::rename(&dir, dir.with_file_name("paused")).unwrap();
        }
    });
    let result = run(
        f.request(Task::Append(p)),
        f.db.clone(),
        f.store.clone(),
        CancellationToken::new(),
        during,
        || async { true },
    )
    .await
    .unwrap();
    assert!(
        matches!(&result,ResultPage::Finished{committed:Some(0),message,..} if message.contains("summary") && !message.contains("sensitive_value"))
    );
    assert_eq!(f.count().await, 0);
}
