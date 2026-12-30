//! A VT100/xterm-class terminal emulator.
//!
//! A direct port of `Sources/CuaSpacesTranscript/TerminalEmulator.swift`.
//! Claude Code repaints rather than appends, so concatenating the byte stream
//! produces a wall of glyphs in an order no human ever saw. This turns the
//! stream back into the grid.
//!
//! Implemented, parsed-and-ignored, and unimplemented sequences are exactly as
//! documented on the Swift type; `unsupported_sequences` counts every sequence
//! that fell through so a frame can be recognised as lower-confidence rather
//! than quietly trusted.

use crate::screen::{CellAttributes, ScreenBuffer, ScreenCell, TerminalColor};
use crate::width::{cell_width, continues_emoji};
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Ground,
    Escape,
    Csi,
    Osc,
    OscEscape,
    Dcs,
    DcsEscape,
    EscapeIntermediate,
}

/// Largest value a control sequence parameter takes; anything bigger means
/// this. It is past every screen edge and safe to add to a position.
const MAX_PARAMETER: i64 = 65535;

/// Longest OSC string, and most parameter or intermediate bytes of a CSI
/// sequence, kept. A longer one is read to its end and dropped.
const MAX_STRING: usize = 1 << 16;

/// What DECSC saves. The default is what DECRC restores when nothing was saved.
#[derive(Clone, Copy, Default)]
struct SavedCursor {
    row: usize,
    column: usize,
    attributes: CellAttributes,
    pending_wrap: bool,
    origin_mode: bool,
}

pub struct TerminalEmulator {
    pub screen: ScreenBuffer,
    pub window_title: String,
    pub unsupported_sequences: u32,

    attributes: CellAttributes,
    saved_cursor: SavedCursor,
    scroll_top: usize,
    scroll_bottom: usize,
    autowrap: bool,
    pending_wrap: bool,
    /// Rows are counted from the top of the scroll region, and stay in it.
    origin_mode: bool,
    tab_stops: BTreeSet<usize>,
    /// The primary screen and its saved cursor, while the alternate one shows.
    saved_primary: Option<(ScreenBuffer, SavedCursor)>,

    state: State,
    parameter_bytes: Vec<u8>,
    intermediate_bytes: Vec<u8>,
    string_buffer: Vec<u8>,
    utf8: Utf8Accumulator,
}

impl TerminalEmulator {
    pub fn new(columns: usize, rows: usize) -> Self {
        let screen = ScreenBuffer::new(columns, rows);
        let columns = screen.columns;
        let rows = screen.rows;
        let mut tab_stops = BTreeSet::new();
        let limit = columns.max(9);
        let mut stop = 8;
        while stop < limit {
            tab_stops.insert(stop);
            stop += 8;
        }
        TerminalEmulator {
            screen,
            window_title: String::new(),
            unsupported_sequences: 0,
            attributes: CellAttributes::default(),
            saved_cursor: SavedCursor::default(),
            scroll_top: 0,
            scroll_bottom: rows.saturating_sub(1),
            autowrap: true,
            pending_wrap: false,
            origin_mode: false,
            tab_stops,
            saved_primary: None,
            state: State::Ground,
            parameter_bytes: Vec::new(),
            intermediate_bytes: Vec::new(),
            string_buffer: Vec::new(),
            utf8: Utf8Accumulator::default(),
        }
    }

    /// Erasing uses the current background but never the current foreground or
    /// text attributes. That is what xterm does; getting it wrong makes whole
    /// erased regions inherit a colour and turns a diff-colour heuristic into
    /// nonsense.
    fn blank_cell(&self) -> ScreenCell {
        let blank = CellAttributes {
            background: self.attributes.background,
            ..CellAttributes::default()
        };
        ScreenCell {
            character: " ".to_string(),
            attributes: blank,
            is_wide_continuation: false,
        }
    }

