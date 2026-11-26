//! E2E conversion coverage gate over the dogfooding corpus.
//!
//! Measures the full conversion pipeline on every fixture under
//! `dogfooding/fixtures/` (including `edge_cases/`):
//!
//! ```text
//! T-SQL text --parse_with_errors--> tsql_parser::ast::Statement
//!            --to_common_sql--> common_sql::ast::Statement (lowered)
//!            --emit--> mysql / postgresql / sqlite SQL text
//! ```
//!
//! Statements are classified per fixture as: parse error / bridge `None`
//! (unsupported — histogrammed by T-SQL `Statement` variant name) / per-dialect
//! emit error / dialect-specific passthrough / converted (all three dialects
//! emitted successfully). "Dialect-specific passthrough" counts lowered
//! statements whose common AST is `Statement::DialectSpecific` — e.g. the
//! PostgreSQL emitter's graceful fallback that comments out the original
//! T-SQL instead of converting it. They are *not* conversions, so they are
//! shown as their own column and never counted toward `converted_all`. The
//! test prints a per-fixture summary table and the unsupported-variant
//! histogram to stdout.
//!
//! Intentionally broken fixtures (`incomplete_*.sql`, `edge_cases/`) must flow
//! through `parse_with_errors` without panicking — a panic on them fails this
//! test by definition.
//!
//! `dogfooding/coverage-baseline.json` is a **ratchet** baseline of per-fixture
//! `lowered` and `converted_all`: the test fails when either drops below the
//! stored value. Per-fixture `dialect_specific` is recorded for observability
//! only and is deliberately **not** ratcheted: real conversion work turns
//! passthrough into real conversions, so that count is expected to shrink.
//! Regenerate the baseline (and succeed) with:
//!
//! ```text
//! UPDATE_COVERAGE_BASELINE=1 cargo nextest run -p schema-diff \
//!   -E 'test(conversion_coverage)' -- --nocapture
//! ```
//!
//! This gate only measures. It never changes parser / emitter behavior to
//! raise the numbers — raising coverage is other tasks' job.

#![allow(clippy::unwrap_used)]
#![allow(clippy::panic)]
#![allow(clippy::expect_used)]

use std::collections::BTreeMap;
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
use tsql_parser::ast::to_common_sql;
use tsql_parser::ast::Statement;
use tsql_parser::parse_with_errors;

/// When this env var is set to `1`, the test regenerates the baseline file
/// (from the current measurement) and succeeds instead of ratcheting.
const UPDATE_BASELINE_ENV: &str = "UPDATE_COVERAGE_BASELINE";

/// Explanation embedded in the baseline JSON for future readers.
const BASELINE_COMMENT: &str = "Ratchet baseline: per-fixture lowered / converted_all \
minimums for schema-diff's conversion_coverage test. Never hand-edit downward. \
dialect_specific is recorded for observability only and is NOT ratcheted \
(real conversion work is expected to shrink it). \
Regenerate with UPDATE_COVERAGE_BASELINE=1 cargo nextest run -p schema-diff \
-E 'test(conversion_coverage)'";

/// Emitter order (and column order) used throughout: mysql, postgresql, sqlite.
const DIALECTS: [&str; 3] = ["mysql", "postgresql", "sqlite"];

// ===========================================================================
// Path helpers
// ===========================================================================

/// Workspace root, resolved from `CARGO_MANIFEST_DIR` (`crates/schema-diff`)
/// the same way `tsql-parser/tests/dogfood_quality.rs` reaches `dogfooding/`.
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
        .join("coverage-baseline.json")
}

/// Recursively collect `*.sql` fixtures under `root` as `(relative_key, path)`
/// pairs. Keys use forward slashes so the baseline JSON is stable across
/// platforms. Sorted by key for deterministic output order.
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
        .unwrap_or_else(|e| panic!("cannot list fixtures dir {}: {e}", dir.display()));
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

/// Per-fixture pipeline counters.
#[derive(Debug, Default)]
struct FixtureCounts {
    /// Successfully parsed statements (`parse_with_errors` statement list).
    statements: usize,
    /// `parse_with_errors` error count (reported separately, not in `statements`).
    parse_errors: usize,
    /// Statements that lowered to the common AST (`to_common_sql` → `Some`).
    lowered: usize,
    /// Lowered statements that are common AST `Statement::DialectSpecific`
    /// (graceful fallback: original T-SQL preserved as a commented-out block
    /// plus a guidance comment, not a real conversion).
    dialect_specific: usize,
    /// Statements where all three dialect emitters succeeded.
    converted_all: usize,
    /// Per-dialect emit failure counts, indexed by [`DIALECTS`].
    emit_failures: [usize; 3],
}

