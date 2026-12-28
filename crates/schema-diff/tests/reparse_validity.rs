#![allow(clippy::unwrap_used)]
#![allow(clippy::panic)]
#![allow(clippy::expect_used)]

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use common_sql::ast::Statement as CommonStatement;
use mysql_emitter::EmitterConfig as MySqlEmitterConfig;
use mysql_emitter::MySqlEmitter;
use postgresql_emitter::EmissionConfig as PostgreSqlEmitterConfig;
use postgresql_emitter::PostgreSqlEmitter;
use serde::{Deserialize, Serialize};
use sqlite_emitter::EmitterConfig as SqliteEmitterConfig;
use sqlite_emitter::SqliteEmitter;
use sqlparser::ast::Statement as SqlParserStatement;
use sqlparser::dialect::{MySqlDialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::parser::Parser;
use tsql_parser::ast::to_common_sql;
use tsql_parser::parse_with_errors;

const DIALECTS: [&str; 3] = ["mysql", "postgresql", "sqlite"];

const UPDATE_BASELINE_ENV: &str = "UPDATE_REPARSE_BASELINE";

const BASELINE_COMMENT: &str = "Ratchet baseline: per-dialect reparse attempts/ok/err \
minimums plus classified known failures for schema-diff's reparse_validity test. \
Never hand-edit attempts/ok/err or remove known_failures entries. \
classification is one of: emitter bug | checker limit | broken fixture origin. \
New failures are never absorbed silently — the gate fails on any failure identity \
missing from known_failures. err decreasing is an improvement: the gate passes \
but asks you to regenerate. \
Regenerate with UPDATE_REPARSE_BASELINE=1 cargo nextest run -p schema-diff \
-E 'test(reparse_validity)'";

#[derive(Clone, Copy)]
struct DialectCase {
    name: &'static str,
    slot: usize,
    parser_dialect: SqlDialect,
}

#[derive(Clone, Copy)]
enum SqlDialect {
    MySql,
    PostgreSql,
    Sqlite,
}

impl SqlDialect {
    fn parse(&self, text: &str) -> Result<Vec<SqlParserStatement>, String> {
        match self {
            SqlDialect::MySql => Parser::parse_sql(&MySqlDialect {}, text),
            SqlDialect::PostgreSql => Parser::parse_sql(&PostgreSqlDialect {}, text),
            SqlDialect::Sqlite => Parser::parse_sql(&SQLiteDialect {}, text),
        }
        .map_err(|e| e.to_string())
    }
}

const DIALECT_CASES: [DialectCase; 3] = [
    DialectCase {
        name: "mysql",
        slot: 0,
        parser_dialect: SqlDialect::MySql,
    },
    DialectCase {
        name: "postgresql",
        slot: 1,
        parser_dialect: SqlDialect::PostgreSql,
    },
    DialectCase {
        name: "sqlite",
        slot: 2,
        parser_dialect: SqlDialect::Sqlite,
    },
];

fn workspace_root() -> PathBuf {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    dir.pop(); // crates/
    dir.pop(); // workspace root
    dir
}

fn fixtures_dir() -> PathBuf {
    workspace_root().join("dogfooding").join("fixtures")
}

fn baseline_path() -> PathBuf {
    workspace_root()
        .join("dogfooding")
        .join("reparse-baseline.json")
}

fn collect_fixtures(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    walk_dir(root, root, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn walk_dir(dir: &Path, root: &Path, out: &mut Vec<(String, PathBuf)>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read fixtures dir {}: {e}", dir.display()))
        .collect::<Result<_, _>>()
        .unwrap_or_else(|e| panic!("cannot read fixtures dir {}: {e}", dir.display()));
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            walk_dir(&path, root, out);
        } else if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("sql"))
        {
            let rel = path
                .strip_prefix(root)
                .expect("fixture lives under fixtures root")
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path));
        }
    }
}

#[derive(Debug, Default)]
struct FixtureCounts {
    lowered_concrete: usize,
    converted: usize,
    reparse_ok: usize,
    reparse_failures: [usize; 3],
}

#[derive(Debug)]
struct ReparseFailure {
    fixture: String,
    stmt_index: usize,
    dialect: &'static str,
    sql: String,
    reason: String,
}

