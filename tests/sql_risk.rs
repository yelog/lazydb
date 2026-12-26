use lazydb::sql::{SqlDialect, SqlRisk, SqlRiskAggregate, classify_sql};

fn risk(sql: &str) -> SqlRisk {
    classify_sql(sql, SqlDialect::Postgres).risks[0]
}

#[test]
fn classifies_queries_and_nested_query_features_conservatively() {
    assert_eq!(risk("SELECT 1"), SqlRisk::ReadOnly);
    assert_eq!(risk("VALUES (1)"), SqlRisk::ReadOnly);
    assert_eq!(
        risk("WITH rows AS (SELECT 1) SELECT * FROM rows"),
        SqlRisk::ReadOnly
    );
    assert_eq!(
        risk("WITH changed AS (UPDATE t SET x = 1) SELECT * FROM changed"),
        SqlRisk::Dml
    );
    assert_eq!(risk("SELECT * INTO new_t FROM old_t"), SqlRisk::Dml);
    assert_eq!(risk("SELECT * FROM t FOR UPDATE"), SqlRisk::Dml);
    assert_eq!(risk("EXPLAIN UPDATE t SET x = 1"), SqlRisk::Dml);
    assert_eq!(risk("EXPLAIN SELECT 1"), SqlRisk::ReadOnly);
}

#[test]
fn visits_subqueries_in_every_expression_position() {
    for dialect in [
        SqlDialect::Postgres,
        SqlDialect::MySql,
        SqlDialect::MariaDb,
        SqlDialect::Snowflake,
    ] {
        for sql in [
            "SELECT (SELECT id FROM t FOR UPDATE)",
            "SELECT 1 WHERE EXISTS (SELECT id FROM t FOR UPDATE)",
            "SELECT 1 WHERE 1 IN (SELECT id FROM t FOR UPDATE)",
            "SELECT COALESCE((SELECT id FROM t FOR UPDATE), 0)",
            "SELECT CASE WHEN true THEN (SELECT id FROM t FOR UPDATE) END",
            "SELECT 1 ORDER BY (SELECT id FROM t FOR UPDATE)",
            "SELECT * FROM t JOIN s ON t.id = (SELECT id FROM u FOR UPDATE)",
            "WITH rows AS (SELECT (SELECT id FROM t FOR UPDATE)) SELECT * FROM rows",
            "EXPLAIN SELECT (SELECT id FROM t FOR UPDATE)",
        ] {
            assert_eq!(
                classify_sql(sql, dialect).risks,
                vec![SqlRisk::Dml],
                "{dialect:?}: {sql}"
            );
        }
        assert_eq!(
            classify_sql("SELECT (SELECT id FROM t)", dialect).risks,
            vec![SqlRisk::ReadOnly]
        );
    }
}

