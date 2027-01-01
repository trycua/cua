//! The rendered grid.
//!
//! A direct port of `Sources/CuaSpacesTranscript/ScreenBuffer.swift`. The
//! Swift implementation is the incumbent source of truth: where this file
//! looks odd, it is because it reproduces a decision made there, and the
//! conformance fixtures under `contract/fixtures/transcript` are what hold the
//! two honest.

/// A colour as the terminal expressed it. An index is kept as an index: which
/// pixel it becomes is the display's business, not the parser's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TerminalColor {
    Indexed(u8),
    Rgb(u8, u8, u8),
}

/// SGR state, reduced to what can be read back off a frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct CellAttributes {
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
    pub strikethrough: bool,
    pub foreground: Option<TerminalColor>,
    pub background: Option<TerminalColor>,
}

impl CellAttributes {
    pub fn is_plain(&self) -> bool {
        *self == CellAttributes::default()
    }
}

/// A single rendered character cell.
///
/// `character` is a Swift `Character` in the original: a grapheme cluster, so
/// combining marks land in the cell that was already written rather than in a
/// cell of their own. A `String` is the honest Rust equivalent; a `char` would
/// silently drop every accent the CLI draws.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ScreenCell {
    pub character: String,
    pub attributes: CellAttributes,
    pub is_wide_continuation: bool,
}

impl Default for ScreenCell {
    fn default() -> Self {
        ScreenCell {
            character: " ".to_string(),
            attributes: CellAttributes::default(),
            is_wide_continuation: false,
        }
    }
}

impl ScreenCell {
    pub fn blank() -> Self {
        Self::default()
    }
}

/// Most columns, and most rows, a screen has.
pub const MAX_SIDE: usize = 4096;
/// Most cells a screen has (a 4K display full of tiny text is about half).
/// Every cell costs memory, so a recording's header cannot ask for more.
pub const MAX_CELLS: usize = 1 << 19;

/// Whether a screen of this size can be rendered.
pub fn size_is_supported(columns: usize, rows: usize) -> bool {
    columns <= MAX_SIDE && rows <= MAX_SIDE && columns * rows <= MAX_CELLS
}

/// A rectangular grid of cells: what a human would have seen at one instant.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ScreenBuffer {
    pub columns: usize,
    pub rows: usize,
    cells: Vec<ScreenCell>,
    pub cursor_row: usize,
    pub cursor_column: usize,
    pub cursor_visible: bool,
    pub is_alternate_screen: bool,
}

impl ScreenBuffer {
    /// A blank screen. A size outside the supported range is clamped to it.
    pub fn new(columns: usize, rows: usize) -> Self {
        let columns = columns.clamp(1, MAX_SIDE);
        let rows = rows.clamp(1, MAX_SIDE.min(MAX_CELLS / columns));
        ScreenBuffer {
            columns,
            rows,
            cells: vec![ScreenCell::blank(); columns * rows],
            cursor_row: 0,
            cursor_column: 0,
            cursor_visible: true,
            is_alternate_screen: false,
        }
    }

    pub fn get(&self, row: usize, column: usize) -> ScreenCell {
        if row >= self.rows || column >= self.columns {
            return ScreenCell::blank();
        }
        self.cells[row * self.columns + column].clone()
    }

    pub fn set(&mut self, row: usize, column: usize, cell: ScreenCell) {
        if row >= self.rows || column >= self.columns {
            return;
        }
        self.cells[row * self.columns + column] = cell;
    }

    /// Adds a combining mark to a cell in place. Copying the cell instead
    /// makes a run of marks quadratic. The second half of a wide character
    /// holds no text, so a mark on it belongs to the first half.
    pub(crate) fn append(&mut self, row: usize, column: usize, mark: char) {
        if row < self.rows && column < self.columns {
            let index = row * self.columns + self.character_column(row, column);
            self.cells[index].character.push(mark);
        }
    }

    /// Where the character that covers a cell starts.
    pub(crate) fn character_column(&self, row: usize, column: usize) -> usize {
        column - usize::from(column > 0 && self.is_continuation(row, column))
    }

    /// Whether the character that starts in a cell covers the next one too.
    pub(crate) fn is_wide(&self, row: usize, column: usize) -> bool {
        self.is_continuation(row, column + 1)
    }

    fn is_continuation(&self, row: usize, column: usize) -> bool {
        column < self.columns && self.cells[row * self.columns + column].is_wide_continuation
    }

