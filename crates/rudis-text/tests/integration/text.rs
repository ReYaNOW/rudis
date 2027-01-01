//! Text tests: fonts, faces, features, fallback chain, emoji, ellipsis,
//! resumable layout and degenerate content (Review Focus 4). No GPU.

use rudis_draw::{Color, DrawCmd, DrawList, QuadKind};
use rudis_text::text::{
    EmojiBitmap, EmojiRaster, Face, FallbackFonts, FontData, Paragraph, TextStyle, TextSystem, Wrap,
};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const SCALE: f32 = 2.0;
const BODY: f32 = 15.0;
const CODE: f32 = 13.0;

const CJK: &[u8] = include_bytes!("../fonts/cjk-subset.ttf");
const BOX: &[u8] = include_bytes!("../fonts/box-subset.ttf");
const ARABIC: &[u8] = include_bytes!("../fonts/arabic-subset.ttf");

/// Fallback chain over the committed subsets; records every `load` call.
struct CountingFallback {
    files: Vec<&'static [u8]>,
    loads: Arc<Mutex<Vec<usize>>>,
}

impl CountingFallback {
    fn new(files: Vec<&'static [u8]>) -> (Self, Arc<Mutex<Vec<usize>>>) {
        let loads = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                files,
                loads: loads.clone(),
            },
            loads,
        )
    }
}

impl FallbackFonts for CountingFallback {
    fn len(&self) -> usize {
        self.files.len()
    }

    fn load(&mut self, index: usize) -> Option<FontData> {
        self.loads.lock().unwrap().push(index);
        self.files.get(index).map(|bytes| FontData::new(*bytes))
    }
}

/// Chain whose first file cannot be loaded; records every `load` call.
struct FailingFirst {
    loads: Arc<Mutex<Vec<usize>>>,
}

impl FallbackFonts for FailingFirst {
    fn len(&self) -> usize {
        2
    }

    fn load(&mut self, index: usize) -> Option<FontData> {
        self.loads.lock().unwrap().push(index);
        (index == 1).then(|| FontData::new(CJK))
    }
}

/// Emoji rasterizer stub: one opaque square per cluster, records calls.
struct CountingEmoji {
    calls: Arc<Mutex<Vec<String>>>,
}

impl CountingEmoji {
    fn new() -> (Self, Arc<Mutex<Vec<String>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                calls: calls.clone(),
            },
            calls,
        )
    }
}

impl EmojiRaster for CountingEmoji {
    fn raster(&mut self, cluster: &str, size_px: u32) -> Option<EmojiBitmap> {
        self.calls.lock().unwrap().push(cluster.to_string());
        let px = size_px.max(1);
        Some(EmojiBitmap {
            w: px,
            h: px,
            rgba_premul: vec![0x80; (px * px * 4) as usize],
        })
    }
}

/// Emoji rasterizer stub: 700x700 opaque square, records calls.
struct BigEmoji {
    side: u32,
    calls: Arc<Mutex<usize>>,
}

impl EmojiRaster for BigEmoji {
    fn raster(&mut self, _cluster: &str, _size_px: u32) -> Option<EmojiBitmap> {
        *self.calls.lock().unwrap() += 1;
        let side = self.side;
        Some(EmojiBitmap {
            w: side,
            h: side,
            rgba_premul: vec![0x80; (side * side * 4) as usize],
        })
    }
}

fn system(files: Vec<&'static [u8]>) -> (TextSystem, Arc<Mutex<Vec<usize>>>) {
    let (fallback, loads) = CountingFallback::new(files);
    (
        TextSystem::new(
            Box::new(fallback),
            Box::new(rudis_text::text::NoEmoji),
            rudis_draw::TextureIds::new(),
        ),
        loads,
    )
}

fn rich_paragraph() -> Paragraph {
    let base = TextStyle::sans(BODY, Color::hex(0xF8F8F2));
    let mut p = Paragraph::new(Wrap::Words);
    p.push("Привет! Это ", base);
    p.push("жирный", TextStyle::sans_bold(BODY, base.color));
    p.push(" текст, а это ", base);
    p.push("курсив", base.italic());
    p.push(", вот ", base);
    p.push("inline_code()", TextStyle::mono(BODY, Color::hex(0xF1FA8C)));
    p.push(
        " и English with kerning: AVATAR, Type, WAVE, office. ",
        base,
    );
    p.push("Bold", TextStyle::sans_bold(BODY, base.color));
    p.push(" and ", base);
    p.push("italic", base.italic());
    p.push(
        " mixed. Длинноесловобезпробеловкотороедолжнорезатьсяпосимволамвнутристроки конец.",
        base,
    );
    p
}

fn code_paragraph() -> Paragraph {
    let mut p = Paragraph::new(Wrap::Chars);
    p.push(
        "fn main() {\n    let feed = Feed::new(); // комментарий\n    for msg in feed.messages().filter(|m| m.is_visible() && m.len() > 0) { draw(msg); }\n}",
        TextStyle::mono(CODE, Color::hex(0xF8F8F2)),
    );
    p
}

/// Streaming: appending to the paragraph tail yields exactly the from-scratch
/// layout (moved from the O2 probe unchanged).
#[test]
fn append_matches_scratch() {
    let (mut ts, _) = system(vec![]);
    let base = TextStyle::sans(BODY, Color::hex(0xF8F8F2));
    let tokens = [
        "Пото",
        "к токенов: ",
        "hel",
        "lo wor",
        "ld, ",
        "AVA",
        "TAR ",
        "WAVE",
        " офис",
        "\nновая строка ",
        "оченьдлинноесловобезпробеловкотороережется",
        "посимволам",
        " и конец.",
    ];
    for width in [312.0, 140.0, 61.0] {
        let mut streamed = rich_paragraph();
        streamed.layout(&mut ts, width, SCALE);
        let mut scratch = rich_paragraph();
        for t in tokens {
            streamed.push(t, base);
            streamed.layout(&mut ts, width, SCALE);
            scratch.push(t, base);
            // `scratch` is never laid out, so its clone lays out from zero.
            let mut fresh = scratch.clone();
            fresh.layout(&mut ts, width, SCALE);
            assert!(
                streamed.same_layout(&fresh),
                "width {width}, after token {t:?}"
            );
        }
        // Style change at the tail goes through the same path.
        streamed.push(
            " жирный хвост",
            TextStyle::sans_bold(BODY, Color::hex(0xF8F8F2)),
        );
        streamed.layout(&mut ts, width, SCALE);
        scratch.push(
            " жирный хвост",
            TextStyle::sans_bold(BODY, Color::hex(0xF8F8F2)),
        );
        let mut fresh = scratch.clone();
        fresh.layout(&mut ts, width, SCALE);
        assert!(streamed.same_layout(&fresh));
        println!(
            "width {width}: lines={} height_px={}",
            streamed.lines().len(),
            streamed.height_px()
        );
    }
    // Code block, char wrapping.
    let mono = TextStyle::mono(CODE, Color::hex(0xF8F8F2));
    let mut streamed = code_paragraph();
    streamed.layout(&mut ts, 200.0, SCALE);
    let mut scratch = code_paragraph();
    for t in ["\nlet x = ", "vec![1, 2, 3", "];\n", "    // хвост"] {
        streamed.push(t, mono);
        streamed.layout(&mut ts, 200.0, SCALE);
        scratch.push(t, mono);
    }
    scratch.layout(&mut ts, 200.0, SCALE);
    assert!(streamed.same_layout(&scratch));
}

