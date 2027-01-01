//! Stage 1 tests for `rudis-text`: `Paragraph::hit_test`,
//! `SystemFallbackFonts`, `BitmapEmojiRaster`, emoji manifest cross-validation,
//! and the 12 new `rriter` stroke icons.

use std::path::PathBuf;

use rudis_draw::{TextureIds, palette};
use rudis_proto::is_single_emoji_cluster;
use rudis_text::emoji::cluster_len;
use rudis_text::{
    BitmapEmojiRaster, EmojiRaster, FallbackFonts, Icon, Paragraph, SystemFallbackFonts, TextStyle,
    TextSystem, Wrap, rasterize,
};

const MANIFEST: &str = include_str!("../../assets/emoji/manifest.txt");

#[test]
fn hit_test_multiline_wrap_cyrillic_and_clamping() {
    let mut ts = TextSystem::without_fallback();
    let style = TextStyle::sans(16.0, palette::TEXT);
    let text = "Привет мир, это проверка переноса строк и кириллицы\nВторая строка";
    let mut para = Paragraph::new(Wrap::Words);
    para.push(text, style);
    para.layout(&mut ts, 140.0, 1.0);

    assert!(
        para.lines().len() >= 3,
        "expected wrapped multiline paragraph, got {} lines",
        para.lines().len()
    );

    // Clamping left of start and above top -> 0.
    assert_eq!(para.hit_test(-100.0, -50.0), 0);
    assert_eq!(para.hit_test(0.0, 0.0), 0);
    assert_eq!(para.hit_test(f32::NAN, f32::NAN), 0);

    // Clamping right of end and below bottom -> full text length.
    assert_eq!(para.hit_test(10_000.0, 10_000.0), text.len());
    assert_eq!(para.hit_test(f32::INFINITY, f32::INFINITY), text.len());

    // Sample points across every line: every returned byte index must be a
    // valid UTF-8 boundary and monotonically non-decreasing along each line.
    for line in para.lines() {
        let mid_y = line.top as f32 + line.height as f32 * 0.5;
        let line_start = para.hit_test(-25.0, mid_y);
        let line_end = para.hit_test(10_000.0, mid_y);
        assert!(text.is_char_boundary(line_start));
        assert!(text.is_char_boundary(line_end));
        assert!(line_start <= line_end);

        let mut prev = line_start;
        for step in 0..=20 {
            let x = (line.width + 20.0) * (step as f32 / 20.0);
            let idx = para.hit_test(x, mid_y);
            assert!(
                text.is_char_boundary(idx),
                "non-boundary byte index {idx} at ({x}, {mid_y})"
            );
            assert!(idx >= prev, "hit_test went backwards: {idx} < {prev}");
            prev = idx;
        }
        assert_eq!(prev, line_end);
    }

    // Clicking past the right edge of the line ending with '\n' lands before '\n'.
    let newline_byte = text.find('\n').expect("newline present");
    let last_line = para.lines().last().expect("last line");
    let prev_line = &para.lines()[para.lines().len() - 2];
    let prev_y = prev_line.top as f32 + prev_line.height as f32 * 0.5;
    let last_y = last_line.top as f32 + last_line.height as f32 * 0.5;
    assert_eq!(para.hit_test(10_000.0, prev_y), newline_byte);
    assert_eq!(para.hit_test(-10.0, last_y), newline_byte + 1);
}

#[test]
fn system_fallback_loads_or_degrades_cleanly() {
    // Deterministic headless mode: always empty, never panics.
    let mut headless = SystemFallbackFonts::headless();
    assert_eq!(headless.len(), 0);
    assert!(headless.is_empty());
    assert!(headless.load(0).is_none());

    // Explicit missing path degrades cleanly to None.
    let mut missing =
        SystemFallbackFonts::from_paths([PathBuf::from("/nonexistent/rudis/font.ttf")]);
    assert_eq!(missing.len(), 1);
    assert!(missing.load(0).is_none());
    assert!(missing.load(99).is_none());

    // OS discovery either loads valid font data or degrades cleanly when none exist.
    let mut sys = SystemFallbackFonts::new();
    for idx in 0..sys.len() {
        if let Some(font) = sys.load(idx) {
            assert!(!font.bytes().is_empty());
        }
    }
    assert!(sys.load(sys.len()).is_none());
}

