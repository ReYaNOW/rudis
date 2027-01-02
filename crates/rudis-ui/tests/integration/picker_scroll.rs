use std::collections::{BTreeMap, BTreeSet};

use rudis_core::ui_contract::{AppStateSnapshot, ClientSettingsView, CoreCommand};
use rudis_draw::{DrawCmd, DrawList, Quad, QuadKind, Rect, TextureIds};
use rudis_proto::GifItemDto;
use rudis_text::{BitmapEmojiRaster, EmptyFallback, TextSystem};
use rudis_ui::gif_emoji_picker::{PickerEventCtx, PickerRenderCtx};
use rudis_ui::{
    EmojiPickerTarget, GifEmojiPickerState, PickerTab, UiInputEvent, Viewport, round_px,
};

fn make_text_system() -> TextSystem {
    TextSystem::new(
        Box::new(EmptyFallback),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    )
}

/// Extracts quads drawn inside the picker's scrollable viewport clip.
fn scroll_viewport_quads(list: &DrawList, vp_rect: Rect, scale: f32) -> Vec<&Quad> {
    let vp_y = round_px(vp_rect.y, scale) as i32;
    let vp_h = round_px(vp_rect.h, scale) as i32;
    let mut in_vp_clip = false;
    let mut out = Vec::new();
    for cmd in list.cmds() {
        match cmd {
            DrawCmd::Clip(Some(c)) => {
                in_vp_clip = (c.y - vp_y).abs() <= 1 && (c.h - vp_h).abs() <= 1;
            }
            DrawCmd::Clip(None) => {
                in_vp_clip = false;
            }
            DrawCmd::Quads { start, end } if in_vp_clip => {
                out.extend(&list.quads()[*start as usize..*end as usize]);
            }
            _ => {}
        }
    }
    out
}

/// Groups visible emoji `QuadKind::Image` quads by integer screen Y, returning `y -> max_bottom`.
fn visible_emoji_rows(quads: &[&Quad]) -> BTreeMap<i32, i32> {
    let mut rows = BTreeMap::new();
    for q in quads {
        if q.kind() == QuadKind::Image {
            let y = q.rect[1].round() as i32;
            let bottom = (q.rect[1] + q.rect[3]).round() as i32;
            rows.entry(y)
                .and_modify(|b: &mut i32| *b = (*b).max(bottom))
                .or_insert(bottom);
        }
    }
    rows
}

/// Clusters visible header `QuadKind::Glyph` quads into horizontal lines `(min_y, max_bottom)`.
fn visible_header_bands(quads: &[&Quad], band_tol_px: i32) -> Vec<(i32, i32)> {
    let mut ys: Vec<(i32, i32)> = quads
        .iter()
        .filter(|q| q.kind() == QuadKind::Glyph)
        .map(|q| {
            (
                q.rect[1].round() as i32,
                (q.rect[1] + q.rect[3]).round() as i32,
            )
        })
        .collect();
    ys.sort_by_key(|&(y, _)| y);

    let mut bands: Vec<(i32, i32)> = Vec::new();
    for (y, bottom) in ys {
        if let Some(last) = bands.last_mut()
            && y - last.0 <= band_tol_px
        {
            last.1 = last.1.max(bottom);
            continue;
        }
        bands.push((y, bottom));
    }
    bands
}