    pub fn feed_str(&mut self, text: &str) {
        self.feed(text.as_bytes());
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.consume(*byte);
        }
    }

    fn consume(&mut self, byte: u8) {
        if self.state != State::Ground {
            match byte {
                // CAN and SUB abandon any sequence.
                0x18 | 0x1a => {
                    self.unsupported_sequences += 1;
                    self.state = State::Ground;
                    return;
                }
                // ESC abandons a sequence and starts another, except that in
                // a string it may be the first half of the terminator.
                0x1b => {
                    match self.state {
                        State::Osc => self.state = State::OscEscape,
                        State::Dcs => self.state = State::DcsEscape,
                        _ => {
                            self.unsupported_sequences += 1;
                            self.begin_escape();
                        }
                    }
                    return;
                }
                // Other control characters act without ending the sequence.
                0x00..=0x1f | 0x7f
                    if matches!(
                        self.state,
                        State::Escape | State::Csi | State::EscapeIntermediate
                    ) =>
                {
                    self.control(byte);
                    return;
                }
                _ => {}
            }
        }
        match self.state {
            State::Ground => self.ground(byte),
            State::Escape => self.escape(byte),
            State::Csi => self.csi(byte),
            State::Osc => {
                if byte == 0x07 {
                    self.finish_osc();
                    self.state = State::Ground;
                } else if self.string_buffer.len() <= MAX_STRING {
                    // One byte over the limit marks the string as too long.
                    self.string_buffer.push(byte);
                }
            }
            State::OscEscape if byte == 0x5c => {
                self.finish_osc();
                self.state = State::Ground;
            }
            State::Dcs => {}
            State::DcsEscape if byte == 0x5c => {
                self.unsupported_sequences += 1;
                self.state = State::Ground;
            }
            State::OscEscape | State::DcsEscape => {
                // The string never ended: its ESC began this sequence.
                self.unsupported_sequences += 1;
                self.begin_escape();
                self.consume(byte);
            }
            State::EscapeIntermediate => {
                if !(0x20..=0x2f).contains(&byte) {
                    self.state = State::Ground;
                }
            }
        }
    }

    fn begin_escape(&mut self) {
        self.utf8.reset();
        self.state = State::Escape;
        self.parameter_bytes.clear();
        self.intermediate_bytes.clear();
    }

    fn ground(&mut self, byte: u8) {
        match byte {
            0x1b => self.begin_escape(),
            0x00..=0x1f | 0x7f => {
                self.utf8.reset();
                self.control(byte);
            }
            _ => {
                if let Some(character) = self.utf8.push(byte) {
                    self.put(character);
                }
            }
        }
    }

    /// A control character. Those that move nothing draw nothing either.
    fn control(&mut self, byte: u8) {
        match byte {
            0x08 => {
                self.pending_wrap = false;
                self.screen.cursor_column = self.screen.cursor_column.saturating_sub(1);
            }
            0x09 => self.tab(),
            0x0a..=0x0c => self.line_feed(),
            0x0d => {
                self.pending_wrap = false;
                self.screen.cursor_column = 0;
            }
            _ => {}
        }
    }

    fn escape(&mut self, byte: u8) {
        match byte {
            0x5b => self.state = State::Csi,
            0x5d => {
                self.string_buffer.clear();
                self.state = State::Osc;
            }
            // DCS, SOS, PM and APC strings.
            0x50 | 0x58 | 0x5e | 0x5f => self.state = State::Dcs,
            0x20..=0x2f => {
                // Designating a character set (`ESC ( B`) shows nothing.
                if !(0x28..=0x2b).contains(&byte) {
                    self.unsupported_sequences += 1;
                }
                self.state = State::EscapeIntermediate;
            }
            0x37 => {
                self.save_cursor();
                self.state = State::Ground;
            }
            0x38 => {
                self.restore_cursor();
                self.state = State::Ground;
            }
            0x44 => {
                self.line_feed();
                self.state = State::Ground;
            }
            0x45 => {
                self.screen.cursor_column = 0;
                self.line_feed();
                self.state = State::Ground;
            }
            0x4d => {
                self.reverse_index();
                self.state = State::Ground;
            }
            0x63 => {
                self.reset();
                self.state = State::Ground;
            }
            0x3d | 0x3e => self.state = State::Ground,
            _ => {
                self.unsupported_sequences += 1;
                self.state = State::Ground;
            }
        }
    }

    fn csi(&mut self, byte: u8) {
        match byte {
            0x20..=0x3f => {
                let kept = if byte >= 0x30 {
                    &mut self.parameter_bytes
                } else {
                    &mut self.intermediate_bytes
                };
                // One byte over the limit marks the sequence as too long.
                if kept.len() <= MAX_STRING {
                    kept.push(byte);
                }
            }
            0x40..=0x7e => {
                if self
                    .parameter_bytes
                    .len()
                    .max(self.intermediate_bytes.len())
                    > MAX_STRING
                {
                    self.unsupported_sequences += 1;
                } else {
                    self.dispatch_csi(byte);
                }
                self.state = State::Ground;
            }
            _ => {
                self.unsupported_sequences += 1;
                self.state = State::Ground;
            }
        }
    }

    // MARK: CSI dispatch

    fn parameters(&self) -> Vec<i64> {
        if self.parameter_bytes.is_empty() {
            return Vec::new();
        }
        parameter_groups(&self.parameter_bytes)
            .iter()
            .map(|group| group[0])
            .collect()
    }

    fn parameter(&self, index: usize, default: i64) -> i64 {
        let list = self.parameters();
        match list.get(index) {
            None => default,
            Some(0) => default,
            Some(value) => *value,
        }
    }

    fn dispatch_csi(&mut self, final_byte: u8) {
        // A private marker (`<`, `=`, `>` or `?`) or an intermediate byte makes
        // another command of the same final byte: `CSI > 4;2 m` sets a
        // keyboard option, not a style.
        let is_marker = |byte: &u8| (0x3c..=0x3f).contains(byte);
        let marker = self.parameter_bytes.first().copied().filter(is_marker);
        if marker.is_some() {
            self.parameter_bytes.remove(0);
        }
        if self.parameter_bytes.iter().any(is_marker) {
            self.unsupported_sequences += 1;
            return;
        }
        if !self.intermediate_bytes.is_empty() {
            // Cursor shapes and mode queries show nothing.
            let is_query = final_byte == b'p' && self.intermediate_bytes != b"!";
            if final_byte != b'q' && !is_query {
                self.unsupported_sequences += 1;
            }
            return;
        }
        match (marker, final_byte) {
            (None, _) => {}
            (Some(b'?'), b'h') => return self.set_modes(true),
            (Some(b'?'), b'l') => return self.set_modes(false),
            // Erasing all but protected characters; none are protected.
            (Some(b'?'), b'J' | b'K') => {}
            // Queries, reports, and keyboard and title options.
            (_, b'S' | b'T' | b'c' | b'h' | b'l' | b'm' | b'n' | b'p' | b'q' | b't' | b'u') => {
                return;
            }
            _ => {
                self.unsupported_sequences += 1;
                return;
            }
        }
        // Moving, erasing and shifting give up a pending wrap. Styles, modes,
        // tabs and scrolling keep it.
        if matches!(
            final_byte,
            b'@'..=b'H' | b'J'..=b'M' | b'P' | b'X' | b'Z' | b'`' | b'd' | b'f'
        ) {
            self.pending_wrap = false;
        }
        let rows = self.screen.rows;
        let columns = self.screen.columns;
        match final_byte {
            0x41 => {
                // A — CUU
                let n = self.parameter(0, 1).max(0) as usize;
                self.cursor_up(n);
            }
            0x42 => {
                // B — CUD
                let n = self.parameter(0, 1).max(0) as usize;
                self.cursor_down(n);
            }
            0x43 => {
                // C — CUF
                let n = self.parameter(0, 1).max(0) as usize;
                self.screen.cursor_column = (self.screen.cursor_column + n).min(columns - 1);
            }
            0x44 => {
                // D — CUB
                let n = self.parameter(0, 1).max(0) as usize;
                self.screen.cursor_column = self.screen.cursor_column.saturating_sub(n);
            }
            0x45 => {
                // E — CNL
                let n = self.parameter(0, 1).max(0) as usize;
                self.cursor_down(n);
                self.screen.cursor_column = 0;
            }
            0x46 => {
                // F — CPL
                let n = self.parameter(0, 1).max(0) as usize;
                self.cursor_up(n);
                self.screen.cursor_column = 0;
            }
            0x47 | 0x60 => {
                // G, ` — CHA / HPA
                self.screen.cursor_column = self.clamp_column(self.parameter(0, 1) - 1);
            }
            0x48 | 0x66 => {
                // H, f — CUP / HVP
                self.move_to_row(self.parameter(0, 1) - 1);
                self.screen.cursor_column = self.clamp_column(self.parameter(1, 1) - 1);
            }
            0x49 => {
                // I — CHT
                // Every tab moves at least one column or stays put, so more
                // of them than columns change nothing.
                let count = self.parameter(0, 1).max(0) as usize;
                for _ in 0..count.min(columns) {
                    self.tab();
                }
            }
            0x4a => {
                // J — ED
                let mode = self.parameters().first().copied().unwrap_or(0);
                self.erase_in_display(mode);
            }
            0x4b => {
                // K — EL
                let mode = self.parameters().first().copied().unwrap_or(0);
                self.erase_in_line(mode);
            }
            0x4c => {
                // L — IL
                let blank = self.blank_cell();
                let count = self.parameter(0, 1).max(0) as usize;
                if self.cursor_is_in_scroll_region() {
                    let (top, bottom) = (self.screen.cursor_row, self.scroll_bottom);
                    self.screen.scroll_down(top, bottom, count, &blank);
                    self.screen.cursor_column = 0;
                }
            }
            0x4d => {
                // M — DL
                let blank = self.blank_cell();
                let count = self.parameter(0, 1).max(0) as usize;
                if self.cursor_is_in_scroll_region() {
                    let (top, bottom) = (self.screen.cursor_row, self.scroll_bottom);
                    self.screen.scroll_up(top, bottom, count, &blank);
                    self.screen.cursor_column = 0;
                }
            }
            0x50 => {
                // P — DCH
                self.delete_characters(self.parameter(0, 1).max(0) as usize);
            }
            0x53 => {
                // S — SU
                let blank = self.blank_cell();
                let count = self.parameter(0, 1).max(0) as usize;
                let (top, bottom) = (self.scroll_top, self.scroll_bottom);
                self.screen.scroll_up(top, bottom, count, &blank);
            }
            0x54 => {
                // T — SD
                let blank = self.blank_cell();
                let count = self.parameter(0, 1).max(0) as usize;
                let (top, bottom) = (self.scroll_top, self.scroll_bottom);
                self.screen.scroll_down(top, bottom, count, &blank);
            }
            0x58 => {
                // X — ECH
                let count = self.parameter(0, 1).max(0);
                let blank = self.blank_cell();
                let row = self.screen.cursor_row;
                let from = self.screen.cursor_column;
                let through = (from as i64 - 1).saturating_add(count);
                self.screen.clear_row(row, from, through, &blank);
            }
            0x5a => {
                // Z — CBT
                self.back_tab(self.parameter(0, 1).max(0) as usize);
            }
            0x40 => {
                // @ — ICH
                self.insert_characters(self.parameter(0, 1).max(0) as usize);
            }
            0x64 => {
                // d — VPA
                self.move_to_row(self.parameter(0, 1) - 1);
            }
            0x67 => {
                // g — TBC
                match self.parameters().first().copied().unwrap_or(0) {
                    0 => {
                        let column = self.screen.cursor_column;
                        self.tab_stops.remove(&column);
                    }
                    3 => self.tab_stops.clear(),
                    _ => {}
                }
            }
            // h — SM: insert and new-line modes, which are not implemented.
            0x68 => self.unsupported_sequences += 1,
            // l — RM: they are never on.
            0x6c => {}
            0x6d => self.apply_sgr(),
            0x72 => {
                // r — DECSTBM
                let parameters = self.parameters();
                let top = self.clamp_row(self.parameter(0, 1) - 1);
                let bottom_raw = if parameters.len() > 1 && parameters[1] != 0 {
                    parameters[1] - 1
                } else {
                    rows as i64 - 1
                };
                let bottom = self.clamp_row(bottom_raw);
                if top < bottom {
                    self.scroll_top = top;
                    self.scroll_bottom = bottom;
                    self.home();
                }
            }
            0x73 => self.save_cursor(),
            0x75 => self.restore_cursor(),
            0x63 | 0x6e | 0x70 | 0x71 | 0x74 => {}
            _ => self.unsupported_sequences += 1,
        }
    }

    fn save_cursor(&mut self) {
        self.saved_cursor = SavedCursor {
            row: self.screen.cursor_row,
            column: self.screen.cursor_column,
            attributes: self.attributes,
            pending_wrap: self.pending_wrap,
            origin_mode: self.origin_mode,
        };
    }

    fn restore_cursor(&mut self) {
        let saved = self.saved_cursor;
        self.screen.cursor_row = saved.row;
        self.screen.cursor_column = saved.column;
        self.attributes = saved.attributes;
        self.pending_wrap = saved.pending_wrap;
        self.origin_mode = saved.origin_mode;
    }

    fn set_modes(&mut self, on: bool) {
        for mode in self.parameters() {
            match mode {
                6 => {
                    self.origin_mode = on;
                    self.home();
                }
                7 => self.autowrap = on,
                25 => self.screen.cursor_visible = on,
                1047 | 1049 => self.switch_alternate_screen(on),
                1048 if on => self.save_cursor(),
                1048 => self.restore_cursor(),
                _ => {}
            }
        }
    }

    /// Each screen has a saved cursor of its own.
    fn switch_alternate_screen(&mut self, on: bool) {
        if on {
            if self.saved_primary.is_some() {
                return;
            }
            self.save_cursor();
            let mut alternate = ScreenBuffer::new(self.screen.columns, self.screen.rows);
            alternate.fill_all(&self.blank_cell());
            alternate.cursor_visible = self.screen.cursor_visible;
            alternate.is_alternate_screen = true;
            let primary = std::mem::replace(&mut self.screen, alternate);
            self.saved_primary = Some((primary, std::mem::take(&mut self.saved_cursor)));
            self.pending_wrap = false;
        } else {
            let Some((mut primary, saved_cursor)) = self.saved_primary.take() else {
                return;
            };
            primary.cursor_visible = self.screen.cursor_visible;
            self.screen = primary;
            self.saved_cursor = saved_cursor;
            self.restore_cursor();
        }
    }

    // MARK: SGR

    fn apply_sgr(&mut self) {
        // `38:2::r:g:b` is one group and `38;2;r;g;b` is five. Both forms
        // appear in the wild, and only the first may name a colour space.
        let groups = parameter_groups(&self.parameter_bytes);
        let mut index = 0usize;
        while index < groups.len() {
            let group = &groups[index];
            let code = group[0];
            match code {
                0 => self.attributes = CellAttributes::default(),
                1 => self.attributes.bold = true,
                2 => self.attributes.dim = true,
                3 => self.attributes.italic = true,
                // `4:3` is a curly underline and `4:0` is none.
                4 => self.attributes.underline = group.get(1) != Some(&0),
                // A double underline.
                21 => self.attributes.underline = true,
                7 => self.attributes.inverse = true,
                9 => self.attributes.strikethrough = true,
                22 => {
                    self.attributes.bold = false;
                    self.attributes.dim = false;
                }
                23 => self.attributes.italic = false,
                24 => self.attributes.underline = false,
                27 => self.attributes.inverse = false,
                29 => self.attributes.strikethrough = false,
                30..=37 => {
                    self.attributes.foreground = Some(TerminalColor::Indexed((code - 30) as u8))
                }
                39 => self.attributes.foreground = None,
                40..=47 => {
                    self.attributes.background = Some(TerminalColor::Indexed((code - 40) as u8))
                }
                49 => self.attributes.background = None,
                90..=97 => {
                    self.attributes.foreground = Some(TerminalColor::Indexed((code - 90 + 8) as u8))
                }
                100..=107 => {
                    self.attributes.background =
                        Some(TerminalColor::Indexed((code - 100 + 8) as u8))
                }
                38 | 48 | 58 => {
                    let colour = if group.len() > 1 {
                        extended_colour(&group[1..], true)
                    } else {
                        let rest: Vec<i64> =
                            groups[index + 1..].iter().take(4).map(|g| g[0]).collect();
                        // Without a known length the rest cannot be read.
                        index += match rest.first() {
                            Some(5) => 2,
                            Some(2) => 4,
                            _ => groups.len(),
                        };
                        extended_colour(&rest, false)
                    };
                    match (code, colour) {
                        (38, Some(_)) => self.attributes.foreground = colour,
                        (48, Some(_)) => self.attributes.background = colour,
                        // 58 colours the underline, which a frame leaves out.
                        _ => {}
                    }
                }
                _ => {}
            }
            index += 1;
        }
    }

    // MARK: OSC

    fn finish_osc(&mut self) {
        if self.string_buffer.len() > MAX_STRING {
            self.unsupported_sequences += 1;
            return;
        }
        let payload = String::from_utf8_lossy(&self.string_buffer).to_string();
        self.string_buffer.clear();
        let Some(separator) = payload.find(';') else {
            return;
        };
        let code = &payload[..separator];
        let value = &payload[separator + 1..];
        if code == "0" || code == "1" || code == "2" {
            self.window_title = value.to_string();
        }
    }

    // MARK: primitives

    /// Inserting and deleting lines does nothing outside the scroll region.
    fn cursor_is_in_scroll_region(&self) -> bool {
        (self.scroll_top..=self.scroll_bottom).contains(&self.screen.cursor_row)
    }

    fn clamp_row(&self, row: i64) -> usize {
        row.max(0).min(self.screen.rows as i64 - 1) as usize
    }

    fn clamp_column(&self, column: i64) -> usize {
        column.max(0).min(self.screen.columns as i64 - 1) as usize
    }

    /// The top-left corner, or that of the scroll region in origin mode.
    fn home(&mut self) {
        self.move_to_row(0);
        self.screen.cursor_column = 0;
        self.pending_wrap = false;
    }

    fn move_to_row(&mut self, row: i64) {
        self.screen.cursor_row = if self.origin_mode {
            self.clamp_row(row + self.scroll_top as i64)
                .min(self.scroll_bottom)
        } else {
            self.clamp_row(row)
        };
    }

    /// Stops at the top of the scroll region, unless it starts above it.
    fn cursor_up(&mut self, count: usize) {
        let row = self.screen.cursor_row;
        let first = if row >= self.scroll_top {
            self.scroll_top
        } else {
            0
        };
        self.screen.cursor_row = row.saturating_sub(count).max(first);
    }

    /// Stops at the bottom of the scroll region, unless it starts below it.
    fn cursor_down(&mut self, count: usize) {
        let row = self.screen.cursor_row;
        let last = if row <= self.scroll_bottom {
            self.scroll_bottom
        } else {
            self.screen.rows - 1
        };
        self.screen.cursor_row = (row + count).min(last);
    }

    fn put(&mut self, character: char) {
        // C1 controls draw nothing.
        if character.is_control() {
            return;
        }
        let width = cell_width(character);
        // The character that was just written. It is under the cursor while a
        // wrap is pending.
        let back = usize::from(!self.pending_wrap);
        let row = self.screen.cursor_row;
        let column = self
            .screen
            .character_column(row, self.screen.cursor_column.saturating_sub(back));
        let columns = self.screen.columns;
        if self.screen.cursor_column >= back
            && continues_emoji(self.screen.text_at(row, column), character)
        {
            let has_room = columns > 1 && (column + 1 < columns || self.autowrap);
            if self.screen.is_wide(row, column) || !has_room {
                self.screen.append(row, column, character);
            } else {
                // Drawn narrow so far: draw it again, wide.
                let mut cell = self.screen.take(row, column);
                cell.character.push(character);
                self.screen.cursor_column = column;
                self.pending_wrap = false;
                self.draw(cell.character, cell.attributes, 2);
            }
        } else if width == 0 {
            self.screen.append(row, column, character);
        } else {
            self.draw(character.to_string(), self.attributes, width);
        }
    }

    fn draw(&mut self, character: String, attributes: CellAttributes, width: usize) {
        if self.pending_wrap && self.autowrap {
            self.screen.cursor_column = 0;
            self.line_feed();
        }
        if self.screen.cursor_column + width > self.screen.columns {
            if self.autowrap {
                self.screen.cursor_column = 0;
                self.line_feed();
            } else {
                // A one-column screen has no room for a wide character.
                self.screen.cursor_column = self.screen.columns.saturating_sub(width);
            }
        }
        let row = self.screen.cursor_row;
        let column = self.screen.cursor_column;
        self.screen.split_wide(row, column);
        self.screen.split_wide(row, column + width);
        self.screen.set(
            row,
            column,
            ScreenCell {
                character,
                attributes,
                is_wide_continuation: false,
            },
        );
        if width == 2 {
            self.screen.set(
                row,
                column + 1,
                ScreenCell {
                    character: " ".to_string(),
                    attributes,
                    is_wide_continuation: true,
                },
            );
        }
        self.screen.cursor_column += width;
        if self.screen.cursor_column >= self.screen.columns {
            // xterm's deferred wrap: the cursor sits on the last column and
            // only wraps when the next printable arrives. Wrapping eagerly
            // inserts a blank line every time a line exactly fills the width,
            // which for a box-drawn UI is every single frame.
            self.screen.cursor_column = self.screen.columns - 1;
            self.pending_wrap = true;
        }
    }

    fn line_feed(&mut self) {
        self.pending_wrap = false;
        if self.screen.cursor_row == self.scroll_bottom {
            let blank = self.blank_cell();
            let (top, bottom) = (self.scroll_top, self.scroll_bottom);
            self.screen.scroll_up(top, bottom, 1, &blank);
        } else if self.screen.cursor_row < self.screen.rows - 1 {
            self.screen.cursor_row += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.pending_wrap = false;
        if self.screen.cursor_row == self.scroll_top {
            let blank = self.blank_cell();
            let (top, bottom) = (self.scroll_top, self.scroll_bottom);
            self.screen.scroll_down(top, bottom, 1, &blank);
        } else if self.screen.cursor_row > 0 {
            self.screen.cursor_row -= 1;
        }
    }

    fn tab(&mut self) {
        let next = self
            .tab_stops
            .iter()
            .copied()
            .find(|stop| *stop > self.screen.cursor_column)
            .unwrap_or(self.screen.columns - 1);
        self.screen.cursor_column = self.clamp_column(next as i64);
    }

    fn back_tab(&mut self, count: usize) {
        for _ in 0..count.clamp(1, self.screen.columns) {
            let previous = self
                .tab_stops
                .iter()
                .copied()
                .rfind(|stop| *stop < self.screen.cursor_column)
                .unwrap_or(0);
            self.screen.cursor_column = self.clamp_column(previous as i64);
        }
    }

    fn erase_in_display(&mut self, mode: i64) {
        let blank = self.blank_cell();
        let columns = self.screen.columns;
        let rows = self.screen.rows;
        let row = self.screen.cursor_row;
        let column = self.screen.cursor_column;
        match mode {
            0 => {
                self.screen
                    .clear_row(row, column, columns as i64 - 1, &blank);
                for r in (row + 1)..rows {
                    self.screen.clear_row(r, 0, columns as i64 - 1, &blank);
                }
            }
            1 => {
                self.screen.clear_row(row, 0, column as i64, &blank);
                for r in 0..row {
                    self.screen.clear_row(r, 0, columns as i64 - 1, &blank);
                }
            }
            2 => self.screen.fill_all(&blank),
            // The scrollback, which is not kept.
            3 => {}
            _ => self.unsupported_sequences += 1,
        }
    }

    fn erase_in_line(&mut self, mode: i64) {
        let blank = self.blank_cell();
        let columns = self.screen.columns;
        let row = self.screen.cursor_row;
        let column = self.screen.cursor_column;
        match mode {
            0 => self
                .screen
                .clear_row(row, column, columns as i64 - 1, &blank),
            1 => self.screen.clear_row(row, 0, column as i64, &blank),
            2 => self.screen.clear_row(row, 0, columns as i64 - 1, &blank),
            _ => self.unsupported_sequences += 1,
        }
    }

    fn insert_characters(&mut self, count: usize) {
        let row = self.screen.cursor_row;
        let start = self.screen.cursor_column;
        let columns = self.screen.columns;
        let n = count.min(columns.saturating_sub(start));
        if n == 0 {
            return;
        }
        let blank = self.blank_cell();
        self.screen.insert_cells(row, start, n, &blank);
    }

    fn delete_characters(&mut self, count: usize) {
        let row = self.screen.cursor_row;
        let start = self.screen.cursor_column;
        let columns = self.screen.columns;
        let n = count.min(columns.saturating_sub(start));
        if n == 0 {
            return;
        }
        let blank = self.blank_cell();
        self.screen.delete_cells(row, start, n, &blank);
    }

    fn reset(&mut self) {
        let columns = self.screen.columns;
        let rows = self.screen.rows;
        *self = TerminalEmulator::new(columns, rows);
    }
}

