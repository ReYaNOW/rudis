//! Vendored 64-emoji catalog, Russian/English search helpers, recently-used
//! list management, and categorized emoji grid rendering for the picker.

use rudis_core::ui_contract::AppStateSnapshot;
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_text::{Paragraph, TextStyle, TextSystem, Wrap};

use crate::chat_overlays::VENDORED_EMOJIS;
use crate::widgets::{ScrollArea, round_px};

/// Maximum number of recently used emojis retained in `ClientSettingsView::recent_emojis`.
pub const RECENT_EMOJIS_MAX: usize = 24;

/// Logical category for the 64 vendored emojis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmojiCategory {
    Smiles,
    Gestures,
    Hearts,
    Symbols,
}

impl EmojiCategory {
    pub const ALL: [EmojiCategory; 4] = [
        EmojiCategory::Smiles,
        EmojiCategory::Gestures,
        EmojiCategory::Hearts,
        EmojiCategory::Symbols,
    ];

    pub const fn title(self) -> &'static str {
        match self {
            EmojiCategory::Smiles => "Смайлы",
            EmojiCategory::Gestures => "Жесты",
            EmojiCategory::Hearts => "Сердца",
            EmojiCategory::Symbols => "Праздник и символы",
        }
    }
}

/// Metadata entry for one vendored emoji supporting Russian and English search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmojiMeta {
    pub emoji: &'static str,
    pub category: EmojiCategory,
    pub ru_tags: &'static str,
    pub en_tags: &'static str,
}

