//! Editable text buffer with a real caret: insertion and deletion anywhere,
//! word jumps, multi-line values and soft wrapping. Holds state only; the
//! owning modal decides how the wrapped rows are painted.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthChar;

/// Assumed wrap width until the first draw reports the real one.
const DEFAULT_WRAP_WIDTH: usize = 80;

#[derive(Clone, Debug)]
pub struct TextInput {
    chars: Vec<char>,
    /// Caret position as an index into `chars` (0..=len).
    cursor: usize,
    /// Cells per row at the last draw, so Up/Down follow the rows on screen.
    wrap_width: usize,
}

impl TextInput {
    /// Start editing `text`, caret at the end.
    pub fn new(text: &str) -> Self {
        let chars: Vec<char> = text.chars().collect();
        Self {
            cursor: chars.len(),
            chars,
            wrap_width: DEFAULT_WRAP_WIDTH,
        }
    }

    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    /// The caret is on the first (`up`) or last wrapped row, so moving
    /// further that way would leave the text.
    pub fn at_edge_row(&self, up: bool) -> bool {
        let (row, _) = self.caret(self.wrap_width);
        if up { row == 0 } else { row + 1 == self.row_ranges(self.wrap_width).len() }
    }

    pub fn set_wrap_width(&mut self, width: usize) {
        self.wrap_width = width.max(1);
    }

    /// Insert a pasted block at the caret. Line endings are normalised, and
    /// the single trailing newline that copying a line or a spreadsheet cell
    /// adds is dropped.
    pub fn insert_str(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let text = text.strip_suffix('\n').unwrap_or(&text);
        let added: Vec<char> = text.chars().collect();
        let n = added.len();
        self.chars.splice(self.cursor..self.cursor, added);
        self.cursor += n;
    }

