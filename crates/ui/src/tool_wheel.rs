//! A radial tool picker: press W, the pen's lower barrel button or a
//! tablet-pad button set to `wheel`. Pointing at a tool highlights it;
//! clicking or tapping it, or Enter on a focused tool, chooses it. So does
//! holding the key or button that opened the wheel, pointing at a tool and
//! letting go; a quick press leaves the wheel open. Escape, W, the barrel
//! button or a press elsewhere closes it.
use super::*;
use std::f32::consts::{PI, TAU};

/// Outer radius of the wheel for up to six tools, at 1× interface scale.
const RADIUS: f32 = 106.;
/// The ring of tool segments lies between these radii for up to six tools.
const RING_OUTER: f32 = 100.;
const RING_INNER: f32 = 45.;
/// Radius of the hub that names the aimed tool, for up to six tools.
const HUB: f32 = 39.;
/// Width of the clear gap between neighboring segments.
const GAP: f32 = 4.;
/// Movement within this radius of the center chooses nothing, for up to six tools.
const DEAD_ZONE: f32 = 28.;
/// The `TabletEvent::buttons` bit of the pen's lower barrel button
/// (BTN_STYLUS on Wayland, button 2 on X11, the barrel on Windows). The
/// upper button erases.
const WHEEL_PEN_BUTTON: u32 = 1;

/// Wheel geometry at 1× interface scale, widening gently past six slots so
/// segments, icons and the hub stay legible.
#[derive(Clone, Copy, Debug)]
struct WheelLayout {
    radius: f32,
    ring_outer: f32,
    ring_inner: f32,
    hub: f32,
    dead_zone: f32,
}
impl WheelLayout {
    fn for_count(count: usize) -> Self {
        let extra = count.saturating_sub(6) as f32 * 4.;
        Self {
            radius: RADIUS + extra,
            ring_outer: RING_OUTER + extra,
            ring_inner: RING_INNER + extra * 0.85,
            hub: HUB + extra * 0.65,
            dead_zone: DEAD_ZONE + extra * 0.5,
        }
    }
    #[cfg(test)]
    fn ring_mid(self) -> f32 {
        (self.ring_inner + self.ring_outer) / 2.
    }
    fn reached(self, distance: f32) -> bool {
        distance >= self.ring_inner
    }
}