/// Advances of the empty pad clusters at text byte `at` (a pad has no text).
fn pads_at(p: &Paragraph, at: u32) -> Vec<f32> {
    p.clusters()
        .iter()
        .filter(|c| c.bytes.start == at && c.bytes.end == at)
        .map(|c| c.advance)
        .collect()
}

/// Text appended after a layout that ends on a padded inline fragment. The
/// last segment starts at the fragment's left edge, so the re-shaped tail
/// must not push that left pad a second time. Expected values: one left pad
/// of `pad[0] * SCALE` and one right pad of `pad[1] * SCALE` per fragment
/// (inline pads, `push_pad`), and the layout of one `layout` over the final
/// paragraph, whether the first layout ran whole or in steps (`layout_step`
/// docs).
#[test]
fn append_after_padded_inline_keeps_one_pad() {
    let (mut ts, _) = system(vec![]);
    let base = TextStyle::sans(BODY, Color::hex(0xF8F8F2));
    let mono = TextStyle::mono(BODY, Color::hex(0xF1FA8C));
    let pad = [8.0, 4.0];
    // Lead text before the fragment, and the style of the fragment.
    let cases = [("", base), ("Текст ", base), ("Текст ", mono)];
    for (lead, style) in cases {
        let build = |tail: &str| {
            let mut p = Paragraph::new(Wrap::Words);
            p.push(lead, base);
            p.push_inline("code", style, pad, false);
            p.push(tail, base);
            p
        };
        let at = lead.len() as u32;
        let end = at + "code".len() as u32;
        for stepped in [false, true] {
            let mut streamed = build("");
            if stepped {
                let mut steps = 0;
                while !streamed.layout_step(&mut ts, 312.0, SCALE, 1).0 {
                    steps += 1;
                    assert!(steps < 1000, "layout does not resume");
                }
            } else {
                streamed.layout(&mut ts, 312.0, SCALE);
            }
            streamed.push(" tail", base);
            streamed.layout(&mut ts, 312.0, SCALE);
            let mut fresh = build(" tail");
            fresh.layout(&mut ts, 312.0, SCALE);
            for p in [&streamed, &fresh] {
                assert_eq!(
                    pads_at(p, at),
                    vec![pad[0] * SCALE],
                    "left pad, lead {lead:?}, stepped {stepped}"
                );
                assert_eq!(
                    pads_at(p, end),
                    vec![pad[1] * SCALE],
                    "right pad, lead {lead:?}, stepped {stepped}"
                );
            }
            assert_eq!(streamed.inline_place(0), fresh.inline_place(0));
            assert!(
                streamed.same_layout(&fresh),
                "lead {lead:?}, stepped {stepped}"
            );
        }
    }
}

/// Text of line `i` without trailing whitespace or newline.
fn line_text(p: &Paragraph, i: usize) -> String {
    let clusters = p.clusters();
    let line = &p.lines()[i];
    let (a, b) = (line.clusters.start as usize, line.clusters.end as usize);
    p.text()[clusters[a].bytes.start as usize..clusters[b - 1].bytes.end as usize]
        .trim_end()
        .to_string()
}

/// Explicit `line-height` metrics (08): the step and the text frame are
/// separate, the accumulated tops are rounded in physical pixels and a tail
/// rebuild keeps the fraction. Expected lines and metrics are the 08 mockup:
/// `design/mockup/geom/08.json` (`body-lead`, `body-l`) and the CSS
/// `line-height` values 22/18 and 15/14 (`design/mockup/08-pairing.html`).
#[test]
fn explicit_metrics_lines_and_streaming() {
    const SCALE3: f32 = 3.25;
    let (mut ts, _) = system(vec![]);
    let lead = TextStyle::sans(14.5, Color::hex(0xADB2C7)).line_metrics(22.0, 18.0);
    let text = "rlaude управляет живыми сессиями Claude Code на вашем компьютере. \
                Запустите на ПК команду ниже и наведите камеру на QR-код.";
    let mut whole = Paragraph::new(Wrap::Words);
    whole.push(text, lead);
    whole.layout(&mut ts, 326.0, SCALE3);

    let mut streamed = Paragraph::new(Wrap::Words);
    for token in text.split_inclusive(' ') {
        streamed.push(token, lead);
        streamed.layout(&mut ts, 326.0, SCALE3);
    }
    assert!(
        streamed.same_layout(&whole),
        "a tail rebuild differs from the full layout"
    );

    let lines = whole.lines();
    assert_eq!(lines.len(), 4, "body-lead lines");
    assert_eq!(
        line_text(&whole, 0),
        "rlaude управляет живыми сессиями Claude"
    );
    assert_eq!(
        line_text(&whole, 1),
        "Code на вашем компьютере. Запустите на"
    );
    assert_eq!(
        line_text(&whole, 2),
        "ПК команду ниже и наведите камеру на QR-"
    );
    assert!(
        line_text(&whole, 3).contains("код."),
        "line 4: {:?}",
        line_text(&whole, 3)
    );
    // Step 22 lp = 71.5 px at 3.25; tops round the exact accumulated value.
    assert_eq!(
        lines.iter().map(|l| l.top).collect::<Vec<_>>(),
        vec![0, 72, 143, 215]
    );
    assert!(lines.iter().all(|l| l.height == 72));
    for line in lines {
        let frame = line.frame.expect("explicit frame");
        assert_eq!(frame.height, 59, "frame 18 lp = 58.5 px");
        let offset_lp = (frame.top + line.baseline as i32 - line.top as i32) as f32 / SCALE3;
        assert!((offset_lp - 2.0).abs() <= 1.0, "frame top {offset_lp} lp");
    }

    // The key caption is one line even though its node is 288.88 lp wide:
    // the wrap comes from the 300 lp column.
    let caption = TextStyle::sans(11.5, Color::hex(0x8C91A3)).line_metrics(15.0, 14.0);
    let mut one = Paragraph::new(Wrap::Words);
    one.push(
        "Ключ этого устройства · Z70 Ultra · создан сегодня",
        caption,
    );
    one.layout(&mut ts, 300.0, SCALE3);
    assert_eq!(one.lines().len(), 1, "key caption is one line");
    assert_eq!(one.lines()[0].height, 49, "step 15 lp = 48.75 px");
    let frame = one.lines()[0].frame.expect("explicit frame");
    assert_eq!(frame.height, 46, "frame 14 lp = 45.5 px");
}