/// Name of the T-SQL `Statement` variant, for the unsupported histogram.
fn statement_variant(stmt: &Statement) -> &'static str {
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

/// Measure one fixture: parse → lower → emit through all three dialects.
///
/// Returns the per-fixture counters plus its unsupported-variant histogram
/// (T-SQL `Statement` variant name → count of `to_common_sql` → `None`).
/// Broken SQL never panics here: `parse_with_errors` returns errors as values.
fn measure_fixture(sql: &str) -> (FixtureCounts, BTreeMap<String, usize>) {
    let (stmts, errors) = parse_with_errors(sql);
    let mut counts = FixtureCounts {
        statements: stmts.len(),
        parse_errors: errors.len(),
        ..FixtureCounts::default()
    };
    let mut histogram: BTreeMap<String, usize> = BTreeMap::new();

    let mut mysql = MySqlEmitter::new(MySqlEmitterConfig::default());
    let mut pg = PostgreSqlEmitter::new(PostgreSqlEmitterConfig::default());
    let mut sqlite = SqliteEmitter::new(SqliteEmitterConfig::default());

    for stmt in &stmts {
        let Some(common) = to_common_sql(stmt) else {
            let variant = statement_variant(stmt).to_string();
            *histogram.entry(variant).or_insert(0) += 1;
            continue;
        };
        counts.lowered += 1;
        if matches!(common, CommonStatement::DialectSpecific { .. }) {
            counts.dialect_specific += 1;
        }
        let results = [
            mysql.emit(&common).is_ok(),
            pg.emit(&common).is_ok(),
            sqlite.emit(&common).is_ok(),
        ];
        for (i, ok) in results.iter().enumerate() {
            if !ok {
                counts.emit_failures[i] += 1;
            }
        }
        if results.iter().all(|ok| *ok) {
            counts.converted_all += 1;
        }
    }

    (counts, histogram)
}

// ===========================================================================
// Baseline (ratchet)
// ===========================================================================

#[derive(Debug, Serialize, Deserialize)]
struct CoverageBaseline {
    /// Human note embedded in the file (see [`BASELINE_COMMENT`]).
    #[serde(default)]
    comment: String,
    /// Fixture relative key → ratchet minimums.
    fixtures: BTreeMap<String, FixtureBaseline>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FixtureBaseline {
    lowered: usize,
    converted_all: usize,
    /// Recorded for observability only — never ratcheted. Real conversions
    /// turn `DialectSpecific` passthrough into lowered statements, so this
    /// count is expected to *shrink* over time; a ratchet here would lock
    /// passthrough in place and punish genuine conversion work.
    #[serde(default)]
    dialect_specific: usize,
}

fn baseline_from(per_fixture: &BTreeMap<String, FixtureCounts>) -> CoverageBaseline {
    let fixtures = per_fixture
        .iter()
        .map(|(name, counts)| {
            (
                name.clone(),
                FixtureBaseline {
                    lowered: counts.lowered,
                    converted_all: counts.converted_all,
                    dialect_specific: counts.dialect_specific,
                },
            )
        })
        .collect();
    CoverageBaseline {
        comment: BASELINE_COMMENT.to_string(),
        fixtures,
    }
}

// ===========================================================================
// The gate
// ===========================================================================

#[test]
fn conversion_coverage_gate() {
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
    let mut histogram: BTreeMap<String, usize> = BTreeMap::new();
    let mut per_fixture: BTreeMap<String, FixtureCounts> = BTreeMap::new();

    println!(
        "=== conversion coverage: {} fixtures under dogfooding/fixtures ===",
        fixtures.len()
    );
    println!(
        "{:<nw$}  {:>10} {:>12} {:>7} {:>16} {:>13} {:>10} {:>6} {:>11}",
        "fixture",
        "statements",
        "parse_errors",
        "lowered",
        "dialect_specific",
        "converted_all",
        "mysql_fail",
        "pg_fail",
        "sqlite_fail",
        nw = name_width
    );

    for (name, path) in &fixtures {
        let sql = fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("cannot read fixture {}: {e}", path.display()));
        let (counts, fixture_hist) = measure_fixture(&sql);
        for (variant, n) in fixture_hist {
            *histogram.entry(variant).or_insert(0) += n;
        }
        totals.statements += counts.statements;
        totals.parse_errors += counts.parse_errors;
        totals.lowered += counts.lowered;
        totals.dialect_specific += counts.dialect_specific;
        totals.converted_all += counts.converted_all;
        for i in 0..DIALECTS.len() {
            totals.emit_failures[i] += counts.emit_failures[i];
        }
        println!(
            "{:<nw$}  {:>10} {:>12} {:>7} {:>16} {:>13} {:>10} {:>6} {:>11}",
            name,
            counts.statements,
            counts.parse_errors,
            counts.lowered,
            counts.dialect_specific,
            counts.converted_all,
            counts.emit_failures[0],
            counts.emit_failures[1],
            counts.emit_failures[2],
            nw = name_width
        );
        per_fixture.insert(name.clone(), counts);
    }