#[test]
fn classifies_sequence_mutations_without_matching_literals_or_columns() {
    for dialect in [
        SqlDialect::Postgres,
        SqlDialect::MySql,
        SqlDialect::MariaDb,
        SqlDialect::Generic,
    ] {
        for sql in [
            "SELECT NEXTVAL('seq')",
            "SELECT SETVAL('seq', 100)",
            "SELECT (SELECT NEXTVAL('seq'))",
            "SELECT * FROM t WHERE id = NEXTVAL('seq')",
            "WITH rows AS (SELECT SETVAL('seq', 100)) SELECT * FROM rows",
            "EXPLAIN SELECT NEXTVAL('seq')",
        ] {
            assert_eq!(
                classify_sql(sql, dialect).risks,
                vec![SqlRisk::Dml],
                "{dialect:?}: {sql}"
            );
        }
        for sql in [
            "SELECT 'NEXTVAL(seq)', 'SETVAL(seq, 100)', 'FOR UPDATE' /* NEXTVAL(seq) */",
            "SELECT LASTVAL('seq')",
            "SELECT t.nextval, t.setval FROM t",
            "SELECT nextval_column, setval_column FROM t",
        ] {
            assert_eq!(
                classify_sql(sql, dialect).risks,
                vec![SqlRisk::ReadOnly],
                "{dialect:?}: {sql}"
            );
        }
    }
    assert_eq!(
        classify_sql("SELECT `nextval`(seq)", SqlDialect::MySql).risks,
        vec![SqlRisk::Dml]
    );
    assert_eq!(
        classify_sql("SELECT pg_catalog.nextval('seq')", SqlDialect::Postgres).risks,
        vec![SqlRisk::Dml]
    );
    assert_eq!(
        classify_sql("SELECT * FROM nextval('seq')", SqlDialect::Postgres).risks,
        vec![SqlRisk::Dml]
    );
    assert_eq!(
        classify_sql("SELECT seq.NEXTVAL FROM dual", SqlDialect::Oracle).risks,
        vec![SqlRisk::Dml]
    );
    assert_eq!(
        classify_sql("SELECT seq.CURRVAL FROM dual", SqlDialect::Oracle).risks,
        vec![SqlRisk::ReadOnly]
    );
    // PostgreSQL quoted function names are case-sensitive; SQLite has no built-in sequence functions.
    assert_eq!(
        classify_sql("SELECT \"NEXTVAL\"('seq')", SqlDialect::Postgres).risks,
        vec![SqlRisk::ReadOnly]
    );
    assert_eq!(
        classify_sql("SELECT nextval('seq')", SqlDialect::Sqlite).risks,
        vec![SqlRisk::ReadOnly]
    );
    for dialect in [
        SqlDialect::MySql,
        SqlDialect::MariaDb,
        SqlDialect::SqlServer,
    ] {
        // Unsupported sequence syntax must fail closed if the parser cannot represent it.
        assert_ne!(
            classify_sql("SELECT NEXT VALUE FOR seq", dialect).risks,
            vec![SqlRisk::ReadOnly],
            "{dialect:?}"
        );
    }
}

#[test]
fn duckdb_sensitive_functions_use_ast_nodes_including_table_functions() {
    for sql in [
        "SELECT 'nextval(seq)', 'setval(seq, 1)', 'read_csv', 'glob(' /* nextval(seq) */",
        "SELECT read_csv_column FROM t",
    ] {
        assert_eq!(
            classify_sql(sql, SqlDialect::DuckDb).risks,
            vec![SqlRisk::ReadOnly],
            "{sql}"
        );
    }
    for sql in [
        "SELECT (SELECT nextval('seq'))",
        "SELECT \"nextval\"('seq')",
        "SELECT * FROM read_csv('file.csv')",
        "SELECT * FROM read_csv_auto('file.csv')",
        "SELECT * FROM read_parquet('file.parquet')",
        "SELECT * FROM glob('*.csv')",
    ] {
        assert_eq!(
            classify_sql(sql, SqlDialect::DuckDb).risks,
            vec![SqlRisk::Unknown],
            "{sql}"
        );
    }
}

#[test]
fn classifies_mutation_ddl_and_transaction_statements() {
    for sql in [
        "INSERT INTO t VALUES (1)",
        "UPDATE t SET x = 1",
        "DELETE FROM t",
        "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET x = 1",
    ] {
        assert_eq!(risk(sql), SqlRisk::Dml, "{sql}");
    }
    for sql in [
        "CREATE TABLE t (id INT)",
        "ALTER TABLE t ADD COLUMN x INT",
        "DROP TABLE t",
        "TRUNCATE TABLE t",
    ] {
        assert_eq!(risk(sql), SqlRisk::Ddl, "{sql}");
    }
    for sql in ["BEGIN", "COMMIT", "ROLLBACK", "SAVEPOINT s"] {
        assert_eq!(risk(sql), SqlRisk::TransactionControl, "{sql}");
    }
}

