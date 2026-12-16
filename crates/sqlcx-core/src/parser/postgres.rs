use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use crate::error::Result;
use crate::generator::placeholders::extract_sqlc_slices;
use crate::ir::{ColumnDef, EnumDef, QueryDef, RelationKind, SqlType, SqlTypeCategory, TableDef};
use crate::parser::compound::{resolve_compound_select_columns, split_compound_branches};
use crate::parser::cte::resolve_cte_context_for_dialect;
use crate::parser::ddl::{
    TableConstraint, extract_create_table_blocks, parse_column_flags, parse_table_constraint,
    push_unique_constraint, push_unique_pk, read_sql_ident, split_table_body_items,
};
use crate::parser::diagnostics::ensure_query_diagnostics_clean;
use crate::parser::expr::SqlDialect;
use crate::parser::joins::parse_join_clauses;
use crate::parser::named_params::{NamedParamDialect, rewrite_named_params};
use crate::parser::upsert::parse_upsert;
use crate::parser::views::resolve_views_into_tables;
use crate::parser::{
    DatabaseParser, InferredParamCol, apply_column_annotations, apply_named_param_meta,
    build_params, extract_insert_value_bindings, extract_subquery_spans,
    extract_update_set_assignments, find_from_table_in_sql, infer_slice_params_in_span,
    make_bigint_type, mask_sql_string_literals, merge_inferred_params,
    resolve_inferred_param_types, resolve_returning_columns_in_sql, split_query_blocks,
};

// ── Static regex patterns ────────────────────────────────────────────────────

static ENUM_DEF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)CREATE\s+TYPE\s+(?:(?:"[^"]+"|\w+)\.)?(?:"([^"]+)"|(\w+))\s+AS\s+ENUM\s*\(\s*((?:'[^']*'(?:\s*,\s*'[^']*')*)?)\s*\)"#,
    )
    .unwrap()
});

static ENUM_VAL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"'([^']*)'").unwrap());

static MULTI_WORD_TZ_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(timestamp|time)(?:\s*\([^)]*\))?\s+(with(?:out)?)\s+time\s+zone(\[\])?")
        .unwrap()
});

static COL_TYPE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^(?:(?:"[^"]+"|\w+)\.)?(?:"([^"]+)"|(\w+))(\s*\([^)]*\))?(\[\])?"#).unwrap()
});

static PARAM_INDEX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$(\d+)").unwrap());

static WHERE_PARAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:(\w+)\s*\(\s*(?:"?(\w+)"?\.)?"?(\w+)"?\s*\)|(?:"?(\w+)"?\.)?"?(\w+)"?)\s*(?:=|!=|<>|<=?|>=?|(?:NOT\s+)?(?:I?LIKE|IN|IS))\s*\$(\d+)"#,
    )
    .unwrap()
});

static ANY_PARAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:(\w+)\s*\(\s*(?:"?(\w+)"?\.)?"?(\w+)"?\s*\)|(?:"?(\w+)"?\.)?"?(\w+)"?)\s*(?:=|!=|<>|<=?|>=?|(?:NOT\s+)?I?LIKE)\s*(?:ANY|ALL|SOME)\s*\(\s*\$(\d+)(?:\s*::\s*([A-Za-z0-9_\s"\[\]]+))?\s*\)"#,
    )
    .unwrap()
});

static REVERSE_ANY_PARAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\$(\d+)\s*(?:=|!=|<>)\s*(?:ANY|ALL|SOME)\s*\(\s*(?:"?(\w+)"?\.)?"?(\w+)"?\s*\)"#,
    )
    .unwrap()
});

static DOLLAR_LIMIT_OFFSET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(LIMIT|OFFSET)\s+\$(\d+)").unwrap());

// ── Type mapping ─────────────────────────────────────────────────────────────

fn type_category(normalized: &str) -> Option<SqlTypeCategory> {
    match normalized {
        "text" | "varchar" | "char" | "character varying" | "character" | "name" => {
            Some(SqlTypeCategory::String)
        }
        "integer" | "int" | "int2" | "int4" | "int8" | "smallint" | "bigint" | "smallserial"
        | "serial" | "bigserial" | "real" | "double precision" | "numeric" | "decimal"
        | "float" | "float4" | "float8" => Some(SqlTypeCategory::Number),
        "boolean" | "bool" => Some(SqlTypeCategory::Boolean),
        "timestamp"
        | "timestamptz"
        | "date"
        | "time"
        | "timetz"
        | "timestamp without time zone"
        | "timestamp with time zone"
        | "time without time zone"
        | "time with time zone" => Some(SqlTypeCategory::Date),
        "json" | "jsonb" => Some(SqlTypeCategory::Json),
        "uuid" => Some(SqlTypeCategory::Uuid),
        "bytea" => Some(SqlTypeCategory::Binary),
        _ => None,
    }
}

fn is_serial(normalized: &str) -> bool {
    matches!(normalized, "smallserial" | "serial" | "bigserial")
}

fn strip_type_params(s: &str) -> &str {
    s.find('(').map(|i| s[..i].trim()).unwrap_or(s.trim())
}

fn resolve_sql_type(raw: &str, enum_names: &HashSet<String>) -> SqlType {
    let trimmed = raw.trim();

    // Array detection
    if let Some(base_raw) = trimmed.strip_suffix("[]") {
        let element = resolve_sql_type(base_raw, enum_names);
        return SqlType {
            raw: trimmed.to_string(),
            normalized: format!("{}[]", element.normalized),
            category: element.category.clone(),
            element_type: Some(Box::new(element)),
            enum_name: None,
            enum_values: None,
            json_shape: None,
        };
    }

    let normalized = strip_type_params(trimmed).to_lowercase();

    if let Some(cat) = type_category(&normalized) {
        return SqlType {
            raw: trimmed.to_string(),
            normalized,
            category: cat,
            element_type: None,
            enum_name: None,
            enum_values: None,
            json_shape: None,
        };
    }

    // Check for known enum
    if enum_names.contains(&normalized) {
        return SqlType {
            raw: trimmed.to_string(),
            normalized: normalized.clone(),
            category: SqlTypeCategory::Enum,
            element_type: None,
            enum_name: Some(normalized),
            enum_values: None,
            json_shape: None,
        };
    }

    SqlType {
        raw: trimmed.to_string(),
        normalized,
        category: SqlTypeCategory::Unknown,
        element_type: None,
        enum_name: None,
        enum_values: None,
        json_shape: None,
    }
}

// ── Enum parsing ─────────────────────────────────────────────────────────────

fn parse_enum_defs(sql: &str) -> Vec<EnumDef> {
    let mut enums = Vec::new();
    for cap in ENUM_DEF_RE.captures_iter(sql) {
        let name = cap
            .get(1)
            .or_else(|| cap.get(2))
            .map(|m| m.as_str().to_lowercase())
            .unwrap_or_default();
        let values_raw = &cap[3];
        let values: Vec<String> = ENUM_VAL_RE
            .captures_iter(values_raw)
            .map(|v| v[1].to_string())
            .collect();
        enums.push(EnumDef { name, values });
    }
    enums
}

// ── Schema parsing ───────────────────────────────────────────────────────────

const MULTI_WORD_TYPES: &[&str] = &["character varying", "double precision"];

struct ParsedColumn {
    col: ColumnDef,
    is_pk: bool,
    is_unique: bool,
}