/// Complete 64-emoji catalog matching [`VENDORED_EMOJIS`].
pub const EMOJI_CATALOG: [EmojiMeta; 64] = [
    // Smiles (32)
    EmojiMeta {
        emoji: "😀",
        category: EmojiCategory::Smiles,
        ru_tags: "улыбка радость смайл привет",
        en_tags: "grinning smile happy",
    },
    EmojiMeta {
        emoji: "😃",
        category: EmojiCategory::Smiles,
        ru_tags: "улыбка весело радость смех",
        en_tags: "smiley happy joy",
    },
    EmojiMeta {
        emoji: "😄",
        category: EmojiCategory::Smiles,
        ru_tags: "смех улыбка радостно счастлив",
        en_tags: "smile grin laugh happy",
    },
    EmojiMeta {
        emoji: "😁",
        category: EmojiCategory::Smiles,
        ru_tags: "зубы ухмылка улыбка радость",
        en_tags: "grin beaming teeth",
    },
    EmojiMeta {
        emoji: "😅",
        category: EmojiCategory::Smiles,
        ru_tags: "пот неловко фух смех",
        en_tags: "sweat smile phew nervous",
    },
    EmojiMeta {
        emoji: "😂",
        category: EmojiCategory::Smiles,
        ru_tags: "смех слезы ржач хаха лол",
        en_tags: "joy tears laugh lol",
    },
    EmojiMeta {
        emoji: "🤣",
        category: EmojiCategory::Smiles,
        ru_tags: "ржач смех катаюсь хаха рофл",
        en_tags: "rofl laugh rolling floor",
    },
    EmojiMeta {
        emoji: "😊",
        category: EmojiCategory::Smiles,
        ru_tags: "стесняюсь улыбка тепло мило",
        en_tags: "blush warm smile cute",
    },
    EmojiMeta {
        emoji: "🙂",
        category: EmojiCategory::Smiles,
        ru_tags: "легкая улыбка ок норм",
        en_tags: "slightly smiling ok fine",
    },
    EmojiMeta {
        emoji: "😉",
        category: EmojiCategory::Smiles,
        ru_tags: "подмигивание намек хитро",
        en_tags: "wink hint playful",
    },
    EmojiMeta {
        emoji: "😍",
        category: EmojiCategory::Smiles,
        ru_tags: "влюблен сердечки восторг обожаю",
        en_tags: "heart eyes love adore",
    },
    EmojiMeta {
        emoji: "🥰",
        category: EmojiCategory::Smiles,
        ru_tags: "любовь мило сердечки нежность",
        en_tags: "smiling hearts love warm",
    },
    EmojiMeta {
        emoji: "😘",
        category: EmojiCategory::Smiles,
        ru_tags: "поцелуй чмок любовь",
        en_tags: "kiss blowing love",
    },
    EmojiMeta {
        emoji: "😋",
        category: EmojiCategory::Smiles,
        ru_tags: "вкусно ням язык еда",
        en_tags: "yum delicious tasty tongue",
    },
    EmojiMeta {
        emoji: "😎",
        category: EmojiCategory::Smiles,
        ru_tags: "крутой очки стиль босс",
        en_tags: "sunglasses cool boss",
    },
    EmojiMeta {
        emoji: "🤩",
        category: EmojiCategory::Smiles,
        ru_tags: "звезды восторг вау супер",
        en_tags: "star struck wow amazed",
    },
    EmojiMeta {
        emoji: "🤔",
        category: EmojiCategory::Smiles,
        ru_tags: "думаю хм вопрос сомнение",
        en_tags: "thinking hmm ponder",
    },
    EmojiMeta {
        emoji: "🤨",
        category: EmojiCategory::Smiles,
        ru_tags: "подозрение бровь странно скепсис",
        en_tags: "raised eyebrow skeptical",
    },
    EmojiMeta {
        emoji: "😐",
        category: EmojiCategory::Smiles,
        ru_tags: "нейтрально покерфейс без эмоций",
        en_tags: "neutral pokerface meh",
    },
    EmojiMeta {
        emoji: "🙄",
        category: EmojiCategory::Smiles,
        ru_tags: "закатил глаза ну да скучно",
        en_tags: "eye roll whatever",
    },
    EmojiMeta {
        emoji: "😮",
        category: EmojiCategory::Smiles,
        ru_tags: "удивление ого рот открыт",
        en_tags: "open mouth surprised oh",
    },
    EmojiMeta {
        emoji: "😲",
        category: EmojiCategory::Smiles,
        ru_tags: "шок удивлен ничего себе",
        en_tags: "astonished shocked wow",
    },
    EmojiMeta {
        emoji: "😳",
        category: EmojiCategory::Smiles,
        ru_tags: "смущение покраснел ой стыдно",
        en_tags: "flushed embarrassed shy",
    },
    EmojiMeta {
        emoji: "🥺",
        category: EmojiCategory::Smiles,
        ru_tags: "пожалуйста глазки умоляю мило",
        en_tags: "pleading puppy eyes please",
    },
    EmojiMeta {
        emoji: "😢",
        category: EmojiCategory::Smiles,
        ru_tags: "грусть слеза печаль жаль",
        en_tags: "cry sad tear",
    },
    EmojiMeta {
        emoji: "😭",
        category: EmojiCategory::Smiles,
        ru_tags: "рыдаю плачу слезы горе",
        en_tags: "sob crying tears loud",
    },
    EmojiMeta {
        emoji: "😤",
        category: EmojiCategory::Smiles,
        ru_tags: "пар злюсь фыркаю гордость",
        en_tags: "triumph huff steam angry",
    },
    EmojiMeta {
        emoji: "😡",
        category: EmojiCategory::Smiles,
        ru_tags: "злость гнев красный бесит",
        en_tags: "rage angry mad furious",
    },
    EmojiMeta {
        emoji: "🤯",
        category: EmojiCategory::Smiles,
        ru_tags: "взрыв мозга шок офигеть",
        en_tags: "exploding head mind blown",
    },
    EmojiMeta {
        emoji: "😴",
        category: EmojiCategory::Smiles,
        ru_tags: "сон спать устал храп",
        en_tags: "sleeping tired zzz",
    },
    EmojiMeta {
        emoji: "🤮",
        category: EmojiCategory::Smiles,
        ru_tags: "тошнит фу мерзость",
        en_tags: "vomit sick gross",
    },
    EmojiMeta {
        emoji: "🥳",
        category: EmojiCategory::Smiles,
        ru_tags: "праздник вечеринка др ура",
        en_tags: "partying celebration birthday",
    },
    // Gestures (8)
    EmojiMeta {
        emoji: "👍",
        category: EmojiCategory::Gestures,
        ru_tags: "лайк класс да ок хорошо палец вверх",
        en_tags: "thumbs up like yes ok good",
    },
    EmojiMeta {
        emoji: "👎",
        category: EmojiCategory::Gestures,
        ru_tags: "дизлайк нет плохо палец вниз",
        en_tags: "thumbs down dislike no bad",
    },
    EmojiMeta {
        emoji: "👏",
        category: EmojiCategory::Gestures,
        ru_tags: "аплодисменты браво хлопаю молодец",
        en_tags: "clap applause bravo",
    },
    EmojiMeta {
        emoji: "🙌",
        category: EmojiCategory::Gestures,
        ru_tags: "ура руки вверх победа праздник",
        en_tags: "raised hands hooray yay",
    },
    EmojiMeta {
        emoji: "🙏",
        category: EmojiCategory::Gestures,
        ru_tags: "спасибо пожалуйста молюсь благодарю",
        en_tags: "pray please thanks grateful",
    },
    EmojiMeta {
        emoji: "🤝",
        category: EmojiCategory::Gestures,
        ru_tags: "рукопожатие договорились сделка дружба",
        en_tags: "handshake deal agreement",
    },
    EmojiMeta {
        emoji: "👌",
        category: EmojiCategory::Gestures,
        ru_tags: "ок отлично супер идеально",
        en_tags: "ok hand perfect nice",
    },
    EmojiMeta {
        emoji: "💪",
        category: EmojiCategory::Gestures,
        ru_tags: "сила мышцы мощь спорт крепкий",
        en_tags: "muscle strong flex power",
    },
    // Hearts (8)
    EmojiMeta {
        emoji: "❤️",
        category: EmojiCategory::Hearts,
        ru_tags: "сердце любовь красное лайк",
        en_tags: "red heart love",
    },
    EmojiMeta {
        emoji: "🧡",
        category: EmojiCategory::Hearts,
        ru_tags: "оранжевое сердце тепло любовь",
        en_tags: "orange heart love",
    },
    EmojiMeta {
        emoji: "💛",
        category: EmojiCategory::Hearts,
        ru_tags: "желтое сердце дружба солнце",
        en_tags: "yellow heart friendship",
    },
    EmojiMeta {
        emoji: "💚",
        category: EmojiCategory::Hearts,
        ru_tags: "зеленое сердце природа любовь",
        en_tags: "green heart",
    },
    EmojiMeta {
        emoji: "💙",
        category: EmojiCategory::Hearts,
        ru_tags: "синее сердце доверие любовь",
        en_tags: "blue heart trust",
    },
    EmojiMeta {
        emoji: "💜",
        category: EmojiCategory::Hearts,
        ru_tags: "фиолетовое сердце любовь",
        en_tags: "purple heart",
    },
    EmojiMeta {
        emoji: "💔",
        category: EmojiCategory::Hearts,
        ru_tags: "разбитое сердце боль грусть",
        en_tags: "broken heart sad",
    },
    EmojiMeta {
        emoji: "💯",
        category: EmojiCategory::Hearts,
        ru_tags: "сто процентов точно факт идеально",
        en_tags: "hundred 100 perfect facts",
    },
    // Symbols & celebration (16)
    EmojiMeta {
        emoji: "🔥",
        category: EmojiCategory::Symbols,
        ru_tags: "огонь пожар круто топ горячо",
        en_tags: "fire hot lit awesome",
    },
    EmojiMeta {
        emoji: "✨",
        category: EmojiCategory::Symbols,
        ru_tags: "искры магия блеск красиво чисто",
        en_tags: "sparkles magic shiny",
    },
    EmojiMeta {
        emoji: "⭐",
        category: EmojiCategory::Symbols,
        ru_tags: "звезда избранное рейтинг супер",
        en_tags: "star favorite rating",
    },
    EmojiMeta {
        emoji: "🎉",
        category: EmojiCategory::Symbols,
        ru_tags: "праздник хлопушка ура поздравляю",
        en_tags: "tada party confetti congrats",
    },
    EmojiMeta {
        emoji: "🎊",
        category: EmojiCategory::Symbols,
        ru_tags: "конфетти праздник вечеринка",
        en_tags: "confetti ball party",
    },
    EmojiMeta {
        emoji: "💡",
        category: EmojiCategory::Symbols,
        ru_tags: "идея лампочка мысль эврика",
        en_tags: "bulb idea light thought",
    },
    EmojiMeta {
        emoji: "⚡",
        category: EmojiCategory::Symbols,
        ru_tags: "молния быстро энергия ток",
        en_tags: "zap lightning fast energy",
    },
    EmojiMeta {
        emoji: "🚀",
        category: EmojiCategory::Symbols,
        ru_tags: "ракета запуск космос релиз вперед",
        en_tags: "rocket launch ship space",
    },
    EmojiMeta {
        emoji: "✅",
        category: EmojiCategory::Symbols,
        ru_tags: "галочка готово да выполнено ок",
        en_tags: "check done yes ok complete",
    },
    EmojiMeta {
        emoji: "❌",
        category: EmojiCategory::Symbols,
        ru_tags: "крестик нет ошибка отмена запрет",
        en_tags: "cross no error cancel wrong",
    },
    EmojiMeta {
        emoji: "❓",
        category: EmojiCategory::Symbols,
        ru_tags: "вопрос что непонятно",
        en_tags: "question what help",
    },
    EmojiMeta {
        emoji: "❗",
        category: EmojiCategory::Symbols,
        ru_tags: "восклицание важно внимание",
        en_tags: "exclamation important alert",
    },
    EmojiMeta {
        emoji: "👀",
        category: EmojiCategory::Symbols,
        ru_tags: "глаза смотрю интересно глянь",
        en_tags: "eyes look watch see",
    },
    EmojiMeta {
        emoji: "☕",
        category: EmojiCategory::Symbols,
        ru_tags: "кофе чай утро перерыв",
        en_tags: "coffee tea morning break",
    },
    EmojiMeta {
        emoji: "🍕",
        category: EmojiCategory::Symbols,
        ru_tags: "пицца еда обед ужин вкусно",
        en_tags: "pizza food lunch dinner",
    },
    EmojiMeta {
        emoji: "🎵",
        category: EmojiCategory::Symbols,
        ru_tags: "музыка нота песня звук",
        en_tags: "music note song sound",
    },
];