#[test]
fn unknowns_include_calls_dynamic_sql_and_parse_failures() {
    assert_eq!(risk("CALL do_work()"), SqlRisk::Unknown);
    assert_eq!(risk("EXECUTE 'SELECT 1'"), SqlRisk::Unknown);
    assert_eq!(risk("SELECT (SELECT 1"), SqlRisk::Unknown);
    assert_eq!(risk("SHOW TABLES"), SqlRisk::Unknown);
}

#[test]
fn preserves_each_statement_and_explicitly_marks_multi_statement() {
    let analysis = classify_sql("SELECT 1; UPDATE t SET x = 1;", SqlDialect::Postgres);
    assert_eq!(analysis.statement_count, 2);
    assert_eq!(analysis.risks, vec![SqlRisk::ReadOnly, SqlRisk::Dml]);
    assert_eq!(analysis.aggregate, SqlRiskAggregate::MultiStatement);
}

#[test]
fn read_only_is_only_a_risk_signal() {
    assert_eq!(risk("SELECT side_effecting_function()"), SqlRisk::ReadOnly);
}

#[test]
fn sql_server_classifies_every_go_batch() {
    let analysis = classify_sql(
        "SELECT TOP (1) [id] FROM [dbo].[items]\r\nGO\r\nUPDATE [dbo].[items] SET [id] = 2 OUTPUT inserted.[id]\r\nGO 1\r\nCREATE TABLE [dbo].[audit] ([id] int)",
        SqlDialect::SqlServer,
    );
    assert_eq!(analysis.statement_count, 3);
    assert_eq!(
        analysis.risks,
        vec![SqlRisk::ReadOnly, SqlRisk::Dml, SqlRisk::Ddl]
    );
    assert_eq!(analysis.aggregate, SqlRiskAggregate::MultiStatement);

    let rejected = classify_sql("SELECT 1\nGO 2\nDELETE FROM users", SqlDialect::SqlServer);
    assert_eq!(rejected.risks, vec![SqlRisk::Unknown]);

    let malformed = classify_sql(
        "not valid sql\nGO\nDELETE FROM [dbo].[items]",
        SqlDialect::SqlServer,
    );
    assert_eq!(malformed.risks, vec![SqlRisk::Unknown, SqlRisk::Dml]);
}

#[test]
fn oracle_statement_terminators_do_not_change_read_only_risk() {
    assert_eq!(
        classify_sql("SELECT 1 FROM dual;", SqlDialect::Oracle),
        classify_sql("SELECT 1 FROM dual", SqlDialect::Oracle)
    );
    assert_eq!(
        classify_sql("BEGIN NULL; END;", SqlDialect::Oracle).risks,
        vec![SqlRisk::Unknown]
    );
}

#[test]
fn snowflake_side_effecting_expressions_require_approval_in_every_query_position() {
    for sql in [
        "SELECT DB.PUBLIC.S.NEXTVAL",
        "SELECT s.nextval",
        "SELECT \"DB\".\"PUBLIC\".\"S\".\"NEXTVAL\"",
        "SELECT SYSTEM$CANCEL_QUERY('query-id')",
        "SELECT system$abort_session(123)",
        "SELECT SYSTEM$WAIT(1)",
        "SELECT NEXTVAL('s')",
        "SELECT GETNEXTVAL('s')",
        "SELECT * FROM TABLE(GETNEXTVAL(s))",
        "INSERT INTO t SELECT DB.PUBLIC.S.NEXTVAL",
        "UPDATE t SET id = GETNEXTVAL('s')",
        "DELETE FROM t WHERE id = DB.PUBLIC.S.NEXTVAL",
        "WITH ids AS (SELECT DB.PUBLIC.S.NEXTVAL AS id) SELECT * FROM ids",
        "SELECT (SELECT SYSTEM$CANCEL_QUERY('query-id'))",
        "SELECT 1 WHERE SYSTEM$CANCEL_QUERY('query-id') IS NOT NULL",
        "SELECT 1 ORDER BY DB.PUBLIC.S.NEXTVAL",
        "SELECT 1 UNION ALL SELECT DB.PUBLIC.S.NEXTVAL",
        "EXPLAIN SELECT DB.PUBLIC.S.NEXTVAL",
    ] {
        assert!(
            sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::SnowflakeDialect {}, sql)
                .is_ok(),
            "regression must exercise a parsed expression: {sql}"
        );
        assert_eq!(
            classify_sql(sql, SqlDialect::Snowflake).risks,
            vec![SqlRisk::Unknown],
            "{sql}"
        );
    }
    let analysis = classify_sql(
        "SELECT 1; SELECT DB.PUBLIC.S.NEXTVAL; SELECT SYSTEM$CANCEL_QUERY('id')",
        SqlDialect::Snowflake,
    );
    assert_eq!(
        analysis.risks,
        vec![SqlRisk::ReadOnly, SqlRisk::Unknown, SqlRisk::Unknown]
    );
    assert_eq!(analysis.aggregate, SqlRiskAggregate::MultiStatement);
}

