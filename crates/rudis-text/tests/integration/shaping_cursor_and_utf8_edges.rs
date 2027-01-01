//! Cross-OS, mock-free integration tests for `TextSystem` and `Paragraph`:
//! complex Unicode shaping, extreme wrap widths, hit-testing / cursor bounds,
//! pixel-stable integer line metrics, and layout determinism.

use rudis_draw::{Color, DrawList, TextureIds, palette};
use rudis_text::{BitmapEmojiRaster, Paragraph, SystemFallbackFonts, TextStyle, TextSystem, Wrap};

fn deterministic_text_system() -> TextSystem {
    TextSystem::new(
        Box::new(SystemFallbackFonts::headless()),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    )
}

fn assert_layout_invariants(para: &Paragraph, label: &str) {
    let text = para.text();
    let len = text.len();

    assert!(
        para.max_line_width_px().is_finite() && para.max_line_width_px() >= 0.0,
        "{label}: non-finite or negative max_line_width_px: {}",
        para.max_line_width_px()
    );
    assert!(
        para.height_dp().is_finite() && para.height_dp() >= 0.0,
        "{label}: non-finite or negative height_dp: {}",
        para.height_dp()
    );

    for (ci, cluster) in para.clusters().iter().enumerate() {
        let start = cluster.bytes.start as usize;
        let end = cluster.bytes.end as usize;
        assert!(
            start <= end && end <= len,
            "{label}: cluster {ci} byte range {start}..{end} out of bounds (len={len})"
        );
        assert!(
            text.is_char_boundary(start),
            "{label}: cluster {ci} start {start} is not a UTF-8 char boundary"
        );
        assert!(
            text.is_char_boundary(end),
            "{label}: cluster {ci} end {end} is not a UTF-8 char boundary"
        );
        assert!(
            cluster.advance.is_finite() && cluster.advance >= 0.0,
            "{label}: cluster {ci} invalid advance {}",
            cluster.advance
        );
        assert!(
            cluster.glyphs.start <= cluster.glyphs.end
                && cluster.glyphs.end as usize <= para.glyphs().len(),
            "{label}: cluster {ci} glyph range {:?} out of bounds (glyphs={})",
            cluster.glyphs,
            para.glyphs().len()
        );
    }

    for (gi, glyph) in para.glyphs().iter().enumerate() {
        assert!(
            glyph.x.is_finite()
                && glyph.y.is_finite()
                && glyph.advance.is_finite()
                && glyph.scale_x.is_finite(),
            "{label}: glyph {gi} has non-finite geometry: {glyph:?}"
        );
    }

    let mut prev_top = 0u32;
    let mut prev_bottom = 0u32;
    for (li, line) in para.lines().iter().enumerate() {
        assert!(
            line.width.is_finite() && line.width >= 0.0,
            "{label}: line {li} invalid width {}",
            line.width
        );
        assert!(
            line.clusters.start < line.clusters.end
                && line.clusters.end as usize <= para.clusters().len(),
            "{label}: line {li} invalid cluster range {:?}",
            line.clusters
        );
        if li > 0 {
            if line.frame.is_none() {
                assert_eq!(
                    line.top, prev_bottom,
                    "{label}: line {li} top {} != previous bottom {prev_bottom}",
                    line.top
                );
            } else {
                assert!(
                    line.top > prev_top,
                    "{label}: line {li} top {} did not advance past {prev_top}",
                    line.top
                );
            }
        }
        prev_top = line.top;
        prev_bottom = line.top.saturating_add(line.height);
    }

    if let Some(last) = para.lines().last() {
        assert_eq!(
            para.height_px(),
            last.top + last.height,
            "{label}: height_px must equal last.top + last.height"
        );
    } else {
        assert_eq!(
            para.height_px(),
            0,
            "{label}: empty lines must have 0 height"
        );
    }
}

fn assert_valid_offset(text: &str, offset: usize, context: &str) {
    assert!(
        offset <= text.len(),
        "{context}: offset {offset} exceeds text.len() {}",
        text.len()
    );
    assert!(
        text.is_char_boundary(offset),
        "{context}: offset {offset} is not a UTF-8 char boundary"
    );
}

