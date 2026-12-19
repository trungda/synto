use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// A single-line text field with a cursor and readline-style keys. Pasted
/// newlines are kept, so multi-line messages can be sent; they render as `⏎`.
#[derive(Debug, Clone, Default)]
pub struct Input {
    pub value: String,
    /// Byte offset of the cursor in `value`, on a char boundary.
    cursor: usize,
}

impl Input {
    /// A field holding `value`, with the cursor at its end.
    pub fn with(value: impl Into<String>) -> Self {
        let value = value.into();
        Input {
            cursor: value.len(),
            value,
        }
    }

    /// Applies an editing key; returns `false` for keys it doesn't handle.
    ///
    /// Moves: ←/→ (Ctrl-B/F), word ←/→ (Alt or Ctrl, or Alt-B/F as iTerm's
    /// Option-arrows send), Home/End (Ctrl-A/E). Deletes: Backspace, Delete
    /// (Ctrl-D), word before (Ctrl-W, Alt-Backspace), to start (Ctrl-U), to
    /// end (Ctrl-K).
    pub fn edit(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        self.cursor = self.clamped();
        match key.code {
            KeyCode::Left if ctrl || alt => self.cursor = self.word_start(),
            KeyCode::Right if ctrl || alt => self.cursor = self.word_end(),
            KeyCode::Char('b') if alt => self.cursor = self.word_start(),
            KeyCode::Char('f') if alt => self.cursor = self.word_end(),
            KeyCode::Left => self.cursor = self.prev(),
            KeyCode::Right => self.cursor = self.next(),
            KeyCode::Char('b') if ctrl => self.cursor = self.prev(),
            KeyCode::Char('f') if ctrl => self.cursor = self.next(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.value.len(),
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.value.len(),
            KeyCode::Char('u') if ctrl => self.delete(0, self.cursor),
            KeyCode::Char('k') if ctrl => self.delete(self.cursor, self.value.len()),
            KeyCode::Char('w') if ctrl => self.delete(self.word_start(), self.cursor),
            KeyCode::Backspace if alt => self.delete(self.word_start(), self.cursor),
            KeyCode::Backspace => self.delete(self.prev(), self.cursor),
            KeyCode::Delete => self.delete(self.cursor, self.next()),
            KeyCode::Char('d') if ctrl => self.delete(self.cursor, self.next()),
            KeyCode::Char(c) if !ctrl && !alt => self.insert(&c.to_string()),
            _ => return false,
        }
        true
    }

    pub fn paste(&mut self, text: &str) {
        self.cursor = self.clamped();
        self.insert(&text.replace("\r\n", "\n").replace('\r', "\n"));
    }

    /// The text before the cursor, the character under it (`None` at the
    /// end), and the text after it, with newlines shown as `⏎`.
    pub fn display(&self) -> (String, Option<String>, String) {
        let show = |text: &str| text.replace('\n', "⏎");
        let cursor = self.clamped();
        let (before, rest) = self.value.split_at(cursor);
        let mut chars = rest.chars();
        let at = chars.next().map(|c| show(&c.to_string()));
        (show(before), at, show(chars.as_str()))
    }

    fn insert(&mut self, text: &str) {
        self.value.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    fn delete(&mut self, from: usize, to: usize) {
        self.value.replace_range(from..to, "");
        self.cursor = from;
    }

    /// The cursor, kept valid even if `value` was replaced from outside.
    fn clamped(&self) -> usize {
        let mut cursor = self.cursor.min(self.value.len());
        while !self.value.is_char_boundary(cursor) {
            cursor -= 1;
        }
        cursor
    }

    fn prev(&self) -> usize {
        self.value[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next(&self) -> usize {
        self.value[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |c| self.cursor + c.len_utf8())
    }

    /// Start of the word before the cursor (skipping whitespace first).
    fn word_start(&self) -> usize {
        let before = self.value[..self.cursor].trim_end();
        before.rfind(char::is_whitespace).map_or(0, |i| {
            i + before[i..].chars().next().map_or(1, char::len_utf8)
        })
    }

    /// End of the word after the cursor (skipping whitespace first).
    fn word_end(&self) -> usize {
        let after = &self.value[self.cursor..];
        let skipped = after.len() - after.trim_start().len();
        let word = &after[skipped..];
        let end = word.find(char::is_whitespace).unwrap_or(word.len());
        self.cursor + skipped + end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn press(input: &mut Input, code: KeyCode) {
        assert!(input.edit(key(code, KeyModifiers::NONE)));
    }

    fn typed(input: &mut Input, text: &str) {
        for c in text.chars() {
            press(input, KeyCode::Char(c));
        }
    }

    #[test]
    fn edits() {
        let mut input = Input::default();
        typed(&mut input, "hello big world");
        input.edit(key(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(input.value, "hello big ");
        press(&mut input, KeyCode::Backspace);
        assert_eq!(input.value, "hello big");
        input.paste("\r\nline2");
        assert_eq!(input.display().0, "hello big⏎line2");
        input.edit(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(input.value.is_empty());
        assert!(!input.edit(key(KeyCode::Enter, KeyModifiers::NONE)));
    }

    #[test]
    fn cursor_moves_and_edits_in_place() {
        let mut input = Input::with("review the rfc");
        for _ in 0..3 {
            press(&mut input, KeyCode::Left);
        }
        typed(&mut input, "new ");
        assert_eq!(input.value, "review the new rfc");
        assert_eq!(
            input.display(),
            (
                "review the new ".to_owned(),
                Some("r".to_owned()),
                "fc".to_owned()
            )
        );

        // Word moves: Alt-← (and iTerm's Option-← as Alt-B), Alt-→.
        input.edit(key(KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(input.display().0, "review the ");
        input.edit(key(KeyCode::Char('b'), KeyModifiers::ALT));
        assert_eq!(input.display().0, "review ");
        input.edit(key(KeyCode::Right, KeyModifiers::ALT));
        assert_eq!(input.display().0, "review the");

        // Ctrl-K cuts to the end; Delete removes under the cursor.
        input.edit(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(input.value, "review the");
        press(&mut input, KeyCode::Home);
        press(&mut input, KeyCode::Delete);
        assert_eq!(input.value, "eview the");
        press(&mut input, KeyCode::End);
        assert_eq!(
            input.display(),
            ("eview the".to_owned(), None, String::new())
        );
    }

    #[test]
    fn cursor_respects_multibyte_chars() {
        let mut input = Input::with("añb");
        press(&mut input, KeyCode::Left);
        press(&mut input, KeyCode::Left);
        press(&mut input, KeyCode::Backspace);
        assert_eq!(input.value, "ñb");
        input.paste("é\n");
        assert_eq!(
            input.display(),
            ("é⏎".to_owned(), Some("ñ".to_owned()), "b".to_owned())
        );
        // Replacing the value from outside never leaves a broken cursor.
        input.value = "x".to_owned();
        assert_eq!(input.display(), ("x".to_owned(), None, String::new()));
    }
}