/// Timing of layout from scratch (~500 chars) and of a 20-char append. No
/// threshold (moved from the O2 probe unchanged).
#[test]
fn layout_timing() {
    let (mut ts, _) = system(vec![]);
    let base = TextStyle::sans(BODY, Color::hex(0xF8F8F2));
    let mut text = String::new();
    while text.chars().count() < 500 {
        text.push_str("Лента чата держит 144 Гц без рывков, and the layout keeps exact heights. ");
    }
    let text: String = text.chars().take(500).collect();
    let tail = "и ещё двадцать симв."; // 20 chars
    assert_eq!(tail.chars().count(), 20);
    let build = |ts: &mut TextSystem| {
        let mut p = Paragraph::new(Wrap::Words);
        p.push(&text, base);
        p.layout(ts, 312.0, SCALE);
        p
    };
    build(&mut ts); // warm the shaper caches
    let runs = 50;
    let mut scratch = Vec::with_capacity(runs);
    let mut append = Vec::with_capacity(runs);
    let mut rewrap = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t = Instant::now();
        let mut p = build(&mut ts);
        scratch.push(t.elapsed().as_secs_f64() * 1e6);
        let t = Instant::now();
        p.push(tail, base);
        p.layout(&mut ts, 312.0, SCALE);
        append.push(t.elapsed().as_secs_f64() * 1e6);
        let t = Instant::now();
        p.layout(&mut ts, 250.0, SCALE);
        rewrap.push(t.elapsed().as_secs_f64() * 1e6);
    }
    let med = |v: &mut Vec<f64>| {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[v.len() / 2]
    };
    println!(
        "layout 500 chars from scratch: median {:.1} us; append 20 chars: median {:.1} us; rewrap to new width: median {:.1} us",
        med(&mut scratch),
        med(&mut append),
        med(&mut rewrap)
    );
}

#[test]
fn bold_uses_semibold_face() {
    assert_eq!(
        rudis_text::text::face_data(Face::SansBold),
        include_bytes!("../../fonts/Inter-SemiBold.otf")
    );
    assert_ne!(
        rudis_text::text::face_data(Face::SansBold),
        rudis_text::text::face_data(Face::Sans)
    );
    assert_ne!(
        rudis_text::text::face_data(Face::SansBold),
        rudis_text::text::face_data(Face::Mono)
    );
    // The bold face has its own metrics: a semibold `M` is wider than a
    // regular one at the same size.
    let (mut ts, _) = system(vec![]);
    let mut regular = Paragraph::new(Wrap::Words);
    regular.push("M", TextStyle::sans(20.0, Color::hex(0xFFFFFF)));
    regular.layout(&mut ts, 500.0, SCALE);
    let mut bold = Paragraph::new(Wrap::Words);
    bold.push("M", TextStyle::sans_bold(20.0, Color::hex(0xFFFFFF)));
    bold.layout(&mut ts, 500.0, SCALE);
    assert!(
        bold.max_line_width_px() > regular.max_line_width_px(),
        "semibold {} vs regular {}",
        bold.max_line_width_px(),
        regular.max_line_width_px()
    );
}

#[test]
fn mono_has_no_ligatures() {
    let (mut ts, _) = system(vec![]);
    for text in ["->", "!="] {
        let mut p = Paragraph::new(Wrap::Chars);
        p.push(text, TextStyle::mono(16.0, Color::hex(0xFFFFFF)));
        p.layout(&mut ts, 500.0, SCALE);
        let glyphs: usize = p
            .clusters()
            .iter()
            .map(|c| (c.glyphs.end - c.glyphs.start) as usize)
            .sum();
        assert_eq!(glyphs, 2, "{text:?}: ligatures are off in mono");
        assert_eq!(p.clusters().len(), 2, "{text:?}: two clusters");
    }
}

#[test]
fn tnum_digits_equal_advance() {
    let (mut ts, _) = system(vec![]);
    let advance = |ts: &mut TextSystem, tnum: bool| {
        let mut p = Paragraph::new(Wrap::Chars);
        let mut style = TextStyle::sans(20.0, Color::hex(0xFFFFFF));
        style.tnum = tnum;
        p.push("0123456789", style);
        p.layout(ts, 1000.0, SCALE);
        p.clusters().iter().map(|c| c.advance).collect::<Vec<f32>>()
    };
    let proportional = advance(&mut ts, false);
    let tabular = advance(&mut ts, true);
    assert_eq!(tabular.len(), 10);
    let first = tabular[0];
    for (i, a) in tabular.iter().enumerate() {
        assert!((a - first).abs() < 0.01, "tnum digit {i}: {a} vs {first}");
    }
    // Inter's default digits are proportional (glyph widths differ), so the
    // tabular feature is what makes them equal.
    assert!(
        proportional.iter().any(|a| (a - first).abs() > 0.01),
        "proportional digits differ: {proportional:?}"
    );
}

#[test]
fn ellipsis_fits_width() {
    let (mut ts, _) = system(vec![]);
    let text = "Очень длинный заголовок сессии, который не помещается в строку";
    let width_lp = 90.0;
    let mut cut = Paragraph::new(Wrap::Words);
    cut.push(text, TextStyle::sans(15.0, Color::hex(0xFFFFFF)).ellipsis());
    cut.layout(&mut ts, width_lp, SCALE);
    let width_px = (width_lp * SCALE).floor();
    assert_eq!(cut.lines().len(), 1, "ellipsis is one line");
    let line = &cut.lines()[0];
    assert!(
        line.width <= width_px + 0.01,
        "line {} wider than {width_px}",
        line.width
    );
    // The tail is the synthetic "…": its cluster has glyphs but no bytes.
    let last = cut.clusters().last().expect("clusters");
    assert_eq!(
        last.bytes.start, last.bytes.end,
        "synthetic ellipsis cluster"
    );
    assert!(last.glyphs.end > last.glyphs.start, "ellipsis has a glyph");
    assert!(
        cut.clusters().len() < text.chars().count(),
        "text was truncated"
    );
    // Without the flag the same text wraps.
    let mut plain = Paragraph::new(Wrap::Words);
    plain.push(text, TextStyle::sans(15.0, Color::hex(0xFFFFFF)));
    plain.layout(&mut ts, width_lp, SCALE);
    assert!(plain.lines().len() > 1);
}

#[test]
fn fallback_loaded_on_first_use_only() {
    let (mut ts, loads) = system(vec![CJK, BOX, ARABIC]);
    let style = TextStyle::sans(15.0, Color::hex(0xFFFFFF));
    let mut p = Paragraph::new(Wrap::Words);
    p.push("漢字か─│┌م конец", style);
    p.layout(&mut ts, 400.0, SCALE);
    assert!(p.height_px() > 0);
    assert_eq!(
        *loads.lock().unwrap(),
        vec![0, 1, 2],
        "each index loaded once, on first use"
    );
    // A second paragraph reuses the loaded files; nothing is loaded again.
    let mut q = Paragraph::new(Wrap::Words);
    q.push("漢م─", style);
    q.layout(&mut ts, 400.0, SCALE);
    assert_eq!(*loads.lock().unwrap(), vec![0, 1, 2]);
}