#[test]
fn bitmap_emoji_raster_renders_all_vendored_sprites() {
    let mut raster = BitmapEmojiRaster::bundled_only();
    let mut count = 0usize;

    for raw_line in MANIFEST.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let cluster = line.split_whitespace().next().expect("cluster token");
        assert!(raster.has_bundled(cluster), "missing bundled {cluster:?}");

        // Native 32px cell.
        let bmp32 = raster
            .raster(cluster, 32)
            .unwrap_or_else(|| panic!("failed to rasterize {cluster:?} at 32px"));
        assert_eq!((bmp32.w, bmp32.h), (32, 32));
        assert_eq!(bmp32.rgba_premul.len(), 32 * 32 * 4);
        assert!(
            bmp32
                .rgba_premul
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] > 0),
            "transparent 32px sprite for {cluster:?}"
        );

        // Resized 20px cell.
        let bmp20 = raster
            .raster(cluster, 20)
            .unwrap_or_else(|| panic!("failed to rasterize {cluster:?} at 20px"));
        assert_eq!((bmp20.w, bmp20.h), (20, 20));
        assert_eq!(bmp20.rgba_premul.len(), 20 * 20 * 4);
        assert!(
            bmp20
                .rgba_premul
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] > 0),
            "transparent 20px sprite for {cluster:?}"
        );

        count += 1;
    }

    assert!(count >= 64, "expected at least 64 sprites, got {count}");

    // Negative cases degrade cleanly without panicking.
    assert!(raster.raster("", 32).is_none());
    assert!(raster.raster("😀", 0).is_none());
    assert!(raster.raster("not-an-emoji", 32).is_none());

    // System fallback mode also degrades cleanly on non-emoji input.
    let mut with_sys = BitmapEmojiRaster::new();
    assert!(with_sys.raster("", 32).is_none());
    assert!(with_sys.raster("😀", 32).is_some());

    // Non-bundled emoji exercises the system swash fallback path; on hosts
    // without a system color emoji font it degrades cleanly to None, and when
    // present it must produce a valid non-empty premultiplied RGBA bitmap.
    let non_bundled = "🦄";
    assert!(!with_sys.has_bundled(non_bundled));
    assert!(raster.raster(non_bundled, 32).is_none());
    if let Some(bmp) = with_sys.raster(non_bundled, 32) {
        assert!(bmp.w > 0 && bmp.h > 0);
        assert_eq!(
            bmp.rgba_premul.len(),
            (bmp.w as usize) * (bmp.h as usize) * 4
        );
        assert!(
            bmp.rgba_premul
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] > 0),
            "transparent system fallback bitmap for {non_bundled:?}"
        );
    }
}

#[test]
fn all_picker_emoji_pass_proto_and_text_cluster_validators() {
    let mut count = 0usize;
    for (line_idx, raw_line) in MANIFEST.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let cluster = line.split_whitespace().next().expect("cluster token");
        assert!(
            is_single_emoji_cluster(cluster),
            "line {}: {:?} failed rudis_proto::is_single_emoji_cluster",
            line_idx + 1,
            cluster
        );
        assert_eq!(
            cluster_len(cluster),
            Some(cluster.len()),
            "line {}: {:?} failed rudis_text::emoji::cluster_len",
            line_idx + 1,
            cluster
        );
        count += 1;
    }
    assert!(
        count >= 64,
        "expected at least 64 picker emojis in manifest, got {count}"
    );
}

