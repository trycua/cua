// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Merging single rows into a browser's own SQLite store, and taking exactly
//! those out again.
//!
//! A row an import writes may be one the user has already: the same cookie, or
//! the same saved login. It is updated in place, and what it held before goes
//! into the ledger with it, so a wipe puts it back. A row is told apart by
//! every column of the store's own unique index, not only by the ones all
//! versions have: a partitioned cookie, or a login of another form, is another
//! row, and stays out of it.

use std::collections::HashSet;
use std::fmt;

use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, OptionalExtension, Statement};
use serde::{Deserialize, Serialize};

/// One value of a row. `Debug` never prints content: it is somebody's session.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cell {
    /// NULL.
    Null,
    /// An integer.
    Integer(i64),
    /// A real number, as its bits.
    Real(u64),
    /// Text.
    Text(String),
    /// Bytes, hex.
    Blob(String),
}

impl fmt::Debug for Cell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl From<ValueRef<'_>> for Cell {
    fn from(value: ValueRef<'_>) -> Self {
        match value {
            ValueRef::Null => Self::Null,
            ValueRef::Integer(n) => Self::Integer(n),
            ValueRef::Real(n) => Self::Real(n.to_bits()),
            ValueRef::Text(text) => match std::str::from_utf8(text) {
                Ok(text) => Self::Text(text.to_owned()),
                Err(_) => Self::Blob(hex::encode(text)),
            },
            ValueRef::Blob(bytes) => Self::Blob(hex::encode(bytes)),
        }
    }
}

impl From<&Cell> for Value {
    fn from(cell: &Cell) -> Self {
        match cell {
            Cell::Null => Self::Null,
            Cell::Integer(n) => Self::Integer(*n),
            Cell::Real(bits) => Self::Real(f64::from_bits(*bits)),
            Cell::Text(text) => Self::Text(text.clone()),
            Cell::Blob(hex) => Self::Blob(hex::decode(hex).unwrap_or_default()),
        }
    }
}

/// Column names with their values.
pub type Cells = Vec<(String, Cell)>;

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The columns of `table`, and whether each is part of its primary key.
fn columns(conn: &Connection, table: &str) -> rusqlite::Result<Vec<(String, bool)>> {
    conn.prepare("SELECT name, pk > 0 FROM pragma_table_info(?1)")?
        .query_map([table], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

/// The columns of the unique index of `table` that covers `named`, without
/// those. None when there is no such index.
fn further_key_columns(
    conn: &Connection,
    table: &str,
    named: &[&str],
) -> rusqlite::Result<Vec<String>> {
    let mut indexes = conn.prepare(
        "SELECT name FROM pragma_index_list(?1) WHERE \"unique\" = 1 AND partial = 0 ORDER BY seq",
    )?;
    let mut index_columns =
        conn.prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")?;
    for index in indexes.query_map([table], |r| r.get::<_, String>(0))? {
        // An expression has no name.
        let found: Vec<Option<String>> = index_columns
            .query_map([index?], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let Some(found) = found.into_iter().collect::<Option<Vec<_>>>() else {
            continue;
        };
        let covers = |name: &&str| found.iter().any(|c| c.eq_ignore_ascii_case(name));
        if named.iter().all(covers) {
            let further = |c: &String| !named.iter().any(|name| name.eq_ignore_ascii_case(c));
            return Ok(found.into_iter().filter(further).collect());
        }
    }
    Ok(Vec::new())
}

/// The condition that holds for the row with the values of `key`, its first
/// placeholder being `?first`. `IS`, as a key column may be NULL.
fn condition<'a>(key: impl Iterator<Item = &'a str>, first: usize) -> String {
    let terms: Vec<String> = key
        .enumerate()
        .map(|(i, name)| format!("{} IS ?{}", quoted(name), first + i))
        .collect();
    terms.join(" AND ")
}

fn names(cells: &[(String, Cell)]) -> impl Iterator<Item = &str> {
    cells.iter().map(|(name, _)| name.as_str())
}

fn values(cells: &[(String, Cell)]) -> impl Iterator<Item = Value> + '_ {
    cells.iter().map(|(_, cell)| cell.into())
}

/// A row that was merged.
pub(crate) struct Merged {
    /// The key columns beside the ones every version of the store has.
    pub key: Cells,
    /// The row before; `None` when it is new.
    pub prior: Option<Cells>,
}

/// Merges rows into one table.
pub(crate) struct Merger<'c> {
    /// The columns the rows are given in.
    columns: Vec<&'static str>,
    /// Where the key is among them: the named columns, then the further ones.
    key: Vec<usize>,
    named: usize,
    select: Statement<'c>,
    insert: Statement<'c>,
    seen: HashSet<Vec<Cell>>,
}

