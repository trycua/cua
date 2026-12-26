// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

/// The text a snapshot keeps for its rows, `N` columns to a row, in one buffer.
///
/// A published snapshot outlives the read that built it, so what it holds is
/// what stays in memory. A row here costs `N` spans instead of `N` strings,
/// and text that repeats in the same row or the one above it (a bus name, the
/// owning frame, a run of one role) is stored once.
pub struct TextColumns<const N: usize> {
    text: String,
    rows: Vec<[Option<Span>; N]>,
}

type Span = (u32, u32);

impl<const N: usize> Default for TextColumns<N> {
    fn default() -> Self {
        Self {
            text: String::new(),
            rows: Vec::new(),
        }
    }
}

impl<const N: usize> TextColumns<N> {
    pub fn push(&mut self, values: [Option<&str>; N]) {
        let above = self.rows.last().copied().unwrap_or([None; N]);
        let mut row = [None; N];
        for (column, value) in values.into_iter().enumerate() {
            row[column] = value.and_then(|value| {
                let stored = row.iter().chain(&above).flatten();
                stored
                    .copied()
                    .find(|&span| self.get(span) == value)
                    .or_else(|| self.append(value))
            });
        }
        self.rows.push(row);
    }

    /// Row `at`, or every column empty when there is no such row.
    pub fn row(&self, at: usize) -> [Option<&str>; N] {
        self.rows
            .get(at)
            .map_or([None; N], |row| row.map(|span| span.map(|s| self.get(s))))
    }

    fn get(&self, (start, end): Span) -> &str {
        &self.text[start as usize..end as usize]
    }

    fn append(&mut self, value: &str) -> Option<Span> {
        let start = u32::try_from(self.text.len()).ok()?;
        let end = u32::try_from(self.text.len() + value.len()).ok()?;
        self.text.push_str(value);
        Some((start, end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_read_back_as_written_and_repeated_text_is_stored_once() {
        let mut columns = TextColumns::<3>::default();
        let rows = [
            [Some(":1.42"), Some("/node/1"), Some(":1.42")],
            [Some(":1.42"), Some("/node/2"), None],
            [Some(""), Some("naïve ✓"), Some("/node/2")],
        ];
        for row in rows {
            columns.push(row);
        }
        for (at, row) in rows.into_iter().enumerate() {
            assert_eq!(columns.row(at), row);
        }
        assert_eq!(columns.row(3), [None; 3]);
        assert_eq!(columns.text, ":1.42/node/1/node/2naïve ✓");
    }
}
