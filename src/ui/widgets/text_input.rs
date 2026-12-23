//! Editable text buffer with a real caret: insertion and deletion anywhere,
//! word jumps, multi-line values and soft wrapping. Holds state only; the
//! owning modal decides how the wrapped rows are painted. Reads as a `&str`,
//! so a field can switch from `String` without touching its readers.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use unicode_width::UnicodeWidthChar;

/// Assumed wrap width until the first draw reports the real one.
const DEFAULT_WRAP_WIDTH: usize = 80;

#[derive(Clone, Debug)]
pub struct TextInput {
    chars: Vec<char>,
    /// `chars` as a string, kept in step by every mutation.
    text: String,
    /// Caret position as an index into `chars` (0..=len).
    cursor: usize,
    /// Cells per row at the last draw, so Up/Down follow the rows on screen.
    wrap_width: usize,
}

impl Default for TextInput {
    fn default() -> Self {
        Self::new("")
    }
}

impl From<String> for TextInput {
    fn from(text: String) -> Self {
        Self::new(&text)
    }
}

impl std::ops::Deref for TextInput {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

impl std::fmt::Display for TextInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl TextInput {
    /// Start editing `text`, caret at the end.
    pub fn new(text: &str) -> Self {
        let chars: Vec<char> = text.chars().collect();
        Self {
            cursor: chars.len(),
            chars,
            text: text.to_string(),
            wrap_width: DEFAULT_WRAP_WIDTH,
        }
    }

    pub fn text(&self) -> String {
        self.text.clone()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// The text on either side of the caret.
    pub fn split_at_caret(&self) -> (String, String) {
        let (before, after) = self.chars.split_at(self.cursor);
        (before.iter().collect(), after.iter().collect())
    }

    /// Same caret over a row of bullets, for painting a secret.
    pub fn masked(&self) -> Self {
        let mut masked = Self::new(&"•".repeat(self.chars.len()));
        masked.cursor = self.cursor;
        masked
    }

    /// The value on one line with the caret highlighted, scrolled so the
    /// caret stays inside `width` cells.
    pub fn line_spans(&self, width: usize, style: Style) -> Vec<Span<'static>> {
        let caret = self.chars.get(self.cursor).map_or(' ', |&c| visible_char(c));
        let mut used = caret.width().unwrap_or(1).max(1);
        let mut start = self.cursor;
        while start > 0 && used + cell_width(self.chars[start - 1]) <= width {
            start -= 1;
            used += cell_width(self.chars[start]);
        }
        let mut end = (self.cursor + 1).min(self.chars.len());
        while end < self.chars.len() && used + cell_width(self.chars[end]) <= width {
            used += cell_width(self.chars[end]);
            end += 1;
        }
        let text = |range: &[char]| range.iter().map(|&c| visible_char(c)).collect::<String>();
        vec![
            Span::styled(text(&self.chars[start..self.cursor]), style),
            Span::styled(caret.to_string(), style.add_modifier(Modifier::REVERSED)),
            Span::styled(
                text(self.chars.get(self.cursor + 1..end).unwrap_or_default()),
                style,
            ),
        ]
    }

    /// [`Self::handle_key`] for a single-line field: Up, Down and Enter are
    /// left to the form around it.
    pub fn edit_line(&mut self, key: KeyEvent) -> bool {
        !matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::Enter) && self.handle_key(key)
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
        self.text = self.chars.iter().collect();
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
        self.text = self.chars.iter().collect();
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
    fn test_line_spans_keep_the_caret_in_view() {
        let shown = |t: &TextInput| {
            t.line_spans(5, Style::default())
                .iter()
                .map(|s| s.content.to_string())
                .collect::<Vec<_>>()
        };
        let mut t = TextInput::new("abcdefgh");
        assert_eq!(shown(&t), ["efgh", " ", ""]);
        tap(&mut t, KeyCode::Home);
        assert_eq!(shown(&t), ["", "a", "bcde"]);
        assert_eq!(shown(&t.masked()), ["", "•", "••••"]);
        // Up/Down/Enter belong to the surrounding form.
        assert!(!t.edit_line(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
        assert_eq!(&*t, "abcdefgh");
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
