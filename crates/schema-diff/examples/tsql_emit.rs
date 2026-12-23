use std::process::ExitCode;

use common_sql::ast::Statement as CommonStatement;
use mysql_emitter::{EmitterConfig as MySqlEmitterConfig, MySqlEmitter};
use postgresql_emitter::{EmissionConfig as PostgreSqlEmitterConfig, PostgreSqlEmitter};
use serde::Serialize;
use sqlite_emitter::{EmitterConfig as SqliteEmitterConfig, SqliteEmitter};
use tsql_parser::ast::{to_common_sql, Statement};
use tsql_parser::parse_with_errors;

#[derive(Serialize)]
struct EmittedItem {
    index: usize,
    source_kind: &'static str,
    lowered: bool,
    dialect_specific: bool,
    ok: bool,
    output: String,
}

#[derive(Serialize)]
struct EmitReport {
    dialect: String,
    statement_count: usize,
    parse_errors: Vec<String>,
    lowered_count: usize,
    dialect_specific_count: usize,
    ok_count: usize,
    items: Vec<EmittedItem>,
}

fn statement_kind(stmt: &Statement) -> &'static str {
    match stmt {
        Statement::Select(_) => "Select",
        Statement::Insert(_) => "Insert",
        Statement::Update(_) => "Update",
        Statement::Delete(_) => "Delete",
        Statement::Create(_) => "Create",
        Statement::AlterTable(_) => "AlterTable",
        Statement::Declare(_) => "Declare",
        Statement::Set(_) => "Set",
        Statement::VariableAssignment(_) => "VariableAssignment",
        Statement::If(_) => "If",
        Statement::While(_) => "While",
        Statement::Block(_) => "Block",
        Statement::Break(_) => "Break",
        Statement::Continue(_) => "Continue",
        Statement::Return(_) => "Return",
        Statement::TryCatch(_) => "TryCatch",
        Statement::Transaction(_) => "Transaction",
        Statement::Throw(_) => "Throw",
        Statement::Raiserror(_) => "Raiserror",
        Statement::Exec(_) => "Exec",
        Statement::BatchSeparator(_) => "BatchSeparator",
    }
}

fn emit_one(dialect: &str, common: &CommonStatement) -> Result<String, String> {
    match dialect {
        "mysql" => {
            let mut emitter = MySqlEmitter::new(MySqlEmitterConfig::default());
            emitter.emit(common).map_err(|e| e.to_string())
        }
        "postgresql" => {
            let mut emitter = PostgreSqlEmitter::new(PostgreSqlEmitterConfig::default());
            emitter.emit(common).map_err(|e| e.to_string())
        }
        "sqlite" => {
            let mut emitter = SqliteEmitter::new(SqliteEmitterConfig::default());
            emitter.emit(common).map_err(|e| e.to_string())
        }
        other => Err(format!("unsupported dialect: {other}")),
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        return Err("usage: tsql_emit <sql_path> <mysql|postgresql|sqlite>".to_string());
    }
    let path = &args[1];
    let dialect = args[2].as_str();
    if !matches!(dialect, "mysql" | "postgresql" | "sqlite") {
        return Err(format!("unsupported dialect: {dialect}"));
    }
    let sql = std::fs::read_to_string(path).map_err(|e| format!("failed to read {path}: {e}"))?;
    let (stmts, errors) = parse_with_errors(&sql);
    let parse_errors: Vec<String> = errors.iter().map(ToString::to_string).collect();
    let mut lowered_count = 0usize;
    let mut dialect_specific_count = 0usize;
    let mut ok_count = 0usize;
    let mut items = Vec::with_capacity(stmts.len());

    for (index, stmt) in stmts.iter().enumerate() {
        let source_kind = statement_kind(stmt);
        match to_common_sql(stmt) {
            None => items.push(EmittedItem {
                index,
                source_kind,
                lowered: false,
                dialect_specific: false,
                ok: false,
                output: "not lowered by to_common_sql".to_string(),
            }),
            Some(common) => {
                lowered_count += 1;
                let dialect_specific = matches!(common, CommonStatement::DialectSpecific { .. });
                if dialect_specific {
                    dialect_specific_count += 1;
                }
                match emit_one(dialect, &common) {
                    Ok(rendered) => {
                        ok_count += 1;
                        items.push(EmittedItem {
                            index,
                            source_kind,
                            lowered: true,
                            dialect_specific,
                            ok: true,
                            output: rendered,
                        });
                    }
                    Err(err) => items.push(EmittedItem {
                        index,
                        source_kind,
                        lowered: true,
                        dialect_specific,
                        ok: false,
                        output: err,
                    }),
                }
            }
        }
    }

    let report = EmitReport {
        dialect: dialect.to_string(),
        statement_count: stmts.len(),
        parse_errors,
        lowered_count,
        dialect_specific_count,
        ok_count,
        items,
    };
    let json = serde_json::to_string_pretty(&report).map_err(|e| format!("json error: {e}"))?;
    println!("{json}");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("tsql_emit: {err}");
            ExitCode::from(1)
        }
    }
}
