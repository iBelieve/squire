//! Text on a screen: a grid of characters, drawn as pixels with the font in
//! `font/`. For the kernel's log, and what the serial console shows, on a
//! machine with a screen.

use core::ops::Range;

/// The size of a character in the font, in pixels.
const FONT_WIDTH: usize = 8;
const FONT_HEIGHT: usize = 16;

/// The characters the font has. Others show as `?`.
const FONT_CHARS: Range<u8> = b' '..0x7f;

/// The font: for each character, its rows of pixels from the top, each with
/// the leftmost pixel in the highest bit. `build.rs` makes this from the BDF.
static FONT: [[u8; FONT_HEIGHT]; FONT_CHARS.end as usize - FONT_CHARS.start as usize] =
    include!(concat!(env!("OUT_DIR"), "/font.rs"));

/// The most characters the grid has room for. A larger screen has an empty
/// border at its right and bottom.
const MAX_COLUMNS: usize = 240;
const MAX_ROWS: usize = 68;

const TAB: usize = 8;

/// Pixels, addressed from the top left.
pub trait Screen {
    fn width(&self) -> usize;
    fn height(&self) -> usize;
    /// Light the pixel at `x`, `y`, or darken it.
    fn set(&mut self, x: usize, y: usize, lit: bool);
}

pub struct Terminal<S> {
    screen: S,
    /// How many of the screen's pixels each of the font's takes, both ways.
    scale: usize,
    columns: usize,
    rows: usize,
    cells: [[u8; MAX_COLUMNS]; MAX_ROWS],
    /// Where the next character goes. The column can be one past the last:
    /// the next character then starts a new line.
    column: usize,
    row: usize,
}

/// For a screen of this size: how many of its pixels each of the font's
/// takes, both ways, and how many columns and rows fit. `None` if not one
/// character does.
fn layout(width: usize, height: usize) -> Option<(usize, usize, usize)> {
    // About 33 rows or more, whatever the screen's resolution.
    let scale = (height / (33 * FONT_HEIGHT)).max(1);
    let columns = (width / (FONT_WIDTH * scale)).min(MAX_COLUMNS);
    let rows = (height / (FONT_HEIGHT * scale)).min(MAX_ROWS);
    (columns > 0 && rows > 0).then_some((scale, columns, rows))
}

impl<S: Screen> Terminal<S> {
    /// A terminal on all of `screen`, which it darkens. `None` if not one
    /// character fits.
    pub fn new(mut screen: S) -> Option<Terminal<S>> {
        let (width, height) = (screen.width(), screen.height());
        let (scale, columns, rows) = layout(width, height)?;
        for y in 0..height {
            for x in 0..width {
                screen.set(x, y, false);
            }
        }
        Some(Terminal {
            screen,
            scale,
            columns,
            rows,
            cells: [[b' '; MAX_COLUMNS]; MAX_ROWS],
            column: 0,
            row: 0,
        })
    }

