use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{PASTE, Slot};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Position {
    pub row: usize,
    pub x: u16,
}

pub(super) struct Layout<'a> {
    rows: Vec<Row<'a>>,
    text_end: usize,
}

pub(super) struct Row<'a> {
    pub cells: Vec<Cell<'a>>,
    carets: Vec<Caret>,
    start: usize,
    used: u16,
}

pub(super) struct Cell<'a> {
    pub at: usize,
    pub end: usize,
    pub x: u16,
    pub width: u16,
    pub glyph: &'a str,
    pub paste: bool,
    pub newline: bool,
}

#[derive(Clone, Copy)]
struct Caret {
    at: usize,
    x: u16,
    /// False for the position after a hard newline: that offset belongs to the
    /// first cell of the following row instead.
    canonical: bool,
}

#[derive(Clone, Copy)]
struct Atom<'a> {
    at: usize,
    end: usize,
    glyph: &'a str,
    width: u16,
    whitespace: bool,
    paste: bool,
    newline: bool,
}

#[derive(Clone, Copy)]
struct Placed<'a> {
    atom: Atom<'a>,
    glyph: &'a str,
    width: u16,
}

impl<'a> Layout<'a> {
    pub(super) fn new(text: &'a str, slots: &'a [Slot], width: u16) -> Self {
        let width = width.max(1);
        let atoms = atoms(text, slots, width);
        let mut rows = Vec::new();
        let mut segment = Vec::new();
        let mut start = 0;

        for atom in atoms {
            if atom.newline {
                rows.extend(paragraph(&segment, start, width));
                append_newline(rows.last_mut().unwrap(), atom, width);
                segment.clear();
                start = atom.end;
            } else {
                segment.push(atom);
            }
        }
        rows.extend(paragraph(&segment, start, width));

        for row in &mut rows {
            row.carets.push(Caret {
                at: row.start,
                x: 0,
                canonical: true,
            });
            for cell in &row.cells {
                row.carets.push(Caret {
                    at: cell.end,
                    x: cell.x.saturating_add(cell.width).min(width),
                    canonical: !cell.newline,
                });
            }
        }

        Self {
            rows,
            text_end: text.len(),
        }
    }

    pub(super) fn rows(&self) -> &[Row<'a>] {
        &self.rows
    }

    pub(super) fn height(&self) -> u16 {
        u16::try_from(self.rows.len()).unwrap_or(u16::MAX)
    }

    /// The canonical screen position of a draft offset. At a soft wrap the
    /// offset is placed at the end of the earlier row; at a hard newline it is
    /// placed at the start of the following row.
    pub(super) fn caret(&self, at: usize) -> Position {
        for (row, line) in self.rows.iter().enumerate() {
            if let Some(caret) = line.carets.iter().find(|c| c.canonical && c.at == at) {
                return Position { row, x: caret.x };
            }
        }
        let mut best = Position { row: 0, x: 0 };
        let mut distance = usize::MAX;
        for (row, line) in self.rows.iter().enumerate() {
            for caret in line.carets.iter().filter(|c| c.canonical) {
                let next = caret.at.abs_diff(at);
                if next < distance {
                    distance = next;
                    best = Position { row, x: caret.x };
                }
            }
        }
        best
    }

    pub(super) fn cell(&self, row: usize, x: u16) -> Option<(usize, usize)> {
        self.rows.get(row)?.cells.iter().find_map(|cell| {
            (cell.width > 0 && x >= cell.x && x < cell.x + cell.width)
                .then_some((cell.at, cell.end))
        })
    }

    pub(super) fn hit(&self, row: usize, x: u16) -> usize {
        let Some(line) = self.rows.get(row) else {
            return self.text_end;
        };
        let mut best = line.carets[0];
        let mut distance = best.x.abs_diff(x);
        for caret in line.carets.iter().skip(1).filter(|c| c.canonical) {
            let next = caret.x.abs_diff(x);
            let closer = next < distance
                || (next == distance
                    && (caret.x > best.x || (caret.x == best.x && caret.at > best.at)));
            if closer {
                best = *caret;
                distance = next;
            }
        }
        best.at
    }
}