/// The icon for a specific pen type across the toolbar, pen menu and wheel.
pub(super) fn ink_tool_icon(tool: InkTool) -> Icon {
    match tool {
        InkTool::Ballpoint => Icon::Pen,
        InkTool::Fountain => Icon::Fountain,
        InkTool::Pencil => Icon::Pencil,
        InkTool::Marker => Icon::Marker,
        InkTool::Highlighter => Icon::Highlighter,
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ToolWheel {
    /// Center in window coordinates.
    center: Point<Pixels>,
    /// Where the pointer was when the wheel opened.
    opened_at: Point<Pixels>,
    /// The tool slot the pointer points at, before it reaches the ring.
    aimed: Option<usize>,
    /// The pointer's clockwise angle from the top while it aims.
    pointing: Option<f32>,
    /// Arrow keys or Tab moved focus, so the focused tool is highlighted.
    keyboard: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WheelTool {
    Pen,
    Eraser,
    Select,
    Shapes,
    Text,
    Pan,
    Ballpoint,
    Fountain,
    Pencil,
    Marker,
    Highlighter,
}
impl WheelTool {
    /// General tools the wheel can show, in their default order.
    pub(super) const TOOLS: [Self; 6] = [
        Self::Pen,
        Self::Eraser,
        Self::Select,
        Self::Pan,
        Self::Text,
        Self::Shapes,
    ];
    /// Specific pen types the wheel can show, in pen-menu order.
    pub(super) const PEN_TYPES: [Self; 5] = [
        Self::Ballpoint,
        Self::Fountain,
        Self::Pencil,
        Self::Marker,
        Self::Highlighter,
    ];
    /// Every tool and pen type the wheel can show, in the default order.
    pub(super) const ALL: [Self; 11] = [
        Self::Pen,
        Self::Eraser,
        Self::Select,
        Self::Pan,
        Self::Text,
        Self::Shapes,
        Self::Ballpoint,
        Self::Fountain,
        Self::Pencil,
        Self::Marker,
        Self::Highlighter,
    ];
    /// The name saved in [`folio_app::Settings::wheel_tools`].
    pub(super) fn slug(self) -> &'static str {
        match self {
            Self::Pen => "pen",
            Self::Eraser => "eraser",
            Self::Select => "select",
            Self::Shapes => "shapes",
            Self::Text => "text",
            Self::Pan => "pan",
            Self::Ballpoint => "ballpoint",
            Self::Fountain => "fountain",
            Self::Pencil => "pencil",
            Self::Marker => "marker",
            Self::Highlighter => "highlighter",
        }
    }
    /// The saved tools, falling back to the defaults if fewer than two are
    /// known.
    pub(super) fn from_slugs(slugs: &[String]) -> Vec<Self> {
        let mut tools: Vec<Self> = Vec::new();
        for slug in slugs {
            if let Some(tool) = Self::ALL.into_iter().find(|tool| tool.slug() == slug)
                && !tools.contains(&tool)
            {
                tools.push(tool);
            }
        }
        if tools.len() < folio_app::MIN_WHEEL_TOOLS {
            return Self::from_slugs(&folio_app::Settings::default().wheel_tools);
        }
        tools
    }
    fn key(self) -> &'static str {
        match self {
            Self::Pen => "wheel-pen",
            Self::Eraser => "wheel-eraser",
            Self::Select => "wheel-select",
            Self::Shapes => "wheel-shapes",
            Self::Text => "wheel-text",
            Self::Pan => "wheel-pan",
            Self::Ballpoint => "wheel-ballpoint",
            Self::Fountain => "wheel-fountain",
            Self::Pencil => "wheel-pencil",
            Self::Marker => "wheel-marker",
            Self::Highlighter => "wheel-highlighter",
        }
    }
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Pen => "Pen",
            Self::Eraser => "Eraser",
            Self::Select => "Select",
            Self::Shapes => "Shapes",
            Self::Text => "Text",
            Self::Pan => "Pan",
            Self::Ballpoint => "Ballpoint",
            Self::Fountain => "Fountain",
            Self::Pencil => "Pencil",
            Self::Marker => "Marker",
            Self::Highlighter => "Highlighter",
        }
    }
    /// The specific pen type this slot switches to, if any.
    pub(super) fn ink_tool(self) -> Option<InkTool> {
        match self {
            Self::Ballpoint => Some(InkTool::Ballpoint),
            Self::Fountain => Some(InkTool::Fountain),
            Self::Pencil => Some(InkTool::Pencil),
            Self::Marker => Some(InkTool::Marker),
            Self::Highlighter => Some(InkTool::Highlighter),
            _ => None,
        }
    }
    /// The pen type the generic `Pen` slot switches to: the current one, or
    /// the most recent (last in `recent`) when the current one is the
    /// highlighter or has a slot of its own.
    fn pen_ink(tools: &[Self], current: InkTool, recent: &[InkTool]) -> InkTool {
        let writes = |ink: &InkTool| *ink != InkTool::Highlighter;
        let own_slot = |ink: &InkTool| tools.iter().any(|slot| slot.ink_tool() == Some(*ink));
        let candidates = || {
            std::iter::once(current)
                .chain(recent.iter().rev().copied())
                .chain(Self::PEN_TYPES.into_iter().filter_map(Self::ink_tool))
                .filter(writes)
        };
        candidates()
            .find(|ink| !own_slot(ink))
            .or_else(|| candidates().next())
            .unwrap_or(InkTool::Ballpoint)
    }
    /// Icon representing this slot, given the current pen type and selection mode.
    pub(super) fn icon(self, current_ink: InkTool, selection: Tool) -> Icon {
        match self {
            Self::Pen => ink_tool_icon(current_ink),
            Self::Ballpoint => Icon::Pen,
            Self::Fountain => Icon::Fountain,
            Self::Pencil => Icon::Pencil,
            Self::Marker => Icon::Marker,
            Self::Highlighter => Icon::Highlighter,
            Self::Eraser => Icon::Eraser,
            Self::Select => {
                if selection == Tool::Rectangle {
                    Icon::Rectangle
                } else {
                    Icon::Lasso
                }
            }
            Self::Shapes => Icon::Shapes,
            Self::Text => Icon::Text,
            Self::Pan => Icon::Hand,
        }
    }
    fn tool(self, selection: Tool) -> Tool {
        match self {
            Self::Pen
            | Self::Ballpoint
            | Self::Fountain
            | Self::Pencil
            | Self::Marker
            | Self::Highlighter => Tool::Pen,
            Self::Eraser => Tool::Eraser,
            Self::Select => selection,
            Self::Shapes => Tool::Shape,
            Self::Text => Tool::Text,
            Self::Pan => Tool::Hand,
        }
    }
    /// The slot representing the active tool, preferring a matching specific
    /// pen type over the generic `Pen` slot when both are on the wheel.
    pub(super) fn active_in(
        tools: &[Self],
        tool: Tool,
        ink: InkTool,
        selection: Tool,
    ) -> Option<Self> {
        if tool == Tool::Pen {
            return tools
                .iter()
                .copied()
                .find(|slot| slot.ink_tool() == Some(ink))
                .or_else(|| tools.iter().copied().find(|&slot| slot == Self::Pen));
        }
        tools
            .iter()
            .copied()
            .find(|slot| slot.ink_tool().is_none() && slot.tool(selection) == tool)
    }
}