#[test]
fn complex_unicode_shaping_preserves_utf8_boundaries_and_clusters() {
    let mut ts = deterministic_text_system();

    let zwj_family = "👨\u{200D}👩\u{200D}👧\u{200D}👦";
    let skin_tone = "👍🏽";
    let flag_ru = "🇷🇺";
    let combining = "e\u{0301}";

    let samples: [(&str, &str); 9] = [
        ("zwj_family", zwj_family),
        ("skin_tone", skin_tone),
        ("flag_ru", flag_ru),
        ("combining_acute", combining),
        ("bidi_arabic_hebrew_mix", "Hello مرحبا 123 שלום 456 Привет"),
        ("rlo_override", "abc\u{202E}def 123\u{202C} ghi"),
        (
            "zwsp_breaks",
            "word1\u{200B}word2\u{200B}слово3\u{200B}日本語",
        ),
        ("nul_embedded", "before\0middle\0after"),
        (
            "kitchen_sink",
            "Привет 👨\u{200D}👩\u{200D}👧\u{200D}👦 👍🏽 🇷🇺 e\u{0301} مرحبا 123 שלום \u{202E}RLO\u{200B}中文\0end",
        ),
    ];

    let styles = [
        TextStyle::sans(15.0, palette::TEXT),
        TextStyle::sans_bold(15.0, palette::TEXT),
        TextStyle::mono(14.0, palette::TEXT),
    ];

    let mut list = DrawList::new();
    for (name, sample) in samples {
        for wrap in [Wrap::Words, Wrap::Chars] {
            for (si, style) in styles.iter().copied().enumerate() {
                let mut para = Paragraph::new(wrap);
                para.push(sample, style);
                let label = format!("{name}/{wrap:?}/style{si}");

                if sample.contains('\0') {
                    assert!(
                        !para.text().contains('\0'),
                        "{label}: NUL must be replaced by U+FFFD on push"
                    );
                    assert!(para.text().contains('\u{FFFD}'));
                }

                let scale = 1.333;
                para.layout(&mut ts, 180.0, scale);
                assert_layout_invariants(&para, &label);

                let text = para.text();
                let width = para.max_line_width_px();
                let height = para.height_px() as f32;

                for &x in &[-50.0, 0.0, width * 0.25, width * 0.5, width, width + 50.0] {
                    for &y in &[-20.0, 0.0, height * 0.5, height, height + 20.0] {
                        let off = para.hit_test(x, y);
                        assert_valid_offset(text, off, &format!("{label} hit_test({x}, {y})"));
                        let caret = para.caret_rect(off as u32);
                        assert!(
                            caret.x.is_finite()
                                && caret.y.is_finite()
                                && caret.w == 0.0
                                && caret.h.is_finite()
                                && caret.h >= 0.0,
                            "{label}: invalid caret_rect({off}): {caret:?}"
                        );
                    }
                }

                let mut rects = Vec::new();
                para.range_rects(0..text.len() as u32, &mut rects);
                for rect in &rects {
                    assert!(
                        rect.x.is_finite()
                            && rect.y.is_finite()
                            && rect.w.is_finite()
                            && rect.h.is_finite()
                            && rect.w >= 0.0
                            && rect.h >= 0.0,
                        "{label}: invalid range_rect: {rect:?}"
                    );
                }

                // Exercise real glyph/emoji rasterization and DrawList recording.
                list.begin(640, 480, scale, Some(Color::hex(0x000000)));
                ts.begin_frame(&mut list);
                ts.draw_paragraph(&mut list, &para, 8.0, 8.0);
            }
        }
    }

    // Verify ZWJ family, skin-tone, and flag emoji stay intact as single clusters.
    let mut emoji_para = Paragraph::new(Wrap::Words);
    let emoji_text = format!("{zwj_family} {skin_tone} {flag_ru}");
    emoji_para.push(&emoji_text, TextStyle::sans(16.0, palette::TEXT));
    emoji_para.layout(&mut ts, 400.0, 1.0);

    for token in [zwj_family, skin_tone, flag_ru] {
        let start = emoji_text.find(token).expect("emoji token present") as u32;
        let end = start + token.len() as u32;
        let matching: Vec<_> = emoji_para
            .clusters()
            .iter()
            .filter(|c| c.bytes.start < end && c.bytes.end > start)
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "emoji {token:?} must stay a single cluster, got {matching:?}"
        );
        assert_eq!(matching[0].bytes, start..end);
    }
}

