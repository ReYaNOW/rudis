//! Cross-OS, mock-free stress tests for `rudis-text` paragraph layout and
//! `Paragraph::hit_test` covering empty middle/trailing lines, Cyrillic with
//! combining marks, ZWJ emoji, mixed RTL/BiDi runs, and non-finite/degenerate
//! inputs.

use rudis_draw::{TextureIds, palette};
use rudis_text::{BitmapEmojiRaster, Paragraph, SystemFallbackFonts, TextStyle, TextSystem, Wrap};

fn deterministic_text_system() -> TextSystem {
    TextSystem::new(
        Box::new(SystemFallbackFonts::headless()),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    )
}

fn assert_valid_boundary(text: &str, idx: usize, context: &str) {
    assert!(
        idx <= text.len(),
        "{context}: byte index {idx} out of bounds (len={})",
        text.len()
    );
    assert!(
        text.is_char_boundary(idx),
        "{context}: byte index {idx} is not a UTF-8 char boundary in {text:?}"
    );
}

#[test]
fn multiline_empty_middle_and_trailing_lines_hit_test() {
    let mut ts = deterministic_text_system();
    let text = "первая\n\nтретья\n";
    let line0_end = "первая".len();
    let line1_start = "первая\n".len();
    let line2_start = "первая\n\n".len();
    let line2_end = "первая\n\nтретья".len();

    for scale in [1.0f32, 1.333] {
        let mut para = Paragraph::new(Wrap::Words);
        para.push(text, TextStyle::sans(16.0, palette::TEXT));
        para.layout(&mut ts, 400.0, scale);

        assert_eq!(
            para.lines().len(),
            3,
            "scale={scale}: expected 3 laid-out lines for {text:?}"
        );

        let y0 = para.lines()[0].top as f32 + para.lines()[0].height as f32 * 0.5;
        let y1 = para.lines()[1].top as f32 + para.lines()[1].height as f32 * 0.5;
        let y2 = para.lines()[2].top as f32 + para.lines()[2].height as f32 * 0.5;
        let last = &para.lines()[2];
        let y3 = (last.top + last.height) as f32 + last.height as f32 * 0.5;

        // Line 0 ("первая\n")
        assert_eq!(para.hit_test(-20.0, y0), 0);
        assert_eq!(para.hit_test(0.0, y0), 0);
        assert_eq!(para.hit_test(500.0, y0), line0_end);

        // Line 1 (empty middle line "\n"): must return its exact byte offset, never 0.
        for x in [
            -20.0,
            0.0,
            12.0,
            500.0,
            f32::NEG_INFINITY,
            f32::INFINITY,
            f32::NAN,
        ] {
            let idx = para.hit_test(x, y1);
            assert_valid_boundary(text, idx, &format!("scale={scale} line1 x={x}"));
            assert_ne!(idx, 0, "scale={scale}: empty middle line jumped to 0");
            assert_eq!(idx, line1_start, "scale={scale}: line1 x={x}");
        }

        // Line 2 ("третья\n")
        assert_eq!(para.hit_test(-20.0, y2), line2_start);
        assert_eq!(para.hit_test(0.0, y2), line2_start);
        assert_eq!(para.hit_test(500.0, y2), line2_end);

        // 4th trailing empty line below the trailing '\n': must return text.len().
        for y in [y3, y3 + 100.0, f32::INFINITY] {
            for x in [
                -20.0,
                0.0,
                25.0,
                500.0,
                f32::NEG_INFINITY,
                f32::INFINITY,
                f32::NAN,
            ] {
                let idx = para.hit_test(x, y);
                assert_valid_boundary(text, idx, &format!("scale={scale} line3 ({x}, {y})"));
                assert_eq!(
                    idx,
                    text.len(),
                    "scale={scale}: trailing empty line ({x}, {y})"
                );
            }
        }
    }

    // Consecutive empty lines "\n\n\n" map to 0, 1, 2 and trailing empty line maps to 3.
    let mut blanks = Paragraph::new(Wrap::Words);
    blanks.push("\n\n\n", TextStyle::sans(16.0, palette::TEXT));
    blanks.layout(&mut ts, 200.0, 1.0);
    assert_eq!(blanks.lines().len(), 3);
    for (i, line) in blanks.lines().iter().enumerate() {
        let mid_y = line.top as f32 + line.height as f32 * 0.5;
        assert_eq!(blanks.hit_test(10.0, mid_y), i);
    }
    let after_y = blanks.height_px() as f32 + 10.0;
    assert_eq!(blanks.hit_test(10.0, after_y), 3);
}

#[test]
fn cyrillic_combining_zwj_emoji_and_bidi_hit_test_grid() {
    let mut ts = deterministic_text_system();
    let samples = [
        ("cyrillic_combining", "е\u{0308}жик"),
        ("zwj_emoji", "👨\u{200D}👩\u{200D}👧\u{200D}👦🚀"),
        ("bidi_mixed", "Hello مرحبا Привет שלום"),
        (
            "combined_multiline",
            "е\u{0308}жик\n\n👨\u{200D}👩\u{200D}👧\u{200D}👦🚀\nHello مرحبا Привет שלום\n",
        ),
    ];

    for (name, text) in samples {
        for wrap in [Wrap::Words, Wrap::Chars] {
            for width in [40.0f32, 120.0, 400.0] {
                for scale in [1.0f32, 1.333] {
                    let mut para = Paragraph::new(wrap);
                    para.push(text, TextStyle::sans(16.0, palette::TEXT));
                    para.layout(&mut ts, width, scale);

                    let max_w = para.max_line_width_px().max(width * scale);
                    let max_h = para.height_px() as f32;

                    for yi in 0..=20 {
                        let y = -20.0 + (max_h + 60.0) * (yi as f32 / 20.0);
                        for xi in 0..=24 {
                            let x = -40.0 + (max_w + 80.0) * (xi as f32 / 24.0);
                            let idx = para.hit_test(x, y);
                            assert_valid_boundary(
                                text,
                                idx,
                                &format!("{name}/{wrap:?}/w={width}/s={scale} ({x:.1},{y:.1})"),
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn degenerate_text_widths_and_non_finite_coordinates_never_panic() {
    let mut ts = deterministic_text_system();
    let texts = [
        "",
        "\n",
        "первая\n\nтретья\n",
        "е\u{0308}жик 👨\u{200D}👩\u{200D}👧\u{200D}👦🚀",
    ];
    let widths = [
        0.0f32,
        -1.0,
        1.0,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
    ];
    let coords = [
        0.0f32,
        -1.0,
        100.0,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
    ];

    for text in texts {
        for wrap in [Wrap::Words, Wrap::Chars] {
            for max_width in widths {
                let mut para = Paragraph::new(wrap);
                para.push(text, TextStyle::sans(15.0, palette::TEXT));
                para.layout(&mut ts, max_width, 1.0);

                for &y in &coords {
                    for &x in &coords {
                        let idx = para.hit_test(x, y);
                        assert_valid_boundary(
                            text,
                            idx,
                            &format!("text={text:?} w={max_width} ({x},{y})"),
                        );
                        if text.is_empty() {
                            assert_eq!(idx, 0);
                        }
                    }
                }
            }
        }
    }
}
