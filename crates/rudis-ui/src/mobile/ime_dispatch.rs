//! IME event dispatch (`on_ime_text`, `on_ime_submit`, `on_field_height`,
//! `on_field_focus`) and `scroll_into_view` coordination for [`MobileUi`].

use rudis_core::ui_contract::AppStateSnapshot;

use crate::auth_screen::AuthTab;

use super::MobileUi;
use super::ime::{ImeFieldId, ImeFieldSpec};
use super::stack::{BottomSheetKind, OverlayKind, ScreenId};

impl MobileUi {
    /// Applies edited text coming back from a native Android `EditText`.
    pub fn on_ime_text(&mut self, field_id: ImeFieldId, text: String) {
        if field_id == ImeFieldId::AuthServerUrl
            && let Some(cmd) = self.auth.on_server_url_edited(&text)
        {
            self.pending_commands.push(cmd);
        } else if field_id == ImeFieldId::ChatComposer && text.is_empty() {
            self.chat.clear_measured_composer_height();
        } else if field_id == ImeFieldId::PickerSearch {
            self.picker
                .on_search_edited(&text, self.last_frame_time_nanos);
        } else if field_id == ImeFieldId::SheetChatSearch
            && let ScreenId::Chat(chat_id) = self.stack.current_screen()
            && let Some(cmd) = self.chat.on_sheet_search_edited(chat_id, &text)
        {
            self.pending_commands.push(cmd);
        } else if matches!(
            field_id,
            ImeFieldId::SettingsUpgradeUsername | ImeFieldId::SettingsUpgradePassword
        ) {
            self.settings.clear_guest_upgrade_error();
        }
        self.ime_texts.insert(field_id, text);
    }

    /// Handles IME action submit (`Done` / `Next` / `Search`) from a native `EditText`.
    pub fn on_ime_submit(&mut self, field_id: ImeFieldId) {
        match field_id {
            ImeFieldId::AuthServerUrl if self.stack.current_screen() == ScreenId::Auth => {
                let next = match self.auth.active_tab() {
                    AuthTab::Login => ImeFieldId::AuthUsername,
                    AuthTab::Guest | AuthTab::Register => ImeFieldId::AuthDisplayName,
                };
                self.focus_and_scroll(next);
            }
            ImeFieldId::AuthDisplayName if self.stack.current_screen() == ScreenId::Auth => {
                match self.auth.active_tab() {
                    AuthTab::Register => self.focus_and_scroll(ImeFieldId::AuthUsername),
                    AuthTab::Guest => {
                        if self.auth.is_invite_required_cached()
                            && self.ime_text(ImeFieldId::AuthInviteCode).trim().is_empty()
                        {
                            self.focus_and_scroll(ImeFieldId::AuthInviteCode);
                        } else {
                            self.submit_auth_form();
                        }
                    }
                    AuthTab::Login => {}
                }
            }
            ImeFieldId::AuthUsername if self.stack.current_screen() == ScreenId::Auth => {
                self.focus_and_scroll(ImeFieldId::AuthPassword);
            }
            ImeFieldId::AuthPassword if self.stack.current_screen() == ScreenId::Auth => {
                if self.auth.active_tab() == AuthTab::Register
                    && self.auth.is_invite_visible_cached()
                {
                    self.focus_and_scroll(ImeFieldId::AuthInviteCode);
                } else {
                    self.submit_auth_form();
                }
            }
            ImeFieldId::AuthInviteCode if self.stack.current_screen() == ScreenId::Auth => {
                self.submit_auth_form();
            }
            ImeFieldId::ChatsSearch
            | ImeFieldId::SheetNewChatSearch
            | ImeFieldId::SettingsDisplayName => {
                self.ime.set_focused_field(None);
            }
            ImeFieldId::SheetChatSearch => {
                if let ScreenId::Chat(chat_id) = self.stack.current_screen()
                    && let Some(cmd) = self
                        .chat
                        .on_sheet_search_edited(chat_id, self.ime_text(ImeFieldId::SheetChatSearch))
                {
                    self.pending_commands.push(cmd);
                }
                self.ime.set_focused_field(None);
            }
            ImeFieldId::PickerSearch => {
                if self.ime.is_picker_open()
                    && let Some(cmd) = self.picker.flush_pending_search()
                {
                    self.pending_commands.push(cmd);
                }
                self.ime.set_focused_field(None);
            }
            ImeFieldId::SheetNewGroupTitle
                if self.stack.current_screen() == ScreenId::Chats
                    && self.is_new_chat_sheet_open() =>
            {
                let out = self.chats.submit_create_group(&self.ime_texts);
                self.arm_pending_created_chat(&out.commands, self.last_frame_time_nanos);
                self.pending_commands.extend(out.commands);
                self.pending_shell_effects.extend(out.shell_effects);
                if out.close_sheet {
                    let _ = self.dismiss_top_overlay();
                }
                if out.clear_sheet_fields {
                    self.ime_texts.remove(&ImeFieldId::SheetNewChatSearch);
                    self.ime_texts.remove(&ImeFieldId::SheetNewGroupTitle);
                }
            }
            ImeFieldId::SettingsUpgradeUsername
                if self.stack.current_screen() == ScreenId::Settings =>
            {
                self.focus_and_scroll(ImeFieldId::SettingsUpgradePassword);
            }
            ImeFieldId::SettingsUpgradePassword
                if self.stack.current_screen() == ScreenId::Settings =>
            {
                let out = self.settings.submit_guest_upgrade(&self.ime_texts);
                self.pending_commands.extend(out.commands);
                self.pending_shell_effects.extend(out.shell_effects);
                if out.clear_upgrade_fields {
                    self.clear_settings_upgrade_ime();
                }
                if let Some(focus) = out.focus_field {
                    self.ime.set_focused_field(focus);
                    if focus.is_some() {
                        self.scroll_focused_field_into_view();
                    }
                }
            }
            ImeFieldId::ChatComposer => {}
            _ => {}
        }
    }

