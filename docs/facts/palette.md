# Визуальный язык rriter и ronsole — разведка

Дата: 2026-11-13. Только чтение исходников. `/tmp/rriter-headless` не существует (`ls` → No such file or directory).

## 1. Темы

### rriter
- Пять тем: Dracula, One Dark, Forest, Sepia, One Light (`src/theme.rs:4-10`, `:13-19`).
- Тёмные: Dracula, OneDark, Forest; светлые: Sepia, OneLight (`src/theme.rs:52-54`).
- По умолчанию — Dracula; выбор по умолчанию `ThemeSelection { linked: true, editor: Dracula, ui: Dracula }` (`src/theme.rs:64-71`).
- Отдельно редактор и UI, по умолчанию связаны (`src/theme.rs:58-62`); ключи конфига `theme_linked`/`editor_theme`/`ui_theme` (`src/state_persistence.rs:645-647`), мусор → Dracula (`src/theme.rs:41-50`).
- Dracula в UI — не вычисляемая палитра, а набор литералов (побитно сохранённых), чтобы не менять прежние пиксели (`src/theme.rs:302-376`).

### ronsole
- Тем нет: одна фиксированная тёмная схема; настраиваются только фон/текст/жирный текст/16 ANSI-цветов терминала (`src/config.rs:64-90`, `src/config.rs:106-126`).
- Акцент берётся из KDE: `[Colors:Selection] BackgroundNormal` в `$XDG_CONFIG_HOME/kdeglobals`, иначе `DEFAULT_ACCENT_COLOR` (`src/renderer.rs:309-318`).
- Шрифт терминала настраивается (16 pt по умолчанию), UI-шрифт фиксирован (`src/config.rs:7`, `src/renderer.rs:37`).

## 2. Палитры

### 2.1 rriter Dracula (тема по умолчанию) — все роли UI

`UiPalette::for_id(Dracula)` — литералы, порядок = `UiRole::ALL` (`src/theme.rs:154-283`, значения `:311-373`). Hex = `round(компонент*255)` (пересчёт из перечисленных float, `file:line` — строка литерала).

