use super::*;

#[derive(Clone, Copy)]
pub(super) struct CanvasMenu {
    at: Point<Pixels>,
    pub(super) position: DocPoint,
    pub(super) can_paste: bool,
}
impl NotesView {
    pub(super) fn open_canvas_menu(
        &mut self,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.library_open || self.blocking_overlay() || self.controller.loading_note() {
            return;
        }
        let Some(bounds) = self.canvas_bounds else {
            return;
        };
        self.finish_inline_text(window, cx);
        self.controller.finish();
        self.dismiss_popovers();
        let position = self
            .controller
            .session()
            .viewport
            .to_document(DocPoint::new(
                f32::from(at.x - bounds.origin.x),
                f32::from(at.y - bounds.origin.y),
            ));
        self.controller.select_for_context_menu(position);
        // The clipboard is read asynchronously; Paste enables once it has
        // something Folio can insert.
        let can_paste = false;
        if !self.controller.read_only() {
            cx.read_clipboard(|this, content, _, _| {
                let available = !content.text().is_empty() || content.image().is_some();
                if let Some(menu) = &mut this.canvas_menu {
                    menu.can_paste = available;
                    if available && this.controller.session().selection.is_empty() {
                        this.menu_focus = Some("canvas-paste".into());
                    }
                }
            });
        }
        self.canvas_menu = Some(CanvasMenu {
            at,
            position,
            can_paste,
        });
        self.focus.focus(window);
        self.menu_focus = if !self.controller.session().selection.is_empty() {
            Some("canvas-copy".into())
        } else if !self.controller.page().objects.is_empty() {
            Some("canvas-select-all".into())
        } else {
            None
        };
        cx.stop_propagation();
        cx.notify();
    }
    pub(super) fn canvas_menu_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let menu = self.canvas_menu.unwrap();
        let theme = Theme::new(&self.controller.settings);
        let size = window.viewport_size();
        let width = 224.;
        let height = 5. * 42. + 14.;
        let at = (f32::from(menu.at.x), f32::from(menu.at.y));
        let left = at.0.clamp(8., (f32::from(size.width) - width - 8.).max(8.));
        let top = at.1.clamp(8., (f32::from(size.height) - height - 8.).max(8.));
        let mut panel = div()
            .id("canvas-context-menu")
            .occlude()
            .absolute()
            .left(px(left))
            .top(px(top))
            .grows_from_point(at, (left, top, width, height))
            .occlude()
            .occlude()
            .w(px(width))
            .p_1()
            .flex()
            .flex_col()
            .rounded(px(theme.corner_md()))
            .glass(theme, theme.popover)
            .shadow_md();
        let item = |this: &Self,
                    id: &'static str,
                    label: &'static str,
                    keys: &'static str,
                    kind: Icon,
                    cx: &mut Context<Self>,
                    action: fn(&mut Self, DocPoint, &mut Context<Self>)| {
            this.control(
                id,
                label,
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(icon(kind, theme.ink).size(rems(1.125)))
                    .child(div().flex_1().child(label))
                    .child(div().text_xs().text_color(rgb(theme.muted)).child(keys))
                    .into_any_element(),
                false,
                cx,
                move |this, window, cx| {
                    this.canvas_menu = None;
                    action(this, menu.position, cx);
                    this.focus.focus(window);
                },
            )
            .w_full()
            .justify_start()
            .text_sm()
            .px_3()
            .py_2()
            .min_h(rems(2.5))
            .rounded(px(theme.radius))
            .bg(transparent_black())
            .hover(move |s| s.bg(theme.tint(1.)))
        };
        panel = panel
            .child(item(
                self,
                "canvas-cut",
                "Cut",
                "Ctrl+X",
                Icon::Cut,
                cx,
                |this, _, cx| this.copy(true, cx),
            ))
            .child(item(
                self,
                "canvas-copy",
                "Copy",
                "Ctrl+C",
                Icon::Copy,
                cx,
                |this, _, cx| this.copy(false, cx),
            ))
            .child(item(
                self,
                "canvas-paste",
                "Paste",
                "Ctrl+V",
                Icon::Paste,
                cx,
                |this, position, cx| this.paste_at(Some(position), cx),
            ))
            .child(item(
                self,
                "canvas-delete",
                "Delete",
                "Delete",
                Icon::Trash,
                cx,
                |this, _, _| this.controller.delete_selection(),
            ))
            .child(div().h(px(1.)).mx_2().my_1().bg(theme.border))
            .child(item(
                self,
                "canvas-select-all",
                "Select all",
                "Ctrl+A",
                Icon::Lasso,
                cx,
                |this, _, _| this.controller.select_all(),
            ));
        panel
    }
}
