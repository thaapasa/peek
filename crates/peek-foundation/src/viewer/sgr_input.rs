//! Styled-text input adapter. Parses untrusted controls before sanitizing
//! printable text, then regenerates only supported SGR. The line source
//! snapshots this small state for random access; no styled document cache
//! or temporary output file is needed.

use peek_io::lines::LineTransform;
use peek_theme::{InputStyle, StyleMode};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Default)]
pub struct SgrDecoder {
    state: State,
    style: InputStyle,
}

#[derive(Clone, Default)]
enum State {
    #[default]
    Text,
    Escape,
    Intermediate,
    Csi(String, bool),
    ControlString {
        osc: bool,
        escape: bool,
    },
}

impl LineTransform for SgrDecoder {
    fn clone_state(&self) -> Box<dyn LineTransform> {
        Box::new(self.clone())
    }

    fn decode(&mut self, line: &str, styled: bool) -> String {
        self.render(
            line,
            if styled {
                StyleMode::TrueColor
            } else {
                StyleMode::Plain
            },
        )
    }
}

impl SgrDecoder {
    /// Re-encode a canonical styled line for the selected output budget.
    pub(crate) fn restyle(line: &str, mode: StyleMode) -> String {
        match mode {
            StyleMode::TrueColor => line.to_owned(),
            StyleMode::Plain => peek_theme::strip_ansi(line),
            _ => Self::default().render(line, mode),
        }
    }

    fn render(&mut self, line: &str, mode: StyleMode) -> String {
        let mut out = String::with_capacity(line.len());
        let mut emitted = InputStyle::default();
        let overstrikes = line.contains('\x08');
        let mut cells: Vec<(String, InputStyle)> = Vec::new();
        let mut cursor = 0usize;
        let mut text = String::new();
        // Runs are split only at controls, so combining and joined Unicode
        // characters remain graphemes when interpreting legacy overstrikes.
        for c in line.chars().chain(std::iter::once('\n')) {
            if matches!(self.state, State::Text) && c != '\x1b' && c != '\n' && !c.is_control() {
                text.push(c);
                continue;
            }
            if !text.is_empty() {
                let clean = peek_io::sanitize_terminal_controls(&text);
                if overstrikes {
                    for glyph in clean.graphemes(true) {
                        if let Some((old, old_style)) = cells.get_mut(cursor) {
                            let bold = old == glyph && glyph != "_";
                            let underline = old == "_" || glyph == "_";
                            if glyph != "_" || old == "_" {
                                *old = glyph.to_owned();
                            }
                            let mut style = self.style;
                            style.overstrike(*old_style, bold, underline);
                            *old_style = style;
                        } else {
                            cells.push((glyph.to_owned(), self.style));
                        }
                        cursor += 1;
                    }
                } else {
                    emit(&mut out, &clean, self.style, &mut emitted, mode);
                }
                text.clear();
            }
            let state = std::mem::take(&mut self.state);
            self.state = match state {
                State::Text => match c {
                    '\x1b' => State::Escape,
                    '\u{9b}' => State::Csi(String::new(), false),
                    '\u{9d}' => State::ControlString {
                        osc: true,
                        escape: false,
                    },
                    '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => State::ControlString {
                        osc: false,
                        escape: false,
                    },
                    '\x08' if overstrikes => {
                        cursor = cursor.saturating_sub(1);
                        State::Text
                    }
                    '\t' => {
                        if overstrikes {
                            cells.push(("\t".into(), self.style));
                            cursor = cells.len();
                        } else {
                            emit(&mut out, "\t", self.style, &mut emitted, mode);
                        }
                        State::Text
                    }
                    '\n' => State::Text,
                    _ => {
                        let raw = c.to_string();
                        let clean = peek_io::sanitize_terminal_controls(&raw);
                        if overstrikes {
                            cells.push((clean.into_owned(), self.style));
                            cursor = cells.len();
                        } else {
                            emit(&mut out, &clean, self.style, &mut emitted, mode);
                        }
                        State::Text
                    }
                },
                State::Escape => match c {
                    '[' => State::Csi(String::new(), false),
                    ']' => State::ControlString {
                        osc: true,
                        escape: false,
                    },
                    'P' | 'X' | '^' | '_' => State::ControlString {
                        osc: false,
                        escape: false,
                    },
                    '\x1b' => State::Escape,
                    '\x20'..='\x2f' => State::Intermediate,
                    _ => State::Text,
                },
                State::Intermediate => {
                    if ('\x20'..='\x2f').contains(&c) {
                        State::Intermediate
                    } else {
                        State::Text
                    }
                }
                State::Csi(mut body, mut invalid) => {
                    if ('\x40'..='\x7e').contains(&c) {
                        if c == 'm' && !invalid {
                            self.style.apply(&body);
                        }
                        State::Text
                    } else if c == '\x1b' {
                        State::Escape
                    } else if c == '\n' {
                        State::Text
                    } else {
                        if body.len() < 128 && (c.is_ascii_digit() || c == ';' || c == ':') {
                            body.push(c);
                        } else {
                            invalid = true;
                        }
                        State::Csi(body, invalid)
                    }
                }
                State::ControlString { osc, escape } => {
                    if (osc && c == '\x07') || c == '\u{9c}' || (escape && c == '\\') {
                        State::Text
                    } else {
                        State::ControlString {
                            osc,
                            escape: c == '\x1b',
                        }
                    }
                }
            };
        }
        if overstrikes {
            for (glyph, style) in cells {
                emit(&mut out, &glyph, style, &mut emitted, mode);
            }
        }
        if emitted != InputStyle::default() {
            out.push_str(mode.reset());
        }
        expand_terminal_tabs(out)
    }
}

