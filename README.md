<p align="center">
  <img src="banner.png" width="480" alt="sqlcx" />
</p>

<p align="center">
  <strong>SQL-first. Every language. Zero runtime.</strong>
</p>

<p align="center">
  Write SQL once, generate type-safe code for TypeScript, Python, Go, and Rust.<br/>
  No ORM. No runtime. No engine. Just your SQL and the types that follow.
</p>

<p align="center">
  <a href="https://www.npmjs.com/package/sqlcx-orm"><img src="https://img.shields.io/npm/v/sqlcx-orm?style=flat-square&color=c5d96e" alt="npm" /></a>
  <a href="https://crates.io/crates/sqlcx-orm"><img src="https://img.shields.io/crates/v/sqlcx-orm?style=flat-square" alt="crates.io" /></a>
  <a href="https://github.com/JagritGumber/sqlcx/blob/main/LICENSE"><img src="https://img.shields.io/github/license/JagritGumber/sqlcx?style=flat-square" alt="MIT" /></a>
</p>

---

## What is sqlcx?

sqlcx reads your SQL schema and annotated queries, then generates fully typed client code with no runtime library shipped to production.

```
sql/schema.sql        --+
sql/queries/users.sql --+--> sqlcx generate --+--> schema.ts + users.queries.ts  (TypeScript)
                                              +--> models.py + users_queries.py  (Python)
                                              +--> models.go + users.queries.go  (Go)
                                              +--> models.rs + users_queries.rs  (Rust)
                                                         0 KB runtime
```

## Why not Prisma / Drizzle / sqlc?

| | sqlcx | Prisma | Drizzle | sqlc |
|---|---|---|---|---|
| **Runtime bundle** | **0 KB** | 1.6 MB | 7.4 KB | **0 KB** |
| **TypeScript** | Yes | Yes | Yes | Community |
| **Python** | Yes (Pydantic + psycopg/asyncpg/mysql/sqlite) | Yes | No | Community |
| **Go** | Yes | No | No | Yes |
| **Rust** | Yes | No | No | No |
| **Drivers** | **16** (4 TS, 4 Py, 4 Go, 4 Rust) | 1 | 1 | 1 |
| **Validation** | TypeBox, Zod, Pydantic, Serde | Built-in | Built-in | None |
| **Multi-language** | Yes (one SQL, all targets) | No | No | Go only |

**sqlcx** brings the sqlc model (SQL-first, zero runtime) to every language.

---

## Quick Start

### Install

```bash
npm install sqlcx-orm
# or from crates.io (installs the `sqlcx` binary)
cargo install sqlcx-orm
```

### 1. Write your schema

```sql
-- sql/schema.sql
CREATE TYPE user_status AS ENUM ('active', 'inactive', 'banned');

CREATE TABLE users (
  id         SERIAL      PRIMARY KEY,
  name       TEXT        NOT NULL,
  email      TEXT        NOT NULL UNIQUE,
  bio        TEXT,
  status     user_status NOT NULL DEFAULT 'active',
  tags       TEXT[],
  created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
```

### 2. Write annotated queries

```sql
-- sql/queries/users.sql

-- name: GetUser :one
SELECT * FROM users WHERE id = $1;

-- name: ListUsers :many
SELECT id, name, email, status FROM users ORDER BY created_at DESC;

-- name: CreateUser :exec
INSERT INTO users (name, email) VALUES ($1, $2);

-- name: DeleteUser :execresult
DELETE FROM users WHERE id = $1;
```

### 3. Configure

```toml
# sqlcx.toml
sql    = "./sql"
parser = "postgres"

[[targets]]
language = "typescript"
out      = "src/generated"
schema   = "typebox"
driver   = "bun-sql"

[[targets]]
language = "python"
out      = "py/generated"
schema   = "pydantic"
driver   = "psycopg"
```

### 4. Generate

```bash
npx sqlcx generate
# or if installed via cargo
sqlcx generate
```

### 5. Use

**TypeScript:**
```typescript
import { getUser, listUsers, createUser } from './generated/users.queries';

const user = await getUser(sql, { id: 42 });
console.log(user?.name);    // string
console.log(user?.status);  // string
```

**Python (psycopg):**
```python
from generated.users_queries import GetUserParams, get_user

user = get_user(conn, GetUserParams(id=42))
if user is not None:
    print(user.name)    # str
    print(user.status)  # str
```

**Go:**
```go
user, err := queries.GetUser(ctx, 42)
fmt.Println(user.Name, user.Email)
```

**Rust:**
```rust
let user = get_user(&pool, 42).await?;
if let Some(user) = user {
    println!("{} <{}>", user.name, user.email);
}
```

Every version is fully typed from your SQL. No hand-written interfaces. No `any`.

---

## Migrations

sqlcx ships with an optional built-in migrator for PostgreSQL. Schema changes and typed clients stay in sync automatically: after every `migrate up`, sqlcx re-runs the codegen pipeline so your types reflect the new shape of the database. Files inside the configured migrations directory (or `sql/migrations/`) are automatically excluded from schema codegen scans.

### Configure

Add a `[migrate]` section to `sqlcx.toml` (or run `sqlcx init` which scaffolds this for you):

```toml
[migrate]
dir             = "./sql/migrations"
auto_regenerate = true
# database_url  = "postgres://user:pass@localhost:5432/mydb"
```

If `database_url` is not set in config, sqlcx reads `SQLCX_DATABASE_URL` from your environment. Keep secrets out of version control by preferring the env var.

### Workflow