#[test]
fn failed_fallback_load_is_not_retried() {
    let loads = Arc::new(Mutex::new(Vec::new()));
    let mut ts = TextSystem::new(
        Box::new(FailingFirst {
            loads: loads.clone(),
        }),
        Box::new(rudis_text::text::NoEmoji),
        rudis_draw::TextureIds::new(),
    );
    let style = TextStyle::sans(15.0, Color::hex(0xFFFFFF));
    let mut p = Paragraph::new(Wrap::Words);
    p.push("漢字か", style);
    p.layout(&mut ts, 300.0, SCALE);
    assert!(p.height_px() > 0);
    let mut q = Paragraph::new(Wrap::Words);
    q.push("漢か", style);
    q.layout(&mut ts, 300.0, SCALE);
    assert_eq!(
        *loads.lock().unwrap(),
        vec![0, 1],
        "each index is loaded at most once, successful or not"
    );
}

#[test]
fn emoji_cluster_one_texture() {
    let (fallback, _) = CountingFallback::new(vec![]);
    let (emoji, calls) = CountingEmoji::new();
    let mut ts = TextSystem::new(
        Box::new(fallback),
        Box::new(emoji),
        rudis_draw::TextureIds::new(),
    );
    let mut p = Paragraph::new(Wrap::Words);
    p.push(
        "семья 👩\u{200D}💻 флаг 🇯🇵 сердце ❤\u{FE0F} конец",
        TextStyle::sans(16.0, Color::hex(0xFFFFFF)),
    );
    p.layout(&mut ts, 600.0, SCALE);
    let emoji_clusters: usize = p.clusters().iter().filter(|c| c.font == u8::MAX).count();
    assert_eq!(
        emoji_clusters, 3,
        "ZWJ family, flag and VS16 heart are three clusters"
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "one raster call per cluster"
    );
    let mut list = DrawList::new();
    list.begin(800, 400, SCALE, Some(Color::hex(0x000000)));
    ts.begin_frame(&mut list);
    ts.draw_paragraph(&mut list, &p, 0.0, 0.0);
    let uploads = list
        .cmds()
        .iter()
        .filter(|c| matches!(c, DrawCmd::UploadTexture(_)))
        .count();
    let images = list
        .quads()
        .iter()
        .filter(|q| q.kind() == QuadKind::Image)
        .count();
    assert_eq!(uploads, 3, "one RGBA texture per cluster");
    assert_eq!(images, 3, "one image quad per cluster");
    assert_eq!(
        calls.lock().unwrap().len(),
        3,
        "redrawing does not rasterize again"
    );
    // The textures already live in the executor, so the next frame draws the
    // same images without uploading them again.
    let mut list2 = DrawList::new();
    list2.begin(800, 400, SCALE, Some(Color::hex(0x000000)));
    ts.begin_frame(&mut list2);
    ts.draw_paragraph(&mut list2, &p, 0.0, 0.0);
    let uploads2 = list2
        .cmds()
        .iter()
        .filter(|c| matches!(c, DrawCmd::UploadTexture(_)))
        .count();
    let images2 = list2
        .quads()
        .iter()
        .filter(|q| q.kind() == QuadKind::Image)
        .count();
    assert_eq!(uploads2, 0, "already uploaded textures are not re-uploaded");
    assert_eq!(images2, 3, "the next frame still draws the three images");
    assert_eq!(ts.emoji_cache_len(), 3);
}

#[test]
fn reset_atlas_uploads_emoji_again() {
    let (fallback, _) = CountingFallback::new(vec![]);
    let (emoji, calls) = CountingEmoji::new();
    let mut ts = TextSystem::new(
        Box::new(fallback),
        Box::new(emoji),
        rudis_draw::TextureIds::new(),
    );
    let mut p = Paragraph::new(Wrap::Words);
    p.push(
        "👩\u{200D}💻 🇯🇵 ❤\u{FE0F}",
        TextStyle::sans(16.0, Color::hex(0xFFFFFF)),
    );
    p.layout(&mut ts, 600.0, SCALE);
    let uploads_in_frame = |ts: &mut TextSystem, p: &Paragraph| {
        let mut list = DrawList::new();
        list.begin(800, 400, SCALE, Some(Color::hex(0x000000)));
        ts.begin_frame(&mut list);
        ts.draw_paragraph(&mut list, p, 0.0, 0.0);
        list.cmds()
            .iter()
            .filter(|c| matches!(c, DrawCmd::UploadTexture(_)))
            .count()
    };
    assert_eq!(uploads_in_frame(&mut ts, &p), 3, "first frame uploads");
    assert_eq!(uploads_in_frame(&mut ts, &p), 0, "second frame reuses");
    // A lost GL context drops every GPU texture; the next frame uploads the
    // cached bitmaps again (without rasterizing them anew).
    ts.reset_atlas();
    assert_eq!(
        uploads_in_frame(&mut ts, &p),
        3,
        "reset_atlas forces an upload"
    );
    assert_eq!(calls.lock().unwrap().len(), 3, "the bitmaps stay cached");
}

#[test]
fn two_systems_share_one_texture_id_source() {
    // Both systems draw into the same executor, so their emoji texture ids
    // must come from one shared source and never collide.
    let ids = rudis_draw::TextureIds::new();
    let mut first = TextSystem::new(
        Box::new(rudis_text::text::EmptyFallback),
        Box::new(CountingEmoji::new().0),
        ids.clone(),
    );
    let mut second = TextSystem::new(
        Box::new(rudis_text::text::EmptyFallback),
        Box::new(CountingEmoji::new().0),
        ids.clone(),
    );
    let drawn_ids = |ts: &mut TextSystem, p: &Paragraph| -> Vec<u32> {
        let mut list = DrawList::new();
        list.begin(800, 400, SCALE, Some(Color::hex(0x000000)));
        ts.begin_frame(&mut list);
        ts.draw_paragraph(&mut list, p, 0.0, 0.0);
        list.cmds()
            .iter()
            .filter_map(|c| match c {
                DrawCmd::UploadTexture(u) => Some(u.tex.0),
                _ => None,
            })
            .collect()
    };
    let mut p = Paragraph::new(Wrap::Words);
    p.push(
        "\u{1F525}\u{1F680}",
        TextStyle::sans(16.0, Color::hex(0xFFFFFF)),
    );
    p.layout(&mut first, 600.0, SCALE);
    let a = drawn_ids(&mut first, &p);
    let mut q = Paragraph::new(Wrap::Words);
    q.push(
        "\u{1F914}\u{1F389}",
        TextStyle::sans(16.0, Color::hex(0xFFFFFF)),
    );
    q.layout(&mut second, 600.0, SCALE);
    let b = drawn_ids(&mut second, &q);
    assert_eq!(a.len(), 2, "two emoji textures from the first system");
    assert_eq!(b.len(), 2, "two emoji textures from the second system");
    assert!(
        a.iter().all(|id| !b.contains(id)),
        "texture ids overlap: first {a:?}, second {b:?}"
    );
    assert!(
        a.iter().chain(b.iter()).all(|&id| id >= 1),
        "ids start at 1"
    );
}

