//! Multi-line input editor state and display layout.

use unicode_width::UnicodeWidthChar;

#[derive(Clone, Debug, Default)]
pub struct EditorState {
    pub text: String,
    /// Byte index into `text`, always on a char boundary.
    pub cursor: usize,
    pub history: Vec<String>,
    pub history_pos: Option<usize>,
    pub draft: String,
    /// Suppress slash autocomplete after Esc until the input changes.
    pub slash_dismissed: bool,
}

impl EditorState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.cursor = self.text.len();
        self.history_pos = None;
        self.slash_dismissed = false;
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.history_pos = None;
        self.draft.clear();
        self.slash_dismissed = false;
    }

    pub fn take_text(&mut self) -> String {
        self.cursor = 0;
        self.history_pos = None;
        self.slash_dismissed = false;
        std::mem::take(&mut self.text)
    }

    /// Insert user text: normalize newlines, expand tabs, drop controls.
    pub fn insert(&mut self, input: &str) {
        let normalized = normalize_paste(input);
        if normalized.is_empty() {
            return;
        }
        self.text.insert_str(self.cursor, &normalized);
        self.cursor += normalized.len();
        self.history_pos = None;
        self.slash_dismissed = false;
    }

    pub fn insert_newline(&mut self) {
        self.text.insert(self.cursor, '\n');
        self.cursor += 1;
        self.history_pos = None;
        self.slash_dismissed = false;
    }

    pub fn insert_char(&mut self, c: char) {
        if c.is_control() && c != '\n' && c != '\t' {
            return;
        }
        let mut buf = [0u8; 4];
        let s = c.encode_utf8(&mut buf);
        self.insert(s);
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.prev_boundary(self.cursor);
        self.text.drain(prev..self.cursor);
        self.cursor = prev;
        self.history_pos = None;
        self.slash_dismissed = false;
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        let next = self.next_boundary(self.cursor);
        self.text.drain(self.cursor..next);
        self.slash_dismissed = false;
    }

    pub fn move_left(&mut self) {
        self.cursor = self.prev_boundary(self.cursor);
    }

    pub fn move_right(&mut self) {
        self.cursor = self.next_boundary(self.cursor);
    }

    pub fn move_word_left(&mut self) {
        let mut i = self.cursor;
        while i > 0 {
            let p = self.prev_boundary(i);
            if !self.text[p..i]
                .chars()
                .next()
                .map(|c| c.is_whitespace())
                .unwrap_or(true)
            {
                break;
            }
            i = p;
        }
        while i > 0 {
            let p = self.prev_boundary(i);
            let is_word = self.text[p..i]
                .chars()
                .next()
                .map(|c| c.is_alphanumeric() || c == '_')
                .unwrap_or(false);
            if !is_word {
                break;
            }
            i = p;
        }
        self.cursor = i;
    }

    pub fn move_word_right(&mut self) {
        let mut i = self.cursor;
        while i < self.text.len() {
            let n = self.next_boundary(i);
            let is_word = self.text[i..n]
                .chars()
                .next()
                .map(|c| c.is_alphanumeric() || c == '_')
                .unwrap_or(false);
            if !is_word {
                break;
            }
            i = n;
        }
        while i < self.text.len() {
            let n = self.next_boundary(i);
            if !self.text[i..n]
                .chars()
                .next()
                .map(|c| c.is_whitespace())
                .unwrap_or(false)
            {
                break;
            }
            i = n;
        }
        self.cursor = i;
    }

    pub fn move_home(&mut self) {
        self.cursor = self.line_start(self.cursor);
    }

    pub fn move_end(&mut self) {
        self.cursor = self.line_end(self.cursor);
    }

    /// Move up one visual line; returns false when already on the first line.
    pub fn move_up(&mut self) -> bool {
        let start = self.line_start(self.cursor);
        if start == 0 {
            return false;
        }
        let prev_end = start - 1; // newline char
        let prev_start = self.line_start(prev_end);
        let col = self.text[start..self.cursor].chars().count();
        self.cursor = self.byte_at_col(prev_start, prev_end, col);
        true
    }

    /// Move down one visual line; returns false when already on the last line.
    pub fn move_down(&mut self) -> bool {
        let end = self.line_end(self.cursor);
        if end >= self.text.len() {
            return false;
        }
        let start = self.line_start(self.cursor);
        let col = self.text[start..self.cursor].chars().count();
        let next_start = end + 1;
        let next_end = self.line_end(next_start);
        self.cursor = self.byte_at_col(next_start, next_end, col);
        true
    }

    pub fn kill_to_end(&mut self) {
        let end = self.line_end(self.cursor);
        self.text.drain(self.cursor..end);
        self.history_pos = None;
        self.slash_dismissed = false;
    }

    pub fn kill_to_start(&mut self) {
        let start = self.line_start(self.cursor);
        self.text.drain(start..self.cursor);
        self.cursor = start;
        self.history_pos = None;
        self.slash_dismissed = false;
    }

    pub fn delete_word_back(&mut self) {
        let old = self.cursor;
        self.move_word_left();
        self.text.drain(self.cursor..old);
        self.history_pos = None;
        self.slash_dismissed = false;
    }

    /// Browse history backwards when the editor is empty or already browsing.
    pub fn history_prev(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        if self.history_pos.is_none() {
            if !self.text.is_empty() {
                return false;
            }
            self.draft = self.text.clone();
            self.history_pos = Some(self.history.len());
        }
        let pos = self.history_pos.unwrap();
        if pos == 0 {
            return false;
        }
        let new_pos = pos - 1;
        self.history_pos = Some(new_pos);
        self.text = self.history[new_pos].clone();
        self.cursor = self.text.len();
        self.slash_dismissed = true;
        true
    }

    pub fn history_next(&mut self) -> bool {
        let Some(pos) = self.history_pos else {
            return false;
        };
        if pos + 1 >= self.history.len() {
            self.history_pos = None;
            self.text = std::mem::take(&mut self.draft);
            self.cursor = self.text.len();
            return true;
        }
        self.history_pos = Some(pos + 1);
        self.text = self.history[pos + 1].clone();
        self.cursor = self.text.len();
        self.slash_dismissed = true;
        true
    }

    pub fn push_history(&mut self, text: &str, max: usize) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().map(|s| s.as_str()) == Some(trimmed) {
            return;
        }
        self.history.push(trimmed.to_string());
        if self.history.len() > max {
            let overflow = self.history.len() - max;
            self.history.drain(0..overflow);
        }
        self.history_pos = None;
        self.draft.clear();
    }

    fn prev_boundary(&self, idx: usize) -> usize {
        if idx == 0 {
            return 0;
        }
        let mut i = idx - 1;
        while i > 0 && !self.text.is_char_boundary(i) {
            i -= 1;
        }
        i
    }

    fn next_boundary(&self, idx: usize) -> usize {
        if idx >= self.text.len() {
            return self.text.len();
        }
        let mut i = idx + 1;
        while i < self.text.len() && !self.text.is_char_boundary(i) {
            i += 1;
        }
        i.min(self.text.len())
    }

    pub fn line_start(&self, idx: usize) -> usize {
        self.text[..idx].rfind('\n').map(|p| p + 1).unwrap_or(0)
    }

    pub fn line_end(&self, idx: usize) -> usize {
        self.text[idx..]
            .find('\n')
            .map(|p| idx + p)
            .unwrap_or(self.text.len())
    }

    fn byte_at_col(&self, start: usize, end: usize, col: usize) -> usize {
        let mut idx = start;
        for _ in 0..col {
            if idx >= end {
                break;
            }
            let mut n = idx + 1;
            while n < end && !self.text.is_char_boundary(n) {
                n += 1;
            }
            idx = n;
        }
        idx
    }
}

