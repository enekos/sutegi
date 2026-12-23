//! Run SQL from inside a SQL function, through PostgreSQL's SPI.
//!
//! Queries are always parameterized (`$1`, `$2`, … bound from typed Rust
//! values) and run read-only when the calling function is `IMMUTABLE` or
//! `STABLE`. Results come back as text, copied into Rust: parse what you need.
//!
//! ```ignore
//! let rows = spi::query("SELECT id, name FROM items WHERE price > $1", &[&10i32])?;
//! for row in rows.iter() {
//!     let id: i64 = row.get(0).unwrap_or("0").parse()?;
//! }
//! ```
//!
//! A failed query returns an [`Error`](crate::Error) that
//! [`is_postgres_error`](crate::Error::is_postgres_error): propagate it.

use crate::SqlState;
use crate::error::{Error, Result};
use crate::ffi::with_current;
use crate::value::ToSql;

/// Rows returned by [`query`], every value in its text form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rows {
    columns: Vec<String>,
    cells: Vec<Option<String>>,
    nrows: usize,
    processed: u64,
}

impl Rows {
    #[must_use]
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.nrows
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Rows the statement processed (inserted/updated/deleted/returned).
    #[must_use]
    pub fn processed(&self) -> u64 {
        self.processed
    }

    #[must_use]
    pub fn get(&self, row: usize) -> Option<Row<'_>> {
        if row >= self.nrows {
            return None;
        }
        let n = self.columns.len();
        let start = row.checked_mul(n)?;
        let cells = self.cells.get(start..start.checked_add(n)?)?;
        Some(Row {
            columns: &self.columns,
            cells,
        })
    }

    #[must_use]
    pub fn first(&self) -> Option<Row<'_>> {
        self.get(0)
    }

    pub fn iter(&self) -> impl Iterator<Item = Row<'_>> {
        (0..self.len()).filter_map(|i| self.get(i))
    }
}

/// One row of [`Rows`].
#[derive(Debug, Clone, Copy)]
pub struct Row<'r> {
    columns: &'r [String],
    cells: &'r [Option<String>],
}

impl<'r> Row<'r> {
    /// Column `index`'s text, or `None` for `NULL` or a missing column.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&'r str> {
        self.cells.get(index)?.as_deref()
    }

    /// The column named `name`'s text, or `None` for `NULL` or no such column.
    #[must_use]
    pub fn get_by_name(&self, name: &str) -> Option<&'r str> {
        let i = self.columns.iter().position(|c| c == name)?;
        self.get(i)
    }
}

fn exec(sql: &str, params: &[&dyn ToSql], limit: i64, keep: u64) -> Result<Rows> {
    let raw: Vec<_> = params.iter().map(|p| p.to_raw()).collect();
    let res = with_current(|call| call.spi_exec(sql, &raw, limit, keep))?;
    Ok(Rows {
        columns: res.columns,
        cells: res.cells,
        nrows: res.nrows,
        processed: res.processed,
    })
}

/// Runs `sql` with `params` bound to `$1…` and returns every row.
///
/// # Errors
///
/// The query's error (a PostgreSQL error — propagate it), or outside a SQL
/// function call.
pub fn query(sql: &str, params: &[&dyn ToSql]) -> Result<Rows> {
    exec(sql, params, 0, u64::MAX)
}

/// Like [`query`], but stops executing after `limit` rows, like a `LIMIT`
/// clause. That includes a data-modifying statement with `RETURNING`:
/// `INSERT … SELECT … RETURNING` writes at most `limit` rows. Use [`query`]
/// or [`execute`] for those.
///
/// # Errors
///
/// As [`query`]; `invalid_parameter_value` when `limit` is 0.
pub fn query_limit(sql: &str, params: &[&dyn ToSql], limit: u32) -> Result<Rows> {
    if limit == 0 {
        return Err(Error::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "query_limit needs a limit of at least 1",
        ));
    }
    exec(sql, params, i64::from(limit), u64::MAX)
}

/// Runs a statement and returns how many rows it processed. Rows it returns
/// are not copied into Rust.
///
/// # Errors
///
/// As [`query`].
pub fn execute(sql: &str, params: &[&dyn ToSql]) -> Result<u64> {
    exec(sql, params, 0, 0).map(|r| r.processed)
}

/// Runs `sql` and returns the first column of the first row, `None` when
/// there is no row or the value is `NULL`. The statement runs to completion
/// (an `INSERT … RETURNING` writes every row), and the rows past the first
/// are discarded.
///
/// # Errors
///
/// As [`query`].
pub fn query_scalar(sql: &str, params: &[&dyn ToSql]) -> Result<Option<String>> {
    let rows = exec(sql, params, 0, 1)?;
    Ok(rows.first().and_then(|r| r.get(0)).map(str::to_owned))
}