/// Returns the updated `recent_emojis` list with `picked` moved to the front,
/// deduplicated, and capped at [`RECENT_EMOJIS_MAX`].
pub fn update_recent_emojis(current: &[String], picked: &str) -> Vec<String> {
    let mut next = Vec::with_capacity((current.len() + 1).min(RECENT_EMOJIS_MAX));
    next.push(picked.to_string());
    for item in current {
        if item != picked && next.len() < RECENT_EMOJIS_MAX {
            next.push(item.clone());
        }
    }
    next
}

/// Filters [`EMOJI_CATALOG`] by exact emoji match or Russian/English tags.
pub fn filter_emojis(query_lower: &str) -> Vec<&'static str> {
    EMOJI_CATALOG
        .iter()
        .filter(|m| {
            m.emoji == query_lower
                || m.ru_tags.contains(query_lower)
                || m.en_tags.contains(query_lower)
        })
        .map(|m| m.emoji)
        .collect()
}

/// Builds ordered `(section_title, emojis)` groups for the emoji picker.
pub fn build_emoji_sections(
    recent_emojis: &[String],
    query_lower: &str,
) -> Vec<(&'static str, Vec<&'static str>)> {
    let mut sections = Vec::new();
    if query_lower.is_empty() {
        let recent: Vec<&'static str> = recent_emojis
            .iter()
            .filter_map(|e| VENDORED_EMOJIS.iter().copied().find(|&v| v == e.as_str()))
            .take(RECENT_EMOJIS_MAX)
            .collect();
        if !recent.is_empty() {
            sections.push(("Часто используемые", recent));
        }
        for cat in EmojiCategory::ALL {
            let items: Vec<&'static str> = EMOJI_CATALOG
                .iter()
                .filter(|m| m.category == cat)
                .map(|m| m.emoji)
                .collect();
            if !items.is_empty() {
                sections.push((cat.title(), items));
            }
        }
    } else {
        let matched = filter_emojis(query_lower);
        if !matched.is_empty() {
            sections.push(("Результаты поиска", matched));
        }
    }
    sections
}