impl ReparseFailure {
    fn identity(&self) -> (&str, usize, &str) {
        (&self.fixture, self.stmt_index, self.dialect)
    }
}

fn measure_fixture(fixture: &str, sql: &str, failures: &mut Vec<ReparseFailure>) -> FixtureCounts {
    let (stmts, _errors) = parse_with_errors(sql);
    let mut counts = FixtureCounts::default();

    let mut mysql = MySqlEmitter::new(MySqlEmitterConfig::default());
    let mut pg = PostgreSqlEmitter::new(PostgreSqlEmitterConfig::default());
    let mut sqlite = SqliteEmitter::new(SqliteEmitterConfig::default());

    for (idx, stmt) in stmts.iter().enumerate() {
        let Some(common) = to_common_sql(stmt) else {
            continue;
        };
        if matches!(common, CommonStatement::DialectSpecific { .. }) {
            continue;
        }
        counts.lowered_concrete += 1;

        let emitted: [Option<String>; 3] = [
            mysql.emit(&common).ok(),
            pg.emit(&common).ok(),
            sqlite.emit(&common).ok(),
        ];
        let texts: [String; 3] = match emitted {
            [Some(a), Some(b), Some(c)] => [a, b, c],
            _ => continue,
        };
        counts.converted += 1;

        for (case, text) in DIALECT_CASES.iter().zip(texts.iter()) {
            let failure = |reason: String| ReparseFailure {
                fixture: fixture.to_string(),
                stmt_index: idx,
                dialect: case.name,
                sql: text.clone(),
                reason,
            };
            match case.parser_dialect.parse(text) {
                Ok(parsed) if !parsed.is_empty() => counts.reparse_ok += 1,
                Ok(_) => {
                    counts.reparse_failures[case.slot] += 1;
                    failures.push(failure("0 statements parsed".to_string()));
                }
                Err(reason) => {
                    counts.reparse_failures[case.slot] += 1;
                    failures.push(failure(reason));
                }
            }
        }
    }

    counts
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DialectBaseline {
    attempts: usize,
    ok: usize,
    err: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct KnownFailure {
    fixture: String,
    stmt_index: usize,
    dialect: String,
    classification: String,
    #[serde(default)]
    note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReparseBaseline {
    comment: String,
    dialects: BTreeMap<String, DialectBaseline>,
    known_failures: Vec<KnownFailure>,
}

fn known_failure_sort_key(k: &KnownFailure) -> (String, usize, usize) {
    let dialect_pos = DIALECTS
        .iter()
        .position(|d| *d == k.dialect)
        .unwrap_or(usize::MAX);
    (k.fixture.clone(), k.stmt_index, dialect_pos)
}

fn load_baseline() -> ReparseBaseline {
    let raw = fs::read_to_string(baseline_path()).unwrap_or_else(|e| {
        panic!(
            "cannot read baseline {} (generate it first with {UPDATE_BASELINE_ENV}=1 \
             cargo nextest run -p schema-diff -E 'test(reparse_validity)'): {e}",
            baseline_path().display()
        )
    });
    let baseline: ReparseBaseline =
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("corrupt baseline JSON: {e}"));
    for (name, d) in &baseline.dialects {
        assert!(
            d.ok + d.err == d.attempts,
            "corrupt baseline: dialect {name} has ok {ok} + err {err} != attempts {attempts}",
            ok = d.ok,
            err = d.err,
            attempts = d.attempts
        );
    }
    baseline
}

fn find_known<'a>(
    baseline: &'a ReparseBaseline,
    identity: (&str, usize, &str),
) -> Option<&'a KnownFailure> {
    baseline
        .known_failures
        .iter()
        .find(|k| k.fixture == identity.0 && k.stmt_index == identity.1 && k.dialect == identity.2)
}

