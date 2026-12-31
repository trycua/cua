//! Output that arrives in chunks, as lines of text.

/// The longest line that is passed on whole, without its newline.
pub const MAX_LINE: usize = 64 * 1024;

/// Splits one stream of a process's output into lines. A chunk may end
/// anywhere: a character split between two of them stays whole, which
/// decoding each chunk by itself would lose. Two streams (stdout and stderr)
/// need one of these each.
///
/// A line with no end (a progress bar, binary output) is passed on in pieces
/// of [`MAX_LINE`], so it does not pile up here.
#[derive(Default)]
pub struct LineSplitter {
    partial: Vec<u8>,
}

impl LineSplitter {
    /// The lines `data` completed, each with its newline.
    pub fn push(&mut self, data: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        for piece in data.split_inclusive(|b| *b == b'\n') {
            self.partial.extend_from_slice(piece);
            let ended = piece.ends_with(b"\n");
            let mut rest = self.partial.as_slice();
            while rest.len() > MAX_LINE + usize::from(ended) {
                // Not inside a character.
                let cut = (MAX_LINE - 3..=MAX_LINE)
                    .rev()
                    .find(|i| rest[*i] & 0xc0 != 0x80)
                    .unwrap_or(MAX_LINE);
                let (line, after) = rest.split_at(cut);
                out.push(String::from_utf8_lossy(line).into_owned());
                rest = after;
            }
            if ended {
                out.push(String::from_utf8_lossy(rest).into_owned());
                self.partial.clear();
            } else {
                let passed_on = self.partial.len() - rest.len();
                self.partial.drain(..passed_on);
            }
        }
        out
    }

    /// What is left when the stream ends: a last line without a newline.
    pub fn end(&mut self) -> Option<String> {
        let rest = std::mem::take(&mut self.partial);
        (!rest.is_empty()).then(|| String::from_utf8_lossy(&rest).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_with_no_line_end_is_passed_on_in_bounded_pieces() {
        let mut lines = LineSplitter::default();
        // One byte first, so that pieces would end inside a character.
        let mut got = lines.push(b"x");
        let e = "\u{e9}".repeat(1000);
        for _ in 0..200 {
            got.extend(lines.push(e.as_bytes()));
            assert!(lines.partial.len() <= MAX_LINE);
        }
        got.extend(lines.push(b"\r\n\nlast"));
        got.extend(lines.end());
        assert!(got.iter().all(|l| l.trim_end().len() <= MAX_LINE));
        assert_eq!(got.concat(), format!("x{}\r\n\nlast", e.repeat(200)));
        assert_eq!(got[got.len() - 2..], ["\n", "last"]);
        assert_eq!(lines.end(), None);
    }

    /// The longest line has no empty one after it.
    #[test]
    fn a_line_of_the_most_bytes_is_one_line() {
        let line = format!("{}\n", "x".repeat(MAX_LINE));
        for first in [0, MAX_LINE, MAX_LINE + 1] {
            let (a, b) = line.as_bytes().split_at(first);
            let mut lines = LineSplitter::default();
            let got = [lines.push(a), lines.push(b)].concat();
            assert_eq!(got, [line.as_str()]);
        }
    }

    /// Wherever the chunks end, the text is that of the whole output, also
    /// when some of it is not UTF-8.
    #[test]
    fn a_character_split_across_chunks_stays_whole() {
        let all =
            b"caf\xc3\xa9 \xe6\x97\xa5\xe6\x9c\xac\n\xf0\x9f\x98\x80\r\n\n\xff\xe6\x97 end\xf0\x9f";
        let whole = String::from_utf8_lossy(all);
        let expected: Vec<&str> = whole.split_inclusive('\n').collect();
        for size in 1..=all.len() {
            let mut lines = LineSplitter::default();
            let mut got: Vec<String> = all.chunks(size).flat_map(|c| lines.push(c)).collect();
            got.extend(lines.end());
            assert_eq!(got, expected, "chunks of {size}");
        }
    }
}