#[test]
fn snowflake_risk_classification_ignores_side_effect_names_in_text_and_aliases() {
    for sql in [
        "SELECT 1",
        "SELECT COUNT(*) FROM DB.PUBLIC.USERS",
        "SELECT 'DB.PUBLIC.S.NEXTVAL', 'SYSTEM$CANCEL_QUERY()'",
        "SELECT 1 AS NEXTVAL, 2 AS \"SYSTEM$CANCEL_QUERY\"",
        "SELECT 1 /* SELECT DB.PUBLIC.S.NEXTVAL */",
        "SELECT 1 -- SYSTEM$CANCEL_QUERY('id')",
        "WITH rows AS (SELECT 1) SELECT * FROM rows",
    ] {
        assert_eq!(
            classify_sql(sql, SqlDialect::Snowflake).risks,
            vec![SqlRisk::ReadOnly],
            "{sql}"
        );
    }
}

#[test]
fn duckdb_file_and_extension_side_effects_are_unknown() {
    for sql in [
        "COPY (SELECT 1) TO '/tmp/export.csv'",
        "ATTACH '/tmp/other.duckdb' AS other",
        "DETACH other",
        "INSTALL httpfs",
        "LOAD httpfs",
        "CREATE SECRET s (TYPE S3, KEY_ID 'x', SECRET 'y')",
        "SET memory_limit = '1GB'",
        "SELECT nextval('s')",
        "SELECT setval('s', 4)",
    ] {
        let analysis = classify_sql(sql, SqlDialect::DuckDb);
        assert_eq!(analysis.risks, vec![SqlRisk::Unknown], "{sql}");
    }
    assert_eq!(
        classify_sql("SELECT 1; SELECT 2", SqlDialect::DuckDb).risks,
        vec![SqlRisk::ReadOnly, SqlRisk::ReadOnly]
    );
}

#[test]
fn write_nodes_explain_their_own_conditions_and_keep_source_offsets() {
    let sql = "SELECT '中文';\n/* WHERE id = 1 */ DELETE FROM public.orders;\nSELECT 2;";
    let analysis = classify_sql(sql, SqlDialect::Postgres);
    assert_eq!(analysis.statements.len(), 3);
    let danger = &analysis.statements[1];
    assert_eq!(danger.number, 2);
    assert_eq!(
        danger.range.get(sql),
        Some("/* WHERE id = 1 */ DELETE FROM public.orders;")
    );
    assert!(danger.high_risk());
    assert_eq!(
        danger.main_reason().object.as_deref(),
        Some("public.orders")
    );
    assert!(danger.main_reason().message.contains("missing outer WHERE"));
    assert!(!analysis.statements[0].high_risk());
    assert!(!analysis.statements[2].high_risk());

    for source in [
        "UPDATE t SET x = 'WHERE id = 42'",
        "UPDATE t SET x = (SELECT id FROM s WHERE id = 1)",
        "UPDATE t SET x = 0 -- WHERE id = 3",
        "WITH changed AS (UPDATE t SET x = 1 RETURNING id) SELECT * FROM changed WHERE id = 1",
        "WITH moved AS (DELETE FROM t RETURNING *) INSERT INTO s SELECT * FROM moved WHERE id = 1",
    ] {
        let analysis = classify_sql(source, SqlDialect::Postgres);
        let detail = &analysis.statements[0];
        assert_eq!(detail.risk, SqlRisk::Dml, "{source}");
        assert!(detail.high_risk(), "{source} {detail:?}");
        assert_eq!(
            detail.main_reason().object.as_deref(),
            Some("t"),
            "{source}"
        );
    }
    let two_writes = classify_sql(
        "WITH safe AS (UPDATE a SET x = 1 WHERE id = 1 RETURNING *) DELETE FROM b",
        SqlDialect::Postgres,
    );
    let detail = &two_writes.statements[0];
    assert!(
        detail
            .reasons
            .iter()
            .any(|reason| reason.level == lazydb::sql::RiskLevel::Review
                && reason.object.as_deref() == Some("a"))
    );
    assert!(
        detail
            .reasons
            .iter()
            .any(|reason| reason.level == lazydb::sql::RiskLevel::Destructive
                && reason.object.as_deref() == Some("b"))
    );
}

