// SPDX-License-Identifier: GPL-2.0-only
//! Converts a `viewmodel::Row` into the Slint-generated `SettingRow` struct
//! and builds the `ModelRc<SettingRow>` a `SettingsList` renders.
//!
//! Kept separate from `viewmodel` so that module stays Slint-free; this one
//! is the only place that knows about both worlds.

use logi_wheel_core::curve::{Curve, FULL};
use logi_wheel_core::response_view::{self, ResponseRole};
use logi_wheel_core::{lightsync, oled, Access, Category, Color, Error, Kind, Value, WheelModel, ACCESSORY_REGISTRY, REGISTRY, CLASSIC_REGISTRY};

use logi_wheel_core::games::{self, SetupAction};
use logi_wheel_core::helpers;
use logi_wheel_core::launchers::DiscoveredGame;
use logi_wheel_core::tfsim;

use crate::viewmodel::Row;
use logi_wheel_core::telemetry_helpers as th;
use crate::{AddableGame, CurvePoint, LedColor, SettingRow, SetupEffect, SetupGame, SlotNameRow};

// Stable `SettingRow.kind` tag numbering; keep in sync with the doc comment
// on `SettingRow` and the per-kind branches in `ui/widgets.slint`.
pub const KIND_PERCENT: i32 = 0;
pub const KIND_INT_RANGE: i32 = 1;
pub const KIND_ENUM: i32 = 2;
pub const KIND_TOGGLE: i32 = 3;
pub const KIND_TEXT: i32 = 4;
pub const KIND_ACTION: i32 = 5;
/// Any read-only attribute, regardless of its `Kind`: rendered as a plain
/// value.
pub const KIND_READONLY: i32 = 6;
/// A curve row: rendered as a button that opens the curve editor overlay.
pub const KIND_CURVE: i32 = 7;
/// An RGB strip row: rendered as a button that opens the RGB strip editor
/// overlay.
pub const KIND_RGB: i32 = 8;
/// A slot-text row (onboard profile renaming): rendered as a button that
/// opens the slot-text editor overlay.
pub const KIND_SLOTTEXT: i32 = 9;
/// A pedal deadzone pair: rendered as two SpinBoxes (lower/upper).
pub const KIND_PAIR: i32 = 10;
/// The active-profile row (`wheel_profile`), rewritten from its generic
/// `KIND_INT_RANGE` tag once the onboard profile names are known: rendered
/// as a ComboBox of "N: name" labels instead of a number spinner. Only
/// `apply_profile_choices` sets this tag; `kind_tag` never produces it,
/// since the profile names live in a different row (`wheel_profile_names`)
/// this stateless function cannot see.
pub const KIND_PROFILE: i32 = 11;
/// The LIGHTSYNC effect row (`wheel_led_effect`), rewritten from its
/// generic `KIND_INT_RANGE` tag on the composed LIGHTSYNC page: rendered
/// as a ComboBox over `lightsync::dropdown_labels` and committed through
/// the dedicated `edit-light-effect` callback (a CUSTOM pick writes two
/// attrs, so the plain index-commit paths do not fit). Only
/// `apply_lightsync_effect` sets this tag, same convention as
/// `KIND_PROFILE`.
pub const KIND_LIGHT_EFFECT: i32 = 12;
/// The synthetic "Edit slot" row `compose_lightsync` appends: a button
/// (enabled only while a CUSTOM effect is active, via `bool_value`) that
/// opens the slot editor overlay. Never produced by `kind_tag`; the row
/// does not exist in the registry.
pub const KIND_LIGHT_SLOT: i32 = 13;
/// The "Edit screen..." button row: opens the OLED editor overlay
/// (`oled_editor.slint`). Synthetic, like the slot editor's row.
pub const KIND_OLED_EDIT: i32 = 15;
/// A per-axis shaping toggle row `compose_response_view` inserts: a Switch whose
/// own label reads "Sensitivity" (off) or "Curve" (on). Never produced by
/// `kind_tag`; the row does not exist in the registry (its attr is
/// `response_view::toggle_attr`'s reserved `ui:` name, intercepted in `main.rs`).
pub const KIND_SHAPING: i32 = 14;

/// The synthetic "Edit slot" row's attr. Not a sysfs attribute: it only
/// exists so the row can be found in the model (`update_row`'s
/// find-by-attr) and so its button callback has something to report.
pub const LIGHT_EDIT_SLOT_ATTR: &str = "lightsync_edit_slot";
/// The synthetic attr the screen editor button reports.
pub const OLED_EDIT_ATTR: &str = "oled_edit";

// --- Info/Testing page wheel photo ---
//
// `InfoPage`'s `wheel-kind` property (`ui/info_page.slint`) selects between
// the three product photos embedded as Slint assets; the numbering must
// match that Slint `if`/`else` chain exactly.

/// No photo: the wheel has not been identified. Distinct from every real
/// product so an unidentified wheel shows nothing rather than asserting a
/// model it may not be. It used to fall back to the RS50 photo, which meant
/// a G923 whose probe had failed displayed a confident picture of a
/// different wheel (issue #27).
pub const WHEEL_IMAGE_UNKNOWN: i32 = -1;
/// The RS50 (`046d:c276`).
pub const WHEEL_IMAGE_RS50: i32 = 0;
/// The G PRO Racing Wheel (`046d:c268`/`046d:c272`).
pub const WHEEL_IMAGE_GPRO: i32 = 1;
/// The G923 (`046d:c266`/`046d:c26e`, any edition).
pub const WHEEL_IMAGE_G923: i32 = 2;

/// The Info/Testing page's product photo for `model`, one of the
/// `WHEEL_IMAGE_*` constants above.
pub fn wheel_image_index(model: WheelModel) -> i32 {
    match model {
        WheelModel::GPro => WHEEL_IMAGE_GPRO,
        WheelModel::G923 => WHEEL_IMAGE_G923,
        WheelModel::Rs50 => WHEEL_IMAGE_RS50,
        WheelModel::Unknown => WHEEL_IMAGE_UNKNOWN,
    }
}

/// Resolve the Info page's firmware string when a `Response::Info` arrives
/// after `Response::Rows` already set `current` (the row path keeps a DD
/// wheel's multi-line base/motor text; `Response::Info`'s own `candidate`
/// is always `Device::info`'s "/"-joined single line, the only source a
/// G923 has since it carries no `wheel_firmware` sysfs at all). Keep
/// `current` when Rows already supplied something, so the joined form
/// never flattens the DD wheels' two-line display; fall back to
/// `candidate` only when Rows left the field empty (a G923, or a DD wheel
/// whose sysfs read itself came back empty).
pub fn merge_info_firmware(current: &str, candidate: &str) -> String {
    if current.is_empty() {
        candidate.to_string()
    } else {
        current.to_string()
    }
}

fn is_read_only(attr: &str) -> bool {
    REGISTRY.iter().chain(CLASSIC_REGISTRY.iter()).chain(ACCESSORY_REGISTRY.iter()).any(|s| s.attr == attr && s.access == Access::ReadOnly)
}

/// The uppercase group title a setting's row is bucketed under in the
/// redesigned GUI pages (see `SettingGroup` in `ui/components.slint`). The
/// grouping lives here rather than in `logi-wheel-core`'s registry so the TUI
/// (which renders one flat list per category) stays untouched. Consecutive
/// rows sharing a title render inside one card; `row_groups` derives the
/// page's ordered distinct titles from the composed rows. Synthetic rows
/// (the per-axis shaping toggle, the LIGHTSYNC "Edit slot" button) are
/// grouped with their block. An unknown attr returns "" (no card header).
pub fn attr_group(attr: &str) -> &'static str {
    if let Some(ax) = response_view::toggle_axis(attr) {
        return axis_group(ax);
    }
    if attr == LIGHT_EDIT_SLOT_ATTR {
        return "CUSTOM SLOT";
    }
    if attr == OLED_EDIT_ATTR {
        return "SCREEN";
    }
    match attr {
        "wheel_strength" | "wheel_ffb_filter" | "wheel_ffb_filter_auto" => "STRENGTH",
        "wheel_damping" | "wheel_spring_damping" => "FEEL",
        "wheel_trueforce" | "wheel_texture_route" => "TRUEFORCE",
        "wheel_texture_intensity" | "wheel_texture_cylinders" | "wheel_texture_rpm"
        | "wheel_tf_merge" => "TRUEFORCE TEXTURE",
        "wheel_ffb_constant_sign" => "ADVANCED",
        "wheel_range" | "wheel_range_restore" => "ROTATION",
        "wheel_sensitivity" | "wheel_response_curve" | "wheel_calibrate_here" => "RESPONSE",
        "wheel_rev_level" => "REV LIGHTS",
        "wheel_oled" | "wheel_oled_layouts" => "SCREEN",
        "wheel_combined_pedals" | "wheel_brake_force" => "GENERAL",
        "wheel_throttle_sensitivity" | "wheel_throttle_curve" | "wheel_throttle_deadzone" => {
            "THROTTLE"
        }
        "wheel_brake_sensitivity" | "wheel_brake_curve" | "wheel_brake_deadzone" => "BRAKE",
        "wheel_clutch_sensitivity" | "wheel_clutch_curve" | "wheel_clutch_deadzone" => "CLUTCH",
        "wheel_handbrake_sensitivity" | "wheel_handbrake_curve"
        | "wheel_handbrake_actuation" => "HANDBRAKE",
        "wheel_accessory_mode" => "ACCESSORY",
        "wheel_shift_actuation" => "SHIFTER",
        "wheel_led_effect" | "wheel_led_brightness" => "STRIP",
        "wheel_led_slot" | "wheel_led_slot_name" | "wheel_led_colors" | "wheel_led_direction"
        | "wheel_led_slot_brightness" | "wheel_led_apply" => "SLOT",
        "wheel_mode" => "MODE",
        "wheel_profile" | "wheel_profile_names" => "ONBOARD PROFILES",
        "wheel_serial" | "wheel_firmware" => "THIS WHEEL",
        // The G923's classic engine (CLASSIC_REGISTRY): its own small
        // group per category, since it never shares a card with the DD
        // rows above (a device only ever has one registry's worth of
        // rows at a time).
        "range" => "ROTATION",
        "gain" | "autocenter" => "STRENGTH",
        "spring_level" | "damper_level" => "GAME EFFECTS",
        "combine_pedals" => "GENERAL",
        "rs_accessory_mode" | "rs_shift_actuation" | "rs_handbrake_actuation" | "rs_handbrake_sensitivity" | "rs_save_actuation" => "RS SHIFTER & HANDBRAKE",
        _ => "",
    }
}

/// The group title of one shaping axis's block (its sensitivity/curve/
/// deadzone rows and the injected toggle). Steering's shaping lives under
/// the steering "Response" card; each pedal has its own card.
fn axis_group(ax: response_view::Axis) -> &'static str {
    match ax {
        response_view::Axis::Steering => "RESPONSE",
        response_view::Axis::Throttle => "THROTTLE",
        response_view::Axis::Brake => "BRAKE",
        response_view::Axis::Clutch => "CLUTCH",
        response_view::Axis::Handbrake => "HANDBRAKE",
    }
}

/// The ordered distinct group titles present in a page's composed rows, for
/// `SettingsList.groups`. First-seen order, skipping the empty "" title;
/// each becomes one `SettingGroup` card that pulls its matching rows.
pub fn row_groups(items: &[SettingRow]) -> Vec<slint::SharedString> {
    let mut out: Vec<slint::SharedString> = Vec::new();
    for it in items {
        if !it.group.is_empty() && !out.iter().any(|g| g == &it.group) {
            out.push(it.group.clone());
        }
    }
    out
}

/// The SVG path-commands string a curve row's `CurveThumb` draws: one
/// `M`/`L` per control point in the editor's 0..1 screen-fraction space
/// (same space `curve_plot_commands` uses). An empty/degenerate curve falls
/// back to the linear diagonal so the thumbnail is never blank.
pub fn curve_thumb_commands(points: &[(u16, u16)]) -> String {
    let linear = [(0u16, 0u16), (FULL, FULL)];
    let pts: &[(u16, u16)] = if points.len() >= 2 { points } else { &linear };
    let mut out = String::new();
    for (i, &(input, output)) in pts.iter().enumerate() {
        let (x, y) = to_screen_frac(input, output);
        let op = if i == 0 { 'M' } else { 'L' };
        out.push_str(&format!("{op} {x:.5} {y:.5} "));
    }
    out.trim_end().to_string()
}

fn kind_tag(attr: &str, kind: &Kind) -> i32 {
    if is_read_only(attr) {
        return KIND_READONLY;
    }
    match kind {
        Kind::Percent | Kind::ScaledPercent { .. } => KIND_PERCENT,
        Kind::IntRange { .. } => KIND_INT_RANGE,
        Kind::Enum(_) => KIND_ENUM,
        Kind::Toggle { .. } => KIND_TOGGLE,
        Kind::TextField { .. } => KIND_TEXT,
        Kind::Action => KIND_ACTION,
        Kind::Curve => KIND_CURVE,
        Kind::RgbStrip { .. } => KIND_RGB,
        Kind::SlotText { .. } => KIND_SLOTTEXT,
        Kind::Pair { .. } => KIND_PAIR,
        // Never actually reached: every `Kind::RpmFeed` row in the registry
        // is `Access::ReadOnly`, so the `is_read_only` check above already
        // returned `KIND_READONLY`. Kept so this match stays exhaustive.
        Kind::RpmFeed => KIND_READONLY,
    }
}

/// Convert one view-model `Row` into the `SettingRow` the UI renders.
pub fn to_setting_row(row: &Row) -> SettingRow {
    let kind = *row.kind;
    let tag = kind_tag(row.attr, &kind);
    let mut display = row.value.as_ref().map(|v| kind.display(v)).unwrap_or_default();
    // `Kind::display` collapses newlines into " / " for one-line surfaces
    // (the TUI's list style). The GUI's read-only rows grow with their
    // content, so keep the raw multi-line text instead: the firmware attr
    // then shows base on one line and motor on the next.
    if tag == KIND_READONLY {
        if let Some(Value::Text(s)) = &row.value {
            display = s.clone();
        }
    }

    let (min, max, step, unit) = match kind {
        Kind::Percent | Kind::ScaledPercent { .. } => (0, 100, 1, "%"),
        Kind::IntRange { min, max, step, unit } => (min, max, step, unit),
        Kind::Pair { max } => (0, i32::from(max), 1, "%"),
        _ => (0, 0, 0, ""),
    };

    let choices: Vec<slint::SharedString> = match kind {
        Kind::Enum(variants) => variants.iter().map(|s| slint::SharedString::from(*s)).collect(),
        _ => Vec::new(),
    };

    let int_value = match (&kind, &row.value) {
        (Kind::Percent | Kind::ScaledPercent { .. }, Some(Value::Percent(n))) => i32::from(*n),
        (Kind::IntRange { .. }, Some(Value::Int(n))) => *n,
        (Kind::Enum(_), Some(Value::Enum(n))) => i32::from(*n),
        (Kind::Pair { .. }, Some(Value::Pair(lo, _))) => i32::from(*lo),
        _ => 0,
    };

    let int_value2 = match (&kind, &row.value) {
        (Kind::Pair { .. }, Some(Value::Pair(_, hi))) => i32::from(*hi),
        _ => 0,
    };

    let bool_value = matches!(row.value, Some(Value::Bool(true)));

    // Curve rows carry a thumbnail path; everything else leaves it empty.
    let plot = match (&kind, &row.value) {
        (Kind::Curve, Some(Value::Curve(pts))) => curve_thumb_commands(pts),
        (Kind::Curve, _) => curve_thumb_commands(&[]),
        _ => String::new(),
    };

    let text_value = match &row.value {
        Some(Value::Text(s)) => s.clone(),
        _ => String::new(),
    };

    // Say *which* mode the greyed-out control needs, not just that it is
    // greyed out.
    let help = if row.mode_ok {
        row.help.to_string()
    } else if row.mode_req_desktop_only() {
        format!("{} Needs desktop mode.", row.help)
    } else if row.mode_req_onboard_only() {
        format!("{} Needs onboard mode.", row.help)
    } else {
        row.help.to_string()
    };

    SettingRow {
        attr: row.attr.into(),
        label: row.label.into(),
        help: help.into(),
        kind: tag,
        int_value,
        int_value2,
        bool_value,
        text_value: text_value.into(),
        display: display.into(),
        choices: slint::ModelRc::new(slint::VecModel::from(choices)),
        min,
        max,
        step,
        unit: unit.into(),
        available: row.available,
        mode_ok: row.mode_ok,
        error: slint::SharedString::new(),
        group: attr_group(row.attr).into(),
        plot: plot.into(),
        // Freshly built rows start at revision 0; `main.rs` bumps this on
        // every in-place push so touched widgets re-assert their display
        // (see `SettingRow`'s doc in `ui/widgets.slint`).
        revision: 0,
    }
}

