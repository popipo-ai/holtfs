//! Basename glob translation for dialect-specific SQL predicates.
//!
//! Both helpers preserve the same agent-facing `-name` glob surface (`*` / `?`).
//! PostgreSQL uses `LIKE … ESCAPE`; SQLite uses `GLOB` and must neutralize `[`.

/// Translate a basename glob into a PostgreSQL `LIKE` pattern with `\` escapes.
pub(crate) fn glob_to_like(glob: &str) -> String {
    let mut out = String::with_capacity(glob.len().saturating_mul(2));
    for c in glob.chars() {
        match c {
            '*' => out.push('%'),
            '?' => out.push('_'),
            '%' | '_' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// Translate a basename glob into a SQLite `GLOB` pattern.
///
/// Escapes `[` so character-class syntax cannot widen the match unexpectedly.
pub(crate) fn glob_to_sqlite_glob(glob: &str) -> String {
    let mut out = String::with_capacity(glob.len().saturating_mul(2));
    for c in glob.chars() {
        match c {
            '[' => out.push_str("[[]"),
            _ => out.push(c),
        }
    }
    out
}