#[test]
fn extreme_wrap_widths_never_panic_loop_or_produce_nan() {
    let mut ts = deterministic_text_system();

    let long_url = format!("https://example.invalid/{}", "a".repeat(1976));
    assert_eq!(long_url.len(), 2000);
    let long_emoji = "😀👨\u{200D}👩\u{200D}👧\u{200D}👦👍🏽🇷🇺".repeat(60);

    let inputs: [(&str, &str); 6] = [
        ("long_url_2000", &long_url),
        ("long_emoji_chain", &long_emoji),
        ("empty", ""),
        ("spaces_only", "     \t    "),
        ("crlf", "first\r\nsecond\r\n"),
        ("triple_newlines", "\n\n\n"),
    ];

    let widths = [0.0f32, -10.0, 1.0, 8.0, f32::INFINITY, f32::NAN];
    let styles = [
        TextStyle::sans(15.0, palette::TEXT),
        TextStyle::sans(15.0, palette::TEXT).ellipsis(),
    ];

    for (name, text) in inputs {
        for wrap in [Wrap::Words, Wrap::Chars] {
            for (si, style) in styles.iter().copied().enumerate() {
                for width in widths {
                    let mut para = Paragraph::new(wrap);
                    para.push(text, style);
                    let label = format!("{name}/{wrap:?}/style{si}/w={width}");
                    para.layout(&mut ts, width, 1.0);
                    assert_layout_invariants(&para, &label);

                    let stored = para.text();
                    for &(x, y) in &[
                        (-100.0, -50.0),
                        (0.0, 0.0),
                        (10.0, 10.0),
                        (10_000.0, 10_000.0),
                        (f32::NAN, f32::NAN),
                        (f32::INFINITY, f32::INFINITY),
                    ] {
                        let off = para.hit_test(x, y);
                        assert_valid_offset(stored, off, &format!("{label} hit_test({x}, {y})"));
                    }
                }
            }
        }
    }
}

