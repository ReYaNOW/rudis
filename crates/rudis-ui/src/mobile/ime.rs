//! Layer-scoped native `EditText` / IME controller for mobile UI.
//!
//! Enforces:
//! - Layer-scoped ownership: only the topmost active layer in [`ScreenStack`]
//!   exposes `EditText` specs to Android (so opening a `BottomSheet` or
//!   `MediaViewer` hides background `Chat` composer fields).
//! - Stable `Auth` field descriptors with [`AutofillHint`] so Android Autofill
//!   works reliably.
//! - Fixed `last_ime_height_px` (default `320 dp`) for smooth `IME ↔ Picker`
//!   transitions without jumping the composer.
//! - Rising the picker panel above the system keyboard when `PickerSearch` is
//!   focused.

use rudis_draw::Rect;

use super::gesture::safe_mobile_scale;
use super::stack::{BottomSheetKind, OverlayKind, ScreenId, ScreenStack};

/// Fallback IME panel height before the system keyboard has been measured once.
pub const DEFAULT_IME_HEIGHT_DP: f32 = 320.0;
/// Minimum chat composer input height (`44 dp`).
pub const COMPOSER_MIN_HEIGHT_DP: f32 = 44.0;
/// Maximum chat composer input height (`144 dp`).
pub const COMPOSER_MAX_HEIGHT_DP: f32 = 144.0;
/// Compact picker height when lifted above the system keyboard during picker search.
pub const COMPACT_PICKER_HEIGHT_DP: f32 = 220.0;

/// Stable identifier of a native Android `EditText` overlay field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImeFieldId {
    AuthServerUrl,
    AuthDisplayName,
    AuthUsername,
    AuthPassword,
    AuthInviteCode,
    ChatsSearch,
    ChatComposer,
    PickerSearch,
    SheetNewGroupTitle,
    SheetNewChatSearch,
    SheetChatSearch,
    SettingsDisplayName,
    SettingsUpgradeUsername,
    SettingsUpgradePassword,
}

impl ImeFieldId {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuthServerUrl => "auth_server_url",
            Self::AuthDisplayName => "auth_display_name",
            Self::AuthUsername => "auth_username",
            Self::AuthPassword => "auth_password",
            Self::AuthInviteCode => "auth_invite_code",
            Self::ChatsSearch => "chats_search",
            Self::ChatComposer => "chat_composer",
            Self::PickerSearch => "picker_search",
            Self::SheetNewGroupTitle => "sheet_new_group_title",
            Self::SheetNewChatSearch => "sheet_new_chat_search",
            Self::SheetChatSearch => "sheet_chat_search",
            Self::SettingsDisplayName => "settings_display_name",
            Self::SettingsUpgradeUsername => "settings_upgrade_username",
            Self::SettingsUpgradePassword => "settings_upgrade_password",
        }
    }

    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        match id {
            "auth_server_url" => Some(Self::AuthServerUrl),
            "auth_display_name" => Some(Self::AuthDisplayName),
            "auth_username" => Some(Self::AuthUsername),
            "auth_password" => Some(Self::AuthPassword),
            "auth_invite_code" => Some(Self::AuthInviteCode),
            "chats_search" => Some(Self::ChatsSearch),
            "chat_composer" => Some(Self::ChatComposer),
            "picker_search" => Some(Self::PickerSearch),
            "sheet_new_group_title" => Some(Self::SheetNewGroupTitle),
            "sheet_new_chat_search" => Some(Self::SheetNewChatSearch),
            "sheet_chat_search" => Some(Self::SheetChatSearch),
            "settings_display_name" => Some(Self::SettingsDisplayName),
            "settings_upgrade_username" => Some(Self::SettingsUpgradeUsername),
            "settings_upgrade_password" => Some(Self::SettingsUpgradePassword),
            _ => None,
        }
    }
}

/// Android `View.AUTOFILL_HINT_*` mapping for native `EditText`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AutofillHint {
    #[default]
    None,
    Username,
    Password,
    NewUsername,
    NewPassword,
}

/// Keyboard / input type hint for native `EditText`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImeInputType {
    #[default]
    Text,
    Username,
    Url,
    Password,
    VisiblePassword,
    MultilineMessage,
    Search,
}

impl ImeInputType {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Username => "username",
            Self::Url => "url",
            Self::Password => "password",
            Self::VisiblePassword => "visible_password",
            Self::MultilineMessage => "multiline_message",
            Self::Search => "search",
        }
    }
}