fn atoms<'a>(text: &'a str, slots: &'a [Slot], width: u16) -> Vec<Atom<'a>> {
    let mut atoms = Vec::new();
    let mut slots = slots.iter();
    for (at, grapheme) in text.grapheme_indices(true) {
        let end = at + grapheme.len();
        if grapheme == "\n" {
            atoms.push(Atom {
                at,
                end,
                glyph: " ",
                width: 1,
                whitespace: false,
                paste: false,
                newline: true,
            });
        } else if grapheme == PASTE {
            let label = slots.next().expect("placeholder label").label();
            let glyph = clip(label, width as usize);
            let (glyph, width) = if glyph.is_empty() {
                ("\u{FFFD}", 1)
            } else {
                (glyph, glyph.width() as u16)
            };
            atoms.push(Atom {
                at,
                end,
                glyph,
                width,
                whitespace: false,
                paste: true,
                newline: false,
            });
        } else if grapheme == "\t" {
            let glyph = &"    "[..usize::from(width.min(4))];
            atoms.push(Atom {
                at,
                end,
                glyph,
                width: glyph.width() as u16,
                whitespace: true,
                paste: false,
                newline: false,
            });
        } else {
            let grapheme_width = grapheme.width();
            let (glyph, width) = if grapheme_width == 0
                || grapheme_width > width as usize
                || grapheme.contains(char::is_control)
            {
                ("\u{FFFD}", 1)
            } else {
                (grapheme, grapheme_width as u16)
            };
            atoms.push(Atom {
                at,
                end,
                glyph,
                width,
                whitespace: grapheme.chars().all(char::is_whitespace),
                paste: false,
                newline: false,
            });
        }
    }
    atoms
}

fn paragraph<'a>(atoms: &[Atom<'a>], start: usize, width: u16) -> Vec<Row<'a>> {
    if atoms.is_empty() {
        return vec![Row {
            cells: Vec::new(),
            carets: Vec::new(),
            start,
            used: 0,
        }];
    }

    let mut rows = Vec::new();
    let mut pos = 0;
    while pos < atoms.len() {
        let mut placed: Vec<Placed<'a>> = Vec::new();
        let mut used = 0u16;
        let mut next = pos;

        while next < atoms.len() {
            let atom = atoms[next];
            if used.saturating_add(atom.width) <= width {
                placed.push(Placed {
                    atom,
                    glyph: atom.glyph,
                    width: atom.width,
                });
                used += atom.width;
                next += 1;
            } else if atom.whitespace && !placed.is_empty() {
                // Whitespace at a break may hang past the margin. Its cells
                // that do not fit are hidden, keeping the next word flush left.
                let glyph = clip(atom.glyph, usize::from(width - used));
                let shown = glyph.width() as u16;
                placed.push(Placed {
                    atom,
                    glyph,
                    width: shown,
                });
                used += shown;
                next += 1;
            } else {
                break;
            }
        }

        if next == atoms.len() {
            rows.push(row(&placed, atoms[pos].at));
            break;
        }

        let mut take = placed.len();
        let mut next_pos = next;
        // If the text already ends at a break opportunity (after whitespace,
        // a hyphen, or a wide cluster), start the next row there. Otherwise
        // we overflowed inside a word: move the whole word down if it began
        // on this row, and only split it when it is longer than a full row.
        if !break_before(placed.last().unwrap().atom, atoms[next])
            && let Some(split) = (1..placed.len())
                .rev()
                .find(|&split| break_before(placed[split - 1].atom, placed[split].atom))
        {
            take = split;
            next_pos = pos + split;
        }
        placed.truncate(take);
        rows.push(row(&placed, atoms[pos].at));
        pos = next_pos;
    }
    rows
}

fn break_before(prev: Atom<'_>, next: Atom<'_>) -> bool {
    if prev.newline || next.newline {
        return false;
    }
    if prev.whitespace {
        return !next.whitespace;
    }
    if next.whitespace {
        return false;
    }
    if prev.glyph.ends_with('-') || prev.glyph.ends_with('/') {
        return true;
    }
    // Wide clusters are commonly breakable individually (CJK). Keep mixed
    // Latin/CJK runs together so a word such as "a界b" is not split early.
    prev.width == 2 && next.width == 2
}

fn row<'a>(placed: &[Placed<'a>], start: usize) -> Row<'a> {
    let mut cells = Vec::with_capacity(placed.len());
    let mut used = 0;
    for piece in placed {
        cells.push(Cell {
            at: piece.atom.at,
            end: piece.atom.end,
            x: used,
            width: piece.width,
            glyph: piece.glyph,
            paste: piece.atom.paste,
            newline: false,
        });
        used += piece.width;
    }
    Row {
        cells,
        carets: Vec::new(),
        start,
        used,
    }
}

fn append_newline<'a>(row: &mut Row<'a>, atom: Atom<'a>, width: u16) {
    let (glyph, shown) = if row.used < width { (" ", 1) } else { ("", 0) };
    row.cells.push(Cell {
        at: atom.at,
        end: atom.end,
        x: row.used,
        width: shown,
        glyph,
        paste: false,
        newline: true,
    });
    row.used += shown;
}

fn clip(text: &str, width: usize) -> &str {
    if width == 0 {
        return "";
    }
    let mut used = 0;
    let mut end = 0;
    for (at, grapheme) in text.grapheme_indices(true) {
        let next = grapheme.width();
        if used + next > width {
            break;
        }
        used += next;
        end = at + grapheme.len();
    }
    &text[..end]
}