#[test]
fn hit_test_grid_sweep_and_caret_navigation_multiline_emoji_cyrillic() {
    let mut ts = deterministic_text_system();
    let text = "Привет 👨\u{200D}👩\u{200D}👧\u{200D}👦 мир!\nВторая строка 👍🏽 🇷🇺 e\u{0301} проверка\nТретья строка с длинным переносом слов для проверки курсора";

    let mut para = Paragraph::new(Wrap::Words);
    para.push(text, TextStyle::sans(16.0, palette::TEXT));
    para.layout(&mut ts, 160.0, 1.333);
    assert_layout_invariants(&para, "hit_test_grid");
    assert!(
        para.lines().len() >= 4,
        "expected wrapped multiline layout, got {} lines",
        para.lines().len()
    );

    let width = para.max_line_width_px();
    let height = para.height_px() as f32;

    // Clamping extremes.
    assert_eq!(para.hit_test(-100.0, -50.0), 0);
    assert_eq!(para.hit_test(f32::NAN, f32::NAN), 0);
    assert_eq!(para.hit_test(f32::NEG_INFINITY, f32::NEG_INFINITY), 0);
    assert_eq!(para.hit_test(width + 100.0, height + 50.0), text.len());
    assert_eq!(para.hit_test(f32::INFINITY, f32::INFINITY), text.len());

    // Full grid sweep: x in [-100, width + 100], y in [-50, height + 50].
    let x_steps = 40usize;
    let y_steps = 30usize;
    for yi in 0..=y_steps {
        let y = -50.0 + (height + 100.0) * (yi as f32 / y_steps as f32);
        let mut prev_offset = 0usize;
        for xi in 0..=x_steps {
            let x = -100.0 + (width + 200.0) * (xi as f32 / x_steps as f32);
            let offset = para.hit_test(x, y);
            assert_valid_offset(text, offset, &format!("grid ({x:.1}, {y:.1})"));
            assert!(
                offset >= prev_offset,
                "hit_test moved backwards at y={y:.1}, x={x:.1}: {offset} < {prev_offset}"
            );
            prev_offset = offset;

            let caret = para.caret_rect(offset as u32);
            assert!(
                caret.x.is_finite()
                    && caret.y.is_finite()
                    && caret.w == 0.0
                    && caret.h.is_finite()
                    && caret.h > 0.0,
                "invalid caret_rect at offset {offset}: {caret:?}"
            );
        }
    }

    // Caret and selection rectangles across every cluster boundary.
    let mut rects = Vec::new();
    for cluster in para.clusters() {
        let start = cluster.bytes.start;
        let end = cluster.bytes.end;
        let caret_start = para.caret_rect(start);
        let caret_end = para.caret_rect(end);
        assert!(caret_start.x.is_finite() && caret_start.y.is_finite());
        assert!(caret_end.x.is_finite() && caret_end.y.is_finite());

        if start < end {
            rects.clear();
            para.range_rects(start..end, &mut rects);
            for rect in &rects {
                assert!(
                    rect.x.is_finite()
                        && rect.y.is_finite()
                        && rect.w.is_finite()
                        && rect.h.is_finite()
                        && rect.w >= 0.0
                        && rect.h > 0.0,
                    "invalid selection rect for {start}..{end}: {rect:?}"
                );
            }
        }
    }
}

#[test]
fn pixel_stable_integer_baselines_and_layout_determinism() {
    let mut ts = deterministic_text_system();
    let text = "Строка один с кириллицей и emoji 😀\nСтрока два для проверки стабильных шагов и переноса длинного текста на несколько строк подряд\nСтрока три 1234567890";

    for scale in [1.0f32, 1.333, 1.5, 2.0] {
        // Default LINE_HEIGHT_FACTOR metrics: integer step, exact stacking, no drift.
        let default_style = TextStyle::sans(15.0, palette::TEXT);
        let mut p1 = Paragraph::new(Wrap::Words);
        p1.push(text, default_style);
        p1.layout(&mut ts, 200.0, scale);
        assert_layout_invariants(&p1, &format!("default/scale={scale}"));
        assert!(p1.lines().len() >= 4);

        let expected_step = (15.0 * scale * rudis_text::layout::LINE_HEIGHT_FACTOR).round() as u32;
        for (i, line) in p1.lines().iter().enumerate() {
            assert_eq!(
                line.height, expected_step,
                "scale={scale} line {i}: height must equal rounded line step"
            );
            assert_eq!(
                line.top,
                i as u32 * expected_step,
                "scale={scale} line {i}: top must advance by exact integer step"
            );
            assert!(
                line.baseline >= line.top && line.baseline <= line.top + line.height,
                "scale={scale} line {i}: baseline {} outside line [{}, {}]",
                line.baseline,
                line.top,
                line.top + line.height
            );
        }

        // Explicit line_metrics: integer rounded tops without cumulative drift.
        let step_lp = 21.0;
        let frame_lp = 16.0;
        let explicit_style = TextStyle::sans(14.0, palette::TEXT).line_metrics(step_lp, frame_lp);
        let mut p_explicit = Paragraph::new(Wrap::Words);
        p_explicit.push(text, explicit_style);
        p_explicit.layout(&mut ts, 200.0, scale);
        assert_layout_invariants(&p_explicit, &format!("explicit/scale={scale}"));

        for (i, line) in p_explicit.lines().iter().enumerate() {
            let expected_top = (i as f32 * step_lp * scale).round() as u32;
            assert_eq!(
                line.top, expected_top,
                "scale={scale} explicit line {i}: top drifted from rounded exact position"
            );
            let frame = line
                .frame
                .expect("explicit metrics must populate LineFrame");
            assert!(frame.height > 0);
        }

        // Determinism: fresh paragraph, repeated layout, resize-and-back, and layout_step.
        let mut p2 = Paragraph::new(Wrap::Words);
        p2.push(text, default_style);
        p2.layout(&mut ts, 200.0, scale);
        assert!(
            p1.same_layout(&p2),
            "scale={scale}: identical inputs must produce identical layout"
        );

        p2.layout(&mut ts, 120.0, scale);
        p2.layout(&mut ts, 200.0, scale);
        assert!(
            p1.same_layout(&p2),
            "scale={scale}: resize and back must reproduce exact layout"
        );

        p2.release_layout();
        p2.layout(&mut ts, 200.0, scale);
        assert!(
            p1.same_layout(&p2),
            "scale={scale}: layout after release_layout must match"
        );

        let mut p_stepped = Paragraph::new(Wrap::Words);
        p_stepped.push(text, default_style);
        let mut guard = 0usize;
        loop {
            let (done, _spent) = p_stepped.layout_step(&mut ts, 200.0, scale, 1);
            guard += 1;
            assert!(guard <= 1024, "layout_step did not terminate");
            if done {
                break;
            }
        }
        assert!(
            p1.same_layout(&p_stepped),
            "scale={scale}: resumable layout_step must match one-shot layout"
        );
    }
}