/// Keyboard IME action button hint for native `EditText`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImeAction {
    Next,
    Done,
    Search,
    #[default]
    None,
}

impl ImeAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Next => "next",
            Self::Done => "done",
            Self::Search => "search",
            Self::None => "none",
        }
    }
}

/// Owning UI layer for an [`ImeFieldSpec`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImeLayer {
    Screen(ScreenId),
    BottomSheet(BottomSheetKind),
    Picker,
}

/// Geometry and configuration of one native `EditText` synced to Android.
#[derive(Clone, Debug, PartialEq)]
pub struct ImeFieldSpec {
    pub id: ImeFieldId,
    pub layer: ImeLayer,
    pub rect_px: Rect,
    pub text: String,
    pub placeholder: String,
    pub input_type: ImeInputType,
    pub ime_action: ImeAction,
    pub autofill_hint: AutofillHint,
    pub focused: bool,
    pub multiline: bool,
    pub min_height_px: i32,
    pub max_height_px: i32,
}

/// Layout parameters for building stable `Auth` autofill field specs.
#[derive(Clone, Debug)]
pub struct AuthImeLayout<'a> {
    pub server_url_rect: Rect,
    pub username_rect: Rect,
    pub password_rect: Rect,
    pub server_url: &'a str,
    pub username: &'a str,
    pub password: &'a str,
    pub is_register: bool,
    pub focused: Option<ImeFieldId>,
    pub scale: f32,
}

/// Stateful controller for IME height persistence, picker positioning, and
/// layer-scoped `EditText` visibility.
#[derive(Clone, Debug, Default)]
pub struct ImeController {
    last_ime_height_px: i32,
    current_ime_inset_px: i32,
    picker_open: bool,
    focused_field: Option<ImeFieldId>,
}

impl ImeController {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_ime_inset(&mut self, ime_inset_px: i32) {
        let clamped = ime_inset_px.max(0);
        self.current_ime_inset_px = clamped;
        if clamped > 0 {
            self.last_ime_height_px = clamped;
        }
    }

    #[must_use]
    pub fn current_ime_inset_px(&self) -> i32 {
        self.current_ime_inset_px
    }

    /// Last observed IME height in physical pixels, falling back to `320 dp`.
    #[must_use]
    pub fn effective_ime_height_px(&self, scale: f32) -> i32 {
        if self.last_ime_height_px > 0 {
            self.last_ime_height_px
        } else {
            (DEFAULT_IME_HEIGHT_DP * safe_mobile_scale(scale)).round() as i32
        }
    }

    pub fn set_picker_open(&mut self, open: bool) {
        self.picker_open = open;
    }

    #[must_use]
    pub fn is_picker_open(&self) -> bool {
        self.picker_open
    }

    pub fn set_focused_field(&mut self, field: Option<ImeFieldId>) {
        self.focused_field = field;
    }

    #[must_use]
    pub fn focused_field(&self) -> Option<ImeFieldId> {
        self.focused_field
    }

    /// Computes the integer-pixel rect of the GIF/Sticker/Emoji picker panel.
    ///
    /// - When [`ImeFieldId::PickerSearch`] is focused and the system keyboard
    ///   is visible (`current_ime_inset_px > 0`), the picker rises **above**
    ///   the keyboard with a compact grid height.
    /// - Otherwise, the picker occupies the fixed `effective_ime_height_px`
    ///   bottom zone so `IME ↔ Picker` switches without jumping the composer.
    #[must_use]
    pub fn picker_panel_rect_px(
        &self,
        viewport_w: u32,
        viewport_h: u32,
        nav_bottom_px: i32,
        scale: f32,
    ) -> Rect {
        let s = safe_mobile_scale(scale);
        let vw = viewport_w as f32;
        let vh = viewport_h as f32;
        if self.focused_field == Some(ImeFieldId::PickerSearch) && self.current_ime_inset_px > 0 {
            let ime_top = (vh - self.current_ime_inset_px as f32).max(0.0).round();
            let compact_h = (COMPACT_PICKER_HEIGHT_DP * s).round().min(ime_top);
            let y = (ime_top - compact_h).max(0.0).round();
            Rect::new(0.0, y, vw, compact_h)
        } else {
            let h = self
                .effective_ime_height_px(s)
                .max(nav_bottom_px.max(0))
                .min(viewport_h as i32) as f32;
            let y = (vh - h).max(0.0).round();
            Rect::new(0.0, y, vw, h)
        }
    }