/// Build the 5 dropdown labels for the `wheel_profile` row in onboard
/// mode: index `i - 1` is "`i`: `name`" (slots 1..=5) using `names[i - 1]`
/// when present and non-empty, else a "Profile `i`" placeholder. There is
/// no entry for profile 0: that is the desktop (host-driven) state, and
/// the picker only shows while the wheel is in onboard mode. `names` is
/// `wheel_profile_names`'s live value; a short or empty list (unread yet)
/// still yields all 5 labels via the placeholder.
pub fn profile_choice_labels(names: &[String]) -> Vec<slint::SharedString> {
    let mut labels = Vec::with_capacity(5);
    for i in 1..=5usize {
        let name = names.get(i - 1).filter(|n| !n.is_empty());
        let label = match name {
            Some(n) => format!("{i}: {n}"),
            None => format!("{i}: Profile {i}"),
        };
        labels.push(slint::SharedString::from(label));
    }
    labels
}

/// Rewrite `sr` (already built by `to_setting_row` for the `wheel_profile`
/// row) into the onboard profile dropdown: tags it `KIND_PROFILE`,
/// installs `profile_choice_labels(names)` as its choices, and maps
/// `sr.int_value` from the profile number (1-5) to the dropdown index
/// (0-4; the list has no profile-0 entry). A device still reporting
/// profile 0 maps to -1, i.e. no selection. The Slint side commits the
/// index plus one back, undoing the shift. Only meaningful for
/// `wheel_profile`; callers guard on `attr` before calling this.
pub fn apply_profile_choices(sr: &mut SettingRow, names: &[String]) {
    sr.kind = KIND_PROFILE;
    sr.int_value -= 1;
    sr.choices = slint::ModelRc::new(slint::VecModel::from(profile_choice_labels(names)));
}

/// Compose the Profiles page for the wheel's current mode, read off the
/// rows' own `wheel_mode` value (self-consistent with this very reload; a
/// cached mode could be one response behind). Onboard: the Mode row, the
/// onboard profile picker (rewritten via `apply_profile_choices`) and the
/// rename editor row. Desktop: only the Mode row survives; the
/// computer-side profile store takes over below the list (see
/// `ComputerProfiles` in `ui/computer_profiles.slint`), so the wheel-slot
/// picker and the rename editor disappear. Rows for any other category
/// (no `wheel_profile` present) pass through untouched, so `load_rows`
/// can call this unconditionally, same convention as `compose_lightsync`.
pub fn compose_profiles(items: Vec<SettingRow>, names: &[String]) -> Vec<SettingRow> {
    if !items.iter().any(|r| r.attr == "wheel_profile") {
        return items;
    }
    let onboard =
        items.iter().find(|r| r.attr == "wheel_mode").map(|r| r.int_value == 1).unwrap_or(false);
    items
        .into_iter()
        .filter_map(|mut item| match item.attr.as_str() {
            "wheel_profile" => onboard.then(|| {
                apply_profile_choices(&mut item, names);
                item
            }),
            "wheel_profile_names" => onboard.then_some(item),
            _ => Some(item),
        })
        .collect()
}

/// The effect-selector labels as Slint strings, in
/// `lightsync::selection_index` order: the 4 sweeps, the 5 custom slots,
/// plus the trailing raw entry only while `effect` is outside 1-9 (see
/// `lightsync::dropdown_labels`). `slot_names` is the per-slot name cache
/// `main.rs` maintains (see its `led_slot_names` doc); missing, empty or
/// default-named entries fall back to the plain "CUSTOM N" labels.
pub fn lightsync_choice_labels(slot_names: &[String], effect: u8) -> Vec<slint::SharedString> {
    lightsync::dropdown_labels(slot_names, effect).into_iter().map(slint::SharedString::from).collect()
}

/// Rewrite `sr` (already built by `to_setting_row` for the
/// `wheel_led_effect` row, so `sr.int_value` is the raw effect value 1-9)
/// into the composed effect selector: tags it `KIND_LIGHT_EFFECT`,
/// installs the labels, and replaces `int_value` with the selector index
/// for the current effect + `slot` (`wheel_led_slot`'s value, consulted
/// when the effect is 5, custom mode with the active slot; effects 6-9
/// carry their slot in the value itself). Only meaningful for
/// `wheel_led_effect`; callers guard on `attr` before calling this, same
/// convention as `apply_profile_choices`.
pub fn apply_lightsync_effect(sr: &mut SettingRow, slot: i32, slot_names: &[String]) {
    let effect = sr.int_value.clamp(0, u8::MAX as i32) as u8;
    let slot = slot.clamp(0, lightsync::CUSTOM_SLOTS as i32 - 1) as u8;
    sr.kind = KIND_LIGHT_EFFECT;
    sr.int_value = lightsync::selection_index(effect, slot) as i32;
    sr.choices = slint::ModelRc::new(slint::VecModel::from(lightsync_choice_labels(slot_names, effect)));
}

/// Record one slot-name read in the per-slot cache the effect selector's
/// CUSTOM labels are built from. `slot` MUST be the slot that was active
/// when `name` was read (`wheel_led_slot_name` only ever reads the ACTIVE
/// slot's name), and only that one entry is written: attributing a name to
/// any other slot is exactly the poisoned-cache bug this guards against.
/// An out-of-range slot is ignored rather than panicking.
pub fn record_led_slot_name(cache: &mut [String], slot: i32, name: &str) {
    if let Some(entry) = usize::try_from(slot).ok().and_then(|i| cache.get_mut(i)) {
        *entry = name.to_string();
    }
}

/// Build the synthetic "Edit slot" row `compose_lightsync` appends.
/// `bool_value` carries the enabled condition (a CUSTOM effect is active);
/// `available`/`mode_ok` are inherited from the effect row so the button
/// greys out alongside it instead of promising an editor a wheel without
/// LIGHTSYNC cannot honor.
fn light_slot_row(effect: i32, available: bool, mode_ok: bool) -> SettingRow {
    SettingRow {
        attr: LIGHT_EDIT_SLOT_ATTR.into(),
        label: "Custom slot".into(),
        help: "A custom slot is a saved lighting preset: colors, direction, name and brightness. Pick a CUSTOM effect above, then edit the active slot here.".into(),
        kind: KIND_LIGHT_SLOT,
        int_value: 0,
        int_value2: 0,
        bool_value: (5..=9).contains(&effect),
        text_value: slint::SharedString::new(),
        display: slint::SharedString::new(),
        choices: slint::ModelRc::new(slint::VecModel::<slint::SharedString>::default()),
        min: 0,
        max: 0,
        step: 0,
        unit: slint::SharedString::new(),
        available,
        mode_ok,
        error: slint::SharedString::new(),
        group: attr_group(LIGHT_EDIT_SLOT_ATTR).into(),
        plot: slint::SharedString::new(),
        revision: 0,
    }
}

/// Compose the LIGHTSYNC page out of the generic Leds rows: keep Effect
/// (rewritten into the composed selector) and Brightness, append the
/// "Edit slot" button row, and drop the slot-scoped rows (slot, name,
/// colors, direction, slot brightness, apply), which are all edited
/// through the slot editor overlay instead. Rows for any other category
/// (no `wheel_led_effect` present) pass through untouched, so `load_rows`
/// can call this unconditionally. The registry itself is not consulted:
/// everything needed (the raw effect and slot values) is read off the
/// rows, which a whole-category reload always carries together.
pub fn compose_lightsync(items: Vec<SettingRow>, slot_names: &[String]) -> Vec<SettingRow> {
    let Some(effect_row) = items.iter().find(|r| r.attr == "wheel_led_effect") else {
        return items;
    };
    let effect = effect_row.int_value;
    let (available, mode_ok) = (effect_row.available, effect_row.mode_ok);
    let slot = items.iter().find(|r| r.attr == "wheel_led_slot").map(|r| r.int_value).unwrap_or(0);
    let mut out = Vec::with_capacity(3);
    let mut screen: Option<SettingRow> = None;
    for mut item in items {
        match item.attr.as_str() {
            "wheel_led_effect" => {
                apply_lightsync_effect(&mut item, slot, slot_names);
                out.push(item);
            }
            "wheel_led_brightness" => out.push(item),
            // The screen: its raw frame row stays (it is the truth of what
            // is on the panel, and a shell-syntax escape hatch), the layout
            // listing is the editor's job, and the editor button follows.
            // Held back so the strip's rows come first regardless of where
            // the registry happens to list the screen.
            "wheel_oled" => screen = Some(item),
            _ => {}
        }
    }
    out.push(light_slot_row(effect, available, mode_ok));
    // The raw frame row stays in the registry for the terminal app, the
    // CLI and profiles; the window shows one row that says what is on the
    // screen and opens the editor. Typing a frame by hand is the editor's
    // custom section.
    if let Some(row) = screen {
        out.push(oled_edit_row(row.available, row.mode_ok, &row.text_value));
    }
    out
}

/// The screen row: what the panel shows now, and the button that opens the
/// editor. Greys out with the raw row it stands in for.
fn oled_edit_row(available: bool, mode_ok: bool, frame: &str) -> SettingRow {
    SettingRow {
        attr: OLED_EDIT_ATTR.into(),
        label: "Screen".into(),
        help: "What the base's screen shows: a dashboard fed by the game, a gauge, or a message of your own. Choosing nothing leaves the wheel its own menu.".into(),
        kind: KIND_OLED_EDIT,
        int_value: 0,
        int_value2: 0,
        bool_value: true,
        text_value: slint::SharedString::new(),
        display: format!("Now: {}", oled::describe(frame)).into(),
        choices: slint::ModelRc::new(slint::VecModel::<slint::SharedString>::default()),
        min: 0,
        max: 0,
        step: 0,
        unit: slint::SharedString::new(),
        available,
        mode_ok,
        error: slint::SharedString::new(),
        group: attr_group(OLED_EDIT_ATTR).into(),
        plot: slint::SharedString::new(),
        revision: 0,
    }
}

/// The editor's field model for `layout` with the staged `values`.
/// The presets, for the editor's "what to show" list.
pub fn oled_presets_model() -> slint::ModelRc<crate::OledPreset> {
    let rows: Vec<crate::OledPreset> = oled::PRESETS
        .iter()
        .map(|p| crate::OledPreset { name: p.name.into(), what: p.what.into() })
        .collect();
    slint::ModelRc::new(slint::VecModel::from(rows))
}

/// The layout's fields with their staged values, each with a hint on what
/// fits: a character budget for text, the 0 to 255 range for a gauge.
pub fn oled_fields_model(layout: &oled::Layout, values: &[String]) -> slint::ModelRc<crate::OledField> {
    let rows: Vec<crate::OledField> = layout
        .fields
        .iter()
        .enumerate()
        .map(|(i, f)| crate::OledField {
            label: f.label().into(),
            hint: match f {
                oled::Field::Text { width, .. } => format!("up to {width} characters").into(),
                oled::Field::Number { .. } => "0 to 255".into(),
            },
            value: values.get(i).cloned().unwrap_or_default().into(),
        })
        .collect();
    slint::ModelRc::new(slint::VecModel::from(rows))
}

/// The preview rows for the overlay. Two-zone rows are pre-spaced for a
/// monospace face: first character, then the rest right-aligned in the
/// field's width, which is how the panel places them.
pub fn oled_preview_model(layout: &oled::Layout, values: &[String]) -> slint::ModelRc<crate::OledRow> {
    let rows: Vec<crate::OledRow> = oled::preview(layout, &oled::sample_values(values))
        .into_iter()
        .map(|r| {
            let (text, align) = match r.align {
                oled::Align::TwoZone => {
                    let mut chars = r.text.chars();
                    match chars.next() {
                        Some(first) if !r.text.starts_with(' ') => {
                            let rest: String = chars.collect();
                            (format!("{first}{rest:>9}"), 0)
                        }
                        _ => (r.text.trim_start().to_string(), 2),
                    }
                }
                oled::Align::Left => (r.text, 0),
                oled::Align::Centre => (r.text, 1),
                oled::Align::Right => (r.text, 2),
            };
            crate::OledRow {
                text: text.into(),
                size: match r.size {
                    oled::Size::Small => 0,
                    oled::Size::Medium => 1,
                    oled::Size::Large => 2,
                    oled::Size::VeryLarge => 3,
                },
                align,
            }
        })
        .collect();
    slint::ModelRc::new(slint::VecModel::from(rows))
}

/// Build one synthetic per-axis shaping toggle row `compose_response_view`
/// inserts. A `KIND_SHAPING` Switch wearing that axis's reserved
/// `response_view::toggle_attr` attr: it commits through the same `edit-switch`
/// callback every real toggle uses, and `main.rs` intercepts those attrs
/// there to flip its local view state instead of sending a worker request
/// (the toggles are pure view state, never a device write).
fn shaping_toggle_row(axis: response_view::Axis, curve: bool) -> SettingRow {
    SettingRow {
        attr: response_view::toggle_attr(axis).into(),
        label: response_view::toggle_label(axis).into(),
        help: response_view::TOGGLE_HELP.into(),
        kind: KIND_SHAPING,
        int_value: 0,
        int_value2: 0,
        bool_value: curve,
        text_value: slint::SharedString::new(),
        display: slint::SharedString::new(),
        choices: slint::ModelRc::new(slint::VecModel::<slint::SharedString>::default()),
        min: 0,
        max: 0,
        step: 0,
        unit: slint::SharedString::new(),
        available: true,
        mode_ok: true,
        error: slint::SharedString::new(),
        group: axis_group(axis).into(),
        plot: slint::SharedString::new(),
        revision: 0,
    }
}

/// Compose a category's rows for the per-axis shaping toggles: when any row
/// is a shaping generator (a sensitivity or a curve; see `response_view::role`),
/// insert each axis's toggle row right before that axis's first row (its
/// block heading) and keep only the rows `response_view::visible` allows for the
/// current toggles (an axis on "Sensitivity" hides its curve, an axis on
/// "Curve" hides its sensitivity, deadzones and everything else stay). Rows
/// for a category with no shaping generators pass through untouched, so
/// `load_rows` can call this unconditionally, same convention as
/// `compose_lightsync`.
pub fn compose_response_view(items: Vec<SettingRow>, toggles: response_view::AxisToggles) -> Vec<SettingRow> {
    if !items.iter().any(|r| response_view::role(r.attr.as_str()) != ResponseRole::Neutral) {
        return items;
    }
    // An axis with no available generator row has nothing for its toggle to
    // switch between (the handbrake pair on a wheel with no accessory
    // attached), so it gets no toggle at all rather than one that offers a
    // choice which cannot change anything. Keyed on availability, not on the
    // handbrake specifically, so any future axis behaves the same way. Mirrors
    // the TUI's `response_view_rows`.
    let live: Vec<response_view::Axis> = response_view::Axis::ALL
        .iter()
        .copied()
        .filter(|ax| items.iter().any(|r| response_view::axis(r.attr.as_str()) == Some(*ax) && r.available))
        .collect();
    let mut out = Vec::with_capacity(items.len() + response_view::Axis::ALL.len());
    let mut headed: Vec<response_view::Axis> = Vec::new();
    for item in items {
        if let Some(ax) = response_view::axis(item.attr.as_str()) {
            if !headed.contains(&ax) && live.contains(&ax) {
                headed.push(ax);
                out.push(shaping_toggle_row(ax, toggles.get(ax)));
            }
        }
        if response_view::visible(item.attr.as_str(), toggles) {
            out.push(item);
        }
    }
    out
}