| роль | f32 | hex |
|---|---|---|
| BgPanel (фон боковых панелей) | 0.085,0.09,0.115 | #16171D |
| BgPanelAlt (фон tab bar) | 0.15,0.16,0.20 | #262933 |
| BgDialog | 0.12,0.13,0.17 | #1F212B |
| BgInput | 0.13,0.14,0.18 | #21242E |
| BgTooltip | 0.08,0.09,0.12 | #14171F |
| Scrim | 0,0,0 @0.42 | #000000 42% |
| RowHover | 0.20,0.18,0.29 | #332E4A |
| RowActive | 0.28,0.24,0.34 | #473D57 |
| BgChip | 0.224,0.231,0.251 | #393B40 |
| BgCode (inline code) | 0.075,0.078,0.098 | #131419 |
| BgMedia | 0.11,0.12,0.15 @0.96 | #1C1F26 96% |
| BgPdfPaper | 0.11,0.12,0.13 | #1C1F21 |
| Border | 0.32,0.34,0.42 | #52576B |
| ControlBorder | 0.60,0.35,0.85 | #9959D9 |
| TextPrimary | 1,1,1 | #FFFFFF |
| TextSecondary | 0.68,0.70,0.78 | #ADB2C7 |
| TextMuted | 0.55,0.57,0.64 | #8C91A3 |
| TextOnAccent | 1,1,1 | #FFFFFF |
| Accent | 0.6,0.35,0.85 | #9959D9 |
| AccentHover | 0.6,0.35,0.85 @0.80 | #9959D9 80% |
| AccentSoft | @0.14 | #9959D9 14% |
| Selection | @0.24 | #9959D9 24% |
| InputSelection | 0.55,0.36,0.90 @0.36 | #8C5CE6 36% |
| ScrollbarThumb | 0.70,0.33,0.54 | #B2548A |
| Icon | 1,1,1 | #FFFFFF |
| Error | 0.95,0.38,0.42 | #F2616B |
| Warning | 1.0,0.67,0.16 | #FFAB29 |
| Success | 0.46,0.82,0.58 | #75D194 |
| Info | 0.35,0.75,1.0 | #59BFFF |
| Danger | 1.0,0.58,0.62 | #FF949E |
| Link | 0.72,0.52,1.0 | #B885FF |
| GitBranch | 0.78,0.82,0.92 | #C7D1EB |
| GitCommit | 0.86,0.90,1.0 | #DBE6FF |
| GitHunkAdded | 0.52,0.82,0.58 | #85D194 |
| GitHunkDeleted | 0.95,0.42,0.46 | #F26B75 |
| GitAdded | 0.48,0.82,0.52 | #7AD185 |
| GitModified | 0.97,0.76,0.38 | #F7C261 |
| GitDeleted | 0.95,0.42,0.46 | #F26B75 |
| GitRenamed | 0.48,0.74,1.0 | #7ABDFF |
| HttpGet | 0.35,0.75,1.0 | #59BFFF |
| HttpPost | 0.48,0.86,0.52 | #7ADB85 |
| HttpPut | 1.0,0.76,0.32 | #FFC252 |
| HttpPatch | 0.78,0.58,1.0 | #C794FF |
| HttpDelete | 1.0,0.42,0.42 | #FF6B6B |
| HttpStatusSuccess | 0.48,0.86,0.52 | #7ADB85 |
| HttpStatusRedirect | 0.35,0.75,1.0 | #59BFFF |
| HttpStatusError | 1.0,0.42,0.42 | #FF6B6B |
| DatabaseConnected | 0.35,0.85,0.48 | #59D97A |
| DatabaseDisconnected | 0.45,0.47,0.53 | #737887 |
| LspRunning | 0.28,0.85,0.45 | #47D973 |
| LspStarting | 0.85,0.75,0.25 | #D9BF40 |
| LspDisabled | 0.45,0.45,0.45 | #737373 |
| LspMissing | 0.95,0.45,0.30 | #F2734C |
| LspCrashed | 0.90,0.30,0.30 | #E64C4C |
| PdfSearchMatch | 1.0,0.85,0.2 @0.35 | #FFD933 35% |
| PdfSearchMatchActive | 1.0,0.55,0.1 @0.55 | #FF8C1A 55% |
| ApiMockRoute | 0.50,0.90,0.55 | #80E68C |
| TokenProperty | 1.0,0.68,0.26 | #FFAD42 |
| TokenPunctuation | 0.86,0.87,0.91 | #DBDEE8 |
| PdfText | 0.972,0.972,0.949 | #F8F8F2 |
| ResizeHighlight | accent @0.4 | #9959D9 40% |

