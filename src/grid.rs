use crate::fxhash::FxHashMap;
use std::cell::{OnceCell, RefCell};
use std::collections::VecDeque;

use crate::color::Color;

const MAX_LINKS: usize = 4096;
const MAX_LINK_BYTES: usize = 4096;
const LINEAR_LINKS: usize = 32;
const MAX_CLUSTERS: usize = 16_384;
const LINEAR_CLUSTERS: usize = 12;
// ID 0 is the sentinel; keep the first three targets on the direct path.
const FIRST_INDEXED_LINK: usize = 4;
const MAX_FIND_SEED_CHARS: usize = 128;
const MAX_SEARCH_MATCHES: usize = 100_000;
const MAX_SEARCH_WORK: usize = 4_000_000;
const MAX_SEARCH_RUN_CHARS: usize = 65_536;
// past this many decoded history rows, repack_history scans all of history
const MAX_DECODED_IDS: usize = 256;

// A hard row with no interior wide continuations maps one character per
// column. Other runs keep their coordinates in scan order, newest first.
#[derive(Clone, Copy)]
enum SearchCells<'a> {
    Row(usize),
    Indexed(&'a [(usize, usize)]),
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct SearchMatches {
    pub hits: Vec<SearchHit>,
    pub truncated: bool,
    pub budget_exhausted: bool,
}

fn push_hit(hits: &mut Vec<SearchHit>, hit: SearchHit, limit: usize) {
    // At 100k hits, doubling from 65536 would pin nearly an extra MiB
    // while Find is open. Leave normal growth alone until the last step.
    let cap = hits.capacity();
    if hits.len() == cap && cap > limit / 2 && cap < limit {
        hits.reserve_exact(limit - cap);
    }
    hits.push(hit);
}

/// an sgr pen as the parameters and final byte of a CSI ("0;1;38:2:255:0:0m"),
/// with colon subparams for extended color and underline style
pub fn sgr_pen(fg: Color, bg: Color, a: &Attrs) -> String {
    let mut s = String::new();
    append_sgr_pen(&mut s, fg, bg, a);
    s
}

fn append_sgr_pen(s: &mut String, fg: Color, bg: Color, a: &Attrs) {
    s.push('0');
    for (on, code) in [
        (a.bold(), ";1"),
        (a.dim(), ";2"),
        (a.italic(), ";3"),
        (a.blink(), ";5"),
        (a.inverse(), ";7"),
        (a.hidden(), ";8"),
        (a.strike(), ";9"),
        (a.overline(), ";53"),
    ] {
        if on {
            s.push_str(code);
        }
    }
    match a.underline() {
        UnderlineStyle::None => {}
        UnderlineStyle::Single => s.push_str(";4"),
        UnderlineStyle::Double => s.push_str(";4:2"),
        UnderlineStyle::Curly => s.push_str(";4:3"),
        UnderlineStyle::Dotted => s.push_str(";4:4"),
        UnderlineStyle::Dashed => s.push_str(";4:5"),
    }
    append_sgr_color(s, 38, fg);
    append_sgr_color(s, 48, bg);
    append_sgr_color(s, 58, a.ul);
    s.push('m');
}

fn append_sgr_color(s: &mut String, base: u8, color: Color) {
    match color {
        Color::Indexed(n) if n < 8 && base < 58 => {
            s.push(';');
            push_sgr_number(s, base - 8 + n);
        }
        Color::Indexed(n) if n < 16 && base < 58 => {
            s.push(';');
            push_sgr_number(s, base + 52 + (n - 8));
        }
        Color::Indexed(n) => {
            s.push(';');
            push_sgr_number(s, base);
            s.push_str(":5:");
            push_sgr_number(s, n);
        }
        Color::Rgb(r, g, b) => {
            s.push(';');
            push_sgr_number(s, base);
            s.push_str(":2:");
            push_sgr_number(s, r);
            s.push(':');
            push_sgr_number(s, g);
            s.push(':');
            push_sgr_number(s, b);
        }
        Color::Default | Color::DefaultBg => {}
    }
}

/// All SGR components fit in three decimal digits. Avoid the general integer
/// formatter here: a saved log may change foreground and background on every
/// cell, and all three RGB components need decimal conversion each time.
fn push_sgr_number(s: &mut String, n: u8) {
    if n >= 100 {
        s.push(char::from(b'0' + n / 100));
    }
    if n >= 10 {
        s.push(char::from(b'0' + n / 10 % 10));
    }
    s.push(char::from(b'0' + n % 10));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub start: (u64, usize),
    pub end: (u64, usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum UnderlineStyle {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Attrs {
    /// bits 0-7 the sgr booleans, bits 8-10 the UnderlineStyle; packed so a
    /// Cell stays 24 bytes — grids hold millions of these
    flags: u16,
    /// SGR 58/59 underline color; Default = draw decorations in the cell's fg
    pub ul: crate::color::Color,
}

macro_rules! attr_flag {
    ($get:ident, $set:ident, $bit:expr) => {
        pub fn $get(self) -> bool {
            self.flags & (1 << $bit) != 0
        }
        pub fn $set(&mut self, on: bool) {
            if on {
                self.flags |= 1 << $bit;
            } else {
                self.flags &= !(1 << $bit);
            }
        }
    };
}

impl Attrs {
    attr_flag!(bold, set_bold, 0);
    attr_flag!(dim, set_dim, 1);
    attr_flag!(italic, set_italic, 2);
    attr_flag!(inverse, set_inverse, 3);
    attr_flag!(strike, set_strike, 4);
    attr_flag!(hidden, set_hidden, 5);
    attr_flag!(blink, set_blink, 6);
    // overline is SGR 53
    attr_flag!(overline, set_overline, 7);

    const UNDERLINE_SHIFT: u16 = 8;
    const UNDERLINE_MASK: u16 = 0b111 << Self::UNDERLINE_SHIFT;

    pub fn underline(self) -> UnderlineStyle {
        match (self.flags & Self::UNDERLINE_MASK) >> Self::UNDERLINE_SHIFT {
            0 => UnderlineStyle::None,
            1 => UnderlineStyle::Single,
            2 => UnderlineStyle::Double,
            3 => UnderlineStyle::Curly,
            4 => UnderlineStyle::Dotted,
            _ => UnderlineStyle::Dashed,
        }
    }

    pub fn set_underline(&mut self, style: UnderlineStyle) {
        self.flags =
            (self.flags & !Self::UNDERLINE_MASK) | ((style as u16) << Self::UNDERLINE_SHIFT);
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Cell {
    pub c: char,
    pub fg: Color,
    pub bg: Color,
    pub attrs: Attrs,
    /// OSC 8 hyperlink id into Grid::links; 0 = no link
    pub link: u16,
    /// grapheme-cluster id into Grid::clusters (combining marks / ZWJ / VS);
    /// 0 = the cell is just its base char `c`
    pub cluster: u32,
}

// the packing above exists for this; grids hold rows x cols x scrollback of these
const _: () = assert!(std::mem::size_of::<Cell>() == 24);

impl Cell {
    /// `*self == Cell::default()` without the derived per-field branches;
    /// history trimming runs this over the padding of every scrolled row
    #[inline]
    fn is_default(&self) -> bool {
        (self.c == ' ')
            & (self.cluster == 0)
            & (self.link == 0)
            & matches!(self.fg, Color::Default)
            & matches!(self.bg, Color::DefaultBg)
            & (self.attrs.flags == 0)
            & matches!(self.attrs.ul, Color::Default)
    }

    fn has_text(&self) -> bool {
        self.cluster != 0 || !matches!(self.c, ' ' | '\0')
    }
}

impl Default for Cell {
    fn default() -> Self {
        BLANK
    }
}

const BLANK: Cell = Cell {
    c: ' ',
    fg: Color::Default,
    bg: Color::DefaultBg,
    attrs: Attrs { flags: 0, ul: Color::Default },
    link: 0,
    cluster: 0,
};

/// cells.fill(cell), but copying 8 cells at a time is wide loads and stores
/// instead of one per field
fn fill_cells(cells: &mut [Cell], cell: Cell) {
    let (blocks, rest) = cells.as_chunks_mut::<8>();
    if !blocks.is_empty() {
        blocks.fill([cell; 8]);
    }
    rest.fill(cell);
}

/// fill_cells for the default cell, from a table
fn clear_cells(cells: &mut [Cell]) {
    static BLANKS: [Cell; 64] = [BLANK; 64];
    for part in cells.chunks_mut(BLANKS.len()) {
        part.copy_from_slice(&BLANKS[..part.len()]);
    }
}

/// a placed kitty image: anchored to an absolute line (col, abs_line) so it
/// scrolls with the text. image_id indexes the owning Terminal's ImageStore;
/// the image draws at its native pixel size from that cell, unless the client
/// asked to fit it to a cell box (kitty c=/r= keys; 0 = natural size)
#[derive(Clone, Copy)]
pub struct Placement {
    pub image_id: u32,
    pub abs_line: u64,
    pub col: usize,
    pub cols: u16,
    pub rows: u16,
    /// kitty z=: negative stacks beneath the pane's text, 0+ above it
    pub z: i32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CursorShape {
    Block,
    Bar,
    Underline,
}

#[derive(Clone, Copy, Debug)]
pub struct Cursor {
    pub row: usize,
    pub col: usize,
    pub fg: Color,
    pub bg: Color,
    pub attrs: Attrs,
    pub visible: bool,
    pub shape: CursorShape,
    /// true once an app set the shape via DECSCUSR; until then the renderer
    /// uses the user's configured default shape
    pub shape_set: bool,
    /// DECSCUSR's blink bit: Some(false) for the steady variants (2/4/6),
    /// Some(true) for the blinking ones; None = follow the configured default
    pub shape_blink: Option<bool>,
    /// deferred wrap: cursor sits past the last column until the next print
    pub wrap_pending: bool,
    /// active OSC 8 hyperlink id applied to printed cells; 0 = none
    pub link: u16,
}

impl Default for Cursor {
    fn default() -> Self {
        Cursor {
            row: 0,
            col: 0,
            fg: Color::Default,
            bg: Color::DefaultBg,
            attrs: Attrs::default(),
            visible: true,
            shape: CursorShape::Block,
            shape_set: false,
            shape_blink: None,
            wrap_pending: false,
            link: 0,
        }
    }
}

/// one row of cells plus whether it soft-wrapped into the next row. derefs to
/// the cell Vec so existing indexing/iteration is unchanged; the wrapped flag
/// lets resize rejoin logical lines and rewrap them to a new width
#[derive(Clone, Debug)]
pub struct Line {
    // Only true when all cells are spaces in the same foreground and
    // background with no links, clusters or attributes. Any mutable
    // access invalidates this hint; false never means the row has ink.
    blank: bool,
    pub wrapped: bool,
    // at least this many cells at the end of `cells` are default cells, so
    // a row going to history isn't scanned back from the margin. 0 means
    // unknown, which is what any unspecific mutable access leaves behind
    blank_tail: u16,
    // width of a row that holds no cells of its own, because it was never
    // touched or was cleared to default cells; they are allocated on first
    // access, so a screen costs one row per line the shell actually writes;
    // a packed history row keeps its width here too
    untouched_cols: u32,
    cells: OnceCell<Vec<Cell>>,
    store: Store,
}

#[derive(Clone, Debug)]
enum Store {
    /// a bit per block of 8 columns, clear when every cell in the block has
    /// the style of the cell before it. the last bit also stands for all the
    /// columns past it. packing compares styles only where a bit is set
    Cells { seams: u64 },
    /// a history row's cells as style runs of text (see pack_cells); `cells`
    /// then holds at most a decoded copy, dropped again by repack_history
    Packed(Box<[u8]>),
}

const SEAM_COLS: usize = 8;
const LAST_SEAM: usize = u64::BITS as usize - 1;
const UNKNOWN_SEAMS: u64 = u64::MAX;

const _: () = assert!(std::mem::size_of::<Line>() == 48);

impl PartialEq for Line {
    fn eq(&self, other: &Self) -> bool {
        self.wrapped == other.wrapped && self.cells() == other.cells()
    }
}

impl Line {
    fn new(cells: Vec<Cell>, wrapped: bool) -> Self {
        Line { blank: false, wrapped, blank_tail: 0, untouched_cols: 0, cells: OnceCell::from(cells), store: Store::Cells { seams: UNKNOWN_SEAMS } }
    }

    /// a history row holding `cells` padded with defaults to `len`; its
    /// trailing default cells are implied, not stored
    fn packed(cells: &[Cell], seams: u64, len: usize, wrapped: bool, blank: bool) -> Self {
        let used = cells.iter().rposition(|c| !c.is_default()).map_or(0, |i| i + 1);
        if used == 0 && !wrapped {
            return Line { blank, ..Line::new(Vec::new(), false) };
        }
        Line {
            blank,
            wrapped,
            blank_tail: 0,
            untouched_cols: len as u32,
            cells: OnceCell::new(),
            store: if used > 0 { Store::Packed(pack_cells(&cells[..used], seams)) } else { Store::Cells { seams: 0 } },
        }
    }

    #[inline]
    fn cells(&self) -> &Vec<Cell> {
        self.cells.get_or_init(|| self.decode())
    }

    #[inline]
    fn cells_mut(&mut self) -> &mut Vec<Cell> {
        if self.cells.get().is_none() || self.packed_bytes().is_some() {
            self.allocate();
        }
        self.blank_tail = 0;
        self.store = Store::Cells { seams: UNKNOWN_SEAMS };
        self.cells.get_mut().unwrap()
    }

    /// let `write` give the cells from `start` up to the column it returns one
    /// style, and keep what is known about the rest of the row
    #[inline]
    fn write_run(&mut self, start: usize, write: impl FnOnce(&mut [Cell]) -> usize) {
        let (tail, mut seams) = (self.blank_tail, self.seams());
        let cells = self.cells_mut();
        let end = write(cells);
        let (first, last) = (seam_block(start + SEAM_COLS - 1), seam_block(end));
        if first < last {
            seams &= !((1 << last) - (1 << first));
        }
        if start > 0 && end > start && !same_style(&cells[start - 1], &cells[start]) {
            seams |= 1 << seam_block(start);
        }
        if end > start && end < cells.len() && !same_style(&cells[end - 1], &cells[end]) {
            seams |= 1 << last;
        }
        let after = cells.len() - end;
        self.blank &= end == start;
        self.set_default_tail(after.min(tail.into()));
        self.store = Store::Cells { seams };
    }

    /// the cells, for a write to at most 8 of them that all lie in `cols`
    #[inline]
    fn cells_near(&mut self, cols: std::ops::Range<usize>) -> &mut Vec<Cell> {
        let tail = usize::from(self.blank_tail).min(self.len().saturating_sub(cols.end));
        let seams = self.seams() | 1 << seam_block(cols.start) | 1 << seam_block(cols.end);
        self.cells_mut();
        self.blank = false;
        self.set_default_tail(tail);
        self.store = Store::Cells { seams };
        self.cells.get_mut().unwrap()
    }

    fn seams(&self) -> u64 {
        match self.store {
            Store::Cells { seams } => seams,
            Store::Packed(_) => UNKNOWN_SEAMS,
        }
    }

    fn packed_bytes(&self) -> Option<&[u8]> {
        match &self.store {
            Store::Cells { .. } => None,
            Store::Packed(bytes) => Some(bytes),
        }
    }

    #[inline]
    fn set_default_tail(&mut self, cells: usize) {
        self.blank_tail = cells.min(u16::MAX.into()) as u16;
    }

    #[cold]
    fn allocate(&mut self) {
        if self.cells.get().is_none() {
            self.cells = OnceCell::from(self.decode());
        }
    }

    fn decode(&self) -> Vec<Cell> {
        let len = self.untouched_cols as usize;
        let mut cells = Vec::with_capacity(len);
        if let Some(packed) = self.packed_bytes() {
            PackedCells::new(packed).unpack_into(&mut cells);
        }
        cells.resize(len, Cell::default());
        cells
    }

    /// the row's cells without caching a decoded copy of a packed row:
    /// those decode into `scratch`, as do the default cells of an untouched row
    fn read_cells<'a>(&'a self, scratch: &'a mut Vec<Cell>) -> &'a [Cell] {
        if let Some(cells) = self.cells.get() {
            return cells;
        }
        scratch.clear();
        if let Some(packed) = self.packed_bytes() {
            PackedCells::new(packed).unpack_into(scratch);
        }
        scratch.resize(self.untouched_cols as usize, Cell::default());
        scratch
    }

    /// `self.get(col).copied()` without caching a decoded copy of a packed row
    fn cell_at(&self, col: usize) -> Option<Cell> {
        if col >= self.len() {
            return None;
        }
        if let Some(cells) = self.cells.get() {
            return Some(cells[col]);
        }
        let packed = self.packed_bytes().unwrap_or_default();
        Some(PackedCells::new(packed).nth(col).unwrap_or_default())
    }

    fn into_cells(mut self) -> Vec<Cell> {
        std::mem::take(self.cells_mut())
    }

    fn untouched(&self) -> bool {
        self.cells.get().is_none() && self.packed_bytes().is_none()
    }

    pub fn len(&self) -> usize {
        self.cells.get().map_or(self.untouched_cols as usize, Vec::len)
    }

    /// widen or narrow to `cols`, padding with default cells
    fn set_width(&mut self, cols: usize) {
        if self.untouched() {
            self.untouched_cols = cols as u32;
            self.set_default_tail(cols);
        } else if self.len() != cols {
            self.resize(cols, Cell::default());
        }
    }

    /// Read existing row cells without allocating untouched default blanks.
    pub(crate) fn materialized_cells(&self) -> Option<&[Cell]> {
        (!self.untouched()).then(|| self.cells().as_slice())
    }

    pub fn erased_bg(&self) -> Option<Color> {
        if !self.blank {
            None
        } else if self.untouched() {
            (self.untouched_cols > 0).then(|| Cell::default().bg)
        } else {
            self.cells().first().map(|c| c.bg)
        }
    }

    fn already_blank(&self, blank: &Cell) -> bool {
        if self.untouched() {
            return self.untouched_cols > 0 && *blank == Cell::default();
        }
        self.blank && self.cells().first() == Some(blank)
    }

    fn release(&mut self) {
        self.untouched_cols = self.len() as u32;
        self.cells = OnceCell::new();
        self.store = Store::Cells { seams: 0 };
        self.blank = true;
        self.set_default_tail(self.untouched_cols as usize);
    }

    fn reset_blank(&mut self) {
        self.wrapped = false;
        self.blank = true;
        // a packed row keeps its width in untouched_cols, so dropping the
        // packed cells leaves an untouched blank row of the same width
        self.store = Store::Cells { seams: 0 };
        self.set_default_tail(self.len());
        if let Some(cells) = self.cells.get_mut() {
            clear_cells(cells);
        }
    }

    fn last_text_col(&self) -> Option<usize> {
        if let Some(cells) = self.cells.get() {
            return cells.iter().rposition(Cell::has_text);
        }
        PackedCells::new(self.packed_bytes()?).enumerate().filter(|(_, c)| c.has_text()).last().map(|(i, _)| i)
    }

    /// cells before the trailing run of default cells
    fn used_len(&self) -> usize {
        // a known blank row in default colors has no text to keep
        if self.untouched() || (self.blank && self.cells().first().is_none_or(Cell::is_default)) {
            return 0;
        }
        let cells = self.cells();
        let end = cells.len() - usize::from(self.blank_tail);
        cells[..end].iter().rposition(|c| !c.is_default()).map_or(0, |i| i + 1)
    }

    /// store a row leaving the screen for history as packed style runs. a
    /// hard row also drops its trailing default cells: history readers treat
    /// a short row as padded with defaults, and most output lines end well
    /// before the margin. soft-wrapped rows keep their width: their padding
    /// joins the next row's text
    fn compact_history(&mut self) {
        if self.packed_bytes().is_some() {
            self.cells = OnceCell::new();
            return;
        }
        if self.untouched() {
            if !self.wrapped {
                self.cells = OnceCell::from(Vec::new());
            }
            return;
        }
        let used = self.used_len();
        let len = if self.wrapped { self.len() } else { used };
        *self = Line::packed(&self.cells()[..used], self.seams(), len, self.wrapped, self.blank);
    }
}

/// a style run: the cell count, a byte marking which of the flags, link,
/// cluster, fg, bg and underline color differ from the run before (the first
/// from a default cell), those fields as varints and colors, then each cell's
/// char as UTF-8. most history rows are a few runs of ASCII, so a 24-byte
/// cell becomes one byte and an unstyled run costs two bytes of header
fn pack_cells(cells: &[Cell], seams: u64) -> Box<[u8]> {
    thread_local! {
        // one exact allocation per row instead of growing and shrinking a guess
        static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }
    SCRATCH.with_borrow_mut(|out| {
        out.clear();
        pack_cells_into(cells, seams, out);
        Box::from(out.as_slice())
    })
}

fn pack_cells_into(cells: &[Cell], seams: u64, out: &mut Vec<u8>) {
    let mut start = 0;
    let mut style = Cell::default();
    while start < cells.len() {
        let first = cells[start];
        let changed = style_changes(&first, &style);
        let end = style_run_end(cells, start, seams);
        push_varint(out, (end - start) as u32);
        out.push(changed);
        if changed & 1 != 0 {
            push_varint(out, first.attrs.flags.into());
        }
        if changed & 2 != 0 {
            push_varint(out, first.link.into());
        }
        if changed & 4 != 0 {
            push_varint(out, first.cluster);
        }
        for (bit, color) in [(8, first.fg), (16, first.bg), (32, first.attrs.ul)] {
            if changed & bit == 0 {
                continue;
            }
            match color {
                Color::Default => out.push(0),
                Color::DefaultBg => out.push(1),
                Color::Indexed(n) => out.extend_from_slice(&[2, n]),
                Color::Rgb(r, g, b) => out.extend_from_slice(&[3, r, g, b]),
            }
        }
        let run = &cells[start..end];
        if run.len() >= SEAM_COLS && run.iter().fold(0, |bits, cell| bits | cell.c as u32) < 0x80 {
            out.extend(run.iter().map(|cell| cell.c as u8));
        } else {
            let mut utf8 = [0; 4];
            for cell in run {
                if cell.c.is_ascii() {
                    out.push(cell.c as u8);
                } else {
                    out.extend_from_slice(cell.c.encode_utf8(&mut utf8).as_bytes());
                }
            }
        }
        style = first;
        start = end;
    }
}

fn seam_block(col: usize) -> usize {
    (col / SEAM_COLS).min(LAST_SEAM)
}

/// the end of the cells from `start` on that share its style
fn style_run_end(cells: &[Cell], start: usize, seams: u64) -> usize {
    let mut at = start + 1;
    while at < cells.len() {
        let block = seam_block(at);
        let clear = (seams >> block).trailing_zeros() as usize;
        if block + clear > LAST_SEAM {
            break;
        }
        if clear > 0 {
            at = (block + clear) * SEAM_COLS;
            continue;
        }
        let end = if block == LAST_SEAM { cells.len() } else { cells.len().min((block + 1) * SEAM_COLS) };
        if let Some(seam) = cells[at..end].iter().position(|cell| !same_style(cell, &cells[start])) {
            return at + seam;
        }
        at = end;
    }
    cells.len()
}

#[inline(always)]
fn same_style(a: &Cell, b: &Cell) -> bool {
    a.cluster == b.cluster && a.link == b.link && a.attrs == b.attrs && a.fg == b.fg && a.bg == b.bg
}

/// the style fields of `cell` that differ from `base`, as the bits of a
/// pack_cells run header
fn style_changes(cell: &Cell, base: &Cell) -> u8 {
    u8::from(cell.attrs.flags != base.attrs.flags)
        | u8::from(cell.link != base.link) << 1
        | u8::from(cell.cluster != base.cluster) << 2
        | u8::from(cell.fg != base.fg) << 3
        | u8::from(cell.bg != base.bg) << 4
        | u8::from(cell.attrs.ul != base.attrs.ul) << 5
}

fn push_varint(out: &mut Vec<u8>, mut n: u32) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// the cells a pack_cells buffer holds, in order
struct PackedCells<'a> {
    bytes: &'a [u8],
    left: u32,
    style: Cell,
}

impl<'a> PackedCells<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        PackedCells { bytes, left: 0, style: Cell::default() }
    }

    fn byte(&mut self) -> u8 {
        let (&b, rest) = self.bytes.split_first().unwrap();
        self.bytes = rest;
        b
    }

    fn varint(&mut self) -> u32 {
        let mut n = 0;
        let mut shift = 0;
        loop {
            let b = self.byte();
            n |= u32::from(b & 0x7f) << shift;
            if b < 0x80 {
                return n;
            }
            shift += 7;
        }
    }

    /// every remaining cell, a run at a time
    fn unpack_into(mut self, out: &mut Vec<Cell>) {
        while !self.bytes.is_empty() {
            self.run_header();
            out.reserve(self.left as usize);
            while self.left > 0 {
                self.left -= 1;
                let cell = match self.bytes.split_first() {
                    Some((&b, rest)) if b < 0x80 => {
                        self.bytes = rest;
                        Cell { c: char::from(b), ..self.style }
                    }
                    _ => self.next_cell(),
                };
                out.push(cell);
            }
        }
    }

    fn run_header(&mut self) {
        self.left = self.varint();
        let changed = self.byte();
        if changed & 1 != 0 {
            self.style.attrs.flags = self.varint() as u16;
        }
        if changed & 2 != 0 {
            self.style.link = self.varint() as u16;
        }
        if changed & 4 != 0 {
            self.style.cluster = self.varint();
        }
        if changed & 8 != 0 {
            self.style.fg = self.color();
        }
        if changed & 16 != 0 {
            self.style.bg = self.color();
        }
        if changed & 32 != 0 {
            self.style.attrs.ul = self.color();
        }
    }

    fn next_cell(&mut self) -> Cell {
        let lead = self.byte();
        let (extra, mut c) = match lead {
            0..0x80 => (0, u32::from(lead)),
            0xc0..0xe0 => (1, u32::from(lead & 0x1f)),
            0xe0..0xf0 => (2, u32::from(lead & 0x0f)),
            _ => (3, u32::from(lead & 0x07)),
        };
        for _ in 0..extra {
            c = c << 6 | u32::from(self.byte() & 0x3f);
        }
        Cell { c: char::from_u32(c).unwrap_or(' '), ..self.style }
    }

    fn color(&mut self) -> Color {
        match self.byte() {
            0 => Color::Default,
            1 => Color::DefaultBg,
            2 => Color::Indexed(self.byte()),
            _ => Color::Rgb(self.byte(), self.byte(), self.byte()),
        }
    }
}

impl Iterator for PackedCells<'_> {
    type Item = Cell;

    fn next(&mut self) -> Option<Cell> {
        if self.left == 0 {
            if self.bytes.is_empty() {
                return None;
            }
            self.run_header();
        }
        self.left -= 1;
        Some(self.next_cell())
    }
}

impl std::ops::Deref for Line {
    type Target = Vec<Cell>;
    fn deref(&self) -> &Vec<Cell> {
        self.cells()
    }
}

impl std::ops::DerefMut for Line {
    fn deref_mut(&mut self) -> &mut Vec<Cell> {
        self.blank = false;
        self.cells_mut()
    }
}

fn word_class_at(line: &Line, col: usize) -> u8 {
    // Implicit rows and compacted history padding contain only spaces.
    let at = |col| line.cell_at(col).map_or(' ', |cell| cell.c);
    let c = at(col);
    let c = if c == '\0' && col > 0 { at(col - 1) } else { c };
    if c == ' ' || c == '\0' {
        0
    } else if c.is_alphanumeric() || "_./-:~@+".contains(c) {
        1
    } else {
        2
    }
}

/// Randomized index for OSC 8 targets and grapheme clusters. Slots
/// hold only IDs: the text stays in the append-only table, exactly once.
#[derive(Default)]
struct StringIndex {
    hash: std::collections::hash_map::RandomState,
    ids: Vec<u16>,
    // Avoid rehashing a repeated target or alternating pair.
    recent: [u16; 2],
}

impl StringIndex {
    fn slot(&self, strings: &[Box<str>], text: &str) -> usize {
        use std::hash::BuildHasher;

        let mask = self.ids.len() - 1;
        let mut slot = self.hash.hash_one(text) as usize & mask;
        loop {
            let id = self.ids[slot];
            if id == 0 || strings[id as usize].as_ref() == text {
                return slot;
            }
            slot = (slot + 1) & mask;
        }
    }

    // IDs below FIRST are handled directly by the caller, including
    // the empty sentinel at zero. Each table keeps its existing ID cap.
    fn intern<const FIRST: usize, const LIMIT: usize>(
        &mut self,
        strings: &mut Vec<Box<str>>,
        text: &str,
    ) -> u16 {
        const { assert!(LIMIT <= u16::MAX as usize + 1) };
        for id in self.recent {
            if strings[id as usize].as_ref() == text {
                return id;
            }
        }
        // Keep at least half the slots empty, including after this insert.
        // At the caps the array is 16 KiB for links, 64 KiB for clusters.
        if self.ids.len() < 2 * strings.len() {
            self.ids = vec![0; 2 * strings.len().next_power_of_two()];
            for (id, target) in strings.iter().enumerate().skip(FIRST) {
                let slot = self.slot(strings, target);
                self.ids[slot] = id as u16;
            }
        }
        let slot = self.slot(strings, text);
        let mut id = self.ids[slot];
        if id == 0 {
            if strings.len() >= LIMIT {
                return 0;
            }
            id = strings.len() as u16;
            strings.push(text.into());
            self.ids[slot] = id;
        }
        self.recent = [id, self.recent[0]];
        id
    }
}

/// Keep recurring short graphemes off the randomized hash path.
/// A collision only evicts a hint, never a table entry.
struct ClusterIndex {
    index: StringIndex,
    recent: [u16; 128],
}

impl Default for ClusterIndex {
    fn default() -> Self {
        Self { index: StringIndex::default(), recent: [0; 128] }
    }
}

impl ClusterIndex {
    fn intern(&mut self, strings: &mut Vec<Box<str>>, s: &str) -> u32 {
        let bytes = s.as_bytes();
        let last = bytes.len() - 1;
        // Mix bytes from the base and combining marks, then verify the
        // full text. Misses always use the randomized index.
        let slot = (bytes[0] as usize + 11 * bytes[last / 2] as usize + 41 * bytes[last] as usize)
            % self.recent.len();
        let hint = self.recent[slot];
        if strings[hint as usize].as_ref() == s {
            return hint as u32;
        }
        let id = self.index.intern::<1, MAX_CLUSTERS>(strings, s);
        self.recent[slot] = id;
        id as u32
    }
}

pub struct Grid {
    pub is_alt: bool,
    pub rows: usize,
    pub cols: usize,
    pub lines: Vec<Line>,
    pub scrollback: VecDeque<Line>,
    pub scrollback_limit: usize,
    pub cursor: Cursor,
    saved_cursor: Cursor,
    /// scroll region, 0-based inclusive [top, bottom]
    pub region_top: usize,
    pub region_bottom: usize,
    /// DECOM origin mode: CUP/VPA address relative to the scroll region top
    pub origin_mode: bool,
    /// IRM insert mode (ANSI mode 4): prints shift the rest of the line right
    pub insert_mode: bool,
    /// DECAWM autowrap (mode 7): off pins prints at the right margin instead
    /// of wrapping to the next line
    pub autowrap: bool,
    /// origin mode saved by DECSC, restored by DECRC
    saved_origin: bool,
    /// scrollback view offset (lines scrolled up from the live bottom)
    pub view_offset: usize,
    /// total lines ever pushed into scrollback (monotonic); lets prompt marks
    /// use stable absolute indices that survive eviction
    total_scrolled: u64,
    /// bumped whenever reflow re-bases the absolute line-id space, so anything
    /// anchored to it (the app's selection) knows its coordinates went stale
    pub reflow_gen: u32,
    /// absolute prompt starts, strictly ascending. evict from the front
    /// without moving the rest of the history on every scroll.
    prompts: VecDeque<PromptMark>,
    /// horizontal tab stops, one flag per column (HTS/TBC); defaults every 8
    tab_stops: Vec<bool>,
    /// OSC 8 hyperlink targets; a cell's link id indexes here, 0 = none and
    /// links[0] is the empty sentinel
    links: Vec<Box<str>>,
    link_index: Option<Box<StringIndex>>,
    /// grapheme clusters; a cell's cluster id indexes here, 0 = none and
    /// clusters[0] is the empty sentinel
    clusters: Vec<Box<str>>,
    /// reverse index (cluster text -> id) so interning is O(1) instead of a
    /// linear scan of `clusters` — matters for varied non-Latin text where the
    /// table grows toward its cap
    cluster_index: Option<Box<ClusterIndex>>,
    /// reused scratch for building a cluster's text in append_combining, so the
    /// common (already-interned) combining char costs no per-mark allocation
    cluster_scratch: String,
    /// kitty graphics placements anchored to absolute lines (scroll with text)
    placements: Vec<Placement>,
    /// kitty virtual (U=1) placements: image id → the cell box unicode
    /// placeholder cells tile into. position-less, so reflow leaves them alone
    virtual_placements: crate::fxhash::FxHashMap<u32, (u16, u16)>,
    /// an erase in the default pen ran since the last release_cleared_rows
    cleared: bool,
    /// absolute ids of packed history rows that readers may have decoded
    /// since the last repack_history, and whether more were handed out
    /// than the list keeps
    decoded: std::cell::Cell<Vec<u64>>,
    decoded_overflow: std::cell::Cell<bool>,
}

/// Stream row slices into their final positions. A long soft-wrapped
/// line never needs its own contiguous copy, even while resizing.
fn rewrap_rows(
    rows: impl Iterator<Item = Line>,
    mut skip: usize,
    len: usize,
    width: usize,
    compact_tail: bool,
    out: &mut Vec<Line>,
) {
    let mut left = len - skip;
    let mut cells = Vec::new();
    let mut scratch = Vec::new();
    for row in rows {
        let start = skip.min(row.len());
        skip -= start;
        let mut src = &row.read_cells(&mut scratch)[start..];
        while left > 0 && !src.is_empty() {
            if cells.is_empty() {
                // A short final history row is compacted by the caller.
                // Don't allocate or fill right padding just to trim it there.
                cells.reserve_exact(if compact_tail { left.min(width) } else { width });
            }
            let n = left.min(src.len()).min(width - cells.len());
            cells.extend_from_slice(&src[..n]);
            left -= n;
            src = &src[n..];
            if cells.len() == width {
                out.push(Line::new(std::mem::take(&mut cells), left > 0));
            }
        }
    }
    debug_assert_eq!(left, 0);
    if !cells.is_empty() || len == 0 {
        if !compact_tail {
            cells.resize(width, Cell::default());
        }
        out.push(Line::new(cells, false));
    }
}

fn blank_line(cols: usize) -> Line {
    Line {
        blank: true,
        wrapped: false,
        blank_tail: cols.min(u16::MAX.into()) as u16,
        untouched_cols: cols as u32,
        cells: OnceCell::new(),
        store: Store::Cells { seams: 0 },
    }
}

/// Reset the lines opened by IL/DL without keeping stale or oversized
/// buffers from an earlier width. Unlike a character erase, both operations
/// use default cells regardless of the active pen.
fn blank_rows(lines: &mut [Line], cols: usize) {
    for line in lines {
        if line.len() == cols && (line.untouched() || line.capacity() == cols) {
            line.reset_blank();
        } else {
            *line = blank_line(cols);
        }
    }
}

fn default_tab_stops(cols: usize) -> Vec<bool> {
    (0..cols).map(|c| c % 8 == 0).collect()
}

/// an OSC 133 prompt mark: the absolute line of the prompt start plus the
/// command's exit code once its `D` arrives (None while running, or when the
/// shell omits the code). `input` is where the typed command begins (`B`) and
/// `output` the first line the command printed to (`C`)
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct PromptMark {
    pub line: u64,
    pub exit: Option<i32>,
    pub input: Option<(u64, usize)>,
    pub output: Option<u64>,
}

/// one command in history: its prompt mark plus where the next prompt begins
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CommandBlock {
    pub mark: PromptMark,
    /// absolute line of the following prompt, or None for the newest block
    pub end: Option<u64>,
}

/// terminal cell width of a char: 0 (combining/zero-width), 1 (normal), or 2
/// (East-Asian wide / fullwidth / emoji). a compact built-in table (no deps)
/// a hint's (viewport row, col_start, col_end exclusive) pieces and its text
pub type HintSpan = (Vec<(usize, usize, usize)>, String);

fn is_hint(t: &str) -> bool {
    let url = (t.starts_with("https://") || t.starts_with("http://")) && t.len() >= 10;
    let (host, port) = t.split_once(':').unwrap_or((t, "0"));
    let mut octets = host.split('.');
    let ip = (0..4).all(|_| {
        octets.next().is_some_and(|o| (1..=3).contains(&o.len()) && o.parse::<u8>().is_ok())
    }) && octets.next().is_none()
        && !port.is_empty()
        && port.parse::<u16>().is_ok();
    let hash = (7..=64).contains(&t.len())
        && t.chars().all(|c| c.is_ascii_hexdigit())
        && t.chars().any(|c| c.is_ascii_digit())
        && t.chars().any(|c| c.is_ascii_alphabetic());
    // a letter keeps dates (12/11/2026) and bare slashes out
    let path = t.len() >= 3 && t.contains(['/', '\\']) && t.chars().any(|c| c.is_ascii_alphabetic());
    url || ip || hash || path
}

pub(crate) fn char_width(c: char) -> usize {
    let cp = c as u32;
    // fast path: common letters, box drawing and CJK make up nearly all
    // output, so return before the ~38 combining/wide range checks below
    match cp {
        0 => return 0,
        1..0x300 | 0x370..0x483 | 0xE01..0xE31 | 0x2500..0x25FD => return 1,
        0x3041..=0x33FF | 0x4E00..=0x9FFF | 0xAC00..=0xD7A3 => return 2,
        _ => {}
    }
    // zero-width: combining marks, joiners, variation selectors
    if matches!(cp,
        0x0300..=0x036F | 0x0483..=0x0489 | 0x0591..=0x05BD | 0x0610..=0x061A
        | 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06DC | 0x06DF..=0x06E4
        | 0x0E31 | 0x0E34..=0x0E3A | 0x0EB1 | 0x0EB4..=0x0EBC
        | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x200B..=0x200F | 0x202A..=0x202E
        | 0x20D0..=0x20FF | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F)
    {
        return 0;
    }
    // wide: East Asian Wide/Fullwidth + common emoji blocks. the scattered
    // singletons below 0x2800 are the emoji-presentation-by-default symbols
    // EastAsianWidth.txt marks W (watch, hourglass, zodiac, ball sports...)
    if matches!(cp,
        0x1100..=0x115F | 0x231A..=0x231B | 0x2329 | 0x232A | 0x23E9..=0x23EC
        | 0x23F0 | 0x23F3 | 0x25FD..=0x25FE | 0x2614..=0x2615 | 0x2648..=0x2653
        | 0x267F | 0x2693 | 0x26A1 | 0x26AA..=0x26AB | 0x26BD..=0x26BE
        | 0x26C4..=0x26C5 | 0x26CE | 0x26D4 | 0x26EA | 0x26F2..=0x26F3 | 0x26F5
        | 0x26FA | 0x26FD | 0x2705 | 0x270A..=0x270B | 0x2728 | 0x274C | 0x274E
        | 0x2753..=0x2755 | 0x2757 | 0x2795..=0x2797 | 0x27B0 | 0x27BF
        | 0x2E80..=0x303E | 0x3041..=0x33FF
        | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xA000..=0xA4CF | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF | 0xFE10..=0xFE19 | 0xFE30..=0xFE6F | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6 | 0x1F004 | 0x1F0CF | 0x1F18E | 0x1F191..=0x1F19A
        | 0x1F200..=0x1F251 | 0x1F300..=0x1F64F | 0x1F680..=0x1F6C5 | 0x1F6CC
        | 0x1F6D0..=0x1F6D2 | 0x1F6D5..=0x1F6D7 | 0x1F6DC..=0x1F6DF
        | 0x1F6EB..=0x1F6EC | 0x1F6F4..=0x1F6FC | 0x1F7E0..=0x1F7EB | 0x1F7F0
        | 0x1F900..=0x1FAFF | 0x20000..=0x3FFFD)
    {
        return 2;
    }
    1
}

/// narrow-by-default bases of Unicode's emoji-variation-sequences.txt: a VS16
/// (U+FE0F) after one of these requests emoji presentation, and the cell
/// promotes to double width. kitty, ghostty, and rio settled on promotion;
/// alacritty and WT leave the color glyph overflowing its single cell
pub(crate) fn emoji_vs_base(c: char) -> bool {
    matches!(c as u32,
        0x23 | 0x2A | 0x30..=0x39 | 0xA9 | 0xAE | 0x203C | 0x2049 | 0x2122
        | 0x2139 | 0x2194..=0x2199 | 0x21A9..=0x21AA | 0x2328 | 0x23CF
        | 0x23ED..=0x23EF | 0x23F1..=0x23F2 | 0x23F8..=0x23FA | 0x24C2
        | 0x25AA..=0x25AB | 0x25B6 | 0x25C0 | 0x25FB..=0x25FC | 0x2600..=0x2604
        | 0x260E | 0x2611 | 0x2618 | 0x261D | 0x2620 | 0x2622..=0x2623 | 0x2626
        | 0x262A | 0x262E..=0x262F | 0x2638..=0x263A | 0x2640 | 0x2642
        | 0x265F..=0x2660 | 0x2663 | 0x2665..=0x2666 | 0x2668 | 0x267B | 0x267E
        | 0x2692..=0x2697 | 0x2699 | 0x269B..=0x269C | 0x26A0 | 0x26A7
        | 0x26B0..=0x26B1 | 0x26C8 | 0x26CF | 0x26D1 | 0x26D3 | 0x26E9
        | 0x26F0..=0x26F1 | 0x26F4 | 0x26F7..=0x26F9 | 0x2702 | 0x2708..=0x2709
        | 0x270C..=0x270D | 0x270F | 0x2712 | 0x2714 | 0x2716 | 0x271D | 0x2721
        | 0x2733..=0x2734 | 0x2744 | 0x2747 | 0x2763..=0x2764 | 0x27A1
        | 0x2934..=0x2935 | 0x2B05..=0x2B07 | 0x2B1B..=0x2B1C | 0x3030 | 0x303D
        | 0x3297 | 0x3299 | 0x1F170..=0x1F171 | 0x1F17E..=0x1F17F | 0x1F6CB
        | 0x1F6CD..=0x1F6CF | 0x1F6E0..=0x1F6E5 | 0x1F6E9 | 0x1F6F0 | 0x1F6F3)
}

impl Grid {
    pub fn new(rows: usize, cols: usize) -> Self {
        let rows = rows.max(1);
        let cols = cols.max(1);
        Grid {
            is_alt: false,
            rows,
            cols,
            lines: (0..rows).map(|_| blank_line(cols)).collect(),
            scrollback: VecDeque::new(),
            scrollback_limit: 10_000,
            links: vec![Box::default()],
            link_index: None,
            clusters: vec![Box::default()],
            cluster_index: None,
            cluster_scratch: String::new(),
            placements: Vec::new(),
            virtual_placements: FxHashMap::default(),
            cursor: Cursor::default(),
            saved_cursor: Cursor::default(),
            region_top: 0,
            region_bottom: rows - 1,
            origin_mode: false,
            insert_mode: false,
            autowrap: true,
            saved_origin: false,
            view_offset: 0,
            total_scrolled: 0,
            reflow_gen: 0,
            prompts: VecDeque::new(),
            tab_stops: default_tab_stops(cols),
            cleared: false,
            decoded: std::cell::Cell::new(Vec::new()),
            decoded_overflow: std::cell::Cell::new(false),
        }
    }

    /// base of the absolute line-id space shared with prompt marks: the id of
    /// the oldest retained line. ids are stable across scrollback eviction and
    /// live/scrollback moves; only reflow re-bases them (see reflow_gen)
    pub fn abs_base(&self) -> u64 {
        self.total_scrolled - self.scrollback.len() as u64
    }

    /// absolute line id shown at viewport row `r` (clamped to the last line)
    pub fn viewport_to_abs(&self, r: usize) -> u64 {
        let total = self.total_lines();
        let start = total.saturating_sub(self.rows + self.view_offset);
        self.abs_base() + ((start + r).min(total.saturating_sub(1))) as u64
    }

    /// viewport row currently displaying absolute line `abs`, or None when it
    /// scrolled off-screen or was evicted
    pub fn abs_to_viewport(&self, abs: u64) -> Option<usize> {
        let g = abs.checked_sub(self.abs_base())?;
        self.global_to_viewport(g as usize)
    }

    /// the retained line with absolute id `abs`, if history still holds it
    pub fn line_at_abs(&self, abs: u64) -> Option<&Line> {
        let g = abs.checked_sub(self.abs_base())? as usize;
        if g < self.scrollback.len() {
            Some(self.history_line(g))
        } else {
            self.lines.get(g - self.scrollback.len())
        }
    }

    /// line_at_abs for a reader that never caches decoded cells
    fn stored_at_abs(&self, abs: u64) -> Option<&Line> {
        let g = abs.checked_sub(self.abs_base())? as usize;
        self.scrollback.get(g).or_else(|| self.lines.get(g - self.scrollback.len()))
    }

    /// the line currently shown at viewport row `r` (scrollback-aware), borrowed
    /// — avoids the per-frame Vec allocation of viewport()
    pub fn line_at(&self, r: usize) -> &Line {
        if self.view_offset == 0 {
            return &self.lines[r.min(self.lines.len() - 1)];
        }
        let total = self.scrollback.len() + self.lines.len();
        let start = total.saturating_sub(self.rows + self.view_offset);
        let idx = start + r;
        if idx < self.scrollback.len() {
            self.history_line(idx)
        } else {
            let i = (idx - self.scrollback.len()).min(self.lines.len() - 1);
            &self.lines[i]
        }
    }

    /// the http(s) url under viewport cell (row, col), as (col_start, col_end,
    /// url) with col_end exclusive; None if the cell isn't inside a web link.
    /// reuses the already inspected materialized cells for this viewport row.
    pub(crate) fn url_in_viewport_row(
        &self,
        row: usize,
        col: usize,
        line: &[Cell],
    ) -> Option<(usize, usize, String)> {
        if row >= self.rows {
            return None;
        }
        let n = line.len();
        if col >= n {
            return None;
        }
        // permissive url token: graphic ascii minus the chars that can't appear
        // unescaped in a url and minus whitespace
        let is_url = |c: char| {
            c.is_ascii()
                && !c.is_ascii_whitespace()
                && !c.is_ascii_control()
                && !"<>\"{}|\\^`".contains(c)
        };
        if !is_url(line[col].c) {
            return None;
        }
        let mut lo = col;
        while lo > 0 && is_url(line[lo - 1].c) {
            lo -= 1;
        }
        let mut hi = col + 1;
        while hi < n && is_url(line[hi].c) {
            hi += 1;
        }
        let starts_with = |at: usize, scheme: &str| {
            at + scheme.len() <= hi
                && line[at..at + scheme.len()]
                    .iter()
                    .map(|cell| cell.c)
                    .eq(scheme.chars())
        };
        let col_start = (lo..hi)
            .find(|&at| starts_with(at, "https://") || starts_with(at, "http://"))?;
        let mut url: String = line[col_start..hi].iter().map(|cell| cell.c).collect();
        // drop trailing sentence punctuation that is unlikely to be part of it
        while url.ends_with([')', ']', '}', '.', ',', ';', ':', '!', '?', '\'', '"']) {
            url.pop();
        }
        if url.len() < 8 {
            return None;
        }
        let col_end = col_start + url.chars().count();
        if col < col_start || col >= col_end {
            return None;
        }
        Some((col_start, col_end, url))
    }

    /// every url, path, git hash and ipv4 address on screen, top to bottom, as
    /// its text and the (viewport row, col_start, col_end exclusive) pieces it
    /// covers: one per row it soft-wraps across
    pub fn hint_spans(&self) -> Vec<HintSpan> {
        let delim = |c: char| c.is_whitespace() || "\"'`<>()[]{}|".contains(c);
        let mut out = Vec::new();
        // Each search only needs one logical line and token at a time.
        let mut cells = Vec::with_capacity(self.cols);
        let mut text = String::new();
        let mut row = 0;
        while row < self.rows {
            cells.clear();
            loop {
                let line = self.line_at(row);
                if let Some(stored) = line.materialized_cells() {
                    cells.extend(stored.iter().enumerate().filter(|(_, c)| c.c != '\0').map(|(i, c)| (row, i, c.c)));
                } else if line.untouched_cols > 0 {
                    // One delimiter preserves the boundary through a wrapped
                    // blank row without building its default cells.
                    cells.push((row, 0, ' '));
                }
                row += 1;
                if !line.wrapped || row == self.rows {
                    break;
                }
            }
            let mut i = 0;
            while i < cells.len() {
                if delim(cells[i].2) {
                    i += 1;
                    continue;
                }
                let start = i;
                while i < cells.len() && !delim(cells[i].2) {
                    i += 1;
                }
                let mut run = &cells[start..i];
                while let [rest @ .., (_, _, c)] = run
                    && ".,;:!?$#>".contains(*c)
                {
                    run = rest;
                }
                text.clear();
                text.extend(run.iter().map(|c| c.2));
                // a url glued to a prefix (href=https://...) starts at its scheme
                let skip = ["https://", "http://"].iter().filter_map(|s| text.find(s)).min().unwrap_or(0);
                let run = &run[text[..skip].chars().count()..];
                let text = &text[skip..];
                if !run.is_empty() && is_hint(text) {
                    let mut pieces: Vec<(usize, usize, usize)> = Vec::new();
                    for &(r, c, ch) in run {
                        match pieces.last_mut() {
                            Some(piece) if piece.0 == r => piece.2 = c + char_width(ch),
                            _ => pieces.push((r, c, c + char_width(ch))),
                        }
                    }
                    out.push((pieces, text.to_string()));
                }
            }
        }
        out
    }

    /// inclusive (col_start, col_end) of the word under viewport cell (row, col)
    /// for double-click select; expands over identifier/path-like runs, or over a
    /// whitespace run if the cell is blank. rows are viewport-relative
    pub fn word_bounds(&self, row: usize, col: usize) -> (usize, usize) {
        if row >= self.rows {
            return (col, col);
        }
        let line = self.line_at(row);
        // a compacted history row still spans the screen in padding
        let n = line.len().max(self.cols);
        let col = col.min(n - 1);
        // word-class includes punctuation that usually reads as part of a path,
        // url, flag, or identifier in terminal output
        let here = word_class_at(line, col);
        let mut lo = col;
        while lo > 0 && word_class_at(line, lo - 1) == here {
            lo -= 1;
        }
        let mut hi = col;
        while hi + 1 < n && word_class_at(line, hi + 1) == here {
            hi += 1;
        }
        (lo, hi)
    }

    /// ctrl+arrow target for keyboard selection, anchored to retained content
    pub fn word_boundary(&self, pos: (u64, usize), forward: bool) -> (u64, usize) {
        let base = self.abs_base();
        let cells = self.total_lines().saturating_mul(self.cols);
        let last = cells.saturating_sub(1);
        let row = pos.0.saturating_sub(base).min(self.total_lines().saturating_sub(1) as u64);
        let mut at = (row as usize)
            .saturating_mul(self.cols)
            .saturating_add(pos.1.min(self.cols.saturating_sub(1)))
            .min(last);
        let start = at;
        let class = |i: usize| {
            self.stored_at_abs(base + (i / self.cols) as u64)
                .map_or(0, |line| word_class_at(line, i % self.cols))
        };
        let joined = |a: usize, b: usize| {
            a / self.cols == b / self.cols
                || self
                    .stored_at_abs(base + (a.min(b) / self.cols) as u64)
                    .is_some_and(|line| line.wrapped)
        };
        let step = |i: usize| {
            if forward && i < last {
                Some(i + 1)
            } else if !forward && i > 0 {
                Some(i - 1)
            } else {
                None
            }
        };
        let finish = |i: usize| {
            (base + (i / self.cols) as u64, i % self.cols)
        };
        let here = class(at);
        if here != 0 {
            while let Some(next) = step(at) {
                if class(next) != here || !joined(at, next) {
                    break;
                }
                at = next;
            }
            if at != start {
                return finish(at);
            }
        }
        let mut found = if here == 0 { Some(at) } else { step(at) };
        while let Some(next) = found {
            if class(next) != 0 {
                at = next;
                break;
            }
            at = next;
            found = step(at);
        }
        let target_class = class(at);
        if target_class == 0 {
            return finish(at);
        }
        while let Some(next) = step(at) {
            if class(next) != target_class || !joined(at, next) {
                break;
            }
            at = next;
        }
        finish(at)
    }

    /// inclusive last column of content on viewport `row` (trailing blanks
    /// trimmed) for triple-click line select; 0 if the row is empty
    pub fn line_last_col(&self, row: usize) -> usize {
        if row >= self.rows {
            return 0;
        }
        let line = self.line_at(row);
        let mut hi = 0;
        for (i, cell) in line.iter().enumerate() {
            if cell.c != ' ' && cell.c != '\0' {
                hi = i;
            }
        }
        hi
    }

    /// total logical lines: scrollback history plus the live screen
    pub fn total_lines(&self) -> usize {
        self.scrollback.len() + self.lines.len()
    }

    /// a retained line for a reader that never caches decoded cells
    fn line_at_global(&self, line: usize) -> &Line {
        if line < self.scrollback.len() {
            &self.scrollback[line]
        } else {
            &self.lines[line - self.scrollback.len()]
        }
    }

    /// a scrollback row for a reader that may cache its decoded cells
    fn history_line(&self, g: usize) -> &Line {
        let line = &self.scrollback[g];
        if line.packed_bytes().is_some() && line.cells.get().is_none() {
            let mut ids = self.decoded.take();
            if ids.len() < MAX_DECODED_IDS {
                ids.push(self.abs_base() + g as u64);
            } else {
                self.decoded_overflow.set(true);
            }
            self.decoded.set(ids);
        }
        line
    }

    /// drop the decoded copies that reads of packed history rows left
    /// behind, except for the rows on screen, which stay listed for a later
    /// call. runs after each batch of output and before each paint, so a
    /// scroll through the whole history holds full-size cells only briefly
    pub fn repack_history(&mut self) {
        let listed = self.decoded.take();
        let overflow = self.decoded_overflow.replace(false);
        if listed.is_empty() && !overflow {
            return;
        }
        let visible = self.visible_global_range();
        let base = self.abs_base();
        let release = |g: usize, line: &mut Line, ids: &mut Vec<u64>| {
            if line.packed_bytes().is_none() || line.cells.get().is_none() {
                return;
            }
            if visible.contains(&g) {
                ids.push(base + g as u64);
            } else {
                line.cells.take();
            }
        };
        let mut ids = Vec::new();
        if overflow {
            for (g, line) in self.scrollback.iter_mut().enumerate() {
                release(g, line, &mut ids);
            }
        } else {
            for id in &listed {
                let Some(g) = id.checked_sub(base).map(|g| g as usize) else { continue };
                if let Some(line) = self.scrollback.get_mut(g) {
                    release(g, line, &mut ids);
                }
            }
        }
        ids.dedup();
        self.decoded.set(ids);
    }

    fn search_hit(
        &self,
        map: SearchCells<'_>,
        start: usize,
        end: usize,
    ) -> SearchHit {
        let ((start_line, start_col), (end_line, end_col)) = match map {
            SearchCells::Row(row) => ((row, start), (row, end - 1)),
            SearchCells::Indexed(cells) => (cells[cells.len() - 1 - start], cells[cells.len() - end]),
        };
        let line = self.line_at_global(end_line);
        let (end_line, end_col) = if line
            .cell_at(end_col + 1)
            .is_some_and(|cell| cell.c == '\0')
        {
            (end_line, end_col + 2)
        } else if end_col + 1 == line.len()
            && line.cell_at(end_col).is_some_and(|cell| char_width(cell.c) == 2)
            && line.wrapped
            && end_line + 1 < self.total_lines()
            && self.line_at_global(end_line + 1).cell_at(0).is_some_and(|cell| cell.c == '\0')
        {
            (end_line + 1, 1)
        } else {
            (end_line, end_col + 1)
        };
        let base = self.abs_base();
        SearchHit {
            start: (base + start_line as u64, start_col),
            end: (base + end_line as u64, end_col),
        }
    }

    /// substring search across scrollback and the live screen, folding case
    /// unless `case` is set; returns absolute start and exclusive end cells in
    /// top-to-bottom order
    pub fn search(&self, needle: &str, case: bool) -> SearchMatches {
        self.search_limited(needle, case, MAX_SEARCH_WORK, MAX_SEARCH_MATCHES)
    }

    fn search_limited(&self, needle: &str, case: bool, budget: usize, limit: usize) -> SearchMatches {
        let needle: Vec<char> = needle.chars().map(|c| if case { c } else { crate::regex::fold(c) }).collect();
        let mut out = Vec::new();
        if needle.is_empty() {
            return SearchMatches::default();
        }
        let mut build_budget = budget;
        let mut match_budget = budget;
        let mut truncated = false;
        let mut budget_exhausted = false;
        let built = self.each_logical_run_newest(&mut build_budget, case, |text, map| {
            let width = needle.len();
            if text.len() >= width {
                let positions = text.len() - width + 1;
                // The newest positions are tested first. Charge the same
                // nominal work even if their first character cannot match.
                let full_charge = positions.saturating_mul(width);
                let affordable = if full_charge <= match_budget {
                    positions
                } else {
                    match_budget / width
                };
                let first = positions - affordable;
                for (offset, &head) in text[first..positions].iter().enumerate().rev() {
                    let start = first + offset;
                    if head == needle[0] && text[start..start + width] == needle[..] {
                        if out.len() == limit {
                            match_budget -= (positions - start) * width;
                            truncated = true;
                            return false;
                        }
                        push_hit(&mut out, self.search_hit(map, start, start + width), limit);
                    }
                }
                match_budget -= affordable * width;
                if affordable != positions {
                    budget_exhausted = true;
                    return false;
                }
            }
            true
        });
        if !built {
            budget_exhausted = true;
        }
        out.reverse();
        SearchMatches {
            hits: out,
            truncated,
            budget_exhausted,
        }
    }

    /// regex search over the same corpus as `search`, same result shape; the
    /// shared budget keeps a pathological pattern from freezing the UI
    pub fn search_regex(&self, re: &crate::regex::Regex) -> SearchMatches {
        self.search_regex_limited(re, MAX_SEARCH_WORK, MAX_SEARCH_MATCHES)
    }

    fn search_regex_limited(
        &self,
        re: &crate::regex::Regex,
        budget: usize,
        limit: usize,
    ) -> SearchMatches {
        let mut out = Vec::new();
        let mut build_budget = budget;
        let mut match_budget = budget;
        let mut truncated = false;
        let mut budget_exhausted = false;
        let mut matcher = re.matcher();
        let built = self.each_logical_run_newest(&mut build_budget, re.case_sensitive(), |text, map| {
            let remaining = limit.saturating_sub(out.len());
            let found = matcher.find_all(text, &mut match_budget, remaining);
            for &(s, e) in found.matches.iter().rev() {
                push_hit(&mut out, self.search_hit(map, s, e), limit);
            }
            truncated |= found.truncated;
            budget_exhausted |= found.budget_exhausted;
            !truncated && !budget_exhausted
        });
        if !built {
            budget_exhausted = true;
        }
        out.reverse();
        SearchMatches {
            hits: out,
            truncated,
            budget_exhausted,
        }
    }

    /// walk logical runs newest first, bounded by the number of cells inspected
    fn each_logical_run_newest(
        &self,
        budget: &mut usize,
        case: bool,
        mut f: impl FnMut(&[char], SearchCells<'_>) -> bool,
    ) -> bool {
        let total = self.total_lines();
        let mut text: Vec<char> = Vec::new();
        let mut map: Vec<(usize, usize)> = Vec::new();
        let mut scratch = Vec::new();
        let mut end = total;
        while end > 0 {
            text.clear();
            map.clear();
            // Charge a complete, unwrapped row at once, including padding.
            // Wrapped runs and partial budgets still need the per-cell path.
            let row = end - 1;
            let line = self.line_at_global(row);
            if !line.wrapped
                && line.len() <= *budget
                && line.len() <= MAX_SEARCH_RUN_CHARS
                && (row == 0 || !self.line_at_global(row - 1).wrapped)
            {
                *budget -= line.len();
                // Keep the empty run and its cost without materializing a
                // hard blank row merely to borrow its empty prefix.
                let cells = if line.untouched() { &[][..] } else { line.read_cells(&mut scratch) };
                let cells = &cells[..cells.iter().rposition(Cell::has_text).map_or(0, |col| col + 1)];
                // Search from the right, like the surrounding newest-first
                // walk. A final wide cell still extends via search_hit.
                let positions = if cells.iter().rev().any(|c| c.c == '\0') {
                    for (col, cell) in cells.iter().enumerate().rev() {
                        if cell.c != '\0' {
                            text.push(if case { cell.c } else { crate::regex::fold(cell.c) });
                            map.push((row, col));
                        }
                    }
                    text.reverse();
                    SearchCells::Indexed(&map)
                } else {
                    // The same scratch later holds wrapped runs. Keep its usual
                    // power-of-two growth even after an odd-width first row.
                    if cells.len() > text.capacity() {
                        text.reserve(cells.len().next_power_of_two());
                    }
                    text.extend(cells.iter().map(|cell| {
                        if case { cell.c } else { crate::regex::fold(cell.c) }
                    }));
                    SearchCells::Row(row)
                };
                if !f(&text, positions) {
                    return true;
                }
                end = row;
                continue;
            }
            let mut start = end;
            let mut clipped = false;
            loop {
                let gi = start - 1;
                let line = self.line_at_global(gi);
                let mut content_seen = line.wrapped;
                for (col, cell) in line.read_cells(&mut scratch).iter().enumerate().rev() {
                    if *budget == 0 || text.len() == MAX_SEARCH_RUN_CHARS {
                        clipped = true;
                        break;
                    }
                    *budget -= 1;
                    if !content_seen {
                        if cell.cluster == 0 && matches!(cell.c, ' ' | '\0') {
                            continue;
                        }
                        content_seen = true;
                    }
                    // skip the empty half of a wide glyph so "a漢b" still matches
                    if cell.c == '\0' {
                        continue;
                    }
                    text.push(if case { cell.c } else { crate::regex::fold(cell.c) });
                    map.push((gi, col));
                }
                start = gi;
                if clipped || start == 0 || !self.line_at_global(start - 1).wrapped {
                    break;
                }
            }
            text.reverse();
            if !f(&text, SearchCells::Indexed(&map)) {
                return true;
            }
            if clipped {
                return false;
            }
            end = start;
        }
        true
    }

    pub fn visible_global_range(&self) -> std::ops::Range<usize> {
        let end = self.total_lines().saturating_sub(self.view_offset);
        end.saturating_sub(self.rows)..end
    }

    pub fn visible_abs_range(&self) -> std::ops::Range<u64> {
        let visible = self.visible_global_range();
        let base = self.abs_base();
        base + visible.start as u64..base + visible.end as u64
    }

    /// viewport row currently displaying global line `g`, or None if off-screen
    pub fn global_to_viewport(&self, g: usize) -> Option<usize> {
        let total = self.total_lines();
        let start = total.saturating_sub(self.rows + self.view_offset);
        if g >= start && g < start + self.rows {
            Some(g - start)
        } else {
            None
        }
    }

    /// scroll so global line `g` sits roughly centered in the viewport
    pub fn scroll_to_global(&mut self, g: usize) {
        let total = self.total_lines();
        let target_start = g.saturating_sub(self.rows / 2);
        let vo = total.saturating_sub(self.rows).saturating_sub(target_start);
        self.view_offset = vo.min(self.scrollback.len());
    }

    pub fn scroll_to_abs(&mut self, abs: u64) {
        if let Some(global) = abs.checked_sub(self.abs_base()) {
            self.scroll_to_global(global as usize);
        }
    }

    /// scroll `delta` rows back into history; false at the end of it
    pub fn scroll_view(&mut self, delta: isize) -> bool {
        let max = self.scrollback.len();
        let cur = self.view_offset as isize;
        self.view_offset = cur.saturating_add(delta).clamp(0, max as isize) as usize;
        self.view_offset as isize != cur
    }

    /// linear text within [start, end] as (absolute line id, col), trailing
    /// blanks trimmed per row. absolute anchoring means the result is what the
    /// user highlighted no matter how the view scrolled since; lines evicted
    /// between mouse-down and copy are skipped
    pub fn selected_text(&self, start: (u64, usize), end: (u64, usize), block: bool) -> String {
        let mut out = String::new();
        self.append_selection::<false>(&mut out, start, end, block);
        out
    }

    /// A short, single-line selection can prefill Find.
    pub(crate) fn find_seed(&self, start: (u64, usize), end: (u64, usize), block: bool) -> Option<String> {
        let mut text = String::new();
        // A single row cannot have a join to reject. Use the same
        // unbounded copy path as ordinary selections.
        if start.0 == end.0 {
            self.append_selection::<false>(&mut text, start, end, block);
        } else {
            self.append_selection::<true>(&mut text, start, end, block);
        }
        (!text.is_empty() && !text.contains('\n') && text.chars().count() <= MAX_FIND_SEED_CHARS).then_some(text)
    }

    fn append_selection<const FOR_FIND: bool>(
        &self,
        out: &mut String,
        start: (u64, usize),
        end: (u64, usize),
        block: bool,
    ) {
        let (mut a, mut b) = (start, end);
        if a > b {
            std::mem::swap(&mut a, &mut b);
        }
        // a block selection spans the same column range on every row
        let (bc0, bc1) = (a.1.min(b.1), a.1.max(b.1));
        let base = self.abs_base();
        let last = base + self.total_lines().saturating_sub(1) as u64;
        let lo = a.0.max(base);
        let hi = b.0.min(last);
        if lo > hi {
            return;
        }
        let mut scratch = Vec::new();
        for abs in lo..=hi {
            let Some(line) = self.stored_at_abs(abs) else {
                continue;
            };
            // Reject a hard break before copying its row. Previous rows in a
            // candidate seed were soft wrapped and cannot be trimmed later.
            // More than four UTF-8 bytes per allowed scalar is always too long.
            if FOR_FIND && ((abs != hi && (block || !line.wrapped)) || out.len() > 4 * MAX_FIND_SEED_CHARS) {
                out.clear();
                return;
            }
            let wrapped = !block && line.wrapped && abs != hi;
            // A hard blank row contributes a newline, not allocated cells.
            // A soft wrap must still keep all of its spaces.
            let cells = if line.untouched() && !wrapped { &[][..] } else { line.read_cells(&mut scratch) };
            // Clamp to the represented length: a resize can shrink a line
            // between mouse-down and copy, leaving the old column out of bounds.
            let len = cells.len();
            let (from, to) = if block {
                (bc0.min(len), (bc1 + 1).min(self.cols).min(len))
            } else {
                (
                    (if abs == a.0 { a.1 } else { 0 }).min(len),
                    (if abs == b.0 { (b.1 + 1).min(self.cols) } else { self.cols }).min(len),
                )
            };
            // Soft wraps flow directly into the next row; padding there
            // can be significant. Hard breaks and block rows trim blanks.
            let cells = &cells[from..to.max(from)];
            let end = if wrapped {
                cells.len()
            } else {
                cells.iter().rposition(Cell::has_text).map_or(0, |i| i + 1)
            };
            let row_start = out.len();
            for cell in &cells[..end] {
                if cell.cluster != 0 {
                    out.push_str(self.cluster_str(cell.cluster));
                } else if cell.c != '\0' {
                    out.push(cell.c);
                }
            }
            // A cluster may itself end in a space (e.g. after a ZWJ).
            if !wrapped && out.ends_with(' ') {
                let used = out[row_start..].trim_end_matches(' ').len();
                out.truncate(row_start + used);
            }
            if abs != hi && !wrapped {
                out.push('\n');
            }
        }
    }

    /// inclusive bounds of all retained text, excluding blank screen rows after
    /// the last printed cell
    pub fn full_span(&self) -> Option<((u64, usize), (u64, usize))> {
        let base = self.abs_base();
        (0..self.total_lines()).rev().find_map(|i| {
            let line = self.stored_at_abs(base + i as u64)?;
            let col = line.last_text_col()?;
            Some(((base, 0), (base + i as u64, col)))
        })
    }

    /// all of history plus the live screen as plain text: soft-wrapped runs
    /// join into one logical line (same rule as copy), hard lines keep their
    /// breaks, trailing blank screen rows are dropped
    /// the newest `max_lines` lines of history and screen as text with sgr
    /// pens, for session restore. soft wraps stay unbroken so a pane of another
    /// width rewraps them, hidden text is blanked and blank screen rows below
    /// the last written one are dropped
    #[cfg(any(test, feature = "microbench"))]
    pub fn to_vt(&self, max_lines: usize) -> String {
        self.to_vt_tail(max_lines, usize::MAX)
    }

    /// Keep a suffix large enough for the final byte-limit cut in save_buffer.
    /// Dropping bytes only once well over the limit avoids repeatedly moving an
    /// entire history buffer as successive rows are written.
    pub fn to_vt_tail(&self, max_lines: usize, max_bytes: usize) -> String {
        let trim_at = max_bytes.saturating_add((max_bytes / 2).max(64 * 1024));
        let blank = |c: &Cell| {
            (matches!(c.c, ' ' | '\0') || c.attrs.hidden()) && c.bg == Color::DefaultBg && !c.attrs.inverse()
        };
        let mut scratch = Vec::new();
        let used = (0..self.total_lines())
            .rev()
            .find(|&i| {
                let line = self.line_at_global(i);
                !line.untouched() && !line.read_cells(&mut scratch).iter().all(blank)
            })
            .map_or(0, |i| i + 1);
        let default = (Color::Default, Color::DefaultBg, Attrs::default());
        let reset = sgr_pen(default.0, default.1, &default.2);
        let mut pen = String::new();
        let mut next = String::new();
        let mut out = String::new();
        for i in used.saturating_sub(max_lines)..used {
            let line = self.line_at_global(i);
            // Untouched hard rows are default blanks, not owned cell buffers.
            // Soft wraps still emit their full width, including any padding.
            let cells = if line.untouched() && !line.wrapped { &[][..] } else { line.read_cells(&mut scratch) };
            let end = if line.wrapped { cells.len() } else { cells.iter().rposition(|c| !blank(c)).map_or(0, |e| e + 1) };
            let mut style = default;
            pen.clone_from(&reset);
            for cell in cells[..end].iter().filter(|c| c.c != '\0') {
                let mut attrs = cell.attrs;
                attrs.set_hidden(false);
                // Format once per style run, reusing both buffers across rows.
                // Distinct default colors can encode the same SGR sequence.
                let key = (cell.fg, cell.bg, attrs);
                if key != style {
                    style = key;
                    next.clear();
                    append_sgr_pen(&mut next, cell.fg, cell.bg, &attrs);
                    if next != pen {
                        out.push_str("\x1b[");
                        out.push_str(&next);
                        std::mem::swap(&mut pen, &mut next);
                    }
                }
                match cell.cluster {
                    _ if cell.attrs.hidden() => out.push(' '),
                    0 => out.push(cell.c),
                    id => out.push_str(self.cluster_str(id)),
                }
            }
            if pen != reset {
                out.push_str("\x1b[0m");
            }
            if !line.wrapped {
                out.push_str("\r\n");
            }
            if out.len() > trim_at {
                // Leave at least one byte before the final cutoff, so the
                // caller still searches for the same newline even if no more
                // text is added. Back up to a UTF-8 boundary for this slice.
                let mut forget = out.len() - max_bytes - 1;
                while !out.is_char_boundary(forget) {
                    forget -= 1;
                }
                drop(out.drain(..forget));
            }
        }
        out
    }

    pub fn full_text(&self) -> String {
        self.full_span().map_or_else(String::new, |(start, end)| self.selected_text(start, end, false))
    }

    pub fn resize(&mut self, rows: usize, cols: usize) {
        let rows = rows.max(1);
        let cols = cols.max(1);
        if rows == self.rows && cols == self.cols {
            return;
        }

        if self.is_alt {
            // Drop disappearing rows first. A one-column drag should not
            // double every remaining row, but leave room for nearby steps.
            self.lines.truncate(rows);
            let target = cols.checked_next_multiple_of(16).unwrap_or(cols);
            for line in &mut self.lines {
                if line.untouched() {
                    line.set_width(cols);
                    continue;
                }
                if line.capacity() < cols && line.capacity() > target / 2 {
                    let extra = target - line.len();
                    line.reserve_exact(extra);
                }
                line.resize(cols, Cell::default());
            }
            while self.lines.len() < rows {
                self.lines.push(blank_line(cols));
            }
            self.rows = rows;
            self.cols = cols;
            self.region_top = 0;
            self.region_bottom = rows - 1;
            self.cursor.row = self.cursor.row.min(rows - 1);
            self.cursor.col = self.cursor.col.min(cols - 1);
            self.saved_cursor.row = self.saved_cursor.row.min(rows - 1);
            self.saved_cursor.col = self.saved_cursor.col.min(cols - 1);
            self.cursor.wrap_pending = false;
            self.view_offset = 0;
            return;
        }

        if cols != self.cols {
            self.reflow(cols, rows);
        } else if rows != self.rows {
            if rows < self.rows {
                // Discard rows below the cursor first. If it still wouldn't
                // fit, the prefix above it moves into history in screen order.
                self.lines.truncate(rows.max(self.cursor.row.saturating_add(1)));
                let excess = self.lines.len().saturating_sub(rows);
                if excess == 1 {
                    let mut line = self.lines.remove(0);
                    line.compact_history();
                    drop(self.push_scrollback(line));
                } else if excess > 1 {
                    // Make room before appending to avoid growing a full
                    // history when only the last few rows can survive.
                    let keep = self.scrollback_limit.saturating_sub(excess);
                    let evict = self.scrollback.len().saturating_sub(keep);
                    self.scrollback.drain(..evict);
                    let skip = excess.saturating_sub(self.scrollback_limit);
                    self.scrollback.extend(self.lines.drain(..excess).skip(skip).map(|mut line| {
                        line.compact_history();
                        line
                    }));
                    self.advance_scrollback(excess);
                }
                self.cursor.row -= excess;
            } else {
                let needed = rows - self.rows;
                let pull = needed.min(self.scrollback.len());
                // Single-line drag steps need no additional rotation.
                // History rows may be compacted; the screen needs full rows.
                let widen = |mut line: Line| {
                    // the screen edits rows in place, so it holds no packed ones
                    if line.packed_bytes().is_some() {
                        line.cells_mut();
                    }
                    if line.len() < cols {
                        // Width is unchanged; don't double the capacity of a
                        // nearly full compact history row pulled onto the screen.
                        let needed = cols - line.len();
                        line.reserve_exact(needed);
                        line.resize(cols, Cell::default());
                    }
                    line
                };
                if pull == 1 {
                    let line = self.scrollback.pop_back().unwrap();
                    self.lines.insert(0, widen(line));
                } else if pull > 1 {
                    // Append the history suffix in order, then shift the live
                    // rows once. Each line keeps its absolute id.
                    let start = self.scrollback.len() - pull;
                    self.lines.extend(self.scrollback.drain(start..).map(widen));
                    self.lines.rotate_right(pull);
                }
                self.total_scrolled -= pull as u64;
                self.cursor.row += pull;
                let remaining = needed - pull;
                for _ in 0..remaining {
                    self.lines.push(blank_line(cols));
                }
            }
            self.rows = rows;
        }

        for line in &mut self.lines {
            line.set_width(cols);
        }

        // keep custom stops where columns survive; new columns get the default cadence
        if cols < self.tab_stops.len() {
            self.tab_stops.truncate(cols);
        } else {
            for c in self.tab_stops.len()..cols {
                self.tab_stops.push(c % 8 == 0);
            }
        }
        self.region_top = 0;
        self.region_bottom = rows - 1;
        self.cursor.row = self.cursor.row.min(rows - 1);
        self.cursor.col = self.cursor.col.min(cols - 1);
        self.saved_cursor.row = self.saved_cursor.row.min(rows - 1);
        self.saved_cursor.col = self.saved_cursor.col.min(cols - 1);
        self.cursor.wrap_pending = false;
        self.view_offset = self.view_offset.min(self.scrollback.len());
    }

    /// rewrap soft-wrapped logical lines to `new_cols` across scrollback + the
    /// live screen, preserving the cursor's logical position. wide glyphs that
    /// straddle the new boundary may split (rare). sets self.cols and self.rows
    fn reflow(&mut self, new_cols: usize, target_rows: usize) {
        let cur_abs = self.scrollback.len() + self.cursor.row;
        let cur_col = self.cursor.col;
        let prompt_base = self.prompt_base();
        let mut physical: Vec<Line> = std::mem::take(&mut self.scrollback).into();
        physical.reserve_exact(self.lines.len());
        physical.append(&mut self.lines);
        // translate each retained prompt's start, input and output points into
        // rows of the old physical grid; reflow turns each into a logical-line
        // offset, then back into a row and column at the new width
        let marks = std::mem::take(&mut self.prompts);
        let mut prompt_rows: Vec<(usize, usize, usize, u8)> = Vec::with_capacity(marks.len() * 3);
        for (idx, m) in marks.iter().enumerate() {
            let points = [Some((m.line, 0)), m.input, m.output.map(|l| (l, 0))];
            for (kind, (line, col)) in points.into_iter().enumerate().filter_map(|(k, p)| Some((k as u8, p?))) {
                if let Some(row) = line.checked_sub(prompt_base).filter(|&row| row < physical.len() as u64) {
                    prompt_rows.push((row as usize, col, idx, kind));
                }
            }
        }
        prompt_rows.sort_by_key(|&(row, col, ..)| (row, col));
        // image placements ride the same translation, so a width change keeps
        // kitty graphics anchored to their content instead of dropping them
        let mut placement_rows: Vec<(usize, Placement)> = self
            .placements
            .drain(..)
            .filter_map(|pl| {
                pl.abs_line
                    .checked_sub(prompt_base)
                    .filter(|&row| row < physical.len() as u64)
                    .map(|row| (row as usize, pl))
            })
            .collect();
        placement_rows.sort_by_key(|&(row, pl)| (row, pl.col));

        // drop blank lines below the content/cursor so empty screen space can't
        // push real content into scrollback when the width shrinks
        let last_content = physical
            .iter()
            .rposition(|l| !l.untouched() && l.iter().any(|c| *c != Cell::default()))
            .unwrap_or(0);
        physical.truncate(last_content.max(cur_abs) + 1);

        // measure logical lines in place across soft-wraps; record the
        // cursor's logical line index + character offset within it
        let mut logical = Vec::with_capacity(physical.len());
        let mut total_rows = 0usize;
        let mut scratch = Vec::new();
        let mut prompt_offsets: Vec<(usize, usize, usize, u8)> = Vec::with_capacity(prompt_rows.len());
        let mut placement_offsets: Vec<(usize, usize, Placement)> =
            Vec::with_capacity(placement_rows.len());
        let mut next_prompt = 0usize;
        let mut next_pl = 0usize;
        let (mut cur_logical, mut cur_offset, mut found) = (0usize, 0usize, false);
        let mut i = 0;
        while i < physical.len() {
            let li = logical.len();
            let first = i;
            let mut len = 0usize;
            loop {
                while let Some(&(row, col, idx, kind)) = prompt_rows.get(next_prompt) {
                    if row != i {
                        break;
                    }
                    prompt_offsets.push((li, len + col, idx, kind));
                    next_prompt += 1;
                }
                while let Some(&(row, pl)) = placement_rows.get(next_pl) {
                    if row != i {
                        break;
                    }
                    placement_offsets.push((li, len + pl.col, pl));
                    next_pl += 1;
                }
                if i == cur_abs && !found {
                    cur_logical = li;
                    cur_offset = len + cur_col;
                    found = true;
                }
                let wrapped = physical[i].wrapped;
                len += physical[i].len();
                i += 1;
                if !wrapped || i >= physical.len() {
                    break;
                }
            }
            // trim trailing blanks, but never past the cursor on its own line
            let keep = if found && cur_logical == li { cur_offset } else { 0 };
            // Once it fits in one row, any remaining default cells would
            // just be put back at the same positions. Preserve the genuine
            // trimmed length for a fallback cursor outside the old grid.
            let keep = if found || i < physical.len() { keep.max(new_cols) } else { keep };
            if len > keep {
                'trim: for line in physical[first..i].iter().rev() {
                    if line.untouched() {
                        len -= line.len().min(len - keep);
                        if len == keep {
                            break;
                        }
                        continue;
                    }
                    for cell in line.read_cells(&mut scratch).iter().rev() {
                        if len == keep || *cell != Cell::default() {
                            break 'trim;
                        }
                        len -= 1;
                    }
                }
            }
            let segments = len.div_ceil(new_cols).max(1);
            total_rows += segments;
            logical.push((i - first, len, segments));
        }
        if !found {
            cur_logical = logical.len().saturating_sub(1);
            cur_offset = logical.get(cur_logical).map_or(0, |&(_, len, _)| len);
        }

        // A narrow split can generate many more rows than fit in history.
        // Keep the original coordinates for cursor, marks and placements,
        // but only materialize the suffix that survives eviction.
        let evicted = total_rows.saturating_sub(target_rows).saturating_sub(self.scrollback_limit);
        let mut np = Vec::with_capacity(total_rows - evicted);
        let mut next_row = 0usize;
        let mut new_cur_abs = 0usize;
        let mut new_prompts: Vec<Option<PromptMark>> = vec![None; marks.len()];
        let mut new_placements: Vec<Placement> = Vec::with_capacity(placement_offsets.len());
        let mut next_prompt = 0usize;
        let mut next_pl = 0usize;
        // rows before this index end up in history, which keeps them compact
        let history = (total_rows - evicted).saturating_sub(target_rows);
        let mut source = physical.into_iter();
        for (li, (count, len, segments)) in logical.into_iter().enumerate() {
            let start = next_row;
            next_row += segments;
            if count == 1 && segments == 1 && start >= evicted {
                // Keep the old buffer for an unbroken row. Request the
                // actual width, not geometric growth for every line.
                let mut source_row = source.next().unwrap();
                if source_row.packed_bytes().is_some() && !source_row.wrapped && len == source_row.len() && np.len() < history {
                    // an unbroken history row stays packed as it is
                    source_row.compact_history();
                    np.push(source_row);
                } else if source_row.untouched() {
                    np.push(if np.len() < history { Line::new(Vec::new(), false) } else { blank_line(new_cols) });
                } else {
                    let mut row = Line::new(source_row.into_cells(), false);
                    row.truncate(len);
                    if np.len() < history {
                        row.compact_history();
                    } else {
                        let room = new_cols - row.len();
                        row.reserve_exact(room);
                        row.resize(new_cols, Cell::default());
                        row.shrink_to_fit();
                    }
                    np.push(row);
                }
            } else {
                let rows = source.by_ref().take(count);
                if next_row <= evicted {
                    rows.for_each(drop);
                } else {
                    let skip = evicted.saturating_sub(start) * new_cols;
                    let first = np.len();
                    rewrap_rows(rows, skip, len, new_cols, next_row - evicted <= history, &mut np);
                    let kept = np.len().min(history);
                    for row in np.get_mut(first..kept).into_iter().flatten() {
                        row.compact_history();
                    }
                }
            }
            while let Some(&(prompt_li, offset, idx, kind)) = prompt_offsets.get(next_prompt) {
                if prompt_li != li {
                    break;
                }
                let line = (start + (offset / new_cols).min(segments - 1)) as u64;
                let col = (offset % new_cols).min(new_cols - 1);
                match kind {
                    0 => new_prompts[idx] = Some(PromptMark { line, exit: marks[idx].exit, ..Default::default() }),
                    1 => {
                        if let Some(m) = new_prompts[idx].as_mut() {
                            m.input = Some((line, col));
                        }
                    }
                    _ => {
                        if let Some(m) = new_prompts[idx].as_mut() {
                            m.output = Some(line);
                        }
                    }
                }
                next_prompt += 1;
            }
            while let Some(&(pl_li, offset, pl)) = placement_offsets.get(next_pl) {
                if pl_li != li {
                    break;
                }
                new_placements.push(Placement {
                    abs_line: (start + (offset / new_cols).min(segments - 1)) as u64,
                    col: offset % new_cols,
                    ..pl
                });
                next_pl += 1;
            }
            if li == cur_logical {
                new_cur_abs = start + cur_offset / new_cols;
            }
        }
        if np.is_empty() {
            np.push(blank_line(new_cols));
        }
        new_cur_abs = new_cur_abs.saturating_sub(evicted).min(np.len() - 1);

        // the last `target_rows` physical lines become the live screen; rest -> scrollback
        let rows = target_rows;
        let live_start = np.len().saturating_sub(rows);
        self.lines = np.split_off(live_start);
        self.scrollback = np.into();
        while self.lines.len() < rows {
            self.lines.push(blank_line(new_cols));
        }

        self.cursor.row = new_cur_abs.saturating_sub(live_start).min(rows - 1);
        self.cursor.col = (cur_offset % new_cols).min(new_cols - 1);
        self.cursor.wrap_pending = false;
        self.cols = new_cols;
        self.rows = rows;
        let evicted = evicted as u64;
        self.prompts.clear();
        for m in new_prompts.into_iter().flatten().filter_map(|m| {
            Some(PromptMark {
                line: m.line.checked_sub(evicted)?,
                input: m.input.and_then(|(l, c)| Some((l.checked_sub(evicted)?, c))),
                output: m.output.and_then(|l| l.checked_sub(evicted)),
                ..m
            })
        }) {
            if self.prompts.back().map(|p| p.line) != Some(m.line) {
                self.prompts.push_back(m);
            }
        }
        // placements were remapped alongside the prompts; drop only the ones
        // whose lines the eviction above trimmed away
        self.placements = new_placements
            .into_iter()
            .filter_map(|pl| {
                pl.abs_line.checked_sub(evicted).map(|line| Placement { abs_line: line, ..pl })
            })
            .collect();
        self.total_scrolled = self.scrollback.len() as u64;
        self.reflow_gen = self.reflow_gen.wrapping_add(1);
        self.view_offset = 0;
    }

    fn push_scrollback(&mut self, line: Line) -> Option<Line> {
        // A full history only ever needs one extra slot before eviction.
        // Bound its final growth without preallocating on a fresh pane.
        let cap = self.scrollback.capacity();
        if self.scrollback.len() == cap {
            let needed = self.scrollback_limit.saturating_add(1);
            if cap > needed / 2 && cap < needed {
                self.scrollback.reserve_exact(needed - cap);
            }
        }
        self.scrollback.push_back(line);
        let mut evicted = None;
        while self.scrollback.len() > self.scrollback_limit {
            evicted = self.scrollback.pop_front();
        }
        self.advance_scrollback(1);
        evicted
    }

    fn advance_scrollback(&mut self, n: usize) {
        self.total_scrolled += n as u64;
        // A scrolled view stays anchored as new lines enter history.
        if self.view_offset > 0 {
            self.view_offset = (self.view_offset + n).min(self.scrollback.len());
        }
        self.prune_prompts();
    }

    /// absolute index of the oldest retained line (scrollback front)
    fn prompt_base(&self) -> u64 {
        self.abs_base()
    }

    fn prune_prompts(&mut self) {
        let base = self.prompt_base();
        while self.prompts.front().is_some_and(|m| m.line < base) {
            self.prompts.pop_front();
        }
    }

    /// record a prompt start (OSC 133 ;A) at the current cursor row; keeps the
    /// list strictly ascending, dropping any later marks an in-place redraw
    /// (e.g. a screen clear) has invalidated
    pub fn mark_prompt(&mut self) {
        let abs = self.total_scrolled + self.cursor.row as u64;
        while self.prompts.back().is_some_and(|m| m.line >= abs) {
            self.prompts.pop_back();
        }
        self.prompts.push_back(PromptMark { line: abs, ..Default::default() });
    }

    /// the typed command starts here (OSC 133 ;B)
    pub fn mark_input(&mut self) {
        let at = (self.total_scrolled + self.cursor.row as u64, self.cursor.col);
        if let Some(m) = self.prompts.back_mut().filter(|m| m.line <= at.0) {
            m.input = Some(at);
        }
    }

    /// the command's output starts on the cursor's line (OSC 133 ;C)
    pub fn mark_output(&mut self) {
        let at = self.total_scrolled + self.cursor.row as u64;
        let col = self.cursor.col;
        if let Some(m) = self.prompts.back_mut().filter(|m| m.line <= at) {
            m.output = Some(at);
            // a shell that sends B together with C (fish) never said where the
            // typed command began; the prompt text must not pass for it
            if m.input == Some((at, col)) {
                m.input = None;
            }
        }
    }

    /// a hand-placed mark on the cursor's line, for jumping back to later
    pub fn add_mark(&mut self) {
        let abs = self.total_scrolled + self.cursor.row as u64;
        let at = self.prompts.partition_point(|m| m.line < abs);
        if self.prompts.get(at).map(|m| m.line) != Some(abs) {
            self.prompts.insert(at, PromptMark { line: abs, ..Default::default() });
        }
    }

    pub fn clear_marks(&mut self) {
        self.prompts.clear();
    }

    /// command blocks oldest first, each ending where the next prompt starts
    pub fn command_blocks(&self) -> impl DoubleEndedIterator<Item = CommandBlock> + '_ {
        self.prompts
            .iter()
            .enumerate()
            .map(|(i, &mark)| CommandBlock { mark, end: self.prompts.get(i + 1).map(|m| m.line) })
    }

    /// the block a reader is looking at: the one holding the viewport's middle
    /// row while scrolled back, else the newest block that ran a command
    pub fn focused_block(&self) -> Option<CommandBlock> {
        if self.view_offset > 0 {
            let mid = self.viewport_to_abs(self.rows / 2);
            return self.command_blocks().rev().find(|b| b.mark.line <= mid);
        }
        self.command_blocks().rev().find(|b| self.output_start(b).is_some())
    }

    /// first line of a block's output: where the shell said (C), or for
    /// shells that only mark the prompt (pwsh, cmd) the line after the typed
    /// command once the next prompt shows it finished
    fn output_start(&self, b: &CommandBlock) -> Option<u64> {
        if let Some(line) = b.mark.output {
            return Some(line);
        }
        b.end?;
        let mut line = b.mark.input?.0;
        while self.stored_at_abs(line).is_some_and(|l| l.wrapped) {
            line += 1;
        }
        Some(line + 1)
    }

    /// the command line a block ran; empty when the shell never marked where
    /// the typed command begins
    pub fn command_text(&self, b: &CommandBlock) -> String {
        self.command_text_into(b, &mut String::new()).to_string()
    }

    /// Reuse storage while scanning history; the returned slice is trimmed,
    /// not necessarily the whole buffer.
    pub(crate) fn command_text_into<'a>(&self, b: &CommandBlock, scratch: &'a mut String) -> &'a str {
        scratch.clear();
        let (Some(start), Some(out)) = (b.mark.input, self.output_start(b)) else {
            return "";
        };
        let last = out.saturating_sub(1).max(start.0);
        // Most commands use just the start of the row. Don't copy its blank
        // suffix into a temporary string only to trim it off again.
        let end = self.stored_at_abs(last).and_then(|line| line.last_text_col()).unwrap_or(0);
        if last == start.0 && end < start.1 {
            return "";
        }
        self.append_selection::<false>(scratch, start, (last, end), false);
        scratch.trim()
    }

    /// inclusive span of a block's output, None when it printed nothing yet
    pub fn output_span(&self, b: &CommandBlock) -> Option<((u64, usize), (u64, usize))> {
        let from = self.output_start(b)?;
        let live_end = self.abs_base() + self.total_lines().saturating_sub(1) as u64;
        let to = b.end.map_or(live_end, |e| e.saturating_sub(1)).min(live_end);
        // skip blank rows the shell left before the next prompt
        let to = (from..=to).rev().find(|&l| {
            self.stored_at_abs(l).and_then(Line::last_text_col).is_some()
        })?;
        Some(((from, 0), (to, self.cols)))
    }

    /// stamp the newest prompt mark with its command's exit code (OSC 133 ;D)
    pub fn set_last_prompt_exit(&mut self, code: Option<i32>) {
        if code.is_some()
            && let Some(m) = self.prompts.back_mut()
        {
            m.exit = code;
        }
    }

    /// retained OSC 133 prompt rows as indices into the complete visible history
    /// (scrollback first, then the live screen) with each command's exit code,
    /// in chronological order
    pub fn prompt_rows(&self) -> impl Iterator<Item = (usize, Option<i32>)> + '_ {
        let base = self.prompt_base();
        let total = self.total_lines();
        self.prompts.iter().filter_map(move |m| {
            m.line
                .checked_sub(base)
                .and_then(|row| (row < total as u64).then_some((row as usize, m.exit)))
        })
    }

    /// scroll to the next (forward) or previous prompt mark relative to the
    /// current viewport top; returns true if the view moved
    pub fn jump_prompt(&mut self, forward: bool) -> bool {
        if self.prompts.is_empty() {
            return false;
        }
        let base = self.prompt_base();
        let total = self.total_lines() as u64;
        let top_g = total.saturating_sub((self.rows + self.view_offset) as u64);
        // reference the viewport center, where scroll_to_global parks the focused
        // prompt — stepping off the top would re-select the same mark
        let cur_abs = base + top_g + (self.rows / 2) as u64;
        // skip a mark exactly at the viewport center in either direction
        let target = if self.prompts.len() <= 64 {
            // Short histories fit in a few KiB and are faster to scan.
            if forward {
                self.prompts.iter().find(|m| m.line > cur_abs)
            } else {
                self.prompts.iter().rev().find(|m| m.line < cur_abs)
            }
        } else if forward {
            self.prompts.get(self.prompts.partition_point(|m| m.line <= cur_abs))
        } else {
            self.prompts
                .partition_point(|m| m.line < cur_abs)
                .checked_sub(1)
                .and_then(|i| self.prompts.get(i))
        };
        if let Some(mark) = target {
            let g = mark.line.saturating_sub(base) as usize;
            self.scroll_to_global(g);
            true
        } else {
            false
        }
    }

    /// set the scrollback cap, trimming existing history so a lower limit
    /// takes effect immediately rather than only on the next eviction
    pub fn set_scrollback_limit(&mut self, n: usize) {
        let lowered = n < self.scrollback_limit;
        self.scrollback_limit = n;
        while self.scrollback.len() > n {
            self.scrollback.pop_front();
        }
        self.prune_prompts();
        self.view_offset = self.view_offset.min(self.scrollback.len());
        // Keep enough room for the surviving history, live prompt marks,
        // and one push before eviction. Avoid reallocating for small changes.
        if lowered {
            let lines = n.saturating_add(1);
            let marks = n.saturating_add(self.rows);
            if self.scrollback.capacity() > lines.saturating_mul(2).max(512) {
                self.scrollback.shrink_to(lines);
            }
            if self.prompts.capacity() > marks.saturating_mul(2).max(512) {
                self.prompts.shrink_to(marks);
            }
        }
    }

    pub fn set_scroll_region(&mut self, top: usize, bottom: usize) {
        let top = top.min(self.rows - 1);
        let bottom = bottom.min(self.rows - 1);
        // xterm ignores an invalid region (top >= bottom) entirely — no region
        // change and no cursor move
        if top >= bottom {
            return;
        }
        self.region_top = top;
        self.region_bottom = bottom;
        // decstbm homes the cursor: the screen's top-left, or the region's in origin mode
        self.cursor.row = if self.origin_mode { self.region_top } else { 0 };
        self.cursor.col = 0;
        self.cursor.wrap_pending = false;
    }

    pub fn save_cursor(&mut self) {
        self.saved_cursor = self.cursor;
        self.saved_origin = self.origin_mode;
    }

    pub fn restore_cursor(&mut self) {
        self.cursor = self.saved_cursor;
        self.origin_mode = self.saved_origin;
        self.cursor.row = self.cursor.row.min(self.rows - 1);
        self.cursor.col = self.cursor.col.min(self.cols - 1);
    }

    /// put_char for each byte of a run of printable ASCII
    pub fn put_ascii(&mut self, mut run: &[u8]) {
        while let Some(&first) = run.first() {
            let n = run.len().min(self.room());
            if n == 0 {
                self.put_char(char::from(first));
                run = &run[1..];
                continue;
            }
            self.print_run(|cells, space| {
                fill_cells(&mut cells[..n], space);
                for (cell, &b) in cells.iter_mut().zip(&run[..n]) {
                    cell.c = char::from(b);
                }
                n
            });
            run = &run[n..];
        }
    }

    /// store the start of `text` up to the margin, and return how many bytes
    /// of it. 0 when its first char has to go through put_char
    pub fn put_text(&mut self, text: &str) -> usize {
        if text.chars().next().is_none_or(|c| char_width(c) == 0) || self.room() == 0 {
            return 0;
        }
        let mut len = 0;
        self.print_run(|cells, space| {
            let mut at = 0;
            for c in text.chars() {
                let width = char_width(c);
                if width == 0 || at + width > cells.len() || matches!(c, '\u{80}'..='\u{9f}' | crate::image::PLACEHOLDER) {
                    break;
                }
                cells[at] = Cell { c, ..space };
                if width == 2 {
                    cells[at + 1] = Cell { c: '\0', ..space };
                }
                at += width;
                len += c.len_utf8();
            }
            at
        });
        len
    }

    /// how many columns from the cursor on a run of text can fill as it is.
    /// 0 when the next char wraps, inserts, or can change the cell before
    fn room(&self) -> usize {
        let Cursor { row, col, wrap_pending, .. } = self.cursor;
        if wrap_pending || self.insert_mode {
            return 0;
        }
        let line = self.lines[row].cells();
        let joins = self.prev_glyph_cell().is_some_and(|(_, prev)| {
            let Cell { c, cluster, .. } = line[prev];
            c == crate::image::PLACEHOLDER || (cluster != 0 && self.cluster_str(cluster).ends_with('\u{200D}'))
        });
        if line[col].c == '\0' || joins { 0 } else { self.cols - col }
    }

    /// let `write` print from the cursor to the margin, given a space in the
    /// current style, and step over the columns it returns
    fn print_run(&mut self, write: impl FnOnce(&mut [Cell], Cell) -> usize) {
        let Cursor { row, col, fg, bg, attrs, link, .. } = self.cursor;
        let cols = self.cols;
        let space = Cell { c: ' ', fg, bg, attrs, link, cluster: 0 };
        let mut end = col;
        self.lines[row].write_run(col, |cells| {
            end += write(&mut cells[col..cols], space);
            // the run ends on the lead of a wide pair: blank its continuation
            let split = end > col && end < cols && cells[end].c == '\0';
            if split {
                cells[end] = space;
            }
            end + usize::from(split)
        });
        self.cursor.col = end.min(cols - 1);
        self.cursor.wrap_pending = end == cols && self.autowrap;
    }

    pub fn put_char(&mut self, c: char) {
        let w = char_width(c);
        // zero-width (combining marks, ZWJ, variation selectors): fold into the
        // previous cell's grapheme cluster instead of dropping
        if w == 0 {
            self.append_combining(c);
            return;
        }
        if self.join_previous(c) {
            return;
        }
        if self.cursor.wrap_pending {
            self.cursor.wrap_pending = false;
            // DECAWM off pins the cursor at the margin: prints overwrite the
            // last column instead of wrapping
            if self.autowrap {
                self.lines[self.cursor.row].wrapped = true;
                self.cursor.col = 0;
                self.linefeed();
            }
        }
        // a double-width glyph that won't fit in the last column wraps first
        if w == 2 && self.cursor.col + 2 > self.cols {
            if self.autowrap {
                self.lines[self.cursor.row].wrapped = true;
                self.cursor.col = 0;
                self.linefeed();
            } else {
                self.cursor.col = self.cols.saturating_sub(2);
            }
        }
        // IRM: shift the rest of the line right so the glyph is inserted, not
        // overwritten (the blanks it opens are filled by the write below)
        if self.insert_mode {
            self.insert_chars(w);
        }
        let row = self.cursor.row;
        let col = self.cursor.col;
        let cols = self.cols;
        let (fg, bg, attrs, link) = (self.cursor.fg, self.cursor.bg, self.cursor.attrs, self.cursor.link);
        let space = Cell { c: ' ', fg, bg, attrs, link, cluster: 0 };
        let line = self.lines[row].cells_near(col.saturating_sub(1)..col + w + 1);
        // reconcile a wide pair we're partially overwriting so no orphan lead or
        // continuation cell is left behind to render as a phantom gap
        if col + 1 < cols && line[col + 1].c == '\0' {
            line[col + 1] = space;
        }
        if col > 0 && line[col].c == '\0' {
            line[col - 1] = space;
        }
        line[col] = Cell { c, ..space };
        if w == 2 && col + 1 < cols {
            // claiming col+1 may take the lead of another wide pair: blank its continuation
            if col + 2 < cols && line[col + 2].c == '\0' {
                line[col + 2] = space;
            }
            // continuation cell marks the second half of a wide glyph
            line[col + 1] = Cell { c: '\0', ..space };
        }
        if col + w >= cols {
            self.cursor.col = self.cols - 1;
            self.cursor.wrap_pending = self.autowrap;
        } else {
            self.cursor.col += w;
        }
    }

    pub fn carriage_return(&mut self) {
        self.cursor.col = 0;
        self.cursor.wrap_pending = false;
    }

    pub fn backspace(&mut self) {
        if self.cursor.wrap_pending {
            self.cursor.wrap_pending = false;
        } else {
            self.cursor.col = self.cursor.col.saturating_sub(1);
        }
    }

    pub fn tab(&mut self) {
        self.tab_forward(1);
    }

    /// CHT / HT: advance to the nth next tab stop, pinned at the last column
    pub fn tab_forward(&mut self, n: usize) {
        let mut col = self.cursor.col;
        for _ in 0..n.max(1) {
            match (col + 1..self.cols).find(|&c| self.tab_stops.get(c).copied().unwrap_or(false)) {
                Some(c) => col = c,
                None => {
                    col = self.cols - 1;
                    break;
                }
            }
        }
        self.cursor.col = col;
        self.cursor.wrap_pending = false;
    }

    /// CBT: move back to the nth previous tab stop, pinned at column 0
    pub fn tab_backward(&mut self, n: usize) {
        let mut col = self.cursor.col;
        for _ in 0..n.max(1) {
            match (0..col).rev().find(|&c| self.tab_stops.get(c).copied().unwrap_or(false)) {
                Some(c) => col = c,
                None => {
                    col = 0;
                    break;
                }
            }
        }
        self.cursor.col = col;
        self.cursor.wrap_pending = false;
    }

    /// DECALN: fill the screen with 'E', reset the margins and origin mode,
    /// and home the cursor — the vttest alignment pattern
    pub fn screen_alignment_test(&mut self) {
        let cell = Cell {
            c: 'E',
            ..Cell::default()
        };
        for line in &mut self.lines {
            line.iter_mut().for_each(|c| *c = cell);
            line.wrapped = false;
        }
        self.region_top = 0;
        self.region_bottom = self.rows - 1;
        self.origin_mode = false;
        self.cursor.row = 0;
        self.cursor.col = 0;
        self.cursor.wrap_pending = false;
    }

    /// HTS: set a tab stop at the cursor column
    pub fn set_tab_stop(&mut self) {
        let col = self.cursor.col;
        if col < self.tab_stops.len() {
            self.tab_stops[col] = true;
        }
    }

    /// TBC: 0 clears the stop at the cursor, 3 clears every stop
    pub fn clear_tab_stops(&mut self, mode: u16) {
        match mode {
            0 => {
                let col = self.cursor.col;
                if col < self.tab_stops.len() {
                    self.tab_stops[col] = false;
                }
            }
            3 => self.tab_stops.iter_mut().for_each(|s| *s = false),
            _ => {}
        }
    }

    /// move down one line, scrolling the region if at the bottom (LF/IND)
    pub fn linefeed(&mut self) {
        if self.cursor.row == self.region_bottom {
            self.scroll_up(1);
        } else if self.cursor.row + 1 < self.rows {
            self.cursor.row += 1;
        }
        self.cursor.wrap_pending = false;
    }

    /// move up one line, scrolling the region down if at the top (RI)
    pub fn reverse_index(&mut self) {
        if self.cursor.row == self.region_top {
            self.scroll_down(1);
        } else {
            self.cursor.row = self.cursor.row.saturating_sub(1);
        }
        self.cursor.wrap_pending = false;
    }

    pub fn scroll_up(&mut self, n: usize) {
        let region = &mut self.lines[self.region_top..=self.region_bottom];
        let n = n.min(region.len());
        // Move only the region once. The displaced rows land at its end
        // in the order they must enter scrollback.
        region.rotate_left(n);
        if self.region_top != 0 {
            let start = region.len() - n;
            for line in &mut region[start..] {
                line.reset_blank();
            }
            return;
        }
        for i in self.region_bottom + 1 - n..=self.region_bottom {
            let cols = self.cols;
            let line = &mut self.lines[i];
            if self.scrollback_limit > 0 {
                // history gets a packed copy of the text; the screen keeps
                // the row's buffer as its new blank row
                let used = line.used_len();
                let text = if used == 0 { &[][..] } else { &line[..used] };
                let kept = Line::packed(text, line.seams(), if line.wrapped { line.len() } else { used }, line.wrapped, line.blank);
                if line.len() == cols {
                    if used > 0 {
                        clear_cells(&mut line.cells_mut()[..used]);
                    }
                    // every cell is default again, as after reset_blank
                    line.wrapped = false;
                    line.blank = true;
                    line.set_default_tail(cols);
                    line.store = Store::Cells { seams: 0 };
                } else {
                    *line = blank_line(cols);
                }
                drop(self.push_scrollback(kept));
                continue;
            }
            // The empty placeholder allocates nothing while we move the row.
            let removed = std::mem::replace(&mut self.lines[i], blank_line(0));
            self.lines[i] = match self.push_scrollback(removed) {
                // Alt-screen history can retain a previous width across resize.
                Some(mut line) if line.len() == self.cols => {
                    line.reset_blank();
                    line
                }
                _ => blank_line(self.cols),
            };
        }
    }

    pub fn scroll_down(&mut self, n: usize) {
        let region = &mut self.lines[self.region_top..=self.region_bottom];
        let n = n.min(region.len());
        region.rotate_right(n);
        for line in &mut region[..n] {
            line.reset_blank();
        }
    }

    pub fn goto(&mut self, row: usize, col: usize) {
        self.cursor.row = row.min(self.rows - 1);
        self.cursor.col = col.min(self.cols - 1);
        self.cursor.wrap_pending = false;
    }

    /// cursor addressing (CUP / HVP / VPA) honoring DECOM: in origin mode the
    /// row is relative to the scroll region top and clamped within it
    pub fn goto_addressed(&mut self, row: usize, col: usize) {
        self.cursor.row = if self.origin_mode {
            (self.region_top + row).min(self.region_bottom)
        } else {
            row.min(self.rows - 1)
        };
        self.cursor.col = col.min(self.cols - 1);
        self.cursor.wrap_pending = false;
    }

    /// DECOM toggle; per spec it homes the cursor to the addressable area's top
    pub fn set_origin_mode(&mut self, on: bool) {
        self.origin_mode = on;
        self.cursor.row = if on { self.region_top } else { 0 };
        self.cursor.col = 0;
        self.cursor.wrap_pending = false;
    }

    pub fn move_up(&mut self, n: usize) {
        // cuu stops at the top margin only when the cursor starts at or below
        // it; from above the margin it stops at the top of the screen (xterm)
        let floor = if self.cursor.row >= self.region_top { self.region_top } else { 0 };
        self.cursor.row = self.cursor.row.saturating_sub(n).max(floor);
        self.cursor.wrap_pending = false;
    }

    pub fn move_down(&mut self, n: usize) {
        // symmetric to move_up: cud stops at the bottom margin only when the
        // cursor starts at or above it, else at the bottom of the screen
        let ceil = if self.cursor.row <= self.region_bottom {
            self.region_bottom
        } else {
            self.rows - 1
        };
        self.cursor.row = (self.cursor.row + n).min(ceil);
        self.cursor.wrap_pending = false;
    }

    pub fn move_left(&mut self, n: usize) {
        self.cursor.col = self.cursor.col.saturating_sub(n);
        self.cursor.wrap_pending = false;
    }

    pub fn move_right(&mut self, n: usize) {
        self.cursor.col = (self.cursor.col + n).min(self.cols - 1);
        self.cursor.wrap_pending = false;
    }

    /// erase in line: 0 = cursor..end, 1 = start..=cursor, 2 = whole line
    pub fn erase_in_line(&mut self, mode: u16) {
        let col = self.cursor.col;
        let range = match mode {
            0 if col < self.cols => col..self.cols,
            1 => 0..col.saturating_add(1).min(self.cols),
            2 => 0..self.cols,
            _ => return,
        };
        let blank = self.blank_cell();
        let line = &mut self.lines[self.cursor.row];
        if !line.already_blank(&blank) {
            let len = line.len();
            let tail = usize::from(line.blank_tail);
            let clears_end = range.end == len && blank.is_default();
            let end = if clears_end { range.start.max(len - tail) } else { range.end };
            if range.start < end {
                line.write_run(range.start, |cells| {
                    fill_cells(&mut cells[range.start..end], blank);
                    end
                });
            }
            line.blank = range == (0..len);
            line.set_default_tail(if clears_end { tail.max(range.len()) } else { tail.min(len - range.end) });
        }
    }

    /// erase in display: 0 = cursor..end, 1 = start..=cursor, 2/3 = whole screen
    pub fn erase_in_display(&mut self, mode: u16) {
        let row = self.cursor.row;
        let rows = match mode {
            0 => {
                self.erase_in_line(0);
                row + 1..self.rows
            }
            1 => {
                self.erase_in_line(1);
                0..row
            }
            2 | 3 => {
                // a full screen clear also removes any image placements
                self.placements.clear();
                // ED 3 (xterm) additionally erases the saved-lines buffer —
                // `clear`, `printf '\e[3J'`, and shell clear-scrollback rely on it
                if mode == 3 {
                    self.discard_scrollback();
                }
                0..self.rows
            }
            _ => return,
        };
        let blank = self.blank_cell();
        self.cleared |= blank == Cell::default();
        // For very narrow rows direct stores beat a copy per row. Otherwise
        // fill once in the current colors and copy just the cells, leaving
        // each row's own wrapped flag and allocation intact.
        let lines = &mut self.lines[rows];
        if self.cols <= 8 {
            for line in lines {
                line.cells_mut()[..self.cols].fill(blank);
                line.blank = self.cols == line.len();
            }
        } else if let Some((first, rest)) = lines.split_first_mut() {
            if !first.already_blank(&blank) {
                first.cells_mut()[..self.cols].fill(blank);
                first.blank = self.cols == first.len();
            }
            // an untouched first row stays unallocated unless a later row needs its cells
            let mut template = None;
            for line in rest {
                if !line.already_blank(&blank) {
                    let template = *template.get_or_insert_with(|| &first.cells()[..self.cols]);
                    line.cells_mut()[..self.cols].copy_from_slice(template);
                    line.blank = self.cols == line.len();
                }
            }
        }
    }

    /// insert n blank chars at cursor, shifting the rest of the line right (ICH)
    pub fn insert_chars(&mut self, n: usize) {
        let col = self.cursor.col;
        let n = n.min(self.cols - col);
        if n == 0 {
            return;
        }
        let blank = self.blank_cell();
        let line: &mut Vec<Cell> = &mut self.lines[self.cursor.row];
        // Don't grow a fixed-width row just to truncate it. A recycled alt
        // row can still have its pre-resize width: in that case preserve
        // the length that n inserts clipped to the current margin would give.
        if line.len() != self.cols {
            line.resize((line.len() + n).min(self.cols), blank);
        }
        let tail = &mut line[col..];
        let keep = tail.len() - n;
        tail.copy_within(..keep, n);
        tail[..n].fill(blank);
    }

    /// delete n chars at cursor, shifting the rest of the line left (DCH)
    pub fn delete_chars(&mut self, n: usize) {
        let col = self.cursor.col;
        let n = n.min(self.cols - col);
        if n == 0 {
            return;
        }
        let blank = self.blank_cell();
        let tail = &mut self.lines[self.cursor.row][col..];
        // DCH leaves the row length unchanged, even for recycled rows.
        let n = n.min(tail.len());
        let keep = tail.len() - n;
        tail.copy_within(n.., 0);
        tail[keep..].fill(blank);
    }

    /// erase n chars from the cursor in place (ECH); fills with the current
    /// sgr background so erase-with-bce matches every other erase op
    pub fn erase_chars(&mut self, n: usize) {
        let row = self.cursor.row;
        let col = self.cursor.col;
        let blank = self.blank_cell();
        let end = (col + n).min(self.cols);
        for c in col..end {
            self.lines[row][c] = blank;
        }
    }

    /// insert n blank lines at cursor row within the region (IL)
    pub fn insert_lines(&mut self, n: usize) {
        let row = self.cursor.row;
        if row < self.region_top || row > self.region_bottom {
            return;
        }
        let region = &mut self.lines[row..=self.region_bottom];
        let n = n.min(region.len());
        region.rotate_right(n);
        blank_rows(&mut region[..n], self.cols);
    }

    /// delete n lines at cursor row within the region (DL)
    pub fn delete_lines(&mut self, n: usize) {
        let row = self.cursor.row;
        if row < self.region_top || row > self.region_bottom {
            return;
        }
        let region = &mut self.lines[row..=self.region_bottom];
        let n = n.min(region.len());
        region.rotate_left(n);
        let start = region.len() - n;
        blank_rows(&mut region[start..], self.cols);
    }

    fn blank_cell(&self) -> Cell {
        // erasing uses the current background color per the VT spec. without
        // one the cell is a default cell, which reflow and history can trim
        let fg = if self.cursor.bg == Color::DefaultBg { Color::Default } else { self.cursor.fg };
        Cell { fg, bg: self.cursor.bg, ..BLANK }
    }

    /// set the active OSC 8 hyperlink (None or empty ends it); printed cells
    /// carry the interned id
    pub fn set_link(&mut self, uri: Option<&str>) {
        self.cursor.link = match uri {
            Some(u) if !u.is_empty() => self.intern_link(u),
            _ => 0,
        };
    }

    fn intern_link(&mut self, uri: &str) -> u16 {
        if uri.len() > MAX_LINK_BYTES {
            return 0;
        }
        // Small tables stay allocation-free beyond the targets themselves.
        let indexed = self.links.len() > LINEAR_LINKS;
        let end = if indexed { FIRST_INDEXED_LINK } else { self.links.len() };
        if let Some(i) = self.links[1..end].iter().position(|l| l.as_ref() == uri) {
            return (i + 1) as u16;
        }
        if indexed {
            let index = self.link_index.get_or_insert_with(Default::default);
            return index.intern::<FIRST_INDEXED_LINK, MAX_LINKS>(&mut self.links, uri);
        }
        let id = self.links.len() as u16;
        self.links.push(uri.into());
        id
    }

    fn intern_cluster(&mut self, s: &str) -> u32 {
        if s.is_empty() {
            return 0;
        }
        // A few recurring accents and emoji are common. Avoid allocating
        // a reverse index until there are enough entries to warrant one.
        if self.clusters.len() <= LINEAR_CLUSTERS {
            if let Some(i) = self.clusters[1..].iter().position(|text| text.as_ref() == s) {
                return (i + 1) as u32;
            }
            let id = self.clusters.len() as u32;
            self.clusters.push(s.into());
            return id;
        }
        // A full table still resolves known clusters; new ones fall back
        // to the base character (ID 0). Keep the original sentinel and cap.
        let index = self.cluster_index.get_or_insert_with(Default::default);
        index.intern(&mut self.clusters, s)
    }

    /// the grapheme string for a cluster id (empty for 0 or out of range)
    pub fn cluster_str(&self, id: u32) -> &str {
        if id == 0 {
            return "";
        }
        self.clusters.get(id as usize).map(AsRef::as_ref).unwrap_or("")
    }

    /// the cell the last glyph landed in: the cursor column when a wrap is
    /// pending (e.g. a wide glyph at end-of-line), else the cell just before
    /// the cursor, stepping off a wide glyph's '\0' continuation to its lead
    fn prev_glyph_cell(&self) -> Option<(usize, usize)> {
        let row = self.cursor.row;
        let mut col = if self.cursor.wrap_pending {
            self.cursor.col
        } else if self.cursor.col == 0 {
            return None;
        } else {
            self.cursor.col - 1
        };
        if col > 0 && self.lines.get(row).and_then(|l| l.get(col)).map(|x| x.c) == Some('\0') {
            col -= 1;
        }
        Some((row, col))
    }

    /// attach a zero-width char (combining mark / ZWJ / variation selector) to
    /// the grapheme cluster of the most recently written cell, preserving it for
    /// copy and (Part B) composition. a leading combiner with no base is dropped
    fn append_combining(&mut self, c: char) {
        // never attach to the '\0' continuation of a wide glyph: step to its lead,
        // or the mark renders blank and leaks a NUL into copy / accessibility
        let Some((row, col)) = self.prev_glyph_cell() else {
            return;
        };
        let Some(cell) = self.lines.get(row).and_then(|l| l.get(col)).copied() else {
            return;
        };
        // build the new cluster text in a reused buffer (take it out so it doesn't
        // borrow self while interning) — an already-interned cluster then costs no
        // allocation, only the buffer's reused capacity + an index probe
        let mut s = std::mem::take(&mut self.cluster_scratch);
        s.clear();
        let existing = self.cluster_str(cell.cluster);
        if existing.is_empty() {
            s.push(cell.c);
        } else {
            s.push_str(existing);
        }
        // cap so a flood of combiners can't grow one cluster unbounded
        if s.chars().count() < 16 {
            s.push(c);
            let id = self.intern_cluster(&s);
            self.lines[row].cells_near(col..col + 1)[col].cluster = id;
        }
        self.cluster_scratch = s; // hand the buffer back for the next mark
        // VS16 requests emoji presentation: promote the narrow base to a wide
        // cell so the color glyph owns both columns. only when the selector
        // directly follows its base mid-line — at the right margin there is no
        // second column to claim, so the base stays narrow there
        if c == '\u{FE0F}'
            && char_width(cell.c) == 1
            && emoji_vs_base(cell.c)
            && !self.cursor.wrap_pending
            && self.cursor.col == col + 1
        {
            let (fg, bg, attrs, link) = (cell.fg, cell.bg, cell.attrs, cell.link);
            // the column being claimed may hold the lead of a wide pair: blank
            // its orphaned continuation like put_char does on partial overwrite
            if col + 2 < self.cols && self.lines[row][col + 2].c == '\0' {
                self.lines[row][col + 2] = Cell { c: ' ', fg, bg, attrs, link, cluster: 0 };
            }
            self.lines[row][col + 1] = Cell { c: '\0', fg, bg, attrs, link, cluster: 0 };
            if col + 2 >= self.cols {
                self.cursor.col = self.cols - 1;
                self.cursor.wrap_pending = self.autowrap;
            } else {
                self.cursor.col = col + 2;
            }
        }
    }

    /// Only image placeholders need the row/column diacritic table. Share
    /// the previous-cell lookup with emoji continuation so ordinary Unicode
    /// text doesn't need a binary search per character.
    fn join_previous(&mut self, c: char) -> bool {
        let Some((row, col)) = self.prev_glyph_cell() else {
            return false;
        };
        let cell = &self.lines[row][col];
        if cell.c == crate::image::PLACEHOLDER && crate::image::rowcol_index(c).is_some() {
            self.append_combining(c);
            return true;
        }
        // Only a wide glyph ending in ZWJ takes the next printable character.
        // Narrow bases such as Arabic letters keep their own cells.
        if !self.cluster_str(cell.cluster).ends_with('\u{200D}') {
            return false;
        }
        // a VS16-promoted base (the ❤️ in ❤️‍🔥) is narrow by char_width but
        // owns two columns; its continuation cell marks it wide
        let wide = char_width(cell.c) == 2
            || (col + 1 < self.cols && self.lines[row][col + 1].c == '\0');
        if !wide {
            return false;
        }
        let mut s = std::mem::take(&mut self.cluster_scratch);
        s.clear();
        s.push_str(self.cluster_str(cell.cluster));
        let joined = if s.chars().count() < 16 {
            s.push(c);
            match self.intern_cluster(&s) {
                0 => false, // table capped: keep the old cluster, write a cell
                id => {
                    self.lines[row][col].cluster = id;
                    true
                }
            }
        } else {
            false
        };
        self.cluster_scratch = s;
        joined
    }

    /// the URI a cell's link id points at, if any
    pub fn link_uri(&self, id: u16) -> Option<&str> {
        if id == 0 {
            return None;
        }
        self.links.get(id as usize).map(AsRef::as_ref)
    }

    /// the contiguous run of cells on `row` sharing hyperlink `id`, as a
    /// [start, end) column range (end exclusive, matching url_at)
    pub fn link_span(&self, row: usize, col: usize, id: u16) -> (usize, usize) {
        let line = self.line_at(row);
        let mut start = col;
        while start > 0 && line.get(start - 1).map(|c| c.link) == Some(id) {
            start -= 1;
        }
        let mut end = col;
        while end + 1 < self.cols && line.get(end + 1).map(|c| c.link) == Some(id) {
            end += 1;
        }
        (start, end + 1)
    }

    /// place a kitty image at the cursor, anchored to the current absolute line
    /// so it scrolls with the surrounding text. cols/rows = the client's
    /// requested cell box (kitty c=/r=), 0 = draw at native pixel size
    pub fn place_image(&mut self, image_id: u32, cols: u16, rows: u16, z: i32) {
        self.place_image_at(image_id, self.cursor.row, self.cursor.col, cols, rows, z);
    }

    /// place an image at an explicit screen position (sixel display mode pins
    /// its image to the top-left instead of the cursor)
    pub fn place_image_at(&mut self, image_id: u32, row: usize, col: usize, cols: u16, rows: u16, z: i32) {
        let abs_line = self.total_scrolled + row as u64;
        self.placements.push(Placement {
            image_id,
            abs_line,
            col,
            cols,
            rows,
            z,
        });
        if self.placements.len() > 1024 {
            self.placements.remove(0);
        }
    }

    /// give back the cells of rows a default-pen erase left blank. runs once
    /// per batch of output, so a clear-and-redraw loop keeps the rows it
    /// repaints and frees only the rows still blank afterwards
    pub fn release_cleared_rows(&mut self) {
        if !std::mem::take(&mut self.cleared) {
            return;
        }
        let cols = self.cols;
        for line in &mut self.lines {
            if line.len() == cols && !line.untouched() && line.already_blank(&Cell::default()) {
                line.release();
            }
        }
    }

    /// ED 3 can be part of a rapid output/clear loop; retain reusable storage.
    fn discard_scrollback(&mut self) {
        self.scrollback.clear();
        self.view_offset = 0;
        self.prune_prompts();
    }

    /// The explicit "clear scrollback" action also gives back excess capacity.
    /// Keep a small refill buffer without reallocating for modest histories.
    pub fn clear_scrollback(&mut self) {
        self.discard_scrollback();
        const KEEP: usize = 2048;
        if self.scrollback.capacity() > 2 * KEEP {
            self.scrollback.shrink_to(KEEP);
        }
        if self.prompts.capacity() > 2 * KEEP {
            self.prompts.shrink_to(KEEP);
        }
    }

    /// record a kitty virtual (U=1) placement: the cell box placeholder cells
    /// of this image tile into. capped so a hostile stream can't grow the map
    pub fn set_virtual_placement(&mut self, image_id: u32, cols: u16, rows: u16) {
        if self.virtual_placements.len() >= 512 && !self.virtual_placements.contains_key(&image_id)
        {
            return;
        }
        self.virtual_placements.insert(image_id, (cols, rows));
    }

    pub fn virtual_placement(&self, image_id: u32) -> Option<(u16, u16)> {
        self.virtual_placements.get(&image_id).copied()
    }

    /// forget an image's virtual placement (kitty d=i/I — id-scoped deletes
    /// are the only ones that touch virtual placements, which have no screen
    /// position)
    pub fn remove_virtual_placement(&mut self, image_id: u32) {
        self.virtual_placements.remove(&image_id);
    }

    /// forget the virtual placements of every image id in [lo, hi] (d=r)
    pub fn remove_virtual_placements_in(&mut self, lo: u32, hi: u32) {
        self.virtual_placements.retain(|id, _| !(lo..=hi).contains(id));
    }

    /// drop only the placements of a given image (kitty a=d for one image id)
    pub fn remove_placements(&mut self, image_id: u32) {
        self.placements.retain(|p| p.image_id != image_id);
    }

    /// drop the placements matching a predicate, returning the image ids that
    /// lost one (kitty a=d sub-targets: by z-index, at the cursor cell)
    pub fn remove_placements_where(&mut self, hit: impl Fn(&Placement) -> bool) -> Vec<u32> {
        let mut dropped = Vec::new();
        self.placements.retain(|p| {
            if hit(p) {
                dropped.push(p.image_id);
                false
            } else {
                true
            }
        });
        dropped
    }

    /// drop every image placement (kitty bare a=d delete-all, no id specified)
    pub fn clear_placements(&mut self) {
        self.placements.clear();
    }

    pub fn placements(&self) -> &[Placement] {
        &self.placements
    }

    /// the on-screen row of an absolute line as a signed offset (negative =
    /// above the viewport top, >= rows = below the bottom). lets the image
    /// renderer crop a placement that straddles a viewport edge
    pub fn screen_row_signed(&self, abs_line: u64) -> i64 {
        abs_line as i64 - self.total_scrolled as i64 + self.view_offset as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(start_line: u64, start_col: usize, end_line: u64, end_col: usize) -> SearchHit {
        SearchHit {
            start: (start_line, start_col),
            end: (end_line, end_col),
        }
    }

    #[test]
    fn vt_snapshot_keeps_untouched_hard_rows_lazy() {
        let build = || {
            let mut g = Grid::new(8, 8);
            let history = Cell { c: 'h', ..Cell::default() };
            g.push_scrollback(Line::new(vec![history], false));
            g.push_scrollback(Line::new(Vec::new(), false));
            g.put_char('A');
            // Explicit default-colored styled spaces are still trimmed.
            g.goto(2, 0);
            g.cursor.attrs.set_italic(true);
            g.put_char(' ');
            g.cursor.attrs = Attrs::default();
            // Non-default background erasures must be serialized.
            g.goto(3, 0);
            g.cursor.bg = Color::Indexed(4);
            g.erase_in_line(2);
            g.cursor.bg = Color::DefaultBg;
            // A lazy soft wrap is logical text padding, not a hard blank break.
            g.lines[4].wrapped = true;
            g.goto(5, 0);
            g.set_link(Some("https://example.test/"));
            g.put_char('中');
            g.put_char('Z');
            assert_ne!(g.lines[5][0].link, 0);
            g.goto(7, 6);
            g.cursor.attrs.set_inverse(true);
            g
        };
        let mut g = build();
        let cursor = format!("{:?}", g.cursor);
        let mut materialized = build();
        for row in &mut materialized.lines {
            let _ = row.cells_mut();
        }
        for cap in [0, 1, 3, 8, 5000] {
            assert_eq!(g.to_vt(cap), materialized.to_vt(cap));
        }
        let text = g.to_vt(5000);
        assert!(text.starts_with("h\r\n\r\nA\r\n"));
        assert!(text.contains("        中Z"));
        assert!(text.contains("44m"), "nondefault background must survive: {text:?}");
        assert_eq!(format!("{:?}", g.cursor), cursor);
        for row in [1, 6, 7] {
            assert!(g.lines[row].untouched(), "hard row {row} was allocated");
        }
        assert!(g.lines[4].untouched(), "wrapped padding is read without allocating");
        assert_eq!(g.lines[7].erased_bg(), materialized.lines[7].erased_bg());
        g.put_char('Q');
        materialized.put_char('Q');
        assert_eq!(g.lines, materialized.lines);
        assert_eq!(g.to_vt(5000), materialized.to_vt(5000));
    }

    #[test]
    fn feeding_runs_matches_the_parser_at_every_split() {
        const PIECES: [&[u8]; 49] = [
            b"plain words", b" ", b"x", b"\r\n", b"\n", b"\r", b"\t", b"\x08", b"\x7f", b"\x0e", b"\x0f",
            "\u{e9}t\u{e9}".as_bytes(), "\u{4f60}\u{597d}".as_bytes(), "e\u{301}\u{323}".as_bytes(),
            "\u{2764}\u{fe0f}\u{200d}".as_bytes(), "\u{1f469}\u{200d}".as_bytes(),
            b"caf\xe9 au lait", b"\xf0\x9f", b"\xff",
            b"\x1b[1;31m", b"\x1b[48;2;1;2;3m", b"\x1b[m", b"\x1b[K", b"\x1b[1K", b"\x1b[2K", b"\x1b[2;4H", b"\x1b[J",
            b"\x1b[4h", b"\x1b[4l", b"\x1b[?7l", b"\x1b[?7h", b"\x1b[3b", b"\x1b(0", b"\x1b(B",
            b"\x1b]0;title\x07", b"\x1b]8;;http://a.b\x1b\\", b"\x1bPignored\x1b\\", b"\x1b[3\x18\x1b[m", b"\x1b[4\x1b[5X",
            b"a run of text that is longer than one block of columns", "\u{17c}\u{f3}\u{142}\u{107} \u{2500}\u{2500} \u{416}".as_bytes(),
            "\u{e01}\u{e32}\u{e23}\u{e15}\u{e34}\u{e14}".as_bytes(), "\u{1f680}\u{10eeee}\u{a66f}".as_bytes(),
            b"\x1b[;;1m", b"\x1b[4:3m", b"\x1b[99999m", b"\x1b[>4;1m", b"\x1b[3\r1m",
            b"\x1b[1;2;3;4;5;6;7;8;9;10;11;12;13;14;15;16;17;18;19;31m",
        ];
        let mut state = 7u32;
        let mut pick = |n: usize| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) as usize % n
        };
        for round in 0..400 {
            let cols = [13, 45, 600][round % 3];
            let mut fed = crate::term::Terminal::new(4, cols);
            let mut direct = crate::term::Terminal::new(4, cols);
            let (mut p, mut q) = (vte::Parser::new(), vte::Parser::new());
            for _ in 0..30 {
                let bytes: Vec<u8> = (0..pick(6)).flat_map(|_| PIECES[pick(PIECES.len())]).copied().collect();
                for chunk in bytes.chunks(1 + pick(24)) {
                    fed.feed(&mut p, chunk);
                }
                q.advance(&mut direct, &bytes);
                if pick(20) == 0 {
                    let cols = 1 + pick(20);
                    fed.resize(4, cols);
                    direct.resize(4, cols);
                }
                let (a, b) = (&fed.grid, &direct.grid);
                assert!(a.lines == b.lines && a.scrollback == b.scrollback, "{}", bytes.escape_ascii());
                assert_eq!(format!("{:?}", a.cursor), format!("{:?}", b.cursor));
                for line in &a.lines {
                    let used = line.iter().rposition(|c| *c != Cell::default()).map_or(0, |i| i + 1);
                    assert_eq!(line.used_len(), used, "{}", bytes.escape_ascii());
                    assert_eq!(pack_cells(line, line.seams()), pack_cells(line, UNKNOWN_SEAMS), "{}", bytes.escape_ascii());
                }
            }
        }
    }

    #[test]
    fn wraps_at_last_column() {
        let mut g = Grid::new(3, 4);
        for c in "abcd".chars() {
            g.put_char(c);
        }
        // after 4 chars in a 4-wide grid, wrap is pending, cursor still row 0
        assert_eq!(g.cursor.row, 0);
        assert!(g.cursor.wrap_pending);
        g.put_char('e');
        assert_eq!(g.cursor.row, 1);
        assert_eq!(g.cursor.col, 1);
        assert_eq!(g.lines[1][0].c, 'e');
    }

    #[test]
    fn linefeed_scrolls_and_fills_scrollback() {
        let mut g = Grid::new(2, 3);
        for c in "ab".chars() {
            g.put_char(c);
        }
        g.cursor.row = 1;
        g.linefeed(); // at bottom -> scroll
        assert_eq!(g.scrollback.len(), 1);
        assert_eq!(g.scrollback[0][0].c, 'a');
    }

    #[test]
    fn partial_region_scroll_reuses_and_clears_the_removed_row() {
        let mut g = Grid::new(4, 3);
        g.lines[1][0].c = 'x';
        g.lines[1].wrapped = true;
        let allocation = g.lines[1].as_ptr();
        g.set_scroll_region(1, 2);
        g.scroll_up(1);
        assert_eq!(g.lines[2].as_ptr(), allocation);
        assert!(g.lines[2].iter().all(|cell| *cell == Cell::default()));
        assert!(!g.lines[2].wrapped);
        assert!(g.scrollback.is_empty());

        let allocation = g.lines[2].as_ptr();
        g.lines[2][0].c = 'y';
        g.lines[2].wrapped = true;
        g.scroll_down(1);
        assert_eq!(g.lines[1].as_ptr(), allocation);
        assert!(g.lines[1].iter().all(|cell| *cell == Cell::default()));
        assert!(!g.lines[1].wrapped);
    }

    #[test]
    fn il_dl_shift_only_the_active_tail_and_reuse_row_buffers() {
        let mut g = Grid::new(6, 8);
        g.cursor.bg = Color::Indexed(4);
        g.cursor.attrs.set_bold(true);
        g.set_link(Some("https://example.com"));
        for row in 0..g.rows {
            g.goto(row, 0);
            g.put_char((b'a' + row as u8) as char);
            g.put_char('界');
            g.lines[row].wrapped = true;
        }
        let original = g.lines.clone();
        g.set_scroll_region(1, 4);
        g.place_image_at(7, 3, 0, 1, 1, 0);
        for row in 0..g.rows {
            g.goto(row, 2);
            for n in [0, 1, 2, 6] {
                for insert in [true, false] {
                    g.lines.clone_from(&original);
                    let buffers: Vec<_> = g.lines.iter().map(|l| l.as_ptr()).collect();
                    let mut expected = original.clone();
                    if (1..=4).contains(&row) {
                        for _ in 0..n.min(5 - row) {
                            let (from, to) = if insert { (4, row) } else { (row, 4) };
                            expected.remove(from);
                            expected.insert(to, blank_line(g.cols));
                        }
                    }
                    if insert {
                        g.insert_lines(n);
                    } else {
                        g.delete_lines(n);
                    }
                    assert_eq!(g.lines, expected);
                    assert!(g.lines.iter().all(|l| buffers.contains(&l.as_ptr())));
                    assert_eq!((g.cursor.row, g.cursor.col), (row, 2));
                    assert!(g.scrollback.is_empty());
                    assert_eq!(g.placements[0].abs_line, 3);
                }
            }
        }
    }

    #[test]
    fn il_dl_replace_stale_or_oversized_row_buffers() {
        let mut g = Grid::new(2, 8);
        g.lines[1] = blank_line(4);
        g.insert_lines(1);
        assert_eq!(g.lines[0], blank_line(8));
        g.lines[0].reserve(8);
        g.delete_lines(1);
        assert_eq!(g.lines[1], blank_line(8));
        assert_eq!(g.lines[1].capacity(), 8);
    }

    #[test]
    fn alternate_resize_grows_only_live_rows_and_leaves_drag_room() {
        let mut g = Grid::new(4, 160);
        g.is_alt = true;
        g.lines[0][159].c = 'a';
        g.lines[1][159].c = 'b';
        g.scroll_up(1);
        g.resize(3, 161);
        assert_eq!(g.lines[0].capacity(), 176);
        assert!(g.lines[1..].iter().all(|l| l.untouched() && l.len() == 161));
        let first = g.lines[0].as_ptr();
        g.resize(3, 176);
        assert_eq!(g.lines[0].as_ptr(), first);
        assert_eq!(g.lines[0][159].c, 'b');
        assert!(g.lines[0][160..].iter().all(|c| *c == Cell::default()));
        assert_eq!(g.scrollback[0].len(), 160);
        assert_eq!(g.scrollback[0][159].c, 'a');
    }

    #[test]
    fn untouched_rows_allocate_only_when_written() {
        let allocated = |g: &Grid| g.lines.iter().filter(|l| !l.untouched()).count();
        let mut g = Grid::new(4, 10);
        assert_eq!(allocated(&g), 0);
        g.put_char('a');
        g.erase_in_display(0);
        g.goto(2, 0);
        g.insert_lines(1);
        g.resize(6, 10);
        g.resize(6, 8);
        g.resize(6, 12);
        g.erase_in_display(2);
        g.scroll_up(2);
        assert_eq!(allocated(&g), 1);
        assert!(g.lines.iter().all(|l| l.len() == 12 && l.erased_bg().is_some()));
        assert_eq!(g.scrollback.len(), 2);
        assert!(g.scrollback.iter().all(|l| l.is_empty()));
        assert!(g.lines[0].untouched());
        assert!(g.lines[0].iter().all(|c| *c == Cell::default()));
        assert_eq!((g.lines[0].len(), g.lines[0].capacity()), (12, 12));
        g.goto(1, 5);
        g.put_char('b');
        assert_eq!(g.lines[1][5].c, 'b');
        assert_eq!(allocated(&g), 3);
    }

    #[test]
    fn scrolling_resets_only_evicted_alt_rows_to_the_current_width() {
        for (old, new) in [(8, 14), (14, 8)] {
            let mut g = Grid::new(4, old);
            g.is_alt = true;
            g.set_scrollback_limit(2);
            g.lines[0][0].c = 'a';
            g.lines[1][0].c = 'b';
            g.lines[0].wrapped = true;
            g.scroll_up(2);
            g.resize(4, new);

            let blank = blank_line(new);
            g.scroll_up(1);
            assert_eq!(g.lines[3], blank);
            // the history row kept its text, compacted, not reset to a width
            assert_eq!(g.scrollback[0].len(), 1);
            assert_eq!(g.scrollback[0][0].c, 'b');
            g.scroll_up(2);
            assert!(g.lines.iter().all(|l| *l == blank));
        }
    }

    #[test]
    fn bulk_scroll_moves_only_the_region_and_retains_history_order() {
        for top in [0, 1] {
            for up in [false, true] {
                for n in [0, 1, 3, 5, 9] {
                    let mut g = Grid::new(7, 9);
                    g.set_scrollback_limit(2);
                    g.set_scroll_region(top, 5);
                    g.goto(3, 2);
                    g.cursor.bg = Color::Indexed(4);
                    for (i, line) in g.lines.iter_mut().enumerate() {
                        line[0].c = (b'a' + i as u8) as char;
                        line.wrapped = true;
                    }
                    let mut expected = g.lines.clone();
                    let mut history = VecDeque::new();
                    for _ in 0..n.min(6 - top) {
                        if up {
                            let old = expected.remove(top);
                            if top == 0 {
                                history.push_back(old);
                                if history.len() > 2 {
                                    history.pop_front();
                                }
                            }
                            expected.insert(5, blank_line(9));
                        } else {
                            expected.remove(5);
                            expected.insert(top, blank_line(9));
                        }
                    }
                    if up {
                        g.scroll_up(n);
                    } else {
                        g.scroll_down(n);
                    }
                    assert_eq!(g.lines, expected);
                    assert_eq!(g.scrollback, history);
                    assert_eq!((g.cursor.row, g.cursor.col), (3, 2));
                }
            }
        }
    }

    #[test]
    fn full_scrollback_keeps_the_scrolled_row_buffer() {
        // a row with no padding enters a full history packed, and its own
        // buffer comes back as the new blank screen row
        let mut g = Grid::new(2, 3);
        g.set_scrollback_limit(1);
        for line in &mut g.lines {
            line.fill(Cell { c: 'x', ..Cell::default() });
        }
        g.scroll_up(1);
        g.lines[0].fill(Cell { c: 'y', ..Cell::default() });
        let leaving = g.lines[0].as_ptr();
        g.scroll_up(1);
        assert_eq!(g.lines[1].as_ptr(), leaving);
        assert!(g.scrollback[0].packed_bytes().is_some() && g.scrollback[0].cells.get().is_none());
        assert!(g.lines[1].iter().all(|cell| *cell == Cell::default()));
        assert_eq!(g.scrollback.len(), 1);
        assert_eq!(g.scrollback[0][0].c, 'y');
    }

    #[test]
    fn padded_rows_enter_history_compact_and_keep_their_screen_buffer() {
        let mut g = Grid::new(2, 8);
        g.set_scrollback_limit(2);
        let buffers: Vec<_> = g.lines.iter().map(|l| l.as_ptr()).collect();
        for text in ["ab", "", "cd"] {
            for c in text.chars() {
                g.put_char(c);
            }
            g.carriage_return();
            g.linefeed();
        }
        // only history copies text; the screen rows are the original two
        let mut now: Vec<_> = g.lines.iter().map(|l| l.as_ptr()).collect();
        now.sort();
        let mut before = buffers.clone();
        before.sort();
        assert_eq!(now, before);
        assert!(g.lines.iter().all(|l| l.len() == 8 && l.capacity() == 8));
        assert_eq!(g.lines[1].erased_bg(), Some(Color::DefaultBg));
        assert_eq!(g.scrollback.len(), 2);
        assert_eq!(g.scrollback[0].iter().map(|c| c.c).collect::<String>(), "ab");
        assert_eq!(g.scrollback[0].capacity(), 2);
        assert!(g.scrollback[1].is_empty() && g.scrollback[1].capacity() == 0);
        assert_eq!(g.lines[0].iter().map(|c| c.c).collect::<String>(), "cd      ");
        // a colored blank is content, not padding
        let red = Cell { bg: Color::Indexed(1), ..Cell::default() };
        g.lines[0].fill(Cell::default());
        g.lines[0][5] = red;
        g.cursor.row = 1;
        g.linefeed();
        assert_eq!(g.scrollback[1].len(), 6);
        assert_eq!(g.scrollback[1][5], red);
        // the row left on screen is known blank, so painting can skip it
        assert!(g.lines[1].iter().all(|c| *c == Cell::default()));
        assert_eq!(g.lines[1].erased_bg(), Some(Color::DefaultBg));
    }

    #[test]
    fn height_growth_widens_compact_history_without_spare_cells() {
        for (cols, text) in [
            (16, "a"),
            (16, ""),
            (16, "abcdefghijkl"),
            (16, "\x1b[34;44mabc界e\u{301}ghijk\x1b[0m"),
            (16, "longer than one physical row, with wrapping"),
            (1, "界"),
        ] {
            let mut t = crate::term::Terminal::new(4, cols);
            let mut p = vte::Parser::new();
            for _ in 0..16 {
                p.advance(&mut t, text.as_bytes());
                p.advance(&mut t, b"\r\n");
            }
            let g = &t.grid;
            let abs = g.abs_base();
            let top = g.viewport_to_abs(0);
            let anchor = (top - 2, 0);
            let end = (top + 1, cols.saturating_sub(1));
            let sel = [g.selected_text(anchor, end, false), g.selected_text(anchor, end, true)];
            let row = g.cursor.row;
            let col = g.cursor.col;
            let reflow = g.reflow_gen;
            for growth in [1, 3, 2] {
                t.resize(4 + growth, cols);
                let g = &t.grid;
                assert_eq!(g.abs_base(), abs);
                assert_eq!(g.viewport_to_abs(0), top - growth as u64);
                assert_eq!((g.cursor.row, g.cursor.col), (row + growth, col));
                assert_eq!(g.reflow_gen, reflow);
                assert_eq!(g.selected_text(anchor, end, false), sel[0]);
                assert_eq!(g.selected_text(anchor, end, true), sel[1]);
                assert!(g.lines[..growth].iter().all(|l| l.len() == cols && l.capacity() == cols));
                t.resize(4, cols);
                assert_eq!((t.grid.cursor.row, t.grid.cursor.col), (row, col));
            }
        }
        let mut tiny = crate::term::Terminal::new(0, 0);
        tiny.resize(2, 0);
        assert_eq!((tiny.grid.rows, tiny.grid.cols), (2, 1));
    }

    #[test]
    fn compact_history_reads_as_padded_rows() {
        let mut g = Grid::new(2, 10);
        for text in ["one two", "", "three"] {
            for c in text.chars() {
                g.put_char(c);
            }
            g.carriage_return();
            g.linefeed();
        }
        assert_eq!(g.scrollback.len(), 2);
        assert!(g.scrollback.iter().all(|l| l.len() < 10));
        g.scroll_view(2);
        // double-click past the text selects the blank run to the margin
        assert_eq!(g.word_bounds(0, 8), (7, 9));
        assert_eq!(g.word_bounds(1, 4), (0, 9));
        assert_eq!(g.word_bounds(0, 1), (0, 2));
        let base = g.abs_base();
        assert_eq!(g.selected_text((base, 0), (base + 2, 9), false), "one two\n\nthree");
        assert_eq!(g.search("two", false).hits.len(), 1);
        // growing the screen pulls history back at full width
        g.resize(4, 10);
        assert!(g.lines.iter().all(|l| l.len() == 10));
        assert_eq!(g.lines[0].iter().map(|c| c.c).collect::<String>(), "one two   ");
    }

    #[test]
    fn packed_history_rows_read_back_every_cell_field() {
        let mut attrs = Attrs { flags: 0, ul: Color::Rgb(1, 2, 3) };
        attrs.set_bold(true);
        attrs.set_underline(UnderlineStyle::Curly);
        let cells = [
            Cell { c: 'a', fg: Color::Indexed(3), ..Cell::default() },
            Cell { c: 'b', fg: Color::Indexed(3), ..Cell::default() },
            Cell { c: '\u{e9}', bg: Color::Rgb(250, 0, 7), attrs, ..Cell::default() },
            Cell { c: '\u{4e2d}', link: 300, ..Cell::default() },
            Cell { c: '\0', link: 300, ..Cell::default() },
            Cell { c: '\u{1f600}', cluster: 70_000, ..Cell::default() },
            Cell::default(),
            Cell { c: ' ', bg: Color::Indexed(200), ..Cell::default() },
            Cell { c: 'z', fg: Color::Default, bg: Color::Default, ..Cell::default() },
            Cell::default(),
        ];
        for wrapped in [false, true] {
            let len = if wrapped { cells.len() + 4 } else { cells.len() - 1 };
            let line = Line::packed(&cells, UNKNOWN_SEAMS, len, wrapped, false);
            assert!(line.packed_bytes().is_some() && line.cells.get().is_none());
            assert_eq!(line.len(), len);
            let mut expect = cells[..cells.len() - 1].to_vec();
            expect.resize(len, Cell::default());
            assert_eq!(line.read_cells(&mut Vec::new()), &expect[..]);
            for (col, cell) in expect.iter().enumerate() {
                assert_eq!(line.cell_at(col), Some(*cell));
            }
            assert_eq!(line.cell_at(len), None);
            assert_eq!(line.last_text_col(), Some(8));
            assert!(line.cells.get().is_none(), "reads left no decoded copy");
            assert_eq!(line.cells(), &expect);
            let mut written = line.clone();
            written[0].c = 'q';
            assert!(written.packed_bytes().is_none());
            assert_eq!(written[1..], expect[1..]);
        }
        // a run stores only the style fields that changed since the run before
        let plain = [Cell { c: 'h', ..Cell::default() }, Cell { c: 'i', ..Cell::default() }];
        assert_eq!(&*pack_cells(&plain, UNKNOWN_SEAMS), &[2, 0, b'h', b'i']);
        let mut tinted = plain;
        tinted[1].fg = Color::Indexed(3);
        assert_eq!(&*pack_cells(&tinted, UNKNOWN_SEAMS), &[1, 0, b'h', 1, 8, 2, 3, b'i']);
        let blank = Line::packed(&[Cell::default(); 3], 0, 3, true, true);
        assert!(blank.untouched() && blank.len() == 3 && blank.erased_bg() == Some(Color::DefaultBg));
        assert_eq!(Line::packed(&[Cell::default(); 3], 0, 0, false, false).len(), 0);
    }

    #[test]
    fn repack_history_keeps_only_rows_on_screen_decoded() {
        let mut g = Grid::new(3, 8);
        for i in 0..300 {
            for c in format!("row {i}").chars() {
                g.put_char(c);
            }
            g.carriage_return();
            g.linefeed();
        }
        let decoded = |g: &Grid| g.scrollback.iter().filter(|l| l.cells.get().is_some()).count();
        assert_eq!(decoded(&g), 0);
        assert!(g.scrollback.iter().all(|l| l.packed_bytes().is_some()));
        assert_eq!(g.search("row 1", false).hits.len(), 111);
        assert!(g.full_text().starts_with("row 0\nrow 1\n"));
        assert_eq!(decoded(&g), 0, "bulk readers decode into scratch");
        let base = g.abs_base();
        for abs in base..base + 20 {
            assert_eq!(g.line_at_abs(abs).unwrap()[0].c, 'r');
        }
        assert_eq!(decoded(&g), 20);
        g.scroll_view(10);
        for r in 0..g.rows {
            assert_eq!(g.line_at(r)[0].c, 'r');
        }
        g.repack_history();
        let visible = g.visible_global_range();
        assert_eq!(decoded(&g), visible.len());
        assert!(visible.clone().all(|i| g.scrollback[i].cells.get().is_some()));
        g.scroll_view(-10);
        g.repack_history();
        assert_eq!(decoded(&g), 0);
        // past the listed ids, a repack walks all of history
        assert!(g.scrollback.len() > MAX_DECODED_IDS);
        for abs in base..base + g.scrollback.len() as u64 {
            let _ = g.line_at_abs(abs).unwrap().len();
            let _ = &g.line_at_abs(abs).unwrap()[..];
        }
        assert_eq!(decoded(&g), g.scrollback.len());
        g.repack_history();
        assert_eq!(decoded(&g), 0);
    }

    #[test]
    fn line_erase_clips_out_of_range_columns() {
        let mut g = Grid::new(2, 4);
        for col in [g.cols, g.cols + 1, usize::MAX] {
            g.lines[0][3].c = 'x';
            g.lines[1][0].c = 'y';
            g.cursor.col = col;
            g.erase_in_display(0);
            assert_eq!(g.lines[0][3].c, 'x');
            assert_eq!(g.lines[1][0], Cell::default());
            g.erase_in_line(1);
            assert_eq!(g.lines[0][3], Cell::default());
        }
        g.cols = 0;
        g.lines[0][0].c = 'z';
        for mode in 0..=2 {
            g.erase_in_line(mode);
            assert_eq!(g.lines[0][0].c, 'z');
        }
    }

    #[test]
    fn display_erase_preserves_row_metadata_and_uses_the_current_pen() {
        for cols in [7, 8, 9, 17] {
            for mode in [0, 1, 2, 3, 4] {
                let mut g = Grid::new(5, cols);
                g.scroll_up(1);
                g.view_offset = 1;
                g.set_link(Some("fixture"));
                g.set_scroll_region(1, 3);
                g.goto(2, 3);
                g.place_image_at(7, 3, 0, 1, 1, 0);
                g.cursor.fg = Color::Indexed(7);
                g.cursor.bg = Color::Rgb(12, 34, 56);
                g.cursor.attrs.set_bold(true);
                for (row, line) in g.lines.iter_mut().enumerate() {
                    line.wrapped = row % 2 == 0;
                    for cell in line.iter_mut() {
                        cell.c = 'x';
                        cell.attrs.set_italic(true);
                        cell.link = g.cursor.link;
                    }
                }
                let original = g.lines.clone();
                let blank = Cell { fg: g.cursor.fg, bg: g.cursor.bg, ..Cell::default() };
                g.erase_in_display(mode);
                for (row, line) in g.lines.iter().enumerate() {
                    assert_eq!(line.wrapped, original[row].wrapped);
                    for (col, cell) in line.iter().enumerate() {
                        let erased = match mode {
                            0 => (row, col) >= (2, 3),
                            1 => (row, col) <= (2, 3),
                            2 | 3 => true,
                            _ => false,
                        };
                        assert_eq!(*cell, if erased { blank } else { original[row][col] });
                    }
                }
                assert_eq!(g.placements.is_empty(), matches!(mode, 2 | 3));
                assert_eq!(g.scrollback.is_empty(), mode == 3);
                assert_eq!(g.view_offset, usize::from(mode != 3));
                assert_eq!((g.cursor.row, g.cursor.col), (2, 3));
            }
        }
    }

    #[test]
    fn erase_display_clears() {
        let mut g = Grid::new(2, 2);
        g.put_char('x');
        g.erase_in_display(2);
        assert_eq!(g.lines[0][0].c, ' ');
    }

    #[test]
    fn default_pen_clear_releases_rows_until_the_next_write() {
        let mut g = Grid::new(4, 12);
        for row in 0..4 {
            g.goto(row, 0);
            g.put_char('x');
        }
        g.lines[1].wrapped = true;
        g.goto(1, 5);
        g.erase_in_display(0);
        g.release_cleared_rows();
        assert!(g.lines[..2].iter().all(|l| l.materialized_cells().is_some()));
        assert!(g.lines[2..].iter().all(|l| l.materialized_cells().is_none() && l.blank && l.len() == 12));

        // rows repainted in the same batch keep their cells
        g.erase_in_display(2);
        assert!(g.lines[..2].iter().all(|l| l.materialized_cells().is_some()));
        g.goto(0, 0);
        g.put_char('z');
        g.release_cleared_rows();
        assert_eq!(g.lines[0][0].c, 'z');
        assert!(g.lines[1..].iter().all(|l| l.materialized_cells().is_none() && l.erased_bg() == Some(Color::DefaultBg)));
        assert!(g.lines[1].wrapped);
        g.goto(3, 2);
        g.put_char('y');
        g.release_cleared_rows();
        assert_eq!(g.lines[3].len(), 12);
        assert_eq!(g.lines[3][2].c, 'y');
        assert!(g.lines[1..3].iter().all(|l| l.materialized_cells().is_none()));

        // a colored erase keeps real cells in that background
        g.cursor.bg = Color::Indexed(4);
        g.erase_in_display(2);
        g.release_cleared_rows();
        assert!(g.lines.iter().all(|l| l.materialized_cells().is_some() && l.erased_bg() == Some(Color::Indexed(4))));
    }

    #[test]
    fn placeholder_at_the_margin_keeps_the_next_wide_glyph_separate() {
        let mut g = Grid::new(2, 4);
        g.goto(0, 3);
        let ph = crate::image::PLACEHOLDER;
        g.put_char(ph);
        g.put_char('\u{5C4}');
        assert!(g.cursor.wrap_pending);
        assert_eq!(g.cluster_str(g.lines[0][3].cluster), format!("{ph}\u{5C4}"));

        // An ordinary printable glyph in the table's search range starts its
        // own cell, including after a marked placeholder at the right margin.
        g.put_char('界');
        assert!(g.lines[0].wrapped);
        assert_eq!(g.lines[1][0].c, '界');
        assert_eq!(g.lines[1][1].c, '\0');
        assert_eq!((g.cursor.row, g.cursor.col), (1, 2));
    }

    // kitty placeholder diacritics outside the compact zero-width table still
    // combine onto a placeholder cell — and only there
    #[test]
    fn placeholder_diacritics_fold_onto_placeholder_cells() {
        let ph = crate::image::PLACEHOLDER;
        let mut g = Grid::new(2, 4);
        g.put_char(ph);
        g.put_char('\u{5C4}'); // rowcolumn index 53; width 1 by the general table
        assert_eq!(g.cursor.col, 1, "the mark rides the cell");
        assert_eq!(g.cluster_str(g.lines[0][0].cluster), format!("{ph}\u{5C4}"));
        // after a normal glyph the same char writes its own cell
        let mut g = Grid::new(2, 4);
        g.put_char('a');
        g.put_char('\u{5C4}');
        assert_eq!(g.cursor.col, 2, "no placeholder, no fold");
        assert_eq!(g.lines[0][1].c, '\u{5C4}');
    }

    // virtual (U=1) placements cap so a hostile stream can't grow the map,
    // but updating a stored box always works
    #[test]
    fn virtual_placements_store_update_and_cap() {
        let mut g = Grid::new(2, 4);
        for id in 0..600u32 {
            g.set_virtual_placement(id, 2, 2);
        }
        assert_eq!(g.virtual_placement(0), Some((2, 2)));
        assert_eq!(g.virtual_placement(599), None, "past the cap: refused");
        g.set_virtual_placement(0, 7, 9);
        assert_eq!(g.virtual_placement(0), Some((7, 9)), "updates pass the cap");
        g.remove_virtual_placement(0);
        assert_eq!(g.virtual_placement(0), None);
    }

    #[test]
    fn ich_dch_shift_whole_cells_without_growing_the_row() {
        let mut g = Grid::new(2, 10);
        g.cursor.attrs.set_bold(true);
        g.set_link(Some("https://example.com"));
        for c in "a界e\u{301}\u{10EEEE}\u{305}12345".chars() {
            g.put_char(c);
        }
        let original = g.lines[0].to_vec();
        let capacity = g.lines[0].capacity();
        assert_eq!(original[2].c, '\0');
        assert_ne!(original[3].cluster, 0);
        assert_eq!(original[4].c, crate::image::PLACEHOLDER);
        g.cursor.fg = Color::Indexed(3);
        g.cursor.bg = Color::Indexed(4);
        let blank = Cell { fg: g.cursor.fg, bg: g.cursor.bg, ..Cell::default() };
        // Include edits through wide pairs and clipping at the right margin.
        for col in 0..g.cols {
            g.goto(0, col);
            for n in 0..=g.cols + 1 {
                for insert in [true, false] {
                    g.lines[0].copy_from_slice(&original);
                    let mut expected = original.clone();
                    for _ in 0..n.min(g.cols - col) {
                        if insert {
                            expected.insert(col, blank);
                            expected.pop();
                        } else {
                            expected.remove(col);
                            expected.push(blank);
                        }
                    }
                    if insert {
                        g.insert_chars(n);
                    } else {
                        g.delete_chars(n);
                    }
                    assert_eq!(*g.lines[0].cells(), expected);
                    assert_eq!(g.lines[0].capacity(), capacity);
                    assert_eq!((g.cursor.row, g.cursor.col), (0, col));
                }
            }
        }
        g.scroll_up(1);
        assert_eq!(g.scrollback[0].capacity(), capacity);
    }

    #[test]
    fn ich_dch_clip_recycled_rows_at_the_current_margin() {
        // An alt-screen row reused after resize may be shorter or longer.
        let mut g = Grid::new(1, 6);
        for width in [4, 8] {
            for insert in [true, false] {
                g.lines[0] = blank_line(width);
                g.lines[0].last_mut().unwrap().c = 'x';
                g.goto(0, 3);
                if insert {
                    g.insert_chars(2);
                    assert_eq!(g.lines[0].len(), 6);
                    assert_eq!(g.lines[0][5].c, if width == 4 { 'x' } else { ' ' });
                } else {
                    g.delete_chars(5);
                    assert_eq!(g.lines[0].len(), width);
                    if width == 8 {
                        assert_eq!(g.lines[0][4].c, 'x');
                    }
                }
            }
        }
    }

    #[test]
    fn ich_dch_at_the_margin_preserve_deferred_wrap_and_image_anchors() {
        let mut g = Grid::new(1, 1);
        g.place_image(7, 1, 1, 0);
        g.put_char('x');
        g.insert_chars(3);
        g.delete_chars(2);
        assert_eq!(g.lines[0][0], Cell::default());
        assert!(g.cursor.wrap_pending);
        assert!(g.scrollback.is_empty());
        g.put_char('y');
        assert!(g.scrollback[0].wrapped);
        assert_eq!(g.lines[0][0].c, 'y');
        let p = g.placements[0];
        assert_eq!((p.image_id, p.abs_line, p.col), (7, 0, 0));
    }

    #[test]
    fn ech_fills_with_current_background() {
        let mut g = Grid::new(2, 5);
        g.cursor.bg = Color::Indexed(4);
        g.erase_chars(3);
        for c in 0..3 {
            assert_eq!(g.lines[0][c].c, ' ');
            assert_eq!(g.lines[0][c].bg, Color::Indexed(4));
        }
        // past the erased run keeps the default background
        assert_eq!(g.lines[0][3].bg, Color::DefaultBg);
    }

    #[test]
    fn cuu_cud_stop_at_screen_edge_when_outside_region() {
        let mut g = Grid::new(10, 4);
        g.set_scroll_region(3, 7);
        // above the top margin: cuu must reach the top of the screen, not snap
        // down into the region
        g.goto(1, 0);
        g.move_up(5);
        assert_eq!(g.cursor.row, 0);
        // below the bottom margin: cud must reach the bottom of the screen
        g.goto(8, 0);
        g.move_down(5);
        assert_eq!(g.cursor.row, 9);
        // inside the region the margins still bound the motion
        g.goto(5, 0);
        g.move_up(10);
        assert_eq!(g.cursor.row, 3);
        g.goto(5, 0);
        g.move_down(10);
        assert_eq!(g.cursor.row, 7);
    }

    #[test]
    fn origin_mode_addresses_relative_to_region() {
        let mut g = Grid::new(10, 5);
        g.set_scroll_region(3, 7);
        g.set_origin_mode(true);
        assert_eq!(g.cursor.row, 3); // homed to the region top
        g.goto_addressed(0, 0);
        assert_eq!(g.cursor.row, 3); // row 1 -> region top
        g.goto_addressed(100, 0);
        assert_eq!(g.cursor.row, 7); // clamped to the bottom margin
        g.set_origin_mode(false);
        g.goto_addressed(0, 0);
        assert_eq!(g.cursor.row, 0); // absolute addressing again
    }

    #[test]
    fn combining_mark_attaches_to_base_cell_cluster() {
        let mut g = Grid::new(2, 8);
        g.put_char('e');
        g.put_char('\u{0301}'); // combining acute accent
        // base cell still shows 'e'; its cluster carries the full grapheme
        assert_eq!(g.lines[0][0].c, 'e');
        assert_eq!(g.cluster_str(g.lines[0][0].cluster), "e\u{0301}");
        // the combiner did not advance into a new cell
        assert_eq!(g.cursor.col, 1);
        // copy returns the whole grapheme, not just the base char
        assert_eq!(g.selected_text((0, 0), (0, 0), false), "e\u{0301}");
        // a leading combiner with no base is dropped (no panic, no cluster)
        let mut g2 = Grid::new(2, 8);
        g2.put_char('\u{0301}');
        assert_eq!(g2.lines[0][0].cluster, 0);
    }

    // an emoji ZWJ sequence occupies one wide cell whose cluster carries the
    // whole sequence; ZWJ between narrow chars (arabic shaping) does not join
    #[test]
    fn zwj_emoji_sequence_joins_into_one_wide_cell() {
        let mut g = Grid::new(2, 12);
        for c in "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}".chars() {
            g.put_char(c);
        }
        assert_eq!(g.cursor.col, 2); // one wide cell, not three
        assert_eq!(
            g.cluster_str(g.lines[0][0].cluster),
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"
        );
        assert_eq!(g.selected_text((0, 0), (0, 1), false), "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}");
        // narrow base + ZWJ + narrow char: two cells, no join
        let mut g2 = Grid::new(2, 12);
        g2.put_char('\u{0628}'); // arabic beh
        g2.put_char('\u{200D}');
        g2.put_char('\u{0644}'); // arabic lam
        assert_eq!(g2.cursor.col, 2);
        assert_eq!(g2.lines[0][1].c, '\u{0644}');
    }

    // a variation selector (VS16) folds into the base cell's cluster like a
    // mark, and promotes an emoji-variation base to a wide cell
    #[test]
    fn variation_selector_folds_into_cluster() {
        let mut g = Grid::new(2, 8);
        g.put_char('#');
        g.put_char('\u{FE0F}'); // VS16 (emoji presentation)
        assert_eq!(g.lines[0][0].c, '#');
        assert_eq!(g.cluster_str(g.lines[0][0].cluster), "#\u{FE0F}");
        assert_eq!(g.lines[0][1].c, '\0'); // promoted: continuation claimed
        assert_eq!(g.cursor.col, 2);
        // a non-emoji base (mongolian VS one on a letter) stays narrow
        let mut g2 = Grid::new(2, 8);
        g2.put_char('a');
        g2.put_char('\u{FE00}'); // VS1
        assert_eq!(g2.cluster_str(g2.lines[0][0].cluster), "a\u{FE00}");
        assert_eq!(g2.cursor.col, 1);
    }

    #[test]
    fn a_wide_glyph_one_column_left_of_another_blanks_its_orphan() {
        let mut g = Grid::new(2, 8);
        g.put_char('x');
        g.put_char('世'); // wide pair at cols 1-2
        g.carriage_return();
        g.put_char('界'); // cols 0-1, taking 世's lead
        assert_eq!((g.lines[0][0].c, g.lines[0][1].c, g.lines[0][2].c), ('界', '\0', ' '));
    }

    #[test]
    fn setting_margins_homes_to_the_screen_unless_origin_mode_is_on() {
        let mut g = Grid::new(10, 5);
        g.goto(6, 3);
        g.set_scroll_region(3, 7);
        assert_eq!((g.cursor.row, g.cursor.col), (0, 0));
        g.set_origin_mode(true);
        g.goto(6, 3);
        g.set_scroll_region(2, 8);
        assert_eq!((g.cursor.row, g.cursor.col), (2, 0));
    }

    // VS16 promotion overwriting the lead of an old wide pair blanks the
    // orphaned continuation, and a base at the right margin stays narrow
    #[test]
    fn vs16_promotion_edges() {
        let mut g = Grid::new(2, 8);
        g.put_char('x');
        g.put_char('世'); // wide pair at cols 1-2
        g.carriage_return();
        g.put_char('\u{2764}'); // heart over the x
        g.put_char('\u{FE0F}'); // promotion claims col 1, 世's lead
        assert_eq!(g.lines[0][1].c, '\0'); // heart's continuation
        assert_eq!(g.lines[0][2].c, ' '); // 世's orphan blanked
        assert_eq!(g.cursor.col, 2);
        // margin: base lands in the last column, nothing to claim
        let mut g2 = Grid::new(2, 4);
        for c in "abc\u{2764}\u{FE0F}".chars() {
            g2.put_char(c);
        }
        assert_eq!(g2.lines[0][3].c, '\u{2764}');
        assert_eq!(g2.cluster_str(g2.lines[0][3].cluster), "\u{2764}\u{FE0F}");
        assert!(g2.cursor.wrap_pending); // still parked at the margin
    }

    // ❤️‍🔥: a VS16-promoted base continues a ZWJ sequence like a natively
    // wide one
    #[test]
    fn vs16_promoted_base_joins_zwj_sequence() {
        let mut g = Grid::new(2, 12);
        for c in "\u{2764}\u{FE0F}\u{200D}\u{1F525}".chars() {
            g.put_char(c);
        }
        assert_eq!(g.cursor.col, 2); // one wide cell
        assert_eq!(
            g.cluster_str(g.lines[0][0].cluster),
            "\u{2764}\u{FE0F}\u{200D}\u{1F525}"
        );
    }

    // interning is capped: past 16384 distinct clusters a cell falls back to its
    // base char (cluster 0), and the O(1) index agrees with the table
    #[test]
    fn intern_cluster_caps_and_indexes() {
        let mut g = Grid::new(2, 8);
        // distinct clusters get distinct rising ids, and a repeat returns the same
        let a = g.intern_cluster("a\u{0301}");
        let b = g.intern_cluster("b\u{0301}");
        assert_ne!(a, b);
        assert_eq!(a, g.intern_cluster("a\u{0301}")); // index hit, same id
        // fill to the cap; further distinct clusters fall back to 0
        for i in 0..16384u32 {
            g.intern_cluster(&format!("z{i}"));
        }
        assert_eq!(g.intern_cluster("definitely-new-after-cap"), 0);
        assert_eq!(g.clusters.len(), MAX_CLUSTERS);
        assert_eq!(g.intern_cluster("a\u{0301}"), a);
        assert_eq!(g.intern_cluster("b\u{0301}"), b);
        for i in (0..MAX_CLUSTERS - 3).rev() {
            let text = format!("z{i}");
            let id = g.intern_cluster(&text);
            assert_eq!(id as usize, i + 3);
            assert_eq!(g.cluster_str(id), text);
        }
    }

    #[test]
    fn cluster_hints_compare_entire_text_and_handle_the_linear_transition() {
        let mut g = Grid::new(2, 8);
        assert_eq!(g.intern_cluster(""), 0);
        for i in 0..LINEAR_CLUSTERS {
            assert_eq!(g.intern_cluster(&format!("a{i}")), i as u32 + 1);
        }
        assert!(g.cluster_index.is_none());
        assert_eq!(g.intern_cluster("a0"), 1);
        assert!(g.cluster_index.is_some());
        // Equal first, middle and last bytes force a hint collision.
        let a = "a\u{301}\u{300}\u{301}";
        let b = "a\u{302}\u{300}\u{301}";
        let first = g.intern_cluster(a);
        let second = g.intern_cluster(b);
        assert_ne!(first, second);
        for _ in 0..3 {
            assert_eq!(g.intern_cluster(a), first);
            assert_eq!(g.intern_cluster(b), second);
        }
    }

    // direct coverage of char_width, including the ASCII fast path + its boundaries
    #[test]
    fn char_width_classifies_each_class() {
        // printable ASCII fast path -> 1, at both ends of the range
        assert_eq!(char_width(' '), 1); // 0x20
        assert_eq!(char_width('A'), 1);
        assert_eq!(char_width('~'), 1); // 0x7e, last in the fast-path range
        // NUL -> 0
        assert_eq!(char_width('\0'), 0);
        // DEL (0x7f) is outside the fast path but falls through to width 1
        assert_eq!(char_width('\u{7f}'), 1);
        // combining mark / ZWJ / variation selector -> 0
        assert_eq!(char_width('\u{0301}'), 0); // combining acute
        assert_eq!(char_width('\u{200D}'), 0); // ZWJ
        assert_eq!(char_width('\u{FE0F}'), 0); // VS16
        // East Asian wide + emoji -> 2
        assert_eq!(char_width('世'), 2);
        assert_eq!(char_width('\u{1F600}'), 2); // grinning face emoji
        // emoji-presentation-by-default singletons EAW marks W
        assert_eq!(char_width('\u{231A}'), 2); // watch
        assert_eq!(char_width('\u{26A1}'), 2); // high voltage
        assert_eq!(char_width('\u{1F680}'), 2); // rocket
        assert_eq!(char_width('\u{1F7E0}'), 2); // orange circle
        // nearby text-presentation symbols stay narrow
        assert_eq!(char_width('\u{2764}'), 1); // heart (text default)
        assert_eq!(char_width('\u{26A0}'), 1); // warning sign
        // an ordinary Latin-1 letter (outside the ASCII fast path) is width 1
        assert_eq!(char_width('é'), 1);
    }

    #[test]
    fn placements_anchor_remove_and_clear() {
        let mut g = Grid::new(4, 8);
        g.put_char('x'); // cursor advances to col 1
        g.place_image(7, 0, 0, 0);
        let p = g.placements();
        assert_eq!(p.len(), 1);
        assert_eq!((p[0].image_id, p[0].abs_line, p[0].col), (7, 0, 1));
        // natural size unless the client asked for a cell box
        assert_eq!((p[0].cols, p[0].rows), (0, 0));
        // on-screen line (no scroll, no view offset): signed row == abs_line
        assert_eq!(g.screen_row_signed(0), 0);
        // id-scoped removal keeps the others
        g.place_image(9, 10, 5, -3);
        assert_eq!((g.placements()[1].cols, g.placements()[1].rows), (10, 5));
        assert_eq!(g.placements()[1].z, -3);
        g.remove_placements(7);
        assert_eq!(g.placements().iter().map(|p| p.image_id).collect::<Vec<_>>(), vec![9]);
        // clear-all empties them
        g.clear_placements();
        assert!(g.placements().is_empty());
    }

    #[test]
    fn reflow_keeps_placements_anchored_to_content() {
        let mut g = Grid::new(4, 8);
        g.set_scrollback_limit(100);
        // a marker line, then the image on the line below it
        for c in "mark".chars() {
            g.put_char(c);
        }
        g.linefeed();
        g.carriage_return();
        g.place_image_at(1, 1, 2, 0, 0, 0);
        assert_eq!(g.placements().len(), 1);
        // width change reflows; the placement survives on its content line
        g.resize(4, 12);
        let pl = g.placements()[0];
        assert_eq!(pl.image_id, 1);
        assert_eq!(pl.col, 2);
        // "mark" still fits one row at the new width, so the image stays on
        // the physical line right after it
        assert_eq!(pl.abs_line, g.abs_base() + 1);
    }

    #[test]
    fn next_cell_writes_continuation_and_advances_two() {
        let mut g = Grid::new(2, 6);
        g.put_char('世');
        assert_eq!(g.lines[0][0].c, '世');
        assert_eq!(g.lines[0][1].c, '\0');
        assert_eq!(g.cursor.col, 2);
    }

    #[test]
    fn overwriting_wide_lead_clears_orphan_continuation() {
        let mut g = Grid::new(2, 6);
        g.put_char('世');
        g.cursor.col = 0;
        g.put_char('a');
        assert_eq!(g.lines[0][0].c, 'a');
        // the stale continuation must be blanked, not left as a phantom gap
        assert_eq!(g.lines[0][1].c, ' ');
    }

    #[test]
    fn overwriting_wide_tail_clears_orphan_lead() {
        let mut g = Grid::new(2, 6);
        g.put_char('世');
        g.cursor.col = 1;
        g.put_char('b');
        assert_eq!(g.lines[0][1].c, 'b');
        // the now-orphaned lead must be blanked
        assert_eq!(g.lines[0][0].c, ' ');
    }

    #[test]
    fn address_hints_require_four_octets_and_a_valid_optional_port() {
        for s in ["0.0.0.0", "127.0.0.1:0", "255.255.255.255:65535"] {
            assert!(is_hint(s), "{s}");
        }
        for s in ["1.2.3", "1.2.3.4.5", "1..3.4", "256.2.3.4", "1.2.3.4:", "1.2.3.4:65536"] {
            assert!(!is_hint(s), "{s}");
        }
    }

    #[test]
    fn hint_spans_find_links_paths_hashes_and_addresses() {
        let mut g = Grid::new(3, 80);
        for c in "see (https://a.io/x). at src/main.rs:12, 1a2b3c4 \u{4e2d}10.0.0.1:22 12/11/2026 cafe deadbeefs".chars() {
            g.put_char(c);
        }
        assert_eq!(
            g.hint_spans(),
            [
                (vec![(0, 5, 19)], "https://a.io/x".to_string()),
                (vec![(0, 25, 39)], "src/main.rs:12".to_string()),
                (vec![(0, 41, 48)], "1a2b3c4".to_string()),
            ]
        );
        let mut g = Grid::new(2, 40);
        for c in "\u{4e2d}x 10.0.0.1:22 href=http://b.co/q".chars() {
            g.put_char(c);
        }
        assert_eq!(
            g.hint_spans(),
            [
                (vec![(0, 4, 15)], "10.0.0.1:22".to_string()),
                (vec![(0, 21, 34)], "http://b.co/q".to_string())
            ]
        );
        let mut g = Grid::new(3, 10);
        for c in "cat /usr/share/doc/x.txt".chars() {
            g.put_char(c);
        }
        assert_eq!(g.hint_spans(), [(vec![(0, 4, 10), (1, 0, 10), (2, 0, 4)], "/usr/share/doc/x.txt".to_string())]);
    }

    #[test]
    fn hints_keep_implicit_wrapped_spaces_between_tokens() {
        let mut t = crate::term::Terminal::new(9, 1);
        // The wide glyph leaves one unused, soft-wrapped row after the
        // first token in a one-column pane.
        vte::Parser::new().advance(&mut t, "a/b界/c".as_bytes());
        let g = &mut t.grid;
        assert!(g.lines[3].wrapped && g.lines[3].untouched());
        assert_eq!(
            g.hint_spans(),
            [
                (vec![(0, 0, 1), (1, 0, 1), (2, 0, 1)], "a/b".to_string()),
                (vec![(4, 0, 2), (5, 0, 1), (6, 0, 1)], "界/c".to_string()),
            ]
        );
        assert!(g.lines[3].untouched());
        assert!(g.lines[7..].iter().all(Line::untouched));

        // A zero-width placeholder contains no delimiter, so the two
        // pieces still join if that row has no cells at all.
        g.lines[3].set_width(0);
        assert_eq!(
            g.hint_spans(),
            [(vec![(0, 0, 1), (1, 0, 1), (2, 0, 1), (4, 0, 2), (5, 0, 1), (6, 0, 1)], "a/b界/c".to_string())]
        );
        assert!(g.lines[3].untouched());
    }

    #[test]
    fn url_at_detects_web_link_and_trims_punctuation() {
        let mut g = Grid::new(2, 40);
        for c in "see http://a.com/x.".chars() {
            g.put_char(c);
        }
        let cells = g.line_at(0).materialized_cells().expect("written URL row");
        // cursor inside the url -> detected, trailing '.' trimmed
        let (s, e, url) = g.url_in_viewport_row(0, 10, cells).expect("url under cursor");
        assert_eq!(url, "http://a.com/x");
        assert_eq!(s, 4);
        assert_eq!(e, 4 + "http://a.com/x".len());
        // cursor over the leading "see" is not a link
        assert!(g.url_in_viewport_row(0, 1, cells).is_none());
    }

    #[test]
    fn hyperlink_ids_stay_in_insertion_order_across_growth_and_overflow() {
        let mut g = Grid::new(2, 8);
        let mut targets = Vec::new();
        for i in 1..MAX_LINKS {
            let target = format!("fixture/δ;{:04}", i * 73 % MAX_LINKS);
            g.set_link(Some(&target));
            assert_eq!(g.cursor.link as usize, i);
            targets.push(target);
        }
        g.set_link(Some("fixture/extra"));
        assert_eq!(g.cursor.link, 0);
        // Existing IDs still resolve when there is no room for a new one.
        for (i, target) in targets.iter().enumerate().rev() {
            g.set_link(Some(target));
            assert_eq!(g.cursor.link as usize, i + 1);
            assert_eq!(g.link_uri(g.cursor.link), Some(target.as_str()));
            g.set_link(None);
        }
        assert_eq!(g.links.len(), MAX_LINKS);
        assert_eq!(g.link_uri(0), None);
    }

    #[test]
    fn hyperlink_table_and_targets_are_bounded() {
        let mut g = Grid::new(2, 8);
        g.set_link(Some(&"x".repeat(MAX_LINK_BYTES + 1)));
        assert_eq!(g.cursor.link, 0);
        for i in 0..MAX_LINKS - 1 {
            g.set_link(Some(&format!("https://example.test/{i}")));
        }
        assert_eq!(g.links.len(), MAX_LINKS);
        g.set_link(Some("https://example.test/overflow"));
        assert_eq!(g.cursor.link, 0);
    }

    #[test]
    fn word_navigation_preserves_implicit_rows_and_colored_blanks() {
        let mut t = crate::term::Terminal::new(8, 12);
        vte::Parser::new().advance(&mut t, b"ready> \x1b[4;1H\x1b[44m\x1b[2K\x1b[0m\x1b[1;8H");
        let g = &t.grid;
        let unwritten = [1, 2, 4, 5, 6, 7];
        assert!(unwritten.iter().all(|&row| g.lines[row].untouched()));
        assert_eq!(g.lines[3].erased_bg(), Some(Color::Indexed(4)));

        let start = (g.viewport_to_abs(0), g.cursor.col);
        let last = (g.viewport_to_abs(7), 11);
        assert_eq!(g.word_boundary(start, true), last);
        assert_eq!(g.word_boundary(last, false), (start.0, 5));
        assert_eq!(g.word_bounds(4, 6), (0, 11));
        assert_eq!(g.word_bounds(3, 6), (0, 11));
        assert!(unwritten.iter().all(|&row| g.lines[row].untouched()));
        assert_eq!(g.lines[3].erased_bg(), Some(Color::Indexed(4)));
    }

    #[test]
    fn word_boundary_moves_within_and_between_runs() {
        let mut g = Grid::new(2, 32);
        for c in "one  two/three !! four".chars() {
            g.put_char(c);
        }
        let row = g.abs_base();
        assert_eq!(g.word_boundary((row, 1), false), (row, 0));
        assert_eq!(g.word_boundary((row, 1), true), (row, 2));
        assert_eq!(g.word_boundary((row, 2), true), (row, 13));
        assert_eq!(g.word_boundary((row, 5), false), (row, 0));
        assert_eq!(g.word_boundary((row, 13), true), (row, 16));
        assert_eq!(g.word_boundary((row, 16), true), (row, 21));
    }

    #[test]
    fn word_boundary_crosses_wraps_but_respects_hard_lines() {
        let mut wrapped = Grid::new(3, 6);
        for c in "alpha beta".chars() {
            wrapped.put_char(c);
        }
        let row = wrapped.abs_base();
        assert_eq!(wrapped.word_boundary((row, 0), true), (row, 4));
        assert_eq!(wrapped.word_boundary((row, 4), true), (row + 1, 3));
        assert_eq!(wrapped.word_boundary((row + 1, 3), false), (row + 1, 0));
        assert_eq!(wrapped.word_boundary((row + 1, 0), false), (row, 0));

        let mut hard = Grid::new(3, 5);
        for c in "abcde".chars() {
            hard.put_char(c);
        }
        hard.linefeed();
        hard.carriage_return();
        for c in "fgh".chars() {
            hard.put_char(c);
        }
        let row = hard.abs_base();
        assert_eq!(hard.word_boundary((row, 0), true), (row, 4));
        assert_eq!(hard.word_boundary((row, 4), true), (row + 1, 2));
        assert_eq!(hard.word_boundary((row + 1, 2), false), (row + 1, 0));
        assert_eq!(hard.word_boundary((row + 1, 0), false), (row, 0));
    }

    #[test]
    fn word_class_keeps_a_wide_cell_with_its_run() {
        let mut g = Grid::new(2, 8);
        for c in "世a".chars() {
            g.put_char(c);
        }
        let row = g.abs_base();
        assert_eq!(g.word_bounds(0, 1), (0, 2));
        assert_eq!(g.word_boundary((row, 0), true), (row, 2));
    }

    #[test]
    fn find_seed_rejects_only_retained_breaks() {
        let mut g = Grid::new(2, 4);
        for c in "ab  cd".chars() {
            g.put_char(c);
        }
        let (a, b) = ((1, 3), (0, 0));
        assert_eq!(g.find_seed(a, b, false).as_deref(), Some("ab  cd"));
        assert_eq!(g.find_seed(a, b, true), None);
        g.lines[0].wrapped = false;
        assert_eq!(g.find_seed(a, b, false), None);
        assert_eq!(g.selected_text(a, b, false), "ab\ncd");

        // Only "cd" remains selected after the first row leaves history.
        g.set_scrollback_limit(0);
        g.linefeed();
        assert_eq!(g.find_seed(a, b, false).as_deref(), Some("cd"));
        assert_eq!(g.find_seed(a, b, true).as_deref(), Some("cd"));
    }

    #[test]
    fn find_seed_counts_scalars_after_trimming_the_last_row() {
        let mut g = Grid::new(4, 64);
        for line in &mut g.lines[..2] {
            line.wrapped = true;
            for cell in line.iter_mut() {
                cell.c = '𐐀';
            }
        }
        let seed = "𐐀".repeat(128);
        assert_eq!(g.find_seed((0, 0), (2, 63), false).as_deref(), Some(seed.as_str()));
        g.lines[2][0].c = 'x';
        assert_eq!(g.find_seed((0, 0), (2, 63), false), None);
        g.lines[2].wrapped = true;
        assert_eq!(g.find_seed((0, 0), (3, 63), false), None);
        assert_eq!(g.selected_text((0, 0), (3, 63), false), format!("{seed}x{}", " ".repeat(63)));
    }

    #[test]
    fn find_seed_preserves_combining_marks_and_trims_only_copy_padding() {
        let mut g = Grid::new(17, 4);
        let seed = "e\u{301}".repeat(64);
        for c in seed.chars() {
            g.put_char(c);
        }
        assert_eq!(g.find_seed((0, 0), (15, 3), false).as_deref(), Some(seed.as_str()));
        g.put_char('x');
        assert_eq!(g.find_seed((0, 0), (16, 3), false), None);

        let mut g = Grid::new(1, 1024);
        g.cursor.attrs.set_hidden(true);
        for c in "  漢 \u{2003} ".chars() {
            g.put_char(c);
        }
        assert_eq!(g.find_seed((0, 0), (0, 1023), false).as_deref(), Some("  漢 \u{2003}"));
        g.lines[0][1].c = '\n';
        assert_eq!(g.find_seed((0, 0), (0, 1023), false), None);
    }

    #[test]
    fn selected_text_reads_scrollback_when_scrolled() {
        let mut g = Grid::new(2, 4);
        for line in ["aa", "bb", "cc", "dd"] {
            for c in line.chars() {
                g.put_char(c);
            }
            g.linefeed();
            g.carriage_return();
        }
        // older rows pushed to scrollback; scroll the view to the top
        g.scroll_view(g.scrollback.len() as isize);
        // viewport rows now show scrollback, and a selection over them must copy
        // what is visible, not the live screen
        assert_eq!(g.selected_text((0, 0), (0, 1), false), "aa");
        assert_eq!(g.selected_text((1, 0), (1, 1), false), "bb");
        assert_eq!(g.selected_text((0, 0), (1, 1), false), "aa\nbb");
    }

    #[test]
    fn ed3_keeps_reusable_ring_capacity() {
        let mut g = Grid::new(4, 5);
        for _ in 0..6200 {
            g.mark_prompt();
            g.linefeed();
        }
        let capacity = (g.scrollback.capacity(), g.prompts.capacity());
        g.erase_in_display(3);
        assert!(g.scrollback.is_empty());
        assert_eq!((g.scrollback.capacity(), g.prompts.capacity()), capacity);
    }

    #[test]
    fn history_clear_releases_large_rings_but_keeps_live_prompts() {
        let mut g = Grid::new(4, 5);
        for _ in 0..6200 {
            g.mark_prompt();
            g.linefeed();
        }
        g.mark_prompt();
        let base = g.viewport_to_abs(0);
        let visible: Vec<_> = g
            .prompt_rows()
            .filter_map(|(row, exit)| row.checked_sub(g.scrollback.len()).map(|r| (r, exit)))
            .collect();
        let history_cap = g.scrollback.capacity();
        let prompt_cap = g.prompts.capacity();
        g.scroll_view(12);
        g.clear_scrollback();
        assert_eq!(g.view_offset, 0);
        assert!(g.scrollback.is_empty());
        assert_eq!(g.abs_base(), base);
        assert_eq!(g.prompt_rows().collect::<Vec<_>>(), visible);
        assert!(g.scrollback.capacity() < history_cap);
        assert!(g.prompts.capacity() < prompt_cap);
        let small = (g.scrollback.capacity(), g.prompts.capacity());
        for _ in 0..10 {
            g.linefeed();
            g.mark_prompt();
        }
        g.clear_scrollback();
        assert_eq!((g.scrollback.capacity(), g.prompts.capacity()), small);
    }

    #[test]
    fn history_growth_stops_at_the_eviction_slot() {
        let mut g = Grid::new(2, 4);
        g.set_scrollback_limit(12);
        assert_eq!(g.scrollback.capacity(), 0);
        for _ in 0..100 {
            g.linefeed();
        }
        assert_eq!(g.scrollback.len(), 12);
        assert_eq!(g.scrollback.capacity(), 13);
        assert_eq!(g.abs_base(), 87);
    }

    #[test]
    fn lowering_history_limit_keeps_space_for_live_marks_and_the_next_eviction() {
        let mut g = Grid::new(4, 8);
        for _ in 0..6300 {
            g.mark_prompt();
            g.linefeed();
        }
        let old = (g.scrollback.capacity(), g.prompts.capacity());
        g.set_scrollback_limit(200);
        let reduced = (g.scrollback.capacity(), g.prompts.capacity());
        assert!(reduced.0 < old.0 && reduced.1 < old.1);
        assert_eq!(g.scrollback.len(), 200);
        for _ in 0..500 {
            g.mark_prompt();
            g.linefeed();
        }
        assert_eq!((g.scrollback.capacity(), g.prompts.capacity()), reduced);
        assert_eq!(g.scrollback.len(), 200);
        g.set_scrollback_limit(0);
        g.linefeed();
        assert!(g.scrollback.is_empty());
    }

    #[test]
    fn scroll_view_saturates_extreme_deltas() {
        let mut g = Grid::new(2, 4);
        for line in ["aa", "bb", "cc", "dd"] {
            for c in line.chars() {
                g.put_char(c);
            }
            g.linefeed();
            g.carriage_return();
        }
        g.scroll_view(isize::MAX);
        assert_eq!(g.view_offset, g.scrollback.len());
        g.scroll_view(isize::MIN);
        assert_eq!(g.view_offset, 0);
    }

    #[test]
    fn selection_anchors_to_content_not_the_viewport() {
        let mut g = Grid::new(2, 4);
        for line in ["aa", "bb", "cc", "dd"] {
            for c in line.chars() {
                g.put_char(c);
            }
            g.linefeed();
            g.carriage_return();
        }
        // anchor "bb" by absolute id while scrolled to the top
        g.scroll_view(g.scrollback.len() as isize);
        let abs = g.viewport_to_abs(1);
        let sel = ((abs, 0), (abs, 1));
        assert_eq!(g.selected_text(sel.0, sel.1, false), "bb");
        // the same anchors keep meaning "bb" wherever the view goes
        g.scroll_view(-(g.view_offset as isize));
        assert_eq!(g.selected_text(sel.0, sel.1, false), "bb");
        // and new output scrolling past doesn't move them either
        for c in "ee".chars() {
            g.put_char(c);
        }
        g.linefeed();
        assert_eq!(g.selected_text(sel.0, sel.1, false), "bb");
    }

    #[test]
    fn command_output_keeps_untouched_suffix_lazy_before_and_after_the_next_prompt() {
        let mut t = crate::term::Terminal::new(8, 12);
        let mut parser = vte::Parser::new();
        parser.advance(&mut t, b"\x1b]133;A\x07$ \x1b]133;B\x07fixture\r\n\x1b]133;C\x07");
        let block = t.grid.focused_block().expect("marked command");
        assert_eq!(block.mark.output, Some(1));
        assert_eq!(block.end, None);
        assert_eq!(t.grid.output_span(&block), None);
        assert!(t.grid.lines[1..].iter().all(Line::untouched));

        parser.advance(&mut t, b"\x1b[7;1H\x1b[44m\x1b[2K\x1b[0m\x1b[2;1H");
        assert_eq!(t.grid.output_span(&block), None);
        assert_eq!(t.grid.lines[6].erased_bg(), Some(Color::Indexed(4)));
        assert!([1, 2, 3, 4, 5, 7].iter().all(|&row| t.grid.lines[row].untouched()));

        parser.advance(&mut t, "abcdefghijk界z".as_bytes());
        assert!(t.grid.lines[1].wrapped);
        let (start, end) = ((1, 0), (2, 12));
        assert_eq!(t.grid.output_span(&block), Some((start, end)));
        assert_eq!(t.grid.selected_text(start, end, false), "abcdefghijk 界z");
        assert!([3, 4, 5, 7].iter().all(|&row| t.grid.lines[row].untouched()));

        parser.advance(&mut t, b"\r\n\x1b]133;D;0\x07\x1b]133;A\x07next> ");
        let done = t.grid.focused_block().expect("completed command");
        assert_eq!(done.end, Some(3));
        assert_eq!(t.grid.output_span(&done), Some((start, end)));
        assert_eq!(t.grid.selected_text(start, end, false), "abcdefghijk 界z");
        assert!([4, 5, 7].iter().all(|&row| t.grid.lines[row].untouched()));
    }

    #[test]
    fn command_output_selection_still_clips_an_evicted_block() {
        let mut t = crate::term::Terminal::new(4, 16);
        t.set_scrollback_limit(2);
        let mut parser = vte::Parser::new();
        parser.advance(&mut t, b"\x1b]133;A\x07$ \x1b]133;B\x07fixture\r\n\x1b]133;C\x07old");
        let stale = t.grid.focused_block().expect("marked command");
        for i in 0..12 {
            parser.advance(&mut t, format!("\r\nline {i:02}").as_bytes());
        }
        assert_eq!(t.grid.abs_base(), 8);
        assert_eq!(t.grid.focused_block(), None);
        let (a, b) = t.grid.output_span(&stale).expect("retained rows in stale span");
        assert_eq!((a, b), ((1, 0), (13, 16)));
        assert_eq!(t.grid.selected_text(a, b, false), "line 06\nline 07\nline 08\nline 09\nline 10\nline 11");
    }

    #[test]
    fn command_text_skips_padding_without_copying_the_prompt_or_cutting_clusters() {
        for (input, expected) in [
            ("", ""),
            ("   ", ""),
            (" \u{2003}echo \u{301}  ", "echo \u{301}"),
            ("  echo this wraps across rows 界  ", "echo this wraps across rows 界"),
            ("a  \n  b  ", "a\n  b"),
        ] {
            let mut g = Grid::new(6, 16);
            g.mark_prompt();
            g.put_char('>');
            g.put_char(' ');
            g.mark_input();
            for c in input.chars() {
                if c == '\n' {
                    g.linefeed();
                    g.carriage_return();
                } else {
                    g.put_char(c);
                }
            }
            g.linefeed();
            g.mark_output();
            assert_eq!(g.command_text(&g.focused_block().unwrap()), expected);
        }
    }

    #[test]
    fn text_export_preserves_untouched_trailing_and_interior_rows() {
        let mut g = Grid::new(7, 12);
        let allocated = |g: &Grid| g.lines.iter().filter(|line| !line.untouched()).count();
        assert_eq!(g.full_text(), "");
        assert_eq!(allocated(&g), 0);
        g.put_char('a');
        g.goto(3, 0);
        for c in "b c  ".chars() {
            g.put_char(c);
        }
        // A materialized blank row may still carry visible background color.
        g.goto(5, 0);
        g.cursor.bg = Color::Indexed(4);
        g.erase_in_line(2);
        assert_eq!(allocated(&g), 3);

        assert_eq!(g.full_span(), Some(((0, 0), (3, 2))));
        assert_eq!(g.full_text(), "a\n\n\nb c");
        assert_eq!(g.selected_text((0, 0), (6, 11), false), "a\n\n\nb c\n\n\n");
        assert_eq!(g.selected_text((0, 1), (6, 2), true), "\n\n\n c\n\n\n");
        assert_eq!(g.find_seed((3, 0), (3, 11), false).as_deref(), Some("b c"));
        assert_eq!(g.find_seed((0, 0), (3, 11), false), None);
        assert_eq!(allocated(&g), 3);
        assert_eq!(g.lines[5].erased_bg(), Some(Color::Indexed(4)));
        assert!([1, 2, 4, 6].iter().all(|&row| g.lines[row].untouched()));
    }

    #[test]
    fn text_export_keeps_soft_wrap_padding() {
        let mut g = Grid::new(4, 6);
        for c in "abc   X".chars() {
            g.put_char(c);
        }
        assert!(g.lines[0].wrapped);
        assert_eq!(g.full_text(), "abc   X");
        assert_eq!(g.selected_text((0, 0), (1, 5), true), "abc\nX");
        assert_eq!(g.find_seed((0, 0), (1, 0), false).as_deref(), Some("abc   X"));
        assert!(g.lines[2..].iter().all(Line::untouched));

        let mut g = Grid::new(4, 6);
        g.goto(0, 5);
        g.put_char('界');
        assert!(g.lines[0].wrapped);
        assert_eq!(g.full_text(), "      界");
        assert!(g.lines[2..].iter().all(Line::untouched));

        // In a one-column pane, the wide character wraps off the only
        // column without reading or writing that row. Its space still joins.
        let mut g = Grid::new(4, 1);
        g.put_char('界');
        assert!(g.lines[0].untouched() && g.lines[0].wrapped);
        assert_eq!(g.full_text(), " 界");
        assert!(g.lines[2..].iter().all(Line::untouched));
    }

    #[test]
    fn full_span_covers_history_and_skips_trailing_blank_rows() {
        let mut g = Grid::new(2, 4);
        assert_eq!(g.full_span(), None);
        for line in ["aa", "bb", "cc", "dd"] {
            for c in line.chars() {
                g.put_char(c);
            }
            g.linefeed();
            g.carriage_return();
        }
        let (start, end) = g.full_span().expect("printed text has a span");
        assert_eq!(g.selected_text(start, end, false), "aa\nbb\ncc\ndd");
        assert_eq!(g.full_text(), "aa\nbb\ncc\ndd");
    }

    #[test]
    fn selection_spans_more_than_one_screen() {
        let mut g = Grid::new(2, 4);
        g.set_scrollback_limit(100);
        for line in ["aa", "bb", "cc", "dd", "ee"] {
            for c in line.chars() {
                g.put_char(c);
            }
            g.linefeed();
            g.carriage_return();
        }
        // five content lines on a 2-row screen: an absolute-anchored range
        // covers all of them at once, which viewport coords never could
        let base = g.abs_base();
        assert_eq!(g.selected_text((base, 0), (base + 4, 1), false), "aa\nbb\ncc\ndd\nee");
    }

    #[test]
    fn selection_skips_evicted_lines_and_round_trips_the_view() {
        let mut g = Grid::new(2, 4);
        g.set_scrollback_limit(2);
        for line in ["aa", "bb", "cc", "dd", "ee"] {
            for c in line.chars() {
                g.put_char(c);
            }
            g.linefeed();
            g.carriage_return();
        }
        // a selection whose start line has been evicted copies what remains
        assert_eq!(g.selected_text((0, 0), (g.abs_base() + 1, 1), false), "cc\ndd");
        // abs <-> viewport round-trip while scrolled into history
        g.scroll_view(g.scrollback.len() as isize);
        for r in 0..g.rows {
            assert_eq!(g.abs_to_viewport(g.viewport_to_abs(r)), Some(r));
        }
        // an id below the retained window maps nowhere
        assert_eq!(g.abs_to_viewport(g.abs_base().wrapping_sub(1)), None);
    }

    #[test]
    fn block_selection_copies_a_column_rectangle() {
        let mut g = Grid::new(4, 8);
        for line in ["abcd", "efgh", "ijkl"] {
            for c in line.chars() {
                g.put_char(c);
            }
            g.linefeed();
            g.carriage_return();
        }
        // a 2-wide rectangle over the middle columns of three rows
        assert_eq!(g.selected_text((0, 1), (2, 2), true), "bc\nfg\njk");
        // endpoints given in any corner order select the same rectangle
        assert_eq!(g.selected_text((2, 2), (0, 1), true), "bc\nfg\njk");
        assert_eq!(g.selected_text((0, 2), (2, 1), true), "bc\nfg\njk");
        // stream mode over the same endpoints runs through line ends instead
        assert_eq!(g.selected_text((0, 1), (2, 2), false), "bcd\nefgh\nijk");
    }

    #[test]
    fn prompt_history_survives_eviction_jumps_and_redraw() {
        let mut g = Grid::new(5, 16);
        g.set_scrollback_limit(185);
        // Keep enough marks for a long history, then wrap the ring repeatedly.
        for i in 0..1110 {
            if i % 2 == 0 {
                g.mark_prompt();
                g.set_last_prompt_exit(Some(i));
            }
            g.put_char('x');
            g.carriage_return();
            g.linefeed();
        }
        let base = g.abs_base();
        let expected: Vec<_> = (base..1110)
            .filter(|i| i % 2 == 0)
            .map(|i| ((i - base) as usize, Some(i as i32)))
            .collect();
        assert_eq!(g.prompt_rows().collect::<Vec<_>>(), expected);
        // Never reselect the centered prompt. Also check a row between marks.
        for (center, forward, target) in [(1000, true, 1002), (1000, false, 998),
                                          (1001, true, 1002), (1001, false, 1000)] {
            g.scroll_to_abs(center);
            assert!(g.jump_prompt(forward));
            assert_eq!(g.viewport_to_abs(2), target);
        }
        g.goto(1, 0); // absolute row 1107, just before the last prompt
        g.add_mark();
        g.add_mark();
        assert_eq!(g.command_blocks().count(), expected.len() + 1);
        g.mark_prompt();
        g.set_last_prompt_exit(Some(17));
        g.set_scrollback_limit(6);
        let lines: Vec<_> = g.command_blocks().map(|b| b.mark.line).collect();
        assert_eq!(lines, [1100, 1102, 1104, 1106, 1107]);
        g.clear_scrollback();
        g.resize(5, 8);
        assert_eq!(g.prompt_rows().collect::<Vec<_>>(), [(0, Some(1106)), (1, Some(17))]);
    }

    #[test]
    fn prompt_marks_prune_and_jump() {
        let mut g = Grid::new(3, 8);
        g.set_scrollback_limit(100);
        // five prompts separated by several line feeds so they land in distinct
        // scroll positions
        for _ in 0..5 {
            g.mark_prompt();
            for _ in 0..5 {
                g.linefeed();
            }
        }
        // generous limit: nothing evicted, every mark within the retained window
        assert_eq!(g.prompts.len(), 5);
        assert!(g.prompts.iter().all(|m| m.line >= g.prompt_base()));
        assert_eq!(g.prompt_rows().count(), 5);
        // from the live bottom, jumping back reaches a prompt and scrolls up
        assert!(g.jump_prompt(false));
        let v1 = g.view_offset;
        assert!(v1 > 0);
        // jumping back again reaches an earlier prompt, further up
        assert!(g.jump_prompt(false));
        let v2 = g.view_offset;
        assert!(v2 > v1);
        // forward brings the view back down toward the live screen
        assert!(g.jump_prompt(true));
        assert!(g.view_offset < v2);
    }

    #[test]
    fn height_changes_keep_history_order_and_viewport_anchors() {
        let mut g = Grid::new(8, 6);
        for c in 'a'..='j' {
            g.mark_prompt();
            g.put_char(c);
            if c != 'j' {
                g.carriage_return();
                g.linefeed();
            }
        }
        g.scroll_view(1);
        let top = g.viewport_to_abs(0);
        g.resize(6, 6);
        assert_eq!(g.viewport_to_abs(0), top);
        assert_eq!(g.scrollback.iter().map(|line| line[0].c).collect::<String>(), "abcd");
        assert_eq!(g.cursor.row, 5);

        // Shrink past the history cap; even some newly scrolled rows expire.
        g.set_scrollback_limit(2);
        g.resize(3, 6);
        assert_eq!(g.scrollback.iter().map(|line| line[0].c).collect::<String>(), "fg");
        assert_eq!(g.lines.iter().map(|line| line[0].c).collect::<String>(), "hij");
        assert_eq!((g.view_offset, g.abs_base()), (2, 5));
        assert_eq!(g.prompts.iter().map(|p| p.line).collect::<Vec<_>>(), [5, 6, 7, 8, 9]);

        // Pull the surviving rows back in order and pad below the cursor.
        g.resize(8, 6);
        assert_eq!(g.lines.iter().map(|line| line[0].c).collect::<String>(), "fghij   ");
        assert_eq!((g.cursor.row, g.view_offset, g.abs_base()), (4, 0, 5));
        assert!(g.scrollback.is_empty());

        g.set_scrollback_limit(0);
        g.resize(1, 6);
        assert_eq!(g.lines[0][0].c, 'j');
        assert_eq!((g.cursor.row, g.view_offset, g.abs_base()), (0, 0, 9));
        assert_eq!(g.prompts.iter().map(|p| p.line).collect::<Vec<_>>(), [9]);
        assert!(g.scrollback.is_empty());
    }

    #[test]
    fn growing_the_screen_keeps_prompt_marks_on_their_lines() {
        let mut g = Grid::new(3, 8);
        g.put_char('p');
        g.mark_prompt();
        for _ in 0..5 {
            g.linefeed();
        }
        let before: Vec<_> = g.prompt_rows().collect();
        let abs = g.prompts[0].line;
        g.resize(6, 8);
        assert_eq!(g.prompt_rows().collect::<Vec<_>>(), before);
        assert_eq!(g.line_at_abs(abs).map(|line| line[0].c), Some('p'));
    }

    // exit codes stamp the newest mark, survive reflow, and come back out of
    // prompt_rows in order
    #[test]
    fn prompt_marks_carry_exit_codes() {
        let mut g = Grid::new(3, 10);
        g.set_scrollback_limit(100);
        for (i, code) in [Some(0), Some(1), None].iter().enumerate() {
            g.mark_prompt();
            for ch in format!("prompt-{i}").chars() {
                g.put_char(ch);
            }
            g.set_last_prompt_exit(*code);
            g.carriage_return();
            g.linefeed();
        }
        let exits: Vec<_> = g.prompt_rows().map(|(_, e)| e).collect();
        assert_eq!(exits, vec![Some(0), Some(1), None]);
        // a D with no payload leaves the previous stamp alone
        g.set_last_prompt_exit(None);
        assert_eq!(g.prompt_rows().last().unwrap().1, None);
        // reflow to a narrower width keeps each mark's stamp
        g.resize(3, 7);
        let exits: Vec<_> = g.prompt_rows().map(|(_, e)| e).collect();
        assert_eq!(exits, vec![Some(0), Some(1), None]);
    }

    #[test]
    fn copy_trims_only_the_selected_physical_row() {
        let mut g = Grid::new(2, 4);
        for c in "ab   ".chars() {
            g.put_char(c);
        }
        // The continuation is blank, but the two spaces before it were typed.
        assert!(g.lines[0].wrapped);
        assert_eq!(g.selected_text((0, 0), (1, 3), false), "ab  ");
        assert_eq!(g.selected_text((1, 3), (0, 0), true), "ab\n");
        assert_eq!(g.selected_text((1, 0), (1, 3), false), "");

        // A trailing cluster can contain its own spaces before cell padding.
        g.lines[1][0].cluster = g.intern_cluster("e\u{301} ");
        assert_eq!(g.selected_text((0, 0), (1, 3), false), "ab  e\u{301}");
    }

    #[test]
    fn copying_padding_skips_allocation_and_preserves_a_wide_lead() {
        let mut g = Grid::new(1, 400);
        g.put_char('界');
        // Selecting only the trailing continuation and blanks is empty,
        // even in reverse block mode. Never allocate a whole row to trim it.
        let empty = g.selected_text((0, 399), (0, 1), true);
        assert!(empty.is_empty());
        assert_eq!(empty.capacity(), 0);
        assert_eq!(g.selected_text((0, 0), (0, 399), false), "界");
        assert_eq!(g.find_seed((0, 0), (0, 399), false).as_deref(), Some("界"));
    }

    #[test]
    fn copy_joins_soft_wrapped_lines() {
        let mut g = Grid::new(3, 4);
        // 6 chars into a 4-col grid: "abcd" soft-wraps into "ef"
        for c in "abcdef".chars() {
            g.put_char(c);
        }
        assert!(g.lines[0].wrapped);
        // the soft wrap is the terminal's, not the text's: copy unbroken
        assert_eq!(g.selected_text((0, 0), (1, 3), false), "abcdef");
        // a real newline still breaks
        g.linefeed();
        g.carriage_return();
        for c in "gh".chars() {
            g.put_char(c);
        }
        assert_eq!(g.selected_text((0, 0), (2, 3), false), "abcdef\ngh");
        // block mode keeps one line per row (a column extract)
        assert_eq!(g.selected_text((0, 0), (1, 1), true), "ab\nef");
    }

    #[test]
    fn ed3_clears_scrollback_but_ed2_keeps_it() {
        let mut g = Grid::new(2, 4);
        for line in ["aa", "bb", "cc", "dd"] {
            for c in line.chars() {
                g.put_char(c);
            }
            g.linefeed();
            g.carriage_return();
        }
        assert!(!g.scrollback.is_empty());
        g.erase_in_display(2);
        assert!(!g.scrollback.is_empty(), "ED 2 clears the screen only");
        g.erase_in_display(3);
        assert!(g.scrollback.is_empty(), "ED 3 erases saved lines");
        assert_eq!(g.view_offset, 0);
    }

    #[test]
    fn scrolled_view_stays_anchored_while_output_streams() {
        let mut g = Grid::new(2, 4);
        for line in ["aa", "bb", "cc", "dd"] {
            for c in line.chars() {
                g.put_char(c);
            }
            g.linefeed();
            g.carriage_return();
        }
        // scroll up to read history: the oldest line is on screen
        g.scroll_view(g.scrollback.len() as isize);
        assert_eq!(g.line_at(0)[0].c, 'a');
        let before = g.view_offset;
        // new output must not yank the view off the text being read: the
        // offset rides up with each line entering scrollback
        for c in "ee".chars() {
            g.put_char(c);
        }
        g.linefeed();
        g.carriage_return();
        assert_eq!(g.view_offset, before + 1);
        assert_eq!(g.line_at(0)[0].c, 'a');
        // returning to the live bottom still works
        g.scroll_view(-(g.view_offset as isize));
        assert_eq!(g.view_offset, 0);
    }

    #[test]
    fn jump_prompt_without_marks_is_noop() {
        let mut g = Grid::new(3, 8);
        assert!(!g.jump_prompt(false));
        assert!(!g.jump_prompt(true));
        assert_eq!(g.view_offset, 0);
    }

    fn row_text(g: &Grid, r: usize) -> String {
        g.lines[r].iter().map(|c| c.c).collect::<String>().trim_end().to_string()
    }

    #[test]
    fn sgr_pen_keeps_decimal_components_and_palette_ranges() {
        let mut attrs = Attrs::default();
        for n in 0..=u8::MAX {
            let fg = Color::Rgb(n, 255 - n, n.wrapping_mul(3));
            let bg = Color::Indexed(n);
            attrs.ul = Color::Rgb(n, n, n);
            let indexed = match n {
                0..=7 => (40 + n as u16).to_string(),
                8..=15 => (100 + (n - 8) as u16).to_string(),
                _ => format!("48:5:{n}"),
            };
            assert_eq!(
                sgr_pen(fg, bg, &attrs),
                format!("0;38:2:{n}:{}:{};{indexed};58:2:{n}:{n}:{n}m", 255 - n, n.wrapping_mul(3)),
            );
        }
        let mut attrs = Attrs::default();
        attrs.set_bold(true);
        attrs.set_dim(true);
        attrs.set_italic(true);
        attrs.set_blink(true);
        attrs.set_inverse(true);
        attrs.set_hidden(true);
        attrs.set_strike(true);
        attrs.set_overline(true);
        attrs.set_underline(UnderlineStyle::Dashed);
        attrs.ul = Color::Indexed(3);
        assert_eq!(
            sgr_pen(Color::Indexed(11), Color::DefaultBg, &attrs),
            "0;1;2;3;5;7;8;9;53;4:5;93;58:5:3m",
        );
    }

    #[test]
    fn saved_pens_coalesce_equal_encodings_and_reset_on_each_row() {
        let mut g = Grid::new(2, 8);
        for c in "abcd".chars() {
            g.put_char(c);
        }
        g.lines[0][1].fg = Color::DefaultBg;
        g.lines[0][2].fg = Color::Indexed(2);
        g.lines[0][3].fg = Color::Indexed(2);
        g.lines[0][3].attrs.set_hidden(true);
        g.lines[0][4].c = 'e';
        g.lines[0][4].fg = Color::Indexed(2);
        g.lines[1][0].c = 'f';
        g.lines[1][0].fg = Color::Indexed(2);
        assert_eq!(g.to_vt(2), "ab\x1b[0;32mc e\x1b[0m\r\n\x1b[0;32mf\x1b[0m\r\n");
    }

    #[test]
    fn reflow_rejoins_and_resplits_on_width_increase() {
        let mut g = Grid::new(5, 20);
        for c in "0123456789ABCDEFGHIJabcdefghij0123456789ABCDEFGHIJ".chars() {
            g.put_char(c);
        }
        g.resize(5, 40);
        assert_eq!(row_text(&g, 0), "0123456789ABCDEFGHIJabcdefghij0123456789");
        assert_eq!(row_text(&g, 1), "ABCDEFGHIJ");
        // cursor stays at the logical end (offset 50 -> row 1, col 10)
        assert_eq!((g.cursor.row, g.cursor.col), (1, 10));
    }

    #[test]
    fn reflow_splits_on_width_decrease_without_losing_content() {
        let mut g = Grid::new(5, 40);
        for c in "012345678901234567890123456789".chars() {
            g.put_char(c);
        }
        g.resize(5, 20);
        assert_eq!(row_text(&g, 0), "01234567890123456789");
        assert_eq!(row_text(&g, 1), "0123456789");
    }

    #[test]
    fn narrowing_leaves_no_blank_row_after_a_line_erased_in_color() {
        let mut g = Grid::new(4, 20);
        g.cursor.fg = Color::Indexed(1);
        for line in ["one", "two"] {
            g.erase_in_line(0);
            g.put_ascii(line.as_bytes());
            g.carriage_return();
            g.linefeed();
        }
        g.resize(4, 10);
        assert_eq!([0, 1, 2].map(|r| row_text(&g, r)), ["one", "two", ""]);
        assert!(g.scrollback.is_empty());
    }

    #[test]
    fn reflow_keeps_the_tail_of_a_partly_evicted_logical_line() {
        let mut g = Grid::new(4, 12);
        g.set_scrollback_limit(1);
        g.mark_prompt();
        for ch in "abcdefghijklmnopqrstuvwxyz01234567".chars() {
            g.put_char(ch);
        }
        g.mark_prompt();
        g.mark_input();
        g.place_image_at(7, 0, 9, 1, 1, 0);
        g.place_image_at(8, 2, 1, 1, 1, 0);

        // Nine segments, of which only the last three fit. The cursor,
        // second mark and second image need the same six-row translation.
        g.resize(2, 4);
        assert_eq!(g.scrollback.len(), 1);
        assert_eq!(g.selected_text((0, 0), (2, 3), false), "yz01234567");
        assert_eq!((g.cursor.row, g.cursor.col), (1, 2));
        assert_eq!(g.prompts.len(), 1);
        assert_eq!((g.prompts[0].line, g.prompts[0].input), (0, Some((2, 2))));
        assert_eq!(g.placements.len(), 1);
        let pl = g.placements[0];
        assert_eq!((pl.image_id, pl.abs_line, pl.col), (8, 0, 1));
        g.scroll_view(1);
        assert_eq!(g.line_at(0)[0].c, 'y');
        g.resize(2, 10);
        assert_eq!(g.view_offset, 0);
        assert_eq!(row_text(&g, 0), "yz01234567");
    }

    #[test]
    fn reflow_trims_default_padding_across_several_continuation_rows() {
        let mut g = Grid::new(4, 5);
        g.lines[0][0].c = 'a';
        g.lines[0].wrapped = true;
        g.lines[1].wrapped = true;
        g.goto(3, 0);
        g.put_char('b');
        g.resize(4, 3);
        assert!(g.scrollback.is_empty());
        assert_eq!(row_text(&g, 0), "a");
        assert_eq!(row_text(&g, 1), "b");
        assert!(!g.lines[0].wrapped);
        assert_eq!((g.cursor.row, g.cursor.col), (1, 1));
    }

    #[test]
    fn reflow_keeps_styled_spaces_on_both_sides_of_the_new_edge() {
        let mut g = Grid::new(4, 8);
        g.lines[0][0].c = 'a';
        g.lines[0][4].bg = Color::Indexed(2);
        g.lines[1][0].c = 'b';
        g.lines[1][3].attrs.set_inverse(true);
        g.goto(1, 3);

        g.resize(4, 4);
        assert!(g.lines[0].wrapped);
        assert_eq!(g.lines[1][0].bg, Color::Indexed(2));
        assert_eq!(row_text(&g, 2), "b");
        assert!(g.lines[2][3].attrs.inverse());
        assert_eq!((g.cursor.row, g.cursor.col), (2, 3));

        g.resize(4, 9);
        assert_eq!(g.lines[0][4].bg, Color::Indexed(2));
        assert!(g.lines[1][3].attrs.inverse());
        assert_eq!((g.cursor.row, g.cursor.col), (1, 3));
        assert!(g.lines.iter().all(|l| !l.wrapped && l.len() == 9 && l.capacity() == 9));
    }

    #[test]
    fn rewrap_only_pads_partial_rows_for_the_live_grid() {
        let bce = Cell { bg: Color::Indexed(4), ..Cell::default() };
        for tail in [Cell::default(), bce] {
            for compact in [false, true] {
                let ink = Cell { c: 'x', ..Cell::default() };
                let rows = [Line::new(vec![ink; 7], true), Line::new(vec![ink, tail], false)];
                let mut out = Vec::new();
                rewrap_rows(rows.into_iter(), 4, 9, 4, compact, &mut out);
                assert_eq!(out.len(), 2);
                assert!(out[0].wrapped && !out[1].wrapped);
                assert_eq!(out[0][..], [ink; 4]);
                assert_eq!(out[1][0], tail);
                assert_eq!(out[1].len(), if compact { 1 } else { 4 });
                if compact {
                    out[1].compact_history();
                    assert_eq!(out[1].len(), usize::from(tail == bce));
                } else {
                    assert_eq!(out[1][1..], [Cell::default(); 3]);
                }
            }
        }
        let mut out = Vec::new();
        rewrap_rows([blank_line(8)].into_iter(), 0, 0, 4, true, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].len(), 0);
        assert!(!out[0].wrapped);
    }

    #[test]
    fn vte_reflow_keeps_exact_retained_suffix_at_small_history_limits() {
        let setup = |limit| {
            let mut t = crate::term::Terminal::new(12, 8);
            t.set_scrollback_limit(limit);
            let mut p = vte::Parser::new();
            p.advance(&mut t, "first line 界\r\nsecond long colored\x1b[44m \x1b[0m\r\nlast".as_bytes());
            p.advance(&mut t, b"\x1b[5;5H\x1b[?1049h\x1b[33malt text");
            t.resize(2, 4);
            assert!(t.using_alt);
            assert!(t.grid.lines.iter().all(|l| l.len() == 4));
            p.advance(&mut t, b"\x1b[?1049l");
            assert!(!t.using_alt);
            let generation = t.grid.reflow_gen;
            let cursor = (t.grid.cursor.row, t.grid.cursor.col);
            t.resize(2, 4);
            assert_eq!(generation, t.grid.reflow_gen);
            assert_eq!((t.grid.cursor.row, t.grid.cursor.col), cursor);
            t.grid
        };
        let full = setup(100);
        for limit in [0, 1, 2] {
            let g = setup(limit);
            assert_eq!(g.scrollback.len(), limit);
            assert_eq!((g.cursor.row, g.cursor.col), (full.cursor.row, full.cursor.col));
            let gs = g.abs_base();
            let fs = full.abs_base() + (full.total_lines() - g.total_lines()) as u64;
            for i in 0..g.total_lines() as u64 {
                assert_eq!(g.line_at_abs(gs + i), full.line_at_abs(fs + i));
            }
            let n = g.total_lines() as u64 - 1;
            for block in [false, true] {
                assert_eq!(g.selected_text((gs, 0), (gs + n, 3), block),
                           full.selected_text((fs, 0), (fs + n, 3), block));
            }
        }
    }

    #[test]
    fn reflow_pads_partial_rows_without_retaining_oversized_buffers() {
        let mut g = Grid::new(2, 120);
        for _ in 0..6 {
            for _ in 0..76 {
                g.put_char('x');
            }
            g.carriage_return();
            g.linefeed();
        }
        g.resize(2, 100);
        assert_eq!(g.scrollback.len(), 5);
        for line in &g.lines {
            assert_eq!(line.capacity(), 100);
            assert!(line[76..].iter().all(|cell| *cell == Cell::default()));
        }
        // history keeps only the text, at its exact size
        for line in &g.scrollback {
            assert_eq!((line.len(), line.capacity()), (76, 76));
        }
    }

    #[test]
    fn reflow_preserves_hard_newlines() {
        let mut g = Grid::new(5, 20);
        for c in "AAAA".chars() {
            g.put_char(c);
        }
        g.carriage_return();
        g.linefeed();
        for c in "BBBBBBBBBBBBBBBBBBBBBBBBB".chars() {
            g.put_char(c);
        }
        g.resize(5, 40);
        assert_eq!(row_text(&g, 0), "AAAA");
        assert_eq!(row_text(&g, 1), "BBBBBBBBBBBBBBBBBBBBBBBBB");
    }

    #[test]
    fn reflow_preserves_scrollback_content() {
        let mut g = Grid::new(4, 10);
        g.set_scrollback_limit(100);
        // ten distinct hard-newline lines on a 4-row screen, so six scroll into
        // scrollback; "line-NN" is 7 chars so nothing wraps at width 10
        for i in 0..10 {
            for ch in format!("line-{i:02}").chars() {
                g.put_char(ch);
            }
            g.carriage_return();
            g.linefeed();
        }
        // rejoin soft-wrapped physical rows into logical lines before reading,
        // so the check holds even at a width where the labels wrap
        let collect_labels = |g: &Grid| -> Vec<String> {
            let mut out = Vec::new();
            let mut cur = String::new();
            for l in g.scrollback.iter().chain(g.lines.iter()) {
                cur.extend(l.iter().map(|c| c.c));
                if !l.wrapped {
                    let t = cur.trim_end().to_string();
                    if t.starts_with("line-") {
                        out.push(t);
                    }
                    cur.clear();
                }
            }
            out
        };
        let expect: Vec<String> = (0..10).map(|i| format!("line-{i:02}")).collect();
        // widen then narrow: reflow drains + rejoins + redistributes scrollback
        // each time, and must never lose, duplicate, or reorder a line
        g.resize(4, 20);
        assert_eq!(collect_labels(&g), expect, "after widen");
        g.resize(4, 6);
        assert_eq!(collect_labels(&g), expect, "after narrow (each line wraps)");
        g.resize(4, 30);
        assert_eq!(collect_labels(&g), expect, "after re-widen");
    }

    #[test]
    fn reflow_preserves_prompt_marks() {
        let mut g = Grid::new(3, 10);
        g.set_scrollback_limit(100);
        for i in 0..5 {
            g.mark_prompt();
            for ch in format!("prompt-{i}").chars() {
                g.put_char(ch);
            }
            g.carriage_return();
            g.linefeed();
        }
        assert_eq!(g.prompts.len(), 5);

        g.resize(3, 7);
        assert_eq!(g.prompts.len(), 5);
        assert!(g.prompts.iter().all(|m| m.line >= g.prompt_base()));
        for mark in &g.prompts {
            let row = (mark.line - g.prompt_base()) as usize;
            let line = if row < g.scrollback.len() {
                &g.scrollback[row]
            } else {
                &g.lines[row - g.scrollback.len()]
            };
            assert_eq!(line.iter().take(7).map(|cell| cell.c).collect::<String>(), "prompt-");
        }

        assert!(g.jump_prompt(false));
        let first_jump = g.view_offset;
        assert!(first_jump > 0);
        assert!(g.jump_prompt(false));
        assert!(g.view_offset > first_jump);

        g.resize(3, 14);
        assert_eq!(g.prompts.len(), 5);
        assert!(g.jump_prompt(false));
    }

    #[test]
    fn reflow_prunes_prompt_marks_evicted_by_limit() {
        let mut g = Grid::new(3, 10);
        g.set_scrollback_limit(4);
        for i in 0..5 {
            g.mark_prompt();
            for ch in format!("prompt-{i}").chars() {
                g.put_char(ch);
            }
            g.carriage_return();
            g.linefeed();
        }

        g.resize(3, 7);
        assert_eq!(g.prompts.len(), 3);
        assert!(g.prompts.iter().all(|m| m.line >= g.prompt_base()));
        for mark in &g.prompts {
            let row = (mark.line - g.prompt_base()) as usize;
            let line = if row < g.scrollback.len() {
                &g.scrollback[row]
            } else {
                &g.lines[row - g.scrollback.len()]
            };
            assert_eq!(line.iter().take(7).map(|cell| cell.c).collect::<String>(), "prompt-");
        }
    }

    #[test]
    fn search_folds_case_unless_asked_and_skips_empty() {
        let mut g = Grid::new(3, 20);
        for c in "Hello World".chars() {
            g.put_char(c);
        }
        assert!(g.search("", false).hits.is_empty());
        assert_eq!(g.search("hello", false).hits, vec![hit(0, 0, 0, 5)]);
        assert_eq!(g.search("WORLD", false).hits, vec![hit(0, 6, 0, 11)]);
        assert_eq!(g.search("lo wo", false).hits, vec![hit(0, 3, 0, 8)]);
        assert!(g.search("xyz", false).hits.is_empty());
        assert!(g.search("world", true).hits.is_empty());
        assert_eq!(g.search("World", true).hits, vec![hit(0, 6, 0, 11)]);
    }

    #[test]
    fn search_charges_padding_and_keeps_mixed_rows_in_newest_first_budget_order() {
        let mut g = Grid::new(3, 6);
        for (row, label) in ["     a", "A漢b", "a"].into_iter().enumerate() {
            g.goto(row, 0);
            for c in label.chars() {
                g.put_char(c);
            }
        }
        // Exactly two physical rows fit. Even the five spaces after 'a'
        // consume work; none of the oldest row has been examined yet.
        let two = g.search_limited("a", false, 12, 2);
        assert_eq!(two.hits, vec![hit(1, 0, 1, 1), hit(2, 0, 2, 1)]);
        assert!(two.budget_exhausted);
        assert!(!two.truncated);

        // One more cell sees the oldest match at the right edge. The hit
        // limit wins before reporting a partially scanned row.
        let three = g.search_limited("a", false, 13, 2);
        assert_eq!(three.hits, two.hits);
        assert!(three.truncated);
        assert!(!three.budget_exhausted);
        // With only a final wide glyph, the text is contiguous but the
        // highlight must still include its second column.
        g.goto(2, 1);
        g.put_char('漢');
        assert_eq!(g.search("a漢", true).hits, vec![hit(2, 0, 2, 3)]);
        let re = crate::regex::Regex::compile("a漢b", false).expect("compile");
        assert_eq!(g.search_regex(&re).hits, vec![hit(1, 0, 1, 4)]);
    }

    #[test]
    fn search_limit_keeps_the_newest_hits() {
        let mut g = Grid::new(1, 5);
        for cell in g.lines[0].iter_mut() {
            cell.c = 'x';
        }
        let plain = g.search_limited("x", false, 100, 3);
        assert_eq!(
            plain.hits,
            vec![hit(0, 2, 0, 3), hit(0, 3, 0, 4), hit(0, 4, 0, 5)]
        );
        assert!(plain.truncated);
        assert!(!plain.budget_exhausted);

        let regex = crate::regex::Regex::compile("x", false).expect("compile");
        let regex_hits = g.search_regex_limited(&regex, 100, 3);
        assert_eq!(
            regex_hits.hits,
            vec![hit(0, 2, 0, 3), hit(0, 3, 0, 4), hit(0, 4, 0, 5)]
        );
        assert!(regex_hits.truncated);
        assert!(!regex_hits.budget_exhausted);
    }

    #[test]
    fn search_bounds_the_last_growth_without_reserving_for_a_miss() {
        let mut g = Grid::new(1, 16);
        for cell in g.lines[0].iter_mut() {
            cell.c = 'x';
        }
        let plain = g.search_limited("x", true, 100, 11);
        assert!(plain.truncated && !plain.budget_exhausted);
        assert_eq!(plain.hits.len(), 11);
        assert_eq!(plain.hits.capacity(), 11);
        let re = crate::regex::Regex::compile("x", true).expect("compile");
        let regex = g.search_regex_limited(&re, 100, 11);
        assert_eq!(regex, plain);
        assert_eq!(regex.hits.capacity(), 11);
        assert_eq!(g.search("absent", true).hits.capacity(), 0);
    }

    #[test]
    fn search_charges_rejected_starts_to_the_work_budget() {
        let mut g = Grid::new(1, 6);
        for c in "abcdef".chars() {
            g.put_char(c);
        }
        // Each candidate still costs the full needle, even on a prefix miss.
        let found = g.search_limited("ab", true, 6, 10);
        assert!(found.budget_exhausted);
        assert!(found.hits.is_empty());
        assert_eq!(g.search_limited("ab", true, 10, 10).hits, vec![hit(0, 0, 0, 2)]);
    }

    #[test]
    fn search_reports_exhausted_work_budget() {
        let mut g = Grid::new(1, 20);
        for cell in g.lines[0].iter_mut() {
            cell.c = 'a';
        }
        let plain = g.search_limited("z", false, 3, 10);
        assert!(plain.hits.is_empty());
        assert!(plain.budget_exhausted);

        let regex = crate::regex::Regex::compile("z", false).expect("compile");
        let regex_hits = g.search_regex_limited(&regex, 3, 10);
        assert!(regex_hits.hits.is_empty());
        assert!(regex_hits.budget_exhausted);
    }

    #[test]
    fn search_caps_a_single_logical_run() {
        let mut g = Grid::new(1, MAX_SEARCH_RUN_CHARS + 1);
        for cell in g.lines[0].iter_mut() {
            cell.c = 'a';
        }
        let found = g.search("z", false);
        assert!(found.hits.is_empty());
        assert!(found.budget_exhausted);
    }

    #[test]
    fn search_folds_case_beyond_ascii() {
        let mut g = Grid::new(3, 20);
        for c in "CAFÉ Straße ЛОГ".chars() {
            g.put_char(c);
        }
        assert_eq!(g.search("café", false).hits, vec![hit(0, 0, 0, 4)]);
        assert_eq!(g.search("straße", false).hits, vec![hit(0, 5, 0, 11)]);
        assert_eq!(g.search("лог", false).hits, vec![hit(0, 12, 0, 15)]);
    }

    #[test]
    fn search_hits_scrollback_and_live_screen() {
        let mut g = Grid::new(2, 10);
        for c in "alpha".chars() {
            g.put_char(c);
        }
        g.carriage_return();
        g.linefeed();
        for c in "beta".chars() {
            g.put_char(c);
        }
        g.carriage_return();
        g.linefeed(); // alpha -> scrollback
        for c in "gamma".chars() {
            g.put_char(c);
        }
        // scrollback[0]=alpha, live[0]=beta, live[1]=gamma
        assert_eq!(g.scrollback.len(), 1);
        assert_eq!(g.search("alpha", false).hits, vec![hit(0, 0, 0, 5)]);
        assert_eq!(g.search("beta", false).hits, vec![hit(1, 0, 1, 4)]);
        assert_eq!(g.search("gamma", false).hits, vec![hit(2, 0, 2, 5)]);
        // every named hit is present; full "a" scan covers both letters of alpha
        let a_hits = g.search("a", false).hits;
        assert!(a_hits.contains(&hit(0, 0, 0, 1)));
        assert!(a_hits.contains(&hit(0, 4, 0, 5)));
        assert!(a_hits.contains(&hit(1, 3, 1, 4)));
        assert!(a_hits.contains(&hit(2, 1, 2, 2)));
    }

    #[test]
    fn search_spans_soft_wrapped_lines() {
        // 8-col grid: "FINDME!!" fills the first row and wraps the rest
        let mut g = Grid::new(4, 8);
        for c in "xxFINDME!!yy".chars() {
            g.put_char(c);
        }
        // "xxFINDME" on row 0 (wrapped), "!!yy" on row 1 — needle crosses the join
        assert!(g.lines[0].wrapped);
        assert_eq!(g.search("FINDME!!", false).hits, vec![hit(0, 2, 1, 2)]);
        // a hard newline must still break the run
        g.carriage_return();
        g.linefeed();
        for c in "FINDME!!".chars() {
            g.put_char(c);
        }
        // the soft-wrap match on the first logical line, plus the hard-line one
        let hits = g.search("FINDME!!", false).hits;
        assert!(hits.contains(&hit(0, 2, 1, 2)));
        assert!(hits.len() >= 2);
    }

    #[test]
    fn regex_finds_a_filename_wrapped_into_scrollback() {
        let mut g = Grid::new(2, 8);
        for c in "$ Build-42.rs!".chars() {
            g.put_char(c);
        }
        g.carriage_return();
        g.linefeed();
        assert_eq!(g.scrollback.len(), 1);
        let re = crate::regex::Regex::compile(r"[\w.-]+", true).expect("compile");
        assert_eq!(g.search_regex(&re).hits, vec![hit(0, 2, 1, 5)]);
    }

    #[test]
    fn search_spans_cover_wide_cells() {
        let mut g = Grid::new(2, 8);
        for c in "a漢b".chars() {
            g.put_char(c);
        }
        assert_eq!(g.search("漢", false).hits, vec![hit(0, 1, 0, 3)]);
        assert_eq!(g.search("a漢b", false).hits, vec![hit(0, 0, 0, 4)]);
    }

    #[test]
    fn search_visits_hard_blank_runs_without_allocating_them() {
        let mut g = Grid::new(8, 6);
        for c in "abcde界b".chars() {
            g.put_char(c);
        }
        assert!(g.lines[0].wrapped);
        g.goto(3, 0);
        g.cursor.bg = Color::Indexed(4);
        g.erase_in_line(2);
        g.goto(5, 0);
        g.cursor.bg = Color::DefaultBg;
        for c in "tail".chars() {
            g.put_char(c);
        }
        let untouched = |g: &Grid| [2, 4, 6, 7].iter().all(|&row| g.lines[row].untouched());
        assert!(untouched(&g));

        // Empty runs still reach the visitor in the same order and the full
        // width of every physical row is still charged to the walk.
        let mut budget = 8 * 6;
        let mut runs = Vec::new();
        assert!(g.each_logical_run_newest(&mut budget, true, |text, map| {
            let row = match map {
                SearchCells::Row(row) => Some(row),
                SearchCells::Indexed(_) => None,
            };
            runs.push((row, text.iter().collect::<String>()));
            true
        }));
        assert_eq!(budget, 0);
        assert_eq!(
            runs.iter().map(|(row, text)| (*row, text.as_str())).collect::<Vec<_>>(),
            [(Some(7), ""), (Some(6), ""), (Some(5), "tail"), (Some(4), ""),
             (Some(3), ""), (Some(2), ""), (None, "abcde 界b")],
        );
        let re = crate::regex::Regex::compile("e 界b$", true).expect("compile");
        let zero = crate::regex::Regex::compile("^$", true).expect("compile");
        assert_eq!(g.search("e 界b", true).hits, vec![hit(0, 4, 1, 3)]);
        assert_eq!(g.search_regex(&re).hits, vec![hit(0, 4, 1, 3)]);
        assert_eq!(g.search_regex(&zero), SearchMatches::default());
        assert_eq!(g.search("", true), SearchMatches::default());
        let limited = g.search_limited("a", true, 12, 10);
        assert!(limited.hits.is_empty() && limited.budget_exhausted);
        assert_eq!(g.lines[3].erased_bg(), Some(Color::Indexed(4)));
        assert!(untouched(&g));
    }

    #[test]
    fn search_keeps_wide_wrap_padding_in_a_one_column_pane() {
        let mut g = Grid::new(4, 1);
        g.put_char('界');
        assert!(g.lines[0].wrapped && g.lines[0].untouched());
        let re = crate::regex::Regex::compile("^ 界$", true).expect("compile");
        assert_eq!(g.search(" 界", true).hits, vec![hit(0, 0, 1, 1)]);
        assert_eq!(g.search_regex(&re).hits, vec![hit(0, 0, 1, 1)]);
        assert!(g.lines[2..].iter().all(Line::untouched));
    }

    #[test]
    fn search_ignores_hard_line_padding() {
        let mut g = Grid::new(2, 8);
        for c in "foo".chars() {
            g.put_char(c);
        }
        assert!(g.search(" ", false).hits.is_empty());
        let anchored = crate::regex::Regex::compile("foo$", false).expect("compile");
        assert_eq!(g.search_regex(&anchored).hits, vec![hit(0, 0, 0, 3)]);
    }

    #[test]
    fn search_spans_a_wide_cell_split_across_wrapped_rows() {
        let mut g = Grid::new(2, 8);
        g.lines[0][7].c = '漢';
        g.lines[0].wrapped = true;
        g.lines[1][0].c = '\0';
        assert_eq!(g.search("漢", false).hits, vec![hit(0, 7, 1, 1)]);
    }

    #[test]
    fn search_before_a_split_wide_cell_stays_on_its_match() {
        let mut g = Grid::new(2, 8);
        g.lines[0][0].c = 'a';
        g.lines[0][7].c = '漢';
        g.lines[0].wrapped = true;
        g.lines[1][0].c = '\0';
        assert_eq!(g.search("a", false).hits, vec![hit(0, 0, 0, 1)]);
    }

    #[test]
    fn search_hits_keep_absolute_lines_across_eviction() {
        let mut g = Grid::new(2, 8);
        g.set_scrollback_limit(2);
        for c in "old".chars() {
            g.put_char(c);
        }
        g.carriage_return();
        g.linefeed();
        for c in "keep".chars() {
            g.put_char(c);
        }
        g.carriage_return();
        g.linefeed();
        for c in "later".chars() {
            g.put_char(c);
        }
        let before = g.search("keep", false).hits;
        assert_eq!(before, vec![hit(1, 0, 1, 4)]);

        g.carriage_return();
        g.linefeed();
        for c in "newest".chars() {
            g.put_char(c);
        }
        g.carriage_return();
        g.linefeed();
        assert_eq!(g.abs_base(), 1);
        assert_eq!(g.search("keep", false).hits, before);
    }

    #[test]
    fn erased_row_marker_does_not_change_eq_size_or_write_behavior() {
        assert_eq!(size_of::<Line>(), size_of::<(Vec<Cell>, Option<Box<[u8]>>, bool)>());
        let mut g = Grid::new(4, 120);
        let same = g.lines.clone();
        g.lines[0][0] = Cell::default();
        assert_eq!(g.lines, same);
        g.cursor.bg = Color::Indexed(4);
        g.erase_in_display(2);
        assert!(g.lines.iter().all(|l| l.blank));
        g.goto(2, 30);
        g.cursor.bg = Color::Indexed(6);
        g.insert_chars(3);
        assert!(!g.lines[2].blank);
        g.cursor.bg = Color::Indexed(4);
        g.erase_in_display(2);
        assert!(g.lines.iter().flat_map(|l| l.iter()).all(|c| c.bg == Color::Indexed(4)));
        g.screen_alignment_test();
        g.erase_in_display(2);
        assert!(g.lines.iter().flat_map(|l| l.iter()).all(|c| c.c == ' '));
        g.lines[1].wrapped = true;
        g.cursor.fg = Color::Rgb(10, 20, 30);
        g.erase_in_display(2);
        assert!(g.lines[1].wrapped);
        assert!(
            g.lines
                .iter()
                .flat_map(|l| l.iter())
                .all(|c| c.fg == Color::Rgb(10, 20, 30))
        );
    }
}