#[test]
fn emoji_eviction_draws_all_and_prunes_after_frame() {
    const SIDE: u32 = 700;
    // The budget counts GPU texture bytes only (`w * h * 4`); the raster kept
    // in memory for `reset_atlas` re-uploads is not part of `EMOJI_CACHE_BYTES`.
    const RECORD: usize = (SIDE * SIDE * 4) as usize;
    let calls = Arc::new(Mutex::new(0));
    let mut ts = TextSystem::new(
        Box::new(rudis_text::text::EmptyFallback),
        Box::new(BigEmoji {
            side: SIDE,
            calls: calls.clone(),
        }),
        rudis_draw::TextureIds::new(),
    );
    ts.set_emoji_cache_limit(8 * RECORD);
    let mut p = Paragraph::new(Wrap::Words);
    p.push(
        "\u{1F525}\u{1F914}\u{1F389}\u{1F680}\u{1F600}\u{1F601}\u{1F602}\u{1F605}\u{1F60D}\u{1F60E}\u{1F61C}\u{1F631}",
        TextStyle::sans(16.0, Color::hex(0xFFFFFF)),
    );
    p.layout(&mut ts, 2000.0, SCALE);
    assert_eq!(
        ts.emoji_cache_len(),
        12,
        "layout keeps every record touched in the frame"
    );

    let mut list = DrawList::new();
    list.begin(2000, 400, SCALE, Some(Color::hex(0x000000)));
    ts.begin_frame(&mut list);
    ts.draw_paragraph(&mut list, &p, 0.0, 0.0);
    let images = list
        .quads()
        .iter()
        .filter(|q| q.kind() == QuadKind::Image)
        .count();
    assert_eq!(images, 12, "every emoji of the paragraph is drawn");
    assert_eq!(
        ts.emoji_cache_len(),
        12,
        "records touched in the frame stay (soft limit)"
    );
    assert_eq!(
        *calls.lock().unwrap(),
        16,
        "four misses in draw_emoji are rasterized again"
    );

    // The excess of the finished frame is evicted down to the limit.
    let mut next = DrawList::new();
    next.begin(2000, 400, SCALE, Some(Color::hex(0x000000)));
    ts.begin_frame(&mut next);
    assert_eq!(ts.emoji_cache_len(), 8, "the cache shrinks to the limit");
    assert!(ts.emoji_cache_bytes() <= 8 * RECORD);
    let frees = next
        .cmds()
        .iter()
        .filter(|c| matches!(c, DrawCmd::FreeTexture(_)))
        .count();
    assert_eq!(frees, 4, "evicted textures are freed through the draw list");
}

#[test]
fn emoji_cache_bytes_counts_textures_only() {
    const SIDE: u32 = 700;
    let calls = Arc::new(Mutex::new(0));
    let mut ts = TextSystem::new(
        Box::new(rudis_text::text::EmptyFallback),
        Box::new(BigEmoji {
            side: SIDE,
            calls: calls.clone(),
        }),
        rudis_draw::TextureIds::new(),
    );
    let mut p = Paragraph::new(Wrap::Words);
    p.push("\u{1F525}", TextStyle::sans(16.0, Color::hex(0xFFFFFF)));
    p.layout(&mut ts, 600.0, SCALE);
    assert_eq!(ts.emoji_cache_len(), 1);
    assert_eq!(
        ts.emoji_cache_bytes(),
        (SIDE * SIDE * 4) as usize,
        "one record costs exactly its RGBA texture; the retained raster is not counted"
    );
}

#[test]
fn eviction_order_is_deterministic_on_equal_touch() {
    // Six records are touched in one layout frame, so eviction cannot use the
    // touch number to order them: the insertion order breaks the tie.
    let (emoji, calls) = CountingEmoji::new();
    let mut ts = TextSystem::new(
        Box::new(rudis_text::text::EmptyFallback),
        Box::new(emoji),
        rudis_draw::TextureIds::new(),
    );
    // At size 16 lp and scale 2 the stub rasterizes 32x32 squares.
    const RECORD: usize = (32 * 32 * 4) as usize;
    ts.set_emoji_cache_limit(3 * RECORD);
    let mut p = Paragraph::new(Wrap::Words);
    p.push(
        "\u{1F525}\u{1F914}\u{1F389}\u{1F680}\u{1F600}\u{1F601}",
        TextStyle::sans(16.0, Color::hex(0xFFFFFF)),
    );
    p.layout(&mut ts, 3000.0, SCALE);
    assert_eq!(ts.emoji_cache_len(), 6, "layout keeps the frame's records");
    assert_eq!(calls.lock().unwrap().len(), 6);
    let mut list = DrawList::new();
    list.begin(3000, 400, SCALE, Some(Color::hex(0x000000)));
    ts.begin_frame(&mut list);
    assert_eq!(ts.emoji_cache_len(), 3, "the excess goes at the next frame");
    // Drawing reveals which records survived: the three first inserted ones
    // are gone, so drawing the whole line rasterizes exactly them again.
    ts.draw_paragraph(&mut list, &p, 0.0, 0.0);
    let calls = calls.lock().unwrap();
    assert_eq!(
        &calls[6..],
        &[
            "\u{1F525}".to_string(),
            "\u{1F914}".to_string(),
            "\u{1F389}".to_string()
        ],
        "equal touch numbers are evicted in insertion order, not HashMap order"
    );
}

/// Executor model: the ids of the textures it currently holds. A discarded
/// frame is simply never executed.
fn execute(live: &mut HashSet<u32>, list: &DrawList) {
    for cmd in list.cmds() {
        match cmd {
            DrawCmd::UploadTexture(u) => {
                live.insert(u.tex.0);
            }
            DrawCmd::FreeTexture(id) => {
                live.remove(&id.0);
            }
            _ => {}
        }
    }
}

