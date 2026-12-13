use std::{panic::AssertUnwindSafe, time::Duration};

use futures_util::FutureExt;
use uuid::Uuid;

use super::*;
use crate::{
    db::query::{ColumnMeta, QueryOutcome, ResultSet},
    model::pagination::{PageSize, ResultPagination, TotalRows},
    profile::import_connection_url,
};

fn options(order: &str) -> RelationPreviewOptions {
    RelationPreviewOptions {
        where_clause: None,
        order_by_clause: Some(order.into()),
    }
}

fn preview(order: &str, value: CellValue) -> RelationPreview {
    RelationPreview {
        sql: format!("SELECT * FROM users ORDER BY {order} LIMIT 11 OFFSET 0"),
        result: QueryOutcome::from_result_set(
            ResultSet {
                columns: vec![ColumnMeta {
                    name: "id".into(),
                    type_name: "int".into(),
                }],
                rows: vec![vec![value]],
                affected_rows: 0,
            },
            Duration::ZERO,
            Duration::ZERO,
        ),
        pagination: ResultPagination {
            page_size: PageSize::Ten,
            offset: 0,
            visible_rows: 1,
            has_next: true,
            total: TotalRows::LowerBound(2),
        },
        row_versions: None,
    }
}

#[test]
fn short_page_boundary_is_bound_and_only_matches_its_projection() {
    let sort = options("\"id\" desc");
    let previous = preview("\"id\" desc", CellValue::Integer(-2026));
    let next = previous.pagination.next_request().unwrap();
    assert_eq!(next.offset, 1);
    let key = next_boundary(DatabaseKind::Postgres, &sort, &previous, next).unwrap();
    assert!(!format!("{key:?}").contains("-2026"));
    let mut sql = "SELECT * FROM others".to_owned();
    let primary = ["id".into()];
    assert!(key.apply_postgres(&mut sql, &primary).is_none());
    assert_eq!(sql, "SELECT * FROM others");
    let mut sql = "SELECT * FROM users".to_owned();
    assert!(key.apply_postgres(&mut sql, &[]).is_none());
    assert!(
        key.apply_postgres(&mut sql, &["different".into()])
            .is_none()
    );
    assert_eq!(key.apply_postgres(&mut sql, &primary), Some(vec![-2026]));
    assert_eq!(sql, "SELECT * FROM users WHERE \"id\" < $1::bigint");
}

#[test]
fn mismatched_pages_filters_expressions_and_types_never_seek() {
    let next = PageRequest::at(PageSize::Ten, 1);
    let previous = preview("id", CellValue::Integer(42));
    let kind = DatabaseKind::MySql;
    for page in [
        PageRequest::at(PageSize::Ten, 2),
        PageRequest::at(PageSize::OneHundred, 1),
        PageRequest::first(PageSize::Ten),
        PageRequest::last(PageSize::Ten, 0),
    ] {
        assert!(next_boundary(kind, &options("id"), &previous, page).is_none());
    }
    assert!(next_boundary(kind, &options("id DESC"), &previous, next).is_none());
    assert!(column_tail(kind, "current_user", "current_user").is_none());
    assert_eq!(
        column_tail(kind, "`current_user`", "current_user"),
        Some("")
    );
    assert!(next_boundary(DatabaseKind::TiDb, &options("id"), &previous, next).is_none());
    let mut filter = options("id");
    filter.where_clause = Some("id > 0".into());
    assert!(next_boundary(kind, &filter, &previous, next).is_none());
    for order in ["", "id, name", "id + 1", "id IS NULL", "id DESC NULLS LAST"] {
        assert!(
            next_boundary(
                kind,
                &options(order),
                &preview(order, CellValue::Integer(42)),
                next
            )
            .is_none()
        );
    }
    for value in [
        CellValue::Null,
        CellValue::Text("42".into()),
        CellValue::Boolean(true),
    ] {
        assert!(next_boundary(kind, &options("id"), &preview("id", value), next).is_none());
    }
    let mut oversized = previous;
    oversized.pagination.visible_rows = 0;
    oversized.result.result_sets[0].rows.clear();
    assert!(next_boundary(kind, &options("id"), &oversized, next).is_none());
}

fn composite_preview(order: &str, value: CellValue) -> RelationPreview {
    let mut previous = preview(order, value);
    let set = &mut previous.result.result_sets[0];
    for (name, n) in [("tenant_id", -3), ("a, b", 42)] {
        set.columns.push(ColumnMeta {
            name: name.into(),
            type_name: "int".into(),
        });
        set.rows[0].push(CellValue::Integer(n));
    }
    previous
}