```bash
# Create a new timestamped migration file in sql/migrations/
sqlcx migrate new create_users

# Edit the generated file, then apply all pending migrations
sqlcx migrate up

# See which migrations are pending, applied, or drifted
sqlcx migrate status
```

Each `migrate new` creates a file named `{YYYYMMDDHHMMSS}_{name}.sql`. Write plain SQL inside with no framework-specific syntax. sqlcx tracks applied state in a `_sqlcx_migrations` table it creates on first run.

### Drift detection

sqlcx stores a SHA-256 checksum of every migration when it is applied. If a file is edited after it has been applied to the database, `migrate up` and `migrate status` report **DRIFTED** on that version and refuse to apply new migrations until it is resolved.

### Auto-regenerate

When `auto_regenerate = true` (the default), a successful `migrate up` automatically runs the codegen pipeline. Your typed clients stay in lockstep with the database without manually re-running `sqlcx generate`.

### Cargo feature

The migrator is gated behind the `migrate` Cargo feature (enabled by default for `sqlcx-orm`). Library consumers of `sqlcx-core` who want pure codegen and zero database dependencies can use `default-features = false` (the default for `sqlcx-core`).

---

## Features

### Multi-language from one SQL source

Write SQL once. Generate TypeScript, Python, Go, and Rust from the same schema and queries.

### Zero runtime

sqlcx generates code at build time. The output imports only your database driver. There is nothing between your query and the wire: no engine, no proxy, no runtime library.

### Inline `@enum` annotations and typed enums

Define standalone `CREATE TYPE ... AS ENUM` types or inline string enum values directly above a column definition:

```sql
CREATE TYPE user_status AS ENUM ('active', 'inactive', 'banned');

-- @enum("draft", "published", "archived")
status TEXT NOT NULL DEFAULT 'draft'
```

Generates collision-safe typed enums across all four targets:

- **TypeScript**: TypeBox `Type.Union([Type.Literal(...)])` and Zod `z.enum([...])` schemas with static types, avoiding collisions with imported symbols (`Type`, `Static`, `z`) and `Select*`/`Insert*` models.
- **Rust**: `pub enum` with `serde` + `sqlx::Type` renames, `as_str()`, and `Display` for both `CREATE TYPE AS ENUM` and inline column `@enum` / MySQL `ENUM(...)` definitions.
- **Python**: `class Name(str, Enum)` with sanitized, deduplicated variant names for standalone enums and `Literal[...]` for inline column enums.
- **Go**: string-backed enum types with typed constants and a `Valid() bool` method for both standalone and inline column enums.

### Inline `@json` annotations

Give JSON/JSONB columns explicit structure:

```sql
-- @json({ theme: string, notifications: boolean, font_size: number })
preferences JSONB
```

Generates a typed object schema with deterministic sorted keys. Supports nested objects, arrays (`string[]`), and nullable fields (`string?`).

### Named parameter overrides (`sqlc.arg`, `sqlc.narg`, `@name`, and `-- @param`)

Give query parameters explicit names and nullable vs required overrides across PostgreSQL, MySQL, and SQLite:

```sql
-- name: SearchUsers :many
SELECT id, name, email FROM users
WHERE (sqlc.narg('email_filter') IS NULL OR email = sqlc.narg('email_filter'))
  AND bio = sqlc.arg('required_bio')
  AND status = @status
LIMIT sqlc.arg('page_limit') OFFSET @page_offset;

-- name: PatchUserProfile :one
UPDATE users
SET name = COALESCE(sqlc.narg('name'), name),
    bio = COALESCE(sqlc.narg('bio'), bio)
WHERE id = @user_id
RETURNING id, name, bio;
```

- **`sqlc.narg('name')`**: explicitly marks the parameter nullable (`string | null` in TypeScript, `str | None` in Python, `*string` in Go, `Option<&str>` in Rust), even when compared against a `NOT NULL` column.
- **`sqlc.arg('name')` and `@name`**: explicitly mark the parameter required (non-nullable).
- **Deduplication into dialect placeholders**: repeated references to the same named parameter collapse into a single parameter argument, emitting reused `$N` in PostgreSQL and ordered `?` / `%s` bindings in MySQL and SQLite drivers.
- **`-- @param $N name`**: comment-based overrides continue to work for positional `$1` / `?` queries.

### Query commands

| Annotation | Returns | Use for |
|-----------|---------|---------|
| `:one` | Single row or null/None | `SELECT ... WHERE id = $1` |
| `:many` | Array/list of rows | `SELECT ...` returning multiple rows |
| `:exec` | Nothing | `INSERT`, `UPDATE`, `DELETE` |
| `:execresult` | Affected row count | Mutations where row count matters |
| `:batchexec` | Nothing (takes a batch of typed params) | Bulk `INSERT` / `UPDATE` / `DELETE` loops and `executemany` |

### Select / Insert type separation

Every table gets two types: one for reading and one for writing:

```python
# Python (Pydantic)
class SelectUsers(BaseModel):      # All columns present
    id: int
    name: str
    status: UserStatus
    created_at: datetime

class InsertUsers(BaseModel):      # Defaults and nullable fields are optional
    name: str
    email: str
    id: int | None = None
    status: UserStatus | None = None
    created_at: datetime | None = None
```

### Partial column selection, OUTER JOINs, and CTEs

Only select the columns you need, use qualified aliases on single-table or multi-table queries, propagate `LEFT`/`RIGHT`/`FULL OUTER JOIN` nullability automatically, and compose `WITH` CTEs:

