# RESULTS: T-SQL → SQLite 変換 E2E 実データ結果

`crates/schema-diff/tests/fixtures/e2e/` の T-SQL サンプル一式を
tsql-parser → to_common_sql → sqlite-emitter のパイプラインで SQLite SQL に変換し、
インプロセス実 SQLite (rusqlite, bundled) で CREATE → INSERT → SELECT まで通した結果。
検証は `crates/sqlite-emitter/tests/e2e_translation.rs` が自動で行う
(`cargo test -p sqlite-emitter --test e2e_translation`)。

## 文クラス別変換結果

| 文クラス | 判定 | 変換内容 | 注意 |
| --- | --- | --- | --- |
| DDL: CREATE TABLE (型方言) | pass | BIT→INTEGER, TINYINT/SMALLINT/INT/BIGINT→INTEGER, DECIMAL(p,s)→DECIMAL(p,s), VARCHAR(n)/CHAR(n)→そのまま, TEXT→TEXT, UNIQUEIDENTIFIER→TEXT, FLOAT/REAL→REAL, DATETIME→TEXT | SQLite は型親和性のため型名は近い型に写像される |
| DDL: 列 DEFAULT (式) | pass | GETDATE() 等の式デフォルトは SQLite 仕様に従い括弧で包み `DEFAULT (datetime('now'))` と出力 | リテラルデフォルト (`DEFAULT 1`) は括弧なしのまま |
| DDL: PRIMARY KEY / UNIQUE / CHECK | pass | 名前付き表制約を `CONSTRAINT ... PRIMARY KEY / UNIQUE / CHECK (...)` として出力 | CHECK の `IN` 述語もそのまま有効 |
| DDL: CREATE INDEX / UNIQUE INDEX | pass | `CREATE [UNIQUE] INDEX name ON table (col)` をそのまま出力 | UNIQUE INDEX は重複 INSERT を実 SQLite が拒否することを確認 |
| DDL: FOREIGN KEY | pass | `CONSTRAINT ... FOREIGN KEY (col) REFERENCES 表 (列)` をそのまま出力 | 参照先の無い INSERT を SQLite が拒否することを確認 |
| DML: INSERT (複数行) | pass | 複数行 VALUES をそのまま出力。値式中の GETDATE() は `datetime('now')` | 1 文で 3 行挿入を確認 |
| DML: UPDATE (SET で ISNULL) | pass | `SET col = ISNULL(col, 0)` → `SET "col" = ifnull("col", 0)` | NULL 列が指定値に更新されることを確認 |
| DML: DELETE (WHERE で ISNULL) | pass | `WHERE ISNULL(col, '') = ''` → `WHERE ifnull("col", '') = ''` | NULL 行だけ削除されることを確認 |
| 関数: 文字列 | pass | ISNULL→ifnull, COALESCE→coalesce, LEN/DATALENGTH→length, UPPER/LOWER/LTRIM/RTRIM/REPLACE→同名列, SUBSTRING→substr, CHARINDEX→instr(引数順を交換), ASCII→unicode | CHARINDEX(needle, haystack) は instr(haystack, needle) に引数順が変わる |
| 関数: 日付 | pass | GETDATE/SYSDATETIME→datetime('now'), DATEADD→date/datetime+修飾子 (`'+3 days'`), DATEDIFF→julianday 差, DATEPART→strftime 書式 (%Y/%m/%d/%H/%M/%S) | DATEPART の負の DATEADD 数 (単項マイナス) も対応 |
| 関数: 変換 | pass | CONVERT(型, 式) → CAST(式 AS 型), PI() → 定数 3.141592653589793 | CAST は SQLite 組み込みのためターゲット型は SQLite 型名で出力 |

判定は fixtures/e2e の全 8 ファイル (DDL 5 文 / DML 6 文 / 関数 SELECT 29 文) が
パース → lower → emit → 実 SQLite 実行 → 期待値照合まで全て成功したことを示す。

## 関数対応一覧 (実 SQLite で値まで検証済み)

| T-SQL | SQLite 出力 | 備考 |
| --- | --- | --- |
| ISNULL(a, b) | ifnull(a, b) | |
| COALESCE(a, b, ...) | coalesce(a, b, ...) | |
| LEN(x) / DATALENGTH(x) | length(x) | |
| CHARINDEX(needle, haystack) | instr(haystack, needle) | 引数順を交換 |
| SUBSTRING(x, s, l) | substr(x, s, l) | |
| UPPER / LOWER / LTRIM / RTRIM / REPLACE | 同名の SQLite 組み込み関数 | |
| ASCII(ch) | unicode(ch) | |
| PI() | 3.141592653589793 | SQLite に pi() は無いため定数へ置換 |
| GETDATE() / SYSDATETIME() | datetime('now') | |
| DATEADD(unit, n, date) | date(date, '+n unit') / datetime(...) | hour/minute/second は datetime |
| DATEDIFF(unit, a, b) | CAST((julianday(b) - julianday(a)) AS INTEGER) | day 等の日付単位 |
| DATEPART(unit, date) | strftime('<書式>', date) | year→%Y, month→%m, day→%d, hour→%H, minute→%M, second→%S |
| CONVERT(型, 式) | CAST(式 AS 型) | 型はパーサが受理する範囲 (INT / VARCHAR / DATETIME 等) |

## 既知の制限

パーサ (tsql-parser) が構文ごと受理できないため、現パイプラインでは変換できない
T-SQL 方言構造。修正は tsql-parser 側の拡張が必要で本タスクの範囲外:

- NVARCHAR / NCHAR / NTEXT: CREATE TABLE の型引数解析が未対応でパースエラー。
- DATETIME2 / SMALLDATETIME / MONEY / GEOMETRY / GEOGRAPHY: 型キーワード自体が
  パーサの型リストになくパースエラー。
- VARBINARY / IMAGE: 型引数付きバイナリ型はパースエラー。
- IDENTITY(1,1): 自動採番属性の構文が未対応でパースエラー。
- [dbo].table のスキーマ修飾: 3 部構成名の解釈が未対応。
- SELECT TOP: 検証の結果 SELECT 文としてはパース・lower できるが、emitter が
  対応せず LIMIT への写像は未実装。
- CAST(式 AS 型): パーサが CAST 構文を受理しない (CONVERT は 2 引数関数として受理)。
- LEFT() / RIGHT(): 関数名としてパースエラー (SUBSTRING で代替する必要がある)。
- N'' リテラル: パーサがパニックする (unicode プレフィックス未対応)。
- GO バッチ区切り / DECLARE / 変数 (@v) / EXEC / CREATE PROCEDURE / 一時テーブル
  (#tmp): 手続き構文は対象外。GO は文として解析されるが common AST へ lower できない。
- CONVERT のターゲット型: パーサの CONVERT 専用文法が受理する型は限られ、
  BIGINT / FLOAT / REAL / DECIMAL(p,s) / NUMERIC(p,s) は指定できない
  (DECIMAL(p,s) のように 2 引数型はカンマを型引数として解釈できない)。
  DDL の列定義では DECIMAL(p,s) を受理するため、DDL と CONVERT で文法が異なる。
