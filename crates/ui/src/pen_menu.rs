//! Focused pen choices with separate tuning and preset-management views.
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Section {
    #[default]
    Pen,
    Settings,
    Presets,
}

pub(super) fn quick_presets(
    presets: &[folio_app::PenPreset],
    style: &folio_document::PenStyle,
) -> Vec<folio_app::PenPreset> {
    let mut visible: Vec<_> = presets.iter().take(3).cloned().collect();
    if let Some(active) = presets.iter().find(|preset| &preset.style == style)
        && !visible.iter().any(|preset| preset.id == active.id)
    {
        visible.pop();
        visible.push(active.clone());
    }
    visible
}

/// A numeric pen setting adjusted with −/+ steppers.
#[derive(Clone, Copy)]
pub(super) enum PenSetting {
    Width,
    Opacity,
    Stabilization,
    PressureResponse,
}
impl PenSetting {
    const ALL: [Self; 4] = [
        Self::Width,
        Self::Opacity,
        Self::Stabilization,
        Self::PressureResponse,
    ];
    fn label(self) -> &'static str {
        match self {
            Self::Width => "Width",
            Self::Opacity => "Opacity",
            Self::Stabilization => "Stabilization",
            Self::PressureResponse => "Pressure response",
        }
    }
    /// Lowercase name used in the steppers' accessible labels.
    fn description(self) -> &'static str {
        match self {
            Self::Width => "stroke width",
            Self::Opacity => "opacity",
            Self::Stabilization => "stabilization",
            Self::PressureResponse => "pressure response",
        }
    }
    pub(super) fn value(self, style: &folio_document::PenStyle) -> String {
        match self {
            Self::Width => format!("{:.1} px", style.width),
            Self::Opacity => format!("{:.0}%", style.opacity * 100.),
            Self::Stabilization => format!("{:.0}%", style.stabilization * 100.),
            Self::PressureResponse => format!("{:.1}", style.pressure_gamma),
        }
    }
    fn numeric(self, style: &folio_document::PenStyle) -> f64 {
        match self {
            Self::Width => style.width as f64,
            Self::Opacity => (style.opacity * 100.).round() as f64,
            Self::Stabilization => (style.stabilization * 100.).round() as f64,
            Self::PressureResponse => style.pressure_gamma as f64,
        }
    }
    /// Step the setting up (`sign` = 1) or down (`sign` = -1) within its range.
    fn adjust(self, style: &mut folio_document::PenStyle, sign: f32) {
        let round2 = |v: f32| (v * 100.).round() / 100.;
        match self {
            Self::Width => style.width = round2((style.width + sign * 0.5).clamp(0.5, 50.)),
            Self::Opacity => style.opacity = round2((style.opacity + sign * 0.1).clamp(0.1, 1.)),
            Self::Stabilization => {
                style.stabilization = round2((style.stabilization + sign * 0.1).clamp(0., 0.9))
            }
            Self::PressureResponse => {
                style.pressure_gamma = round2((style.pressure_gamma + sign * 0.1).clamp(0.2, 3.))
            }
        }
    }
}

impl NotesView {
    /// A "−" or "+" button for `setting`. Its id ("minus-0", "plus-0", …)
    /// identifies the setting by position.
    pub(super) fn pen_stepper(
        &self,
        setting: PenSetting,
        increase: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let index = setting as usize;
        let (id, symbol, verb, sign) = if increase {
            (format!("plus-{index}"), "+", "Increase", 1.)
        } else {
            (format!("minus-{index}"), "−", "Decrease", -1.)
        };
        self.control(
            id,
            format!("{verb} {}", setting.description()),
            div().min_w_0().truncate().child(symbol).into_any_element(),
            false,
            cx,
            move |this, _, _| {
                setting.adjust(&mut this.controller.style, sign);
                this.controller.store_settings();
            },
        )
    }
    pub(super) fn apply_pen_preset(&mut self, id: Id) {
        if self.controller.style.tool != InkTool::Highlighter
            && self
                .controller
                .settings
                .pen_presets
                .iter()
                .any(|preset| preset.id == id && preset.style.tool == InkTool::Highlighter)
        {
            self.writing_style = Some(self.controller.style.clone());
        }
        self.controller.apply_preset(id);
        self.pen_preset_target = Some(id);
        self.region_selection = None;
    }