```sql
-- name: ListUserEmails :many
SELECT u.id, u.email FROM users u;

-- name: FindMembersWithOptionalOrg :many
SELECT u.id AS user_id, u.name, o.slug AS org_slug
FROM users u
LEFT JOIN orgs o ON u.org_id = o.id
WHERE u.id = $1;

-- name: FindNamedMembersWithOrg :many
WITH matching_users AS (
  SELECT id, name, org_id FROM users WHERE name = $1
)
SELECT mu.id AS user_id, mu.name, o.slug
FROM matching_users mu
LEFT JOIN orgs o ON mu.org_id = o.id
WHERE o.slug = $2;
```

Outer join nullability propagates to every target automatically (`string | null` in TypeScript, `str | None` in Python, `*string` in Go, and `Option<String>` in Rust).

### Expressions, aggregates, and compound queries

sqlcx infers accurate return types and nullability for SQL expressions, aggregates, and set operations across PostgreSQL, MySQL, and SQLite:

```sql
-- name: OrgBillingSummary :many
SELECT
  o.id AS org_id,
  CAST(o.id AS TEXT) AS org_id_text,
  COUNT(p.id) AS payment_count,
  COALESCE(SUM(p.amount), 0) AS total_paid,
  AVG(p.amount) AS avg_payment,
  MIN(p.paid_at) AS first_paid_at,
  CASE WHEN COUNT(p.id) > 0 THEN 'paying' ELSE 'free' END AS billing_state
FROM orgs o
LEFT JOIN payments p ON p.org_id = o.id
GROUP BY o.id;

-- name: HasOrgPayments :one
SELECT EXISTS (SELECT 1 FROM payments WHERE org_id = $1) AS has_payments;

-- name: SearchDirectory :many
SELECT id, name AS label, bio AS detail FROM users WHERE name = $1
UNION ALL
SELECT id, slug, description FROM orgs WHERE slug = $2
ORDER BY id;
```

- **Aggregates**: `COUNT(...)` is always non-null `bigint`; `SUM(...)`, `AVG(...)`, `MIN(...)`, and `MAX(...)` are nullable by default (matching SQL behavior over empty or all-NULL sets).
- **`COALESCE` / `IFNULL` / `NULLIF`**: `COALESCE` becomes non-null whenever at least one argument is non-null (such as a fallback literal `'unassigned'` or `0`, or a `NOT NULL` column).
- **`CAST(expr AS type)` and `expr::type`**: resolves dialect-aware SQL types (including PostgreSQL enums, arrays, and timezone types) while preserving the nullability of the inner expression.
- **`EXISTS (...)` and `CASE WHEN`**: `EXISTS` / `NOT EXISTS` resolve to non-null `boolean`; `CASE WHEN ... THEN ... [ELSE ...] END` unifies branch types and is nullable if `ELSE` is omitted or any branch is nullable.
- **Compound queries (`UNION`, `UNION ALL`, `INTERSECT`, `EXCEPT`)**: preserves output column names from the first branch, unifies nullability via logical OR across branches (including `NULL` literals and nullable joins), widens compatible numeric types, infers parameters per branch, and rejects arity or type mismatches.

### Window functions and scalar subqueries

sqlcx infers return types, nullability, and subquery-scoped parameters for SQL window functions and scalar `SELECT` subqueries across PostgreSQL, MySQL, and SQLite:

```sql
-- name: OrgSalesLeaderboard :many
SELECT
  s.id,
  ROW_NUMBER() OVER (PARTITION BY s.org_id ORDER BY s.recorded_at DESC) AS row_num,
  RANK() OVER (PARTITION BY s.org_id ORDER BY s.amount DESC) AS amount_rank,
  DENSE_RANK() OVER (ORDER BY s.amount DESC) AS dense_rank_val,
  LAG(s.amount) OVER (PARTITION BY s.org_id ORDER BY s.recorded_at) AS prev_amount,
  LEAD(s.amount, 1, 0) OVER (PARTITION BY s.org_id ORDER BY s.recorded_at) AS next_amount,
  FIRST_VALUE(s.recorded_at) OVER (PARTITION BY s.org_id ORDER BY s.recorded_at) AS first_recorded_at,
  LAST_VALUE(s.note) OVER (PARTITION BY s.org_id ORDER BY s.recorded_at) AS last_note,
  (SELECT o.slug FROM orgs o WHERE o.id = s.org_id LIMIT 1) AS org_slug,
  (SELECT COUNT(*) FROM sales s2 WHERE s2.org_id = s.org_id AND s2.settled = $1) AS settled_count
FROM sales s
WHERE s.org_id = $2;
```

- **Ranking windows**: `ROW_NUMBER()`, `RANK()`, and `DENSE_RANK()` infer non-null `bigint`; `NTILE(n)` infers non-null `integer`; `CUME_DIST()` and `PERCENT_RANK()` infer non-null `double precision`.
- **Navigation and value windows**: `LAG(expr [, offset [, default]])` and `LEAD(...)` preserve the argument type and are nullable unless both the expression and a third default argument are non-null; `FIRST_VALUE(expr)` and `LAST_VALUE(expr)` preserve inner nullability (and become nullable with `IGNORE NULLS`); windowed aggregates (`COUNT`/`SUM`/`AVG`/`MIN`/`MAX ... OVER (...)`) reuse full aggregate inference.
- **Scalar subqueries**: `(SELECT ...)` validates that the subquery projects exactly 1 column, infers nullable types when the subquery can match 0 rows (for example `(SELECT o.slug ... LIMIT 1)`), preserves non-nullability for ungrouped scalar aggregates like `(SELECT COUNT(*) FROM ...)`, and resolves parameters scoped inside the subquery.