fn expand_terminal_tabs(text: String) -> String {
    if !text.contains('\t') {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut col = 0;
    for token in peek_theme::scan(&text) {
        match token {
            peek_theme::Sgr::Esc(esc) => out.push_str(esc),
            peek_theme::Sgr::Text(run) => {
                for part in run.split_inclusive('\t') {
                    let body = part.strip_suffix('\t').unwrap_or(part);
                    out.push_str(body);
                    col += unicode_width::UnicodeWidthStr::width(body);
                    if part.ends_with('\t') {
                        let spaces = 8 - col % 8;
                        out.extend(std::iter::repeat_n(' ', spaces));
                        col += spaces;
                    }
                }
            }
        }
    }
    out
}

fn emit(
    out: &mut String,
    text: &str,
    style: InputStyle,
    emitted: &mut InputStyle,
    mode: StyleMode,
) {
    if style != *emitted {
        out.push_str(mode.reset());
        style.write(out, mode);
        *emitted = style;
    }
    out.push_str(text);
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use peek_io::{InputSource, LineSource};
    use peek_theme::{Attr, strip_ansi};

    use super::*;
    use crate::viewer::ui::{slice_styled_h, wrap_styled};

    fn lines(text: &str) -> LineSource {
        LineSource::open_transformed(
            &InputSource::stdin(Bytes::copy_from_slice(text.as_bytes())),
            Box::new(SgrDecoder::default()),
        )
        .unwrap()
    }

    #[test]
    fn man_styles_and_legacy_overstrikes() {
        let source =
            lines("\x1b[4mMAN\x1b[24m(1)\n\x1b[1mNAME\x1b[0m\nA\x08A _\x08x _\x08A\x08A\n");
        assert_eq!(source.window(0..3).unwrap(), ["MAN(1)", "NAME", "A x A"]);
        let styled = source.styled_window(0..3).unwrap();
        assert!(styled[0].contains(Attr::Underline.open()));
        assert!(styled[1].contains(Attr::Bold.open()));
        assert!(styled[2].contains(Attr::Bold.open()));
        assert!(styled[2].contains(Attr::Underline.open()));
        assert!(
            styled
                .iter()
                .all(|s| s.ends_with(peek_theme::RESET_ALL) || s.ends_with("(1)"))
        );
    }

    #[test]
    fn random_access_restores_state_without_caching_document() {
        let text = format!(
            "\x1b[1;31mstart\n{}\x1b[22;39mnormal\n",
            "middle\n".repeat(3100)
        );
        let source = lines(&text);
        for target in [3000, 1030, 1, 3001] {
            let line = source
                .styled_window(target..target + 1)
                .unwrap()
                .pop()
                .unwrap();
            assert!(line.contains(Attr::Bold.open()));
            assert!(line.contains("\x1b[31m"));
            assert_eq!(strip_ansi(&line), "middle");
        }
        assert_eq!(source.styled_window(3101..3102).unwrap(), ["normal"]);
        let streamed = source
            .iter_styled()
            .collect::<anyhow::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(source.styled_window(0..3102).unwrap(), streamed);
    }

    #[test]
    fn filters_terminal_commands_and_multiline_control_strings() {
        let source = lines(
            "a\x1b[2Jb\x1b[?25lc\x1b]52;c;secret\x07d\x1b]8;;https://bad\x1b\\link\x1b]8;;\x1b\\\n\x1bPpayload\nmore\x1b\\safe\n",
        );
        assert_eq!(source.window(0..4).unwrap(), ["abcdlink", "", "safe"]);
        assert!(source.iter_styled().all(|s| !s.unwrap().contains('\x1b')));
    }

    #[test]
    fn control_string_state_survives_checkpoints_and_search_costs_source_bytes() {
        let text = format!("\x1b]52;c;\n{}\x07safe\n", "secret\n".repeat(130));
        let source = lines(&text);
        assert_eq!(source.window(130..132).unwrap(), ["", "safe"]);
        assert_eq!(source.window(65..66).unwrap(), [""]);
        let query = crate::viewer::search::SearchQuery::compile("target", false).unwrap();
        let result = crate::viewer::search::SearchState::scan_weighted(
            [("", 1000), ("target", 6)].into_iter(),
            &query,
            100,
        );
        assert_eq!(
            result.stop(),
            Some(crate::viewer::search::ScanStop::ByteBudget)
        );
        assert_eq!(result.first_line(), None);
    }

    #[test]
    fn malformed_sequences_and_c1_cannot_escape() {
        let text = format!(
            "before\x1b[{}mafter\x1b[31\nnext\u{9b}1m bold\u{9b}0m\u{202e}!",
            "1;".repeat(500)
        );
        let source = lines(&text);
        assert_eq!(
            source.window(0..2).unwrap(),
            ["beforeafter", "next bold\u{fffd}!"]
        );
        assert_eq!(source.styled_window(1..2).unwrap().len(), 1);
    }

    #[test]
    fn unicode_overstrikes_and_colors() {
        assert_eq!(lines("\x1b[1mA\tB").window(0..1).unwrap(), ["A       B"]);
        let source = lines("_\x08e\u{301} _\x08界\n\x1b[38:2::12:34:56;48;5;123mcolor\x1b[0m");
        assert_eq!(source.window(0..1).unwrap(), ["e\u{301} 界"]);
        let color = source.styled_window(1..2).unwrap().pop().unwrap();
        assert!(color.contains("\x1b[38;2;12;34;56m"));
        assert!(color.contains("\x1b[48;5;123m"));
        assert_eq!(SgrDecoder::restyle(&color, StyleMode::Plain), "color");
        let reduced = SgrDecoder::restyle(&color, StyleMode::Ansi16);
        assert!(!reduced.contains("38;2") && !reduced.contains("48;5"));
    }

    #[test]
    fn wrapping_and_slicing_keep_attributes() {
        let styled = lines("\x1b[1;3;4;31mabcdefghij")
            .styled_window(0..1)
            .unwrap()
            .pop()
            .unwrap();
        let wrapped = wrap_styled(&styled, 4);
        assert!(wrapped.len() >= 3);
        for line in wrapped {
            for attr in [Attr::Bold, Attr::Italic, Attr::Underline] {
                assert!(line.contains(attr.open()), "missing {attr:?}: {line:?}");
            }
        }
        let slice = slice_styled_h(&styled, 4, 3);
        assert_eq!(strip_ansi(&slice), "efg");
        assert!(slice.contains(Attr::Bold.open()));
    }
}