    /// Filters candidate `EditText` specs to strictly the topmost active layer,
    /// dropping any non-positive or non-finite rects.
    #[must_use]
    pub fn filter_fields_for_top_layer(
        &self,
        stack: &ScreenStack,
        candidates: Vec<ImeFieldSpec>,
    ) -> Vec<ImeFieldSpec> {
        let valid = candidates
            .into_iter()
            .filter(|f| has_non_empty_rect(f.rect_px));

        if let Some(overlay) = stack.top_interactive_overlay() {
            return match &overlay.kind {
                OverlayKind::BottomSheet { kind, .. } => valid
                    .filter(|f| f.layer == ImeLayer::BottomSheet(*kind))
                    .collect(),
                OverlayKind::ContextMenu { .. }
                | OverlayKind::Scrim { .. }
                | OverlayKind::Toast { .. } => Vec::new(),
            };
        }

        let screen = stack.current_screen();
        match screen {
            ScreenId::MediaViewer | ScreenId::Call => Vec::new(),
            ScreenId::Chat(_) if self.picker_open => valid
                .filter(|f| f.layer == ImeLayer::Picker || f.layer == ImeLayer::Screen(screen))
                .collect(),
            _ => valid
                .filter(|f| f.layer == ImeLayer::Screen(screen))
                .collect(),
        }
    }

    /// Builds the stable set of `Auth` fields (`server_url`, `username`,
    /// `password`) with Android Autofill hints, skipping empty rects.
    #[must_use]
    pub fn build_auth_autofill_fields(layout: &AuthImeLayout<'_>) -> Vec<ImeFieldSpec> {
        let s = safe_mobile_scale(layout.scale);
        let h = (COMPOSER_MIN_HEIGHT_DP * s).round() as i32;
        let (user_hint, pass_hint) = if layout.is_register {
            (AutofillHint::NewUsername, AutofillHint::NewPassword)
        } else {
            (AutofillHint::Username, AutofillHint::Password)
        };
        let mut fields = Vec::with_capacity(3);
        let server_rect = snap_rect_px(layout.server_url_rect);
        if has_non_empty_rect(server_rect) {
            fields.push(ImeFieldSpec {
                id: ImeFieldId::AuthServerUrl,
                layer: ImeLayer::Screen(ScreenId::Auth),
                rect_px: server_rect,
                text: layout.server_url.to_owned(),
                placeholder: "https://rudis.example.com".to_owned(),
                input_type: ImeInputType::Url,
                ime_action: ImeAction::Next,
                autofill_hint: AutofillHint::None,
                focused: layout.focused == Some(ImeFieldId::AuthServerUrl),
                multiline: false,
                min_height_px: h,
                max_height_px: h,
            });
        }
        let user_rect = snap_rect_px(layout.username_rect);
        if has_non_empty_rect(user_rect) {
            fields.push(ImeFieldSpec {
                id: ImeFieldId::AuthUsername,
                layer: ImeLayer::Screen(ScreenId::Auth),
                rect_px: user_rect,
                text: layout.username.to_owned(),
                placeholder: "Ваш логин".to_owned(),
                input_type: ImeInputType::Username,
                ime_action: ImeAction::Next,
                autofill_hint: user_hint,
                focused: layout.focused == Some(ImeFieldId::AuthUsername),
                multiline: false,
                min_height_px: h,
                max_height_px: h,
            });
        }
        let pass_rect = snap_rect_px(layout.password_rect);
        if has_non_empty_rect(pass_rect) {
            fields.push(ImeFieldSpec {
                id: ImeFieldId::AuthPassword,
                layer: ImeLayer::Screen(ScreenId::Auth),
                rect_px: pass_rect,
                text: layout.password.to_owned(),
                placeholder: "Пароль".to_owned(),
                input_type: ImeInputType::Password,
                ime_action: if layout.is_register {
                    ImeAction::Next
                } else {
                    ImeAction::Done
                },
                autofill_hint: pass_hint,
                focused: layout.focused == Some(ImeFieldId::AuthPassword),
                multiline: false,
                min_height_px: h,
                max_height_px: h,
            });
        }
        fields
    }
}