### Reserved-keyword escaping and batch execution

Tables, columns, aliases, query names, and parameters that collide with host-language reserved keywords are escaped automatically across all targets without changing SQL wire names:

- **Rust**: uses raw identifiers (`r#type`, `r#match`, `r#in`, `r#async`) and appends `_` for non-raw keywords (`self_`, `super_`, `crate_`) with `#[serde(rename = "...")]` and `#[sqlx(rename = "...")]` attributes.
- **Python**: appends `_` to Python keywords (`from_`, `class_`, `return_`), emits Pydantic `Field(alias="...")` with `populate_by_name=True`, and maps escaped columns safely in `psycopg` and `asyncpg` hydration.
- **Go**: escapes reserved parameter identifiers (`type_`, `range_`, `select_`, `default_`, `ctx_`) while preserving exact `db:"..."` and `json:"..."` struct tags.
- **TypeScript**: escapes reserved function names (`delete_`, `import_`) and quotes reserved interface properties and bracket accesses (`params["default"]`).
- **Batch execution (`:batchexec`)**: generates typed batch helpers across all 12 drivers (native `executemany` in Python, single prepared-statement loops in `better-sqlite3`, and typed `Params` slices/arrays in TypeScript, Go, and Rust) with comment- and quote-aware placeholder rewriting.

### Upserts (`ON CONFLICT` and `ON DUPLICATE KEY UPDATE`)

sqlcx parses upsert clauses across PostgreSQL, SQLite, and MySQL, inferring parameters in `VALUES`, `DO UPDATE SET`, `ON DUPLICATE KEY UPDATE`, and conflict/update `WHERE` predicates, plus typed `RETURNING` results:

```sql
-- PostgreSQL / SQLite
-- name: UpsertUser :one
-- @param $3 initial_bio
-- @param $4 fallback_bio
INSERT INTO users AS u (email, name, bio)
VALUES ($1, $2, $3)
ON CONFLICT (email)
DO UPDATE SET
  name = EXCLUDED.name,
  bio = COALESCE($4, u.bio)
WHERE u.status = $5
RETURNING u.id, u.email, COALESCE(u.bio, '') AS bio_text, (xmax = 0) AS inserted;

-- name: InsertUserIfAbsent :one
INSERT INTO users (email, name)
VALUES ($1, $2)
ON CONFLICT (email) DO NOTHING
RETURNING *;

-- MySQL
-- name: UpsertMysqlUser :execresult
INSERT INTO users (email, name, bio)
VALUES (?, ?, ?)
ON DUPLICATE KEY UPDATE
  name = VALUES(name),
  bio = COALESCE(?, bio);
```

- Validates conflict targets, upsert `SET` columns, and upsert `WHERE` references against the target table schema.
- Infers expression and predicate projections in `RETURNING` (such as `COALESCE(...)` and `(xmax = 0) AS inserted`).

### Array and slice parameters (`= ANY($1)` and `sqlc.slice`)

Filter by lists of values with PostgreSQL native array operators or portable `sqlc.slice('name')` expansion across all four languages:

```sql
-- PostgreSQL native array parameter (`id = ANY($1)`) and element membership (`$2 = ANY(tags)`)
-- name: FindUsersByIdsAndTag :many
SELECT id, email, name
FROM users
WHERE id = ANY($1) AND $2 = ANY(tags);

-- Portable slice expansion across Postgres, MySQL, and SQLite
-- name: FindUsersByIdSlice :many
SELECT id, email, name
FROM users
WHERE id IN (sqlc.slice('user_ids')) AND name = $1;
```

- **`= ANY($1)` / `!= ALL($1)` / `$1 = ANY(tags)`**: infers array parameter types (`number[]` in TypeScript, `list[int]` in Python, `[]int64` in Go, `&[i32]` in Rust) and unwraps element types when matching against array columns.
- **`sqlc.slice('name')`**: emits zero-runtime dynamic placeholder expansion across TypeScript (`pg`, `bun-sql`, `mysql2`, `better-sqlite3`), Python (`psycopg`, `asyncpg`, `mysql-connector`, `sqlite3`), Go (`pgx`, `database/sql` with `strings.Builder`), and Rust (`sqlx::QueryBuilder` and `tokio-postgres`).

### SQL `VIEW` and `MATERIALIZED VIEW` inference

sqlcx parses `CREATE [OR REPLACE] [TEMP] [MATERIALIZED] VIEW` DDL across PostgreSQL, MySQL, and SQLite (including explicit column alias lists, CTEs inside views, chained views, `WITH [NO] DATA`, and `WITH CHECK OPTION`) and infers exact column types and join nullability:

```sql
CREATE VIEW user_directory (user_id, email, org_id, org_slug, bio_text) AS
SELECT u.id, u.email, u.org_id, o.slug, COALESCE(u.bio, '')
FROM users u
LEFT JOIN orgs o ON o.id = u.org_id;

CREATE MATERIALIZED VIEW org_member_stats AS
SELECT o.id, o.slug, COUNT(u.id) AS member_count
FROM orgs o
LEFT JOIN users u ON u.org_id = o.id
GROUP BY o.id, o.slug
WITH NO DATA;

-- name: ListOrgDirectoryWithStats :many
SELECT d.user_id, d.email, d.bio_text, s.member_count
FROM user_directory d
INNER JOIN org_member_stats s ON s.id = d.org_id
WHERE s.member_count >= $1;
```

