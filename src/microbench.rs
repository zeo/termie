//! private microbenchmark harness for the cpu hot paths. compiled out of the
//! shipped binary (feature-gated) so it never adds weight. run with:
//!   cargo run --release --features microbench -- --microbench [name-filter]
//! each bench builds its input once, warms up, then times N calls and prints
//! ns/op (plus MB/s where a byte count is meaningful). gpu/window/pty paths are
//! out of scope — everything here is pure cpu, since GlyphAtlas, Grid, Terminal
//! and ApcScanner all construct without a device

use crate::apc::ApcScanner;
use crate::grid::Grid;
use crate::image::ImageStore;
use crate::render::{FontId, GlyphAtlas, GlyphKey};
use crate::term::Terminal;
use std::hint::black_box;
use std::time::Instant;

pub fn maybe_run() -> bool {
    let args: Vec<String> = std::env::args().collect();
    if !args.iter().any(|a| a == "--microbench") {
        return false;
    }
    // optional substring filter: `--microbench scanner` runs only matching benches
    let filter = args
        .iter()
        .position(|a| a == "--microbench")
        .and_then(|i| args.get(i + 1))
        .filter(|s| !s.starts_with("--"))
        .cloned();

    println!("termie microbench (release={})", !cfg!(debug_assertions));
    println!("{:<42} {:>12} {:>14}", "bench", "ns/op", "throughput");
    println!("{}", "-".repeat(70));

    // one fixed pass per workload and no timing, for instruction counts
    // under `valgrind --tool=cachegrind` on a busy machine
    if filter.as_deref().is_some_and(|f| f.starts_with("count")) {
        count_workloads(&filter);
        return true;
    }
    if filter.as_deref().is_some_and(|f| f.starts_with("mem")) {
        mem_benches(&filter);
        return true;
    }
    edit_benches(&filter);
    prompt_benches(&filter);
    if filter.as_deref().is_some_and(|f| f.starts_with("prompt") || f.starts_with("edit")) {
        return true;
    }

    scanner_benches(&filter);
    parser_benches(&filter);
    grid_benches(&filter);
    atlas_benches(&filter);
    render_benches(&filter);
    image_benches(&filter);
    true
}

/// number of timed trials per bench; we report the FASTEST (min) to filter out
/// scheduling/thermal noise, which is the standard signal for a micro-benchmark
const TRIALS: u32 = 5;

/// time `f` over `iters` calls (after a warmup), best-of-TRIALS, and print ns/op;
/// `bytes` (if set) is the input size per op, reported as MB/s
fn bench(name: &str, filter: &Option<String>, bytes: Option<usize>, iters: u64, mut f: impl FnMut()) {
    if let Some(fl) = filter
        && !name.contains(fl.as_str())
    {
        return;
    }
    for _ in 0..(iters / 8).max(1) {
        f();
    }
    let mut best = std::time::Duration::MAX;
    for _ in 0..TRIALS {
        let t0 = Instant::now();
        for _ in 0..iters {
            f();
        }
        best = best.min(t0.elapsed());
    }
    let el = best;
    let ns = el.as_nanos() as f64 / iters as f64;
    let tput = match bytes {
        Some(b) => {
            let mbps = (b as f64 * iters as f64) / el.as_secs_f64() / 1e6;
            format!("{mbps:>10.0} MB/s")
        }
        None => String::new(),
    };
    println!("{name:<42} {ns:>12.1} {tput:>14}");
}

// ---- input builders ----------------------------------------------------------

/// ~n bytes of typical printable shell output with CR/LF, no escape sequences
fn plain_chunk(n: usize) -> Vec<u8> {
    let line = b"the quick brown fox jumps over the lazy dog 0123456789 ABCDEFGHIJ\r\n";
    let mut v = Vec::with_capacity(n + line.len());
    while v.len() < n {
        v.extend_from_slice(line);
    }
    v
}

/// ~n bytes of CSI/SGR-heavy output (true-color spans, like a syntax-highlit TUI)
fn csi_chunk(n: usize) -> Vec<u8> {
    let line = b"\x1b[38;2;200;120;40mfn \x1b[38;2;120;200;160mmain\x1b[0m() { \x1b[38;2;180;180;90m// note\x1b[0m }\r\n";
    let mut v = Vec::with_capacity(n + line.len());
    while v.len() < n {
        v.extend_from_slice(line);
    }
    v
}