#[inline]
pub(crate) fn has_non_empty_rect(r: Rect) -> bool {
    r.x.is_finite()
        && r.y.is_finite()
        && r.w.is_finite()
        && r.h.is_finite()
        && r.w > 0.0
        && r.h > 0.0
}

#[inline]
fn snap_rect_px(r: Rect) -> Rect {
    Rect::new(r.x.round(), r.y.round(), r.w.round(), r.h.round())
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    fn sample_field(id: ImeFieldId, layer: ImeLayer) -> ImeFieldSpec {
        ImeFieldSpec {
            id,
            layer,
            rect_px: Rect::new(16.0, 100.0, 400.0, 88.0),
            text: String::new(),
            placeholder: String::new(),
            input_type: ImeInputType::Text,
            ime_action: ImeAction::None,
            autofill_hint: AutofillHint::None,
            focused: false,
            multiline: false,
            min_height_px: 88,
            max_height_px: 88,
        }
    }

    #[test]
    fn test_ime_layer_scoped_hides_chat_composer_when_sheet_or_viewer_on_top() {
        let chat_id = Uuid::new_v4();
        let mut stack = ScreenStack::new(ScreenId::Chats);
        stack.push_screen(ScreenId::Chat(chat_id));
        let ime = ImeController::new();

        let candidates = vec![
            sample_field(
                ImeFieldId::ChatComposer,
                ImeLayer::Screen(ScreenId::Chat(chat_id)),
            ),
            sample_field(
                ImeFieldId::SheetChatSearch,
                ImeLayer::BottomSheet(BottomSheetKind::ChatMembersAndSearch),
            ),
        ];

        // On Chat screen without overlays: only ChatComposer is visible.
        let active = ime.filter_fields_for_top_layer(&stack, candidates.clone());
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, ImeFieldId::ChatComposer);

        // With BottomSheet on top: ChatComposer is hidden, SheetChatSearch is visible.
        stack.open_bottom_sheet(BottomSheetKind::ChatMembersAndSearch, 1_000);
        let active = ime.filter_fields_for_top_layer(&stack, candidates.clone());
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, ImeFieldId::SheetChatSearch);

        // Dismiss sheet and push MediaViewer: all fields hidden (View.GONE).
        stack.on_back();
        stack.push_screen(ScreenId::MediaViewer);
        let active = ime.filter_fields_for_top_layer(&stack, candidates);
        assert!(active.is_empty());
    }

    #[test]
    fn test_ime_auth_exposes_stable_autofill_fields_and_picker_search_rises_above_ime() {
        let auth_fields = ImeController::build_auth_autofill_fields(&AuthImeLayout {
            server_url_rect: Rect::new(32.0, 200.0, 760.0, 88.0),
            username_rect: Rect::new(32.0, 320.0, 760.0, 88.0),
            password_rect: Rect::new(32.0, 440.0, 760.0, 88.0),
            server_url: "https://chat.example.com",
            username: "sergey",
            password: "",
            is_register: false,
            focused: Some(ImeFieldId::AuthUsername),
            scale: 2.0,
        });
        assert_eq!(auth_fields.len(), 3);
        assert_eq!(auth_fields[0].id, ImeFieldId::AuthServerUrl);
        assert_eq!(auth_fields[1].autofill_hint, AutofillHint::Username);
        assert_eq!(auth_fields[2].autofill_hint, AutofillHint::Password);

        // Default IME height is 320 dp => 640 px at scale 2.0.
        let mut ime = ImeController::new();
        assert_eq!(ime.effective_ime_height_px(2.0), 640);

        // When keyboard appears (700 px) and PickerSearch is focused, picker rises above IME.
        ime.set_picker_open(true);
        ime.on_ime_inset(700);
        assert_eq!(ime.effective_ime_height_px(2.0), 700);

        let closed_search_rect = ime.picker_panel_rect_px(824, 1830, 48, 2.0);
        assert_eq!(closed_search_rect.h, 700.0);
        assert_eq!(closed_search_rect.bottom(), 1830.0);

        ime.set_focused_field(Some(ImeFieldId::PickerSearch));
        let search_rect = ime.picker_panel_rect_px(824, 1830, 48, 2.0);
        assert_eq!(search_rect.bottom(), 1830.0 - 700.0);
        assert!(search_rect.y < closed_search_rect.y);
    }
}
