//! Inline tab-rename editor: begin / key-handle / commit / cancel.

use super::super::*;

/// Snapshot of the inline rename editor for the painter: `(pos, buffer, caret,
/// selection)`, where `caret`/`selection` are char offsets into `buffer`.
pub(crate) type RenameSnapshot = (usize, String, usize, Option<(usize, usize)>);

/// Resolve the live strip position for an active `tab_rename` storing a stable
/// session `tab_id`. Returns `None` if the renamed tab was closed.
pub(crate) fn resolve_tab_rename_pos(tab_order: &[usize], tab_id: usize) -> Option<usize> {
    tab_order.iter().position(|&id| id == tab_id)
}

impl App {
    /// The custom title for the tab at stable position `pos`, if the user set one.
    pub(crate) fn custom_title_at(&self, pos: usize) -> Option<&str> {
        let id = *self.tab_order.get(pos)?;
        if id == self.active_id {
            self.active_custom_title.as_deref()
        } else {
            self.background
                .iter()
                .find(|s| s.id == id)
                .and_then(|s| s.custom_title.as_deref())
        }
    }

    /// Open the inline rename editor for the tab at stable position `pos`, seeding
    /// the buffer from the current custom title (or empty to type a fresh name).
    /// Closes any conflicting overlay and cancels any active IME composition so
    /// the chip editor cleanly owns the keyboard.
    pub(crate) fn begin_tab_rename(&mut self, pos: usize, event_loop: &ActiveEventLoop) {
        let Some(&tab_id) = self.tab_order.get(pos) else {
            return;
        };
        let seed = self.custom_title_at(pos).unwrap_or("").to_string();
        // Cancel any active IME composition and dismiss conflicting overlays so
        // TabRename is never shadowed behind Search/Palette/Hints/Settings/etc.
        self.cancel_ime_composition(Some(event_loop));
        self.dismiss_chrome_menus();
        self.confirm_close = None;
        self.close_help_and_settings_state();
        self.palette = None;
        self.search = None;
        self.hints = None;
        if self.vi.active {
            self.vi_exit(event_loop);
        }
        // Cap the title so a held key / paste can't grow it unbounded.
        // Store stable `tab_id` (not positional `pos`) so tab reorders or
        // background tab exits can never shift the rename onto the wrong tab.
        self.tab_rename = Some((tab_id, gui::TextEdit::with_max_len(&seed, 64)));
        self.force_full_redraw = true;
        self.mark_dirty(event_loop);
    }

    /// Live position in `tab_order` of the tab currently being renamed, if any.
    pub(crate) fn tab_rename_pos(&self) -> Option<usize> {
        let (tab_id, _) = self.tab_rename.as_ref()?;
        resolve_tab_rename_pos(&self.tab_order, *tab_id)
    }

    /// Whether the inline tab-rename editor is currently open for a live tab.
    pub(crate) fn is_renaming_tab(&self) -> bool {
        self.tab_rename_pos().is_some()
    }

    /// Snapshot of the rename editor for the painter (see [`RenameSnapshot`]).
    pub(crate) fn tab_rename_state(&self) -> Option<RenameSnapshot> {
        let pos = self.tab_rename_pos()?;
        let (_, edit) = self.tab_rename.as_ref()?;
        Some((pos, edit.text(), edit.caret(), edit.selection()))
    }

    /// Set (or clear) the custom title of the tab with session id `id`. An
    /// empty/whitespace title clears the override (reverts to the OSC title).
    pub(super) fn set_custom_title_by_id(&mut self, id: usize, title: Option<String>) {
        let title = title.filter(|t| !t.trim().is_empty());
        if id == self.active_id {
            self.active_custom_title = title;
            self.update_window_title();
        } else if let Some(s) = self.background.iter_mut().find(|s| s.id == id) {
            s.custom_title = title;
        }
    }