#[test]
fn literal_tautologies_and_destructive_ddl_require_a_target_check_but_locks_do_not() {
    for sql in [
        "DELETE FROM t WHERE TRUE",
        "UPDATE t SET x = 2 WHERE ((1) = (1))",
        "UPDATE t SET x = 2 WHERE id = 2 OR TRUE",
        "DROP TABLE t",
        "TRUNCATE TABLE t",
        "ALTER TABLE t ADD COLUMN x int, DROP COLUMN old_value",
    ] {
        let analysis = classify_sql(sql, SqlDialect::Postgres);
        let detail = &analysis.statements[0];
        assert_ne!(detail.risk, SqlRisk::Unknown, "{sql}");
        assert!(detail.high_risk(), "{sql} {detail:?}");
        assert_eq!(detail.main_reason().object.as_deref(), Some("t"), "{sql}");
    }
    for sql in [
        "UPDATE t SET x = 1 WHERE id = id",
        "DELETE FROM t WHERE id = 1 AND TRUE",
        "UPDATE t SET x = 2 WHERE name = '1=1'",
        "ALTER TABLE t ADD COLUMN x int",
        "SELECT * FROM t FOR UPDATE",
    ] {
        let detail = &classify_sql(sql, SqlDialect::Postgres).statements[0];
        assert!(!detail.high_risk(), "{sql} {detail:?}");
    }
    let lock = classify_sql("SELECT * FROM t FOR UPDATE", SqlDialect::Postgres);
    assert!(lock.statements[0].main_reason().message.contains("locks"));
    let unknown = classify_sql("NOT A SQL DIALECT", SqlDialect::Postgres);
    assert_eq!(unknown.risks, [SqlRisk::Unknown]);
    assert!(unknown.statements[0].high_risk());
    assert!(
        unknown.statements[0]
            .main_reason()
            .message
            .contains("unknown")
    );
}

#[test]
fn numeric_predicates_require_target_checks_only_when_they_are_true() {
    for dialect in [
        SqlDialect::MySql,
        SqlDialect::MariaDb,
        SqlDialect::Sqlite,
        SqlDialect::DuckDb,
        SqlDialect::Snowflake,
    ] {
        for sql in [
            "DELETE FROM t WHERE 1",
            "DELETE FROM t WHERE (-2)",
            "UPDATE t SET x = 2 WHERE id = 5 OR (1.0)",
        ] {
            let detail = &classify_sql(sql, dialect).statements[0];
            assert_eq!(detail.risk, SqlRisk::Dml, "{dialect:?} {sql}");
            assert!(
                detail.high_risk() && detail.may_affect_all_rows,
                "{detail:?}"
            );
        }
        for predicate in ["0", "id = 5 AND 1", "name = '1'"] {
            let sql = format!("DELETE FROM t WHERE {predicate}");
            assert!(
                !classify_sql(&sql, dialect).statements[0].high_risk(),
                "{sql}"
            );
        }
    }
    let postgres = classify_sql("DELETE FROM t WHERE 1", SqlDialect::Postgres);
    assert!(!postgres.statements[0].high_risk());
}