fn parse_column_line(line: &str, enum_names: &HashSet<String>) -> Option<ParsedColumn> {
    let line = line.trim();
    if line.is_empty() || parse_table_constraint(line).is_some() {
        return None;
    }

    let (raw_col_name, after_ident) = read_sql_ident(line, 0)?;
    let col_name = raw_col_name.to_lowercase();
    let after_name = line[after_ident..].trim_start();
    if after_name.is_empty() {
        return None;
    }

    // Determine the type: check multi-word types first, tracking matched byte length safely.
    let mut raw_type: Option<String> = None;
    let mut matched_len = 0usize;

    if let Some(cap) = MULTI_WORD_TZ_RE.captures(after_name) {
        let base = cap[1].to_lowercase();
        let tz = cap[2].to_lowercase();
        let arr = if cap.get(3).is_some() { "[]" } else { "" };
        raw_type = Some(format!("{base} {tz} time zone{arr}"));
        matched_len = cap[0].len();
    }

    if raw_type.is_none() {
        for mwt in MULTI_WORD_TYPES {
            if after_name.len() >= mwt.len()
                && after_name.is_char_boundary(mwt.len())
                && after_name[..mwt.len()].eq_ignore_ascii_case(mwt)
            {
                let mut end = mwt.len();
                let tail = &after_name[end..];
                if let Some(paren_start) = tail.find('(')
                    && tail[..paren_start].chars().all(|c| c.is_ascii_whitespace())
                    && let Some(paren_end) = tail[paren_start..].find(')')
                {
                    end += paren_start + paren_end + 1;
                }
                if after_name[end..].starts_with("[]") {
                    end += 2;
                    raw_type = Some(format!("{mwt}[]"));
                } else {
                    raw_type = Some((*mwt).to_string());
                }
                matched_len = end;
                break;
            }
        }
    }

    if raw_type.is_none()
        && let Some(cap) = COL_TYPE_RE.captures(after_name)
    {
        let base = cap.get(1).or_else(|| cap.get(2)).unwrap().as_str();
        let params_part = cap.get(3).map(|m| m.as_str().trim()).unwrap_or("");
        let is_array = cap.get(4).is_some();
        raw_type = Some(if is_array {
            format!("{base}{params_part}[]")
        } else {
            format!("{base}{params_part}")
        });
        matched_len = cap[0].len();
    }
    let raw_type = raw_type.unwrap_or_else(|| "unknown".to_string());

    let rest = &after_name[matched_len..];
    let flags = parse_column_flags(rest);
    let is_serial_type = is_serial(&raw_type.to_lowercase());
    let sql_type = resolve_sql_type(&raw_type, enum_names);

    Some(ParsedColumn {
        col: ColumnDef {
            name: col_name,
            alias: None,
            source_table: None,
            sql_type,
            nullable: !flags.is_not_null,
            has_default: flags.has_default || is_serial_type || flags.is_generated,
        },
        is_pk: flags.is_pk,
        is_unique: flags.is_unique,
    })
}

fn parse_schema_tables(sql: &str, enum_names: &HashSet<String>) -> Vec<TableDef> {
    let mut tables = Vec::new();

    for block in extract_create_table_blocks(sql) {
        let mut columns = Vec::new();
        let mut primary_key: Vec<String> = Vec::new();
        let mut unique_constraints: Vec<Vec<String>> = Vec::new();

        for item in split_table_body_items(&block.body) {
            match parse_table_constraint(&item.text) {
                Some(TableConstraint::PrimaryKey(cols)) => {
                    for col in cols {
                        push_unique_pk(&mut primary_key, col);
                    }
                    continue;
                }
                Some(TableConstraint::Unique(cols)) => {
                    push_unique_constraint(&mut unique_constraints, cols);
                    continue;
                }
                Some(TableConstraint::Other) => continue,
                None => {}
            }

            let Some(mut parsed) = parse_column_line(&item.text, enum_names) else {
                continue;
            };

            if !item.leading_comments.is_empty() {
                apply_column_annotations(&mut parsed.col, &item.leading_comments, &item.text);
            }

            if parsed.is_pk {
                push_unique_pk(&mut primary_key, parsed.col.name.clone());
            }
            if parsed.is_unique {
                push_unique_constraint(&mut unique_constraints, vec![parsed.col.name.clone()]);
            }
            columns.push(parsed.col);
        }

        // PK columns are implicitly NOT NULL
        for col in &mut columns {
            if primary_key.contains(&col.name) {
                col.nullable = false;
                if is_serial(&col.sql_type.normalized) {
                    col.has_default = true;
                }
            }
        }

        tables.push(TableDef {
            name: block.name,
            columns,
            primary_key,
            unique_constraints,
            kind: RelationKind::Table,
        });
    }

    tables
}

// ── Query parsing ────────────────────────────────────────────────────────────

fn extract_param_indices(sql: &str) -> Vec<u32> {
    let masked = mask_sql_string_literals(sql);
    let mut indices: HashSet<u32> = HashSet::new();
    for cap in PARAM_INDEX_RE.captures_iter(&masked) {
        if let Ok(idx) = cap[1].parse::<u32>()
            && idx > 0
        {
            indices.insert(idx);
        }
    }
    let mut sorted: Vec<u32> = indices.into_iter().collect();
    sorted.sort();
    sorted
}

fn collect_where_dollar_matches(slice: &str, result: &mut HashMap<u32, InferredParamCol>) {
    let sql_keywords: HashSet<&str> = [
        "not", "and", "or", "where", "set", "when", "then", "else", "case", "between", "exists",
        "any", "all", "some", "having",
    ]
    .into_iter()
    .collect();

    for cap in WHERE_PARAM_RE.captures_iter(slice) {
        if let Ok(idx) = cap[6].parse::<u32>()
            && idx > 0
        {
            if cap.get(1).is_some() && cap.get(3).is_some() {
                let qualifier = cap.get(2).map(|m| m.as_str().to_lowercase());
                let col = cap[3].to_lowercase();
                result.insert(idx, InferredParamCol::new(qualifier, col));
            } else if let Some(m) = cap.get(5) {
                let word = m.as_str().to_lowercase();
                if !sql_keywords.contains(word.as_str()) {
                    let qualifier = cap.get(4).map(|q| q.as_str().to_lowercase());
                    result.insert(idx, InferredParamCol::new(qualifier, word));
                }
            }
        }
    }

    // Postgres `col = ANY($1)` / `col != ALL($1)` / `col = SOME($1)` -> array-typed parameter
    for cap in ANY_PARAM_RE.captures_iter(slice) {
        if let Ok(idx) = cap[6].parse::<u32>()
            && idx > 0
        {
            if cap.get(1).is_some() && cap.get(3).is_some() {
                let qualifier = cap.get(2).map(|m| m.as_str().to_lowercase());
                let col = cap[3].to_lowercase();
                result.insert(idx, InferredParamCol::new_array(qualifier, col));
            } else if let Some(m) = cap.get(5) {
                let word = m.as_str().to_lowercase();
                if !sql_keywords.contains(word.as_str()) {
                    let qualifier = cap.get(4).map(|q| q.as_str().to_lowercase());
                    result.insert(idx, InferredParamCol::new_array(qualifier, word));
                }
            }
        }
    }

    // Postgres `$1 = ANY(array_col)` -> unwrapped element-typed parameter
    for cap in REVERSE_ANY_PARAM_RE.captures_iter(slice) {
        if let Ok(idx) = cap[1].parse::<u32>()
            && idx > 0
        {
            let word = cap[3].to_lowercase();
            if !sql_keywords.contains(word.as_str()) {
                let qualifier = cap.get(2).map(|q| q.as_str().to_lowercase());
                result.insert(idx, InferredParamCol::new_element(qualifier, word));
            }
        }
    }
}

fn infer_param_columns(sql: &str) -> HashMap<u32, InferredParamCol> {
    let masked = mask_sql_string_literals(sql);
    let mut result = HashMap::new();

    // INSERT pattern (handles single-row and multi-row VALUES, literals, function calls, and upserts)
    if let Some((_, bindings)) = extract_insert_value_bindings(&masked) {
        for (col, _, val_expr) in &bindings {
            for cap in PARAM_INDEX_RE.captures_iter(val_expr) {
                if let Ok(idx) = cap[1].parse::<u32>()
                    && idx > 0
                {
                    result
                        .entry(idx)
                        .or_insert_with(|| InferredParamCol::new(None, col.clone()));
                }
            }
        }

        if let Some(upsert) = parse_upsert(&masked) {
            if let Some((_, w_clause)) = &upsert.conflict_where {
                collect_where_dollar_matches(w_clause, &mut result);
            }
            for assign in &upsert.assignments {
                collect_where_dollar_matches(&assign.expr, &mut result);
                for cap in PARAM_INDEX_RE.captures_iter(&assign.expr) {
                    if let Ok(idx) = cap[1].parse::<u32>()
                        && idx > 0
                    {
                        result
                            .entry(idx)
                            .or_insert_with(|| InferredParamCol::new(None, assign.column.clone()));
                    }
                }
            }
            if let Some((_, w_clause)) = &upsert.update_where {
                collect_where_dollar_matches(w_clause, &mut result);
            }
        }

        return result;
    }

    // WHERE/SET pattern (handles optional qualifier e.g. `o.slug = $1` and `FUNC(u.email) = $1`)
    collect_where_dollar_matches(&masked, &mut result);

    // Infer parameters inside `UPDATE ... SET col = COALESCE($1, col)` expressions
    for (col, _, expr_text) in extract_update_set_assignments(&masked) {
        for cap in PARAM_INDEX_RE.captures_iter(&expr_text) {
            if let Ok(idx) = cap[1].parse::<u32>()
                && idx > 0
            {
                result
                    .entry(idx)
                    .or_insert_with(|| InferredParamCol::new(None, col.clone()));
            }
        }
    }

    // Infer `LIMIT $N` / `OFFSET $N` as bigint when not already inferred
    for cap in DOLLAR_LIMIT_OFFSET_RE.captures_iter(&masked) {
        if let Ok(idx) = cap[2].parse::<u32>()
            && idx > 0
        {
            let col_name = cap[1].to_lowercase();
            result
                .entry(idx)
                .or_insert_with(|| InferredParamCol::new_typed(col_name, make_bigint_type()));
        }
    }

    result
}

