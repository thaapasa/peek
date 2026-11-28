//! Validated SGR input state. Only supported attributes and colors can be
//! regenerated; source escape strings never reach the output encoder.

use syntect::highlighting::Color;

use crate::{Attr, StyleMode, ansi16_to_rgb, ansi256_to_rgb};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputStyle {
    attrs: u16,
    fg: Option<InputColor>,
    bg: Option<InputColor>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputColor {
    Indexed(u8),
    Rgb(u8, u8, u8),
}

const ATTRS: [(u16, Attr); 7] = [
    (1, Attr::Bold),
    (2, Attr::Dim),
    (3, Attr::Italic),
    (4, Attr::Underline),
    (7, Attr::Reverse),
    (8, Attr::Hidden),
    (9, Attr::Strikeout),
];

impl InputStyle {
    /// Apply an SGR parameter body, with bounded parameter count. Unknown
    /// or invalid parameters never become output instructions.
    pub fn apply(&mut self, body: &str) {
        if body.len() > 128 {
            return;
        }
        let mut params = body.split(';');
        while let Some(part) = params.next() {
            if part.contains(':') {
                let values: Vec<_> = part.split(':').collect();
                let Some(code) = values.first().and_then(|v| v.parse::<u16>().ok()) else {
                    continue;
                };
                if code == 38 || code == 48 {
                    let color = match values.get(1).copied() {
                        Some("5") if values.len() == 3 => {
                            values[2].parse().ok().map(InputColor::Indexed)
                        }
                        Some("2")
                            if values.len() == 5
                                || (values.len() == 6 && matches!(values[2], "" | "0")) =>
                        {
                            let n = values.len();
                            parse_rgb(values[n - 3], values[n - 2], values[n - 1])
                        }
                        _ => None,
                    };
                    self.set_color(code, color);
                }
                continue;
            }
            let Ok(code) = (if part.is_empty() { "0" } else { part }).parse::<u16>() else {
                continue;
            };
            match code {
                0 => *self = Self::default(),
                1..=4 | 7..=9 => self.attrs |= 1 << code,
                22 => self.attrs &= !((1 << 1) | (1 << 2)),
                23..=24 | 27..=29 => self.attrs &= !(1 << (code - 20)),
                30..=37 => self.fg = Some(InputColor::Indexed((code - 30) as u8)),
                40..=47 => self.bg = Some(InputColor::Indexed((code - 40) as u8)),
                90..=97 => self.fg = Some(InputColor::Indexed((code - 90 + 8) as u8)),
                100..=107 => self.bg = Some(InputColor::Indexed((code - 100 + 8) as u8)),
                39 => self.fg = None,
                49 => self.bg = None,
                38 | 48 | 58 => {
                    let color = match params.next() {
                        Some("5") => params
                            .next()
                            .and_then(|v| v.parse().ok())
                            .map(InputColor::Indexed),
                        Some("2") => {
                            let r = params.next();
                            let g = params.next();
                            let b = params.next();
                            match (r, g, b) {
                                (Some(r), Some(g), Some(b)) => parse_rgb(r, g, b),
                                _ => None,
                            }
                        }
                        _ => {
                            break;
                        }
                    };
                    if code != 58 {
                        self.set_color(code, color);
                    }
                }
                _ => {}
            }
        }
    }

    fn set_color(&mut self, code: u16, color: Option<InputColor>) {
        if let Some(color) = color {
            if code == 38 {
                self.fg = Some(color);
            } else {
                self.bg = Some(color);
            }
        }
    }

    pub fn overstrike(&mut self, previous: Self, bold: bool, underline: bool) {
        if bold || underline {
            self.attrs |= previous.attrs & ((1 << 1) | (1 << 4));
        }
        if bold {
            self.attrs |= 1 << 1;
        }
        if underline {
            self.attrs |= 1 << 4;
        }
    }

    pub(crate) fn attributes_empty(self) -> bool {
        self.attrs == 0
    }

    pub(crate) fn write_attributes(self, out: &mut String, mode: StyleMode) {
        for (code, attr) in ATTRS {
            if self.attrs & (1 << code) != 0 {
                out.push_str(mode.attr_open(attr));
            }
        }
    }

    pub fn write(self, out: &mut String, mode: StyleMode) {
        self.write_attributes(out, mode);
        for (color, background) in [(self.fg, false), (self.bg, true)] {
            let Some(color) = color else { continue };
            if let InputColor::Indexed(idx) = color
                && mode.styled()
                && !matches!(mode, StyleMode::Grayscale)
                && (idx < 16 || mode != StyleMode::Ansi16)
            {
                match (background, idx < 16) {
                    (false, true) => crate::sgr::write_fg_ansi16(out, idx),
                    (true, true) => crate::sgr::write_bg_ansi16(out, idx),
                    (false, false) => crate::sgr::write_fg_ansi256(out, idx),
                    (true, false) => crate::sgr::write_bg_ansi256(out, idx),
                }
                continue;
            }
            let (r, g, b) = match color {
                InputColor::Indexed(idx) if idx < 16 => ansi16_to_rgb(idx),
                InputColor::Indexed(idx) => ansi256_to_rgb(idx),
                InputColor::Rgb(r, g, b) => (r, g, b),
            };
            let color = Color { r, g, b, a: 255 };
            if background {
                mode.write_bg_seq(out, color);
            } else {
                mode.write_fg_seq(out, color);
            }
        }
    }
}

fn parse_rgb(r: &str, g: &str, b: &str) -> Option<InputColor> {
    Some(InputColor::Rgb(
        r.parse().ok()?,
        g.parse().ok()?,
        b.parse().ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(style: InputStyle, mode: StyleMode) -> String {
        let mut out = String::new();
        style.write(&mut out, mode);
        out
    }

    #[test]
    fn compound_attributes_and_selective_resets() {
        let mut style = InputStyle::default();
        style.apply("1;2;3;4;7;8;9;94;103");
        let out = encoded(style, StyleMode::TrueColor);
        for (_, attr) in ATTRS {
            assert!(out.contains(attr.open()));
        }
        assert!(out.contains("\x1b[94m") && out.contains("\x1b[103m"));
        style.apply("22;23;24;27;28;29;39;49");
        assert_eq!(style, InputStyle::default());
        style.apply("1;31");
        style.apply("");
        assert_eq!(style, InputStyle::default());
    }

    #[test]
    fn extended_colors_degrade_and_plain_has_no_controls() {
        let mut style = InputStyle::default();
        style.apply("38;2;10;20;30;48:5:200;3");
        assert!(encoded(style, StyleMode::TrueColor).contains("\x1b[38;2;10;20;30m"));
        assert!(encoded(style, StyleMode::Ansi256).contains("\x1b[38;5;"));
        assert!(!encoded(style, StyleMode::Ansi16).contains(";5;"));
        assert!(!encoded(style, StyleMode::Grayscale).contains("48;5"));
        assert_eq!(encoded(style, StyleMode::Plain), "");
    }

    #[test]
    fn invalid_colors_do_not_change_existing_color() {
        let mut style = InputStyle::default();
        style.apply("31");
        let previous = style;
        for body in [
            "38;5;999",
            "38;2;-1;0;0",
            "38:2::0:0:999",
            "38;2;1",
            "?25",
            "999999999999999999999",
        ] {
            style.apply(body);
            assert_eq!(style, previous, "{body}");
        }
    }
}