    pub(crate) fn text_at(&self, row: usize, column: usize) -> &str {
        &self.cells[row * self.columns + column].character
    }

    /// Removes what a cell holds, leaving a blank with the same attributes.
    pub(crate) fn take(&mut self, row: usize, column: usize) -> ScreenCell {
        let cell = &mut self.cells[row * self.columns + column];
        let blank = ScreenCell {
            attributes: cell.attributes,
            ..ScreenCell::blank()
        };
        std::mem::replace(cell, blank)
    }

    /// Blanks a wide character that lies across the left edge of `column`.
    /// Changing only one of its halves would leave the other on screen.
    pub(crate) fn split_wide(&mut self, row: usize, column: usize) {
        if column > 0 && self.is_continuation(row, column) {
            self.take(row, column - 1);
            self.take(row, column);
        }
    }

    /// One row as text, with trailing blanks removed.
    pub fn line(&self, row: usize) -> String {
        if row >= self.rows {
            return String::new();
        }
        let mut out = String::new();
        for column in 0..self.columns {
            let cell = &self.cells[row * self.columns + column];
            if cell.is_wide_continuation {
                continue;
            }
            out.push_str(&cell.character);
        }
        while out.ends_with(' ') {
            out.pop();
        }
        out
    }

    /// Every row as text. Trailing blank rows are kept: "the bottom three rows
    /// are empty" is a fact a layout parser uses.
    pub fn lines(&self) -> Vec<String> {
        (0..self.rows).map(|row| self.line(row)).collect()
    }

    pub fn text(&self) -> String {
        self.lines().join("\n")
    }

    pub fn attributes_for_row(&self, row: usize) -> Vec<CellAttributes> {
        if row >= self.rows {
            return vec![CellAttributes::default(); self.columns];
        }
        self.cells[row * self.columns..(row + 1) * self.columns]
            .iter()
            .map(|cell| cell.attributes)
            .collect()
    }

    // MARK: mutation used by the emulator

    pub(crate) fn clear_row(&mut self, row: usize, from: usize, through: i64, blank: &ScreenCell) {
        if row >= self.rows {
            return;
        }
        if through < from as i64 {
            return;
        }
        let through = (through as usize).min(self.columns - 1);
        self.split_wide(row, from);
        self.split_wide(row, through + 1);
        for column in from..=through {
            self.cells[row * self.columns + column] = blank.clone();
        }
    }

    pub(crate) fn scroll_up(
        &mut self,
        top: usize,
        bottom: usize,
        count: usize,
        blank: &ScreenCell,
    ) {
        if count == 0 || top > bottom {
            return;
        }
        let n = count.min(bottom - top + 1);
        let region = &mut self.cells[top * self.columns..(bottom + 1) * self.columns];
        region.rotate_left(n * self.columns);
        let kept = region.len() - n * self.columns;
        region[kept..].fill(blank.clone());
    }

    pub(crate) fn scroll_down(
        &mut self,
        top: usize,
        bottom: usize,
        count: usize,
        blank: &ScreenCell,
    ) {
        if count == 0 || top > bottom {
            return;
        }
        let n = count.min(bottom - top + 1);
        let region = &mut self.cells[top * self.columns..(bottom + 1) * self.columns];
        region.rotate_right(n * self.columns);
        region[..n * self.columns].fill(blank.clone());
    }

    /// Moves the cells of `row` from `column` on `n` places right, blanking
    /// the gap. Cells pushed past the edge are lost.
    pub(crate) fn insert_cells(&mut self, row: usize, column: usize, n: usize, blank: &ScreenCell) {
        self.split_wide(row, column);
        self.split_wide(row, self.columns - n);
        let tail = &mut self.cells[row * self.columns + column..(row + 1) * self.columns];
        tail.rotate_right(n);
        tail[..n].fill(blank.clone());
    }

    /// Removes `n` cells of `row` at `column`, moving the rest left.
    pub(crate) fn delete_cells(&mut self, row: usize, column: usize, n: usize, blank: &ScreenCell) {
        self.split_wide(row, column);
        self.split_wide(row, column + n);
        let tail = &mut self.cells[row * self.columns + column..(row + 1) * self.columns];
        tail.rotate_left(n);
        let kept = tail.len() - n;
        tail[kept..].fill(blank.clone());
    }

    pub(crate) fn fill_all(&mut self, blank: &ScreenCell) {
        self.cells = vec![blank.clone(); self.columns * self.rows];
    }
}