#[test]
fn replacing_a_table_reports_the_destructive_target() {
    let dialect = SqlDialect::DuckDb;
    let replaced = classify_sql("CREATE OR REPLACE TABLE main.users AS SELECT 1", dialect);
    let detail = &replaced.statements[0];
    assert_eq!(detail.risk, SqlRisk::Ddl);
    assert_eq!(
        detail.main_reason().level,
        lazydb::sql::RiskLevel::Destructive
    );
    assert_eq!(detail.main_reason().object.as_deref(), Some("main.users"));
    let created = classify_sql("CREATE TABLE main.users AS SELECT 1", dialect);
    assert!(!created.statements[0].high_risk());
}

#[test]
fn dialect_specific_join_limit_and_database_names_stay_visible() {
    for sql in ["DROP INDEX i ON other.t", "DROP TRIGGER other.t"] {
        let drop = classify_sql(sql, SqlDialect::MySql);
        let detail = &drop.statements[0];
        assert!(detail.high_risk());
        assert_eq!(detail.main_reason().object.as_deref(), Some("other.t"));
        assert_eq!(detail.databases, ["other"]);
    }
    for (sql, restriction) in [
        (
            "UPDATE other.t JOIN db.s ON t.id = s.id SET t.x = 2",
            "JOIN",
        ),
        ("DELETE FROM other.t LIMIT 10", "LIMIT"),
    ] {
        let detail = &classify_sql(sql, SqlDialect::MySql).statements[0];
        assert_eq!(detail.risk, SqlRisk::Dml, "{detail:?}");
        assert!(detail.high_risk());
        assert!(
            detail
                .reasons
                .iter()
                .any(|reason| reason.message.contains(restriction))
        );
        assert!(detail.databases.iter().any(|database| database == "other"));
        assert!(detail.objects.iter().any(|name| name == "other.t"));
    }
    let sql = "SELECT 1\r\nGO\r\nDELETE FROM [sales].[dbo].[orders]\r\nGO";
    let detail = &classify_sql(sql, SqlDialect::SqlServer).statements[1];
    assert_eq!(
        detail.range.get(sql),
        Some("DELETE FROM [sales].[dbo].[orders]")
    );
    assert_eq!(detail.databases, ["sales"]);
}

#[test]
fn executable_mysql_comments_and_ambiguous_modes_are_unknown_but_quoted_markers_are_inert() {
    for dialect in [SqlDialect::MySql, SqlDialect::MariaDb] {
        assert_eq!(
            classify_sql("SELECT 1 /*! FOR UPDATE */", dialect).risks,
            [SqlRisk::Unknown]
        );
        assert_eq!(
            classify_sql("DELETE FROM t /*!99999 WHERE id = 1 */", dialect).risks,
            [SqlRisk::Unknown]
        );
        assert_eq!(
            classify_sql("SELECT '/*! FOR UPDATE */'", dialect).risks,
            [SqlRisk::ReadOnly]
        );
        assert_eq!(
            classify_sql("SELECT 1; /*! DELETE FROM t */", dialect).risks,
            [SqlRisk::ReadOnly, SqlRisk::Unknown]
        );
        assert_eq!(
            classify_sql(r"SELECT '\'; DELETE FROM t; -- '", dialect).risks,
            [SqlRisk::Unknown]
        );
    }
    assert_eq!(
        classify_sql("SELECT 1 /*M! FOR UPDATE */", SqlDialect::MariaDb).risks,
        [SqlRisk::Unknown]
    );
    assert_eq!(
        classify_sql("SELECT 'unterminated", SqlDialect::Oracle).risks,
        [SqlRisk::Unknown]
    );
}