impl<'c> Merger<'c> {
    /// Rows for `table` will have `columns`; the ones in `named` are part of
    /// the key in every version of the store.
    pub fn new(
        conn: &'c Connection,
        table: &'static str,
        columns: Vec<&'static str>,
        named: &[&'static str],
    ) -> rusqlite::Result<Self> {
        let at = |name: &str| columns.iter().position(|c| c.eq_ignore_ascii_case(name));
        let mut key: Vec<usize> = named.iter().filter_map(|name| at(name)).collect();
        let named_count = key.len();
        // One this build does not write has its default in every new row.
        let further = further_key_columns(conn, table, named)?;
        key.extend(further.iter().filter_map(|name| at(name)));
        let names: Vec<String> = columns.iter().map(|c| quoted(c)).collect();
        let places: Vec<String> = (1..=columns.len()).map(|i| format!("?{i}")).collect();
        let updates: Vec<String> = names
            .iter()
            .map(|c| format!("{c} = excluded.{c}"))
            .collect();
        // Not `INSERT OR REPLACE`: that deletes the user's row, with what the
        // browser keeps in columns and tables this build does not know.
        let insert = format!(
            "INSERT INTO {} ({}) VALUES ({}) ON CONFLICT DO UPDATE SET {}",
            quoted(table),
            names.join(", "),
            places.join(", "),
            updates.join(", ")
        );
        let select = format!(
            "SELECT * FROM {} WHERE {} LIMIT 1",
            quoted(table),
            condition(key.iter().map(|at| columns[*at]), 1)
        );
        Ok(Self {
            select: conn.prepare(&select)?,
            insert: conn.prepare(&insert)?,
            columns,
            key,
            named: named_count,
            seen: HashSet::new(),
        })
    }

    /// Writes one row. `None` when it only replaced one this merger wrote:
    /// that one is on record, with what was there before both.
    pub fn merge(&mut self, row: Vec<Value>) -> rusqlite::Result<Option<Merged>> {
        let key: Cells = self
            .key
            .iter()
            .map(|at| {
                (
                    self.columns[*at].to_owned(),
                    Cell::from(ValueRef::from(&row[*at])),
                )
            })
            .collect();
        let new = self
            .seen
            .insert(key.iter().map(|(_, cell)| cell.clone()).collect());
        let prior = if new { self.read(&key)? } else { None };
        self.insert.execute(rusqlite::params_from_iter(row))?;
        Ok(new.then(|| Merged {
            key: key.into_iter().skip(self.named).collect(),
            prior,
        }))
    }

    fn read(&mut self, key: &Cells) -> rusqlite::Result<Option<Cells>> {
        let names = self.select.column_names().into_iter();
        let names: Vec<String> = names.map(str::to_owned).collect();
        self.select
            .query_row(rusqlite::params_from_iter(values(key)), |r| {
                let cells = names.iter().enumerate();
                cells
                    .map(|(i, name)| Ok((name.clone(), r.get_ref(i)?.into())))
                    .collect()
            })
            .optional()
    }
}

/// Takes the row with `key` out of `table`, or puts `prior` back in its place.
/// A row that is gone by now stays gone. Returns how many rows changed.
pub(crate) fn undo(
    conn: &Connection,
    table: &str,
    key: &Cells,
    prior: Option<&Cells>,
) -> rusqlite::Result<usize> {
    let columns = columns(conn, table)?;
    let has = |name: &str, primary: bool| {
        columns
            .iter()
            .any(|(c, pk)| c.eq_ignore_ascii_case(name) && *pk == primary)
    };
    // The browser may have changed its schema since.
    let known = |(name, _): &&(String, Cell)| has(name, false) || has(name, true);
    let key: Cells = key.iter().filter(known).cloned().collect();
    if key.is_empty() {
        return Ok(0);
    }
    // The number of a row is the store's own business.
    let prior: Cells = prior
        .into_iter()
        .flatten()
        .filter(|(name, _)| has(name, false))
        .cloned()
        .collect();
    if !prior.is_empty() {
        let sets: Vec<String> = prior
            .iter()
            .enumerate()
            .map(|(i, (name, _))| format!("{} = ?{}", quoted(name), i + 1))
            .collect();
        let restored = conn.execute(
            &format!(
                "UPDATE {} SET {} WHERE {}",
                quoted(table),
                sets.join(", "),
                condition(names(&key), prior.len() + 1)
            ),
            rusqlite::params_from_iter(values(&prior).chain(values(&key))),
        );
        match restored {
            // The old row does not fit any more. The session goes all the same.
            Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) => {}
            restored => return restored,
        }
    }
    conn.execute(
        &format!(
            "DELETE FROM {} WHERE {}",
            quoted(table),
            condition(names(&key), 1)
        ),
        rusqlite::params_from_iter(values(&key)),
    )
}