Queries selecting `*`, projecting columns, filtering in `WHERE`, or joining against views and materialized views infer exact column and parameter types and run full column diagnostics.

### Deterministic SQL formatting (`sqlcx fmt`)

Canonicalize SQL query files deterministically while preserving `-- name:` headers, `-- @param` annotations, regular comments, string literals, quoted identifiers, and `sqlc.arg` / `sqlc.narg` / `sqlc.slice` / `@name` macros:

```bash
# Format all project query files from sqlcx.toml in place
sqlcx fmt

# CI mode: verify formatting without writing files (exits non-zero if changes are needed)
sqlcx fmt --check

# Format or check explicit file/directory paths with optional JSON output
sqlcx fmt sql/queries/users.sql --check --json
```

### Offline schema and query lineage graph (`sqlcx graph`)

Trace table foreign keys, view/materialized-view dependencies, and query read/write edges completely offline with zero disk writes:

```bash
# Human-readable lineage summary
sqlcx graph

# Structured JSON lineage graph (nodes, edges, summary)
sqlcx graph --json

# Mermaid flowchart LR diagram
sqlcx graph --mermaid
```

`sqlcx graph` distinguishes `table`, `view`, `materialized_view`, and `query` nodes and emits deterministic sorted edges for `foreign_key`, `view_depends_on`, `query_reads`, and `query_writes` (`insert`, `update`, `delete`).

### Offline SQL linting and project stats

Analyze query safety, schema usage, and project metrics offline with zero disk writes:

```bash
# Lint SQL queries and schema usage (human or JSON output)
sqlcx lint
sqlcx lint --json
sqlcx lint --strict

# Report schema, query, command, parameter, coverage, and target metrics
sqlcx stats
sqlcx stats --json
sqlcx stats --strict
```

`sqlcx lint` enforces deterministic offline rules:

- `missing_where_clause` (error): detects `UPDATE` and `DELETE` statements without a top-level `WHERE` clause (upserts via `ON CONFLICT DO UPDATE` are allowed).
- `select_star_join` (error): detects unqualified `SELECT *` across multi-table `JOIN`s.
- `duplicate_param_name` (warning): detects duplicate `-- @param` override names and repeated inferred column bindings lacking explicit `-- @param` annotations.
- `unused_table` / `unused_column` (warning): detects schema tables and columns never referenced by any query.

By default, `sqlcx lint` exits non-zero on errors; `--strict` also fails on warnings. `sqlcx stats --strict` fails if any lint issues or unused schema tables/columns are present.

### Offline schema diffing and migration safety analysis

Compare any two SQL schema files or directories offline with `sqlcx diff`:

```bash
# Human-readable schema diff and migration plan
sqlcx diff sql/v1.sql sql/v2.sql

# Machine-readable JSON report (deterministic camelCase output)
sqlcx diff sql/v1 sql/v2 --parser postgres --json

# Standalone SQL migration plan (for piping into a migration file)
sqlcx diff sql/v1.sql sql/v2.sql --sql

# CI safety gate: exit non-zero on destructive or breaking operations
sqlcx diff sql/v1.sql sql/v2.sql --check-destructive
```

`sqlcx diff` detects added/dropped/altered tables, added/dropped/altered columns (type, parameterized length/precision, nullability, and default changes), primary key and unique constraint diffs, and enum diffs (added, removed, and reordered values). With `--check-destructive`, the migration safety analyzer classifies breaking operations (`drop_table`, `drop_column`, `drop_enum`, `enum_value_removed`, `type_narrowing`, `not_null_without_default`, and `set_not_null`) and exits non-zero while allowing safe additive and type-widening changes (such as `INTEGER` to `BIGINT` or `VARCHAR(64)` to `VARCHAR(255)`).

### Deterministic SQL query diagnostics

During parsing (`sqlcx generate`, `sqlcx check`, and `sqlcx inspect`), sqlcx runs deterministic offline diagnostics and fails fast with structured error codes before emitting broken code:

- `[unresolved_table]`: table referenced in `FROM`, `JOIN`, `INSERT INTO`, `UPDATE`, or `DELETE FROM` is not defined in the schema or an in-scope CTE.
- `[unknown_column]`: column referenced in `SELECT`, `WHERE`, `ON`, `INSERT`, `UPDATE SET`, or `RETURNING` does not exist on the target table.
- `[ambiguous_column]`: unqualified column in a multi-table `JOIN` matches more than one joined table (lists candidate tables and suggested qualified names).
- `[parameter_gap]`: PostgreSQL `$N` placeholders skip an index (for example `$1` and `$3` without `$2`) or a `-- @param $N` annotation targets a missing parameter.

### Current SQL and DDL support

sqlcx supports:

- Single-table queries: `SELECT *`, `SELECT u.*`, partial `SELECT col1, col2 [AS alias]`, single-table qualified selects (`u.id, u.email AS user_email`), `INSERT ... VALUES (...)` (including multi-row values, literals, and functions), `UPDATE`, `DELETE`, and `RETURNING ... [AS alias]`
- Upserts: PostgreSQL and SQLite `INSERT ... ON CONFLICT (...) / ON CONSTRAINT ... DO UPDATE SET / DO NOTHING [RETURNING ...]`, SQLite `INSERT OR REPLACE` / `INSERT OR IGNORE`, and MySQL `INSERT ... [AS alias] ON DUPLICATE KEY UPDATE ...` / `INSERT IGNORE`
- Array and slice parameters: PostgreSQL `= ANY($1)` / `!= ALL($1)` / `$1 = ANY(array_col)` and cross-dialect `sqlc.slice('name')` dynamic placeholder expansion across TypeScript, Python, Go, and Rust
- Expressions and aggregates: `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `COALESCE`, `IFNULL`, `NULLIF`, `CAST(... AS ...)`, Postgres `::` casts, `EXISTS` / `NOT EXISTS`, and `CASE WHEN ... THEN ... [ELSE ...] END`
- Window functions and scalar subqueries: `ROW_NUMBER`, `RANK`, `DENSE_RANK`, `NTILE`, `CUME_DIST`, `PERCENT_RANK`, `LAG`, `LEAD`, `FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE`, windowed aggregates, and scalar `(SELECT ...)` subqueries
- Compound queries: `UNION`, `UNION ALL`, `INTERSECT`, and `EXCEPT` with branch arity checking, type/nullability unification, and per-branch parameter inference
- Batch mutations and reserved keywords: `:batchexec` batch helpers across all 12 drivers, comment/quote-aware placeholder rewriting, and automatic reserved-keyword identifier escaping across TypeScript, Python, Go, and Rust
- Schema diffing and safety analysis: deterministic offline comparison of tables, columns, nullability, constraints, and enums with dialect-aware SQL migration plans and `--check-destructive` breaking-change classification (`sqlcx diff`)
- Named parameter overrides: `sqlc.arg('name')`, `sqlc.narg('name')`, and `@name` across Postgres, MySQL, and SQLite with nullable vs required resolution, deduplication into dialect placeholders, `UPDATE SET COALESCE(...)`, and `LIMIT`/`OFFSET` inference
- Views and materialized views: `CREATE [OR REPLACE] [TEMP] [MATERIALIZED] VIEW` DDL parsing (explicit column lists, CTEs inside views, chained views, `WITH [NO] DATA`, `WITH CHECK OPTION`) with exact column and join inference
- Hardened typed enums: collision-safe `CREATE TYPE AS ENUM` and inline `@enum` / MySQL `ENUM(...)` codegen across TypeScript, Rust, Python, and Go
- Deterministic SQL formatter: `sqlcx fmt` with `--check` CI mode and `--json` output, preserving `-- name:` headers and comments idempotently
- Offline lineage graph: `sqlcx graph` (`--json` and `--mermaid`) tracing foreign keys, view dependencies, and query read/write edges across tables and views
- Offline linting and project stats: deterministic `sqlcx lint` and `sqlcx stats` with `--json` and `--strict` CI exit codes
- Multi-table `INNER JOIN`, `LEFT [OUTER] JOIN`, `RIGHT [OUTER] JOIN`, and `FULL [OUTER] JOIN` with qualified columns, left-to-right nullability propagation, and qualified `WHERE` parameter type inference across joined tables
- CTEs (`WITH` and `WITH RECURSIVE`, chained CTEs, compound CTEs, explicit CTE column lists, and `RETURNING` data-modifying CTEs) with scoped parameter inference across CTE bodies and outer queries
- Complex DDL across Postgres, MySQL, and SQLite: composite `PRIMARY KEY`s, inline and table-level `UNIQUE` constraints, `CHECK` constraints, quoted identifiers (`"..."`, `` `...` ``, `[...]`), and complex `DEFAULT` / `GENERATED` expressions
- Multi-file schemas (for example, `01_enums.sql` + `02_tables.sql`)

`CROSS JOIN`, `NATURAL JOIN`, `USING (...)`, bare `OUTER JOIN`, `SELECT *` across multi-table joins, unaliased joined column collisions, unresolved tables, unknown columns, ambiguous unqualified join columns, and parameter gaps are rejected with clear diagnostics rather than emitting invalid types.

### Caching

sqlcx hashes your SQL files together with the active parser into `.sqlcx/ir.json`. If nothing relevant changed, parsing is skipped on subsequent runs.

---

## Supported Targets

### Languages & Schema Generators

| Language | Schema | Output |
|----------|--------|--------|
| TypeScript | `typebox` | TypeBox validators + static types (`schema.ts`) |
| TypeScript | `zod` | Zod v4 schemas (`schema.ts`) |
| TypeScript | `zod/v3` | Zod v3 schemas (`schema.ts`) |
| Python | `pydantic` | Pydantic v2 `BaseModel` classes (`models.py`) |
| Go | `structs` | Go structs with `db`/`json` tags (`models.go`) |
| Rust | `serde` | Serde + `sqlx::FromRow` structs (`models.rs`) |

### Database Drivers

| Language | Driver | Description |
|----------|--------|-------------|
| TypeScript | `bun-sql` | Typed async functions for Bun's built-in `SQL` |
| TypeScript | `pg` | Typed async functions for `node-postgres` (`Pool`) |
| TypeScript | `mysql2` | Typed async functions for `mysql2/promise` (`Pool`) |
| TypeScript | `better-sqlite3` | Typed synchronous functions for `better-sqlite3` |
| Python | `psycopg` | Typed sync functions for psycopg3 (`Connection`) |
| Python | `asyncpg` | Typed async functions for asyncpg (`Connection`) |
| Python | `mysql-connector` | Typed sync functions for `mysql-connector-python` |
| Python | `sqlite3` | Typed sync functions for stdlib `sqlite3` |
| Python | `none` | Emit `models.py` only (no driver query files) |
| Go | `database-sql` / `database-sql-postgres` | Typed functions for `database/sql` (`$1` placeholders) |
| Go | `database-sql-mysql` | Typed functions for `database/sql` (`?` placeholders) |
| Go | `database-sql-sqlite` | Typed functions for `database/sql` (`?` placeholders) |
| Go | `pgx` | Typed functions for `github.com/jackc/pgx/v5` |
| Rust | `sqlx` / `sqlx-postgres` | Typed async functions for `sqlx::PgPool` |
| Rust | `sqlx-mysql` | Typed async functions for `sqlx::MySqlPool` |
| Rust | `sqlx-sqlite` | Typed async functions for `sqlx::SqlitePool` |
| Rust | `tokio-postgres` | Typed async functions for `tokio_postgres::Client` |

### Database Parsers

| Parser | Features |
|--------|----------|
| `postgres` | `CREATE TYPE ... AS ENUM`, `CREATE [MATERIALIZED] VIEW`, arrays (`TEXT[]`, `VARCHAR(255)[]`), `JSONB`, `UUID`, `SMALLSERIAL`/`SERIAL`/`BIGSERIAL`, `GENERATED` columns, composite PKs, `CHECK`/`UNIQUE`, quoted identifiers, `$1` / `sqlc.arg` / `sqlc.narg` / `@name` params, `= ANY($1)` & `sqlc.slice`, `ON CONFLICT ... DO UPDATE/DO NOTHING RETURNING`, `INNER`/`LEFT`/`RIGHT`/`FULL OUTER JOIN`, `WITH` CTEs, aggregates/expressions/`::`, window functions, scalar subqueries, `UNION`/`INTERSECT`/`EXCEPT`, `:batchexec`, query diagnostics, offline linter, formatter, lineage graph, schema diff & safety analyzer |
| `mysql` | Inline `ENUM(...)`, `CREATE [OR REPLACE] VIEW`, `TINYINT(1)` booleans, `DATETIME`, `AUTO_INCREMENT`, `GENERATED ALWAYS AS`, table options (`ENGINE`/`CHARSET`), composite PKs, `UNIQUE KEY`/`CHECK`, backtick identifiers, `?` / `sqlc.arg` / `sqlc.narg` / `@name` params, `sqlc.slice`, `ON DUPLICATE KEY UPDATE`, `INNER`/`LEFT`/`RIGHT`/`FULL OUTER JOIN`, `WITH` CTEs, aggregates/expressions/`CAST`, window functions, scalar subqueries, `UNION`/`INTERSECT`/`EXCEPT`, `:batchexec`, query diagnostics, offline linter, formatter, lineage graph, schema diff & safety analyzer |
| `sqlite` | Type affinity mapping, `CREATE [TEMP] VIEW`, `DATETIME`, `AUTOINCREMENT`, `STRICT`/`WITHOUT ROWID`, composite PKs, `CHECK`/`UNIQUE`, `"..."`/`[...]` identifiers, `?` / `sqlc.arg` / `sqlc.narg` / `@name` params, `sqlc.slice`, `ON CONFLICT ... DO UPDATE/DO NOTHING RETURNING`, `INSERT OR REPLACE`, `INNER`/`LEFT`/`RIGHT`/`FULL OUTER JOIN`, `WITH` CTEs, aggregates/expressions/`CAST`, window functions, scalar subqueries, `UNION`/`INTERSECT`/`EXCEPT`, `:batchexec`, query diagnostics, offline linter, formatter, lineage graph, schema diff & safety analyzer |

---

## CLI

```bash
sqlcx generate              # Parse SQL and generate typed code for all targets
sqlcx generate --dry-run    # Validate config, SQL, and planned outputs without writing files or cache
sqlcx check                 # Offline validation of config, SQL, duplicate names, and target conflicts (zero disk writes)
sqlcx inspect               # Offline summary of tables, enums, inferred query signatures, and targets
sqlcx inspect --json        # Offline machine-readable JSON inspection report on stdout (zero disk writes)
sqlcx diff <from> <to>                    # Offline schema diff and dialect-aware migration plan (files or directories)
sqlcx diff <from> <to> --json             # Offline machine-readable JSON schema diff report on stdout
sqlcx diff <from> <to> --sql              # Emit standalone migration plan SQL on stdout
sqlcx diff <from> <to> --check-destructive # Exit non-zero if destructive/breaking migration operations are detected
sqlcx lint [--json] [--strict]            # Offline SQL query and schema usage linter (zero disk writes)
sqlcx stats [--json] [--strict]           # Offline schema, query, parameter, coverage, and target metrics (zero disk writes)
sqlcx fmt [paths...] [--check] [--json]   # Deterministic SQL query canonicalizer and formatter (--check CI mode)
sqlcx graph [--json | --mermaid]          # Offline table FK, view dependency, and query read/write lineage graph
sqlcx init                                # Scaffold sql/ directory, migrations/, and sqlcx.toml
sqlcx schema                # Emit JSON Schema for sqlcx.toml / sqlcx.json validation
sqlcx migrate new <name>    # Create a new timestamped migration file
sqlcx migrate up            # Apply pending Postgres migrations (and optionally regenerate)
sqlcx migrate status        # Show pending, applied, and drifted migrations
sqlcx --version             # Print CLI version
```

`sqlcx check`, `sqlcx generate --dry-run`, `sqlcx inspect [--json]`, `sqlcx lint [--json] [--strict]`, `sqlcx stats [--json] [--strict]`, `sqlcx fmt --check`, and `sqlcx graph [--json | --mermaid]` run completely offline with zero disk writes (neither generated files nor `.sqlcx/ir.json` are created or modified). They validate `sqlcx.toml`/`sqlcx.json`, schema and query files, missing `-- name:` annotations, SQL query diagnostics (`unresolved_table`, `unknown_column`, `ambiguous_column`, `parameter_gap`), lint rules (`missing_where_clause`, `select_star_join`, `duplicate_param_name`, `unused_table`, `unused_column`), duplicate table/enum/query names (including casing collisions), and overlapping output file paths across targets.

`sqlcx inspect --json` prints deterministic camelCase JSON to stdout containing `parser`, `sqlDir`, `summary` (`tableCount`, `enumCount`, `queryCount`, `targetCount`, `generatedFileCount`), `tables`, `enums`, `queries` (each with `name`, `command`, `sourceFile`, `sql`, `params`, and inferred `returns`), and `targets` (each with `language`, `schema`, `driver`, `out`, `overrides`, and planned `files`).

---

## Configuration

**Minimal `sqlcx.toml`:**

```toml
sql    = "./sql"
parser = "postgres"