#[test]
fn non_finite_and_non_positive_max_width_normalizes_and_hits_cache() {
    let mut ts = deterministic_text_system();
    let style = TextStyle::sans(15.0, palette::TEXT);
    let text = "Привет мир cache stability test 12345";

    let mut para = Paragraph::new(Wrap::Words);
    para.push(text, style);
    assert_eq!(para.laid_width_px(), -1.0);

    // First layout with NaN normalizes cached width to 0.0 instead of storing NaN.
    let h_nan = para.layout(&mut ts, f32::NAN, 1.0);
    assert!(h_nan > 0);
    assert!(para.laid_width_px().is_finite());
    assert_eq!(para.laid_width_px(), 0.0);
    assert_layout_invariants(&para, "cache/nan-1");

    let lines_snapshot: Vec<_> = para.lines().to_vec();
    let lines_ptr = para.lines().as_ptr();

    // Repeated NaN, +/-Inf, -1.0, and 0.0 all normalize to 0.0 and hit the line cache
    // without clearing or reallocating lines.
    for width in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0, 0.0] {
        let h = para.layout(&mut ts, width, 1.0);
        assert_eq!(h, h_nan, "width={width}: height must match cached layout");
        assert_eq!(
            para.laid_width_px(),
            0.0,
            "width={width}: cached width_px must stay normalized to 0.0"
        );
        assert_eq!(
            para.lines().len(),
            lines_snapshot.len(),
            "width={width}: line count must stay stable"
        );
        assert_eq!(
            para.lines().as_ptr(),
            lines_ptr,
            "width={width}: repeated layout must hit width_px cache without clearing lines"
        );
    }

    // Fresh paragraph laid out with -1.0 must not collide with the -1.0 uninitialized sentinel.
    let mut fresh = Paragraph::new(Wrap::Words);
    fresh.push(text, style);
    let h_neg_one = fresh.layout(&mut ts, -1.0, 1.0);
    assert_eq!(h_neg_one, h_nan);
    assert_eq!(fresh.laid_width_px(), 0.0);
    assert!(fresh.same_layout(&para));

    // Transitioning from finite positive width to NaN/Inf/-1.0 and back stays deterministic.
    let h_200 = para.layout(&mut ts, 200.0, 1.0);
    assert_eq!(para.laid_width_px(), 200.0);
    assert_eq!(para.layout(&mut ts, f32::NAN, 1.0), h_nan);
    assert_eq!(para.laid_width_px(), 0.0);
    assert_eq!(para.layout(&mut ts, 200.0, 1.0), h_200);
    assert_eq!(para.laid_width_px(), 200.0);
    assert_layout_invariants(&para, "cache/roundtrip-200");
}