#[test]
fn new_rriter_icons_rasterize_non_empty() {
    let new_icons = [
        Icon::Phone,
        Icon::PhoneOff,
        Icon::Headphones,
        Icon::HeadphonesOff,
        Icon::MicOff,
        Icon::VideoOff,
        Icon::Users,
        Icon::Volume,
        Icon::Smile,
        Icon::Edit,
        Icon::Reply,
        Icon::Refresh,
    ];

    for icon in new_icons {
        let r = rasterize(icon, 32);
        assert_eq!((r.width, r.height), (32, 32), "{}", icon.key());
        assert_eq!(r.mask.len(), 32 * 32, "{}", icon.key());
        assert!(
            r.mask.iter().any(|&a| a > 0),
            "icon {} rasterized empty",
            icon.key()
        );
    }
}

#[test]
fn hit_test_empty_paragraph_returns_zero() {
    let mut ts = TextSystem::without_fallback();
    let mut para = Paragraph::new(Wrap::Words);

    // Before layout.
    assert_eq!(para.hit_test(0.0, 0.0), 0);
    assert_eq!(para.hit_test(-10.0, -10.0), 0);
    assert_eq!(para.hit_test(500.0, 500.0), 0);
    assert_eq!(para.hit_test(f32::NAN, f32::INFINITY), 0);

    // After layout of empty paragraph.
    para.layout(&mut ts, 200.0, 1.0);
    assert_eq!(para.hit_test(0.0, 0.0), 0);
    assert_eq!(para.hit_test(100.0, 20.0), 0);
    assert_eq!(para.hit_test(-50.0, -50.0), 0);
}

#[test]
fn system_fallback_shapes_cyrillic_and_zwj_emoji_on_native_os() {
    let fallback = SystemFallbackFonts::new();
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    assert!(
        !fallback.is_empty(),
        "expected native OS fallback fonts to be discovered"
    );

    let mut ts = TextSystem::new(
        Box::new(fallback),
        Box::new(BitmapEmojiRaster::new()),
        TextureIds::new(),
    );
    let style = TextStyle::sans(16.0, palette::TEXT);
    let zwj = "👩\u{200D}💻";
    let unicorn = "🦄";
    let text = "Привет, мир! Ёж 👩\u{200D}💻 🦄";
    let mut para = Paragraph::new(Wrap::Words);
    para.push(text, style);
    para.layout(&mut ts, 600.0, 1.0);

    assert!(
        !para.lines().is_empty(),
        "expected at least one laid-out line"
    );
    assert!(
        para.max_line_width_px() > 0.0,
        "expected non-zero line width"
    );
    assert!(para.height_px() > 0, "expected non-zero paragraph height");
    assert!(
        !para.glyphs().is_empty(),
        "expected shaped glyphs for Cyrillic text"
    );

    // ZWJ emoji sequence must stay intact as one cluster rather than splitting
    // into individual codepoints.
    let zwj_start = text.find(zwj).expect("zwj present in text") as u32;
    let zwj_end = zwj_start + zwj.len() as u32;
    let zwj_clusters: Vec<_> = para
        .clusters()
        .iter()
        .filter(|c| c.bytes.start < zwj_end && c.bytes.end > zwj_start)
        .collect();
    assert_eq!(
        zwj_clusters.len(),
        1,
        "ZWJ emoji sequence must stay a single cluster, got: {zwj_clusters:?}"
    );
    assert_eq!(zwj_clusters[0].bytes, zwj_start..zwj_end);
    assert!(zwj_clusters[0].advance > 0.0);

    // Standalone non-bundled emoji must also remain a single cluster.
    let unicorn_start = text.find(unicorn).expect("unicorn present in text") as u32;
    let unicorn_end = unicorn_start + unicorn.len() as u32;
    let unicorn_clusters: Vec<_> = para
        .clusters()
        .iter()
        .filter(|c| c.bytes.start < unicorn_end && c.bytes.end > unicorn_start)
        .collect();
    assert_eq!(unicorn_clusters.len(), 1);
    assert_eq!(unicorn_clusters[0].bytes, unicorn_start..unicorn_end);
    assert!(unicorn_clusters[0].advance > 0.0);
}
