//! Shared DDL scanning and constraint parsing helpers for Postgres, MySQL, and SQLite.
//!
//! Handles balanced-parenthesis `CREATE TABLE` extraction, string/comment-aware
//! body splitting, quoted identifiers (`"..."`, `` `...` ``, `[...]`), composite
//! `PRIMARY KEY`, named/unnamed `UNIQUE` constraints, `CHECK` constraints, and
//! complex `DEFAULT` expressions without false-positive keyword matches.

use std::sync::LazyLock;

use regex::Regex;

use crate::parser::strip_ident_quotes;

#[derive(Debug, Clone)]
pub(crate) struct CreateTableBlock {
    pub name: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CreateViewBlock {
    pub name: String,
    pub is_materialized: bool,
    pub explicit_columns: Vec<String>,
    pub query_sql: String,
}

#[derive(Debug, Clone)]
pub(crate) struct TableBodyItem {
    pub text: String,
    pub leading_comments: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TableConstraint {
    PrimaryKey(Vec<String>),
    Unique(Vec<String>),
    Other,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ColumnFlags {
    pub is_not_null: bool,
    pub has_default: bool,
    pub is_pk: bool,
    pub is_unique: bool,
    pub is_auto_inc: bool,
    pub is_generated: bool,
}

static NOT_NULL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bNOT\s+NULL\b").unwrap());
static DEFAULT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bDEFAULT\b").unwrap());
static PK_INLINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bPRIMARY\s+KEY\b").unwrap());
static UNIQUE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bUNIQUE\b").unwrap());
static AUTO_INC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bAUTO_?INCREMENT\b").unwrap());
static GENERATED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bGENERATED\s+(?:ALWAYS|BY\s+DEFAULT)\s+AS\b").unwrap());

static LEADING_CONSTRAINT_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^CONSTRAINT\s+(?:"[^"]+"|`[^`]+`|\[[^\]]+\]|\w+)\s+"#).unwrap()
});

static TABLE_PK_HEAD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^PRIMARY\s+KEY\s*\(").unwrap());

static TABLE_UNIQUE_HEAD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)^UNIQUE(?:\s+NULLS\s+(?:NOT\s+)?DISTINCT)?(?:\s+(?:KEY|INDEX))?(?:\s+(?:"[^"]+"|`[^`]+`|\[[^\]]+\]|\w+))?\s*\("#,
    )
    .unwrap()
});

static TABLE_OTHER_CONSTRAINT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:CHECK\b|FOREIGN\s+KEY\b|EXCLUDE\b|CONSTRAINT\b|KEY\s+|INDEX\s+|FULLTEXT\s+|SPATIAL\s+)",
    )
    .unwrap()
});

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn keyword_at(bytes: &[u8], pos: usize, kw: &[u8]) -> bool {
    if pos + kw.len() > bytes.len() {
        return false;
    }
    if pos > 0 && is_ident_byte(bytes[pos - 1]) {
        return false;
    }
    if pos + kw.len() < bytes.len() && is_ident_byte(bytes[pos + kw.len()]) {
        return false;
    }
    bytes[pos..pos + kw.len()].eq_ignore_ascii_case(kw)
}