/// The slot of `count` at `offset` from the wheel's center, outside the dead
/// zone, and the distance in unscaled pixels.
pub(super) fn aim(offset: (f32, f32), scale: f32, count: usize) -> Option<(usize, f32)> {
    let (x, y) = offset;
    let distance = x.hypot(y);
    let dead_zone = WheelLayout::for_count(count).dead_zone;
    if distance < dead_zone * scale || count == 0 {
        return None;
    }
    let slot = (pointing(offset) / TAU * count as f32).round() as usize % count;
    Some((slot, distance / scale))
}
/// Clockwise angle from the top of slot `index` of `count`.
fn slot_angle(index: usize, count: usize) -> f32 {
    index as f32 / count as f32 * TAU
}
/// Clockwise angle of `offset` from the top; each slot owns the sector
/// around its angle.
fn pointing((x, y): (f32, f32)) -> f32 {
    x.atan2(-y).rem_euclid(TAU)
}

/// A change of the wheel's barrel button between two tablet frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Barrel {
    Pressed,
    Released,
}
pub(super) fn barrel(previous: u32, buttons: u32) -> Option<Barrel> {
    match (
        previous & WHEEL_PEN_BUTTON != 0,
        buttons & WHEEL_PEN_BUTTON != 0,
    ) {
        (false, true) => Some(Barrel::Pressed),
        (true, false) => Some(Barrel::Released),
        _ => None,
    }
}

/// Where the wheel is drawn for a pointer at `at`: there, unless that would
/// put part of the wheel outside the window.
fn placement(at: Point<Pixels>, window: Size<Pixels>, scale: f32, radius: f32) -> Point<Pixels> {
    let reach = radius * scale + 8.;
    let clamp = |value: Pixels, size: Pixels| {
        let value = f32::from(value);
        let size = f32::from(size);
        px(value.clamp(reach.min(size / 2.), (size - reach).max(size / 2.)))
    };
    point(clamp(at.x, window.width), clamp(at.y, window.height))
}

/// The slot chosen by letting go at `at` of the key or button that opened the
/// wheel. None until the pointer has moved: a quick press leaves the wheel
/// open, also where the window's edge put its center away from the pointer.
fn released_slot(
    opened_at: Point<Pixels>,
    center: Point<Pixels>,
    at: Point<Pixels>,
    count: usize,
) -> Option<usize> {
    let from = |origin: Point<Pixels>| (f32::from(at.x - origin.x), f32::from(at.y - origin.y));
    let (x, y) = from(opened_at);
    if x.hypot(y) < DEAD_ZONE {
        return None;
    }
    aim(from(center), 1., count).map(|(slot, _)| slot)
}

/// The point `radius` from `center` at clockwise `angle` from the top.
fn polar(center: Point<Pixels>, radius: f32, angle: f32) -> Point<Pixels> {
    point(
        center.x + px(radius * angle.sin()),
        center.y - px(radius * angle.cos()),
    )
}
/// The ring segment around `angle`, one of `count`, between two radii and
/// separated from its neighbors by an even `gap`.
fn segment_path(
    center: Point<Pixels>,
    (inner, outer): (f32, f32),
    angle: f32,
    gap: f32,
    count: usize,
) -> Option<Path<Pixels>> {
    let half = PI / count as f32;
    // Wider segments need more steps to stay round.
    let steps = (24 / count).max(12);
    let span = |radius: f32| half - (gap / 2. / radius).min(1.).asin();
    let mut b = PathBuilder::fill();
    let outer_span = span(outer);
    b.move_to(polar(center, outer, angle - outer_span));
    for step in 1..=steps {
        let t = step as f32 / steps as f32;
        b.line_to(polar(center, outer, angle + outer_span * (2. * t - 1.)));
    }
    let inner_span = span(inner);
    for step in 0..=steps {
        let t = step as f32 / steps as f32;
        b.line_to(polar(center, inner, angle + inner_span * (1. - 2. * t)));
    }
    b.close();
    b.build().ok()
}