/// Borrowing context for [`render_emoji_grid`].
pub(crate) struct EmojiGridRenderCtx<'a> {
    pub emoji_scroll: &'a mut ScrollArea,
    pub hovered_emoji_idx: Option<usize>,
    pub search_query: &'a str,
    pub snapshot: &'a AppStateSnapshot,
    pub vp: Rect,
    pub scale: f32,
}

/// Renders the scrollable categorized emoji grid into `ctx.vp`, populating `emoji_cells_out`.
pub(crate) fn render_emoji_grid(
    ctx: EmojiGridRenderCtx<'_>,
    list: &mut DrawList,
    ts: &mut TextSystem,
    emoji_cells_out: &mut Vec<(&'static str, Rect)>,
) {
    let EmojiGridRenderCtx {
        emoji_scroll,
        hovered_emoji_idx,
        search_query,
        snapshot,
        vp,
        scale: s,
    } = ctx;
    let query_lower = search_query.trim().to_lowercase();
    let cols = 8usize;
    let header_h_px = round_px(18.0, s);
    let cell_h_px = round_px(36.0, s);
    let gap_px = round_px(4.0, s);
    let bottom_pad_px = round_px(4.0, s);
    let header_pad_y_px = round_px(1.0, s);
    let clip_margin_px = round_px(4.0, s);

    let sections = build_emoji_sections(&snapshot.settings.recent_emojis, &query_lower);
    if sections.is_empty() {
        let mut p = Paragraph::new(Wrap::Words);
        p.push(
            "Эмодзи не найдены",
            TextStyle::sans(12.5, palette::TEXT_MUTED),
        );
        p.layout(ts, (vp.w - 24.0).max(80.0), s);
        let tx = round_px(vp.x + (vp.w - p.max_line_width_px() / s) * 0.5, s) / s;
        let ty = round_px(vp.y + (vp.h - p.height_px() as f32 / s) * 0.5, s) / s;
        ts.draw_paragraph(list, &p, tx, ty);
        emoji_scroll.set_bounds(vp.h, vp.h, s);
        return;
    }

    let mut total_h_px = 0.0f32;
    for (idx, (_, items)) in sections.iter().enumerate() {
        let rows = items.len().div_ceil(cols);
        total_h_px += header_h_px + rows as f32 * cell_h_px;
        if idx + 1 < sections.len() {
            total_h_px += gap_px;
        }
    }
    total_h_px += bottom_pad_px;
    emoji_scroll.set_bounds(vp.h, total_h_px / s, s);
    let scroll_off_px = emoji_scroll.offset_px(s);

    let vp_x_px = round_px(vp.x, s);
    let vp_y_px = round_px(vp.y, s);
    let vp_w_px = round_px(vp.w, s);
    let vp_h_px = round_px(vp.h, s);
    let vp_bottom_px = vp_y_px + vp_h_px;

    let scrollbar_pad_px = if total_h_px > vp_h_px {
        round_px(10.0, s)
    } else {
        0.0
    };
    let grid_w_px = (vp_w_px - scrollbar_pad_px).max(round_px(80.0, s));
    let cell_w_px = (grid_w_px / cols as f32).floor().max(round_px(24.0, s));
    let grid_x_px = vp_x_px
        + ((grid_w_px - cell_w_px * cols as f32) * 0.5)
            .floor()
            .max(0.0);
    let grid_w_dp = grid_w_px / s;
    let cell_w_dp = cell_w_px / s;
    let cell_h_dp = cell_h_px / s;
    let header_x_px = vp_x_px + round_px(2.0, s);

    list.push_clip(vp);
    let mut cy_px = vp_y_px - scroll_off_px;
    for (sec_idx, (title, items)) in sections.iter().enumerate() {
        if cy_px + header_h_px >= vp_y_px - clip_margin_px && cy_px <= vp_bottom_px + clip_margin_px
        {
            let mut hp = Paragraph::new(Wrap::Words);
            hp.push(title, TextStyle::sans_bold(11.5, palette::TEXT_MUTED));
            hp.layout(ts, grid_w_dp, s);
            let hy_px = cy_px + header_pad_y_px;
            ts.draw_paragraph(list, &hp, header_x_px / s, hy_px / s);
        }
        cy_px += header_h_px;

        for (i, &emoji) in items.iter().enumerate() {
            let col = i % cols;
            let row = i / cols;
            let rx_px = grid_x_px + col as f32 * cell_w_px;
            let y1 = cy_px + row as f32 * cell_h_px;
            if y1 + cell_h_px < vp_y_px - clip_margin_px || y1 > vp_bottom_px + clip_margin_px {
                continue;
            }
            let cr = Rect::new(rx_px / s, y1 / s, cell_w_dp, cell_h_dp);
            let cell_idx = emoji_cells_out.len();
            if hovered_emoji_idx == Some(cell_idx) {
                list.rounded_rect(cr, [6.0; 4], Color::hex(0x3E4152));
            }
            let mut ep = Paragraph::new(Wrap::Words);
            ep.push(emoji, TextStyle::sans(22.0, palette::TEXT));
            ep.layout(ts, cell_w_dp, s);
            let ex_px = rx_px + ((cell_w_px - ep.max_line_width_px()) * 0.5).round();
            let ey_px = y1 + ((cell_h_px - ep.height_px() as f32) * 0.5).round();
            ts.draw_paragraph(list, &ep, ex_px / s, ey_px / s);
            emoji_cells_out.push((emoji, cr));
        }

        let rows = items.len().div_ceil(cols);
        cy_px += rows as f32 * cell_h_px;
        if sec_idx + 1 < sections.len() {
            cy_px += gap_px;
        }
    }
    emoji_scroll.draw_scrollbar(list, vp, s);
    list.pop_clip();
}