#[test]
fn emoji_picker_bottom_scroll_has_no_jitter() {
    for scale in [1.333_f32, 1.25_f32] {
        let vp = Viewport::new(2560, 1440, scale);
        let anchor = Rect::new(1000.0, 900.0, 34.0, 34.0);
        let snap = AppStateSnapshot {
            settings: ClientSettingsView {
                recent_emojis: vec![
                    "😀".to_string(),
                    "👍".to_string(),
                    "🔥".to_string(),
                    "❤️".to_string(),
                    "🚀".to_string(),
                    "🎉".to_string(),
                ],
                ..ClientSettingsView::default()
            },
            ..AppStateSnapshot::default()
        };

        let mut picker = GifEmojiPickerState::new();
        let _ = picker.prepare_open(PickerTab::Emojis, Some(&snap));

        let mut ts = make_text_system();
        let mut list = DrawList::new();
        let mut picker_rect = None;
        let mut emoji_cells = Vec::new();

        // Initial render populates scroll bounds and viewport hit rect.
        list.begin(vp.width_px, vp.height_px, vp.scale, None);
        ts.begin_frame(&mut list);
        picker.render(
            &mut list,
            &mut ts,
            PickerRenderCtx {
                snapshot: &snap,
                target: EmojiPickerTarget::Composer,
                anchor,
                viewport: vp,
            },
            &mut picker_rect,
            &mut emoji_cells,
        );

        let scroll_vp = picker.layout.scroll_viewport_rect;
        let vp_top_px = round_px(scroll_vp.y, scale) as i32;
        let vp_bottom_px = round_px(scroll_vp.bottom(), scale) as i32;
        let header_h_px = round_px(18.0, scale) as i32;
        let cell_h_px = round_px(36.0, scale) as i32;
        let gap_px = round_px(4.0, scale) as i32;

        // Dispatch a single wheel notch that reaches the very bottom of the emoji grid.
        let mut actions = Vec::new();
        let _ = picker.handle_event(
            &UiInputEvent::Scroll {
                delta_x_dp: 0.0,
                delta_y_dp: 104.0,
                x_dp: scroll_vp.x + scroll_vp.w * 0.5,
                y_dp: scroll_vp.y + scroll_vp.h * 0.5,
            },
            PickerEventCtx {
                target: EmojiPickerTarget::Composer,
                snapshot: &snap,
                reply_to: None,
                gif_btn_rect: Rect::default(),
                emoji_btn_rect: anchor,
                emoji_cells: &emoji_cells,
                scale,
            },
            &mut ts,
            &mut actions,
        );

        let mut prev_off_px = picker.emoji_scroll.offset_px(scale) as i32;
        let initial_quads = scroll_viewport_quads(&list, scroll_vp, scale);
        let mut prev_emoji_rows = visible_emoji_rows(&initial_quads);
        let mut prev_header_bands = visible_header_bands(&initial_quads, header_h_px);
        assert!(
            !prev_emoji_rows.is_empty(),
            "expected visible emoji Image quads at scale={scale}"
        );
        assert!(
            !prev_header_bands.is_empty(),
            "expected visible section header Glyph quads at scale={scale}"
        );

        let mut all_content_emoji_ys: BTreeSet<i32> =
            prev_emoji_rows.keys().map(|&y| y + prev_off_px).collect();
        let mut frames_with_delta = 0usize;

        for _ in 0..2000 {
            let ticked = picker.tick_animations(1.0 / 240.0);
            list.begin(vp.width_px, vp.height_px, vp.scale, None);
            ts.begin_frame(&mut list);
            picker.render(
                &mut list,
                &mut ts,
                PickerRenderCtx {
                    snapshot: &snap,
                    target: EmojiPickerTarget::Composer,
                    anchor,
                    viewport: vp,
                },
                &mut picker_rect,
                &mut emoji_cells,
            );

            let cur_off_px = picker.emoji_scroll.offset_px(scale) as i32;
            let d_off = cur_off_px - prev_off_px;
            let quads = scroll_viewport_quads(&list, scroll_vp, scale);
            let cur_emoji_rows = visible_emoji_rows(&quads);
            let cur_header_bands = visible_header_bands(&quads, header_h_px);

            if d_off != 0 {
                frames_with_delta += 1;
            }

            // Every emoji row that remains strictly inside the viewport must shift by exact -d_off px.
            for (&prev_y, &prev_bottom) in &prev_emoji_rows {
                let expected_y = prev_y - d_off;
                let expected_bottom = prev_bottom - d_off;
                if expected_y >= vp_top_px + 2 && expected_bottom <= vp_bottom_px - 2 {
                    assert!(
                        cur_emoji_rows.contains_key(&expected_y),
                        "emoji row jitter at scale={scale}, off={prev_off_px}->{cur_off_px} (d_off={d_off}): \
                         expected y={expected_y} in {cur_emoji_rows:?}"
                    );
                }
            }

            // Every section header band strictly inside the viewport must shift by exact -d_off px.
            for &(prev_min_y, prev_max_bottom) in &prev_header_bands {
                let expected_y = prev_min_y - d_off;
                let expected_bottom = prev_max_bottom - d_off;
                if expected_y >= vp_top_px + 2 && expected_bottom <= vp_bottom_px - 2 {
                    assert!(
                        cur_header_bands.iter().any(|&(y, _)| y == expected_y),
                        "header jitter at scale={scale}, off={prev_off_px}->{cur_off_px} (d_off={d_off}): \
                         expected header y={expected_y} in {cur_header_bands:?}"
                    );
                }
            }

            // Record content-space Y for all strictly visible emoji rows to check cross-section spacing.
            for (&y, &bottom) in &cur_emoji_rows {
                if y >= vp_top_px + 2 && bottom <= vp_bottom_px - 2 {
                    all_content_emoji_ys.insert(y + cur_off_px);
                }
            }

            prev_off_px = cur_off_px;
            prev_emoji_rows = cur_emoji_rows;
            prev_header_bands = cur_header_bands;

            if !ticked && !picker.emoji_scroll.is_animating() {
                break;
            }
        }

        assert!(
            !picker.emoji_scroll.is_animating(),
            "emoji scroll should settle within 2000 frames at scale={scale}"
        );
        assert!(
            frames_with_delta >= 20,
            "expected multi-frame smooth scroll animation at scale={scale}, got {frames_with_delta}"
        );

        // 5 sections with 1 + 4 + 1 + 1 + 2 = 9 total emoji rows; zero drifted/duplicate Y positions.
        let content_ys: Vec<i32> = all_content_emoji_ys.into_iter().collect();
        assert_eq!(
            content_ys.len(),
            9,
            "expected exactly 9 invariant emoji row positions across scroll at scale={scale}, got {content_ys:?}"
        );
        let section_step_px = cell_h_px + gap_px + header_h_px;
        let expected_diffs = [
            section_step_px, // Recent -> Smiles
            cell_h_px,       // Smiles row 0 -> 1
            cell_h_px,       // Smiles row 1 -> 2
            cell_h_px,       // Smiles row 2 -> 3
            section_step_px, // Smiles -> Gestures
            section_step_px, // Gestures -> Hearts
            section_step_px, // Hearts -> Symbols
            cell_h_px,       // Symbols row 0 -> 1
        ];
        let actual_diffs: Vec<i32> = content_ys.windows(2).map(|w| w[1] - w[0]).collect();
        assert_eq!(
            actual_diffs, expected_diffs,
            "row-to-row spacing across sections must stay exact at scale={scale}"
        );
    }
}