[[targets]]
language = "typescript"
out      = "src/generated"
schema   = "typebox"
driver   = "bun-sql"
```

**Multi-target `sqlcx.toml`:**

```toml
sql    = "./sql"
parser = "postgres"

[[targets]]
language = "typescript"
out      = "src/generated"
schema   = "typebox"
driver   = "bun-sql"

[[targets]]
language = "python"
out      = "py/generated"
schema   = "pydantic"
driver   = "asyncpg"

[[targets]]
language = "go"
out      = "internal/db"
schema   = "structs"
driver   = "pgx"

[[targets]]
language = "rust"
out      = "src/db"
schema   = "serde"
driver   = "sqlx"
```

**Type overrides (global and per-target):**

```toml
# Global portable overrides apply to all targets unless overridden per target
[overrides]
uuid = "string"

[[targets]]
language = "go"
out      = "internal/db"
schema   = "structs"
driver   = "database-sql"
[targets.overrides]
uuid    = "uuid.UUID"
numeric = "decimal.Decimal"
jsonb   = "string"

[[targets]]
language = "rust"
out      = "src/db"
schema   = "serde"
driver   = "sqlx"
[targets.overrides]
uuid    = "uuid::Uuid"
numeric = "rust_decimal::Decimal"
jsonb   = "String"
```

Custom type overrides apply consistently across TypeScript (`typebox`, `zod`, `zod/v3`), Python (`pydantic`), Go (`models.go` and `*.queries.go`), and Rust (`models.rs` and `*_queries.rs`). Unused standard imports (such as Go `"time"`/`"encoding/json"`, Rust `chrono`/`serde_json`, and Python `datetime`/`Any`) are pruned automatically when overridden.

---

## Architecture

```
SQL files --> Parser (postgres/mysql/sqlite) --> IR (tables, queries, enums)
                                                   |
                                                   +--> TypeScript Plugin --> schema.ts + *.queries.ts
                                                   +--> Python Plugin     --> models.py + *_queries.py
                                                   +--> Go Plugin         --> models.go + client.go + *.queries.go
                                                   +--> Rust Plugin       --> models.rs + client.rs + *_queries.rs