    /// Apply an editing key. Returns false when the key is not an editing key.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let by_word = ctrl || alt;
        match key.code {
            KeyCode::Left if by_word => self.cursor = self.word_start(),
            KeyCode::Right if by_word => self.cursor = self.word_end(),
            // What macOS terminals send for Option+Left / Option+Right.
            KeyCode::Char('b') if alt && !ctrl => self.cursor = self.word_start(),
            KeyCode::Char('f') if alt && !ctrl => self.cursor = self.word_end(),
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.chars.len()),
            KeyCode::Up => self.move_vertical(true),
            KeyCode::Down => self.move_vertical(false),
            KeyCode::Home => self.cursor = self.line_start(),
            KeyCode::End => self.cursor = self.line_end(),
            KeyCode::Char('a') if ctrl => self.cursor = self.line_start(),
            KeyCode::Char('e') if ctrl => self.cursor = self.line_end(),
            KeyCode::Backspace if by_word => self.delete_back_to(self.word_start()),
            KeyCode::Char('w') if ctrl => self.delete_back_to(self.word_start()),
            KeyCode::Char('u') if ctrl => self.delete_back_to(self.line_start()),
            KeyCode::Char('k') if ctrl => {
                let end = self.line_end();
                self.chars.drain(self.cursor..end);
            }
            KeyCode::Backspace => self.delete_back_to(self.cursor.saturating_sub(1)),
            // Terminals without the enhanced protocol may send this for Backspace.
            KeyCode::Char('h') if ctrl => self.delete_back_to(self.cursor.saturating_sub(1)),
            KeyCode::Delete => {
                if self.cursor < self.chars.len() {
                    self.chars.remove(self.cursor);
                }
            }
            KeyCode::Enter if alt => self.insert_char('\n'),
            KeyCode::Char(c) if !ctrl => self.insert_char(c),
            _ => return false,
        }
        true
    }

    /// Soft-wrapped rows as `start..end` ranges into the text, line breaks
    /// excluded. There is always at least one row.
    fn row_ranges(&self, width: usize) -> Vec<(usize, usize)> {
        let width = width.max(1);
        let mut rows = Vec::new();
        let (mut start, mut used) = (0, 0);
        for (i, &c) in self.chars.iter().enumerate() {
            if c == '\n' {
                rows.push((start, i));
                (start, used) = (i + 1, 0);
                continue;
            }
            let w = cell_width(c);
            if used + w > width && i > start {
                rows.push((start, i));
                (start, used) = (i, 0);
            }
            used += w;
        }
        rows.push((start, self.chars.len()));
        rows
    }

    /// The text of each wrapped row, ready to paint.
    pub fn rows(&self, width: usize) -> Vec<String> {
        self.row_ranges(width)
            .into_iter()
            .map(|(s, e)| self.chars[s..e].iter().map(|&c| visible_char(c)).collect())
            .collect()
    }

    /// Caret as `(row, column)` in cells within [`Self::rows`].
    pub fn caret(&self, width: usize) -> (usize, usize) {
        let rows = self.row_ranges(width);
        let row = rows.iter().rposition(|r| r.0 <= self.cursor).unwrap_or(0);
        let col = self.chars[rows[row].0..self.cursor]
            .iter()
            .map(|&c| cell_width(c))
            .sum();
        (row, col)
    }

    fn insert_char(&mut self, c: char) {
        self.chars.insert(self.cursor, c);
        self.cursor += 1;
    }

    fn delete_back_to(&mut self, start: usize) {
        self.chars.drain(start..self.cursor);
        self.cursor = start;
    }

    fn move_vertical(&mut self, up: bool) {
        let rows = self.row_ranges(self.wrap_width);
        let (row, col) = self.caret(self.wrap_width);
        let target = if up { row.checked_sub(1) } else { Some(row + 1) };
        let Some(&(start, end)) = target.and_then(|t| rows.get(t)) else {
            // Past the first/last row: go to that end of the text.
            self.cursor = if up { 0 } else { self.chars.len() };
            return;
        };
        let (mut pos, mut used) = (start, 0);
        while pos < end && used + cell_width(self.chars[pos]) <= col {
            used += cell_width(self.chars[pos]);
            pos += 1;
        }
        self.cursor = pos;
    }

    fn line_start(&self) -> usize {
        self.chars[..self.cursor]
            .iter()
            .rposition(|&c| c == '\n')
            .map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.chars[self.cursor..]
            .iter()
            .position(|&c| c == '\n')
            .map_or(self.chars.len(), |i| self.cursor + i)
    }

    fn word_start(&self) -> usize {
        let mut i = self.cursor;
        while i > 0 && !is_word_char(self.chars[i - 1]) {
            i -= 1;
        }
        while i > 0 && is_word_char(self.chars[i - 1]) {
            i -= 1;
        }
        i
    }

    fn word_end(&self) -> usize {
        let mut i = self.cursor;
        while i < self.chars.len() && !is_word_char(self.chars[i]) {
            i += 1;
        }
        while i < self.chars.len() && is_word_char(self.chars[i]) {
            i += 1;
        }
        i
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Control characters would be dropped by the renderer, leaving the caret out
/// of step with the text, so they get a one-cell stand-in.
fn visible_char(c: char) -> char {
    match c {
        '\t' => '→',
        c if c.is_control() => '·',
        c => c,
    }
}

fn cell_width(c: char) -> usize {
    visible_char(c).width().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(input: &mut TextInput, code: KeyCode, modifiers: KeyModifiers) {
        assert!(input.handle_key(KeyEvent::new(code, modifiers)));
    }

    fn tap(input: &mut TextInput, code: KeyCode) {
        press(input, code, KeyModifiers::NONE);
    }

    #[test]
    fn test_edits_in_the_middle_of_the_text() {
        let mut t = TextInput::new("helo");
        tap(&mut t, KeyCode::Left);
        tap(&mut t, KeyCode::Char('l'));
        assert_eq!(t.text(), "hello");
        tap(&mut t, KeyCode::Home);
        tap(&mut t, KeyCode::Delete);
        tap(&mut t, KeyCode::Char('J'));
        assert_eq!(t.text(), "Jello");
        // Both ends are no-ops, not panics.
        tap(&mut t, KeyCode::Home);
        tap(&mut t, KeyCode::Backspace);
        tap(&mut t, KeyCode::Left);
        tap(&mut t, KeyCode::End);
        tap(&mut t, KeyCode::Delete);
        tap(&mut t, KeyCode::Right);
        assert_eq!(t.text(), "Jello");
    }

    #[test]
    fn test_word_and_line_deletion() {
        let mut t = TextInput::new("one two three");
        press(&mut t, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(t.text(), "one two ");
        press(&mut t, KeyCode::Left, KeyModifiers::CONTROL);
        press(&mut t, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(t.text(), "one ");
        press(&mut t, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(t.text(), "");
    }

    #[test]
    fn test_multibyte_text_is_edited_by_character() {
        let mut t = TextInput::new("héllo 世界");
        tap(&mut t, KeyCode::Backspace);
        assert_eq!(t.text(), "héllo 世");
        assert_eq!(t.caret(80), (0, 8));
    }

    #[test]
    fn test_wrapping_and_vertical_movement() {
        let mut t = TextInput::new("abcdefgh\nxy");
        t.set_wrap_width(5);
        assert_eq!(t.rows(5), vec!["abcde", "fgh", "xy"]);
        assert_eq!(t.caret(5), (2, 2));
        tap(&mut t, KeyCode::Up);
        assert_eq!(t.caret(5), (1, 2));
        tap(&mut t, KeyCode::Up);
        assert_eq!(t.caret(5), (0, 2));
        tap(&mut t, KeyCode::Up);
        assert_eq!(t.caret(5), (0, 0));
    }

    #[test]
    fn test_paste_keeps_line_breaks_and_drops_the_trailing_one() {
        let mut t = TextInput::new("[]");
        tap(&mut t, KeyCode::Left);
        t.insert_str("a\r\nb\r\n");
        assert_eq!(t.text(), "[a\nb]");
        press(&mut t, KeyCode::Enter, KeyModifiers::ALT);
        assert_eq!(t.text(), "[a\nb\n]");
    }
}
