mod atlas;
mod boxdraw;
mod icons;
pub mod motion;
pub mod tokens;
#[cfg(any(test, debug_assertions))]
pub mod preview;

use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{anyhow, Result};
use bytemuck::{Pod, Zeroable};
use winit::window::{ResizeDirection, Window};

use crate::color::{Color, Palette, Rgb, Skin, SystemColors, ThemeId};
use crate::grid::CursorShape;
use crate::term::Terminal;
pub(crate) use atlas::{FontId, GlyphAtlas, GlyphKey};
use icons::Icon;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    screen: [f32; 2],
    atlas_scale: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Instance {
    pos: [f32; 2],
    size: [f32; 2],
    uv_min: [f32; 2],
    uv_max: [f32; 2],
    color: [f32; 4],
    kind: u32,
    /// kind 4 only: (corner radius, shadow blur, ring width) in pixels
    shape: [f32; 3],
}

const INSTANCE_ATTRS: [wgpu::VertexAttribute; 7] = wgpu::vertex_attr_array![
    0 => Float32x2,
    1 => Float32x2,
    2 => Float32x2,
    3 => Float32x2,
    4 => Float32x4,
    5 => Uint32,
    6 => Float32x3,
];

/// build a full mip chain from a 32bpp RGBA base via 2x2 box downsample;
/// returns (dim, data) per level from `dim` down to 1. used so the icon badge
/// stays crisp when scaled far down in the title bar
fn build_mips(base: &[u8], dim: u32) -> Vec<(u32, Vec<u8>)> {
    let mut levels: Vec<(u32, Vec<u8>)> = vec![(dim, base.to_vec())];
    let mut d = dim;
    // 3 levels (128→64→32) is enough mip coverage for the ~20px title-bar badge;
    // smaller levels never get sampled, so building them is wasted startup work
    while d > 32 {
        let nd = d / 2;
        let pd = d;
        let prev = &levels.last().unwrap().1;
        let mut out = vec![0u8; (nd * nd * 4) as usize];
        for y in 0..nd {
            for x in 0..nd {
                for ch in 0..4 {
                    let mut sum = 0u32;
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let sx = x * 2 + dx;
                            let sy = y * 2 + dy;
                            sum += prev[((sy * pd + sx) * 4 + ch) as usize] as u32;
                        }
                    }
                    out[((y * nd + x) * 4 + ch) as usize] = (sum / 4) as u8;
                }
            }
        }
        levels.push((nd, out));
        d = nd;
    }
    levels
}

/// every hoverable/clickable chrome target
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hot {
    WindowTabs,
    Minimize,
    Maximize,
    Close,
    Gear,
    SplitV,
    SplitH,
    PaneMode,
    NewTab,
    /// the chevron next to '+' that opens the new-tab profile menu
    NewTabMenu,
    Tab(usize),
    TabClose(usize),
    PanelClose,
    // settings controls
    FontDec,
    FontInc,
    FontCycle,
    PadDec,
    PadInc,
    OpacityDec,
    OpacityInc,
    CursorCycle,
    CursorBlink,
    ThemeSet(ThemeId),
    /// follow the windows light/dark setting (theme=auto)
    ThemeAuto,
    LineHeightDec,
    LineHeightInc,
    UiScaleDec,
    UiScaleInc,
    BoldBright,
    Mica,
    ScrollbackDec,
    ScrollbackInc,
    CopyOnSelect,
    ShellCycle,
    LoadProfile,
    CloseActionCycle,
    BackendCycle,
    OpenPlugins,
    /// toggle the enabled state of installed plugin at this index
    PluginToggle(usize),
    /// rebind the settings keybinding row at this index
    KeyBind(usize),
}

fn drag_hint_variants(hot: Option<Hot>) -> &'static [(&'static str, &'static str)] {
    match hot {
        Some(Hot::WindowTabs) => &[
            ("DRAG BADGE", "merge all tabs into another window"),
            ("DRAG BADGE", "merge all tabs"),
        ],
        Some(Hot::Tab(_)) => &[
            ("DRAG TAB", "reorder \u{00b7} move between windows \u{00b7} pull out"),
            ("DRAG TAB", "move \u{00b7} pull out"),
        ],
        _ => &[],
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PaneDropSide {
    Left,
    Right,
    Top,
    Bottom,
}

/// a terminal to draw at a pixel rect within the window
pub struct PaneView<'a> {
    pub term: &'a Terminal,
    pub rect: (f32, f32, f32, f32),
    pub focused: bool,
    /// active selection range (row, col) within this pane's viewport
    pub sel: Option<SelSpan>,
    /// accent-border opacity after the shell rang the bell: 1 then eased to 0
    /// (0 = no flash) so the bell border fades out instead of snapping off
    pub flash: f32,
    /// hovered url to underline: (viewport row, col_start, col_end exclusive)
    pub link: Option<(usize, usize, usize)>,
    /// per-profile theme override (`theme.<shell>=` in config): this pane
    /// paints with that theme's palette while the window chrome keeps the
    /// global theme; None follows the window
    pub theme: Option<ThemeId>,
    /// command badge severity for the pane's corner dot (0 none, 1 running,
    /// 2 done, 4 failed — same scale as the tab strip)
    pub status: u8,
    /// in-flight IME composition to draw at this pane's cursor (focused pane
    /// only); the string lives in the compositor until commit, never the grid
    pub preedit: Option<PreeditView<'a>>,
}

/// an uncommitted IME composition: the text plus winit's cursor — a byte range
/// into it marking the active clause (start < end) or the caret (start == end)
#[derive(Clone, Copy)]
pub struct PreeditView<'a> {
    pub text: &'a str,
    pub caret: Option<(usize, usize)>,
}

/// terminal cells occupied by `text` up to byte offset `at` (caret math for
/// both the inline overlay and parking the OS candidate window)
pub(crate) fn preedit_cell_offset(text: &str, at: usize) -> usize {
    text.char_indices()
        .take_while(|&(i, _)| i < at)
        .map(|(_, c)| crate::grid::char_width(c))
        .sum()
}

/// A narrow window takes priority over the menu's preferred minimum width.
fn pane_menu_width(natural: f32, viewport: f32, scale: f32) -> f32 {
    let t = |pt| tokens::px(pt, scale);
    let limit = t(tokens::MENU_MAX_W).min(viewport - t(tokens::SPACE_S) * 2.0).max(0.0);
    natural.clamp(t(tokens::MENU_W).min(limit), limit).round()
}

struct PaletteLayout {
    top: f32,
    row_h: f32,
    bottom_pad: f32,
    capacity: usize,
    font_preview: bool,
}

impl PaletteLayout {
    fn new(height: f32, title_h: f32, chrome_h: f32, scale: f32, fonts: bool) -> Self {
        let t = |pt| tokens::px(pt, scale);
        let bottom_pad = t(tokens::SPACE_S);
        let row_h = chrome_h + t(tokens::SPACE_M) + t(tokens::SPACE_XS);
        let preferred_top = (height * 0.15).max(title_h + t(tokens::SPACE_L)).round();
        // Yield the gap above the picker at the largest text sizes if it
        // would otherwise push the first result off the bottom.
        let top = preferred_top.min((height - bottom_pad - 2.0 * row_h).floor().max(title_h));
        let whole_rows = ((height - top - bottom_pad) / row_h).floor() as usize;
        // Keep space for the search box and at least one result. In an
        // especially short font picker, the specimen yields to the results.
        let font_preview = fonts && whole_rows >= 3;
        let capacity = whole_rows.saturating_sub(1 + usize::from(font_preview)).clamp(1, 9);
        Self { top, row_h, bottom_pad, capacity, font_preview }
    }

    /// Absolute rows shared by shortcut formatting, drawing and accessibility.
    fn window(&self, selected: usize, total: usize) -> std::ops::Range<usize> {
        let first = selected
            .saturating_sub(self.capacity - 1)
            .min(total.saturating_sub(self.capacity));
        first..(first + self.capacity).min(total)
    }

    fn panel_height(&self, results: usize) -> f32 {
        self.row_h * (results.max(1) as f32 + 1.0 + f32::from(self.font_preview)) + self.bottom_pad
    }
}

/// command-palette display state
pub struct PaletteView {
    pub query: String,
    /// Built-in and profile labels borrow the static action list.
    pub items: Vec<Cow<'static, str>>,
    /// parallel to `items`: shortcuts for visible rows, empty if none
    pub hints: Vec<String>,
    pub selected: usize,
    pub scope: &'static str,
}

/// right-click context menu: a small overlay at (x, y) listing `items`. the
/// clicked item index maps to an action in main.rs's handler, keyed to the
/// menu's target (pane, tab, or new-tab profiles). items are owned because the
/// new-tab menu's profile labels are built at runtime
#[derive(Default)]
pub struct PaneMenuView {
    pub x: f32,
    pub y: f32,
    pub hovered: Option<usize>,
    pub items: Vec<String>,
    /// per-row swatch tints (ansi palette indices) for the tab-color menu;
    /// empty for every other menu. a None row draws a hollow "none" box
    pub accents: Vec<Option<u8>>,
    /// per-row shortcut shown at the right edge; missing or empty shows none
    pub hints: Vec<String>,
    /// rows that can't run right now; drawn dim, never lit or picked
    pub disabled: Vec<bool>,
    /// the row that opens a submenu, marked with a chevron
    pub submenu: Option<usize>,
}

impl PaneMenuView {
    pub fn is_disabled(&self, row: usize) -> bool {
        self.disabled.get(row).copied().unwrap_or(false)
    }
}

pub const PANE_MENU_ITEMS: [&str; 8] =
    ["copy", "split vertical", "split horizontal", "pop out to window", "close pane", "paste", "restart pane", "make read-only"];

pub const TAB_MENU_ITEMS: [&str; 8] = [
    "rename",
    "duplicate",
    "bookmark location",
    "color",
    "move left",
    "move right",
    "close",
    "close others",
];

/// rows of the per-tab color menu; index n > 0 is ansi palette color n
pub const TAB_COLOR_ITEMS: [&str; 7] = ["none", "red", "green", "yellow", "blue", "magenta", "cyan"];

/// find-in-scrollback overlay display state. `matches` are on-screen rects
/// (viewport row, col, len, is_current) for the focused pane
pub struct FindView {
    pub query: String,
    pub count: usize,
    pub current: usize,
    pub capped: bool,
    pub matches: Vec<(usize, usize, usize, bool)>,
    /// regex mode is on (the .* button paints lit)
    pub regex_on: bool,
    /// match case is on (the Aa button paints lit)
    pub case_on: bool,
    /// the pattern failed to compile; the counter slot says so
    pub bad: bool,
}

/// a modal confirm overlay: a centered box with a prompt + a key hint, shown
/// until the user presses enter (confirm) or esc (cancel)
pub struct ConfirmView {
    pub prompt: String,
    /// the default and cancel button labels
    pub buttons: (&'static str, &'static str),
}

/// the tab-rename text field overlay
pub struct RenameView {
    pub buf: String,
}

/// one row in the plugins marketplace overlay
pub struct MarketRowView {
    pub name: String,
    pub version: String,
    /// one-line description from the catalog (empty if unknown)
    pub description: String,
    /// declared permissions, shown as badges
    pub permissions: Vec<String>,
    pub installed: bool,
    pub enabled: bool,
}

/// plugins marketplace overlay display state
pub struct MarketView {
    pub rows: Vec<MarketRowView>,
    pub selected: usize,
    pub status: String,
    /// true while the remote catalog is still being fetched
    pub loading: bool,
    /// set when the catalog fetch failed (vs. simply empty)
    pub fetch_failed: bool,
}

/// what a click in the marketplace overlay landed on; row indices are into the
/// view's `rows`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarketHit {
    /// the card body — select the row
    Card(usize),
    /// the install/enable/disable action chip — act on the row
    Chip(usize),
    /// the close (×) control
    Close,
}

/// a plugin-declared widget to draw in the side dock. render-side mirror of the
/// plugin protocol's Widget, so the renderer doesn't depend on the plugin module.
/// `draw` is the Tier-2 immediate-mode primitive list (empty for a Tier-1 widget)
#[derive(Clone, Default)]
pub struct DockWidget {
    pub title: String,
    pub lines: Vec<String>,
    pub draw: Vec<DockDraw>,
    pub canvas_h: Option<f32>,
}

/// a Tier-2 draw primitive in dock-canvas space (coords normalized 0..1). render
/// mirror of the protocol's DrawCmd; `color` is resolved against the active
/// palette at draw time
#[derive(Clone)]
pub enum DockDraw {
    Rect { x: f32, y: f32, w: f32, h: f32, color: String },
    Text { x: f32, y: f32, text: String, color: String },
}

pub enum Hit {
    Button(Hot),
    TitleBar,
    Resize(ResizeDirection),
    Content,
}

/// what the focused pane's shell is doing, for the status bar
#[derive(Clone, Copy, Default, PartialEq)]
pub enum CommandState {
    #[default]
    Idle,
    Running(Instant),
    Finished { code: Option<i32>, took: std::time::Duration },
}

/// A running badge breathes only with motion enabled. The focused command's
/// elapsed-time readout still changes every second in reduced-motion mode.
fn ambient_interval_ms(timer: bool, tab_status: &[u8], reduced: bool) -> Option<u64> {
    if reduced {
        timer.then_some(1000)
    } else {
        (timer || tab_status.contains(&1)).then_some(BREATH_MS)
    }
}

const BREATH_MS: u64 = 50;

/// a frame that drops and adds more quads than this is drawn whole
const MAX_PATCHED: usize = 256;

/// finding the quads of a damaged area and drawing them on their own costs at
/// most about as much as shading this many pixels
const AREA_COST: u64 = 16384;

/// the runs of quads that differ between two frames, as they were and as they
/// are now, or None when patching won't pay. the quads between runs are the
/// same ones in the same order
fn changed_quads(before: &[Instance], after: &[Instance]) -> Option<Vec<[Range<usize>; 2]>> {
    if before.is_empty() {
        return None;
    }
    let same = |i: usize, j: usize| match (before.get(i), after.get(j)) {
        (Some(old), Some(new)) => bytemuck::bytes_of(old) == bytemuck::bytes_of(new),
        _ => i == before.len() && j == after.len(),
    };
    let mut runs = Vec::new();
    let (mut i, mut j, mut left) = (0, 0, MAX_PATCHED);
    loop {
        while i < before.len() && same(i, j) {
            i += 1;
            j += 1;
        }
        if same(i, j) {
            return Some(runs);
        }
        let (dropped, added) = (1..=left)
            .flat_map(|n| (0..=n).map(move |dropped| (dropped, n - dropped)))
            .find(|&(dropped, added)| same(i + dropped, j + added))?;
        runs.push([i..i + dropped, j..j + added]);
        i += dropped;
        j += added;
        left -= dropped + added;
    }
}

/// whole-pixel areas (left, top, right, bottom) covering the changed quads as
/// they were and as they are now; close ones share one area. None when drawing
/// the whole frame costs less
fn damaged_areas(before: &[Instance], after: &[Instance], changed: &[[Range<usize>; 2]], screen: [u32; 2]) -> Option<Vec<[u32; 4]>> {
    let size = |a: [u32; 4]| (a[2] - a[0]) as u64 * (a[3] - a[1]) as u64;
    let mut areas: Vec<[u32; 4]> = Vec::new();
    for quad in changed.iter().flat_map(|[old, new]| before[old.clone()].iter().chain(&after[new.clone()])) {
        let [left, top] = [0, 1].map(|n| (quad.pos[n].floor().max(0.0) as u32).min(screen[n]));
        let [right, bottom] = [0, 1].map(|n| ((quad.pos[n] + quad.size[n]).ceil().max(0.0) as u32).min(screen[n]));
        if right <= left || bottom <= top {
            continue;
        }
        let mut area = [left, top, right, bottom];
        while let Some((i, joined)) = areas.iter().enumerate().find_map(|(i, &b)| {
            let joined = [area[0].min(b[0]), area[1].min(b[1]), area[2].max(b[2]), area[3].max(b[3])];
            (size(joined) <= size(area) + size(b) + AREA_COST).then_some((i, joined))
        }) {
            areas.swap_remove(i);
            area = joined;
        }
        areas.push(area);
    }
    let cost: u64 = areas.iter().map(|&a| size(a) + AREA_COST).sum();
    (cost * 2 <= screen[0] as u64 * screen[1] as u64).then_some(areas)
}

/// the runs of quads that can paint inside an area. a short gap stays in its
/// run, since the quads cost less than another draw call
fn quads_inside(quads: &[Instance], [left, top, right, bottom]: [u32; 4]) -> Vec<Range<u32>> {
    let mut runs: Vec<Range<u32>> = Vec::new();
    for (i, Instance { pos: [x, y], size: [w, h], .. }) in (0..).zip(quads) {
        if x + w <= left as f32 || *x >= right as f32 || y + h <= top as f32 || *y >= bottom as f32 {
            continue;
        }
        match runs.last_mut() {
            Some(run) if i - run.end < 32 => run.end = i + 1,
            _ => runs.push(i..i + 1),
        }
    }
    runs
}

/// the status bar's left cluster and command readout, fed by the app from the
/// focused pane
#[derive(Clone, Default)]
pub struct StatusView {
    /// home-abbreviated working directory
    pub cwd: Option<String>,
    pub command: CommandState,
}

/// scroll thumb + track rectangle for a pane, in window pixels. shared by the
/// painter and the input hit-test so the grabbable strip is exactly what's drawn
#[derive(Clone, Copy)]
pub struct ScrollThumb {
    pub track_x: f32,
    pub track_y: f32,
    pub track_w: f32,
    pub track_h: f32,
    pub thumb_y: f32,
    pub thumb_h: f32,
}

/// read-only mirror of the App-owned settings so the renderer can label them;
/// renderer-owned values (font/padding/cursor/blink/theme) live on `Renderer`
#[derive(Clone, Copy)]
pub struct SettingsView {
    pub scrollback: usize,
    pub copy_on_select: bool,
    pub load_profile: bool,
    /// theme=auto: the trailing chip is lit and the theme follows the OS
    pub theme_auto: bool,
    /// system backdrop blur on/off (config `acrylic=`), toggled live
    pub acrylic: bool,
    pub shell_name: &'static str,
    pub close_action_name: &'static str,
    pub backend_name: &'static str,
    /// the ui_scale setting alone, without the os text size on top
    pub ui_scale: f32,
}

impl Default for SettingsView {
    fn default() -> Self {
        SettingsView {
            scrollback: 10_000,
            copy_on_select: false,
            load_profile: false,
            theme_auto: false,
            acrylic: false,
            shell_name: "auto",
            close_action_name: "quit",
            backend_name: "auto",
            ui_scale: 1.0,
        }
    }
}

type Rect = (f32, f32, f32, f32);
/// a tab in the title bar: (session index, tab rect, close-icon rect)
type TabEntry = (usize, Rect, Rect);
/// resolved per-pane paint origin: (origin x, origin y, focused, pane rect)
/// grid origin x/y, focused, rect, and the background the pane paints with
type PaneInfo = (f32, f32, bool, Rect, Rgb);
/// a selection span in viewport cells: (start, end, block) — block marks an
/// alt+drag rectangular selection
pub type SelSpan = ((usize, usize), (usize, usize), bool);
/// ascii punctuation that programming fonts chain into ligatures (==> !=
/// :: -> ...); letters and digits never join a run, so prose costs nothing
fn liga_char(c: char) -> bool {
    matches!(
        c,
        '=' | '<' | '>' | '!' | '&' | '|' | '+' | '-' | '*' | '/' | '~' | ':' | ';' | '?' | '#' | '_' | '^' | '.' | '%' | '$' | '@'
    )
}

/// GPU backend choice for compatibility; persisted + applied at startup
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BackendChoice {
    Auto,
    Dx12,
    Vulkan,
    Gl,
}

impl BackendChoice {
    pub fn next(self) -> Self {
        match self {
            BackendChoice::Auto => BackendChoice::Dx12,
            BackendChoice::Dx12 => BackendChoice::Vulkan,
            BackendChoice::Vulkan => BackendChoice::Gl,
            BackendChoice::Gl => BackendChoice::Auto,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            BackendChoice::Auto => "auto",
            BackendChoice::Dx12 => "dx12",
            BackendChoice::Vulkan => "vulkan",
            BackendChoice::Gl => "gl",
        }
    }

    pub fn from_label(s: &str) -> Self {
        match s {
            "dx12" => BackendChoice::Dx12,
            "vulkan" => BackendChoice::Vulkan,
            "gl" => BackendChoice::Gl,
            _ => BackendChoice::Auto,
        }
    }

    fn to_backends(self) -> wgpu::Backends {
        match self {
            // Auto = DX12 on Windows (Vulkan is slow under overlay layers)
            BackendChoice::Auto => {
                if cfg!(windows) {
                    wgpu::Backends::DX12
                } else {
                    wgpu::Backends::all()
                }
            }
            BackendChoice::Dx12 => wgpu::Backends::DX12,
            BackendChoice::Vulkan => wgpu::Backends::VULKAN,
            BackendChoice::Gl => wgpu::Backends::GL,
        }
    }
}

/// full geometry for the settings page; shared by `build_settings` (drawing)
/// and `hit_test` (the `controls` list), so the two never drift
struct SettingsGeom {
    // slide-in panel frame
    panel_x: f32,
    panel_w: f32,
    panel_top: f32,
    panel_h: f32,
    // scrollable body viewport + total content height (for scroll clamp)
    body_top: f32,
    body_bottom: f32,
    content_h: f32,
    // body content metrics
    content_x: f32,
    content_w: f32,
    bh: f32,
    val_w: f32,
    head_y: f32,
    close_btn: Rect,
    fontfam_y: f32,
    fontfam_btn: Rect,
    // section header baselines (absolute, scroll-adjusted)
    sec_app_y: f32,
    sec_beh_y: f32,
    sec_shell_y: f32,
    sec_plugins_y: f32,
    sec_keys_y: f32,
    sec_about_y: f32,
    // row label baselines (absolute, scroll-adjusted)
    font_y: f32,
    pad_y: f32,
    opacity_y: f32,
    line_height_y: f32,
    ui_scale_y: f32,
    boldbright_y: f32,
    mica_y: f32,
    cursor_y: f32,
    blink_y: f32,
    theme_label_y: f32,
    scrollback_y: f32,
    copysel_y: f32,
    shell_y: f32,
    profile_y: f32,
    close_y: f32,
    backend_y: f32,
    /// (name, enabled, toggle rect, row baseline) per installed plugin
    plugin_rows: Vec<(String, bool, Rect, f32)>,
    keys_hint_y: f32,
    /// chord field per keybinding row
    key_btns: Vec<Rect>,
    about_start_y: f32,
    // interactive rects (absolute, scroll-adjusted)
    font_dec: Rect,
    font_inc: Rect,
    pad_dec: Rect,
    pad_inc: Rect,
    op_dec: Rect,
    op_inc: Rect,
    lh_dec: Rect,
    lh_inc: Rect,
    ui_dec: Rect,
    ui_inc: Rect,
    boldbright_btn: Rect,
    mica_btn: Rect,
    cursor_btn: Rect,
    blink_btn: Rect,
    // one extra slot: the trailing chip is the follow-the-OS "auto" toggle
    theme_chips: [Rect; crate::color::ThemeId::ALL.len() + 1],
    sb_dec: Rect,
    sb_inc: Rect,
    copysel_btn: Rect,
    shell_btn: Rect,
    profile_btn: Rect,
    close_action_btn: Rect,
    backend_btn: Rect,
    plugins_btn: Rect,
    /// body controls only (absolute); `close_btn` is handled separately
    controls: Vec<(Hot, Rect)>,
}

struct CachedTabLayout {
    metrics: [u32; 6],
    layout: Arc<TabLayout>,
}

struct TabLayout {
    /// (session index, tab rect, close-icon rect)
    tabs: Vec<TabEntry>,
    newtab: (f32, f32, f32, f32),
    /// the profile-menu chevron, flush against the right edge of `newtab`
    newtab_menu: (f32, f32, f32, f32),
    /// the "termie" wordmark beside the badge; dropped when tabs need its room
    wordmark: bool,
}

pub(crate) struct A11yChromeLayout {
    pub title_bar: (f32, f32, f32, f32),
    pub tabs: Vec<(usize, (f32, f32, f32, f32))>,
    pub new_tab: (f32, f32, f32, f32),
    pub new_tab_menu: (f32, f32, f32, f32),
    pub controls: Vec<(Hot, (f32, f32, f32, f32))>,
}

/// an overlay opening: fade everything in, and grow the surfaces from 98% about
/// their shared center (full-width scrims and pages only fade, and reduced
/// motion keeps just the fade)
fn bloom(range: &mut [Instance], p: f32, window_w: f32, rise: f32) {
    let dy = if motion::reduced() { 0.0 } else { (rise * (1.0 - p)).round() };
    for i in range.iter_mut() {
        i.color[3] *= p;
        // a gradient carries its bottom alpha in uv_max
        if i.kind == 5 {
            i.uv_max[1] *= p;
        }
        if i.size[0] < window_w {
            i.pos[1] += dy;
        }
    }
}

/// the shared edge between two tiled panes as a hairline rect, if they touch
/// along a side (within `tol` px of each other)
fn pane_seam(a: Rect, b: Rect, tol: f32, hair: f32) -> Option<Rect> {
    for (l, r) in [(a, b), (b, a)] {
        let gap = r.0 - (l.0 + l.2);
        let (y0, y1) = (l.1.max(r.1), (l.1 + l.3).min(r.1 + r.3));
        if (-0.5..=tol).contains(&gap) && y1 > y0 {
            return Some(((l.0 + l.2 + gap / 2.0 - hair / 2.0).round(), y0, hair, y1 - y0));
        }
        let gap = r.1 - (l.1 + l.3);
        let (x0, x1) = (l.0.max(r.0), (l.0 + l.2).min(r.0 + r.2));
        if (-0.5..=tol).contains(&gap) && x1 > x0 {
            return Some((x0, (l.1 + l.3 + gap / 2.0 - hair / 2.0).round(), x1 - x0, hair));
        }
    }
    None
}

/// Keep the current command alongside its rendered text. The exit code
/// and exact duration both affect the label, even within a single tenth.
#[derive(Default)]
struct StatusBar {
    cwd: Option<String>,
    command: CommandState,
    shown_second: u64,
    text: String,
}

impl StatusBar {
    fn set(&mut self, status: StatusView) {
        if self.command != status.command {
            self.command = status.command;
            self.text.clear();
        }
        self.cwd = status.cwd;
    }

    /// Refresh the text lazily, returning its mark (1 running, 2 ok, 4 failed).
    fn refresh_command(&mut self) -> Option<u8> {
        use std::fmt::Write;

        match self.command {
            CommandState::Idle => None,
            CommandState::Running(since) => {
                let elapsed = since.elapsed();
                if self.text.is_empty() || self.shown_second != elapsed.as_secs() {
                    self.shown_second = elapsed.as_secs();
                    self.text.clear();
                    self.text.push_str("running ");
                    append_duration(&mut self.text, elapsed);
                }
                Some(1)
            }
            CommandState::Finished { code, took } => {
                let failure = code.filter(|&c| c != 0);
                if self.text.is_empty() {
                    if let Some(c) = failure {
                        let _ = write!(self.text, "exit {c} \u{00b7} ");
                    }
                    append_duration(&mut self.text, took);
                }
                Some(if failure.is_some() { 4 } else { 2 })
            }
        }
    }
}

/// compact elapsed time: 3.2s, 42s, 3m 05s, 1h 02m
fn append_duration(text: &mut String, d: std::time::Duration) {
    use std::fmt::Write;

    let secs = d.as_secs();
    let _ = match secs {
        0..10 => write!(text, "{:.1}s", d.as_secs_f32()),
        10..60 => write!(text, "{secs}s"),
        60..3600 => write!(text, "{}m {:02}s", secs / 60, secs % 60),
        _ => write!(text, "{}h {:02}m", secs / 3600, secs / 60 % 60),
    };
}

/// Keep the tail of a path that's too long: "…/src/render".
fn truncate_head(s: &str, max: usize) -> Cow<'_, str> {
    truncate_edge(s, max, true)
}

fn truncate_tail(s: &str, max: usize) -> Cow<'_, str> {
    truncate_edge(s, max, false)
}

/// UTF-8 needs at most four bytes per scalar. Only count when the
/// whole label might fit, so long paths cost just the visible edge.
fn truncate_edge(s: &str, max: usize, head: bool) -> Cow<'_, str> {
    if s.len() <= max || (s.len().div_ceil(4) <= max && s.chars().count() <= max) {
        return Cow::Borrowed(s);
    }
    // A clipped label keeps the ellipsis even at zero room.
    if max <= 1 {
        return Cow::Borrowed("\u{2026}");
    }
    let keep = max - 1;
    let mut chars = s.char_indices();
    let boundary = if head { chars.nth_back(keep) } else { chars.nth(keep) };
    let Some((cut, ch)) = boundary else {
        return Cow::Borrowed(s);
    };
    let pieces = if head { ["\u{2026}", &s[cut + ch.len_utf8()..]] } else { [&s[..cut], "\u{2026}"] };
    Cow::Owned(pieces.concat())
}

/// Borrow labels that fit. For clipped labels, add the ellipsis width
/// first (including tracking) so fractional advances round the same way.
fn fit_tracked_tail(text: &str, room: f32, advance: impl Fn(char) -> f32) -> Cow<'_, str> {
    // Advance and tracking are non-negative, so text past the first
    // overflowing glyph cannot affect the result.
    let mut width = 0.0;
    for c in text.chars() {
        width += advance(c);
        if width > room {
            break;
        }
    }
    if width <= room {
        return Cow::Borrowed(text);
    }
    let mut used = advance('\u{2026}');
    let mut cut = 0;
    for c in text.chars() {
        used += advance(c);
        if used <= room {
            cut += c.len_utf8();
        } else {
            break;
        }
    }
    if cut == 0 { Cow::Borrowed("\u{2026}") } else { Cow::Owned([&text[..cut], "\u{2026}"].concat()) }
}

/// Keep the same scalar-count limits as the tab painter. A single slot
/// shows the first character, not an ellipsis. Reuse one buffer per frame.
fn fit_tab_label<'a>(label: &'a str, maxc: usize, scratch: &'a mut String) -> &'a str {
    if label.len() <= maxc {
        return label;
    }
    let Some((end, _)) = label.char_indices().nth(maxc) else {
        return label;
    };
    if maxc <= 1 {
        return &label[..end];
    }
    scratch.clear();
    scratch.reserve(end + '\u{2026}'.len_utf8());
    scratch.push_str(&label[..end]);
    scratch.pop();
    scratch.push('\u{2026}');
    scratch
}

/// shrink tab widths to fit `avail`: lower a shared cap until the total fits
/// (widest give way first), and never go below an even share
fn fit_widths(natural: &mut [f32], avail: f32) {
    let total: f32 = natural.iter().sum();
    if total <= avail || natural.is_empty() {
        return;
    }
    let mut sorted = natural.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mut rest = avail;
    let mut cap = avail / natural.len() as f32;
    for (i, w) in sorted.iter().enumerate() {
        let share = rest / (sorted.len() - i) as f32;
        if *w > share {
            cap = share;
            break;
        }
        rest -= w;
    }
    for w in natural {
        *w = w.min(cap).max(1.0);
    }
}

fn in_rect(x: f32, y: f32, r: (f32, f32, f32, f32)) -> bool {
    x >= r.0 && x < r.0 + r.2 && y >= r.1 && y < r.1 + r.3
}

struct LinkPreview {
    display: String,
    host_end: usize,
    display_chars: usize,
    host_chars: usize,
    fitted: String,
    fitted_chars: usize,
    fitted_for: usize,
}

impl LinkPreview {
    fn new(target: &str) -> Self {
        let (scheme, rest) = if target
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        {
            ("https", &target[8..])
        } else if target
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        {
            ("http", &target[7..])
        } else {
            ("", target)
        };
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let host = authority.rsplit('@').next().unwrap_or(authority);
        let suffix = &rest[authority_end..];
        let display = if scheme.is_empty() {
            target.to_string()
        } else {
            format!("{host}  {scheme}{suffix}")
        };
        let host_end = if scheme.is_empty() { authority_end } else { host.len() };
        Self {
            display_chars: display.chars().count(),
            host_chars: display[..host_end].chars().count(),
            display,
            host_end,
            fitted: String::new(),
            fitted_chars: 0,
            fitted_for: usize::MAX,
        }
    }

    fn fit(&mut self, max_chars: usize) {
        if self.fitted_for == max_chars {
            return;
        }
        self.fitted_for = max_chars;
        self.fitted.clear();
        if max_chars == 0 {
            self.fitted_chars = 0;
            return;
        }
        if self.display_chars <= max_chars {
            self.fitted.push_str(&self.display);
            self.fitted_chars = self.display_chars;
            return;
        }
        let host = &self.display[..self.host_end];
        if self.host_chars > max_chars {
            if max_chars == 1 {
                self.fitted.push('\u{2026}');
            } else {
                let visible = max_chars - 1;
                let prefix_chars = visible.div_ceil(2);
                let suffix_chars = visible - prefix_chars;
                let prefix_end = host
                    .char_indices()
                    .nth(prefix_chars)
                    .map(|(index, _)| index)
                    .unwrap_or(host.len());
                let suffix_start = host
                    .char_indices()
                    .nth(self.host_chars - suffix_chars)
                    .map(|(index, _)| index)
                    .unwrap_or(host.len());
                self.fitted.push_str(&host[..prefix_end]);
                self.fitted.push('\u{2026}');
                self.fitted.push_str(&host[suffix_start..]);
            }
            self.fitted_chars = max_chars;
            return;
        }
        self.fitted.push_str(host);
        let remaining = max_chars - self.host_chars;
        if remaining >= 2 {
            self.fitted
                .extend(self.display[self.host_end..].chars().take(remaining - 1));
            self.fitted.push('\u{2026}');
            self.fitted_chars = max_chars;
        } else {
            self.fitted_chars = self.host_chars;
        }
    }
}

/// emit the rects (cell-local x,y,w,h) that draw an underline of the given
/// style; shared by the GPU renderer and the dev PNG preview so they match.
/// `ascent`/`px` anchor the line to the font's baseline — at line heights
/// above 1.0 the cell bottom floats in the leading, well clear of the text
fn underline_rects(
    style: crate::grid::UnderlineStyle,
    cell_w: f32,
    cell_h: f32,
    ascent: f32,
    px: f32,
    t: f32,
    mut emit: impl FnMut(f32, f32, f32, f32),
) {
    use crate::grid::UnderlineStyle as U;
    // just under the baseline (~10% of an em), clamped inside the cell
    let yb = (ascent + 0.10 * px).round().min(cell_h - t).max(0.0);
    match style {
        U::None => {}
        U::Single => emit(0.0, yb, cell_w, t),
        U::Double => {
            emit(0.0, yb, cell_w, t);
            emit(0.0, (yb + t * 2.0).min(cell_h - t), cell_w, t);
        }
        U::Dotted => {
            let step = (t * 2.0).max(2.0);
            let mut dx = 0.0;
            while dx < cell_w {
                emit(dx, yb, t.min(cell_w - dx), t);
                dx += step;
            }
        }
        U::Dashed => {
            let dash = (cell_w / 3.0).max(2.0);
            let mut dx = 0.0;
            while dx < cell_w {
                emit(dx, yb, dash.min(cell_w - dx), t);
                dx += dash * 2.0;
            }
        }
        U::Curly => {
            // a connected per-pixel-column wave: each column's segment spans
            // to the next column's phase, so a steep slope can't leave the
            // vertical gaps the old fixed-height dots did
            let amp = (t * 1.25).max(1.5);
            let cy = (yb + amp).min(cell_h - amp - t).max(amp);
            let cols = cell_w.max(1.0) as i32;
            let phase =
                |dx: f32| ((dx / cell_w) * std::f32::consts::TAU).sin() * amp;
            for i in 0..cols {
                let dx = i as f32;
                let y0 = phase(dx);
                let y1 = phase(dx + 1.0);
                let top = y0.min(y1);
                emit(dx, cy + top, 1.0, (y0.max(y1) - top) + t);
            }
        }
    }
}


pub struct Renderer {
    /// None for a headless (offscreen) renderer used by the dev capture harness
    surface: Option<wgpu::Surface<'static>>,
    /// offscreen render target + readback buffer for the headless harness; None
    /// for the normal windowed renderer, which draws straight to the surface.
    /// only read by the debug-only capture path, so release sees it as unused
    #[cfg_attr(not(any(test, debug_assertions)), allow(dead_code))]
    offscreen: Option<(wgpu::Texture, wgpu::Buffer)>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,

    pipeline: wgpu::RenderPipeline,
    uniform_buffer: wgpu::Buffer,
    uniform_bind_group: wgpu::BindGroup,
    uploaded_screen: Option<[u32; 2]>,

    atlas_texture: wgpu::Texture,
    color_texture: wgpu::Texture,
    atlas_bind_group: wgpu::BindGroup,
    /// kept alive for the icon badge texture referenced by atlas_bind_group
    _icon_texture: wgpu::Texture,
    /// samplers + icon view referenced by atlas_bind_group, kept so the bind
    /// group can be rebuilt when the atlas grows (the 1024 -> 2048 grow path)
    sampler: wgpu::Sampler,
    icon_view: wgpu::TextureView,
    icon_sampler: wgpu::Sampler,
    color_sampler: wgpu::Sampler,
    /// the dim the gpu atlas textures were created at; when atlas.dim outgrows it
    /// upload_atlas recreates the textures + bind group at the new size
    atlas_gpu_dim: u32,
    /// set by the device-lost callback; render() recreates the gpu on the next
    /// frame so a driver reset / TDR doesn't permanently freeze the window
    device_lost: Arc<AtomicBool>,
    /// the window, kept so recreate() can rebuild the surface (None headless)
    window: Option<Arc<Window>>,
    /// persistent compositor connection for rebuilding a window surface
    display_handle: Option<winit::event_loop::OwnedDisplayHandle>,

    instance_buffer: wgpu::Buffer,
    instance_capacity: u64,
    /// persistent CPU instance buffer reused across frames (cleared, not
    /// reallocated, each build) to avoid per-frame heap churn on the hot path
    scratch: Vec<Instance>,
    /// what the last frame drew, kept only while a running command's dot
    /// breathes, the cursor blinks, a button fades or a selection is dragged,
    /// so the next frame can redraw just what moved
    shown: Vec<Instance>,
    /// that frame's pixels, and how many whole frames in a row it ends. the
    /// first is drawn here as well, ready for the next small change; from the
    /// second on they go straight to the window and leave this stale. made once
    /// a small change has been seen
    kept_frame: Option<(wgpu::Texture, u8)>,
    /// a software driver spends most of a whole frame shading the window's
    /// background wash, so there a strip of it is drawn once and copied
    software: bool,
    /// that strip, as tall as the window, and the colors it runs between
    wash_strip: Option<(wgpu::Texture, [Rgb; 2])>,
    /// persistent pane-origin buffer reused across frames, same idea as scratch
    pane_scratch: Vec<PaneInfo>,

    atlas: GlyphAtlas,
    palette: Palette,
    /// palettes for panes whose profile overrides the window theme, built on
    /// demand in build() and dropped when the color overrides change
    pane_palettes: Vec<(ThemeId, Palette)>,
    /// chrome surface colors: aqua, or the os scheme under high contrast
    skin: Skin,
    /// the os high-contrast scheme while it is on
    system: Option<SystemColors>,

    /// chrome scale: device scale times ui_factor
    scale: f32,
    /// window dpi scale; the terminal grid, pane pad and cursor stay on it
    device_scale: f32,
    /// os text size times the ui_scale setting
    ui_factor: f32,
    pad: f32,
    content_pt: f32,
    content_line_height: f32,
    chrome_pt: f32,
    pub title_bar_h: f32,
    pub status_bar_h: f32,
    bg_alpha: f32,
    /// whether the surface supports translucency, and the user's chosen window
    /// opacity (0..1) applied as bg_alpha when it does
    transparent: bool,
    opacity: f32,
    start: Instant,
    /// the cursor blink's clock, restarted by typing and focus so the cursor
    /// shows lit then and settles once the blink timeout runs out
    blink_since: Instant,
    /// the focused pane's cursor is on screen and allowed to blink
    cursor_blinks: bool,
    /// the pointer is dragging out a selection
    selecting: bool,
    /// independent clock for the power-on reveal, restarted the moment the
    /// window is shown so the whole animation plays in view (the gpu-init wait
    /// would otherwise eat most of it before the first visible frame)
    reveal_start: Instant,
    hovered: Option<Hot>,
    /// when the current hovered target was entered, for the hover fade-in
    hover_since: Option<Instant>,
    /// the target the pointer just left, fading its hover back out
    hover_prev: Option<(Hot, Instant)>,
    /// the focused pane's rect last frame, and the previously focused rect
    /// with when it lost focus, so focus crossfades instead of snapping
    focus_rect: Option<Rect>,
    focus_prev: Option<(Rect, Instant)>,
    /// parallel to `tabs`: when a background tab's command finished, so its
    /// rail draws in, holds, and settles into a dot
    tab_signal: Vec<Option<Instant>>,
    /// when the grid size last changed, for the transient size readout
    size_flash: Option<Instant>,
    /// the context-menu row under the pointer and when it lit, for the fade-in
    menu_hover: Option<(usize, Instant)>,
    /// the once-ever welcome: when it began, and when the first keystroke
    /// dismissed its hints
    welcome: Option<(Instant, Option<Instant>)>,
    /// (previous active tab index, start) so the active-tab accent rail slides
    /// to the newly selected tab instead of teleporting
    tab_slide: Option<(usize, Instant)>,
    /// when a centered overlay (palette/find/market/pane menu) opened, so it
    /// blooms in instead of popping; `overlay_shown` tracks last-frame presence
    overlay_since: Option<Instant>,
    overlay_shown: bool,
    settings_open: bool,
    settings_p: f32,
    settings_scroll: f32,
    /// (first body-instance index, clip rect) for the scissored panel scroll
    panel_clip: Option<(u32, [f32; 4])>,
    cursor_style: CursorShape,
    cursor_blink: bool,
    bold_as_bright: bool,
    pane_pad_px: f32,
    content_font: Option<&'static str>,
    /// base weight regular content text shapes at (100-900, default 400)
    content_weight: u16,
    /// minimum WCAG contrast ratio for text (1.0 = off)
    min_contrast: f32,
    /// window background image: (atlas cache key, rgba, w, h), drawn over the
    /// theme wash at bg_image_alpha; panes show it through their default bg
    bg_image: Option<(u64, Vec<u8>, u32, u32)>,
    bg_image_alpha: f32,
    /// shape punctuation runs through the font's ligature rules (default on)
    ligatures: bool,
    fonts: Vec<&'static str>,
    font_idx: usize,
    /// the gpu backend actually resolved at init (for the settings ABOUT block)
    backend_label: &'static str,
    settings_view: SettingsView,
    theme: ThemeId,
    /// user color overrides loaded from disk, applied on top of the theme
    color_overrides: Vec<(String, Rgb)>,
    broadcast: bool,
    pane_mode: bool,
    pane_drop: Option<((f32, f32, f32, f32), PaneDropSide)>,
    tab_drop: Option<usize>,
    /// pointer position, source label, and payload kind
    drag_preview: Option<(f32, f32, String, &'static str)>,
    mark_mode: bool,
    /// this process holds an admin token: a persistent shield chip on the
    /// status bar so an elevated window is never mistaken for a normal one
    elevated: bool,
    tabs: Vec<String>,
    tab_geometry: std::cell::RefCell<Option<CachedTabLayout>>,
    /// parallel to `tabs`: badge severity — 0 none, 1 running, 2 done,
    /// 3 bell, 4 failed (the tab dot colors by it)
    tab_status: Vec<u8>,
    /// parallel to `tabs`: user-picked tint (ansi palette index 1-6)
    tab_colors: Vec<Option<u8>>,
    active_tab: usize,
    status: StatusBar,
    /// program-notification text shown in the status bar's right cluster in
    /// place of READY; the app expires it after a few seconds unless it is an
    /// error, which stays until dismissed
    notice: Option<String>,
    notice_error: bool,
    notice_hit: Option<(f32, f32, f32, f32)>,
    /// the title-bar target with keyboard focus, drawn with the focus ring
    chrome_focus: Option<Hot>,
    link_preview: Option<LinkPreview>,
    /// a newer release's version: draws a clickable UPDATE chip on the status
    /// bar until installed. its hit rect is rebuilt each paint
    update_chip: Option<String>,
    update_hit: Option<(f32, f32, f32, f32)>,
    /// Cached grid dimensions (cols, rows, "W×H") for the resize readout.
    status_size: (usize, usize, String),
    /// installed plugins (display name, enabled) for the settings PLUGINS panel
    plugins_installed: Vec<(String, bool)>,
    /// the live keymap for the settings KEYBINDINGS rows: (action, chord)
    key_rows: Vec<(String, String)>,
    /// the row waiting for a new chord
    key_capture: Option<usize>,
    palette_view: Option<PaletteView>,
    /// palette overlay hit geometry, refreshed each build: box, row pitch,
    /// shown item count, window offset (None while the palette is closed)
    palette_geom: Option<(Rect, f32, usize, usize)>,
    /// find-bar button rects, refreshed each build: (prev, next, close)
    /// regex, prev, next, close, match case: indexed by the button id
    find_btns: Option<[Rect; 5]>,
    /// the open dialog's (cancel, default) buttons
    dialog_btns: Option<(Rect, Rect)>,
    pane_menu_view: Option<PaneMenuView>,
    find_view: Option<FindView>,
    /// keyboard hints on the focused pane: (viewport row, col_start, col_end
    /// exclusive, the label still to type)
    hints: Option<Vec<(usize, usize, usize, String)>>,
    market_view: Option<MarketView>,
    /// per-frame clickable regions for the market overlay (close, cards, chips),
    /// rebuilt by build_market so a click can route to a row or its action
    market_hits: Vec<((f32, f32, f32, f32), MarketHit)>,
    confirm_view: Option<ConfirmView>,
    rename_view: Option<RenameView>,
    /// plugin-declared Tier-1 widgets shown in the right-side dock; when
    /// non-empty the dock carves width off content_rect so panes reflow
    dock: Vec<DockWidget>,
    /// per-widget clickable band (x, y, w, h), parallel to `dock`; rebuilt each
    /// frame by draw_dock so widget_at can route clicks to the owning plugin
    dock_hitboxes: Vec<(f32, f32, f32, f32)>,
    /// optional input-to-photon hud line, drawn bottom-left for latency testing
    latency_hud: Option<String>,

    pub cols: usize,
    pub rows: usize,
}

/// the uniform bind group layout (group 0): the screen-size uniform buffer
fn build_uniform_bgl(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("uniform-bgl"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }],
    })
}

/// the atlas bind group layout (group 1): alpha glyph atlas (0/1), app icon
/// (2/3), and the color-emoji atlas (4/5). kept in sync with shader.wgsl
fn build_atlas_bgl(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    let tex = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let samp = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    };
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("atlas-bgl"),
        entries: &[tex(0), samp(1), tex(2), samp(3), tex(4), samp(5)],
    })
}

/// nothing here draws or dispatches indirectly, so wgpu's indirect-call
/// validation (on by default in release builds) would only parse and compile
/// two unused compute shaders and keep them on every device
fn without_indirect_validation(mut desc: wgpu::InstanceDescriptor) -> wgpu::InstanceDescriptor {
    if std::env::var_os("WGPU_VALIDATION_INDIRECT_CALL").is_none() {
        desc.flags.remove(wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL);
    }
    desc
}

/// A terminal mostly uses small textures and buffers. Avoid reserving
/// gaming-sized heaps per window, including on device recovery. This is
/// a hint for pooled blocks, not a limit on images or swapchain size:
/// oversized resources can still get their own (releasable) allocations.
fn device_descriptor(label: &'static str) -> wgpu::DeviceDescriptor<'static> {
    const MIB: u64 = 1024 * 1024;
    wgpu::DeviceDescriptor {
        label: Some(label),
        required_features: wgpu::Features::empty(),
        required_limits: wgpu::Limits::default(),
        memory_hints: wgpu::MemoryHints::Manual {
            suballocated_device_memory_block_size: 4 * MIB..8 * MIB,
        },
        ..Default::default()
    }
}

/// open `backends` one at a time and keep the adapter wgpu would pick from all
/// of them. opened together, every driver stays loaded as long as the surface
fn best_backend<T>(
    backends: wgpu::Backends,
    open: impl Fn(wgpu::Backends) -> Result<T>,
    kind: impl Fn(&T) -> wgpu::DeviceType,
) -> Result<T> {
    use wgpu::Backends as B;
    // both orders are wgpu's own, for a low power request
    let rank = |found: &T| match kind(found) {
        wgpu::DeviceType::IntegratedGpu => 0,
        wgpu::DeviceType::DiscreteGpu => 1,
        wgpu::DeviceType::Other => 2,
        wgpu::DeviceType::VirtualGpu => 3,
        wgpu::DeviceType::Cpu => 4,
    };
    let mut best: Option<(u8, T)> = None;
    let mut errors = Vec::new();
    let usable = backends & wgpu::Instance::enabled_backend_features();
    for backend in [B::VULKAN, B::METAL, B::DX12, B::GL].into_iter().filter(|&b| usable.contains(b)) {
        match open(backend) {
            Ok(found) => {
                let rank = rank(&found);
                if best.as_ref().is_none_or(|(kept, _)| rank < *kept) {
                    best = Some((rank, found));
                }
            }
            Err(e) => errors.push(format!("{e:#}")),
        }
        if matches!(best, Some((0, _))) {
            break;
        }
    }
    best.map(|(_, found)| found).ok_or_else(|| anyhow!(errors.join("; ")))
}

/// copying a kept frame into the window needs the copy usage, which the gl
/// backend's surfaces don't have
fn surface_usage(caps: &wgpu::SurfaceCapabilities) -> wgpu::TextureUsages {
    wgpu::TextureUsages::RENDER_ATTACHMENT | (caps.usages & wgpu::TextureUsages::COPY_DST)
}

fn is_software(device: &wgpu::Device) -> bool {
    device.adapter_info().device_type == wgpu::DeviceType::Cpu
}

/// width of the strip of background wash a software driver copies from
const WASH_STRIP: u32 = 64;

enum AtlasRows {
    Mono(u32),
    Color(u32),
}

/// starting size of the gpu instance buffer; an idle window (chrome plus a
/// prompt) draws well under this, and a full screen grows it on demand
const MIN_INSTANCES: u64 = 1024;

fn instance_buffer(device: &wgpu::Device, capacity: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("instances"),
        size: capacity * std::mem::size_of::<Instance>() as u64,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn atlas_texture(device: &wgpu::Device, dim: u32, rows: AtlasRows) -> wgpu::Texture {
    let (label, format, height) = match rows {
        AtlasRows::Color(height) => ("color-glyph-atlas", wgpu::TextureFormat::Rgba8UnormSrgb, height),
        AtlasRows::Mono(height) => ("glyph-atlas", wgpu::TextureFormat::R8Unorm, height),
    };
    // a growing texture copies its old rows across on the gpu
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width: dim, height, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

/// Rebind either shelf independently so the first emoji doesn't invalidate
/// the mono texture and force a re-upload of all the text.
fn make_atlas_bind_group(
    device: &wgpu::Device,
    mono_texture: &wgpu::Texture,
    color_texture: &wgpu::Texture,
    sampler: &wgpu::Sampler,
    icon_view: &wgpu::TextureView,
    icon_sampler: &wgpu::Sampler,
    color_sampler: &wgpu::Sampler,
) -> wgpu::BindGroup {
    let atlas_view = mono_texture.create_view(&wgpu::TextureViewDescriptor::default());
    let color_view = color_texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bgl = build_atlas_bgl(device);
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("atlas-bg"),
        layout: &bgl,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&atlas_view) },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(sampler) },
            wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(icon_view) },
            wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(icon_sampler) },
            wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&color_view) },
            wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::Sampler(color_sampler) },
        ],
    })
}

/// the cell render pipeline (shader + layout + premultiplied-alpha blend),
/// shared by Renderer::new and the headless pipeline-validation test so the
/// test exercises the real layout-vs-shader binding match
fn build_cell_pipeline(
    device: &wgpu::Device,
    uniform_bgl: &wgpu::BindGroupLayout,
    atlas_bgl: &wgpu::BindGroupLayout,
    format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("cell-shader"),
        source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("pipeline-layout"),
        bind_group_layouts: &[Some(uniform_bgl), Some(atlas_bgl)],
        immediate_size: 0,
    });
    // premultiplied-alpha over operator
    let blend = wgpu::BlendState {
        color: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        },
        alpha: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        },
    };
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("cell-pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: std::mem::size_of::<Instance>() as u64,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &INSTANCE_ATTRS,
            })],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(blend),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

/// label the resolved gpu backend for the settings ABOUT block
fn backend_label(b: wgpu::Backend) -> &'static str {
    match b {
        wgpu::Backend::Dx12 => "wgpu / DX12",
        wgpu::Backend::Vulkan => "wgpu / Vulkan",
        wgpu::Backend::Gl => "wgpu / GL",
        wgpu::Backend::Metal => "wgpu / Metal",
        wgpu::Backend::BrowserWebGpu => "wgpu / WebGPU",
        _ => "wgpu",
    }
}

/// the complete set of device-owned gpu handles. bundled so the windowed init
/// (from_parts) and a device-loss recreate rebuild exactly the same set with
/// nothing left dangling
struct GpuResources {
    uniform_buffer: wgpu::Buffer,
    uniform_bind_group: wgpu::BindGroup,
    pipeline: wgpu::RenderPipeline,
    instance_buffer: wgpu::Buffer,
    instance_capacity: u64,
    atlas_texture: wgpu::Texture,
    color_texture: wgpu::Texture,
    atlas_bind_group: wgpu::BindGroup,
    icon_texture: wgpu::Texture,
    sampler: wgpu::Sampler,
    icon_view: wgpu::TextureView,
    icon_sampler: wgpu::Sampler,
    color_sampler: wgpu::Sampler,
}

/// Build the device-owned handles. The first upload after a rebuild
/// restores both shelves from the CPU bitmaps, including any color data.
fn build_gpu_resources(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    atlas_dim: u32,
    format: wgpu::TextureFormat,
) -> GpuResources {
    let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("uniforms"),
        size: std::mem::size_of::<Uniforms>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let uniform_bgl = build_uniform_bgl(device);
    let uniform_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("uniform-bg"),
        layout: &uniform_bgl,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: uniform_buffer.as_entire_binding(),
        }],
    });

    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("atlas-sampler"),
        mag_filter: wgpu::FilterMode::Nearest,
        min_filter: wgpu::FilterMode::Nearest,
        ..Default::default()
    });

    // the app icon (">_<" master, pre-decoded to 128x128 RGBA) lives in a small
    // color texture drawn as a title-bar badge; a full mip chain keeps the ~20px
    // downscale crisp (a single level sampled 6x down looks fuzzy/aliased)
    const ICON_DIM: u32 = 128;
    let icon_rgba: &[u8] = include_bytes!("../../assets/icon_128.rgba");
    let icon_mips = build_mips(icon_rgba, ICON_DIM);
    let icon_texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("app-icon"),
        size: wgpu::Extent3d { width: ICON_DIM, height: ICON_DIM, depth_or_array_layers: 1 },
        mip_level_count: icon_mips.len() as u32,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    for (level, (dim, data)) in icon_mips.iter().enumerate() {
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &icon_texture,
                mip_level: level as u32,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(dim * 4),
                rows_per_image: Some(*dim),
            },
            wgpu::Extent3d { width: *dim, height: *dim, depth_or_array_layers: 1 },
        );
    }
    let icon_view = icon_texture.create_view(&wgpu::TextureViewDescriptor::default());
    let icon_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("icon-sampler"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        mipmap_filter: wgpu::MipmapFilterMode::Linear,
        ..Default::default()
    });

    let color_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("color-atlas-sampler"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });

    let color_texture = atlas_texture(device, atlas_dim, AtlasRows::Color(atlas::MIN_COLOR_ROWS));
    let atlas_texture = atlas_texture(device, atlas_dim, AtlasRows::Mono(atlas::MIN_MONO_ROWS));
    let atlas_bind_group = make_atlas_bind_group(
        device, &atlas_texture, &color_texture, &sampler, &icon_view, &icon_sampler, &color_sampler,
    );

    let atlas_bgl = build_atlas_bgl(device);
    let pipeline = build_cell_pipeline(device, &uniform_bgl, &atlas_bgl, format);

    let instance_capacity = MIN_INSTANCES;
    let instance_buffer = instance_buffer(device, instance_capacity);

    GpuResources {
        uniform_buffer,
        uniform_bind_group,
        pipeline,
        instance_buffer,
        instance_capacity,
        atlas_texture,
        color_texture,
        atlas_bind_group,
        icon_texture,
        sampler,
        icon_view,
        icon_sampler,
        color_sampler,
    }
}

impl Renderer {
    pub fn new(
        window: Arc<Window>,
        display_handle: winit::event_loop::OwnedDisplayHandle,
        content_pt: f32,
        chrome_pt: f32,
        backend: BackendChoice,
        _satellite: bool,
    ) -> Result<Renderer> {
        let size = window.inner_size();
        let scale = window.scale_factor() as f32;

        // build the bundled-font glyph atlas on a worker thread so its font load
        // overlaps the gpu adapter/device request below (mostly driver wait)
        // instead of running sequentially after it — shaves startup latency
        let atlas_handle = std::thread::spawn(move || GlyphAtlas::new(content_pt, chrome_pt, scale, None, 1.32));

        // build instance+surface+adapter for a backend set; DX12 is the Windows
        // default (Vulkan is slow under injected overlay layers — OBS/Overwolf)
        let open = |backend: wgpu::Backends, force_fallback: bool| -> Result<(wgpu::Instance, wgpu::Surface<'static>, wgpu::Adapter)> {
            let mut desc = without_indirect_validation(wgpu::InstanceDescriptor::new_with_display_handle_from_env(
                Box::new(display_handle.clone()),
            ));
            desc.backends = backend;
            #[cfg(target_os = "linux")]
            if _satellite && std::env::var_os("WGPU_VALIDATION").is_none() {
                // vvl and nvidia can crash while a second instance destroys its swapchain
                desc.flags.remove(wgpu::InstanceFlags::VALIDATION);
            }
            let instance = wgpu::Instance::new(desc);
            let surface = instance.create_surface(window.clone())?;
            let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                // a 2D terminal doesn't need the discrete GPU; low-power picks the
                // integrated adapter, which inits faster and saves battery
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: Some(&surface),
                force_fallback_adapter: force_fallback,
                apply_limit_buckets: false,
            }))
            .map_err(|e| anyhow!("no suitable GPU adapter: {e}"))?;
            Ok((instance, surface, adapter))
        };
        let try_init = |backends, force_fallback| {
            best_backend(backends, |backend| open(backend, force_fallback), |(_, _, adapter)| adapter.get_info().device_type)
        };

        // try the chosen backend; if it has no adapter, fall back to all backends
        // so a bad choice can never prevent launch
        let chosen = backend.to_backends();
        let fallback = if cfg!(windows) {
            wgpu::Backends::DX12 | wgpu::Backends::VULKAN | wgpu::Backends::GL
        } else {
            wgpu::Backends::all()
        };
        let (_instance, surface, adapter) = match try_init(chosen, false) {
            Ok(t) => t,
            Err(e) => {
                log::warn!("backend {chosen:?} unavailable ({e:#}); falling back");
                match try_init(fallback, false) {
                    Ok(t) => t,
                    Err(e2) => {
                        // last resort: a software/WARP adapter so termie still
                        // launches on a broken/updating driver, an RDP session, or
                        // a locked-down VM — degraded but running beats not at all
                        log::warn!("no hardware GPU adapter ({e2:#}); using software fallback");
                        try_init(fallback, true)?
                    }
                }
            }
        };
        crate::timing("  gpu: adapter+surface");

        let (device, queue) = pollster::block_on(adapter.request_device(&device_descriptor("termie-device")))?;
        crate::timing("  gpu: device");

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb())
            .unwrap_or(caps.formats[0]);

        // transparent compositing if the surface supports premultiplied alpha
        let transparent = caps
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::PreMultiplied);
        let alpha_mode = if transparent {
            wgpu::CompositeAlphaMode::PreMultiplied
        } else {
            wgpu::CompositeAlphaMode::Opaque
        };
        log::info!("surface format={format:?} alpha_mode={alpha_mode:?} transparent={transparent}");

        let config = wgpu::SurfaceConfiguration {
            usage: surface_usage(&caps),
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            // a terminal renders far below a refresh of gpu work, so queue only
            // one frame ahead — cuts up to a frame of input-to-photon latency
            desired_maximum_frame_latency: 1,
            alpha_mode,
            // auto keeps wgpu's historical srgb/linear pick for the format
            color_space: wgpu::SurfaceColorSpace::Auto,
            view_formats: vec![],
        };
        surface.configure(&device, &config);
        crate::timing("  gpu: surface configured");

        let atlas = atlas_handle.join().expect("atlas build thread panicked");
        crate::timing("  gpu: atlas joined");
        let mut r = Self::from_parts(
            device,
            queue,
            Some(surface),
            format,
            config,
            atlas,
            scale,
            content_pt,
            chrome_pt,
            transparent,
        );
        r.backend_label = backend_label(adapter.get_info().backend);
        r.window = Some(window);
        r.display_handle = Some(display_handle);
        Ok(r)
    }

    /// rebuild the gpu (instance + surface + adapter + device + queue + all
    /// device-owned handles) after a device loss, preserving the cpu-side glyph
    /// atlas and all ui state. a no-op for the headless renderer
    pub fn recreate(&mut self, window: Arc<Window>) -> Result<()> {
        if self.surface.is_none() {
            return Ok(());
        }
        // a surface is bound to its instance and a fresh device can't adopt a
        // stale one, so the whole chain is rebuilt. recovery takes any adapter,
        // including the software/WARP fallback
        let backends = if cfg!(windows) {
            wgpu::Backends::DX12 | wgpu::Backends::VULKAN | wgpu::Backends::GL
        } else {
            wgpu::Backends::all()
        };
        let open = |backend: wgpu::Backends, force_fallback: bool| -> Result<(wgpu::Instance, wgpu::Surface<'static>, wgpu::Adapter)> {
            let display_handle = self
                .display_handle
                .as_ref()
                .ok_or_else(|| anyhow!("windowed renderer has no display handle"))?;
            let mut desc = without_indirect_validation(wgpu::InstanceDescriptor::new_with_display_handle_from_env(
                Box::new(display_handle.clone()),
            ));
            desc.backends = backend;
            let instance = wgpu::Instance::new(desc);
            let surface = instance.create_surface(window.clone())?;
            let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: Some(&surface),
                force_fallback_adapter: force_fallback,
                apply_limit_buckets: false,
            }))
            .map_err(|e| anyhow!("no GPU adapter on recreate: {e}"))?;
            Ok((instance, surface, adapter))
        };
        let try_init = |force_fallback| {
            best_backend(backends, |backend| open(backend, force_fallback), |(_, _, adapter)| adapter.get_info().device_type)
        };
        let (_instance, surface, adapter) = match try_init(false) {
            Ok(t) => t,
            Err(_) => try_init(true)?,
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&device_descriptor("termie-device")))?;

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb())
            .unwrap_or(caps.formats[0]);
        let transparent = caps
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::PreMultiplied);
        let mut config = self.config.clone();
        config.format = format;
        config.usage = surface_usage(&caps);
        config.alpha_mode = if transparent {
            wgpu::CompositeAlphaMode::PreMultiplied
        } else {
            wgpu::CompositeAlphaMode::Opaque
        };
        surface.configure(&device, &config);

        // re-arm the lost callback on the new device, reusing the same flag
        {
            let flag = self.device_lost.clone();
            device.set_device_lost_callback(move |reason, msg| {
                if reason != wgpu::DeviceLostReason::Destroyed {
                    log::error!("gpu device lost: {reason:?}: {msg}");
                    flag.store(true, Ordering::SeqCst);
                }
            });
        }

        let gpu = build_gpu_resources(&device, &queue, self.atlas.dim, format);
        // swap in the new device-owned handles; every cpu field (fonts, palette,
        // tabs, ...) is preserved so the ui state survives
        self.surface = Some(surface);
        self.software = is_software(&device);
        self.wash_strip = None;
        self.device = device;
        self.queue = queue;
        self.config = config;
        // recovery may have landed on a different backend (incl. software/WARP);
        // keep the settings ABOUT panel honest rather than showing the old one
        self.backend_label = backend_label(adapter.get_info().backend);
        self.transparent = transparent;
        self.bg_alpha = if transparent { self.opacity } else { 1.0 };
        self.uniform_buffer = gpu.uniform_buffer;
        self.uniform_bind_group = gpu.uniform_bind_group;
        self.uploaded_screen = None;
        self.pipeline = gpu.pipeline;
        self.instance_buffer = gpu.instance_buffer;
        self.shown = Vec::new();
        self.kept_frame = None;
        self.instance_capacity = gpu.instance_capacity;
        self.atlas_texture = gpu.atlas_texture;
        self.color_texture = gpu.color_texture;
        self.atlas_bind_group = gpu.atlas_bind_group;
        self._icon_texture = gpu.icon_texture;
        self.sampler = gpu.sampler;
        self.icon_view = gpu.icon_view;
        self.icon_sampler = gpu.icon_sampler;
        self.color_sampler = gpu.color_sampler;
        self.atlas_gpu_dim = self.atlas.dim;
        // the atlas keeps no cpu copy of its glyphs, so they pack again into
        // the fresh textures on their next draw
        self.atlas.forget_glyphs();
        self.device_lost.store(false, Ordering::SeqCst);
        log::info!("gpu device recreated");
        Ok(())
    }

    /// build the renderer from already-created gpu parts. shared by the windowed
    /// `new` and the headless capture constructor; `surface` is None offscreen
    #[allow(clippy::too_many_arguments)]
    fn from_parts(
        device: wgpu::Device,
        queue: wgpu::Queue,
        surface: Option<wgpu::Surface<'static>>,
        format: wgpu::TextureFormat,
        config: wgpu::SurfaceConfiguration,
        mut atlas: GlyphAtlas,
        scale: f32,
        content_pt: f32,
        chrome_pt: f32,
        transparent: bool,
    ) -> Renderer {
        // the bundled default plus any common monospace families present on the
        // system (initially just the bundled one — system fonts load lazily)
        let fonts = Self::detect_fonts(&mut atlas);

        let GpuResources {
            uniform_buffer,
            uniform_bind_group,
            pipeline,
            instance_buffer,
            instance_capacity,
            atlas_texture,
            color_texture,
            atlas_bind_group,
            icon_texture,
            sampler,
            icon_view,
            icon_sampler,
            color_sampler,
        } = build_gpu_resources(&device, &queue, atlas.dim, format);
        crate::timing("  gpu: resources built");

        let pad = tokens::px(tokens::WINDOW_PAD, scale);
        let title_bar_h = tokens::px(tokens::TITLE_BAR, scale);
        let status_bar_h = tokens::px(tokens::STATUS_BAR, scale);

        // arm device-lost recovery before `device` moves into the struct; the
        // callback fires on a driver reset / TDR (not on our own teardown) and
        // render() rebuilds the gpu on the next frame
        let device_lost = Arc::new(AtomicBool::new(false));
        {
            let flag = device_lost.clone();
            device.set_device_lost_callback(move |reason, msg| {
                if reason != wgpu::DeviceLostReason::Destroyed {
                    log::error!("gpu device lost: {reason:?}: {msg}");
                    flag.store(true, Ordering::SeqCst);
                }
            });
        }

        let mut r = Renderer {
            surface,
            offscreen: None,
            software: is_software(&device),
            wash_strip: None,
            device,
            queue,
            config,
            pipeline,
            uniform_buffer,
            uniform_bind_group,
            uploaded_screen: None,
            atlas_texture,
            color_texture,
            atlas_bind_group,
            _icon_texture: icon_texture,
            sampler,
            icon_view,
            icon_sampler,
            color_sampler,
            atlas_gpu_dim: atlas.dim,
            device_lost,
            window: None,
            display_handle: None,
            instance_buffer,
            instance_capacity,
            scratch: Vec::new(),
            shown: Vec::new(),
            kept_frame: None,
            pane_scratch: Vec::new(),
            atlas,
            palette: Palette::from_theme(ThemeId::Instrument),
            pane_palettes: Vec::new(),
            skin: Skin::aqua(),
            system: None,
            theme: ThemeId::Instrument,
            color_overrides: Vec::new(),
            broadcast: false,
            scale,
            device_scale: scale,
            ui_factor: 1.0,
            pad,
            content_pt,
            content_line_height: 1.32,
            chrome_pt,
            title_bar_h,
            status_bar_h,
            bg_alpha: if transparent { 0.85 } else { 1.0 },
            transparent,
            opacity: 0.85,
            start: Instant::now(),
            blink_since: Instant::now(),
            cursor_blinks: false,
            selecting: false,
            reveal_start: Instant::now(),
            hovered: None,
            hover_since: None,
            hover_prev: None,
            focus_rect: None,
            focus_prev: None,
            tab_signal: Vec::new(),
            size_flash: None,
            menu_hover: None,
            welcome: None,
            tab_slide: None,
            overlay_since: None,
            overlay_shown: false,
            settings_open: false,
            settings_p: 0.0,
            settings_scroll: 0.0,
            panel_clip: None,
            cursor_style: CursorShape::Block,
            cursor_blink: true,
            bold_as_bright: true,
            pane_pad_px: 6.0,
            content_font: None,
            content_weight: 400,
            min_contrast: 1.0,
            bg_image: None,
            bg_image_alpha: 0.3,
            ligatures: true,
            backend_label: "wgpu",
            fonts,
            font_idx: 0,
            settings_view: SettingsView::default(),
            pane_mode: false,
            pane_drop: None,
            tab_drop: None,
            drag_preview: None,
            mark_mode: false,
            elevated: false,
            tabs: Vec::new(),
            tab_geometry: Default::default(),
            tab_status: Vec::new(),
            tab_colors: Vec::new(),
            active_tab: 0,
            status: StatusBar::default(),
            notice: None,
            link_preview: None,
            update_chip: None,
            update_hit: None,
            notice_error: false,
            notice_hit: None,
            chrome_focus: None,
            status_size: (usize::MAX, usize::MAX, String::new()),
            plugins_installed: Vec::new(),
            key_rows: Vec::new(),
            key_capture: None,
            palette_view: None,
            palette_geom: None,
            find_btns: None,
            dialog_btns: None,
            pane_menu_view: None,
            find_view: None,
            hints: None,
            market_view: None,
            market_hits: Vec::new(),
            confirm_view: None,
            rename_view: None,
            dock: Vec::new(),
            dock_hitboxes: Vec::new(),
            latency_hud: None,
            cols: 0,
            rows: 0,
        };
        r.recompute_grid_size();
        r
    }

    fn recompute_grid_size(&mut self) {
        let m = self.atlas.metrics(FontId::Content);
        let chrome = self.title_bar_h + self.status_bar_h;
        let usable_w = (self.config.width as f32 - self.pad * 2.0).max(m.cell_w);
        let usable_h = (self.config.height as f32 - chrome - self.pad).max(m.cell_h);
        let (cols, rows) = ((usable_w / m.cell_w).floor().max(1.0) as usize, (usable_h / m.cell_h).floor().max(1.0) as usize);
        // the size readout only means something once a first size exists
        if (cols, rows) != (self.cols, self.rows) && self.cols > 0 {
            self.size_flash = Some(Instant::now());
        }
        self.cols = cols;
        self.rows = rows;
    }

    /// grow the gpu instance buffer to the next power of two that holds
    /// `needed`, so it tracks what frames draw instead of the grid's cell count.
    /// true when the buffer is a new, empty one
    fn reserve_instances(&mut self, needed: u64) -> bool {
        let grow = needed > self.instance_capacity;
        if grow {
            self.instance_capacity = needed.next_power_of_two();
            self.instance_buffer = instance_buffer(&self.device, self.instance_capacity);
        }
        grow
    }

    pub fn resize(&mut self, width: u32, height: u32) -> (usize, usize) {
        if width == 0 || height == 0 {
            return (self.cols, self.rows);
        }
        self.config.width = width;
        self.config.height = height;
        self.shown = Vec::new();
        self.kept_frame = None;
        if let Some(surface) = &self.surface {
            surface.configure(&self.device, &self.config);
        }
        self.recompute_grid_size();
        (self.cols, self.rows)
    }

    /// the pixel rect available for terminal panes (between the bars). the
    /// plugin dock, when present, carves its width off the right so panes reflow
    pub fn palette(&self) -> &crate::color::Palette {
        &self.palette
    }

    pub fn content_rect(&self) -> (f32, f32, f32, f32) {
        // symmetric inset: the same `pad` on top as the sides and bottom, so a
        // program drawing on row 0 (a TUI banner, a mascot) isn't jammed against
        // the title bar's bottom trim
        let x = self.pad;
        let y = self.title_bar_h + self.pad;
        let w = (self.config.width as f32 - self.pad * 2.0 - self.dock_w()).max(1.0);
        let h = (self.config.height as f32 - self.title_bar_h - self.status_bar_h - self.pad * 2.0)
            .max(1.0);
        (x, y, w, h)
    }

    /// width reserved for the right-side plugin dock (0 when no widgets). capped
    /// so the dock can never crowd out the terminal on a narrow window
    fn dock_w(&self) -> f32 {
        if self.dock.is_empty() {
            0.0
        } else {
            tokens::px(tokens::DOCK_W, self.scale).min(self.config.width as f32 * 0.4)
        }
    }

    /// set the latency hud line (None hides it)
    pub fn set_latency_hud(&mut self, line: Option<String>) {
        self.latency_hud = line;
    }

    /// replace the dock's widget list. returns true if the dock's presence
    /// toggled (empty<->non-empty), since that changes content_rect and the
    /// caller must relayout panes
    pub fn set_dock(&mut self, widgets: Vec<DockWidget>) -> bool {
        let was = !self.dock.is_empty();
        self.dock = widgets;
        // draw_dock repopulates these each frame, but an emptied dock never
        // draws, so drop the stale bands now
        if self.dock.is_empty() {
            self.dock_hitboxes.clear();
        }
        was == self.dock.is_empty()
    }

    /// dock index of the widget whose clickable band contains (px, py), if any.
    /// the index is parallel to the widget set passed to set_dock, so the caller
    /// can map it back to the owning plugin
    pub fn widget_at(&self, px: f32, py: f32) -> Option<usize> {
        self.dock_hitboxes
            .iter()
            .position(|&(x, y, w, h)| px >= x && px < x + w && py >= y && py < y + h)
    }

    /// inner padding inside each pane rect (keeps text off the dividers)
    fn pane_pad(&self) -> f32 {
        (self.pane_pad_px * self.device_scale).round()
    }

    /// given a pane's pixel rect, the grid origin + cols/rows that fit inside it
    /// physical-pixel rect (x, y, w, h) of a cell within a pane, for parking the
    /// IME candidate window at the cursor
    pub fn cell_screen_rect(&self, rect: (f32, f32, f32, f32), row: usize, col: usize) -> (f64, f64, f64, f64) {
        let (ox, oy, _, _) = self.pane_metrics(rect);
        let m = self.atlas.metrics(FontId::Content);
        (
            (ox + col as f32 * m.cell_w) as f64,
            (oy + row as f32 * m.cell_h) as f64,
            m.cell_w as f64,
            m.cell_h as f64,
        )
    }

    pub fn pane_metrics(&self, rect: (f32, f32, f32, f32)) -> (f32, f32, usize, usize) {
        let m = self.atlas.metrics(FontId::Content);
        let p = self.pane_pad();
        let ox = (rect.0 + p).round();
        let oy = (rect.1 + p).round();
        let cols = (((rect.2 - p * 2.0) / m.cell_w).floor()).max(1.0) as usize;
        let rows = (((rect.3 - p * 2.0) / m.cell_h).floor()).max(1.0) as usize;
        (ox, oy, cols, rows)
    }

    /// content cell size in physical pixels, fed to each terminal so the
    /// XTWINOPS pixel reports (CSI 14/16 t) can answer honestly
    pub fn cell_px(&self) -> (u16, u16) {
        let m = self.atlas.metrics(FontId::Content);
        (m.cell_w.round().max(1.0) as u16, m.cell_h.round().max(1.0) as u16)
    }

    /// the (col, row) cell at a pixel position within a pane rect, clamped
    pub fn cell_at(&self, rect: (f32, f32, f32, f32), x: f32, y: f32) -> (usize, usize) {
        let m = self.atlas.metrics(FontId::Content);
        let (ox, oy, cols, rows) = self.pane_metrics(rect);
        let col = (((x - ox) / m.cell_w).floor().max(0.0) as usize).min(cols.saturating_sub(1));
        let row = (((y - oy) / m.cell_h).floor().max(0.0) as usize).min(rows.saturating_sub(1));
        (col, row)
    }

    /// cursor-beam / scroll-thumb width in pixels (kept in one place so the
    /// painter and the scrollbar hit-test agree)
    fn beam_w(&self) -> f32 {
        tokens::px(tokens::SPACE_2XS, self.device_scale).max(1.0)
    }

    /// scroll thumb geometry for a pane grid, or None when there is nothing to
    /// scroll. `ox`/`oy` are the pane's content origin (from pane_metrics)
    #[allow(clippy::too_many_arguments)]
    fn scrollbar_geom(
        ox: f32,
        oy: f32,
        cols: usize,
        rows: usize,
        cell_w: f32,
        cell_h: f32,
        beam_w: f32,
        scrollback_len: usize,
        view_offset: usize,
    ) -> Option<ScrollThumb> {
        let total = scrollback_len + rows;
        if total <= rows {
            return None;
        }
        let track_h = rows as f32 * cell_h;
        let track_w = (2.0 * beam_w).max(2.0);
        // keep the thumb in the pane's right padding, after the final terminal
        // cell. TUIs repaint that cell constantly, so an overlaid thumb visibly
        // fights their bottom-right status and cursor area
        let track_x = ox + cols as f32 * cell_w;
        let thumb_h = (track_h * rows as f32 / total as f32).max(cell_h);
        let top_line = (total - rows - view_offset) as f32;
        let thumb_y = oy + (track_h - thumb_h) * (top_line / (total - rows) as f32);
        Some(ScrollThumb { track_x, track_y: oy, track_w, track_h, thumb_y, thumb_h })
    }

    /// public scroll-thumb geometry for the pane at `rect` given its grid's
    /// history depth and current scroll offset (used by the input hit-test)
    pub fn scrollbar_for(
        &self,
        rect: (f32, f32, f32, f32),
        scrollback_len: usize,
        view_offset: usize,
    ) -> Option<ScrollThumb> {
        let m = self.atlas.metrics(FontId::Content);
        let (ox, oy, cols, rows) = self.pane_metrics(rect);
        Self::scrollbar_geom(ox, oy, cols, rows, m.cell_w, m.cell_h, self.beam_w(), scrollback_len, view_offset)
    }

    /// map a window-y to the view_offset that puts the thumb top there, for a
    /// pane at `rect` with `scrollback_len` lines of history. clamps to range
    pub fn scroll_offset_at(
        &self,
        rect: (f32, f32, f32, f32),
        scrollback_len: usize,
        thumb_top_y: f32,
    ) -> usize {
        let (_, _, _, rows) = self.pane_metrics(rect);
        // geom at offset 0 gives the track/thumb size (independent of offset)
        let Some(g) = self.scrollbar_for(rect, scrollback_len, 0) else {
            return 0;
        };
        let span = (g.track_h - g.thumb_h).max(1.0);
        let frac = ((thumb_top_y - g.track_y) / span).clamp(0.0, 1.0);
        let scroll_span = scrollback_len; // total - rows == scrollback_len
        let top_line = (frac * scroll_span as f32).round() as usize;
        let _ = rows;
        scroll_span.saturating_sub(top_line)
    }

    pub fn set_hovered(&mut self, h: Option<Hot>) -> bool {
        let changed = self.hovered != h;
        if changed {
            let now = Instant::now();
            // the target being left fades out from wherever its fade-in got to
            self.hover_prev = self.hovered.map(|old| {
                let shown = self.hover_since.map_or(1.0, |t| motion::progress(t, motion::HOVER_IN));
                let skip = (1.0 - shown) * motion::HOVER_OUT;
                (old, now.checked_sub(std::time::Duration::from_secs_f32(skip)).unwrap_or(now))
            });
            self.hover_since = h.is_some().then_some(now);
        }
        self.hovered = h;
        changed
    }

    /// hover strength (0..1) of one chrome target: eased in while hovered,
    /// eased out over a longer tail once the pointer leaves
    fn hover_a(&self, hot: Hot) -> f32 {
        if self.hovered == Some(hot) {
            return self.hover_since.map_or(1.0, |t| motion::ease_out(motion::progress(t, motion::HOVER_IN)));
        }
        match self.hover_prev {
            Some((prev, t)) if prev == hot => 1.0 - motion::ease_out(motion::progress(t, motion::HOVER_OUT)),
            _ => 0.0,
        }
    }

    fn hover_animating(&self) -> bool {
        self.hover_since.is_some_and(|t| t.elapsed().as_secs_f32() < motion::HOVER_IN)
            || self.hover_prev.is_some_and(|(_, t)| t.elapsed().as_secs_f32() < motion::HOVER_OUT)
    }

    pub fn set_pane_mode(&mut self, on: bool) {
        self.pane_mode = on;
    }

    pub fn set_pane_drop(&mut self, drop: Option<((f32, f32, f32, f32), PaneDropSide)>) {
        self.pane_drop = drop;
    }

    pub fn set_tab_drop(&mut self, index: Option<usize>) {
        self.tab_drop = index;
    }

    pub fn set_drag_preview(&mut self, preview: Option<(f32, f32, String, &'static str)>) {
        self.drag_preview = preview;
    }

    pub fn set_elevated(&mut self, on: bool) {
        self.elevated = on;
    }

    pub fn set_mark_mode(&mut self, on: bool) {
        self.mark_mode = on;
    }

    pub fn set_broadcast(&mut self, on: bool) {
        self.broadcast = on;
    }

    pub fn cycle_cursor(&mut self) {
        self.cursor_style = match self.cursor_style {
            CursorShape::Bar => CursorShape::Block,
            CursorShape::Block => CursorShape::Underline,
            CursorShape::Underline => CursorShape::Bar,
        };
    }

    pub fn cursor_style(&self) -> CursorShape {
        self.cursor_style
    }

    pub fn cursor_style_name(&self) -> &'static str {
        crate::config::cursor_name(self.cursor_style)
    }

    pub fn cycle_theme(&mut self) {
        self.theme = self.theme.next();
        self.palette = self.themed_palette();
    }

    fn themed_palette(&self) -> Palette {
        let mut p = Palette::from_theme(self.theme);
        p.apply_overrides(&self.color_overrides);
        match &self.system {
            Some(s) => p.forced(s),
            None => p,
        }
    }

    /// follow the os high-contrast scheme, or drop back to the theme on None
    pub fn set_system_colors(&mut self, system: Option<SystemColors>) {
        if self.system == system {
            return;
        }
        self.system = system;
        self.skin = system.as_ref().map_or_else(Skin::aqua, Skin::system);
        self.palette = self.themed_palette();
        self.pane_palettes.clear();
    }

    /// install user color overrides (from disk) and rebuild the active palette
    pub fn set_color_overrides(&mut self, overrides: Vec<(String, Rgb)>) {
        self.color_overrides = overrides;
        self.palette = self.themed_palette();
        // per-profile palettes bake the overrides in too — rebuild on demand
        self.pane_palettes.clear();
    }

    pub fn set_theme(&mut self, id: ThemeId) {
        if self.theme != id {
            self.theme = id;
            self.palette = self.themed_palette();
        }
    }

    pub fn toggle_cursor_blink(&mut self) {
        self.cursor_blink = !self.cursor_blink;
    }

    /// nudge the inner pane padding (px, pre-scale); returns true if it changed
    pub fn set_pane_pad(&mut self, delta: f32) -> bool {
        let next = (self.pane_pad_px + delta).clamp(0.0, 20.0);
        let changed = next != self.pane_pad_px;
        self.pane_pad_px = next;
        changed
    }

    pub fn set_settings(&mut self, v: SettingsView) {
        self.settings_view = v;
    }

    /// the installed plugins (display name, enabled) shown in the settings panel
    pub fn set_plugins(&mut self, list: Vec<(String, bool)>) {
        self.plugins_installed = list;
    }

    /// the keymap rows (action, chord) and the one capturing a new chord
    pub fn set_key_rows(&mut self, rows: Vec<(String, String)>, capture: Option<usize>) {
        self.key_rows = rows;
        self.key_capture = capture;
    }

    /// drive the slide-in panel: `open` = interactive, `p` = docked fraction (0..1)
    pub fn set_settings_panel(&mut self, open: bool, p: f32) {
        self.settings_open = open;
        self.settings_p = p;
    }

    pub fn reset_settings_scroll(&mut self) {
        self.settings_scroll = 0.0;
    }

    pub fn scroll_settings(&mut self, delta: f32) {
        let g = self.settings_geom();
        let max = (g.content_h - (g.body_bottom - g.body_top)).max(0.0);
        self.settings_scroll = (self.settings_scroll + delta).clamp(0.0, max);
    }

    pub fn in_settings_panel(&self, x: f32, y: f32) -> bool {
        let g = self.settings_geom();
        x >= g.panel_x && x < g.panel_x + g.panel_w && y >= g.panel_top && y < g.panel_top + g.panel_h
    }

    pub fn content_pt(&self) -> f32 {
        self.content_pt
    }

    /// re-measure the glyph atlas at a new content point size; returns new (cols, rows)
    pub fn set_content_pt(&mut self, pt: f32) -> (usize, usize) {
        let pt = pt.clamp(8.0, 32.0);
        // re-rasterizing the atlas is the expensive part (two cosmic-text shape
        // passes + clearing ~5MB of atlas buffers); skip it when the size is
        // unchanged — notably at boot, where the worker already built the atlas
        // at exactly this size. still recompute the grid (cols/rows start at 0)
        if pt != self.content_pt {
            self.content_pt = pt;
            self.atlas.reconfigure(self.content_pt, self.chrome_pt * self.ui_factor, self.device_scale, self.content_font, self.content_line_height, self.content_weight);
        }
        self.recompute_grid_size();
        (self.cols, self.rows)
    }

    /// re-raster the atlas and recompute chrome/grid metrics for a new device
    /// scale (per-monitor dpi change), so a window dragged between monitors of
    /// different dpi stays crisp; mirrors the scale-derived geometry in from_parts
    pub fn set_scale(&mut self, scale: f32) {
        if (scale - self.device_scale).abs() < f32::EPSILON {
            return;
        }
        self.device_scale = scale;
        self.rescale();
    }

    /// grow chrome text and layout by the os text size and the ui_scale
    /// setting; the terminal grid keeps its own font size
    pub fn set_ui_factor(&mut self, factor: f32) {
        let factor = factor.clamp(0.75, 3.0);
        if (factor - self.ui_factor).abs() < f32::EPSILON {
            return;
        }
        self.ui_factor = factor;
        self.rescale();
    }

    fn rescale(&mut self) {
        self.scale = self.device_scale * self.ui_factor;
        // re-raster glyphs (clears + repacks the atlas)
        self.atlas.reconfigure(self.content_pt, self.chrome_pt * self.ui_factor, self.device_scale, self.content_font, self.content_line_height, self.content_weight);
        self.pad = tokens::px(tokens::WINDOW_PAD, self.device_scale);
        self.title_bar_h = tokens::px(tokens::TITLE_BAR, self.scale);
        self.status_bar_h = tokens::px(tokens::STATUS_BAR, self.scale);
        // the grid refits, but nobody dragged an edge, so no size readout
        let flash = self.size_flash;
        self.recompute_grid_size();
        self.size_flash = flash;
    }

    pub fn pane_pad_px(&self) -> f32 {
        self.pane_pad_px
    }

    pub fn set_pane_pad_px(&mut self, v: f32) {
        self.pane_pad_px = v.clamp(0.0, 20.0);
    }

    /// window opacity as a percentage (50..100) for the settings UI + persistence
    pub fn opacity_pct(&self) -> i32 {
        (self.opacity * 100.0).round() as i32
    }

    /// set window opacity from a percentage; only takes visible effect when the
    /// surface supports translucency (otherwise the window stays opaque)
    pub fn set_opacity_pct(&mut self, pct: i32) {
        self.opacity = (pct as f32 / 100.0).clamp(0.5, 1.0);
        self.bg_alpha = if self.transparent { self.opacity } else { 1.0 };
    }

    /// nudge opacity by a percentage delta; returns true if it changed
    pub fn nudge_opacity(&mut self, d: i32) -> bool {
        let before = self.opacity_pct();
        self.set_opacity_pct(before + d);
        self.opacity_pct() != before
    }

    pub fn cursor_blink(&self) -> bool {
        self.cursor_blink
    }

    pub fn set_cursor_blink(&mut self, on: bool) {
        self.cursor_blink = on;
    }

    pub fn set_bold_as_bright(&mut self, on: bool) {
        self.bold_as_bright = on;
    }

    /// minimum WCAG contrast ratio text is lifted to against its cell bg;
    /// 1.0 leaves colors untouched (the default)
    pub fn set_min_contrast(&mut self, ratio: f32) {
        self.min_contrast = ratio.clamp(1.0, 21.0);
    }

    pub fn min_contrast(&self) -> f32 {
        self.min_contrast
    }

    /// the terminal font's opentype features, as a `font_features=` value
    pub fn set_font_features(&mut self, spec: &str) {
        self.atlas.set_features(atlas::parse_font_features(spec));
    }

    pub fn set_ligatures(&mut self, on: bool) {
        self.ligatures = on;
    }

    pub fn ligatures(&self) -> bool {
        self.ligatures
    }

    /// set (or clear) the decoded window background image; opacity in 0..1
    pub fn set_background_image(&mut self, img: Option<(Vec<u8>, u32, u32)>, opacity: f32) {
        self.bg_image = img.map(|(rgba, w, h)| (crate::image::alloc_key(), rgba, w, h));
        self.bg_image_alpha = opacity.clamp(0.0, 1.0);
    }

    pub fn bold_as_bright(&self) -> bool {
        self.bold_as_bright
    }

    /// set the content line-height multiplier; re-rasters the atlas and recomputes
    /// the grid since cell height (and thus the row count) changes
    pub fn set_line_height(&mut self, lh: f32) {
        let lh = lh.clamp(0.8, 3.0);
        if (lh - self.content_line_height).abs() < f32::EPSILON {
            return;
        }
        self.content_line_height = lh;
        self.atlas.reconfigure(self.content_pt, self.chrome_pt * self.ui_factor, self.device_scale, self.content_font, lh, self.content_weight);
        self.recompute_grid_size();
    }

    pub fn line_height(&self) -> f32 {
        self.content_line_height
    }

    /// set the base font weight regular text shapes at (100-900); re-rasters
    /// the atlas when it changes. returns new (cols, rows) like set_content_pt
    pub fn set_font_weight(&mut self, w: u16) -> (usize, usize) {
        let w = w.clamp(100, 900);
        if w != self.content_weight {
            self.content_weight = w;
            self.atlas.reconfigure(self.content_pt, self.chrome_pt * self.ui_factor, self.device_scale, self.content_font, self.content_line_height, w);
        }
        self.recompute_grid_size();
        (self.cols, self.rows)
    }

    pub fn font_weight(&self) -> u16 {
        self.content_weight
    }

    pub fn set_cursor_style(&mut self, s: CursorShape) {
        self.cursor_style = s;
    }

    pub fn theme(&self) -> ThemeId {
        self.theme
    }

    pub fn font_name(&self) -> &'static str {
        self.fonts[self.font_idx]
    }

    /// every installed monospace family, for the font picker (empty until the
    /// system-font scan has run)
    pub fn monospace_families(&mut self) -> Vec<String> {
        self.atlas.monospace_families()
    }

    /// the bundled default plus any common monospace families present in the db
    fn detect_fonts(atlas: &mut GlyphAtlas) -> Vec<&'static str> {
        let mut fonts: Vec<&'static str> = vec![atlas.content_family()];
        for cand in [
            "Cascadia Code",
            "Cascadia Mono",
            "JetBrains Mono",
            "Consolas",
            "Lucida Console",
            "Courier New",
        ] {
            if !fonts.iter().any(|f| f.eq_ignore_ascii_case(cand))
                && atlas.has_family(cand)
                && atlas.terminal_ready_family(cand)
            {
                fonts.push(cand);
            }
        }
        fonts
    }

    /// Allocator reservations are not a measure of resident process RAM.
    pub fn log_gpu_memory(&self) {
        if let Some(report) = self.device.generate_allocator_report() {
            crate::timing(&format!(
                "gpu bytes reserved={} allocated={}",
                report.total_reserved_bytes, report.total_allocated_bytes,
            ));
        }
    }

    /// rasterize printable ASCII into the atlas ahead of first content paint
    /// (deferred off the critical startup path) so shell output renders from a
    /// warm cache. the changed atlas rows upload on the next render
    pub fn prewarm_glyphs(&mut self) {
        self.atlas.prewarm_ascii();
    }

    pub fn needs_startup_fonts(&self, desired: Option<&str>) -> bool {
        self.font_name() == "monospace" || desired.is_some_and(|f| !self.font_name().eq_ignore_ascii_case(f))
    }

    pub fn needs_fallback(&self) -> bool {
        self.atlas.needs_fallback()
    }

    pub fn scan_fallbacks(&mut self, wake: impl FnOnce() + Send + 'static) {
        self.atlas.scan_fallbacks(wake);
    }

    /// scan system fonts once (deferred off startup) so the font picker can
    /// offer them and so non-Latin glyphs have fallbacks. cheap no-op after the
    /// first call. returns true if it scanned now
    pub fn ensure_system_fonts(&mut self) -> bool {
        if !self.atlas.load_system_fonts() {
            return false;
        }
        // any glyph cached as missing before the scan can now resolve via a
        // newly loaded fallback font, so drop those tofu entries
        self.atlas.invalidate_missing();
        let cur = self.fonts[self.font_idx];
        self.fonts = Self::detect_fonts(&mut self.atlas);
        self.font_idx = self.fonts.iter().position(|f| *f == cur).unwrap_or(0);
        true
    }

    /// switch to a content font by family name. resolves against the known list
    /// first; if the name isn't a built-in candidate but the family is actually
    /// installed, inject it so any user-configured font resolves (not just the
    /// six hardcoded ones). the leak is bounded: font switches are rare and only
    /// a handful of distinct families are ever set in a session
    pub fn set_font_by_name(&mut self, name: &str) -> (usize, usize) {
        let idx = match self.fonts.iter().position(|f| f.eq_ignore_ascii_case(name)) {
            Some(i) => Some(i),
            None if self.atlas.has_family(name) => {
                let leaked: &'static str = Box::leak(name.to_string().into_boxed_str());
                self.fonts.push(leaked);
                Some(self.fonts.len() - 1)
            }
            None => None,
        };
        if let Some(i) = idx
            && i != self.font_idx {
                self.font_idx = i;
                self.content_font = if i == 0 { None } else { Some(self.fonts[i]) };
                self.atlas.reconfigure(self.content_pt, self.chrome_pt * self.ui_factor, self.device_scale, self.content_font, self.content_line_height, self.content_weight);
                self.recompute_grid_size();
            }
        (self.cols, self.rows)
    }

    /// per-tab badge severities, parallel to `tabs`; a background tab with a
    /// bell / running / finished command shows a colored dot where its close
    /// icon would sit (0 none, 1 running, 2 done, 3 bell, 4 failed)
    pub fn set_tab_status(&mut self, status: Vec<u8>) {
        if self.tab_signal.len() != status.len() {
            self.tab_signal = vec![None; status.len()];
        }
        // a background tab's command just finished: its rail draws in
        if self.tab_status.len() == status.len() {
            for (i, &s) in status.iter().enumerate() {
                if (s == 2 || s == 4) && self.tab_status[i] != s && i != self.active_tab {
                    self.tab_signal[i] = Some(Instant::now());
                }
            }
        }
        self.tab_status = status;
    }

    /// per-tab user tints, parallel to `tabs` (ansi palette indices)
    pub fn set_tab_colors(&mut self, colors: Vec<Option<u8>>) {
        self.tab_colors = colors;
    }

    /// transient status-bar notification text (None clears the readout); a
    /// standing error keeps the bar until it is dismissed
    pub fn set_notice(&mut self, notice: Option<String>) {
        if !self.notice_error || notice.is_none() {
            self.notice = notice;
            self.notice_error = false;
        }
    }

    pub fn set_error(&mut self, text: String) {
        self.notice = Some(text);
        self.notice_error = true;
    }

    /// the notice timer ran out: drop an informational notice, keep an error
    pub fn expire_notice(&mut self) {
        if !self.notice_error {
            self.notice = None;
        }
    }

    pub fn set_chrome_focus(&mut self, focus: Option<Hot>) {
        self.chrome_focus = focus;
        // a settings control tabbed to outside the panel's viewport scrolls into view
        if !self.settings_open {
            return;
        }
        let g = self.settings_geom();
        let Some((_, r)) = g.controls.iter().find(|(h, _)| Some(*h) == focus) else {
            return;
        };
        let m = tokens::px(tokens::SPACE_S, self.scale);
        let below = r.1 + r.3 + m - g.body_bottom;
        let above = g.body_top - (r.1 - m);
        if below > 0.0 {
            self.scroll_settings(below);
        } else if above > 0.0 {
            self.scroll_settings(-above);
        }
    }

    fn push_focus_ring(&self, out: &mut Vec<Instance>, r: Rect) {
        let ring = tokens::px(2.0, self.scale).round().max(2.0);
        let inset = (r.0 + ring, r.1 + ring, r.2 - ring * 2.0, r.3 - ring * 2.0);
        Self::push_ring(out, inset, tokens::px(tokens::RADIUS_FIELD, self.scale), ring, self.skin.focus, 1.0);
    }

    /// the title-bar targets in keyboard order, left to right
    pub fn chrome_rect(&self, hot: Hot) -> Option<Rect> {
        self.chrome_targets().into_iter().find(|(h, _)| *h == hot).map(|(_, r)| r)
    }

    pub fn chrome_focus_order(&self) -> Vec<Hot> {
        self.chrome_targets().into_iter().map(|(hot, _)| hot).collect()
    }

    /// with the settings panel open the keys walk its controls instead,
    /// top to bottom and then left to right
    fn chrome_targets(&self) -> Vec<(Hot, Rect)> {
        if self.settings_open {
            let g = self.settings_geom();
            let mut targets = g.controls;
            targets.sort_by(|a, b| a.1.1.total_cmp(&b.1.1).then(a.1.0.total_cmp(&b.1.0)));
            targets.insert(0, (Hot::PanelClose, g.close_btn));
            return targets;
        }
        let chrome = self.a11y_chrome_layout();
        let mut targets: Vec<(Hot, Rect)> = chrome.tabs.into_iter().map(|(i, r)| (Hot::Tab(i), r)).collect();
        targets.push((Hot::NewTab, chrome.new_tab));
        targets.push((Hot::NewTabMenu, chrome.new_tab_menu));
        targets.extend(chrome.controls);
        targets.retain(|(_, r)| r.2 > 0.0 && r.3 > 0.0);
        targets
    }

    pub fn notice_at(&self, x: f32, y: f32) -> bool {
        self.notice_hit.is_some_and(|r| in_rect(x, y, r))
    }

    pub fn set_link_preview(&mut self, target: Option<&str>) {
        self.link_preview = target.map(LinkPreview::new);
    }

    /// a pending update's version for the status-bar chip (None clears it)
    pub fn set_update(&mut self, version: Option<String>) {
        self.update_chip = version;
    }

    /// whether a point is on the UPDATE chip (click = install flow)
    pub fn update_chip_at(&self, x: f32, y: f32) -> bool {
        self.update_hit.map(|r| in_rect(x, y, r)).unwrap_or(false)
    }

    pub fn set_tabs(&mut self, tabs: Vec<String>, active: usize) {
        if tabs.len() != self.tabs.len() {
            // a tab opened/closed — every rect shifts, so don't slide across it
            self.tab_slide = None;
            self.tab_signal = vec![None; tabs.len()];
        } else if active != self.active_tab && !self.tabs.is_empty() {
            // a pure switch: slide the accent rail from the old tab to the new
            self.tab_slide = Some((self.active_tab, Instant::now()));
        }
        // Labels (but not the active index, signals or colours) affect widths.
        if self.tabs != tabs {
            *self.tab_geometry.get_mut() = None;
            self.tabs = tabs;
        }
        self.active_tab = active;
    }

    /// spring progress of the active-tab rail slide, with the source index;
    /// None once settled (the rail just sits on the active tab)
    fn tab_slide_p(&self) -> Option<(usize, f32)> {
        let (old, t) = self.tab_slide?;
        let p = motion::spring(t);
        (p < 1.0).then_some((old, p))
    }

    /// a background tab whose command just finished: (rail width 0..1, rail
    /// alpha, dot alpha) as the rail draws in, holds, then settles into the dot
    fn tab_signal_phase(&self, i: usize) -> Option<(f32, f32, f32)> {
        let t = self.tab_signal.get(i).copied().flatten()?.elapsed().as_secs_f32();
        let held = motion::SIGNAL_DRAW + motion::SIGNAL_HOLD;
        if t < motion::SIGNAL_DRAW {
            Some((motion::travel(t / motion::SIGNAL_DRAW), 1.0, 0.0))
        } else if t < held {
            Some((1.0, 1.0, 0.0))
        } else if t < held + motion::SIGNAL_SETTLE {
            let q = motion::ease_out((t - held) / motion::SIGNAL_SETTLE);
            Some((1.0, 1.0 - q, q))
        } else {
            None
        }
    }

    /// how long each finish signal in the tab strip has been running
    fn running_signals(&self) -> impl Iterator<Item = f32> {
        let shown = move |i: usize| i != self.active_tab && matches!(self.tab_status.get(i), Some(2 | 4));
        let started = self.tab_signal.iter().enumerate().filter(move |(i, _)| shown(*i));
        started.filter_map(|(_, since)| since.map(|t| t.elapsed().as_secs_f32()))
    }

    /// ms until a grid size readout or a finished tab's rail, which hold still
    /// for a while, are due to go
    pub fn hold_wake_ms(&self) -> Option<u64> {
        let readout = self.size_flash.map(|t| motion::SIZE_READOUT - t.elapsed().as_secs_f32());
        let rails = self.running_signals().map(|t| motion::SIGNAL_DRAW + motion::SIGNAL_HOLD - t);
        let left = readout.into_iter().chain(rails).filter(|left| *left > 0.0).reduce(f32::min)?;
        Some((left * 1000.0) as u64 + 1)
    }

    /// drop a grid size readout that has had its time. true when it did, and
    /// the window needs a frame without it
    pub fn expire_size_readout(&mut self) -> bool {
        let over = self.size_flash.is_some_and(|t| t.elapsed().as_secs_f32() >= motion::SIZE_READOUT);
        if over {
            self.size_flash = None;
        }
        over
    }

    /// any renderer-owned animation is in flight, so the caller keeps a ~60fps
    /// tick alive until everything settles
    pub fn animating(&self) -> bool {
        let live = |since: Option<Instant>, dur: f32| since.is_some_and(|t| t.elapsed().as_secs_f32() < dur);
        self.startup_fading()
            || self.hover_animating()
            || live(self.tab_slide.map(|(_, t)| t), motion::TAB_RAIL)
            || (self.overlay_shown && live(self.overlay_since, motion::OVERLAY))
            || live(self.focus_prev.map(|(_, t)| t), motion::FOCUS)
            || (self.pane_menu_view.is_some() && live(self.menu_hover.map(|(_, t)| t), motion::HOVER_IN))
            || self.welcome.is_some_and(|(start, gone)| {
                live(Some(start), motion::WELCOME_DISSOLVE_AT + motion::WELCOME_DISSOLVE) || live(gone, motion::WELCOME_OUT)
            })
            || self.running_signals().any(|t| {
                let held = motion::SIGNAL_DRAW + motion::SIGNAL_HOLD;
                // a few ticks past the end, so that the rail holds at its full width
                t < motion::SIGNAL_DRAW + 0.05 || (held..held + motion::SIGNAL_SETTLE).contains(&t)
            })
    }

    /// slow ambient wakeups the idle loop still owes: the running dot's breath
    /// and the command timer. None when nothing on screen moves on its own
    pub fn ambient_wake_ms(&self) -> Option<u64> {
        let timer = matches!(self.status.command, CommandState::Running(_));
        ambient_interval_ms(timer, &self.tab_status, motion::reduced())
    }

    /// the soft cursor blink only needs frames while it fades; between fades
    /// it can sleep until the next one starts. None when the cursor holds steady
    fn cursor_wake_ms(&self) -> Option<u64> {
        let period = motion::blink_period()?;
        let t = self.blink_elapsed()?;
        let p = (t % period) / period;
        if (0.50..0.62).contains(&p) || p >= 0.88 {
            return Some(16);
        }
        let next = [0.50, 0.88, 1.50].into_iter().find(|&edge| edge > p).unwrap_or(1.50);
        let wait = motion::blink_stop(period).map_or((next - p) * period, |stop| ((next - p) * period).min(stop - t));
        Some(((wait * 1000.0) as u64).max(1))
    }

    /// the wake a cursor that `blinks` on screen still owes, if any. no frame
    /// has to follow the last fade or the end of a drag that was `selecting`
    /// text, so the kept one is dropped here
    pub fn cursor_wake(&mut self, blinks: bool, selecting: bool) -> Option<u64> {
        self.cursor_blinks = blinks;
        self.selecting = selecting;
        let wake = self.cursor_wake_ms().filter(|_| blinks);
        if wake.is_none() && !self.patches_frames() {
            self.shown = Vec::new();
            if self.kept_frame.take().is_some() {
                let _ = self.device.poll(wgpu::PollType::Poll);
            }
        }
        wake
    }

    /// seconds into the running blink, or None once it has settled on
    fn blink_elapsed(&self) -> Option<f32> {
        let t = self.blink_since.elapsed().as_secs_f32();
        let stop = motion::blink_period().and_then(motion::blink_stop);
        stop.is_none_or(|stop| t < stop).then_some(t)
    }

    /// show the cursor lit and blink again from the start of a cycle
    pub fn restart_blink(&mut self) {
        self.blink_since = Instant::now();
    }

    /// play the once-ever welcome over the first window's content
    pub fn start_welcome(&mut self) {
        self.welcome = Some((Instant::now(), None));
    }

    /// skip the power-on reveal and finish any hover fade, so a headless
    /// capture is the same frame no matter how long staging took
    #[cfg(any(test, debug_assertions))]
    pub fn settle_reveal(&mut self) {
        self.reveal_start = Instant::now().checked_sub(std::time::Duration::from_secs(1)).unwrap_or_else(Instant::now);
    }

    #[cfg(any(test, debug_assertions))]
    pub fn settle_hover(&mut self) {
        self.hover_since = self.hover_since.and_then(|t| t.checked_sub(std::time::Duration::from_secs(1)));
        self.hover_prev = None;
    }

    /// freeze the welcome `t` seconds in, for headless captures
    #[cfg(any(test, debug_assertions))]
    pub fn welcome_at(&mut self, t: f32) {
        let start = Instant::now().checked_sub(std::time::Duration::from_secs_f32(t)).unwrap_or_else(Instant::now);
        self.welcome = Some((start, None));
    }

    /// freeze a background tab's finish signal `t` seconds in, for captures
    #[cfg(any(test, debug_assertions))]
    pub fn tab_signal_at(&mut self, i: usize, t: f32) {
        if let Some(slot) = self.tab_signal.get_mut(i) {
            *slot = Instant::now().checked_sub(std::time::Duration::from_secs_f32(t));
        }
    }

    /// freeze an opening overlay `t` seconds into its bloom, for captures
    #[cfg(any(test, debug_assertions))]
    pub fn overlay_at(&mut self, t: f32) {
        self.overlay_shown = true;
        self.overlay_since = Instant::now().checked_sub(std::time::Duration::from_secs_f32(t));
    }

    /// the first keystroke fades the welcome's hints out
    pub fn dismiss_welcome(&mut self) {
        if let Some((_, gone @ None)) = &mut self.welcome {
            *gone = Some(Instant::now());
        }
    }

    pub fn set_status(&mut self, status: StatusView) {
        self.status.set(status);
    }

    pub fn set_palette(&mut self, p: Option<PaletteView>) {
        self.palette_view = p;
    }

    /// mark the overlay as already shown so the next build skips the bloom-in and
    /// renders it at full opacity — used by the headless capture harness so an
    /// overlay scene isn't caught mid-fade
    #[cfg(any(test, debug_assertions))]
    pub fn settle_overlay(&mut self) {
        self.overlay_shown = true;
        let past = Instant::now().checked_sub(std::time::Duration::from_secs(1)).unwrap_or_else(Instant::now);
        self.menu_hover = self.pane_menu_view.as_ref().and_then(|m| m.hovered).map(|i| (i, past));
    }

    pub fn set_pane_menu(&mut self, m: Option<PaneMenuView>) {
        self.pane_menu_view = m;
    }

    /// clamped (x, y, width, row_h, pad) of the context menu, shared by the
    /// renderer and the hit-test so the two never drift
    fn pane_menu_geom(&self, v: &PaneMenuView) -> (f32, f32, f32, f32, f32) {
        let (mx, my, items) = (v.x, v.y, &v.items);
        let t = |pt| tokens::px(pt, self.scale);
        let chrome_h = self.atlas.metrics(FontId::Chrome).cell_h;
        let row_h = chrome_h + t(tokens::SPACE_M);
        let pad = t(tokens::SPACE_XS) + t(tokens::SPACE_2XS);
        let small_track = self.track_for(FontId::Small);
        // a row's hint or submenu chevron sits at the right edge, a gap past its label
        let trailing = |i: usize| match v.hints.get(i).filter(|h| !h.is_empty()) {
            Some(h) => self.text_w(FontId::Small, h, small_track) + t(tokens::SPACE_L),
            None if v.submenu == Some(i) => t(tokens::ICON_SMALL) + t(tokens::SPACE_L),
            None => 0.0,
        };
        let widest = items.iter().enumerate().map(|(i, l)| self.text_w(FontId::Label, l, 0.0) + trailing(i)).fold(0.0, f32::max);
        let swatch = if !v.accents.is_empty() { t(tokens::SPACE_M) + t(tokens::SPACE_S) } else { 0.0 };
        let w = self.config.width as f32;
        let h = self.config.height as f32;
        let mw = pane_menu_width(widest + swatch + t(tokens::SPACE_M) * 2.0 + pad * 2.0, w, self.scale);
        let mh = row_h * items.len() as f32 + pad * 2.0;
        let edge = t(tokens::SPACE_XS);
        let bx = mx.min(w - mw - edge).max(edge).round();
        let by = my.min(h - mh - edge).max(self.title_bar_h).round();
        (bx, by, mw, row_h, pad)
    }

    /// the menu item under (px, py), or None if outside the menu's rows
    pub fn pane_menu_item_at(&self, px: f32, py: f32) -> Option<usize> {
        let v = self.pane_menu_view.as_ref()?;
        let rows = v.items.len();
        let (bx, by, mw, row_h, pad) = self.pane_menu_geom(v);
        if px < bx || px >= bx + mw || py < by + pad || py >= by + pad + row_h * rows as f32 {
            return None;
        }
        Some((((py - by - pad) / row_h) as usize).min(rows - 1))
    }

    pub fn set_market(&mut self, m: Option<MarketView>) {
        // a closed market draws nothing, so drop its stale clickable regions now
        if m.is_none() {
            self.market_hits.clear();
        }
        self.market_view = m;
    }

    /// what a click at (x, y) lands on in the open market overlay, if anything
    pub fn market_hit_at(&self, x: f32, y: f32) -> Option<MarketHit> {
        self.market_hits
            .iter()
            .find(|((rx, ry, rw, rh), _)| x >= *rx && x < *rx + *rw && y >= *ry && y < *ry + *rh)
            .map(|(_, h)| *h)
    }

    /// Transfer the previous frame to the next Find view builder.
    pub(crate) fn take_find(&mut self) -> Option<FindView> {
        self.find_view.take()
    }

    pub fn set_find(&mut self, f: Option<FindView>) {
        self.find_view = f;
    }

    pub fn set_hints(&mut self, h: Option<Vec<(usize, usize, usize, String)>>) {
        self.hints = h;
    }

    pub fn set_confirm(&mut self, c: Option<ConfirmView>) {
        self.confirm_view = c;
    }

    pub fn set_rename(&mut self, r: Option<RenameView>) {
        self.rename_view = r;
    }

    /// caption buttons keep their device width under large text, as the os
    /// caption buttons do, so the tab strip keeps its room
    fn control_w(&self) -> f32 {
        tokens::px(tokens::CONTROL_W, self.device_scale)
    }

    /// title-bar buttons, left→right: splitV, splitH, pane mode, gear, minimize, maximize, close
    fn control_rects(&self) -> [(Hot, f32, f32); 7] {
        let cw = self.control_w();
        let w = self.config.width as f32;
        [
            (Hot::SplitV, w - cw * 7.0, w - cw * 6.0),
            (Hot::SplitH, w - cw * 6.0, w - cw * 5.0),
            (Hot::PaneMode, w - cw * 5.0, w - cw * 4.0),
            (Hot::Gear, w - cw * 4.0, w - cw * 3.0),
            (Hot::Minimize, w - cw * 3.0, w - cw * 2.0),
            (Hot::Maximize, w - cw * 2.0, w - cw),
            (Hot::Close, w - cw, w),
        ]
    }

    /// a title-bar stop nudged toward the theme's own surface hue, so the
    /// graphite sits in the theme instead of over it. light themes stay neutral
    fn nav_tint(&self, c: Rgb) -> Rgb {
        let p = &self.palette;
        if self.light() || !self.skin.gloss {
            return c;
        }
        let s = p.ink4;
        let avg = (s.r as i16 + s.g as i16 + s.b as i16) / 3;
        let nudge = |v: u8, ch: u8| (v as i16 + (ch as i16 - avg) * 3 / 4).clamp(0, 255) as u8;
        Rgb::new(nudge(c.r, s.r), nudge(c.g, s.g), nudge(c.b, s.b))
    }

    /// the engraved shadow under text on a gloss surface: one pixel above, dark
    #[allow(clippy::too_many_arguments)]
    fn engrave(skin: &Skin, atlas: &mut GlyphAtlas, out: &mut Vec<Instance>, font: FontId, x: f32, y_top: f32, text: &str, hair: f32, track: f32) {
        if !skin.gloss {
            return;
        }
        let _ = Self::draw_text(atlas, out, font, x, y_top - hair, text, Rgb::new(0, 0, 0), 0.6, track);
    }

    /// chrome text tracking for a font: a hair of air between monospace
    /// cells; the sans is spaced by its own advances
    fn track_for(&self, font: FontId) -> f32 {
        match font {
            FontId::Label | FontId::LabelSmall => 0.0,
            _ => (0.04 * self.atlas.metrics(font).cell_w).max(0.5),
        }
    }

    /// wide tracking for small-caps key labels (status bar keys, section heads)
    fn key_track(&self) -> f32 {
        (tokens::KEY_TRACK_EM * self.atlas.metrics(FontId::Small).px).max(1.0)
    }

    fn badge_size(&self) -> f32 {
        tokens::px(tokens::BADGE, self.scale)
    }

    /// where the wordmark ends and tabs begin
    fn tabs_start_x(&self, wordmark: bool) -> f32 {
        let t = |pt| tokens::px(pt, self.scale);
        let base = self.pad + self.badge_size() + t(tokens::SPACE_S);
        if wordmark {
            base + self.text_w(FontId::Chrome, "termie", self.track_for(FontId::Chrome)) + t(tokens::SPACE_M)
        } else {
            base
        }
    }

    fn window_tabs_rect(&self) -> Rect {
        (0.0, 0.0, self.pad + self.badge_size() + tokens::px(tokens::SPACE_XS, self.scale), self.title_bar_h)
    }

    /// One immutable snapshot for paint, mouse routing and accessibility.
    /// Check geometry here, not at paint time: input can arrive first after
    /// resize or a DPI/text-scale change. Chrome is a fixed-advance font.
    fn tab_layout(&self) -> Arc<TabLayout> {
        let metrics = [self.config.width, self.scale.to_bits(), self.device_scale.to_bits(),
            self.pad.to_bits(), self.title_bar_h.to_bits(), self.atlas.metrics(FontId::Chrome).cell_w.to_bits()];
        let mut slot = self.tab_geometry.borrow_mut();
        if let Some(cached) = slot.as_ref().filter(|cached| cached.metrics == metrics) {
            return Arc::clone(&cached.layout);
        }
        let layout = Arc::new(self.compute_tab_layout());
        *slot = Some(CachedTabLayout { metrics, layout: Arc::clone(&layout) });
        layout
    }

    fn compute_tab_layout(&self) -> TabLayout {
        let s = self.scale;
        let t = |pt| tokens::px(pt, s);
        let h = self.title_bar_h;
        let cw = self.control_w();
        let newtab_w = t(tokens::SPACE_2XL);
        let chev_w = t(tokens::HIT_MIN);
        // reserve all 7 title-bar control buttons (control_rects starts at w-7cw,
        // the SplitV slot) so the new-tab '+' and its chevron never overrun the
        // split icon
        let controls_start = self.config.width as f32 - cw * 7.0;
        let room = |start: f32| (controls_start - start - newtab_w - chev_w - t(tokens::SPACE_S)).max(0.0);

        // each tab sizes to its label plus the insets and the close slot,
        // clamped; when the strip overflows the widest tabs give way first, and
        // past that every tab shares the room evenly (labels truncate) so all
        // stay visible and clickable
        let cc = t(tokens::HIT_MIN);
        let track = self.track_for(FontId::Chrome);
        let mut widths: Vec<f32> = self
            .tabs
            .iter()
            .map(|label| {
                let label_w = self.text_w(FontId::Chrome, label, track);
                (t(tokens::TAB_INSET) + label_w + t(tokens::SPACE_XS) + cc + t(tokens::SPACE_S))
                    .clamp(t(tokens::TAB_MIN), t(tokens::TAB_MAX))
            })
            .collect();
        // a narrow window or large text gives the wordmark's room to the tabs
        let wordmark = widths.iter().sum::<f32>() <= room(self.tabs_start_x(true));
        let start = self.tabs_start_x(wordmark);
        fit_widths(&mut widths, room(start));
        let mut tabs = Vec::with_capacity(widths.len());
        let mut x = start;
        for (i, &tab_w) in widths.iter().enumerate() {
            // below this the close target would eat the whole tab; drop it and
            // give the label the full width (middle-click still closes)
            let c = if tab_w >= cc * 2.5 { cc } else { 0.0 };
            let rect = (x.round(), 0.0, tab_w.round(), h);
            let close = ((x + tab_w - c - t(tokens::SPACE_S)).round(), ((h - c) / 2.0).round(), c, c);
            tabs.push((i, rect, close));
            x += tab_w;
        }
        let newtab_x = (x + t(tokens::SPACE_XS)).round();
        TabLayout {
            tabs,
            newtab: (newtab_x, 0.0, newtab_w, h),
            newtab_menu: (newtab_x + newtab_w, 0.0, chev_w, h),
            wordmark,
        }
    }

    /// the new-tab '+' button rect, so the profile menu can anchor under it
    pub fn newtab_rect(&self) -> (f32, f32, f32, f32) {
        self.tab_layout().newtab
    }

    pub(crate) fn a11y_chrome_layout(&self) -> A11yChromeLayout {
        let tabs = self.tab_layout();
        A11yChromeLayout {
            title_bar: (0.0, 0.0, self.config.width as f32, self.title_bar_h),
            tabs: tabs.tabs.iter().map(|&(index, rect, _)| (index, rect)).collect(),
            new_tab: tabs.newtab,
            new_tab_menu: tabs.newtab_menu,
            controls: self
                .control_rects()
                .into_iter()
                .map(|(hot, x0, x1)| (hot, (x0, 0.0, x1 - x0, self.title_bar_h)))
                .collect(),
        }
    }

    /// single-column geometry for the slide-in settings panel. body baselines
    /// are absolute and scroll-adjusted, so `build_settings` and `hit_test`
    /// share them; the body is clipped to [body_top, body_bottom] when drawn
    fn settings_geom(&self) -> SettingsGeom {
        let s = self.scale;
        let w = self.config.width as f32;
        let h = self.config.height as f32;
        let scroll = self.settings_scroll;

        let t = |pt| tokens::px(pt, s);
        let panel_w = (0.6 * w)
            .clamp(t(tokens::SETTINGS_MIN_W), t(tokens::SETTINGS_MAX_W))
            .min((w - t(tokens::SETTINGS_GUTTER)).max(t(tokens::SETTINGS_FLOOR_W)));
        let panel_top = self.title_bar_h;
        let panel_h = (h - self.title_bar_h - self.status_bar_h).max(1.0);
        let panel_x = (w - panel_w * self.settings_p).round();

        let pad = t(tokens::SPACE_XL);
        let content_x = panel_x + pad;
        let content_w = panel_w - pad * 2.0;
        let val_x = content_x + t(tokens::SETTINGS_LABEL_W);
        let bw = t(tokens::SPACE_2XL);
        let bh = t(tokens::CONTROL_H);
        let val_w = t(tokens::STEPPER_VALUE_W);
        let cluster = bw * 2.0 + val_w;

        let head_y = panel_top + t(tokens::SPACE_XL);
        let close_sz = t(tokens::CONTROL_H);
        let close_btn = (panel_x + panel_w - pad - close_sz, head_y - t(tokens::SPACE_XS), close_sz, close_sz);
        let body_top = panel_top + t(tokens::SPACE_2XL + tokens::SPACE_XL + tokens::SPACE_XS);
        let body_bottom = panel_top + panel_h - t(tokens::SPACE_M);

        // body laid out in local space (y from 0), converted to absolute below
        let row = t(tokens::SPACE_2XL + tokens::SPACE_S);
        let lh = t(tokens::SPACE_2XL);
        let sec_gap = t(tokens::SPACE_XL);
        let hdr_adv = t(tokens::SPACE_2XL);
        let chip_h = t(tokens::SPACE_2XL + tokens::SPACE_S);
        let key_row = t(tokens::SPACE_XL);
        // top headroom so the first row isn't clipped by the body scissor at
        // body_top — the browse button sits a few px above its label row
        let mut y = t(tokens::SPACE_S);
        // PLUGINS first so the marketplace is the first thing in the gear menu
        let sec_plugins = y;
        y += hdr_adv;
        let plugins_n = self.plugins_installed.len();
        let plugin_first_l = y;
        y += if plugins_n == 0 { row } else { row * plugins_n as f32 };
        y += sec_gap;
        let sec_app = y;
        y += hdr_adv;
        let font_l = y;
        y += row;
        let fontfam_l = y;
        y += row;
        let pad_l = y;
        y += row;
        let cursor_l = y;
        y += row;
        let blink_l = y;
        y += row;
        let opacity_l = y;
        y += row;
        let line_height_l = y;
        y += row;
        let boldbright_l = y;
        y += row;
        let mica_l = y;
        y += row;
        let ui_scale_l = y;
        y += row;
        let theme_label_l = y;
        y += lh;
        let theme_chip_l = y;
        // two rows of four chips
        y += (chip_h + t(tokens::SPACE_S)) * 2.0 + t(tokens::SPACE_2XS);
        y += sec_gap;
        let sec_beh = y;
        y += hdr_adv;
        let scrollback_l = y;
        y += row;
        let copysel_l = y;
        y += row;
        y += sec_gap;
        let sec_shell = y;
        y += hdr_adv;
        let shell_l = y;
        y += row;
        let profile_l = y;
        y += row;
        let close_l = y;
        y += row;
        let backend_l = y;
        y += row;
        y += sec_gap;
        let sec_keys = y;
        y += hdr_adv;
        let keys_hint_l = y;
        y += key_row;
        let keys_start_l = y;
        y += row * self.key_rows.len() as f32;
        y += sec_gap;
        let sec_about = y;
        y += hdr_adv;
        let about_start_l = y;
        y += t(tokens::CONTROL_H) * 3.0;
        let content_h = y + t(tokens::SPACE_M);

        let ay = |yl: f32| body_top - scroll + yl;
        let stepper = |x: f32, yl: f32| {
            let yb = ay(yl);
            ((x, yb, bw, bh), (x + bw + val_w, yb, bw, bh))
        };
        let (font_dec, font_inc) = stepper(val_x, font_l);
        let (pad_dec, pad_inc) = stepper(val_x, pad_l);
        let (op_dec, op_inc) = stepper(val_x, opacity_l);
        let (lh_dec, lh_inc) = stepper(val_x, line_height_l);
        let (ui_dec, ui_inc) = stepper(val_x, ui_scale_l);
        let (sb_dec, sb_inc) = stepper(val_x, scrollback_l);
        // font names run long; this field gets more room than the steppers
        let fontfam_btn = (val_x, ay(fontfam_l), (cluster * 1.6).round(), bh);
        let cursor_btn = (val_x, ay(cursor_l), cluster, bh);
        let blink_btn = (val_x, ay(blink_l), cluster, bh);
        let boldbright_btn = (val_x, ay(boldbright_l), cluster, bh);
        let mica_btn = (val_x, ay(mica_l), cluster, bh);
        let copysel_btn = (val_x, ay(copysel_l), cluster, bh);
        let shell_btn = (val_x, ay(shell_l), cluster, bh);
        let profile_btn = (val_x, ay(profile_l), cluster, bh);
        let close_action_btn = (val_x, ay(close_l), cluster, bh);
        let backend_btn = (val_x, ay(backend_l), cluster, bh);
        // "browse" store button right-aligned in the PLUGINS header row
        let plugins_btn = (content_x + content_w - cluster, ay(sec_plugins) - t(tokens::SPACE_XS), cluster, bh);
        // one row per installed plugin: (name, enabled, toggle rect, row baseline)
        let plugin_rows: Vec<(String, bool, Rect, f32)> = self
            .plugins_installed
            .iter()
            .enumerate()
            .map(|(i, (name, on))| {
                let ry = ay(plugin_first_l + i as f32 * row);
                (name.clone(), *on, (val_x, ry, cluster, bh), ry)
            })
            .collect();

        let chip_gap = t(tokens::SPACE_S);
        let chip_w = ((content_w - chip_gap * 3.0) / 4.0).floor();
        let mut theme_chips = [(0.0f32, 0.0f32, 0.0f32, 0.0f32); ThemeId::ALL.len() + 1];
        for (i, chip) in theme_chips.iter_mut().enumerate() {
            let col = (i % 4) as f32;
            let row_i = (i / 4) as f32;
            *chip = (
                content_x + (chip_w + chip_gap) * col,
                ay(theme_chip_l) + (chip_h + chip_gap) * row_i,
                chip_w,
                chip_h,
            );
        }

        let mut controls = vec![
            (Hot::FontDec, font_dec),
            (Hot::FontInc, font_inc),
            (Hot::FontCycle, fontfam_btn),
            (Hot::PadDec, pad_dec),
            (Hot::PadInc, pad_inc),
            (Hot::OpacityDec, op_dec),
            (Hot::OpacityInc, op_inc),
            (Hot::LineHeightDec, lh_dec),
            (Hot::LineHeightInc, lh_inc),
            (Hot::UiScaleDec, ui_dec),
            (Hot::UiScaleInc, ui_inc),
            (Hot::BoldBright, boldbright_btn),
            (Hot::Mica, mica_btn),
            (Hot::CursorCycle, cursor_btn),
            (Hot::CursorBlink, blink_btn),
            (Hot::ScrollbackDec, sb_dec),
            (Hot::ScrollbackInc, sb_inc),
            (Hot::CopyOnSelect, copysel_btn),
            (Hot::ShellCycle, shell_btn),
            (Hot::LoadProfile, profile_btn),
            (Hot::CloseActionCycle, close_action_btn),
            (Hot::BackendCycle, backend_btn),
            (Hot::OpenPlugins, plugins_btn),
        ];
        for (i, (_, _, rect, _)) in plugin_rows.iter().enumerate() {
            controls.push((Hot::PluginToggle(i), *rect));
        }
        let key_btns: Vec<Rect> = (0..self.key_rows.len())
            .map(|i| (val_x, ay(keys_start_l + i as f32 * row), (cluster * 1.6).round(), bh))
            .collect();
        for (i, rect) in key_btns.iter().enumerate() {
            controls.push((Hot::KeyBind(i), *rect));
        }
        for (i, id) in ThemeId::ALL.into_iter().enumerate() {
            controls.push((Hot::ThemeSet(id), theme_chips[i]));
        }
        controls.push((Hot::ThemeAuto, theme_chips[ThemeId::ALL.len()]));

        SettingsGeom {
            panel_x,
            panel_w,
            panel_top,
            panel_h,
            body_top,
            body_bottom,
            content_h,
            content_x,
            content_w,
            bh,
            val_w,
            head_y,
            close_btn,
            fontfam_y: ay(fontfam_l),
            fontfam_btn,
            sec_app_y: ay(sec_app),
            sec_beh_y: ay(sec_beh),
            sec_shell_y: ay(sec_shell),
            sec_plugins_y: ay(sec_plugins),
            sec_keys_y: ay(sec_keys),
            sec_about_y: ay(sec_about),
            font_y: ay(font_l),
            pad_y: ay(pad_l),
            opacity_y: ay(opacity_l),
            line_height_y: ay(line_height_l),
            ui_scale_y: ay(ui_scale_l),
            boldbright_y: ay(boldbright_l),
            mica_y: ay(mica_l),
            cursor_y: ay(cursor_l),
            blink_y: ay(blink_l),
            theme_label_y: ay(theme_label_l),
            scrollback_y: ay(scrollback_l),
            copysel_y: ay(copysel_l),
            shell_y: ay(shell_l),
            profile_y: ay(profile_l),
            close_y: ay(close_l),
            backend_y: ay(backend_l),
            plugin_rows,
            keys_hint_y: ay(keys_hint_l),
            key_btns,
            about_start_y: ay(about_start_l),
            font_dec,
            font_inc,
            pad_dec,
            pad_inc,
            op_dec,
            op_inc,
            lh_dec,
            lh_inc,
            ui_dec,
            ui_inc,
            boldbright_btn,
            mica_btn,
            cursor_btn,
            blink_btn,
            theme_chips,
            sb_dec,
            sb_inc,
            copysel_btn,
            shell_btn,
            profile_btn,
            close_action_btn,
            backend_btn,
            plugins_btn,
            controls,
        }
    }

    pub fn hit_test(&self, x: f32, y: f32) -> Hit {
        // the open settings panel takes priority over the chrome beneath it
        if self.settings_open && self.settings_p > 0.99 {
            let g = self.settings_geom();
            if in_rect(x, y, g.close_btn) {
                return Hit::Button(Hot::PanelClose);
            }
            // body controls are only hittable within the scroll viewport
            if y >= g.body_top && y < g.body_bottom {
                for (hot, rect) in g.controls {
                    if in_rect(x, y, rect) {
                        return Hit::Button(hot);
                    }
                }
            }
        }

        let w = self.config.width as f32;
        let h = self.config.height as f32;

        // chrome buttons sit flush against the top/corner resize border, so they
        // must win over it — otherwise clicking the top-right X (or the top edge
        // of any control) grabs a resize handle instead of closing the window
        if y < self.title_bar_h {
            for (c, x0, x1) in self.control_rects() {
                if x >= x0 && x < x1 {
                    return Hit::Button(c);
                }
            }
            let tl = self.tab_layout();
            if in_rect(x, y, self.window_tabs_rect()) {
                return Hit::Button(Hot::WindowTabs);
            }
            if in_rect(x, y, tl.newtab) {
                return Hit::Button(Hot::NewTab);
            }
            if in_rect(x, y, tl.newtab_menu) {
                return Hit::Button(Hot::NewTabMenu);
            }
            for (i, rect, close) in &tl.tabs {
                if in_rect(x, y, *close) {
                    return Hit::Button(Hot::TabClose(*i));
                }
                if in_rect(x, y, *rect) {
                    return Hit::Button(Hot::Tab(*i));
                }
            }
        }

        let e = tokens::px(tokens::RESIZE_EDGE, self.scale).max(4.0);
        let left = x <= e;
        let right = x >= w - e;
        let top = y <= e;
        let bottom = y >= h - e;
        let dir = match (top, bottom, left, right) {
            (true, _, true, _) => Some(ResizeDirection::NorthWest),
            (true, _, _, true) => Some(ResizeDirection::NorthEast),
            (_, true, true, _) => Some(ResizeDirection::SouthWest),
            (_, true, _, true) => Some(ResizeDirection::SouthEast),
            (true, _, _, _) => Some(ResizeDirection::North),
            (_, true, _, _) => Some(ResizeDirection::South),
            (_, _, true, _) => Some(ResizeDirection::West),
            (_, _, _, true) => Some(ResizeDirection::East),
            _ => None,
        };
        if let Some(d) = dir {
            return Hit::Resize(d);
        }

        if y < self.title_bar_h {
            return Hit::TitleBar;
        }
        Hit::Content
    }

    /// a fresh atlas texture of `rows`; neither shelf keeps a cpu copy, so a
    /// kept texture takes the old one's glyphs with a gpu copy, submitted
    /// before this frame's patches are written over it
    fn replace_atlas_texture(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        old: &wgpu::Texture,
        dim: u32,
        rows: AtlasRows,
        keep: bool,
    ) -> wgpu::Texture {
        let fresh = atlas_texture(device, dim, rows);
        if keep {
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("atlas-grow"),
            });
            encoder.copy_texture_to_texture(
                old.as_image_copy(),
                fresh.as_image_copy(),
                wgpu::Extent3d {
                    width: dim,
                    height: old.height().min(fresh.height()),
                    depth_or_array_layers: 1,
                },
            );
            queue.submit([encoder.finish()]);
        }
        fresh
    }

    fn write_patches(queue: &wgpu::Queue, texture: &wgpu::Texture, patches: Vec<atlas::Patch>, bpp: u32) {
        for patch in atlas::join_shelf_runs(patches, bpp as usize) {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x: patch.x, y: patch.y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                &patch.pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(patch.w * bpp),
                    rows_per_image: Some(patch.h),
                },
                wgpu::Extent3d { width: patch.w, height: patch.h, depth_or_array_layers: 1 },
            );
        }
    }

    /// true when a texture was replaced, so uvs may point at other pixels than before
    fn upload_atlas(&mut self) -> bool {
        let dim = self.atlas.dim;
        // A short strip covers the first emoji without a texture swap.
        // Grow vertically as needed; a repack can release unused rows.
        let mono_rows = self.atlas.mono_texture_rows();
        let color_rows = self.atlas.color_texture_rows();
        let reset_mono = std::mem::take(&mut self.atlas.mono_reset);
        let reset_color = std::mem::take(&mut self.atlas.color_reset);
        let same_dim = dim == self.atlas_gpu_dim;
        let resize_mono = !same_dim || mono_rows != self.atlas_texture.height() || reset_mono;
        let resize_color = !same_dim || color_rows != self.color_texture.height() || reset_color;
        if resize_mono || resize_color {
            if resize_mono {
                let (device, queue) = (&self.device, &self.queue);
                let keep = same_dim && !reset_mono;
                self.atlas_texture =
                    Self::replace_atlas_texture(device, queue, &self.atlas_texture, dim, AtlasRows::Mono(mono_rows), keep);
            }
            if resize_color {
                let (device, queue) = (&self.device, &self.queue);
                let keep = same_dim && !reset_color;
                self.color_texture =
                    Self::replace_atlas_texture(device, queue, &self.color_texture, dim, AtlasRows::Color(color_rows), keep);
            }
            self.atlas_gpu_dim = dim;
            // The screen uniform also carries the two shelf scales.
            self.uploaded_screen = None;
            self.atlas_bind_group = make_atlas_bind_group(
                &self.device,
                &self.atlas_texture,
                &self.color_texture,
                &self.sampler,
                &self.icon_view,
                &self.icon_sampler,
                &self.color_sampler,
            );
        }
        Self::write_patches(&self.queue, &self.atlas_texture, std::mem::take(&mut self.atlas.mono_pending), 1);
        Self::write_patches(&self.queue, &self.color_texture, std::mem::take(&mut self.atlas.color_pending), 4);
        resize_mono || resize_color
    }

    fn push_rect(out: &mut Vec<Instance>, x: f32, y: f32, w: f32, h: f32, rgb: Rgb, alpha: f32) {
        let lin = rgb.to_linear_f32();
        out.push(Instance {
            pos: [x, y],
            size: [w, h],
            uv_min: [0.0, 0.0],
            uv_max: [0.0, 0.0],
            color: [lin[0], lin[1], lin[2], alpha],
            kind: 0,
            shape: [0.0; 3],
        });
    }

    // a flat geometry helper like push_rect; a struct would only add noise
    #[allow(clippy::too_many_arguments)]
    fn push_round(out: &mut Vec<Instance>, x: f32, y: f32, w: f32, h: f32, r: f32, rgb: Rgb, alpha: f32) {
        Self::push_shape(out, (x, y, w, h), [r, 0.0, 0.0], rgb, alpha);
    }

    /// rounded outline `t` px wide, drawn inside the rect
    #[allow(clippy::too_many_arguments)]
    fn push_ring(out: &mut Vec<Instance>, rect: Rect, r: f32, t: f32, rgb: Rgb, alpha: f32) {
        Self::push_shape(out, rect, [r, 0.0, t], rgb, alpha);
    }

    /// soft shadow under a rounded rect: the rect dropped by `dy` and blurred
    /// over `blur` px on every side
    #[allow(clippy::too_many_arguments)]
    fn push_shadow(out: &mut Vec<Instance>, rect: Rect, r: f32, blur: f32, dy: f32, rgb: Rgb, alpha: f32) {
        let (x, y, w, h) = rect;
        let blur = blur.max(0.5);
        Self::push_shape(out, (x - blur, y + dy - blur, w + blur * 2.0, h + blur * 2.0), [r, blur, 0.0], rgb, alpha);
    }

    fn push_shape(out: &mut Vec<Instance>, rect: Rect, shape: [f32; 3], rgb: Rgb, alpha: f32) {
        let (x, y, w, h) = rect;
        let lin = rgb.to_linear_f32();
        out.push(Instance {
            pos: [x, y],
            size: [w, h],
            uv_min: [0.0, 0.0],
            uv_max: [w, h],
            color: [lin[0], lin[1], lin[2], alpha],
            kind: 4,
            shape,
        });
    }

    /// a chrome icon centered in `rect`, `size` px square
    #[allow(clippy::too_many_arguments)]
    fn draw_icon(atlas: &mut GlyphAtlas, out: &mut Vec<Instance>, icon: Icon, rect: Rect, size: f32, stroke: f32, rgb: Rgb, alpha: f32) {
        let size = size.round().max(1.0);
        let Some(g) = atlas.get_icon(icon, size as u32, stroke) else {
            return;
        };
        let (x, y, w, h) = rect;
        let lin = rgb.to_linear_f32();
        out.push(Instance {
            pos: [(x + (w - size) / 2.0).round(), (y + (h - size) / 2.0).round()],
            size: [g.width, g.height],
            uv_min: g.uv_min,
            uv_max: g.uv_max,
            color: [lin[0], lin[1], lin[2], alpha],
            kind: 1,
            shape: [0.0; 3],
        });
    }

    /// draw the full-color app-icon badge (kind 2) at (x,y), size x size px;
    /// `alpha` fades it for the startup reveal
    fn push_icon(out: &mut Vec<Instance>, x: f32, y: f32, size: f32, alpha: f32) {
        out.push(Instance {
            pos: [x, y],
            size: [size, size],
            uv_min: [0.0, 0.0],
            uv_max: [1.0, 1.0],
            color: [1.0, 1.0, 1.0, alpha],
            kind: 2,
            shape: [0.0; 3],
        });
    }

    /// vertical gradient inside a rounded rect: `top` at band.0 easing to
    /// `bottom` at band.1, in rows local to the rect, and only those rows are
    /// covered. a (0, 0) band spans the whole height
    #[allow(clippy::too_many_arguments)]
    fn push_grad(out: &mut Vec<Instance>, rect: Rect, r: f32, band: (f32, f32), top: Rgb, ta: f32, bottom: Rgb, ba: f32) {
        let (x, y, w, h) = rect;
        let t = top.to_linear_f32();
        let b = bottom.to_linear_f32();
        out.push(Instance {
            pos: [x, y],
            size: [w, h],
            uv_min: [b[0], b[1]],
            uv_max: [b[2], ba],
            color: [t[0], t[1], t[2], ta],
            kind: 5,
            shape: [r, band.0, band.1],
        });
    }

    /// a gel: four stops split at the 49/50 seam, the aqua look's signature
    fn push_gel(out: &mut Vec<Instance>, rect: Rect, r: f32, c: [Rgb; 4], alpha: f32) {
        let seam = (rect.3 * 0.5).round();
        Self::push_grad(out, rect, r, (0.0, seam), c[0], alpha, c[1], alpha);
        Self::push_grad(out, rect, r, (seam, rect.3), c[2], alpha, c[3], alpha);
    }

    /// a gel button face: the split body, a lit top edge, the soft gloss over
    /// the upper half and a dark outline. `pressed` sinks it into the surface
    #[allow(clippy::too_many_arguments)]
    fn push_button(skin: &Skin, out: &mut Vec<Instance>, rect: Rect, r: f32, hair: f32, default: bool, pressed: bool, alpha: f32) {
        let stops = match (default, pressed) {
            (true, false) => skin.accent_gel,
            (true, true) => skin.accent_pressed,
            (false, false) => skin.gel,
            (false, true) => skin.gel_pressed,
        };
        let edge = if default { skin.accent_edge } else { skin.gel_edge };
        let white = Rgb::new(255, 255, 255);
        Self::push_gel(out, rect, r, stops, alpha);
        if skin.gloss && pressed {
            Self::push_grad(out, rect, r, (0.0, (hair * 3.0).round()), Rgb::new(0, 0, 0), 0.55 * alpha, Rgb::new(0, 0, 0), 0.0);
        } else if skin.gloss {
            let lift = if default { 0.32 } else { 0.2 };
            Self::push_grad(out, rect, r, (0.0, (rect.3 * 0.52).round()), white, lift * alpha, white, 0.04 * alpha);
            let lip = if default { 0.55 } else { 0.22 };
            Self::push_grad(out, rect, r, (hair, hair * 2.0), white, lip * alpha, white, lip * alpha);
        }
        Self::push_ring(out, rect, r, hair, edge, alpha);
    }

    /// an inset field: a dark well with a shadowed top edge and a lit bottom
    /// lip; focus swaps the outline for aqua and adds a soft glow
    /// returns the ink for text typed into it. light themes get a white well
    fn push_well(&self, out: &mut Vec<Instance>, rect: Rect, r: f32, focused: bool) -> Rgb {
        let hair = self.scale.max(1.0);
        let s = &self.skin;
        if !s.gloss {
            Self::push_shape(out, rect, [r, 0.0, 0.0], s.well, 1.0);
            let (ring, w) = if focused { (s.focus, (hair * 2.0).round()) } else { (s.gel_edge, hair) };
            Self::push_ring(out, rect, r, w, ring, 1.0);
            return s.well_text;
        }
        let black = Rgb::new(0, 0, 0);
        let light = self.light();
        if focused {
            let g = hair * 3.0;
            let glow = (rect.0 - g, rect.1 - g, rect.2 + g * 2.0, rect.3 + g * 2.0);
            Self::push_ring(out, glow, r + g, g, Rgb::new(75, 135, 225), 0.45);
        }
        let (lip, edge, fill, shade) = if light {
            (Rgb::new(255, 255, 255), Rgb::new(0x8c, 0x8c, 0x8c), Rgb::new(255, 255, 255), 0.18)
        } else {
            (Rgb::new(0x3a, 0x3a, 0x3a), black, s.well, 0.8)
        };
        Self::push_shape(out, rect, [r, 0.0, 0.0], lip, 1.0);
        let face = (rect.0, rect.1, rect.2, rect.3 - hair);
        Self::push_shape(out, face, [r, 0.0, 0.0], edge, 1.0);
        let inner = (rect.0 + hair, rect.1 + hair, rect.2 - hair * 2.0, rect.3 - hair * 2.0);
        Self::push_shape(out, inner, [(r - hair).max(0.0), 0.0, 0.0], fill, 1.0);
        Self::push_grad(out, inner, (r - hair).max(0.0), (0.0, (hair * 2.0).round()), black, shade, black, 0.0);
        if focused {
            Self::push_ring(out, rect, r, hair, s.accent, 1.0);
        }
        if light { Rgb::new(0x1c, 0x1c, 0x1c) } else { s.well_text }
    }

    /// 1px outline around a rect
    fn stroke_rect(out: &mut Vec<Instance>, r: (f32, f32, f32, f32), t: f32, c: Rgb) {
        Self::stroke_rect_a(out, r, t, c, 1.0);
    }

    /// outline around a rect at a given opacity
    fn stroke_rect_a(out: &mut Vec<Instance>, r: (f32, f32, f32, f32), t: f32, c: Rgb, a: f32) {
        let (x, y, w, h) = r;
        Self::push_rect(out, x, y, w, t, c, a);
        Self::push_rect(out, x, y + h - t, w, t, c, a);
        Self::push_rect(out, x, y, t, h, c, a);
        Self::push_rect(out, x + w - t, y, t, h, c, a);
    }

    /// procedurally render a box-drawing / block char filling the exact cell so
    /// it tiles seamlessly with neighbours. returns false if `c` isn't one we draw
    fn draw_box(out: &mut Vec<Instance>, x: f32, y: f32, w: f32, h: f32, c: char, col: Rgb) -> bool {
        // strokes toward (left, right, up, down): 0 none, 1 light, 2 heavy, 3 double
        let (l, r, u, d): (u8, u8, u8, u8) = match c {
            '\u{2500}' => (1, 1, 0, 0),
            '\u{2501}' => (2, 2, 0, 0),
            '\u{2502}' => (0, 0, 1, 1),
            '\u{2503}' => (0, 0, 2, 2),
            // the rounded corners ╭╮╰╯ (U+256D-2570) are deliberately NOT here:
            // this procedural path can only draw square rects, so they fall
            // through to the atlas where boxdraw's quarter-arc coverage keeps
            // them round while still filling the exact cell
            '\u{250C}' => (0, 1, 0, 1),
            '\u{2510}' => (1, 0, 0, 1),
            '\u{2514}' => (0, 1, 1, 0),
            '\u{2518}' => (1, 0, 1, 0),
            '\u{251C}' => (0, 1, 1, 1),
            '\u{2524}' => (1, 0, 1, 1),
            '\u{252C}' => (1, 1, 0, 1),
            '\u{2534}' => (1, 1, 1, 0),
            '\u{253C}' => (1, 1, 1, 1),
            '\u{2550}' => (3, 3, 0, 0),
            '\u{2551}' => (0, 0, 3, 3),
            '\u{2554}' => (0, 3, 0, 3),
            '\u{2557}' => (3, 0, 0, 3),
            '\u{255A}' => (0, 3, 3, 0),
            '\u{255D}' => (3, 0, 3, 0),
            '\u{2560}' => (0, 3, 3, 3),
            '\u{2563}' => (3, 0, 3, 3),
            '\u{2566}' => (3, 3, 0, 3),
            '\u{2569}' => (3, 3, 3, 0),
            '\u{256C}' => (3, 3, 3, 3),
            _ => return Self::draw_block(out, x, y, w, h, c, col),
        };
        let thin = (h * 0.07).round().max(1.0);
        let mx = x + w / 2.0;
        let my = y + h / 2.0;
        let gap = thin + 1.0;
        // spans stay exact (x..mx..x+w, y..my..y+h) so adjacent cells join cleanly
        let hbar = |out: &mut Vec<Instance>, xa: f32, xb: f32, wt: u8| match wt {
            1 => Self::push_rect(out, xa, my - thin / 2.0, xb - xa, thin, col, 1.0),
            2 => Self::push_rect(out, xa, my - thin, xb - xa, thin * 2.0, col, 1.0),
            3 => {
                Self::push_rect(out, xa, my - gap - thin / 2.0, xb - xa, thin, col, 1.0);
                Self::push_rect(out, xa, my + gap - thin / 2.0, xb - xa, thin, col, 1.0);
            }
            _ => {}
        };
        let vbar = |out: &mut Vec<Instance>, ya: f32, yb: f32, wt: u8| match wt {
            1 => Self::push_rect(out, mx - thin / 2.0, ya, thin, yb - ya, col, 1.0),
            2 => Self::push_rect(out, mx - thin, ya, thin * 2.0, yb - ya, col, 1.0),
            3 => {
                Self::push_rect(out, mx - gap - thin / 2.0, ya, thin, yb - ya, col, 1.0);
                Self::push_rect(out, mx + gap - thin / 2.0, ya, thin, yb - ya, col, 1.0);
            }
            _ => {}
        };
        if l > 0 {
            hbar(out, x, mx, l);
        }
        if r > 0 {
            hbar(out, mx, x + w, r);
        }
        if u > 0 {
            vbar(out, y, my, u);
        }
        if d > 0 {
            vbar(out, my, y + h, d);
        }
        true
    }

    /// block elements (U+2580..U+259F): full/half/eighth blocks + shade fills
    fn draw_block(out: &mut Vec<Instance>, x: f32, y: f32, w: f32, h: f32, c: char, col: Rgb) -> bool {
        match c {
            '\u{2588}' => Self::push_rect(out, x, y, w, h, col, 1.0),
            '\u{2580}' => Self::push_rect(out, x, y, w, h / 2.0, col, 1.0), // upper half
            '\u{2584}' => Self::push_rect(out, x, y + h / 2.0, w, h / 2.0, col, 1.0), // lower half
            '\u{258C}' => Self::push_rect(out, x, y, w / 2.0, h, col, 1.0), // left half
            '\u{2590}' => Self::push_rect(out, x + w / 2.0, y, w / 2.0, h, col, 1.0), // right half
            '\u{2591}' => Self::push_rect(out, x, y, w, h, col, 0.25),
            '\u{2592}' => Self::push_rect(out, x, y, w, h, col, 0.5),
            '\u{2593}' => Self::push_rect(out, x, y, w, h, col, 0.75),
            // lower eighths ▁..▇
            '\u{2581}'..='\u{2587}' => {
                let frac = (c as u32 - 0x2580) as f32 / 8.0;
                let bh = h * frac;
                Self::push_rect(out, x, y + h - bh, w, bh, col, 1.0);
            }
            // left eighths ▉..▏ (▌ handled above as left half)
            '\u{2589}'..='\u{258F}' => {
                let frac = (8 - (c as u32 - 0x2588)) as f32 / 8.0;
                Self::push_rect(out, x, y, w * frac, h, col, 1.0);
            }
            '\u{2594}' => Self::push_rect(out, x, y, w, h / 8.0, col, 1.0), // upper eighth
            '\u{2595}' => Self::push_rect(out, x + w * 7.0 / 8.0, y, w / 8.0, h, col, 1.0), // right eighth
            // quadrant blocks (▖▗▘▙▚▛▜▝▞▟): 2x2 sub-cell fills, so low-res block
            // art and mosaic logos tile solid instead of leaving gaps
            '\u{2596}'..='\u{259F}' => {
                let (hw, hh) = (w / 2.0, h / 2.0);
                // bits: 1=upper-left 2=upper-right 4=lower-left 8=lower-right
                let mask: u8 = match c {
                    '\u{2598}' => 0b0001,
                    '\u{259D}' => 0b0010,
                    '\u{2596}' => 0b0100,
                    '\u{2597}' => 0b1000,
                    '\u{2599}' => 0b1101,
                    '\u{259A}' => 0b1001,
                    '\u{259B}' => 0b0111,
                    '\u{259C}' => 0b1011,
                    '\u{259E}' => 0b0110,
                    '\u{259F}' => 0b1110,
                    _ => 0,
                };
                if mask & 1 != 0 { Self::push_rect(out, x, y, hw, hh, col, 1.0); }
                if mask & 2 != 0 { Self::push_rect(out, x + hw, y, hw, hh, col, 1.0); }
                if mask & 4 != 0 { Self::push_rect(out, x, y + hh, hw, hh, col, 1.0); }
                if mask & 8 != 0 { Self::push_rect(out, x + hw, y + hh, hw, hh, col, 1.0); }
            }
            _ => return false,
        }
        true
    }

    /// emit one z-layer of a pane's kitty placements as color-atlas quads,
    /// anchored to their absolute lines so they scroll with the text. `under`
    /// selects the z < 0 layer (drawn before any cell content); placements
    /// stack by z within the layer, arrival order breaking ties
    #[allow(clippy::too_many_arguments)]
    fn push_image_placements(
        atlas: &mut GlyphAtlas,
        out: &mut Vec<Instance>,
        term: &Terminal,
        ox: f32,
        oy: f32,
        cell_w: f32,
        cell_h: f32,
        under: bool,
    ) {
        let grid = &term.grid;
        let content_h = grid.rows as f32 * cell_h;
        let mut layer: Vec<&crate::grid::Placement> =
            grid.placements().iter().filter(|p| (p.z < 0) == under).collect();
        layer.sort_by_key(|p| p.z);
        for p in layer {
            let Some(img) = term.images.get(p.image_id) else {
                continue;
            };
            // Reject offscreen placements before they can allocate color
            // storage or spend the frame's repack on an invisible image.
            let (iw, ih) = (img.width as f32, img.height as f32);
            // a client-requested cell box (kitty c=/r=) scales the image; one
            // axis alone keeps the aspect ratio, per the protocol
            let (disp_w, disp_h) = match (p.cols, p.rows) {
                (0, 0) => (iw, ih),
                (c, 0) => {
                    let w = c as f32 * cell_w;
                    (w, w * ih / iw.max(1.0))
                }
                (0, r) => {
                    let h = r as f32 * cell_h;
                    (h * iw / ih.max(1.0), h)
                }
                (c, r) => (c as f32 * cell_w, r as f32 * cell_h),
            };
            // crop the quad to the pane's visible rows so an image taller than the
            // remaining space doesn't bleed into a sibling pane or the status bar,
            // and a placement scrolled partly above the top shows its lower rows
            let top_y = grid.screen_row_signed(p.abs_line) as f32 * cell_h;
            let Some((vis_top, vis_h, uf0, uf1)) = clip_image_v(top_y, disp_h, content_h) else {
                continue;
            };
            let Some(g) = atlas.get_image(img.key, &img.rgba, img.width, img.height) else {
                continue;
            };
            let uspan = g.uv_max[1] - g.uv_min[1];
            out.push(Instance {
                pos: [ox + p.col as f32 * cell_w, oy + vis_top],
                size: [disp_w, vis_h],
                uv_min: [g.uv_min[0], g.uv_min[1] + uspan * uf0],
                uv_max: [g.uv_max[0], g.uv_min[1] + uspan * uf1],
                color: [0.0, 0.0, 0.0, 1.0],
                kind: 3,
                shape: [0.0; 3],
            });
        }
    }

    /// paint the (row, col) cell tile of an image's virtual (U=1) placement:
    /// the image aspect-fits inside the placement's cell box, centered, and a
    /// placeholder cell shows its intersection with the fitted rect
    #[allow(clippy::too_many_arguments)]
    fn push_placeholder_tile(
        atlas: &mut GlyphAtlas,
        out: &mut Vec<Instance>,
        term: &Terminal,
        image_id: u32,
        row: u16,
        col: u16,
        x: f32,
        y: f32,
        cell_w: f32,
        cell_h: f32,
    ) {
        let Some((vc, vr)) = term.grid.virtual_placement(image_id) else {
            return;
        };
        let Some(img) = term.images.get(image_id) else {
            return;
        };
        let (iw, ih) = (img.width as f32, img.height as f32);
        // U=1 wants c=/r=; a zero axis falls back to the image's natural cell size
        let vc = if vc > 0 { vc as f32 } else { (iw / cell_w).ceil().max(1.0) };
        let vr = if vr > 0 { vr as f32 } else { (ih / cell_h).ceil().max(1.0) };
        let (row, col) = (row as f32, col as f32);
        if row >= vr || col >= vc {
            return;
        }
        let (bw, bh) = (vc * cell_w, vr * cell_h);
        let scale = (bw / iw.max(1.0)).min(bh / ih.max(1.0));
        let (fw, fh) = (iw * scale, ih * scale);
        let (fx, fy) = ((bw - fw) / 2.0, (bh - fh) / 2.0);
        // this cell's rect in box coordinates, clipped to the fitted image
        let (cx0, cy0) = (col * cell_w, row * cell_h);
        let ix0 = cx0.max(fx);
        let iy0 = cy0.max(fy);
        let ix1 = (cx0 + cell_w).min(fx + fw);
        let iy1 = (cy0 + cell_h).min(fy + fh);
        if ix1 <= ix0 || iy1 <= iy0 {
            return;
        }
        let Some(g) = atlas.get_image(img.key, &img.rgba, img.width, img.height) else {
            return;
        };
        let (us, vs) = (g.uv_max[0] - g.uv_min[0], g.uv_max[1] - g.uv_min[1]);
        out.push(Instance {
            pos: [x + ix0 - cx0, y + iy0 - cy0],
            size: [ix1 - ix0, iy1 - iy0],
            uv_min: [g.uv_min[0] + us * (ix0 - fx) / fw, g.uv_min[1] + vs * (iy0 - fy) / fh],
            uv_max: [g.uv_min[0] + us * (ix1 - fx) / fw, g.uv_min[1] + vs * (iy1 - fy) / fh],
            color: [0.0, 0.0, 0.0, 1.0],
            kind: 3,
            shape: [0.0; 3],
        });
    }

    /// draw one terminal grid at a pixel origin
    #[allow(clippy::too_many_arguments)]
    fn draw_grid(
        atlas: &mut GlyphAtlas,
        palette: &Palette,
        out: &mut Vec<Instance>,
        term: &Terminal,
        ox: f32,
        oy: f32,
        focused: bool,
        blink_on: f32,
        blink_phase: f32,
        beam_w: f32,
        style: CursorShape,
        sel: Option<SelSpan>,
        link: Option<(usize, usize, usize)>,
        matches: &[(usize, usize, usize, bool)],
        bold_as_bright: bool,
        min_contrast: f32,
        ligatures: bool,
    ) {
        let sel_col = palette.sel;
        let m = atlas.metrics(FontId::Content);
        // whole-pixel baseline so glyph rasters land on the same subpixel
        // phase in every row
        let (cell_w, cell_h, ascent, em_px) = (m.cell_w, m.cell_h, m.ascent.round(), m.px);
        let grid = &term.grid;
        let scrolled = grid.view_offset > 0;
        let cur = grid.cursor;
        let show_cursor = cur.visible && !scrolled;
        let (crow, ccol) = (cur.row, cur.col.min(grid.cols.saturating_sub(1)));
        let sel_norm = sel.map(|(a, b, block)| if a <= b { (a, b, block) } else { (b, a, block) });

        // kitty placements with z < 0 draw beneath everything the cells paint,
        // so the image shows wherever a cell has no ink or colored background
        Self::push_image_placements(atlas, out, term, ox, oy, cell_w, cell_h, true);

        for r in 0..grid.rows {
            let line = grid.line_at(r);
            if let Some(bg) = line.erased_bg() && line.len() >= grid.cols {
                if !matches!(bg, Color::DefaultBg) {
                    let color = palette.resolve_bg(bg);
                    if color != palette.bg {
                        Self::push_rect(out, ox, oy + r as f32 * cell_h, grid.cols as f32 * cell_w, cell_h, color, 1.0);
                    }
                }
                continue;
            }
            // Ordinary rows have no background quads. Inverse cells can
            // paint their foreground as a background even on a plain row.
            let cells = &line[..line.len().min(grid.cols)];
            if cells.iter().all(|cell| matches!(cell.bg, Color::DefaultBg) && !cell.attrs.inverse()) {
                continue;
            }
            let mut run_start = 0usize;
            let mut run_bg = None;
            for c in 0..=grid.cols {
                let bg = if c == grid.cols {
                    None
                } else {
                    let cell = line.get(c).copied().unwrap_or_default();
                    if cell.attrs.hidden() {
                        None
                    } else {
                        let color = if cell.attrs.inverse() { cell.fg } else { cell.bg };
                        let color = palette.resolve_bg(color);
                        (color != palette.bg).then_some(color)
                    }
                };
                if bg == run_bg {
                    continue;
                }
                if let Some(color) = run_bg {
                    Self::push_rect(
                        out,
                        ox + run_start as f32 * cell_w,
                        oy + r as f32 * cell_h,
                        (c - run_start) as f32 * cell_w,
                        cell_h,
                        color,
                        1.0,
                    );
                }
                run_start = c;
                run_bg = bg;
            }
        }

        for &(row, start, len, current) in matches {
            if row >= grid.rows {
                continue;
            }
            let line = grid.line_at(row);
            let end = start.saturating_add(len).min(grid.cols);
            let (color, alpha) =
                if current { (palette.cursor, 0.75) } else { (palette.sel, 0.45) };
            let mut col = start.min(end);
            while col < end {
                while col < end
                    && line.get(col).is_some_and(|cell| cell.attrs.hidden())
                {
                    col += 1;
                }
                let visible_start = col;
                while col < end
                    && !line.get(col).is_some_and(|cell| cell.attrs.hidden())
                {
                    col += 1;
                }
                if visible_start < col {
                    Self::push_rect(
                        out,
                        ox + visible_start as f32 * cell_w,
                        oy + row as f32 * cell_h,
                        (col - visible_start) as f32 * cell_w,
                        cell_h,
                        color,
                        alpha,
                    );
                }
            }
        }

        // the placeholder cell drawn immediately to the left, for kitty's
        // omitted-diacritic inheritance; the `at` column guards against gaps
        struct PhPrev {
            fg: crate::color::Color,
            ul: crate::color::Color,
            row: u16,
            col: u16,
            msb: u16,
            at: usize,
        }
        let mut run_buf = String::new();
        for r in 0..grid.rows {
            let line = grid.line_at(r);
            // hold a ligature strip until its cells have painted selection
            let mut liga_until = 0usize;
            let mut liga_strip: Option<Instance> = None;
            let mut ph_prev: Option<PhPrev> = None;
            // The hovered URL still needs its underline. Selection can
            // cover all trailing blank cells in one pass after the ink.
            let selected_row = sel_norm.filter(|(s, e, _)| r >= s.0 && r <= e.0);
            let end = if link.is_some_and(|(lr, _, _)| r == lr) {
                grid.cols
            } else if line.erased_bg().is_some() {
                if show_cursor && r == crow { (ccol + 1).min(grid.cols) } else { 0 }
            } else {
                let cells = &line[..line.len().min(grid.cols)];
                let ink = cells
                    .iter()
                    .rposition(|cell| {
                        !matches!(cell.c, ' ' | '\0')
                            || cell.attrs.underline() != crate::grid::UnderlineStyle::None
                            || cell.attrs.strike()
                            || cell.attrs.overline()
                            || (selected_row.is_some() && cell.attrs.hidden())
                    })
                    .map_or(0, |col| col + 1);
                if show_cursor && r == crow { ink.max((ccol + 1).min(grid.cols)) } else { ink }
            };
            for c in 0..end {
                let cell = line.get(c).copied().unwrap_or_default();
                if cell.attrs.hidden() {
                    continue;
                }
                let (mut fg_c, mut bg_c) = (cell.fg, cell.bg);
                if cell.attrs.inverse() {
                    std::mem::swap(&mut fg_c, &mut bg_c);
                }
                let fg_c = Palette::bold_bright(fg_c, cell.attrs.bold(), bold_as_bright);
                let mut fg = palette.resolve_fg(fg_c);
                let bg = palette.resolve_bg(bg_c);
                if cell.attrs.dim() {
                    // 2/3 in sRGB ≈ 0.42 linear — reads as dim but stays
                    // legible; a straight half was ~0.2 linear, near-invisible
                    fg = Rgb::new(
                        (fg.r as u16 * 2 / 3) as u8,
                        (fg.g as u16 * 2 / 3) as u8,
                        (fg.b as u16 * 2 / 3) as u8,
                    );
                }
                let selected = sel_norm
                    .map(|(s, e, block)| {
                        if block {
                            // rectangle: rows and cols span independently
                            r >= s.0
                                && r <= e.0
                                && c >= s.1.min(e.1)
                                && c <= s.1.max(e.1)
                        } else {
                            (r, c) >= s && (r, c) <= e
                        }
                    })
                    .unwrap_or(false);
                // accessibility floor last, so it also rescues dimmed text; a
                // selected cell is read against the selection over it
                if min_contrast > 1.0 {
                    fg = crate::color::apply_min_contrast(fg, if selected { sel_col } else { bg }, min_contrast);
                }
                // blinking cells hide their glyph + decorations on the off phase
                let blink_hidden = cell.attrs.blink() && blink_on < 0.5;

                let x = ox + c as f32 * cell_w;
                let y = oy + r as f32 * cell_h;
                let is_cursor = show_cursor && r == crow && c == ccol;

                if selected {
                    Self::push_rect(out, x, y, cell_w, cell_h, sel_col, 0.9);
                }
                if is_cursor {
                    // DECSCUSR's steady variants force a solid cursor; its
                    // blinking variants follow the clock even when the
                    // configured default is steady
                    let cur_on = match cur.shape_blink {
                        Some(true) => blink_phase,
                        Some(false) => 1.0,
                        None => blink_on,
                    };
                    let alpha = if focused { cur_on } else { 0.4 };
                    // an app's DECSCUSR shape overrides the configured default
                    let shape = if cur.shape_set { cur.shape } else { style };
                    if alpha > 0.0 {
                        match shape {
                            CursorShape::Bar => {
                                Self::push_rect(out, x, y, beam_w, cell_h, palette.cursor, alpha);
                            }
                            CursorShape::Underline => {
                                let t = beam_w.max(2.0);
                                Self::push_rect(out, x, y + cell_h - t, cell_w, t, palette.cursor, alpha);
                            }
                            CursorShape::Block => {
                                // cover both halves when sitting on a wide glyph
                                let cw = if line.get(c + 1).map(|n| n.c == '\0').unwrap_or(false) {
                                    cell_w * 2.0
                                } else {
                                    cell_w
                                };
                                if focused {
                                    Self::push_rect(out, x, y, cw, cell_h, palette.cursor, alpha);
                                    fg = fg.lerp(palette.bg, alpha);
                                } else {
                                    // an unfocused pane shows a hollow block so
                                    // the glyph under it stays readable
                                    let t = beam_w.max(1.0);
                                    Self::stroke_rect(out, (x, y, cw, cell_h), t, palette.cursor);
                                }
                            }
                        }
                    }
                }
                // underline a hovered (ctrl) url so it reads as clickable
                if link.map(|(lr, a, b)| r == lr && c >= a && c < b).unwrap_or(false) {
                    let t = (cell_h * 0.06).max(1.0);
                    Self::push_rect(out, x, y + cell_h - t, cell_w, t, palette.cursor, 1.0);
                }
                // '\0' marks the second cell of a wide glyph — the lead cell's
                // glyph already covers it, so skip drawing here
                if !blink_hidden && cell.c != ' ' && cell.c != '\0' {
                    // box-drawing / block glyphs are drawn procedurally so they
                    // tile seamlessly (font glyphs leave gaps at cell edges)
                    if c < liga_until {
                        // inside a run: the strip flushes at the last covered
                        // cell, after its bg/selection; per-cell decorations
                        // still draw in their own iterations
                        if c + 1 == liga_until
                            && let Some(strip) = liga_strip.take()
                        {
                            out.push(strip);
                        }
                    } else if cell.c == crate::image::PLACEHOLDER {
                        // kitty unicode placeholder: the cell paints one tile
                        // of its image's virtual (U=1) placement instead of a
                        // glyph; missing row/col diacritics inherit from the
                        // placeholder cell to its left, per the protocol
                        let inherit = ph_prev
                            .as_ref()
                            .filter(|q| q.at + 1 == c && q.fg == cell.fg && q.ul == cell.attrs.ul);
                        let marks =
                            if cell.cluster != 0 { grid.cluster_str(cell.cluster) } else { "" };
                        let mut placed = None;
                        if let Some(p) = crate::image::decode_placeholder(cell.fg, marks) {
                            let row = p.row.or(inherit.map(|q| q.row));
                            let col = p.col.or_else(|| {
                                inherit
                                    .filter(|q| p.row.is_none() || p.row == Some(q.row))
                                    .map(|q| q.col + 1)
                            });
                            // msb only inherits along a contiguous run: same
                            // row and the very next column (spec rule 3) —
                            // adjacency alone would smear it across explicit
                            // row/col jumps
                            let msb = p
                                .msb
                                .or_else(|| {
                                    inherit
                                        .filter(|q| {
                                            (p.row.is_none() || p.row == Some(q.row))
                                                && (p.col.is_none() || p.col == Some(q.col + 1))
                                        })
                                        .map(|q| q.msb)
                                })
                                .unwrap_or(0);
                            if let (Some(prow), Some(pcol)) = (row, col) {
                                let id = (msb as u32) << 24 | p.id_low;
                                Self::push_placeholder_tile(
                                    atlas, out, term, id, prow, pcol, x, y, cell_w, cell_h,
                                );
                                placed = Some(PhPrev {
                                    fg: cell.fg,
                                    ul: cell.attrs.ul,
                                    row: prow,
                                    col: pcol,
                                    msb,
                                    at: c,
                                });
                            }
                        }
                        ph_prev = placed;
                    } else if Self::draw_box(out, x, y, cell_w, cell_h, cell.c, fg) {
                        // handled
                    } else {
                        // a chain of shapeable punctuation with identical
                        // style opens a ligature run; the cursor cell never
                        // joins one (a block cursor recolors only its own fg)
                        let mut run_len = 1;
                        if ligatures && !is_cursor && cell.cluster == 0 && liga_char(cell.c) {
                            while run_len < 32 {
                                let Some(nc) = line.get(c + run_len) else { break };
                                if (show_cursor && r == crow && c + run_len == ccol)
                                    || nc.cluster != 0
                                    || !liga_char(nc.c)
                                    || nc.fg != cell.fg
                                    || nc.bg != cell.bg
                                    || nc.attrs.bold() != cell.attrs.bold()
                                    || nc.attrs.italic() != cell.attrs.italic()
                                    || nc.attrs.dim() != cell.attrs.dim()
                                    || nc.attrs.inverse() != cell.attrs.inverse()
                                    || nc.attrs.hidden()
                                    || nc.attrs.blink() != cell.attrs.blink()
                                {
                                    break;
                                }
                                run_len += 1;
                            }
                        }
                        let mut ran = false;
                        if run_len >= 2 {
                            run_buf.clear();
                            run_buf.extend(line[c..c + run_len].iter().map(|n| n.c));
                            if let Some(g) = atlas.get_run(&run_buf, cell.attrs.bold(), cell.attrs.italic()) {
                                let lin = fg.to_linear_f32();
                                liga_strip = Some(Instance {
                                    pos: [x + g.left, y + ascent - g.top],
                                    size: [g.width, g.height],
                                    uv_min: g.uv_min,
                                    uv_max: g.uv_max,
                                    color: [lin[0], lin[1], lin[2], 1.0],
                                    kind: 1,
                                    shape: [0.0; 3],
                                });
                                liga_until = c + run_len;
                                ran = true;
                            }
                        }
                        if !ran {
                            let gk = GlyphKey {
                                font: FontId::Content,
                                c: cell.c,
                                bold: cell.attrs.bold(),
                                italic: cell.attrs.italic(),
                            };
                            // a cell carrying combining marks or an emoji ZWJ
                            // sequence composites/ligates its whole grapheme
                            // cluster; fall back to the base char if that yields
                            // nothing (e.g. the font can't ligate the sequence)
                            let glyph = if cell.cluster != 0 {
                                let cg = atlas.get_cluster(
                                    grid.cluster_str(cell.cluster),
                                    cell.attrs.bold(),
                                    cell.attrs.italic(),
                                );
                                if cg.is_some() { cg } else { atlas.get(gk) }
                            } else {
                                atlas.get(gk)
                            };
                            if let Some(g) = glyph {
                                let lin = fg.to_linear_f32();
                                out.push(Instance {
                                    pos: [x + g.left, y + ascent - g.top],
                                    size: [g.width, g.height],
                                    uv_min: g.uv_min,
                                    uv_max: g.uv_max,
                                    color: [lin[0], lin[1], lin[2], 1.0],
                                    kind: if g.color { 3 } else { 1 },
                                    shape: [0.0; 3],
                                });
                            }
                        }
                    }
                }
                // underline / overline / strikethrough decorations, anchored
                // to the font baseline and drawn in the SGR 58 underline color
                // when one is set (LSP squiggles color independently of text)
                if !blink_hidden {
                    let t = (cell_h * 0.06).max(1.0);
                    let deco = if cell.attrs.ul == crate::color::Color::Default {
                        fg
                    } else {
                        palette.resolve_fg(cell.attrs.ul)
                    };
                    underline_rects(cell.attrs.underline(), cell_w, cell_h, ascent, em_px, t, |rx, ry, rw, rh| {
                        Self::push_rect(out, x + rx, y + ry, rw, rh, deco, 1.0);
                    });
                    if cell.attrs.strike() {
                        // through the middle of the x-height, not the cell box
                        let sy = (ascent - em_px * 0.26).round().max(0.0);
                        Self::push_rect(out, x, y + sy, cell_w, t, deco, 1.0);
                    }
                    if cell.attrs.overline() {
                        let oy_l = (ascent - em_px * 0.88).round().max(0.0);
                        Self::push_rect(out, x, y + oy_l, cell_w, t, deco, 1.0);
                    }
                }
            }
            // Keep the original draw order: a glyph can overhang the
            // next cell, so only batch the tail past ink and the cursor.
            if end < grid.cols && let Some((s, e, block)) = selected_row {
                let (lo, hi) = if block {
                    (s.1.min(e.1), s.1.max(e.1))
                } else {
                    (if r == s.0 { s.1 } else { 0 }, if r == e.0 { e.1 } else { grid.cols })
                };
                let start = lo.max(end);
                let stop = hi.saturating_add(1).min(grid.cols);
                if start < stop {
                    Self::push_rect(
                        out, ox + start as f32 * cell_w, oy + r as f32 * cell_h,
                        (stop - start) as f32 * cell_w, cell_h, sel_col, 0.9,
                    );
                }
            }
        }

        // kitty image placements with z >= 0 draw on top of the cells they
        // overlap (the z < 0 pass ran before any cell content)
        Self::push_image_placements(atlas, out, term, ox, oy, cell_w, cell_h, false);

        // scroll thumb on the pane's right edge, sized + positioned to the
        // viewport's slice of total (scrollback + screen) lines. keep this rail
        // stable whenever history exists, rather than making it appear only on
        // hover at the live bottom
        if !grid.scrollback.is_empty()
            && let Some(t) =
                Self::scrollbar_geom(ox, oy, grid.cols, grid.rows, cell_w, cell_h, beam_w, grid.scrollback.len(), grid.view_offset)
        {
            Self::push_rect(out, t.track_x, t.track_y, t.track_w, t.track_h, palette.mute, 0.18);
            Self::push_rect(out, t.track_x, t.thumb_y, t.track_w, t.thumb_h, palette.mute, 0.8);
            let total = grid.total_lines().max(1) as f32;
            let tick_h = beam_w.min(cell_h).max(1.0);
            let max_y = t.track_y + t.track_h - tick_h;
            let mut last_y = None;
            // for_each lets the ring walk its two contiguous slices separately.
            grid.prompt_rows().for_each(|(row, exit)| {
                let y = (t.track_y + t.track_h * (row as f32 + 0.5) / total).round().min(max_y);
                // a failed command's tick paints in the theme's red and wins
                // over a coincident plain tick
                let failed = exit.is_some_and(|c| c != 0);
                if last_y == Some(y) && !failed {
                    return;
                }
                let (color, alpha) = if failed {
                    (palette.ansi_color(1), 0.95)
                } else if y + tick_h > t.thumb_y && y < t.thumb_y + t.thumb_h {
                    // a paper tick over the thumb blends into it (both light);
                    // cut a dark notch instead so a prompt at the live bottom
                    // stays marked
                    (palette.bg, 0.9)
                } else {
                    (palette.paper, 0.6)
                };
                Self::push_rect(out, t.track_x, y, t.track_w, tick_h, color, alpha);
                last_y = Some(y);
            });
        }
    }

    /// draw an uncommitted IME composition inline at the cursor cell, over the
    /// grid content (the string reaches the pty only on commit). the run is
    /// bg-filled and underlined, the active clause gets a double-thick line,
    /// and a caret bar marks the composition cursor. a run that would overflow
    /// the right edge slides left; wider than the pane, it keeps its tail —
    /// that end is where the caret almost always is
    #[allow(clippy::too_many_arguments)] // pane geometry + composition state
    fn draw_preedit(
        atlas: &mut GlyphAtlas,
        palette: &Palette,
        out: &mut Vec<Instance>,
        term: &Terminal,
        ox: f32,
        oy: f32,
        pre: PreeditView,
        beam_w: f32,
    ) {
        let grid = &term.grid;
        // scrolled into history the cursor cell isn't on screen; nothing to anchor to
        if pre.text.is_empty() || grid.view_offset > 0 || grid.cols == 0 {
            return;
        }
        let m = atlas.metrics(FontId::Content);
        let (cell_w, cell_h, ascent, em_px) = (m.cell_w, m.cell_h, m.ascent.round(), m.px);
        let cols = grid.cols;
        let total = preedit_cell_offset(pre.text, pre.text.len());
        if total == 0 {
            return;
        }
        let crow = grid.cursor.row.min(grid.rows.saturating_sub(1));
        let ccol = grid.cursor.col.min(cols.saturating_sub(1));
        let start_col = ccol.min(cols.saturating_sub(total.min(cols)));
        // head cells clipped away when the run is wider than the pane
        let skip = total.saturating_sub(cols);
        let y = oy + crow as f32 * cell_h;
        let cell_x = |cells: usize| ox + (start_col + cells - skip) as f32 * cell_w;

        let vis_w = (total - skip) as f32 * cell_w;
        Self::push_rect(out, cell_x(skip), y, vis_w, cell_h, palette.bg, 1.0);

        let fg_lin = palette.fg.to_linear_f32();
        let mut off = 0usize;
        // start cell of the last spacing char: combining marks (w == 0) land there
        let mut mark_cell = 0usize;
        for c in pre.text.chars() {
            let w = crate::grid::char_width(c);
            if w > 0 {
                mark_cell = off;
            }
            let cell = if w == 0 { mark_cell } else { off };
            // a wide char straddling the clip boundary skips its glyph; the
            // bg and underline still cover the sliver
            if cell >= skip
                && c != ' '
                && let Some(g) = atlas.get(GlyphKey { font: FontId::Content, c, bold: false, italic: false })
            {
                let gx = cell_x(cell);
                out.push(Instance {
                    pos: [gx + g.left, y + ascent - g.top],
                    size: [g.width, g.height],
                    uv_min: g.uv_min,
                    uv_max: g.uv_max,
                    color: [fg_lin[0], fg_lin[1], fg_lin[2], 1.0],
                    kind: if g.color { 3 } else { 1 },
                    shape: [0.0; 3],
                });
            }
            off += w;
        }

        // thin line under the whole run, baseline-anchored like SGR underline
        let t = (cell_h * 0.06).max(1.0);
        let yb = y + (ascent + 0.10 * em_px).round().min(cell_h - t).max(0.0);
        Self::push_rect(out, cell_x(skip), yb, vis_w, t, palette.fg, 0.9);

        match pre.caret {
            // the IME's converting clause reads as "active": double thickness
            Some((s, e)) if s < e => {
                let c0 = preedit_cell_offset(pre.text, s).clamp(skip, total);
                let c1 = preedit_cell_offset(pre.text, e).clamp(skip, total);
                if c1 > c0 {
                    Self::push_rect(out, cell_x(c0), yb, (c1 - c0) as f32 * cell_w, t * 2.0, palette.cursor, 1.0);
                }
            }
            Some((s, _)) => {
                let cc = preedit_cell_offset(pre.text, s).clamp(skip, total);
                Self::push_rect(out, cell_x(cc), y, beam_w, cell_h, palette.cursor, 1.0);
            }
            None => {}
        }
    }

    /// lay out a chrome string at a pixel baseline with optional tracking;
    /// returns the pen end-x
    // a low-level text helper called ~50 times; a params struct would add noise
    // at every call site without making any of them clearer
    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        atlas: &mut GlyphAtlas,
        out: &mut Vec<Instance>,
        font: FontId,
        mut x: f32,
        y_top: f32,
        text: &str,
        rgb: Rgb,
        alpha: f32,
        track: f32,
    ) -> f32 {
        let m = atlas.metrics(font);
        let lin = rgb.to_linear_f32();
        let sans = matches!(font, FontId::Label | FontId::LabelSmall);
        for c in text.chars() {
            if c != ' '
                && let Some(g) = atlas.get(GlyphKey {
                    font,
                    c,
                    bold: false,
                    italic: false,
                }) {
                    // the pen runs fractional; snapping each glyph keeps its
                    // stems on whole pixels so small text stays crisp. half a
                    // pixel of tracking puts every other monospace letter
                    // right between two, where the gpu may double one column
                    // of it and drop another
                    let gx = if sans { (x + g.left).round() } else { (x + g.left - 0.5).ceil() };
                    out.push(Instance {
                        pos: [gx, y_top + m.ascent - g.top],
                        size: [g.width, g.height],
                        uv_min: g.uv_min,
                        uv_max: g.uv_max,
                        color: [lin[0], lin[1], lin[2], alpha],
                        kind: if g.color { 3 } else { 1 },
                        shape: [0.0; 3],
                    });
                }
            x += atlas.advance(font, c) + track;
        }
        x
    }

    /// pixel width of a tracked chrome string in the given font
    fn text_w(&self, font: FontId, text: &str, track: f32) -> f32 {
        text.chars().map(|c| self.atlas.advance(font, c) + track).sum()
    }

    /// `text` cut with a trailing ellipsis so it fits `room` px in `font`
    fn fit_tail<'a>(&self, font: FontId, text: &'a str, room: f32, track: f32) -> Cow<'a, str> {
        fit_tracked_tail(text, room, |c| self.atlas.advance(font, c) + track)
    }

    #[allow(non_snake_case)]
    fn build(&mut self, panes: &[PaneView], focused: bool, maximized: bool, bare: bool) -> Vec<Instance> {
        // chrome colors come from the active theme's palette
        let INK_0 = self.palette.ink0;
        let INK_3 = self.palette.ink3;
        let RULE = self.palette.rule;
        let RULE_2 = self.palette.rule2;
        let TEXT_2 = self.palette.text2;
        let PAPER = self.palette.paper;
        let QUIET = self.quiet(self.palette.ink0);

        let pad = self.pad;
        let w = self.config.width as f32;
        let h = self.config.height as f32;
        let hair = self.scale.max(1.0);
        let track = self.track_for(FontId::Chrome);
        // soft blink: the cursor eases out and back in once per period. the raw
        // phase is kept separate so a DECSCUSR blinking-variant cursor can
        // follow the clock even when the configured default is steady
        let blink_phase = self.blink_elapsed().map_or(1.0, motion::cursor_blink);
        let blink_on = if self.cursor_blink { blink_phase } else { 1.0 };
        let beam_w = self.beam_w();

        // reuse the persistent scratch buffer: keeps its capacity across frames
        // so a steady-state paint does no heap allocation for the instance list
        let mut out: Vec<Instance> = std::mem::take(&mut self.scratch);
        out.clear();

        // subtle per-theme vertical wash behind everything (bg to bg2)
        Self::push_grad(&mut out, (0.0, 0.0, w, h), 0.0, (0.0, 0.0), self.palette.bg, 1.0, self.palette.bg2, 1.0);

        // background image over the wash, under everything else: scaled to
        // cover the window and centered, the viewport cropping the overflow
        if let Some((key, rgba, iw, ih)) = &self.bg_image
            && let Some(g) = self.atlas.get_image(*key, rgba, *iw, *ih)
        {
            let scale = (w / g.width).max(h / g.height);
            let (dw, dh) = (g.width * scale, g.height * scale);
            out.push(Instance {
                pos: [((w - dw) / 2.0).round(), ((h - dh) / 2.0).round()],
                size: [dw, dh],
                uv_min: g.uv_min,
                uv_max: g.uv_max,
                color: [0.0, 0.0, 0.0, self.bg_image_alpha],
                kind: 3,
                shape: [0.0; 3],
            });
        }

        // pre-resolve pane grid origins (immutable self) before borrowing the
        // atlas; reuse a persistent buffer like scratch to avoid a per-frame alloc
        let mut pane_info = std::mem::take(&mut self.pane_scratch);
        pane_info.clear();
        pane_info.extend(panes.iter().map(|p| {
            let (ox, oy, _, _) = self.pane_metrics(p.rect);
            (ox, oy, p.focused, p.rect, self.palette.bg)
        }));

        // ---- terminal content (one grid per pane) ----
        // resolve per-profile palettes (theme override + user color overrides)
        // before the immutable borrows below; cached across frames and dropped
        // when the overrides change
        for pv in panes {
            if let Some(id) = pv.theme
                && id != self.theme
                && self.system.is_none()
                && !self.pane_palettes.iter().any(|(t, _)| *t == id)
            {
                let mut p = Palette::from_theme(id);
                p.apply_overrides(&self.color_overrides);
                self.pane_palettes.push((id, p));
            }
        }
        let cursor_style = self.cursor_style;
        let bold_as_bright = self.bold_as_bright;
        // high contrast holds program colors to the wcag aaa text ratio
        let min_contrast = if self.system.is_some() { self.min_contrast.max(7.0) } else { self.min_contrast };
        let ligatures = self.ligatures;
        {
            let palette = &self.palette;
            let pane_palettes = &self.pane_palettes;
            let theme = self.theme;
            let forced = self.system.is_some();
            let atlas = &mut self.atlas;
            let find_view = self.find_view.as_ref();
            let hints = self.hints.as_deref();
            let hint_ranges: Vec<_> = hints.unwrap_or(&[]).iter().map(|h| (h.0, h.1, h.2, false)).collect();
            for (pv, info) in panes.iter().zip(pane_info.iter_mut()) {
                let themed = pv.theme.filter(|&id| id != theme && !forced);
                let mut pal = themed
                    .and_then(|id| pane_palettes.iter().find(|(t, _)| *t == id))
                    .map(|(_, p)| p)
                    .unwrap_or(palette);
                // dynamic OSC 4/10/11/12 colors layer over whatever palette
                // the pane paints with (cheap: one ~1KB clone, only for panes
                // whose program actually set colors)
                let dyn_pal;
                if pv.term.colors.any() {
                    dyn_pal = pal.with_dyn(&pv.term.colors);
                    pal = &dyn_pal;
                }
                info.4 = pal.bg;
                if themed.is_some() || pv.term.colors.bg.is_some() {
                    // an overridden pane owns its background: draw_grid skips
                    // default-bg cells, which would otherwise show the window
                    // theme's wash behind this pane's content
                    let (x, y, pw, ph) = pv.rect;
                    Self::push_rect(&mut out, x, y, pw, ph, pal.bg, 1.0);
                }
                let fmatches: &[(usize, usize, usize, bool)] = if pv.focused && hints.is_some() {
                    &hint_ranges
                } else if pv.focused {
                    find_view.map(|f| f.matches.as_slice()).unwrap_or(&[])
                } else {
                    &[]
                };
                Self::draw_grid(
                    atlas,
                    pal,
                    &mut out,
                    pv.term,
                    info.0,
                    info.1,
                    pv.focused && focused,
                    blink_on,
                    blink_phase,
                    beam_w,
                    cursor_style,
                    pv.sel,
                    pv.link,
                    fmatches,
                    bold_as_bright,
                    min_contrast,
                    ligatures,
                );
                if let Some(pre) = pv.preedit
                    && pv.focused
                    && focused
                {
                    Self::draw_preedit(atlas, pal, &mut out, pv.term, info.0, info.1, pre, beam_w);
                }
                if pv.focused {
                    let m = atlas.metrics(FontId::Content);
                    for (row, col, _, label) in hints.unwrap_or(&[]).iter().filter(|h| !h.3.is_empty()) {
                        let (x, y) = (info.0 + *col as f32 * m.cell_w, info.1 + *row as f32 * m.cell_h);
                        Self::push_rect(&mut out, x, y, label.len() as f32 * m.cell_w, m.cell_h, pal.paper, 1.0);
                        let _ = Self::draw_text(atlas, &mut out, FontId::Content, x, y, label, pal.bg, 1.0, 0.0);
                    }
                }
            }
        }

        // panes meet on one shared hairline, and focus reads as the other
        // panes settling back (a dim toward their background) rather than as
        // a box drawn around the focused one
        if panes.len() > 1 {
            let focus_now = pane_info.iter().find(|i| i.2).map(|i| i.3);
            if focus_now != self.focus_rect {
                // crossfade only between panes that both still exist; a split,
                // close, or resize moves the rects and just snaps
                self.focus_prev = self
                    .focus_rect
                    .filter(|r| pane_info.iter().any(|i| i.3 == *r))
                    .map(|r| (r, Instant::now()));
                self.focus_rect = focus_now;
            }
            let swap = self.focus_prev.and_then(|(r, t)| motion::fade(Some(t), motion::FOCUS).map(|e| (r, e)));
            if swap.is_none() {
                self.focus_prev = None;
            }
            for info in &pane_info {
                let dim = match swap {
                    Some((_, e)) if info.2 => 1.0 - e,
                    Some((r, e)) if r == info.3 => e,
                    _ if info.2 => 0.0,
                    _ => 1.0,
                };
                if dim > 0.0 {
                    let (x, y, pw, ph) = info.3;
                    Self::push_rect(&mut out, x, y, pw, ph, info.4, tokens::PANE_DIM * dim);
                }
            }
            for (i, a) in pane_info.iter().enumerate() {
                for b in &pane_info[i + 1..] {
                    if let Some((x, y, sw, sh)) = pane_seam(a.3, b.3, pad * 2.0 + 1.0, hair) {
                        Self::push_rect(&mut out, x, y, sw, sh, RULE, 1.0);
                    }
                }
            }
        }
        if self.pane_mode {
            for (_, _, focused, (x, y, pw, ph), _) in &pane_info {
                Self::stroke_rect_a(&mut out, (*x, *y, *pw, *ph), hair, PAPER, if *focused { 0.9 } else { 0.35 });
                let grip_w = tokens::px(tokens::SPACE_2XL, self.scale).min((*pw - hair * 4.0).max(0.0));
                let grip_h = tokens::px(tokens::SPACE_XS, self.scale);
                if grip_w >= hair * 8.0 {
                    let gx = (*x + (*pw - grip_w) / 2.0).round();
                    let gy = *y + tokens::px(tokens::SPACE_XS, self.scale);
                    Self::push_round(&mut out, gx, gy, grip_w, grip_h, grip_h / 2.0, PAPER, if *focused { 0.9 } else { 0.45 });
                }
            }
        }
        let brass = self.palette.ansi_color(3);
        let dot_d = tokens::px(tokens::DOT, self.scale).max(4.0);
        let mark_d = tokens::px(tokens::ICON_SMALL, self.scale);
        let dot_inset = tokens::px(tokens::SPACE_S, self.scale);
        for (pv, info) in panes.iter().zip(&pane_info) {
            // bell: a warm glow pooled along the pane's inner edge that decays,
            // never a border, so it can't be mistaken for focus
            if pv.flash > 0.0 {
                for (width, a) in [(2.0, 0.22), (6.0, 0.12), (14.0, 0.06)] {
                    Self::push_ring(&mut out, info.3, 0.0, tokens::px(width, self.scale), brass, a * pv.flash);
                }
            }
            // command badge: a corner dot answering "which agents are still
            // working, which finished" at a glance across splits
            if let Some((dot, da)) = self.status_dot(pv.status, self.palette.bg) {
                let (rx, ry, rw, _rh) = info.3;
                let mark = (rx + rw - mark_d - dot_inset, ry + dot_inset, mark_d, mark_d);
                Self::push_status_mark(&mut self.atlas, &mut out, pv.status, mark, mark_d, dot_d, hair, dot, da);
            }
        }
        if let Some(((x, y, w, h), side)) = self.pane_drop {
            let target = match side {
                PaneDropSide::Left => (x, y, w / 2.0, h),
                PaneDropSide::Right => (x + w / 2.0, y, w / 2.0, h),
                PaneDropSide::Top => (x, y, w, h / 2.0),
                PaneDropSide::Bottom => (x, y + h / 2.0, w, h / 2.0),
            };
            let r = tokens::px(tokens::RADIUS_ROW, self.scale);
            let inset = tokens::px(tokens::SPACE_XS, self.scale);
            let target = (target.0 + inset, target.1 + inset, target.2 - inset * 2.0, target.3 - inset * 2.0);
            Self::push_shape(&mut out, target, [r, 0.0, 0.0], PAPER, 0.14);
            Self::push_ring(&mut out, target, r, hair * 1.5, PAPER, 0.85);
        }
        // last use of pane_info — hand the buffer back so its capacity persists
        self.pane_scratch = pane_info;

        // a torn-off satellite window renders just its pane (the OS supplies the
        // title bar / close / move), so skip all the chrome and overlays below
        if bare {
            return out;
        }

        self.draw_welcome(&mut out);

        // ---- plugin dock (Tier-1 widgets) on the right of the content area ----
        if !self.dock.is_empty() {
            self.draw_dock(&mut out, track);
        }

        let s = self.scale;
        let t = |pt: f32| tokens::px(pt, s);
        let tbh = self.title_bar_h;
        let chrome_h = self.atlas.metrics(FontId::Chrome).cell_h;
        let text_top = ((tbh - chrome_h) / 2.0).round();
        let icon = t(tokens::ICON);
        let stroke = hair;

        // ---- title bar: graphite gloss in every theme ----
        let nav = self.skin.nav.map(|c| self.nav_tint(c));
        let bar = (0.0, 0.0, w, tbh);
        let lip = (hair * 2.0).round();
        let seam = (tbh * 0.5).round();
        let foot = (tbh * 0.92).round();
        Self::push_grad(&mut out, bar, 0.0, (0.0, lip), nav[0], 1.0, nav[1], 1.0);
        Self::push_grad(&mut out, bar, 0.0, (lip, seam), nav[1], 1.0, nav[2], 1.0);
        Self::push_grad(&mut out, bar, 0.0, (seam, foot), nav[3], 1.0, nav[4], 1.0);
        Self::push_grad(&mut out, bar, 0.0, (foot, tbh), nav[4], 1.0, nav[5], 1.0);
        Self::push_rect(&mut out, 0.0, tbh - hair, w, hair, self.skin.nav_foot, 1.0);
        let WHITE = self.skin.nav_hot;
        let BAR_TEXT = self.skin.nav_text;
        let BAR_MUTE = self.skin.nav_mute;
        // the brightest stop behind the text, so contrast holds over the whole bar
        let BAR_BG = nav[2];
        // the spring rail keeps the theme accent unless it vanishes on graphite
        let RAIL = if crate::color::contrast(PAPER, BAR_BG) >= 3.0 { PAPER } else { BAR_TEXT };

        let wa = self.hover_a(Hot::WindowTabs);
        if wa > 0.0 {
            let (x, _, width, _) = self.window_tabs_rect();
            Self::push_rect(&mut out, x, 0.0, width, tbh - hair, WHITE, 0.08 * wa);
        }

        // app-icon badge (the ">_<" mark) + wordmark
        let badge = self.badge_size();
        let badge_y = ((tbh - badge) / 2.0).round();
        Self::push_icon(&mut out, pad, badge_y, badge, 1.0);
        let tl = self.tab_layout();
        if tl.wordmark {
            let wx = pad + badge + t(tokens::SPACE_S);
            Self::engrave(&self.skin, &mut self.atlas, &mut out, FontId::Chrome, wx, text_top, "termie", hair, track);
            let _ = Self::draw_text(&mut self.atlas, &mut out, FontId::Chrome, wx, text_top, "termie", BAR_TEXT, 1.0, track);
        }
        let active_tab = self.active_tab;
        // Snapshot hover progress once so the label and its dividers agree.
        let hovers: Vec<_> = tl
            .tabs
            .iter()
            .map(|(i, _, _)| {
                let ha = self.hover_a(Hot::Tab(*i)).max(self.hover_a(Hot::TabClose(*i)));
                (ha, self.hover_a(Hot::TabClose(*i)))
            })
            .collect();
        let bar_y = hair;
        let bar_h = tbh - hair * 3.0;
        let rail_h = t(tokens::TAB_RAIL).max(hair * 2.0);
        let rail_y = tbh - hair * 2.0 - rail_h;
        let rail_inset = t(tokens::SPACE_S);
        let cw_c = self.atlas.metrics(FontId::Chrome).cell_w + track;
        let mut truncated = String::new();
        for (&(i, rect, close), &(ha, close_ha)) in tl.tabs.iter().zip(&hovers) {
            let active = i == active_tab;
            let attn = self.tab_status.get(i).copied().unwrap_or(0);
            let tint = self.tab_colors.get(i).copied().flatten();
            let (tx, _ty, tw, _th) = rect;
            if active {
                // the active tab sits pressed into the bar
                let slot = (tx, bar_y, tw, bar_h);
                Self::push_gel(&mut out, slot, 0.0, self.skin.nav_active.map(|c| self.nav_tint(c)), 1.0);
                if self.skin.gloss {
                    let black = Rgb::new(0, 0, 0);
                    Self::push_grad(&mut out, slot, 0.0, (0.0, (hair * 3.0).round()), black, 0.65, black, 0.0);
                    Self::push_rect(&mut out, tx, bar_y, hair, bar_h, black, 0.5);
                    Self::push_rect(&mut out, tx + tw - hair, bar_y, hair, bar_h, black, 0.5);
                }
            } else if ha > 0.0 {
                Self::push_rect(&mut out, tx, bar_y, tw, bar_h, WHITE, 0.06 * ha);
            }
            // a user-picked tab color washes over the base fill, stronger on
            // the active tab so the tint reads without drowning the label
            if let Some(ci) = tint.filter(|_| self.skin.gloss) {
                let c = self.palette.ansi_color(ci);
                Self::push_rect(&mut out, tx, bar_y, tw, bar_h, c, if active { 0.28 } else { 0.14 });
            }

            // the close slot is always reserved so a tab never changes width on
            // hover; the close icon shows in it on the active or hovered tab,
            // and a status dot holds it otherwise
            let show_close = (active || ha > 0.0) && close.2 > 0.0;
            let label_x = tx + t(tokens::TAB_INSET);
            // without a close slot a status mark takes the tab's trailing edge
            let mark_w = if attn != 0 { t(tokens::ICON_SMALL) + t(tokens::SPACE_XS) } else { 0.0 };
            let label_end = if close.2 > 0.0 { close.0 - t(tokens::SPACE_XS) } else { tx + tw - t(tokens::SPACE_S) - mark_w };
            // a pixel of slack: the tab and close rects round to whole pixels,
            // and a tab sized to its label exactly must not lose a glyph to that
            let maxc = ((label_end - label_x + 1.0).max(0.0) / cw_c).floor() as usize;
            let label_bg = if active { self.nav_tint(self.skin.nav_active[3]) } else { BAR_BG };
            let label = self.tabs.get(i).map_or("", String::as_str);
            let lab = fit_tab_label(label, maxc, &mut truncated);
            let lc = if active {
                self.skin.nav_active_text
            } else if !self.skin.gloss {
                BAR_TEXT
            } else {
                let mix = label_bg.lerp(BAR_TEXT, tokens::SECONDARY + (0.85 - tokens::SECONDARY) * ha);
                crate::color::apply_min_contrast(mix, label_bg, tokens::TEXT_CONTRAST)
            };
            Self::engrave(&self.skin, &mut self.atlas, &mut out, FontId::Chrome, label_x, text_top, lab, hair, track);
            let _ = Self::draw_text(&mut self.atlas, &mut out, FontId::Chrome, label_x, text_top, lab, lc, 1.0, track);

            let signal = if active { None } else { self.tab_signal_phase(i) };
            if let Some((reach, rail_a, _)) = signal
                && (attn == 2 || attn == 4)
            {
                let c = self.palette.ansi_color(if attn == 4 { 1 } else { 2 });
                let full = tw - rail_inset * 2.0;
                Self::push_round(&mut out, tx + rail_inset, rail_y, full * reach, rail_h, rail_h / 2.0, c, rail_a);
            }
            if show_close {
                let (cx, cy, ccw, cch) = close;
                if close_ha > 0.0 {
                    Self::push_round(&mut out, cx, cy, ccw, cch, t(tokens::RADIUS_CHIP), WHITE, 0.12 * close_ha);
                }
                let (rest, hot) = if active && !self.skin.gloss { (self.skin.nav_active_text, self.skin.nav_active_text) } else { (BAR_MUTE, WHITE) };
                let c = rest.lerp(hot, close_ha);
                Self::draw_icon(&mut self.atlas, &mut out, Icon::Close, close, t(tokens::ICON_SMALL), stroke, c, 1.0);
            } else if let Some((dot, da)) = self.status_dot(attn, label_bg) {
                let dot_a = signal.map_or(1.0, |(_, _, d)| d);
                if dot_a > 0.0 {
                    let d = t(tokens::DOT).max(4.0);
                    let size = t(tokens::ICON_SMALL);
                    let (cx, _cy, ccw, _cch) = close;
                    let slot = if ccw > 0.0 { (cx, ccw) } else { (tx + tw - size - t(tokens::SPACE_S), size) };
                    Self::push_status_mark(&mut self.atlas, &mut out, attn, (slot.0, 0.0, slot.1, tbh), size, d, stroke, dot, da * dot_a);
                }
            }
        }
        // hairline dividers between neighboring inactive tabs; hidden beside
        // the active or hovered tab so the lit tab stands on clean ground
        let div_h = t(tokens::TAB_DIVIDER);
        for (pair, hover) in tl.tabs.windows(2).zip(hovers.windows(2)) {
            let (a, b) = (&pair[0], &pair[1]);
            let quiet = 1.0 - hover[0].0.max(hover[1].0);
            if a.0 != active_tab && b.0 != active_tab && quiet > 0.0 {
                // an etched groove: a dark cut with light catching its far edge
                let x = (b.1.0 - hair / 2.0).round();
                let y = ((tbh - div_h) / 2.0).round();
                Self::push_rect(&mut out, x, y, hair, div_h, Rgb::new(0, 0, 0), 0.5 * quiet);
                Self::push_rect(&mut out, x + hair, y, hair, div_h, WHITE, 0.08 * quiet);
            }
        }

        // active-tab accent rail: a short rounded bar inset from the tab edges
        // that springs from the old tab to the new on a switch
        if let Some(item) = tl.tabs.get(active_tab) {
            let (ax, _, aw, _) = item.1;
            let (ux, uw) = match self
                .tab_slide_p()
                .and_then(|(old, e)| tl.tabs.get(old).map(|o| (o.1, e)))
            {
                Some(((ox, _, ow, _), e)) => (ox + (ax - ox) * e, ow + (aw - ow) * e),
                None => (ax, aw),
            };
            // a tinted active tab colors its rail too
            let rail = self
                .tab_colors
                .get(active_tab)
                .copied()
                .flatten()
                .map(|ci| self.palette.ansi_color(ci))
                .unwrap_or(RAIL);
            Self::push_round(&mut out, ux + rail_inset, rail_y, uw - rail_inset * 2.0, rail_h, rail_h / 2.0, rail, 1.0);
        }
        if let Some(index) = self.tab_drop {
            let x = tl
                .tabs
                .get(index)
                .map(|tab| tab.1.0)
                .or_else(|| tl.tabs.last().map(|tab| tab.1.0 + tab.1.2))
                .unwrap_or(tl.newtab.0);
            let marker_w = t(tokens::SPACE_XS).max(hair * 2.0);
            let my = t(tokens::SPACE_S);
            Self::push_round(&mut out, x - marker_w / 2.0, my, marker_w, tbh - my * 2.0, marker_w / 2.0, RAIL, 1.0);
        }

        // new-tab '+' and its profile chevron: rounded chips that hover apart
        // so '+' keeps opening a default tab while the chevron drops the list
        for (rect, hot, glyph) in [(tl.newtab, Hot::NewTab, Icon::Plus), (tl.newtab_menu, Hot::NewTabMenu, Icon::Chevron)] {
            let a = self.hover_a(hot);
            let (x, _, bw, _) = rect;
            let chip_h = t(tokens::CONTROL_H - tokens::SPACE_2XS);
            let chip = (x + t(tokens::SPACE_2XS), ((tbh - chip_h) / 2.0).round(), bw - t(tokens::SPACE_XS), chip_h);
            if a > 0.0 {
                Self::push_shape(&mut out, chip, [t(tokens::RADIUS_ROW), 0.0, 0.0], WHITE, 0.1 * a);
            }
            Self::draw_icon(&mut self.atlas, &mut out, glyph, chip, icon, stroke, BAR_MUTE.lerp(WHITE, a), 1.0);
        }

        // title-bar buttons: split right|left, split top/bottom, pane mode,
        // gear, min, max, close. full-height hover fills, the platform's
        // convention; close goes red
        for (c, x0, x1) in self.control_rects() {
            let a = self.hover_a(c);
            let pinned = (c == Hot::Gear && self.settings_open) || (c == Hot::PaneMode && self.pane_mode);
            let fa = if pinned { 1.0 } else { a };
            let cell = (x0, 0.0, x1 - x0, tbh - hair);
            if c == Hot::Close && a > 0.0 {
                Self::push_gel(&mut out, cell, 0.0, self.skin.close_gel, a);
            } else if pinned {
                Self::push_gel(&mut out, cell, 0.0, self.skin.nav_active.map(|c| self.nav_tint(c)), 1.0);
                Self::push_grad(&mut out, cell, 0.0, (0.0, (hair * 3.0).round()), Rgb::new(0, 0, 0), 0.65, Rgb::new(0, 0, 0), 0.0);
            } else if a > 0.0 {
                Self::push_rect(&mut out, x0, 0.0, x1 - x0, tbh - hair, WHITE, 0.1 * a);
            }
            let glyph = match c {
                Hot::SplitV => Icon::SplitV,
                Hot::SplitH => Icon::SplitH,
                Hot::PaneMode => Icon::Grid,
                Hot::Gear => Icon::Gear,
                Hot::Minimize => Icon::Minimize,
                Hot::Maximize if maximized => Icon::Restore,
                Hot::Maximize => Icon::Maximize,
                _ => Icon::Close,
            };
            let color = if c == Hot::Close {
                BAR_MUTE.lerp(self.skin.nav_active_text, a)
            } else if c == Hot::PaneMode && self.pane_mode && self.skin.gloss {
                RAIL
            } else if pinned {
                self.skin.nav_active_text
            } else {
                BAR_MUTE.lerp(WHITE, fa)
            };
            let size = icon;
            Self::draw_icon(&mut self.atlas, &mut out, glyph, (x0, 0.0, x1 - x0, tbh - hair * 2.0), size, stroke, color, 1.0);
        }

        // the settings panel draws its own ring so the body scissor clips it
        if !self.settings_open
            && let Some((_, r)) = self.chrome_focus.and_then(|f| self.chrome_targets().into_iter().find(|(h, _)| *h == f))
        {
            self.push_focus_ring(&mut out, r);
        }

        // ---- status bar: a shallow brushed band under the content ----
        let sb_y = h - self.status_bar_h;
        Self::push_grad(&mut out, (0.0, sb_y, w, self.status_bar_h), 0.0, (0.0, 0.0), self.palette.ink1, 1.0, INK_0, 1.0);
        Self::push_rect(&mut out, 0.0, sb_y, w, hair, RULE, 1.0);
        Self::push_rect(&mut out, 0.0, sb_y + hair, w, hair, WHITE, 0.04);
        let small = self.atlas.metrics(FontId::Small);
        let st_top = (sb_y + (self.status_bar_h - small.cell_h) / 2.0).round();
        let st_track = self.track_for(FontId::Small);
        let key_track = self.key_track();
        let sw = small.cell_w + st_track;
        let gap = t(tokens::SPACE_L);
        let ig = t(tokens::SPACE_XS) + t(tokens::SPACE_2XS);
        let sicon = t(tokens::ICON_STATUS);
        let sbar = (0.0, sb_y, 0.0, self.status_bar_h);
        let keyed_w = |r: &Self, key: &str, val: &str| r.text_w(FontId::Small, key, key_track) + t(tokens::SPACE_S) + r.text_w(FontId::Small, val, st_track);

        if self.status_size.0 != self.cols || self.status_size.1 != self.rows {
            self.status_size = (self.cols, self.rows, format!("{}\u{00d7}{}", self.cols, self.rows));
        }

        // left cluster: where you are (admin, cwd), or the pane-mode keys
        let left_end = if self.pane_mode {
            let actions = [
                ("DRAG", "dock"),
                ("SHIFT+ARROWS", "resize"),
                ("ARROWS", "focus"),
                ("V/S", "split"),
                ("X", "close"),
                ("Z", "zoom"),
                ("O", "popout"),
            ];
            let done_w = keyed_w(self, "ESC", "done");
            let limit = w * 0.64;
            let mut sx = pad;
            for (key, value) in actions {
                let action_w = keyed_w(self, key, value);
                let action_gap = if sx > pad { gap } else { 0.0 };
                if sx + action_gap + action_w + gap + done_w > limit {
                    continue;
                }
                sx += action_gap;
                sx = self.status_keyed(&mut out, sx, st_top, key, value, PAPER, QUIET);
            }
            if sx > pad {
                sx += gap;
            }
            self.status_keyed(&mut out, sx, st_top, "ESC", "done", PAPER, QUIET)
        } else {
            let mut sx = pad;
            if self.elevated {
                Self::draw_icon(&mut self.atlas, &mut out, Icon::Shield, (sx, sbar.1, sicon, sbar.3), sicon, stroke, PAPER, 1.0);
                sx += sicon + ig;
                sx = Self::draw_text(&mut self.atlas, &mut out, FontId::Small, sx, st_top, "admin", PAPER, 1.0, st_track) + gap;
            }
            let max_cwd = ((w * 0.42) / sw).floor() as usize;
            if let Some(cwd) = self.status.cwd.as_deref() {
                let shown = truncate_head(cwd, max_cwd.max(8));
                sx = Self::draw_text(&mut self.atlas, &mut out, FontId::Small, sx, st_top, &shown, TEXT_2, 0.85, st_track) + gap;
            }
            sx - gap
        };

        // right cluster, laid right→left: UPDATE chip, mode, command state.
        // a live notice, link preview, or drag hint takes the mode and
        // command slots for its text
        self.update_hit = None;
        let mut rx = w - pad;
        if let Some(v) = self.update_chip.as_deref() {
            let label = format!("UPDATE {v}");
            let lw = sicon + ig + self.text_w(FontId::Small, &label, key_track);
            let chip_pad = t(tokens::SPACE_S);
            let chip_h = small.cell_h.min(self.status_bar_h - t(tokens::SPACE_XS));
            let chip = (rx - lw - chip_pad * 2.0, (sb_y + (self.status_bar_h - chip_h) / 2.0).round(), lw + chip_pad * 2.0, chip_h);
            Self::push_shape(&mut out, chip, [t(tokens::RADIUS_CHIP), 0.0, 0.0], PAPER, 0.14);
            let ix = chip.0 + chip_pad;
            Self::draw_icon(&mut self.atlas, &mut out, Icon::Arrow, (ix, sbar.1, sicon, sbar.3), sicon, stroke, PAPER, 1.0);
            let _ = Self::draw_text(&mut self.atlas, &mut out, FontId::Small, ix + sicon + ig, st_top, &label, PAPER, 1.0, key_track);
            self.update_hit = Some((chip.0, sb_y, chip.2, self.status_bar_h));
            rx = chip.0 - gap;
        }
        let room = (rx - left_end - gap).max(0.0);
        self.notice_hit = None;
        if let Some(n) = self.notice.as_deref() {
            let maxc = ((room - sicon - ig) / sw).floor().max(0.0) as usize;
            let shown = truncate_tail(n, maxc);
            let nw = self.text_w(FontId::Small, &shown, st_track);
            let nx = (rx - nw).max(left_end + gap + sicon + ig);
            let ix = nx - sicon - ig;
            // an error carries a cross as well as the danger colour, so it
            // reads without colour vision
            let (icon, tint) = if self.notice_error {
                let danger = self.skin.danger;
                (Icon::Close, crate::color::apply_min_contrast(danger, self.palette.ink1, tokens::ICON_CONTRAST))
            } else {
                (Icon::Bell, PAPER)
            };
            Self::draw_icon(&mut self.atlas, &mut out, icon, (ix, sbar.1, sicon, sbar.3), sicon, stroke, tint, 1.0);
            let _ = Self::draw_text(&mut self.atlas, &mut out, FontId::Small, nx, st_top, &shown, PAPER, 1.0, st_track);
            if self.notice_error {
                self.notice_hit = Some((ix, sb_y, rx - ix, self.status_bar_h));
            }
        } else if self.broadcast {
            let bw = self.text_w(FontId::Small, "BROADCAST", key_track);
            let _ = Self::draw_text(&mut self.atlas, &mut out, FontId::Small, rx - bw, st_top, "BROADCAST", PAPER, 1.0, key_track);
        } else if self.link_preview.is_some() {
            let full_key = "CTRL+CLICK";
            let short_key = "LINK";
            let value_gap = t(tokens::SPACE_S);
            let useful_chars =
                self.link_preview.as_ref().map(|preview| preview.host_chars.min(24)).unwrap_or(0) as f32;
            if sw <= room {
                let (key, key_w, key_gap) = [full_key, short_key]
                    .into_iter()
                    .map(|k| (k, self.text_w(FontId::Small, k, key_track), value_gap))
                    .find(|(_, kw, kg)| kw + kg + useful_chars * sw <= room)
                    .unwrap_or(("", 0.0, 0.0));
                let maxc = ((room - key_w - key_gap).max(0.0) / sw).floor() as usize;
                if let Some(preview) = self.link_preview.as_mut() {
                    preview.fit(maxc);
                }
                let preview = self.link_preview.as_ref().expect("link preview exists");
                let value = preview.fitted.clone();
                let value_w = preview.fitted_chars as f32 * sw;
                let x = rx - key_w - key_gap - value_w;
                if key.is_empty() {
                    let _ = Self::draw_text(&mut self.atlas, &mut out, FontId::Small, x, st_top, &value, QUIET, 1.0, st_track);
                } else {
                    let _ = self.status_keyed(&mut out, x, st_top, key, &value, PAPER, QUIET);
                }
            }
        } else if let Some(&(key, value)) =
            drag_hint_variants(self.hovered).iter().find(|&&(key, value)| keyed_w(self, key, value) <= room)
        {
            let x = rx - keyed_w(self, key, value);
            let _ = self.status_keyed(&mut out, x, st_top, key, value, PAPER, QUIET);
        } else {
            let (mode, mode_c, mode_a) = if self.pane_mode {
                ("PANE MODE", PAPER, 1.0)
            } else if self.mark_mode {
                ("MARK MODE", PAPER, 1.0)
            } else if self.hints.is_some() {
                ("HINTS", PAPER, 1.0)
            } else {
                ("READY", self.quiet(INK_0).lerp(TEXT_2, 0.25), 1.0)
            };
            let mw = self.text_w(FontId::Small, mode, key_track);
            rx -= mw;
            let _ = Self::draw_text(&mut self.atlas, &mut out, FontId::Small, rx, st_top, mode, mode_c, mode_a, key_track);
            rx -= gap;
            // a resize shows the grid size for a beat; otherwise the focused
            // pane's command: a breathing dot and timer while it runs, then
            // its result and how long it took
            let sizing = self.size_flash.is_some_and(|t| t.elapsed().as_secs_f32() < motion::SIZE_READOUT);
            if sizing {
                let text = &self.status_size.2;
                let tw = self.text_w(FontId::Small, text, st_track);
                let _ = Self::draw_text(&mut self.atlas, &mut out, FontId::Small, rx - tw, st_top, text, TEXT_2, 1.0, st_track);
            } else if let Some(mark) = self.status.refresh_command() {
                let text = &self.status.text;
                let tw = self.text_w(FontId::Small, text, st_track);
                let x = rx - tw;
                if x - sicon - ig > left_end + gap
                    && let Some((c, a)) = self.status_dot(mark, self.palette.ink1)
                {
                    let mark_rect = (x - sicon - ig, sbar.1, sicon, sbar.3);
                    Self::push_status_mark(&mut self.atlas, &mut out, mark, mark_rect, sicon, t(tokens::DOT).max(4.0), stroke, c, a);
                    let tc = if mark == 4 && self.skin.gloss {
                        crate::color::apply_min_contrast(self.palette.ansi_color(1), self.palette.ink1, tokens::TEXT_CONTRAST)
                    } else {
                        QUIET
                    };
                    let _ = Self::draw_text(&mut self.atlas, &mut out, FontId::Small, x, st_top, text, tc, 1.0, st_track);
                }
            }
        }

        // ---- overlays ---- (bloom in: stamp the open, then scale the whole
        // overlay instance range's alpha by an eased 0→1 so scrim + box + text
        // fade together without threading the factor through each draw fn)
        let overlay_now = self.pane_menu_view.is_some()
            || self.palette_view.is_some()
            || self.market_view.is_some()
            || self.find_view.is_some()
            || self.confirm_view.is_some()
            || self.rename_view.is_some();
        if overlay_now && !self.overlay_shown {
            self.overlay_since = Some(Instant::now());
        }
        self.overlay_shown = overlay_now;
        let overlay_start = out.len();
        if self.pane_menu_view.is_some() {
            self.build_pane_menu(&mut out);
        }
        if self.palette_view.is_some() {
            self.build_palette(&mut out, track);
        }
        if self.market_view.is_some() {
            self.build_market(&mut out, track);
        }
        if self.find_view.is_some() {
            self.build_find(&mut out, track);
        }
        self.dialog_btns = None;
        if self.confirm_view.is_some() {
            self.build_confirm(&mut out, track);
        }
        if self.rename_view.is_some() {
            self.build_rename(&mut out, track);
        }
        if overlay_now {
            let p = self
                .overlay_since
                .map(|t| motion::ease_out(motion::progress(t, motion::OVERLAY)))
                .unwrap_or(1.0);
            if p < 1.0 {
                bloom(&mut out[overlay_start..], p, w, tokens::px(tokens::SPACE_XS, self.scale));
            }
        }
        // the settings panel draws last so its scrollable body is the final
        // instance range (clipped via scissor in render); build_settings sets
        // panel_clip when it draws the body
        self.panel_clip = None;
        if self.settings_p > 0.001 {
            self.build_settings(&mut out, track);
        }

        // startup reveal: a dim scrim eases up from the background and the
        // title-rule seam firms once — a quiet settle, not a power-on. purely
        // visual — input is live underneath the whole time. skipped while the
        // settings panel is open so these rects can't land in the scissored
        // panel range (they'd be clipped to it)
        if self.panel_clip.is_none() {
            let t = self.startup_t();
            if t < 1.0 {
                let fade = self.startup_fade();
                if fade > 0.0 {
                    Self::push_rect(&mut out, 0.0, 0.0, w, h, INK_0, fade);
                }
                // a single in-place hairline firms the title-rule seam as the
                // scrim clears, then fades — the chrome's own machined edge
                // reading a touch crisper for a beat, not a laser sweep
                let rise = t * (2.0 - t);
                let settle = 1.0 - (1.0 - rise).powi(3);
                let a = settle * (1.0 - t);
                if a > 0.0 {
                    let ay = self.title_bar_h - hair * 2.0;
                    Self::push_rect(&mut out, 0.0, ay, w, hair, RULE_2, 0.6 * a);
                }
            }
        }

        // the dragged tab or pane rides under the pointer as a small card
        if let Some((pointer_x, pointer_y, label, tag)) = self.drag_preview.clone() {
            let t = |pt: f32| tokens::px(pt, self.scale);
            let edge = t(tokens::SPACE_S);
            let inset = t(tokens::SPACE_M);
            let gap = t(tokens::SPACE_S);
            let key_track = self.key_track();
            let tag_w = self.text_w(FontId::Small, tag, key_track);
            let cw_c = self.atlas.metrics(FontId::Chrome).cell_w + track;
            let room = (w - edge * 2.0 - inset * 2.0 - tag_w - gap).max(cw_c * 4.0);
            let shown = truncate_tail(if label.is_empty() { "untitled" } else { &label }, (room / cw_c).floor().max(4.0) as usize);
            let label_w = self.text_w(FontId::Chrome, &shown, track);
            let box_w = inset * 2.0 + tag_w + gap + label_w;
            let box_h = t(tokens::SPACE_2XL);
            let offset = t(tokens::SPACE_L);
            let box_x = if pointer_x + offset + box_w <= w - edge { pointer_x + offset } else { pointer_x - offset - box_w }
                .clamp(edge, (w - box_w - edge).max(edge))
                .round();
            let box_y = if pointer_y + offset + box_h <= h - edge { pointer_y + offset } else { pointer_y - offset - box_h }
                .clamp(edge, (h - box_h - edge).max(edge))
                .round();
            let card = (box_x, box_y, box_w, box_h);
            let r = t(tokens::RADIUS_OVERLAY);
            Self::push_shadow(&mut out, card, r, t(tokens::SPACE_L), t(tokens::SPACE_XS + tokens::SPACE_2XS), INK_0, 0.45);
            Self::push_shape(&mut out, card, [r, 0.0, 0.0], INK_3, 0.98);
            Self::push_ring(&mut out, card, r, hair, RULE_2, 1.0);
            let chrome_h = self.atlas.metrics(FontId::Chrome).cell_h;
            let small_h = self.atlas.metrics(FontId::Small).cell_h;
            let tag_x = box_x + inset;
            let _ = Self::draw_text(&mut self.atlas, &mut out, FontId::Small, tag_x, (box_y + (box_h - small_h) / 2.0).round(), tag, PAPER, 1.0, key_track);
            let _ = Self::draw_text(&mut self.atlas, &mut out, FontId::Chrome, tag_x + tag_w + gap, (box_y + (box_h - chrome_h) / 2.0).round(), &shown, TEXT_2, 1.0, track);
        }

        // latency hud (diagnostic) drawn last so it stays on top
        self.draw_latency_hud(&mut out, track);

        out
    }

    /// restart the power-on reveal; called the instant the window becomes
    /// visible so the whole animation plays in view rather than during gpu init
    pub fn begin_reveal(&mut self) {
        self.reveal_start = Instant::now();
    }

    /// normalized startup-reveal progress: 0 → 1 over motion::STARTUP, then ≥ 1
    fn startup_t(&self) -> f32 {
        (self.reveal_start.elapsed().as_secs_f32() / motion::STARTUP).min(1.0)
    }

    /// dim-overlay alpha for the reveal: 1 → 0 over motion::STARTUP (ease-out)
    fn startup_fade(&self) -> f32 {
        let t = self.startup_t();
        if t >= 1.0 {
            return 0.0;
        }
        let e = 1.0 - t;
        e * e * e
    }

    pub fn startup_fading(&self) -> bool {
        self.reveal_start.elapsed().as_secs_f32() < motion::STARTUP
    }

    #[allow(non_snake_case)]
    fn build_settings(&mut self, out: &mut Vec<Instance>, track: f32) {
        let INK_0 = self.palette.ink0;
        let INK_1 = self.palette.ink1;
        let RULE = self.palette.rule;
        let MUTE = self.palette.mute;
        let TEXT_2 = self.palette.text2;
        let PAPER = self.palette.paper;
        let QUIET = self.quiet(INK_1);
        let s = self.scale;
        let hair = s.max(1.0);
        let chrome_h = self.atlas.metrics(FontId::Chrome).cell_h;

        // snapshot Copy values so we can borrow self.atlas freely while drawing
        let sv = self.settings_view;
        let blink = self.cursor_blink;
        let theme = self.theme;
        let cur_name = self.cursor_style_name();
        let font_name = self.font_name();
        let font_size = self.content_pt as i32;
        let pad_px = self.pane_pad_px as i32;
        let opacity_pct = self.opacity_pct();
        let p = self.settings_p;
        let g = self.settings_geom();
        let bh = g.bh;
        let cx = g.content_x;
        let cw = g.content_w;
        let lbl = |y: f32| (y + (bh - chrome_h) / 2.0).round();

        // ── fixed chrome: scrim + panel body + header (drawn unclipped) ──
        // the drawer casts a soft shadow left onto the terminal as it slides in
        let t = |pt| tokens::px(pt, s);
        Self::push_rect(out, 0.0, g.panel_top, self.config.width as f32, g.panel_h, INK_0, 0.32 * p);
        let panel = (g.panel_x, g.panel_top, g.panel_w + t(tokens::SPACE_XL), g.panel_h);
        Self::push_shadow(out, panel, 0.0, t(tokens::SPACE_XL), 0.0, INK_0, 0.45 * p);
        Self::push_rect(out, g.panel_x, g.panel_top, g.panel_w, g.panel_h, INK_1, 1.0);
        Self::push_rect(out, g.panel_x, g.panel_top, hair, g.panel_h, RULE, 1.0); // left edge

        let _ = Self::draw_text(&mut self.atlas, out, FontId::Label, cx, g.head_y, "Settings", PAPER, 1.0, 0.0);
        let qa = self.hover_a(Hot::PanelClose);
        if qa > 0.0 {
            Self::push_shape(out, g.close_btn, [t(tokens::RADIUS_ROW), 0.0, 0.0], self.palette.ink3, qa);
        }
        Self::draw_icon(&mut self.atlas, out, Icon::Close, g.close_btn, t(tokens::ICON_STATUS), hair, MUTE.lerp(TEXT_2, qa), 1.0);
        if self.chrome_focus == Some(Hot::PanelClose) {
            self.push_focus_ring(out, g.close_btn);
        }
        Self::push_rect(out, cx, g.body_top - t(tokens::SPACE_M), cw, hair, RULE, 1.0);

        // ── scrollable body: everything after this index is scissor-clipped ──
        let body_start = out.len() as u32;
        self.panel_clip = Some((
            body_start,
            [g.panel_x, g.body_top, g.panel_w, g.body_bottom - g.body_top],
        ));

        // PLUGINS (top of the panel: installed list with on/off + browse store).
        // stop the header rule short of the browse button so it doesn't run under it
        let plug_rule_w = (g.plugins_btn.0 - cx - t(tokens::SPACE_M)).max(0.0);
        self.section_label(out, cx, g.sec_plugins_y, plug_rule_w, "PLUGINS");
        self.cycle_btn(out, g.plugins_btn, "browse", Hot::OpenPlugins, track);
        if g.plugin_rows.is_empty() {
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Label, cx, lbl(g.sec_plugins_y + t(tokens::SPACE_2XL)), "no plugins installed", QUIET, 1.0, 0.0);
        } else {
            for (i, (name, on, rect, ry)) in g.plugin_rows.iter().enumerate() {
                let _ = Self::draw_text(&mut self.atlas, out, FontId::Chrome, cx, lbl(*ry), name, TEXT_2, 1.0, track);
                self.toggle_btn(out, *rect, *on, Hot::PluginToggle(i), track);
            }
        }

        // APPEARANCE
        self.section_label(out, cx, g.sec_app_y, cw, "APPEARANCE");
        self.setting_label(out, cx, g.font_y, bh, "Font size");
        self.stepper(out, g.font_dec, g.font_inc, &format!("{font_size}"), Hot::FontDec, Hot::FontInc, g.val_w, track);
        self.setting_label(out, cx, g.fontfam_y, bh, "Font");
        self.cycle_btn(out, g.fontfam_btn, font_name, Hot::FontCycle, track);
        self.setting_label(out, cx, g.pad_y, bh, "Padding");
        self.stepper(out, g.pad_dec, g.pad_inc, &format!("{pad_px}"), Hot::PadDec, Hot::PadInc, g.val_w, track);
        self.setting_label(out, cx, g.opacity_y, bh, "Opacity");
        self.stepper(out, g.op_dec, g.op_inc, &format!("{opacity_pct}%"), Hot::OpacityDec, Hot::OpacityInc, g.val_w, track);
        let lh_label = format!("{:.2}", self.content_line_height);
        self.setting_label(out, cx, g.line_height_y, bh, "Line height");
        self.stepper(out, g.lh_dec, g.lh_inc, &lh_label, Hot::LineHeightDec, Hot::LineHeightInc, g.val_w, track);
        let bb = self.bold_as_bright;
        self.setting_label(out, cx, g.boldbright_y, bh, "Bold as bright");
        self.toggle_btn(out, g.boldbright_btn, bb, Hot::BoldBright, track);
        let backdrop_label = if cfg!(windows) {
            "Mica backdrop"
        } else {
            "System blur"
        };
        self.setting_label(out, cx, g.mica_y, bh, backdrop_label);
        self.toggle_btn(out, g.mica_btn, sv.acrylic, Hot::Mica, track);
        self.setting_label(out, cx, g.ui_scale_y, bh, "Interface size");
        let ui_label = format!("{}%", (sv.ui_scale * 100.0).round());
        self.stepper(out, g.ui_dec, g.ui_inc, &ui_label, Hot::UiScaleDec, Hot::UiScaleInc, g.val_w, track);
        self.setting_label(out, cx, g.cursor_y, bh, "Cursor");
        self.cycle_btn(out, g.cursor_btn, cur_name, Hot::CursorCycle, track);
        self.setting_label(out, cx, g.blink_y, bh, "Cursor blink");
        self.toggle_btn(out, g.blink_btn, blink, Hot::CursorBlink, track);
        self.setting_label(out, cx, g.theme_label_y, bh, "Theme");
        for (i, id) in ThemeId::ALL.into_iter().enumerate() {
            self.theme_chip(out, g.theme_chips[i], id, theme == id && !sv.theme_auto, track);
        }
        self.auto_chip(out, g.theme_chips[ThemeId::ALL.len()], sv.theme_auto, track);

        // BEHAVIOR
        self.section_label(out, cx, g.sec_beh_y, cw, "BEHAVIOR");
        self.setting_label(out, cx, g.scrollback_y, bh, "Scrollback");
        self.stepper(out, g.sb_dec, g.sb_inc, &format!("{}", sv.scrollback), Hot::ScrollbackDec, Hot::ScrollbackInc, g.val_w, track);
        self.setting_label(out, cx, g.copysel_y, bh, "Copy on select");
        self.toggle_btn(out, g.copysel_btn, sv.copy_on_select, Hot::CopyOnSelect, track);

        // SHELL
        self.section_label(out, cx, g.sec_shell_y, cw, "SHELL");
        self.setting_label(out, cx, g.shell_y, bh, "Default shell");
        self.cycle_btn(out, g.shell_btn, sv.shell_name, Hot::ShellCycle, track);
        self.setting_label(out, cx, g.profile_y, bh, "Load profile");
        self.toggle_btn(out, g.profile_btn, sv.load_profile, Hot::LoadProfile, track);
        self.setting_label(out, cx, g.close_y, bh, "Close button");
        self.cycle_btn(out, g.close_action_btn, sv.close_action_name, Hot::CloseActionCycle, track);
        self.setting_label(out, cx, g.backend_y, bh, "Backend");
        self.cycle_btn(out, g.backend_btn, sv.backend_name, Hot::BackendCycle, track);
        // backend can't swap live; hint that it applies next launch
        let (bbx, _, bbw, _) = g.backend_btn;
        let note_h = self.atlas.metrics(FontId::LabelSmall).cell_h;
        let _ = Self::draw_text(&mut self.atlas, out, FontId::LabelSmall, bbx + bbw + t(tokens::SPACE_M), (g.backend_y + (bh - note_h) / 2.0).round(), "applies on restart", QUIET, 1.0, 0.0);
        let small_h = self.atlas.metrics(FontId::Small).cell_h;

        self.section_label(out, cx, g.sec_keys_y, cw, "KEYBINDINGS");
        let hint = if self.key_capture.is_some() {
            "press the new chord; esc cancels, backspace unbinds"
        } else {
            "pick a chord to change it"
        };
        let _ = Self::draw_text(&mut self.atlas, out, FontId::LabelSmall, cx, g.keys_hint_y, hint, QUIET, 1.0, 0.0);
        let rows = std::mem::take(&mut self.key_rows);
        for (i, ((action, chord), rect)) in rows.iter().zip(g.key_btns.iter()).enumerate() {
            self.setting_label(out, cx, rect.1, bh, action);
            let shown = if self.key_capture == Some(i) { "press keys\u{2026}" } else { chord };
            self.cycle_btn(out, *rect, shown, Hot::KeyBind(i), track);
        }
        self.key_rows = rows;

        // ABOUT
        self.section_label(out, cx, g.sec_about_y, cw, "ABOUT");
        let about: [(&str, &str); 3] = [
            ("FONT", font_name),
            ("VERSION", concat!("termie ", env!("CARGO_PKG_VERSION"))),
            ("RENDERER", self.backend_label),
        ];
        let about_dx = t(tokens::SETTINGS_LABEL_W - tokens::SPACE_2XL);
        let key_track = self.key_track();
        for (i, (k, v)) in about.into_iter().enumerate() {
            let ya = g.about_start_y + i as f32 * t(tokens::CONTROL_H);
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Small, cx, ya + (chrome_h - small_h) / 2.0, k, QUIET, 1.0, key_track);
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Chrome, cx + about_dx, ya, v, TEXT_2, 1.0, track);
        }
        if let Some((_, r)) = g.controls.iter().find(|(h, _)| Some(*h) == self.chrome_focus) {
            self.push_focus_ring(out, *r);
        }
    }

    /// what a screen reader hears for a settings control: its name, whether
    /// it is on, and the value it changes
    fn settings_a11y(&self, hot: Hot) -> (String, Option<bool>, Option<String>) {
        let sv = &self.settings_view;
        let font = format!("{} pt", self.content_pt as i32);
        let pad = format!("{} px", self.pane_pad_px as i32);
        let opacity = format!("{}%", self.opacity_pct());
        let lh = format!("{:.2}", self.content_line_height);
        let ui = format!("{}%", (sv.ui_scale * 100.0).round());
        let sb = sv.scrollback.to_string();
        let (label, toggled, value): (&str, Option<bool>, Option<String>) = match hot {
            Hot::PanelClose => ("Close settings", None, None),
            Hot::OpenPlugins => ("Browse plugins", None, None),
            Hot::PluginToggle(i) => {
                let (name, on) = self.plugins_installed.get(i).cloned().unwrap_or_default();
                return (name, Some(on), None);
            }
            Hot::KeyBind(i) => {
                let (action, chord) = self.key_rows.get(i).cloned().unwrap_or_default();
                let value = if self.key_capture == Some(i) { "press the new chord".to_string() } else { chord };
                return (format!("{action} shortcut"), None, Some(value));
            }
            Hot::FontDec => ("Smaller font", None, Some(font)),
            Hot::FontInc => ("Larger font", None, Some(font)),
            Hot::FontCycle => ("Font", None, Some(self.font_name().to_string())),
            Hot::PadDec => ("Less padding", None, Some(pad)),
            Hot::PadInc => ("More padding", None, Some(pad)),
            Hot::OpacityDec => ("Less opaque", None, Some(opacity)),
            Hot::OpacityInc => ("More opaque", None, Some(opacity)),
            Hot::LineHeightDec => ("Shorter lines", None, Some(lh)),
            Hot::LineHeightInc => ("Taller lines", None, Some(lh)),
            Hot::UiScaleDec => ("Smaller interface", None, Some(ui)),
            Hot::UiScaleInc => ("Larger interface", None, Some(ui)),
            Hot::BoldBright => ("Bold as bright", Some(self.bold_as_bright), None),
            Hot::Mica => (if cfg!(windows) { "Mica backdrop" } else { "System blur" }, Some(sv.acrylic), None),
            Hot::CursorCycle => ("Cursor", None, Some(self.cursor_style_name().to_string())),
            Hot::CursorBlink => ("Cursor blink", Some(self.cursor_blink), None),
            Hot::ScrollbackDec => ("Less scrollback", None, Some(sb)),
            Hot::ScrollbackInc => ("More scrollback", None, Some(sb)),
            Hot::CopyOnSelect => ("Copy on select", Some(sv.copy_on_select), None),
            Hot::ShellCycle => ("Default shell", None, Some(sv.shell_name.to_string())),
            Hot::LoadProfile => ("Load profile", Some(sv.load_profile), None),
            Hot::CloseActionCycle => ("Close button", None, Some(sv.close_action_name.to_string())),
            Hot::BackendCycle => ("Renderer", None, Some(sv.backend_name.to_string())),
            Hot::ThemeSet(id) => return (format!("{} theme", id.name()), Some(self.theme == id && !sv.theme_auto), None),
            Hot::ThemeAuto => ("Follow system theme", Some(sv.theme_auto), None),
            _ => ("", None, None),
        };
        (label.to_string(), toggled, value)
    }

    /// the right-side plugin dock: a flat instrument panel listing each Tier-1
    /// widget (title in the accent color, then its text lines). drawn in the
    /// content band, to the right of the reflowed panes
    /// draw the input-to-photon latency line bottom-left on a faint backing rect
    fn draw_latency_hud(&mut self, out: &mut Vec<Instance>, track: f32) {
        let Some(line) = self.latency_hud.clone() else {
            return;
        };
        let s = self.scale;
        let chrome_h = self.atlas.metrics(FontId::Chrome).cell_h;
        let pad = tokens::px(tokens::SPACE_S, s);
        let tw = self.text_w(FontId::Chrome, &line, track);
        let (bw, bh) = (tw + pad * 2.0, chrome_h + pad);
        let bx = pad;
        let by = (self.config.height as f32 - bh - pad).max(0.0);
        Self::push_rect(out, bx, by, bw, bh, self.palette.ink0, 0.72);
        Self::stroke_rect(out, (bx, by, bw, bh), s.max(1.0), self.palette.rule2);
        let ty = (by + (bh - chrome_h) / 2.0).round();
        let _ = Self::draw_text(&mut self.atlas, out, FontId::Chrome, bx + pad, ty, &line, self.palette.paper, 1.0, track);
    }

    #[allow(non_snake_case)]
    fn draw_dock(&mut self, out: &mut Vec<Instance>, track: f32) {
        let s = self.scale;
        let hair = s.max(1.0);
        let dock_w = self.dock_w();
        let (cx, cy, cw, ch) = self.content_rect();
        // the dock sits just right of the content rect, filling the carved band
        let dx = (cx + cw).round();
        let dw = (dock_w - self.pad).max(1.0);
        let chrome_h = self.atlas.metrics(FontId::Chrome).cell_h;

        let INK_1 = self.palette.ink1;
        let RULE = self.palette.rule;
        let TEXT_2 = self.palette.text2;
        let QUIET = self.quiet(INK_1);

        // panel ground + a left hairline that reads as the seam to the terminal
        Self::push_rect(out, dx, cy, dw, ch, INK_1, 1.0);
        Self::push_rect(out, dx, cy, hair, ch, RULE, 1.0);

        let pad = tokens::px(tokens::SPACE_M, s);
        let row = (chrome_h + tokens::px(tokens::SPACE_XS + tokens::SPACE_2XS, s)).round();
        let mut y = cy + pad;
        self.dock_hitboxes.clear();
        // Borrow the widget data while drawing into the separate atlas.
        for (i, DockWidget { title, lines, draw, canvas_h }) in self.dock.iter().enumerate() {
            let band_top = if i == 0 { cy } else { y - pad * 0.5 };
            if i > 0 {
                let ry = (y - pad * 0.5).round();
                Self::push_rect(out, dx + pad, ry, dw - pad * 2.0, hair, RULE, 1.0);
            }
            // widget titles read like the settings section heads: small caps
            let small_h = self.atlas.metrics(FontId::Small).cell_h;
            let key_track = self.key_track();
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Small, dx + pad, (y + (chrome_h - small_h) / 2.0).round(), &title.to_uppercase(), QUIET, 1.0, key_track);
            y += row;
            // Tier-2 canvas: paint the plugin's immediate-mode primitives in a
            // bounded box, each clipped so a plugin can't paint outside its widget
            if !draw.is_empty() {
                let avail = (cy + ch - y - pad * 0.5).max(0.0);
                let bh = (canvas_h.unwrap_or(72.0) * s).min(avail);
                if bh >= 1.0 {
                    Self::draw_canvas(&mut self.atlas, &self.palette, out, draw, (dx + pad, y.round(), (dw - pad * 2.0).max(1.0), bh), track);
                    y += bh + pad * 0.5;
                }
            }
            for line in lines {
                if y > cy + ch - row {
                    break; // clip to dock height; no scroll in v1
                }
                let _ = Self::draw_text(&mut self.atlas, out, FontId::Chrome, dx + pad, y.round(), line, TEXT_2, 1.0, track);
                y += row;
            }
            y += pad * 0.5;
            self.dock_hitboxes.push((dx, band_top, dw, (y - band_top).max(0.0)));
        }
    }

    /// paint a Tier-2 draw list into the pixel box (bx,by,bw,bh); each primitive's
    /// normalized coords map into the box and are clipped to it
    fn draw_canvas(atlas: &mut GlyphAtlas, palette: &Palette, out: &mut Vec<Instance>, draw: &[DockDraw], rect: (f32, f32, f32, f32), track: f32) {
        let (bx, by, bw, bh) = rect;
        let m = atlas.metrics(FontId::Chrome);
        let adv = m.cell_w + track;
        for cmd in draw {
            match cmd {
                DockDraw::Rect { x, y, w, h, color } => {
                    if let Some((rx, ry, rw, rh)) = canvas_rect_px((bx, by, bw, bh), *x, *y, *w, *h) {
                        let c = resolve_dock_color(palette, color);
                        Self::push_rect(out, rx.round(), ry.round(), rw, rh, c, 1.0);
                    }
                }
                DockDraw::Text { x, y, text, color } => {
                    let tx = bx + x * bw;
                    let ty = (by + y * bh).round();
                    // clip vertically; truncate horizontally to the box width
                    if ty >= by && ty + m.cell_h <= by + bh + 0.5 {
                        let room = ((bx + bw - tx) / adv).floor().max(0.0) as usize;
                        if room > 0 {
                            let clipped: String = text.chars().take(room).collect();
                            let c = resolve_dock_color(palette, color);
                            let _ = Self::draw_text(atlas, out, FontId::Chrome, tx, ty, &clipped, c, 1.0, track);
                        }
                    }
                }
            }
        }
    }

    /// parse "#rgb" or "#rrggbb" (leading # already stripped) into an Rgb
    fn parse_hex_rgb(hex: &str) -> Option<Rgb> {
        let h = hex.as_bytes();
        let nib = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        };
        match h.len() {
            3 => Some(Rgb::new(nib(h[0])? * 17, nib(h[1])? * 17, nib(h[2])? * 17)),
            6 => Some(Rgb::new(
                nib(h[0])? * 16 + nib(h[1])?,
                nib(h[2])? * 16 + nib(h[3])?,
                nib(h[4])? * 16 + nib(h[5])?,
            )),
            _ => None,
        }
    }

    /// right-click pane context menu: a small panel of pane actions at the click
    #[allow(non_snake_case)]
    /// the welcome: the app badge settles in at the center of the content,
    /// winks once, and dissolves; three key hints fade in under it and stay
    /// until the first keystroke
    fn draw_welcome(&mut self, out: &mut Vec<Instance>) {
        let Some((start, gone)) = self.welcome else {
            return;
        };
        let t = start.elapsed().as_secs_f32();
        let out_a = gone.map_or(1.0, |g| 1.0 - motion::ease_out(motion::progress(g, motion::WELCOME_OUT)));
        if out_a <= 0.0 {
            self.welcome = None;
            return;
        }
        let px = |pt| tokens::px(pt, self.scale);
        let (cx, cy, cw, ch) = self.content_rect();
        let mid_x = cx + cw / 2.0;
        let badge = px(tokens::WELCOME_BADGE);
        let badge_y = (cy + ch * 0.40 - badge / 2.0).round();

        let dissolve = ((t - motion::WELCOME_DISSOLVE_AT) / motion::WELCOME_DISSOLVE).clamp(0.0, 1.0);
        let badge_a = motion::ease_out((t / motion::WELCOME_IN).min(1.0)) * (1.0 - motion::ease_out(dissolve)) * out_a;
        if badge_a > 0.0 {
            // the wink: the mark squeezes shut and opens again, once
            let w = (t - motion::WELCOME_WINK_AT) / motion::WELCOME_WINK;
            let squash = if motion::reduced() || !(0.0..1.0).contains(&w) { 1.0 } else { 1.0 - 0.8 * (w * std::f32::consts::PI).sin() };
            // settling in and dissolving both drift the mark a touch smaller
            let grow = if motion::reduced() { 1.0 } else { 0.94 + 0.06 * motion::ease_out((t / motion::WELCOME_IN).min(1.0)) - 0.08 * dissolve };
            let (bw, bh) = (badge * grow, badge * grow * squash);
            out.push(Instance {
                pos: [(mid_x - bw / 2.0).round(), (badge_y + (badge - bh) / 2.0).round()],
                size: [bw, bh],
                uv_min: [0.0, 0.0],
                uv_max: [1.0, 1.0],
                color: [1.0, 1.0, 1.0, badge_a],
                kind: 2,
                shape: [0.0; 3],
            });
        }

        let hints_a = motion::ease_out(((t - motion::WELCOME_HINTS_AT) / 0.3).clamp(0.0, 1.0)) * out_a;
        if hints_a <= 0.0 {
            return;
        }
        let hints = [("Ctrl+P", "commands"), ("Ctrl+Shift+E", "split"), ("Ctrl+,", "settings")];
        let small_track = self.track_for(FontId::Small);
        let key_track = self.key_track();
        let inner = px(tokens::SPACE_S);
        let gap = px(tokens::SPACE_XL);
        let widths: Vec<f32> = hints
            .iter()
            .map(|(k, v)| self.text_w(FontId::Small, k, key_track) + inner + self.text_w(FontId::Small, v, small_track))
            .collect();
        let total = widths.iter().sum::<f32>() + gap * (hints.len() as f32 - 1.0);
        let mut x = (mid_x - total / 2.0).round();
        let y = (badge_y + badge + px(tokens::SPACE_XL)).round();
        let (key_c, val_c) = (self.palette.text2, self.quiet(self.palette.bg));
        for ((k, v), w) in hints.iter().zip(&widths) {
            let vx = Self::draw_text(&mut self.atlas, out, FontId::Small, x, y, k, key_c, hints_a, key_track) + inner;
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Small, vx, y, v, val_c, hints_a, small_track);
            x += w + gap;
        }
    }

    /// the shared overlay surface: a layered soft shadow, rounded fill,
    /// hairline edge, and a faint highlight along the top lip
    fn overlay_frame(&self, out: &mut Vec<Instance>, rect: Rect, r: f32) {
        let t = |pt| tokens::px(pt, self.scale);
        let hair = self.scale.max(1.0);
        let p = &self.palette;
        let black = Rgb::new(0, 0, 0);
        let light = self.light();
        Self::push_shadow(out, rect, r, t(tokens::SPACE_XL), t(tokens::SPACE_M), black, if light { 0.28 } else { 0.6 });
        Self::push_shadow(out, rect, r, t(tokens::SPACE_2XS), t(tokens::SPACE_3XS), black, if light { 0.18 } else { 0.35 });
        Self::push_shape(out, rect, [r, 0.0, 0.0], p.ink1, 1.0);
        Self::push_ring(out, rect, r, hair, if light { p.rule2 } else { Rgb::new(5, 5, 5) }, 1.0);
        let (x, y, w, _) = rect;
        Self::push_rect(out, x + r, y + hair, (w - r * 2.0).max(0.0), hair, Rgb::new(255, 255, 255), 0.06);
    }

    /// the picked-row highlight, aqua in every theme, inset from the overlay
    /// edge. text on it should ease toward `PICKED_TEXT` by the same alpha
    fn row_fill(&self, out: &mut Vec<Instance>, rect: Rect, alpha: f32) {
        let t = |pt| tokens::px(pt, self.scale);
        let (x, y, w, h) = rect;
        let inset = t(tokens::SPACE_XS) + t(tokens::SPACE_2XS);
        let row = (x + inset, y + t(tokens::SPACE_3XS), w - inset * 2.0, h - t(tokens::SPACE_2XS));
        let [top, bottom] = self.skin.picked;
        Self::push_grad(out, row, t(tokens::RADIUS_ROW), (0.0, 0.0), top, alpha, bottom, alpha);
        Self::push_grad(out, row, t(tokens::RADIUS_ROW), (0.0, self.scale.max(1.0)), Rgb::new(255, 255, 255), 0.18 * alpha, Rgb::new(255, 255, 255), 0.18 * alpha);
    }

    /// light themes keep softer shadows and drawn edges
    fn light(&self) -> bool {
        let b = self.palette.bg;
        b.r as u16 + b.g as u16 + b.b as u16 > 384
    }

    #[allow(non_snake_case)]
    fn build_pane_menu(&mut self, out: &mut Vec<Instance>) {
        let Some(v) = self.pane_menu_view.as_ref() else {
            return;
        };
        let hovered = v.hovered;
        let (bx, by, mw, row_h, pad) = self.pane_menu_geom(v);
        // owned so the pane_menu_view borrow ends before the atlas is drawn into
        let items = v.items.clone();
        let accents = v.accents.clone();
        let hints = v.hints.clone();
        let disabled: Vec<bool> = (0..items.len()).map(|i| v.is_disabled(i)).collect();
        let submenu = v.submenu;
        if self.menu_hover.map(|(i, _)| i) != hovered {
            self.menu_hover = hovered.map(|i| (i, Instant::now()));
        }
        let lit = self.menu_hover.map(|(i, t)| (i, motion::ease_out(motion::progress(t, motion::HOVER_IN))));
        let t = |pt| tokens::px(pt, self.scale);
        let TEXT_2 = self.palette.text2;
        let RULE_2 = self.palette.rule2;
        let hair = self.scale.max(1.0);
        let label_h = self.atlas.metrics(FontId::Label).cell_h;
        let small_h = self.atlas.metrics(FontId::Small).cell_h;
        let small_track = self.track_for(FontId::Small);
        let QUIET = self.quiet(self.palette.ink1);
        let mh = row_h * items.len() as f32 + pad * 2.0;
        // trailing hints and the chevron mirror the label's inset from the left edge
        let right = bx + mw - pad - t(tokens::SPACE_M) + t(tokens::SPACE_XS);
        self.overlay_frame(out, (bx, by, mw, mh), t(tokens::RADIUS_OVERLAY));
        for (i, lbl) in items.iter().enumerate() {
            let ry = by + pad + row_h * i as f32;
            let off = disabled[i];
            let a = lit.filter(|(li, _)| *li == i && !off).map_or(0.0, |(_, a)| a);
            if a > 0.0 {
                self.row_fill(out, (bx, ry, mw, row_h), a);
            }
            let ty = (ry + (row_h - label_h) / 2.0).round();
            let mut lx = bx + pad + t(tokens::SPACE_M) - t(tokens::SPACE_XS);
            // color-menu rows lead with their swatch; "none" gets a hollow ring
            if !accents.is_empty() {
                let d = t(tokens::SPACE_M);
                let sy = (ry + (row_h - d) / 2.0).round();
                match accents.get(i).copied().flatten() {
                    Some(ci) => Self::push_round(out, lx, sy, d, d, d / 2.0, self.palette.ansi_color(ci), 1.0),
                    None => Self::push_ring(out, (lx, sy, d, d), d / 2.0, hair, RULE_2, 1.0),
                }
                lx += d + t(tokens::SPACE_S);
            }
            let picked = self.skin.picked_text;
            let (ink, alpha) = if off { (QUIET, 0.55) } else { (TEXT_2.lerp(picked, a), 0.85 + 0.15 * a) };
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Label, lx, ty, lbl, ink, alpha, 0.0);
            if let Some(hint) = hints.get(i).filter(|h| !h.is_empty()) {
                let hw = self.text_w(FontId::Small, hint, small_track);
                let hy = (ry + (row_h - small_h) / 2.0).round();
                let hc = if off { QUIET } else { QUIET.lerp(self.skin.picked_meta, a) };
                let _ = Self::draw_text(&mut self.atlas, out, FontId::Small, (right - hw).round(), hy, hint, hc, if off { 0.55 } else { 1.0 }, small_track);
            } else if submenu == Some(i) {
                let icon = t(tokens::ICON_SMALL);
                let rect = ((right - icon).round(), (ry + (row_h - icon) / 2.0).round(), icon, icon);
                Self::draw_icon(&mut self.atlas, out, Icon::ChevronRight, rect, icon, hair, ink, alpha);
            }
        }
    }

    fn palette_layout(&self, fonts: bool) -> PaletteLayout {
        PaletteLayout::new(
            self.config.height as f32,
            self.title_bar_h,
            self.atlas.metrics(FontId::Chrome).cell_h,
            self.scale,
            fonts,
        )
    }

    pub(crate) fn palette_visible_rows(&self, selected: usize, total: usize, fonts: bool) -> std::ops::Range<usize> {
        self.palette_layout(fonts).window(selected, total)
    }

    /// command-palette overlay: search input + filtered action list with each
    /// row's shortcut on the right
    #[allow(non_snake_case)]
    fn build_palette(&mut self, out: &mut Vec<Instance>, track: f32) {
        self.palette_geom = None;
        let Some(pv) = self.palette_view.as_ref() else {
            return;
        };
        let query = pv.query.as_str();
        // Window around the selection using only the rows that fit. Clicks
        // still map back through `first` to absolute indices.
        let total = pv.items.len();
        let layout = self.palette_layout(pv.scope == "fonts");
        let visible = layout.window(pv.selected, total);
        let first = visible.start;
        let items = &pv.items[visible];
        let selected = pv.selected;
        let scope = pv.scope;
        let INK_0 = self.palette.ink0;
        let RULE_2 = self.palette.rule2;
        let MUTE = self.palette.mute;
        let TEXT_2 = self.palette.text2;
        let PAPER = self.palette.paper;
        let QUIET = self.quiet(self.palette.ink1);
        let s = self.scale;
        let t = |pt| tokens::px(pt, s);
        let hair = s.max(1.0);
        let w = self.config.width as f32;
        let h = self.config.height as f32;
        let chrome_h = self.atlas.metrics(FontId::Chrome).cell_h;
        let small_h = self.atlas.metrics(FontId::Small).cell_h;
        let key_track = self.key_track();
        let small_track = self.track_for(FontId::Small);

        Self::push_rect(out, 0.0, 0.0, w, h, INK_0, 0.45);
        let bw = t(tokens::PALETTE_W).min(w - t(tokens::SPACE_2XL) * 2.0);
        let bx = ((w - bw) / 2.0).round();
        let by = layout.top;
        let row_h = layout.row_h;
        let bh = layout.panel_height(items.len());
        // remember the box + row pitch + window offset so clicks can land on
        // entries and resolve to absolute list indices
        self.palette_geom = Some(((bx, by, bw, bh), row_h, items.len(), first));
        self.overlay_frame(out, (bx, by, bw, bh), t(tokens::RADIUS_OVERLAY));

        let pad = t(tokens::SPACE_L);
        // search input row: magnifier, the scope as a small-caps tag, the query
        let iy = (by + (row_h - chrome_h) / 2.0).round();
        let icon = t(tokens::ICON + 2.0);
        Self::draw_icon(&mut self.atlas, out, Icon::Search, (bx + pad, by, icon, row_h), icon, hair, MUTE, 1.0);
        let tag = scope.to_ascii_uppercase();
        let tag_x = bx + pad + icon + t(tokens::SPACE_M);
        let qx = Self::draw_text(&mut self.atlas, out, FontId::Small, tag_x, (by + (row_h - small_h) / 2.0).round(), &tag, QUIET, 1.0, key_track)
            + t(tokens::SPACE_M);
        let qend = if query.is_empty() {
            let hint = match scope {
                "tabs" => "switch to a tab",
                "fonts" => "pick a font",
                _ => "type a command",
            };
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Chrome, qx + t(tokens::SPACE_XS), iy, hint, QUIET, 1.0, track);
            qx
        } else {
            Self::draw_text(&mut self.atlas, out, FontId::Chrome, qx, iy, query, TEXT_2, 1.0, track)
        };
        Self::push_round(out, qend + t(tokens::SPACE_3XS), iy + t(tokens::SPACE_3XS), t(tokens::SPACE_2XS), chrome_h - t(tokens::SPACE_2XS), t(tokens::SPACE_3XS), PAPER, 1.0);
        Self::push_rect(out, bx + hair, by + row_h, bw - hair * 2.0, hair, RULE_2, 0.7);

        if items.is_empty() {
            let ty = (by + row_h + (row_h - chrome_h) / 2.0).round();
            let noun = match scope {
                "tabs" => "tabs",
                "fonts" => "fonts",
                _ => "commands",
            };
            let msg = format!("No {noun} match \"{}\"", truncate_tail(query, 32));
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Chrome, bx + pad, ty, &msg, QUIET, 1.0, track);
        }
        for (idx, lbl) in items.iter().enumerate() {
            let hint = pv.hints.get(first + idx).map_or("", String::as_str);
            let ry = by + row_h * (idx as f32 + 1.0) + t(tokens::SPACE_XS);
            let is_sel = first + idx == selected;
            if is_sel {
                self.row_fill(out, (bx, ry, bw, row_h), 1.0);
            }
            // tab titles stay in the mono, like the tab strip they mirror
            let (font, ftrack) = if scope == "tabs" { (FontId::Chrome, track) } else { (FontId::Label, 0.0) };
            let ty = (ry + (row_h - self.atlas.metrics(font).cell_h) / 2.0).round();
            let hint_w = if hint.is_empty() { 0.0 } else { self.text_w(FontId::Small, hint, small_track) };
            let room = bw - pad * 2.0 - hint_w - if hint_w > 0.0 { t(tokens::SPACE_L) } else { 0.0 };
            let shown = self.fit_tail(font, lbl, room, ftrack);
            let picked = self.skin.picked_text;
            let (lc, hc) = if is_sel { (picked, self.skin.picked_meta) } else { (TEXT_2, QUIET) };
            let _ = Self::draw_text(&mut self.atlas, out, font, bx + pad, ty, &shown, lc, if is_sel { 1.0 } else { 0.8 }, ftrack);
            if hint_w > 0.0 {
                let hy = (ry + (row_h - small_h) / 2.0).round();
                let _ = Self::draw_text(&mut self.atlas, out, FontId::Small, bx + bw - pad - hint_w, hy, hint, hc, 1.0, small_track);
            }
        }
        if layout.font_preview {
            let py = by + row_h * (items.len().max(1) as f32 + 1.0) + t(tokens::SPACE_XS);
            Self::push_rect(out, bx + hair, py, bw - hair * 2.0, hair, RULE_2, 0.7);
            let sample = "Aa  0O  1l  {} []  -> !=";
            let sample_w = self.text_w(FontId::Content, sample, 0.0);
            let content_h = self.atlas.metrics(FontId::Content).cell_h;
            let sx = (bx + (bw - sample_w) / 2.0).round();
            let sy = (py + (row_h - content_h) / 2.0).round();
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Content, sx, sy, sample, PAPER, 1.0, 0.0);
        }
        // more rows exist above/below the window: a dim position in the corner
        if total > items.len() {
            let hint = format!("{}/{}", selected + 1, total);
            let hw = self.text_w(FontId::Small, &hint, small_track);
            let ty = (by + (row_h - small_h) / 2.0).round();
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Small, bx + bw - pad - hw, ty, &hint, QUIET, 1.0, small_track);
        }
    }

    /// find-in-scrollback overlay: a single search box pinned below the title
    /// bar showing the query and match position; matches are highlighted in the
    /// grid by draw_grid, this only draws the input box
    #[allow(non_snake_case)]
    fn build_find(&mut self, out: &mut Vec<Instance>, track: f32) {
        self.find_btns = None;
        let Some(fv) = self.find_view.as_ref() else {
            return;
        };
        let query = fv.query.as_str();
        let count = fv.count;
        let current = fv.current;
        let capped = fv.capped;
        let toggles = [(fv.case_on, "Aa"), (fv.regex_on, ".*")];
        let bad = fv.bad;
        let INK_1 = self.palette.ink1;
        let MUTE = self.palette.mute;
        let QUIET = self.quiet(INK_1);
        let s = self.scale;
        let t = |pt| tokens::px(pt, s);
        let hair = s.max(1.0);
        let w = self.config.width as f32;
        let chrome_h = self.atlas.metrics(FontId::Chrome).cell_h;
        let small_h = self.atlas.metrics(FontId::Small).cell_h;
        let small_track = self.track_for(FontId::Small);
        let bw = t(tokens::FIND_W).min(w - t(tokens::SPACE_2XL) * 2.0);
        let bx = ((w - bw) / 2.0).round();
        let by = (self.title_bar_h + t(tokens::SPACE_M)).round();
        let bh = chrome_h + t(tokens::SPACE_L) + t(tokens::SPACE_XS);
        self.overlay_frame(out, (bx, by, bw, bh), t(tokens::RADIUS_OVERLAY));
        let pad = t(tokens::SPACE_M);
        let iy = (by + (bh - chrome_h) / 2.0).round();
        // right cluster: case and regex toggles, prev / next / close buttons,
        // with the counter to their left. rects are remembered so clicks land on them
        let btn = (bh - t(tokens::SPACE_S)).round();
        let bgap = t(tokens::SPACE_2XS);
        let byy = (by + (bh - btn) / 2.0).round();
        let close_r = (bx + bw - t(tokens::SPACE_XS) - btn, byy, btn, btn);
        let next_r = (close_r.0 - btn - bgap, byy, btn, btn);
        let prev_r = (next_r.0 - btn - bgap, byy, btn, btn);
        let rx_r = (prev_r.0 - btn - bgap - t(tokens::SPACE_XS), byy, btn, btn);
        let case_r = (rx_r.0 - btn - bgap, byy, btn, btn);
        self.find_btns = Some([rx_r, prev_r, next_r, close_r, case_r]);
        let chip_r = t(tokens::RADIUS_ROW);
        for (r, (on, label)) in [case_r, rx_r].into_iter().zip(toggles) {
            if on {
                Self::push_gel(out, r, chip_r, self.skin.accent_pressed, 1.0);
                Self::push_ring(out, r, chip_r, hair, self.skin.accent_edge, 1.0);
            }
            let lw = self.text_w(FontId::Small, label, small_track);
            let ink = if on { self.skin.picked_text } else { QUIET };
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Small, (r.0 + (r.2 - lw) / 2.0).round(), (r.1 + (r.3 - small_h) / 2.0).round(), label, ink, 1.0, small_track);
        }
        let icon = t(tokens::ICON - 1.0);
        let glyph = crate::color::apply_min_contrast(MUTE, INK_1, tokens::ICON_CONTRAST);
        Self::draw_icon(&mut self.atlas, out, Icon::ChevronUp, prev_r, icon, hair, glyph, 1.0);
        Self::draw_icon(&mut self.atlas, out, Icon::Chevron, next_r, icon, hair, glyph, 1.0);
        Self::draw_icon(&mut self.atlas, out, Icon::Close, close_r, t(tokens::ICON_SMALL), hair, glyph, 1.0);
        let info = if bad {
            Cow::Borrowed("bad pattern")
        } else if count == 0 {
            if query.is_empty() {
                Cow::Borrowed("")
            } else if capped {
                Cow::Borrowed("search incomplete")
            } else {
                Cow::Borrowed("no matches")
            }
        } else {
            Cow::Owned(format!("{}/{}{}", current + 1, count, if capped { "+" } else { "" }))
        };
        let iw = if info.is_empty() { 0.0 } else { self.text_w(FontId::Small, &info, small_track) };
        let right_edge = case_r.0 - t(tokens::SPACE_S);
        // the query sits in an inset search well spanning the bar up to the buttons
        let inset = t(tokens::SPACE_XS);
        let well = (bx + inset, by + inset, right_edge + t(tokens::SPACE_XS) - bx - inset, bh - inset * 2.0);
        let ink = self.push_well(out, well, (well.3 / 2.0).round(), false);
        let well_bg = if self.light() && self.skin.gloss { Rgb::new(255, 255, 255) } else { self.skin.well };
        let well_quiet = self.quiet(well_bg);
        let search = t(tokens::ICON + 1.0);
        Self::draw_icon(&mut self.atlas, out, Icon::Search, (bx + pad, by, search, bh), search, hair, well_quiet, 1.0);
        let qx = bx + pad + search + t(tokens::SPACE_S);
        // elide the head of an overlong query so the tail being typed stays
        // visible and never collides with the counter or the buttons
        let cw = self.atlas.metrics(FontId::Chrome).cell_w + track;
        let avail = (right_edge - iw - t(tokens::SPACE_M)) - qx;
        let shown = truncate_head(query, (avail / cw).floor().max(2.0) as usize);
        let danger = crate::color::apply_min_contrast(self.skin.danger, well_bg, tokens::TEXT_CONTRAST);
        let qend = Self::draw_text(&mut self.atlas, out, FontId::Chrome, qx, iy, &shown, if bad { danger } else { ink }, 1.0, track);
        Self::push_round(out, qend + t(tokens::SPACE_3XS), iy + t(tokens::SPACE_3XS), t(tokens::SPACE_2XS), chrome_h - t(tokens::SPACE_2XS), t(tokens::SPACE_3XS), ink, 1.0);
        if !info.is_empty() {
            let c = if bad { danger } else { well_quiet };
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Small, right_edge - iw, (by + (bh - small_h) / 2.0).round(), &info, c, 1.0, small_track);
        }
    }

    /// absolute item index under a point (None outside the item rows); the
    /// visible rows are a window into the full list, so the offset is added back
    pub fn palette_row_at(&self, x: f32, y: f32) -> Option<usize> {
        let ((bx, by, bw, _), row_h, n, first) = self.palette_geom?;
        if x < bx || x >= bx + bw {
            return None;
        }
        // rows start a small gap below the input row's separator
        let rel = y - (by + row_h + tokens::px(tokens::SPACE_XS, self.scale));
        if rel < 0.0 {
            return None;
        }
        let i = (rel / row_h) as usize;
        (i < n).then_some(first + i)
    }

    /// whether a point is inside the open palette's box
    pub fn palette_contains(&self, x: f32, y: f32) -> bool {
        self.palette_geom.map(|(r, ..)| in_rect(x, y, r)).unwrap_or(false)
    }

    /// find-bar button under a point: 0 regex toggle, 1 prev, 2 next, 3 close,
    /// 4 match case
    pub fn find_btn_at(&self, x: f32, y: f32) -> Option<u8> {
        self.find_btns?.iter().position(|&r| in_rect(x, y, r)).map(|i| i as u8)
    }

    /// modal confirm box: centered panel with the prompt on top and a key hint
    /// below. blocking is enforced by the app's key-capture, not here; shared by
    /// the paste guard and other yes/no prompts
    fn build_confirm(&mut self, out: &mut Vec<Instance>, track: f32) {
        let Some(cv) = self.confirm_view.as_ref() else {
            return;
        };
        let (prompt, buttons) = (cv.prompt.clone(), cv.buttons);
        self.dialog(out, track, &prompt, None, buttons);
    }

    /// the tab-rename field: a centered box with the editable name + a caret
    fn build_rename(&mut self, out: &mut Vec<Instance>, track: f32) {
        let Some(rv) = self.rename_view.as_ref() else {
            return;
        };
        let buf = rv.buf.clone();
        self.dialog(out, track, "Rename tab", Some(&buf), ("rename", "cancel"));
    }

    /// a small centered dialog: a title line, an optional text field with a
    /// caret, and a cancel + default gel button pair, sized to its content.
    /// enter and esc answer it too
    fn dialog(&mut self, out: &mut Vec<Instance>, track: f32, title: &str, field: Option<&str>, buttons: (&str, &str)) {
        let s = self.scale;
        let t = |pt| tokens::px(pt, s);
        let hair = s.max(1.0);
        let w = self.config.width as f32;
        let h = self.config.height as f32;
        let chrome_h = self.atlas.metrics(FontId::Chrome).cell_h;
        let label_h = self.atlas.metrics(FontId::Label).cell_h;
        let pad = t(tokens::SPACE_XL);
        let field_h = chrome_h + t(tokens::SPACE_M);
        let gap = t(tokens::SPACE_M);
        let btn_h = t(tokens::BUTTON_H);
        let btn_w = |r: &Self, l: &str| (r.text_w(FontId::Label, l, 0.0) + t(tokens::SPACE_L) * 2.0).max(t(tokens::BUTTON_MIN_W)).round();
        let (yes, no) = buttons;
        let (yes_w, no_w) = (btn_w(self, yes), btn_w(self, no));
        let content_w = self
            .text_w(FontId::Label, title, 0.0)
            .max(yes_w + no_w + t(tokens::SPACE_S))
            .max(field.map_or(0.0, |f| self.text_w(FontId::Chrome, f, track) + t(tokens::SPACE_L) * 2.0));
        let bw = (content_w + pad * 2.0).clamp(t(tokens::DIALOG_MIN_W), t(tokens::DIALOG_MAX_W).min(w - t(tokens::SPACE_2XL) * 2.0)).round();
        let bh = (pad * 2.0 + label_h + gap * 2.0 + btn_h + field.map_or(0.0, |_| field_h + gap)).round();
        let bx = ((w - bw) / 2.0).round();
        let by = ((h - bh) / 2.0).round().max(self.title_bar_h + t(tokens::SPACE_M));
        Self::push_rect(out, 0.0, 0.0, w, h, self.palette.ink0, 0.35);
        self.overlay_frame(out, (bx, by, bw, bh), t(tokens::RADIUS_OVERLAY));
        let mut y = by + pad;
        let _ = Self::draw_text(&mut self.atlas, out, FontId::Label, bx + pad, y, title, self.palette.paper, 1.0, 0.0);
        y += label_h + gap;
        if let Some(text) = field {
            let fr = (bx + pad, y, bw - pad * 2.0, field_h);
            let ink = self.push_well(out, fr, t(tokens::RADIUS_FIELD), true);
            let cw = self.atlas.metrics(FontId::Chrome).cell_w + track;
            let shown = truncate_head(text, ((fr.2 - t(tokens::SPACE_L) * 2.0) / cw).floor().max(2.0) as usize);
            let ty = (y + (field_h - chrome_h) / 2.0).round();
            let end = Self::draw_text(&mut self.atlas, out, FontId::Chrome, fr.0 + t(tokens::SPACE_M), ty, &shown, ink, 1.0, track);
            Self::push_round(out, end + t(tokens::SPACE_3XS), ty + t(tokens::SPACE_3XS), t(tokens::SPACE_2XS), chrome_h - t(tokens::SPACE_2XS), t(tokens::SPACE_3XS), ink, 1.0);
            y += field_h + gap;
        }
        y += gap;
        let yes_r = (bx + bw - pad - yes_w, y, yes_w, btn_h);
        let no_r = (yes_r.0 - t(tokens::SPACE_S) - no_w, y, no_w, btn_h);
        for (r, label, default) in [(no_r, no, false), (yes_r, yes, true)] {
            Self::push_button(&self.skin, out, r, t(tokens::RADIUS_BUTTON), hair, default, false, 1.0);
            let lx = (r.0 + (r.2 - self.text_w(FontId::Label, label, 0.0)) / 2.0).round();
            let ly = (r.1 + (r.3 - label_h) / 2.0).round();
            Self::engrave(&self.skin, &mut self.atlas, out, FontId::Label, lx, ly, label, hair, 0.0);
            let ink = if default { self.skin.picked_text } else { self.skin.gel_text };
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Label, lx, ly, label, ink, 1.0, 0.0);
        }
        self.dialog_btns = Some((no_r, yes_r));
    }

    /// dialog button under a point: Some(true) for the default, Some(false)
    /// for cancel
    pub fn dialog_btn_at(&self, x: f32, y: f32) -> Option<bool> {
        let (no, yes) = self.dialog_btns?;
        if in_rect(x, y, yes) {
            Some(true)
        } else if in_rect(x, y, no) {
            Some(false)
        } else {
            None
        }
    }

    /// the open overlays as accessibility panels, bottom to top, placed where
    /// they were last drawn
    pub fn a11y_panels(&self) -> Vec<crate::a11y::Panel> {
        use crate::a11y::{rect, Item, Layer, Panel, INPUT, LIST, PANEL, STATUS, CLOSE};
        use accesskit::Role;
        let button = |id: u32, label: &str, bounds: Option<Rect>, toggled: Option<bool>| Item {
            id,
            role: Role::Button,
            label: label.to_string(),
            bounds: bounds.map(rect),
            toggled,
            click: true,
            ..Default::default()
        };
        let mut panels = Vec::new();
        if let Some(fv) = self.find_view.as_ref() {
            let status = if fv.bad {
                "bad pattern".to_string()
            } else if fv.query.is_empty() {
                String::new()
            } else if fv.count == 0 {
                if fv.capped { "search incomplete" } else { "no matches" }.to_string()
            } else {
                format!("match {} of {}{}", fv.current + 1, fv.count, if fv.capped { " or more" } else { "" })
            };
            let btns = self.find_btns;
            panels.push(Panel {
                layer: Layer::Find,
                focus: Some(INPUT),
                root: Item {
                    id: PANEL,
                    role: Role::Group,
                    label: "Find".to_string(),
                    children: vec![
                        Item { id: INPUT, role: Role::SearchInput, label: "Find".to_string(), value: Some(fv.query.clone()), ..Default::default() },
                        Item { id: STATUS, role: Role::Status, label: status, live: Some(accesskit::Live::Polite), ..Default::default() },
                        button(4, "Match case", btns.map(|b| b[4]), Some(fv.case_on)),
                        button(0, "Regular expression", btns.map(|b| b[0]), Some(fv.regex_on)),
                        button(1, "Previous match", btns.map(|b| b[1]), None),
                        button(2, "Next match", btns.map(|b| b[2]), None),
                        button(3, "Close find", btns.map(|b| b[3]), None),
                    ],
                    ..Default::default()
                },
            });
        }
        if let Some(mv) = self.market_view.as_ref() {
            let hit = |h: MarketHit| self.market_hits.iter().find(|(_, x)| *x == h).map(|(r, _)| *r);
            let total = mv.rows.len();
            let options = mv
                .rows
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    let id = i as u32 * 2;
                    let mut description = r.description.clone();
                    if !r.permissions.is_empty() {
                        description = format!("{description}. permissions: {}", r.permissions.join(", "));
                    }
                    let chip = if r.installed { "Enabled" } else { "Install" };
                    Item {
                        id,
                        role: Role::ListBoxOption,
                        label: format!("{} {}", r.name, r.version),
                        description: Some(description),
                        bounds: hit(MarketHit::Card(i)).map(rect),
                        selected: Some(i == mv.selected),
                        position: Some((i + 1, total)),
                        click: true,
                        children: vec![button(id + 1, chip, hit(MarketHit::Chip(i)), r.installed.then_some(r.enabled))],
                        ..Default::default()
                    }
                })
                .collect();
            let status = if mv.loading {
                "Fetching the catalog\u{2026}".to_string()
            } else if mv.fetch_failed {
                "Couldn't reach the plugin catalog.".to_string()
            } else if total == 0 {
                "No plugins in the catalog yet.".to_string()
            } else {
                mv.status.clone()
            };
            panels.push(Panel {
                layer: Layer::Market,
                focus: Some(if total == 0 { PANEL } else { mv.selected.min(total - 1) as u32 * 2 }),
                root: Item {
                    id: PANEL,
                    role: Role::Dialog,
                    label: "Plugins".to_string(),
                    modal: true,
                    children: vec![
                        button(CLOSE, "Close plugins", hit(MarketHit::Close), None),
                        Item { id: LIST, role: Role::ListBox, label: "Plugins".to_string(), children: options, ..Default::default() },
                        Item { id: STATUS, role: Role::Status, label: status, live: Some(accesskit::Live::Polite), ..Default::default() },
                    ],
                    ..Default::default()
                },
            });
        }
        if let Some(pv) = self.palette_view.as_ref() {
            let total = pv.items.len();
            let visible = self.palette_visible_rows(pv.selected, total, pv.scope == "fonts");
            let first = visible.start;
            let geom = self.palette_geom;
            let gap = tokens::px(tokens::SPACE_XS, self.scale);
            let options = visible
                .map(|i| Item {
                    id: i as u32,
                    role: Role::ListBoxOption,
                    label: pv.items[i].as_ref().to_owned(),
                    shortcut: pv.hints.get(i).cloned(),
                    bounds: geom.map(|((bx, by, bw, _), row_h, ..)| rect((bx, by + row_h * (i - first + 1) as f32 + gap, bw, row_h))),
                    selected: Some(i == pv.selected),
                    position: Some((i + 1, total)),
                    click: true,
                    ..Default::default()
                })
                .collect();
            let label = match pv.scope {
                "tabs" => "Switch to tab",
                "fonts" => "Choose font",
                _ => "Command palette",
            };
            panels.push(Panel {
                layer: Layer::Palette,
                focus: Some(INPUT),
                root: Item {
                    id: PANEL,
                    role: Role::Dialog,
                    label: label.to_string(),
                    modal: true,
                    bounds: geom.map(|(r, ..)| rect(r)),
                    children: vec![
                        Item {
                            id: INPUT,
                            role: Role::EditableComboBox,
                            label: label.to_string(),
                            value: Some(pv.query.clone()),
                            bounds: geom.map(|((bx, by, bw, _), row_h, ..)| rect((bx, by, bw, row_h))),
                            active: (total > 0).then_some(pv.selected as u32),
                            ..Default::default()
                        },
                        Item { id: LIST, role: Role::ListBox, label: label.to_string(), children: options, ..Default::default() },
                    ],
                    ..Default::default()
                },
            });
        }
        if let Some(mv) = self.pane_menu_view.as_ref() {
            let (bx, by, mw, row_h, pad) = self.pane_menu_geom(mv);
            let radio = !mv.accents.is_empty();
            let total = mv.items.len();
            let items = mv
                .items
                .iter()
                .enumerate()
                .map(|(i, label)| {
                    let (label, checked) = label.strip_suffix(" \u{f00c}").map_or((label.as_str(), false), |l| (l, true));
                    Item {
                        id: i as u32,
                        role: if radio { Role::MenuItemRadio } else { Role::MenuItem },
                        label: label.to_string(),
                        bounds: Some(rect((bx, by + pad + row_h * i as f32, mw, row_h))),
                        toggled: radio.then_some(checked),
                        position: Some((i + 1, total)),
                        shortcut: mv.hints.get(i).cloned(),
                        disabled: mv.is_disabled(i),
                        popup: mv.submenu == Some(i),
                        click: !mv.is_disabled(i),
                        ..Default::default()
                    }
                })
                .collect();
            panels.push(Panel {
                layer: Layer::Menu,
                focus: Some(mv.hovered.map_or(PANEL, |i| i as u32)),
                root: Item {
                    id: PANEL,
                    role: Role::Menu,
                    label: "Menu".to_string(),
                    bounds: Some(rect((bx, by, mw, row_h * total as f32 + pad * 2.0))),
                    children: items,
                    ..Default::default()
                },
            });
        }
        // a confirm answers before a rename, matching the app's key routing
        let dialog = if let Some(cv) = self.confirm_view.as_ref() {
            Some((cv.prompt.as_str(), None, cv.buttons))
        } else {
            self.rename_view.as_ref().map(|rv| ("Rename tab", Some(rv.buf.clone()), ("rename", "cancel")))
        };
        if let Some((title, field, (yes, no))) = dialog {
            let btns = self.dialog_btns;
            let mut children = Vec::new();
            let focus = if let Some(buf) = field {
                children.push(Item { id: INPUT, role: Role::TextInput, label: "Tab name".to_string(), value: Some(buf), ..Default::default() });
                INPUT
            } else {
                1
            };
            children.push(button(0, no, btns.map(|b| b.0), None));
            children.push(Item { role: Role::DefaultButton, ..button(1, yes, btns.map(|b| b.1), None) });
            panels.push(Panel {
                layer: Layer::Dialog,
                focus: Some(focus),
                root: Item {
                    id: PANEL,
                    role: if self.confirm_view.is_some() { Role::AlertDialog } else { Role::Dialog },
                    label: title.to_string(),
                    modal: true,
                    children,
                    ..Default::default()
                },
            });
        }
        if self.settings_open {
            let order = self.chrome_targets();
            let children = order
                .iter()
                .enumerate()
                .map(|(i, (hot, r))| {
                    let (label, toggled, value) = self.settings_a11y(*hot);
                    Item {
                        id: i as u32,
                        role: if toggled.is_some() { Role::CheckBox } else { Role::Button },
                        label,
                        value,
                        toggled,
                        bounds: Some(rect(*r)),
                        click: true,
                        ..Default::default()
                    }
                })
                .collect();
            let focus = self.chrome_focus.and_then(|f| order.iter().position(|(h, _)| *h == f)).map(|i| i as u32);
            panels.push(Panel {
                layer: Layer::Settings,
                focus,
                root: Item { id: PANEL, role: Role::Dialog, label: "Settings".to_string(), children, ..Default::default() },
            });
        }
        if let Some(notice) = self.notice.as_ref() {
            let root = if self.notice_error {
                Item {
                    id: PANEL,
                    role: Role::Alert,
                    label: notice.clone(),
                    description: Some("activate to dismiss".to_string()),
                    bounds: self.notice_hit.map(rect),
                    click: true,
                    live: Some(accesskit::Live::Assertive),
                    ..Default::default()
                }
            } else {
                Item { id: PANEL, role: Role::Status, label: notice.clone(), live: Some(accesskit::Live::Polite), ..Default::default() }
            };
            panels.push(Panel { layer: Layer::Notice, focus: None, root });
        }
        panels
    }

    /// plugins marketplace overlay: a centered panel listing installed + catalog
    /// plugins, each as name+version with a state tag and a permissions subline,
    /// plus a status footer. modeled on the command palette
    #[allow(non_snake_case)]
    fn build_market(&mut self, out: &mut Vec<Instance>, track: f32) {
        self.market_hits.clear();
        let Some(mv) = self.market_view.as_ref() else {
            return;
        };
        // snapshot so the atlas can be borrowed mutably while drawing
        struct Row { name: String, version: String, desc: String, perms: Vec<String>, installed: bool, enabled: bool }
        let rows: Vec<Row> = mv
            .rows
            .iter()
            .map(|r| Row {
                name: r.name.clone(),
                version: r.version.clone(),
                desc: r.description.clone(),
                perms: r.permissions.clone(),
                installed: r.installed,
                enabled: r.enabled,
            })
            .collect();
        let selected = mv.selected;
        let status = mv.status.clone();
        let loading = mv.loading;
        let fetch_failed = mv.fetch_failed;
        let n_installed = rows.iter().filter(|r| r.installed).count();
        let n_avail = rows.len() - n_installed;

        let INK_0 = self.palette.ink0;
        let INK_1 = self.palette.ink1;
        let INK_3 = self.palette.ink3;
        let RULE_2 = self.palette.rule2;
        let MUTE = self.palette.mute;
        let TEXT_2 = self.palette.text2;
        let PAPER = self.palette.paper;
        let QUIET = self.quiet(INK_3);
        let s = self.scale;
        let hair = s.max(1.0);
        let w = self.config.width as f32;
        let h = self.config.height as f32;
        let chrome_h = self.atlas.metrics(FontId::Chrome).cell_h;

        // full-window page (its own screen under the tab strip), not a popup
        let top = self.title_bar_h;
        let bottom = (h - self.status_bar_h).max(top + 1.0);
        Self::push_rect(out, 0.0, top, w, bottom - top, INK_1, 1.0);
        let t = |pt| tokens::px(pt, s);
        let card_r = t(tokens::RADIUS_OVERLAY);
        let chip_r = t(tokens::RADIUS_CHIP);
        let small_h = self.atlas.metrics(FontId::Small).cell_h;
        let small_track = self.track_for(FontId::Small);

        // centered content column
        let col_w = t(tokens::MARKET_W).min(w - t(tokens::SPACE_2XL) * 3.0);
        let col_x = ((w - col_w) / 2.0).round();
        let pad = t(tokens::SPACE_XL);
        let line = chrome_h + t(tokens::SPACE_S); // text line advance within a card

        // ---- header band: title + counts + close, subtitle, rule ----
        let title_y = (top + t(tokens::SPACE_2XL)).round();
        let _ = Self::draw_text(&mut self.atlas, out, FontId::Label, col_x, title_y, "Plugins", PAPER, 1.0, 0.0);
        let close_sz = (chrome_h + t(tokens::SPACE_S)).round();
        let close_r = (col_x + col_w - close_sz, (title_y + (chrome_h - close_sz) / 2.0).round(), close_sz, close_sz);
        Self::push_shape(out, close_r, [chip_r, 0.0, 0.0], INK_3, 0.6);
        Self::draw_icon(&mut self.atlas, out, Icon::Close, close_r, t(tokens::ICON_SMALL), hair, MUTE, 1.0);
        self.market_hits.push((close_r, MarketHit::Close));
        let count = format!("{n_installed} installed \u{b7} {n_avail} available");
        let count_w = self.text_w(FontId::Small, &count, small_track);
        let _ = Self::draw_text(&mut self.atlas, out, FontId::Small, close_r.0 - t(tokens::SPACE_L) - count_w, (title_y + (chrome_h - small_h) / 2.0).round(), &count, QUIET, 1.0, small_track);
        let sub_y = (title_y + chrome_h + t(tokens::SPACE_S)).round();
        let _ = Self::draw_text(&mut self.atlas, out, FontId::Label, col_x, sub_y, "Browse and manage plugins. Each runs as its own sandboxed process.", QUIET, 1.0, 0.0);
        let rule_y = (sub_y + chrome_h + t(tokens::SPACE_L)).round();
        Self::push_rect(out, col_x, rule_y, col_w, hair, RULE_2, 1.0);

        // ---- body region (scroll-capped cards) ----
        let foot_h = chrome_h + t(tokens::SPACE_XL);
        let body_top = rule_y + t(tokens::SPACE_XL);
        let body_bottom = bottom - foot_h;
        let card_h = (chrome_h * 2.0 + line + t(tokens::SPACE_2XL)).round();
        let gap = t(tokens::SPACE_M);
        let stride = card_h + gap;
        let max_visible = (((body_bottom - body_top + gap) / stride).floor().max(1.0)) as usize;
        let visible = rows.len().clamp(1, max_visible);
        let first = if selected >= visible { selected + 1 - visible } else { 0 };

        // empty / loading / error state, centered in the body
        if rows.is_empty() {
            let (msg, hint) = if loading {
                ("Fetching the catalog\u{2026}", "")
            } else if fetch_failed {
                ("Couldn't reach the plugin catalog.", "If the catalog repo is private, install the GitHub CLI and run `gh auth login`.")
            } else {
                ("No plugins in the catalog yet.", "")
            };
            let my = ((body_top + body_bottom) / 2.0 - chrome_h).round();
            let mw = self.text_w(FontId::Label, msg, 0.0);
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Label, col_x + (col_w - mw) / 2.0, my, msg, TEXT_2, 1.0, 0.0);
            if !hint.is_empty() {
                let hw = self.text_w(FontId::Label, hint, 0.0);
                let _ = Self::draw_text(&mut self.atlas, out, FontId::Label, col_x + (col_w - hw) / 2.0, my + line, hint, QUIET, 1.0, 0.0);
            }
        }

        // ---- plugin cards ----
        for vi in 0..visible {
            let idx = first + vi;
            let Some(r) = rows.get(idx) else {
                break;
            };
            let ry = body_top + stride * vi as f32;
            let sel = idx == selected;
            // each card is a rounded surface; the selected one lifts and its
            // edge brightens
            let card = (col_x, ry, col_w, card_h);
            if sel {
                Self::push_shadow(out, card, card_r, t(tokens::SPACE_M), t(tokens::SPACE_XS), INK_0, 0.3);
            }
            Self::push_shape(out, card, [card_r, 0.0, 0.0], if sel { INK_3 } else { INK_0 }, if sel { 1.0 } else { 0.35 });
            if sel {
                Self::push_ring(out, card, card_r, hair * 2.0, self.skin.accent, 1.0);
            } else {
                Self::push_ring(out, card, card_r, hair, RULE_2, 1.0);
            }
            let inner = col_x + pad;
            // line 1: name + version (left), action chip (right)
            let l1 = (ry + t(tokens::SPACE_L)).round();
            let name_col = if sel { PAPER } else { TEXT_2 };
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Chrome, inner, l1, &r.name, name_col, 1.0, track);
            let nw = self.text_w(FontId::Chrome, &r.name, track);
            let ver = format!("v{}", r.version);
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Chrome, inner + nw + t(tokens::SPACE_S), l1, &ver, QUIET, 1.0, track);
            // install is the card's default action, so it takes the aqua gel;
            // enabled carries a check so the state never rests on color alone
            let (chip, default, chip_fg) = if !r.installed {
                ("Install", true, self.skin.picked_text)
            } else if r.enabled {
                ("Enabled", false, self.skin.gel_text)
            } else {
                ("Disabled", false, self.skin.gel_text)
            };
            let label_h = self.atlas.metrics(FontId::Label).cell_h;
            let mark = if r.installed && r.enabled { t(tokens::ICON - 1.0) + t(tokens::SPACE_XS) } else { 0.0 };
            let cw_chip = self.text_w(FontId::Label, chip, 0.0) + mark;
            let chip_w = (cw_chip + t(tokens::SPACE_L) * 2.0).max(t(tokens::BUTTON_MIN_W)).round();
            let chip_x = col_x + col_w - pad - chip_w;
            let chip_h = t(tokens::BUTTON_H);
            let chip_y = (l1 + (chrome_h - chip_h) / 2.0).round();
            let chip_rect = (chip_x, chip_y, chip_w, chip_h);
            self.market_hits.push((chip_rect, MarketHit::Chip(idx)));
            Self::push_button(&self.skin, out, chip_rect, t(tokens::RADIUS_BUTTON), hair, default, false, 1.0);
            let cx = (chip_x + (chip_w - cw_chip) / 2.0).round();
            if mark > 0.0 {
                Self::draw_icon(&mut self.atlas, out, Icon::Check, (cx, chip_y, t(tokens::ICON - 1.0), chip_h), t(tokens::ICON - 1.0), hair, chip_fg, 1.0);
            }
            let ly = (chip_y + (chip_h - label_h) / 2.0).round();
            Self::engrave(&self.skin, &mut self.atlas, out, FontId::Label, cx + mark, ly, chip, hair, 0.0);
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Label, cx + mark, ly, chip, chip_fg, 1.0, 0.0);
            // line 2: description (truncated to the card width)
            let l2 = (l1 + line).round();
            let desc = if r.desc.is_empty() { Cow::Borrowed("no description") } else { self.fit_tail(FontId::Label, &r.desc, col_w - 2.0 * pad, 0.0) };
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Label, inner, l2, &desc, QUIET, 1.0, 0.0);
            // line 3: permission badges, or a note when there are none
            let l3 = (l2 + line).round();
            if r.perms.is_empty() {
                let note_h = self.atlas.metrics(FontId::LabelSmall).cell_h;
                let _ = Self::draw_text(&mut self.atlas, out, FontId::LabelSmall, inner, (l3 + (chrome_h - note_h) / 2.0).round(), "no special permissions", QUIET, 1.0, 0.0);
            } else {
                let mut px = inner;
                let ph = small_h + t(tokens::SPACE_XS);
                for p in &r.perms {
                    let pw = self.text_w(FontId::Small, p, small_track) + t(tokens::SPACE_M);
                    if px + pw > col_x + col_w - pad {
                        break;
                    }
                    let pr = (px, (l3 + (chrome_h - ph) / 2.0).round(), pw, ph);
                    Self::push_shape(out, pr, [chip_r, 0.0, 0.0], INK_1, 0.8);
                    Self::push_ring(out, pr, chip_r, hair, RULE_2, 1.0);
                    let _ = Self::draw_text(&mut self.atlas, out, FontId::Small, px + t(tokens::SPACE_XS + tokens::SPACE_2XS), (pr.1 + (ph - small_h) / 2.0).round(), p, TEXT_2, 1.0, small_track);
                    px += pw + t(tokens::SPACE_XS + tokens::SPACE_2XS);
                }
            }
            self.market_hits.push(((col_x, ry, col_w, card_h), MarketHit::Card(idx)));
        }

        // ---- footer: status (left) + key hints (right) ----
        Self::push_rect(out, col_x, body_bottom + t(tokens::SPACE_S), col_w, hair, RULE_2, 1.0);
        let fy = (body_bottom + t(tokens::SPACE_S) + (foot_h - chrome_h) / 2.0).round();
        let _ = Self::draw_text(&mut self.atlas, out, FontId::Label, col_x, fy, &status, QUIET, 1.0, 0.0);
        let hints = "\u{2191}\u{2193} select  \u{b7}  enter install/toggle  \u{b7}  r remove  \u{b7}  esc close";
        let hints_w = self.text_w(FontId::Small, hints, small_track);
        let status_w = self.text_w(FontId::Label, &status, 0.0);
        if hints_w + status_w + t(tokens::SPACE_XL) < col_w {
            let _ = Self::draw_text(&mut self.atlas, out, FontId::Small, col_x + col_w - hints_w, (fy + (chrome_h - small_h) / 2.0).round(), hints, QUIET, 1.0, small_track);
        }
    }

    /// `LABEL ─────────` section header: small caps, then a rule filling the
    /// remaining width
    fn section_label(&mut self, out: &mut Vec<Instance>, x: f32, y: f32, w: f32, text: &str) {
        let key_track = self.key_track();
        let tw = self.text_w(FontId::Small, text, key_track);
        let (chrome_h, small_h) = (self.atlas.metrics(FontId::Chrome).cell_h, self.atlas.metrics(FontId::Small).cell_h);
        let quiet = self.quiet(self.palette.ink1);
        let _ = Self::draw_text(&mut self.atlas, out, FontId::Small, x, (y + (chrome_h - small_h) / 2.0).round(), text, quiet, 1.0, key_track);
        let hair = self.scale.max(1.0);
        let ry = (y + chrome_h / 2.0).round();
        let rx = x + tw + tokens::px(tokens::SPACE_M, self.scale);
        // an etched rule: the groove, then light catching its lower lip
        Self::push_rect(out, rx, ry, (x + w - rx).max(0.0), hair, self.palette.rule, 1.0);
        Self::push_rect(out, rx, ry + hair, (x + w - rx).max(0.0), hair, Rgb::new(255, 255, 255), if self.light() { 0.5 } else { 0.04 });
    }

    /// a setting's name in the label face, centered on its row
    fn setting_label(&mut self, out: &mut Vec<Instance>, x: f32, row_y: f32, bh: f32, text: &str) {
        let label_h = self.atlas.metrics(FontId::Label).cell_h;
        let ink = self.palette.text2;
        let _ = Self::draw_text(&mut self.atlas, out, FontId::Label, x, (row_y + (bh - label_h) / 2.0).round(), text, ink, 1.0, 0.0);
    }

    /// a hover lift over a gel: the brightness bump of the suite's buttons
    fn gel_hover(out: &mut Vec<Instance>, rect: Rect, r: f32, he: f32) {
        if he > 0.0 {
            Self::push_shape(out, rect, [r, 0.0, 0.0], Rgb::new(255, 255, 255), 0.08 * he);
        }
    }

    /// a rounded field that cycles its value on click, with a chevron
    fn cycle_btn(&mut self, out: &mut Vec<Instance>, rect: (f32, f32, f32, f32), text: &str, hot: Hot, track: f32) {
        let t = |pt| tokens::px(pt, self.scale);
        let (bx, by, bw, bh) = rect;
        let hair = self.scale.max(1.0);
        let he = self.hover_a(hot);
        // cycling fields are popup gels with a chevron and a mono value; a plain
        // action button (browse) is a pill with a label
        let action = hot == Hot::OpenPlugins;
        let chevron = !action && !matches!(hot, Hot::KeyBind(_));
        let r = t(if action { tokens::RADIUS_BUTTON } else { tokens::RADIUS_FIELD });
        Self::push_button(&self.skin, out, rect, r, hair, false, false, 1.0);
        Self::gel_hover(out, rect, r, he);
        let (font, ftrack) = if action { (FontId::Label, 0.0) } else { (FontId::Chrome, track) };
        let icon = if chevron { t(tokens::ICON - 2.0) } else { 0.0 };
        let room = bw - t(tokens::SPACE_M) * 2.0 - icon - t(tokens::SPACE_XS);
        let shown = self.fit_tail(font, text, room, ftrack);
        let tx = if action { (bx + (bw - self.text_w(font, &shown, ftrack)) / 2.0).round() } else { bx + t(tokens::SPACE_M) };
        let ty = (by + (bh - self.atlas.metrics(font).cell_h) / 2.0).round();
        let ink = self.skin.gel_text;
        Self::engrave(&self.skin, &mut self.atlas, out, font, tx, ty, &shown, hair, ftrack);
        let _ = Self::draw_text(&mut self.atlas, out, font, tx, ty, &shown, ink, 1.0, ftrack);
        if !chevron {
            return;
        }
        let ix = bx + bw - t(tokens::SPACE_M) - icon;
        Self::draw_icon(&mut self.atlas, out, Icon::Chevron, (ix, by, icon, bh), icon, hair, ink, 1.0);
    }

    /// an on/off switch at the leading edge of its row rect
    fn toggle_btn(&mut self, out: &mut Vec<Instance>, rect: (f32, f32, f32, f32), on: bool, hot: Hot, _track: f32) {
        let t = |pt| tokens::px(pt, self.scale);
        let (bx, by, _bw, bh) = rect;
        let he = self.hover_a(hot);
        let (sw, sh) = (t(tokens::SWITCH_W), t(tokens::SWITCH_H));
        let track_r = (bx, (by + (bh - sh) / 2.0).round(), sw, sh);
        let knob = sh - t(tokens::SPACE_XS);
        let kx = if on { track_r.0 + sw - knob - t(tokens::SPACE_2XS) } else { track_r.0 + t(tokens::SPACE_2XS) };
        let ky = track_r.1 + t(tokens::SPACE_2XS);
        let hair = self.scale.max(1.0);
        // on is a lit aqua gel; off sinks into a well. the knob is a pearl
        // either way, so state reads from position and color together
        if on {
            Self::push_button(&self.skin, out, track_r, sh / 2.0, hair, true, false, 1.0);
        } else {
            let _ = self.push_well(out, track_r, sh / 2.0, false);
        }
        Self::gel_hover(out, track_r, sh / 2.0, he);
        let pearl = (kx, ky, knob, knob);
        if !self.skin.gloss {
            let ink = if on { self.skin.picked_text } else { self.skin.well_text };
            Self::push_shape(out, pearl, [knob / 2.0, 0.0, 0.0], ink, 1.0);
            return;
        }
        Self::push_shadow(out, pearl, knob / 2.0, hair, hair, Rgb::new(0, 0, 0), 0.5);
        Self::push_grad(out, pearl, knob / 2.0, (0.0, 0.0), Rgb::new(255, 255, 255), 1.0, Rgb::new(0xc8, 0xc8, 0xc8), 1.0);
        Self::push_ring(out, pearl, knob / 2.0, hair, Rgb::new(0, 0, 0), 0.35);
    }

    /// a theme chip: name on top + a live swatch strip of that theme's palette,
    /// filled when active, outlined otherwise, lit on hover
    /// the trailing chip in the theme grid: follow the windows light/dark
    /// setting. same frame as a theme chip, but the swatch strip shows a
    /// dark half and a light half instead of one palette
    fn auto_chip(&mut self, out: &mut Vec<Instance>, rect: (f32, f32, f32, f32), active: bool, track: f32) {
        let s = self.scale;
        let cw = self.atlas.metrics(FontId::Chrome).cell_w;
        let (bx, by, bw, bh) = rect;
        let he = self.hover_a(Hot::ThemeAuto);
        self.chip_frame(out, rect, active, he);
        let name = "auto";
        let maxc = (((bw - tokens::px(tokens::SPACE_S, s)) / (cw + track)).floor().max(1.0)) as usize;
        let t: String = name.chars().take(maxc).collect();
        let tw = self.text_w(FontId::Chrome, &t, track);
        let col = if active { self.palette.paper } else { self.palette.text2.lerp(self.palette.paper, he) };
        let _ = Self::draw_text(&mut self.atlas, out, FontId::Chrome, bx + (bw - tw) / 2.0, (by + tokens::px(tokens::SPACE_XS + tokens::SPACE_2XS, s)).round(), &t, col, 1.0, track);
        // half-and-half swatch: the dark default's bg beside the light one's
        let dark = Palette::from_theme(ThemeId::Instrument);
        let light = Palette::from_theme(ThemeId::Paper);
        let gap = tokens::px(tokens::SPACE_XS, s);
        let inset = tokens::px(tokens::SPACE_S, s);
        let strip_w = (bw - inset * 2.0).max(1.0);
        let half_w = ((strip_w - gap) / 2.0).max(1.0);
        let sh = tokens::px(tokens::SPACE_M, s);
        let sy = by + bh - sh - tokens::px(tokens::SPACE_XS + tokens::SPACE_2XS, s);
        let r = tokens::px(tokens::SPACE_2XS, s);
        Self::push_round(out, bx + inset, sy, half_w, sh, r, dark.bg, 1.0);
        Self::push_round(out, bx + inset + half_w + gap, sy, half_w, sh, r, light.bg, 1.0);
        Self::push_ring(out, (bx + inset, sy, strip_w, sh), r, 1.0, self.palette.rule2, 1.0);
    }

    fn theme_chip(&mut self, out: &mut Vec<Instance>, rect: (f32, f32, f32, f32), id: ThemeId, active: bool, track: f32) {
        let s = self.scale;
        let cw = self.atlas.metrics(FontId::Chrome).cell_w;
        let (bx, by, bw, bh) = rect;
        let hot = Hot::ThemeSet(id);
        let he = self.hover_a(hot);
        self.chip_frame(out, rect, active, he);
        // theme name (truncated to fit), centered at the top
        let name = id.name();
        let maxc = (((bw - tokens::px(tokens::SPACE_S, s)) / (cw + track)).floor().max(1.0)) as usize;
        let t: String = if name.chars().count() > maxc {
            name.chars().take(maxc).collect()
        } else {
            name.to_string()
        };
        let tw = self.text_w(FontId::Chrome, &t, track);
        let col = if active { self.palette.paper } else { self.palette.text2.lerp(self.palette.paper, he) };
        let _ = Self::draw_text(&mut self.atlas, out, FontId::Chrome, bx + (bw - tw) / 2.0, (by + tokens::px(tokens::SPACE_XS + tokens::SPACE_2XS, s)).round(), &t, col, 1.0, track);

        // swatch strip: bg · fg · accent · ansi red · ansi blue
        let pal = Palette::from_theme(id);
        let sw = [
            pal.bg,
            pal.fg,
            pal.paper,
            pal.resolve_fg(Color::Indexed(1)),
            pal.resolve_fg(Color::Indexed(4)),
        ];
        let n = sw.len() as f32;
        let gap = tokens::px(tokens::SPACE_XS, s);
        let inset = tokens::px(tokens::SPACE_S, s);
        let strip_w = (bw - inset * 2.0).max(1.0);
        let cell_w = ((strip_w - gap * (n - 1.0)) / n).max(1.0);
        let sh = tokens::px(tokens::SPACE_M, s);
        let sy = by + bh - sh - tokens::px(tokens::SPACE_XS + tokens::SPACE_2XS, s);
        let r = tokens::px(tokens::SPACE_2XS, s);
        for (i, c) in sw.into_iter().enumerate() {
            let sx = bx + inset + i as f32 * (cell_w + gap);
            Self::push_round(out, sx, sy, cell_w, sh, r, c, 1.0);
        }
    }

    /// a theme card's surface: rounded, lit on hover, ringed bright when active
    fn chip_frame(&self, out: &mut Vec<Instance>, rect: Rect, active: bool, he: f32) {
        let r = tokens::px(tokens::RADIUS_ROW, self.scale);
        let hair = self.scale.max(1.0);
        Self::push_shape(out, rect, [r, 0.0, 0.0], self.palette.ink0, 0.6);
        if he > 0.0 || active {
            Self::push_shape(out, rect, [r, 0.0, 0.0], self.palette.ink3, if active { 1.0 } else { he });
        }
        if active {
            Self::push_ring(out, rect, r, hair * 2.0, self.skin.accent, 1.0);
        } else {
            Self::push_ring(out, rect, r, hair, self.palette.rule2, 1.0);
        }
    }

    /// draw a [−] value [+] stepper given the two button rects
    #[allow(clippy::too_many_arguments, non_snake_case)]
    fn stepper(
        &mut self,
        out: &mut Vec<Instance>,
        dec: (f32, f32, f32, f32),
        inc: (f32, f32, f32, f32),
        val: &str,
        hot_dec: Hot,
        hot_inc: Hot,
        val_w: f32,
        track: f32,
    ) {
        let chrome_h = self.atlas.metrics(FontId::Chrome).cell_h;
        let r = tokens::px(tokens::RADIUS_FIELD, self.scale);
        let hair = self.scale.max(1.0);
        // [−] and [+] gels bracketing the value's inset well
        let (dx, dy, dw, dh) = dec;
        let gap = tokens::px(tokens::SPACE_2XS, self.scale);
        let well = (dx + dw + gap, dy, (val_w - gap * 2.0).max(0.0), dh);
        let ink = self.push_well(out, well, r, false);
        let glyph = self.skin.gel_text;
        for (rect, icon, hot) in [(dec, Icon::Minimize, hot_dec), (inc, Icon::Plus, hot_inc)] {
            Self::push_button(&self.skin, out, rect, r, hair, false, false, 1.0);
            Self::gel_hover(out, rect, r, self.hover_a(hot));
            let size = tokens::px(tokens::ICON - 2.0, self.scale);
            Self::draw_icon(&mut self.atlas, out, icon, rect, size, hair, glyph, 1.0);
        }
        let vx = (dx + dw + (val_w - self.text_w(FontId::Chrome, val, track)) / 2.0).round();
        let _ = Self::draw_text(&mut self.atlas, out, FontId::Chrome, vx, (dy + (dh - chrome_h) / 2.0).round(), val, ink, 1.0, track);
    }

    /// a status-bar "KEY value" pair: tracked small-caps key, then its value
    #[allow(clippy::too_many_arguments)]
    fn status_keyed(&mut self, out: &mut Vec<Instance>, x: f32, y_top: f32, key: &str, val: &str, key_c: Rgb, val_c: Rgb) -> f32 {
        let (key_track, track) = (self.key_track(), self.track_for(FontId::Small));
        let px = Self::draw_text(&mut self.atlas, out, FontId::Small, x, y_top, key, key_c, 1.0, key_track)
            + tokens::px(tokens::SPACE_S, self.scale);
        Self::draw_text(&mut self.atlas, out, FontId::Small, px, y_top, val, val_c, 1.0, track)
    }

    /// the muted text color lifted to the chrome text floor on `surface`
    fn quiet(&self, surface: Rgb) -> Rgb {
        crate::color::apply_min_contrast(self.palette.mute, surface, tokens::TEXT_CONTRAST)
    }

    /// color and alpha of a command/attention mark on `surface`: 1 running
    /// (breathing), 2 done, 3 bell, 4 failed; None for 0
    fn status_dot(&self, status: u8, surface: Rgb) -> Option<(Rgb, f32)> {
        let (c, a) = match status {
            0 => return None,
            1 => (self.palette.mute, motion::breathe(self.start.elapsed().as_secs_f32())),
            2 => (self.palette.ansi_color(2), 1.0),
            4 => (self.palette.ansi_color(1), 1.0),
            _ => (self.palette.paper, 1.0),
        };
        if !self.skin.gloss {
            // shapes carry the state; the ink is whichever system color the surface pairs with
            let (fg, bg) = (self.palette.fg, self.palette.bg);
            let ink = if crate::color::contrast(fg, surface) >= crate::color::contrast(bg, surface) { fg } else { bg };
            return Some((ink, a));
        }
        Some((crate::color::apply_min_contrast(c, surface, tokens::ICON_CONTRAST), a))
    }

    /// a status mark centred in `rect`: done is a check and failed a bang so
    /// the state reads without colour; running and bell stay dots
    #[allow(clippy::too_many_arguments)]
    fn push_status_mark(atlas: &mut GlyphAtlas, out: &mut Vec<Instance>, status: u8, rect: Rect, icon: f32, dot: f32, stroke: f32, rgb: Rgb, alpha: f32) {
        match status {
            2 => Self::draw_icon(atlas, out, Icon::Check, rect, icon, stroke, rgb, alpha),
            4 => Self::draw_icon(atlas, out, Icon::Alert, rect, icon, stroke, rgb, alpha),
            _ => {
                let (x, y, w, h) = rect;
                Self::push_round(out, (x + (w - dot) / 2.0).round(), (y + (h - dot) / 2.0).round(), dot, dot, dot / 2.0, rgb, alpha);
            }
        }
    }

    pub fn render(&mut self, panes: &[PaneView], focused: bool, maximized: bool, bare: bool) -> Result<()> {
        // a device-lost callback fired since the last frame: rebuild the gpu now,
        // before building/uploading anything against the dead device
        if self.device_lost.swap(false, Ordering::SeqCst)
            && let Some(w) = self.window.clone()
        {
            self.recreate(w)?;
        }
        let before = std::mem::take(&mut self.shown);
        let (instances, damage) = self.stage_frame(&before, panes, focused, maximized, bare);

        use wgpu::CurrentSurfaceTexture as Cst;
        if self.surface.is_none() {
            return Ok(());
        }
        // get_current_texture returns an owned enum, so the surface borrow ends
        // before each arm runs — letting the Lost arm call the &mut self recreate
        let frame = match self.surface.as_ref().unwrap().get_current_texture() {
            Cst::Success(f) | Cst::Suboptimal(f) => Some(f),
            Cst::Outdated => {
                // stale swapchain (resize / format change): cheap reconfigure
                let s = self.surface.as_ref().unwrap();
                s.configure(&self.device, &self.config);
                match s.get_current_texture() {
                    Cst::Success(f) | Cst::Suboptimal(f) => Some(f),
                    _ => None,
                }
            }
            Cst::Lost => {
                // swapchain/device lost: rebuild the gpu and SKIP this frame. the
                // per-frame uploads above already ran against the now-dead device,
                // so drawing now would use the fresh empty buffers (blank frame —
                // and an over-capacity instance range could trip a validation
                // abort). recreate clears device_lost + marks the atlas dirty, so
                // the next frame repaints correctly against the new device
                if let Some(w) = self.window.clone() {
                    self.recreate(w)?;
                }
                return Ok(());
            }
            _ => None,
        };
        let Some(frame) = frame else {
            return Ok(());
        };
        self.draw_frame(&frame.texture, self.bg_alpha as f64, &instances, damage.as_deref());
        // on wayland this holds the next redraw request until the compositor
        // wants another frame, which it never does while the window is hidden
        if let Some(w) = &self.window {
            w.pre_present_notify();
        }
        self.queue.present(frame);
        self.keep_instances(before, instances);
        Ok(())
    }

    /// build and upload the next frame; also lists the areas where it differs
    /// from `before` when redrawing just those is worth it
    fn stage_frame(
        &mut self,
        before: &[Instance],
        panes: &[PaneView],
        focused: bool,
        maximized: bool,
        bare: bool,
    ) -> (Vec<Instance>, Option<Vec<[u32; 4]>>) {
        self.atlas.begin_frame();
        let repacks = self.atlas.repacks;
        let mut instances = self.build(panes, focused, maximized, bare);
        if self.atlas.repacks != repacks {
            // the quads from before the repack point at glyphs that have moved
            self.scratch = instances;
            instances = self.build(panes, focused, maximized, bare);
        }
        self.atlas.release_frame_fonts();
        let atlas_replaced = self.upload_atlas();
        let mut changed = None;
        if !self.patches_frames() {
            self.kept_frame = None;
        } else if !atlas_replaced && self.panel_clip.is_none() {
            changed = changed_quads(before, &instances);
        }
        let damage = changed
            .as_ref()
            .and_then(|changed| damaged_areas(before, &instances, changed, [self.config.width, self.config.height]));
        let replaced = self.reserve_instances(instances.len() as u64);
        let mut upload = 0..instances.len();
        if let Some(changed) = &changed
            && !replaced
        {
            upload.start = changed.first().map_or(instances.len(), |[_, new]| new.start);
            if let Some([_, new]) = changed.last()
                && before.len() == instances.len()
            {
                upload.end = new.end;
            }
        }
        if !upload.is_empty() {
            let offset = upload.start * std::mem::size_of::<Instance>();
            self.queue.write_buffer(&self.instance_buffer, offset as u64, bytemuck::cast_slice(&instances[upload]));
        }
        self.upload_screen_uniform();
        (instances, damage)
    }

    /// draw the staged quads into `target`: whole, or for a small change
    /// only the damaged areas of the kept frame, which is then copied over
    fn draw_frame(&mut self, target: &wgpu::Texture, clear_alpha: f64, quads: &[Instance], damage: Option<&[[u32; 4]]>) {
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("encoder"),
            });
        self.draw_wash_strip(&mut encoder, clear_alpha, quads);
        if damage.is_some() || matches!(self.kept_frame, Some((_, 0))) {
            let (kept, wholes) = self.kept_frame.take().unwrap_or_else(|| {
                let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("kept-frame"),
                    size: target.size(),
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: self.config.format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                (texture, 2)
            });
            self.encode_cells(&mut encoder, &kept, clear_alpha, quads, damage.filter(|_| wholes < 2));
            encoder.copy_texture_to_texture(kept.as_image_copy(), target.as_image_copy(), target.size());
            self.kept_frame = Some((kept, u8::from(damage.is_none())));
        } else {
            self.encode_cells(&mut encoder, target, clear_alpha, quads, None);
            if let Some((_, wholes)) = &mut self.kept_frame {
                *wholes = 2;
            }
        }
        self.queue.submit(std::iter::once(encoder.finish()));
    }

    /// hand the spare buffer back so its capacity is reused next frame
    fn keep_instances(&mut self, before: Vec<Instance>, instances: Vec<Instance>) {
        if self.patches_frames() {
            self.scratch = before;
            self.shown = instances;
        } else {
            self.scratch = instances;
        }
    }

    /// a running command's dot repaints the window 20 times a second, often
    /// with nothing else moving, and so do typing and the cursor's fades at a
    /// prompt, a dragged selection and the glow of a button under the pointer.
    /// any other time the kept frame isn't worth its memory
    fn patches_frames(&self) -> bool {
        let moving = self.selecting
            || self.hover_animating()
            || self.ambient_wake_ms() == Some(BREATH_MS)
            || (self.cursor_blinks && self.cursor_wake_ms().is_some());
        moving && self.config.usage.contains(wgpu::TextureUsages::COPY_DST)
    }

    /// have a strip of the frame's background ready to copy from, where that
    /// is cheaper than shading it
    fn draw_wash_strip(&mut self, encoder: &mut wgpu::CommandEncoder, clear_alpha: f64, quads: &[Instance]) {
        let wash = [self.palette.bg, self.palette.bg2];
        let current = |(strip, colors): &(wgpu::Texture, _)| strip.height() == self.config.height && *colors == wash;
        if !self.software || !self.config.usage.contains(wgpu::TextureUsages::COPY_DST) || self.wash_strip.as_ref().is_some_and(current) {
            return;
        }
        self.wash_strip = None;
        let strip = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("wash-strip"),
            size: wgpu::Extent3d { width: WASH_STRIP, height: self.config.height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.config.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        self.encode_cells(encoder, &strip, clear_alpha, &quads[..1], None);
        self.wash_strip = Some((strip, wash));
    }

    /// draw the uploaded instances, over the pixels already there and only
    /// inside `areas` when given
    fn encode_cells(&self, encoder: &mut wgpu::CommandEncoder, target: &wgpu::Texture, clear_alpha: f64, quads: &[Instance], areas: Option<&[[u32; 4]]>) {
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        // premultiplied clear: the empty field is the glassy warm-dark
        let bg = self.palette.bg.to_linear_f32();
        let clear = wgpu::Color {
            r: bg[0] as f64 * clear_alpha,
            g: bg[1] as f64 * clear_alpha,
            b: bg[2] as f64 * clear_alpha,
            a: clear_alpha,
        };
        // whole frames only: damaged areas can overlap, so each one has to lay
        // its own background right before its quads
        let strip = self.wash_strip.as_ref().filter(|_| areas.is_none());
        if let Some((strip, _)) = strip {
            for x in (0..target.width()).step_by(WASH_STRIP as usize) {
                encoder.copy_texture_to_texture(
                    strip.as_image_copy(),
                    wgpu::TexelCopyTextureInfo { origin: wgpu::Origin3d { x, y: 0, z: 0 }, ..target.as_image_copy() },
                    wgpu::Extent3d { width: WASH_STRIP.min(target.width() - x), ..target.size() },
                );
            }
        }
        let first = u32::from(strip.is_some());
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("cell-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: if areas.is_some() || first > 0 { wgpu::LoadOp::Load } else { wgpu::LoadOp::Clear(clear) },
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        if quads.is_empty() {
            return;
        }
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.uniform_bind_group, &[]);
        pass.set_bind_group(1, &self.atlas_bind_group, &[]);
        pass.set_vertex_buffer(0, self.instance_buffer.slice(..));
        // clamp the drawn range to the live buffer capacity so a count vs
        // buffer-size desync can never feed an oversized range to wgpu
        // (which, with panic=abort, would take the process down)
        let total = (quads.len() as u32).min(self.instance_capacity as u32);
        if let Some(areas) = areas {
            for &area in areas {
                let [left, top, right, bottom] = area;
                pass.set_scissor_rect(left, top, right - left, bottom - top);
                for run in quads_inside(&quads[..total as usize], area) {
                    pass.draw(0..6, run);
                }
            }
            return;
        }
        match self.panel_clip {
            // everything up to `start` is the terminal/chrome + fixed panel
            // (full surface); the body after it is clipped to the panel
            Some((start, clip)) if start < total => {
                pass.draw(0..6, first..start);
                let (w, h) = (self.config.width as f32, self.config.height as f32);
                let sx = clip[0].clamp(0.0, w);
                let sy = clip[1].clamp(0.0, h);
                let sw = ((clip[0] + clip[2]).min(w) - sx).max(0.0);
                let sh = ((clip[1] + clip[3]).min(h) - sy).max(0.0);
                if sw >= 1.0 && sh >= 1.0 {
                    pass.set_scissor_rect(sx as u32, sy as u32, sw as u32, sh as u32);
                    pass.draw(0..6, start..total);
                    pass.set_scissor_rect(0, 0, self.config.width, self.config.height);
                } else {
                    pass.draw(0..6, start..total);
                }
            }
            _ => pass.draw(0..6, first..total),
        }
    }

    fn upload_screen_uniform(&mut self) {
        let screen = [self.config.width, self.config.height];
        if self.uploaded_screen == Some(screen) {
            return;
        }
        let uniforms = Uniforms {
            screen: [screen[0] as f32, screen[1] as f32],
            atlas_scale: [
                self.atlas_gpu_dim as f32 / self.atlas_texture.height() as f32,
                self.atlas_gpu_dim as f32 / self.color_texture.height() as f32,
            ],
        };
        self.queue
            .write_buffer(&self.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));
        self.uploaded_screen = Some(screen);
    }

    pub fn shutdown(self) {
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
    }

    /// dev capture harness: a surfaceless renderer that draws into an offscreen
    /// texture so the full chrome (tab strip, buttons, menus, panes) can be
    /// rendered to a PNG without a window. compiled out of release
    #[cfg(any(test, debug_assertions))]
    #[cfg_attr(all(test, not(debug_assertions)), allow(dead_code))]
    pub fn new_headless(width: u32, height: u32, content_pt: f32, chrome_pt: f32, scale: f32) -> Renderer {
        let mut desc = without_indirect_validation(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        desc.backends = wgpu::Backends::all();
        let instance = wgpu::Instance::new(desc);
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))
        .expect("no gpu adapter for headless render");
        let (device, queue) = pollster::block_on(adapter.request_device(&device_descriptor("termie-headless")))
        .expect("headless device");
        Self::new_headless_on(device, queue, width, height, content_pt, chrome_pt, scale)
    }

    /// headless renderer on an existing device, so tests can share one device
    /// across the whole binary instead of enumerating adapters per test
    #[cfg(any(test, debug_assertions))]
    fn new_headless_on(
        device: wgpu::Device,
        queue: wgpu::Queue,
        width: u32,
        height: u32,
        content_pt: f32,
        chrome_pt: f32,
        scale: f32,
    ) -> Renderer {
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_DST,
            format,
            width: width.max(1),
            height: height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 1,
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            color_space: wgpu::SurfaceColorSpace::Auto,
            view_formats: vec![],
        };
        let atlas = GlyphAtlas::new(content_pt, chrome_pt, scale, None, 1.32);
        let mut r = Self::from_parts(
            device,
            queue,
            None,
            format,
            config,
            atlas,
            scale,
            content_pt,
            chrome_pt,
            false,
        );

        // offscreen target (COPY_SRC for readback) + a row-aligned readback buffer
        let target = r.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("offscreen-target"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let bpr = padded_bytes_per_row(width);
        let readback = r.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: bpr as u64 * height as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        r.offscreen = Some((target, readback));
        r
    }

    /// dev capture harness: render the scene into the offscreen target and write
    /// it to `path` as a PNG. only valid on a renderer from `new_headless`
    #[cfg(test)]
    pub fn render_png(
        &mut self,
        panes: &[PaneView],
        focused: bool,
        maximized: bool,
        bare: bool,
        path: &str,
    ) -> std::io::Result<()> {
        let rgba = self.render_rgba(panes, focused, maximized, bare)?;
        crate::render::preview::write_png(path, self.config.width, self.config.height, &rgba)
    }

    /// render one frame offscreen and read it back as tightly packed rgba
    #[cfg(any(test, debug_assertions))]
    pub fn render_rgba(&mut self, panes: &[PaneView], focused: bool, maximized: bool, bare: bool) -> std::io::Result<Vec<u8>> {
        let Some((target, _)) = self.offscreen.clone() else {
            return Err(std::io::Error::other("render_png needs a headless renderer"));
        };
        let before = std::mem::take(&mut self.shown);
        let (instances, damage) = self.stage_frame(&before, panes, focused, maximized, bare);
        self.draw_frame(&target, 1.0, &instances, damage.as_deref());
        self.keep_instances(before, instances);
        Ok(self.read_offscreen())
    }

    #[cfg(any(test, debug_assertions))]
    fn read_offscreen(&self) -> Vec<u8> {
        let (target, readback) = self.offscreen.as_ref().expect("a headless renderer");
        let (width, height) = (self.config.width, self.config.height);
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("offscreen-encoder") });
        let bpr = padded_bytes_per_row(width);
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bpr),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        );
        self.queue.submit(std::iter::once(encoder.finish()));

        // map the readback buffer (block until the gpu finishes) and un-pad rows
        let slice = readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        let data = slice.get_mapped_range().expect("readback buffer did not map");
        let row = (width * 4) as usize;
        let mut rgba = Vec::with_capacity(row * height as usize);
        for y in 0..height as usize {
            let start = y * bpr as usize;
            rgba.extend_from_slice(&data[start..start + row]);
        }
        drop(data);
        readback.unmap();
        rgba
    }
}

/// resolve a Tier-2 color spec (a palette role name or a #hex string) to an Rgb,
/// falling back to the dock body color for anything unrecognized; a pure mirror
/// of dock_color so the role table stays unit-testable
fn resolve_dock_color(p: &Palette, spec: &str) -> Rgb {
    // a raw hex snaps to the nearest color the theme already has, so a plugin
    // stays on-palette in every theme instead of carrying its own colors
    if let Some(hex) = spec.strip_prefix('#')
        && let Some(c) = Renderer::parse_hex_rgb(hex)
    {
        return nearest_theme_color(p, c);
    }
    match spec {
        "paper" | "accent" => p.paper,
        "text" | "text2" => p.text2,
        "mute" => p.mute,
        "rule" => p.rule,
        "rule2" => p.rule2,
        "ink" | "ink1" => p.ink1,
        "ink0" => p.ink0,
        "ink3" => p.ink3,
        "ink4" => p.ink4,
        "err" => p.ansi_color(1),
        "ok" => p.ansi_color(2),
        "warn" => p.ansi_color(3),
        "info" => p.ansi_color(4),
        s => s
            .strip_prefix("ansi")
            .and_then(|n| n.parse::<u8>().ok())
            .filter(|&n| n < 16)
            .map_or(p.text2, |n| p.ansi_color(n)),
    }
}

/// the theme color perceptually closest to `c` (redmean-weighted rgb distance)
/// among its chrome tokens and 16 ansi colors
fn nearest_theme_color(p: &Palette, c: Rgb) -> Rgb {
    let dist = |a: Rgb, b: Rgb| {
        let rm = (a.r as f32 + b.r as f32) / 2.0;
        let (dr, dg, db) = (a.r as f32 - b.r as f32, a.g as f32 - b.g as f32, a.b as f32 - b.b as f32);
        (2.0 + rm / 256.0) * dr * dr + 4.0 * dg * dg + (2.0 + (255.0 - rm) / 256.0) * db * db
    };
    [p.paper, p.text2, p.mute, p.rule, p.rule2, p.ink0, p.ink1, p.ink3, p.ink4]
        .into_iter()
        .chain((0..16).map(|n| p.ansi_color(n)))
        .min_by(|a, b| dist(*a, c).total_cmp(&dist(*b, c)))
        .unwrap_or(p.text2)
}

/// map a Tier-2 primitive's normalized rect (x,y,w,h in 0..1) into the pixel box
/// (bx,by,bw,bh), clipping the right and bottom edges to the box so a plugin can
/// never paint past its own canvas; None when the mapped rect is sub-pixel
fn canvas_rect_px(box_px: (f32, f32, f32, f32), x: f32, y: f32, w: f32, h: f32) -> Option<(f32, f32, f32, f32)> {
    let (bx, by, bw, bh) = box_px;
    let rx = bx + x * bw;
    let ry = by + y * bh;
    let rw = (w * bw).min(bx + bw - rx).max(0.0);
    let rh = (h * bh).min(by + bh - ry).max(0.0);
    if rw >= 1.0 && rh >= 1.0 {
        Some((rx, ry, rw, rh))
    } else {
        None
    }
}

/// vertical crop of an image quad to a pane's visible height [0, content_h].
/// `top_y` is the quad's top in pane-local pixels (negative when scrolled above
/// the viewport), `height` its native pixel height. returns (visible_top,
/// visible_height, uv_top_frac, uv_bot_frac) — the uv fracs are 0..1 into the
/// image height — or None when the quad is fully off-screen or degenerate
fn clip_image_v(top_y: f32, height: f32, content_h: f32) -> Option<(f32, f32, f32, f32)> {
    if height <= 0.0 {
        return None;
    }
    let vis_top = top_y.max(0.0);
    let vis_bot = (top_y + height).min(content_h);
    if vis_bot <= vis_top {
        return None;
    }
    Some((vis_top, vis_bot - vis_top, (vis_top - top_y) / height, (vis_bot - top_y) / height))
}

#[cfg(feature = "microbench")]
impl Renderer {
    /// build the per-frame instance list for a full screen `iters` times with a
    /// warm atlas; returns (total elapsed, instances in the last build). lets the
    /// --microbench harness time draw_grid (it + Instance are private to this mod)
    pub(crate) fn bench_draw_grid(
        atlas: &mut GlyphAtlas,
        term: &Terminal,
        iters: u64,
        ligatures: bool,
    ) -> (std::time::Duration, usize) {
        let palette = Palette::from_theme(ThemeId::Instrument);
        let mut out: Vec<Instance> = Vec::new();
        let run = |atlas: &mut GlyphAtlas, out: &mut Vec<Instance>| {
            out.clear();
            Self::draw_grid(
                atlas, &palette, out, term, 0.0, 0.0, true, 1.0, 1.0, 2.0, CursorShape::Block, None, None, &[], true, 1.0, ligatures,
            );
            atlas.release_frame_fonts();
            // the frame's upload takes the packed pixels
            drop(std::mem::take(&mut atlas.mono_pending));
            drop(std::mem::take(&mut atlas.color_pending));
        };
        for _ in 0..(iters / 8).max(1) {
            run(atlas, &mut out);
        }
        let t0 = std::time::Instant::now();
        for _ in 0..iters {
            run(atlas, &mut out);
        }
        (t0.elapsed(), out.len())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        clip_image_v, CursorShape, FontId, GlyphAtlas, Instance, LinkPreview, Palette, Renderer,
        Terminal, ThemeId,
    };

    #[test]
    fn context_menu_width_fits_the_window_before_enforcing_preferred_size() {
        let width = super::pane_menu_width;
        assert_eq!(width(100.0, 900.0, 1.0), 196.0);
        assert_eq!(width(240.0, 900.0, 1.0), 240.0);
        assert_eq!(width(600.0, 900.0, 1.0), 360.0);
        // The smallest supported window can be narrower than the menu's
        // preferred minimum when the accessibility scale reaches 300%.
        assert_eq!(width(300.0, 560.0, 3.0), 512.0);
        assert_eq!(width(1300.0, 560.0, 3.0), 512.0);
        assert_eq!(width(300.0, 0.0, 3.0), 0.0);
    }

    #[test]
    fn damage_covers_old_and_new_quads_and_joins_close_ones() {
        let quad = |x: f32, y: f32| {
            let mut out = Vec::new();
            Renderer::push_rect(&mut out, x, y, 8.5, 10.0, super::Rgb::new(1, 2, 3), 1.0);
            out[0]
        };
        let before = [quad(10.0, 10.0), quad(500.0, 300.0), quad(0.0, 0.0), quad(-20.0, 5.0)];
        let mut after = before;
        after[0] = quad(20.0, 10.0);
        after[1] = quad(500.0, 395.5);
        after[3] = quad(-4.0, 5.0);
        let changed = super::changed_quads(&before, &after).unwrap();
        assert_eq!(changed, [[0..2, 0..2], [3..4, 3..4]]);
        assert_eq!(super::damaged_areas(&before, &after, &changed, [640, 400]), Some(vec![[500, 300, 509, 400], [0, 5, 29, 20]]));
        assert_eq!(super::damaged_areas(&before, &after, &changed, [100, 100]), None);
        assert_eq!(super::changed_quads(&before, &before), Some(Vec::new()));
        assert_eq!(super::changed_quads(&before, &after[1..]), Some(vec![[0..2, 0..1], [3..4, 2..3]]));
        assert_eq!(super::changed_quads(&before[1..], &before), Some(vec![[0..0, 0..1]]));
        assert_eq!(super::changed_quads(&before, &before[..3]), Some(vec![[3..4, 3..3]]));
        assert_eq!(super::changed_quads(&[], &before), None);
        let [old, new] = [0.0, 1.0].map(|y| vec![quad(0.0, y); super::MAX_PATCHED / 2 + 1]);
        assert_eq!(super::changed_quads(&old, &new[1..]), None);
        assert!(super::changed_quads(&old[1..], &new[1..]).is_some());
    }

    #[test]
    fn only_quads_that_reach_an_area_are_drawn_there() {
        let mut quads = Vec::new();
        for i in 0..100 {
            Renderer::push_rect(&mut quads, 0.0, i as f32 * 10.0, 8.5, 10.0, super::Rgb::new(1, 2, 3), 1.0);
        }
        Renderer::push_rect(&mut quads, 0.0, 0.0, 900.0, 1000.0, super::Rgb::new(1, 2, 3), 0.5);
        assert_eq!(super::quads_inside(&quads, [8, 20, 40, 30]), [2..3, 100..101]);
        assert_eq!(super::quads_inside(&quads, [8, 19, 40, 31]), [1..4, 100..101]);
        assert_eq!(super::quads_inside(&quads, [0, 0, 5, 15]), [0..2, 100..101]);
        // the last quad is close enough to the 30 rows before it to share a draw
        assert_eq!(super::quads_inside(&quads, [0, 680, 5, 980]).len(), 1);
        assert_eq!(super::quads_inside(&quads, [900, 0, 950, 1000]), []);
    }

    #[test]
    fn tracked_letters_land_on_whole_pixels() {
        let mut atlas = GlyphAtlas::new(14.0, 13.0, 1.0, None, 1.32);
        let pitch = atlas.metrics(FontId::Chrome).cell_w;
        let mut out = Vec::new();
        let end = Renderer::draw_text(&mut atlas, &mut out, FontId::Chrome, 20.0, 0.0, "oooo", super::Rgb::new(1, 2, 3), 1.0, 0.5);
        assert_eq!(end, 20.0 + 4.0 * (pitch + 0.5));
        let steps: Vec<f32> = out.windows(2).map(|pair| pair[1].pos[0] - pair[0].pos[0]).collect();
        assert_eq!(steps, [pitch, pitch + 1.0, pitch]);
        assert!(out.iter().all(|letter| letter.pos[0].fract() == 0.0));
    }

    #[test]
    fn palette_window_keeps_absolute_indices_across_page_changes() {
        let layout = super::PaletteLayout::new(900.0, 38.0, 16.0, 1.0, false);
        assert_eq!(layout.window(0, 0), 0..0);
        assert_eq!(layout.window(8, 24), 0..9);
        assert_eq!(layout.window(9, 24), 1..10);
        assert_eq!(layout.window(15, 24), 7..16);
        assert_eq!(layout.window(23, 24), 15..24);
        // Filtering can leave a selection past the shortened end.
        assert_eq!(layout.window(23, 10), 1..10);
        assert_eq!(layout.window(usize::MAX, 4), 0..4);
    }

    #[test]
    fn short_palette_keeps_the_selected_result_above_the_window_edge() {
        let (height, title_h, chrome_h, scale) = (380.0, 76.0, 30.0, 2.0);
        let commands = super::PaletteLayout::new(height, title_h, chrome_h, scale, false);
        let fonts = super::PaletteLayout::new(height, title_h, chrome_h, scale, true);
        assert_eq!(commands.window(10, 20), 8..11);
        assert_eq!(fonts.window(10, 20), 9..11);
        assert!(fonts.font_preview);
        for layout in [commands, fonts] {
            for selected in 0..20 {
                let rows = layout.window(selected, 20);
                assert!(rows.contains(&selected));
                assert!(layout.top + layout.panel_height(rows.len()) <= height);
            }
        }
    }

    #[test]
    fn font_specimen_yields_when_only_one_result_fits() {
        let height = 380.0;
        let layout = super::PaletteLayout::new(height, 114.0, 52.0, 3.0, true);
        assert!(layout.top < 114.0 + 48.0);
        assert!(!layout.font_preview);
        assert_eq!(layout.window(15, 20), 15..16);
        assert!(layout.top + layout.panel_height(1) <= height);
    }

    #[test]
    fn tracked_labels_borrow_or_clip_at_the_pixel_boundary() {
        use super::fit_tracked_tail;
        use std::borrow::Cow;

        let advance = |c| match c {
            '目' | '🌐' => 2.5,
            '\u{2026}' => 1.5,
            _ => 1.25,
        };
        let text = "a目🌐z";
        assert!(matches!(fit_tracked_tail(text, 7.5, advance), Cow::Borrowed(s) if s == text));
        assert_eq!(fit_tracked_tail(text, 5.25, advance), "a目\u{2026}");
        assert_eq!(fit_tracked_tail(text, 5.24, advance), "a\u{2026}");
        assert_eq!(fit_tracked_tail(text, 0.0, advance), "\u{2026}");
        assert_eq!(fit_tracked_tail("", 0.0, advance), "");

        // A narrow field needn't measure the off-screen tail of a long label.
        let calls = std::cell::Cell::new(0);
        let text = "a".repeat(4096);
        let shown = fit_tracked_tail(&text, 3.0, |_| {
            calls.set(calls.get() + 1);
            1.0
        });
        assert_eq!(shown, "aa\u{2026}");
        assert!(calls.get() <= 8);
    }

    #[test]
    fn clipped_labels_borrow_or_keep_the_requested_unicode_edge() {
        use super::{truncate_head, truncate_tail};
        use std::borrow::Cow;

        let s = "a目🌐z";
        assert!(matches!(truncate_head(s, 4), Cow::Borrowed(t) if t == s));
        assert!(matches!(truncate_tail(s, 4), Cow::Borrowed(t) if t == s));
        assert_eq!(truncate_head(s, 3), "\u{2026}🌐z");
        assert_eq!(truncate_tail(s, 3), "a目\u{2026}");
        for limit in [0, 1] {
            assert_eq!(truncate_head(s, limit), "\u{2026}");
            assert_eq!(truncate_tail(s, limit), "\u{2026}");
        }
        assert_eq!(truncate_head("", 0), "");
        assert_eq!(truncate_tail("", 0), "");
        assert_eq!(truncate_head("語", 1), "語");
        assert_eq!(truncate_tail("語", 1), "語");
    }

    #[test]
    fn command_readout_tracks_the_focused_result_not_just_a_time_bucket() {
        use super::{CommandState, StatusBar, StatusView};
        use std::time::Duration;

        let mut bar = StatusBar::default();
        for (code, millis, mark, text) in [
            (Some(1), 1272, 4, "exit 1 \u{00b7} 1.3s"),
            (Some(7), 1272, 4, "exit 7 \u{00b7} 1.3s"),
            (Some(0), 1010, 2, "1.0s"),
            (Some(0), 1090, 2, "1.1s"),
            (None, 65_000, 2, "1m 05s"),
        ] {
            let command = CommandState::Finished { code, took: Duration::from_millis(millis) };
            for _ in 0..2 {
                bar.set(StatusView { command, cwd: None });
                assert_eq!(bar.refresh_command(), Some(mark));
                assert_eq!(bar.text, text);
            }
        }
        bar.set(StatusView::default());
        assert_eq!(bar.refresh_command(), None);
    }

    #[test]
    fn blank_cells_keep_decorations_cursor_and_transient_overlays() {
        let mut term = Terminal::new(1, 8);
        term.grid.cursor.visible = false;
        let mut atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let palette = Palette::from_theme(ThemeId::Instrument);
        let cell_w = atlas.metrics(FontId::Content).cell_w;
        let mut columns = |term: &Terminal, sel, link| {
            let mut out = Vec::new();
            Renderer::draw_grid(
                &mut atlas, &palette, &mut out, term, 0.0, 0.0, true, 1.0, 1.0,
                2.0, CursorShape::Bar, sel, link, &[], true, 1.0, false,
            );
            out.iter().map(|instance| instance.pos[0] / cell_w).collect::<Vec<_>>()
        };

        assert!(columns(&term, None, None).is_empty());
        term.grid.lines[0][7].attrs.set_inverse(true);
        assert_eq!(columns(&term, None, None), [7.0]);
        term.grid.lines[0][7].attrs.set_inverse(false);
        term.grid.lines[0][1].bg = crate::color::Color::Indexed(1);
        term.grid.lines[0][2].attrs.set_underline(crate::grid::UnderlineStyle::Single);
        assert_eq!(columns(&term, None, None), [1.0, 2.0]);
        term.grid.lines[0][3].attrs.set_strike(true);
        assert_eq!(columns(&term, None, None), [1.0, 2.0, 3.0]);
        term.grid.lines[0][4].attrs.set_overline(true);
        assert_eq!(columns(&term, None, None), [1.0, 2.0, 3.0, 4.0]);
        term.grid.goto(0, 6);
        term.grid.cursor.visible = true;
        assert_eq!(columns(&term, None, None), [1.0, 2.0, 3.0, 4.0, 6.0]);
        term.grid.cursor.visible = false;
        let selected = Some(((0, 7), (0, 7), false));
        assert_eq!(columns(&term, selected, None), [1.0, 2.0, 3.0, 4.0, 7.0]);
        assert_eq!(columns(&term, None, Some((0, 7, 8))), [1.0, 2.0, 3.0, 4.0, 7.0]);
    }

    #[test]
    fn tab_label_clips_by_character_and_reuses_space() {
        use super::fit_tab_label;

        let mut scratch = String::new();
        let label = "編輯 🌐";
        assert!(std::ptr::eq(fit_tab_label(label, 4, &mut scratch), label));
        assert_eq!(fit_tab_label(label, 0, &mut scratch), "");
        assert_eq!(fit_tab_label(label, 1, &mut scratch), "編");
        assert_eq!(scratch.capacity(), 0);
        assert_eq!(fit_tab_label(label, 3, &mut scratch), "編輯\u{2026}");
        let capacity = scratch.capacity();
        assert_eq!(fit_tab_label("a\u{301}bc", 3, &mut scratch), "a\u{301}\u{2026}");
        assert_eq!(fit_tab_label("abc", 2, &mut scratch), "a\u{2026}");
        assert_eq!(scratch.capacity(), capacity);
        assert_eq!(fit_tab_label("", 0, &mut scratch), "");
    }

    #[test]
    fn tab_widths_preserve_order_and_give_up_the_widest_space_first() {
        use super::fit_widths;

        let mut widths = [100.0, 220.0, 140.0];
        fit_widths(&mut widths, 460.0);
        assert_eq!(widths, [100.0, 220.0, 140.0]);
        fit_widths(&mut widths, 390.0);
        assert_eq!(widths, [100.0, 150.0, 140.0]);
        fit_widths(&mut widths, 300.0);
        assert_eq!(widths, [100.0; 3]);
        fit_widths(&mut widths, 0.0);
        assert_eq!(widths, [1.0; 3]);
        fit_widths(&mut [], 0.0);
    }

    #[test]
    fn static_running_badges_do_not_keep_the_command_timer_awake() {
        use super::ambient_interval_ms;

        let background = [0, 1, 2];
        assert_eq!(ambient_interval_ms(false, &background, true), None);
        assert_eq!(ambient_interval_ms(true, &background, true), Some(1000));
        assert_eq!(ambient_interval_ms(false, &background, false), Some(50));
        assert_eq!(ambient_interval_ms(true, &[], false), Some(50));
        for reduced in [false, true] {
            assert_eq!(ambient_interval_ms(false, &[0, 2, 3, 4], reduced), None);
        }
    }

    fn draw_backgrounds(input: &[u8], cols: usize) -> (Vec<Instance>, f32) {
        let mut term = Terminal::new(2, cols);
        vte::Parser::new().advance(&mut term, input);
        term.grid.cursor.visible = false;
        let mut atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let cell_w = atlas.metrics(FontId::Content).cell_w;
        let palette = Palette::from_theme(ThemeId::Instrument);
        let mut out = Vec::new();
        Renderer::draw_grid(
            &mut atlas,
            &palette,
            &mut out,
            &term,
            0.0,
            0.0,
            true,
            1.0,
            1.0,
            2.0,
            CursorShape::Block,
            None,
            None,
            &[],
            true,
            1.0,
            false,
        );
        (out, cell_w)
    }

    #[test]
    fn selected_blank_rows_clip_linear_and_reversed_block_spans() {
        let mut term = Terminal::new(3, 10);
        term.grid.cursor.visible = false;
        let mut atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let m = atlas.metrics(FontId::Content);
        let palette = Palette::from_theme(ThemeId::Instrument);
        let mut draw = |term: &Terminal, sel| {
            let mut out = Vec::new();
            Renderer::draw_grid(
                &mut atlas, &palette, &mut out, term, 0.0, 0.0, true, 1.0, 1.0, 2.0,
                CursorShape::Block, Some(sel), None, &[], true, 1.0, true,
            );
            out.iter()
                .filter(|i| i.kind == 0 && i.color[3] == 0.9)
                .map(|i| (i.pos[1] / m.cell_h, i.pos[0] / m.cell_w, i.size[0] / m.cell_w))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            draw(&term, ((2, 1), (0, 7), false)),
            [(0.0, 7.0, 3.0), (1.0, 0.0, 10.0), (2.0, 0.0, 2.0)]
        );
        assert_eq!(
            draw(&term, ((2, 1), (0, 7), true)),
            [(0.0, 1.0, 7.0), (1.0, 1.0, 7.0), (2.0, 1.0, 7.0)]
        );
        // Concealed spaces break the run. The empty right half still
        // paints to the last column even with an out-of-range endpoint.
        vte::Parser::new().advance(&mut term, b" \x1b[8m  \x1b[0m");
        assert_eq!(
            draw(&term, ((0, 0), (0, usize::MAX), false)),
            [(0.0, 0.0, 1.0), (0.0, 3.0, 7.0)]
        );
    }

    #[test]
    fn equal_background_cells_share_one_run() {
        let (out, cell_w) = draw_backgrounds(b"\x1b[41m   \x1b[0m", 6);
        assert_eq!(out.len(), 1);
        assert!((out[0].size[0] - cell_w * 3.0).abs() < 0.01);
    }

    #[test]
    fn alternating_background_colors_stay_separate() {
        let (out, cell_w) = draw_backgrounds(b"\x1b[41m \x1b[42m \x1b[41m ", 6);
        assert_eq!(out.len(), 3);
        assert!(out.iter().all(|instance| (instance.size[0] - cell_w).abs() < 0.01));
    }

    #[test]
    fn hidden_cell_breaks_a_background_run() {
        let (out, cell_w) = draw_backgrounds(b"\x1b[41m \x1b[8m \x1b[28m ", 6);
        assert_eq!(out.len(), 2);
        assert!((out[0].pos[0] - 0.0).abs() < 0.01);
        assert!((out[1].pos[0] - cell_w * 2.0).abs() < 0.01);
    }

    #[test]
    fn inverse_foreground_cells_share_a_background_run() {
        let (out, cell_w) = draw_backgrounds(b"\x1b[31;7m  \x1b[27m", 6);
        assert_eq!(out.len(), 1);
        assert!((out[0].size[0] - cell_w * 2.0).abs() < 0.01);
    }

    #[test]
    fn link_preview_keeps_the_real_host_visible() {
        let mut preview = LinkPreview::new("https://account@example.com/releases/stable");
        preview.fit(21);
        assert_eq!(preview.fitted, "example.com  https/r\u{2026}");
        preview.fit(80);
        assert_eq!(preview.fitted, "example.com  https/releases/stable");

        let mut long =
            LinkPreview::new("https://misleading-subdomain.very-long.example.com/path");
        long.fit(12);
        assert_eq!(long.fitted, "mislea\u{2026}e.com");

        let mut deceptive = LinkPreview::new("https://evil-example.com/path");
        deceptive.fit(12);
        assert_eq!(deceptive.fitted, "evil-e\u{2026}e.com");
    }

    #[test]
    fn clipped_placements_and_letterbox_tiles_do_not_allocate_the_color_shelf() {
        let mut term = Terminal::new(4, 8);
        let id = term.images.insert(1600, 5, vec![215; 1600 * 5 * 4]);
        term.grid.place_image_at(id, 0, 0, 2, 2, 0);
        term.grid.set_virtual_placement(id, 8, 4);
        for _ in 0..5 {
            term.grid.linefeed();
        }

        let mut atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let mut out = Vec::new();
        Renderer::push_image_placements(&mut atlas, &mut out, &term, 0.0, 0.0, 10.0, 20.0, false);
        Renderer::push_placeholder_tile(&mut atlas, &mut out, &term, id, 0, 0, 0.0, 0.0, 10.0, 20.0);
        assert!(out.is_empty());
        assert!(atlas.color_pending.is_empty());

        // Scroll one row back into view. The placement is now half visible.
        term.grid.scroll_view(1);
        Renderer::push_image_placements(&mut atlas, &mut out, &term, 0.0, 0.0, 10.0, 20.0, false);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].size, [20.0, 20.0]);
        assert!(!atlas.color_pending.is_empty());
        Renderer::push_placeholder_tile(&mut atlas, &mut out, &term, id, 1, 0, 0.0, 0.0, 10.0, 20.0);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn backends_open_one_at_a_time_until_the_best_adapter() {
        use wgpu::{Backends as B, DeviceType as D};
        let pick = |vulkan: Option<D>, gl: Option<D>| {
            let opened = std::cell::RefCell::new(Vec::new());
            let found = super::best_backend(
                B::VULKAN | B::GL,
                |backend| {
                    opened.borrow_mut().push(backend);
                    let kind = if backend == B::VULKAN { vulkan } else { gl };
                    kind.map(|kind| (backend, kind)).ok_or_else(|| anyhow::anyhow!("no {backend:?}"))
                },
                |&(_, kind)| kind,
            );
            (found.map(|(backend, _)| backend).map_err(|e| e.to_string()), opened.into_inner())
        };
        let both = vec![B::VULKAN, B::GL];
        assert_eq!(pick(Some(D::IntegratedGpu), Some(D::IntegratedGpu)), (Ok(B::VULKAN), vec![B::VULKAN]));
        assert_eq!(pick(Some(D::DiscreteGpu), Some(D::Other)), (Ok(B::VULKAN), both.clone()));
        assert_eq!(pick(Some(D::DiscreteGpu), Some(D::IntegratedGpu)), (Ok(B::GL), both.clone()));
        assert_eq!(pick(Some(D::Cpu), Some(D::Other)), (Ok(B::GL), both.clone()));
        assert_eq!(pick(Some(D::Cpu), Some(D::Cpu)), (Ok(B::VULKAN), both.clone()));
        assert_eq!(pick(None, Some(D::Cpu)), (Ok(B::GL), both.clone()));
        assert_eq!(pick(None, None), (Err("no Backends(VULKAN); no Backends(GL)".into()), both));
    }

    #[test]
    fn image_clip_fully_visible() {
        assert_eq!(clip_image_v(10.0, 50.0, 200.0), Some((10.0, 50.0, 0.0, 1.0)));
    }

    #[test]
    fn image_clip_bottom_overrun() {
        // top at 180 in a 200px pane, 50px tall: the bottom 30px is cropped off
        let (vt, vh, u0, u1) = clip_image_v(180.0, 50.0, 200.0).unwrap();
        assert_eq!((vt, vh), (180.0, 20.0));
        assert_eq!(u0, 0.0);
        assert!((u1 - 0.4).abs() < 1e-6);
    }

    #[test]
    fn image_clip_scrolled_above_top() {
        // top 30px above the viewport: show the lower 20px, uv starts mid-image
        let (vt, vh, u0, u1) = clip_image_v(-30.0, 50.0, 200.0).unwrap();
        assert_eq!((vt, vh), (0.0, 20.0));
        assert!((u0 - 0.6).abs() < 1e-6);
        assert_eq!(u1, 1.0);
    }

    #[test]
    fn image_clip_fully_offscreen() {
        assert!(clip_image_v(-60.0, 50.0, 200.0).is_none()); // wholly above
        assert!(clip_image_v(250.0, 50.0, 200.0).is_none()); // wholly below
        assert!(clip_image_v(10.0, 0.0, 200.0).is_none()); // degenerate height
    }

    #[test]
    fn live_bottom_keeps_a_stable_scrollbar() {
        let mut term = Terminal::new(2, 4);
        term.grid.linefeed();
        term.grid.linefeed();
        assert_eq!(term.grid.view_offset, 0);
        assert_eq!(term.grid.scrollback.len(), 1);

        let mut atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let palette = Palette::from_theme(ThemeId::Instrument);
        let mut draw = |term: &Terminal| {
            let mut out = Vec::new();
            Renderer::draw_grid(
                &mut atlas,
                &palette,
                &mut out,
                term,
                0.0,
                0.0,
                true,
                1.0,
                1.0,
                2.0,
                CursorShape::Block,
                None,
                None,
                &[],
                true,
                1.0,
                true,
            );
            out.len()
        };

        let empty = Terminal::new(2, 4);
        assert_eq!(draw(&term), draw(&empty) + 2);
    }

    // "x ==> y" paints its punctuation as ONE ligature strip instance where
    // the per-cell path pushed three glyphs; ligatures=false restores those
    #[test]
    fn ligature_run_collapses_to_one_instance() {
        let mut term = Terminal::new(2, 12);
        let mut p = vte::Parser::new();
        p.advance(&mut term, b"x ==> y");
        let mut atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let palette = Palette::from_theme(ThemeId::Instrument);
        let draw = |liga: bool, atlas: &mut GlyphAtlas| {
            let mut out = Vec::new();
            Renderer::draw_grid(
                atlas,
                &palette,
                &mut out,
                &term,
                0.0,
                0.0,
                true,
                1.0,
                1.0,
                2.0,
                CursorShape::Block,
                None,
                None,
                &[],
                true,
                1.0,
                liga,
            );
            out.len()
        };
        let per_cell = draw(false, &mut atlas);
        let ligated = draw(true, &mut atlas);
        assert_eq!(ligated, per_cell - 2, "three run cells collapse into one strip");
    }

    // a run over colored backgrounds must flush its strip AFTER every covered
    // cell's bg rect, or the later rects wash the ligature's tail (instances
    // paint in vec order); regression for the adversarial-review P1
    #[test]
    fn ligature_strip_paints_over_covered_cell_backgrounds() {
        let mut term = Terminal::new(2, 8);
        let mut p = vte::Parser::new();
        p.advance(&mut term, b"\x1b[41m==>\x1b[0m");
        let mut atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let palette = Palette::from_theme(ThemeId::Instrument);
        let mut out = Vec::new();
        Renderer::draw_grid(
            &mut atlas,
            &palette,
            &mut out,
            &term,
            0.0,
            0.0,
            true,
            1.0,
            1.0,
            2.0,
            CursorShape::Block,
            None,
            None,
            &[],
            true,
            1.0,
            true,
        );
        let cell_w = atlas.metrics(super::FontId::Content).cell_w;
        let cell_h = atlas.metrics(super::FontId::Content).cell_h;
        let strip = out
            .iter()
            .position(|i| i.kind == 1 && i.size[0] > cell_w * 2.5)
            .expect("the ==> run renders as one strip");
        // the red bg rects of all three covered cells precede the strip
        let last_run_bg = out
            .iter()
            .enumerate()
            .filter(|(_, i)| i.kind == 0 && i.pos[1] < cell_h * 0.5 && i.pos[0] < cell_w * 2.5)
            .map(|(j, _)| j)
            .max()
            .expect("bg rects present");
        assert!(last_run_bg < strip, "bg {last_run_bg} must precede strip {strip}");
    }

    // kitty z-index: a z<0 placement's quad must land before every cell
    // instance (so text and colored backgrounds paint over it), a z>=0 one
    // after them (instances paint in vec order)
    #[test]
    fn negative_z_placements_paint_beneath_the_cells() {
        let mut term = Terminal::new(4, 10);
        let mut p = vte::Parser::new();
        p.advance(&mut term, b"\x1b[41mxx\x1b[0m");
        let under_id = term.images.insert(1, 1, vec![9, 9, 9, 255]);
        let over_id = term.images.insert(1, 1, vec![7, 7, 7, 255]);
        term.grid.place_image_at(under_id, 0, 0, 1, 1, -1);
        term.grid.place_image_at(over_id, 0, 0, 1, 1, 0);
        let mut atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let palette = Palette::from_theme(ThemeId::Instrument);
        let mut out = Vec::new();
        Renderer::draw_grid(
            &mut atlas,
            &palette,
            &mut out,
            &term,
            0.0,
            0.0,
            true,
            1.0,
            1.0,
            2.0,
            CursorShape::Block,
            None,
            None,
            &[],
            true,
            1.0,
            false,
        );
        let quads: Vec<usize> =
            out.iter().enumerate().filter(|(_, i)| i.kind == 3).map(|(j, _)| j).collect();
        assert_eq!(quads.len(), 2, "both placements render");
        let bgs: Vec<usize> =
            out.iter().enumerate().filter(|(_, i)| i.kind == 0).map(|(j, _)| j).collect();
        assert!(!bgs.is_empty(), "the red cells push bg rects");
        assert!(quads[0] < *bgs.first().unwrap(), "z=-1 sits beneath every cell rect");
        assert!(quads[1] > *bgs.last().unwrap(), "z=0 sits above the cell rects");
    }

    // kitty unicode placeholders: each placeholder cell paints its own tile of
    // the virtual placement, and a bare cell inherits row/col from its left
    // neighbor per the protocol's omitted-diacritic rules
    #[test]
    fn placeholder_cells_tile_their_virtual_placement() {
        let mut term = Terminal::new(2, 10);
        // a 2x1 image virtually placed into a 2x1 cell box
        let id = term.images.insert(2, 1, vec![255, 255, 255, 255, 0, 0, 0, 255]);
        term.grid.set_virtual_placement(id, 2, 1);
        // fg indexed color = image id; first cell says row 0 col 0, the bare
        // second cell inherits row 0 and col 1
        let mut p = vte::Parser::new();
        let text = format!("\x1b[38;5;{id}m\u{10EEEE}\u{305}\u{305}\u{10EEEE}\x1b[0m");
        p.advance(&mut term, text.as_bytes());
        let mut atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let palette = Palette::from_theme(ThemeId::Instrument);
        let mut out = Vec::new();
        Renderer::draw_grid(
            &mut atlas,
            &palette,
            &mut out,
            &term,
            0.0,
            0.0,
            true,
            1.0,
            1.0,
            2.0,
            CursorShape::Block,
            None,
            None,
            &[],
            true,
            1.0,
            false,
        );
        let tiles: Vec<&super::Instance> = out.iter().filter(|i| i.kind == 3).collect();
        assert_eq!(tiles.len(), 2, "both placeholder cells paint a tile");
        let cell_w = atlas.metrics(super::FontId::Content).cell_w;
        assert_eq!(tiles[0].pos[0], 0.0);
        assert!((tiles[1].pos[0] - cell_w).abs() < 0.01, "second tile sits in column 1");
        // the box is wider than tall, so the fit spans the full width: the
        // left tile samples the image's left half, the right tile its right
        assert!((tiles[0].uv_max[0] - tiles[1].uv_min[0]).abs() < 1e-6);
        assert!(tiles[0].uv_min[0] < tiles[0].uv_max[0]);
        // no glyph instances: the placeholder chars render as image, not text
        assert!(!out.iter().any(|i| i.kind == 1), "no text glyphs for placeholder cells");
    }

    #[test]
    fn preedit_cell_offsets_span_widths() {
        use super::preedit_cell_offset;
        let s = "aあb"; // 1 + 2 + 1 cells
        assert_eq!(preedit_cell_offset(s, 0), 0);
        assert_eq!(preedit_cell_offset(s, 1), 1);
        assert_eq!(preedit_cell_offset(s, 4), 3);
        assert_eq!(preedit_cell_offset(s, s.len()), 4);
        // a combining mark occupies no cell of its own
        assert_eq!(preedit_cell_offset("e\u{301}", 3), 1);
    }

    fn preedit_rects(term: &Terminal, text: &str, caret: Option<(usize, usize)>) -> Vec<super::Instance> {
        let mut atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let palette = Palette::from_theme(ThemeId::Instrument);
        let mut out = Vec::new();
        Renderer::draw_preedit(
            &mut atlas,
            &palette,
            &mut out,
            term,
            0.0,
            0.0,
            super::PreeditView { text, caret },
            2.0,
        );
        out
    }

    #[test]
    fn preedit_draws_nothing_when_empty_or_scrolled() {
        let mut term = Terminal::new(2, 10);
        assert!(preedit_rects(&term, "", Some((0, 0))).is_empty());
        term.grid.linefeed();
        term.grid.linefeed();
        term.grid.view_offset = 1;
        assert!(preedit_rects(&term, "abc", Some((0, 0))).is_empty());
    }

    #[test]
    fn preedit_bg_covers_the_run_at_the_cursor() {
        let atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let cell_w = atlas.metrics(super::FontId::Content).cell_w;
        let mut term = Terminal::new(2, 10);
        term.grid.cursor.col = 2;
        let out = preedit_rects(&term, "abc", Some((3, 3)));
        // the bg fill is the first instance: at the cursor cell, 3 cells wide
        assert_eq!(out[0].pos[0], 2.0 * cell_w);
        assert_eq!(out[0].size[0], 3.0 * cell_w);
        // end caret: the bar is the last instance, one run-width right of the start
        assert_eq!(out.last().unwrap().pos[0], 5.0 * cell_w);
        assert_eq!(out.last().unwrap().size[0], 2.0);
    }

    #[test]
    fn preedit_slides_left_at_the_right_edge() {
        let atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let cell_w = atlas.metrics(super::FontId::Content).cell_w;
        let mut term = Terminal::new(2, 10);
        term.grid.cursor.col = 8;
        let out = preedit_rects(&term, "abc", Some((0, 0)));
        assert_eq!(out[0].pos[0], 7.0 * cell_w);
        assert_eq!(out[0].size[0], 3.0 * cell_w);
    }

    #[test]
    fn preedit_wider_than_the_pane_keeps_its_tail() {
        let atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let cell_w = atlas.metrics(super::FontId::Content).cell_w;
        let term = Terminal::new(2, 4);
        // 8 cells into a 4-col pane: the head clips, the tail stays visible
        let out = preedit_rects(&term, "abcdefgh", None);
        assert_eq!(out[0].pos[0], 0.0);
        assert_eq!(out[0].size[0], 4.0 * cell_w);
    }

    #[test]
    fn preedit_active_clause_gets_a_thick_line() {
        let atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let cell_w = atlas.metrics(super::FontId::Content).cell_w;
        let term = Terminal::new(2, 10);
        // clause spans bytes 0..3 = cells 0..3
        let out = preedit_rects(&term, "abc", Some((0, 3)));
        let clause = out.last().unwrap();
        assert_eq!(clause.pos[0], 0.0);
        assert_eq!(clause.size[0], 3.0 * cell_w);
        // double the single-line thickness marks it as active
        let single = &out[out.len() - 2];
        assert_eq!(clause.size[1], single.size[1] * 2.0);
    }

    #[test]
    fn scrollbar_uses_the_right_padding_gutter() {
        let thumb = Renderer::scrollbar_geom(10.0, 20.0, 4, 2, 8.0, 16.0, 2.0, 10, 0).unwrap();
        assert!(thumb.track_x >= 10.0 + 4.0 * 8.0);
    }

    #[test]
    fn scrollbar_renders_a_prompt_tick() {
        let mut marked = Terminal::new(2, 4);
        marked.grid.mark_prompt();
        marked.grid.linefeed();
        marked.grid.linefeed();
        let mut plain = Terminal::new(2, 4);
        plain.grid.linefeed();
        plain.grid.linefeed();

        let mut atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let palette = Palette::from_theme(ThemeId::Instrument);
        let mut draw = |term: &Terminal| {
            let mut out = Vec::new();
            Renderer::draw_grid(
                &mut atlas,
                &palette,
                &mut out,
                term,
                0.0,
                0.0,
                true,
                1.0,
                1.0,
                2.0,
                CursorShape::Block,
                None,
                None,
                &[],
                true,
                1.0,
                true,
            );
            out.len()
        };

        assert_eq!(draw(&marked), draw(&plain) + 1);
    }

    // a prompt at the live bottom lands its tick inside the thumb; it must
    // paint as a dark notch (bg), not the paper color that vanishes into it
    #[test]
    fn bottom_prompt_tick_notches_the_thumb() {
        let mut term = Terminal::new(2, 4);
        term.grid.linefeed();
        term.grid.linefeed();
        term.grid.mark_prompt();

        let mut atlas = GlyphAtlas::new(14.0, 12.5, 1.0, None, 1.32);
        let palette = Palette::from_theme(ThemeId::Instrument);
        let mut out = Vec::new();
        Renderer::draw_grid(
            &mut atlas,
            &palette,
            &mut out,
            &term,
            0.0,
            0.0,
            true,
            1.0,
            1.0,
            2.0,
            CursorShape::Block,
            None,
            None,
            &[],
            true,
            1.0,
            true,
        );
        let tick = out.last().unwrap();
        let bg = palette.bg.to_linear_f32();
        assert_eq!(&tick.color[..3], &bg[..3]);
    }

    #[test]
    fn tier2_hex_color_parses_3_and_6_digit() {
        use super::{Renderer, Rgb};
        assert_eq!(Renderer::parse_hex_rgb("fff"), Some(Rgb::new(255, 255, 255)));
        assert_eq!(Renderer::parse_hex_rgb("000"), Some(Rgb::new(0, 0, 0)));
        assert_eq!(Renderer::parse_hex_rgb("6486a6"), Some(Rgb::new(0x64, 0x86, 0xa6)));
        assert_eq!(Renderer::parse_hex_rgb("f0a"), Some(Rgb::new(255, 0, 170)));
    }

    #[test]
    fn tier2_hex_color_rejects_bad_input() {
        use super::Renderer;
        assert!(Renderer::parse_hex_rgb("").is_none());
        assert!(Renderer::parse_hex_rgb("12").is_none());
        assert!(Renderer::parse_hex_rgb("12345").is_none());
        assert!(Renderer::parse_hex_rgb("gg00zz").is_none());
    }

    #[test]
    fn dock_color_resolves_roles_hex_and_fallback() {
        use super::{resolve_dock_color, Palette, ThemeId};
        let p = Palette::from_theme(ThemeId::Instrument);
        assert_eq!(resolve_dock_color(&p, "paper"), p.paper);
        assert_eq!(resolve_dock_color(&p, "ink"), p.ink1);
        assert_eq!(resolve_dock_color(&p, "ink1"), p.ink1);
        assert_eq!(resolve_dock_color(&p, "rule2"), p.rule2);
        // accent maps to the high-contrast paper color, like the widget title
        assert_eq!(resolve_dock_color(&p, "accent"), p.paper);
        // a #hex spec snaps to the theme's nearest color: its own exact color
        // comes back unchanged, and pure red lands on the theme's red
        assert_eq!(resolve_dock_color(&p, &format!("#{:02x}{:02x}{:02x}", p.paper.r, p.paper.g, p.paper.b)), p.paper);
        assert_eq!(resolve_dock_color(&p, "#ff0000"), p.ansi_color(1));
        assert_eq!(resolve_dock_color(&p, "ok"), p.ansi_color(2));
        assert_eq!(resolve_dock_color(&p, "ansi12"), p.ansi_color(12));
        assert_eq!(resolve_dock_color(&p, "ansi16"), p.text2);
        // anything unrecognized falls back to the dock body color
        assert_eq!(resolve_dock_color(&p, "chartreuse"), p.text2);
        assert_eq!(resolve_dock_color(&p, "#zzz"), p.text2);
    }

    #[test]
    fn canvas_rect_clips_to_its_box() {
        use super::canvas_rect_px;
        let b = (100.0_f32, 200.0_f32, 80.0_f32, 40.0_f32);
        // a full-box primitive maps to the whole box
        assert_eq!(canvas_rect_px(b, 0.0, 0.0, 1.0, 1.0), Some((100.0, 200.0, 80.0, 40.0)));
        // a primitive starting mid-box and over-wide is clipped to the box edges
        let (rx, ry, rw, rh) = canvas_rect_px(b, 0.5, 0.5, 1.0, 1.0).unwrap();
        assert_eq!((rx, ry), (140.0, 220.0));
        assert!((rx + rw - (b.0 + b.2)).abs() < 1e-4, "right edge must stay inside the box");
        assert!((ry + rh - (b.1 + b.3)).abs() < 1e-4, "bottom edge must stay inside the box");
        // a sub-pixel primitive is dropped
        assert_eq!(canvas_rect_px(b, 0.0, 0.0, 0.001, 0.001), None);
        // a zero-room primitive at the far corner is dropped
        assert_eq!(canvas_rect_px(b, 1.0, 1.0, 0.5, 0.5), None);
    }
}

/// round a tightly-packed RGBA row up to wgpu's 256-byte copy alignment
#[cfg(any(test, debug_assertions))]
fn padded_bytes_per_row(width: u32) -> u32 {
    let unpadded = width * 4;
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    unpadded.div_ceil(align) * align
}

/// serialize every gpu-using test: the ci vm's software adapter intermittently
/// dies with STATUS_ACCESS_VIOLATION when device work runs concurrently from
/// the parallel test harness
#[cfg(test)]
fn gpu_serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// one adapter enumeration + device shared by every gpu test (device and queue
/// are cloneable handles); per-test enumeration serialized behind gpu_serial
/// costs over a minute of wall clock. None when the machine has no adapter
#[cfg(test)]
fn test_device() -> Option<(wgpu::Device, wgpu::Queue)> {
    static DEV: std::sync::OnceLock<Option<(wgpu::Device, wgpu::Queue)>> = std::sync::OnceLock::new();
    DEV.get_or_init(|| {
        let mut desc = without_indirect_validation(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        desc.backends = wgpu::Backends::all();
        let instance = wgpu::Instance::new(desc);
        let device = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))
        .ok()
        .and_then(|adapter| {
            pollster::block_on(adapter.request_device(&device_descriptor("termie-test-shared")))
            .ok()
        });
        if device.is_none() {
            use std::io::Write;
            // the raw handle, because libtest swallows eprintln from passing tests
            let _ = writeln!(std::io::stderr(), "note: no gpu adapter, so the gpu and golden-ui tests pass without running");
        }
        device
    })
    .clone()
}

/// a headless renderer on the shared test device, holding the gpu lock for
/// as long as the guard lives; None when the machine has no adapter
#[cfg(test)]
pub(crate) fn headless_for_tests(w: u32, h: u32, scale: f32) -> Option<(Renderer, std::sync::MutexGuard<'static, ()>)> {
    let guard = gpu_serial();
    let (device, queue) = test_device()?;
    Some((Renderer::new_headless_on(device, queue, w, h, 14.0, tokens::CHROME_PT, scale), guard))
}

#[cfg(test)]
mod gpu_tests {
    // the shared surfaceless device, or None when no adapter is present
    // (validation tests skip rather than fail)
    fn headless_device() -> Option<(wgpu::Device, wgpu::Queue)> {
        super::test_device()
    }

    #[test]
    fn selected_padding_matches_individual_cells_in_the_frame() {
        let Some((mut r, _guard)) = super::headless_for_tests(960, 240, 1.25) else {
            return;
        };
        r.settle_reveal();
        r.set_cursor_blink(false);
        r.set_min_contrast(7.0);
        let rect = r.content_rect();
        let (_, _, cols, rows) = r.pane_metrics(rect);
        let mut term = super::Terminal::new(rows, cols);
        vte::Parser::new().advance(&mut term, b"git \x1b[4m   \x1b[0;8m \x1b[0m \x1b[44m      \x1b[0m");
        let mut pane = super::PaneView {
            term: &term, rect, focused: true, sel: Some(((0, 1), (0, cols - 3), false)),
            flash: 0.0, link: None, theme: None, status: 0, preedit: None,
        };
        let merged = r.render_rgba(std::slice::from_ref(&pane), true, false, false).unwrap();
        let count = r.scratch.len();
        // An empty link span forces the ordinary per-cell overlay path
        // without adding a visible underline.
        pane.link = Some((0, cols, cols));
        let individual = r.render_rgba(&[pane], true, false, false).unwrap();
        assert!(r.scratch.len() > count);
        assert!(individual == merged);
    }

    #[test]
    fn a_frame_that_repacks_the_atlas_draws_all_its_text() {
        let Some((mut r, _guard)) = super::headless_for_tests(960, 320, 1.25) else {
            return;
        };
        r.settle_reveal();
        r.set_cursor_blink(false);
        let rect = r.content_rect();
        let (_, _, cols, rows) = r.pane_metrics(rect);
        let mut term = super::Terminal::new(rows, cols);
        vte::Parser::new().advance(&mut term, b"$ icat photo.png\r\n");
        // wider than the atlas starts out, so placing it repacks everything
        let photo = term.images.insert(1200, 40, vec![200; 1200 * 40 * 4]);
        term.grid.place_image(photo, 0, 0, 0);
        let pane = super::PaneView {
            term: &term, rect, focused: true, sel: None, flash: 0.0, link: None, theme: None, status: 0, preedit: None,
        };
        let first = r.render_rgba(std::slice::from_ref(&pane), true, false, false).unwrap();
        assert_eq!(r.atlas_gpu_dim, 2048);
        assert!(r.render_rgba(&[pane], true, false, false).unwrap() == first);
    }

    /// feed `steps` to a busy or blinking pane, compare each frame with a whole
    /// redraw of it, and return the largest difference of a color channel and
    /// how the kept frame was left after each step
    fn draw_steps(r: &mut super::Renderer, steps: &[&str]) -> (u8, Vec<Option<u8>>) {
        r.settle_reveal();
        r.set_tabs(vec!["build".into(), "logs".into()], 0);
        let rect = r.content_rect();
        let (_, _, cols, rows) = r.pane_metrics(rect);
        let mut term = super::Terminal::new(rows, cols);
        let mut parser = vte::Parser::new();
        parser.advance(&mut term, b"cargo build\r\n\x1b[44m compiling \x1b[0m => 10%");
        let mut off = 0;
        let mut left = Vec::new();
        for (i, step) in (1..).zip(steps) {
            parser.advance(&mut term, step.as_bytes());
            r.start = r.start.checked_sub(std::time::Duration::from_millis(230)).unwrap();
            r.blink_since = std::time::Instant::now().checked_sub(std::time::Duration::from_millis(190) * i).unwrap();
            let panes = [super::PaneView {
                term: &term, rect, focused: true, sel: r.selecting.then_some(((0, 3), (i as usize, 30), false)), flash: 0.0, link: None,
                theme: None, status: 1, preedit: None,
            }];
            let frame = r.render_rgba(&panes, true, false, false).unwrap();
            left.push(r.kept_frame.as_ref().map(|(_, wholes)| *wholes));
            let (target, _) = r.offscreen.clone().unwrap();
            let kept = r.kept_frame.take();
            let quads = std::mem::take(&mut r.shown);
            r.draw_frame(&target, 1.0, &quads, None);
            r.shown = quads;
            r.kept_frame = kept;
            off = r.read_offscreen().iter().zip(&frame).map(|(a, b)| a.abs_diff(*b)).fold(off, u8::max);
        }
        (off, left)
    }

    #[test]
    fn patched_frames_match_whole_ones() {
        let Some((mut r, _guard)) = super::headless_for_tests(960, 320, 1.25) else {
            return;
        };
        r.set_cursor_blink(false);
        r.set_tab_status(vec![1, 1]);
        let steps = ["", "", "\x1b[4D2", "\x1b[5;60H", "\x1b[7;9H", "\u{e9}", " still going", "", ""];
        let (off, left) = draw_steps(&mut r, &steps);
        assert_eq!(off, 0);
        assert!(left[1..].iter().all(|kept| *kept == Some(0)), "{left:?}");
        r.set_tab_status(vec![0, 0]);
        r.render_rgba(&[], true, false, false).unwrap();
        assert!(r.kept_frame.is_none() && r.shown.is_empty());
    }

    #[test]
    fn a_copied_background_matches_a_shaded_one() {
        let Some((mut r, _guard)) = super::headless_for_tests(970, 310, 1.25) else {
            return;
        };
        r.settle_reveal();
        for (theme, height) in [(super::ThemeId::Instrument, 310), (super::ThemeId::Paper, 310), (super::ThemeId::Paper, 260)] {
            r.set_theme(theme);
            if r.config.height != height {
                r.resize(970, height);
                r.offscreen = super::Renderer::new_headless_on(r.device.clone(), r.queue.clone(), 970, height, 14.0, 12.0, 1.25).offscreen;
            }
            let (target, _) = r.offscreen.clone().unwrap();
            let [copied, shaded] = [true, false].map(|software| {
                r.software = software;
                if !software {
                    r.wash_strip = None;
                }
                let (instances, _) = r.stage_frame(&[], &[], true, false, false);
                r.draw_frame(&target, 1.0, &instances, None);
                assert_eq!(r.wash_strip.is_some(), software);
                r.read_offscreen()
            });
            let off = copied.iter().zip(&shaded).map(|(a, b)| a.abs_diff(*b)).max();
            assert!(off <= Some(1), "{off:?}");
        }
    }

    #[test]
    fn a_blinking_cursor_patches_frames_until_it_settles() {
        let Some((mut r, _guard)) = super::headless_for_tests(960, 320, 1.25) else {
            return;
        };
        assert!(r.cursor_wake(true, false).is_some());
        let (off, left) = draw_steps(&mut r, &["", "g", "i", "t", " ", "status", "\x08\x1b[K", "\r\n$ ", "", ""]);
        assert_eq!(off, 0);
        assert!(left[1..].iter().all(|kept| *kept == Some(0)), "{left:?}");
        r.blink_since = r.blink_since.checked_sub(std::time::Duration::from_secs(60)).unwrap();
        assert!(r.cursor_wake(true, false).is_none());
        assert!(r.kept_frame.is_none() && r.shown.is_empty());
    }

    #[test]
    fn a_dragged_selection_patches_frames_until_it_is_let_go() {
        let Some((mut r, _guard)) = super::headless_for_tests(960, 320, 1.25) else {
            return;
        };
        r.set_cursor_blink(false);
        assert!(r.cursor_wake(false, true).is_none());
        let text: String = (0..9).map(|i| format!("\x1b[{};1H{i} the quick brown fox jumps over the lazy dog", i + 1)).collect();
        let (off, left) = draw_steps(&mut r, &[&text, "", "", "", "", ""]);
        assert!(off <= 1, "{off}");
        assert!(left[1..].iter().all(|kept| *kept == Some(0)), "{left:?}");
        assert!(r.cursor_wake(false, false).is_none());
        assert!(r.kept_frame.is_none() && r.shown.is_empty());
    }

    #[test]
    fn inserted_and_removed_text_is_patched() {
        let Some((mut r, _guard)) = super::headless_for_tests(960, 320, 1.25) else {
            return;
        };
        r.set_cursor_blink(false);
        r.set_tab_status(vec![1, 1]);
        let words = "the quick brown fox jumps over the lazy dog and runs off";
        let full: String = (0..12).map(|i| format!("\x1b[{};1H{}", i + 1, &words[i..i + 44])).collect();
        let steps = [
            "", "\x1b[2;4H\x1b[2@go", "\x1b[2;1H\x1b[K\x1b[44m linking \x1b[0m => 95%, 3 left", "\x1b[2;3H\x1b[4P", "\x1b[2J", "",
            &full, "", "\x1b[S", "\x1b[S", "\x1b[3;9Hx", "",
        ];
        let (off, left) = draw_steps(&mut r, &steps);
        // a gradient row on a rounding edge may round the other way when only
        // part of it is drawn
        assert!(off <= 1, "{off}");
        assert_eq!(left, [None, Some(0), Some(0), Some(0), Some(0), Some(0), Some(1), Some(0), Some(1), Some(2), Some(0), Some(0)]);
    }

    #[test]
    fn bundled_prompt_and_window_chrome_need_no_system_scan() {
        let Some((mut r, _guard)) = super::headless_for_tests(1000, 640, 1.0) else {
            return;
        };
        r.settle_reveal();
        r.set_cursor_blink(false);
        r.prewarm_glyphs();
        r.set_tabs(vec!["cmd".into()], 0);
        let rect = r.content_rect();
        let (_, _, cols, rows) = r.pane_metrics(rect);
        let mut term = super::Terminal::new(rows, cols);
        vte::Parser::new().advance(&mut term, b"C:\\Users\\test> git status\r\nOn branch main\r\nC:\\Users\\test>");
        let panes = [super::PaneView {
            term: &term, rect, focused: true, sel: None, flash: 0.0, link: None,
            theme: None, status: 0, preedit: None,
        }];
        let first = r.render_rgba(&panes, false, false, false).unwrap();
        assert_eq!(r.atlas_texture.height(), super::atlas::MIN_MONO_ROWS);
        // A tall coverage icon forces a mono-only resize. The normal
        // prompt must retain its cached text UVs and the same pixels.
        r.atlas.get_icon(super::icons::Icon::Gear, 310, 2.0).unwrap();
        assert!(r.render_rgba(&panes, false, false, false).unwrap() == first);
        assert_eq!(r.atlas_texture.height(), 512);
        assert_eq!(r.color_texture.height(), super::atlas::MIN_COLOR_ROWS);
        r.set_content_pt(15.0);
        r.render_rgba(&panes, false, false, false).unwrap();
        assert_eq!(r.atlas_texture.height(), super::atlas::MIN_MONO_ROWS);
        assert!(!r.needs_fallback());
        assert!(!r.needs_startup_fonts(None));
        assert!(!r.needs_startup_fonts(Some(r.font_name())));
        assert!(r.needs_startup_fonts(Some("Consolas")));
    }

    #[test]
    fn sparse_atlas_uploads_survive_repack_and_reupload() {
        let Some((mut r, _guard)) = super::headless_for_tests(160, 96, 1.0) else {
            return;
        };
        r.settle_reveal();
        r.set_cursor_blink(false);
        r.prewarm_glyphs();
        let plain = r.render_rgba(&[], false, false, true).unwrap();
        assert!(r.atlas.color_pending.is_empty());
        assert_eq!(r.color_texture.height(), super::atlas::MIN_COLOR_ROWS);
        r.set_background_image(Some((vec![191; 4 * 8 * 8], 8, 8)), 1.0);
        let color = r.render_rgba(&[], false, false, true).unwrap();
        assert!(plain != color);
        assert_eq!(r.color_texture.height(), super::atlas::MIN_COLOR_ROWS);

        // Allocate taller rows without changing the displayed image. Its
        // cached UVs and text must survive an independent color resize.
        let key = crate::image::alloc_key();
        assert!(r.atlas.get_image(key, &[127; 4 * 100], 1, 100).is_some());
        assert!(r.render_rgba(&[], false, false, true).unwrap() == color);
        assert_eq!(r.color_texture.height(), 128);
        r.set_content_pt(15.0);
        assert!(r.render_rgba(&[], false, false, true).unwrap() == color);
        assert_eq!(r.color_texture.height(), super::atlas::MIN_COLOR_ROWS);
        // fresh textures as after a lost device: text, color glyphs and
        // images pack again on the next draw
        r.atlas.forget_glyphs();
        r.atlas_gpu_dim = 0;
        assert!(r.render_rgba(&[], false, false, true).unwrap() == color);
        assert!(r.atlas.mono_pending.is_empty() && r.atlas.color_pending.is_empty());

        // A 1024-wide image plus padding forces a grow. The full-upload
        // path must now work with a replacement texture and no mono rows.
        r.set_background_image(Some((vec![191; 4 * 1024 * 8], 1024, 8)), 1.0);
        let grown = r.render_rgba(&[], false, false, true).unwrap();
        assert!(grown != plain);
        let center = (48 * 160 + 80) * 4;
        assert_eq!(&grown[center..center + 4], &color[center..center + 4]);
        assert_eq!(r.atlas_gpu_dim, 2048);
        assert_eq!(r.color_texture.width(), 2048);
        r.set_background_image(None, 1.0);
        r.set_content_pt(14.0);
        assert!(r.render_rgba(&[], false, false, true).unwrap() == plain);
        assert_eq!(r.atlas.color_pending.capacity(), 0);
        assert_eq!(r.color_texture.height(), super::atlas::MIN_COLOR_ROWS);

        r.set_background_image(Some((vec![191; 4 * 8 * 8], 8, 8)), 1.0);
        let restored = r.render_rgba(&[], false, false, true).unwrap();
        assert_eq!(&restored[center..center + 4], &color[center..center + 4]);
        assert_eq!(r.color_texture.width(), 2048);
    }

    // validate shader.wgsl through naga's front-end without a window — catches
    // wgsl syntax/type errors (a malformed binding or fragment branch)
    #[test]
    fn shader_validates() {
        let _gpu = super::gpu_serial();
        let Some((device, _queue)) = headless_device() else {
            return;
        };
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let _module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("cell-shader-test"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });
        let err = pollster::block_on(scope.pop());
        assert!(err.is_none(), "shader.wgsl failed validation: {err:?}");
    }

    // build the real bind group layouts + cell pipeline headlessly: catches a
    // shader/layout binding mismatch, e.g. if the color-emoji bindings 4/5 in
    // shader.wgsl and build_atlas_bgl ever drift apart
    #[test]
    fn pipeline_validates() {
        let _gpu = super::gpu_serial();
        let Some((device, _queue)) = headless_device() else {
            return;
        };
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let uniform_bgl = super::build_uniform_bgl(&device);
        let atlas_bgl = super::build_atlas_bgl(&device);
        let _pipeline =
            super::build_cell_pipeline(&device, &uniform_bgl, &atlas_bgl, wgpu::TextureFormat::Bgra8UnormSrgb);
        let err = pollster::block_on(scope.pop());
        assert!(err.is_none(), "cell pipeline failed validation: {err:?}");
    }
}

#[cfg(test)]
mod hit_tests {
    use super::*;

    // a real headless renderer on the shared test device, or None when no gpu
    // adapter is present (e.g. CI), so these skip rather than fail
    fn headless() -> Option<Renderer> {
        let (device, queue) = test_device()?;
        // tall enough that both market rows render, so two distinct rows can be
        // routed; scale 1.0 keeps the layout math simple
        Some(Renderer::new_headless_on(device, queue, 1280, 900, 14.0, 12.5, 1.0))
    }

    fn tmp_png(tag: &str) -> String {
        let mut p = std::env::temp_dir();
        p.push(format!("termie-hittest-{tag}-{}.png", std::process::id()));
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn drag_hints_stay_on_drag_handles() {
        assert_eq!(
            drag_hint_variants(Some(Hot::WindowTabs))[0],
            ("DRAG BADGE", "merge all tabs into another window")
        );
        assert_eq!(
            drag_hint_variants(Some(Hot::Tab(2)))[0],
            ("DRAG TAB", "reorder \u{00b7} move between windows \u{00b7} pull out")
        );
        assert!(drag_hint_variants(Some(Hot::TabClose(2))).is_empty());
        assert!(drag_hint_variants(Some(Hot::Gear)).is_empty());
    }

    #[test]
    fn tab_hit_geometry_is_current_before_paint_and_shared_until_it_changes() {
        let _gpu = gpu_serial();
        let Some(mut r) = headless() else { return };
        let check = |r: &Renderer| {
            let cached = r.tab_layout();
            let fresh = r.compute_tab_layout();
            assert_eq!(cached.tabs, fresh.tabs);
            assert_eq!(cached.wordmark, fresh.wordmark);
            assert_eq!(cached.newtab, fresh.newtab);
            assert_eq!(cached.newtab_menu, fresh.newtab_menu);
            let right_edge = r.control_rects()[0].1;
            for &(i, (x, y, w, h), (cx, cy, cw, ch)) in &fresh.tabs {
                // Extremely narrow windows can put controls over the tabs;
                // their existing hit priority (and zero-width targets) stands.
                let (px, py) = (x + 1.0, y + h * 0.5);
                if w > 2.0 && px < right_edge {
                    assert!(matches!(r.hit_test(px, py), Hit::Button(Hot::Tab(j)) if j == i));
                }
                if cw > 0.0 && cx + cw * 0.5 < right_edge {
                    assert!(matches!(r.hit_test(cx + cw * 0.5, cy + ch * 0.5), Hit::Button(Hot::TabClose(j)) if j == i));
                }
            }
            assert!(Arc::ptr_eq(&cached, &r.tab_layout()));
            cached
        };
        let labels = || vec!["build".to_owned(), "shell".to_owned(), "notes".to_owned()];
        r.set_tabs(labels(), 0);
        let initial = check(&r);
        r.set_tabs(labels(), 2);
        assert!(Arc::ptr_eq(&initial, &check(&r)), "switching tabs needs no layout");
        r.resize(900, 600);
        let resized = check(&r);
        assert!(!Arc::ptr_eq(&initial, &resized));
        r.resize(900, 650);
        assert!(Arc::ptr_eq(&resized, &check(&r)), "height doesn't resize the tab strip");
        r.set_tabs(vec!["a renamed tab".into(), "a longer title".into(), "λ".into()], 1);
        let renamed = check(&r);
        assert!(!Arc::ptr_eq(&resized, &renamed));
        r.set_ui_factor(1.25);
        let scaled = check(&r);
        assert!(!Arc::ptr_eq(&renamed, &scaled));
        r.set_scale(1.5);
        assert!(!Arc::ptr_eq(&scaled, &check(&r)));
        r.set_tabs(Vec::new(), 0);
        assert!(check(&r).tabs.is_empty());
    }

    #[test]
    fn large_text_grows_the_chrome_and_keeps_the_grid_font() {
        let _gpu = gpu_serial();
        let Some(mut r) = headless() else {
            return;
        };
        r.set_tabs(vec!["backend".into(), "web-ui".into()], 0);
        let (cell, bar, caption) = (r.cell_px(), r.title_bar_h, r.control_w());
        r.set_ui_factor(1.75);
        assert_eq!(r.cell_px(), cell);
        assert_eq!(r.control_w(), caption);
        assert!((r.title_bar_h - bar * 1.75).abs() <= 1.0);
        assert!(r.size_flash.is_none(), "a text size change is not a resize");
        // the tabs and the new-tab button stay clear of the caption buttons
        let tl = r.tab_layout();
        let split = r.control_rects()[0].1;
        assert!(tl.newtab_menu.0 + tl.newtab_menu.2 <= split);
        r.set_ui_factor(9.0);
        assert!((r.title_bar_h - bar * 3.0).abs() <= 1.0, "the factor clamps at 3");
    }

    #[test]
    fn a_size_readout_and_a_finished_tab_need_no_frames_while_they_hold() {
        let _gpu = gpu_serial();
        let Some(mut r) = headless() else {
            return;
        };
        r.settle_reveal();
        r.set_tabs(vec!["build".into(), "logs".into()], 0);
        assert!(!r.animating() && r.hold_wake_ms().is_none());
        r.resize(500, 300);
        assert!(!r.animating() && !r.expire_size_readout());
        assert!(r.hold_wake_ms().is_some_and(|ms| ms <= 1001));
        r.size_flash = Instant::now().checked_sub(std::time::Duration::from_secs(1));
        assert!(r.expire_size_readout() && !r.expire_size_readout());
        assert!(r.hold_wake_ms().is_none());

        r.set_tab_status(vec![0, 1]);
        r.set_tab_status(vec![0, 2]);
        for (at, moving) in [(0.1, true), (1.0, false), (2.0, false), (2.45, true), (2.8, false)] {
            r.tab_signal_at(1, at);
            assert_eq!(r.animating(), moving, "{at}");
            assert_eq!(r.hold_wake_ms().is_some(), at < 2.4, "{at}");
        }
        // nothing is drawn for a tab that was opened or looked at since
        r.tab_signal_at(1, 1.0);
        r.active_tab = 1;
        assert!(r.hold_wake_ms().is_none());
        r.active_tab = 0;
        r.set_tab_status(vec![0, 0]);
        assert!(r.hold_wake_ms().is_none());
    }

    #[test]
    fn market_clicks_route_to_close_chip_and_card() {
        let _gpu = gpu_serial();
        let Some(mut r) = headless() else {
            return;
        };
        r.set_tabs(vec!["a".into()], 0);
        r.set_market(Some(MarketView {
            rows: vec![
                MarketRowView { name: "tamagotchi".into(), version: "1.2".into(), description: "a pet".into(), permissions: vec![], installed: true, enabled: true },
                MarketRowView { name: "relay".into(), version: "0.4".into(), description: "bus".into(), permissions: vec!["write_pty".into()], installed: false, enabled: false },
            ],
            selected: 0,
            status: String::new(),
            loading: false,
            fetch_failed: false,
        }));
        r.settle_overlay();
        let _ = r.render_png(&[], true, false, false, &tmp_png("market"));

        // every registered region must resolve to the hit it was built for, and a
        // card or chip must map back to its own row index
        let mut seen: Vec<MarketHit> = Vec::new();
        for &((x, y, w, h), expected) in &r.market_hits {
            let got = r.market_hit_at(x + w / 2.0, y + h / 2.0).expect("a registered region must hit");
            assert_eq!(got, expected, "the centre of a region resolved to the wrong hit");
            seen.push(expected);
        }
        // the close control, plus a body card and an action chip for each row
        for want in [MarketHit::Close, MarketHit::Card(0), MarketHit::Chip(0), MarketHit::Card(1), MarketHit::Chip(1)] {
            assert!(seen.contains(&want), "{want:?} should be hittable");
        }
        // a point in the far corner is outside every region
        assert_eq!(r.market_hit_at(2.0, 2.0), None);
        let _ = std::fs::remove_file(tmp_png("market"));
    }

    #[test]
    fn palette_rows_and_find_buttons_are_hittable() {
        let _gpu = gpu_serial();
        let Some(mut r) = headless() else {
            return;
        };
        r.set_tabs(vec!["a".into()], 0);
        r.set_palette(Some(PaletteView {
            query: "ne".into(),
            items: vec!["new tab".into(), "new tab here".into(), "new window".into()],
            hints: Vec::new(),
            selected: 0,
            scope: "commands",
        }));
        r.settle_overlay();
        let _ = r.render_png(&[], true, false, false, &tmp_png("palette"));
        let ((bx, by, bw, _), row_h, n, first) = r.palette_geom.expect("palette geometry recorded");
        assert_eq!((n, first), (3, 0));
        // the centre of each row resolves to its own index
        for i in 0..n {
            let y = by + row_h * (i as f32 + 1.0) + row_h / 2.0;
            assert_eq!(r.palette_row_at(bx + bw / 2.0, y), Some(i));
        }
        // the input row and the outside are not rows
        assert_eq!(r.palette_row_at(bx + bw / 2.0, by + row_h / 2.0), None);
        assert!(!r.palette_contains(2.0, 2.0));
        assert!(r.palette_contains(bx + 2.0, by + 2.0));

        // a list longer than nine rows windows around the selection (the font
        // picker feeds dozens of families); clicks resolve to absolute indices
        r.set_palette(Some(PaletteView {
            query: String::new(),
            items: (0..20).map(|i| format!("font {i}").into()).collect(),
            hints: Vec::new(),
            selected: 15,
            scope: "fonts",
        }));
        r.settle_overlay();
        let _ = r.render_png(&[], true, false, false, &tmp_png("palette"));
        let ((bx, by, bw, _), row_h, n, first) = r.palette_geom.expect("windowed geometry");
        // selected 15 sits on the last visible row: window is [7, 15]
        assert_eq!((n, first), (9, 7));
        let last = by + row_h * 9.0 + row_h / 2.0;
        assert_eq!(r.palette_row_at(bx + bw / 2.0, last), Some(15));
        let top = by + row_h + row_h / 2.0;
        assert_eq!(r.palette_row_at(bx + bw / 2.0, top), Some(7));

        r.set_palette(None);
        r.set_find(Some(FindView {
            query: "err".into(),
            count: 4,
            current: 1,
            capped: false,
            matches: Vec::new(),
            regex_on: true,
            case_on: false,
            bad: false,
        }));
        let _ = r.render_png(&[], true, false, false, &tmp_png("find"));
        let btns = r.find_btns.expect("find buttons recorded");
        for (i, b) in btns.iter().enumerate() {
            assert_eq!(r.find_btn_at(b.0 + b.2 / 2.0, b.1 + b.3 / 2.0), Some(i as u8));
        }
        assert_eq!(r.find_btn_at(2.0, 2.0), None);
        let _ = std::fs::remove_file(tmp_png("palette"));
        let _ = std::fs::remove_file(tmp_png("find"));
    }

    /// each accessible item's bounds must land on the control the mouse hits
    /// there, so a screen reader's click and a pointer click agree
    #[test]
    fn a11y_panel_bounds_hit_their_own_controls() {
        use crate::a11y::{Item, Layer, Panel, INPUT, PANEL};
        fn centre(item: &Item) -> (f32, f32) {
            let b = item.bounds.expect("drawn item has bounds");
            (((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32)
        }
        fn walk<'a>(item: &'a Item, out: &mut Vec<&'a Item>) {
            out.push(item);
            for child in &item.children {
                walk(child, out);
            }
        }
        fn items(panel: &Panel) -> Vec<&Item> {
            let mut out = Vec::new();
            walk(&panel.root, &mut out);
            out.into_iter().filter(|item| item.click).collect()
        }
        let _gpu = gpu_serial();
        let Some(mut r) = headless() else {
            return;
        };
        r.set_tabs(vec!["a".into()], 0);
        r.set_palette(Some(PaletteView {
            query: String::new(),
            items: (0..20).map(|i| format!("font {i}").into()).collect(),
            hints: Vec::new(),
            selected: 15,
            scope: "fonts",
        }));
        r.set_find(Some(FindView { query: "err".into(), count: 4, current: 1, capped: false, matches: Vec::new(), regex_on: true, case_on: false, bad: false }));
        r.settle_overlay();
        let _ = r.render_png(&[], true, false, false, &tmp_png("a11y"));
        let panels = r.a11y_panels();
        assert_eq!(panels.iter().map(|p| p.layer).collect::<Vec<_>>(), [Layer::Find, Layer::Palette]);
        let palette = &panels[1];
        assert_eq!(palette.focus, Some(INPUT));
        let rows = items(palette);
        assert_eq!(rows.len(), 9);
        for row in rows {
            let (x, y) = centre(row);
            assert_eq!(r.palette_row_at(x, y), Some(row.id as usize), "{}", row.label);
        }
        for button in items(&panels[0]) {
            let (x, y) = centre(button);
            assert_eq!(r.find_btn_at(x, y), Some(button.id as u8), "{}", button.label);
        }

        r.set_palette(None);
        r.set_find(None);
        let menu: Vec<String> = TAB_COLOR_ITEMS.iter().map(|s| s.to_string()).chain(["blue \u{f00c}".to_string()]).collect();
        r.set_pane_menu(Some(PaneMenuView { x: 60.0, y: 60.0, hovered: Some(2), accents: (0..menu.len()).map(|i| (i > 0).then_some(i as u8)).collect(), items: menu, ..Default::default() }));
        r.set_confirm(Some(ConfirmView { prompt: "Close 2 tabs?".into(), buttons: ("close", "cancel") }));
        let _ = r.render_png(&[], true, false, false, &tmp_png("a11y"));
        let panels = r.a11y_panels();
        assert_eq!(panels.iter().map(|p| p.layer).collect::<Vec<_>>(), [Layer::Menu, Layer::Dialog]);
        assert_eq!(panels[0].focus, Some(2));
        let entries = items(&panels[0]);
        for entry in &entries {
            let (x, y) = centre(entry);
            assert_eq!(r.pane_menu_item_at(x, y), Some(entry.id as usize), "{}", entry.label);
        }
        let last = entries.last().expect("menu rows");
        assert_eq!((last.label.as_str(), last.toggled), ("blue", Some(true)));
        let dialog = &panels[1];
        assert_eq!((dialog.root.id, dialog.focus), (PANEL, Some(1)));
        for button in items(dialog) {
            let (x, y) = centre(button);
            assert_eq!(r.dialog_btn_at(x, y), Some(button.id == 1), "{}", button.label);
        }

        r.set_pane_menu(None);
        r.set_confirm(None);
        r.set_market(Some(MarketView {
            rows: vec![
                MarketRowView { name: "tamagotchi".into(), version: "1.2".into(), description: "a pet".into(), permissions: vec![], installed: true, enabled: false },
                MarketRowView { name: "relay".into(), version: "0.4".into(), description: "bus".into(), permissions: vec!["write_pty".into()], installed: false, enabled: false },
            ],
            selected: 1,
            status: String::new(),
            loading: false,
            fetch_failed: false,
        }));
        let _ = r.render_png(&[], true, false, false, &tmp_png("a11y"));
        let panels = r.a11y_panels();
        assert_eq!(panels[0].focus, Some(2));
        let controls = items(&panels[0]);
        assert_eq!(controls.len(), 5);
        for control in controls {
            let (x, y) = centre(control);
            let want = match control.id {
                crate::a11y::CLOSE => MarketHit::Close,
                id if id % 2 == 0 => MarketHit::Card(id as usize / 2),
                id => MarketHit::Chip(id as usize / 2),
            };
            assert_eq!(r.market_hit_at(x, y), Some(want), "{}", control.label);
        }
        let _ = std::fs::remove_file(tmp_png("a11y"));
    }

    #[test]
    fn settings_keys_walk_every_control_and_scroll_it_into_view() {
        let _gpu = gpu_serial();
        let Some(mut r) = headless() else {
            return;
        };
        r.set_settings_panel(true, 1.0);
        let order = r.chrome_focus_order();
        assert_eq!(order.first(), Some(&Hot::PanelClose));
        let dec = order.iter().position(|h| *h == Hot::UiScaleDec).expect("ui scale stepper");
        assert_eq!(order.get(dec + 1), Some(&Hot::UiScaleInc));
        let targets = r.chrome_targets();
        assert!(targets[1..].windows(2).all(|w| w[0].1.1 <= w[1].1.1), "panel order runs top to bottom");
        let panels = r.a11y_panels();
        let panel = panels.iter().find(|p| p.layer == crate::a11y::Layer::Settings).expect("settings panel node");
        assert_eq!(panel.root.children.len(), order.len());
        assert!(panel.root.children.iter().all(|c| !c.label.is_empty()), "every control is named");
        // the last control sits below the fold; focusing it scrolls it into the viewport
        let last = *order.last().unwrap();
        r.set_chrome_focus(Some(last));
        let g = r.settings_geom();
        let (_, rect) = g.controls.iter().find(|(h, _)| *h == last).copied().unwrap();
        assert!(rect.1 >= g.body_top && rect.1 + rect.3 <= g.body_bottom, "{rect:?} outside {}..{}", g.body_top, g.body_bottom);
        r.set_chrome_focus(Some(Hot::PanelClose));
        r.set_chrome_focus(Some(order[1]));
        let g = r.settings_geom();
        let (_, rect) = g.controls.iter().find(|(h, _)| *h == order[1]).copied().unwrap();
        assert!(rect.1 >= g.body_top, "scrolled back up to the first control");
    }

    #[test]
    fn context_menu_rows_route_to_their_index() {
        let _gpu = gpu_serial();
        let Some(mut r) = headless() else {
            return;
        };
        r.set_tabs(vec!["a".into(), "b".into()], 0);
        // the tab menu carries a different item list than the pane menu; the
        // shared geometry must resolve each of its rows and reject the outside
        let view = || PaneMenuView {
            x: 60.0,
            y: 60.0,
            items: TAB_MENU_ITEMS.iter().map(|s| s.to_string()).collect(),
            hints: vec!["F2".into(), "Ctrl+Shift+D".into()],
            submenu: Some(3),
            ..Default::default()
        };
        r.set_pane_menu(Some(view()));
        let (bx, by, mw, row_h, pad) = r.pane_menu_geom(&view());
        for i in 0..TAB_MENU_ITEMS.len() {
            let cy = by + pad + row_h * (i as f32 + 0.5);
            assert_eq!(r.pane_menu_item_at(bx + mw / 2.0, cy), Some(i));
        }
        assert_eq!(r.pane_menu_item_at(bx + mw / 2.0, by), None);
        assert_eq!(r.pane_menu_item_at(2.0, 2.0), None);
    }

    #[test]
    fn newtab_chevron_is_a_distinct_hit_zone() {
        let _gpu = gpu_serial();
        let Some(mut r) = headless() else {
            return;
        };
        r.set_tabs(vec!["a".into()], 0);
        let (nx, ny, nw, nh) = r.newtab_rect();
        let my = ny + nh / 2.0;
        // the '+' opens a default tab; the chevron flush against its right edge
        // opens the profile menu, so the two must resolve to different hits
        assert!(matches!(r.hit_test(nx + nw / 2.0, my), Hit::Button(Hot::NewTab)));
        assert!(matches!(r.hit_test(nx + nw + 2.0, my), Hit::Button(Hot::NewTabMenu)));
        assert!(matches!(
            r.hit_test(r.window_tabs_rect().2 / 2.0, my),
            Hit::Button(Hot::WindowTabs)
        ));
    }

    #[test]
    fn dock_tier2_widget_is_hittable_and_paints() {
        let _gpu = gpu_serial();
        let Some(mut r) = headless() else {
            return;
        };
        r.set_tabs(vec!["a".into()], 0);
        r.set_dock(vec![
            DockWidget {
                title: "Gauge".into(),
                lines: vec!["60%".into()],
                draw: vec![
                    DockDraw::Rect { x: 0.0, y: 0.0, w: 1.0, h: 0.25, color: "ink".into() },
                    DockDraw::Rect { x: 0.0, y: 0.0, w: 0.6, h: 0.25, color: "#6486a6".into() },
                    DockDraw::Text { x: 0.0, y: 0.3, text: "60%".into(), color: "paper".into() },
                ],
                canvas_h: Some(64.0),
            },
            DockWidget { title: "Status".into(), lines: vec!["ok".into()], draw: vec![], canvas_h: None },
        ]);
        let _ = r.render_png(&[], true, false, false, &tmp_png("dock"));

        // the dock carved one clickable band per widget; a point inside band i
        // must select widget i
        assert_eq!(r.dock_hitboxes.len(), 2, "two widgets should yield two bands");
        for (i, &(x, y, w, h)) in r.dock_hitboxes.iter().enumerate() {
            assert_eq!(r.widget_at(x + w / 2.0, y + h / 2.0), Some(i), "a point in band {i} should select widget {i}");
        }
        // a point far outside the dock hits no widget
        assert_eq!(r.widget_at(5.0, 5.0), None);
        let _ = std::fs::remove_file(tmp_png("dock"));
    }
}