```

The IR (Intermediate Representation) is language-agnostic and cacheable. Each language plugin consumes the same IR and produces idiomatic output for its ecosystem.

Adding a new language means implementing `SchemaGenerator` and `DriverGenerator` traits against the IR.

---

## Project Structure

```
sqlcx/
├── crates/
│   ├── sqlcx-core/          # Core library (parser, IR, codegen, optional migrate)
│   │   └── src/
│   │       ├── parser/        # SQL parsers (postgres, mysql, sqlite, ddl, views, named_params, joins, cte, expr, compound, upsert, diagnostics)
│   │       ├── generator/     # Language plugins (typescript, python, go, rust_lang, enums, keywords, placeholders)
│   │       ├── migrate/       # Optional PostgreSQL migration runner
│   │       ├── formatter.rs   # Deterministic SQL query canonicalizer and formatter
│   │       ├── graph.rs       # Offline schema foreign key, view dependency, and query lineage graph
│   │       ├── linter.rs      # Deterministic offline SQL query and schema linter
│   │       ├── schema_diff.rs # Deterministic offline schema diff, migration plan, and destructive safety analyzer
│   │       ├── annotations.rs
│   │       ├── cache.rs
│   │       ├── config.rs
│   │       └── ir.rs
│   └── sqlcx/               # CLI binary crate (`sqlcx-orm`, bin `sqlcx`)
├── packages/
│   └── js/                  # npm binary distribution wrapper
├── examples/                # Example projects
└── tests/                   # Fixtures and multi-language typecheck scaffolds
```

---

## Development & Verification

```bash
# Format check
cargo fmt --check

# Lint (warnings denied)
cargo clippy --all-targets -- -D warnings

# Run all unit, snapshot, e2e, and CLI integration tests
cargo test --all-targets

# Verify sqlcx-core builds without migration/database dependencies
cargo check -p sqlcx-core --no-default-features

# Check npm wrapper syntax
node --check packages/js/bin/sqlcx
```

To enable the TypeScript compiler (`tsc`) checks locally during `cargo test`, install the fixture devDependencies once:

```bash
npm --prefix tests/typecheck ci
npm --prefix tests/typecheck-zod3 ci
```

---

## Contributing

Contributions are welcome. To add a new generator or fix a bug:

1. Inspect an existing generator (for example, `crates/sqlcx-core/src/generator/typescript/typebox.rs`)
2. Implement `SchemaGenerator` and optionally `DriverGenerator`
3. Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test --all-targets`

---

## License

MIT