#[test]
fn overflow_frame_does_not_leak_freed_textures() {
    let calls = Arc::new(Mutex::new(0));
    let mut ts = TextSystem::new(
        Box::new(rudis_text::text::EmptyFallback),
        Box::new(BigEmoji {
            side: 16,
            calls: calls.clone(),
        }),
        rudis_draw::TextureIds::new(),
    );
    let mut live = HashSet::new();
    let mut p = Paragraph::new(Wrap::Words);
    p.push(
        "\u{1F525}\u{1F914}\u{1F389}",
        TextStyle::sans(16.0, Color::hex(0xFFFFFF)),
    );
    p.layout(&mut ts, 3000.0, SCALE);
    let mut first = DrawList::new();
    first.begin(3000, 400, SCALE, Some(Color::hex(0x000000)));
    ts.begin_frame(&mut first);
    ts.draw_paragraph(&mut first, &p, 0.0, 0.0);
    execute(&mut live, &first);
    assert_eq!(live.len(), 3, "three emoji textures live in the executor");

    // Frame 2: the zero budget evicts all three and their frees go into this
    // frame's list; glyphs then overflow the atlas, so the list is discarded.
    ts.set_emoji_cache_limit(0);
    let mut dropped = DrawList::new();
    dropped.begin(3000, 400, SCALE, Some(Color::hex(0x000000)));
    ts.begin_frame(&mut dropped);
    assert_eq!(ts.emoji_cache_len(), 0, "the zero budget evicts everything");
    let dropped_frees = dropped
        .cmds()
        .iter()
        .filter(|c| matches!(c, DrawCmd::FreeTexture(_)))
        .count();
    assert_eq!(dropped_frees, 3, "the evicted textures are freed here");
    let mut size = 120.0f32;
    let mut guard = 0;
    while !ts.atlas_overflowed() && guard < 600 {
        let mut q = Paragraph::new(Wrap::Words);
        q.push(
            "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz",
            TextStyle::sans(size, Color::hex(0xFFFFFF)),
        );
        q.layout(&mut ts, 100000.0, SCALE);
        ts.draw_paragraph(&mut dropped, &q, 0.0, 0.0);
        size += 0.37;
        guard += 1;
    }
    assert!(ts.atlas_overflowed(), "the frame overflows the glyph atlas");

    // Frame 3 is the redraw: the frees of the discarded list must return here
    // exactly once, and the executor must end up holding just the cache.
    let mut next = DrawList::new();
    next.begin(3000, 400, SCALE, Some(Color::hex(0x000000)));
    assert!(
        ts.begin_frame(&mut next),
        "the overflowing frame is discarded"
    );
    let frees: Vec<u32> = next
        .cmds()
        .iter()
        .filter_map(|c| match c {
            DrawCmd::FreeTexture(id) => Some(id.0),
            _ => None,
        })
        .collect();
    assert_eq!(
        frees,
        vec![1, 2, 3],
        "frees of the discarded frame are recorded again, once"
    );
    let mut q = Paragraph::new(Wrap::Words);
    q.push(
        "\u{1F680}\u{1F600}",
        TextStyle::sans(16.0, Color::hex(0xFFFFFF)),
    );
    q.layout(&mut ts, 3000.0, SCALE);
    ts.draw_paragraph(&mut next, &q, 0.0, 0.0);
    execute(&mut live, &next);
    assert_eq!(
        live.len(),
        ts.emoji_cache_len(),
        "no leaked and no double-freed texture: executor live set equals the cache"
    );
    assert_eq!(live.len(), 2);
}

#[test]
fn missing_glyph_is_replacement() {
    let (mut ts, _) = system(vec![]);
    // U+F0000 (private use, plane 15) is in no bundled or fallback font.
    let mut missing = Paragraph::new(Wrap::Words);
    missing.push("\u{F0000}", TextStyle::sans(15.0, Color::hex(0xFFFFFF)));
    missing.layout(&mut ts, 300.0, SCALE);
    let mut replacement = Paragraph::new(Wrap::Words);
    replacement.push("\u{FFFD}", TextStyle::sans(15.0, Color::hex(0xFFFFFF)));
    replacement.layout(&mut ts, 300.0, SCALE);
    assert_eq!(missing.clusters().len(), 1);
    assert_eq!(
        missing.glyphs(),
        replacement.glyphs(),
        "missing glyph is drawn as U+FFFD"
    );
    assert_eq!(missing.height_px(), replacement.height_px());
}

#[test]
fn line_256k_without_spaces_layouts_in_steps() {
    let (mut ts, _) = system(vec![]);
    let text: String = std::iter::repeat_n('x', 256 * 1024).collect();
    let style = TextStyle::sans(15.0, Color::hex(0xFFFFFF));
    let width_lp = 180.0;
    let mut whole = Paragraph::new(Wrap::Words);
    whole.push(&text, style);
    whole.layout(&mut ts, width_lp, SCALE);
    assert!(whole.height_px() > 0 && whole.lines().len() > 1);
    let mut stepped = Paragraph::new(Wrap::Words);
    stepped.push(&text, style);
    let budget = 4usize;
    let mut steps = 0;
    let mut prev = 0usize;
    loop {
        let (done, spent) = stepped.layout_step(&mut ts, width_lp, SCALE, budget);
        let clusters = stepped.clusters().len();
        let added = clusters - prev;
        assert!(
            added <= budget * rudis_text::text::layout::WORD_CHUNK_CHARS,
            "step {steps} shaped {added} clusters"
        );
        assert!(spent >= 1, "a step always spends at least one segment");
        prev = clusters;
        steps += 1;
        if done {
            break;
        }
        assert!(steps < 100_000, "layout does not resume");
    }
    assert!(steps > 1, "the 256 KiB line is laid out in steps");
    assert!(stepped.same_layout(&whole), "steps equal one call");
}

#[test]
fn whitespace_run_256k_layouts_in_steps() {
    let (mut ts, _) = system(vec![]);
    let text = format!("a{}b", " ".repeat(256 * 1024));
    let style = TextStyle::sans(15.0, Color::hex(0xFFFFFF));
    let width_lp = 180.0;
    let mut whole = Paragraph::new(Wrap::Words);
    whole.push(&text, style);
    whole.layout(&mut ts, width_lp, SCALE);
    assert!(whole.height_px() > 0 && whole.lines().len() > 1);
    let mut stepped = Paragraph::new(Wrap::Words);
    stepped.push(&text, style);
    let mut steps = 0;
    let mut prev = 0usize;
    loop {
        let (done, spent) = stepped.layout_step(&mut ts, width_lp, SCALE, 1);
        let clusters = stepped.clusters().len();
        let added = clusters - prev;
        assert!(
            added <= rudis_text::text::layout::WORD_CHUNK_CHARS,
            "step {steps} shaped {added} clusters"
        );
        assert!(spent >= 1, "a step always spends at least one segment");
        prev = clusters;
        steps += 1;
        if done {
            break;
        }
        assert!(steps < 100_000, "layout does not resume");
    }
    assert!(steps > 1, "the 256 KiB space run is laid out in steps");
    assert!(stepped.same_layout(&whole), "steps equal one call");
}