fn normalize_paste(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' => out.push('\n'),
            '\t' => out.push_str("  "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Visual layout for rendering the editor: hard-wrapped lines (by display
/// width) and the cursor position as (row index, column in cells).
pub fn layout_editor(text: &str, width: usize) -> (Vec<String>, (usize, usize)) {
    let _width = width.max(1);
    let lines: Vec<String> = Vec::new();
    let cursor_pos = (0usize, 0usize);
    // We need byte cursor, so callers use `layout_editor_with_cursor`.
    let _ = text;
    (lines, cursor_pos)
}

/// Layout with cursor at a byte index.
pub fn layout_editor_with_cursor(
    text: &str,
    cursor: usize,
    width: usize,
) -> (Vec<String>, (usize, usize)) {
    let width = width.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut cursor_pos = (0usize, 0usize);
    let mut cur = String::new();
    let mut cur_w = 0usize;
    let mut cursor_set = false;
    let mut cursor = cursor.min(text.len());
    while cursor > 0 && !text.is_char_boundary(cursor) {
        cursor -= 1;
    }
    let mut byte_idx = 0usize;

    let flush = |lines: &mut Vec<String>, cur: &mut String, cur_w: &mut usize| {
        lines.push(std::mem::take(cur));
        *cur_w = 0;
    };

    for ch in text.chars() {
        if byte_idx == cursor && !cursor_set {
            cursor_pos = (lines.len(), cur_w);
            cursor_set = true;
        }
        if ch == '\n' {
            flush(&mut lines, &mut cur, &mut cur_w);
            byte_idx += 1;
            continue;
        }
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if cur_w + cw > width && cur_w > 0 {
            flush(&mut lines, &mut cur, &mut cur_w);
        }
        cur.push(ch);
        cur_w += cw;
        byte_idx += ch.len_utf8();
    }
    if !cursor_set {
        cursor_pos = (lines.len(), cur_w);
    }
    lines.push(cur);
    (lines, cursor_pos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_navigation_and_kills() {
        let mut e = EditorState::new();
        e.set_text("hello world\nsecond line");
        e.move_home();
        assert_eq!(&e.text[e.cursor..], "second line");
        e.move_up();
        assert_eq!(e.cursor, 0);
        e.move_right();
        assert_eq!(&e.text[..e.cursor], "h");
        e.move_word_right();
        assert_eq!(&e.text[..e.cursor], "hello ");

        e.set_text("hello world\nsecond line");
        e.kill_to_start();
        assert_eq!(e.text, "hello world\n");
        e.backspace();
        assert_eq!(e.text, "hello world");
        e.move_word_left();
        assert_eq!(&e.text[e.cursor..], "world");
        e.delete_word_back();
        assert_eq!(e.text, "world");
        e.insert_char('!');
        assert_eq!(e.text, "!world");
        e.move_end();
        e.insert_char('?');
        assert_eq!(e.text, "!world?");
        e.kill_to_end();
        assert_eq!(e.text, "!world?");
        e.move_home();
        e.kill_to_end();
        assert_eq!(e.text, "");
    }

    #[test]
    fn insert_normalizes_paste() {
        let mut e = EditorState::new();
        e.insert("a\r\nb\tc\x07");
        assert_eq!(e.text, "a\nb  c");
        e.insert_char('\n');
        assert_eq!(e.text, "a\nb  c\n");
    }

    #[test]
    fn history_browse_preserves_draft() {
        let mut e = EditorState::new();
        e.push_history("first", 10);
        e.push_history("second", 10);
        e.set_text("typed draft");
        assert!(!e.history_prev()); // non-empty editor does not browse
        e.clear();
        assert!(e.history_prev());
        assert_eq!(e.text, "second");
        assert!(e.history_prev());
        assert_eq!(e.text, "first");
        assert!(!e.history_prev());
        assert!(e.history_next());
        assert_eq!(e.text, "second");
        assert!(e.history_next());
        assert_eq!(e.text, "");
        assert_eq!(e.history_pos, None);
    }

    #[test]
    fn editor_layout_maps_cursor_across_wrap_and_newlines() {
        let text = "abcdefg\n你好好";
        // width 4: "abcd" / "efg" / "你" + "好" (2+2=4) / "好"
        let (lines, pos) = layout_editor_with_cursor(text, text.len(), 4); // end of text
        assert_eq!(lines, vec!["abcd", "efg", "你好", "好"]);
        assert_eq!(pos, (3, 2));
        let (_, pos_after_one) = layout_editor_with_cursor(text, 8 + 3, 4);
        assert_eq!(pos_after_one, (2, 2));
        let (_, pos_mid_char) = layout_editor_with_cursor(text, 9, 4); // clamped to boundary
        assert_eq!(pos_mid_char, (2, 0));
        let (_, pos2) = layout_editor_with_cursor("abcdef", 2, 4);
        assert_eq!(pos2, (0, 2));
        let (_, pos3) = layout_editor_with_cursor("abcde", 5, 4);
        assert_eq!(pos3, (1, 1));
    }
}