/// a plain chunk with one complete kitty graphics APC embedded in the middle
fn kitty_chunk(payload_bytes: usize) -> Vec<u8> {
    let mut v = plain_chunk(2048);
    v.extend_from_slice(b"\x1b_Ga=T,f=32,s=64,v=64;");
    v.extend(std::iter::repeat_n(b'A', payload_bytes));
    v.extend_from_slice(b"\x1b\\");
    v.extend_from_slice(&plain_chunk(2048));
    v
}

/// combining-mark-dense bytes: base letter + combining acute + dot-below, repeated
fn combining_chunk(n: usize) -> Vec<u8> {
    let cell = "e\u{0301}\u{0323}".as_bytes(); // e + combining acute + dot below
    let mut v = Vec::with_capacity(n);
    while v.len() < n {
        v.extend_from_slice(cell);
    }
    v.extend_from_slice(b"\r\n");
    v
}

// ---- benches ------------------------------------------------------------------

fn scanner_benches(filter: &Option<String>) {
    let plain = plain_chunk(64 * 1024);
    let mut s = ApcScanner::default();
    bench("scanner_feed_plain_64k", filter, Some(plain.len()), 4000, || {
        let (pass, kitty) = s.feed(black_box(&plain));
        black_box(pass.len());
        black_box(kitty.len());
    });

    let csi = csi_chunk(64 * 1024);
    let mut s = ApcScanner::default();
    bench("scanner_feed_csi_heavy_64k", filter, Some(csi.len()), 4000, || {
        let (pass, kitty) = s.feed(black_box(&csi));
        black_box(pass.len());
        black_box(kitty.len());
    });

    let kc = kitty_chunk(16 * 1024);
    let mut s = ApcScanner::default();
    bench("scanner_feed_with_kitty_apc", filter, Some(kc.len()), 4000, || {
        let (pass, kitty) = s.feed(black_box(&kc));
        black_box(pass.len());
        black_box(kitty.len());
    });
}

fn parser_benches(filter: &Option<String>) {
    let screen = plain_chunk(50 * 200 * 2);
    let mut term = Terminal::new(50, 200);
    let mut p = vte::Parser::new();
    bench("vte_parse_plain_stream", filter, Some(screen.len()), 3000, || {
        p.advance(&mut term, black_box(&screen));
    });

    let csi = csi_chunk(50 * 200 * 2);
    let mut term = Terminal::new(50, 200);
    let mut p = vte::Parser::new();
    bench("vte_parse_csi_stream", filter, Some(csi.len()), 3000, || {
        p.advance(&mut term, black_box(&csi));
    });

    let comb = combining_chunk(50 * 200 * 4);
    let mut term = Terminal::new(50, 200);
    let mut p = vte::Parser::new();
    bench("vte_parse_combining_stream", filter, Some(comb.len()), 3000, || {
        p.advance(&mut term, black_box(&comb));
    });
}

/// Repeat reversible character and line edits. The insert-mode and
/// overwrite controls type the same text without explicit ICH/DCH.
fn edit_benches(filter: &Option<String>) {
    let cases: [(&str, &[u8]); 8] = [
        ("edit_line_single", b"\x1b[L    let idx = 0;\r\x1b[M"),
        ("edit_line_block", b"\x1b[4L    let idx = 0;\r\n    let n = 1;\r\n    let x = true;\r\n    work(x);\x1b[H\x1b[4M"),
        ("edit_single", b"\x1b[19G\x1b[@X\x1b[19G\x1b[P"),
        ("edit_indent", b"\r\x1b[4@\x1b[4P"),
        ("edit_word", b"\x1b[19G\x1b[7@--stat \x1b[19G\x1b[7P"),
        ("edit_option", b"\x1b[19G\x1b[24@--ignore-space-at-eol   \x1b[19G\x1b[24P"),
        ("edit_irm", b"\x1b[19G\x1b[4h--stat \x1b[4l"),
        ("edit_overwrite", b"\x1b[19G\x1b[4l--stat \x1b[4l"),
    ];
    for (name, data) in cases {
        if filter.as_ref().is_some_and(|f| !name.contains(f)) {
            continue;
        }
        let mut term = Terminal::new(40, 120);
        let mut parser = vte::Parser::new();
        let mut scanner = ApcScanner::default();
        parser.advance(&mut term, b"~/work $ git diff --cached -- src/features/device/config.toml\r");
        bench(name, filter, Some(data.len()), 16_384, || {
            let (pass, _) = scanner.feed(black_box(data));
            parser.advance(&mut term, pass);
        });
    }
}