#[test]
fn emoji_run_64k_layouts_in_steps() {
    let (fallback, _) = CountingFallback::new(vec![]);
    let (emoji, _) = CountingEmoji::new();
    let mut ts = TextSystem::new(
        Box::new(fallback),
        Box::new(emoji),
        rudis_draw::TextureIds::new(),
    );
    // One cluster cached for all 65536 copies: the advance comes from
    // `emoji_advance`, the shape of the run does not depend on the repeats.
    let text = "\u{1F525}".repeat(65536);
    let style = TextStyle::sans(4.0, Color::hex(0xFFFFFF));
    let width_lp = 180.0;
    let mut whole = Paragraph::new(Wrap::Words);
    whole.push(&text, style);
    whole.layout(&mut ts, width_lp, SCALE);
    assert!(whole.height_px() > 0 && whole.lines().len() > 1);
    let mut stepped = Paragraph::new(Wrap::Words);
    stepped.push(&text, style);
    let mut steps = 0;
    let mut prev = 0usize;
    loop {
        let (done, spent) = stepped.layout_step(&mut ts, width_lp, SCALE, 1);
        let clusters = stepped.clusters().len();
        let added = clusters - prev;
        assert!(
            added <= rudis_text::text::layout::WORD_CHUNK_CHARS,
            "step {steps} shaped {added} emoji clusters"
        );
        assert!(spent >= 1, "a step always spends at least one segment");
        prev = clusters;
        steps += 1;
        if done {
            break;
        }
        assert!(steps < 100_000, "layout does not resume");
    }
    assert_eq!(
        steps,
        65536usize.div_ceil(rudis_text::text::layout::WORD_CHUNK_CHARS),
        "the 65536 emoji run takes one step per chunk"
    );
    assert!(stepped.same_layout(&whole), "steps equal one call");
}

#[test]
fn combining_rtl_and_nul_do_not_panic() {
    let (mut ts, _) = system(vec![CJK, BOX, ARABIC]);
    let style = TextStyle::sans(15.0, Color::hex(0xFFFFFF));
    let mut p = Paragraph::new(Wrap::Words);
    p.push("a\u{0301}\u{0302} z\u{0328} مَرْحَبًا \u{0000} 漢字", style);
    assert!(p.text().contains('\u{FFFD}'), "U+0000 is replaced");
    assert!(!p.text().contains('\0'));
    let mut done = false;
    for _ in 0..1000 {
        let (d, _) = p.layout_step(&mut ts, 120.0, SCALE, 1);
        if d {
            done = true;
            break;
        }
    }
    assert!(done);
    assert!(p.height_px() > 0 && !p.lines().is_empty());
    // Also the one-call path.
    let mut q = Paragraph::new(Wrap::Words);
    q.push("a\u{0301}\u{0302} مَرْحَبًا \u{0000}", style);
    q.layout(&mut ts, 120.0, SCALE);
    assert!(q.height_px() > 0);
}

#[test]
fn mono_cell_width_with_fallback_glyph() {
    let (mut ts, _) = system(vec![BOX]);
    let mut p = Paragraph::new(Wrap::Chars);
    p.push("a─b│c", TextStyle::mono(13.0, Color::hex(0xFFFFFF)));
    p.layout(&mut ts, 500.0, SCALE);
    let advances: Vec<f32> = p.clusters().iter().map(|c| c.advance).collect();
    assert_eq!(advances.len(), 5);
    let cell = advances[0];
    assert!(cell > 0.0);
    // Probe P6: a fallback glyph in a mono run takes whole cells of the
    // primary font, so the box drawing columns do not shift.
    for (i, a) in advances.iter().enumerate() {
        assert!(
            (a - cell).abs() < 0.01,
            "cluster {i} advance {a} vs cell {cell}"
        );
    }
    // The fallback clusters carry the horizontal scale that fits the cell.
    for c in p.clusters() {
        if c.font >= rudis_text::text::FALLBACK_BASE {
            for g in &p.glyphs()[c.glyphs.start as usize..c.glyphs.end as usize] {
                assert!(g.scale_x > 0.0);
            }
        }
    }
}

/// Inks of `text` in `style` laid out unconstrained, lp; every cluster of
/// the one line counts, trailing whitespace included.
fn ink(ts: &mut TextSystem, text: &str, style: TextStyle) -> f32 {
    let mut p = Paragraph::new(Wrap::Words);
    p.push(text, style);
    p.layout(ts, 10_000.0, SCALE);
    p.clusters().iter().map(|c| c.advance).sum::<f32>() / SCALE
}

/// A body paragraph with an inline code run in the middle: the shapes of
/// the feed text block and of the composer hint.
fn inline_paragraph() -> Paragraph {
    let body = TextStyle::sans(BODY, Color::hex(0xF8F8F2)).line_metrics(20.0, 16.0);
    let code = TextStyle::mono(CODE, Color::hex(0xF8F8F2)).line_metrics(20.0, 16.0);
    let mut p = Paragraph::new(Wrap::Words);
    p.push("До ", body);
    p.push_inline("code", code, [3.0, 3.0], true);
    p.push(" после", body);
    p
}

/// The rectangles of `bytes` in a fresh vector: `range_rects` appends.
fn rects_of(p: &Paragraph, bytes: std::ops::Range<u32>) -> Vec<rudis_draw::Rect> {
    let mut out = Vec::new();
    p.range_rects(bytes, &mut out);
    out
}

#[test]
fn range_rects_follow_lines_and_skip_inline_fragments() {
    let (mut ts, _) = system(vec![]);
    let body = TextStyle::sans(BODY, Color::hex(0xF8F8F2)).line_metrics(20.0, 16.0);
    let code = TextStyle::mono(CODE, Color::hex(0xF8F8F2)).line_metrics(20.0, 16.0);
    let mut p = inline_paragraph();
    let code_start = "До ".len() as u32;
    let code_end = code_start + "code".len() as u32;
    p.layout(&mut ts, 400.0, SCALE);
    assert_eq!(p.lines().len(), 1, "the line fits");
    // The range covers only the inline fragment: no own text, no rectangle.
    assert!(
        rects_of(&p, code_start..code_end).is_empty(),
        "an inline fragment has no own rectangles"
    );
    // The explicit metrics centre a 16 lp frame in the 20 lp step.
    let frame_top = (20.0 - 16.0) / 2.0;
    let whole = rects_of(&p, 0..p.text().len() as u32);
    assert_eq!(whole.len(), 1, "one line, one rectangle");
    let advance: f32 = p.clusters().iter().map(|c| c.advance).sum();
    assert!((whole[0].x).abs() < 1e-4);
    assert!((whole[0].w - advance / SCALE).abs() < 1e-3);
    assert!((whole[0].y - frame_top).abs() < 1e-4);
    assert!((whole[0].h - 16.0).abs() < 1e-4);
    // From the inline run onwards the own text starts after the inline box:
    // the surrounding "До " ink, the left pad, the run itself and its right
    // pad. The pads are 3 lp per side, the run is the shaped "code".
    let tail = rects_of(&p, code_start..p.text().len() as u32);
    assert_eq!(tail.len(), 1);
    let expected_x = ink(&mut ts, "До ", body) + 3.0 + ink(&mut ts, "code", code) + 3.0;
    assert!(
        (tail[0].x - expected_x).abs() < 1e-3,
        "x {} vs {expected_x}",
        tail[0].x
    );
    // The rectangle from the first own cluster to the last one keeps the
    // inline gap inside: its width is the whole line, never a cut.
    assert!((tail[0].x + tail[0].w - whole[0].w).abs() < 1e-3);
}