impl From<Rows> for Vec<Vec<Option<String>>> {
    fn from(rows: Rows) -> Self {
        let mut cells = rows.cells.into_iter();
        (0..rows.nrows)
            .map(|_| cells.by_ref().take(rows.columns.len()).collect())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeCall, Outcome, Val};
    use crate::value::IntoReturn;

    #[test]
    fn query_binds_params_and_copies_rows() {
        let fake = FakeCall::new(vec![]).with_spi(
            vec!["id", "name"],
            vec![vec![Some("1"), Some("a")], vec![Some("2"), None]],
        );
        let out = fake.invoke("q", 0, |call| {
            let rows = query("select id, name from t where x > $1", &[&5i32, &"y"])?;
            assert_eq!(rows.len(), 2);
            assert_eq!(rows.columns(), ["id", "name"]);
            assert_eq!(rows.get(1).and_then(|r| r.get_by_name("name")), None);
            assert_eq!(rows.first().and_then(|r| r.get(1)), Some("a"));
            assert_eq!(rows.get(2).map(|r| r.get(0)), None);
            let total: i64 = rows
                .iter()
                .filter_map(|r| r.get(0)?.parse::<i64>().ok())
                .sum();
            assert_eq!(
                Vec::<Vec<Option<String>>>::from(rows),
                [
                    vec![Some("1".into()), Some("a".into())],
                    vec![Some("2".into()), None]
                ]
            );
            total.into_return(call)
        });
        assert_eq!(out, Outcome::Value(Val::Int(3)));
    }

    #[test]
    fn zero_column_rows_keep_their_cardinality() {
        for n in [0, 3] {
            let out = FakeCall::new(vec![])
                .with_spi(vec![], vec![vec![]; n])
                .invoke("q", 0, |call| {
                    let rows = query("SELECT FROM generate_series(1, $1)", &[&i32::try_from(n)?])?;
                    assert_eq!(rows.len(), n);
                    assert_eq!(rows.is_empty(), n == 0);
                    assert_eq!(rows.first().is_some(), n > 0);
                    assert!(rows.get(n).is_none());
                    assert!(rows.get(usize::MAX).is_none());
                    assert_eq!(rows.iter().count(), n);
                    let owned: Vec<Vec<Option<String>>> = rows.into();
                    assert_eq!(owned, vec![Vec::<Option<String>>::new(); n]);
                    ().into_return(call)
                });
            assert_eq!(out, Outcome::Value(Val::Null));
        }
    }

    #[test]
    fn every_result_is_freed_after_copying() {
        let before = crate::fake::spi_freed();
        let out = FakeCall::new(vec![])
            .with_spi(vec!["n"], vec![vec![Some("7")]])
            .invoke("q", 0, |call| {
                for _ in 0..3 {
                    query("select 7", &[])?;
                }
                query_scalar("select 7", &[])?.into_return(call)
            });
        assert_eq!(out, Outcome::Value(Val::Text("7".into())));
        assert_eq!(crate::fake::spi_freed() - before, 4);
    }

    #[test]
    fn only_the_rows_needed_are_copied() {
        let out = FakeCall::new(vec![])
            .with_spi(vec!["n"], vec![vec![Some("7")]; 5])
            .invoke("q", 0, |call| {
                assert_eq!(query("select n", &[])?.len(), 5);
                assert_eq!(crate::fake::spi_copied(), 5);
                assert_eq!(execute("select n", &[])?, 5);
                assert_eq!(crate::fake::spi_copied(), 0);
                assert_eq!(query_scalar("select n", &[])?.as_deref(), Some("7"));
                assert_eq!(crate::fake::spi_copied(), 1);
                ().into_return(call)
            });
        assert_eq!(out, Outcome::Value(Val::Null));
    }

    #[test]
    fn query_limit_rejects_zero() {
        let out = FakeCall::new(vec![]).invoke("q", 0, |call| {
            query_limit("select 1", &[], 0)?;
            ().into_return(call)
        });
        assert!(matches!(out, Outcome::Error(s, _) if s == "22023"));
    }

    #[test]
    fn a_failed_query_poisons_the_call() {
        let out = FakeCall::new(vec![])
            .with_spi_error()
            .invoke("q", 0, |call| {
                let err = execute("select boom", &[]).unwrap_err();
                assert!(err.is_postgres_error());
                // Swallowing the error doesn't help: the parked error still wins.
                ().into_return(call)
            });
        assert_eq!(out, Outcome::Pending);
    }
}