#[test]
fn ellipsis_stops_before_newline_and_stays_single_line() {
    let mut ts = deterministic_text_system();
    let tail = "x".repeat(100);
    let lf_text = format!("short\n{tail}");
    let crlf_text = format!("short\r\n{tail}");
    let width_lp = 240.0;
    let scale = 1.0;

    for (label, text) in [("lf", lf_text.as_str()), ("crlf", crlf_text.as_str())] {
        for wrap in [Wrap::Words, Wrap::Chars] {
            let mut para = Paragraph::new(wrap);
            para.push(text, TextStyle::sans(15.0, palette::TEXT).ellipsis());
            para.layout(&mut ts, width_lp, scale);
            assert_layout_invariants(&para, &format!("ellipsis/{label}/{wrap:?}"));

            assert_eq!(
                para.lines().len(),
                1,
                "{label}/{wrap:?}: ellipsis must keep a single line"
            );
            assert!(
                para.lines()[0].width <= width_lp * scale + 0.01,
                "{label}/{wrap:?}: line width {} exceeded {}",
                para.lines()[0].width,
                width_lp * scale
            );
            assert!(
                para.clusters().iter().all(|c| !c.is_newline()),
                "{label}/{wrap:?}: truncated ellipsis line must not contain a newline cluster"
            );

            let last = para.clusters().last().expect("ellipsis cluster");
            assert_eq!(
                last.bytes,
                5..5,
                "{label}/{wrap:?}: ellipsis must attach right after \"short\""
            );
            assert!(
                last.glyphs.end > last.glyphs.start,
                "{label}/{wrap:?}: synthetic ellipsis cluster must have glyphs"
            );
            let prefix_end = para.clusters()[..para.clusters().len() - 1]
                .last()
                .map_or(0, |c| c.bytes.end);
            assert_eq!(
                prefix_end, 5,
                "{label}/{wrap:?}: clusters before ellipsis must cover \"short\""
            );
        }

        // Plain multiline paragraph without ellipsis still wraps normally.
        let mut plain = Paragraph::new(Wrap::Words);
        plain.push(text, TextStyle::sans(15.0, palette::TEXT));
        plain.layout(&mut ts, width_lp, scale);
        assert_layout_invariants(&plain, &format!("plain/{label}"));
        assert!(
            plain.lines().len() >= 2,
            "{label}: plain multiline text must stay multiline"
        );
    }
}

#[test]
fn crlf_is_single_atomic_newline_cluster() {
    let mut ts = deterministic_text_system();
    let text = "a\r\nb";
    let style = TextStyle::sans(16.0, palette::TEXT);

    for (wrap, width) in [
        (Wrap::Words, 200.0),
        (Wrap::Chars, 200.0),
        (Wrap::Chars, 8.0),
    ] {
        let label = format!("crlf/{wrap:?}/w={width}");
        let mut para = Paragraph::new(wrap);
        para.push(text, style);
        para.layout(&mut ts, width, 1.0);
        assert_layout_invariants(&para, &label);
        assert_eq!(
            para.text(),
            text,
            "{label}: original byte offsets preserved"
        );

        let newlines: Vec<_> = para.clusters().iter().filter(|c| c.is_newline()).collect();
        assert_eq!(
            newlines.len(),
            1,
            "{label}: CRLF must produce one newline cluster"
        );
        assert_eq!(
            newlines[0].bytes,
            1..3,
            "{label}: CRLF cluster must span both bytes 1..3"
        );
        assert_eq!(newlines[0].advance, 0.0);
        assert!(newlines[0].is_whitespace());
        assert_eq!(newlines[0].glyphs.start, newlines[0].glyphs.end);

        for c in para.clusters() {
            assert_ne!(
                c.bytes.start, 2,
                "{label}: no cluster may start inside CRLF"
            );
            assert_ne!(c.bytes.end, 2, "{label}: no cluster may end inside CRLF");
        }

        assert_eq!(
            para.lines().len(),
            2,
            "{label}: \"a\\r\\nb\" must break into 2 lines without splitting CRLF"
        );

        let line0 = &para.lines()[0];
        let line1 = &para.lines()[1];
        let y0 = line0.top as f32 + line0.height as f32 * 0.5;
        let y1 = line1.top as f32 + line1.height as f32 * 0.5;
        let y_below = (line1.top + line1.height + 20) as f32;
        for y in [-10.0, y0, y1, y_below] {
            for x in [-10.0, 0.0, 2.0, 6.0, 12.0, 40.0, 500.0] {
                let off = para.hit_test(x, y);
                assert_valid_offset(text, off, &format!("{label} hit_test({x}, {y})"));
                assert_ne!(
                    off, 2,
                    "{label}: hit_test({x}, {y}) must never land between \\r and \\n"
                );
            }
        }

        let caret_before_crlf = para.caret_rect(1);
        let caret_inside_crlf = para.caret_rect(2);
        let caret_after_crlf = para.caret_rect(3);
        assert_eq!(
            caret_inside_crlf, caret_before_crlf,
            "{label}: caret at byte 2 must not form a distinct stop inside CRLF"
        );
        assert!(
            caret_after_crlf.y > caret_before_crlf.y,
            "{label}: byte 3 must be on the second line"
        );
        assert_eq!(
            caret_after_crlf.x, 0.0,
            "{label}: byte 3 must start at x=0 on line 1"
        );
    }
}

