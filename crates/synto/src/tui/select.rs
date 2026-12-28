//! Selecting text in the screen pane with the mouse. The dashboard captures
//! the mouse, so the terminal can't do it.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

/// A cell of the captured screen: line, then column. Independent of
/// scrolling, so a selection stays on its text.
pub type Pos = (usize, usize);

/// The cells between two positions in reading order, both included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    anchor: Pos,
    head: Pos,
    /// The mouse moved since the press; a plain click selects nothing.
    dragged: bool,
}

impl Selection {
    pub fn new(at: Pos) -> Self {
        Selection {
            anchor: at,
            head: at,
            dragged: false,
        }
    }

    pub fn extend(&mut self, to: Pos) {
        self.head = to;
        self.dragged = true;
    }

    /// First and last selected column of `line`, if any of it is selected.
    fn columns(&self, line: usize) -> Option<(usize, usize)> {
        let start = self.anchor.min(self.head);
        let end = self.anchor.max(self.head);
        if !self.dragged || line < start.0 || line > end.0 {
            return None;
        }
        let from = if line == start.0 { start.1 } else { 0 };
        let to = if line == end.0 { end.1 } else { usize::MAX };
        Some((from, to))
    }

    /// The selected part of `screen`, without the padding at line ends.
    pub fn text(&self, screen: &str) -> String {
        let lines: Vec<&str> = screen
            .lines()
            .enumerate()
            .filter_map(|(i, line)| {
                let (from, to) = self.columns(i)?;
                Some(split(line, from, to).1.trim_end())
            })
            .collect();
        lines.join("\n")
    }

    /// `text`, line number `line` of the screen, with its selected part
    /// highlighted.
    pub fn highlight<'t>(&self, line: usize, text: &'t str) -> Line<'t> {
        let Some((from, to)) = self.columns(line) else {
            return Line::raw(text);
        };
        let (before, selected, after) = split(text, from, to);
        Line::from(vec![
            Span::raw(before),
            Span::styled(selected, Style::new().add_modifier(Modifier::REVERSED)),
            Span::raw(after),
        ])
    }
}

/// Splits `line` around the characters on columns `from..=to`. A wide
/// character belongs to the selection if any of its columns does.
fn split(line: &str, from: usize, to: usize) -> (&str, &str, &str) {
    let mut start = line.len();
    let mut end = line.len();
    let mut column = 0;
    for grapheme in Span::raw(line).styled_graphemes(Style::new()) {
        // Not a running total: ratatui skips control characters.
        let offset = grapheme.symbol.as_ptr() as usize - line.as_ptr() as usize;
        let next = column + Span::raw(grapheme.symbol).width();
        if start == line.len() && next > from {
            start = offset;
        }
        if column > to {
            end = offset;
            break;
        }
        column = next;
    }
    let start = start.min(end);
    (&line[..start], &line[start..end], &line[end..])
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: &str = "first line   \nsecond\n\n日本語 text";

    fn select(anchor: Pos, head: Pos) -> String {
        let mut selection = Selection::new(anchor);
        selection.extend(head);
        selection.text(SCREEN)
    }

    #[test]
    fn selects_in_reading_order_either_way() {
        assert_eq!(select((0, 0), (0, 4)), "first");
        assert_eq!(select((0, 6), (1, 2)), "line\nsec");
        assert_eq!(select((1, 2), (0, 6)), "line\nsec");
        assert_eq!(select((1, 0), (3, usize::MAX)), "second\n\n日本語 text");
    }

    #[test]
    fn past_the_end_of_a_line_is_empty() {
        assert_eq!(select((1, 20), (1, 30)), "");
        assert_eq!(select((2, 0), (2, 5)), "");
    }

    #[test]
    fn wide_characters_are_selected_whole() {
        assert_eq!(select((3, 3), (3, 3)), "本");
        assert_eq!(select((3, 2), (3, 4)), "本語");
        assert_eq!(select((3, 7), (3, 10)), "text");
    }

    #[test]
    fn control_characters_take_no_column() {
        assert_eq!(split("\u{7}é\u{7}bc", 1, 1), ("\u{7}é\u{7}", "b", "c"));
    }

    #[test]
    fn a_click_selects_nothing() {
        assert_eq!(Selection::new((0, 3)).text(SCREEN), "");
    }

    #[test]
    fn highlighting_keeps_the_text() {
        let mut selection = Selection::new((3, 2));
        selection.extend((3, 3));
        let line = selection.highlight(3, "日本語 text");
        let parts: Vec<&str> = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(parts, ["日", "本", "語 text"]);
    }
}