#[test]
fn composite_positions_directions_and_signedness_must_match() {
    let next = PageRequest::at(PageSize::Ten, 1);
    let order = "tenant_id desc, \"a, b\" DESC, id DESC";
    let previous = composite_preview(order, CellValue::Integer(1234));
    let key = next_boundary(DatabaseKind::Postgres, &options(order), &previous, next).unwrap();
    let mut sql = "SELECT * FROM users".to_owned();
    let primary = ["tenant_id".into(), "a, b".into(), "id".into()];
    assert!(key.apply_postgres(&mut sql, &primary[..2]).is_none());
    assert!(
        key.apply_postgres(&mut sql, &["id".into(), "a, b".into(), "tenant_id".into()])
            .is_none()
    );
    assert_eq!(
        key.apply_postgres(&mut sql, &primary),
        Some(vec![-3, 42, 1234])
    );
    assert_eq!(
        sql,
        r#"SELECT * FROM users WHERE ("tenant_id", "a, b", "id") < ($1::bigint, $2::bigint, $3::bigint)"#
    );

    let order = "tenant_id, `a, b` ASC, id ASC";
    let previous = composite_preview(order, CellValue::Unsigned(u64::MAX));
    let key = next_boundary(DatabaseKind::MySql, &options(order), &previous, next).unwrap();
    let mut sql = "SELECT * FROM users".to_owned();
    let mut primary = [
        ("tenant_id".into(), false),
        ("a, b".into(), false),
        ("id".into(), false),
    ];
    assert!(key.apply_mysql(&mut sql, &primary).is_none());
    primary[2].1 = true;
    let values = key.apply_mysql(&mut sql, &primary).unwrap();
    assert!(
        values
            == [
                Key::Signed(-3),
                Key::Signed(-3),
                Key::Signed(42),
                Key::Signed(42),
                Key::Unsigned(u64::MAX)
            ]
    );
    assert_eq!(
        sql,
        "SELECT * FROM users WHERE `tenant_id` > ? OR (`tenant_id` = ? AND (`a, b` > ? OR (`a, b` = ? AND (`id` > ?))))"
    );
}

#[test]
fn ambiguous_composite_orders_and_missing_keys_fall_back() {
    let next = PageRequest::at(PageSize::Ten, 1);
    for order in [
        "tenant_id, id DESC",
        "tenant_id DESC, id",
        "tenant_id, id * 2",
        "tenant_id, id,",
        "tenant_id, id asc nulls last",
        "tenant_id, tenant_id",
        "tenant_id, missing",
    ] {
        let previous = composite_preview(order, CellValue::Integer(42));
        assert!(
            next_boundary(DatabaseKind::Postgres, &options(order), &previous, next).is_none(),
            "{order}"
        );
    }
    let order = "tenant_id, id";
    for value in [
        CellValue::Null,
        CellValue::Unsigned(42),
        CellValue::Text("42".into()),
    ] {
        let previous = composite_preview(order, value);
        assert!(next_boundary(DatabaseKind::Postgres, &options(order), &previous, next).is_none());
    }
}

#[tokio::test]
#[ignore = "creates and drops a fixture in an isolated PostgreSQL database"]
async fn postgres_consecutive_integer_key_pages() {
    let url = std::env::var("LAZYDB_TEST_POSTGRES_URL").expect("PostgreSQL test URL required");
    exercise_adapter(&url, DatabaseKind::Postgres).await;
}

#[tokio::test]
#[ignore = "creates and drops a fixture in an isolated MySQL database"]
async fn mysql_consecutive_integer_key_pages() {
    let url = std::env::var("LAZYDB_TEST_MYSQL_URL").expect("MySQL test URL required");
    exercise_adapter(&url, DatabaseKind::MySql).await;
}

