//! Icon parser and rasterizer tests.

use rudis_draw::{DrawList, QuadKind, Rect, palette};
use rudis_text::icons::parse::{self, ParseError};
use rudis_text::{Icon, IconRasterizer, TextSystem};

#[test]
fn bundled_icon_table_parses_cleanly() {
    let source = include_str!("../../src/icons/icons.txt");
    let defs = parse::icons_table(source).expect("icons.txt parses");
    assert_eq!(defs.len(), Icon::ALL.len());
    for (def, icon) in defs.iter().zip(Icon::ALL) {
        assert_eq!(def.key, icon.key());
    }
}

#[test]
fn unknown_svg_element_fails_build() {
    let source = "const P = {\n  a: '<polygon points=\"1 1\"/>',\n};";
    assert_eq!(
        parse::generate(source),
        Err(ParseError::UnknownElement("polygon".into()))
    );
}

#[test]
fn key_without_path_fails_build() {
    let source = "const P = {\n  a: '',\n};";
    assert_eq!(parse::generate(source), Err(ParseError::NoPath("a".into())));
}

#[test]
fn broken_icons_table_is_an_error() {
    assert_eq!(
        parse::generate("const Q = {};"),
        Err(ParseError::MissingObject)
    );
    assert_eq!(
        parse::generate("const P = {\n  a: '<path d=\"M0 0\"/>',\n"),
        Err(ParseError::UnterminatedObject)
    );
    assert!(parse::generate("const P = {\n  broken line,\n};").is_err());
    assert!(parse::generate("const P = {\n  a: '<circle cx=\"1\" cy=\"2\"/>',\n};").is_err());
}

#[test]
fn icon_parser_rejects_unknown_attributes() {
    assert_eq!(
        parse::generate(
            "const P = {\n  a: '<path d=\"M12 5v14\" transform=\"translate(1 1)\"/>',\n};"
        ),
        Err(ParseError::UnknownAttribute {
            element: "path".into(),
            attr: "transform".into(),
        })
    );
    for attr in ["stroke-width=\"2\"", "fill=\"red\"", "fill-opacity=\"0.5\""] {
        let source = format!("const P = {{\n  a: '<path d=\"M12 5v14\" {attr}/>',\n}};");
        assert!(parse::generate(&source).is_err(), "{attr}");
    }
}

#[test]
fn icon_parser_rejects_bad_path_data() {
    for d in ["", "hello world"] {
        let source = format!("const P = {{\n  a: '<path d=\"{d}\"/>',\n}};");
        assert_eq!(
            parse::generate(&source),
            Err(ParseError::BadPath {
                element: "path".into(),
                value: d.into(),
            }),
            "d={d}"
        );
    }
}

#[test]
fn icon_parser_rejects_text_and_comments() {
    for svg in [
        "<path d=\"M12 5v14\"/><!-- note -->",
        "text <path d=\"M12 5v14\"/>",
        "<path d=\"M12 5v14\"/> text",
        "</path>",
    ] {
        let source = format!("const P = {{\n  a: '{svg}',\n}};");
        assert!(parse::generate(&source).is_err(), "{svg}");
    }
}

#[test]
fn icon_parser_rejects_bad_geometry() {
    for r in ["-3", "0", "NaN", "inf"] {
        let source = format!("const P = {{\n  a: '<circle cx=\"12\" cy=\"12\" r=\"{r}\"/>',\n}};");
        assert!(parse::generate(&source).is_err(), "r={r}");
    }
    for d in [
        "cx=\"NaN\" cy=\"12\" r=\"3\"",
        "cx=\"12\" cy=\"12\" r=\"-2.5\"",
    ] {
        let source = format!("const P = {{\n  a: '<circle {d}/>',\n}};");
        assert!(parse::generate(&source).is_err(), "{d}");
    }
}

#[test]
fn draw_icon_uploads_once_and_emits_glyph_quad() {
    let mut ts = TextSystem::without_fallback();
    let mut icons = IconRasterizer::new(2.0);
    let mut list = DrawList::new();
    list.begin(200, 200, 2.0, None);
    ts.begin_frame(&mut list);

    ts.draw_icon(
        &mut list,
        &mut icons,
        Icon::Mic,
        Rect::new(10.0, 10.0, 20.0, 20.0),
        palette::TEXT,
    );
    assert_eq!(list.uploads().len(), 1);
    assert_eq!(list.quads().len(), 1);
    assert_eq!(list.quads()[0].kind(), QuadKind::Glyph);

    // Second draw reuses both the raster cache and the atlas entry.
    ts.draw_icon(
        &mut list,
        &mut icons,
        Icon::Mic,
        Rect::new(40.0, 10.0, 20.0, 20.0),
        palette::ACCENT,
    );
    assert_eq!(list.uploads().len(), 1);
    assert_eq!(list.quads().len(), 2);
    assert_eq!(icons.rasterizations(), 1);
}