fn clamp_u8(value: i64) -> u8 {
    value.clamp(0, 255) as u8
}

/// Parameter bytes as `;` separated groups of `:` separated numbers. There is
/// always a group, and a group always has a number.
fn parameter_groups(bytes: &[u8]) -> Vec<Vec<i64>> {
    bytes
        .split(|byte| *byte == b';')
        .map(|group| group.split(|byte| *byte == b':').map(number).collect())
        .collect()
}

/// A missing or malformed number is 0; one past `MAX_PARAMETER` is that.
fn number(digits: &[u8]) -> i64 {
    if !digits.iter().all(u8::is_ascii_digit) {
        return 0;
    }
    digits.iter().fold(0, |value, digit| {
        (value * 10 + i64::from(digit - b'0')).min(MAX_PARAMETER)
    })
}

/// The colour named by what follows a 38, 48 or 58. ITU T.416 puts a colour
/// space, usually empty, before the red of the colon form; many programs leave
/// it out, which only the number of values reveals.
fn extended_colour(values: &[i64], colons: bool) -> Option<TerminalColor> {
    match values {
        [5, index, ..] => Some(TerminalColor::Indexed(clamp_u8(*index))),
        [2, _, r, g, b, ..] if colons => {
            Some(TerminalColor::Rgb(clamp_u8(*r), clamp_u8(*g), clamp_u8(*b)))
        }
        [2, r, g, b] => Some(TerminalColor::Rgb(clamp_u8(*r), clamp_u8(*g), clamp_u8(*b))),
        _ => None,
    }
}