fn resolve_return_columns(
    sql: &str,
    table: Option<&TableDef>,
    schema_tables: &[TableDef],
    enums: &[EnumDef],
    source_file: &str,
) -> Result<Vec<ColumnDef>> {
    // Check RETURNING clause first
    if let Some(returning) = resolve_returning_columns_in_sql(
        sql,
        table,
        schema_tables,
        enums,
        SqlDialect::Postgres,
        source_file,
    )? {
        return Ok(returning);
    }

    resolve_compound_select_columns(
        sql,
        table,
        schema_tables,
        enums,
        SqlDialect::Postgres,
        source_file,
    )
}

// ── Public API ───────────────────────────────────────────────────────────────

pub struct PostgresParser;

impl PostgresParser {
    pub fn new() -> Self {
        Self
    }
}

impl Default for PostgresParser {
    fn default() -> Self {
        Self::new()
    }
}

impl DatabaseParser for PostgresParser {
    fn parse_schema(&self, sql: &str) -> Result<(Vec<TableDef>, Vec<EnumDef>)> {
        let enums = parse_enum_defs(sql);
        let enum_names: HashSet<String> = enums.iter().map(|e| e.name.clone()).collect();
        let mut tables = parse_schema_tables(sql, &enum_names);
        resolve_views_into_tables(sql, &mut tables, &enums, SqlDialect::Postgres)?;
        Ok((tables, enums))
    }

    fn parse_queries(
        &self,
        sql: &str,
        tables: &[TableDef],
        enums: &[EnumDef],
        source_file: &str,
    ) -> Result<Vec<QueryDef>> {
        let blocks = split_query_blocks(sql);
        let mut queries = Vec::new();

        for block in blocks {
            let rewritten = rewrite_named_params(&block.sql, NamedParamDialect::Dollar);
            let block_sql = rewritten.sql;

            let cte_res = resolve_cte_context_for_dialect(
                &block_sql,
                tables,
                enums,
                SqlDialect::Postgres,
                source_file,
                true,
            )?;
            let (effective_tables, main_start): (&[TableDef], usize) = match &cte_res {
                Some(res) => (&res.effective_tables, res.main_start),
                None => (tables, 0),
            };
            let main_sql = &block_sql[main_start..];

            let table = find_from_table_in_sql(main_sql, effective_tables);
            let alias_map = parse_join_clauses(main_sql, effective_tables, source_file).ok();
            let dollar_param_indices = extract_param_indices(&block_sql);
            let raw_slices = extract_sqlc_slices(&block_sql);
            let mut next_slice_idx = dollar_param_indices.iter().copied().max().unwrap_or(0);
            let mut slice_idx_by_name: HashMap<String, u32> = HashMap::new();
            let mut indexed_slices: Vec<(usize, usize, u32, String)> = Vec::new();
            let mut all_param_indices = dollar_param_indices.clone();
            for s in raw_slices {
                let key = s.name.to_lowercase();
                let idx = *slice_idx_by_name.entry(key).or_insert_with(|| {
                    next_slice_idx += 1;
                    all_param_indices.push(next_slice_idx);
                    next_slice_idx
                });
                indexed_slices.push((s.start, s.end, idx, s.name));
            }

            let empty_scopes: &[(usize, usize, Vec<TableDef>)] = &[];
            let cte_scopes = cte_res
                .as_ref()
                .map(|r| r.cte_scopes.as_slice())
                .unwrap_or(empty_scopes);
            ensure_query_diagnostics_clean(
                &block.name,
                &block.comments,
                main_sql,
                cte_scopes,
                &block_sql,
                effective_tables,
                &dollar_param_indices,
                true,
                source_file,
            )?;

            let masked_full = mask_sql_string_literals(&block_sql);
            let mut inferred_cols = HashMap::new();
            if let Some(res) = &cte_res {
                for (start, end, scope_tables) in &res.cte_scopes {
                    let cte_sql = &block_sql[*start..*end];
                    let cte_table = find_from_table_in_sql(cte_sql, scope_tables);
                    let cte_alias_map = parse_join_clauses(cte_sql, scope_tables, source_file).ok();
                    let mut cte_inferred = infer_param_columns(cte_sql);
                    merge_inferred_params(
                        &mut cte_inferred,
                        infer_slice_params_in_span(&masked_full, *start, *end, &indexed_slices),
                    );
                    resolve_inferred_param_types(
                        &mut cte_inferred,
                        cte_table,
                        cte_alias_map.as_ref(),
                    );
                    merge_inferred_params(&mut inferred_cols, cte_inferred);
                }
            }
            let main_branches = split_compound_branches(main_sql);
            if main_branches.len() > 1 {
                for branch in &main_branches {
                    let branch_sql = &main_sql[branch.start..branch.end];
                    let branch_table = find_from_table_in_sql(branch_sql, effective_tables);
                    let branch_alias_map =
                        parse_join_clauses(branch_sql, effective_tables, source_file).ok();
                    let mut branch_inferred = infer_param_columns(branch_sql);
                    merge_inferred_params(
                        &mut branch_inferred,
                        infer_slice_params_in_span(
                            &masked_full,
                            main_start + branch.start,
                            main_start + branch.end,
                            &indexed_slices,
                        ),
                    );
                    resolve_inferred_param_types(
                        &mut branch_inferred,
                        branch_table,
                        branch_alias_map.as_ref(),
                    );
                    merge_inferred_params(&mut inferred_cols, branch_inferred);
                }
            } else {
                let mut main_inferred = infer_param_columns(main_sql);
                merge_inferred_params(
                    &mut main_inferred,
                    infer_slice_params_in_span(
                        &masked_full,
                        main_start,
                        block_sql.len(),
                        &indexed_slices,
                    ),
                );
                resolve_inferred_param_types(&mut main_inferred, table, alias_map.as_ref());
                merge_inferred_params(&mut inferred_cols, main_inferred);

                let masked_main = mask_sql_string_literals(main_sql);
                for (sub_start, sub_end) in extract_subquery_spans(&masked_main) {
                    let sub_sql = &main_sql[sub_start..sub_end];
                    let sub_table = find_from_table_in_sql(sub_sql, effective_tables);
                    let sub_alias_map =
                        parse_join_clauses(sub_sql, effective_tables, source_file).ok();
                    let mut sub_inferred = infer_param_columns(sub_sql);
                    merge_inferred_params(
                        &mut sub_inferred,
                        infer_slice_params_in_span(
                            &masked_full,
                            main_start + sub_start,
                            main_start + sub_end,
                            &indexed_slices,
                        ),
                    );
                    resolve_inferred_param_types(
                        &mut sub_inferred,
                        sub_table,
                        sub_alias_map.as_ref(),
                    );
                    merge_inferred_params(&mut inferred_cols, sub_inferred);
                }
            }

            apply_named_param_meta(&mut inferred_cols, &rewritten.named_meta);
            let params = build_params(
                &block.comments,
                table,
                alias_map.as_ref(),
                all_param_indices,
                inferred_cols,
            );
            let returns =
                resolve_return_columns(main_sql, table, effective_tables, enums, source_file)?;

            let clean_sql = block_sql
                .trim_end()
                .trim_end_matches(';')
                .trim()
                .to_string();

            queries.push(QueryDef {
                name: block.name,
                command: block.command,
                sql: clean_sql,
                params,
                param_occurrences: Vec::new(),
                returns,
                source_file: source_file.to_string(),
            });
        }

        Ok(queries)
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{QueryCommand, SqlTypeCategory};
    use crate::parser::DatabaseParser;

    const SCHEMA_SQL: &str = include_str!("../../../../tests/fixtures/schema.sql");
    const QUERIES_SQL: &str = include_str!("../../../../tests/fixtures/queries/users.sql");

    #[test]
    fn parses_enum_type() {
        let parser = PostgresParser::new();
        let (_, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        assert_eq!(enums.len(), 1);
        assert_eq!(enums[0].name, "user_status");
        assert_eq!(enums[0].values, vec!["active", "inactive", "banned"]);
    }

    #[test]
    fn parses_users_table() {
        let parser = PostgresParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let users = tables.iter().find(|t| t.name == "users").unwrap();
        assert_eq!(users.columns.len(), 7);
        assert_eq!(users.primary_key, vec!["id"]);

        let id_col = &users.columns[0];
        assert_eq!(id_col.name, "id");
        assert_eq!(id_col.sql_type.category, SqlTypeCategory::Number);
        assert!(id_col.has_default); // SERIAL has implicit default
        assert!(!id_col.nullable);

        let bio_col = users.columns.iter().find(|c| c.name == "bio").unwrap();
        assert!(bio_col.nullable);

        let tags_col = users.columns.iter().find(|c| c.name == "tags").unwrap();
        assert!(tags_col.sql_type.element_type.is_some());
    }

    #[test]
    fn parses_posts_table() {
        let parser = PostgresParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let posts = tables.iter().find(|t| t.name == "posts").unwrap();
        assert_eq!(posts.columns.len(), 6);
    }

    #[test]
    fn parses_get_user_query() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "queries/users.sql")
            .unwrap();
        let get_user = queries.iter().find(|q| q.name == "GetUser").unwrap();
        assert_eq!(get_user.command, QueryCommand::One);
        assert_eq!(get_user.params.len(), 1);
        assert_eq!(get_user.params[0].name, "id");
        assert_eq!(get_user.returns.len(), 7); // SELECT * returns all columns
    }