    pub(super) fn pen_menu(&mut self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::new(&self.controller.settings);
        let mut panel = div()
            .flex()
            .flex_col()
            .gap_1()
            .id(format!("pen-page-{:?}", self.pen_menu_section))
            .page_in(self.pen_menu_section != Section::Pen);
        if self.pen_menu_section != Section::Pen {
            panel = panel.child(
                self.control(
                    "pen-menu-back",
                    "Back to pens",
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(icon(Icon::Back, theme.muted))
                        .child("Pen")
                        .into_any_element(),
                    false,
                    cx,
                    |this, _, _| this.pen_menu_section = Section::Pen,
                )
                .w_full()
                .justify_start()
                .min_h_0()
                .py_1(),
            );
        }
        match self.pen_menu_section {
            Section::Pen => {
                panel = panel.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_xs()
                        .text_color(rgb(theme.muted))
                        .child("Pen type"),
                );
                for (id, label, tool, kind) in [
                    ("ballpoint", "Ballpoint", InkTool::Ballpoint, Icon::Pen),
                    ("fountain", "Fountain", InkTool::Fountain, Icon::Fountain),
                    ("pencil", "Pencil", InkTool::Pencil, Icon::Pencil),
                    ("marker", "Marker", InkTool::Marker, Icon::Marker),
                    (
                        "highlighter",
                        "Highlighter",
                        InkTool::Highlighter,
                        Icon::Highlighter,
                    ),
                ] {
                    let active = self.controller.style.tool == tool;
                    // A short sample stroke shows how each pen marks.
                    let (thickness, color) = match tool {
                        InkTool::Ballpoint => (2., rgb(theme.ink)),
                        InkTool::Fountain => (3., rgb(theme.ink)),
                        InkTool::Pencil => (2.5, rgba((theme.ink << 8) | 0xb3)),
                        InkTool::Marker => (5., rgb(theme.ink)),
                        _ => (9., rgba(0xfacc158c)),
                    };
                    // Fountain tapers, pencil is grainy; the rest are even.
                    let sample = match tool {
                        InkTool::Fountain => [1., 2., 3., 3.5, 3., 2., 1.]
                            .into_iter()
                            .fold(div().w(px(30.)).flex().items_center(), |row, h| {
                                row.child(div().w(px(30. / 7.)).h(px(h)).bg(color))
                            }),
                        InkTool::Pencil => (0..8).fold(
                            div().w(px(30.)).flex().items_center().gap(px(1.)),
                            |row, i| {
                                row.child(
                                    div()
                                        .w(px(2.75))
                                        .h(px(if i % 2 == 0 { 2.5 } else { 2. }))
                                        .bg(color),
                                )
                            },
                        ),
                        _ => div().w(px(30.)).h(px(thickness)).rounded_full().bg(color),
                    }
                    .flex_shrink_0();
                    panel = panel.child(
                        self.control(
                            format!("pen-type-{id}"),
                            label,
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(icon(kind, theme.muted))
                                .child(div().flex_1().child(label))
                                .child(sample)
                                .child(div().w(rems(0.25)))
                                .child(if active {
                                    icon(Icon::Check, theme.ink).into_any_element()
                                } else {
                                    // Same width as the check, so samples align.
                                    div().size(rems(1.375)).flex_shrink_0().into_any_element()
                                })
                                .into_any_element(),
                            active,
                            cx,
                            move |this, window, _| {
                                if tool == InkTool::Highlighter
                                    && this.controller.style.tool != InkTool::Highlighter
                                {
                                    this.writing_style = Some(this.controller.style.clone());
                                }
                                this.controller.set_ink_tool(tool);
                                this.dismiss_popovers();
                                this.focus.focus(window);
                            },
                        )
                        .w_full()
                        .justify_start()
                        .min_h_0()
                        .py_1()
                        .px_2(),
                    );
                }
                let presets = quick_presets(
                    &self.controller.settings.pen_presets,
                    &self.controller.style,
                );
                if !presets.is_empty() {
                    panel = panel.child(
                        div()
                            .px_2()
                            .pt_3()
                            .pb_1()
                            .text_xs()
                            .text_color(rgb(theme.muted))
                            .child("Saved presets"),
                    );
                    for preset in presets {
                        let active = preset.style == self.controller.style;
                        panel = panel.child(self.compact_preset_row(&preset, active, true, cx));
                    }
                }
                panel = panel.child(div().h(px(1.)).my_2().bg(theme.border));
                for (id, label, section, kind) in [
                    (
                        "pen-menu-settings",
                        "Pen settings",
                        Section::Settings,
                        Icon::Settings,
                    ),
                    (
                        "pen-menu-presets",
                        "Manage presets",
                        Section::Presets,
                        Icon::Bookmark,
                    ),
                ] {
                    panel = panel.child(
                        self.control(
                            id,
                            label,
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(icon(kind, theme.muted))
                                .child(div().flex_1().child(label))
                                .child(icon(Icon::Forward, theme.muted))
                                .into_any_element(),
                            false,
                            cx,
                            move |this, _, _| this.pen_menu_section = section,
                        )
                        .w_full()
                        .justify_start()
                        .min_h_0()
                        .py_1()
                        .px_2(),
                    );
                }
            }
            Section::Settings => {
                panel = panel.child(
                    div()
                        .px_2()
                        .py_2()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Pen settings"),
                );
                for setting in PenSetting::ALL {
                    panel = panel.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px_2()
                            .text_sm()
                            .child(setting.label())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        self.pen_stepper(setting, false, cx)
                                            .min_h_0()
                                            .px_2()
                                            .py_1(),
                                    )
                                    .child(
                                        div()
                                            .min_w(rems(3.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(rolling_text(
                                                &format!("pen-setting-{}", setting as usize),
                                                &setting.value(&self.controller.style),
                                                setting.numeric(&self.controller.style),
                                            )),
                                    )
                                    .child(
                                        self.pen_stepper(setting, true, cx).min_h_0().px_2().py_1(),
                                    ),
                            ),
                    );
                }
                panel = panel.child(
                    self.control(
                        "pen-custom-color",
                        "Custom color…",
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div().size(rems(1.)).rounded_full().bg(rgb(self
                                    .controller
                                    .style
                                    .color
                                    .rgb())),
                            )
                            .child("Custom color…")
                            .into_any_element(),
                        false,
                        cx,
                        |this, w, cx| this.modal_in_menu(MenuHost::Popover, Modal::Color, w, cx),
                    )
                    .w_full()
                    .justify_start(),
                );
                if !self.controller.settings.recent_colors.is_empty() {
                    let mut recent = div().flex().flex_wrap().gap_1();
                    for color in self.controller.settings.recent_colors.clone() {
                        recent = recent.child(
                            self.control(
                                format!("recent-{}", color.rgb()),
                                format!("Use recent ink color {}", color.hex()),
                                div()
                                    .size(rems(1.))
                                    .rounded_full()
                                    .bg(rgb(color.rgb()))
                                    .into_any_element(),
                                self.controller.style.color == color,
                                cx,
                                move |this, _, _| this.controller.set_color(color),
                            )
                            .size(rems(2.))
                            .min_h_0()
                            .p_1(),
                        );
                    }
                    panel = panel
                        .child(
                            div()
                                .px_2()
                                .pt_2()
                                .text_xs()
                                .text_color(rgb(theme.muted))
                                .child("Recent colors"),
                        )
                        .child(recent);
                }
            }
            Section::Presets => {
                panel = panel.child(
                    div()
                        .px_2()
                        .py_2()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Saved presets"),
                );
                panel = panel.child(self.preset_controls(cx)).child(
                    self.button(
                        "save-preset",
                        "Save current pen as preset…",
                        false,
                        cx,
                        |this, w, cx| this.modal_in_menu(MenuHost::Popover, Modal::SavePreset, w, cx),
                    )
                    .w_full()
                    .justify_start(),
                );
            }
        }
        panel
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;
    #[test]
    fn quick_choices_are_bounded_and_include_the_active_preset_without_reordering_saved_data() {
        let presets: Vec<_> = (0..12)
            .map(|i| folio_app::PenPreset {
                id: Id::new_v4(),
                name: format!("Preset {i}"),
                style: folio_document::PenStyle {
                    width: i as f32 + 1.,
                    ..Default::default()
                },
            })
            .collect();
        let original_ids: Vec<_> = presets.iter().map(|p| p.id).collect();
        let visible = quick_presets(&presets, &presets[10].style);
        assert_eq!(visible.len(), 3);
        assert!(visible.iter().any(|p| p.id == presets[10].id));
        assert_eq!(
            presets.iter().map(|p| p.id).collect::<Vec<_>>(),
            original_ids
        );
        assert_eq!(quick_presets(&presets[..2], &presets[1].style).len(), 2);
        assert!(quick_presets(&[], &presets[0].style).is_empty());
    }
}
