import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ASE_TYPE_PROBES = [
    ("tinyint", "tinyint", "supported", "TinyInt"),
    ("smallint", "smallint", "supported", "SmallInt"),
    ("int", "int", "supported", "Int"),
    ("integer", "integer", "supported", "Int"),
    ("bigint", "bigint", "supported", "BigInt"),
    ("unsigned smallint", "unsigned smallint", "supported", "SmallInt"),
    ("unsigned int", "unsigned int", "supported", "Int"),
    ("unsigned bigint", "unsigned bigint", "supported", "BigInt"),
    ("decimal", "decimal(10,2)", "supported", "Decimal"),
    ("numeric", "numeric(12,2)", "supported", "Numeric"),
    ("real", "real", "supported", "Real"),
    ("double precision", "double precision", "supported", "DoublePrecision"),
    ("float", "float", "supported", "DoublePrecision"),
    ("char", "char(10)", "supported", "Char"),
    ("character", "character(10)", "supported", "Char"),
    ("varchar", "varchar(50)", "supported", "VarChar"),
    ("char varying", "char varying(50)", "supported", "VarChar"),
    ("character varying", "character varying(50)", "supported", "VarChar"),
    ("nchar", "nchar(10)", "supported", "NChar"),
    ("national char", "national char(10)", "supported", "NChar"),
    ("national character", "national character(10)", "supported", "NChar"),
    ("nvarchar", "nvarchar(50)", "supported", "NVarChar"),
    ("national char varying", "national char varying(50)", "supported", "NVarChar"),
    ("national character varying", "national character varying(50)", "supported", "NVarChar"),
    ("nchar varying", "nchar varying(50)", "supported", "NVarChar"),
    ("text", "text", "supported", "Text"),
    ("unitext", "unitext", "supported", "NText"),
    ("date", "date", "supported", "Date"),
    ("time", "time", "supported", "Time"),
    ("datetime", "datetime", "supported", "DateTime"),
    ("smalldatetime", "smalldatetime", "supported", "DateTime"),
    ("binary", "binary(8)", "supported", "Binary"),
    ("varbinary", "varbinary(16)", "supported", "VarBinary"),
    ("binary varying", "binary varying(16)", "supported", "VarBinary"),
    ("timestamp", "timestamp", "supported", "VarBinary"),
    ("money", "money", "unsupported", "UnsupportedCatalogShape"),
    ("smallmoney", "smallmoney", "unsupported", "UnsupportedCatalogShape"),
    ("bit", "bit", "unsupported", "UnsupportedCatalogShape"),
    ("image", "image", "unsupported", "UnsupportedCatalogShape"),
    ("bigdatetime", "bigdatetime", "unsupported", "UnsupportedCatalogShape"),
    ("bigtime", "bigtime", "unsupported", "UnsupportedCatalogShape"),
]

CLEANUP_SQL = """
USE tempdb
GO
IF OBJECT_ID('tempdb..customers') IS NOT NULL DROP TABLE customers
IF OBJECT_ID('tempdb..orders') IS NOT NULL DROP TABLE orders
IF OBJECT_ID('tempdb..schema_version') IS NOT NULL DROP TABLE schema_version
IF OBJECT_ID('tempdb..sp_get_customer_orders') IS NOT NULL DROP PROCEDURE sp_get_customer_orders
IF OBJECT_ID('tempdb..sp_process_monthly_billing') IS NOT NULL DROP PROCEDURE sp_process_monthly_billing
GO
"""