/// How one segment is painted.
struct Segment {
    base: Rgba,
    /// The aim or hover highlight drawn over the base.
    highlight: Rgba,
    /// The active tool's mark along the outer edge.
    mark: Option<Rgba>,
}

impl NotesView {
    /// The pen's lower barrel button opens and closes the wheel at the pen,
    /// and letting go of it chooses the tool the pen points at, unless that
    /// is turned off in Settings. Returns whether the wheel used
    /// this tablet frame.
    pub(super) fn pen_tool_wheel(
        &mut self,
        event: &TabletEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let gone = matches!(event.phase, TabletPhase::Leave | TabletPhase::Cancel);
        let previous =
            std::mem::replace(&mut self.pen_buttons, if gone { 0 } else { event.buttons });
        if gone || !self.controller.settings.barrel_opens_wheel {
            return false;
        }
        match barrel(previous, event.buttons) {
            Some(Barrel::Pressed) => self.toggle_tool_wheel(event.position, window, cx),
            Some(Barrel::Released) => self.release_tool_wheel(event.position, window, cx),
            None => {
                self.aim_tool_wheel(event.position, cx);
                return false;
            }
        }
        true
    }
    /// The wheel's tools, clockwise from the top.
    pub(super) fn wheel_tools(&self) -> Vec<WheelTool> {
        WheelTool::from_slugs(&self.controller.settings.wheel_tools)
    }
    pub(super) fn toggle_tool_wheel(
        &mut self,
        pointer: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tool_wheel.take().is_some() {
            self.focus.focus(window);
            cx.notify();
            return;
        }
        if self.library_open || self.blocking_overlay() || self.controller.loading_note() {
            return;
        }
        self.finish_inline_text(window, cx);
        self.controller.finish();
        self.dismiss_popovers();
        let inside = self.canvas_bounds.is_some_and(|b| b.contains(&pointer));
        let at = if inside {
            pointer
        } else {
            self.canvas_bounds.map_or(pointer, |b| b.center())
        };
        let tools = self.wheel_tools();
        let layout = WheelLayout::for_count(tools.len());
        let center = placement(at, window.viewport_size(), 1., layout.radius);
        self.tool_wheel = Some(ToolWheel {
            center,
            opened_at: pointer,
            aimed: None,
            pointing: None,
            keyboard: false,
        });
        let current = WheelTool::active_in(
            &tools,
            self.controller.tool,
            self.controller.style.tool,
            self.selection_tool,
        )
        .unwrap_or(tools[0]);
        self.focus.focus(window);
        self.menu_focus = Some(current.key().into());
        cx.notify();
    }
    /// The key or button that opened the wheel was let go at `at`: choose the
    /// tool pointed at, or leave the wheel open if there is none.
    pub(super) fn release_tool_wheel(
        &mut self,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(wheel) = self.tool_wheel else {
            return;
        };
        let tools = self.wheel_tools();
        if let Some(slot) = released_slot(wheel.opened_at, wheel.center, at, tools.len())
            && self.wheel_slot_enabled(tools[slot])
        {
            self.choose_wheel_tool(tools[slot], window, cx);
        }
    }
    /// The pen type the wheel's generic `Pen` slot switches to.
    fn wheel_pen_ink(&self, tools: &[WheelTool]) -> InkTool {
        // Saved styles are ordered by last use.
        let styles = &self.controller.settings.tool_styles;
        let recent: Vec<_> = styles.iter().map(|style| style.tool).collect();
        WheelTool::pen_ink(tools, self.controller.style.tool, &recent)
    }
    /// Choose a tool from the wheel through the toolbar's switching policy.
    fn choose_wheel_tool(&mut self, slot: WheelTool, window: &mut Window, cx: &mut Context<Self>) {
        self.tool_wheel = None;
        let tool = slot.tool(self.selection_tool);
        if !self.controller.read_only()
            || matches!(tool, Tool::Hand | Tool::Lasso | Tool::Rectangle)
        {
            let ink = if slot == WheelTool::Pen {
                Some(self.wheel_pen_ink(&self.wheel_tools()))
            } else {
                slot.ink_tool()
            };
            if let Some(ink) = ink {
                if ink == InkTool::Highlighter
                    && self.controller.style.tool != InkTool::Highlighter
                {
                    self.writing_style = Some(self.controller.style.clone());
                }
                self.controller.set_ink_tool(ink);
            }
            self.select_tool(tool);
        }
        self.focus.focus(window);
        cx.notify();
    }
    /// Track the pointer or hovering pen to highlight the tool it points
    /// at; a press or letting go of the opening button chooses.
    fn aim_tool_wheel(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        let count = self.wheel_tools().len();
        let Some(wheel) = &mut self.tool_wheel else {
            return;
        };
        let offset = (
            f32::from(at.x - wheel.center.x),
            f32::from(at.y - wheel.center.y),
        );
        let aimed = aim(offset, 1., count);
        let previous = (wheel.aimed, wheel.pointing);
        wheel.aimed = aimed.map(|(slot, _)| slot);
        wheel.pointing = aimed.map(|_| pointing(offset));
        if wheel.aimed.is_some() {
            wheel.keyboard = false;
        }
        if previous != (wheel.aimed, wheel.pointing) {
            cx.notify();
        }
    }
    fn wheel_slot_enabled(&self, slot: WheelTool) -> bool {
        !self.controller.read_only() || matches!(slot, WheelTool::Select | WheelTool::Pan)
    }
    /// The wheel, faded and grown into place by `appear` from 0 to 1.
    pub(super) fn tool_wheel_overlay(
        &mut self,
        appear: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let Some(wheel) = self.tool_wheel else {
            return tool_wheel_layer().into_any_element();
        };
        let theme = Theme::new(&self.controller.settings);
        let scale = 1_f32;
        let tools = self.wheel_tools();
        let count = tools.len();
        let layout = WheelLayout::for_count(count);
        // The wheel grows into place through its paint effect.
        let size = scale;
        let radius = layout.radius * size;
        let (inner, outer) = (layout.ring_inner * size, layout.ring_outer * size);
        let ring = (inner + outer) / 2.;
        let gap = GAP * size;
        let radial = outer - inner - 2. * gap;
        let chord = 2. * ring * (PI / count.max(2) as f32).sin() - gap;
        let slot_size = radial.min(chord).max(24. * size);
        let icon_size = if count > 8 { 20. * size } else { 22. * size };
        let hub = layout.hub * size;
        let current_ink = self.controller.style.tool;
        let pen_ink = self.wheel_pen_ink(&tools);
        let current = WheelTool::active_in(
            &tools,
            self.controller.tool,
            current_ink,
            self.selection_tool,
        );
        let hovers: Vec<f32> = tools
            .iter()
            .map(|slot| self.motion.borrow_mut().hover_value(slot.key()))
            .collect();
        // The pointer's aim, else the keyboard focus, else a hovered tool.
        let highlighted = wheel
            .aimed
            .and_then(|slot| tools.get(slot).copied())
            .or_else(|| {
                wheel.keyboard.then(|| {
                    tools
                        .iter()
                        .copied()
                        .find(|slot| self.accessibility.is_focused(slot.key(), window))
                })?
            })
            .or_else(|| {
                (0..count)
                    .filter(|&i| hovers[i] > 0.5)
                    .max_by(|&a, &b| hovers[a].total_cmp(&hovers[b]))
                    .map(|i| tools[i])
            });
        let accent = |alpha: f32| rgba((theme.accent << 8) | (alpha.clamp(0., 1.) * 255.) as u32);
        let mut segments = Vec::new();
        let mut buttons = Vec::new();
        for (index, slot) in tools.iter().copied().enumerate() {
            let angle = slot_angle(index, count);
            let enabled = self.wheel_slot_enabled(slot);
            let active = current == Some(slot);
            let lit = if highlighted == Some(slot) {
                1.
            } else {
                hovers[index]
            };
            segments.push(Segment {
                // Faint fills keep the wheel's glass visible, as in menus.
                base: match (enabled, active) {
                    (true, true) => accent(0.16),
                    (true, false) => theme.tint(0.3),
                    (false, _) => theme.tint(0.1),
                },
                highlight: if enabled {
                    accent(lit)
                } else {
                    theme.tint(lit)
                },
                mark: active.then(|| {
                    if enabled && lit > 0.5 {
                        rgb(theme.primary_foreground)
                    } else {
                        rgb(theme.accent)
                    }
                }),
            });
            let kind = slot.icon(pen_ink, self.selection_tool);
            let color = if !enabled {
                theme.muted
            } else if lit > 0.5 {
                theme.primary_foreground
            } else if active {
                theme.accent
            } else {
                theme.ink
            };
            let center = (radius + ring * angle.sin(), radius - ring * angle.cos());
            buttons.push(
                self.control(
                    slot.key(),
                    slot.label(),
                    icon(kind, color)
                        .size(px(icon_size))
                        .when(!enabled, |icon| icon.opacity(0.5))
                        .into_any_element(),
                    active,
                    cx,
                    move |this, window, cx| {
                        if this.wheel_slot_enabled(slot) {
                            this.choose_wheel_tool(slot, window, cx)
                        }
                    },
                )
                .absolute()
                .left(px(center.0 - slot_size / 2.))
                .top(px(center.1 - slot_size / 2.))
                .size(px(slot_size))
                .p_0()
                .rounded_full()
                // The painted segment shows hover, aim, focus and the
                // active tool.
                .bg(transparent_black())
                .border_0()
                .hover(|s| s)
                .focus(|s| s)
                .active(|s| s.opacity(0.85)),
            );
        }
        let read_only = self.controller.read_only();
        let (name, note) = match highlighted.or(current) {
            Some(slot) if !self.wheel_slot_enabled(slot) => (slot.label(), Some("Read only")),
            Some(slot) if highlighted.is_some() => (slot.label(), None),
            Some(slot) => (
                slot.label(),
                Some(if read_only { "Read only" } else { "Current" }),
            ),
            None => ("Tools", read_only.then_some("Read only")),
        };
        let pointer = wheel.pointing.zip(wheel.aimed).map(|(angle, slot)| {
            let enabled = tools
                .get(slot)
                .is_some_and(|&slot| self.wheel_slot_enabled(slot));
            (
                angle,
                if enabled {
                    rgb(theme.accent)
                } else {
                    rgb(theme.muted)
                },
            )
        });
        let painted = canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let center = bounds.center();
                for (index, segment) in segments.iter().enumerate() {
                    let angle = slot_angle(index, count);
                    for color in [segment.base, segment.highlight] {
                        if color.a > 0.
                            && let Some(path) =
                                segment_path(center, (inner, outer), angle, gap, count)
                        {
                            window.paint_path(path, color);
                        }
                    }
                    if let Some(color) = segment.mark
                        && let Some(path) =
                            segment_path(center, (outer - 4. * size, outer), angle, gap, count)
                    {
                        window.paint_path(path, color);
                    }
                }
                // A notch on the hub points from the center toward the aim.
                if let Some((angle, color)) = pointer {
                    let mut b = PathBuilder::fill();
                    let spread = 0.2;
                    b.move_to(polar(center, hub + 7. * size, angle));
                    b.line_to(polar(center, hub + 1. * size, angle - spread));
                    b.line_to(polar(center, hub + 1. * size, angle + spread));
                    b.close();
                    if let Ok(path) = b.build() {
                        window.paint_path(path, color);
                    }
                }
            },
        )
        .absolute()
        .inset_0();
        let label = div()
            .absolute()
            .left(px(radius - hub))
            .top(px(radius - hub))
            .size(px(2. * hub))
            .rounded_full()
            .bg(theme.raised())
            .border_1()
            .border_color(theme.glass_edge())
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px_1()
            .child(
                div()
                    .when(name.len() > 8, |d| d.text_xs())
                    .when(name.len() <= 8, |d| d.text_sm())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_align(TextAlign::Center)
                    .text_color(rgb(theme.ink))
                    .child(name),
            )
            .children(note.map(|note| {
                div()
                    .text_xs()
                    .line_height(rems(0.875))
                    .text_color(rgb(theme.muted))
                    .child(note)
            }));
        // The glass disc's border would offset absolutely placed children,
        // so the disc is a sibling layer and everything shares one center.
        let disc = div()
            .absolute()
            .left(wheel.center.x - px(radius))
            .top(wheel.center.y - px(radius))
            .size(px(2. * radius))
            .child(
                // The same frosted glass as menus.
                div()
                    .absolute()
                    .inset_0()
                    .rounded_full()
                    .glass(theme, theme.popover),
            )
            .child(painted)
            .children(buttons)
            .child(label);
        div()
            .id("tool-wheel")
            .absolute()
            .inset_0()
            .occlude()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if let Some(wheel) = &mut this.tool_wheel
                    && matches!(
                        event.keystroke.key.as_str(),
                        "left" | "right" | "up" | "down" | "tab"
                    )
                {
                    wheel.keyboard = true;
                    wheel.aimed = None;
                    wheel.pointing = None;
                    cx.notify();
                }
            }))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                this.aim_tool_wheel(event.position, cx);
            }))
            // A press on a tool chooses it; a press elsewhere closes the
            // wheel. Neither reaches the canvas, so no ink is drawn.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    let offset = (
                        f32::from(event.position.x - wheel.center.x),
                        f32::from(event.position.y - wheel.center.y),
                    );
                    let tools = this.wheel_tools();
                    let layout = WheelLayout::for_count(tools.len());
                    match aim(offset, scale, tools.len()) {
                        Some((slot, distance))
                            if layout.reached(distance)
                                && distance <= layout.radius
                                && this.wheel_slot_enabled(tools[slot]) =>
                        {
                            this.choose_wheel_tool(tools[slot], window, cx)
                        }
                        _ => {
                            this.tool_wheel = None;
                            this.focus.focus(window);
                            cx.notify();
                        }
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, window, cx| {
                    this.tool_wheel = None;
                    this.focus.focus(window);
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .child(
                self.transitions
                    .borrow_mut()
                    .overlay("tool-wheel", appear, disc),
            )
            .into_any_element()
    }
}

