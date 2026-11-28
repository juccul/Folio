use folio_document::*;
use serde::{Deserialize, Serialize};
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum EraserMode {
    #[default]
    Stroke,
    Segment,
    Object,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PageTemplate {
    pub id: Id,
    pub name: String,
    pub asset: String,
    #[serde(default)]
    pub preview: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PenPreset {
    pub id: Id,
    pub name: String,
    pub style: PenStyle,
}

/// Tablet-pad button actions as (saved slug, label). An empty or unknown slug
/// does nothing.
pub const PAD_ACTIONS: [(&str, &str); 8] = [
    ("", "None"),
    ("undo", "Undo"),
    ("redo", "Redo"),
    ("pen", "Pen"),
    ("eraser", "Eraser"),
    ("wheel", "Tool wheel"),
    ("previous-page", "Previous page"),
    ("next-page", "Next page"),
];
/// Tools and pen types the tool wheel can show, as saved slugs, in their default order.
pub const WHEEL_TOOLS: [&str; 11] = [
    "pen",
    "eraser",
    "select",
    "pan",
    "text",
    "shapes",
    "ballpoint",
    "fountain",
    "pencil",
    "marker",
    "highlighter",
];
/// The wheel shows at least this many tools.
pub const MIN_WHEEL_TOOLS: usize = 2;
/// Pad buttons beyond this are not configurable.
pub const MAX_PAD_BUTTONS: usize = 32;
/// The label of a saved pad-button action.
pub fn pad_action_label(slug: &str) -> &'static str {
    PAD_ACTIONS
        .iter()
        .find(|(known, _)| *known == slug)
        .map_or("None", |(_, label)| label)
}

const INK_TOOLS: [InkTool; 5] = [
    InkTool::Ballpoint,
    InkTool::Fountain,
    InkTool::Pencil,
    InkTool::Marker,
    InkTool::Highlighter,
];

pub(crate) fn default_ink_style(tool: InkTool) -> PenStyle {
    let mut style = PenStyle {
        tool,
        ..Default::default()
    };
    match tool {
        InkTool::Ballpoint => {}
        InkTool::Fountain => style.width = 4.,
        InkTool::Pencil => {
            style.width = 2.;
            style.opacity = 0.8;
        }
        InkTool::Marker => style.width = 7.,
        InkTool::Highlighter => {
            style.width = 20.;
            style.opacity = 0.3;
            style.color = Color::from_rgb(0xecc75c);
        }
    }
    style
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspacePreferences {
    pub list_view: bool,
    pub sort_by_name: bool,
    pub sort_reverse: bool,
    pub pages_open: bool,
    pub library_open: bool,
    pub open_tabs: Vec<Id>,
    pub active_document: Option<Id>,
    pub current_pages: Vec<(Id, Id)>,
}
impl Default for WorkspacePreferences {
    fn default() -> Self {
        Self {
            list_view: false,
            sort_by_name: false,
            sort_reverse: false,
            pages_open: false,
            library_open: true,
            open_tabs: vec![],
            active_document: None,
            current_pages: vec![],
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub templates: Vec<PageTemplate>,
    pub starter_document: Option<Id>,
    pub workspace: WorkspacePreferences,
    pub reopen_documents: bool,
    pub collapsed_folders: Vec<Id>,
    pub recent_documents: Vec<Id>,
    pub dark: bool,
    /// Missing in older profiles: preserve their explicit light/dark choice.
    #[serde(default)]
    pub follow_system_theme: bool,
    pub reduce_motion: bool,
    pub appearance: crate::appearance::Appearance,
    pub ui_scale: f32,
    pub default_pen: PenStyle,
    /// Tools whose unchosen ink color follows the paper. Older saved profiles
    /// omit this list and retain their exact colors, including neutral colors.
    #[serde(default)]
    pub theme_default_ink_tools: Vec<InkTool>,
    #[serde(default, skip_serializing)]
    pub presets: Vec<PenStyle>,
    pub pen_presets: Vec<PenPreset>,
    /// One-time removal of unchanged, automatically generated legacy presets.
    #[serde(default)]
    pub user_pen_presets_only: bool,
    pub tool_styles: Vec<PenStyle>,
    pub paper: Paper,
    pub default_page: Option<PageProperties>,
    pub pad_buttons: Vec<String>,
    /// The tool wheel's tools, clockwise from the top, as [`WHEEL_TOOLS`]
    /// slugs. Unknown slugs are dropped when loading.
    pub wheel_tools: Vec<String>,
    /// The pen's lower barrel button opens the tool wheel.
    pub barrel_opens_wheel: bool,
    #[serde(skip_serializing)]
    pub segment_eraser: bool,
    pub eraser_mode: EraserMode,
    pub eraser_radius: f32,
    pub recent_colors: Vec<Color>,
    /// Smart Ink defaults to enabled. Saved profiles always record these
    /// toggles, so explicit opt-outs persist across updates.
    pub scratch_erase: bool,
    pub hold_shapes: bool,
    pub encircle_select: bool,
    /// Write '=' after a numeric handwritten expression to insert its handwritten answer.
    pub auto_math_ink: bool,
    pub autosave: bool,
    pub cursor_size: f32,
    /// Solve math in the solver panel as soon as a problem is entered or read.
    pub math_auto_solve: bool,
    /// The newest tour of smart ink this library has completed. A tour
    /// newer than this opens by itself once, for fresh libraries and for
    /// libraries carried over from releases without it alike.
    pub tour_version: u32,
}

/// The tour of smart ink in this release; raising it shows a new tour once
/// to everyone.
pub const TOUR_VERSION: u32 = 1;

impl Settings {
    /// Whether the current tour should open by itself.
    pub fn tour_due(&self) -> bool {
        self.tour_version < TOUR_VERSION
    }

    /// Resolve system appearance without replacing an explicit user override.
    pub fn apply_system_theme(&mut self, dark: bool) -> bool {
        if !self.follow_system_theme || self.dark == dark {
            return false;
        }
        self.dark = dark;
        true
    }
    /// The page a document was last showing, if documents reopen where they were left.
    pub fn remembered_page(&self, note: Id) -> Option<Id> {
        if !self.reopen_documents {
            return None;
        }
        self.workspace
            .current_pages
            .iter()
            .find(|(id, _)| *id == note)
            .map(|(_, page)| *page)
    }
    pub fn effective_eraser_mode(&self) -> EraserMode {
        if self.segment_eraser {
            EraserMode::Segment
        } else {
            self.eraser_mode
        }
    }
    /// Older or hand-edited preferences must not create nonfinite GPUI sizes.
    pub fn normalize(&mut self) {
        let mut seen = std::collections::HashSet::new();
        self.templates.retain(|template| {
            !template.name.trim().is_empty()
                && seen.insert(template.id)
                && folio_export::asset_path(std::path::Path::new("."), &template.asset).is_ok()
                && template.preview.as_ref().is_none_or(|name| {
                    folio_export::asset_path(std::path::Path::new("."), name).is_ok()
                })
        });
        let mut seen_recent = std::collections::HashSet::new();
        self.recent_documents.retain(|id| seen_recent.insert(*id));
        self.recent_documents.truncate(20);
        let mut tabs = std::collections::HashSet::new();
        self.workspace.open_tabs.retain(|id| tabs.insert(*id));
        self.workspace.open_tabs.truncate(128);
        let mut pages = std::collections::HashSet::new();
        self.workspace
            .current_pages
            .retain(|(id, _)| pages.insert(*id));
        self.workspace.current_pages.truncate(128);
        let defaults = Self::default();
        let mut seen_tools = std::collections::HashSet::new();
        self.wheel_tools
            .retain(|tool| WHEEL_TOOLS.contains(&tool.as_str()) && seen_tools.insert(tool.clone()));
        if self.wheel_tools.len() < MIN_WHEEL_TOOLS {
            self.wheel_tools = defaults.wheel_tools.clone();
        }
        let bound = |value: f32, fallback: f32, min: f32, max: f32| {
            if value.is_finite() {
                value.clamp(min, max)
            } else {
                fallback
            }
        };
        self.ui_scale = bound(self.ui_scale, defaults.ui_scale, 0.8, 1.6);
        self.eraser_radius = bound(self.eraser_radius, defaults.eraser_radius, 2., 80.);
        if self.segment_eraser {
            self.eraser_mode = EraserMode::Segment;
            self.segment_eraser = false;
        }
        self.cursor_size = bound(self.cursor_size, defaults.cursor_size, 4., 64.);
        let normalize_pen = |pen: &mut PenStyle| {
            pen.width = bound(pen.width, defaults.default_pen.width, 0.2, 80.);
            pen.opacity = bound(pen.opacity, defaults.default_pen.opacity, 0., 1.);
            pen.stabilization = bound(
                pen.stabilization,
                defaults.default_pen.stabilization,
                0.,
                0.9,
            );
            pen.pressure_gamma = bound(
                pen.pressure_gamma,
                defaults.default_pen.pressure_gamma,
                0.2,
                3.,
            );
        };
        normalize_pen(&mut self.default_pen);
        for preset in &mut self.presets {
            normalize_pen(preset);
        }
        for preset in &mut self.pen_presets {
            normalize_pen(&mut preset.style);
        }
        for style in &mut self.tool_styles {
            normalize_pen(style);
        }
        if !self.user_pen_presets_only {
            self.pen_presets.retain(|preset| {
                !INK_TOOLS.iter().enumerate().any(|(index, tool)| {
                    preset.name == format!("{tool:?} {}", index + 1)
                        && preset.style == default_ink_style(*tool)
                })
            });
            self.user_pen_presets_only = true;
        }
        for style in std::mem::take(&mut self.presets) {
            if style == default_ink_style(style.tool) {
                continue;
            }
            if !self.pen_presets.iter().any(|p| p.style == style) {
                let name = format!("{:?} {}", style.tool, self.pen_presets.len() + 1);
                self.pen_presets.push(PenPreset {
                    id: Id::new_v4(),
                    name,
                    style,
                });
            }
        }
        let mut cleaned: Vec<PenPreset> = vec![];
        for mut preset in std::mem::take(&mut self.pen_presets) {
            if cleaned.iter().any(|p| p.style == preset.style) {
                continue;
            }
            if cleaned.iter().any(|p| p.id == preset.id) {
                preset.id = Id::new_v4();
            }
            let name = preset
                .name
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(56)
                .collect::<String>();
            let name = if name.is_empty() { "Pen".into() } else { name };
            let mut candidate = name.clone();
            let mut suffix = 2;
            while cleaned
                .iter()
                .any(|p| p.name.to_lowercase() == candidate.to_lowercase())
            {
                candidate = format!("{name} {suffix}");
                suffix += 1;
            }
            preset.name = candidate;
            cleaned.push(preset);
            if cleaned.len() == 64 {
                break;
            }
        }
        self.pen_presets = cleaned;
        let mut profiles: Vec<PenStyle> = vec![];
        for style in std::mem::take(&mut self.tool_styles) {
            profiles.retain(|s| s.tool != style.tool);
            profiles.push(style);
        }
        self.tool_styles = profiles;
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            templates: vec![],
            starter_document: None,
            workspace: WorkspacePreferences::default(),
            reopen_documents: true,
            collapsed_folders: vec![],
            recent_documents: vec![],
            dark: false,
            follow_system_theme: true,
            reduce_motion: false,
            appearance: Default::default(),
            ui_scale: 1.,
            default_pen: PenStyle::default(),
            theme_default_ink_tools: vec![
                InkTool::Ballpoint,
                InkTool::Fountain,
                InkTool::Pencil,
                InkTool::Marker,
            ],
            pen_presets: vec![],
            user_pen_presets_only: true,
            tool_styles: INK_TOOLS.into_iter().map(default_ink_style).collect(),
            presets: vec![],
            paper: Paper::Ruled,
            default_page: None,
            pad_buttons: vec![
                "undo".into(),
                "redo".into(),
                "eraser".into(),
                "pen".into(),
                "previous-page".into(),
                "next-page".into(),
            ],
            wheel_tools: WHEEL_TOOLS[..4].iter().map(|&tool| tool.into()).collect(),
            barrel_opens_wheel: true,
            segment_eraser: false,
            eraser_mode: EraserMode::Stroke,
            eraser_radius: 10.,
            recent_colors: vec![],
            scratch_erase: true,
            hold_shapes: true,
            encircle_select: true,
            auto_math_ink: true,
            tour_version: 0,
            autosave: true,
            cursor_size: 12.,
            math_auto_solve: true,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn system_theme_defaults_and_legacy_manual_choices_round_trip() {
        let fresh = Settings::default();
        assert!(fresh.follow_system_theme);
        for dark in [false, true] {
            let old: Settings = serde_json::from_value(serde_json::json!({"dark": dark})).unwrap();
            assert!(!old.follow_system_theme);
            assert_eq!(old.dark, dark);
            let reopened: Settings =
                serde_json::from_str(&serde_json::to_string(&old).unwrap()).unwrap();
            assert!(!reopened.follow_system_theme);
            assert_eq!(reopened.dark, dark);
        }
        let reopened: Settings =
            serde_json::from_str(&serde_json::to_string(&fresh).unwrap()).unwrap();
        assert!(reopened.follow_system_theme);
    }

    #[test]
    fn smart_ink_defaults_on_and_explicit_opt_outs_persist() {
        let smart_ink =
            |s: &Settings| [s.scratch_erase, s.hold_shapes, s.encircle_select, s.auto_math_ink];
        assert_eq!(smart_ink(&Settings::default()), [true; 4]);
        // Profiles that predate a toggle never recorded an opt-out for it.
        let legacy: Settings = serde_json::from_value(serde_json::json!({"dark": true})).unwrap();
        assert_eq!(smart_ink(&legacy), [true; 4]);
        let mut opted_out = Settings::default();
        opted_out.scratch_erase = false;
        opted_out.encircle_select = false;
        opted_out.auto_math_ink = false;
        for (saved, expected) in [
            (
                serde_json::to_string(&opted_out).unwrap(),
                [false, true, false, false],
            ),
            (
                r#"{"scratch_erase":false,"hold_shapes":false,"encircle_select":false,"auto_math_ink":false}"#
                    .into(),
                [false; 4],
            ),
        ] {
            let mut reopened: Settings = serde_json::from_str(&saved).unwrap();
            reopened.normalize();
            assert_eq!(smart_ink(&reopened), expected);
            let resaved: Settings =
                serde_json::from_str(&serde_json::to_string(&reopened).unwrap()).unwrap();
            assert_eq!(smart_ink(&resaved), expected);
        }
    }

    #[test]
    fn saved_pad_buttons_load_unchanged_and_defaults_have_labels() {
        assert!(
            Settings::default()
                .pad_buttons
                .iter()
                .all(|slug| PAD_ACTIONS.iter().any(|(known, _)| known == slug))
        );
        let saved = ["wheel", "", "previous-page", "typo"];
        let mut settings: Settings =
            serde_json::from_value(serde_json::json!({ "pad_buttons": saved })).unwrap();
        settings.normalize();
        assert_eq!(settings.pad_buttons, saved);
        let labels: Vec<_> = saved.iter().map(|slug| pad_action_label(slug)).collect();
        assert_eq!(labels, ["Tool wheel", "None", "Previous page", "None"]);
    }

    #[test]
    fn wheel_settings_default_and_drop_unknown_tools() {
        let fresh = Settings::default();
        assert_eq!(fresh.wheel_tools, ["pen", "eraser", "select", "pan"]);
        assert!(fresh.barrel_opens_wheel);
        // Older profiles predate the wheel settings.
        let mut legacy: Settings =
            serde_json::from_value(serde_json::json!({"dark": true})).unwrap();
        legacy.normalize();
        assert_eq!(legacy.wheel_tools, fresh.wheel_tools);
        assert!(legacy.barrel_opens_wheel);
        let saved = serde_json::json!({
            "wheel_tools": [
                "shapes",
                "brush",
                "ballpoint",
                "fountain",
                "pen",
                "shapes",
                "highlighter",
                "text",
                "pencil",
                "marker",
                "highlighter",
            ],
            "barrel_opens_wheel": false,
        });
        let mut settings: Settings = serde_json::from_value(saved).unwrap();
        settings.normalize();
        assert_eq!(
            settings.wheel_tools,
            [
                "shapes",
                "ballpoint",
                "fountain",
                "pen",
                "highlighter",
                "text",
                "pencil",
                "marker",
            ]
        );
        let reopened: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(reopened.wheel_tools, settings.wheel_tools);
        assert!(!reopened.barrel_opens_wheel);
        // Too few known tools leaves a usable wheel.
        let mut sparse: Settings =
            serde_json::from_value(serde_json::json!({"wheel_tools": ["pan", "typo"]})).unwrap();
        sparse.normalize();
        assert_eq!(sparse.wheel_tools, fresh.wheel_tools);
    }

    #[test]
    fn system_changes_preserve_palettes_and_respect_manual_override() {
        let mut settings = Settings::default();
        let palette = serde_json::to_value(&settings.appearance).unwrap();
        assert!(settings.apply_system_theme(true));
        assert!(settings.dark);
        assert!(!settings.apply_system_theme(true));
        assert!(settings.apply_system_theme(false));
        assert_eq!(serde_json::to_value(&settings.appearance).unwrap(), palette);
        settings.follow_system_theme = false;
        assert!(!settings.apply_system_theme(true));
        assert!(!settings.dark);
    }
    use super::*;

    #[test]
    fn default_pen_types_do_not_create_saved_presets() {
        let mut settings = Settings::default();
        settings.normalize();
        assert!(settings.presets.is_empty());
        assert!(settings.pen_presets.is_empty());
        for tool in INK_TOOLS {
            assert!(settings.tool_styles.contains(&default_ink_style(tool)));
        }
    }

    #[test]
    fn generated_presets_are_removed_once_without_losing_user_presets() {
        let mut presets: Vec<_> = INK_TOOLS
            .into_iter()
            .enumerate()
            .map(|(index, tool)| PenPreset {
                id: Id::new_v4(),
                name: format!("{tool:?} {}", index + 1),
                style: default_ink_style(tool),
            })
            .collect();
        presets[1].name = "My fountain".into();
        presets[2].style.width = 5.;
        let user_ids = [presets[1].id, presets[2].id];
        let mut settings: Settings = serde_json::from_value(serde_json::json!({
            "pen_presets": presets,
            "presets": INK_TOOLS.into_iter().map(default_ink_style).collect::<Vec<_>>()
        }))
        .unwrap();
        settings.normalize();
        assert_eq!(settings.pen_presets.len(), 2);
        assert_eq!(settings.pen_presets[0].id, user_ids[0]);
        assert_eq!(settings.pen_presets[1].id, user_ids[1]);
        // A user can deliberately save a default style/name after migration.
        let id = Id::new_v4();
        settings.pen_presets.push(PenPreset {
            id,
            name: "Ballpoint 1".into(),
            style: default_ink_style(InkTool::Ballpoint),
        });
        let mut reopened: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        reopened.normalize();
        assert_eq!(reopened.pen_presets.len(), 3);
        assert!(reopened.pen_presets.iter().any(|preset| preset.id == id));
    }

    #[test]
    fn legacy_presets_migrate_once_without_resurrecting_deleted_defaults() {
        let style = PenStyle {
            width: 9.,
            ..Default::default()
        };
        let mut settings: Settings =
            serde_json::from_value(serde_json::json!({"presets":[style,style]})).unwrap();
        settings.normalize();
        assert_eq!(settings.pen_presets.len(), 1);
        let id = settings.pen_presets[0].id;
        let mut reopened: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        reopened.normalize();
        assert_eq!(reopened.pen_presets.len(), 1);
        assert_eq!(reopened.pen_presets[0].id, id);
        reopened.pen_presets.clear();
        let mut reopened: Settings =
            serde_json::from_str(&serde_json::to_string(&reopened).unwrap()).unwrap();
        reopened.normalize();
        assert!(reopened.pen_presets.is_empty());
    }
    #[test]
    fn malformed_numeric_preferences_are_bounded_without_losing_choices() {
        let mut settings = Settings {
            ui_scale: f32::INFINITY,
            cursor_size: -10.,
            dark: true,
            autosave: false,
            ..Default::default()
        };
        settings.default_pen.width = f32::NAN;
        settings.default_pen.opacity = -1.;
        settings.presets.push(PenStyle {
            width: 9.,
            pressure_gamma: f32::INFINITY,
            ..Default::default()
        });
        settings.normalize();
        assert_eq!(settings.ui_scale, 1.);
        assert_eq!(settings.cursor_size, 4.);
        assert!(settings.dark && !settings.autosave);
        assert!(settings.default_pen.valid());
        assert!(
            settings
                .pen_presets
                .iter()
                .all(|preset| preset.style.valid())
        );
    }

    #[test]
    fn legacy_segment_eraser_migrates_and_new_sizes_are_bounded() {
        let mut settings: Settings =
            serde_json::from_value(serde_json::json!({"segment_eraser":true,"eraser_radius":1000}))
                .unwrap();
        settings.normalize();
        assert_eq!(settings.effective_eraser_mode(), EraserMode::Segment);
        assert_eq!(settings.eraser_radius, 80.);
        assert!(
            serde_json::to_value(&settings)
                .unwrap()
                .get("segment_eraser")
                .is_none()
        );
    }
    #[test]
    fn legacy_recognition_preferences_are_ignored_and_not_saved_again() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "dark": true,
            "auto_recognition": true,
            "ocr_engine": "trocr",
            "trocr_model": "/old/model",
            "math_model": "/old/math",
            "python": "/old/python",
            "spellcheck": true,
            "recognition_language": "eng",
            "strike_delete": true,
            "insertion_gesture": true
        }))
        .unwrap();
        assert!(settings.dark);
        assert!(settings.hold_shapes);
        // Preferences from releases before the tour show it once; finishing
        // it is remembered across saving and loading.
        assert!(settings.tour_due());
        let mut finished = settings.clone();
        finished.tour_version = TOUR_VERSION;
        let reloaded: Settings = serde_json::from_value(serde_json::to_value(&finished).unwrap()).unwrap();
        assert!(!reloaded.tour_due());
        let saved = serde_json::to_value(settings).unwrap();
        for field in [
            "auto_recognition",
            "ocr_engine",
            "trocr_model",
            "math_model",
            "python",
            "spellcheck",
            "recognition_language",
            "strike_delete",
            "insertion_gesture",
        ] {
            assert!(
                saved.get(field).is_none(),
                "Retired setting {field} survived"
            );
        }
    }
}