#[test]
fn standalone_cr_and_utf8_crlf_preserve_line_breaks_and_byte_ranges() {
    let mut ts = deterministic_text_system();
    let style = TextStyle::sans(16.0, palette::TEXT);

    let mut cr_para = Paragraph::new(Wrap::Words);
    cr_para.push("a\rb", style);
    cr_para.layout(&mut ts, 200.0, 1.0);
    assert_layout_invariants(&cr_para, "standalone_cr");
    assert_eq!(cr_para.lines().len(), 2, "standalone CR must break lines");
    let cr_newlines: Vec<_> = cr_para
        .clusters()
        .iter()
        .filter(|c| c.is_newline())
        .collect();
    assert_eq!(cr_newlines.len(), 1);
    assert_eq!(cr_newlines[0].bytes, 1..2);

    let utf8_text = "привет\r\nмир";
    let crlf_start = "привет".len() as u32;
    let crlf_end = "привет\r\n".len() as u32;
    let mut utf8_para = Paragraph::new(Wrap::Words);
    utf8_para.push(utf8_text, style);
    utf8_para.layout(&mut ts, 240.0, 1.0);
    assert_layout_invariants(&utf8_para, "utf8_crlf");
    assert_eq!(utf8_para.text(), utf8_text);
    assert_eq!(utf8_para.lines().len(), 2);

    let utf8_newlines: Vec<_> = utf8_para
        .clusters()
        .iter()
        .filter(|c| c.is_newline())
        .collect();
    assert_eq!(utf8_newlines.len(), 1);
    assert_eq!(utf8_newlines[0].bytes, crlf_start..crlf_end);

    let line1 = &utf8_para.lines()[1];
    let first_line1_cluster = &utf8_para.clusters()[line1.clusters.start as usize];
    let last_line1_cluster = &utf8_para.clusters()[line1.clusters.end as usize - 1];
    assert_eq!(first_line1_cluster.bytes.start, crlf_end);
    assert_eq!(last_line1_cluster.bytes.end, utf8_text.len() as u32);

    let line0 = &utf8_para.lines()[0];
    let y0 = line0.top as f32 + line0.height as f32 * 0.5;
    let y1 = line1.top as f32 + line1.height as f32 * 0.5;
    assert_eq!(utf8_para.hit_test(500.0, y0), crlf_start as usize);
    assert_eq!(utf8_para.hit_test(0.0, y1), crlf_end as usize);
    for y in [y0, y1] {
        for x in [0.0, 10.0, 40.0, 80.0, 500.0] {
            let off = utf8_para.hit_test(x, y);
            assert_valid_offset(utf8_text, off, "utf8_crlf hit_test");
            assert_ne!(off, crlf_start as usize + 1);
        }
    }
}