    #[test]
    fn parses_list_users_partial_select() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "queries/users.sql")
            .unwrap();
        let list_users = queries.iter().find(|q| q.name == "ListUsers").unwrap();
        assert_eq!(list_users.command, QueryCommand::Many);
        assert_eq!(list_users.returns.len(), 3); // SELECT id, name, email
    }

    #[test]
    fn parses_create_user_exec() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "queries/users.sql")
            .unwrap();
        let create_user = queries.iter().find(|q| q.name == "CreateUser").unwrap();
        assert_eq!(create_user.command, QueryCommand::Exec);
        assert_eq!(create_user.params.len(), 3);
        assert!(create_user.returns.is_empty());
    }

    #[test]
    fn parses_delete_user_execresult() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "queries/users.sql")
            .unwrap();
        let delete_user = queries.iter().find(|q| q.name == "DeleteUser").unwrap();
        assert_eq!(delete_user.command, QueryCommand::ExecResult);
    }

    #[test]
    fn parses_param_overrides() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "queries/users.sql")
            .unwrap();
        let date_range = queries
            .iter()
            .find(|q| q.name == "ListUsersByDateRange")
            .unwrap();
        assert_eq!(date_range.params[0].name, "start_date");
        assert_eq!(date_range.params[1].name, "end_date");
    }

    #[test]
    fn resolve_type_maps_common_types() {
        let enums = HashSet::new();

        let text = resolve_sql_type("TEXT", &enums);
        assert_eq!(text.category, SqlTypeCategory::String);

        let int = resolve_sql_type("INTEGER", &enums);
        assert_eq!(int.category, SqlTypeCategory::Number);

        let bool_t = resolve_sql_type("BOOLEAN", &enums);
        assert_eq!(bool_t.category, SqlTypeCategory::Boolean);

        let ts = resolve_sql_type("TIMESTAMP", &enums);
        assert_eq!(ts.category, SqlTypeCategory::Date);

        let json = resolve_sql_type("JSONB", &enums);
        assert_eq!(json.category, SqlTypeCategory::Json);

        let uuid = resolve_sql_type("UUID", &enums);
        assert_eq!(uuid.category, SqlTypeCategory::Uuid);

        let bytea = resolve_sql_type("BYTEA", &enums);
        assert_eq!(bytea.category, SqlTypeCategory::Binary);
    }

    #[test]
    fn resolve_type_array() {
        let enums = HashSet::new();
        let arr = resolve_sql_type("TEXT[]", &enums);
        assert_eq!(arr.category, SqlTypeCategory::String);
        assert!(arr.element_type.is_some());
        assert_eq!(arr.element_type.unwrap().category, SqlTypeCategory::String);
    }

    #[test]
    fn resolve_type_enum() {
        let mut enums = HashSet::new();
        enums.insert("user_status".to_string());
        let t = resolve_sql_type("user_status", &enums);
        assert_eq!(t.category, SqlTypeCategory::Enum);
        assert_eq!(t.enum_name, Some("user_status".to_string()));
    }

    #[test]
    fn infer_insert_params() {
        let sql = "INSERT INTO users (name, email, bio) VALUES ($1, $2, $3)";
        let cols = infer_param_columns(sql);
        assert_eq!(cols.get(&1).map(|c| c.column.as_str()), Some("name"));
        assert_eq!(cols.get(&2).map(|c| c.column.as_str()), Some("email"));
        assert_eq!(cols.get(&3).map(|c| c.column.as_str()), Some("bio"));
    }

    #[test]
    fn infer_where_params() {
        let sql = "SELECT * FROM users WHERE id = $1";
        let cols = infer_param_columns(sql);
        assert_eq!(cols.get(&1).map(|c| c.column.as_str()), Some("id"));
    }

    #[test]
    fn split_query_blocks_basic() {
        let blocks = split_query_blocks(
            "-- name: GetUser :one\nSELECT * FROM users WHERE id = $1;\n\n-- name: ListUsers :many\nSELECT id, name FROM users;",
        );
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].name, "GetUser");
        assert_eq!(blocks[1].name, "ListUsers");
    }

    #[test]
    fn resolve_parser_postgres() {
        let parser = crate::parser::resolve_parser("postgres");
        assert!(parser.is_ok());
    }

    #[test]
    fn resolve_parser_mysql() {
        let parser = crate::parser::resolve_parser("mysql");
        assert!(parser.is_ok());
    }

    #[test]
    fn resolve_parser_sqlite() {
        let parser = crate::parser::resolve_parser("sqlite");
        assert!(parser.is_ok());
    }

    #[test]
    fn resolve_parser_unknown() {
        let parser = crate::parser::resolve_parser("oracle");
        assert!(parser.is_err());
    }

    // ── INNER JOIN path tests ────────────────────────────────────────────────

    fn join_schema() -> &'static str {
        r#"
        CREATE TABLE users (
          id INTEGER PRIMARY KEY,
          name TEXT NOT NULL,
          org_id INTEGER NOT NULL
        );
        CREATE TABLE orgs (
          id INTEGER PRIMARY KEY,
          slug TEXT NOT NULL
        );
        "#
    }

    #[test]
    fn inner_join_resolves_qualified_columns() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = "-- name: GetUserWithOrg :one\nSELECT users.name, orgs.slug FROM users INNER JOIN orgs ON users.org_id = orgs.id WHERE users.id = $1;";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        assert_eq!(queries.len(), 1);
        let q = &queries[0];
        assert_eq!(q.returns.len(), 2);
        assert_eq!(q.returns[0].name, "name");
        assert_eq!(q.returns[0].source_table.as_deref(), Some("users"));
        assert_eq!(q.returns[1].name, "slug");
        assert_eq!(q.returns[1].source_table.as_deref(), Some("orgs"));
    }

    #[test]
    fn inner_join_accepts_aliases_and_as() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = "-- name: Listing :many\nSELECT u.id AS user_id, o.slug AS org_slug FROM users u INNER JOIN orgs o ON u.org_id = o.id;";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.returns[0].name, "id");
        assert_eq!(q.returns[0].alias.as_deref(), Some("user_id"));
        assert_eq!(q.returns[0].source_table.as_deref(), Some("users"));
        assert_eq!(q.returns[1].alias.as_deref(), Some("org_slug"));
        assert_eq!(q.returns[1].source_table.as_deref(), Some("orgs"));
    }

    #[test]
    fn inner_join_rejects_select_star() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = "-- name: Everything :many\nSELECT * FROM users INNER JOIN orgs ON users.org_id = orgs.id;";
        let err = parser
            .parse_queries(sql, &tables, &enums, "q.sql")
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("SELECT * across multi-table JOINs")
        );
    }

    #[test]
    fn outer_joins_propagate_nullability() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();

        let left_sql = "-- name: WithLeft :many\nSELECT u.id AS user_id, o.slug FROM users u LEFT JOIN orgs o ON u.org_id = o.id;";
        let left_q = &parser
            .parse_queries(left_sql, &tables, &enums, "q.sql")
            .unwrap()[0];
        assert!(!left_q.returns[0].nullable);
        assert!(left_q.returns[1].nullable);

        let right_sql = "-- name: WithRight :many\nSELECT u.id AS user_id, o.slug FROM users u RIGHT OUTER JOIN orgs o ON u.org_id = o.id;";
        let right_q = &parser
            .parse_queries(right_sql, &tables, &enums, "q.sql")
            .unwrap()[0];
        assert!(right_q.returns[0].nullable);
        assert!(!right_q.returns[1].nullable);

        let full_sql = "-- name: WithFull :many\nSELECT u.id AS user_id, o.slug FROM users u FULL OUTER JOIN orgs o ON u.org_id = o.id;";
        let full_q = &parser
            .parse_queries(full_sql, &tables, &enums, "q.sql")
            .unwrap()[0];
        assert!(full_q.returns[0].nullable);
        assert!(full_q.returns[1].nullable);
    }

    #[test]
    fn single_table_qualified_selects_and_alias_resolve() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = "-- name: GetByAlias :one\nSELECT u.id, u.name AS display_name FROM users u WHERE u.id = $1;";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.returns.len(), 2);
        assert_eq!(q.returns[0].name, "id");
        assert_eq!(q.returns[0].source_table.as_deref(), Some("users"));
        assert!(!q.returns[0].nullable);
        assert_eq!(q.returns[1].name, "name");
        assert_eq!(q.returns[1].alias.as_deref(), Some("display_name"));
        assert_eq!(q.params.len(), 1);
        assert_eq!(q.params[0].name, "id");
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::Number);

        let bad_sql = "-- name: BadQual :one\nSELECT wrong.id FROM users u WHERE u.id = $1;";
        let err = parser
            .parse_queries(bad_sql, &tables, &enums, "q.sql")
            .unwrap_err();
        assert!(err.to_string().contains("unknown table qualifier `wrong`"));
    }

    #[test]
    fn join_in_subquery_does_not_route_outer_to_multi_table() {
        // The outer FROM is single-table (`users`). The JOIN lives inside
        // a subquery. The outer query must use the single-table path — if
        // we routed to the multi-table resolver, the unqualified outer
        // `id` select would fail with "requires qualified columns".
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = "-- name: SubquerySafe :many\nSELECT id FROM users WHERE id IN (SELECT users.id FROM users INNER JOIN orgs ON users.org_id = orgs.id);";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        assert_eq!(queries[0].returns.len(), 1);
        assert_eq!(queries[0].returns[0].name, "id");
        assert_eq!(queries[0].returns[0].source_table, None);
    }

    #[test]
    fn parses_inline_enum_and_json_column_annotations() {
        let parser = PostgresParser::new();
        let schema = r#"
CREATE TABLE articles (
  id SERIAL PRIMARY KEY,
  -- @enum("draft", "published", "archived")
  status TEXT NOT NULL DEFAULT 'draft',
  -- @json({ theme: string, tags: string[], count: number? })
  metadata JSONB
);
"#;
        let (tables, _) = parser.parse_schema(schema).unwrap();
        assert_eq!(tables.len(), 1);
        let status = tables[0]
            .columns
            .iter()
            .find(|c| c.name == "status")
            .unwrap();
        assert_eq!(status.sql_type.category, SqlTypeCategory::Enum);
        assert_eq!(
            status.sql_type.enum_values,
            Some(vec![
                "draft".to_string(),
                "published".to_string(),
                "archived".to_string()
            ])
        );

        let metadata = tables[0]
            .columns
            .iter()
            .find(|c| c.name == "metadata")
            .unwrap();
        assert!(metadata.sql_type.json_shape.is_some());
    }

    #[test]
    fn parse_column_line_does_not_panic_on_short_unmatched_type() {
        let enums = HashSet::new();
        let parsed = parse_column_line("foo !", &enums).unwrap();
        assert_eq!(parsed.col.name, "foo");
        assert_eq!(parsed.col.sql_type.category, SqlTypeCategory::Unknown);
    }

    #[test]
    fn parses_smallserial_and_parameterized_array_types() {
        let parser = PostgresParser::new();
        let schema = r#"
CREATE TABLE metrics (
  id SMALLSERIAL PRIMARY KEY,
  codes VARCHAR(32)[] NOT NULL,
  labels CHARACTER VARYING(64)[],
  amount NUMERIC(10, 2) NOT NULL
);
"#;
        let (tables, _) = parser.parse_schema(schema).unwrap();
        let m = &tables[0];
        let id = m.columns.iter().find(|c| c.name == "id").unwrap();
        assert_eq!(id.sql_type.category, SqlTypeCategory::Number);
        assert!(id.has_default);
        assert!(!id.nullable);

        let codes = m.columns.iter().find(|c| c.name == "codes").unwrap();
        assert!(codes.sql_type.element_type.is_some());
        assert_eq!(codes.sql_type.category, SqlTypeCategory::String);
        assert!(!codes.nullable);

        let labels = m.columns.iter().find(|c| c.name == "labels").unwrap();
        assert!(labels.sql_type.element_type.is_some());
        assert!(labels.nullable);

        let amount = m.columns.iter().find(|c| c.name == "amount").unwrap();
        assert_eq!(amount.sql_type.category, SqlTypeCategory::Number);
        assert!(!amount.nullable);
    }

    #[test]
    fn ignores_dollar_placeholders_inside_string_literals() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = "-- name: FindPriced :many\nSELECT id, name FROM users WHERE bio != 'cost $100' AND name != 'O''Brien $2' AND id = $1;";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        assert_eq!(queries[0].params.len(), 1);
        assert_eq!(queries[0].params[0].index, 1);
        assert_eq!(queries[0].params[0].name, "id");
        assert_eq!(
            queries[0].params[0].sql_type.category,
            SqlTypeCategory::Number
        );
    }

    #[test]
    fn infers_insert_params_with_mixed_literals_and_functions() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = "-- name: CreateActiveUser :one\nINSERT INTO users (name, status, email, created_at) VALUES ($1, 'active', $2, NOW()) RETURNING id AS user_id, email;";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].name, "name");
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(q.params[1].name, "email");
        assert_eq!(q.params[1].sql_type.category, SqlTypeCategory::String);
        assert_eq!(q.returns.len(), 2);
        assert_eq!(q.returns[0].name, "id");
        assert_eq!(q.returns[0].alias.as_deref(), Some("user_id"));
        assert_eq!(q.returns[0].sql_type.category, SqlTypeCategory::Number);
        assert_eq!(q.returns[1].name, "email");
    }

    #[test]
    fn inner_join_resolves_qualified_where_param_type_from_joined_table() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = "-- name: FindByOrgSlug :many\nSELECT u.id AS user_id, o.slug FROM users u INNER JOIN orgs o ON u.org_id = o.id WHERE o.slug = $1;";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.params.len(), 1);
        assert_eq!(q.params[0].name, "slug");
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::String);
    }

    #[test]
    fn cte_infers_columns_joins_and_scoped_params() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = r#"
