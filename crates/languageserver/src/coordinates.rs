use ropey::Rope;
use tower_lsp_server::ls_types::{Position, Range, TextDocumentContentChangeEvent};

/// Converts a UTF-8 byte offset to a zero-based LSP UTF-16 position.
pub fn byte_position(text: &Rope, offset: usize) -> (u32, u32) {
    let offset = offset.min(text.len_bytes());
    let line = text.byte_to_line(offset);
    let index = text.byte_to_char(offset);
    let column = text
        .slice(text.line_to_char(line)..index)
        .chars()
        .take_while(|c| !matches!(c, '\r' | '\n'))
        .map(char::len_utf16)
        .sum::<usize>();
    (line as u32, column as u32)
}

/// Converts a UTF-8 byte span `(offset, length)` to an LSP `Range`.
pub fn byte_range(rope: &Rope, offset: usize, length: usize) -> Range {
    let (line, column) = byte_position(rope, offset);
    let (end_line, end_column) = byte_position(rope, offset.saturating_add(length));
    Range::new(
        Position::new(line, column),
        Position::new(end_line, end_column),
    )
}

/// Counts scalar characters before `utf16_col` on `line` (clamped before `\r`/`\n`).
fn utf16_to_scalar_offset(text: &Rope, line: usize, utf16_col: usize) -> Option<usize> {
    let line = text.get_line(line)?;
    let mut units = 0;
    let mut scalars = 0;
    for c in line.chars().take_while(|c| !matches!(c, '\r' | '\n')) {
        if units + c.len_utf16() > utf16_col {
            break;
        }
        units += c.len_utf16();
        scalars += 1;
    }
    Some(scalars)
}

/// Converts a zero-based LSP UTF-16 position to a char index in `text`.
/// Out-of-range lines/columns clamp to the end of the line/document.
pub fn position_to_char(text: &Rope, position: Position) -> usize {
    let line_idx = position.line as usize;
    let Some(scalars) = utf16_to_scalar_offset(text, line_idx, position.character as usize) else {
        return text.len_chars();
    };
    text.line_to_char(line_idx) + scalars
}

/// Converts a zero-based LSP UTF-16 position to a UTF-8 byte offset in `text`.
pub fn position_to_byte(text: &Rope, position: Position) -> usize {
    text.char_to_byte(position_to_char(text, position))
}

/// Applies LSP `TextDocumentContentChangeEvent` updates onto `rope`.
pub fn apply_content_changes(rope: &mut Rope, changes: &[TextDocumentContentChangeEvent]) {
    for change in changes {
        if let Some(range) = change.range {
            let start = position_to_char(rope, range.start);
            let end = position_to_char(rope, range.end).max(start);
            rope.remove(start..end);
            rope.insert(start, &change.text);
        } else {
            *rope = Rope::from_str(&change.text);
        }
    }
}

/// Converts an LSP UTF-16 column to a one-based parser scalar column.
/// Out-of-line columns clamp to the line end; split surrogate pairs clamp back.
pub fn parser_column(text: &Rope, line: usize, column: usize) -> usize {
    utf16_to_scalar_offset(text, line, column).map_or(1, |scalars| scalars + 1)
}

/// Converts a one-based scalar column to an LSP UTF-16 column.
pub fn utf16_column(text: &str, column: usize) -> u32 {
    text.chars()
        .take(column.saturating_sub(1))
        .take_while(|c| !matches!(c, '\r' | '\n'))
        .map(char::len_utf16)
        .sum::<usize>() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn astral_prefix_round_trips() {
        let text = Rope::from_str("a😀é\n");
        assert_eq!(byte_position(&text, 7), (0, 4));
        assert_eq!(parser_column(&text, 0, 4), 4);
        assert_eq!(utf16_column("a😀é", 4), 4);
        assert_eq!(position_to_byte(&text, Position::new(0, 4)), 7);
    }
    #[test]
    fn split_surrogate_clamps_back() {
        assert_eq!(parser_column(&Rope::from_str("😀x"), 0, 1), 1);
    }
    #[test]
    fn incremental_changes_patch_rope_across_utf16_and_lines() {
        let mut rope = Rope::from_str("/* 🦀 */ var a: logic;\nlet b = a;\n");
        apply_content_changes(
            &mut rope,
            &[
                TextDocumentContentChangeEvent {
                    range: Some(Range::new(Position::new(0, 13), Position::new(0, 14))),
                    range_length: None,
                    text: "signal".to_string(),
                },
                TextDocumentContentChangeEvent {
                    range: Some(Range::new(Position::new(1, 8), Position::new(1, 9))),
                    range_length: None,
                    text: "signal".to_string(),
                },
            ],
        );
        assert_eq!(
            rope.to_string(),
            "/* 🦀 */ var signal: logic;\nlet b = signal;\n"
        );
    }
}