/// A full default scrollback with shell integration. This is data for the
/// normal APC and VTE path, not a command to execute.
fn prompt_benches(filter: &Option<String>) {
    const STREAM: &str = "prompt_osc133_full_history";
    const JUMP: &str = "prompt_jump_mid_history";
    const DRAW: &str = "prompt_draw_full_history";
    let wanted = |name: &str| filter.as_ref().is_none_or(|f| name.contains(f));
    if ![STREAM, JUMP, DRAW].into_iter().any(wanted) {
        return;
    }
    const CMD: &[u8] = b"\x1b]133;A\x07\x1b[32m~/work\x1b[0m $ \x1b]133;B\x07git status --short\r\n\x1b]133;C\x07 M src/main.rs\r\n\x1b]133;D;0\x07";
    let mut term = Terminal::new(40, 120);
    let mut parser = vte::Parser::new();
    let mut scanner = ApcScanner::default();
    let mut pump = |term: &mut Terminal| {
        let (pass, _) = scanner.feed(black_box(CMD));
        parser.advance(term, pass);
    };
    for _ in 0..5100 {
        pump(&mut term);
    }
    bench(STREAM, filter, Some(CMD.len()), 8192, || {
        pump(&mut term);
    });
    term.grid.scroll_to_global(term.grid.total_lines() / 2);
    let mut forward = false;
    bench(JUMP, filter, None, 65_536, || {
        forward = !forward;
        black_box(term.grid.jump_prompt(forward));
    });
    if wanted(DRAW) {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 2.0, None, 1.32);
        atlas.prewarm_ascii();
        let (d, n) = best_render(&mut atlas, &term, 800);
        report_render(DRAW, filter, d, 800, n);
    }
}

fn grid_benches(filter: &Option<String>) {
    let text: Vec<char> = plain_chunk(40 * 120)
        .iter()
        .map(|&b| b as char)
        .collect();
    let mut g = Grid::new(40, 120);
    bench("grid_put_char_plain", filter, None, 200, || {
        for &c in &text {
            g.put_char(black_box(c));
        }
    });
    // a watch-style loop: clear the screen, then repaint half of it
    let mut frame = b"\x1b[H\x1b[2J".to_vec();
    frame.extend(plain_chunk(20 * 67));
    let mut term = Terminal::new(40, 120);
    let mut parser = vte::Parser::new();
    bench("grid_clear_and_redraw_half", filter, Some(frame.len()), 20_000, || {
        parser.advance(&mut term, black_box(&frame));
        term.grid.release_cleared_rows();
    });
}

fn atlas_benches(filter: &Option<String>) {
    let mut atlas = GlyphAtlas::new(16.0, 13.0, 2.0, None, 1.32);
    atlas.prewarm_ascii();
    let keys: Vec<GlyphKey> = (' '..='~')
        .map(|c| GlyphKey { font: FontId::Content, c, bold: false, italic: false })
        .collect();
    let mut i = 0usize;
    bench("atlas_get_ascii_hit", filter, None, 2_000_000, || {
        let k = keys[i % keys.len()];
        i = i.wrapping_add(1);
        black_box(atlas.get(black_box(k)));
    });

    // warm a cluster so this measures the alloc-free cache-hit path (commit 233aeb0)
    let _ = atlas.get_cluster("e\u{0301}", false, false);
    bench("atlas_get_cluster_hit", filter, None, 2_000_000, || {
        black_box(atlas.get_cluster(black_box("e\u{0301}"), false, false));
    });

    // a new ligature run in every frame, the worst case for releasing the
    // run font system after each frame: it is rebuilt for every run
    let liga = b"=<>!&|+-*/~:;?#_^.%$@";
    let mut run = String::new();
    let mut i = 0usize;
    bench("atlas_get_run_miss", filter, None, 1_000, || {
        run.clear();
        for k in [i, i / liga.len(), i / (liga.len() * liga.len())] {
            run.push(liga[k % liga.len()] as char);
        }
        i += 1;
        black_box(atlas.get_run(&run, false, false));
        atlas.release_frame_fonts();
    });

    // a new emoji in every frame: each one shapes in full through the system
    // emoji font, whose lookup tables are rebuilt after every release
    atlas.load_system_fonts();
    let emoji: Vec<char> = (0x1F300..0x1F650).chain(0x1F680..0x1F6C6).filter_map(char::from_u32).collect();
    let mut i = 0usize;
    bench("atlas_get_emoji_miss", filter, None, 200, || {
        let (bold, italic) = ((i / emoji.len()) & 1 == 1, (i / emoji.len()) & 2 == 2);
        black_box(atlas.get(GlyphKey { font: FontId::Content, c: emoji[i % emoji.len()], bold, italic }));
        i += 1;
        atlas.release_frame_fonts();
    });
}