-- name: FindActiveMembers :many
WITH active_users AS (
  SELECT id, name, org_id FROM users WHERE name = $1
)
SELECT au.id AS user_id, au.name, o.slug
FROM active_users au
LEFT JOIN orgs o ON au.org_id = o.id
WHERE o.slug = $2;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.returns.len(), 3);
        assert_eq!(q.returns[0].name, "id");
        assert_eq!(q.returns[0].alias.as_deref(), Some("user_id"));
        assert!(!q.returns[0].nullable);
        assert_eq!(q.returns[2].name, "slug");
        assert!(q.returns[2].nullable);

        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].name, "name");
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(q.params[1].name, "slug");
        assert_eq!(q.params[1].sql_type.category, SqlTypeCategory::String);
    }

    #[test]
    fn cte_with_returning_and_explicit_columns() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = r#"
-- name: CreateAndFetch :one
WITH inserted (uid, uname) AS (
  INSERT INTO users (name, org_id) VALUES ($1, $2) RETURNING id, name
)
SELECT uid, uname FROM inserted;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].name, "name");
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(q.params[1].name, "org_id");
        assert_eq!(q.params[1].sql_type.category, SqlTypeCategory::Number);
        assert_eq!(q.returns.len(), 2);
        assert_eq!(q.returns[0].name, "uid");
        assert_eq!(q.returns[0].sql_type.category, SqlTypeCategory::Number);
        assert_eq!(q.returns[1].name, "uname");
        assert_eq!(q.returns[1].sql_type.category, SqlTypeCategory::String);
    }

    #[test]
    fn parses_complex_ddl_constraints_quoted_idents_and_defaults() {
        let parser = PostgresParser::new();
        let schema = r#"
CREATE TYPE public."order_state" AS ENUM ('pending', 'paid', 'void');

CREATE TABLE IF NOT EXISTS public."order_items" (
  "tenant_id" UUID NOT NULL DEFAULT gen_random_uuid(),
  "order_id" BIGINT GENERATED BY DEFAULT AS IDENTITY,
  "sku" TEXT NOT NULL UNIQUE CHECK (length(trim("sku")) > 0),
  "note" TEXT DEFAULT 'a, b (NOT NULL)' CHECK ("note" IS NOT NULL OR "sku" <> ''),
  "state" "order_state" NOT NULL DEFAULT 'pending',
  "created_at" TIMESTAMP(6) WITH TIME ZONE NOT NULL DEFAULT (NOW() AT TIME ZONE 'UTC'),
  "meta" JSONB DEFAULT '{}'::jsonb,
  CONSTRAINT "pk_order_items" PRIMARY KEY ("tenant_id", "order_id"),
  CONSTRAINT "uq_tenant_sku" UNIQUE ("tenant_id", "sku"),
  CONSTRAINT "chk_state" CHECK ("state" <> 'void' OR "note" IS NOT NULL)
);
"#;
        let (tables, enums) = parser.parse_schema(schema).unwrap();
        assert_eq!(enums.len(), 1);
        assert_eq!(enums[0].name, "order_state");

        assert_eq!(tables.len(), 1);
        let t = &tables[0];
        assert_eq!(t.name, "order_items");
        assert_eq!(t.primary_key, vec!["tenant_id", "order_id"]);
        assert_eq!(
            t.unique_constraints,
            vec![
                vec!["sku".to_string()],
                vec!["tenant_id".to_string(), "sku".to_string()],
            ]
        );
        assert_eq!(t.columns.len(), 7);

        let order_id = t.columns.iter().find(|c| c.name == "order_id").unwrap();
        assert!(!order_id.nullable); // composite PK makes it NOT NULL
        assert!(order_id.has_default); // GENERATED BY DEFAULT AS IDENTITY

        let note = t.columns.iter().find(|c| c.name == "note").unwrap();
        assert!(note.nullable); // CHECK (... IS NOT NULL) and DEFAULT '... NOT NULL ...' must not mark NOT NULL
        assert!(note.has_default);

        let state = t.columns.iter().find(|c| c.name == "state").unwrap();
        assert_eq!(state.sql_type.category, SqlTypeCategory::Enum);
        assert_eq!(state.sql_type.enum_name.as_deref(), Some("order_state"));

        let created = t.columns.iter().find(|c| c.name == "created_at").unwrap();
        assert_eq!(created.sql_type.category, SqlTypeCategory::Date);
        assert!(created.has_default);
        assert!(!created.nullable);
    }

    #[test]
    fn infers_aggregates_coalesce_cast_exists_and_case_when() {
        let parser = PostgresParser::new();
        let schema = r#"
CREATE TYPE plan_tier AS ENUM ('free', 'pro');
CREATE TABLE orgs (
  id SERIAL PRIMARY KEY,
  slug TEXT NOT NULL,
  tier plan_tier NOT NULL DEFAULT 'free'
);
CREATE TABLE invoices (
  id SERIAL PRIMARY KEY,
  org_id INTEGER NOT NULL,
  amount NUMERIC(10, 2) NOT NULL,
  note TEXT,
  issued_at TIMESTAMPTZ NOT NULL
);
"#;
        let (tables, enums) = parser.parse_schema(schema).unwrap();
        let sql = r#"
-- name: InvoiceStats :one
SELECT
  COUNT(*) AS total_count,
  SUM(amount) AS raw_sum,
  COALESCE(SUM(amount), 0) AS safe_sum,
  AVG(amount) AS avg_amount,
  MIN(issued_at) AS first_issued,
  MAX(amount::double precision) AS max_amount,
  COALESCE(MAX(note), 'none') AS last_note,
  CAST(COUNT(*) AS INTEGER) AS count_i32,
  CASE WHEN COUNT(*) > 0 THEN 'active' ELSE 'empty' END AS state_label,
  CASE WHEN COUNT(*) > 0 THEN MAX(note) END AS optional_note
FROM invoices
WHERE org_id = $1;

-- name: HasOrgInvoices :one
SELECT EXISTS (SELECT 1 FROM invoices WHERE org_id = $1) AS has_invoices;

-- name: OrgInvoiceSummary :many
SELECT
  o.id,
  COALESCE(o.slug, 'unknown') AS org_slug,
  COUNT(i.id) AS invoice_count,
  COALESCE(SUM(i.amount), 0) AS total_billed,
  CAST(o.tier AS TEXT) AS tier_text
FROM orgs o
LEFT JOIN invoices i ON i.org_id = o.id
GROUP BY o.id, o.slug, o.tier;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        assert_eq!(queries.len(), 3);

        let stats = &queries[0];
        assert_eq!(stats.returns.len(), 10);
        assert_eq!(stats.returns[0].alias.as_deref(), Some("total_count"));
        assert_eq!(stats.returns[0].sql_type.normalized, "bigint");
        assert!(!stats.returns[0].nullable);

        assert_eq!(stats.returns[1].alias.as_deref(), Some("raw_sum"));
        assert_eq!(stats.returns[1].sql_type.normalized, "numeric");
        assert!(stats.returns[1].nullable);

        assert_eq!(stats.returns[2].alias.as_deref(), Some("safe_sum"));
        assert_eq!(stats.returns[2].sql_type.category, SqlTypeCategory::Number);
        assert!(!stats.returns[2].nullable);

        assert_eq!(stats.returns[3].alias.as_deref(), Some("avg_amount"));
        assert_eq!(stats.returns[3].sql_type.normalized, "double precision");
        assert!(stats.returns[3].nullable);

        assert_eq!(stats.returns[4].alias.as_deref(), Some("first_issued"));
        assert_eq!(stats.returns[4].sql_type.category, SqlTypeCategory::Date);
        assert!(stats.returns[4].nullable);

        assert_eq!(stats.returns[5].alias.as_deref(), Some("max_amount"));
        assert_eq!(stats.returns[5].sql_type.normalized, "double precision");
        assert!(stats.returns[5].nullable);

        assert_eq!(stats.returns[6].alias.as_deref(), Some("last_note"));
        assert_eq!(stats.returns[6].sql_type.category, SqlTypeCategory::String);
        assert!(!stats.returns[6].nullable);

        assert_eq!(stats.returns[7].alias.as_deref(), Some("count_i32"));
        assert_eq!(stats.returns[7].sql_type.normalized, "integer");
        assert!(!stats.returns[7].nullable);

        assert_eq!(stats.returns[8].alias.as_deref(), Some("state_label"));
        assert_eq!(stats.returns[8].sql_type.category, SqlTypeCategory::String);
        assert!(!stats.returns[8].nullable);

        assert_eq!(stats.returns[9].alias.as_deref(), Some("optional_note"));
        assert_eq!(stats.returns[9].sql_type.category, SqlTypeCategory::String);
        assert!(stats.returns[9].nullable);

        let exists_q = &queries[1];
        assert_eq!(exists_q.returns.len(), 1);
        assert_eq!(exists_q.returns[0].alias.as_deref(), Some("has_invoices"));
        assert_eq!(
            exists_q.returns[0].sql_type.category,
            SqlTypeCategory::Boolean
        );
        assert!(!exists_q.returns[0].nullable);
        assert_eq!(exists_q.params.len(), 1);
        assert_eq!(exists_q.params[0].name, "org_id");

        let summary = &queries[2];
        assert_eq!(summary.returns.len(), 5);
        assert!(!summary.returns[1].nullable);
        assert!(!summary.returns[2].nullable);
        assert!(!summary.returns[3].nullable);
        assert_eq!(
            summary.returns[4].sql_type.category,
            SqlTypeCategory::String
        );
        assert!(!summary.returns[4].nullable);
    }

    #[test]
    fn infers_compound_union_intersect_except_and_branch_params() {
        let parser = PostgresParser::new();
        let schema = r#"
CREATE TABLE users (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  bio TEXT
);
CREATE TABLE orgs (
  id BIGINT PRIMARY KEY,
  slug TEXT NOT NULL,
  description TEXT
);
"#;
        let (tables, enums) = parser.parse_schema(schema).unwrap();
        let sql = r#"
-- name: SearchDirectory :many
SELECT id, name AS label, bio AS summary FROM users WHERE name = $1
UNION ALL
SELECT id, slug, description FROM orgs WHERE slug = $2
ORDER BY id;

-- name: CommonIds :many
SELECT id FROM users WHERE id > $1
INTERSECT
SELECT id FROM orgs WHERE id < $2;

-- name: UsersWithoutOrgSlug :many
SELECT name FROM users
EXCEPT
SELECT slug FROM orgs;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        assert_eq!(queries.len(), 3);

        let search = &queries[0];
        assert_eq!(search.returns.len(), 3);
        assert_eq!(search.returns[0].name, "id");
        assert_eq!(search.returns[0].sql_type.normalized, "bigint");
        assert!(!search.returns[0].nullable);
        assert_eq!(search.returns[1].alias.as_deref(), Some("label"));
        assert!(!search.returns[1].nullable);
        assert_eq!(search.returns[2].alias.as_deref(), Some("summary"));
        assert!(search.returns[2].nullable);
        assert_eq!(search.params.len(), 2);
        assert_eq!(search.params[0].name, "name");
        assert_eq!(search.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(search.params[1].name, "slug");
        assert_eq!(search.params[1].sql_type.category, SqlTypeCategory::String);

        let common = &queries[1];
        assert_eq!(common.returns.len(), 1);
        assert_eq!(common.returns[0].sql_type.normalized, "bigint");
        assert!(!common.returns[0].nullable);

        let diff = &queries[2];
        assert_eq!(diff.returns.len(), 1);
        assert_eq!(diff.returns[0].name, "name");
        assert!(!diff.returns[0].nullable);
    }

    #[test]
    fn reports_structured_query_diagnostics_for_tables_columns_joins_and_params() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();

        let bad_table = "-- name: MissingTable :many\nSELECT id FROM ghost_table;";
        let err = parser
            .parse_queries(bad_table, &tables, &enums, "q.sql")
            .unwrap_err()
            .to_string();
        assert!(err.contains("[unresolved_table]"), "{err}");
        assert!(err.contains("ghost_table"), "{err}");

        let bad_col = "-- name: MissingCol :many\nSELECT id, bogus FROM users;";
        let err = parser
            .parse_queries(bad_col, &tables, &enums, "q.sql")
            .unwrap_err()
            .to_string();
        assert!(err.contains("[unknown_column]"), "{err}");
        assert!(err.contains("bogus"), "{err}");

        let ambig_join = "-- name: AmbigJoin :many\nSELECT id, o.slug FROM users u INNER JOIN orgs o ON u.org_id = o.id;";
        let err = parser
            .parse_queries(ambig_join, &tables, &enums, "q.sql")
            .unwrap_err()
            .to_string();
        assert!(err.contains("[ambiguous_column]"), "{err}");
        assert!(err.contains("`id`"), "{err}");

        let param_gap = "-- name: ParamGap :one\nSELECT id FROM users WHERE id = $1 AND name = $3;";
        let err = parser
            .parse_queries(param_gap, &tables, &enums, "q.sql")
            .unwrap_err()
            .to_string();
        assert!(err.contains("[parameter_gap]"), "{err}");
        assert!(err.contains("missing $2"), "{err}");
    }

    #[test]
    fn infers_window_functions_and_scalar_subqueries() {
        let parser = PostgresParser::new();
        let schema = r#"
CREATE TABLE orgs (
  id SERIAL PRIMARY KEY,
  slug TEXT NOT NULL
);

CREATE TABLE events (
  id BIGSERIAL PRIMARY KEY,
  org_id INTEGER NOT NULL,
  amount NUMERIC(10, 2) NOT NULL,
  note TEXT,
  published BOOLEAN NOT NULL DEFAULT true,
  created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
"#;
        let (tables, enums) = parser.parse_schema(schema).unwrap();
        let queries_sql = r#"
-- name: OrgEventLeaderboard :many
SELECT
  e.id,
  ROW_NUMBER() OVER (PARTITION BY e.org_id ORDER BY e.created_at DESC) AS row_num,
  RANK() OVER (PARTITION BY e.org_id ORDER BY e.amount DESC) AS amount_rank,
  DENSE_RANK() OVER (ORDER BY e.amount DESC) AS dense_amount_rank,
  LAG(e.amount) OVER (PARTITION BY e.org_id ORDER BY e.created_at) AS prev_amount,
  LEAD(e.amount, 1, 0) OVER (PARTITION BY e.org_id ORDER BY e.created_at) AS next_amount,
  FIRST_VALUE(e.created_at) OVER (PARTITION BY e.org_id ORDER BY e.created_at) AS first_at,
  LAST_VALUE(e.note) OVER (PARTITION BY e.org_id ORDER BY e.created_at) AS last_note,
  (SELECT o.slug FROM orgs o WHERE o.id = e.org_id LIMIT 1) AS org_slug,
  (SELECT COUNT(*) FROM events e2 WHERE e2.org_id = e.org_id AND e2.published = $1) AS published_count
FROM events e
WHERE e.org_id = $2;
"#;
        let queries = parser
            .parse_queries(queries_sql, &tables, &enums, "queries/events.sql")
            .unwrap();
        let q = &queries[0];
        assert_eq!(q.returns.len(), 10);

        assert_eq!(q.returns[1].alias.as_deref(), Some("row_num"));
        assert_eq!(q.returns[1].sql_type.normalized, "bigint");
        assert!(!q.returns[1].nullable);

        assert_eq!(q.returns[2].alias.as_deref(), Some("amount_rank"));
        assert_eq!(q.returns[2].sql_type.normalized, "bigint");
        assert!(!q.returns[2].nullable);

        assert_eq!(q.returns[3].alias.as_deref(), Some("dense_amount_rank"));
        assert_eq!(q.returns[3].sql_type.normalized, "bigint");
        assert!(!q.returns[3].nullable);

        assert_eq!(q.returns[4].alias.as_deref(), Some("prev_amount"));
        assert_eq!(q.returns[4].sql_type.category, SqlTypeCategory::Number);
        assert!(q.returns[4].nullable);

        assert_eq!(q.returns[5].alias.as_deref(), Some("next_amount"));
        assert_eq!(q.returns[5].sql_type.category, SqlTypeCategory::Number);
        assert!(!q.returns[5].nullable);

        assert_eq!(q.returns[6].alias.as_deref(), Some("first_at"));
        assert_eq!(q.returns[6].sql_type.category, SqlTypeCategory::Date);
        assert!(!q.returns[6].nullable);

        assert_eq!(q.returns[7].alias.as_deref(), Some("last_note"));
        assert_eq!(q.returns[7].sql_type.category, SqlTypeCategory::String);
        assert!(q.returns[7].nullable);

        assert_eq!(q.returns[8].alias.as_deref(), Some("org_slug"));
        assert_eq!(q.returns[8].sql_type.category, SqlTypeCategory::String);
        assert!(q.returns[8].nullable);

        assert_eq!(q.returns[9].alias.as_deref(), Some("published_count"));
        assert_eq!(q.returns[9].sql_type.normalized, "bigint");
        assert!(!q.returns[9].nullable);

        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].name, "published");
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::Boolean);
        assert_eq!(q.params[1].name, "org_id");
        assert_eq!(q.params[1].sql_type.category, SqlTypeCategory::Number);
    }

    #[test]
    fn infers_pg_upsert_on_conflict_do_update_and_do_nothing_returning() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = r#"
