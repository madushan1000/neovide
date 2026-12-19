//! The command line, drawn from `ext_cmdline`.
//!
//! With the extension on, Neovim hands the line over whole and keeps 'cmdheight' at 0:
//! it draws neither the prompt nor the text nor the cursor, so the row at the bottom of
//! the canvas is the client's. Everything here is in characters, because the client draws
//! one cell per character; `cmdline_pos` reports a byte offset, which is converted once.

use crate::bridge::StyledContent;

/// The cells of the line that fit in one row, and where the cursor sits in them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CmdlineRow {
    /// One entry per cell to draw: the attribute it is drawn with, and its character.
    /// `None` means the default attribute, which is also what Neovim's attribute 0 is.
    pub cells: Vec<(Option<u64>, char)>,
    /// Index into `cells` of the cell under the cursor. It may equal `cells.len()`, which
    /// the caller pads with a space so there is something to put the cursor on.
    pub caret: usize,
}

/// A character and the attribute it is drawn with.
type Cell = (Option<u64>, char);

/// The command line as Neovim last reported it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TextCell {
    attribute: Option<u64>,
    character: char,
    /// Byte offset in the text at which this character starts. `cmdline_pos` is a byte
    /// offset into the same text, so this is what it is compared against.
    starts_at: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cmdline {
    /// The characters before the text: `firstc`, then either the prompt or `indent`
    /// spaces, the way Neovim draws them.
    prompt: Vec<Cell>,
    /// The typed text.
    text: Vec<TextCell>,
    /// The cursor, as a count of characters into `text`.
    cursor: usize,
    /// Characters consumed by a special key, shown in place of the cell under the cursor.
    special: Option<char>,
}

impl Cmdline {
    /// Reads the payload of a `cmdline_show` event.
    ///
    /// `content` is the text in styled chunks, and `cursor` is a byte offset into it. The
    /// prompt is built from `firstc` and either `prompt` (drawn with `prompt_attribute`)
    /// or `indent` spaces, which is the same choice `redrawcmdprompt()` makes.
    pub fn show(
        content: &StyledContent,
        cursor: u64,
        firstc: &str,
        prompt: &str,
        prompt_attribute: Option<u64>,
        indent: u64,
    ) -> Self {
        let mut prompt_cells: Vec<Cell> = firstc.chars().map(|c| (None, c)).collect();
        if prompt.is_empty() {
            prompt_cells.extend((0..indent).map(|_| (None, ' ')));
        } else {
            prompt_cells.extend(prompt.chars().map(|c| (prompt_attribute, c)));
        }

        let mut text = Vec::new();
        let mut offset = 0;
        for (attribute, chunk) in content {
            for character in chunk.chars() {
                text.push(TextCell {
                    attribute: (*attribute != 0).then_some(*attribute),
                    character,
                    starts_at: offset,
                });
                offset += character.len_utf8() as u64;
            }
        }

        let mut cmdline = Self { prompt: prompt_cells, text, cursor: 0, special: None };
        cmdline.set_cursor(cursor);
        cmdline
    }

    /// Moves the cursor, as `cmdline_pos` asks. Byte offsets past the end clamp to it.
    pub fn set_cursor(&mut self, cursor: u64) {
        self.cursor =
            self.text.iter().filter(|cell| cell.starts_at < cursor).count().min(self.text.len());
    }

    /// The character a special key consumed, drawn where the cursor is; `None` clears it.
    pub fn set_special(&mut self, character: Option<char>) { self.special = character; }

    /// How many characters come before the text.
    fn prompt_len(&self) -> usize { self.prompt.len() }

    /// The whole line, prompt included, in drawing order.
    fn line(&self) -> Vec<Cell> {
        let mut line: Vec<Cell> = self.prompt.clone();
        line.extend(self.text.iter().map(|cell| (cell.attribute, cell.character)));
        if let Some(special) = self.special {
            // A consumed key (`^V`, `^X`) is shown instead of the character under the
            // cursor, so it takes that cell rather than adding one.
            let at = self.prompt_len() + self.cursor;
            if at < line.len() {
                line[at].1 = special;
            } else {
                line.push((None, special));
            }
        }
        line
    }

    /// The cells of the line that fit in `width`, scrolled so the cursor stays visible.
    ///
    /// Neovim scrolls its own command line the same way when the text outgrows the row:
    /// the cursor is the cell that must stay on screen, and the prompt scrolls off first.
    pub fn row(&self, width: usize) -> CmdlineRow {
        let line = self.line();
        let caret = self.prompt_len() + self.cursor;
        if width == 0 {
            return CmdlineRow::default();
        }
        // One cell past the cursor is kept, so the cursor is never drawn on nothing.
        let start = if caret >= width { caret + 1 - width } else { 0 };
        let end = (start + width).min(line.len());
        let cells = line[start.min(end)..end].to_vec();
        let caret = caret.saturating_sub(start).min(width - 1);
        CmdlineRow { cells, caret }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(content: &str) -> StyledContent { vec![(0, content.to_string())] }

    #[test]
    fn the_prompt_comes_before_the_text() {
        let cmdline = Cmdline::show(&text("wq"), 0, ":", "", None, 0);
        let row = cmdline.row(10);
        assert_eq!(vec![(None, ':'), (None, 'w'), (None, 'q'),], row.cells);
        assert_eq!(1, row.caret, "the cursor is right after the prompt");
    }

    #[test]
    fn a_prompt_replaces_the_indent() {
        let cmdline = Cmdline::show(&text("x"), 0, "", "Name: ", Some(7), 4);
        let row = cmdline.row(20);
        let cells: String = row.cells.iter().map(|(_, c)| *c).collect();
        assert_eq!("Name: x", cells);
        assert_eq!(6, row.caret);
        // The prompt keeps its own attribute; the text keeps the one it came with.
        assert_eq!(Some(7), row.cells[5].0);
    }

    #[test]
    fn the_cursor_is_a_byte_offset() {
        // "héllo" is 6 bytes; the cursor after "h" is byte 1, after "hé" it is byte 3.
        let cmdline = Cmdline::show(&text("héllo"), 3, ":", "", None, 0);
        assert_eq!(1 + 2, cmdline.row(20).caret);
    }

    #[test]
    fn a_cursor_past_the_end_clamps() {
        let cmdline = Cmdline::show(&text("abc"), 99, ":", "", None, 0);
        let row = cmdline.row(20);
        assert_eq!(4, row.caret);
        assert_eq!(4, row.cells.len());
    }

    #[test]
    fn a_long_line_scrolls_to_keep_the_cursor_visible() {
        let cmdline = Cmdline::show(&text("abcdefghij"), 10, ":", "", None, 0);
        let row = cmdline.row(4);
        // The cursor is past the end, so the last four characters plus the cursor cell
        // are shown with the cursor on the last one.
        assert_eq!(3, row.caret);
        let cells: String = row.cells.iter().map(|(_, c)| *c).collect();
        assert_eq!("hij", cells);
    }

    #[test]
    fn a_special_character_replaces_the_cell_under_the_cursor() {
        // The cursor is after "a", so that is the cell a consumed key is shown in.
        let mut cmdline = Cmdline::show(&text("ab"), 1, ":", "", None, 0);
        cmdline.set_special(Some('^'));
        let row = cmdline.row(20);
        let cells: String = row.cells.iter().map(|(_, c)| *c).collect();
        assert_eq!(":a^", cells);
        assert_eq!(2, row.caret, "the cursor stays on the consumed key");
    }
}