fn regenerate_baseline(totals: &FixtureCounts, failures: &[ReparseFailure]) {
    let previous: Option<ReparseBaseline> = fs::read_to_string(baseline_path())
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok());

    let mut known_failures: Vec<KnownFailure> = Vec::new();
    for f in failures {
        let carried = previous
            .as_ref()
            .and_then(|p| find_known(p, f.identity()))
            .map(|k| (k.classification.clone(), k.note.clone()));
        let (classification, note) = carried.unwrap_or_else(|| {
            println!(
                "WARNING: known-failure entry written as \"unclassified\": {} #{} {} — \
                 classify it (edit classification/note only) and re-run with \
                 {UPDATE_BASELINE_ENV}=1",
                f.fixture, f.stmt_index, f.dialect
            );
            ("unclassified".to_string(), f.reason.clone())
        });
        known_failures.push(KnownFailure {
            fixture: f.fixture.clone(),
            stmt_index: f.stmt_index,
            dialect: f.dialect.to_string(),
            classification,
            note,
        });
    }
    known_failures.sort_by_key(known_failure_sort_key);

    let mut dialects = BTreeMap::new();
    for (slot, name) in DIALECTS.iter().enumerate() {
        dialects.insert(
            (*name).to_string(),
            DialectBaseline {
                attempts: totals.converted,
                ok: totals.converted - totals.reparse_failures[slot],
                err: totals.reparse_failures[slot],
            },
        );
    }

    let baseline = ReparseBaseline {
        comment: BASELINE_COMMENT.to_string(),
        dialects,
        known_failures,
    };
    let json = serde_json::to_string_pretty(&baseline).expect("serialize baseline");
    fs::write(baseline_path(), json + "\n")
        .unwrap_or_else(|e| panic!("cannot write baseline {}: {e}", baseline_path().display()));
    println!("baseline regenerated: {}", baseline_path().display());
}

fn print_failures(failures: &[ReparseFailure], baseline: Option<&ReparseBaseline>) {
    if failures.is_empty() {
        return;
    }
    println!();
    println!("=== reparse failures ({}) ===", failures.len());
    for f in failures {
        let status = match baseline.and_then(|b| find_known(b, f.identity())) {
            Some(k) => format!("known failure ({})", k.classification),
            None => "NEW FAILURE (not in baseline)".to_string(),
        };
        println!("---");
        println!("fixture: {}", f.fixture);
        println!("statement index: {}", f.stmt_index);
        println!("dialect: {}", f.dialect);
        println!("emitted SQL:");
        println!("{}", f.sql);
        println!("reparse error: {}", f.reason);
        println!("status: {status}");
    }
}