-- name: UpsertUser :one
INSERT INTO users AS u (name, email, bio)
VALUES ($1, $2, $3)
ON CONFLICT (email)
DO UPDATE SET
  name = EXCLUDED.name,
  bio = COALESCE($4, u.bio)
WHERE u.status = $5
RETURNING u.id, u.email, COALESCE(u.bio, '') AS bio_text, (xmax = 0) AS inserted;

-- name: InsertUserIgnoreConflict :one
INSERT INTO users (name, email)
VALUES ($1, $2)
ON CONFLICT (email) DO NOTHING
RETURNING *;

-- name: UpsertUserByConstraint :exec
INSERT INTO users (name, email)
VALUES ($1, $2)
ON CONFLICT ON CONSTRAINT uq_users_email
DO UPDATE SET name = $3;
"#;
        let queries = parser
            .parse_queries(sql, &tables, &enums, "queries/users.sql")
            .unwrap();
        assert_eq!(queries.len(), 3);

        let upsert = &queries[0];
        assert_eq!(upsert.params.len(), 5);
        assert_eq!(upsert.params[0].name, "name");
        assert_eq!(upsert.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(upsert.params[1].name, "email");
        assert_eq!(upsert.params[2].name, "bio_1");
        assert_eq!(upsert.params[3].name, "bio_2");
        assert_eq!(upsert.params[3].sql_type.category, SqlTypeCategory::String);
        assert_eq!(upsert.params[4].name, "status");
        assert_eq!(upsert.params[4].sql_type.category, SqlTypeCategory::Enum);
        assert_eq!(upsert.returns.len(), 4);
        assert_eq!(upsert.returns[0].name, "id");
        assert_eq!(upsert.returns[0].sql_type.category, SqlTypeCategory::Number);
        assert_eq!(upsert.returns[1].name, "email");
        assert_eq!(upsert.returns[2].alias.as_deref(), Some("bio_text"));
        assert!(!upsert.returns[2].nullable);
        assert_eq!(upsert.returns[3].alias.as_deref(), Some("inserted"));
        assert_eq!(
            upsert.returns[3].sql_type.category,
            SqlTypeCategory::Boolean
        );
        assert!(!upsert.returns[3].nullable);

        let ignore = &queries[1];
        assert_eq!(ignore.params.len(), 2);
        assert_eq!(ignore.returns.len(), 7);

        let by_constraint = &queries[2];
        assert_eq!(by_constraint.params.len(), 3);
        assert_eq!(by_constraint.params[0].name, "name_1");
        assert_eq!(by_constraint.params[1].name, "email");
        assert_eq!(by_constraint.params[2].name, "name_2");
        assert_eq!(
            by_constraint.params[2].sql_type.category,
            SqlTypeCategory::String
        );
    }

    #[test]
    fn rejects_unknown_columns_in_upsert_conflict_and_set() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();

        let bad_conflict = "-- name: BadConflict :exec\nINSERT INTO users (name, email) VALUES ($1, $2) ON CONFLICT (no_such_col) DO NOTHING;";
        let err1 = parser
            .parse_queries(bad_conflict, &tables, &enums, "q.sql")
            .unwrap_err();
        assert!(err1.to_string().contains("no_such_col"));

        let bad_set = "-- name: BadSet :exec\nINSERT INTO users (name, email) VALUES ($1, $2) ON CONFLICT (email) DO UPDATE SET ghost_col = $3;";
        let err2 = parser
            .parse_queries(bad_set, &tables, &enums, "q.sql")
            .unwrap_err();
        assert!(err2.to_string().contains("ghost_col"));
    }

    #[test]
    fn infers_array_any_and_sqlc_slice_parameters() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = r#"