fn skip_ws_and_comments(bytes: &[u8], mut pos: usize) -> usize {
    loop {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos + 1 < bytes.len() && bytes[pos] == b'-' && bytes[pos + 1] == b'-' {
            pos += 2;
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        if pos + 1 < bytes.len() && bytes[pos] == b'/' && bytes[pos + 1] == b'*' {
            pos += 2;
            while pos + 1 < bytes.len() && !(bytes[pos] == b'*' && bytes[pos + 1] == b'/') {
                pos += 1;
            }
            pos = (pos + 2).min(bytes.len());
            continue;
        }
        break;
    }
    pos
}

/// Read an identifier (bare or quoted with `"..."`, `` `...` ``, `[...]`).
pub(crate) fn read_sql_ident(sql: &str, pos: usize) -> Option<(String, usize)> {
    let bytes = sql.as_bytes();
    let pos = skip_ws_and_comments(bytes, pos);
    if pos >= bytes.len() {
        return None;
    }

    match bytes[pos] {
        b'"' => {
            let mut i = pos + 1;
            let mut out = String::new();
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        out.push('"');
                        i += 2;
                        continue;
                    }
                    return Some((out, i + 1));
                }
                let ch = sql[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
            None
        }
        b'`' => {
            let mut i = pos + 1;
            let mut out = String::new();
            while i < bytes.len() {
                if bytes[i] == b'`' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'`' {
                        out.push('`');
                        i += 2;
                        continue;
                    }
                    return Some((out, i + 1));
                }
                let ch = sql[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
            None
        }
        b'[' => {
            let mut i = pos + 1;
            while i < bytes.len() && bytes[i] != b']' {
                i += 1;
            }
            if i >= bytes.len() {
                return None;
            }
            Some((sql[pos + 1..i].to_string(), i + 1))
        }
        b if b.is_ascii_alphabetic() || b == b'_' => {
            let mut i = pos + 1;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            Some((sql[pos..i].to_string(), i))
        }
        _ => None,
    }
}

/// Find the matching `)` for an opening `(` at `open_pos`, skipping strings,
/// quoted identifiers, line comments, and block comments.
fn find_matching_paren(sql: &str, open_pos: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    if bytes.get(open_pos) != Some(&b'(') {
        return None;
    }

    let mut depth = 0i32;
    let mut i = open_pos;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'"' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'`' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'`' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'`' {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'-' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Extract all `CREATE [TEMP|TEMPORARY|UNLOGGED] TABLE [IF NOT EXISTS] [schema.]name (body)`
/// statements from a SQL script, handling balanced parentheses, quoted names, strings,
/// comments, and trailing table options (`ENGINE=...`, `WITHOUT ROWID`, `STRICT`, etc.).
pub(crate) fn extract_create_table_blocks(sql: &str) -> Vec<CreateTableBlock> {
    let bytes = sql.as_bytes();
    let mut blocks = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        // Skip comments and string literals at top level
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'\'' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }

        if keyword_at(bytes, i, b"CREATE") {
            let mut pos = skip_ws_and_comments(bytes, i + 6);
            // Optional table modifiers: TEMP / TEMPORARY / UNLOGGED
            for modifier in [b"TEMPORARY".as_slice(), b"TEMP", b"UNLOGGED"] {
                if keyword_at(bytes, pos, modifier) {
                    pos = skip_ws_and_comments(bytes, pos + modifier.len());
                    break;
                }
            }
            if !keyword_at(bytes, pos, b"TABLE") {
                i += 6;
                continue;
            }
            pos = skip_ws_and_comments(bytes, pos + 5);

            // Optional IF NOT EXISTS
            if keyword_at(bytes, pos, b"IF") {
                let p1 = skip_ws_and_comments(bytes, pos + 2);
                if keyword_at(bytes, p1, b"NOT") {
                    let p2 = skip_ws_and_comments(bytes, p1 + 3);
                    if keyword_at(bytes, p2, b"EXISTS") {
                        pos = skip_ws_and_comments(bytes, p2 + 6);
                    }
                }
            }

            // Table name, with optional schema qualifier `schema.table`
            let Some((first_ident, after_first)) = read_sql_ident(sql, pos) else {
                i += 6;
                continue;
            };
            let mut next_pos = skip_ws_and_comments(bytes, after_first);
            let table_name = if bytes.get(next_pos) == Some(&b'.') {
                if let Some((second_ident, after_second)) = read_sql_ident(sql, next_pos + 1) {
                    next_pos = skip_ws_and_comments(bytes, after_second);
                    second_ident.to_lowercase()
                } else {
                    first_ident.to_lowercase()
                }
            } else {
                first_ident.to_lowercase()
            };

            if bytes.get(next_pos) == Some(&b'(')
                && let Some(close_pos) = find_matching_paren(sql, next_pos)
            {
                blocks.push(CreateTableBlock {
                    name: table_name,
                    body: sql[next_pos + 1..close_pos].to_string(),
                });
                i = close_pos + 1;
                continue;
            }
        }

        i += 1;
    }

    blocks
}

/// Find the end of a top-level SQL statement starting at `start` (stopping at `;`
/// at parenthesis depth 0, or EOF), skipping strings, quoted identifiers, and comments.
fn find_statement_end(sql: &str, start: usize) -> usize {
    let bytes = sql.as_bytes();
    let mut i = start;
    let mut depth = 0i32;

    while i < bytes.len() {
        match bytes[i] {
            b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'-' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b'\'' | b'"' | b'`' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == q {
                        if i + 1 < bytes.len() && bytes[i + 1] == q {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = (depth - 1).max(0);
                i += 1;
            }
            b';' if depth == 0 => return i,
            _ => i += 1,
        }
    }

    bytes.len()
}

/// Strip trailing `WITH [NO] DATA` or `WITH [CASCADED|LOCAL] CHECK OPTION` clauses
/// from a `CREATE [MATERIALIZED] VIEW ... AS <query>` body at parenthesis depth 0.
fn strip_trailing_view_options(query: &str) -> String {
    let bytes = query.as_bytes();
    let mut depth = 0i32;
    let mut i = 0usize;
    let mut last_with_pos: Option<usize> = None;

    while i < bytes.len() {
        match bytes[i] {
            b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'-' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b'\'' | b'"' | b'`' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == q {
                        if i + 1 < bytes.len() && bytes[i + 1] == q {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = (depth - 1).max(0);
                i += 1;
            }
            _ if depth == 0 && keyword_at(bytes, i, b"WITH") => {
                let p1 = skip_ws_and_comments(bytes, i + 4);
                let is_with_data = keyword_at(bytes, p1, b"DATA")
                    || (keyword_at(bytes, p1, b"NO")
                        && keyword_at(bytes, skip_ws_and_comments(bytes, p1 + 2), b"DATA"));
                let is_check_opt = keyword_at(bytes, p1, b"CHECK")
                    || ((keyword_at(bytes, p1, b"CASCADED") || keyword_at(bytes, p1, b"LOCAL"))
                        && {
                            let kw_len = if keyword_at(bytes, p1, b"CASCADED") {
                                8
                            } else {
                                5
                            };
                            keyword_at(bytes, skip_ws_and_comments(bytes, p1 + kw_len), b"CHECK")
                        });
                if is_with_data || is_check_opt {
                    last_with_pos = Some(i);
                }
                i += 4;
            }
            _ => i += 1,
        }
    }

    match last_with_pos {
        Some(pos) => query[..pos].trim().to_string(),
        None => query.trim().to_string(),
    }
}

/// Extract all `CREATE [OR REPLACE] [TEMP|TEMPORARY] [RECURSIVE] [MATERIALIZED] VIEW`
/// statements from a SQL script across Postgres, MySQL, and SQLite syntax variants.
pub(crate) fn extract_create_view_blocks(sql: &str) -> Vec<CreateViewBlock> {
    let bytes = sql.as_bytes();
    let mut blocks = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'\'' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }

        if keyword_at(bytes, i, b"CREATE") {
            let mut pos = skip_ws_and_comments(bytes, i + 6);
            let mut is_materialized = false;

            // Consume optional view modifiers before VIEW
            loop {
                if keyword_at(bytes, pos, b"OR") {
                    let p1 = skip_ws_and_comments(bytes, pos + 2);
                    if keyword_at(bytes, p1, b"REPLACE") {
                        pos = skip_ws_and_comments(bytes, p1 + 7);
                        continue;
                    }
                }
                if keyword_at(bytes, pos, b"TEMPORARY") {
                    pos = skip_ws_and_comments(bytes, pos + 9);
                    continue;
                }
                if keyword_at(bytes, pos, b"TEMP") {
                    pos = skip_ws_and_comments(bytes, pos + 4);
                    continue;
                }
                if keyword_at(bytes, pos, b"RECURSIVE") {
                    pos = skip_ws_and_comments(bytes, pos + 9);
                    continue;
                }
                if keyword_at(bytes, pos, b"MATERIALIZED") {
                    is_materialized = true;
                    pos = skip_ws_and_comments(bytes, pos + 12);
                    continue;
                }
                // MySQL ALGORITHM = UNDEFINED|MERGE|TEMPTABLE
                if keyword_at(bytes, pos, b"ALGORITHM") {
                    let p1 = skip_ws_and_comments(bytes, pos + 9);
                    if bytes.get(p1) == Some(&b'=')
                        && let Some((_, after_val)) = read_sql_ident(sql, p1 + 1)
                    {
                        pos = skip_ws_and_comments(bytes, after_val);
                        continue;
                    }
                }
                // MySQL DEFINER = user@host | CURRENT_USER[()]
                if keyword_at(bytes, pos, b"DEFINER") {
                    let p1 = skip_ws_and_comments(bytes, pos + 7);
                    if bytes.get(p1) == Some(&b'=') {
                        let mut p2 = skip_ws_and_comments(bytes, p1 + 1);
                        while p2 < bytes.len()
                            && !keyword_at(bytes, p2, b"SQL")
                            && !keyword_at(bytes, p2, b"VIEW")
                        {
                            p2 += 1;
                        }
                        pos = skip_ws_and_comments(bytes, p2);
                        continue;
                    }
                }
                // MySQL SQL SECURITY DEFINER|INVOKER
                if keyword_at(bytes, pos, b"SQL") {
                    let p1 = skip_ws_and_comments(bytes, pos + 3);
                    if keyword_at(bytes, p1, b"SECURITY") {
                        let p2 = skip_ws_and_comments(bytes, p1 + 8);
                        if let Some((_, after_sec)) = read_sql_ident(sql, p2) {
                            pos = skip_ws_and_comments(bytes, after_sec);
                            continue;
                        }
                    }
                }
                break;
            }

            if !keyword_at(bytes, pos, b"VIEW") {
                i += 6;
                continue;
            }
            pos = skip_ws_and_comments(bytes, pos + 4);

            // Optional IF NOT EXISTS
            if keyword_at(bytes, pos, b"IF") {
                let p1 = skip_ws_and_comments(bytes, pos + 2);
                if keyword_at(bytes, p1, b"NOT") {
                    let p2 = skip_ws_and_comments(bytes, p1 + 3);
                    if keyword_at(bytes, p2, b"EXISTS") {
                        pos = skip_ws_and_comments(bytes, p2 + 6);
                    }
                }
            }

            // View name with optional schema qualifier `schema.view`
            let Some((first_ident, after_first)) = read_sql_ident(sql, pos) else {
                i += 6;
                continue;
            };
            let mut next_pos = skip_ws_and_comments(bytes, after_first);
            let view_name = if bytes.get(next_pos) == Some(&b'.') {
                if let Some((second_ident, after_second)) = read_sql_ident(sql, next_pos + 1) {
                    next_pos = skip_ws_and_comments(bytes, after_second);
                    second_ident.to_lowercase()
                } else {
                    first_ident.to_lowercase()
                }
            } else {
                first_ident.to_lowercase()
            };

            // Optional explicit column list `(col1, col2, ...)`
            let explicit_columns = if bytes.get(next_pos) == Some(&b'(')
                && let Some(close_pos) = find_matching_paren(sql, next_pos)
            {
                let cols = parse_column_name_list(&sql[next_pos + 1..close_pos]);
                next_pos = skip_ws_and_comments(bytes, close_pos + 1);
                cols
            } else {
                Vec::new()
            };

            // Optional Postgres view options before AS: WITH (...), USING method, TABLESPACE name
            loop {
                if keyword_at(bytes, next_pos, b"WITH") {
                    let p1 = skip_ws_and_comments(bytes, next_pos + 4);
                    if bytes.get(p1) == Some(&b'(')
                        && let Some(close_pos) = find_matching_paren(sql, p1)
                    {
                        next_pos = skip_ws_and_comments(bytes, close_pos + 1);
                        continue;
                    }
                }
                if keyword_at(bytes, next_pos, b"USING")
                    && let Some((_, after_m)) = read_sql_ident(sql, next_pos + 5)
                {
                    next_pos = skip_ws_and_comments(bytes, after_m);
                    continue;
                }
                if keyword_at(bytes, next_pos, b"TABLESPACE")
                    && let Some((_, after_ts)) = read_sql_ident(sql, next_pos + 10)
                {
                    next_pos = skip_ws_and_comments(bytes, after_ts);
                    continue;
                }
                break;
            }

            if !keyword_at(bytes, next_pos, b"AS") {
                i += 6;
                continue;
            }
            let query_start = skip_ws_and_comments(bytes, next_pos + 2);
            let stmt_end = find_statement_end(sql, query_start);
            let query_sql = strip_trailing_view_options(&sql[query_start..stmt_end]);

            if !query_sql.is_empty() {
                blocks.push(CreateViewBlock {
                    name: view_name,
                    is_materialized,
                    explicit_columns,
                    query_sql,
                });
            }

            i = (stmt_end + 1).min(bytes.len());
            continue;
        }

        i += 1;
    }

    blocks
}

/// Split a `CREATE TABLE (...)` body into top-level comma-separated items while
/// preserving leading `--` comments for column annotations (`@enum`, `@json`)
/// and ignoring inline trailing comments and commas inside strings/parens.
pub(crate) fn split_table_body_items(body: &str) -> Vec<TableBodyItem> {
    let bytes = body.as_bytes();
    let mut items = Vec::new();
    let mut current = String::new();
    let mut leading_comments = String::new();
    let mut after_comma_same_line = false;
    let mut depth = 0i32;
    let mut i = 0usize;

    while i < bytes.len() {
        // Line comment `-- ...`
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            let start = i;
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            let comment = body[start..i].trim();
            if current.trim().is_empty() && !after_comma_same_line {
                if !leading_comments.is_empty() {
                    leading_comments.push('\n');
                }
                leading_comments.push_str(comment);
            }
            continue;
        }

        // Block comment `/* ... */`
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    after_comma_same_line = false;
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            current.push(' ');
            continue;
        }

        // Single-quoted string literal
        if bytes[i] == b'\'' {
            after_comma_same_line = false;
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            current.push_str(&body[start..i]);
            continue;
        }

        // Double-quoted or backtick-quoted identifier
        if bytes[i] == b'"' || bytes[i] == b'`' {
            after_comma_same_line = false;
            let quote = bytes[i];
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == quote {
                    if i + 1 < bytes.len() && bytes[i + 1] == quote {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            current.push_str(&body[start..i]);
            continue;
        }

        match bytes[i] {
            b'\n' => {
                after_comma_same_line = false;
                current.push('\n');
                i += 1;
            }
            b'(' => {
                after_comma_same_line = false;
                depth += 1;
                current.push('(');
                i += 1;
            }
            b')' => {
                after_comma_same_line = false;
                depth = (depth - 1).max(0);
                current.push(')');
                i += 1;
            }
            b',' if depth == 0 => {
                let text = current.trim().to_string();
                if !text.is_empty() {
                    items.push(TableBodyItem {
                        text,
                        leading_comments: std::mem::take(&mut leading_comments),
                    });
                } else {
                    leading_comments.clear();
                }
                current.clear();
                after_comma_same_line = true;
                i += 1;
            }
            _ => {
                let ch = body[i..].chars().next().unwrap();
                if !ch.is_ascii_whitespace() {
                    after_comma_same_line = false;
                }
                current.push(ch);
                i += ch.len_utf8();
            }
        }
    }

    let text = current.trim().to_string();
    if !text.is_empty() {
        items.push(TableBodyItem {
            text,
            leading_comments,
        });
    }

    items
}

/// Extract column names from a parenthesized column list `(col1, "col2" DESC, `col3`(191))`.
fn parse_column_name_list(inner: &str) -> Vec<String> {
    let mut cols = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    let bytes = inner.as_bytes();

    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            b',' if depth == 0 => {
                if let Some((col, _)) = read_sql_ident(&inner[start..i], 0) {
                    cols.push(col.to_lowercase());
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    if let Some((col, _)) = read_sql_ident(&inner[start..], 0) {
        cols.push(col.to_lowercase());
    }
    cols
}

/// Inspect a top-level table body item and classify table-level constraints:
/// - `[CONSTRAINT name] PRIMARY KEY (col1, col2)`
/// - `[CONSTRAINT name] UNIQUE [NULLS NOT DISTINCT] [KEY|INDEX] [name] (col1, col2)`
/// - `[CONSTRAINT name] CHECK (...)`, `FOREIGN KEY ...`, `KEY ...`, `INDEX ...`, etc.
///
/// Returns `None` if the item is a column definition.
pub(crate) fn parse_table_constraint(item: &str) -> Option<TableConstraint> {
    let trimmed = item.trim();
    let stripped = if let Some(m) = LEADING_CONSTRAINT_NAME_RE.find(trimmed) {
        trimmed[m.end()..].trim_start()
    } else {
        trimmed
    };

    if let Some(m) = TABLE_PK_HEAD_RE.find(stripped) {
        let open_pos = m.end() - 1;
        if let Some(close_pos) = find_matching_paren(stripped, open_pos) {
            let cols = parse_column_name_list(&stripped[open_pos + 1..close_pos]);
            return Some(TableConstraint::PrimaryKey(cols));
        }
        return Some(TableConstraint::Other);
    }

    if let Some(m) = TABLE_UNIQUE_HEAD_RE.find(stripped) {
        let open_pos = m.end() - 1;
        if let Some(close_pos) = find_matching_paren(stripped, open_pos) {
            let cols = parse_column_name_list(&stripped[open_pos + 1..close_pos]);
            return Some(TableConstraint::Unique(cols));
        }
        return Some(TableConstraint::Other);
    }

    if TABLE_OTHER_CONSTRAINT_RE.is_match(stripped) {
        return Some(TableConstraint::Other);
    }

    None
}

/// Replace single-quoted string contents and parenthesized expression contents
/// with ASCII spaces so inline `CHECK (...)` or `DEFAULT '...'` expressions
/// cannot cause false-positive matches for `NOT NULL`, `UNIQUE`, `PRIMARY KEY`, etc.
pub(crate) fn mask_strings_and_parens(rest: &str) -> String {
    let bytes = rest.as_bytes();
    let mut out = String::with_capacity(rest.len());
    let mut depth = 0i32;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'\'' {
            out.push(' ');
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        out.push_str("  ");
                        i += 2;
                        continue;
                    }
                    out.push(' ');
                    i += 1;
                    break;
                }
                let ch = rest[i..].chars().next().unwrap();
                for _ in 0..ch.len_utf8() {
                    out.push(' ');
                }
                i += ch.len_utf8();
            }
            continue;
        }

        match bytes[i] {
            b'(' => {
                depth += 1;
                out.push(' ');
                i += 1;
            }
            b')' => {
                depth = (depth - 1).max(0);
                out.push(' ');
                i += 1;
            }
            _ if depth > 0 => {
                let ch = rest[i..].chars().next().unwrap();
                for _ in 0..ch.len_utf8() {
                    out.push(' ');
                }
                i += ch.len_utf8();
            }
            _ => {
                let ch = rest[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }

    out
}

/// Extract column-level constraint flags from the remainder of a column definition
/// after its name and data type.
pub(crate) fn parse_column_flags(rest: &str) -> ColumnFlags {
    let masked = mask_strings_and_parens(rest);
    ColumnFlags {
        is_not_null: NOT_NULL_RE.is_match(&masked),
        has_default: DEFAULT_RE.is_match(&masked),
        is_pk: PK_INLINE_RE.is_match(&masked),
        is_unique: UNIQUE_RE.is_match(&masked),
        is_auto_inc: AUTO_INC_RE.is_match(&masked),
        is_generated: GENERATED_RE.is_match(&masked),
    }
}

/// Strip quotes from a raw SQL identifier token and lowercase it.
#[allow(dead_code)]
pub(crate) fn normalize_ident(raw: &str) -> String {
    strip_ident_quotes(raw).to_lowercase()
}

/// Push a column name into `primary_key` if not already present.
pub(crate) fn push_unique_pk(primary_key: &mut Vec<String>, col: String) {
    if !primary_key.contains(&col) {
        primary_key.push(col);
    }
}

/// Push a unique constraint column list if non-empty and not already present.
pub(crate) fn push_unique_constraint(unique_constraints: &mut Vec<Vec<String>>, cols: Vec<String>) {
    if !cols.is_empty() && !unique_constraints.contains(&cols) {
        unique_constraints.push(cols);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_create_table_ignores_commented_out_tables() {
        let sql = r#"
-- CREATE TABLE fake_one (id INT);
/* CREATE TABLE fake_two (id INT); */
CREATE TABLE real_table (
  id INT PRIMARY KEY,
  note TEXT DEFAULT 'CREATE TABLE fake_three (id INT)'
);
"#;
        let blocks = extract_create_table_blocks(sql);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].name, "real_table");
    }

    #[test]
    fn split_table_body_items_ignores_inline_comments_and_preserves_leading_annotations() {
        let body = r#"
  id INT PRIMARY KEY, -- inline comment with NOT NULL
  -- @enum("a", "b")
  status TEXT DEFAULT 'a, b' -- trailing comment
"#;
        let items = split_table_body_items(body);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "id INT PRIMARY KEY");
        assert!(items[0].leading_comments.is_empty());
        assert_eq!(items[1].text, "status TEXT DEFAULT 'a, b'");
        assert_eq!(items[1].leading_comments, "-- @enum(\"a\", \"b\")");
    }

    #[test]
    fn parse_table_constraint_handles_named_pk_unique_and_check() {
        assert_eq!(
            parse_table_constraint("CONSTRAINT pk_ab PRIMARY KEY (\"a\", `b`)"),
            Some(TableConstraint::PrimaryKey(vec![
                "a".to_string(),
                "b".to_string()
            ]))
        );
        assert_eq!(
            parse_table_constraint("UNIQUE NULLS NOT DISTINCT (tenant_id, email)"),
            Some(TableConstraint::Unique(vec![
                "tenant_id".to_string(),
                "email".to_string()
            ]))
        );
        assert_eq!(
            parse_table_constraint("CONSTRAINT chk_pos CHECK (amount > 0)"),
            Some(TableConstraint::Other)
        );
        assert_eq!(parse_table_constraint("email TEXT NOT NULL UNIQUE"), None);
    }

    #[test]
    fn parse_column_flags_ignores_keywords_inside_strings_and_check_parens() {
        let flags = parse_column_flags(
            "DEFAULT 'NOT NULL UNIQUE PRIMARY KEY' CHECK (bio IS NOT NULL AND bio <> 'x')",
        );
        assert!(!flags.is_not_null);
        assert!(!flags.is_unique);
        assert!(!flags.is_pk);
        assert!(flags.has_default);
    }
}