#[test]
fn reparse_validity() {
    let root = fixtures_dir();
    assert!(root.is_dir(), "fixtures dir missing: {}", root.display());
    let fixtures = collect_fixtures(&root);
    assert!(
        !fixtures.is_empty(),
        "no .sql fixtures found under {}",
        root.display()
    );

    let name_width = fixtures
        .iter()
        .map(|(name, _)| name.len())
        .max()
        .unwrap_or(0);

    let mut totals = FixtureCounts::default();
    let mut failures: Vec<ReparseFailure> = Vec::new();

    println!(
        "=== reparse validity: {} fixtures under dogfooding/fixtures ===",
        fixtures.len()
    );
    println!(
        "{:<nw$}  {:>18} {:>10} {:>11} {:>9} {:>9} {:>9}",
        "fixture",
        "lowered_concrete",
        "converted",
        "reparse_ok",
        "mysql_bad",
        "pg_bad",
        "sqlite_bad",
        nw = name_width
    );

    for (name, path) in &fixtures {
        let sql = fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("cannot read fixture {}: {e}", path.display()));
        let counts = measure_fixture(name, &sql, &mut failures);
        totals.lowered_concrete += counts.lowered_concrete;
        totals.converted += counts.converted;
        totals.reparse_ok += counts.reparse_ok;
        for i in 0..DIALECTS.len() {
            totals.reparse_failures[i] += counts.reparse_failures[i];
        }
        println!(
            "{:<nw$}  {:>18} {:>10} {:>11} {:>9} {:>9} {:>9}",
            name,
            counts.lowered_concrete,
            counts.converted,
            counts.reparse_ok,
            counts.reparse_failures[0],
            counts.reparse_failures[1],
            counts.reparse_failures[2],
            nw = name_width
        );
    }

    let total_reparse_attempts = totals.reparse_ok + totals.reparse_failures.iter().sum::<usize>();
    println!("{}", "-".repeat(name_width + 80));
    println!(
        "{:<nw$}  {:>18} {:>10} {:>11} {:>9} {:>9} {:>9}",
        "TOTAL",
        totals.lowered_concrete,
        totals.converted,
        totals.reparse_ok,
        totals.reparse_failures[0],
        totals.reparse_failures[1],
        totals.reparse_failures[2],
        nw = name_width
    );
    println!();
    println!(
        "reparse: {total_reparse_attempts} attempt(s) = converted {} statement(s) x 3 dialect(s)",
        totals.converted
    );

    if std::env::var(UPDATE_BASELINE_ENV).as_deref() == Ok("1") {
        print_failures(&failures, None);
        regenerate_baseline(&totals, &failures);
        return;
    }

    let baseline = load_baseline();

    print_failures(&failures, Some(&baseline));

    let known_identities: HashSet<(&str, usize, &str)> = baseline
        .known_failures
        .iter()
        .map(|k| (k.fixture.as_str(), k.stmt_index, k.dialect.as_str()))
        .collect();
    let new_failures: Vec<&ReparseFailure> = failures
        .iter()
        .filter(|f| !known_identities.contains(&f.identity()))
        .collect();
    assert!(
        new_failures.is_empty(),
        "{} NEW reparse failure(s) not in the baseline ({} of {} attempt(s) failed). \
         Details printed above (fixture / statement index / dialect / SQL / error). \
         New failures are never absorbed silently: fix the emitter, or — only if the \
         failure is genuinely expected — classify it (classification: emitter bug | \
         checker limit | broken fixture origin) in {} and regenerate with \
         {UPDATE_BASELINE_ENV}=1",
        new_failures.len(),
        failures.len(),
        total_reparse_attempts,
        baseline_path().display()
    );

    let mut violations: Vec<String> = Vec::new();
    for (slot, name) in DIALECTS.iter().enumerate() {
        let Some(current) = baseline.dialects.get(*name) else {
            violations.push(format!(
                "baseline is missing dialect {name} (regenerate with {UPDATE_BASELINE_ENV}=1)"
            ));
            continue;
        };
        let err = totals.reparse_failures[slot];
        let ok = totals.converted - totals.reparse_failures[slot];
        if err > current.err {
            violations.push(format!(
                "{name}: reparse err {err} > baseline {}",
                current.err
            ));
        }
        if ok < current.ok {
            violations.push(format!("{name}: reparse ok {ok} < baseline {}", current.ok));
        }
    }
    assert!(
        violations.is_empty(),
        "reparse ratchet regression(s):\n  - {}",
        violations.join("\n  - ")
    );

    let mut improvements: Vec<String> = Vec::new();
    for (slot, name) in DIALECTS.iter().enumerate() {
        let Some(current) = baseline.dialects.get(*name) else {
            continue;
        };
        let err = totals.reparse_failures[slot];
        let ok = totals.converted - totals.reparse_failures[slot];
        if err < current.err {
            improvements.push(format!("{name}: err {err} < baseline {}", current.err));
        }
        if ok > current.ok {
            improvements.push(format!("{name}: ok {ok} > baseline {}", current.ok));
        }
    }
    let fixed_known: Vec<&KnownFailure> = baseline
        .known_failures
        .iter()
        .filter(|k| {
            !failures.iter().any(|f| {
                f.fixture == k.fixture && f.stmt_index == k.stmt_index && f.dialect == k.dialect
            })
        })
        .collect();
    for k in &fixed_known {
        improvements.push(format!(
            "known failure fixed: {} #{} {}",
            k.fixture, k.stmt_index, k.dialect
        ));
    }
    if !improvements.is_empty() {
        println!();
        println!("=== reparse improvements detected ===");
        for msg in &improvements {
            println!("  - {msg}");
        }
        println!(
            "regenerate the baseline to lock the improvement in: \
             {UPDATE_BASELINE_ENV}=1 cargo nextest run -p schema-diff \
             -E 'test(reparse_validity)'"
        );
    }

    println!();
    println!(
        "ratchet OK: {} known failure(s) tolerated, {total_reparse_attempts} attempt(s), \
         no regression",
        baseline.known_failures.len()
    );
}