    println!("{}", "-".repeat(name_width + 95));
    println!(
        "{:<nw$}  {:>10} {:>12} {:>7} {:>16} {:>13} {:>10} {:>6} {:>11}",
        "TOTAL",
        totals.statements,
        totals.parse_errors,
        totals.lowered,
        totals.dialect_specific,
        totals.converted_all,
        totals.emit_failures[0],
        totals.emit_failures[1],
        totals.emit_failures[2],
        nw = name_width
    );

    println!();
    println!("=== unsupported histogram (to_common_sql -> None, by T-SQL Statement variant) ===");
    let mut hist_rows: Vec<(&String, &usize)> = histogram.iter().collect();
    // Deterministic display: count descending, then variant name ascending.
    hist_rows.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    if hist_rows.is_empty() {
        println!("  (none — every parsed statement lowered)");
    }
    for (variant, count) in &hist_rows {
        println!("  {variant:<20} {count:>5}");
    }

    let baseline = baseline_from(&per_fixture);
    let update_mode = std::env::var(UPDATE_BASELINE_ENV).is_ok_and(|v| v == "1");

    if update_mode {
        let json = serde_json::to_string_pretty(&baseline).expect("serialize baseline");
        fs::write(baseline_path(), json + "\n")
            .unwrap_or_else(|e| panic!("cannot write baseline {}: {e}", baseline_path().display()));
        println!();
        println!("baseline regenerated: {}", baseline_path().display());
        return;
    }

    let raw = fs::read_to_string(baseline_path()).unwrap_or_else(|e| {
        panic!(
            "cannot read baseline {} (generate it first with {UPDATE_BASELINE_ENV}=1): {e}",
            baseline_path().display()
        )
    });
    let stored: CoverageBaseline =
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("corrupt baseline JSON: {e}"));

    // Ratchet: current per-fixture counts must never be below the baseline.
    let mut regressions: Vec<String> = Vec::new();
    for (name, base) in &stored.fixtures {
        let (cur_lowered, cur_converted) = per_fixture
            .get(name)
            .map_or((0, 0), |c| (c.lowered, c.converted_all));
        if cur_lowered < base.lowered {
            regressions.push(format!(
                "{name}: lowered {cur_lowered} < baseline {}",
                base.lowered
            ));
        }
        if cur_converted < base.converted_all {
            regressions.push(format!(
                "{name}: converted_all {cur_converted} < baseline {}",
                base.converted_all
            ));
        }
    }
    assert!(
        regressions.is_empty(),
        "conversion coverage regression ({} fixture(s)):\n  {}",
        regressions.len(),
        regressions.join("\n  ")
    );

    let new_fixtures: Vec<&str> = per_fixture
        .keys()
        .filter(|k| !stored.fixtures.contains_key(k.as_str()))
        .map(String::as_str)
        .collect();
    if !new_fixtures.is_empty() {
        println!();
        println!(
            "note: new fixtures not in baseline (unlocked until next {UPDATE_BASELINE_ENV}=1): {new_fixtures:?}"
        );
    }
    println!();
    println!(
        "ratchet OK: {} baseline fixture(s), no regression",
        stored.fixtures.len()
    );
}
