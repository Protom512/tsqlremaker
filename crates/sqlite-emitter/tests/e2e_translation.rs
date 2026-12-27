use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use rusqlite::types::Value;
use rusqlite::Connection;
use sqlite_emitter::{EmitterConfig, SqliteEmitter};
use tsql_parser::ast::to_common_sql;
use tsql_parser::parse_with_errors;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../schema-diff/tests/fixtures/e2e")
}

fn read_fixture(name: &str) -> String {
    let path = fixture_dir().join(name);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

fn translate(sql_text: &str) -> Vec<String> {
    let (stmts, errors) = parse_with_errors(sql_text);
    assert!(
        errors.is_empty(),
        "parse errors: {:?}",
        errors.iter().map(|e| e.to_string()).collect::<Vec<_>>()
    );
    stmts
        .iter()
        .map(|stmt| {
            let common = to_common_sql(stmt).expect("statement not lowered");
            let mut emitter = SqliteEmitter::new(EmitterConfig::default());
            emitter
                .emit(&common)
                .unwrap_or_else(|e| panic!("emit failed: {e}"))
        })
        .collect()
}

fn db() -> Connection {
    let conn = Connection::open_in_memory().expect("open in-memory sqlite");
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .expect("enable foreign keys");
    conn
}

fn run_fixture(conn: &Connection, name: &str) -> HashMap<String, Value> {
    let mut results = HashMap::new();
    for sql in translate(&read_fixture(name)) {
        if sql.trim_start().to_ascii_uppercase().starts_with("SELECT") {
            let mut stmt = conn
                .prepare(&sql)
                .unwrap_or_else(|e| panic!("prepare failed for `{sql}`: {e}"));
            let alias = stmt.column_name(0).expect("column name").to_string();
            let value: Value = stmt
                .query_row([], |row| row.get(0))
                .unwrap_or_else(|e| panic!("query failed for `{sql}`: {e}"));
            results.insert(alias, value);
        } else {
            conn.execute_batch(&sql)
                .unwrap_or_else(|e| panic!("sqlite exec failed for `{sql}`: {e}"));
        }
    }
    results
}

fn expect_i64(results: &HashMap<String, Value>, alias: &str) -> i64 {
    match results.get(alias) {
        Some(Value::Integer(i)) => *i,
        Some(Value::Real(f)) => *f as i64,
        Some(Value::Text(t)) => t
            .trim()
            .parse::<i64>()
            .unwrap_or_else(|e| panic!("cannot read {t:?} as int for {alias}: {e}")),
        other => panic!("unexpected value for {alias}: {other:?}"),
    }
}

fn expect_f64(results: &HashMap<String, Value>, alias: &str) -> f64 {
    match results.get(alias) {
        Some(Value::Integer(i)) => *i as f64,
        Some(Value::Real(f)) => *f,
        Some(Value::Text(t)) => t
            .trim()
            .parse::<f64>()
            .unwrap_or_else(|e| panic!("cannot read {t:?} as float for {alias}: {e}")),
        other => panic!("unexpected value for {alias}: {other:?}"),
    }
}

fn expect_string(results: &HashMap<String, Value>, alias: &str) -> String {
    match results.get(alias) {
        Some(Value::Text(t)) => t.clone(),
        other => panic!("unexpected value for {alias}: {other:?}"),
    }
}

fn scalar_i64(conn: &Connection, sql: &str) -> i64 {
    let value: Value = conn
        .query_row(sql, [], |row| row.get(0))
        .unwrap_or_else(|e| panic!("query failed: {e}: {sql}"));
    expect_i64(&HashMap::from([("v".to_string(), value)]), "v")
}

#[test]
fn all_fixtures_translate_cleanly() {
    let mut entries: Vec<PathBuf> = fs::read_dir(fixture_dir())
        .expect("fixture dir")
        .map(|entry| entry.expect("dir entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sql"))
        .collect();
    entries.sort();
    assert!(!entries.is_empty(), "fixtures must exist");
    for path in entries {
        let sql_text = fs::read_to_string(&path).expect("fixture readable");
        let sqls = translate(&sql_text);
        assert!(
            !sqls.is_empty(),
            "fixture {} must contain statements",
            path.display()
        );
    }
}

#[test]
fn e2e_ddl_tables_types_constraints() {
    let conn = db();
    run_fixture(&conn, "ddl_tables.sql");
    run_fixture(&conn, "dml_inserts.sql");

    assert_eq!(scalar_i64(&conn, "SELECT COUNT(*) FROM customers"), 2);
    let created: String = conn
        .query_row("SELECT created FROM customers WHERE id = 1", [], |row| {
            row.get(0)
        })
        .expect("created value");
    assert!(
        created.len() >= 10 && created.as_bytes()[4] == b'-' && created.as_bytes()[7] == b'-',
        "DEFAULT GETDATE() must fill a date-like value, got {created:?}"
    );
    assert_eq!(
        scalar_i64(&conn, "SELECT active FROM customers WHERE id = 2"),
        1,
        "BIT column with DEFAULT 1"
    );
    assert_eq!(
        scalar_i64(&conn, "SELECT COUNT(*) FROM audit_log"),
        1,
        "all dialect types must survive CREATE + INSERT"
    );

    let dup = conn.execute(
        "INSERT INTO customers (id, name, kind) VALUES (3, 'Alice', 'A')",
        [],
    );
    assert!(dup.is_err(), "UNIQUE (name) must reject duplicates");
    let check = conn.execute(
        "INSERT INTO customers (id, name, kind) VALUES (4, 'Carol', 'Z')",
        [],
    );
    assert!(check.is_err(), "CHECK must reject kind='Z'");
}

#[test]
fn e2e_ddl_indexes_unique_enforced() {
    let conn = db();
    run_fixture(&conn, "ddl_tables.sql");
    run_fixture(&conn, "ddl_indexes.sql");
    run_fixture(&conn, "dml_inserts.sql");
    let dup = conn.execute(
        "INSERT INTO cust (id, email) VALUES (3, 'a@example.com')",
        [],
    );
    assert!(dup.is_err(), "UNIQUE INDEX must reject duplicate email");
}

#[test]
fn e2e_ddl_foreign_key_enforced() {
    let conn = db();
    run_fixture(&conn, "ddl_tables.sql");
    run_fixture(&conn, "dml_inserts.sql");
    let orphan = conn.execute("INSERT INTO ord (id, cid) VALUES (200, 99)", []);
    assert!(orphan.is_err(), "FOREIGN KEY must reject unknown cid");
}

#[test]
fn e2e_dml_insert_update_delete() {
    let conn = db();
    run_fixture(&conn, "ddl_tables.sql");
    run_fixture(&conn, "dml_inserts.sql");

    assert_eq!(scalar_i64(&conn, "SELECT COUNT(*) FROM ord"), 3);
    assert_eq!(
        scalar_i64(&conn, "SELECT COUNT(*) FROM customers"),
        2,
        "multi-row INSERT with GETDATE() values"
    );

    run_fixture(&conn, "dml_updates.sql");
    assert_eq!(
        scalar_i64(&conn, "SELECT balance FROM customers WHERE id = 2"),
        0,
        "UPDATE SET ISNULL replaces NULL with 0"
    );
    assert_eq!(
        scalar_i64(&conn, "SELECT amount FROM ord WHERE id = 102"),
        0,
        "UPDATE SET ISNULL replaces NULL amount"
    );

    run_fixture(&conn, "dml_deletes.sql");
    assert_eq!(
        scalar_i64(&conn, "SELECT COUNT(*) FROM audit_log WHERE payload IS NULL"),
        0,
        "DELETE with ISNULL in WHERE removes NULL rows"
    );
    assert_eq!(scalar_i64(&conn, "SELECT COUNT(*) FROM audit_log"), 1);
}

#[test]
fn e2e_functions_string() {
    let conn = db();
    let results = run_fixture(&conn, "functions_string.sql");
    assert_eq!(expect_string(&results, "v1"), "dflt", "ISNULL");
    assert_eq!(expect_i64(&results, "v2"), 7, "COALESCE");
    assert_eq!(expect_i64(&results, "v3"), 6, "LEN");
    assert_eq!(expect_string(&results, "v4"), "TSQL", "UPPER");
    assert_eq!(expect_string(&results, "v5"), "sql", "LOWER");
    assert_eq!(expect_string(&results, "v6"), "cdef", "SUBSTRING");
    assert_eq!(expect_string(&results, "v7"), "pad", "LTRIM");
    assert_eq!(expect_string(&results, "v8"), "pad", "RTRIM");
    assert_eq!(expect_string(&results, "v9"), "a+b+c", "REPLACE");
    assert_eq!(expect_i64(&results, "v10"), 3, "CHARINDEX");
    assert_eq!(expect_i64(&results, "v11"), 6, "DATALENGTH");
    assert_eq!(expect_i64(&results, "v12"), 65, "ASCII");
}

#[test]
fn e2e_functions_datetime() {
    let conn = db();
    let results = run_fixture(&conn, "functions_datetime.sql");

    let now = expect_string(&results, "v1");
    assert!(
        now.len() >= 10 && now.as_bytes()[4] == b'-' && now.as_bytes()[7] == b'-',
        "GETDATE must return a date-like value, got {now:?}"
    );
    let sysdatetime = expect_string(&results, "v2");
    assert!(
        sysdatetime.len() >= 10,
        "SYSDATETIME must return a timestamp, got {sysdatetime:?}"
    );
    assert_eq!(expect_string(&results, "v3"), "2026-03-18", "DATEADD day");
    assert_eq!(expect_string(&results, "v4"), "2026-02-15", "DATEADD month");
    assert_eq!(expect_i64(&results, "v5"), 14, "DATEDIFF");
    assert_eq!(expect_i64(&results, "v6"), 2026, "DATEPART year");
    assert_eq!(expect_i64(&results, "v7"), 3, "DATEPART month");
    assert_eq!(expect_i64(&results, "v8"), 15, "DATEPART day");
    assert_eq!(expect_i64(&results, "v9"), 14, "DATEPART hour");
    assert_eq!(expect_i64(&results, "v10"), 30, "DATEPART minute");
    assert_eq!(expect_i64(&results, "v11"), 45, "DATEPART second");
}

#[test]
fn e2e_functions_conversions() {
    let conn = db();
    let results = run_fixture(&conn, "functions_conversions.sql");
    assert_eq!(expect_i64(&results, "v1"), 42, "CONVERT INT");
    assert_eq!(
        expect_string(&results, "v2"),
        "12345",
        "CONVERT VARCHAR(10)"
    );
    let cast_datetime = expect_string(&results, "v3");
    assert!(
        cast_datetime.starts_with("2026-03-15"),
        "CONVERT DATETIME must keep the date text, got {cast_datetime:?}"
    );
    assert!(
        (expect_f64(&results, "v4") - 3.141592653589793).abs() < 1e-9,
        "PI constant"
    );
}