    /// Commit the inline rename (Enter): apply the buffer as the tab's custom title
    /// and close the editor. An empty buffer clears any existing custom title.
    pub(crate) fn commit_tab_rename(&mut self, event_loop: &ActiveEventLoop) {
        if let Some((tab_id, edit)) = self.tab_rename.take() {
            self.cancel_ime_composition(Some(event_loop));
            self.set_custom_title_by_id(tab_id, Some(edit.text()));
            self.save_session();
            self.force_full_redraw = true;
            self.mark_dirty(event_loop);
        }
    }

    /// Cancel the inline rename (Esc): discard the buffer, keep the prior title.
    pub(crate) fn cancel_tab_rename(&mut self, event_loop: &ActiveEventLoop) {
        if self.tab_rename.take().is_some() {
            self.cancel_ime_composition(Some(event_loop));
            self.force_full_redraw = true;
            self.mark_dirty(event_loop);
        }
    }

    /// Handle a keypress while the inline rename editor is open. Returns `true` if
    /// the key was consumed (it never reaches the child). Enter commits, Esc
    /// cancels; all other editing (caret nav, selection, word-jump, clipboard)
    /// flows through the shared [`gui::TextEdit`] path every glassy field uses.
    pub(crate) fn handle_rename_key(
        &mut self,
        key: &Key,
        text_with_all_modifiers: Option<&str>,
        event_loop: &ActiveEventLoop,
    ) -> bool {
        if !self.is_renaming_tab() {
            self.tab_rename = None;
            return false;
        }
        let action = self.map_overlay_text_key(key, text_with_all_modifiers);
        match action {
            gui::TextInputAction::Cancel => {
                self.cancel_tab_rename(event_loop);
                return true;
            }
            gui::TextInputAction::Submit => {
                self.commit_tab_rename(event_loop);
                return true;
            }
            gui::TextInputAction::None => return false,
            _ => {}
        }
        let paste_text = if matches!(action, gui::TextInputAction::Paste) {
            self.clipboard_text()
        } else {
            None
        };
        self.apply_rename_text_action(action, paste_text.as_deref(), event_loop)
    }

    /// Apply a text/clipboard edit action directly to the active inline tab
    /// rename field (shared by keyboard input, macOS Edit menu, and IME commits).
    pub(crate) fn apply_rename_text_action(
        &mut self,
        action: gui::TextInputAction,
        paste_text: Option<&str>,
        event_loop: &ActiveEventLoop,
    ) -> bool {
        let Some((_, edit)) = self.tab_rename.as_mut() else {
            return false;
        };
        let res = gui::apply_text_action(edit, action, paste_text);
        match &res.clip {
            gui::ClipReq::Copy(s) | gui::ClipReq::Cut(s) => {
                let owned = s.clone();
                self.copy_text_to_clipboard(&owned);
            }
            gui::ClipReq::None | gui::ClipReq::Paste => {}
        }
        self.force_full_redraw = true;
        self.mark_dirty(event_loop);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_tab_rename_pos;

    #[test]
    fn stable_tab_id_tracks_reorder_and_drops_cleanly_on_close() {
        let mut order = vec![10, 20, 30];
        let renaming_id = 20;
        assert_eq!(resolve_tab_rename_pos(&order, renaming_id), Some(1));

        // Closing an earlier tab shifts position 1 -> 0 without drifting to tab 30.
        order.remove(0);
        assert_eq!(order, vec![20, 30]);
        assert_eq!(resolve_tab_rename_pos(&order, renaming_id), Some(0));

        // Reordering moves tab 20 to slot 1; lookup still finds tab 20.
        order.swap(0, 1);
        assert_eq!(order, vec![30, 20]);
        assert_eq!(resolve_tab_rename_pos(&order, renaming_id), Some(1));

        // Closing the renamed tab itself resolves to None (never traps keyboard).
        order.remove(1);
        assert_eq!(resolve_tab_rename_pos(&order, renaming_id), None);
    }
}
