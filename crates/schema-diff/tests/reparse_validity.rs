//! L2 output-validity gate: reparse every converted statement's emitted SQL
//! with an independent parser — as a **baseline ratchet**.
//!
//! The `conversion_coverage` gate measures *emit success* only: a statement is
//! `converted` when the bridge lowered it and all three dialect emitters
//! returned `Ok`. It never checks that the emitted SQL is actually well-formed
//! for its target dialect. This test closes that gap (goal L2, "output
//! validity (reparse)"): every converted statement × dialect pair is re-parsed
//! by [`sqlparser`] — an independent third-party parser sharing no code with
//! our emitters — under the matching dialect (`MySqlDialect` /
//! `PostgreSqlDialect` / `SQLiteDialect`).
//!
//! Classification follows `conversion_coverage.rs`: fixtures under
//! `dogfooding/fixtures/` are collected recursively; each fixture runs
//! `parse_with_errors` → `to_common_sql` → three-emitter emit. "Converted"
//! means bridge success AND common AST is not `DialectSpecific` AND all three
//! emitters returned `Ok`. `DialectSpecific` passthrough (e.g. the pg
//! emitter's commented-out fallback text) is out of scope by definition: it is
//! not SQL the emitters claim to have converted. Parse-error statements and
//! bridge `None` (unsupported) statements never reach the emitters.
//!
//! # Ratchet semantics (task t9)
//!
//! A strict "all attempts must pass" assertion cannot gate a codebase with
//! known unfixed emitter defects: it fails on every run and gates nothing.
//! This test therefore ratchets against `dogfooding/reparse-baseline.json`,
//! which records per-dialect `attempts` / `ok` / `err` minimums plus a
//! classified list of known failures (fixture / statement index / dialect /
//! classification / note). The gate fails when:
//!
//! 1. **New failure** — a measured failure whose (fixture, statement index,
//!    dialect) identity is absent from the baseline's known list. New failures
//!    are never silently absorbed into the baseline: classify them, then
//!    regenerate explicitly. The full diagnostic block (fixture / index /
//!    dialect / emitted SQL / parser error) is printed for each new failure.
//! 2. **Per-dialect regression** — `err` above the baseline, or `ok` below
//!    the baseline, for any dialect.
//!
//! A per-dialect `err` *decrease* (or a known-failure identity disappearing)
//! is an improvement: the gate passes but prints a message asking to
//! regenerate the baseline so the improvement is locked in. Improvements are
//! never absorbed silently either — they stay visible until regeneration.
//!
//! # Regeneration
//!
//! ```text
//! UPDATE_REPARSE_BASELINE=1 cargo nextest run -p schema-diff \
//!     -E 'test(reparse_validity)'
//! ```
//!
//! Regeneration rebuilds the baseline from the current measurement (same
//! convention as `conversion_coverage.rs` / `UPDATE_COVERAGE_BASELINE=1`).
//! `classification` and `note` are carried forward from the existing baseline
//! by identity; identities never seen before are written with classification
//! `"unclassified"` and announced loudly on stdout — they must be classified
//! (by editing the baseline, classification/note only) and re-regenerated.
//!
//! # Known failures (measured 2026-11-28)
//!
//! All are invalid SQL *as emitted* — none are sqlparser dialect limitations
//! (cross-checked against the real SQLite engine on 2026-11-27 during t4).
//!
//! 1. `edge_cases/unicode.sql` statement 9 — mysql / postgresql / sqlite
//!    (3 failures). The hex-literal INSERT `INSERT INTO users (id, data)
//!    VALUES (1, 0x48656C6C6F)` is valid T-SQL, but the bridge's
//!    `convert_insert_source` (`tsql-parser/src/ast/to_common_sql.rs`) drops
//!    any VALUES row containing a non-convertible expression (`Literal::Hex`
//!    → `None`), leaving `Values(vec![])`; the emitters render a dangling
//!    `VALUES ` with no zero-row guard. Classification: emitter-side defect,
//!    origin in the bridge. Planned fix: task t7 adds `Literal::Hex` support,
//!    which makes the row convert and removes all 3 without touching this
//!    gate.
//! 2. `sp_complex_logic.sql` statement 15 — mysql (1 failure).
//!    `FROM #eligible_customers` is emitted verbatim (mysql-emitter
//!    `render_qualified_name` does not quote or route temp tables through the
//!    existing `convert_temp_table` converter); in MySQL `#` starts a line
//!    comment, so the statement truncates mid-`FROM`. Classification: emitter
//!    bug.
//!
//! History: the strict version of this gate (added in t4) measured 47/324
//! failures (mysql 2 / postgresql 1 / sqlite 44). 43 of the sqlite failures
//! were the `datetime('now')()` double-call — the sqlite emitter mapped
//! `GETDATE` to the *call expression* `datetime('now')` and the generic
//! renderer appended its own `()`. Fixed in t4 (`FunctionMapping::CompleteCall`);
//! the remaining 4 above are the current baseline.
//!
//! Intentionally broken fixtures (`incomplete_*.sql`, `edge_cases/`) must flow
//! through `parse_with_errors` without panicking — a panic on them fails this
//! test by definition, exactly like `conversion_coverage.rs`.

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

