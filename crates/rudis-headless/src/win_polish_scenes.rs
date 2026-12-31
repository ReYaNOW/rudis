#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::path::PathBuf;

    use rudis_ui::{ElementState, KeyCode, Modifiers, MouseButtonKind, UiAction, UiInputEvent};

    use crate::{render_ui_scene_png, scene_auth_guest, scene_chat_filled};

    fn assert_valid_png(path: &std::path::Path, expected_w: u32, expected_h: u32) {
        let meta = std::fs::metadata(path).expect("PNG file metadata");
        assert!(
            meta.len() > 2_000,
            "{} unexpectedly small: {} bytes",
            path.display(),
            meta.len()
        );
        let file = std::fs::File::open(path).expect("open rendered PNG");
        let decoder = png::Decoder::new(std::io::BufReader::new(file));
        let reader = decoder.read_info().expect("decode PNG header");
        let info = reader.info();
        assert_eq!(info.width, expected_w, "{} width", path.display());
        assert_eq!(info.height, expected_h, "{} height", path.display());
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(info.bit_depth, png::BitDepth::Eight);
    }

    #[test]
    fn headless_render_win_polish_scenes() {
        let out_dir = PathBuf::from("/tmp/rudis-win-polish-png");
        std::fs::create_dir_all(&out_dir).expect("create /tmp/rudis-win-polish-png");

        // 1. auth_qhd.png (2560x1440, scale 1.333)
        let mut auth_qhd = scene_auth_guest();
        let auth_qhd_path = out_dir.join("auth_qhd.png");
        let rgba_qhd = render_ui_scene_png(&auth_qhd_path, 2560, 1440, 1.333, &mut auth_qhd)
            .expect("render auth_qhd.png");
        assert_eq!(rgba_qhd.len(), 2560 * 1440 * 4);
        assert_valid_png(&auth_qhd_path, 2560, 1440);

        // 2. auth_small_top.png (1000x520, scale 1.0) — low window before scroll
        let mut auth_small = scene_auth_guest();
        let mut snap = auth_small.snapshot().clone();
        snap.secret_store_warning = Some(
            "Системное хранилище секретов недоступно — сессия не сохранится после перезапуска"
                .to_string(),
        );
        auth_small.apply_snapshot(snap);
        let auth_small_top_path = out_dir.join("auth_small_top.png");
        let rgba_top = render_ui_scene_png(&auth_small_top_path, 1000, 520, 1.0, &mut auth_small)
            .expect("render auth_small_top.png");
        assert_eq!(rgba_top.len(), 1000 * 520 * 4);
        assert_valid_png(&auth_small_top_path, 1000, 520);

        // 3. auth_small_scrolled.png (1000x520, scale 1.0) — scrolled down to submit button + scrollbar
        let _ = auth_small.handle_event(UiInputEvent::Scroll {
            delta_x_dp: 0.0,
            delta_y_dp: 600.0,
            x_dp: 500.0,
            y_dp: 260.0,
        });
        assert!(
            auth_small.has_active_animations(),
            "auth scroll should start smooth animation"
        );
        auth_small.settle_animations();
        assert!(
            !auth_small.has_active_animations(),
            "settle_animations should finish auth scroll"
        );
        let auth_small_scrolled_path = out_dir.join("auth_small_scrolled.png");
        let rgba_scrolled =
            render_ui_scene_png(&auth_small_scrolled_path, 1000, 520, 1.0, &mut auth_small)
                .expect("render auth_small_scrolled.png");
        assert_eq!(rgba_scrolled.len(), 1000 * 520 * 4);
        assert_valid_png(&auth_small_scrolled_path, 1000, 520);
        assert_ne!(
            rgba_top, rgba_scrolled,
            "scrolling auth screen in a low window must visibly change pixels"
        );

        // 4. chat_dnd_overlay_qhd.png (2560x1440, scale 1.333) — main chat with FileDragHover overlay
        let mut chat_dnd = scene_chat_filled();
        let baseline_path = out_dir.join(".chat_baseline_tmp.png");
        let rgba_chat_base = render_ui_scene_png(&baseline_path, 2560, 1440, 1.333, &mut chat_dnd)
            .expect("render baseline chat");
        let _ = std::fs::remove_file(&baseline_path);

        let _ = chat_dnd.handle_event(UiInputEvent::FileDragHover {
            filename: Some("screenshot.png".to_string()),
        });
        let chat_dnd_path = out_dir.join("chat_dnd_overlay_qhd.png");
        let rgba_chat_dnd = render_ui_scene_png(&chat_dnd_path, 2560, 1440, 1.333, &mut chat_dnd)
            .expect("render chat_dnd_overlay_qhd.png");
        assert_eq!(rgba_chat_dnd.len(), 2560 * 1440 * 4);
        assert_valid_png(&chat_dnd_path, 2560, 1440);
        assert_ne!(
            rgba_chat_base, rgba_chat_dnd,
            "FileDragHover overlay must visibly change the chat frame"
        );

        // 5. chat_text_selection_qhd.png (2560x1440, scale 1.333) — mouse-selected message text
        let mut chat_sel = scene_chat_filled();
        let sel_base_path = out_dir.join(".chat_sel_base_tmp.png");
        let rgba_sel_base = render_ui_scene_png(&sel_base_path, 2560, 1440, 1.333, &mut chat_sel)
            .expect("render baseline chat for text selection");
        let _ = std::fs::remove_file(&sel_base_path);

        let target_block = chat_sel
            .chat_feed()
            .layout()
            .text_blocks
            .iter()
            .find(|b| b.text.contains("TURN/TLS"))
            .or_else(|| chat_sel.chat_feed().layout().text_blocks.first())
            .expect("rendered chat must expose at least one text block")
            .clone();
        let start_x = target_block.rect.x + 12.0;
        let end_x = (target_block.rect.x + 280.0).min(target_block.rect.right() - 4.0);
        let mid_y = target_block.rect.y + (target_block.rect.h * 0.25).clamp(4.0, 14.0);
        let _ = chat_sel.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: start_x,
            y_dp: mid_y,
            modifiers: Modifiers::default(),
        });
        let _ = chat_sel.handle_event(UiInputEvent::MouseMove {
            x_dp: end_x,
            y_dp: mid_y,
        });
        let _ = chat_sel.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Released,
            x_dp: end_x,
            y_dp: mid_y,
            modifiers: Modifiers::default(),
        });
        assert!(
            chat_sel
                .chat_feed()
                .text_selection
                .is_some_and(|sel| !sel.is_empty()),
            "dragging across a message text block should create a non-empty text selection"
        );
        let copy_actions = chat_sel.handle_event(UiInputEvent::KeyDown {
            key: KeyCode::C,
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            physical_key: None,
        });
        let copied = copy_actions.iter().find_map(|action| match action {
            UiAction::CopyToClipboard(text) => Some(text.as_str()),
            _ => None,
        });
        assert!(
            copied.is_some_and(|text| !text.trim().is_empty()),
            "Ctrl+C with active chat text selection must emit non-empty CopyToClipboard, got {copy_actions:?}"
        );
        let chat_sel_path = out_dir.join("chat_text_selection_qhd.png");
        let rgba_chat_sel = render_ui_scene_png(&chat_sel_path, 2560, 1440, 1.333, &mut chat_sel)
            .expect("render chat_text_selection_qhd.png");
        assert_eq!(rgba_chat_sel.len(), 2560 * 1440 * 4);
        assert_valid_png(&chat_sel_path, 2560, 1440);
        assert_ne!(
            rgba_sel_base, rgba_chat_sel,
            "chat text selection highlight must visibly change the chat frame"
        );

        // 6. live_search_qhd.png (2560x1440, scale 1.333) — live search modal without pressing Enter
        let mut live_search = scene_chat_filled();
        live_search.members_search_mut().open_search();
        let _ = live_search.handle_event(UiInputEvent::Text("TURN".to_string()));
        assert!(
            !live_search
                .members_search()
                .effective_search_results(live_search.snapshot(), "TURN")
                .is_empty(),
            "live search should immediately match loaded chat messages without pressing Enter"
        );
        assert_eq!(
            live_search
                .members_search()
                .search_empty_state_text(live_search.snapshot()),
            None,
            "live search with local matches must not show empty/not-found state"
        );
        assert!(
            !live_search.has_smooth_animations(),
            "search debounce must not engage smooth Poll animations"
        );
        assert!(
            live_search.next_animation_wake().is_some(),
            "search debounce should schedule a WaitUntil wake timer"
        );
        let live_search_path = out_dir.join("live_search_qhd.png");
        let rgba_live_search =
            render_ui_scene_png(&live_search_path, 2560, 1440, 1.333, &mut live_search)
                .expect("render live_search_qhd.png");
        assert_eq!(rgba_live_search.len(), 2560 * 1440 * 4);
        assert_valid_png(&live_search_path, 2560, 1440);
    }
}