/// Build the `ModelRc<SettingRow>` for a whole category's rows. `edit_error`
/// is `(attr, message)` for a failed edit: it is attached to the one row
/// that failed so the list shows an inline error next to the offending
/// control, while every other row reverts to its freshly re-read value.
///
/// Not called from `main.rs` any more: a whole-category reload now mutates
/// the persistent rows model in place via `setting_rows`, and a single
/// edit's result via `to_setting_row_with_error`, neither of which needs a
/// fresh `ModelRc`. Kept (and still tested) as the one place this exact
/// "rows plus one attached error" conversion is documented and verified.
#[allow(dead_code)]
pub fn rows_model(rows: &[Row], edit_error: Option<(&str, &str)>) -> slint::ModelRc<SettingRow> {
    let items: Vec<SettingRow> = rows
        .iter()
        .map(|row| {
            let mut sr = to_setting_row(row);
            if let Some((attr, message)) = edit_error {
                if row.attr == attr {
                    sr.error = message.into();
                }
            }
            sr
        })
        .collect();
    slint::ModelRc::new(slint::VecModel::from(items))
}

/// Convert `rows` into a plain `Vec<SettingRow>` (the same mapping
/// `rows_model` does, minus the `ModelRc`/`VecModel` wrapping). Used for a
/// whole-category reload against the persistent rows model `main.rs` keeps
/// alive for the life of the app: that model's contents are mutated in
/// place (`set_row_data`/`set_vec`) rather than the model itself being
/// replaced, so nothing here needs to allocate a fresh `ModelRc`.
pub fn setting_rows(rows: &[Row]) -> Vec<SettingRow> {
    rows.iter().map(to_setting_row).collect()
}

/// Convert one `Row` into the `SettingRow` a single-row model update pushes
/// (`Response::RowUpdated`), with `error` (the edit's failure message, if
/// any) attached directly. Same conversion `to_setting_row` does; there is
/// only the one row here, so there is no attr to match against the way
/// `rows_model`'s `edit_error` does.
pub fn to_setting_row_with_error(row: &Row, error: Option<&str>) -> SettingRow {
    let mut sr = to_setting_row(row);
    if let Some(message) = error {
        sr.error = message.into();
    }
    sr
}

/// Which of `Category::ALL` belong in the sidebar for a wheel of `model`:
/// every category with content (`WheelModel::category_has_content`), in
/// `Category::ALL`'s order. A G923 has no LIGHTSYNC rows at all (see
/// `CLASSIC_REGISTRY`), so `Leds` is dropped; `Profiles` stays (the
/// computer-side store still snapshots its own four settings, just with no
/// onboard slot picker or mode row alongside it - see `show-computer-
/// profiles` in `ui/app.slint`). A DD wheel (`Rs50`/`GPro`/`Unknown`) keeps
/// every category, unchanged from before this function existed.
///
/// This is the single source of truth the sidebar's labels and its index
/// mapping (`category_at`/`index_of` below) are both built from, so the two
/// can never disagree about which row is at which index - the failure mode
/// task 22 ran into when it left the labels list as the untouched
/// `Category::ALL` and tried to hide widgets after the fact instead.
///
/// `Accessory` is the exception: it is the RS Shifter & Handbrake on its
/// own USB cable, a separate device, so it is listed while that device is
/// plugged in (`standalone_rs`) whatever the wheel.
pub fn visible_categories(model: WheelModel, standalone_rs: bool) -> Vec<Category> {
    Category::ALL
        .iter()
        .copied()
        .filter(|c| if *c == Category::Accessory { standalone_rs } else { model.category_has_content(*c) })
        .collect()
}

/// Sidebar labels for `visible`, in the order the index the sidebar reports
/// (`select-category(index)`) is resolved against. `visible` is normally
/// `visible_categories(model)`; callers must use the same list for this and
/// for `category_at`/`index_of`, or the index mapping and the labels drift
/// apart.
pub fn category_labels_model(visible: &[Category]) -> slint::ModelRc<slint::SharedString> {
    let labels: Vec<slint::SharedString> =
        visible.iter().map(|c| slint::SharedString::from(c.label())).collect();
    slint::ModelRc::new(slint::VecModel::from(labels))
}

/// Resolve a sidebar row index (as the Slint `select-category` callback
/// hands it back) to the `Category` it represents, against `visible` (see
/// `category_labels_model`). Slint only ever reports an index the `for`
/// loop actually produced, but a negative or past-the-end value is clamped
/// rather than indexed into a panic. Panics if `visible` is empty (it never
/// is: `Info` always has content, for every model).
pub fn category_at(visible: &[Category], index: i32) -> Category {
    let last = visible.len() as i32 - 1;
    visible[index.clamp(0, last) as usize]
}

/// The inverse of `category_at`: which sidebar row index highlights
/// `category` in `visible`, or `-1` if `category` was filtered out of
/// `visible` entirely (a hidden category can never be the selected one, so
/// -1 - never a valid sidebar index - is the right sentinel, matching the
/// `setup-index`/`info-index`/etc. "unset" convention on the Slint side;
/// unlike a fallback to `0`, it can never collide with a real, different,
/// visible category's index).
pub fn index_of(visible: &[Category], category: Category) -> i32 {
    visible.iter().position(|c| *c == category).map(|i| i as i32).unwrap_or(-1)
}

// --- curve editor <-> Curve conversions ---
//
// The curve editor (`ui/curve_editor.slint`) never touches a raw `(u16,
// u16)` curve point: it only ever draws and drags plain 0..1 screen
// fractions. `x` is always the input fraction (0 = min input, 1 = max
// input); `y` is the *screen* fraction (0 = top/full output, 1 =
// bottom/zero output), so a higher output value plots nearer the top. These
// helpers are the only place that conversion happens, in both directions.

/// Convert one `(input, output)` curve sample (each 0..=FULL) into the
/// editor's screen-fraction space.
fn to_screen_frac(input: u16, output: u16) -> (f32, f32) {
    let x = f32::from(input) / f32::from(FULL);
    let y = 1.0 - f32::from(output) / f32::from(FULL);
    (x, y)
}

/// Convert one screen fraction back to a `0..=FULL` curve value, clamping
/// anything a drag pushed outside `0.0..=1.0`.
fn from_frac(f: f32) -> u16 {
    (f.clamp(0.0, 1.0) * f32::from(FULL)).round() as u16
}

// The plot draws `curve.compose()`, which squeezes every control point's
// INPUT into the span left between the deadzones and leaves its output
// alone. The control points are authored in the uncompressed space, so
// with a deadzone set the two spaces disagree along x, and a handle drawn
// at its raw input sits beside the line it belongs to rather than on it
// (and a click landed a point where the hover ghost had not promised).
// These two convert between the spaces so everything the editor draws and
// everything a gesture edits live in the plot's space. With both deadzones
// at zero the span is the whole axis and both are the identity.

/// The plot x a control point at `input` is drawn at.
fn input_to_plot(curve: &Curve, input: u16) -> u16 {
    let lo = u32::from(curve.lower_deadzone()) * u32::from(FULL) / 100;
    let hi = u32::from(100 - curve.upper_deadzone()) * u32::from(FULL) / 100;
    let span = hi.saturating_sub(lo);
    (lo + u32::from(input) * span / u32::from(FULL)) as u16
}

/// The control-point input a plot x refers to: `input_to_plot` inverted,
/// clamped into the deadzone span so a click inside a deadzone authors the
/// nearest real input rather than an out-of-range one.
fn plot_to_input(curve: &Curve, plot: u16) -> u16 {
    let lo = u32::from(curve.lower_deadzone()) * u32::from(FULL) / 100;
    let hi = u32::from(100 - curve.upper_deadzone()) * u32::from(FULL) / 100;
    let span = hi.saturating_sub(lo);
    if span == 0 {
        return 0;
    }
    let clamped = u32::from(plot).clamp(lo, hi);
    ((clamped - lo) * u32::from(FULL) / span) as u16
}

/// Build the SVG-style path-commands string `curve_editor.slint`'s `Path`
/// draws: one `M`/`L` command per `curve.compose()` sample, in screen-
/// fraction space (the `Path` itself uses a `1x1` viewbox, so these
/// fractions are exactly its coordinate system).
pub fn curve_plot_commands(curve: &Curve) -> String {
    let mut out = String::new();
    for (i, &(input, output)) in curve.compose().iter().enumerate() {
        let (x, y) = to_screen_frac(input, output);
        let op = if i == 0 { 'M' } else { 'L' };
        out.push_str(&format!("{op} {x:.6} {y:.6} "));
    }
    out.trim_end().to_string()
}

/// Convert `curve.points()` (the draggable control points, not the composed
/// plot) into `(x_frac, y_frac)` pairs, same screen-fraction space as
/// `curve_plot_commands`. Shared by `curve_control_points` (the Slint-facing
/// list) and `control_point_fracs` (the Rust-side hit-testing list), so both
/// stay in exact agreement.
fn control_point_frac_pairs(curve: &Curve) -> Vec<(f32, f32)> {
    curve
        .points()
        .iter()
        .map(|&(input, output)| to_screen_frac(input_to_plot(curve, input), output))
        .collect()
}

/// Convert `curve.points()` (the draggable control points, not the composed
/// plot) into the editor's `CurvePoint` list, same screen-fraction space as
/// `curve_plot_commands`.
pub fn curve_control_points(curve: &Curve) -> slint::ModelRc<CurvePoint> {
    let points: Vec<CurvePoint> =
        control_point_frac_pairs(curve).into_iter().map(|(x, y)| CurvePoint { x, y }).collect();
    slint::ModelRc::new(slint::VecModel::from(points))
}

/// Same control points as `curve_control_points`, as plain `(x_frac, y_frac)`
/// tuples for Rust-side hit-testing (`grab-point`'s nearest-point search),
/// without going through the Slint model type.
pub fn control_point_fracs(curve: &Curve) -> Vec<(f32, f32)> {
    control_point_frac_pairs(curve)
}

/// Apply the editor's `move-point` callback (a control point index plus its
/// new screen-fraction position) to `curve`. `Curve::move_point` itself
/// clamps the input/output against the point's neighbours and leaves the
/// endpoints untouched, so this only needs to undo the screen-fraction
/// conversion before delegating.
pub fn apply_move_point(curve: &mut Curve, index: usize, x_frac: f32, y_frac: f32) {
    let input = plot_to_input(curve, from_frac(x_frac));
    let output = from_frac(1.0 - y_frac.clamp(0.0, 1.0));
    curve.move_point(index, input, output);
}

/// Apply the editor's `add-point` callback (an input screen-fraction) to
/// `curve`.
pub fn apply_add_point(curve: &mut Curve, x_frac: f32) {
    let input = plot_to_input(curve, from_frac(x_frac));
    curve.add_point(input);
}

/// The composed curve's output at the input screen-fraction `x_frac`, as a
/// screen-fraction y. Drives the editor's hover ghost: the hollow point
/// snaps to the curve, previewing exactly where `apply_add_point` (which
/// inserts at the curve's interpolated output) would land a new point.
pub fn curve_ghost_y_frac(curve: &Curve, x_frac: f32) -> f32 {
    let output = logi_wheel_core::curve::interp(&curve.compose(), from_frac(x_frac));
    1.0 - f32::from(output) / f32::from(FULL)
}

/// Apply the lower-deadzone slider's raw `int` (the Slint `Slider` reports a
/// `float` rounded to a plain `int` in `curve_editor.slint`) to `curve`,
/// clamping into the `u8` range `Curve::set_lower_deadzone` itself expects.
pub fn apply_lower_deadzone(curve: &mut Curve, v: i32) {
    curve.set_lower_deadzone(v.clamp(0, 99) as u8);
}

/// The upper-deadzone counterpart of `apply_lower_deadzone`.
pub fn apply_upper_deadzone(curve: &mut Curve, v: i32) {
    curve.set_upper_deadzone(v.clamp(0, 99) as u8);
}

// --- RGB strip editor <-> Vec<Color> conversions ---
//
// `ui/rgb_strip.slint` never touches `logi_wheel_core::Color`: each swatch is
// plain 0..255 channel ints (`LedColor`) so the component can paint its
// background with Slint's builtin `rgb()` function. These helpers are the
// only place that conversion happens, in both directions, same pattern as
// the curve editor's screen-fraction helpers above.