    pub fn columns(&self) -> usize {
        self.columns
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Show `c` and move on, or do what it stands for: a new line, back to
    /// the start of the line, back by one, or on to the next tab stop.
    pub fn put(&mut self, c: char) {
        match c {
            '\n' => self.new_line(),
            '\r' => self.column = 0,
            '\x08' => self.column = self.column.saturating_sub(1),
            '\t' => self.column = (self.column + 1).next_multiple_of(TAB).min(self.columns - 1),
            _ => {
                if self.column == self.columns {
                    self.new_line();
                }
                let known = u8::try_from(c).ok().filter(|c| FONT_CHARS.contains(c));
                self.show(self.column, self.row, known.unwrap_or(b'?'));
                self.column += 1;
            }
        }
    }

    fn new_line(&mut self) {
        self.column = 0;
        if self.row + 1 < self.rows {
            self.row += 1;
            return;
        }
        // Scroll. Drawing only what changes matters: a screen's memory is slow.
        for row in 0..self.rows {
            for column in 0..self.columns {
                let below = if row + 1 < self.rows {
                    self.cells[row + 1][column]
                } else {
                    b' '
                };
                self.show(column, row, below);
            }
        }
    }

    fn show(&mut self, column: usize, row: usize, c: u8) {
        if self.cells[row][column] == c {
            return;
        }
        self.cells[row][column] = c;
        let glyph = &FONT[(c - FONT_CHARS.start) as usize];
        let (left, top) = (column * FONT_WIDTH * self.scale, row * FONT_HEIGHT * self.scale);
        for y in 0..FONT_HEIGHT * self.scale {
            let pixels = glyph[y / self.scale];
            for x in 0..FONT_WIDTH * self.scale {
                let lit = pixels & (0x80 >> (x / self.scale)) != 0;
                self.screen.set(left + x, top + y, lit);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::String;
    use std::vec::Vec;

    struct Pixels {
        width: usize,
        lit: Vec<bool>,
    }

    impl Screen for Pixels {
        fn width(&self) -> usize {
            self.width
        }
        fn height(&self) -> usize {
            self.lit.len() / self.width
        }
        fn set(&mut self, x: usize, y: usize, lit: bool) {
            assert!(x < self.width);
            self.lit[y * self.width + x] = lit;
        }
    }

    fn terminal(width: usize, height: usize) -> Terminal<Pixels> {
        // Lit, to see that it is cleared.
        let lit = std::vec![true; width * height];
        Terminal::new(Pixels { width, lit }).unwrap()
    }

    /// What the pixels show, a line per row, without the spaces at the end.
    fn read(terminal: &Terminal<Pixels>) -> Vec<String> {
        let (screen, scale) = (&terminal.screen, terminal.scale);
        let glyph_at = |column, row| {
            core::array::from_fn(|y| {
                (0..FONT_WIDTH).fold(0, |bits, x| {
                    let x = (column * FONT_WIDTH + x) * scale;
                    let y = (row * FONT_HEIGHT + y) * scale;
                    let lit = screen.lit[y * screen.width + x];
                    // Each of the font's pixels is one square.
                    let last = (y + scale - 1) * screen.width + x + scale - 1;
                    assert_eq!(lit, screen.lit[last]);
                    bits << 1 | lit as u8
                })
            })
        };
        let char_at = |column, row| {
            let glyph: [u8; FONT_HEIGHT] = glyph_at(column, row);
            let i = FONT.iter().position(|g| *g == glyph).expect("not a character");
            (FONT_CHARS.start + i as u8) as char
        };
        (0..terminal.rows)
            .map(|row| {
                let line: String = (0..terminal.columns).map(|column| char_at(column, row)).collect();
                line.trim_end().into()
            })
            .collect()
    }

    fn shown(columns: usize, rows: usize, text: &str) -> Vec<String> {
        let mut terminal = terminal(columns * FONT_WIDTH, rows * FONT_HEIGHT);
        text.chars().for_each(|c| terminal.put(c));
        read(&terminal)
    }

    #[test]
    fn the_font_tells_characters_apart() {
        assert_eq!(FONT[0], [0; FONT_HEIGHT]);
        for (i, glyph) in FONT.iter().enumerate() {
            assert!(!FONT[..i].contains(glyph));
        }
    }

    #[test]
    fn shows_lines() {
        assert_eq!(shown(8, 3, "Hi {}\r\n~é"), ["Hi {}", "~?", ""]);
    }

    #[test]
    fn wraps_only_when_more_comes() {
        assert_eq!(shown(4, 3, "abcd\nef"), ["abcd", "ef", ""]);
        assert_eq!(shown(4, 3, "abcdef"), ["abcd", "ef", ""]);
    }

    #[test]
    fn scrolls() {
        assert_eq!(shown(4, 2, "one\ntwo\n3"), ["two", "3"]);
        assert_eq!(shown(4, 2, "one\ntwo\n3\n"), ["3", ""]);
    }

    #[test]
    fn moves_back_and_to_tab_stops() {
        // How the shell erases a character: back, a space, back.
        assert_eq!(shown(20, 1, "ab\x08 \x08c\tx\ty"), ["ac      x       y"]);
        assert_eq!(shown(4, 1, "\x08ab\rc\tz"), ["cb z"]);
    }

    #[test]
    fn fits_the_screen() {
        assert_eq!(layout(640, 480), Some((1, 80, 30)));
        assert_eq!(layout(1366, 768), Some((1, 170, 48)));
        assert_eq!(layout(1920, 1080), Some((2, 120, 33)));
        assert_eq!(layout(7, 480), None);
        assert_eq!(layout(640, 15), None);

        // As high as a real one, for characters of twice the size, and one
        // column wide.
        let mut large = terminal(17, 1080);
        "b\ng".chars().for_each(|c| large.put(c));
        assert_eq!(read(&large)[..2], ["b", "g"]);
        // What no character covers is dark too.
        assert!(large.screen.lit[17 * 33 * 32..].iter().all(|lit| !lit));
    }
}