#[test]
fn gif_picker_reopen_retries_when_not_configured() {
    let snap = AppStateSnapshot {
        gif_configured: false,
        gif_categories_loaded: true,
        ..AppStateSnapshot::default()
    };

    let mut picker = GifEmojiPickerState::new();
    let cmds = picker.prepare_open(PickerTab::Gifs, Some(&snap));

    assert!(
        cmds.iter()
            .any(|c| matches!(c, CoreCommand::LoadGifTrending)),
        "prepare_open must retry LoadGifTrending when gif_configured == false, got {cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, CoreCommand::LoadGifCategories)),
        "prepare_open must retry LoadGifCategories when gif_configured == false, got {cmds:?}"
    );
}

#[test]
fn gif_picker_infinite_scroll_requests_next_page_once() {
    let scale = 1.333_f32;
    let vp = Viewport::new(2560, 1440, scale);
    let anchor = Rect::new(1000.0, 900.0, 34.0, 34.0);

    let snap = AppStateSnapshot {
        gif_configured: true,
        gif_has_next: true,
        gif_next_page: 2,
        gif_loading: false,
        gif_loading_more: false,
        gif_items: (0..12)
            .map(|i| GifItemDto {
                id: format!("gif-{i}"),
                title: format!("GIF {i}"),
                gif_url: format!("https://media.klipy.example/gif-{i}.gif"),
                preview_url: format!("https://media.klipy.example/gif-{i}-preview.gif"),
                width: 320,
                height: 240,
            })
            .collect(),
        ..AppStateSnapshot::default()
    };

    let mut picker = GifEmojiPickerState::new();
    let _ = picker.prepare_open(PickerTab::Gifs, Some(&snap));

    let mut ts = make_text_system();
    let mut list = DrawList::new();
    let mut picker_rect = None;
    let mut emoji_cells = Vec::new();

    // First render at top of scroll (offset = 0) should not trigger LoadMoreGifs yet.
    list.begin(vp.width_px, vp.height_px, vp.scale, None);
    ts.begin_frame(&mut list);
    picker.render(
        &mut list,
        &mut ts,
        PickerRenderCtx {
            snapshot: &snap,
            target: EmojiPickerTarget::Composer,
            anchor,
            viewport: vp,
        },
        &mut picker_rect,
        &mut emoji_cells,
    );
    let top_cmds = picker.drain_pending_commands();
    assert!(
        !top_cmds
            .iter()
            .any(|c| matches!(c, CoreCommand::LoadMoreGifs)),
        "should not request LoadMoreGifs while at top of a 6-row grid"
    );

    // Scroll to the bottom and render multiple frames.
    let max_scroll = picker.gif_scroll.max_scroll_dp();
    assert!(max_scroll > 250.0, "expected scrollable GIF grid");
    picker.gif_scroll.set_offset_dp(max_scroll, scale);

    let mut load_more_count = 0usize;
    for _ in 0..3 {
        list.begin(vp.width_px, vp.height_px, vp.scale, None);
        ts.begin_frame(&mut list);
        picker.render(
            &mut list,
            &mut ts,
            PickerRenderCtx {
                snapshot: &snap,
                target: EmojiPickerTarget::Composer,
                anchor,
                viewport: vp,
            },
            &mut picker_rect,
            &mut emoji_cells,
        );
        let cmds = picker.drain_pending_commands();
        load_more_count += cmds
            .iter()
            .filter(|c| matches!(c, CoreCommand::LoadMoreGifs))
            .count();
    }

    assert_eq!(
        load_more_count, 1,
        "scrolling near bottom must request LoadMoreGifs exactly once for next_page=2"
    );
}
