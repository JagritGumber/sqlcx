// Normalize placeholders to the `?` positional form used by mysql2 and
// better-sqlite3. Accepts Postgres-style `$N` (emitted by the PG parser)
// and native `?` (emitted by the MySQL and SQLite parsers). Returns the
// rewritten SQL and the parameter indices in SQL occurrence order — the
// shared query-function skeleton uses those indices to build the typed
// values array.

use crate::generator::placeholders::{PositionalPlaceholderStyle, rewrite_positional_placeholders};

pub fn rewrite_to_qmark(sql: &str) -> (String, Vec<u32>) {
    rewrite_positional_placeholders(sql, PositionalPlaceholderStyle::QuestionMark)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dollar_n_rewrite_preserves_occurrence_indices() {
        let (sql, idx) = rewrite_to_qmark("WHERE a = $2 AND b = $1");
        assert_eq!(sql, "WHERE a = ? AND b = ?");
        assert_eq!(idx, vec![2, 1]);
    }

    #[test]
    fn reused_dollar_n_tracks_each_occurrence() {
        let (sql, idx) = rewrite_to_qmark("WHERE a = $1 OR b = $1");
        assert_eq!(sql, "WHERE a = ? OR b = ?");
        assert_eq!(idx, vec![1, 1]);
    }

    #[test]
    fn native_qmark_input_tracks_1_based_occurrence() {
        let (sql, idx) = rewrite_to_qmark("WHERE a = ? AND b = ?");
        assert_eq!(sql, "WHERE a = ? AND b = ?");
        assert_eq!(idx, vec![1, 2]);
    }

    #[test]
    fn preserves_placeholders_inside_string_literals() {
        let (sql, idx) =
            rewrite_to_qmark("WHERE note = 'cost $1?' AND name = 'O''Brien $2' AND id = $1");
        assert_eq!(
            sql,
            "WHERE note = 'cost $1?' AND name = 'O''Brien $2' AND id = ?"
        );
        assert_eq!(idx, vec![1]);
    }
}