/// a Terminal with EVERY cell filled (worst-case render = rows*cols glyphs, like
/// a full-screen TUI), so the draw_grid benches are apples-to-apples and reflect
/// the heaviest real frame. mode 0 = plain, 1 = per-cell colored, 2 = combining,
/// 3 = one background run per row
fn filled_terminal(rows: usize, cols: usize, mode: u8) -> Terminal {
    let mut buf = Vec::new();
    if mode == 3 {
        buf.extend_from_slice(b"\x1b[48;5;24m");
    }
    for r in 0..rows {
        for c in 0..cols {
            match mode {
                1 => {
                    if c % 8 == 0 {
                        buf.extend_from_slice(format!("\x1b[38;5;{}m", (r + c) % 256).as_bytes());
                    }
                    buf.push(b'A' + ((r + c) % 26) as u8);
                }
                2 => {
                    let base = char::from(b'a' + ((r + c) % 26) as u8);
                    let mut tmp = [0u8; 4];
                    buf.extend_from_slice(base.encode_utf8(&mut tmp).as_bytes());
                    buf.extend_from_slice("\u{0301}".as_bytes()); // combining acute folds in
                }
                _ => buf.push(b'A' + ((r + c) % 26) as u8),
            }
        }
        // exactly cols chars per row wraps to fill the next row (no blank cells)
    }
    let mut t = Terminal::new(rows, cols);
    vte::Parser::new().advance(&mut t, &buf);
    t
}

fn render_benches(filter: &Option<String>) {
    let mut atlas = GlyphAtlas::new(16.0, 13.0, 2.0, None, 1.32);
    atlas.prewarm_ascii();

    let t_plain = filled_terminal(50, 200, 0);
    let (d, n) = best_render(&mut atlas, &t_plain, 4000);
    report_render("draw_grid_plain_fullscreen", filter, d, 4000, n);

    let t_csi = filled_terminal(50, 200, 1);
    let (d, n) = best_render(&mut atlas, &t_csi, 4000);
    report_render("draw_grid_colored_fullscreen", filter, d, 4000, n);

    let t_background = filled_terminal(50, 200, 3);
    let (d, n) = best_render(&mut atlas, &t_background, 4000);
    report_render("draw_grid_background_runs_fullscreen", filter, d, 4000, n);

    let t_comb = filled_terminal(50, 200, 2);
    let (d, n) = best_render(&mut atlas, &t_comb, 4000);
    report_render("draw_grid_combining_fullscreen", filter, d, 4000, n);

    // a source file scrolling past at one frame per 4 KiB read, from a fresh
    // atlas, so each frame shapes the ligature runs it has not seen before
    let name = "draw_grid_stream_source_per_frame";
    if filter.as_ref().is_none_or(|f| name.contains(f.as_str())) {
        let code = as_pty(include_str!("grid.rs"));
        let mut best = std::time::Duration::MAX;
        let mut frames = 0;
        for _ in 0..TRIALS {
            let mut atlas = GlyphAtlas::new(16.0, 13.0, 2.0, None, 1.32);
            atlas.prewarm_ascii();
            let mut term = Terminal::new(40, 120);
            let mut parser = vte::Parser::new();
            let t0 = Instant::now();
            for chunk in code.chunks(4096) {
                parser.advance(&mut term, chunk);
                black_box(crate::render::Renderer::bench_draw_grid(&mut atlas, &term, 1, true));
            }
            best = best.min(t0.elapsed());
            frames = code.len().div_ceil(4096);
        }
        report_render(name, filter, best, frames as u64, 0);
    }
}

