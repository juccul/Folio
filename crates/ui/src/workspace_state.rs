use super::*;
impl NotesView {
    pub(super) fn store_workspace(&mut self) {
        let ws = &self.controller.settings.workspace;
        let active_doc = self
            .controller
            .notes
            .iter()
            .any(|n| n.id == self.controller.active && !self.controller.is_bootstrap_document(n.id))
            .then_some(self.controller.active);
        // Fast zero-allocation check: on 99.9% of frames workspace state has not changed.
        if ws.list_view == self.list_view
            && ws.sort_by_name == self.sort_by_name
            && ws.sort_reverse == self.sort_reverse
            && ws.pages_open == self.pages_open
            && ws.library_open == self.library_open
            && ws.active_document == active_doc
            && self.open_tabs.len() <= 128
            && ws.open_tabs.iter().copied().eq(self
                .open_tabs
                .iter()
                .copied()
                .filter(|id| !self.controller.is_bootstrap_document(*id)))
            && ws.current_pages.iter().all(|(id, _)| {
                self.controller
                    .notes
                    .iter()
                    .any(|n| n.id == *id && !self.controller.is_bootstrap_document(n.id))
            })
            && self.controller.sessions.iter().all(|(id, session)| {
                if self.controller.is_bootstrap_document(*id)
                    || !self.controller.notes.iter().any(|n| n.id == *id)
                {
                    true
                } else {
                    ws.current_pages
                        .binary_search_by_key(id, |(note, _)| *note)
                        .ok()
                        .is_some_and(|idx| ws.current_pages[idx].1 == session.page().id)
                }
            })
        {
            return;
        }
        let mut state = self.controller.settings.workspace.clone();
        state.list_view = self.list_view;
        state.sort_by_name = self.sort_by_name;
        state.sort_reverse = self.sort_reverse;
        state.pages_open = self.pages_open;
        state.library_open = self.library_open;
        state.open_tabs = self.open_tabs.iter().rev().take(128).copied().collect();
        state.open_tabs.reverse();
        state
            .open_tabs
            .retain(|id| !self.controller.is_bootstrap_document(*id));
        state.active_document = active_doc;
        state.current_pages.retain(|(id, _)| {
            self.controller
                .notes
                .iter()
                .any(|n| n.id == *id && !self.controller.is_bootstrap_document(n.id))
        });
        for (id, session) in &self.controller.sessions {
            state.current_pages.retain(|(note, _)| note != id);
            if self
                .controller
                .notes
                .iter()
                .any(|n| n.id == *id && !self.controller.is_bootstrap_document(n.id))
            {
                state.current_pages.push((*id, session.page().id));
            }
        }
        state.current_pages.sort_unstable_by_key(|(id, _)| *id);
        state.current_pages.truncate(128);
        if state != self.controller.settings.workspace {
            self.controller.settings.workspace = state;
            self.controller.store_settings();
        }
    }
}