Поля `UiPalette` для Dracula отдельно: `text` = белый, `text_dim` = 0.7 серый, `bg_raised` = 0.15,0.16,0.20, `border` = 0.224,0.231,0.251, `accent` = **0.35,0.26,0.48 (#59427A)** — темнее, чем роль Accent #9959D9 (`src/theme.rs:306-310`); роль Accent берётся из литерала `:330`.

Базовые значения редактора (ThemeValues, Dracula) (`src/theme.rs:556-587`):
| роль | f32 | hex |
|---|---|---|
| bg (фон редактора) | 0.156,0.164,0.211 | #282A36 |
| fg | 0.972,0.972,0.949 | #F8F8F2 |
| minimap_bg | 0.129,0.133,0.172 | #21222C |
| line_num / comment | 0.384,0.447,0.643 | #6272A4 |
| modified_unsaved | 1.0,0.474,0.776 | #FF79C6 |
| modified_saved | 0.313,0.980,0.482 | #50FA7B |
| diag_warn | 0.945,0.980,0.549 | #F1FA8C |
| diag_error | 1.0,0.333,0.333 | #FF5555 |
| unused | 0.48,0.48,0.48 @0.6 | #7A7A7A 60% |
| surface_bg | 0.173,0.180,0.224 | #2C2E39 |
| selection | 0,0,0 (Dracula: системный цвет выделения ОС) | н/д в headless |

Подсветка синтаксиса Dracula (`src/theme.rs:568-576`, `:122-127`): Fg #F8F8F2, Comment #6272A4, Keyword #8BE9FD, KeywordControl #FF79C6, Function #50FA7B, String #F1FA8C, Constant #BD93F9, Parameter #F88C80, Class #73D9E6, MdCode #E6B673, Delimiter #9999A6, TreeGuide #737380, LogText #DFE1E6.

ANSI-16 Dracula (`src/theme.rs:577-586`): `#1A1A1A #F24C4C #4CD94C #E6D933 #4C99FF #E659E6 #33D9D9 #E6E6E6 #737373 #FF6666 #66FF66 #FFFF66 #80B2FF #FF80FF #66FFFF #FFFFFF`; terminal_bg = #21222C (`:587`), при отрисовке альфа 0.80 (`:663`).
Курсор терминала: белый @0.5 для тёмных тем (`src/theme.rs:681`).
Прочие редакторские цвета: search_match 0.6,0.6,0.6@0.35; search_match_active 1.0,0.6,0.0@0.5; diff_added 0.18,0.82,0.34@0.26; diff_deleted 0.76,0.78,0.84@0.24; cursor_line 0.9,0.9,0.9@0.12; bracket_match @0.3; markdown_code_bg 0.11,0.12,0.15@0.96; markdown_quote_guide 0.52,0.46,0.72@0.72; markdown_check 0.45,0.86,0.60 (`src/theme.rs:639-685`).

### 2.2 rriter One Light (светлая тема) — база и все роли

ThemeValues (`src/theme.rs:619-628`):
| роль | hex |
|---|---|
| bg | #FAFAFA |
| fg | #383A42 |
| minimap_bg | #EEEEEF |
| line_num | #9D9D9F |
| selection | #DCDDE3 |
| modified_unsaved | #A626A4 |
| modified_saved | #478F46 |
| diag_warn | #A96F00 |
| diag_error | #D84A3D |
| surface_bg | #F0F0F1 |
| comment | #8A8B92 |
| keyword | #A96F00 |
| keyword_control | #A626A4 |
| function | #4078F2 |
| string | #478F46 |
| constant | #986801 |
| parameter | #D84A3D |
| class | #A96F00 |
| md_code | #986801 |

Роли вычисляются формулами (`src/theme.rs:378-409`, `ui_theme_color` `:473-517`): фон панелей = mix(bg, white, 0.04/0.06/0.02/0.03); accent = function; Border = mix(bg,fg,0.24) для светлых; TextSecondary/Icon = mix(fg,bg,0.15); TextMuted = 0.28; Selection = selection@0.42. Пересчёт формул (вывод: скрипт `/tmp/cc-native/facts/colors.py`, повторяет формулы из `theme.rs`; не запускал сам rriter):

| роль | hex |
|---|---|
| BgPanel / BgPanelAlt / BgDialog / BgInput / BgTooltip / BgMedia | #FAFAFA (свет отличается на ≤1 уровень, визуально плоско) |
| Border | #CBCCCE |
| ControlBorder | #B0C6F7 |
| TextPrimary | #383A42 |
| TextSecondary / Icon | #55575E |
| TextMuted | #6E7076 |
| TextOnAccent | #000000 |
| Accent | #4078F2 |
| AccentHover | #3F6ED6 |
| AccentSoft | #4078F2 24% |
| RowHover / RowActive / BgChip | #EFF2FA / #EBF0FA / #E4EBF9 |
| Selection / InputSelection | #DCDDE3 42% |
| ScrollbarThumb | #86878C 72% |
| Error / Danger / GitDeleted / HttpStatusError | #D84A3D |
| Warning / GitModified / GitBranch / Info | #A96F00 |
| Success / GitAdded / DatabaseConnected | #478F46 |
| Link / GitCommit / LspRunning | #4078F2 |
| HttpPost / ApiMockRoute / TokenProperty | #A626A4 |
| LspDisabled / TokenPunctuation | #8A8B92 |
| PdfSearchMatch / Active | #A96F00 30% / 60% |
| ResizeHighlight | #4078F2 40% |

Синтаксис One Light: Fg #383A42, Comment #8A8B92, Keyword #A96F00, KeywordControl #A626A4, Function #4078F2, String #478F46, Constant #986801, Parameter #D84A3D, Class #A96F00, MdCode #986801, Delimiter #8A8B92, TreeGuide #9D9D9F, LogText #383A42 (`src/theme.rs:619-628`, `SyntaxPalette::for_id` `:110-149`).
ANSI One Light: `#383A42 #D84A3D #478F46 #A96F00 #4078F2 #A626A4 #0184BC #383A42 #84858C #C4433A #3F7F3E #956200 #3366D6 #921F90 #0172A3 #202227` (`src/theme.rs:626`).
Курсор терминала в светлой теме = fg @0.5 (`src/theme.rs:681`).
Sepia — тёплая светлая: bg #F4ECD8, fg #5B4636, accent-источник keyword_control #A0442C, function #56701A (`src/theme.rs:609-617`).

### 2.3 ronsole (единственная схема)

| роль | значение | источник |
|---|---|---|
| Фон окна/терминала | #282A36 (настраивается) | `src/config.rs:64` |
| Текст терминала по умолчанию | #E6E6E6 (настраивается) | `src/config.rs:66` |
| UI-текст (chrome) | 0.972,0.972,0.949 = #F8F8F2 | `src/renderer.rs:240` |
| Chrome-bg (панель вкладок) | palette.bg = #282A36 | `src/renderer.rs:227`, рисуется `terminal_ui.rs:2645-2646` |
| Поверхность вкладки | bg + 0.036 (active +0.010, hover +0.018) → #31333F (active #343642, hover #363844) | `src/renderer/terminal_ui.rs:355-363` |
| Активный акцент (по умолчанию) | #7259AF (KDE selection, если есть) | `src/renderer.rs:36`, `:309-312` |
| Разделитель вкладок | fg @0.14, 1 px, высота 50% | `terminal_ui.rs:2647-2654` |
| Focus-разделитель панели | accent; не в фокусе accent*0.45 | `terminal_ui.rs:346-353` |
| Граница фокуса панели | 2 px accent | `terminal_ui.rs:293-310`, `:3783-3802` |
| Нормальный контрол (кнопки настроек) | 0.224,0.231,0.251 = #393B40 | `terminal_ui.rs:3033`, `:3140`, `:3481` |
| Граница поля ввода | 0.306,0.319,0.341 = #4E5157 | `terminal_ui.rs:3117` |
| Фон поля ввода | 0.12,0.13,0.16 = #1F2129 | `terminal_ui.rs:3140` |
| Hover контрола | accent @0.55 | `terminal_ui.rs:3035` |
| Scrim модалки настроек | чёрный @0.60 | `terminal_ui.rs:2806-2812` |
| Scrim диалога закрытия | чёрный @0.42 | `terminal_ui.rs:3391` |
| Модалка настроек: градиент | #423359 → #1F2138 (0.26,0.20,0.36 → 0.12,0.13,0.22), рамка #393B40 | `terminal_ui.rs:2810-2822` |
| Внутренняя панель | 0.15,0.16,0.20 = #262933 | `terminal_ui.rs:2842` |
| Кнопки диалога | #383A47 / hover #4D515F | `terminal_ui.rs:3413-3423` |
| Вторичный текст диалога | 0.75,0.76,0.82 = #BFC2D1 | `terminal_ui.rs:3434` |
| Заголовок модалки | 0.875,0.882,0.902 = #DFE1E6 | `terminal_ui.rs:2863` |
| Описание горячих клавиш | 0.663,0.690,0.729 = #A9B0BA | `terminal_ui.rs:3504` |
| Выделение терминала | accent, непрозрачный | `terminal_ui.rs:3983-3986` |
| Подсветка поиска / активное | 0.6,0.6,0.6@0.35 / 1.0,0.6,0.0@0.5 | `terminal_ui.rs:101-102` |
| Скроллбар | 0.70,0.33,0.54@0.80 = #B2548A | `terminal_ui.rs:104` |
| Курсор терминала (рисуется) | белый @0.5 | `terminal_ui.rs:4144` |
| Ошибок/успеха/предупреждений в chrome | нет именованных ролей | — |

ANSI-16 по умолчанию (`src/config.rs:70-87`): `#1A1A1A #F24D4D #4DD94D #E6D933 #4D99FF #E659E6 #33D9D9 #E6E6E6 #737373 #FF6666 #66FF66 #FFFF66 #80B3FF #FF80FF #66FFFF #FFFFFF` — пересчёт из байт, заданных в коде. Обратите внимание: цвет 0 ANSI используется и как фон ячеек с default-bg (`terminal_ui.rs:46-47`).

## 3. Шрифты

### rriter
- Моно: цепочка системных Noto Sans Mono → JetBrains Mono → DejaVu Sans Mono (`src/renderer/renderer_init_methods.rs:42-48`), затем встроенный JetBrainsMonoNerdFont-Regular, Bold/Italic/BoldItalic (`:587-604`); файлы в `src/fonts/`.
- UI: встроенный Inter-Regular.otf, затем NotoSans/Liberation/Inter из системы, затем Nerd Font (`renderer_init_methods.rs:593-658`).
- Размеры: редактор 18.0 × scale, line_height 26 × scale (round), baseline 19 × scale, left_padding 60 × scale (`renderer_init_methods.rs:287-291`).
- UI-текст рисуется тем же размером 18 с масштабом: вкладки 1.0, статус-бар/панели 0.78–0.95, markdown body 0.96 (`tabs_ui.rs:311`, `ide_panel_dialog_renderer.rs:186`, `markdown_read.rs:14`).

### ronsole
- Терминал: встроенный JetBrainsMonoNerdFont Regular/Bold/Italic/BoldItalic (`src/renderer.rs:324-329`), размер 16 pt логически по умолчанию (10–32, шаг 1) (`src/config.rs:7-9`), line_height = 26*(size/18), baseline = 19*(size/18), ×scale (`renderer.rs:130-147`), затем всё умножается на `TERMINAL_TEXT_SCALE = 1.05` (`terminal_ui.rs:71`, `renderer.rs:171-176`).
- UI: Inter-Regular.otf, 18 pt логически (`renderer.rs:37`, `:213-219`).
- Размеры UI-текста: 1.0 для вкладок, 0.90 заголовок настроек, 0.88 строки диалога, 0.86 кнопки, 0.78 значения (`terminal_ui.rs:2863`, `:3440`, `:3465`, `:3098`).

## 4. Геометрия

### rriter
- Радиусы: базовый 3 px (виджеты/инпуты, `src/render_view/settings_ui.rs:260`), 4–5 px кнопки/строки (`ide_panel_dialog_renderer.rs:1018`, `database_table_tab_controls.rs:144`), 10 px модалка настроек и диалоги (`settings_ui.rs:503-508`), медиа-рамка 5 px (`markdown_read_media.rs:16`).
- Границы: 1 px у инпутов (`ide_panel_dialog_renderer.rs:845`), 2 px акцентная полоса активной вкладки (`tabs_ui.rs:267-273`).
- Ключевые высоты: tab bar 44 (`root_helpers.rs:83-88`), status bar 30 (`root_helpers.rs:42`), строка дерева 28 (`tree_ui.rs:3`), шаг списка TOC 28 (`markdown_toc.rs:8`), settings rows 38–43 (`settings_keymap_ui.rs:6`, `settings_database_ui.rs:9`), поиск-панель 52 (`search.rs:17`), toolbar БД 40/86 (`database_query_tab.rs:7`, `database_table_tab.rs:7`).
- Сетка: иконный рейл 48 (`root_helpers.rs:53`), левая панель 240 по умолчанию (`app_state.rs:570`), нижняя панель 180 (`:571`), отступы в диалогах 22 px справа (`ide_panel_helpers.rs:116`), tab padding 16 (`tabs_ui.rs:43`), max ширина вкладки 240 (`tabs_ui.rs:336`), окно по умолчанию 1000×800 (`state_persistence.rs:60-61`).
- Тени: только чёрные полупрозрачные оверлеи/скримы — `shadow_alpha(a) = (0,0,0,a)` (`theme.rs:424-426`), 0.70 у модалки настроек (`settings_ui.rs:1277`), 0.60 у контекстного меню (`root_frame_overlay_helpers.rs:551`), градиентные «fade» 40 px по краям tab strip (`tabs_ui.rs:46-47`, `:224-230`), тень sticky-строки (`sticky.rs:171-184`). Свечения нет.
- Пример окна: вкладка активна = BgPanel + 2 px accent снизу; неактивная прозрачна; разделитель 1 px × 40% высоты fg@0.15 (`tabs_ui.rs:250-283`); tab bar = BgPanelAlt (`tabs_ui.rs:353`).

### ronsole
- Радиусы: 4 px поля/кнопки вкладок (`terminal_ui.rs:2656`, `:2339`), 5 px кнопки настроек (`:3038`), 6 px поисковый оверлей (`:2315`), 10 px модалка и диалог, внутренняя панель 8 px (`:2810-2839`, `:3393-3401`).
- Границы: 1 px разделитель вкладок/полей; 2 px акцентная граница фокуса панели и диалога (`:293`, `:3392`).
- Высоты: tab strip 32, top 6, body начинается с 38 (`terminal_ui.rs:73-74`, `:198-201`), tab bar pad 8, текст-pad 16, close 20, add 20 (`:72-85`), заголовок grid-плитки 22, зазор 6 (`panels.rs:9-11`), модалка настроек 700 px по высоте (`app.rs`/`about` и `terminal_ui.rs:484-495`: `settings_modal_rect`).
- Окно 1100×720 по умолчанию (`config.rs:5-6`).
- Тени: нет; глубина — только скрим + accent 2 px (`terminal_ui.rs:3391-3401`), без размытия/свечения.

## 5. Анимации

| что | rriter | ronsole |
|---|---|---|
| Контекстное меню | 0.28 s, smootherstep `p^3(p(6p-15)+10)` | нет контекстного меню |
| Настройки | экспонента `y += diff*10*dt`, прогресс = пройденное расстояние, smoothstep для альфы | `factor = 10*dt`, снап при ≤0.001 (`app.rs:489-503`) |
| Hover popup | задержка 0.34 s, скорость 8.0/s, снап 0.0005 | — |
| Перетаскивание вкладок | `x += diff*0.12` за кадр, снап <0.5 px (`tabs_ui.rs:101-122`) | то же `diff*0.12` (`tabs.rs:135-163`) |
| dt кадра | — | cap 16 ms (`app.rs:110-113`) |

Кривых Безье/кубических easing-констант нет: только экспонента, smoothstep/smootherstep и линейный lerp.

## 6. Снимки экрана

`/tmp/rriter-headless` — нет. В ronsole PNG нет (только `src/icons/logo.png`). В rriter есть 24 снимка базовой темы Dracula: `/home/reyan/projects/rriter/.superpowers/sdd/2026-10-04-themes/baseline/` (это артефакты плана тем; шапка `workspace-editor.png` показывает комментарий «Dracula theme snapshot»).

Самые показательные:
1. `/home/reyan/projects/rriter/.superpowers/sdd/2026-10-04-themes/baseline/workspace-editor.png` — окно целиком, Dracula.
2. `/home/reyan/projects/rriter/.superpowers/sdd/2026-10-04-themes/baseline/git-working-tree.png` — иконный рейл + панель Git + редактор + мини-карта.
3. `/home/reyan/projects/rriter/.superpowers/sdd/2026-10-04-themes/baseline/settings-tab-0.png` — модалка настроек: градиент, вложенные панели, чипы.
4. `/home/reyan/projects/rriter/.superpowers/sdd/2026-10-04-themes/baseline/confirmation-dialog.png` — диалог.

## 7. Общее и различия

Общее:
- Оба — тёмный Dracula-производный язык: фон редактора/терминала #282A36, fg #F8F8F2 (rriter `theme.rs:557-558`; ronsole `config.rs:64`, `renderer.rs:240`).
- Акцент — фиолетовый: #9959D9 в Dracula rriter (`theme.rs:330`; но базовый `UiPalette.accent` #59427A `:310`), #7259AF по умолчанию в ronsole (`renderer.rs:36`), из KDE — реальный акцент пользователя.
- Одна и та же геометрия модалок: 10 px радиус, градиент #423359→#1F2138, внутренняя панель 8 px, рамка 1 px #393B40; скрим чёрный.
- Нейтральные контролы #393B40 / граница #4E5157; активная вкладка отмечается акцентной полосой (rriter 2 px снизу, ronsole 2 px рамкой/разделителем).
- Шрифты те же: Inter для UI 18, JetBrains Mono Nerd Font для кода/терминала, line_height 26/18 em, baseline 19/18 em, тот же 1.05 scale у терминала (rriter `terminal_ui.rs:8`, ronsole `terminal_ui.rs:71`).
- Анимации — экспоненциальные (10*dt), 0.12 на кадр для вкладок, smoothstep; никаких пружин.
- Плоские поверхности без blur-теней; глубина через затемнение фона и 1–2 px бордеры.

Различия:
- rriter: 5 тем, панели **темнее** редактора (#16171D против #282A36), светлая тема почти плоская (панели #FAFAFA на #FAFAFA — разделение только бордером #CBCCCE), акцент #9959D9.
- ronsole: одна тема, панель вкладок **светлее** фона на 0.036 (lift), чисто нейтральная серо-синяя хром-палитра (#393B40 / #4E5157 / #262933), акцент сдержаннее #7259AF; выделение терминала заливается акцентом непрозрачно.
- rriter использует полупрозрачные чёрные fade/скримы и градиентные панели шире; ronsole — только сплошные заливки и цветные бордеры.
- rriter типографика плотнее (tab bar 44, дерево 28, статус 30, UI-скейлы 0.78–0.96); ronsole — tab strip 32, зазор панелей 6.
- rriter богат семантическими цветами (git/http/lsp/БД); в ronsole их нет, только ANSI-16 и акцент.

## Выводы для нового мобильного приложения (вывод: дизайн-предложение, не факт репозиториев)
- База: тёмный #282A36/#16171D, поверхности на 4–6% светлее или темнее фона, без градиентов вне модалок.
- Акцент: один фиолетовый; для строгости взять приглушённый #7259AF (ronsole), а не насыщенный #9959D9; текст на акценте — белый/чёрный по контрасту (WCAG-выбор в `theme.rs:491-495`).
- Границы 1 px #393B40–#4E5157, радиусы 3–5 px для контролов и 10 px для листов/модалок.
- Шрифты: Inter 18 / JetBrains Mono 16–18, line-height ≈1.44 em; один моноширинный для кода.
- Анимации: 150–280 ms экспонента/smoothstep, без пружин и glow.