    /// Records the measured physical pixel height reported by a native multiline
    /// `EditText` (currently [`ImeFieldId::ChatComposer`]).
    pub fn on_field_height(&mut self, field_id: ImeFieldId, height_px: f32) {
        if field_id == ImeFieldId::ChatComposer {
            self.chat
                .set_measured_composer_height_px(Some(height_px), self.scale);
        }
    }

    /// Synchronizes native `EditText` focus transitions back into Rust.
    ///
    /// When `focused == false`, only clears focus if `field_id` is still the
    /// currently focused field (so a delayed blur from field A does not clear
    /// focus that already moved to field B).
    pub fn on_field_focus(&mut self, field_id: ImeFieldId, focused: bool) {
        if focused {
            if !self.is_field_in_active_layer(field_id) {
                return;
            }
            if field_id == ImeFieldId::ChatComposer && self.ime.is_picker_open() {
                self.close_picker();
            }
            self.ime.set_focused_field(Some(field_id));
            self.scroller.abort();
            self.fling_in_picker = false;
            self.scroll_focused_field_into_view();
        } else if self.ime.focused_field() == Some(field_id) {
            self.ime.set_focused_field(None);
        }
    }

    fn is_field_in_active_layer(&self, field_id: ImeFieldId) -> bool {
        if let Some(overlay) = self.stack.top_interactive_overlay() {
            return match &overlay.kind {
                OverlayKind::BottomSheet { kind, .. } => match kind {
                    BottomSheetKind::NewChatOrGroup => matches!(
                        field_id,
                        ImeFieldId::SheetNewChatSearch | ImeFieldId::SheetNewGroupTitle
                    ),
                    BottomSheetKind::ChatMembersAndSearch => {
                        field_id == ImeFieldId::SheetChatSearch
                    }
                    _ => false,
                },
                OverlayKind::ContextMenu { .. }
                | OverlayKind::Scrim { .. }
                | OverlayKind::Toast { .. } => false,
            };
        }
        match self.stack.current_screen() {
            ScreenId::Auth => matches!(
                field_id,
                ImeFieldId::AuthServerUrl
                    | ImeFieldId::AuthDisplayName
                    | ImeFieldId::AuthUsername
                    | ImeFieldId::AuthPassword
                    | ImeFieldId::AuthInviteCode
            ),
            ScreenId::Chats => field_id == ImeFieldId::ChatsSearch,
            ScreenId::Chat(_) => {
                field_id == ImeFieldId::ChatComposer
                    || (self.ime.is_picker_open() && field_id == ImeFieldId::PickerSearch)
            }
            ScreenId::Settings => matches!(
                field_id,
                ImeFieldId::SettingsDisplayName
                    | ImeFieldId::SettingsUpgradeUsername
                    | ImeFieldId::SettingsUpgradePassword
            ),
            ScreenId::Call | ScreenId::MediaViewer => false,
        }
    }

    fn focus_and_scroll(&mut self, field_id: ImeFieldId) {
        self.ime.set_focused_field(Some(field_id));
        self.scroller.abort();
        self.fling_in_picker = false;
        self.scroll_focused_field_into_view();
    }

    fn submit_auth_form(&mut self) {
        if let Some(cmd) = self.auth.validate_and_build_submit(&self.ime_texts) {
            self.pending_commands.push(cmd);
            self.ime.set_focused_field(None);
        }
    }

    pub(super) fn scroll_focused_field_into_view(&mut self) {
        let Some(field) = self.ime.focused_field() else {
            return;
        };
        match self.stack.current_screen() {
            ScreenId::Auth if !self.stack.has_interactive_overlay() => {
                let _ = self.auth.scroll_into_view(field, self.insets, self.scale);
            }
            ScreenId::Settings if !self.stack.has_interactive_overlay() => {
                let _ = self
                    .settings
                    .scroll_into_view(field, self.insets, self.scale);
            }
            _ => {}
        }
    }

    pub(super) fn collect_ime_fields(
        &self,
        snapshot: &AppStateSnapshot,
        scale: f32,
    ) -> Vec<ImeFieldSpec> {
        match self.stack.current_screen() {
            ScreenId::Auth => self.auth.collect_ime_fields(
                snapshot,
                &self.ime_texts,
                self.ime.focused_field(),
                scale,
            ),
            ScreenId::Chats => {
                self.chats
                    .collect_ime_fields(&self.ime_texts, self.ime.focused_field(), scale)
            }
            ScreenId::Chat(chat_id) => {
                let mut fields = self.chat.collect_ime_fields(
                    chat_id,
                    &self.ime_texts,
                    self.ime.focused_field(),
                    scale,
                );
                if self.ime.is_picker_open() {
                    fields.extend(self.picker.collect_ime_fields(
                        &self.ime_texts,
                        self.ime.focused_field(),
                        scale,
                    ));
                }
                fields
            }
            ScreenId::Settings => {
                self.settings
                    .collect_ime_fields(&self.ime_texts, self.ime.focused_field(), scale)
            }
            _ => Vec::new(),
        }
    }
}