async fn exercise_adapter(url: &str, kind: DatabaseKind) {
    let imported = import_connection_url(url, Some("relation-seek")).unwrap();
    assert_eq!(imported.profile.kind, kind);
    let db = DatabaseConnection::connect(&imported.profile, imported.transient_password.as_ref())
        .await
        .unwrap();
    let database = db.probe().await.unwrap().database;
    let pg = kind == DatabaseKind::Postgres;
    let table = format!("lazydb_seek_{}", Uuid::new_v4().simple());
    let qualified = if pg {
        format!("public.{table}")
    } else {
        table.clone()
    };
    let ty = if pg { "INTEGER" } else { "BIGINT UNSIGNED" };
    let start = if pg {
        -37_i128
    } else {
        i128::from(i64::MAX) + 1
    };
    db.execute(&format!(
        "CREATE TABLE {qualified} (team VARCHAR(8) NOT NULL, id {ty} PRIMARY KEY, tenant_id SMALLINT NOT NULL, bucket_id INT NOT NULL)"
    ))
    .await
    .unwrap();
    let result = AssertUnwindSafe(async {
        let values = (0..25)
            .map(|n| {
                format!(
                    "('{}', {}, {}, {})",
                    n % 2,
                    start + n * 3,
                    n % 2 - 1,
                    n % 4 / 2
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        db.execute(&format!("INSERT INTO {qualified} VALUES {values}"))
            .await
            .unwrap();
        let path = if pg {
            let oid = db
                .execute(&format!("SELECT '{qualified}'::regclass::oid::text"))
                .await
                .unwrap();
            vec![
                database,
                "public".into(),
                table.clone(),
                oid.result_sets[0].rows[0][0].clipboard_text(),
            ]
        } else {
            vec![database.clone(), database, table.clone()]
        };
        let relation = CatalogId::new(imported.profile.id, CatalogKind::Table, path);
        let first = PageRequest::first(PageSize::Ten);
        let scope = &imported.profile.catalog_scope;
        let check_pages = async |columns: &[&str], expected: &[i128]| {
            for direction in ["ASC", "DESC"] {
                let order = columns
                    .iter()
                    .map(|column| format!("{} {direction}", db.quote_identifier(column)))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sort = options(&order);
                let mut current = db.preview_relation(&relation, &sort, first).await.unwrap();
                let mut seen = 0;
                loop {
                    let rows = &current.result.result_sets[0].rows;
                    if pg {
                        assert_eq!(current.row_versions.as_ref().unwrap().len(), rows.len());
                    }
                    for row in rows {
                        let index = if direction == "ASC" { seen } else { 24 - seen };
                        let n = expected[index];
                        assert_eq!(row[1].clipboard_text(), (start + 3 * n).to_string());
                        seen += 1;
                    }
                    let Some(page) = current.pagination.next_request() else {
                        break;
                    };
                    let after = next_boundary(kind, &sort, &current, page).unwrap();
                    current = db
                        .preview_relation_with_boundary(&relation, scope, &sort, page, Some(&after))
                        .await
                        .unwrap();
                    assert!(!current.sql.contains(" OFFSET "), "{}", current.sql);
                    if pg {
                        assert_eq!(current.sql.matches("::bigint").count(), columns.len());
                    } else {
                        assert_eq!(current.sql.matches('?').count(), columns.len() * 2 - 1);
                    }
                    assert_eq!(current.pagination.offset, seen as u64);
                }
                assert_eq!(seen, 25);
            }
        };
        let mut expected = (0..25).collect::<Vec<i128>>();
        check_pages(&["id"], &expected).await;
        // A live metadata change must disable the previously eligible key.
        let sort = options("id");
        let current = db.preview_relation(&relation, &sort, first).await.unwrap();
        let page = current.pagination.next_request().unwrap();
        let after = next_boundary(kind, &sort, &current, page).unwrap();
        let drop_pk = if pg {
            format!("DROP CONSTRAINT {table}_pkey")
        } else {
            "DROP PRIMARY KEY".to_owned()
        };
        db.execute(&format!(
            "ALTER TABLE {qualified} {drop_pk}, ADD PRIMARY KEY (tenant_id,bucket_id,id)"
        ))
        .await
        .unwrap();
        let fallback = db
            .preview_relation_with_boundary(&relation, scope, &sort, page, Some(&after))
            .await
            .unwrap();
        assert!(fallback.sql.contains("OFFSET 10"));
        assert_eq!(
            fallback.result.result_sets[0].rows[0][1].clipboard_text(),
            (start + 30).to_string()
        );
        // The trailing id starts over at each prefix. Both boundaries land
        // inside a prefix, so skipping an equality branch loses rows.
        expected.sort_by_key(|n| (n % 2, n % 4 / 2, *n));
        check_pages(&["tenant_id", "bucket_id", "id"], &expected).await;
        let check_offset = async |order: &str| {
            let sort = options(order);
            let current = db.preview_relation(&relation, &sort, first).await.unwrap();
            let after = next_boundary(kind, &sort, &current, page).unwrap();
            let fallback = db
                .preview_relation_with_boundary(&relation, scope, &sort, page, Some(&after))
                .await
                .unwrap();
            assert!(fallback.sql.contains("OFFSET 10"), "{}", fallback.sql);
        };
        check_offset("tenant_id, bucket_id").await;
        check_offset("id, tenant_id, bucket_id").await;
        if !pg {
            db.execute(&format!(
                "ALTER TABLE {qualified} {drop_pk}, ADD PRIMARY KEY (tenant_id DESC,bucket_id DESC,id DESC)"
            )).await.unwrap();
            check_pages(&["tenant_id", "bucket_id", "id"], &expected).await;
            db.execute(&format!(
                "ALTER TABLE {qualified} {drop_pk}, ADD PRIMARY KEY (tenant_id DESC,bucket_id ASC,id DESC)"
            )).await.unwrap();
            check_offset("tenant_id, bucket_id, id").await;
        }
        db.execute(&format!(
            "ALTER TABLE {qualified} {drop_pk}, ADD PRIMARY KEY (id,team)"
        ))
        .await
        .unwrap();
        check_offset("id").await;
        db.execute(&format!("ALTER TABLE {qualified} {drop_pk}"))
            .await
            .unwrap();
        check_offset("id").await;
    })
    .catch_unwind()
    .await;
    db.execute(&format!("DROP TABLE {qualified}"))
        .await
        .unwrap();
    db.close().await;
    if let Err(err) = result {
        std::panic::resume_unwind(err);
    }
}