// MARK: UTF-8 accumulation

/// Decodes UTF-8 one byte at a time. The emulator is fed chunks that split
/// wherever the recording split them, so a decoder that requires whole
/// sequences would lose every character that straddles a boundary.
#[derive(Default)]
struct Utf8Accumulator {
    buffer: Vec<u8>,
    expected: usize,
}

impl Utf8Accumulator {
    fn reset(&mut self) {
        self.buffer.clear();
        self.expected = 0;
    }

    fn push(&mut self, byte: u8) -> Option<char> {
        if self.expected == 0 {
            match byte {
                0x00..=0x7f => return Some(byte as char),
                0xc2..=0xdf => self.expected = 1,
                0xe0..=0xef => self.expected = 2,
                0xf0..=0xf4 => self.expected = 3,
                _ => return None, // stray continuation or invalid lead: drop it
            }
            self.buffer = vec![byte];
            return None;
        }
        if byte & 0xc0 != 0x80 {
            // Not a continuation. Abandon the partial sequence and reinterpret
            // this byte as a fresh lead.
            self.reset();
            return self.push(byte);
        }
        self.buffer.push(byte);
        self.expected -= 1;
        if self.expected != 0 {
            return None;
        }
        let decoded = String::from_utf8_lossy(&self.buffer).chars().next();
        self.buffer.clear();
        decoded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_endless_control_sequence_is_not_kept() {
        for byte in ["1", " "] {
            let mut emulator = TerminalEmulator::new(10, 2);
            emulator.feed_str("\x1b[");
            emulator.feed_str(&byte.repeat(4 * MAX_STRING));
            assert!(emulator.parameter_bytes.len() <= MAX_STRING + 1);
            assert!(emulator.intermediate_bytes.len() <= MAX_STRING + 1);
            // Read to its end, dropped, and the text after it renders.
            emulator.feed_str("Cok");
            assert_eq!(emulator.unsupported_sequences, 1);
            assert_eq!(emulator.screen.line(0), "ok");
        }
    }
}