/// Emitter order (and column order) used throughout: mysql, postgresql, sqlite.
const DIALECTS: [&str; 3] = ["mysql", "postgresql", "sqlite"];

/// When this env var is set to `1`, the test regenerates the baseline file
/// (from the current measurement) and succeeds instead of ratcheting.
const UPDATE_BASELINE_ENV: &str = "UPDATE_REPARSE_BASELINE";

/// Explanation embedded in the baseline JSON for future readers.
const BASELINE_COMMENT: &str = "Ratchet baseline: per-dialect reparse attempts/ok/err \
minimums plus classified known failures for schema-diff's reparse_validity test. \
Never hand-edit attempts/ok/err or remove known_failures entries. \
classification is one of: emitter bug | checker limit | broken fixture origin. \
New failures are never absorbed silently — the gate fails on any failure identity \
missing from known_failures. err decreasing is an improvement: the gate passes \
but asks you to regenerate. \
Regenerate with UPDATE_REPARSE_BASELINE=1 cargo nextest run -p schema-diff \
-E 'test(reparse_validity)'";

// ===========================================================================
// sqlparser dialect mapping
// ===========================================================================

/// The three target dialects paired with their sqlparser parser dialect and
/// the emitter that produces SQL for them.
#[derive(Clone, Copy)]
struct DialectCase {
    /// Column name, matching [`DIALECTS`] order.
    name: &'static str,
    /// sqlparser dialect whose grammar the emitter targets.
    parser_dialect: SqlDialect,
}

/// Which sqlparser [`Dialect`](sqlparser::dialect::Dialect) to instantiate for
/// a reparse round.
#[derive(Clone, Copy)]
enum SqlDialect {
    MySql,
    PostgreSql,
    Sqlite,
}

impl SqlDialect {
    /// Parse `text` under this dialect; errors are stringified for reporting.
    fn parse(&self, text: &str) -> Result<Vec<SqlParserStatement>, String> {
        match self {
            SqlDialect::MySql => Parser::parse_sql(&MySqlDialect {}, text),
            SqlDialect::PostgreSql => Parser::parse_sql(&PostgreSqlDialect {}, text),
            SqlDialect::Sqlite => Parser::parse_sql(&SQLiteDialect {}, text),
        }
        .map_err(|e| e.to_string())
    }
}

/// Dialect cases in [`DIALECTS`] order.
const DIALECT_CASES: [DialectCase; 3] = [
    DialectCase {
        name: "mysql",
        parser_dialect: SqlDialect::MySql,
    },
    DialectCase {
        name: "postgresql",
        parser_dialect: SqlDialect::PostgreSql,
    },
    DialectCase {
        name: "sqlite",
        parser_dialect: SqlDialect::Sqlite,
    },
];

// ===========================================================================
// Path helpers (same convention as conversion_coverage.rs)
// ===========================================================================

/// Workspace root, resolved from `CARGO_MANIFEST_DIR` (`crates/schema-diff`)
/// the same way `conversion_coverage.rs` reaches `dogfooding/`.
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

/// Recursively collect `*.sql` fixtures under `root` as `(relative_key, path)`
/// pairs. Keys use forward slashes so ordering is stable across platforms.
/// Sorted by key for deterministic output order.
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

// ===========================================================================
// Measurement
// ===========================================================================

/// Per-fixture counters for the reparse gate.
#[derive(Debug, Default)]
struct FixtureCounts {
    /// Statements that lowered to the common AST and are not
    /// `DialectSpecific`, i.e. real conversion candidates.
    lowered_concrete: usize,
    /// Candidates where all three dialect emitters succeeded ("converted").
    converted: usize,
    /// Reparse attempts that returned `Ok` with at least one statement.
    reparse_ok: usize,
    /// Reparse attempts that failed (error or empty result), indexed by
    /// [`DIALECTS`].
    reparse_failures: [usize; 3],
}

/// One failed reparse with full diagnostic context.
#[derive(Debug)]
struct ReparseFailure {
    /// Fixture relative key (e.g. `edge_cases/trailing_comma.sql`).
    fixture: String,
    /// Index of the T-SQL statement within its fixture's parse result.
    stmt_index: usize,
    /// Dialect column name (see [`DIALECTS`]).
    dialect: &'static str,
    /// The emitted SQL text that failed to reparse, verbatim.
    sql: String,
    /// The sqlparser error, or "0 statements parsed" for empty results.
    reason: String,
}

