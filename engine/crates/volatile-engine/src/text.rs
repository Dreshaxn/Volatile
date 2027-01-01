/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

//! Conversion between the byte offsets of the parser and the UTF-16 positions of the editor.

use std::ops::Range;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Position {
    /// Zero-based line.
    pub line: usize,
    /// Zero-based column in UTF-16 code units.
    pub character: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextRange {
    pub start: Position,
    pub end: Position,
}

/// Byte offsets at which the lines of one exact text start.
#[derive(Debug, Clone)]
pub struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut starts = vec![0];
        for (offset, byte) in bytes.iter().enumerate() {
            // `\r\n` ends one line, and the editor also treats a lone `\r` as a line break.
            if *byte == b'\n' || (*byte == b'\r' && bytes.get(offset + 1) != Some(&b'\n')) {
                starts.push(offset + 1);
            }
        }
        Self { starts }
    }

    pub fn position(&self, text: &str, offset: usize) -> Position {
        let offset = offset.min(text.len());
        let line = self.starts.partition_point(|start| *start <= offset) - 1;
        Position {
            line,
            character: text[self.starts[line]..offset].encode_utf16().count(),
        }
    }

    pub fn range(&self, text: &str, bytes: &Range<usize>) -> TextRange {
        TextRange {
            start: self.position(text, bytes.start),
            end: self.position(text, bytes.end),
        }
    }

    /// The byte offset of a position. A column past the end of its line is clamped to the line, as
    /// the editor does. A column inside a surrogate pair is an error, because no byte matches it.
    pub fn offset(&self, text: &str, position: Position) -> Option<usize> {
        let start = *self.starts.get(position.line)?;
        let end = self
            .starts
            .get(position.line + 1)
            .copied()
            .unwrap_or(text.len());
        let line = text[start..end].trim_end_matches(['\r', '\n']);
        let mut units = 0;
        for (index, character) in line.char_indices() {
            if units == position.character {
                return Some(start + index);
            }
            units += character.len_utf16();
            if units > position.character {
                return None;
            }
        }
        Some(start + line.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_utf16_columns_and_windows_line_endings() {
        let text = "a = '😀'; b\r\nsecond\r\n";
        let lines = LineIndex::new(text);
        let b = text.find("; b").unwrap() + 2;
        assert_eq!(
            lines.position(text, b),
            Position {
                line: 0,
                character: 10
            }
        );
        assert_eq!(
            lines.offset(
                text,
                Position {
                    line: 0,
                    character: 10
                }
            ),
            Some(b)
        );
        // Column 6 falls between the two halves of the emoji.
        assert_eq!(
            lines.offset(
                text,
                Position {
                    line: 0,
                    character: 6
                }
            ),
            None
        );
        let clamped = lines
            .offset(
                text,
                Position {
                    line: 1,
                    character: 99,
                },
            )
            .unwrap();
        assert_eq!(&text[clamped..], "\r\n");
        assert_eq!(
            lines.offset(
                text,
                Position {
                    line: 9,
                    character: 0
                }
            ),
            None
        );
    }
}