/// best-of-TRIALS draw_grid timing (filters noise like bench() does)
fn best_render(atlas: &mut GlyphAtlas, term: &Terminal, iters: u64) -> (std::time::Duration, usize) {
    let mut best = std::time::Duration::MAX;
    let mut n = 0;
    for _ in 0..TRIALS {
        let (d, c) = crate::render::Renderer::bench_draw_grid(atlas, term, iters, true);
        best = best.min(d);
        n = c;
    }
    (best, n)
}

fn report_render(name: &str, filter: &Option<String>, d: std::time::Duration, iters: u64, instances: usize) {
    if let Some(fl) = filter
        && !name.contains(fl.as_str())
    {
        return;
    }
    let ns = d.as_nanos() as f64 / iters as f64;
    println!("{name:<42} {ns:>12.1} {:>10} inst", instances);
}

fn image_benches(filter: &Option<String>) {
    // low priority: images are rare; one number to bound decode cost
    let (w, h) = (256u32, 256u32);
    let data = vec![0x80u8; (w * h * 3) as usize];
    let mut id = 0u32;
    bench("image_decode_rgb_256", filter, Some(data.len()), 2000, || {
        let mut store = ImageStore::default();
        id = id.wrapping_add(1).max(1);
        black_box(store.transmit(id, 24, w, h, false, None, black_box(&data)));
    });
}

// ---- heap accounting ------------------------------------------------------------

/// counts live heap bytes so `--microbench mem` can report what a pane's
/// history really costs. only the microbench build installs it
struct CountingAlloc;

static LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