fn clamp_channel(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// Convert `colors` into the swatch list `rgb_strip.slint` renders.
pub fn rgb_leds_model(colors: &[Color]) -> slint::ModelRc<LedColor> {
    let items: Vec<LedColor> =
        colors.iter().map(|c| LedColor { r: i32::from(c.r), g: i32::from(c.g), b: i32::from(c.b) }).collect();
    slint::ModelRc::new(slint::VecModel::from(items))
}

/// `attr`'s default color list: every LED black, at that setting's own
/// `Kind::RgbStrip::leds` count. Seeds the editor when no live value has
/// been read yet (row unavailable on this wheel, or not seen since the app
/// started). Any other attr (should not happen; only an `RgbStrip`-kind
/// row's "Edit colors" button opens this editor) yields an empty list.
pub fn default_rgb(attr: &str) -> Vec<Color> {
    match REGISTRY.iter().find(|s| s.attr == attr).map(|s| s.kind) {
        Some(Kind::RgbStrip { leds }) => vec![Color { r: 0, g: 0, b: 0 }; leds],
        _ => Vec::new(),
    }
}

/// Apply the picker's per-channel sliders (`set-color(index, r, g, b)`) to
/// `colors`, clamping each channel into `u8` (the sliders are already
/// `0..255`, but a defensive clamp costs nothing). An out-of-range `index`
/// (should not happen; every caller derives it from `colors`' own length,
/// same as the curve editor's control-point indices) is a no-op rather than
/// a panic.
pub fn apply_set_color(colors: &mut [Color], index: usize, r: i32, g: i32, b: i32) {
    if let Some(c) = colors.get_mut(index) {
        *c = Color { r: clamp_channel(r), g: clamp_channel(g), b: clamp_channel(b) };
    }
}

/// Apply the hex field (`set-hex(index, text)`) to `colors`. A bad hex
/// string leaves `colors` untouched rather than partially applying it.
pub fn apply_set_hex(colors: &mut [Color], index: usize, hex: &str) -> Result<(), Error> {
    let c = Color::from_hex(hex)?;
    if let Some(slot) = colors.get_mut(index) {
        *slot = c;
    }
    Ok(())
}

/// Apply "apply to all": every LED becomes `(r, g, b)`.
pub fn apply_to_all(colors: &mut [Color], r: i32, g: i32, b: i32) {
    let c = Color { r: clamp_channel(r), g: clamp_channel(g), b: clamp_channel(b) };
    for slot in colors.iter_mut() {
        *slot = c;
    }
}

// --- slot-text editor <-> Vec<String> conversions ---
//
// `ui/slot_text.slint` never touches `logi_wheel_core::Value`: it renders one
// `SlotNameRow` (1-based slot number plus that slot's name) per entry in the
// `Value::SlotNames` list a `SlotText` row reads back. These helpers are the
// only place that conversion happens, same pattern as `rgb_leds_model` and
// `default_rgb` above.

/// Convert `names` (one entry per onboard slot, index 0 = slot 1) into the
/// slot-name row list the editor renders.
pub fn slot_names_model(names: &[String]) -> slint::ModelRc<SlotNameRow> {
    let items: Vec<SlotNameRow> = names
        .iter()
        .enumerate()
        .map(|(i, name)| SlotNameRow { slot: i as i32 + 1, name: name.clone().into() })
        .collect();
    slint::ModelRc::new(slint::VecModel::from(items))
}

/// `attr`'s default slot-name list: `slots` empty strings, at that setting's
/// own `Kind::SlotText::slots` count. Seeds the editor when no live value has
/// been read yet, same fallback role as `default_rgb`. Any other attr
/// (should not happen; only a `SlotText`-kind row's "Edit slot names" button
/// opens this editor) yields an empty list.
pub fn default_slot_names(attr: &str) -> Vec<String> {
    match REGISTRY.iter().find(|s| s.attr == attr).map(|s| s.kind) {
        Some(Kind::SlotText { slots, .. }) => vec![String::new(); slots as usize],
        _ => Vec::new(),
    }
}

/// `attr`'s per-slot name length limit (`Kind::SlotText::max_len`), for the
/// editor's hint text. Any other attr yields 0.
pub fn slot_text_max_len(attr: &str) -> i32 {
    match REGISTRY.iter().find(|s| s.attr == attr).map(|s| s.kind) {
        Some(Kind::SlotText { max_len, .. }) => max_len as i32,
        _ => 0,
    }
}

/// Apply the editor's `set-slot-name(slot, name)` callback (1-based `slot`)
/// to `names`. An out-of-range slot (should not happen; the editor only ever
/// hands back a slot number it rendered from `names` itself) is a no-op
/// rather than a panic, same convention as `apply_set_color`.
pub fn apply_set_slot_name(names: &mut [String], slot: u8, name: &str) {
    if let Some(n) = names.get_mut(slot.saturating_sub(1) as usize) {
        *n = name.to_string();
    }
}

// The `SetupGame.action` tags a "Your games" row carries; kept in sync
// with the `action-*` properties in `ui/setup.slint`. Each names the
// single enablement control that row shows.
/// Install/remove the TrueForce shim (games with built-in TrueForce).
pub const ACTION_SHIM: i32 = 0;
/// Launch with the logi-ffb helper (older DirectInput games).
pub const ACTION_LOGI_FFB: i32 = 1;
/// The game's own simulated-TrueForce switch + strength.
pub const ACTION_SIM_TF: i32 = 2;
/// Native force feedback, nothing to install.
pub const ACTION_OUT_OF_BOX: i32 = 3;

/// The Slint action tag for a matched registry entry's [`SetupAction`].
fn action_tag(action: SetupAction) -> i32 {
    match action {
        SetupAction::InstallShim => ACTION_SHIM,
        SetupAction::UseLogiFfb => ACTION_LOGI_FFB,
        SetupAction::SimulatedTrueForce => ACTION_SIM_TF,
        SetupAction::WorksOutOfBox => ACTION_OUT_OF_BOX,
    }
}

/// The Setup page's per-layer effect rows: every layer the daemon renders,
/// in presentation order, carrying its live gain from tf-sim.conf.
///
/// The list itself is fixed (it is the daemon's effect set); only the gains
/// come from the file, so an unwritten key shows that layer's default rather
/// than zero, which is what the daemon would render for it too.
pub fn setup_effects(cfg: &tfsim::Config) -> Vec<SetupEffect> {
    tfsim::EFFECTS
        .iter()
        .map(|e| SetupEffect {
            key: e.key.into(),
            label: e.label.into(),
            blurb: e.blurb.into(),
            gain: i32::from(cfg.effect_gains.get(e.key)),
            fed: e.fed,
            note: e.note.into(),
        })
        .collect()
}

/// Build the Setup page's "Your games" list from the games discovered
/// across all launchers (`games`, from [`logi_wheel_core::launchers::discover`])
/// matched against the compatibility registry, plus `cfg` (the current
/// tf-sim.conf). A game is kept only if the registry recognises it or it
/// already has the shim installed (an unrecognised, unshimmed title like
/// TEKKEN 8 is dropped: nothing on this page applies to it). Each kept row
/// carries the single enablement action its game needs (see
/// [`GameCompat::setup_action`](games::GameCompat::setup_action)): a title
/// with built-in TrueForce gets the shim install/remove (its `installed`
/// flag drives the button), an older DirectInput title gets the logi-ffb
/// launch-option hint, a title logi-tf-sim can drive today carries its
/// tf-sim game id plus that game's live switch + strength, everything else
/// recognised works out of the box, and an unrecognised game with the shim
/// already installed (added manually) gets the same shim action so it stays
/// manageable.
///
/// `caps` is what the attached wheel can do; a title's recipe depends on
/// it, and on a wheel with no SDK TrueForce the direct-drive advice is
/// worse than none (see [`games::WheelCaps`]).
///
/// `hidraw_scope` is the `PROTON_ENABLE_HIDRAW` value `logi-launch` would
/// set for that wheel (`games::hidraw_scope_for`), threaded into each row's
/// plan sentence so the page shows the scoped `0xVID/0xPID` form the
/// wrapper really sets rather than the bare `1` it exists to avoid. `None`
/// when no wheel can be named, where the sentence falls back to `1`.
///
/// `rev_leds` is the persisted rev-light style for texture-merge sessions
/// (`launch::rev_leds`), threaded into each plan the same way, and
/// `proxy_master` the resolved dinput8 escape proxy master copy
/// (`helpers::proxy_master_path`): a merge title's card derives its
/// staging state from it (`helpers::escape_proxy_state`).
pub fn setup_games(
    games: &[DiscoveredGame],
    cfg: &tfsim::Config,
    caps: games::WheelCaps,
    hidraw_scope: Option<&str>,
    rev_leds: games::RevLeds,
    proxy_master: Option<&std::path::Path>,
) -> Vec<SetupGame> {
    let prefix_of = |g: &DiscoveredGame| g.prefix().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    games
        .iter()
        .filter_map(|g| match games::match_title(&g.name) {
            Some(compat) => {
                let action = compat.setup_action(caps);
                // Every title with a live decoder carries its id, not just
                // the ones whose PRIMARY action is simulated TrueForce.
                // Gating on the action hid the controls for every game the
                // relay serves: iRacing, RaceRoom, rFactor 2 and Le Mans
                // Ultimate are DirectInput titles, so their action is
                // "launch via logi-ffb", and Competizione and EVO are shim
                // titles. All six have working simulated TrueForce, and all
                // six had no way to switch it on here.
                let sim_id = compat.simulated_tf.live_id().unwrap_or("");
                let sim = cfg.game(sim_id);
                let prefix = prefix_of(g);
                let needs_relay = th::needs_relay(sim_id);
                let relay_installed =
                    needs_relay && th::relay_installed_in(std::path::Path::new(&prefix));
                // The same decision the wrapper makes, from the same
                // function, so the page cannot describe one recipe while
                // logi-launch applies another. `ambiguous` is false here
                // because the page is already showing one wheel's answer:
                // `caps` is the wheel being managed, which the user picks
                // in the app.
                let plan = {
                    let mut plan = games::LaunchPlan::for_game(compat, caps, false);
                    plan.hidraw_scope = hidraw_scope.map(str::to_string);
                    plan.rev_leds = rev_leds;
                    plan
                };
                // Only a merge title's card asks after the escape proxy:
                // for every other row the answer would be a fact about a
                // file the wrapper will never stage.
                let proxy_state = plan.texture_merge.then(|| {
                    helpers::escape_proxy_state(proxy_master, g.install_dir.as_deref())
                });
                Some(SetupGame {
                    name: g.name.as_str().into(),
                    prefix: prefix.as_str().into(),
                    summary: compat.setup_line(caps).into(),
                    action: action_tag(action),
                    // One line for every game, because logi-launch works the
                    // rest out from the appid and the wheel attached. The
                    // manual equivalent is still in docs/LAUNCH_OPTIONS.md
                    // for anyone who would rather set it by hand; showing
                    // it here instead taught people to paste a setting that
                    // is right for one wheel and wrong for the other.
                    launch: "logi-launch %command%".into(),
                    plan: plan.describe().into(),
                    texture_merge: plan.texture_merge,
                    proxy_status: proxy_state.map(|s| s.label()).unwrap_or_default().into(),
                    proxy_warn: proxy_state.is_some_and(|s| s.is_warning()),
                    installed: g.shim_installed,
                    sim_id: sim_id.into(),
                    sim_enabled: sim.enabled,
                    sim_intensity: i32::from(sim.intensity),
                    needs_relay,
                    relay_installed,
                    source: g.source.label().into(),
                })
            }
            None if g.shim_installed => Some(SetupGame {
                name: g.name.as_str().into(),
                prefix: prefix_of(g).into(),
                summary: "Added by you. TrueForce files are installed; remove them if this game does not use TrueForce.".into(),
                action: ACTION_SHIM,
                // Not in the registry, so nothing is known about what
                // it wants; offering a guess would be worse than
                // offering nothing.
                launch: String::new().into(),
                plan: String::new().into(),
                texture_merge: false,
                proxy_status: String::new().into(),
                proxy_warn: false,
                installed: true,
                sim_id: String::new().into(),
                sim_enabled: false,
                sim_intensity: 0,
                needs_relay: false,
                relay_installed: false,
                source: g.source.label().into(),
            }),
            None => None,
        })
        .collect()
}

/// Build the "Add a game" dialog's picker list: the discovered Wine games
/// (a wine prefix is the shim installer's target, so a native game never
/// qualifies) that `setup_games` dropped because the registry does not
/// recognise them, and that are not already shimmed (once installed, the
/// game reappears in "Your games" itself instead). Sorted by name so the
/// picker is stable across rescans. Recognised, native and already-shimmed
/// games are all excluded, same rule `setup_games` uses to keep a game off
/// this list once it is manageable elsewhere.
pub fn addable_games(all: &[DiscoveredGame]) -> Vec<AddableGame> {
    let mut out: Vec<AddableGame> = all
        .iter()
        .filter(|g| g.prefix().is_some() && games::match_title(&g.name).is_none() && !g.shim_installed)
        .map(|g| AddableGame {
            name: g.name.as_str().into(),
            source: g.source.label().into(),
            prefix: g.prefix().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default().into(),
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Whether a "Your games" row still needs a setup step: a shim game whose
/// TrueForce files are not installed, an older DirectInput game (its launch
/// option always has to be set by hand), or a simulated-TrueForce game with
/// its switch still off. Out-of-box and unknown games need nothing.
fn game_needs_setup(g: &SetupGame) -> bool {
    if g.action == ACTION_SHIM {
        !g.installed
    } else if g.action == ACTION_LOGI_FFB {
        true
    } else if g.action == ACTION_SIM_TF {
        !g.sim_enabled
    } else {
        false
    }
}

/// The "Your games" accordion header's one-line summary: the installed
/// count and how many still need a setup step (see `game_needs_setup`),
/// e.g. "5 installed, 2 need setup". Built from the same list the rows
/// render from, so header and rows can never disagree.
pub fn games_summary(games: &[SetupGame]) -> String {
    if games.is_empty() {
        return "none found".to_string();
    }
    let installed = games.len();
    let need = games.iter().filter(|g| game_needs_setup(g)).count();
    if need == 0 {
        format!("{installed} installed, all set")
    } else {
        format!("{installed} installed, {need} need setup")
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_widget_kind_has_its_own_number() {
        // The screen editor's button once shared 14 with the pedal
        // sensitivity toggle, and the row drew both.
        let kinds = [
            super::KIND_PERCENT, super::KIND_INT_RANGE, super::KIND_ENUM, super::KIND_TOGGLE, super::KIND_TEXT,
            super::KIND_ACTION, super::KIND_READONLY, super::KIND_CURVE, super::KIND_RGB, super::KIND_SLOTTEXT,
            super::KIND_PAIR, super::KIND_PROFILE, super::KIND_LIGHT_EFFECT, super::KIND_LIGHT_SLOT,
            super::KIND_SHAPING, super::KIND_OLED_EDIT,
        ];
        let mut seen = std::collections::HashSet::new();
        for k in kinds {
            assert!(seen.insert(k), "widget kind {k} is used twice");
        }
    }

    use super::*;
    use logi_wheel_core::launchers::{GameKind, Source};
    use logi_wheel_core::sysfs::FakeSysfs;
    use logi_wheel_core::{Category, Device};
    use slint::Model as _;

    fn row_for(attr: &str) -> Row {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_strength", "80");
        fs.set("wheel_ffb_filter", "5");
        fs.set("wheel_ffb_filter_auto", "1");
        fs.set("wheel_texture_route", "tf");
        fs.set("wheel_serial", "ABC123");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        // Ffb + Info both have a row per attr under test here.
        vm.rows_for(Category::Ffb)
            .into_iter()
            .chain(vm.rows_for(Category::Info))
            .find(|r| r.attr == attr)
            .unwrap_or_else(|| panic!("no row for {attr}"))
    }

    /// A Wine game reported by `source` (a Steam/Proton title, in the old
    /// fixtures' spirit: it has a wine prefix the shim installer can target).
    fn wine_game(name: &str, source: Source, shim_installed: bool) -> DiscoveredGame {
        DiscoveredGame {
            name: name.to_string(),
            source,
            kind: GameKind::Wine { prefix: std::path::PathBuf::from(format!("/pfx/{name}")) },
            shim_installed,
            install_dir: None,
        }
    }

    /// A native Linux game (no wine prefix, shim never applies).
    fn native_game(name: &str, source: Source) -> DiscoveredGame {
        DiscoveredGame { name: name.to_string(), source, kind: GameKind::Native, shim_installed: false, install_dir: None }
    }

    #[test]
    fn setup_games_classifies_each_recognised_game_type() {
        let mut cfg = tfsim::Config::default();
        cfg.games.insert(
            "dirt-rally-2".to_string(),
            tfsim::GameConfig { enabled: false, intensity: 40 },
        );
        let games = vec![
            wine_game("Assetto Corsa Competizione", Source::Steam, true),
            wine_game("Le Mans Ultimate", Source::Steam, false),
            wine_game("DiRT Rally 2.0", Source::Steam, false),
            wine_game("Wreckfest", Source::Steam, false),
        ];
        let rows = setup_games(&games, &cfg, games::WheelCaps::assumed(), None, games::RevLeds::Bar, None);
        assert_eq!(rows.len(), games.len(), "one row per recognised game, order preserved");

        // Built-in TrueForce -> shim action, its installed flag carried.
        let acc = &rows[0];
        assert_eq!(acc.action, ACTION_SHIM);
        assert!(acc.installed);
        assert!(!acc.summary.is_empty());
        assert_eq!(acc.source, "Steam");
        // ...and it still carries its simulated-TrueForce id. The id used
        // to be blanked for anything whose primary action was not simulated
        // TrueForce, which hid the controls for every game the relay serves:
        // Competizione and EVO are shim titles, and iRacing, RaceRoom,
        // rFactor 2 and Le Mans Ultimate are DirectInput ones. All six have
        // working simulated TrueForce and none of them could be switched on.
        assert_eq!(acc.sim_id, "acc");
        assert!(acc.needs_relay, "its telemetry arrives through the relay");

        // DirectInput -> logi-ffb action, and the same is true here.
        assert_eq!(rows[1].action, ACTION_LOGI_FFB);
        assert_eq!(
            rows[1].launch, "logi-launch %command%",
            "every row offers the one line that works out the rest"
        );
        assert_eq!(rows[1].sim_id, "lmu");
        assert!(rows[1].needs_relay);

        // A UDP title needs no relay: the daemon hears it directly.
        assert!(!rows[2].needs_relay, "DiRT Rally 2.0 broadcasts over UDP");

        // Live simulated-TF -> the game's own switch, from tf-sim.conf.
        let dr2 = &rows[2];
        assert_eq!(dr2.action, ACTION_SIM_TF);
        assert_eq!(dr2.sim_id, "dirt-rally-2");
        assert!(!dr2.sim_enabled);
        assert_eq!(dr2.sim_intensity, 40);

        // Plain native force feedback -> works out of the box.
        assert_eq!(rows[3].action, ACTION_OUT_OF_BOX);
    }

    #[test]
    fn setup_games_filters_unrecognised_titles_but_keeps_shimmed_ones() {
        let cfg = tfsim::Config::default();
        let games = vec![
            wine_game("Assetto Corsa Competizione", Source::Steam, false),
            native_game("Euro Truck Simulator 2", Source::Steam),
            wine_game("TEKKEN 8", Source::Steam, false),
            wine_game("Some Unknown Sim", Source::Steam, true),
        ];
        let rows = setup_games(&games, &cfg, games::WheelCaps::assumed(), None, games::RevLeds::Bar, None);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Assetto Corsa Competizione", "Euro Truck Simulator 2", "Some Unknown Sim"],
            "TEKKEN 8 is unrecognised and unshimmed, so it is dropped"
        );
        assert!(rows.iter().all(|r| r.source == "Steam"));

        // A recognised out-of-box native game: no shim action.
        let ets2 = &rows[1];
        assert_ne!(ets2.action, ACTION_SHIM);

        // An unrecognised game the user shimmed manually: kept, shim action,
        // already installed.
        let unknown = &rows[2];
        assert_eq!(unknown.action, ACTION_SHIM);
        assert!(unknown.installed);
    }

    #[test]
    fn addable_games_keeps_only_unrecognised_unshimmed_wine_titles() {
        let games = vec![
            // Recognised Wine game: already manageable from "Your games".
            wine_game("Assetto Corsa Competizione", Source::Steam, false),
            // Unrecognised, unshimmed Wine game: the one this list is for.
            wine_game("TEKKEN 8", Source::Lutris, false),
            // Unrecognised native game: no prefix, shim never applies.
            native_game("Some Native Sim", Source::Heroic),
            // Unrecognised but already shimmed: manageable from "Your
            // games" already, so it should not double up here.
            wine_game("Some Unknown Sim", Source::Steam, true),
        ];
        let addable = addable_games(&games);
        assert_eq!(addable.len(), 1, "only TEKKEN 8 qualifies");
        let tekken = &addable[0];
        assert_eq!(tekken.name, "TEKKEN 8");
        assert_eq!(tekken.source, "Lutris");
        assert_eq!(tekken.prefix, "/pfx/TEKKEN 8");
    }

    #[test]
    fn setup_games_leaves_prefix_empty_for_a_shim_game_never_launched() {
        // Installed but never launched: Steam has not created its wine
        // prefix yet, so `steam_games` reports it as `GameKind::Native`
        // (see the module doc). The row must carry an empty prefix and
        // `installed: false` so the GUI can hide the Install button
        // instead of running the installer with `--prefix ""`.
        let cfg = tfsim::Config::default();
        let games = vec![native_game("Assetto Corsa Competizione", Source::Steam)];
        let rows = setup_games(&games, &cfg, games::WheelCaps::assumed(), None, games::RevLeds::Bar, None);
        assert_eq!(rows.len(), 1);
        let acc = &rows[0];
        assert_eq!(acc.action, ACTION_SHIM);
        assert!(acc.prefix.is_empty());
        assert!(!acc.installed);

        // Same title, but launched at least once: a normal Wine game with
        // a prefix still gets the enabled install path.
        let launched = vec![wine_game("Assetto Corsa Competizione", Source::Steam, false)];
        let rows2 = setup_games(&launched, &cfg, games::WheelCaps::assumed(), None, games::RevLeds::Bar, None);
        let acc2 = &rows2[0];
        assert_eq!(acc2.action, ACTION_SHIM);
        assert!(!acc2.prefix.is_empty());
        assert!(!acc2.installed);
    }

    #[test]
    fn setup_games_shares_sim_state_across_titles_with_one_id() {
        // AMS2 and Project CARS 2 are one daemon id: both show the same
        // (here default) live state.
        let cfg = tfsim::Config::default();
        let games = vec![
            wine_game("Automobilista 2", Source::Steam, false),
            wine_game("Project CARS 2", Source::Steam, false),
        ];
        let rows = setup_games(&games, &cfg, games::WheelCaps::assumed(), None, games::RevLeds::Bar, None);
        assert!(rows.iter().all(|r| r.action == ACTION_SIM_TF && r.sim_id == "ams2-pcars2"));
        assert!(rows.iter().all(|r| r.sim_enabled));
        assert!(rows.iter().all(|r| r.sim_intensity == 100));
    }

    /// The Setup page must not hand a G923 owner the direct-drive recipe:
    /// on that wheel the shim cannot help and PROTON_ENABLE_HIDRAW=1 costs
    /// them the force feedback they have.
    #[test]
    fn a_wheel_without_sdk_trueforce_gets_no_shim_row_and_no_launch_options() {
        let cfg = tfsim::Config::default();
        let games_list = vec![wine_game("Assetto Corsa Competizione", Source::Steam, false)];
        let g923 = games::WheelCaps::classic();

        let rows = setup_games(&games_list, &cfg, g923, None, games::RevLeds::Bar, None);
        assert_eq!(rows[0].action, ACTION_OUT_OF_BOX);
        // The line offered is the wheel-aware one, so it is safe to paste on
        // any wheel: logi-launch resolves the recipe at launch from the
        // wheel actually attached. What must never appear here is the
        // direct-drive recipe itself, which is what this test was written
        // to catch and still catches.
        assert_eq!(rows[0].launch, "logi-launch %command%");
        assert!(
            !rows[0].launch.contains("HIDRAW"),
            "a G923 owner must never be handed PROTON_ENABLE_HIDRAW: {}",
            rows[0].launch
        );
        assert!(
            !rows[0].summary.contains("PROTON_ENABLE_HIDRAW=1"),
            "summary must not ask for it: {}",
            rows[0].summary
        );

        // The same game on a direct-drive wheel differs in the ACTION, which
        // is the part that is per wheel: it gets the shim. The launch line
        // is deliberately identical on both, because the line itself no
        // longer encodes the recipe.
        let dd = setup_games(&games_list, &cfg, games::WheelCaps::direct_drive(), None, games::RevLeds::Bar, None);
        assert_eq!(dd[0].action, ACTION_SHIM);
        assert_eq!(dd[0].launch, "logi-launch %command%");
        assert_ne!(dd[0].action, rows[0].action, "the wheels must still differ somewhere");
    }

    /// The plan sentence must show the scoped `0xVID/0xPID` value the
    /// wrapper really sets, not the bare `1` it exists to avoid; with no
    /// nameable wheel it falls back to `1`, matching the wrapper.
    #[test]
    fn setup_games_threads_the_hidraw_scope_into_the_plan_sentence() {
        let cfg = tfsim::Config::default();
        let games_list = vec![wine_game("Assetto Corsa Competizione", Source::Steam, false)];
        let dd = games::WheelCaps::direct_drive();

        let rows = setup_games(&games_list, &cfg, dd, Some("0x046D/0xC276"), games::RevLeds::Bar, None);
        assert!(
            rows[0].plan.contains("PROTON_ENABLE_HIDRAW=0x046D/0xC276"),
            "the sentence must show the scoped form: {}",
            rows[0].plan
        );

        let rows = setup_games(&games_list, &cfg, dd, None, games::RevLeds::Bar, None);
        assert!(
            rows[0].plan.contains("PROTON_ENABLE_HIDRAW=1"),
            "no nameable wheel falls back to the bare form: {}",
            rows[0].plan
        );
    }

    /// A texture-merge title's card carries the merge extras (the proxy
    /// staging state and the rev-light style in the plan sentence); every
    /// other row carries none of it.
    #[test]
    fn a_merge_title_card_carries_the_proxy_state_and_rev_light_style() {
        let cfg = tfsim::Config::default();
        let dd = games::WheelCaps::direct_drive();
        let games_list = vec![
            wine_game("Assetto Corsa EVO", Source::Steam, false),
            wine_game("Assetto Corsa Competizione", Source::Steam, false),
        ];

        // No master copy resolvable: the warning state, spelled out.
        let rows = setup_games(&games_list, &cfg, dd, None, games::RevLeds::Bar, None);
        let evo = rows.iter().find(|r| r.name.as_str().contains("EVO")).unwrap();
        assert!(evo.texture_merge);
        assert_eq!(evo.proxy_status, "proxy master copy missing");
        assert!(evo.proxy_warn);
        assert!(evo.plan.contains("as a full bar"), "{}", evo.plan);

        let acc = rows.iter().find(|r| !r.name.as_str().contains("EVO")).unwrap();
        assert!(!acc.texture_merge, "only AC EVO's RPM relay is validated");
        assert_eq!(acc.proxy_status, "");
        assert!(!acc.proxy_warn);

        // With a master copy and no known install dir, the honest answer
        // is that the wrapper stages it at launch; and the persisted
        // shift style reaches the plan sentence.
        let master_dir = std::env::temp_dir().join(format!(
            "logi-wheel-bridge-proxy-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&master_dir).unwrap();
        let master = master_dir.join("dinput8-escape.dll");
        std::fs::write(&master, b"proxy").unwrap();
        let rows = setup_games(
            &games_list,
            &cfg,
            dd,
            None,
            games::RevLeds::Shift,
            Some(&master),
        );
        let evo = rows.iter().find(|r| r.name.as_str().contains("EVO")).unwrap();
        assert_eq!(evo.proxy_status, "stages on first launch");
        assert!(!evo.proxy_warn);
        assert!(evo.plan.contains("dashboard band"), "{}", evo.plan);
        let _ = std::fs::remove_dir_all(&master_dir);
    }

    #[test]
    fn games_summary_counts_installed_and_the_ones_needing_setup() {
        // Empty: the "Your games" header says so.
        assert_eq!(games_summary(&[]), "none found");

        // A shim game without its files, an out-of-box game, and a shim
        // game already installed: 3 installed, 1 needs setup.
        let mut cfg = tfsim::Config::default();
        cfg.games.insert(
            "dirt-rally-2".to_string(),
            tfsim::GameConfig { enabled: true, intensity: 40 },
        );
        let games = vec![
            wine_game("Assetto Corsa Competizione", Source::Steam, false), // shim, not installed -> needs setup
            wine_game("Wreckfest", Source::Steam, false),                  // out of the box
            wine_game("Assetto Corsa EVO", Source::Steam, true),           // shim, installed
        ];
        let rows = setup_games(&games, &cfg, games::WheelCaps::assumed(), None, games::RevLeds::Bar, None);
        assert_eq!(games_summary(&rows), "3 installed, 1 need setup");

        // Nothing outstanding reads as "all set".
        let done = vec![wine_game("Wreckfest", Source::Steam, false), wine_game("Assetto Corsa EVO", Source::Steam, true)];
        assert_eq!(games_summary(&setup_games(&done, &cfg, games::WheelCaps::assumed(), None, games::RevLeds::Bar, None)), "2 installed, all set");
    }

    #[test]
    fn percent_row_maps_to_slider_tag_with_unit_and_value() {
        let sr = to_setting_row(&row_for("wheel_strength"));
        assert_eq!(sr.kind, KIND_PERCENT);
        assert_eq!(sr.int_value, 80);
        assert_eq!(sr.min, 0);
        assert_eq!(sr.max, 100);
        assert_eq!(sr.unit, "%");
        assert_eq!(sr.display, "80%");
    }

    #[test]
    fn intrange_row_maps_to_slider_tag_with_kind_bounds() {
        let sr = to_setting_row(&row_for("wheel_ffb_filter"));
        assert_eq!(sr.kind, KIND_INT_RANGE);
        assert_eq!(sr.int_value, 5);
        assert_eq!(sr.min, 1);
        assert_eq!(sr.max, 15);
    }

    #[test]
    fn enum_row_maps_to_choices_and_current_index() {
        let sr = to_setting_row(&row_for("wheel_texture_route"));
        assert_eq!(sr.kind, KIND_ENUM);
        assert_eq!(sr.int_value, 1); // "tf" is index 1
        let choices: Vec<String> = sr.choices.iter().map(|s| s.to_string()).collect();
        assert_eq!(choices, vec!["kf", "tf"]);
    }

    #[test]
    fn toggle_row_maps_to_bool_value() {
        let sr = to_setting_row(&row_for("wheel_ffb_filter_auto"));
        assert_eq!(sr.kind, KIND_TOGGLE);
        assert!(sr.bool_value);
    }

    #[test]
    fn pair_row_maps_to_pair_tag_with_both_values() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_throttle_deadzone", "8 5");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let row = vm
            .rows_for(Category::Pedals)
            .into_iter()
            .find(|r| r.attr == "wheel_throttle_deadzone")
            .expect("no row for wheel_throttle_deadzone");

        let sr = to_setting_row(&row);
        assert_eq!(sr.kind, KIND_PAIR);
        assert_eq!(sr.int_value, 8);
        assert_eq!(sr.int_value2, 5);
        assert_eq!(sr.min, 0);
        assert_eq!(sr.max, 99);
        assert_eq!(sr.unit, "%");
    }

    #[test]
    fn readonly_textfield_row_maps_to_readonly_tag() {
        // wheel_serial is TextField but ReadOnly access, so it renders as
        // a plain value, not an editable LineEdit.
        let sr = to_setting_row(&row_for("wheel_serial"));
        assert_eq!(sr.kind, KIND_READONLY);
        assert_eq!(sr.display, "ABC123");
    }

    #[test]
    fn readonly_multiline_text_keeps_its_line_breaks() {
        // The firmware attr reads back two lines (base and motor); the
        // GUI row must show them as two lines, not "base ... / motor ...".
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_firmware", "base: U1 65.04.B0039\nmotor: SC 02.01.B0042");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let row =
            vm.rows_for(Category::Info).into_iter().find(|r| r.attr == "wheel_firmware").unwrap();
        let sr = to_setting_row(&row);
        assert_eq!(sr.kind, KIND_READONLY);
        assert_eq!(sr.display, "base: U1 65.04.B0039\nmotor: SC 02.01.B0042");
    }

    /// The two tunable texture rows: plain `ValueSlider`s (`KIND_INT_RANGE`)
    /// over the driver's own clamps, same as every other IntRange row (no
    /// bespoke widget needed).
    #[test]
    fn texture_intensity_and_cylinders_rows_are_plain_int_range_sliders() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_texture_intensity", "150");
        fs.set("wheel_texture_cylinders", "6");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let rows = vm.rows_for(Category::Ffb);

        let intensity = to_setting_row(rows.iter().find(|r| r.attr == "wheel_texture_intensity").unwrap());
        assert_eq!(intensity.kind, KIND_INT_RANGE);
        assert_eq!(intensity.int_value, 150);
        assert_eq!(intensity.min, 0);
        assert_eq!(intensity.max, 200);
        assert_eq!(intensity.unit, "%");
        assert_eq!(intensity.group, "TRUEFORCE TEXTURE");

        let cylinders = to_setting_row(rows.iter().find(|r| r.attr == "wheel_texture_cylinders").unwrap());
        assert_eq!(cylinders.kind, KIND_INT_RANGE);
        assert_eq!(cylinders.int_value, 6);
        assert_eq!(cylinders.min, 1);
        assert_eq!(cylinders.max, 16);
        assert_eq!(cylinders.group, "TRUEFORCE TEXTURE");
    }

    /// The rpm feed is read-only in this app (logi-rpm-bridge writes it, not
    /// the GUI) and its status line shows the live number while fresh.
    #[test]
    fn texture_rpm_row_is_readonly_and_shows_the_live_rpm_while_fresh() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_texture_rpm", "6500 14000 12");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let row = vm.rows_for(Category::Ffb).into_iter().find(|r| r.attr == "wheel_texture_rpm").unwrap();
        let sr = to_setting_row(&row);
        assert_eq!(sr.kind, KIND_READONLY);
        assert_eq!(sr.display, "6500 rpm");
    }

    /// Once the feed goes stale (past the 1 s freshness window) the status
    /// line says so instead of showing a frozen number.
    #[test]
    fn texture_rpm_row_shows_no_telemetry_once_stale() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_texture_rpm", "6500 14000 5000");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let row = vm.rows_for(Category::Ffb).into_iter().find(|r| r.attr == "wheel_texture_rpm").unwrap();
        let sr = to_setting_row(&row);
        assert_eq!(sr.kind, KIND_READONLY);
        assert_eq!(sr.display, "no telemetry");
    }

    /// `wheel_tf_merge` is never a toggle in this app: logi-launch owns it
    /// per game, so it renders through the same read-only state-text idiom
    /// `wheel_accessory_mode`/`wheel_serial` use, not a Switch a user could
    /// fight with the game over.
    #[test]
    fn texture_merge_row_is_readonly_state_text_not_a_switch() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_tf_merge", "1");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let row = vm.rows_for(Category::Ffb).into_iter().find(|r| r.attr == "wheel_tf_merge").unwrap();
        let sr = to_setting_row(&row);
        assert_eq!(sr.kind, KIND_READONLY);
        assert_eq!(sr.display, "on");
    }

    /// An older driver without this feature simply has none of the four
    /// sysfs files: every row in the group must come back `available:
    /// false` (the same degrade every other newer-than-some-drivers attr
    /// gets, e.g. `wheel_calibrate_here`), not a panic or a phantom value.
    #[test]
    fn texture_group_rows_are_unavailable_on_an_old_driver() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        // Note: none of the four wheel_texture_*/wheel_tf_merge attrs set.
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let rows = vm.rows_for(Category::Ffb);
        for attr in [
            "wheel_texture_intensity",
            "wheel_texture_cylinders",
            "wheel_texture_rpm",
            "wheel_tf_merge",
        ] {
            let row = rows.iter().find(|r| r.attr == attr).unwrap_or_else(|| panic!("no row for {attr}"));
            assert!(!row.available, "{attr} should be unavailable without its sysfs file");
            let sr = to_setting_row(row);
            assert!(!sr.available, "{attr} setting row should carry available: false");
        }
    }

    #[test]
    fn merge_info_firmware_keeps_a_dd_wheels_multiline_value() {
        // Regression test: `Response::Info` used to always overwrite the
        // Info page's firmware field with the "/"-joined single line, even
        // after `Response::Rows` had already set a DD wheel's multi-line
        // base/motor text. The joined candidate must lose here.
        let current = "base: U1 65.04.B0039\nmotor: SC 02.01.B0042";
        let candidate = "base: U1 65.04.B0039 / motor: SC 02.01.B0042";
        assert_eq!(merge_info_firmware(current, candidate), current);
    }

    #[test]
    fn merge_info_firmware_falls_back_when_rows_left_it_empty() {
        // A G923 has no wheel_firmware sysfs at all, so Rows never sets
        // anything: Response::Info's HID++-sourced string is then the only
        // source and must win.
        assert_eq!(merge_info_firmware("", "U1 65.03.B0038"), "U1 65.03.B0038");
    }

    #[test]
    fn unavailable_row_carries_that_through() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        // wheel_trueforce left absent -> unavailable on this (fake) wheel.
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let row = vm.rows_for(Category::Ffb).into_iter().find(|r| r.attr == "wheel_trueforce").unwrap();
        let sr = to_setting_row(&row);
        assert!(!sr.available);
        assert_eq!(sr.display, "");
    }

    #[test]
    fn a_setting_the_wheel_says_is_unsupported_also_renders_unavailable() {
        // Same "Unavailable" presentation as a missing file, but this time
        // the sysfs attribute exists (an RS50's pedal MCU has the file for
        // wheel_throttle_sensitivity) and the wheel answers EOPNOTSUPP on
        // read: the bug this task fixes was that this case rendered as a
        // live control at a fake 0 instead.
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set_read_errno("wheel_throttle_sensitivity", 95);
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let row = vm
            .rows_for(Category::Pedals)
            .into_iter()
            .find(|r| r.attr == "wheel_throttle_sensitivity")
            .unwrap();
        let sr = to_setting_row(&row);
        assert!(!sr.available);
        assert_eq!(sr.display, "");
    }

    #[test]
    fn rows_model_attaches_the_error_to_only_the_matching_row() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_strength", "80");
        fs.set("wheel_damping", "20");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let rows = vm.rows_for(Category::Ffb);

        let model = rows_model(&rows, Some(("wheel_strength", "value out of range")));
        let items: Vec<SettingRow> = model.iter().collect();

        let strength = items.iter().find(|r| r.attr == "wheel_strength").unwrap();
        assert_eq!(strength.error, "value out of range");

        let damping = items.iter().find(|r| r.attr == "wheel_damping").unwrap();
        assert_eq!(damping.error, "");
    }

    #[test]
    fn rows_model_with_no_error_leaves_every_row_clean() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_strength", "80");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let rows = vm.rows_for(Category::Ffb);

        let model = rows_model(&rows, None);
        let items: Vec<SettingRow> = model.iter().collect();
        assert!(items.iter().all(|r| r.error.is_empty()));
    }

    #[test]
    fn setting_rows_matches_rows_model_contents() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_strength", "80");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let rows = vm.rows_for(Category::Ffb);

        let plain = setting_rows(&rows);
        let modeled: Vec<SettingRow> = rows_model(&rows, None).iter().collect();
        assert_eq!(plain.len(), modeled.len());
        for (p, m) in plain.iter().zip(modeled.iter()) {
            assert_eq!(p.attr, m.attr);
            assert_eq!(p.display, m.display);
            assert_eq!(p.error, m.error);
        }
    }

    #[test]
    fn to_setting_row_with_error_attaches_the_message() {
        let row = row_for("wheel_strength");
        let sr = to_setting_row_with_error(&row, Some("value out of range"));
        assert_eq!(sr.error, "value out of range");
    }

    #[test]
    fn to_setting_row_with_error_of_none_leaves_it_empty() {
        let row = row_for("wheel_strength");
        let sr = to_setting_row_with_error(&row, None);
        assert_eq!(sr.error, "");
    }

    #[test]
    fn device_spec_lookup_agrees_with_registry_read_only_flag() {
        // Sanity check for is_read_only(), which drives the readonly tag.
        let spec = Device::<FakeSysfs>::spec("wheel_serial").unwrap();
        assert_eq!(spec.access, Access::ReadOnly);
    }

    #[test]
    fn text_row_maps_to_text_tag_with_text_value() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_led_slot_name", "MYSLOT");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let row = vm.rows_for(Category::Leds)
            .into_iter()
            .find(|r| r.attr == "wheel_led_slot_name")
            .expect("no row for wheel_led_slot_name");

        let sr = to_setting_row(&row);
        assert_eq!(sr.kind, KIND_TEXT);
        assert_eq!(sr.text_value, "MYSLOT");
    }

    #[test]
    fn action_row_maps_to_action_tag_with_trigger_display() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_led_apply", "1");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let row = vm.rows_for(Category::Leds)
            .into_iter()
            .find(|r| r.attr == "wheel_led_apply")
            .expect("no row for wheel_led_apply");

        let sr = to_setting_row(&row);
        assert_eq!(sr.kind, KIND_ACTION);
        assert_eq!(sr.display, "[trigger]");
    }

    #[test]
    fn category_labels_model_has_one_label_per_category_in_order() {
        let visible = visible_categories(WheelModel::Rs50, true);
        assert_eq!(visible, Category::ALL);
        let model = category_labels_model(&visible);
        let labels: Vec<String> = model.iter().map(|s| s.to_string()).collect();
        let expected: Vec<String> = Category::ALL.iter().map(|c| c.label().to_string()).collect();
        assert_eq!(labels, expected);
    }

    #[test]
    fn category_at_and_index_of_round_trip_for_every_category() {
        let visible = visible_categories(WheelModel::Rs50, true);
        for cat in Category::ALL {
            let idx = index_of(&visible, *cat);
            assert_eq!(category_at(&visible, idx), *cat);
        }
    }

    #[test]
    fn category_at_clamps_out_of_range_indices() {
        let visible = visible_categories(WheelModel::Rs50, false);
        assert_eq!(category_at(&visible, -1), Category::ALL[0]);
        assert_eq!(category_at(&visible, 9999), *Category::ALL.last().unwrap());
    }

    #[test]
    fn visible_categories_drops_leds_but_keeps_profiles_for_a_g923() {
        // No LIGHTSYNC strip at all, so that page is dropped; Profiles stays
        // (the computer-side store still snapshots its four settings, even
        // with no onboard slots to show alongside it).
        let visible = visible_categories(WheelModel::G923, false);
        assert!(!visible.contains(&Category::Leds));
        assert!(visible.contains(&Category::Profiles));
        assert!(visible.contains(&Category::Info));
        assert!(visible.contains(&Category::Ffb));
        assert!(visible.contains(&Category::Steering));
        assert!(visible.contains(&Category::Pedals));
    }

    #[test]
    fn visible_categories_keeps_every_category_for_a_dd_wheel() {
        for model in [WheelModel::Rs50, WheelModel::GPro, WheelModel::Unknown] {
            assert_eq!(visible_categories(model, true), Category::ALL, "{model:?}");
            assert!(!visible_categories(model, false).contains(&Category::Accessory), "{model:?}");
        }
        // The standalone shifter's page does not depend on the wheel.
        assert!(visible_categories(WheelModel::G923, true).contains(&Category::Accessory));
    }

    #[test]
    fn index_of_returns_negative_one_for_a_hidden_category() {
        let visible = visible_categories(WheelModel::G923, false);
        assert_eq!(index_of(&visible, Category::Leds), -1);
        assert_ne!(index_of(&visible, Category::Profiles), -1, "Profiles stays selectable on a G923");
    }

    #[test]
    fn category_labels_model_for_a_g923_excludes_leds_but_keeps_profiles() {
        let visible = visible_categories(WheelModel::G923, false);
        let model = category_labels_model(&visible);
        let labels: Vec<String> = model.iter().map(|s| s.to_string()).collect();
        assert!(!labels.contains(&Category::Leds.label().to_string()));
        assert!(labels.contains(&Category::Profiles.label().to_string()));
    }

    #[test]
    fn curve_row_maps_to_curve_tag() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_response_curve", "reset");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let row = vm
            .rows_for(Category::Steering)
            .into_iter()
            .find(|r| r.attr == "wheel_response_curve")
            .expect("no row for wheel_response_curve");

        let sr = to_setting_row(&row);
        assert_eq!(sr.kind, KIND_CURVE);
        assert_eq!(sr.display, "built-in");
    }

    // --- curve editor <-> Curve conversions ---

    fn linear_curve() -> Curve {
        Curve::from_value("wheel_response_curve", &Value::Curve(vec![]))
    }

    #[test]
    fn plot_commands_trace_the_composed_curve_in_screen_fractions() {
        let c = linear_curve();
        // A plain linear curve composes to exactly its two endpoints:
        // (0, 0) plots at the bottom-left (y=1, full output at the top);
        // (FULL, FULL) plots at the top-right (y=0).
        let commands = curve_plot_commands(&c);
        assert_eq!(commands, "M 0.000000 1.000000 L 1.000000 0.000000");
    }

    #[test]
    fn plot_commands_reflect_a_bent_curve() {
        let mut c = linear_curve();
        c.add_point(FULL / 2); // (32767, 32767) by linear interpolation
        c.move_point(1, FULL / 2, FULL); // bend the midpoint to full output
        let commands = curve_plot_commands(&c);
        // Three samples now: (0,0), (~32767, FULL), (FULL, FULL). The bent
        // midpoint's output is full, so it plots at the top (y=0).
        assert!(commands.starts_with("M 0.000000 1.000000 L "));
        assert!(commands.contains(" 0.000000 L 1.000000 0.000000"));
    }

    #[test]
    fn control_points_mirror_curve_points_in_screen_fractions() {
        let mut c = linear_curve();
        c.add_point(FULL / 2);
        let points: Vec<CurvePoint> = {
            use slint::Model as _;
            curve_control_points(&c).iter().collect()
        };
        assert_eq!(points.len(), 3);
        assert_eq!((points[0].x, points[0].y), (0.0, 1.0));
        assert_eq!((points[2].x, points[2].y), (1.0, 0.0));
        // The midpoint sits at (~0.5, ~0.5) in screen fractions too, since
        // its output is half of full scale.
        assert!((points[1].x - 0.5).abs() < 0.01);
        assert!((points[1].y - 0.5).abs() < 0.01);
    }

    #[test]
    fn control_point_fracs_matches_curve_control_points() {
        let mut c = linear_curve();
        c.add_point(FULL / 2);

        let model: Vec<CurvePoint> = {
            use slint::Model as _;
            curve_control_points(&c).iter().collect()
        };
        let fracs = control_point_fracs(&c);

        assert_eq!(model.len(), fracs.len());
        for (point, &(x, y)) in model.iter().zip(fracs.iter()) {
            assert_eq!((point.x, point.y), (x, y));
        }
    }

    #[test]
    fn apply_move_point_undoes_the_screen_fraction_flip() {
        let mut c = linear_curve();
        c.add_point(FULL / 2); // index 1, the only movable point
        // Drag to 25% input, 25% *screen* fraction (near the top => a high
        // output), matching what a `moved` callback with those fractions
        // would report.
        apply_move_point(&mut c, 1, 0.25, 0.25);

        // The same edit performed directly against `Curve`'s own API (no
        // screen-fraction conversion) is the ground truth: 25% input, and a
        // screen y of 0.25 means 75% output.
        let mut expected = linear_curve();
        expected.add_point(FULL / 2);
        expected.move_point(1, from_frac(0.25), from_frac(0.75));

        assert_eq!(c.points(), expected.points());
    }

    #[test]
    fn apply_add_point_inserts_at_the_input_fraction() {
        let mut c = linear_curve();
        apply_add_point(&mut c, 0.5);

        let mut expected = linear_curve();
        expected.add_point(from_frac(0.5));

        assert_eq!(c.points(), expected.points());
    }

    #[test]
    fn ghost_y_snaps_to_the_composed_curve() {
        // On a plain linear curve the ghost tracks the diagonal: hovering
        // at 50% input previews a point at 50% output (screen y 0.5).
        let c = linear_curve();
        assert!((curve_ghost_y_frac(&c, 0.5) - 0.5).abs() < 0.01);
        assert!((curve_ghost_y_frac(&c, 0.0) - 1.0).abs() < 0.01, "zero input, zero output");
        assert!((curve_ghost_y_frac(&c, 1.0) - 0.0).abs() < 0.01, "full input, full output");

        // On a bent curve the ghost follows the composed shape, exactly
        // where apply_add_point would land a new point.
        let mut bent = linear_curve();
        bent.add_point(FULL / 2);
        bent.move_point(1, FULL / 2, FULL); // midpoint bent to full output
        assert!(curve_ghost_y_frac(&bent, 0.5) < 0.01, "full output plots at the top");
        let ghost = curve_ghost_y_frac(&bent, 0.25);
        let mut added = bent.clone();
        apply_add_point(&mut added, 0.25);
        let (_, landed) = added.points()[1];
        assert!(
            (ghost - (1.0 - f32::from(landed) / f32::from(FULL))).abs() < 0.01,
            "ghost y {ghost} matches where the added point lands ({landed})"
        );

        // Out-of-plot hover fractions clamp instead of panicking.
        assert!((curve_ghost_y_frac(&c, -0.5) - 1.0).abs() < 0.01);
        assert!((curve_ghost_y_frac(&c, 1.5) - 0.0).abs() < 0.01);
    }

    // The editor draws the composed curve but authors the raw one, and with
    // a deadzone set those disagree along x. Everything the user sees or
    // grabs therefore lives in the plot's space: a handle sits ON the line,
    // and a click lands the point the hover ghost promised. Both held
    // trivially before deadzones existed, which is how they came to be
    // wrong once they did.
    #[test]
    fn control_points_and_new_points_live_in_the_plot_space() {
        let mut c = linear_curve();
        c.add_point(FULL / 2);
        apply_lower_deadzone(&mut c, 20);
        apply_upper_deadzone(&mut c, 10);

        // Every handle lies on the drawn line: the plot's y where the handle
        // is drawn matches the composed curve's y at that same x.
        for (x, y) in control_point_frac_pairs(&c) {
            let on_line = curve_ghost_y_frac(&c, x);
            assert!(
                (y - on_line).abs() < 0.01,
                "handle at x={x} drawn at y={y}, line is at {on_line}"
            );
        }

        // A click adds the point the ghost previewed, at the same x.
        let click_x = 0.4_f32;
        let promised = curve_ghost_y_frac(&c, click_x);
        apply_add_point(&mut c, click_x);
        let added = control_point_frac_pairs(&c)
            .into_iter()
            .min_by(|a, b| {
                (a.0 - click_x).abs().partial_cmp(&(b.0 - click_x).abs()).unwrap()
            })
            .expect("a point exists");
        assert!((added.0 - click_x).abs() < 0.02, "added at x={}", added.0);
        assert!((added.1 - promised).abs() < 0.02, "added y={} promised {promised}", added.1);
    }

    #[test]
    fn apply_deadzones_clamp_and_forward_to_curve() {
        let mut c = linear_curve();
        apply_lower_deadzone(&mut c, 20);
        apply_upper_deadzone(&mut c, 15);
        assert_eq!(c.lower_deadzone(), 20);
        assert_eq!(c.upper_deadzone(), 15);

        // Out-of-range slider input (should not happen from the `0..99`
        // Slint `Slider`, but a defensive clamp costs nothing) never panics
        // and never exceeds the u8 range `Curve` itself expects. `Curve`
        // also keeps the pair summing to at most 99, so with upper still at
        // 15 the lower deadzone tops out at 84, not 99.
        apply_lower_deadzone(&mut c, 500);
        assert_eq!(c.lower_deadzone(), 84);
    }

    #[test]
    fn commit_produces_the_curves_own_value_via_to_value() {
        let mut c = linear_curve();
        apply_add_point(&mut c, 0.5);
        apply_move_point(&mut c, 1, 0.5, 0.2); // screen y=0.2 => 80% output
        apply_lower_deadzone(&mut c, 10);
        apply_upper_deadzone(&mut c, 5);

        // Committing writes `curve.to_value()`; confirm it is exactly the
        // composed curve `Curve::to_value` documents, not some other shape.
        assert_eq!(c.to_value(), Value::Curve(c.compose()));
        match c.to_value() {
            Value::Curve(pts) => {
                assert_eq!(pts.first(), Some(&(0, 0)));
                assert_eq!(pts.last(), Some(&(FULL, FULL)));
            }
            other => panic!("expected Value::Curve, got {other:?}"),
        }
    }

    // --- RGB strip editor <-> Vec<Color> conversions ---

    #[test]
    fn rgb_row_maps_to_rgb_tag() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        let ten = "ff0000 00ff00 0000ff 000000 000000 000000 000000 000000 000000 000000";
        fs.set("wheel_led_colors", ten);
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let row = vm
            .rows_for(Category::Leds)
            .into_iter()
            .find(|r| r.attr == "wheel_led_colors")
            .expect("no row for wheel_led_colors");

        let sr = to_setting_row(&row);
        assert_eq!(sr.kind, KIND_RGB);
        assert_eq!(sr.display, "10 LEDs");
    }

    #[test]
    fn rgb_leds_model_round_trips_colors() {
        let colors = vec![
            Color { r: 0xff, g: 0x00, b: 0x80 },
            Color { r: 0x01, g: 0x02, b: 0x03 },
        ];
        let model = rgb_leds_model(&colors);
        let items: Vec<LedColor> = model.iter().collect();
        assert_eq!(items.len(), colors.len());
        let back: Vec<Color> =
            items.iter().map(|l| Color { r: l.r as u8, g: l.g as u8, b: l.b as u8 }).collect();
        assert_eq!(back, colors);
    }

    #[test]
    fn default_rgb_is_all_black_at_the_registry_led_count() {
        let colors = default_rgb("wheel_led_colors");
        assert_eq!(colors.len(), 10);
        assert!(colors.iter().all(|c| *c == Color { r: 0, g: 0, b: 0 }));
    }

    #[test]
    fn default_rgb_for_an_unknown_attr_is_empty() {
        assert!(default_rgb("not_a_real_attr").is_empty());
    }

    #[test]
    fn apply_set_color_updates_only_the_indexed_led() {
        let mut colors = vec![Color { r: 0, g: 0, b: 0 }; 3];
        apply_set_color(&mut colors, 1, 10, 20, 30);
        assert_eq!(colors[1], Color { r: 10, g: 20, b: 30 });
        assert_eq!(colors[0], Color { r: 0, g: 0, b: 0 });
        assert_eq!(colors[2], Color { r: 0, g: 0, b: 0 });
    }

    #[test]
    fn apply_set_color_clamps_out_of_range_channels() {
        let mut colors = vec![Color { r: 0, g: 0, b: 0 }];
        apply_set_color(&mut colors, 0, 300, -5, 999);
        assert_eq!(colors[0], Color { r: 255, g: 0, b: 255 });
    }

    #[test]
    fn apply_set_color_out_of_range_index_is_a_no_op() {
        let mut colors = vec![Color { r: 1, g: 2, b: 3 }];
        apply_set_color(&mut colors, 5, 9, 9, 9);
        assert_eq!(colors[0], Color { r: 1, g: 2, b: 3 });
    }

    #[test]
    fn apply_set_hex_parses_and_replaces_the_indexed_led() {
        let mut colors = vec![Color { r: 0, g: 0, b: 0 }; 2];
        apply_set_hex(&mut colors, 1, "ff8000").unwrap();
        assert_eq!(colors[0], Color { r: 0, g: 0, b: 0 });
        assert_eq!(colors[1], Color { r: 0xff, g: 0x80, b: 0x00 });
    }

    #[test]
    fn apply_set_hex_rejects_bad_hex_and_leaves_colors_untouched() {
        let mut colors = vec![Color { r: 1, g: 2, b: 3 }];
        let result = apply_set_hex(&mut colors, 0, "zzzzzz");
        assert!(result.is_err());
        assert_eq!(colors[0], Color { r: 1, g: 2, b: 3 });
    }

    #[test]
    fn apply_to_all_sets_every_led_to_the_same_color() {
        let mut colors = vec![Color { r: 1, g: 1, b: 1 }; 4];
        apply_to_all(&mut colors, 5, 6, 7);
        assert!(colors.iter().all(|c| *c == Color { r: 5, g: 6, b: 7 }));
    }

    // --- slot-text editor <-> Vec<String> conversions ---

    #[test]
    fn slot_text_row_maps_to_slot_text_tag() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_profile_names", "1: A\n2: B\n3: C\n4: D\n5: E");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let row = vm
            .rows_for(Category::Profiles)
            .into_iter()
            .find(|r| r.attr == "wheel_profile_names")
            .expect("no row for wheel_profile_names");

        let sr = to_setting_row(&row);
        assert_eq!(sr.kind, KIND_SLOTTEXT);
        assert_eq!(sr.display, "1: A  2: B  3: C  4: D  5: E");
    }

    #[test]
    fn slot_names_model_round_trips_names_in_order() {
        let names = vec!["A".to_string(), "B".to_string(), "C".to_string()];
        let model = slot_names_model(&names);
        let items: Vec<SlotNameRow> = model.iter().collect();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].slot, 1);
        assert_eq!(items[0].name, "A");
        assert_eq!(items[1].slot, 2);
        assert_eq!(items[1].name, "B");
        assert_eq!(items[2].slot, 3);
        assert_eq!(items[2].name, "C");
    }

    #[test]
    fn default_slot_names_is_all_empty_at_the_registry_slot_count() {
        let names = default_slot_names("wheel_profile_names");
        assert_eq!(names.len(), 5);
        assert!(names.iter().all(String::is_empty));
    }

    #[test]
    fn default_slot_names_for_an_unknown_attr_is_empty() {
        assert!(default_slot_names("not_a_real_attr").is_empty());
    }

    #[test]
    fn slot_text_max_len_reads_the_registrys_kind() {
        assert_eq!(slot_text_max_len("wheel_profile_names"), 9);
        assert_eq!(slot_text_max_len("not_a_real_attr"), 0);
    }

    #[test]
    fn apply_set_slot_name_updates_only_the_indexed_slot() {
        let mut names = vec!["A".to_string(), "B".to_string(), "C".to_string()];
        apply_set_slot_name(&mut names, 2, "GT7");
        assert_eq!(names, vec!["A".to_string(), "GT7".to_string(), "C".to_string()]);
    }

    #[test]
    fn apply_set_slot_name_out_of_range_slot_is_a_no_op() {
        let mut names = vec!["A".to_string()];
        apply_set_slot_name(&mut names, 9, "X");
        assert_eq!(names, vec!["A".to_string()]);
    }

    // --- profile dropdown conversion / mode-coupled composition ---

    fn profiles_setting_rows(mode: &str, profile: &str) -> Vec<SettingRow> {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", mode);
        fs.set("wheel_profile", profile);
        fs.set("wheel_profile_names", "1: AC EVO\n2: GT7");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        setting_rows(&vm.rows_for(Category::Profiles))
    }

    #[test]
    fn apply_profile_choices_rewrites_kind_choices_and_shifts_the_index() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "onboard");
        fs.set("wheel_profile", "2");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let row = vm
            .rows_for(Category::Profiles)
            .into_iter()
            .find(|r| r.attr == "wheel_profile")
            .expect("no row for wheel_profile");

        let mut sr = to_setting_row(&row);
        assert_eq!(sr.int_value, 2);

        let names = vec!["AC EVO".to_string(), "GT7".to_string(), String::new(), String::new(), String::new()];
        apply_profile_choices(&mut sr, &names);

        assert_eq!(sr.kind, KIND_PROFILE);
        assert_eq!(sr.int_value, 1, "profile 2 = dropdown index 1 (no profile-0 entry)");
        let choices: Vec<String> = sr.choices.iter().map(|s| s.to_string()).collect();
        assert_eq!(
            choices,
            vec!["1: AC EVO", "2: GT7", "3: Profile 3", "4: Profile 4", "5: Profile 5"]
        );
    }

    #[test]
    fn compose_profiles_onboard_keeps_the_picker_and_rename_rows() {
        let names = vec!["AC EVO".to_string()];
        let out = compose_profiles(profiles_setting_rows("onboard", "3"), &names);
        let attrs = attrs_of(&out);
        assert_eq!(attrs, vec!["wheel_mode", "wheel_profile", "wheel_profile_names"]);
        let picker = out.iter().find(|r| r.attr == "wheel_profile").unwrap();
        assert_eq!(picker.kind, KIND_PROFILE);
        assert_eq!(picker.int_value, 2, "profile 3 = dropdown index 2");
        let choices: Vec<String> = picker.choices.iter().map(|s| s.to_string()).collect();
        assert_eq!(choices[0], "1: AC EVO");
        assert_eq!(choices.len(), 5, "no profile-0 entry in onboard mode");
    }

    #[test]
    fn compose_profiles_desktop_keeps_only_the_mode_row() {
        let out = compose_profiles(profiles_setting_rows("desktop", "0"), &[]);
        let attrs = attrs_of(&out);
        assert_eq!(attrs, vec!["wheel_mode"]);
    }

    #[test]
    fn compose_profiles_leaves_other_categories_untouched() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_strength", "80");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let items = setting_rows(&vm.rows_for(Category::Ffb));
        let before = attrs_of(&items);
        let after = attrs_of(&compose_profiles(items, &[]));
        assert_eq!(before, after);
    }

    // --- LIGHTSYNC page composition ---

    fn leds_setting_rows(effect: &str, slot: &str) -> Vec<SettingRow> {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_led_effect", effect);
        fs.set("wheel_led_slot", slot);
        fs.set("wheel_led_brightness", "80");
        fs.set("wheel_led_slot_name", "RACE");
        fs.set("wheel_led_direction", "2");
        fs.set("wheel_led_slot_brightness", "70");
        let ten = "ff0000 00ff00 0000ff 000000 000000 000000 000000 000000 000000 000000";
        fs.set("wheel_led_colors", ten);
        fs.set("wheel_rev_level", "3");
        fs.set("wheel_oled", "off");
        fs.set("wheel_oled_layouts", "6 G text text 1,3");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        setting_rows(&vm.rows_for(Category::Leds))
    }

    #[test]
    fn compose_lightsync_keeps_only_the_composed_rows_in_order() {
        let out = compose_lightsync(leds_setting_rows("3", "0"), &[]);
        let attrs: Vec<String> = out.iter().map(|r| r.attr.to_string()).collect();
        assert_eq!(
            attrs,
            vec!["wheel_led_effect", "wheel_led_brightness", LIGHT_EDIT_SLOT_ATTR, OLED_EDIT_ATTR],
            "the screen's frame row and editor button ride along; its layouts listing does not"
        );
    }

    #[test]
    fn compose_lightsync_rewrites_the_effect_row_into_the_selector() {
        let names = vec!["GT7".to_string()];
        let out = compose_lightsync(leds_setting_rows("3", "0"), &names);
        let effect = out.iter().find(|r| r.attr == "wheel_led_effect").unwrap();
        assert_eq!(effect.kind, KIND_LIGHT_EFFECT);
        // effect 3 = "Left to right" = selector index 2
        assert_eq!(effect.int_value, 2);
        let choices: Vec<String> = effect.choices.iter().map(|s| s.to_string()).collect();
        assert_eq!(choices.len(), 9, "4 sweeps + 5 custom slots, no unlabeled effects");
        assert_eq!(choices[2], "Left to right");
        assert_eq!(choices[4], "CUSTOM 1: GT7");
        assert_eq!(choices[5], "CUSTOM 2");
        assert!(!choices.iter().any(|c| c.starts_with("Effect ")));
    }

    #[test]
    fn compose_lightsync_maps_a_raw_effect_readback_to_its_custom_entry() {
        // Device effects 5-9 ARE the custom slots: a readback of 7 must
        // land on the CUSTOM 3 entry (slot 2), never a raw "Effect 7"
        // entry, regardless of the slot attr.
        let out = compose_lightsync(leds_setting_rows("7", "0"), &[]);
        let effect = out.iter().find(|r| r.attr == "wheel_led_effect").unwrap();
        assert_eq!(effect.int_value, 6, "effect 7 = CUSTOM 3 = selector index 6");
        let choices: Vec<String> = effect.choices.iter().map(|s| s.to_string()).collect();
        assert_eq!(choices.len(), 9, "no trailing raw entry for a decoded value");
        assert_eq!(choices[6], "CUSTOM 3");
        let button = out.iter().find(|r| r.attr == LIGHT_EDIT_SLOT_ATTR).unwrap();
        assert!(button.bool_value, "a custom-slot effect enables the Edit slot button");
    }

    #[test]
    fn compose_lightsync_custom_effect_selects_the_slot_entry_and_enables_the_button() {
        let out = compose_lightsync(leds_setting_rows("5", "2"), &[]);
        let effect = out.iter().find(|r| r.attr == "wheel_led_effect").unwrap();
        // effect 5 + slot 2 = "CUSTOM 3" = selector index 6
        assert_eq!(effect.int_value, 6);
        let button = out.iter().find(|r| r.attr == LIGHT_EDIT_SLOT_ATTR).unwrap();
        assert_eq!(button.kind, KIND_LIGHT_SLOT);
        assert!(button.bool_value, "a CUSTOM effect enables the Edit slot button");
        assert!(button.available);
    }

    #[test]
    fn compose_lightsync_non_custom_effect_disables_the_button() {
        let out = compose_lightsync(leds_setting_rows("1", "0"), &[]);
        let button = out.iter().find(|r| r.attr == LIGHT_EDIT_SLOT_ATTR).unwrap();
        assert!(!button.bool_value);
    }

    #[test]
    fn compose_lightsync_leaves_other_categories_untouched() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_strength", "80");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let items = setting_rows(&vm.rows_for(Category::Ffb));
        let attrs_before: Vec<String> = items.iter().map(|r| r.attr.to_string()).collect();
        let out = compose_lightsync(items, &[]);
        let attrs_after: Vec<String> = out.iter().map(|r| r.attr.to_string()).collect();
        assert_eq!(attrs_before, attrs_after);
    }

    #[test]
    fn apply_lightsync_effect_maps_raw_effect_to_selector_index() {
        let mut rows = leds_setting_rows("5", "0");
        let sr = rows.iter_mut().find(|r| r.attr == "wheel_led_effect").unwrap();
        assert_eq!(sr.int_value, 5, "precondition: raw effect value");
        apply_lightsync_effect(sr, 4, &[]);
        assert_eq!(sr.kind, KIND_LIGHT_EFFECT);
        assert_eq!(sr.int_value, 8, "effect 5 + slot 4 = CUSTOM 5 = index 8");
    }

    // --- the per-slot name cache ---

    #[test]
    fn record_led_slot_name_updates_only_the_named_slot() {
        // Regression for the poisoned cache the user saw ("CUSTOM 2:
        // CUSTOM 1", "CUSTOM 3: CUSTOM 1"): a name read while slot N was
        // active must land in entry N and nowhere else.
        let mut cache = vec![String::new(); 5];
        record_led_slot_name(&mut cache, 0, "RACE");
        assert_eq!(cache, vec!["RACE", "", "", "", ""]);
        record_led_slot_name(&mut cache, 2, "GT7");
        assert_eq!(cache, vec!["RACE", "", "GT7", "", ""]);
        // Re-reading slot 0's name never touches the other entries.
        record_led_slot_name(&mut cache, 0, "DRIFT");
        assert_eq!(cache, vec!["DRIFT", "", "GT7", "", ""]);
    }

    #[test]
    fn record_led_slot_name_follows_a_slot_switch_sequence() {
        // The sequence behind the bug report: activate slots 0, 1, 2 in
        // turn, reading each one's (own) name while it is active. Every
        // entry must hold the name read while THAT slot was active.
        let mut cache = vec![String::new(); 5];
        for (slot, name) in [(0, "CUSTOM 1"), (1, "CUSTOM 2"), (2, "MY SLOT")] {
            record_led_slot_name(&mut cache, slot, name);
        }
        assert_eq!(cache, vec!["CUSTOM 1", "CUSTOM 2", "MY SLOT", "", ""]);
    }

    #[test]
    fn record_led_slot_name_ignores_out_of_range_slots() {
        let mut cache = vec!["A".to_string()];
        record_led_slot_name(&mut cache, -1, "X");
        record_led_slot_name(&mut cache, 5, "X");
        assert_eq!(cache, vec!["A".to_string()]);
    }

    // --- advanced-shaping composition ---

    fn category_setting_rows(cat: Category) -> Vec<SettingRow> {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        // Give every shapeable axis one available generator, so this stands for
        // a wheel that actually has these axes. `compose_response_view` heads an axis
        // block only when the axis has something available to toggle between,
        // and a fixture with no attributes at all is a wheel with no axes.
        for attr in [
            "wheel_sensitivity",
            "wheel_throttle_sensitivity",
            "wheel_brake_sensitivity",
            "wheel_clutch_sensitivity",
            "wheel_handbrake_sensitivity",
        ] {
            fs.set(attr, "50");
        }
        // The handbrake axis is real only with the accessory attached, and
        // only while the unit is switched to the analog handbrake.
        fs.set("wheel_accessory", "RS Shifter & Handbrake");
        fs.set("wheel_accessory_mode", "analog-handbrake");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        setting_rows(&vm.rows_for(cat))
    }

    fn attrs_of(rows: &[SettingRow]) -> Vec<String> {
        rows.iter().map(|r| r.attr.to_string()).collect()
    }

    use logi_wheel_core::response_view::{Axis, AxisToggles};

    fn all_curves() -> AxisToggles {
        let mut t = AxisToggles::default();
        for ax in Axis::ALL {
            t.set(ax, true);
        }
        t
    }

    #[test]
    fn compose_response_view_simple_steering_shows_sensitivity_not_the_curve() {
        let out = compose_response_view(category_setting_rows(Category::Steering), AxisToggles::default());
        let attrs = attrs_of(&out);
        assert_eq!(
            attrs,
            vec![
                "wheel_range",
                "wheel_range_restore",
                response_view::toggle_attr(Axis::Steering),
                "wheel_sensitivity",
                "wheel_calibrate_here",
                "wheel_rev_level",
            ]
        );
    }

    #[test]
    fn compose_response_view_curve_steering_shows_the_curve_not_sensitivity() {
        let out = compose_response_view(category_setting_rows(Category::Steering), all_curves());
        let attrs = attrs_of(&out);
        assert_eq!(
            attrs,
            vec![
                "wheel_range",
                "wheel_range_restore",
                response_view::toggle_attr(Axis::Steering),
                "wheel_response_curve",
                "wheel_calibrate_here",
                "wheel_rev_level",
            ]
        );
    }

    #[test]
    fn compose_response_view_simple_pedals_heads_each_block_and_hides_curves() {
        let out = compose_response_view(category_setting_rows(Category::Pedals), AxisToggles::default());
        let attrs = attrs_of(&out);
        assert_eq!(
            attrs,
            vec![
                "wheel_combined_pedals",
                "wheel_brake_force",
                response_view::toggle_attr(Axis::Throttle),
                "wheel_throttle_sensitivity",
                "wheel_throttle_deadzone",
                response_view::toggle_attr(Axis::Brake),
                "wheel_brake_sensitivity",
                "wheel_brake_deadzone",
                response_view::toggle_attr(Axis::Clutch),
                "wheel_clutch_sensitivity",
                "wheel_clutch_deadzone",
                "wheel_accessory_mode",
                response_view::toggle_attr(Axis::Handbrake),
                "wheel_handbrake_sensitivity",
                "wheel_shift_actuation",
                "wheel_handbrake_actuation",
            ]
        );
    }

    #[test]
    fn compose_response_view_curve_pedals_keep_the_deadzone_right_after_the_curve() {
        let out = compose_response_view(category_setting_rows(Category::Pedals), all_curves());
        let attrs = attrs_of(&out);
        assert_eq!(
            attrs,
            vec![
                "wheel_combined_pedals",
                "wheel_brake_force",
                response_view::toggle_attr(Axis::Throttle),
                "wheel_throttle_curve",
                "wheel_throttle_deadzone",
                response_view::toggle_attr(Axis::Brake),
                "wheel_brake_curve",
                "wheel_brake_deadzone",
                response_view::toggle_attr(Axis::Clutch),
                "wheel_clutch_curve",
                "wheel_clutch_deadzone",
                "wheel_accessory_mode",
                response_view::toggle_attr(Axis::Handbrake),
                "wheel_handbrake_curve",
                "wheel_shift_actuation",
                "wheel_handbrake_actuation",
            ]
        );
    }

    #[test]
    fn compose_response_view_curve_pedals_keeps_deadzones_and_hides_sensitivities() {
        let out = compose_response_view(category_setting_rows(Category::Pedals), all_curves());
        let attrs = attrs_of(&out);
        for kept in [
            "wheel_throttle_deadzone",
            "wheel_throttle_curve",
            "wheel_brake_deadzone",
            "wheel_brake_curve",
            "wheel_clutch_deadzone",
            "wheel_clutch_curve",
            "wheel_handbrake_curve",
        ] {
            assert!(attrs.contains(&kept.to_string()), "missing {kept}");
        }
        assert!(
            !attrs.iter().any(|a| a.ends_with("_sensitivity")),
            "sensitivities hidden while every axis shows its curve: {attrs:?}"
        );
    }

    #[test]
    fn compose_response_view_mixes_axes_independently() {
        // The user's own example: throttle on simple sensitivity, brake on
        // the curve editor, at the same time.
        let mut toggles = AxisToggles::default();
        toggles.set(Axis::Brake, true);
        let out = compose_response_view(category_setting_rows(Category::Pedals), toggles);
        let attrs = attrs_of(&out);
        assert!(attrs.contains(&"wheel_throttle_sensitivity".to_string()));
        assert!(!attrs.contains(&"wheel_throttle_curve".to_string()));
        assert!(attrs.contains(&"wheel_brake_curve".to_string()));
        assert!(!attrs.contains(&"wheel_brake_sensitivity".to_string()));
        // Both blocks keep their deadzones and their own toggle row.
        assert!(attrs.contains(&"wheel_throttle_deadzone".to_string()));
        assert!(attrs.contains(&"wheel_brake_deadzone".to_string()));
        assert!(attrs.contains(&response_view::toggle_attr(Axis::Throttle).to_string()));
        assert!(attrs.contains(&response_view::toggle_attr(Axis::Brake).to_string()));
    }

    #[test]
    fn compose_response_view_toggle_rows_carry_the_axis_flag_and_help() {
        let mut toggles = AxisToggles::default();
        toggles.set(Axis::Brake, true);
        let out = compose_response_view(category_setting_rows(Category::Pedals), toggles);
        let brake = out.iter().find(|r| r.attr == response_view::toggle_attr(Axis::Brake)).unwrap();
        assert_eq!(brake.kind, KIND_SHAPING);
        assert!(brake.bool_value, "brake toggle is on");
        assert_eq!(brake.label, response_view::toggle_label(Axis::Brake));
        assert_eq!(brake.help, response_view::TOGGLE_HELP);
        assert!(brake.available && brake.mode_ok);
        let throttle = out.iter().find(|r| r.attr == response_view::toggle_attr(Axis::Throttle)).unwrap();
        assert!(!throttle.bool_value, "throttle toggle is off");
    }

    #[test]
    fn compose_response_view_leaves_other_categories_untouched() {
        for cat in [Category::Ffb, Category::Leds, Category::Profiles, Category::Info] {
            let items = category_setting_rows(cat);
            let before = attrs_of(&items);
            let after = attrs_of(&compose_response_view(items, all_curves()));
            assert_eq!(before, after, "{cat:?} must pass through");
        }
    }

    #[test]
    fn set_slot_name_round_trips_through_widget_input_to_a_device_write() {
        // The overlay's `set-slot-name(slot, name)` callback: apply locally
        // (what `push_slot_text_editor` does optimistically in main.rs)...
        let mut names = default_slot_names("wheel_profile_names");
        apply_set_slot_name(&mut names, 2, "GT7");
        assert_eq!(names[1], "GT7");

        // ...then the same (slot, name) becomes the `WidgetInput::SlotText`
        // the callback sends to the worker; `ViewModel::edit` converts it to
        // `Value::SlotName` and writes only that one slot.
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_profile_names", "1: A\n2: B\n3: C\n4: D\n5: E");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        vm.edit(
            "wheel_profile_names",
            crate::viewmodel::WidgetInput::SlotText { slot: 2, text: "GT7".into() },
        )
        .unwrap();
        match vm.device_read("wheel_profile_names").unwrap() {
            Value::SlotNames(names) => assert_eq!(names[1], "GT7"),
            other => panic!("expected SlotNames, got {other:?}"),
        }
    }

    #[test]
    fn attr_group_buckets_each_page_into_its_cards() {
        // A representative attr from each card; the grouping is what the GUI
        // renders as titled cards.
        assert_eq!(attr_group("wheel_strength"), "STRENGTH");
        assert_eq!(attr_group("wheel_damping"), "FEEL");
        assert_eq!(attr_group("wheel_trueforce"), "TRUEFORCE");
        assert_eq!(attr_group("wheel_texture_intensity"), "TRUEFORCE TEXTURE");
        assert_eq!(attr_group("wheel_texture_cylinders"), "TRUEFORCE TEXTURE");
        assert_eq!(attr_group("wheel_texture_rpm"), "TRUEFORCE TEXTURE");
        assert_eq!(attr_group("wheel_tf_merge"), "TRUEFORCE TEXTURE");
        assert_eq!(attr_group("wheel_ffb_constant_sign"), "ADVANCED");
        assert_eq!(attr_group("wheel_range"), "ROTATION");
        assert_eq!(attr_group("wheel_response_curve"), "RESPONSE");
        assert_eq!(attr_group("wheel_rev_level"), "REV LIGHTS");
        assert_eq!(attr_group("wheel_throttle_deadzone"), "THROTTLE");
        assert_eq!(attr_group("wheel_brake_curve"), "BRAKE");
        assert_eq!(attr_group("wheel_clutch_sensitivity"), "CLUTCH");
        assert_eq!(attr_group("wheel_handbrake_curve"), "HANDBRAKE");
        assert_eq!(attr_group("wheel_mode"), "MODE");
        assert_eq!(attr_group("wheel_profile"), "ONBOARD PROFILES");
        assert_eq!(attr_group("wheel_led_brightness"), "STRIP");
        assert_eq!(attr_group(LIGHT_EDIT_SLOT_ATTR), "CUSTOM SLOT");
        // The synthetic per-axis shaping toggle rows join their axis block.
        assert_eq!(attr_group(response_view::toggle_attr(response_view::Axis::Steering)), "RESPONSE");
        assert_eq!(attr_group(response_view::toggle_attr(response_view::Axis::Brake)), "BRAKE");
        // Unknown attrs carry no card header.
        assert_eq!(attr_group("nope"), "");
    }

    #[test]
    fn every_registry_attr_has_a_group() {
        // No device setting should land header-less in the GUI.
        for s in REGISTRY {
            assert!(!attr_group(s.attr).is_empty(), "no group for {}", s.attr);
        }
    }

    #[test]
    fn every_classic_registry_attr_has_a_group() {
        for s in logi_wheel_core::CLASSIC_REGISTRY {
            assert!(!attr_group(s.attr).is_empty(), "no group for {}", s.attr);
        }
    }

    #[test]
    fn wheel_image_index_selects_by_model() {
        assert_eq!(wheel_image_index(WheelModel::Rs50), WHEEL_IMAGE_RS50);
        assert_eq!(wheel_image_index(WheelModel::GPro), WHEEL_IMAGE_GPRO);
        assert_eq!(wheel_image_index(WheelModel::G923), WHEEL_IMAGE_G923);
        // An unrecognised wheel shows no photo at all, rather than
        // claiming to be one of the three we do have artwork for.
        assert_eq!(wheel_image_index(WheelModel::Unknown), WHEEL_IMAGE_UNKNOWN);
        // The unknown marker must not collide with any real product, or the
        // UI cannot tell "no wheel identified" from "this exact wheel".
        for real in [WHEEL_IMAGE_RS50, WHEEL_IMAGE_GPRO, WHEEL_IMAGE_G923] {
            assert_ne!(WHEEL_IMAGE_UNKNOWN, real);
        }
    }

    #[test]
    fn row_groups_are_distinct_in_first_seen_order() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let rows = vm.rows_for(Category::Ffb);
        let items = setting_rows(&rows);
        let groups: Vec<String> = row_groups(&items).iter().map(|s| s.to_string()).collect();
        assert_eq!(
            groups,
            vec!["STRENGTH", "FEEL", "TRUEFORCE", "TRUEFORCE TEXTURE", "ADVANCED"]
        );
    }

    #[test]
    fn to_setting_row_carries_the_group_and_a_curve_thumbnail() {
        let fs = FakeSysfs::new();
        fs.set("wheel_mode", "desktop");
        fs.set("wheel_response_curve", "reset");
        let vm = crate::viewmodel::ViewModel::with_io(fs);
        let row = vm
            .rows_for(Category::Steering)
            .into_iter()
            .find(|r| r.attr == "wheel_response_curve")
            .expect("no row for wheel_response_curve");
        let sr = to_setting_row(&row);
        assert_eq!(sr.group, "RESPONSE");
        // A curve row always draws something (linear fallback when reset).
        assert!(sr.plot.starts_with('M'), "curve row has no thumbnail path: {:?}", sr.plot);
        // A non-curve row leaves the thumbnail empty.
        let strength = vm
            .rows_for(Category::Ffb)
            .into_iter()
            .find(|r| r.attr == "wheel_strength")
            .unwrap();
        assert_eq!(to_setting_row(&strength).plot, "");
    }

    #[test]
    fn curve_thumb_commands_traces_points_and_falls_back_to_linear() {
        // A degenerate curve still yields the linear diagonal (top-left to
        // bottom-right in screen-fraction space: y is flipped).
        let linear = curve_thumb_commands(&[]);
        assert_eq!(linear, "M 0.00000 1.00000 L 1.00000 0.00000");
        // A two-point curve traces those points, in order.
        let traced = curve_thumb_commands(&[(0, 0), (FULL, FULL)]);
        assert_eq!(traced, linear);
    }

    #[test]
    fn setup_effects_lists_every_layer_in_presentation_order() {
        let cfg = tfsim::Config::default();
        let rows = setup_effects(&cfg);
        assert_eq!(rows.len(), tfsim::EFFECTS.len());
        for (row, effect) in rows.iter().zip(tfsim::EFFECTS) {
            assert_eq!(row.key.as_str(), effect.key, "order or key drifted");
            assert!(!row.label.is_empty(), "{} has no label", effect.key);
            assert!(!row.blurb.is_empty(), "{} has no blurb", effect.key);
            assert_eq!(row.fed, effect.fed);
        }
    }

    #[test]
    fn a_layer_the_file_never_mentions_shows_its_default_not_zero() {
        // The daemon renders an unwritten layer at its default, so showing
        // 0 would misreport the mix the user is actually feeling.
        let cfg = tfsim::Config::default();
        let rows = setup_effects(&cfg);
        let engine = rows.iter().find(|r| r.key == "engine").expect("engine row");
        assert_eq!(engine.gain, 100);
        let drs = rows.iter().find(|r| r.key == "drs").expect("drs row");
        assert_eq!(drs.gain, 40);
    }

    #[test]
    fn setup_effects_reports_the_configured_gain() {
        let mut cfg = tfsim::Config::default();
        cfg.effect_gains.set("gear_shift", 12);
        let rows = setup_effects(&cfg);
        let shift = rows.iter().find(|r| r.key == "gear_shift").expect("gear_shift row");
        assert_eq!(shift.gain, 12);
        // And nothing else moved with it.
        let abs = rows.iter().find(|r| r.key == "abs").expect("abs row");
        assert_eq!(abs.gain, i32::from(tfsim::effect_by_key("abs").unwrap().default_gain));
    }

    #[test]
    fn the_layers_no_source_feeds_are_marked_as_such() {
        // These are the rows that carry the explanatory note in the UI. If a
        // decoder later starts supplying one, this test is the reminder to
        // flip the flag so the note stops lying.
        let unfed: Vec<String> = setup_effects(&tfsim::Config::default())
            .iter()
            .filter(|r| !r.fed)
            .map(|r| r.key.to_string())
            .collect();
        assert_eq!(unfed, ["road_bumps", "airborne", "collision", "drs"]);
    }

    #[test]
    fn only_the_layers_every_game_feeds_are_shown_without_a_caveat() {
        // Being fed by *something* is not the same as working in the game
        // you play. Most games send engine speed, redline, throttle and road
        // speed and nothing else; the gear, the pedals and the ABS and
        // traction lamps come from OutGauge, which here means BeamNG. Only
        // the two layers that work everywhere may go without a note.
        let quiet: Vec<String> = setup_effects(&tfsim::Config::default())
            .iter()
            .filter(|r| r.note.is_empty())
            .map(|r| r.key.to_string())
            .collect();
        assert_eq!(quiet, ["engine", "rev_limiter"]);
    }

    #[test]
    fn every_caveated_layer_says_which_games_it_needs() {
        for row in setup_effects(&tfsim::Config::default()) {
            if row.note.is_empty() {
                continue;
            }
            // A note that does not name a game, or say there is none, tells
            // the reader nothing they can act on.
            let n = row.note.to_string();
            assert!(
                n.contains("BeamNG") || n.contains("No game"),
                "{}'s note names no source: {n}",
                row.key
            );
        }
    }

}