-- name: FindUsersByIdsAndTag :many
SELECT id, name FROM users
WHERE id = ANY($1) AND email != ALL($2::text[]) AND $3 = ANY(tags);

-- name: FindUsersBySlice :many
SELECT id, name FROM users
WHERE id IN (sqlc.slice('user_ids')) AND status = $1;
"#;
        let queries = parser
            .parse_queries(sql, &tables, &enums, "queries/users.sql")
            .unwrap();
        assert_eq!(queries.len(), 2);

        let any_q = &queries[0];
        assert_eq!(any_q.params.len(), 3);
        assert_eq!(any_q.params[0].name, "id");
        assert!(!any_q.params[0].is_slice);
        assert!(any_q.params[0].sql_type.element_type.is_some());
        assert_eq!(
            any_q.params[0]
                .sql_type
                .element_type
                .as_ref()
                .unwrap()
                .category,
            SqlTypeCategory::Number
        );
        assert_eq!(any_q.params[1].name, "email");
        assert!(any_q.params[1].sql_type.element_type.is_some());
        assert_eq!(
            any_q.params[1]
                .sql_type
                .element_type
                .as_ref()
                .unwrap()
                .category,
            SqlTypeCategory::String
        );
        assert_eq!(any_q.params[2].name, "tags");
        assert!(any_q.params[2].sql_type.element_type.is_none());
        assert_eq!(any_q.params[2].sql_type.category, SqlTypeCategory::String);

        let slice_q = &queries[1];
        assert_eq!(slice_q.params.len(), 2);
        assert_eq!(slice_q.params[0].name, "status");
        assert!(!slice_q.params[0].is_slice);
        assert_eq!(slice_q.params[1].name, "user_ids");
        assert!(slice_q.params[1].is_slice);
        assert!(slice_q.params[1].sql_type.element_type.is_some());
        assert_eq!(
            slice_q.params[1]
                .sql_type
                .element_type
                .as_ref()
                .unwrap()
                .category,
            SqlTypeCategory::Number
        );
    }

    #[test]
    fn resolves_named_params_arg_narg_and_at_in_postgres() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = r#"