unsafe impl std::alloc::GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size(), std::sync::atomic::Ordering::Relaxed);
        unsafe { std::alloc::System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        LIVE.fetch_sub(layout.size(), std::sync::atomic::Ordering::Relaxed);
        unsafe { std::alloc::System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new: usize) -> *mut u8 {
        LIVE.fetch_add(new, std::sync::atomic::Ordering::Relaxed);
        LIVE.fetch_sub(layout.size(), std::sync::atomic::Ordering::Relaxed);
        unsafe { std::alloc::System.realloc(ptr, layout, new) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn live_bytes() -> usize {
    LIVE.load(std::sync::atomic::Ordering::Relaxed)
}

/// text as a pty would deliver it: LF becomes CRLF
fn as_pty(text: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(text.len() + text.len() / 32);
    for b in text.bytes() {
        if b == b'\n' {
            v.push(b'\r');
        }
        v.push(b);
    }
    v
}

/// a colored compiler log: short status lines, long wrapped warnings, blanks
fn build_log(lines: usize) -> Vec<u8> {
    let mut v = Vec::new();
    for i in 0..lines {
        match i % 7 {
            0 => v.extend_from_slice(format!("\x1b[1m\x1b[92m   Compiling\x1b[0m crate-{i} v0.{}.{}\r\n", i % 13, i % 5).as_bytes()),
            1 => v.extend_from_slice(b"\x1b[1m\x1b[33mwarning\x1b[0m\x1b[1m: unused variable: `x`\x1b[0m\r\n"),
            2 => v.extend_from_slice(format!("   \x1b[1m\x1b[94m-->\x1b[0m src/module_{i}.rs:{}:{}\r\n", i % 900, i % 80).as_bytes()),
            3 => v.extend_from_slice(b"\x1b[1m\x1b[94m    |\x1b[0m\r\n"),
            4 => v.extend_from_slice(format!("\x1b[1m\x1b[94m{:>4}|\x1b[0m     let x = compute_the_value_for_this_item(input, &config, item_index_{i});\r\n", i % 900).as_bytes()),
            5 => v.extend_from_slice(b"\r\n"),
            _ => v.extend_from_slice(b"note: `#[warn(unused_variables)]` on by default; to avoid this warning, prefix the variable with an underscore if it is intentionally unused in this function body\r\n"),
        }
    }
    v
}

fn mem_benches(filter: &Option<String>) {
    let code = as_pty(include_str!("grid.rs"));
    let prose = as_pty(include_str!("../CHANGELOG.md"));
    let log = build_log(12_000);
    let workloads: [(&str, &[u8]); 3] = [("cat_source", &code), ("cat_changelog", &prose), ("build_log", &log)];
    println!("{:<42} {:>12} {:>14}", "mem bench (40 rows, default history)", "lines", "heap KiB");
    for cols in [120usize, 200] {
        for (name, data) in workloads {
            let label = format!("mem_{name}_{cols}c");
            if filter.as_ref().is_some_and(|f| !label.contains(f.as_str())) {
                continue;
            }
            let before = live_bytes();
            let mut term = Terminal::new(40, cols);
            let mut parser = vte::Parser::new();
            // repeat until history is full, like a long-lived pane
            while term.grid.scrollback.len() < term.grid.scrollback_limit {
                parser.advance(&mut term, data);
            }
            let heap = live_bytes() - before;
            println!("{label:<42} {:>12} {:>14}", term.grid.total_lines(), heap / 1024);
            // a width change rebuilds every row
            let before_resize = live_bytes();
            term.resize(40, cols - 7);
            let after = live_bytes();
            println!(
                "{:<42} {:>12} {:>14}",
                format!("{label}_after_reflow"),
                term.grid.total_lines(),
                (heap + after - before_resize) / 1024
            );
            drop(term);
        }
    }
    // a used pane after `clear`: a full screen of output, then the clear and
    // a fresh prompt, with and without the saved-lines erase
    for (rows, cols) in [(40usize, 120usize), (60, 240)] {
        for (clear, tag) in [(&b"\x1b[H\x1b[2J"[..], "ed2"), (b"\x1b[H\x1b[2J\x1b[3J", "ed3")] {
            let label = format!("mem_after_clear_{tag}_{cols}c");
            if filter.as_ref().is_some_and(|f| !label.contains(f.as_str())) {
                continue;
            }
            let before = live_bytes();
            let mut term = Terminal::new(rows, cols);
            let mut parser = vte::Parser::new();
            parser.advance(&mut term, &log[..log.len().min(rows * cols * 2)]);
            term.grid.release_cleared_rows();
            parser.advance(&mut term, clear);
            parser.advance(&mut term, b"user@host:~/src$ ");
            term.grid.release_cleared_rows();
            println!("{label:<42} {:>12} {:>14}", term.grid.total_lines(), (live_bytes() - before) / 1024);
        }
    }
    // a window before any output: ascii prewarm plus the glyphs of a tab
    // title and status line in the chrome and label fonts
    let label = "mem_atlas_startup";
    if filter.as_ref().is_none_or(|f| label.contains(f.as_str())) {
        let before = live_bytes();
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 2.0, None, 1.32);
        atlas.prewarm_ascii();
        for font in [FontId::Chrome, FontId::Small, FontId::Label, FontId::LabelSmall] {
            for c in "termie pwsh ~/src 120x40 Settings".chars() {
                black_box(atlas.get(GlyphKey { font, c, bold: false, italic: false }));
            }
        }
        let pending = atlas.pending_bytes();
        println!(
            "{label:<42} {:>12} {:>14}",
            format!("pending {}", pending / 1024),
            (live_bytes() - before) / 1024
        );
    }
    // the glyph atlas of a fresh window: ascii prewarm plus one drawn screen
    // of plain, bold/italic and combining text, with ligatures on and off
    for (label, ligatures) in [("mem_atlas_first_screen", true), ("mem_atlas_first_screen_no_ligatures", false)] {
        if filter.as_ref().is_some_and(|f| !label.contains(f.as_str())) {
            continue;
        }
        let before = live_bytes();
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 2.0, None, 1.32);
        atlas.prewarm_ascii();
        let mut term = Terminal::new(40, 120);
        let mut p = vte::Parser::new();
        p.advance(&mut term, &code[..code.len().min(6000)]);
        p.advance(&mut term, b"\x1b[1mbold \x1b[3mitalic\x1b[0m e\xcc\x81\xcc\xa3 a\xcc\x88 \xe2\x94\x80\xe2\x94\x82 \xc3\xa9\xc3\xa8\r\n");
        black_box(crate::render::Renderer::bench_draw_grid(&mut atlas, &term, 1, ligatures));
        drop(term);
        let pending = atlas.pending_bytes();
        println!(
            "{label:<42} {:>12} {:>14}",
            format!("pending {}", pending / 1024),
            (live_bytes() - before) / 1024
        );
    }
    // a window idle at a plain shell prompt and a listing; its `:~$`, `-`
    // and `../` runs are the only text shaped with ligature lookups
    let label = "mem_atlas_prompt";
    if filter.as_ref().is_none_or(|f| label.contains(f.as_str())) {
        let before = live_bytes();
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 2.0, None, 1.32);
        atlas.prewarm_ascii();
        let mut term = Terminal::new(40, 120);
        vte::Parser::new().advance(&mut term, b"user@host:~$ ls -la ../src\r\n-rw-r--r-- 1 user user 4096 main.rs\r\nuser@host:~$ ");
        black_box(crate::render::Renderer::bench_draw_grid(&mut atlas, &term, 1, true));
        drop(term);
        println!("{label:<42} {:>12} {:>14}", "", (live_bytes() - before) / 1024);
    }
    // a prompt theme and tools that use many distinct glyphs: Greek,
    // Cyrillic, box drawing and Nerd Font icons from the bundled font
    let label = "mem_atlas_many_glyphs";
    if filter.as_ref().is_none_or(|f| label.contains(f.as_str())) {
        let before = live_bytes();
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 2.0, None, 1.32);
        atlas.prewarm_ascii();
        let mut text = String::new();
        let ranges = [0x391u32..0x3ca, 0x410..0x450, 0x2500..0x2580, 0xe0a0..0xe0d5, 0xf000..0xf2e0];
        for c in ranges.into_iter().flatten().filter_map(char::from_u32) {
            text.push(c);
        }
        let mut term = Terminal::new(40, 120);
        vte::Parser::new().advance(&mut term, text.as_bytes());
        black_box(crate::render::Renderer::bench_draw_grid(&mut atlas, &term, 1, true));
        drop(term);
        let pending = atlas.pending_bytes();
        println!(
            "{label:<42} {:>12} {:>14}",
            format!("pending {}", pending / 1024),
            (live_bytes() - before) / 1024
        );
    }
    // a prompt after a build log with a few emoji, measured from a window
    // that already holds the system font list and a drawn prompt
    let label = "mem_atlas_emoji";
    if filter.as_ref().is_none_or(|f| label.contains(f.as_str())) {
        let mut atlas = GlyphAtlas::new(16.0, 13.0, 2.0, None, 1.32);
        atlas.prewarm_ascii();
        atlas.load_system_fonts();
        let mut term = Terminal::new(40, 120);
        let mut p = vte::Parser::new();
        p.advance(&mut term, b"user@host:~$ ");
        black_box(crate::render::Renderer::bench_draw_grid(&mut atlas, &term, 1, true));
        let before = live_bytes();
        p.advance(&mut term, "build ok \u{1F680} tests \u{2728} done \u{1F389}\r\nuser@host:~$ ".as_bytes());
        black_box(crate::render::Renderer::bench_draw_grid(&mut atlas, &term, 1, true));
        println!("{label:<42} {:>12} {:>14}", "", (live_bytes() as isize - before as isize) / 1024);
    }
    // session restore: the saved text of a full pane replayed into a new one
    let label = "mem_session_restore_120c";
    if filter.as_ref().is_none_or(|f| label.contains(f.as_str())) {
        let mut src = Terminal::new(40, 120);
        let mut parser = vte::Parser::new();
        while src.grid.scrollback.len() < src.grid.scrollback_limit {
            parser.advance(&mut src, &log);
            parser.advance(&mut src, &code);
        }
        let saved = src.grid.to_vt(5000);
        drop(src);
        let before = live_bytes();
        let mut term = Terminal::new(40, 120);
        vte::Parser::new().advance(&mut term, saved.as_bytes());
        println!("{label:<42} {:>12} {:>14}", term.grid.total_lines(), (live_bytes() - before) / 1024);
    }
}

fn count_workloads(filter: &Option<String>) {
    let f = filter.as_deref().unwrap_or("");
    if "count_scroll_plain".contains(f) || f == "count" {
        // a long-lived pane: fill and keep evicting a full history
        let data = plain_chunk(50 * 200 * 2);
        let mut term = Terminal::new(50, 200);
        let mut p = vte::Parser::new();
        for _ in 0..400 {
            p.advance(&mut term, black_box(&data));
        }
        println!("count_scroll_plain {}", term.grid.total_lines());
    }
    if "count_scroll_csi".contains(f) || f == "count" {
        let data = csi_chunk(50 * 200 * 2);
        let mut term = Terminal::new(50, 200);
        let mut p = vte::Parser::new();
        for _ in 0..400 {
            p.advance(&mut term, black_box(&data));
        }
        println!("count_scroll_csi {}", term.grid.total_lines());
    }
}
