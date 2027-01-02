use std::collections::HashSet;
use std::io::Cursor;

use rudis_text::emoji::cluster_len;

const MANIFEST: &str = include_str!("../../assets/emoji/manifest.txt");
const ATLAS_PNG: &[u8] = include_bytes!("../../assets/emoji/atlas.png");
const CELL_PX: u32 = 32;

#[test]
fn emoji_manifest_clusters_match_rudis_text() {
    let mut decoder = png::Decoder::new(Cursor::new(ATLAS_PNG));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().expect("atlas.png must be valid PNG");
    let mut buf = vec![0u8; reader.output_buffer_size().expect("output buffer size")];
    let info = reader.next_frame(&mut buf).expect("decode atlas.png frame");
    assert_eq!(info.color_type, png::ColorType::Rgba);
    let atlas_w = info.width;
    let atlas_h = info.height;
    assert!(atlas_w >= CELL_PX && atlas_h >= CELL_PX);

    let mut seen_clusters = HashSet::new();
    let mut seen_cells = HashSet::new();
    let mut count = 0usize;

    for (line_idx, raw_line) in MANIFEST.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let cluster = parts
            .next()
            .unwrap_or_else(|| panic!("line {}: missing cluster", line_idx + 1));
        let col: u32 = parts
            .next()
            .unwrap_or_else(|| panic!("line {}: missing col", line_idx + 1))
            .parse()
            .unwrap_or_else(|e| panic!("line {}: invalid col: {e}", line_idx + 1));
        let row: u32 = parts
            .next()
            .unwrap_or_else(|| panic!("line {}: missing row", line_idx + 1))
            .parse()
            .unwrap_or_else(|e| panic!("line {}: invalid row: {e}", line_idx + 1));
        assert!(
            parts.next().is_none(),
            "line {}: unexpected extra tokens",
            line_idx + 1
        );

        assert_eq!(
            cluster_len(cluster),
            Some(cluster.len()),
            "line {}: cluster {:?} failed rudis_text::emoji::cluster_len",
            line_idx + 1,
            cluster
        );
        assert!(
            seen_clusters.insert(cluster),
            "line {}: duplicate cluster {:?}",
            line_idx + 1,
            cluster
        );
        assert!(
            seen_cells.insert((col, row)),
            "line {}: duplicate cell ({col}, {row})",
            line_idx + 1
        );

        let x0 = col * CELL_PX;
        let y0 = row * CELL_PX;
        assert!(
            x0 + CELL_PX <= atlas_w && y0 + CELL_PX <= atlas_h,
            "line {}: cell ({col}, {row}) out of bounds for {atlas_w}x{atlas_h}",
            line_idx + 1
        );

        let mut non_empty = false;
        for y in y0..(y0 + CELL_PX) {
            for x in x0..(x0 + CELL_PX) {
                let off = ((y * atlas_w + x) as usize) * 4;
                if buf[off + 3] > 0 {
                    non_empty = true;
                    break;
                }
            }
            if non_empty {
                break;
            }
        }
        assert!(
            non_empty,
            "line {}: cell ({col}, {row}) for {:?} is completely transparent",
            line_idx + 1,
            cluster
        );

        count += 1;
    }

    assert!(
        count >= 64,
        "expected at least 64 vendored emojis, got {count}"
    );
}