#[test]
fn range_rects_give_one_rectangle_per_line() {
    let (mut ts, _) = system(vec![]);
    let style = TextStyle::sans(BODY, Color::hex(0xF8F8F2)).line_metrics(20.0, 16.0);
    let mut p = Paragraph::new(Wrap::Words);
    let text = "один два три четыре пять";
    p.push(text, style);
    p.layout(&mut ts, 60.0, SCALE);
    assert!(p.lines().len() >= 2, "the width forces a break");
    let rects = rects_of(&p, 0..text.len() as u32);
    assert_eq!(rects.len(), p.lines().len());
    for (i, rect) in rects.iter().enumerate() {
        assert!((rect.x).abs() < 1e-4, "line {i} starts at the left edge");
        assert!((rect.h - 16.0).abs() < 1e-4);
        if i > 0 {
            assert!(rect.y > rects[i - 1].y, "lines go down");
        }
    }
}

#[test]
fn caret_rect_follows_the_byte_across_lines() {
    let (mut ts, _) = system(vec![]);
    let style = TextStyle::sans(BODY, Color::hex(0xF8F8F2)).line_metrics(20.0, 16.0);
    let mut p = Paragraph::new(Wrap::Words);
    p.push("ab\ncd", style);
    p.layout(&mut ts, 400.0, SCALE);
    assert_eq!(p.lines().len(), 2);
    let pen = |byte: u32| -> f32 {
        p.clusters()
            .iter()
            .filter(|c| c.bytes.start < byte)
            .map(|c| c.advance)
            .sum::<f32>()
            / SCALE
    };
    let frame = (20.0 - 16.0) / 2.0;
    let start = p.caret_rect(0);
    assert_eq!(
        (start.x, start.y, start.w, start.h),
        (0.0, frame, 0.0, 16.0)
    );
    // "ab" then the newline: the caret before the break stays on line 0.
    let break_at = p.caret_rect(2);
    assert!((break_at.x - pen(2)).abs() < 1e-3);
    assert!((break_at.y - frame).abs() < 1e-4);
    // After the newline the caret starts line 1, one 20 lp step down.
    let next = p.caret_rect(3);
    assert!(next.x.abs() < 1e-4, "x {}", next.x);
    assert!((next.y - (20.0 + frame)).abs() < 1e-4, "y {}", next.y);
    // At the end of the text the caret sits after the last glyph of its line.
    let line = &p.lines()[1];
    let line_ink: f32 = p.clusters()[line.clusters.start as usize..line.clusters.end as usize]
        .iter()
        .map(|c| c.advance)
        .sum::<f32>()
        / SCALE;
    let end = p.caret_rect(5);
    assert!((end.x - line_ink).abs() < 1e-3);
    assert!((end.y - (20.0 + frame)).abs() < 1e-4);
}

#[test]
fn caret_rect_counts_the_inline_fragment() {
    let (mut ts, _) = system(vec![]);
    let body = TextStyle::sans(BODY, Color::hex(0xF8F8F2)).line_metrics(20.0, 16.0);
    let code = TextStyle::mono(CODE, Color::hex(0xF8F8F2)).line_metrics(20.0, 16.0);
    let mut p = Paragraph::new(Wrap::Words);
    p.push("ab", body);
    p.push_inline("cd", code, [3.0, 3.0], true);
    let after_run = p.text().len() as u32;
    p.push("ef", body);
    p.layout(&mut ts, 400.0, SCALE);
    // The left pad and the shaped run advance the pen; the caret at the
    // first byte after the run starts after them. Inks of the separate
    // paragraphs are the same face, size and features as the runs.
    let expected = ink(&mut ts, "ab", body) + 3.0 + ink(&mut ts, "cd", code);
    let caret = p.caret_rect(after_run);
    assert!(
        (caret.x - expected).abs() < 1e-3,
        "x {} vs {expected}",
        caret.x
    );
}

#[test]
fn draw_paragraph_skips_inline_fragments() {
    let (mut ts, _) = system(vec![]);
    let mut p = inline_paragraph();
    p.layout(&mut ts, 400.0, SCALE);
    let mut list = DrawList::new();
    list.begin(800, 400, SCALE, Some(Color::hex(0x000000)));
    ts.begin_frame(&mut list);
    ts.draw_paragraph(&mut list, &p, 0.0, 0.0);
    let drawn = list
        .quads()
        .iter()
        .filter(|q| q.kind() == QuadKind::Glyph)
        .count();
    // The inline run belongs to its own box: the paragraph draws only the
    // glyphs of the clusters outside every inline fragment.
    let own: usize = p
        .clusters()
        .iter()
        .filter(|c| {
            !p.inlines()
                .iter()
                .any(|i| c.bytes.start >= i.bytes.start && c.bytes.end <= i.bytes.end)
        })
        .filter(|c| !c.is_whitespace())
        .map(|c| c.glyphs.len())
        .sum();
    assert_eq!(drawn, own, "the inline run is not drawn twice");
}

#[test]
fn emoji_scroll_steps_one_pixel_without_jitter() {
    for scale in [1.0_f32, 1.25, 1.333, 1.5, 2.0] {
        let (fallback, _) = CountingFallback::new(vec![]);
        let (emoji, _) = CountingEmoji::new();
        let mut ts = TextSystem::new(
            Box::new(fallback),
            Box::new(emoji),
            rudis_draw::TextureIds::new(),
        );
        let mut p = Paragraph::new(Wrap::Words);
        p.push("привет 😀 мир", TextStyle::sans(16.0, Color::hex(0xFFFFFF)));
        p.layout(&mut ts, 600.0, scale);

        let mut list = DrawList::new();
        let mut prev_y: Option<f32> = None;
        let mut expected_h: Option<f32> = None;
        for y_px in 100..120 {
            list.begin(800, 400, scale, Some(Color::hex(0x000000)));
            ts.begin_frame(&mut list);
            ts.draw_paragraph(&mut list, &p, 0.0, y_px as f32 / scale);
            let images: Vec<_> = list
                .quads()
                .iter()
                .filter(|q| q.kind() == QuadKind::Image)
                .collect();
            assert_eq!(
                images.len(),
                1,
                "scale {scale}, y_px {y_px}: expected one emoji image quad"
            );
            let rect = images[0].rect;
            let y = rect[1];
            let h = rect[3];
            if let Some(py) = prev_y {
                assert_eq!(
                    y - py,
                    1.0,
                    "scale {scale}, y_px {y_px}: expected +1.0 px step, got {py} -> {y}"
                );
            }
            if let Some(eh) = expected_h {
                assert_eq!(
                    h, eh,
                    "scale {scale}, y_px {y_px}: emoji height changed from {eh} to {h}"
                );
            } else {
                assert!(h > 0.0, "scale {scale}: emoji height must be positive");
                expected_h = Some(h);
            }
            prev_y = Some(y);
        }
    }
}