-- name: SearchUsers :many
SELECT id, name, email FROM users
WHERE (sqlc.narg('email_filter') IS NULL OR email = sqlc.narg('email_filter'))
  AND status = @status
  AND bio = sqlc.arg('required_bio')
LIMIT sqlc.arg('page_limit') OFFSET @page_offset;

-- name: PatchUser :one
UPDATE users
SET name = COALESCE(sqlc.narg('name'), name),
    bio = COALESCE(sqlc.narg('bio'), bio)
WHERE id = @user_id
RETURNING id, name, bio;
"#;
        let queries = parser
            .parse_queries(sql, &tables, &enums, "queries/users.sql")
            .unwrap();
        assert_eq!(queries.len(), 2);

        let search = &queries[0];
        assert_eq!(
            search.sql,
            "SELECT id, name, email FROM users WHERE ($1 IS NULL OR email = $1) AND status = $2 AND bio = $3 LIMIT $4 OFFSET $5"
        );
        assert_eq!(search.params.len(), 5);
        assert_eq!(search.params[0].name, "email_filter");
        assert!(search.params[0].nullable);
        assert_eq!(search.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(search.params[1].name, "status");
        assert!(!search.params[1].nullable);
        assert_eq!(search.params[1].sql_type.category, SqlTypeCategory::Enum);
        assert_eq!(search.params[2].name, "required_bio");
        assert!(!search.params[2].nullable);
        assert_eq!(search.params[2].sql_type.category, SqlTypeCategory::String);
        assert_eq!(search.params[3].name, "page_limit");
        assert!(!search.params[3].nullable);
        assert_eq!(search.params[3].sql_type.category, SqlTypeCategory::Number);
        assert_eq!(search.params[4].name, "page_offset");
        assert!(!search.params[4].nullable);
        assert_eq!(search.params[4].sql_type.category, SqlTypeCategory::Number);

        let patch = &queries[1];
        assert_eq!(
            patch.sql,
            "UPDATE users SET name = COALESCE($1, name), bio = COALESCE($2, bio) WHERE id = $3 RETURNING id, name, bio"
        );
        assert_eq!(patch.params.len(), 3);
        assert_eq!(patch.params[0].name, "name");
        assert!(patch.params[0].nullable);
        assert_eq!(patch.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(patch.params[1].name, "bio");
        assert!(patch.params[1].nullable);
        assert_eq!(patch.params[1].sql_type.category, SqlTypeCategory::String);
        assert_eq!(patch.params[2].name, "user_id");
        assert!(!patch.params[2].nullable);
        assert_eq!(patch.params[2].sql_type.category, SqlTypeCategory::Number);
    }
}