impl ReparseFailure {
    /// Identity used to match against the baseline's known-failure list.
    fn identity(&self) -> (&str, usize, &str) {
        (&self.fixture, self.stmt_index, self.dialect)
    }
}

/// Measure one fixture: parse → lower → emit → reparse all converted
/// statements. Returns the per-fixture counters plus any reparse failures.
/// Broken SQL never panics here: `parse_with_errors` returns errors as values.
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

        // Emit failure in any dialect: not "converted", out of scope here.
        // `conversion_coverage` tracks emit failures; this gate measures
        // validity of what *was* converted. The three emitters have distinct
        // error types, so map to `Option<String>` first.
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
            // The DIALECT_CASES order matches the reparse_failures slots;
            // resolve the slot by name to stay correct even if the arrays
            // are reordered later.
            let slot = DIALECTS
                .iter()
                .position(|d| *d == case.name)
                .expect("dialect case name exists in DIALECTS");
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
                    counts.reparse_failures[slot] += 1;
                    failures.push(failure("0 statements parsed".to_string()));
                }
                Err(reason) => {
                    counts.reparse_failures[slot] += 1;
                    failures.push(failure(reason));
                }
            }
        }
    }

    counts
}

// ===========================================================================
// Baseline
// ===========================================================================

/// Per-dialect ratchet minimums recorded in the baseline.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DialectBaseline {
    /// Converted statements re-parsed under this dialect (attempts = ok + err).
    attempts: usize,
    /// Attempts that parsed to at least one statement.
    ok: usize,
    /// Attempts that errored or parsed to zero statements.
    err: usize,
}

/// One classified known failure recorded in the baseline.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct KnownFailure {
    /// Fixture relative key.
    fixture: String,
    /// Index of the T-SQL statement within its fixture's parse result.
    stmt_index: usize,
    /// Dialect column name (see [`DIALECTS`]).
    dialect: String,
    /// One of: `emitter bug` | `checker limit` | `broken fixture origin`.
    classification: String,
    /// Root-cause note (component, mechanism, planned fix if any).
    #[serde(default)]
    note: String,
}

/// The baseline file backing the reparse-validity ratchet.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReparseBaseline {
    /// [`BASELINE_COMMENT`] — explains the ratchet contract to future readers.
    comment: String,
    /// Per-dialect minimums, keyed by dialect name (sorted: mysql,
    /// postgresql, sqlite).
    dialects: BTreeMap<String, DialectBaseline>,
    /// Classified known failures the gate tolerates.
    known_failures: Vec<KnownFailure>,
}

/// Sort key putting known failures in (fixture, statement index, dialect
/// column) order — dialect column order per [`DIALECTS`], not alphabetical.
fn known_failure_sort_key(k: &KnownFailure) -> (String, usize, usize) {
    let dialect_pos = DIALECTS
        .iter()
        .position(|d| *d == k.dialect)
        .unwrap_or(usize::MAX);
    (k.fixture.clone(), k.stmt_index, dialect_pos)
}

/// Load the baseline, panicking with the regeneration hint when absent and
/// validating the per-dialect arithmetic (`ok + err == attempts`).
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

/// Identity lookup in a baseline's known-failure list.
fn find_known<'a>(
    baseline: &'a ReparseBaseline,
    identity: (&str, usize, &str),
) -> Option<&'a KnownFailure> {
    baseline
        .known_failures
        .iter()
        .find(|k| k.fixture == identity.0 && k.stmt_index == identity.1 && k.dialect == identity.2)
}

/// Rebuild the baseline from the current measurement. `classification` and
/// `note` are carried forward from the existing baseline by identity;
/// identities never seen before are written as `"unclassified"` and announced
/// loudly — they must be classified (edit classification/note only) and
/// re-regenerated before the change lands.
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

/// Print the full diagnostic block for every measured failure, marking each
/// as a baseline-known failure or a new (unclassified) one.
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

// ===========================================================================
// The gate
// ===========================================================================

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

    // ---- regeneration mode -------------------------------------------------
    if std::env::var(UPDATE_BASELINE_ENV).as_deref() == Ok("1") {
        print_failures(&failures, None);
        regenerate_baseline(&totals, &failures);
        return;
    }

    // ---- ratchet mode ------------------------------------------------------
    let baseline = load_baseline();

    print_failures(&failures, Some(&baseline));

    // (1) Identity-based new-failure detection: a failure whose (fixture,
    // statement index, dialect) is absent from the baseline's known list is a
    // new failure — never absorbed silently into the baseline.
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

    // (2) Per-dialect count ratchet: err above baseline or ok below baseline
    // is a regression.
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

    // (3) Improvements (err decreased, or a known failure disappeared): pass,
    // but prompt regeneration so the improvement is locked in — never absorb
    // it silently.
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