def run_isql(container: str, server: str, user: str, password: str, sql: str) -> tuple[int, str]:
    with tempfile.NamedTemporaryFile("w", suffix=".sql", encoding="utf-8", newline="\n", delete=False) as f:
        f.write(sql)
        local = f.name
    name = Path(local).name
    remote = f"/tmp/{name}"
    copy = subprocess.run(
        ["podman", "cp", str(Path(local).resolve()), f"{container}:{remote}"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=120,
    )
    if copy.returncode != 0:
        Path(local).unlink(missing_ok=True)
        raise RuntimeError(f"podman cp failed: {copy.stdout} {copy.stderr}")
    inner = (
        "source /opt/sap/SYBASE.sh && isql --retserverror -z us_english "
        f"-S {server} -U {user} -P {password} -w 400 -J utf8 -i {remote}"
    )
    cmd = ["podman", "exec", container, "bash", "-c", inner]
    proc = subprocess.run(
        cmd,
        text=True,
        encoding="utf-8",
        errors="replace",
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        timeout=120,
    )
    subprocess.run(["podman", "exec", container, "rm", "-f", remote], capture_output=True, timeout=60)
    Path(local).unlink(missing_ok=True)
    return proc.returncode, proc.stdout


def extract_ase_messages(output: str) -> list[str]:
    msgs = []
    lines = output.splitlines()
    for i, line in enumerate(lines):
        if line.startswith("Msg "):
            if "Msg 4017" in line:
                continue
            detail = lines[i + 2].strip() if i + 2 < len(lines) else ""
            if "Server '" in (lines[i + 1] if i + 1 < len(lines) else ""):
                msgs.append(f"{line.strip()} {detail}".strip())
            else:
                next_line = lines[i + 1].strip() if i + 1 < len(lines) else ""
                msgs.append(f"{line.strip()} {next_line}".strip())
    return msgs


def parse_sp_help_column(output: str) -> dict | None:
    lines = output.splitlines()
    for i, line in enumerate(lines):
        if re.search(r"Column_name\s+Type\s+Length", line):
            for row in lines[i + 2 :]:
                stripped = row.strip()
                if not stripped:
                    break
                parts = stripped.split()
                if parts and parts[0] == "c":
                    return {
                        "column_name": parts[0],
                        "reported_type": parts[1] if len(parts) > 1 else "",
                        "length": parts[2] if len(parts) > 2 else "",
                        "prec": parts[3] if len(parts) > 3 else "",
                        "scale": parts[4] if len(parts) > 4 else "",
                    }
    return None


def probe_types(container: str, server: str, user: str, password: str) -> list[dict]:
    results = []
    for idx, (label, ddl_type, mapping_status, mapped_to) in enumerate(ASE_TYPE_PROBES):
        table = f"tsqlr_tp_{idx}"
        null_clause = "NOT NULL" if label == "bit" else "NULL"
        sql = f"""
USE tempdb
GO
IF OBJECT_ID('tempdb..{table}') IS NOT NULL DROP TABLE {table}
GO
CREATE TABLE {table} (c {ddl_type} {null_clause})
GO
EXEC sp_help {table}
GO
IF OBJECT_ID('tempdb..{table}') IS NOT NULL DROP TABLE {table}
GO
"""
        rc, out = run_isql(container, server, user, password, sql)
        msgs = extract_ase_messages(out)
        col = parse_sp_help_column(out)
        reported = col["reported_type"] if col else None
        results.append(
            {
                "label": label,
                "ddl_type": ddl_type,
                "mapping_status": mapping_status,
                "mapped_to": mapped_to,
                "ase_ok": rc == 0 and col is not None and not msgs,
                "ase_reported_type": reported,
                "ase_length": col["length"] if col else None,
                "ase_prec": col["prec"] if col else None,
                "ase_scale": col["scale"] if col else None,
                "label_matches_reported": (reported == label) if reported else False,
                "messages": msgs,
            }
        )
    return results


def build_tsql_emit(repo_root: Path) -> Path:
    proc = subprocess.run(
        ["cargo", "build", "-p", "schema-diff", "--example", "tsql_emit", "--offline"],
        cwd=repo_root,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=300,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"failed to build tsql_emit:\n{proc.stdout}")
    exe = repo_root / "target" / "debug" / "examples" / ("tsql_emit.exe" if os.name == "nt" else "tsql_emit")
    if not exe.is_file():
        raise FileNotFoundError(f"tsql_emit binary not found at {exe}")
    return exe


def run_tsql_emit(exe: Path, sql_file: Path, dialect: str) -> dict:
    proc = subprocess.run(
        [str(exe), str(sql_file), dialect],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=60,
    )
    if proc.returncode != 0:
        return {"error": proc.stderr.strip()}
    return json.loads(proc.stdout)


def verify_fixtures(repo_root: Path, exe: Path, container: str, server: str, user: str, password: str) -> list[dict]:
    fixtures_root = repo_root / "dogfooding" / "fixtures"
    sql_files = sorted(fixtures_root.rglob("*.sql"))
    results = []
    for sql_file in sql_files:
        rel = sql_file.relative_to(fixtures_root).as_posix()
        raw_sql = sql_file.read_text(encoding="utf-8", errors="replace")
        run_isql(container, server, user, password, CLEANUP_SQL)
        wrapped = f"USE tempdb\nGO\n{raw_sql}\nGO\n"
        rc, out = run_isql(container, server, user, password, wrapped)
        msgs = extract_ase_messages(out)
        run_isql(container, server, user, password, CLEANUP_SQL)

        conversions = {}
        for dialect in ("mysql", "postgresql", "sqlite"):
            res = run_tsql_emit(exe, sql_file, dialect)
            conversions[dialect] = {
                "statement_count": res.get("statement_count", 0),
                "parse_errors": len(res.get("parse_errors", [])),
                "lowered_count": res.get("lowered_count", 0),
                "dialect_specific_count": res.get("dialect_specific_count", 0),
                "ok_count": res.get("ok_count", 0),
            }

        results.append(
            {
                "fixture": rel,
                "ase_returncode": rc,
                "ase_ok": rc == 0 and not msgs,
                "ase_messages": msgs[:5],
                "conversions": conversions,
            }
        )
    return results


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--container", default="ase-dev")
    parser.add_argument("--server", default="MYSYBASE")
    parser.add_argument("--user", default="sa")
    parser.add_argument("--password", default=os.environ.get("ASE_SA_PASSWORD", "TestPassword123"))
    parser.add_argument(
        "--out",
        default=os.path.join(tempfile.gettempdir(), "tsqlremaker-ase-verify.json"),
    )
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    exe = build_tsql_emit(repo_root)
    type_results = probe_types(args.container, args.server, args.user, args.password)
    fixture_results = verify_fixtures(repo_root, exe, args.container, args.server, args.user, args.password)

    report = {
        "type_probes": type_results,
        "fixtures": fixture_results,
    }
    out_path = Path(args.out)
    out_path.write_text(json.dumps(report, indent=2, ensure_ascii=False), encoding="utf-8")

    type_ok = sum(1 for item in type_results if item["ase_ok"])
    diff_labels = [
        f"{item['label']} -> {item['ase_reported_type']}"
        for item in type_results
        if item["ase_ok"] and not item["label_matches_reported"]
    ]
    print(f"Type probes: {type_ok}/{len(type_results)} accepted by ASE")
    print(f"Type label aliases on ASE: {len(diff_labels)}")
    for alias in diff_labels:
        print(f"  {alias}")
    print("Fixtures:")
    for fx in fixture_results:
        my = fx["conversions"]["mysql"]
        pg = fx["conversions"]["postgresql"]
        sq = fx["conversions"]["sqlite"]
        print(
            f"  {fx['fixture']}: ase_ok={fx['ase_ok']} "
            f"stmts={my['statement_count']} parse_err={my['parse_errors']} "
            f"lowered={my['lowered_count']} "
            f"emit(my={my['ok_count']},pg={pg['ok_count']},sq={sq['ok_count']})"
        )
    print(f"Report written to {out_path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