/// The tool wheel's layer while it is closed: kept, under the same key, so
/// the wheel shrinks away when it closes. It takes no input.
pub(super) fn tool_wheel_layer() -> Div {
    div().id("tool-wheel").absolute().inset_0()
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;
    #[test]
    fn pointer_direction_aims_at_the_tool_in_that_direction() {
        let base = WheelLayout::for_count(4);
        // Within the dead zone nothing is aimed at.
        assert_eq!(aim((10., -10.), 1., 4), None);
        // Straight up is the first tool; the ring is reached further out.
        assert_eq!(aim((0., -30.), 1., 4), Some((0, 30.)));
        assert!(!base.reached(30.) && base.reached(60.));
        // Clockwise sectors split evenly among however many tools there are.
        let slot = |offset, count| aim(offset, 1., count).unwrap().0;
        let right_up = (60., -35.);
        let left_up = (-60., -35.);
        assert_eq!([3, 4, 6].map(|count| slot(right_up, count)), [0, 1, 1]);
        assert_eq!([3, 4, 6].map(|count| slot(left_up, count)), [0, 3, 5]);
        assert_eq!([3, 4, 6].map(|count| slot((50., 30.), count)), [1, 1, 2]);
        assert_eq!([3, 4, 6].map(|count| slot((-60., 20.), count)), [2, 3, 4]);
        // Each tool's angle lies inside its own sector, up to every tool and pen type.
        for count in 2..=WheelTool::ALL.len() {
            let mid = WheelLayout::for_count(count).ring_mid();
            for index in 0..count {
                let point = polar(point(px(0.), px(0.)), mid, slot_angle(index, count));
                let offset = (f32::from(point.x), f32::from(point.y));
                assert_eq!(slot(offset, count), index);
            }
        }
        // Distances follow the interface scale.
        assert_eq!(aim((0., -30.), 2., 4), None);
    }
    #[test]
    fn saved_wheel_tools_keep_their_order_and_default_to_four() {
        let slugs = |names: &[&str]| names.iter().map(|&name| name.into()).collect::<Vec<_>>();
        let defaults = WheelTool::from_slugs(&folio_app::Settings::default().wheel_tools);
        assert_eq!(
            defaults,
            [
                WheelTool::Pen,
                WheelTool::Eraser,
                WheelTool::Select,
                WheelTool::Pan
            ]
        );
        assert_eq!(
            WheelTool::from_slugs(&slugs(&[
                "ballpoint",
                "typo",
                "highlighter",
                "eraser",
                "ballpoint",
                "fountain",
                "pencil",
                "marker",
            ])),
            [
                WheelTool::Ballpoint,
                WheelTool::Highlighter,
                WheelTool::Eraser,
                WheelTool::Fountain,
                WheelTool::Pencil,
                WheelTool::Marker,
            ]
        );
        assert_eq!(WheelTool::from_slugs(&slugs(&["shapes"])), defaults);
        // Specific pen types take precedence over the generic Pen slot when active.
        let mixed = [
            WheelTool::Pen,
            WheelTool::Highlighter,
            WheelTool::Pencil,
            WheelTool::Eraser,
        ];
        assert_eq!(
            WheelTool::active_in(&mixed, Tool::Pen, InkTool::Highlighter, Tool::Lasso),
            Some(WheelTool::Highlighter)
        );
        assert_eq!(
            WheelTool::active_in(&mixed, Tool::Pen, InkTool::Ballpoint, Tool::Lasso),
            Some(WheelTool::Pen)
        );
        assert_eq!(
            WheelTool::active_in(&mixed, Tool::Eraser, InkTool::Highlighter, Tool::Lasso),
            Some(WheelTool::Eraser)
        );
        let pen_types_only = [WheelTool::Ballpoint, WheelTool::Fountain, WheelTool::Eraser];
        assert_eq!(
            WheelTool::active_in(&pen_types_only, Tool::Pen, InkTool::Marker, Tool::Lasso),
            None
        );
        assert_eq!(
            WheelTool::active_in(&pen_types_only, Tool::Pen, InkTool::Fountain, Tool::Lasso),
            Some(WheelTool::Fountain)
        );
        // Every wheel tool has a saved name the app crate knows.
        let names: Vec<_> = WheelTool::ALL.map(WheelTool::slug).into();
        assert_eq!(names, folio_app::WHEEL_TOOLS);
    }
    #[test]
    fn pen_slot_leaves_the_highlighter_and_pen_types_with_their_own_slot() {
        use InkTool::*;
        let tools = [WheelTool::Pen, WheelTool::Eraser, WheelTool::Highlighter];
        let recent = [Pencil, Fountain, Highlighter];
        assert_eq!(WheelTool::pen_ink(&tools, Highlighter, &recent), Fountain);
        assert_eq!(WheelTool::pen_ink(&tools, Highlighter, &[]), Ballpoint);
        assert_eq!(WheelTool::pen_ink(&tools, Marker, &recent), Marker);
        let tools = [WheelTool::Pen, WheelTool::Fountain];
        assert_eq!(WheelTool::pen_ink(&tools, Fountain, &recent), Pencil);
        // With a slot for every pen type, Pen keeps the current one.
        assert_eq!(WheelTool::pen_ink(&WheelTool::ALL, Marker, &recent), Marker);
        assert_eq!(
            WheelTool::pen_ink(&WheelTool::ALL, Highlighter, &recent),
            Fountain
        );
    }
    #[test]
    fn letting_go_chooses_only_after_pointing_at_a_tool() {
        let center = point(px(200.), px(200.));
        let released = |opened_at, x, y| released_slot(opened_at, center, point(px(x), px(y)), 4);
        assert_eq!(released(center, 200., 200.), None);
        assert_eq!(released(center, 270., 200.), Some(1));
        // Pointing past the ring still counts.
        assert_eq!(released(center, 200., 500.), Some(2));
        // The wheel opened away from a pointer at the window's edge.
        let edge = point(px(90.), px(200.));
        assert_eq!(released(edge, 92., 201.), None);
        assert_eq!(released(edge, 130., 200.), Some(3));
        assert_eq!(released(edge, 195., 200.), None);
    }
    #[test]
    fn wheel_stays_inside_the_window() {
        let window = size(px(800.), px(600.));
        let base = WheelLayout::for_count(4).radius;
        let center = placement(point(px(5.), px(590.)), window, 1., base);
        assert_eq!(center, point(px(base + 8.), px(600. - base - 8.)));
        assert_eq!(
            placement(point(px(400.), px(300.)), window, 1., base),
            point(px(400.), px(300.))
        );
        // A wider wheel with many tools and pen types also stays inside the window.
        let wide = WheelLayout::for_count(WheelTool::ALL.len()).radius;
        assert!(wide > base);
        assert_eq!(
            placement(point(px(5.), px(590.)), window, 1., wide),
            point(px(wide + 8.), px(600. - wide - 8.))
        );
        // A window smaller than the wheel centers it.
        let tiny = size(px(120.), px(120.));
        assert_eq!(
            placement(point(px(0.), px(0.)), tiny, 1., base),
            point(px(60.), px(60.))
        );
    }
}
