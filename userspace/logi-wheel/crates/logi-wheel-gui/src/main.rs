// SPDX-License-Identifier: GPL-2.0-only
slint::include_modules!();

mod bridge;
// Binds two libm symbols to their oldest versions so a binary built on a
// current distribution still starts on an older one (SteamOS, issue #68).
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod glibc_compat;
mod testio;
mod viewmodel;
mod worker;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use logi_wheel_core::curve::Curve;
use logi_wheel_core::evtest;
use logi_wheel_core::fftest::{self, SequenceEnd, SequenceEvent};
use logi_wheel_core::{lightsync, response_view};
use logi_wheel_core::{Category, Color, Mode, Value, WheelModel, REGISTRY};
use slint::Model as _;
use viewmodel::WidgetInput;
use worker::{Request, Response, Worker};

/// The curve editor's in-flight state: which attribute it is editing (so
/// `commit` knows what to write and which category to refresh) and the
/// `Curve` being shaped. Lives on the UI thread only; the worker never sees
/// it until `commit` sends the finished `Curve` as a `WidgetInput::Curve`.
struct CurveEditorState {
    attr: String,
    category: Category,
    curve: Curve,
}

/// The LIGHTSYNC slot editor's in-flight state: the staged strip colors
/// and animation direction for the ACTIVE custom slot (`slot`, 0-based,
/// only kept for the overlay title). Same UI-thread-only lifetime as
/// `CurveEditorState`; the worker never sees the staged parts until
/// `commit` sends them (colors, then direction, then the slot apply
/// trigger). The slot's name and per-slot brightness are NOT staged here:
/// both commit to the device immediately from their own callbacks, and
/// their display state lives in the `rgb-slot-name`/`rgb-slot-brightness`
/// Slint properties.
/// The screen editor's staged state: which layout, and one value per field.
/// A value may hold the daemon's placeholders; the preview and "show now"
/// substitute samples for them, "use during games" sends them as written.
struct OledEditorState {
    layout: usize,
    values: Vec<String>,
}

impl OledEditorState {
    fn from_preset(i: usize) -> OledEditorState {
        let p = &logi_wheel_core::oled::PRESETS[i];
        OledEditorState { layout: p.layout().index as usize, values: p.values() }
    }
    fn layout(&self) -> &'static logi_wheel_core::oled::Layout {
        &logi_wheel_core::oled::LAYOUTS[self.layout]
    }
}

/// Push the editor's models for its current state, recomposing the frame
/// so the overlay shows what would be sent, or why it would be refused.
fn push_oled_editor(app: &App, state: &OledEditorState) {
    use logi_wheel_core::oled;
    let layout = state.layout();
    app.set_oled_layout_index(state.layout as i32);
    app.set_oled_preset_index(oled::preset_index(layout, &state.values).map_or(-1, |i| i as i32));
    app.set_oled_live(oled::is_live(&state.values));
    app.set_oled_fields(bridge::oled_fields_model(layout, &state.values));
    app.set_oled_preview(bridge::oled_preview_model(layout, &state.values));
    match oled::compose(layout, &state.values) {
        Ok(frame) => {
            app.set_oled_frame(frame.into());
            app.set_oled_error("".into());
        }
        Err(e) => {
            app.set_oled_frame("".into());
            app.set_oled_error(e.to_string().into());
        }
    }
}

struct RgbEditorState {
    attr: String,
    category: Category,
    colors: Vec<Color>,
    /// Staged `wheel_led_direction` enum value (0-3); mirror-painting is
    /// active while this is inside-out (2) or outside-in (3).
    direction: u8,
}

/// The slot-text editor's in-flight state: which attribute it is editing
/// (so a write knows what to send and which category to refresh) and the
/// slot names currently shown. Unlike `CurveEditorState`/`RgbEditorState`,
/// nothing here is staged for a final commit: `Kind::SlotText` writes one
/// slot at a time, so each `set-slot-name` call sends its own
/// `WidgetInput::SlotText` immediately. `names` is only kept so the overlay
/// can be redrawn (optimistically) after each apply; lives on the UI thread
/// only, same rules as the other two editor states.
struct SlotTextEditorState {
    attr: String,
    category: Category,
    names: Vec<String>,
}

/// Push `curve`'s current shape to the Slint side: the composed plot line,
/// the draggable control points, and the two deadzone slider values. Called
/// after every curve-editor edit so the overlay's preview stays live.
fn push_curve_editor(app: &App, curve: &Curve) {
    app.set_curve_plot_commands(bridge::curve_plot_commands(curve).into());
    app.set_curve_control_points(bridge::curve_control_points(curve));
    app.set_curve_lower_deadzone(i32::from(curve.lower_deadzone()));
    app.set_curve_upper_deadzone(i32::from(curve.upper_deadzone()));
}

/// Push `colors`' current shape to the Slint side: the swatch list. Called
/// after every RGB-editor edit so the row of swatches stays live.
fn push_rgb_editor(app: &App, colors: &[Color]) {
    app.set_rgb_leds(bridge::rgb_leds_model(colors));
}

/// After swatch `index` was painted in the slot editor, copy it onto its
/// mirror pair when the staged direction is inside-out/outside-in (the
/// wheel plays those as 5 mirrored pairs; see `lightsync::mirrored`).
/// A no-op for the left/right sweeps, and for an index off the 10-LED
/// strip.
fn mirror_staged_swatch(state: &mut RgbEditorState, index: usize) {
    if !lightsync::mirrored(state.direction) || index >= 10 {
        return;
    }
    let pair = lightsync::mirror_index(index);
    if index < state.colors.len() && pair < state.colors.len() {
        state.colors[pair] = state.colors[index];
    }
}

/// Push `names`' current shape to the Slint side: the slot-name row list.
/// Called after every slot-text edit so the fields stay in sync with what
/// was just sent to the worker.
fn push_slot_text_editor(app: &App, names: &[String]) {
    app.set_slot_text_names(bridge::slot_names_model(names));
}

/// Read `wheel_profile_names`'s last-known value out of `known_values`
/// (populated from whichever `Response` last carried that attr; see the
/// worker-response closure in `main`). Returns an empty `Vec` when it has
/// not been read yet (app just started, or this wheel does not expose it):
/// `bridge::apply_profile_choices` still produces a full, usable dropdown
/// from an empty names list.
fn profile_names(known_values: &Arc<Mutex<HashMap<String, Value>>>) -> Vec<String> {
    match known_values.lock().unwrap().get("wheel_profile_names") {
        Some(Value::SlotNames(names)) => names.clone(),
        _ => Vec::new(),
    }
}

/// Read `wheel_led_slot`'s last-known value out of `known_values` (0 when
/// unread), for pairing with a `wheel_led_slot_name` value: the sysfs attr
/// only ever reads the ACTIVE slot's name, so the slot number says which
/// cache entry that name belongs to.
fn led_slot(known_values: &Arc<Mutex<HashMap<String, Value>>>) -> i32 {
    match known_values.lock().unwrap().get("wheel_led_slot") {
        Some(Value::Int(n)) => *n,
        _ => 0,
    }
}

/// Record the active slot's name in the per-slot cache `main` keeps for
/// the effect selector's CUSTOM labels. `slot`/`name` must come from the
/// same read (a whole-category reload, or a rename's reply paired with the
/// slot row the worker re-reads alongside it; see `worker::handle`); the
/// pure mapping (and its only-the-active-slot guarantee) lives in
/// `bridge::record_led_slot_name`.
fn cache_led_slot_name(cache: &Arc<Mutex<Vec<String>>>, slot: i32, name: &str) {
    bridge::record_led_slot_name(&mut cache.lock().unwrap(), slot, name);
}

/// Read `wheel_led_effect`'s last-known raw value out of `known_values`
/// (1 when unread), for the effect selector's labels and for resolving a
/// trailing raw-entry pick (see `lightsync::dropdown_labels`).
fn led_effect(known_values: &Arc<Mutex<HashMap<String, Value>>>) -> u8 {
    match known_values.lock().unwrap().get("wheel_led_effect") {
        Some(Value::Int(n)) => (*n).clamp(0, i32::from(u8::MAX)) as u8,
        _ => 1,
    }
}

/// Replace the persistent rows model's contents with a whole category's
/// worth of fresh rows (`LoadCategory`, `Refresh`, the no-wheel screen's
/// Retry, or a mode switch's follow-up refresh). `app.set_rows` is only
/// ever called once, at startup (`main`), installing a `VecModel` this
/// function and `update_row` mutate in place from then on; that way the
/// `SettingsList`'s repeater never sees the model itself change identity,
/// only its contents, which is what keeps a widget that is not part of
/// this reload (e.g. an open `ComboBox` popup) from being torn down for no
/// reason.
///
/// When the new content is the same length as what is already shown (the
/// common case: the same category re-read after an unrelated refresh),
/// each row is replaced in place via `set_row_data`, which only re-renders
/// rows whose value actually differs. A different length (a category
/// switch) falls back to replacing the whole content in one go: every row
/// is for a different setting there anyway, so there is nothing to
/// preserve.
fn load_rows(
    app: &App,
    rows: &[viewmodel::Row],
    profile_names: &[String],
    led_names: &[String],
    response_toggles: response_view::AxisToggles,
) {
    let items = bridge::setting_rows(rows);
    // A no-op for every category but Profiles (see `compose_profiles`'s
    // doc): onboard mode shows the slot picker + rename rows, desktop mode
    // keeps only the Mode row (the computer-side profile store renders
    // below the list instead).
    let items = bridge::compose_profiles(items, profile_names);
    // A no-op for every category but Leds (see `compose_lightsync`'s doc):
    // the LIGHTSYNC page renders three composed rows plus the Edit slot
    // button instead of the registry's raw row-per-attr list.
    let items = bridge::compose_lightsync(items, led_names);
    // A no-op for every category without shaping generators (see
    // `compose_response_view`'s doc): Steering and Pedals get a per-axis shaping
    // toggle row heading each axis block, and each axis shows either its
    // sensitivity row or its curve row, never both.
    let items = bridge::compose_response_view(items, response_toggles);
    // The page's ordered distinct card titles for this composed row set (see
    // `bridge::row_groups`); the settings list groups its rows by these.
    // Recomputed on every reload so a shaping toggle that changes which rows
    // show still yields a coherent set of cards.
    app.set_row_groups(slint::ModelRc::new(slint::VecModel::from(bridge::row_groups(&items))));
    let model = app.get_rows();
    if model.row_count() == items.len() {
        for (i, mut item) in items.into_iter().enumerate() {
            // A monotonic revision per push: widgets whose own binding was
            // severed by user interaction watch this with a `changed`
            // callback and re-assert their display from the row (see
            // `SettingRow`'s doc in `ui/widgets.slint`).
            item.revision = model.row_data(i).map_or(0, |r| r.revision.wrapping_add(1));
            model.set_row_data(i, item);
        }
        return;
    }
    match model.as_any().downcast_ref::<slint::VecModel<SettingRow>>() {
        Some(vec_model) => vec_model.set_vec(items),
        // Should not happen: `main` installs a `VecModel` before the first
        // response can arrive. Fall back to installing a fresh one rather
        // than silently dropping the reload.
        None => app.set_rows(slint::ModelRc::new(slint::VecModel::from(items))),
    }
}

/// Update just the row named by `row.attr` in place (a successful or
/// failed single-field edit), without touching any other row's widget.
/// `error` is the edit's failure message, or `None` on success; either way
/// `row` itself already reflects a fresh read (see `Response::RowUpdated`'s
/// doc comment), so this never has to guess at what reverting looks like.
///
/// An attr with no row in the model (the LIGHTSYNC slot-scoped attrs the
/// composed page hides) is a no-op: its value still lands in
/// `known_values` via the response handler, which is all the composed
/// page reads. `led_slot`/`led_names` feed the effect selector's rewrite
/// when the updated row is `wheel_led_effect` on the composed page (where
/// the model row carries the selector, not the raw 1-9 value).
fn update_row(
    app: &App,
    row: &viewmodel::Row,
    error: Option<&str>,
    profile_names: &[String],
    led_slot: i32,
    led_names: &[String],
) {
    let model = app.get_rows();
    let Some(index) = (0..model.row_count()).find(|&i| model.row_data(i).is_some_and(|r| r.attr == row.attr))
    else {
        return;
    };
    let mut sr = bridge::to_setting_row_with_error(row, error);
    if row.attr == "wheel_profile" {
        bridge::apply_profile_choices(&mut sr, profile_names);
    }
    if row.attr == "wheel_led_effect"
        && model.row_data(index).is_some_and(|r| r.kind == bridge::KIND_LIGHT_EFFECT)
    {
        bridge::apply_lightsync_effect(&mut sr, led_slot, led_names);
    }
    // Same per-push revision bump as `load_rows`; this is what makes an
    // error-revert (fresh read equal to the pre-edit value) still reach a
    // widget whose binding the user's own input severed.
    sr.revision = model.row_data(index).map_or(0, |r| r.revision.wrapping_add(1));
    model.set_row_data(index, sr);
    // A fresh effect value also decides whether the sibling Edit slot
    // button is live (it only edits the ACTIVE custom slot).
    if row.attr == "wheel_led_effect" {
        if let Some(bidx) = (0..model.row_count())
            .find(|&i| model.row_data(i).is_some_and(|r| r.attr == bridge::LIGHT_EDIT_SLOT_ATTR))
        {
            if let Some(mut button) = model.row_data(bidx) {
                button.bool_value = matches!(row.value, Some(Value::Int(5)));
                button.revision = button.revision.wrapping_add(1);
                model.set_row_data(bidx, button);
            }
        }
    }
}

/// Rebuild the composed effect selector's labels from the per-slot name
/// cache. Called when a slot rename settles: the rename's `RowUpdated`
/// only carries the (hidden) name row, but the selector renders that name
/// in its CUSTOM entry, same pattern as `refresh_profile_row`. Selection
/// and everything else on the row stay as they are.
fn refresh_light_effect_row(app: &App, led_names: &[String], effect: u8) {
    let model = app.get_rows();
    let Some(index) = (0..model.row_count()).find(|&i| {
        model.row_data(i).is_some_and(|r| r.attr == "wheel_led_effect" && r.kind == bridge::KIND_LIGHT_EFFECT)
    }) else {
        return;
    };
    let Some(mut sr) = model.row_data(index) else { return };
    sr.choices =
        slint::ModelRc::new(slint::VecModel::from(bridge::lightsync_choice_labels(led_names, effect)));
    sr.revision = sr.revision.wrapping_add(1);
    model.set_row_data(index, sr);
}

/// Rebuild the `wheel_profile` row's dropdown labels from `names`
/// (`wheel_profile_names`'s freshest value). Called when a slot rename's
/// `RowUpdated` lands: that response only updates the names row itself, but
/// the sibling profile dropdown renders those same names and would otherwise
/// keep the old ones until the next whole-category reload. Only the labels
/// are replaced: the model row's `int_value` is already the shifted
/// dropdown index (`apply_profile_choices` ran when the row was composed),
/// so re-applying the full rewrite here would shift it twice.
fn refresh_profile_row(app: &App, names: &[String]) {
    let model = app.get_rows();
    let Some(index) =
        (0..model.row_count()).find(|&i| model.row_data(i).is_some_and(|r| r.attr == "wheel_profile"))
    else {
        return;
    };
    let Some(mut sr) = model.row_data(index) else { return };
    sr.choices = slint::ModelRc::new(slint::VecModel::from(bridge::profile_choice_labels(names)));
    sr.revision = sr.revision.wrapping_add(1);
    model.set_row_data(index, sr);
}

/// Push the LIGHTSYNC preview strip's state to the Slint side: the ACTIVE
/// slot's stored colors and its direction, from the same last-known values
/// the slot editor seeds from. A mirrored direction collapses the strip
/// into its played pairs (left half wins) so the preview shows what the
/// wheel plays, same rule as the slot editor. Called on every Leds reload
/// and whenever a colors/direction row update lands.
fn push_led_preview(app: &App, known_values: &Arc<Mutex<HashMap<String, Value>>>) {
    let (mut colors, direction, builtin) = {
        let kv = known_values.lock().unwrap();
        let mut colors = match kv.get("wheel_led_colors") {
            Some(Value::Rgb(cs)) => cs.clone(),
            _ => bridge::default_rgb("wheel_led_colors"),
        };
        let slot_direction = match kv.get("wheel_led_direction") {
            Some(Value::Enum(d)) => *d,
            _ => 0,
        };
        // Effects 1-4 ARE the four sweeps, so when one of them is selected
        // the preview must animate the way that effect plays rather than
        // the way the slot's own direction would. The custom slots (5-9)
        // have no sweep of their own and keep using the slot's direction.
        let effect = match kv.get("wheel_led_effect") {
            Some(Value::Int(e)) => (*e).clamp(0, u8::MAX as i32) as u8,
            _ => 0,
        };
        let direction = lightsync::effect_direction(effect).unwrap_or(slot_direction);
        // A built-in sweep renders a firmware palette the wheel never
        // reports, so the slot's colours are not what is on the strip.
        // Show a neutral strip rather than asserting the wrong ones; the
        // caption explains it.
        let builtin = lightsync::effect_direction(effect).is_some();
        if builtin {
            colors = vec![logi_wheel_core::Color { r: 0x60, g: 0x60, b: 0x60 }; colors.len()];
        }
        (colors, direction, builtin)
    };
    if lightsync::mirrored(direction) {
        lightsync::mirror_left_half(&mut colors);
    }
    app.set_lightsync_leds(bridge::rgb_leds_model(&colors));
    app.set_lightsync_direction(i32::from(direction));
    app.set_lightsync_builtin(builtin);
}

/// Read the `Category`/`Mode` out of one of the `Arc<Mutex<_>>` cells below.
/// Both are `Copy`, so the lock never needs to outlive this call.
fn get<T: Copy>(cell: &Arc<Mutex<T>>) -> T {
    *cell.lock().unwrap()
}

fn set<T>(cell: &Arc<Mutex<T>>, value: T) {
    *cell.lock().unwrap() = value;
}

/// Rebuild the sidebar (labels, plus the trailing "Setup" row) and every
/// index property (`setup-index`/`info-index`/`profiles-index`/
/// `leds-index`) from `visible`, the categories a wheel of the current
/// model actually has content for (see `bridge::visible_categories`).
///
/// This is the only place any of those properties are set, and they are
/// always set together from the same `visible` list, so the labels the
/// sidebar renders and the index mapping `select-category` is resolved
/// against (`bridge::category_at`/`index_of`) can never drift apart - the
/// bug this replaces was hiding widgets on individual pages while leaving
/// the sidebar's row list (and its indices) built from the untouched
/// `Category::ALL`.
/// Apply a freshly-resolved visible-category list (from a new
/// `Response::Info`/`NoWheel`): no-op if it matches what is already
/// showing, otherwise rebuilds the sidebar and, if `current_category` was
/// on a row the new list just dropped (e.g. the wheel was swapped for a
/// G923 while the Leds page was open), snaps it back to `Info` (always
/// visible, for every model) and updates the header/selection to match.
/// Does not itself reload the page's content for that snap-back case (this
/// runs inside the worker's response handler, which has no handle back to
/// `worker` to send a fresh `LoadCategory`); the sidebar and header are
/// correct immediately, the content area catches up on the next manual
/// category click or refresh.
fn apply_visible_categories(
    app: &App,
    visible_categories: &Arc<Mutex<Vec<Category>>>,
    current_category: &Arc<Mutex<Category>>,
    new_visible: Vec<Category>,
) {
    let mut visible = visible_categories.lock().unwrap();
    if *visible == new_visible {
        return;
    }
    *visible = new_visible;
    rebuild_sidebar(app, &visible);
    let mut cat = current_category.lock().unwrap();
    if !visible.contains(&*cat) {
        *cat = Category::Info;
        app.set_category_label(Category::Info.label().into());
    }
    app.set_selected_category(bridge::index_of(&visible, *cat));
}

fn rebuild_sidebar(app: &App, visible: &[Category]) {
    let mut labels: Vec<slint::SharedString> = bridge::category_labels_model(visible).iter().collect();
    // The trailing "Setup" row: kept out of `visible`/`category_labels_model`
    // (and its own test) since that list's contract is "one label per
    // visible device category" and Setup is not a device category.
    labels.push("Setup".into());
    app.set_category_labels(slint::ModelRc::new(slint::VecModel::from(labels)));
    app.set_setup_index(visible.len() as i32);
    // The Info category carries the live input monitor (the old Test page);
    // selecting it starts the evdev reader, leaving it stops it. Always
    // present (every model has Info content), so this is never -1.
    app.set_info_index(bridge::index_of(visible, Category::Info));
    app.set_accessory_index(bridge::index_of(visible, Category::Accessory));
    // The Profiles category is always present, for every model: it swaps in
    // the computer-side profile store (see `show-computer-profiles`), which
    // works for a wheel with no onboard slots at all, e.g. a G923, same as
    // for a DD wheel in desktop mode.
    app.set_profiles_index(bridge::index_of(visible, Category::Profiles));
    // The Leds category carries the LIGHTSYNC preview strip above its
    // composed settings list; -1 for a wheel with no LIGHTSYNC strip at
    // all, e.g. a G923, so the whole category (row, page, preview) is gone
    // rather than just the preview widget.
    app.set_leds_index(bridge::index_of(visible, Category::Leds));
}

/// Open `url` in the user's default browser via `xdg-open`, detached. Best
/// effort: a spawn failure (no `xdg-open` on a minimal system) is ignored
/// rather than taking the app down, since this is a convenience link.
fn open_in_browser(url: &str) {
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

/// The exact launch-options string the Setup page's "Copy" button copies.
// The wrapper line, from the registry that also resolves the recipe per
// game: logi-launch runs logi-ffb for the DirectInput sims itself, so the
// standalone FFB panel hands out the same line as the per-game rows.
const FFB_LAUNCH_OPTIONS: &str = logi_wheel_core::games::LAUNCH_WRAPPER;

/// The bare logi-ffb line, shown only as the by-hand alternative for
/// anyone who skips the wrapper.
const FFB_MANUAL_LAUNCH: &str = logi_wheel_core::games::LAUNCH_LOGI_FFB;

/// The SDK folder field's prefill: `$LOGITECH_TRUEFORCE_SDK_DIR` when set,
/// else `~/.local/share/logitech-trueforce/sdk` (the installer script's
/// own default). Only a starting point for the editable field; the
/// concrete outcome next to it always comes from the full resolution
/// (`sdk_status`), which checks this and every other candidate.
fn sdk_field_prefill() -> String {
    if let Some(dir) = std::env::var_os("LOGITECH_TRUEFORCE_SDK_DIR") {
        if !dir.is_empty() {
            return dir.to_string_lossy().into_owned();
        }
    }
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default();
    home.join(".local/share/logitech-trueforce/sdk").to_string_lossy().into_owned()
}

/// The SDK folder status line: resolve the directory exactly like the
/// installer does (`steam::resolve_sdk_dir`: the field while it validates,
/// then `$LOGITECH_TRUEFORCE_SDK_DIR`, the repo `sdk/` next to the
/// resolved installer, the XDG default) and report the concrete outcome:
/// the resolved path (shown green, and passed explicitly to installs so
/// status and install can never diverge), or a red not-found line saying
/// where the DLLs come from.
fn sdk_status(field: &str, installer: Option<&std::path::Path>) -> (Option<std::path::PathBuf>, String) {
    match logi_wheel_core::steam::resolve_sdk_dir(field, installer) {
        Some(dir) => {
            let message = format!("TrueForce files: found at {}", dir.display());
            (Some(dir), message)
        }
        None => (
            None,
            "TrueForce files: not found - copy them from a Windows G HUB install; see the README".to_string(),
        ),
    }
}

/// The scanned discovered-games cache, shared between the launcher scan
/// (which writes it) and the per-game "Your games" list rebuilds (which
/// read it with a fresh tf-sim.conf). Caching the scan means a
/// simulated-TrueForce toggle can refresh the list instantly without
/// re-walking slow Steam/Lutris/Heroic libraries.
type GamesCache = Arc<Mutex<Vec<logi_wheel_core::launchers::DiscoveredGame>>>;

/// The `PROTON_ENABLE_HIDRAW` value `logi-launch` would set for a wheel
/// with `caps`, resolved over the wheels attached right now
/// (`games::hidraw_scope_for`). Threaded into every "Your games" rebuild so
/// each row's plan sentence shows the scoped `0xVID/0xPID` form the wrapper
/// really sets, not the bare `1` it exists to avoid.
fn hidraw_scope(caps: logi_wheel_core::games::WheelCaps) -> Option<String> {
    logi_wheel_core::games::hidraw_scope_for(&logi_wheel_core::Device::discover_all(), caps)
}

/// The managed wheel's capabilities, as reported by the worker with the
/// wheel list. Shared because the Setup page's advice is rebuilt from
/// several places (first scan, config edits, wheel switch) and every one
/// of them has to describe the same wheel the picker is on.
type CapsCell = Arc<Mutex<logi_wheel_core::games::WheelCaps>>;

/// Rebuild the "Your games" model from the cached launcher scan plus a
/// fresh tf-sim.conf, and push it into `setup-games`. Called on the UI
/// thread after every per-game simulated-TrueForce edit so both titles
/// sharing a daemon id show the new value at once.
/// What the attached wheel can do, for resolving each game's setup recipe.
///
/// Resolved fresh on every games rebuild rather than cached, so plugging a
/// different wheel in and hitting Rescan re-answers the question. With no
/// wheel found the general case is described (see
/// [`games::WheelCaps::assumed`]) rather than a specific owner advised.
fn refresh_games(app: &App, cache: &GamesCache, caps: &CapsCell) {
    let cfg = logi_wheel_core::tfsim::Config::load();
    let games = cache.lock().unwrap();
    // The managed wheel's own capabilities, never a fresh discovery: this
    // used to call Device::discover(), which returns whichever wheel
    // enumerated first, so on a two-wheel rig the direct-drive owner was
    // shown the G923's advice for every SDK title.
    let caps = *caps.lock().unwrap();
    let rev_leds = logi_wheel_core::launch::rev_leds();
    let proxy_master = logi_wheel_core::helpers::proxy_master_path();
    let items = bridge::setup_games(
        &games,
        &cfg,
        caps,
        hidraw_scope(caps).as_deref(),
        rev_leds,
        proxy_master.as_deref(),
    );
    app.set_setup_games_summary(bridge::games_summary(&items).into());
    app.set_setup_games(slint::ModelRc::new(slint::VecModel::from(items)));
    app.set_addable_games(slint::ModelRc::new(slint::VecModel::from(bridge::addable_games(&games))));
    app.set_setup_rev_leds(rev_leds_index(rev_leds));
    // A rebuild follows every tf-sim.conf edit, so the section's
    // unrecognised-line warning stays a fact about the current file.
    app.set_setup_tf_conf_warning(
        logi_wheel_core::tfsim::conf_warning(&logi_wheel_core::tfsim::default_path())
            .unwrap_or_default()
            .into(),
    );
}

/// The Slint index of a rev-light mode (into `games::RevLeds::ALL`, the
/// order the choices model is built in).
fn rev_leds_index(mode: logi_wheel_core::games::RevLeds) -> i32 {
    logi_wheel_core::games::RevLeds::ALL.iter().position(|m| *m == mode).unwrap_or(0) as i32
}

/// Rescan the installed games across every launcher off the UI thread (the
/// Steam/Lutris/Heroic libraries can live on slow external drives), match
/// each against the compatibility registry (`bridge::setup_games`), and
/// push the result into `setup-games` via `slint::invoke_from_event_loop`,
/// the same worker-thread-to-UI pattern `Worker::spawn`'s response closure
/// uses. The raw scan is stored in `cache` so later per-game edits can
/// rebuild the list without re-walking every launcher. Runs at startup, on
/// the Rescan button, and after every install/remove so the per-row status
/// reflects what just happened.
fn scan_games(app_weak: slint::Weak<App>, cache: GamesCache, caps: CapsCell) {
    std::thread::spawn(move || {
        let games = match std::env::var_os("HOME") {
            Some(home) => logi_wheel_core::launchers::discover(std::path::Path::new(&home)),
            None => Vec::new(),
        };
        let cfg = logi_wheel_core::tfsim::Config::load();
        *cache.lock().unwrap() = games.clone();
        // Resolved off the UI thread with the scan: the rev-light mode is
        // a config read and the proxy master a filesystem probe.
        let rev_leds = logi_wheel_core::launch::rev_leds();
        let proxy_master = logi_wheel_core::helpers::proxy_master_path();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(app) = app_weak.upgrade() else { return };
            let caps = *caps.lock().unwrap();
            let items = bridge::setup_games(
                &games,
                &cfg,
                caps,
                hidraw_scope(caps).as_deref(),
                rev_leds,
                proxy_master.as_deref(),
            );
            app.set_setup_rev_leds(rev_leds_index(rev_leds));
            app.set_setup_games_summary(bridge::games_summary(&items).into());
            app.set_setup_games(slint::ModelRc::new(slint::VecModel::from(items)));
            app.set_addable_games(slint::ModelRc::new(slint::VecModel::from(bridge::addable_games(&games))));
            app.set_setup_games_scanned(true);
        });
    });
}

/// Resolve the SDK directory from `sdk_dir`'s current text (the exact
/// resolution the status line reports) and run the shim installer for
/// `prefix` off the UI thread via `run_shim_command`. Shared by the
/// per-game "Install TrueForce" button and the "Add a game" dialog's
/// confirm button, so a manually added game installs exactly the same way
/// a recognised one does. An empty `prefix` (a game with no wine prefix
/// yet, e.g. installed but never launched) is refused defensively: the
/// Setup row's Install button is already hidden for that case
/// (`setup.slint`), but this guard keeps a stray call from feeding the
/// installer a bare `--prefix ""`, which it rejects.
fn install_shim_for(
    app_weak: slint::Weak<App>,
    prefix: String,
    sdk_dir: &Arc<Mutex<String>>,
    installer_path: &Option<std::path::PathBuf>,
    shim_binary: &Option<String>,
    games_cache: &GamesCache,
    caps: &CapsCell,
) {
    let Some(app) = app_weak.upgrade() else { return };
    if prefix.is_empty() {
        app.set_setup_shim_output(
            "This game has no wine prefix yet. Launch it once under Proton, then install."
                .into(),
        );
        return;
    }
    app.set_setup_shim_output("Running...".into());
    app.set_setup_shim_running(true);
    let dir = sdk_dir.lock().unwrap().clone();
    let resolved = logi_wheel_core::steam::resolve_sdk_dir(&dir, installer_path.as_deref());
    let args = logi_wheel_core::steam::shim_install_args(&prefix, resolved.as_deref());
    run_shim_command(app_weak, shim_binary.clone(), args, games_cache.clone(), caps.clone());
}

/// How a finished helper process is reported in the Setup page's output
/// panel: one sentence when it worked, the raw output when it did not.
///
/// Removing TrueForce from a game used to put
/// `uninstalled /home/…/compatdata/1881200/pfx` and
/// `[exit status: exit status: 0]` into the panel where that game's row had
/// been. Both halves were wrong. A success is not something to report in
/// the tool's own words, and `ExitStatus` already Displays as
/// "exit status: 0", so wrapping it in another label produced the stutter.
///
/// A FAILURE keeps the full output, because there the process's own words
/// are the only diagnostic there is.
fn command_result(out: &std::process::Output, ok: &str) -> String {
    if out.status.success() {
        return ok.to_string();
    }
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    let text = text.trim().to_string();
    if text.is_empty() {
        // Nothing said, so the status is all there is to go on.
        format!("Failed: {}.", out.status)
    } else {
        format!("{text}\n\n{}", out.status)
    }
}

/// Run the TrueForce SDK shim installer with `args` (a per-game install,
/// `--prefix <pfx>` plus `--sdk-dir <dir>` when the folder validates, or
/// an `--uninstall-prefix <pfx>` remove) off the UI thread, then push its combined stdout+stderr plus
/// exit status back to `setup-shim-output` (and clear
/// `setup-shim-running`) via `slint::invoke_from_event_loop`, followed by
/// a games rescan so the row's shim status updates. `binary` is `None`
/// when `helpers::installer_path` found nothing at startup (neither on
/// `PATH` nor in a checkout above the executable); that is reported
/// immediately, without spawning anything (the installer is never
/// re-resolved mid-run, so a binary installed after startup needs an app
/// restart to be picked up, same as the status line next to the buttons).
fn run_shim_command(
    app_weak: slint::Weak<App>,
    binary: Option<String>,
    args: Vec<String>,
    cache: GamesCache,
    caps: CapsCell,
) {
    let Some(bin) = binary else {
        let _ = slint::invoke_from_event_loop(move || {
            let Some(app) = app_weak.upgrade() else { return };
            app.set_setup_shim_output("Installer not found (PATH or the repo's tools/ directory).".into());
            app.set_setup_shim_running(false);
        });
        return;
    };
    // What to say when it works. The installer's own stdout is a path and
    // a status line written for a terminal, which is not what belongs in a
    // panel under the game's row.
    let done = if args.iter().any(|a| a == "--uninstall-prefix") {
        "TrueForce files removed from this game."
    } else {
        "TrueForce shim installed."
    };
    std::thread::spawn(move || {
        let text = match std::process::Command::new(&bin).args(&args).output() {
            Ok(out) => command_result(&out, done),
            Err(e) => format!("Failed to run {bin}: {e}"),
        };
        let rescan_weak = app_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(app) = app_weak.upgrade() else { return };
            app.set_setup_shim_output(text.into());
            app.set_setup_shim_running(false);
        });
        scan_games(rescan_weak, cache, caps);
    });
}

/// Send SIGTERM to `pid`: the clean stop for both the logi-tf-sim daemon
/// and a running `--sweep` (its handler sends the wheel stop packets on
/// the way out, which a hard kill would skip).
fn send_sigterm(pid: i32) {
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
}

/// Re-probe whether the logi-tf-sim daemon is running (a /proc comm scan)
/// off the UI thread, pushing the outcome into `setup-tf-running`.
/// `expect_running` is the state a just-issued Start/Stop is settling
/// towards: the probe polls (up to ~1.5 s) until the scan agrees, so a
/// daemon that takes a moment to appear or to handle its SIGTERM does not
/// leave a stale status behind; `None` probes once, immediately.
fn refresh_tf_daemon(app_weak: slint::Weak<App>, expect_running: Option<bool>) {
    std::thread::spawn(move || {
        let mut running = logi_wheel_core::tfsim::daemon_pid().is_some();
        if let Some(expected) = expect_running {
            for _ in 0..10 {
                if running == expected {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(150));
                running = logi_wheel_core::tfsim::daemon_pid().is_some();
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(app) = app_weak.upgrade() {
                app.set_setup_tf_running(running);
            }
        });
    });
}

/// Surface a tf-sim.conf write failure in the Simulated TrueForce panel's
/// output area (successes stay quiet; the controls already show the value).
fn report_tf_write(app: &App, result: Result<(), logi_wheel_core::Error>) {
    if let Err(e) = result {
        app.set_setup_tf_output(format!("tf-sim.conf: {e}").into());
    }
}

/// Run `logi-tf-sim --sweep` (about 6 s of real haptics; only ever fired
/// from the consent dialog) off the UI thread. The child's pid is parked
/// in `pid_cell` so the Stop button can SIGTERM it early; either way the
/// wait completes here, which pushes the combined output + exit status
/// into `setup-tf-output` and resets the run state exactly once, same
/// single-cleanup-site discipline as the Test page's simulations.
fn run_tf_sweep(
    app_weak: slint::Weak<App>,
    binary: String,
    pid_cell: Arc<Mutex<Option<i32>>>,
) {
    std::thread::spawn(move || {
        let spawned = std::process::Command::new(&binary)
            .arg("--sweep")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn();
        let text = match spawned {
            Ok(child) => {
                *pid_cell.lock().unwrap() = Some(child.id() as i32);
                let waited = child.wait_with_output();
                *pid_cell.lock().unwrap() = None;
                match waited {
                    // The sweep's stdout IS the result here, unlike the
                    // installer's, so it is kept whether it succeeded or
                    // not. Only the doubled status label is dropped.
                    Ok(out) => {
                        let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
                        combined.push_str(&String::from_utf8_lossy(&out.stderr));
                        if !out.status.success() {
                            combined.push_str(&format!("\n{}", out.status));
                        }
                        combined
                    }
                    Err(e) => format!("Failed to wait for {binary}: {e}"),
                }
            }
            Err(e) => format!("Failed to run {binary}: {e}"),
        };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(app) = app_weak.upgrade() else { return };
            app.set_setup_tf_output(text.into());
            app.set_setup_tf_sweep_running(false);
        });
    });
}

/// The Info page's Driver row: the loaded module's version stamp, or the
/// explicit not-loaded marker (`logi_wheel_core::driver` reads the sysfs
/// file; absent means no module).
fn driver_version_text() -> String {
    logi_wheel_core::driver::module_version()
        .unwrap_or_else(|| "(module not loaded)".to_string())
}

/// Dev-only render aid: `LOGI_WHEEL_TEST_OVERLAYS=<degrees>` forces every
/// callout overlay visible and the wheel image to that steering angle, so
/// the overlay positions and the rotation can be screenshot-verified
/// against the layout PNG without pressing 19 physical buttons. Inert
/// unless the variable is set; read once. The pre-rename
/// `LOGI_DD_TEST_OVERLAYS` still works as a deprecated alias (the new name
/// wins if both are set); see [`overlay_debug_from`].
fn overlay_debug() -> Option<f32> {
    static FLAG: std::sync::OnceLock<Option<f32>> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| {
        overlay_debug_from(
            std::env::var("LOGI_WHEEL_TEST_OVERLAYS").ok(),
            std::env::var("LOGI_DD_TEST_OVERLAYS").ok(),
        )
    })
}

/// Pure parsing core of [`overlay_debug`], taking the two variables' raw
/// values directly so the new-name/old-alias/both-set precedence is testable
/// without touching the real environment or the `OnceLock` cache.
fn overlay_debug_from(new: Option<String>, old: Option<String>) -> Option<f32> {
    new.or(old).map(|v| v.trim().parse().unwrap_or(0.0))
}

/// Push one reader-thread [`testio::Snapshot`] into the Test page's
/// properties. Runs on the UI thread (the reader's callback hops here via
/// `slint::invoke_from_event_loop` first). Degrees are derived from the
/// raw 0..65535 steering axis and the `test-range` property the monitor
/// start seeded from `wheel_range`. `model` is the same model
/// `start_test_monitor` resolved when it opened the reader (`snap.buttons`
/// is parallel to `evtest::button_codes_for_model(model)`, not always
/// `WHEEL_BUTTONS`): RS50/G PRO get their captured diagram labels, a G923
/// gets its own live-captured `evtest::G923_BUTTONS` labels (see
/// `evtest::button_label_for_model`), never the RS50's labels for a
/// button it does not have (e.g. a G923 has no left encoder at all, but
/// its own 0x2c8 - the RS50's "L Encoder CW" - is a real, different
/// button on it: the G923's PS button).
fn apply_test_snapshot(app: &App, snap: &testio::Snapshot, model: WheelModel, wheel_name: &str) {
    let range = app.get_test_range().max(1) as u32;
    let debug = overlay_debug();
    let deg = debug
        .unwrap_or_else(|| evtest::steering_degrees(snap.steering_raw, 0, evtest::AXIS_MAX, range));
    app.set_test_degrees(deg);
    app.set_test_degrees_text(format!("{deg:+.1} deg").into());
    app.set_test_hat(evtest::hat_label(snap.hat.0, snap.hat.1).into());
    // By name, not just model: the two G923 editions have different
    // buttons, so an Xbox wheel was being shown a PlayStation wheel's
    // Square, Circle and Triangle (issue #68).
    let codes = evtest::button_codes_for_name(model, wheel_name);
    let buttons: Vec<TestButton> = codes
        .iter()
        .zip(&snap.buttons)
        .map(|(code, pressed)| TestButton {
            code: i32::from(*code),
            label: evtest::button_label_for_name(model, wheel_name, *code)
                .unwrap_or_else(|| format!("BTN {code}"))
                .into(),
            pressed: *pressed,
        })
        .collect();
    app.set_test_buttons(slint::ModelRc::new(slint::VecModel::from(buttons)));
    // The layout image's callout tints: a box lights while any of its
    // buttons is held (`snap.buttons` is parallel to `codes`), the D-pad
    // box while the hat is off center. Only meaningful over the RS50
    // diagram photo, which `info_page.slint` only ever draws for
    // `wheel-kind == 0` (RS50/`Unknown`); computed unconditionally here
    // regardless, since it is cheap and harmless for a model that never
    // renders it.
    let held = |code: u16| {
        codes.iter().position(|c| *c == code).is_some_and(|i| snap.buttons.get(i).copied().unwrap_or(false))
    };
    let callouts: Vec<TestCallout> = evtest::CALLOUT_BOXES
        .iter()
        .map(|b| TestCallout {
            cx: b.cx,
            cy: b.cy,
            w: b.w,
            h: b.h,
            pressed: debug.is_some() || evtest::callout_lit(b, snap.hat, held),
        })
        .collect();
    app.set_test_callouts(slint::ModelRc::new(slint::VecModel::from(callouts)));
    let axes: Vec<TestAxis> = [("Throttle", 0), ("Brake", 1), ("Clutch", 2), ("Handbrake", 3)]
        .iter()
        .map(|(label, i)| TestAxis { label: (*label).into(), value: snap.axes[*i] })
        .collect();
    app.set_test_axes(slint::ModelRc::new(slint::VecModel::from(axes)));
    app.set_test_gear(snap.gear);
    app.set_test_gear_name(evtest::gear_name(snap.gear).into());
    app.set_test_adapter_gear(snap.adapter_gear);
    app.set_test_adapter_gear_name(evtest::gear_name(snap.adapter_gear).into());
    app.set_test_shifter_connected(snap.shifter_connected);
    app.set_test_shifter_mode(snap.shifter_mode.as_str().into());
    app.set_test_seq_shift_up(snap.seq_shift_up);
    app.set_test_seq_shift_down(snap.seq_shift_down);
    app.set_test_rs_mode(snap.rs_mode.as_str().into());
    app.set_test_digital_handbrake(snap.digital_handbrake);
    app.set_test_handbrake_value(snap.axes[3]);
    app.set_test_handbrake_connected(snap.handbrake_connected);
    app.set_test_adapter_connected(snap.adapter_connected);
}

fn set_accessory_curve(app: &App, sensitivity: u8) {
    let curve = logi_wheel_core::standalone_rs::sensitivity_curve(sensitivity);
    let mut path = String::new();
    for (i, y) in curve.iter().enumerate() {
        let x = i as f64 / 63.0;
        let y = 1.0 - f64::from(*y) / 65535.0;
        use std::fmt::Write;
        let _ = write!(path, "{} {x:.5} {y:.5} ", if i == 0 { "M" } else { "L" });
    }
    app.set_accessory_curve_path(path.into());
    app.set_accessory_sensitivity(i32::from(sensitivity));
    let raw = app.get_accessory_handbrake_value().clamp(0, 65535) as u16;
    app.set_accessory_predicted_output(i32::from(
        logi_wheel_core::standalone_rs::preview_output(sensitivity, raw),
    ));
}

fn apply_accessory_snapshot(app: &App, snap: &testio::Snapshot) {
    let mode = snap.rs_mode.as_str();
    // The preview follows the physical switch continuously. Keep the
    // read-only mode row in the settings card in step with it too, including
    // when the first Rows response arrives after the first live snapshot.
    let rows = app.get_rows();
    if let Some(index) = (0..rows.row_count()).find(|&i| {
        rows.row_data(i).is_some_and(|row| row.attr == "rs_accessory_mode")
    }) {
        if let Some(mut row) = rows.row_data(index) {
            if row.text_value != mode {
                row.text_value = mode.into();
                row.revision = row.revision.wrapping_add(1);
                rows.set_row_data(index, row);
            }
        }
    }
    app.set_accessory_connected(snap.handbrake_connected);
    app.set_accessory_mode(mode.into());
    app.set_accessory_shift_up(snap.seq_shift_up);
    app.set_accessory_shift_down(snap.seq_shift_down);
    app.set_accessory_digital_handbrake(snap.digital_handbrake);
    let raw = snap.axes[3].clamp(0, 65535);
    app.set_accessory_handbrake_value(raw);
    let sensitivity = app.get_accessory_sensitivity().clamp(1, 100) as u8;
    app.set_accessory_predicted_output(i32::from(
        logi_wheel_core::standalone_rs::preview_output(sensitivity, raw as u16),
    ));
}

fn stop_accessory_monitor(reader_cell: &Arc<Mutex<Option<testio::AccessoryReader>>>) {
    if let Some(reader) = reader_cell.lock().unwrap().take() {
        reader.stop();
    }
}

fn start_accessory_monitor(
    app_weak: slint::Weak<App>,
    reader_cell: Arc<Mutex<Option<testio::AccessoryReader>>>,
) {
    stop_accessory_monitor(&reader_cell);
    let reader = testio::AccessoryReader::start(move |snapshot| {
        let app_weak = app_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(app) = app_weak.upgrade() {
                if app.get_selected_category() == app.get_accessory_index() {
                    apply_accessory_snapshot(&app, &snapshot);
                }
            }
        });
    });
    *reader_cell.lock().unwrap() = Some(reader);
}

/// Stop (and join) the Test page's reader thread, if one is running.
/// Cheap when none is: just a mutex lock. Called when navigating off the
/// Test page, before every re-discovery, and at app exit.
fn stop_test_monitor(reader_cell: &Arc<Mutex<Option<testio::Reader>>>) {
    if let Some(reader) = reader_cell.lock().unwrap().take() {
        reader.stop();
    }
}

/// (Re-)discover the wheel's evdev node and start the reader thread for
/// the Test page. Discovery and the one-off `wheel_range` read run off
/// the UI thread (same pattern as `scan_games`); the result lands back
/// via `slint::invoke_from_event_loop`, which also stores the running
/// reader in `reader_cell`, the found device in `device_cell` (what the
/// sim buttons play against) and the model in `model_cell` (what a sim
/// run resolves its steps' directions against - see `fftest::resolve_
/// direction`). Called at page-open and on Rescan.
fn start_test_monitor(
    app_weak: slint::Weak<App>,
    reader_cell: Arc<Mutex<Option<testio::Reader>>>,
    device_cell: Arc<Mutex<Option<evtest::WheelInput>>>,
    model_cell: Arc<Mutex<WheelModel>>,
    // The USB device of the wheel currently selected, so the live input
    // monitor follows the picker. Without it the monitor showed whichever
    // wheel enumerated first: selecting the RS50 while turning the G923
    // animated the RS50's picture.
    usb_cell: Arc<Mutex<Option<std::path::PathBuf>>>,
) {
    stop_test_monitor(&reader_cell);
    std::thread::spawn(move || {
        let usb = usb_cell.lock().unwrap().clone();
        let found = evtest::discover_wheel_input_under(usb.as_deref());
        // The configured rotation range, and the wheel's model (which
        // button code list/labels to use, see `evtest::button_codes_for_
        // model`), read once through the same sysfs plumbing the settings
        // pages use; range 900 and model `Unknown` (the DD-wheel-shaped
        // default) when discovery fails. A DD wheel keeps range at
        // `wheel_range`; the G923's classic engine has no `wheel_` prefix
        // at all, so read whichever of the two this device's own registry
        // actually has.
        let selected_device = {
            let all = logi_wheel_core::Device::discover_all();
            if let Some(ref usb_path) = usb {
                all.into_iter().find(|d| {
                    d.sysfs_key()
                        .as_deref()
                        .and_then(logi_wheel_core::device::usb_device_dir)
                        .as_ref()
                        == Some(usb_path)
                })
            } else {
                all.into_iter().next()
            }
        };
        let (model, range, sysfs_dir) = match selected_device {
            Some(ref d) => {
                let attr = if d.available("wheel_range") { "wheel_range" } else { "range" };
                let range = match d.read(attr).ok() {
                    Some(Value::Int(n)) => u32::try_from(n).unwrap_or(900),
                    _ => 900,
                };
                (d.model(), range, d.sysfs_key())
            }
            None => (WheelModel::default(), 900, None),
        };
        *model_cell.lock().unwrap() = model;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(app) = app_weak.upgrade() else { return };
            app.set_test_scanned(true);
            app.set_test_range(range as i32);
            app.set_test_sim_error("".into());
            let Some(wheel) = found else {
                *device_cell.lock().unwrap() = None;
                app.set_test_available(false);
                app.set_test_device_name("".into());
                return;
            };
            app.set_test_device_name(wheel.name.as_str().into());
            // Fall back to the input node's own name when the wheel has not
            // been identified by product id, which needs a bound driver and
            // its sysfs directory. Only fills an unknown: `Response::Info`
            // is authoritative and overwrites this whenever it arrives, in
            // either order.
            if app.get_test_wheel_kind() == bridge::WHEEL_IMAGE_UNKNOWN {
                let named = logi_wheel_core::device::model_from_name(&wheel.name);
                app.set_test_wheel_kind(bridge::wheel_image_index(named));
            }
            let snap_weak = app.as_weak();
            let gone_weak = app.as_weak();
            // Moved into the snapshot closure, which needs it to pick the
            // right edition's button names.
            let wheel_name = wheel.name.clone();
            match testio::Reader::start(
                &wheel.event_path,
                model,
                sysfs_dir,
                evtest::button_codes_for_name(model, &wheel.name),
                // The wheel's own pedal layout, from the name its input
                // node reports (issue #68).
                evtest::pedal_axes_for_name(model, &wheel.name),
                move |snap| {
                    // Reader thread -> UI thread, at most ~30 Hz (the
                    // reader throttles before calling this).
                    let weak = snap_weak.clone();
                    let name = wheel_name.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = weak.upgrade() {
                            apply_test_snapshot(&app, &snap, model, &name);
                        }
                    });
                },
                move || {
                    // The wheel disappeared mid-session: back to the
                    // empty state (the dead reader handle is reaped by
                    // the next start/stop).
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = gone_weak.upgrade() {
                            app.set_test_available(false);
                            app.set_test_device_name("".into());
                        }
                    });
                },
            ) {
                Ok(reader) => {
                    *reader_cell.lock().unwrap() = Some(reader);
                    *device_cell.lock().unwrap() = Some(wheel);
                    app.set_test_available(true);
                }
                Err(e) => {
                    // Found but not openable (most likely permissions):
                    // stay in the empty state with the reason shown.
                    *device_cell.lock().unwrap() = None;
                    app.set_test_available(false);
                    app.set_test_sim_error(
                        format!("Cannot open {}: {e} (read access to /dev/input is required)", wheel.event_path)
                            .into(),
                    );
                }
            }
        });
    });
}

/// The playing simulation's cancel flag, `None` while no sim runs. The
/// Stop button sets the flag through this cell; the runner thread (which
/// holds its own clone) wakes within its poll tick, stops + erases the
/// effect through its single cleanup site, then clears the cell.
type SimCancelCell = Arc<Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>>;

/// Render `progress` (one `fftest::StepState` per row of `steps`, in
/// order) as the `TestPlanRow` list the Info page's `sim-plan` binds to.
/// The one place both the initial "every row pending" plan and every
/// later update funnel through, so the rendered rows and the shared
/// `fftest::SequenceProgress` state machine can never drift apart.
fn plan_rows(steps: &'static [fftest::SimStep], progress: &fftest::SequenceProgress) -> slint::ModelRc<TestPlanRow> {
    let rows: Vec<TestPlanRow> = steps
        .iter()
        .zip(progress.states.iter())
        .map(|(step, state)| {
            let code = match state {
                fftest::StepState::Pending => 0,
                fftest::StepState::Countdown(_) => 1,
                fftest::StepState::Playing => 2,
                fftest::StepState::Done => 3,
                fftest::StepState::Skipped => 4,
            };
            TestPlanRow {
                label: step.label.into(),
                duration_text: format!("{:.1}s", f32::from(step.duration_ms) / 1000.0).into(),
                status_text: state.status_text().into(),
                state: code,
            }
        })
        .collect();
    slint::ModelRc::new(slint::VecModel::from(rows))
}

/// Run one confirmed test sequence against the discovered wheel, off the
/// UI thread. The full plan (every row pending) is pushed into
/// `test-sim-plan` synchronously, before the thread even opens the
/// device - see `plan_rows` - so the whole plan is visible the instant
/// the sequence is confirmed; the thread then folds every step event
/// into the same shared `fftest::SequenceProgress` and re-renders the
/// plan on each one, and posts the final summary (and any error) back
/// into the Test page's properties once it ends. `model` resolves each
/// step's logical direction to the raw value its engine expects (see
/// `fftest::resolve_direction`). A missing device is a silent no-op: the
/// buttons are disabled without a wheel, so this only races an unplug.
fn run_test_sim(
    app_weak: slint::Weak<App>,
    device_cell: &Arc<Mutex<Option<evtest::WheelInput>>>,
    model: WheelModel,
    cancel_cell: &SimCancelCell,
    kind: testio::SimKind,
) {
    let Some(app) = app_weak.upgrade() else { return };
    let Some(wheel) = device_cell.lock().unwrap().clone() else { return };
    if app.get_test_sim_running() {
        return;
    }
    app.set_test_sim_running(true);
    app.set_test_sim_error("".into());
    app.set_test_sim_status(format!("{}: starting...", kind.label()).into());
    let steps = kind.steps();
    let progress = Arc::new(Mutex::new(fftest::SequenceProgress::new(steps)));
    app.set_test_sim_plan(plan_rows(steps, &progress.lock().unwrap()));

    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    *cancel_cell.lock().unwrap() = Some(cancel.clone());
    let cancel_cell = cancel_cell.clone();
    let weak = app.as_weak();
    let step_weak = app.as_weak();
    let progress_for_thread = progress.clone();
    std::thread::spawn(move || {
        // Every event updates the same shared SequenceProgress on this
        // background thread; only that plain (Send) snapshot crosses the
        // hop to the UI thread, where `plan_rows` builds the actual
        // Slint model - a `ModelRc` is `Rc`-backed and cannot itself
        // cross threads, unlike the state it is built from.
        let on_event = move |ev: SequenceEvent| {
            let progress = {
                let mut p = progress_for_thread.lock().unwrap();
                p.apply(&ev);
                p.clone()
            };
            let step_weak = step_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = step_weak.upgrade() {
                    app.set_test_sim_plan(plan_rows(steps, &progress));
                }
            });
        };
        // Completion and cancellation both come back through here (the
        // cancel flag only shortens the wait inside run_test_sequence,
        // which cleans up on every path), so the UI state resets exactly
        // once.
        let outcome = testio::run_test_sequence(&wheel.event_path, steps, model, &cancel, on_event);
        *cancel_cell.lock().unwrap() = None;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(app) = weak.upgrade() else { return };
            app.set_test_sim_running(false);
            let summary = format!("{} {}", kind.label(), outcome.summary());
            if matches!(outcome.end, SequenceEnd::Failed(_)) {
                app.set_test_sim_error(summary.into());
            } else {
                app.set_test_sim_status(summary.into());
            }
        });
    });
}

/// Run the checks and push the result into the no-wheel banner.
///
/// Called whenever the app learns it has no wheel, so the banner explains
/// the current state rather than whatever was true at startup.
fn push_diagnosis(app: &App) {
    use logi_wheel_core::diagnose;
    let findings = diagnose::diagnose();
    let all: Vec<slint::SharedString> = findings
        .iter()
        .map(|f| {
            let tag = match f.severity {
                diagnose::Severity::Blocking => "needs fixing",
                diagnose::Severity::Warning => "worth fixing",
                diagnose::Severity::Ok => "ok",
            };
            slint::SharedString::from(format!("[{tag}] {}", f.title))
        })
        .collect();
    app.set_diag_all(slint::ModelRc::new(slint::VecModel::from(all)));

    match diagnose::first_problem(&findings) {
        Some(problem) => {
            app.set_diag_title(problem.title.as_str().into());
            app.set_diag_detail(problem.detail.as_str().into());
            match &problem.fix {
                Some(fix) => {
                    app.set_diag_command(diagnose::copyable(fix).into());
                    // Running it for the user is only offered when it can
                    // actually be done: pkexec has to exist to ask for the
                    // password. Copying always works.
                    app.set_diag_can_run(fix.needs_root && which("pkexec").is_some());
                }
                None => {
                    app.set_diag_command("".into());
                    app.set_diag_can_run(false);
                }
            }
        }
        None => {
            // Every check passed but there is still no wheel: say that
            // rather than inventing a cause.
            app.set_diag_title("Everything checks out, but no wheel is responding".into());
            app.set_diag_detail(
                "The driver is running and your wheel is claimed, yet it is not \
                 answering. Unplug it, wait a moment, and plug it back in."
                    .into(),
            );
            app.set_diag_command("".into());
            app.set_diag_can_run(false);
        }
    }
}

/// Where `name` is on PATH, if anywhere.
fn which(name: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    })
}

fn main() -> Result<(), slint::PlatformError> {
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("{}", logi_wheel_core::version::banner("logi-wheel-gui"));
        return Ok(());
    }

    let app = App::new()?;

    // Between App::new() and run(), and not before: the id must be set
    // before the window is SHOWN, but the call needs a Slint platform to
    // already be initialised, which App::new() is what does. Setting it any
    // earlier fails with "no Slint platform was initialized" and the icon
    // silently stays generic.
    //
    // The id must equal the basename of the installed desktop entry
    // (`logi-wheel-gui.desktop`), because that is how a Wayland compositor
    // ties a window to its entry and therefore to its icon. The desktop
    // file's `StartupWMClass` covers only the X11 side of the same problem.
    if let Err(e) = slint::set_xdg_app_id("logi-wheel-gui") {
        eprintln!("logi-wheel-gui: could not set the app id ({e}); the taskbar icon may fall back to a generic one");
    }
    // Which categories the connected wheel has content for: starts at
    // every category (`WheelModel::default()` is `Unknown`, treated as a
    // DD wheel, the same fallback used everywhere else) until the first
    // `Response::Info` reports the wheel's real model and narrows it down
    // (a G923 has no Leds content; see `bridge::visible_categories`). The
    // sidebar's labels and its index
    // mapping (`bridge::category_at`/`index_of`) are always built from
    // this same list, via `rebuild_sidebar`, so the two can never disagree
    // about which row is at which index.
    let visible_categories: Arc<Mutex<Vec<Category>>> =
        Arc::new(Mutex::new(bridge::visible_categories(WheelModel::default(), logi_wheel_core::standalone_rs::find_node().is_some())));
    rebuild_sidebar(&app, &visible_categories.lock().unwrap());
    app.set_project_url(logi_wheel_core::PROJECT_URL.into());
    app.on_open_url(|url| open_in_browser(&url));
    // The Info identity block's software rows: this front-end's own
    // version, and the loaded kernel module's stamp (re-read whenever the
    // Info rows load, so a module reload shows up on the next visit).
    app.set_info_app_version(logi_wheel_core::version::banner("logi-wheel-gui").into());
    app.set_info_driver_version(driver_version_text().into());

    // Setup page: helper presence, resolved once at startup: `PATH` first,
    // then the repo-checkout fallbacks (`logi-ffb` next to this executable,
    // the installer in a `tools/` directory above it); see
    // `logi_wheel_core::helpers`. The status lines show the resolved path.
    let ffb_binary = logi_wheel_core::helpers::ffb_path();
    app.set_setup_ffb_found(ffb_binary.is_some());
    app.set_setup_ffb_path(
        ffb_binary.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default().into(),
    );
    // The launch wrapper itself: every launch line this page hands out is
    // `logi-launch %command%`, so the games area leads with whether that
    // wrapper is actually there to run.
    let launch_binary = logi_wheel_core::helpers::launch_path();
    app.set_setup_launch_found(launch_binary.is_some());
    app.set_setup_launch_path(
        launch_binary.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default().into(),
    );
    // The installer's resolved path is kept both ways: the string feeds the
    // status line and the shim runs, the `PathBuf` anchors the SDK
    // resolution's repo-`sdk/` candidate (see `sdk_status`).
    let installer_path: Option<std::path::PathBuf> = logi_wheel_core::helpers::installer_path();
    let shim_binary = installer_path.as_ref().map(|p| p.to_string_lossy().into_owned());
    app.set_setup_shim_found(shim_binary.is_some());
    app.set_setup_shim_path(shim_binary.clone().unwrap_or_default().into());
    // Setup page: the SDK folder field's prefill + resolved status, and the
    // installed-games scan (off the UI thread). The field text lives in a
    // shared cell so every per-game install run re-resolves from the
    // freshest value.
    let sdk_dir = Arc::new(Mutex::new(sdk_field_prefill()));
    {
        let dir = sdk_dir.lock().unwrap().clone();
        let (resolved, message) = sdk_status(&dir, installer_path.as_deref());
        app.set_setup_ffb_launch_options(FFB_LAUNCH_OPTIONS.into());
        app.set_setup_ffb_manual_launch(FFB_MANUAL_LAUNCH.into());
        app.set_setup_sdk_dir(dir.into());
        app.set_setup_sdk_valid(resolved.is_some());
        app.set_setup_sdk_status(message.into());
    }
    // The installed-games scan cache, shared by the launcher scan and every
    // per-game "Your games" rebuild (see `GamesCache`).
    let games_cache: GamesCache = Arc::new(Mutex::new(Vec::new()));
    // Starts at the general case; the worker replaces it with the managed
    // wheel's real capabilities as soon as it announces the wheel list.
    let wheel_caps_cell: CapsCell =
        Arc::new(Mutex::new(logi_wheel_core::games::WheelCaps::assumed()));
    scan_games(app.as_weak(), games_cache.clone(), wheel_caps_cell.clone());
    // Setup page: Simulated TrueForce. The binary resolves once at startup
    // (same rule as logi-ffb); tf-sim.conf is read fresh for the master
    // controls (the per-game switches live in each game's row), and the
    // daemon's run state is probed off the UI thread.
    let tf_binary: Option<String> =
        logi_wheel_core::helpers::tf_sim_path().map(|p| p.to_string_lossy().into_owned());
    app.set_setup_tf_found(tf_binary.is_some());
    app.set_setup_tf_path(tf_binary.clone().unwrap_or_default().into());
    {
        let cfg = logi_wheel_core::tfsim::Config::load();
        app.set_setup_tf_enabled(cfg.enabled);
        app.set_setup_tf_intensity(i32::from(cfg.intensity));
        app.set_setup_tf_pitch(i32::from(cfg.pitch_pct));
        app.set_setup_tf_leds(cfg.leds);
        app.set_setup_tf_leds_shift(cfg.leds_shift);
        app.set_setup_tf_shift_start(i32::from(cfg.leds_shift_start));
        app.set_setup_tf_shift_end(i32::from(cfg.leds_shift_end));
        app.set_setup_tf_shift_flash(i32::from(cfg.leds_shift_flash));
        app.set_setup_tf_shift_flash_rate(i32::from(cfg.leds_shift_flash_rate));
        app.set_setup_tf_screen(cfg.screen);
        app.set_setup_tf_screen_template(cfg.screen_template.as_str().into());
        app.set_setup_tf_effects(cfg.effects);
        app.set_setup_tf_effect_rows(slint::ModelRc::new(slint::VecModel::from(
            bridge::setup_effects(&cfg),
        )));
        // The wheel the daemon should drive. Shown only with more than one
        // attached: the daemon prefers a G923 when it finds one, which is
        // right for a single wheel and would otherwise leave a direct-drive
        // wheel unreachable without anyone knowing why.
        use logi_wheel_core::tfsim::WheelChoice;
        app.set_setup_tf_wheel_choices(slint::ModelRc::new(slint::VecModel::from(
            WheelChoice::ALL
                .iter()
                .map(|c| slint::SharedString::from(c.label()))
                .collect::<Vec<_>>(),
        )));
        app.set_setup_tf_wheel(
            WheelChoice::ALL.iter().position(|c| *c == cfg.wheel).unwrap_or(0) as i32,
        );
        app.set_setup_tf_wheel_visible(logi_wheel_core::Device::discover_all().len() > 1);
        // The section's unrecognised-line warning: the store forgives
        // unknown and unparsable lines per line, and this is where a
        // hand-edit that quietly did nothing is said out loud (the daemon
        // logs the same sentence at its own startup).
        app.set_setup_tf_conf_warning(
            logi_wheel_core::tfsim::conf_warning(&logi_wheel_core::tfsim::default_path())
                .unwrap_or_default()
                .into(),
        );
        // The rev-light style for texture-merge sessions, persisted in
        // launch.conf; the picker lives on each merge title's card.
        use logi_wheel_core::games::RevLeds;
        app.set_setup_rev_leds_choices(slint::ModelRc::new(slint::VecModel::from(
            RevLeds::ALL.iter().map(|m| slint::SharedString::from(m.label())).collect::<Vec<_>>(),
        )));
        app.set_setup_rev_leds(rev_leds_index(logi_wheel_core::launch::rev_leds()));
    }
    refresh_tf_daemon(app.as_weak(), None);
    // Installed once, here, and never replaced: `load_rows`/`update_row`
    // mutate this same `VecModel`'s contents for the rest of the app's
    // life (see `load_rows`'s doc comment for why that matters).
    app.set_rows(slint::ModelRc::new(slint::VecModel::<SettingRow>::default()));
    set_accessory_curve(&app, 50);

    // UI-side state the worker's responses need to be checked against, or
    // the mode toggle needs to compute its target: which category is on
    // screen, and which mode the header last reported. Both start at a
    // reasonable default and get corrected by the worker's first replies.
    // `Arc<Mutex<_>>`, not `Rc<Cell<_>>`, because the worker's response
    // callback runs on the worker thread and must be `Send`.
    let current_category = Arc::new(Mutex::new(Category::ALL[0]));
    let current_mode = Arc::new(Mutex::new(Mode::Desktop));
    app.set_category_label(get(&current_category).label().into());
    app.set_selected_category(bridge::index_of(
        &visible_categories.lock().unwrap(),
        get(&current_category),
    ));

    // The current category's row values, keyed by attr, refreshed on every
    // `Response::Rows`. The curve editor needs this to seed a `Curve` from
    // the attribute's live value when a row is activated: the worker only
    // hands back `Vec<Row>` inside that one response, so nothing else in
    // this file holds onto it once `bridge::rows_model` has built the
    // Slint-facing rows.
    let known_values: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));
    // Per-slot LIGHTSYNC name cache for the effect selector's CUSTOM
    // labels. `wheel_led_slot_name` only ever reads the ACTIVE slot's
    // name, so the full set cannot be read in one go without slot-churning
    // writes; instead every name that flows past (paired with the slot it
    // belonged to at read time) is remembered here, and unseen slots show
    // the plain "CUSTOM N" fallback.
    // The Info page's live input monitor: its reader, the evdev node the
    // sim buttons play against, the selected wheel's USB device (so the
    // monitor follows the wheel picker) and the model at last discovery.
    // Declared here rather than beside the Test page wiring because the
    // worker's response handler restarts the monitor when the active wheel
    // changes.
    let test_reader: Arc<Mutex<Option<testio::Reader>>> = Arc::new(Mutex::new(None));
    let accessory_reader: Arc<Mutex<Option<testio::AccessoryReader>>> = Arc::new(Mutex::new(None));
    let test_device: Arc<Mutex<Option<evtest::WheelInput>>> = Arc::new(Mutex::new(None));
    let test_usb: Arc<Mutex<Option<std::path::PathBuf>>> = Arc::new(Mutex::new(None));
    let test_model: Arc<Mutex<WheelModel>> = Arc::new(Mutex::new(WheelModel::default()));
    let led_slot_names: Arc<Mutex<Vec<String>>> =
        Arc::new(Mutex::new(vec![String::new(); lightsync::CUSTOM_SLOTS]));
    // The per-axis shaping view toggles: pure per-session view state (never
    // persisted, never a sysfs write). Read when composing rows; flipped by
    // the synthetic `response_view::toggle_attr` rows' Switches, which
    // `edit-switch` intercepts below.
    let response_toggles = Arc::new(Mutex::new(response_view::AxisToggles::default()));
    // The current category's last full (unfiltered) row list, kept so the
    // shaping toggle can re-compose the page locally, without a worker
    // round trip: the visible model only holds the filtered rows, so
    // flipping the filter needs the originals back.
    let last_rows: Arc<Mutex<Vec<viewmodel::Row>>> = Arc::new(Mutex::new(Vec::new()));
    // The curve editor's in-flight state, `None` while the overlay is
    // closed. UI-thread only (see `CurveEditorState`'s own doc comment).
    let curve_editor: Arc<Mutex<Option<CurveEditorState>>> = Arc::new(Mutex::new(None));
    // The RGB strip editor's in-flight state, same lifetime/thread rules as
    // `curve_editor` (see `RgbEditorState`'s own doc comment).
    let rgb_editor: Arc<Mutex<Option<RgbEditorState>>> = Arc::new(Mutex::new(None));
    let oled_editor: Arc<Mutex<Option<OledEditorState>>> = Arc::new(Mutex::new(None));
    app.set_oled_presets(bridge::oled_presets_model());
    app.set_oled_hint(logi_wheel_core::oled::PLACEHOLDER_HINT.into());
    app.set_oled_layouts(slint::ModelRc::new(slint::VecModel::from(
        logi_wheel_core::oled::picker_labels()
            .into_iter()
            .map(slint::SharedString::from)
            .collect::<Vec<_>>(),
    )));
    // The slot-text editor's in-flight state, same lifetime/thread rules as
    // `curve_editor` and `rgb_editor` (see `SlotTextEditorState`'s own doc
    // comment).
    let slot_text_editor: Arc<Mutex<Option<SlotTextEditorState>>> = Arc::new(Mutex::new(None));
    // A monotonic counter bumped on every `Response::Onboard`, the same
    // "sever on user edit" workaround `SettingRow.revision` uses (see its
    // doc comment in `ui/widgets.slint`): the onboard slot name field is a
    // plain `LineEdit`, which stops tracking its `text:` binding the moment
    // the user types in it, so a revert/rename/slot-switch reply needs an
    // explicit nudge to push the device's authoritative name back in.
    let onboard_name_rev: Arc<Mutex<i32>> = Arc::new(Mutex::new(0));

    let worker = {
        let app_weak = app.as_weak();
        let current_category = current_category.clone();
        let current_mode = current_mode.clone();
        let known_values = known_values.clone();
        let led_slot_names = led_slot_names.clone();
        let slot_text_editor = slot_text_editor.clone();
        let response_toggles = response_toggles.clone();
        let last_rows = last_rows.clone();
        let visible_categories = visible_categories.clone();
        let onboard_name_rev = onboard_name_rev.clone();
        let test_usb_outer = test_usb.clone();
        let test_reader_outer = test_reader.clone();
        let test_device_outer = test_device.clone();
        let test_model_outer = test_model.clone();
        let caps_outer = wheel_caps_cell.clone();
        let games_cache_outer = games_cache.clone();
        Worker::spawn(move |response| {
            let app_weak = app_weak.clone();
            let current_category = current_category.clone();
            let current_mode = current_mode.clone();
            let known_values = known_values.clone();
            let led_slot_names = led_slot_names.clone();
            let slot_text_editor = slot_text_editor.clone();
            let response_toggles = response_toggles.clone();
            let last_rows = last_rows.clone();
            let visible_categories = visible_categories.clone();
            let onboard_name_rev = onboard_name_rev.clone();
            let test_usb_resp = test_usb_outer.clone();
            let test_reader_resp = test_reader_outer.clone();
            let test_device_resp = test_device_outer.clone();
            let test_model_resp = test_model_outer.clone();
            let current_category_resp = current_category.clone();
            let caps_resp = caps_outer.clone();
            let games_cache_resp = games_cache_outer.clone();
            let app_weak_resp = app_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(app) = app_weak.upgrade() else { return };
                match response {
                    Response::Wheels { names, active, active_usb, caps } => {
                        // The advice on the Setup page is per-wheel, so it
                        // has to be rebuilt whenever the managed wheel
                        // changes, not only when the games are rescanned.
                        let caps_changed = {
                            let mut slot = caps_resp.lock().unwrap();
                            let differs = *slot != caps;
                            *slot = caps;
                            differs
                        };
                        if caps_changed {
                            refresh_games(&app, &games_cache_resp, &caps_resp);
                        }
                        // A switch changes which hardware the Info page's
                        // live monitor should be reading, so restart it
                        // when the active wheel's USB device moves.
                        let changed = {
                            let mut slot = test_usb_resp.lock().unwrap();
                            let differs = *slot != active_usb;
                            *slot = active_usb;
                            differs
                        };
                        if changed && get(&current_category_resp) == Category::Info {
                            start_test_monitor(
                                app_weak_resp.clone(),
                                test_reader_resp.clone(),
                                test_device_resp.clone(),
                                test_model_resp.clone(),
                                test_usb_resp.clone(),
                            );
                        }
                        let model = std::rc::Rc::new(slint::VecModel::from(
                            names
                                .iter()
                                .map(|n| slint::SharedString::from(n.as_str()))
                                .collect::<Vec<_>>(),
                        ));
                        app.set_wheel_names(model.into());
                        app.set_active_wheel(active as i32);
                    }
                    Response::Rows { category, rows } => {
                        // A category switch (or a slow edit reply racing a
                        // later switch) can make this response stale;
                        // only the category currently on screen matters.
                        if category != get(&current_category) {
                            return;
                        }
                        if category == Category::Accessory {
                            if let Some(sensitivity) = rows.iter().find(|r| r.attr == "rs_handbrake_sensitivity")
                                .and_then(|r| r.value.as_ref())
                                .and_then(|v| match v { Value::Int(n) => u8::try_from(*n).ok(), _ => None })
                            {
                                set_accessory_curve(&app, sensitivity);
                            }
                        }
                        {
                            let mut kv = known_values.lock().unwrap();
                            for row in &rows {
                                if let Some(v) = &row.value {
                                    kv.insert(row.attr.to_string(), v.clone());
                                }
                            }
                        }
                        // The Info page renders the identity rows as its
                        // own header (the rest of the page is the live
                        // input monitor), so push them into their string
                        // properties instead of a settings list.
                        if category == Category::Info {
                            let text = |attr: &str| {
                                rows.iter()
                                    .find(|r| r.attr == attr)
                                    .and_then(|r| match &r.value {
                                        Some(Value::Text(s)) => Some(s.clone()),
                                        _ => None,
                                    })
                                    .unwrap_or_default()
                            };
                            app.set_info_serial(text("wheel_serial").into());
                            app.set_info_firmware(text("wheel_firmware").into());
                            // The Driver row re-reads the module stamp on
                            // every Info page load (the app row is fixed
                            // for the process lifetime).
                            app.set_info_driver_version(driver_version_text().into());
                        }
                        // A Leds reload reads the active slot and its name
                        // together, which is the only safe pairing for the
                        // per-slot name cache (see `led_slot_names`).
                        let slot = rows.iter().find(|r| r.attr == "wheel_led_slot").and_then(|r| {
                            match &r.value {
                                Some(Value::Int(n)) => Some(*n),
                                _ => None,
                            }
                        });
                        let name = rows.iter().find(|r| r.attr == "wheel_led_slot_name").and_then(|r| {
                            match &r.value {
                                Some(Value::Text(s)) => Some(s.clone()),
                                _ => None,
                            }
                        });
                        if let (Some(slot), Some(name)) = (slot, name) {
                            cache_led_slot_name(&led_slot_names, slot, &name);
                        }
                        // The preview strip renders the slot-scoped values
                        // the composed page hides; refresh it from the
                        // just-updated cache alongside the rows.
                        if category == Category::Leds {
                            push_led_preview(&app, &known_values);
                        }
                        let led_names = led_slot_names.lock().unwrap().clone();
                        // Remember the full list before it is filtered so
                        // the shaping toggle can re-compose locally (see
                        // `last_rows`'s doc comment above).
                        *last_rows.lock().unwrap() = rows;
                        let rows = last_rows.lock().unwrap();
                        load_rows(
                            &app,
                            &rows,
                            &profile_names(&known_values),
                            &led_names,
                            get(&response_toggles),
                        );
                    }
                    Response::RowUpdated { category, row, error } => {
                        // Same staleness guard as `Rows`: a reply for a
                        // category the user has since navigated away from
                        // should not touch what is on screen now.
                        if category != get(&current_category) {
                            return;
                        }
                        if category == Category::Accessory && row.attr == "rs_handbrake_sensitivity" {
                            if let Some(Value::Int(n)) = &row.value {
                                if let Ok(sensitivity) = u8::try_from(*n) {
                                    set_accessory_curve(&app, sensitivity);
                                }
                            }
                        }
                        if let Some(v) = &row.value {
                            known_values.lock().unwrap().insert(row.attr.to_string(), v.clone());
                        }
                        // A LIGHTSYNC rename's reply carries the device's
                        // authoritative (uppercased or reverted) name for
                        // the active slot: remember it for the effect
                        // selector's CUSTOM label and push it back into
                        // the slot editor overlay's name field. The slot
                        // itself settled before any rename could be typed,
                        // so pairing with the last-known slot is safe.
                        if row.attr == "wheel_led_slot_name" {
                            if let Some(Value::Text(name)) = &row.value {
                                cache_led_slot_name(&led_slot_names, led_slot(&known_values), name);
                                app.set_rgb_slot_name(name.as_str().into());
                            }
                            let led_names = led_slot_names.lock().unwrap().clone();
                            refresh_light_effect_row(&app, &led_names, led_effect(&known_values));
                        }
                        // Same push-back for the slot brightness slider in
                        // the overlay (a rejected write must visibly
                        // revert, same rule as the settings sliders).
                        if row.attr == "wheel_led_slot_brightness" {
                            if let Some(Value::Percent(p)) = &row.value {
                                app.set_rgb_slot_brightness(i32::from(*p));
                            }
                        }
                        // A colors or direction edit (the slot editor's
                        // commit) also redraws the preview strip; the
                        // composed page has no row for either attr, so
                        // `update_row` below cannot do it.
                        if matches!(row.attr, "wheel_led_colors" | "wheel_led_direction") {
                            push_led_preview(&app, &known_values);
                        }
                        let led_names = led_slot_names.lock().unwrap().clone();
                        update_row(
                            &app,
                            &row,
                            error.as_deref(),
                            &profile_names(&known_values),
                            led_slot(&known_values),
                            &led_names,
                        );
                        if row.attr == "wheel_profile_names" {
                            // A slot rename also changes the labels the
                            // sibling profile dropdown shows.
                            refresh_profile_row(&app, &profile_names(&known_values));
                        }
                        // If the slot-text overlay is open on this attr,
                        // push the device's authoritative names back into
                        // it (a rejected rename must visibly revert; a
                        // successful one shows the wheel's uppercased form)
                        // and surface the write error inside the overlay
                        // instead of only on the settings row hidden behind
                        // it.
                        let mut guard = slot_text_editor.lock().unwrap();
                        if let Some(state) = guard.as_mut() {
                            if state.attr == row.attr {
                                if let Some(Value::SlotNames(names)) = &row.value {
                                    state.names = names.clone();
                                }
                                push_slot_text_editor(&app, &state.names);
                                app.set_slot_text_error(error.as_deref().unwrap_or("").into());
                            }
                        }
                        drop(guard);
                        // Keep the unfiltered cache fresh too, so a shaping
                        // toggle right after an edit re-composes from this
                        // row's new value, not the last whole-category read.
                        if let Some(entry) =
                            last_rows.lock().unwrap().iter_mut().find(|r| r.attr == row.attr)
                        {
                            *entry = row;
                        }
                    }
                    Response::Info(info) => {
                        set(&current_mode, info.mode);
                        app.set_no_wheel(false);
                        app.set_no_wheel_message("".into());
                        app.set_mode_onboard(matches!(info.mode, Mode::Onboard));
                        app.set_test_wheel_kind(bridge::wheel_image_index(info.model));
                        // The Wheel row, and (for a classic G923, which has
                        // no wheel_serial/wheel_firmware sysfs at all) the
                        // Serial row too: `Response::Rows` for Info already
                        // set these for a DD wheel from the registry, but
                        // this is the only source for a G923's, and it
                        // arrives after Rows on every path that sends both,
                        // so it wins (firmware is handled separately below,
                        // since a DD wheel's registry value must not lose
                        // to this one).
                        app.set_info_wheel_name(info.name.clone().into());
                        app.set_info_serial(info.serial.clone().into());
                        // `info.firmware` is always the "/"-joined single
                        // line (`Device::info` folds the DD wheels' base/
                        // motor pair onto one line); `merge_info_firmware`
                        // keeps the multi-line value Rows already set for a
                        // DD wheel instead of flattening it here.
                        let firmware =
                            bridge::merge_info_firmware(&app.get_info_firmware(), &info.firmware);
                        app.set_info_firmware(firmware.into());
                        // The classic engine (G923) has no LIGHTSYNC strip
                        // and no desktop/onboard split at all: gate the
                        // LIGHTSYNC preview panel (not built from registry
                        // rows, so nothing else hides it) and the Profiles
                        // page's Mode row/header mode toggle on this, in
                        // `ui/app.slint`. The computer-side profile store
                        // itself is NOT gated on it: it always renders for
                        // the Profiles category, on a G923 too (see
                        // `show-computer-profiles`).
                        app.set_classic_wheel(matches!(info.model, WheelModel::G923));
                        // The sidebar itself: a G923 has no Leds content at
                        // all, so that row drops out of the sidebar
                        // entirely; Profiles stays, same as the TUI. See
                        // `apply_visible_categories`.
                        apply_visible_categories(
                            &app,
                            &visible_categories,
                            &current_category,
                            bridge::visible_categories(info.model, logi_wheel_core::standalone_rs::find_node().is_some()),
                        );
                    }
                    Response::NoWheel(message) => {
                        app.set_no_wheel(true);
                        app.set_no_wheel_message(message.into());
                        // Explain it rather than just reporting it: the
                        // person reading this has nothing working and needs
                        // the next step, not the error text.
                        push_diagnosis(&app);
                        // No sysfs identity to show; the Info page falls
                        // back to its "-"/"No wheel detected" placeholders.
                        app.set_info_wheel_name("".into());
                        app.set_info_serial("".into());
                        app.set_info_firmware("".into());
                        // No model known any more either: fall back to the
                        // DD-wheel-shaped panels rather than keep whatever
                        // the last connected wheel happened to be.
                        app.set_classic_wheel(false);
                        // Same fallback for the sidebar: with no wheel
                        // connected, show every category rather than keep
                        // whatever the last connected wheel's list was.
                        apply_visible_categories(
                            &app,
                            &visible_categories,
                            &current_category,
                            bridge::visible_categories(WheelModel::default(), logi_wheel_core::standalone_rs::find_node().is_some()),
                        );
                    }
                    Response::Profiles { names, status, error } => {
                        let items: Vec<slint::SharedString> =
                            names.iter().map(|n| slint::SharedString::from(n.as_str())).collect();
                        app.set_computer_profiles(slint::ModelRc::new(slint::VecModel::from(items)));
                        app.set_profiles_status(status.into());
                        app.set_profiles_status_error(error);
                    }
                    Response::Onboard { active, slot, slot_name, rows, status, error } => {
                        let items: Vec<SettingRow> = rows.iter().map(bridge::to_setting_row).collect();
                        app.set_onboard_active(active);
                        app.set_onboard_slot(i32::from(slot));
                        app.set_onboard_slot_name(slot_name.into());
                        // Unconditional bump (not just "when the name
                        // changed"): a revert can restore the exact text
                        // the user had already typed over, which needs the
                        // same forced resync as any other value.
                        let rev = {
                            let mut r = onboard_name_rev.lock().unwrap();
                            *r = r.wrapping_add(1);
                            *r
                        };
                        app.set_onboard_slot_name_revision(rev);
                        app.set_onboard_row_groups(slint::ModelRc::new(slint::VecModel::from(
                            bridge::row_groups(&items),
                        )));
                        app.set_onboard_rows(slint::ModelRc::new(slint::VecModel::from(items)));
                        app.set_onboard_status(status.into());
                        app.set_onboard_status_error(error);
                    }
                }
            });
        })
    };

    // The Test page's reader thread (`None` while the page is closed or no
    // wheel was found), the evdev node the sim buttons play against, the
    // wheel's model at last discovery (needed to resolve a sim step's
    // direction against the right engine - see `fftest::resolve_
    // direction`), and the playing sim's cancel flag (see `SimCancelCell`).
    let test_sim_cancel: SimCancelCell = Arc::new(Mutex::new(None));

    {
        let worker = worker.clone();
        let current_category = current_category.clone();
        let visible_categories = visible_categories.clone();
        let app_weak = app.as_weak();
        let test_reader = test_reader.clone();
        let accessory_reader = accessory_reader.clone();
        let test_device = test_device.clone();
        let test_model = test_model.clone();
        let test_usb = test_usb.clone();
        app.on_select_category(move |index| {
            let Some(app) = app_weak.upgrade() else { return };
            // The trailing "Setup" row: show that page and stop, without
            // asking the worker for a category (there is none). Switching
            // back to a real category below still reloads it via the usual
            // `LoadCategory` request, so nothing needs to force a refresh
            // when leaving the page. Read live off the property (not a
            // captured constant): the row's index moves whenever the
            // sidebar is rebuilt for a new wheel model (see
            // `rebuild_sidebar`).
            if index == app.get_setup_index() {
                stop_test_monitor(&test_reader);
                stop_accessory_monitor(&accessory_reader);
                app.set_selected_category(index);
                return;
            }
            let visible = visible_categories.lock().unwrap().clone();
            let cat = bridge::category_at(&visible, index);
            // The Info category hosts the live input monitor: entering it
            // starts the evdev reader (independent of the sysfs worker
            // request below, which fetches the identity rows); leaving it
            // stops the reader so no fd stays open behind other pages.
            if cat == Category::Info {
                stop_accessory_monitor(&accessory_reader);
                start_test_monitor(
                    app_weak.clone(),
                    test_reader.clone(),
                    test_device.clone(),
                    test_model.clone(),
                    test_usb.clone(),
                );
            } else {
                stop_test_monitor(&test_reader);
                if cat == Category::Accessory {
                    start_accessory_monitor(app_weak.clone(), accessory_reader.clone());
                } else {
                    stop_accessory_monitor(&accessory_reader);
                }
            }
            set(&current_category, cat);
            app.set_selected_category(bridge::index_of(&visible, cat));
            app.set_category_label(cat.label().into());
            worker.request(Request::LoadCategory(cat));
        });
    }
    {
        let app_weak = app.as_weak();
        app.on_diag_toggle_details(move || {
            let Some(app) = app_weak.upgrade() else { return };
            app.set_diag_expanded(!app.get_diag_expanded());
        });
    }
    {
        let app_weak = app.as_weak();
        app.on_diag_copy(move || {
            let Some(app) = app_weak.upgrade() else { return };
            let cmd = app.get_diag_command().to_string();
            if logi_wheel_core::clipboard::copy(&cmd) {
                app.set_diag_status("Command copied. Paste it into a terminal.".into());
            } else {
                app.set_diag_status(
                    "Could not reach the clipboard; select the command above and copy it."
                        .into(),
                );
            }
        });
    }
    {
        let app_weak = app.as_weak();
        let worker_diag = worker.clone();
        let current_category_diag = current_category.clone();
        app.on_diag_run(move || {
            let Some(app) = app_weak.upgrade() else { return };
            // The command is stored in its copyable form ("sudo ..."); the
            // prefix comes off because pkexec supplies the privilege.
            let shown = app.get_diag_command().to_string();
            let bare = shown.strip_prefix("sudo ").unwrap_or(&shown).to_string();
            app.set_diag_status("Asking for permission...".into());

            // Off the UI thread: pkexec puts a password prompt up and does
            // not return until it is answered, which would freeze the
            // window for as long as the user takes to type.
            let back = app.as_weak();
            let worker = worker_diag.clone();
            let category = current_category_diag.clone();
            std::thread::spawn(move || {
                // Through a shell because some fixes are two commands
                // joined by `&&`. These strings come from this program, not
                // from anything the user typed.
                let outcome = std::process::Command::new("pkexec")
                    .arg("sh")
                    .arg("-c")
                    .arg(&bare)
                    .output();
                let (status, worked) = match outcome {
                    Ok(o) if o.status.success() => ("Done. Checking again...".to_string(), true),
                    Ok(o) => {
                        // A dismissed password prompt exits 126. Calling
                        // that a failure would be untrue and alarming.
                        let msg = if o.status.code() == Some(126) {
                            "Cancelled.".to_string()
                        } else {
                            let err = String::from_utf8_lossy(&o.stderr);
                            let line = err.lines().next().unwrap_or("it did not succeed");
                            format!("Did not work: {line}")
                        };
                        (msg, false)
                    }
                    Err(e) => (
                        format!("Could not ask for permission ({e}). Copy the command instead."),
                        false,
                    ),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(app) = back.upgrade() else { return };
                    app.set_diag_status(status.into());
                    if worked {
                        worker.request(Request::Discover);
                        worker.request(Request::LoadCategory(get(&category)));
                        push_diagnosis(&app);
                    }
                });
            });
        });
    }
    {
        let worker = worker.clone();
        let current_category = current_category.clone();
        app.on_retry_discover(move || {
            worker.request(Request::Discover);
            worker.request(Request::LoadCategory(get(&current_category)));
        });
    }
    {
        let worker = worker.clone();
        let current_category = current_category.clone();
        app.on_refresh(move || {
            worker.request(Request::Refresh(get(&current_category)));
        });
    }
    {
        let worker = worker.clone();
        // The worker reloads the on-screen category itself after a switch,
        // because the new wheel's row set is a different shape (a G923 has
        // most of them hidden) and the old rows must not linger.
        app.on_select_wheel(move |index| {
            if index >= 0 {
                worker.request(Request::SelectWheel(index as usize));
            }
        });
    }
    {
        let worker = worker.clone();
        let current_category = current_category.clone();
        let current_mode = current_mode.clone();
        app.on_toggle_mode(move || {
            let target = match get(&current_mode) {
                Mode::Desktop => Mode::Onboard,
                Mode::Onboard => Mode::Desktop,
            };
            worker.request(Request::SetMode(target));
            worker.request(Request::Refresh(get(&current_category)));
        });
    }
    {
        let worker = worker.clone();
        let current_category = current_category.clone();
        app.on_edit_slider(move |attr, value| {
            worker.request(Request::Edit {
                category: get(&current_category),
                attr: attr.to_string(),
                input: WidgetInput::Slider(i64::from(value)),
            });
        });
    }
    {
        let worker = worker.clone();
        let current_category = current_category.clone();
        app.on_edit_choice(move |attr, index| {
            worker.request(Request::Edit {
                category: get(&current_category),
                attr: attr.to_string(),
                input: WidgetInput::Choice(index.max(0) as usize),
            });
        });
    }
    {
        let worker = worker.clone();
        let current_category = current_category.clone();
        let response_toggles = response_toggles.clone();
        let last_rows = last_rows.clone();
        let known_values = known_values.clone();
        let led_slot_names = led_slot_names.clone();
        let app_weak = app.as_weak();
        app.on_edit_switch(move |attr, value| {
            // A per-axis shaping row is view state, not a device attribute:
            // flip that axis's flag and re-compose the current rows from
            // the unfiltered cache, without a worker round trip.
            if let Some(axis) = response_view::toggle_axis(&attr) {
                let toggles = {
                    let mut guard = response_toggles.lock().unwrap();
                    guard.set(axis, value);
                    *guard
                };
                let Some(app) = app_weak.upgrade() else { return };
                let led_names = led_slot_names.lock().unwrap().clone();
                let rows = last_rows.lock().unwrap();
                load_rows(&app, &rows, &profile_names(&known_values), &led_names, toggles);
                return;
            }
            worker.request(Request::Edit {
                category: get(&current_category),
                attr: attr.to_string(),
                input: WidgetInput::Switch(value),
            });
        });
    }
    {
        let worker = worker.clone();
        let current_category = current_category.clone();
        app.on_edit_text(move |attr, text| {
            worker.request(Request::Edit {
                category: get(&current_category),
                attr: attr.to_string(),
                input: WidgetInput::Text(text.to_string()),
            });
        });
    }
    {
        let worker = worker.clone();
        let current_category = current_category.clone();
        app.on_trigger(move |attr| {
            worker.request(Request::Edit {
                category: get(&current_category),
                attr: attr.to_string(),
                input: WidgetInput::Trigger,
            });
        });
    }
    {
        let worker = worker.clone();
        let current_category = current_category.clone();
        app.on_edit_pair(move |attr, is_lower, value| {
            // Only the touched half travels; the worker reads the other
            // half fresh from the device at write time (see
            // `ViewModel::edit`), so a quick lower-then-upper edit cannot
            // clobber the first edit with a stale row snapshot.
            let v = value.clamp(0, 255) as u8;
            worker.request(Request::Edit {
                category: get(&current_category),
                attr: attr.to_string(),
                input: if is_lower { WidgetInput::PairLower(v) } else { WidgetInput::PairUpper(v) },
            });
        });
    }
    {
        let worker = worker.clone();
        let current_category = current_category.clone();
        let known_values = known_values.clone();
        app.on_edit_light_effect(move |index| {
            let category = get(&current_category);
            // The current raw effect only matters for the trailing raw
            // entry (present while the device reports an effect outside
            // 1-9): picking it re-writes that same value.
            match lightsync::index_selection(index.max(0) as usize, led_effect(&known_values)) {
                lightsync::Selection::Effect(e) => {
                    worker.request(Request::Edit {
                        category,
                        attr: "wheel_led_effect".to_string(),
                        input: WidgetInput::Slider(i64::from(e)),
                    });
                }
                // A CUSTOM entry is two writes: point the wheel at the
                // slot, then switch to the custom effect (the driver
                // re-applies the slot's stored config on that
                // transition). The worker runs queued edits in order,
                // and each reply's RowUpdated re-syncs the selector via
                // the revision mechanism.
                lightsync::Selection::Custom(slot) => {
                    worker.request(Request::Edit {
                        category,
                        attr: "wheel_led_slot".to_string(),
                        input: WidgetInput::Slider(i64::from(slot)),
                    });
                    worker.request(Request::Edit {
                        category,
                        attr: "wheel_led_effect".to_string(),
                        input: WidgetInput::Slider(5),
                    });
                    // The slot switch re-targets every slot-scoped attr
                    // (name, colors, direction, brightness) at the new
                    // slot; re-read the category so `known_values` (which
                    // seeds the slot editor) and the name cache pick up
                    // the new slot's state instead of the old slot's.
                    worker.request(Request::Refresh(category));
                }
            }
        });
    }

    {
        let known_values = known_values.clone();
        let curve_editor = curve_editor.clone();
        let current_category = current_category.clone();
        let app_weak = app.as_weak();
        app.on_edit_curve(move |attr| {
            let Some(app) = app_weak.upgrade() else { return };
            let attr = attr.to_string();
            let value = known_values.lock().unwrap().get(&attr).cloned().unwrap_or(Value::Curve(vec![]));
            let curve = Curve::from_value(&attr, &value);
            push_curve_editor(&app, &curve);
            let label = REGISTRY.iter().find(|s| s.attr == attr).map(|s| s.label).unwrap_or(attr.as_str());
            app.set_curve_label(label.into());
            // The plot's x-axis caption, named for the axis this attribute
            // shapes (the y-axis is always "Output %").
            let x_label = match attr.as_str() {
                "wheel_response_curve" => "Steering input %",
                "wheel_throttle_curve" => "Throttle input %",
                "wheel_brake_curve" => "Brake input %",
                "wheel_clutch_curve" => "Clutch input %",
                "wheel_handbrake_curve" => "Handbrake input %",
                _ => "Input %",
            };
            app.set_curve_x_label(x_label.into());
            app.set_curve_editor_open(true);
            *curve_editor.lock().unwrap() = Some(CurveEditorState { attr, category: get(&current_category), curve });
        });
    }
    {
        let curve_editor = curve_editor.clone();
        let app_weak = app.as_weak();
        app.on_curve_move_point(move |index, x, y| {
            let Some(app) = app_weak.upgrade() else { return };
            let mut guard = curve_editor.lock().unwrap();
            let Some(state) = guard.as_mut() else { return };
            bridge::apply_move_point(&mut state.curve, index.max(0) as usize, x, y);
            push_curve_editor(&app, &state.curve);
        });
    }
    {
        let curve_editor = curve_editor.clone();
        app.on_curve_grab_point(move |x, y, aspect| {
            let guard = curve_editor.lock().unwrap();
            let Some(state) = guard.as_ref() else { return -1 };
            let fracs = bridge::control_point_fracs(&state.curve);
            let last = fracs.len().saturating_sub(1);
            // Distances are measured in height-fraction units, with the x
            // component scaled by the plot's aspect ratio, so the grab
            // radius covers the same number of pixels in both directions
            // (in plain fraction space a wide plot made the horizontal
            // reach several times the vertical one). 0.065 of the plot
            // height is ~14px on the default 220px-tall plot, matching the
            // drawn handle size.
            let aspect = if aspect > 0.0 { aspect } else { 1.0 };
            let mut best = -1_i32;
            let mut best_d = 0.065_f32;
            for (i, (px, py)) in fracs.into_iter().enumerate() {
                // The endpoints are pinned (Curve::move_point never moves
                // them), so grabbing one could only swallow the click;
                // skipping them lets clicks near the plot's ends fall
                // through to add-point instead.
                if i == 0 || i == last {
                    continue;
                }
                let d = (((px - x) * aspect).powi(2) + (py - y).powi(2)).sqrt();
                if d < best_d {
                    best_d = d;
                    best = i as i32;
                }
            }
            best
        });
    }
    {
        let curve_editor = curve_editor.clone();
        // The hover ghost's y: the composed curve's output at the hover x,
        // in screen fractions (`bridge::curve_ghost_y_frac`). 0.5 with no
        // editor state open (cannot happen while the overlay shows; the
        // ghost is invisible then anyway).
        app.on_curve_ghost_y(move |x| {
            let guard = curve_editor.lock().unwrap();
            let Some(state) = guard.as_ref() else { return 0.5 };
            bridge::curve_ghost_y_frac(&state.curve, x)
        });
    }
    {
        let curve_editor = curve_editor.clone();
        let app_weak = app.as_weak();
        app.on_curve_add_point(move |x| {
            let Some(app) = app_weak.upgrade() else { return };
            let mut guard = curve_editor.lock().unwrap();
            let Some(state) = guard.as_mut() else { return };
            bridge::apply_add_point(&mut state.curve, x);
            push_curve_editor(&app, &state.curve);
        });
    }
    {
        let curve_editor = curve_editor.clone();
        let app_weak = app.as_weak();
        app.on_curve_remove_point(move |index| {
            let Some(app) = app_weak.upgrade() else { return };
            let mut guard = curve_editor.lock().unwrap();
            let Some(state) = guard.as_mut() else { return };
            state.curve.remove_point(index.max(0) as usize);
            push_curve_editor(&app, &state.curve);
        });
    }
    {
        let curve_editor = curve_editor.clone();
        let app_weak = app.as_weak();
        app.on_curve_set_lower_deadzone(move |v| {
            let Some(app) = app_weak.upgrade() else { return };
            let mut guard = curve_editor.lock().unwrap();
            let Some(state) = guard.as_mut() else { return };
            bridge::apply_lower_deadzone(&mut state.curve, v);
            push_curve_editor(&app, &state.curve);
        });
    }
    {
        let curve_editor = curve_editor.clone();
        let app_weak = app.as_weak();
        app.on_curve_set_upper_deadzone(move |v| {
            let Some(app) = app_weak.upgrade() else { return };
            let mut guard = curve_editor.lock().unwrap();
            let Some(state) = guard.as_mut() else { return };
            bridge::apply_upper_deadzone(&mut state.curve, v);
            push_curve_editor(&app, &state.curve);
        });
    }
    {
        let worker = worker.clone();
        let curve_editor = curve_editor.clone();
        let app_weak = app.as_weak();
        app.on_curve_commit(move || {
            if let Some(state) = curve_editor.lock().unwrap().take() {
                worker.request(Request::Edit {
                    category: state.category,
                    attr: state.attr,
                    input: WidgetInput::Curve(state.curve),
                });
            }
            if let Some(app) = app_weak.upgrade() {
                app.set_curve_editor_open(false);
            }
        });
    }
    {
        let curve_editor = curve_editor.clone();
        let app_weak = app.as_weak();
        app.on_curve_cancel(move || {
            *curve_editor.lock().unwrap() = None;
            if let Some(app) = app_weak.upgrade() {
                app.set_curve_editor_open(false);
            }
        });
    }

    {
        // Opens the screen editor, seeded from what the panel is showing
        // when that is a frame, or on the first preset when it is off.
        let known_values = known_values.clone();
        let oled_editor = oled_editor.clone();
        let app_weak = app.as_weak();
        app.on_edit_oled(move |_attr| {
            let Some(app) = app_weak.upgrade() else { return };
            let current = match known_values.lock().unwrap().get("wheel_oled") {
                Some(Value::Text(s)) => s.clone(),
                _ => String::new(),
            };
            let state = match logi_wheel_core::oled::parse(&current) {
                Some((layout, values)) => OledEditorState { layout: layout.index as usize, values },
                None => OledEditorState::from_preset(0),
            };
            push_oled_editor(&app, &state);
            app.set_oled_status("".into());
            app.set_oled_editor_open(true);
            *oled_editor.lock().unwrap() = Some(state);
        });
    }
    {
        let oled_editor = oled_editor.clone();
        let app_weak = app.as_weak();
        app.on_oled_set_preset(move |i| {
            let Some(app) = app_weak.upgrade() else { return };
            let mut guard = oled_editor.lock().unwrap();
            let Some(state) = guard.as_mut() else { return };
            let i = (i.max(0) as usize).min(logi_wheel_core::oled::PRESETS.len() - 1);
            *state = OledEditorState::from_preset(i);
            app.set_oled_status("".into());
            push_oled_editor(&app, state);
        });
    }
    {
        let oled_editor = oled_editor.clone();
        let app_weak = app.as_weak();
        app.on_oled_set_layout(move |i| {
            let Some(app) = app_weak.upgrade() else { return };
            let mut guard = oled_editor.lock().unwrap();
            let Some(state) = guard.as_mut() else { return };
            let i = (i.max(0) as usize).min(logi_wheel_core::oled::LAYOUTS.len() - 1);
            if i == state.layout {
                return;
            }
            state.layout = i;
            state.values = vec![String::new(); state.layout().fields.len()];
            app.set_oled_status("".into());
            push_oled_editor(&app, state);
        });
    }
    {
        let oled_editor = oled_editor.clone();
        let app_weak = app.as_weak();
        app.on_oled_set_field(move |i, text| {
            let Some(app) = app_weak.upgrade() else { return };
            let mut guard = oled_editor.lock().unwrap();
            let Some(state) = guard.as_mut() else { return };
            let i = i.max(0) as usize;
            if i < state.values.len() {
                state.values[i] = text.to_string();
                app.set_oled_status("".into());
                push_oled_editor(&app, state);
            }
        });
    }
    {
        // "Show on the screen now": a live design goes out with its sample
        // values, since the panel cannot show a placeholder.
        let worker = worker.clone();
        let oled_editor = oled_editor.clone();
        let current_category = current_category.clone();
        let app_weak = app.as_weak();
        app.on_oled_send(move || {
            use logi_wheel_core::oled;
            let Some(app) = app_weak.upgrade() else { return };
            let guard = oled_editor.lock().unwrap();
            let Some(state) = guard.as_ref() else { return };
            match oled::compose(state.layout(), &oled::sample_values(&state.values)) {
                Ok(frame) => {
                    worker.request(Request::Edit {
                        category: get(&current_category),
                        attr: "wheel_oled".to_string(),
                        input: WidgetInput::Text(frame),
                    });
                    app.set_oled_status(
                        if oled::is_live(&state.values) {
                            "Sent with the sample values. Use during games fills it from the game."
                        } else {
                            "Sent to the screen."
                        }
                        .into(),
                    );
                }
                Err(e) => app.set_oled_error(e.to_string().into()),
            }
        });
    }
    {
        // "Use during games": the design becomes the simulated-TrueForce
        // daemon's dashboard template, and the dashboard is switched on.
        // Both go through the Setup page's own handlers so the config file
        // and the Setup view stay in step.
        let oled_editor = oled_editor.clone();
        let app_weak = app.as_weak();
        app.on_oled_use_in_games(move || {
            use logi_wheel_core::oled;
            let Some(app) = app_weak.upgrade() else { return };
            let frame = {
                let guard = oled_editor.lock().unwrap();
                let Some(state) = guard.as_ref() else { return };
                match oled::compose(state.layout(), &state.values) {
                    Ok(frame) => frame,
                    Err(e) => {
                        app.set_oled_error(e.to_string().into());
                        return;
                    }
                }
            };
            app.invoke_setup_tf_set_screen_template(frame.into());
            app.invoke_setup_tf_set_screen(true);
            app.set_oled_status(
                "Set as the dashboard: shown while a simulated-TrueForce game runs. The switch is on the Setup page.".into(),
            );
        });
    }
    {
        let worker = worker.clone();
        let current_category = current_category.clone();
        let app_weak = app.as_weak();
        app.on_oled_off(move || {
            worker.request(Request::Edit {
                category: get(&current_category),
                attr: "wheel_oled".to_string(),
                input: WidgetInput::Text("off".to_string()),
            });
            if let Some(app) = app_weak.upgrade() {
                app.set_oled_status("The wheel has its own menu back.".into());
            }
        });
    }
    {
        let oled_editor = oled_editor.clone();
        let app_weak = app.as_weak();
        app.on_oled_close(move || {
            let Some(app) = app_weak.upgrade() else { return };
            app.set_oled_editor_open(false);
            *oled_editor.lock().unwrap() = None;
        });
    }
    // A development aid for looking at an overlay without a wheel or a
    // mouse: LOGI_WHEEL_GUI_OPEN=oled opens the screen editor at startup,
    // which is how it gets screenshotted headlessly.
    if std::env::var("LOGI_WHEEL_GUI_OPEN").as_deref() == Ok("oled") {
        app.invoke_edit_oled("".into());
    }
    {
        let known_values = known_values.clone();
        let rgb_editor = rgb_editor.clone();
        let current_category = current_category.clone();
        let app_weak = app.as_weak();
        // Opens the LIGHTSYNC slot editor. The `attr` the button reports is
        // ignored (it is the synthetic Edit slot row's, or a legacy
        // `Kind::RgbStrip` row's): the editor always targets the ACTIVE
        // custom slot, seeded from the slot-scoped attrs' last-known
        // values.
        app.on_edit_rgb(move |_attr| {
            let Some(app) = app_weak.upgrade() else { return };
            let attr = "wheel_led_colors".to_string();
            let (mut colors, direction, slot, name, slot_brightness) = {
                let kv = known_values.lock().unwrap();
                let colors = match kv.get(&attr) {
                    Some(Value::Rgb(cs)) => cs.clone(),
                    _ => bridge::default_rgb(&attr),
                };
                let direction = match kv.get("wheel_led_direction") {
                    Some(Value::Enum(d)) => *d,
                    _ => 0,
                };
                let slot = match kv.get("wheel_led_slot") {
                    Some(Value::Int(n)) => (*n).clamp(0, lightsync::CUSTOM_SLOTS as i32 - 1),
                    _ => 0,
                };
                let name = match kv.get("wheel_led_slot_name") {
                    Some(Value::Text(s)) => s.clone(),
                    _ => String::new(),
                };
                let slot_brightness = match kv.get("wheel_led_slot_brightness") {
                    Some(Value::Percent(p)) => i32::from(*p),
                    _ => 100,
                };
                (colors, direction, slot, name, slot_brightness)
            };
            // A mirrored direction shows (and will write) paired colors,
            // left half winning, so the preview matches what the wheel
            // plays; see `lightsync::mirror_left_half`.
            if lightsync::mirrored(direction) {
                lightsync::mirror_left_half(&mut colors);
            }
            push_rgb_editor(&app, &colors);
            app.set_rgb_selected_hex("".into());
            app.set_rgb_label(format!("CUSTOM {}", slot + 1).into());
            app.set_rgb_slot_name(name.into());
            app.set_rgb_slot_brightness(slot_brightness);
            app.set_rgb_direction(i32::from(direction));
            app.set_rgb_editor_open(true);
            *rgb_editor.lock().unwrap() =
                Some(RgbEditorState { attr, category: get(&current_category), colors, direction });
        });
    }
    {
        let rgb_editor = rgb_editor.clone();
        let app_weak = app.as_weak();
        app.on_rgb_select_led(move |i| {
            let Some(app) = app_weak.upgrade() else { return };
            let guard = rgb_editor.lock().unwrap();
            let Some(state) = guard.as_ref() else { return };
            if let Some(c) = state.colors.get(i.max(0) as usize) {
                app.set_rgb_selected_hex(c.to_hex().into());
            }
        });
    }
    {
        let rgb_editor = rgb_editor.clone();
        let app_weak = app.as_weak();
        app.on_rgb_set_color(move |i, r, g, b| {
            let Some(app) = app_weak.upgrade() else { return };
            let mut guard = rgb_editor.lock().unwrap();
            let Some(state) = guard.as_mut() else { return };
            let index = i.max(0) as usize;
            bridge::apply_set_color(&mut state.colors, index, r, g, b);
            mirror_staged_swatch(state, index);
            push_rgb_editor(&app, &state.colors);
            if let Some(c) = state.colors.get(index) {
                app.set_rgb_selected_hex(c.to_hex().into());
            }
        });
    }
    {
        let rgb_editor = rgb_editor.clone();
        let app_weak = app.as_weak();
        app.on_rgb_set_hex(move |i, hex| {
            let Some(app) = app_weak.upgrade() else { return };
            let mut guard = rgb_editor.lock().unwrap();
            let Some(state) = guard.as_mut() else { return };
            let index = i.max(0) as usize;
            if bridge::apply_set_hex(&mut state.colors, index, &hex).is_ok() {
                mirror_staged_swatch(state, index);
                push_rgb_editor(&app, &state.colors);
                if let Some(c) = state.colors.get(index) {
                    app.set_rgb_selected_hex(c.to_hex().into());
                }
            }
        });
    }
    {
        let rgb_editor = rgb_editor.clone();
        let app_weak = app.as_weak();
        app.on_rgb_apply_to_all(move |r, g, b| {
            let Some(app) = app_weak.upgrade() else { return };
            let mut guard = rgb_editor.lock().unwrap();
            let Some(state) = guard.as_mut() else { return };
            bridge::apply_to_all(&mut state.colors, r, g, b);
            push_rgb_editor(&app, &state.colors);
            app.set_rgb_selected_hex(
                Color { r: r.clamp(0, 255) as u8, g: g.clamp(0, 255) as u8, b: b.clamp(0, 255) as u8 }
                    .to_hex()
                    .into(),
            );
        });
    }
    {
        let rgb_editor = rgb_editor.clone();
        let app_weak = app.as_weak();
        app.on_rgb_set_direction(move |d| {
            let Some(app) = app_weak.upgrade() else { return };
            let mut guard = rgb_editor.lock().unwrap();
            let Some(state) = guard.as_mut() else { return };
            state.direction = d.clamp(0, 3) as u8;
            app.set_rgb_direction(i32::from(state.direction));
            // Switching INTO a mirrored direction makes the pairs real
            // immediately (left half wins), so the preview shows what the
            // wheel will play rather than a half-truth until commit.
            if lightsync::mirrored(state.direction) {
                lightsync::mirror_left_half(&mut state.colors);
                push_rgb_editor(&app, &state.colors);
            }
        });
    }
    {
        let worker = worker.clone();
        let current_category = current_category.clone();
        app.on_rgb_set_name(move |name| {
            // The wheel takes at most 8 chars; trim the excess here so the
            // write cannot fail on length alone (the device's re-read
            // pushes its canonical, uppercased form back into the field).
            let name: String = name.chars().take(8).collect();
            worker.request(Request::Edit {
                category: get(&current_category),
                attr: "wheel_led_slot_name".to_string(),
                input: WidgetInput::Text(name),
            });
        });
    }
    {
        let worker = worker.clone();
        let current_category = current_category.clone();
        app.on_rgb_set_slot_brightness(move |v| {
            worker.request(Request::Edit {
                category: get(&current_category),
                attr: "wheel_led_slot_brightness".to_string(),
                input: WidgetInput::Slider(i64::from(v)),
            });
        });
    }
    {
        let worker = worker.clone();
        let rgb_editor = rgb_editor.clone();
        let app_weak = app.as_weak();
        app.on_rgb_commit(move || {
            // Colors, then direction, then the apply trigger: the driver
            // commits the active slot's staged config to the wheel on the
            // trigger, so it must run last. The name and slot brightness
            // already committed individually from their own callbacks.
            if let Some(state) = rgb_editor.lock().unwrap().take() {
                worker.request(Request::Edit {
                    category: state.category,
                    attr: state.attr,
                    input: WidgetInput::Rgb(state.colors),
                });
                worker.request(Request::Edit {
                    category: state.category,
                    attr: "wheel_led_direction".to_string(),
                    input: WidgetInput::Choice(usize::from(state.direction)),
                });
                worker.request(Request::Edit {
                    category: state.category,
                    attr: "wheel_led_apply".to_string(),
                    input: WidgetInput::Trigger,
                });
            }
            if let Some(app) = app_weak.upgrade() {
                app.set_rgb_editor_open(false);
            }
        });
    }
    {
        let rgb_editor = rgb_editor.clone();
        let app_weak = app.as_weak();
        app.on_rgb_cancel(move || {
            *rgb_editor.lock().unwrap() = None;
            if let Some(app) = app_weak.upgrade() {
                app.set_rgb_editor_open(false);
            }
        });
    }

    {
        let known_values = known_values.clone();
        let slot_text_editor = slot_text_editor.clone();
        let current_category = current_category.clone();
        let app_weak = app.as_weak();
        app.on_edit_slot_text(move |attr| {
            let Some(app) = app_weak.upgrade() else { return };
            let attr = attr.to_string();
            let names = match known_values.lock().unwrap().get(&attr) {
                Some(Value::SlotNames(ns)) => ns.clone(),
                _ => bridge::default_slot_names(&attr),
            };
            push_slot_text_editor(&app, &names);
            app.set_slot_text_error("".into());
            app.set_slot_text_max_len(bridge::slot_text_max_len(&attr));
            let label = REGISTRY.iter().find(|s| s.attr == attr).map(|s| s.label).unwrap_or(attr.as_str());
            app.set_slot_text_label(label.into());
            app.set_slot_text_editor_open(true);
            *slot_text_editor.lock().unwrap() =
                Some(SlotTextEditorState { attr, category: get(&current_category), names });
        });
    }
    {
        let worker = worker.clone();
        let slot_text_editor = slot_text_editor.clone();
        let app_weak = app.as_weak();
        app.on_slot_text_set_name(move |slot, name| {
            let Some(app) = app_weak.upgrade() else { return };
            let mut guard = slot_text_editor.lock().unwrap();
            let Some(state) = guard.as_mut() else { return };
            let slot = slot.max(0) as u8;
            bridge::apply_set_slot_name(&mut state.names, slot, &name);
            push_slot_text_editor(&app, &state.names);
            // A fresh edit clears the previous attempt's error; the reply's
            // RowUpdated re-sets it if this one fails too.
            app.set_slot_text_error("".into());
            // Kind::SlotText writes one slot at a time and reads back the
            // whole list, so this is the same "send an Edit, let the
            // category's next Rows response refresh everything" pattern the
            // other immediate-apply widgets (slider/choice/switch/text/
            // trigger) use, not the curve/RGB overlays' staged commit. The
            // reply's RowUpdated then pushes the device's re-read names
            // back into this overlay (see the worker-response closure), so
            // the optimistic push above is only a placeholder until the
            // authoritative one lands.
            worker.request(Request::Edit {
                category: state.category,
                attr: state.attr.clone(),
                input: WidgetInput::SlotText { slot, text: name.to_string() },
            });
        });
    }
    {
        let slot_text_editor = slot_text_editor.clone();
        let app_weak = app.as_weak();
        app.on_slot_text_close(move || {
            *slot_text_editor.lock().unwrap() = None;
            if let Some(app) = app_weak.upgrade() {
                app.set_slot_text_editor_open(false);
            }
        });
    }

    // Profiles page (desktop mode): the computer-side profile store. All
    // three run on the worker thread (file + sysfs I/O), which replies with
    // `Response::Profiles` (fresh list + status line); an apply also
    // triggers the Rows/Info refresh the settings need.
    {
        let worker = worker.clone();
        app.on_profile_save(move |name| {
            worker.request(Request::ProfileSave(name.to_string()));
        });
    }
    {
        let worker = worker.clone();
        app.on_profile_apply(move |name| {
            worker.request(Request::ProfileApply(name.to_string()));
        });
    }
    {
        let worker = worker.clone();
        app.on_profile_delete(move |name| {
            worker.request(Request::ProfileDelete(name.to_string()));
        });
    }

    // The "Edit onboard slot" flow: every write routes through
    // `ViewModel::onboard_*` (see `worker::Request::Onboard*`), which
    // re-verifies `wheel_profile` before each one, and replies with a
    // fresh `Response::Onboard` snapshot the panel renders from - there is
    // no local row cache to keep in sync here, unlike the main settings
    // list.
    {
        let worker = worker.clone();
        app.on_onboard_pick_slot(move |slot| {
            worker.request(Request::OnboardBegin(slot.clamp(1, 5) as u8));
        });
    }
    {
        let worker = worker.clone();
        app.on_onboard_edit_slider(move |attr, value| {
            worker.request(Request::OnboardEdit {
                attr: attr.to_string(),
                input: WidgetInput::Slider(i64::from(value)),
            });
        });
    }
    {
        let worker = worker.clone();
        app.on_onboard_edit_switch(move |attr, value| {
            worker.request(Request::OnboardEdit { attr: attr.to_string(), input: WidgetInput::Switch(value) });
        });
    }
    {
        let worker = worker.clone();
        app.on_onboard_set_name(move |name| {
            worker.request(Request::OnboardSetName(name.to_string()));
        });
    }
    {
        let worker = worker.clone();
        app.on_onboard_copy_profile(move |name| {
            if !name.is_empty() {
                worker.request(Request::OnboardCopyProfile(name.to_string()));
            }
        });
    }
    {
        let worker = worker.clone();
        app.on_onboard_revert(move || {
            worker.request(Request::OnboardRevert);
        });
    }
    {
        let worker = worker.clone();
        let app_weak = app.as_weak();
        app.on_onboard_exit(move |restore_previous| {
            worker.request(Request::OnboardExit { restore_previous });
            // Close the panel immediately rather than waiting on the
            // round trip: the flow is over from the user's perspective the
            // moment they chose how to leave it, and the exit request
            // itself cannot fail in a way that should reopen it.
            if let Some(app) = app_weak.upgrade() {
                app.set_onboard_flow_open(false);
            }
        });
    }

    // Setup page: the clipboard copy and the shim installer both shell out,
    // so both run off the UI thread (a plain `std::thread::spawn`, not the
    // category worker) rather than risk a slow `--all-steam` Proton-prefix
    // scan freezing the window.
    app.on_setup_copy_launch(move |text| {
        let text = text.to_string();
        std::thread::spawn(move || logi_wheel_core::clipboard::copy(&text));
    });
    // The Info page's Serial/Firmware Copy buttons: same best-effort
    // clipboard mechanism, same off-the-UI-thread rule. The firmware
    // value keeps the driver's own base/motor line break, so it lands in
    // the clipboard as two lines.
    app.on_info_copy(move |text| {
        let text = text.to_string();
        std::thread::spawn(move || logi_wheel_core::clipboard::copy(&text));
    });
    // The Info page's diagnostic report. Writes the file AND puts the text
    // on the clipboard: the clipboard is what someone actually wants when
    // filing an issue from this machine, and the file is what survives a
    // clipboard that did not take (Wayland, a headless session, a
    // clipboard manager that missed the ownership change).
    //
    // Off the UI thread like its neighbours: it reads a directory of sysfs
    // attributes, which is fast but not free.
    {
        let weak = app.as_weak();
        app.on_write_report(move || {
            let weak = weak.clone();
            std::thread::spawn(move || {
                let text = logi_wheel_core::diagnostics::report();
                let written = logi_wheel_core::diagnostics::write_report();
                logi_wheel_core::clipboard::copy(&text);
                let msg = match written {
                    Ok(path) => format!("Copied, and saved to {}", path.display()),
                    Err(e) => format!("Copied to the clipboard (could not save a file: {e})"),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = weak.upgrade() {
                        app.set_info_report_status(msg.into());
                    }
                });
            });
        });
    }
    {
        let sdk_dir = sdk_dir.clone();
        let installer_path = installer_path.clone();
        let app_weak = app.as_weak();
        app.on_setup_sdk_dir_edited(move |text| {
            let text = text.to_string();
            let (resolved, message) = sdk_status(&text, installer_path.as_deref());
            *sdk_dir.lock().unwrap() = text;
            let Some(app) = app_weak.upgrade() else { return };
            app.set_setup_sdk_valid(resolved.is_some());
            app.set_setup_sdk_status(message.into());
        });
    }
    {
        let sdk_dir = sdk_dir.clone();
        let installer_path = installer_path.clone();
        let shim_binary = shim_binary.clone();
        let games_cache = games_cache.clone();
        let caps_install = wheel_caps_cell.clone();
        let app_weak = app.as_weak();
        app.on_setup_install_game(move |prefix| {
            // The install passes the RESOLVED dir explicitly, i.e. exactly
            // the directory the status line reports; nothing resolved
            // omits the flag and the installer's own error guidance runs.
            install_shim_for(
                app_weak.clone(),
                prefix.to_string(),
                &sdk_dir,
                &installer_path,
                &shim_binary,
                &games_cache,
                &caps_install,
            );
        });
    }
    {
        let games_cache = games_cache.clone();
        let wheel_caps_cell = wheel_caps_cell.clone();
        let app_weak = app.as_weak();
        app.on_setup_install_relay(move |prefix| {
            // A file copy, so it runs inline: unlike the shim installer
            // there is no script to wait on, and a spinner for something
            // that finishes instantly reads as a hang.
            use logi_wheel_core::telemetry_helpers as th;
            let Some(app) = app_weak.upgrade() else { return };
            let message = match th::relay_source() {
                None => "Relay not found. Install the package, or run tools/setup.sh from a checkout."
                    .to_string(),
                Some(src) => match th::install_relay(&src, std::path::Path::new(&prefix.to_string())) {
                    Ok(th::Installed::Fresh) => {
                        "Relay installed. Run it in this game's prefix while you play; \
                         see docs/SHARED_MEMORY_RELAY.md."
                            .to_string()
                    }
                    Ok(th::Installed::Replaced) => "Relay updated to this version.".to_string(),
                    Err(e) => format!("Could not install the relay: {e}"),
                },
            };
            app.set_setup_shim_output(message.into());
            // Rebuild the rows so the per-game "installed" line reflects
            // what just happened, the same way the shim install does.
            refresh_games(&app, &games_cache, &wheel_caps_cell);
        });
    }
    {
        let sdk_dir = sdk_dir.clone();
        let installer_path = installer_path.clone();
        let shim_binary = shim_binary.clone();
        let games_cache = games_cache.clone();
        let caps_install = wheel_caps_cell.clone();
        let app_weak = app.as_weak();
        app.on_add_game(move |prefix| {
            install_shim_for(
                app_weak.clone(),
                prefix.to_string(),
                &sdk_dir,
                &installer_path,
                &shim_binary,
                &games_cache,
                &caps_install,
            );
        });
    }
    {
        let shim_binary = shim_binary.clone();
        let games_cache = games_cache.clone();
        let caps_shim = wheel_caps_cell.clone();
        let app_weak = app.as_weak();
        app.on_setup_remove_game(move |prefix| {
            let Some(app) = app_weak.upgrade() else { return };
            app.set_setup_shim_output("Running...".into());
            app.set_setup_shim_running(true);
            let args = vec!["--uninstall-prefix".to_string(), prefix.to_string()];
            run_shim_command(
                app_weak.clone(),
                shim_binary.clone(),
                args,
                games_cache.clone(),
                caps_shim.clone(),
            );
        });
    }
    {
        let app_weak = app.as_weak();
        let games_cache = games_cache.clone();
        let caps_rescan = wheel_caps_cell.clone();
        app.on_setup_rescan_games(move || {
            scan_games(app_weak.clone(), games_cache.clone(), caps_rescan.clone())
        });
    }

    // Setup page: Simulated TrueForce. Every conf edit writes exactly one
    // key (logi_wheel_core::tfsim's writers preserve everything else in the
    // file); the daemon and the sweep are plain child processes, stopped
    // with SIGTERM so their handlers send the wheel clean stop packets.
    {
        let app_weak = app.as_weak();
        app.on_setup_tf_set_enabled(move |v| {
            let Some(app) = app_weak.upgrade() else { return };
            report_tf_write(
                &app,
                logi_wheel_core::tfsim::set_enabled_in(&logi_wheel_core::tfsim::default_path(), v),
            );
        });
    }
    {
        let app_weak = app.as_weak();
        app.on_setup_tf_set_wheel(move |index| {
            let Some(app) = app_weak.upgrade() else { return };
            let choice = logi_wheel_core::tfsim::WheelChoice::ALL
                .get(index.max(0) as usize)
                .copied()
                .unwrap_or_default();
            report_tf_write(
                &app,
                logi_wheel_core::tfsim::set_wheel_in(
                    &logi_wheel_core::tfsim::default_path(),
                    choice,
                ),
            );
        });
    }
    {
        let app_weak = app.as_weak();
        app.on_setup_tf_set_intensity(move |v| {
            let Some(app) = app_weak.upgrade() else { return };
            report_tf_write(
                &app,
                logi_wheel_core::tfsim::set_intensity_in(
                    &logi_wheel_core::tfsim::default_path(),
                    v.clamp(0, 100) as u8,
                ),
            );
        });
    }
    {
        let app_weak = app.as_weak();
        app.on_setup_tf_set_pitch(move |v| {
            let Some(app) = app_weak.upgrade() else { return };
            report_tf_write(
                &app,
                logi_wheel_core::tfsim::set_pitch_in(
                    &logi_wheel_core::tfsim::default_path(),
                    v.clamp(10, 200) as u8,
                ),
            );
        });
    }
    // The rev lights under logi-tf-sim: on/off, the style, the shift
    // lights' three points (in tenths of a percent) and their flash rate.
    // The setters clamp; the cast only has to survive a slider's range.
    {
        let app_weak = app.as_weak();
        app.on_setup_tf_set_leds(move |v| {
            let Some(app) = app_weak.upgrade() else { return };
            let path = logi_wheel_core::tfsim::default_path();
            report_tf_write(&app, logi_wheel_core::tfsim::set_leds_in(&path, v));
        });
    }
    {
        let app_weak = app.as_weak();
        app.on_setup_tf_set_leds_shift(move |v| {
            let Some(app) = app_weak.upgrade() else { return };
            let path = logi_wheel_core::tfsim::default_path();
            report_tf_write(&app, logi_wheel_core::tfsim::set_leds_shift_in(&path, v));
        });
    }
    {
        let app_weak = app.as_weak();
        app.on_setup_tf_set_shift_start(move |v| {
            let Some(app) = app_weak.upgrade() else { return };
            let path = logi_wheel_core::tfsim::default_path();
            report_tf_write(&app, logi_wheel_core::tfsim::set_leds_shift_start_in(&path, v.clamp(0, 1000) as u16));
        });
    }
    {
        let app_weak = app.as_weak();
        app.on_setup_tf_set_shift_end(move |v| {
            let Some(app) = app_weak.upgrade() else { return };
            let path = logi_wheel_core::tfsim::default_path();
            report_tf_write(&app, logi_wheel_core::tfsim::set_leds_shift_end_in(&path, v.clamp(0, 1000) as u16));
        });
    }
    {
        let app_weak = app.as_weak();
        app.on_setup_tf_set_shift_flash(move |v| {
            let Some(app) = app_weak.upgrade() else { return };
            let path = logi_wheel_core::tfsim::default_path();
            report_tf_write(&app, logi_wheel_core::tfsim::set_leds_shift_flash_in(&path, v.clamp(0, 1000) as u16));
        });
    }
    {
        let app_weak = app.as_weak();
        app.on_setup_tf_set_shift_flash_rate(move |v| {
            let Some(app) = app_weak.upgrade() else { return };
            let path = logi_wheel_core::tfsim::default_path();
            report_tf_write(&app, logi_wheel_core::tfsim::set_leds_shift_flash_rate_in(&path, v.clamp(1, 10) as u8));
        });
    }
    {
        let app_weak = app.as_weak();
        app.on_setup_tf_set_screen(move |v| {
            let Some(app) = app_weak.upgrade() else { return };
            report_tf_write(
                &app,
                logi_wheel_core::tfsim::set_screen_in(&logi_wheel_core::tfsim::default_path(), v),
            );
        });
    }
    {
        let app_weak = app.as_weak();
        app.on_setup_tf_set_screen_template(move |t| {
            let Some(app) = app_weak.upgrade() else { return };
            report_tf_write(
                &app,
                logi_wheel_core::tfsim::set_screen_template_in(
                    &logi_wheel_core::tfsim::default_path(),
                    &t,
                ),
            );
        });
    }
    {
        let app_weak = app.as_weak();
        app.on_setup_tf_set_effects(move |v| {
            let Some(app) = app_weak.upgrade() else { return };
            report_tf_write(
                &app,
                logi_wheel_core::tfsim::set_effects_in(&logi_wheel_core::tfsim::default_path(), v),
            );
        });
    }
    {
        let app_weak = app.as_weak();
        app.on_setup_tf_set_effect_gain(move |key, v| {
            let Some(app) = app_weak.upgrade() else { return };
            report_tf_write(
                &app,
                logi_wheel_core::tfsim::set_effect_gain_in(
                    &logi_wheel_core::tfsim::default_path(),
                    &key,
                    v.clamp(0, 100) as u8,
                ),
            );
        });
    }
    {
        let app_weak = app.as_weak();
        let games_cache = games_cache.clone();
        let wheel_caps_cell = wheel_caps_cell.clone();
        app.on_setup_sim_game_enabled(move |id, v| {
            let Some(app) = app_weak.upgrade() else { return };
            report_tf_write(
                &app,
                logi_wheel_core::tfsim::set_game_enabled_in(&logi_wheel_core::tfsim::default_path(), &id, v),
            );
            // Both titles sharing the id must show the fresh value.
            refresh_games(&app, &games_cache, &wheel_caps_cell);
        });
    }
    {
        let app_weak = app.as_weak();
        let games_cache = games_cache.clone();
        let wheel_caps_cell = wheel_caps_cell.clone();
        app.on_setup_sim_game_intensity(move |id, v| {
            let Some(app) = app_weak.upgrade() else { return };
            report_tf_write(
                &app,
                logi_wheel_core::tfsim::set_game_intensity_in(
                    &logi_wheel_core::tfsim::default_path(),
                    &id,
                    v.clamp(0, 100) as u8,
                ),
            );
            refresh_games(&app, &games_cache, &wheel_caps_cell);
        });
    }
    {
        // The rev-light style for texture-merge sessions: one launch.conf
        // key, then a games rebuild so every merge card's plan sentence
        // says the mode that was actually stored.
        let app_weak = app.as_weak();
        let games_cache = games_cache.clone();
        let wheel_caps_cell = wheel_caps_cell.clone();
        app.on_setup_set_rev_leds(move |index| {
            let Some(app) = app_weak.upgrade() else { return };
            let mode = logi_wheel_core::games::RevLeds::ALL
                .get(index.max(0) as usize)
                .copied()
                .unwrap_or_default();
            if let Err(e) = logi_wheel_core::launch::set_rev_leds(mode) {
                // The picker sits in the games section, so its failure
                // lands in that section's output panel.
                app.set_setup_shim_output(format!("launch.conf: {e}").into());
            }
            refresh_games(&app, &games_cache, &wheel_caps_cell);
        });
    }
    {
        let app_weak = app.as_weak();
        let tf_binary = tf_binary.clone();
        app.on_setup_tf_start_daemon(move || {
            // The button is disabled while unresolved, so this only races
            // a stale click; detached, like every helper spawn.
            let Some(bin) = tf_binary.clone() else { return };
            if let Ok(mut child) = std::process::Command::new(bin)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                // Reap the daemon whenever it exits: an un-reaped child
                // stays a zombie in our process table for the app's whole
                // lifetime (one parked thread is the cheapest cure).
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
            refresh_tf_daemon(app_weak.clone(), Some(true));
        });
    }
    {
        let app_weak = app.as_weak();
        app.on_setup_tf_stop_daemon(move || {
            if let Some(pid) = logi_wheel_core::tfsim::daemon_pid() {
                send_sigterm(pid);
            }
            refresh_tf_daemon(app_weak.clone(), Some(false));
        });
    }
    // The running sweep's pid, `None` while no sweep plays; the Stop
    // button reads it, the runner thread owns its lifecycle.
    let tf_sweep_pid: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));
    {
        let app_weak = app.as_weak();
        let tf_binary = tf_binary.clone();
        let tf_sweep_pid = tf_sweep_pid.clone();
        // Only ever fired from the consent dialog's Continue button.
        app.on_setup_tf_sweep(move || {
            let Some(app) = app_weak.upgrade() else { return };
            let Some(bin) = tf_binary.clone() else { return };
            if app.get_setup_tf_sweep_running() {
                return;
            }
            app.set_setup_tf_sweep_running(true);
            app.set_setup_tf_output("Running logi-tf-sim --sweep...".into());
            run_tf_sweep(app_weak.clone(), bin, tf_sweep_pid.clone());
        });
    }
    {
        let tf_sweep_pid = tf_sweep_pid.clone();
        app.on_setup_tf_sweep_stop(move || {
            // A stray click after the sweep finished finds the cell empty
            // and does nothing.
            if let Some(pid) = *tf_sweep_pid.lock().unwrap() {
                send_sigterm(pid);
            }
        });
    }

    // Test page: Rescan re-runs discovery (restarting the reader), and the
    // two sim callbacks only ever fire from the page's confirm dialog.
    {
        let app_weak = app.as_weak();
        let test_reader = test_reader.clone();
        let test_device = test_device.clone();
        let test_model = test_model.clone();
        let test_usb = test_usb.clone();
        app.on_test_rescan(move || {
            start_test_monitor(
                app_weak.clone(),
                test_reader.clone(),
                test_device.clone(),
                test_model.clone(),
                test_usb.clone(),
            );
        });
    }
    {
        let app_weak = app.as_weak();
        let test_device = test_device.clone();
        let test_model = test_model.clone();
        let test_sim_cancel = test_sim_cancel.clone();
        app.on_test_sim_constant(move || {
            let model = *test_model.lock().unwrap();
            run_test_sim(app_weak.clone(), &test_device, model, &test_sim_cancel, testio::SimKind::Force);
        });
    }
    {
        let app_weak = app.as_weak();
        let test_device = test_device.clone();
        let test_model = test_model.clone();
        let test_sim_cancel = test_sim_cancel.clone();
        app.on_test_sim_texture(move || {
            let model = *test_model.lock().unwrap();
            run_test_sim(app_weak.clone(), &test_device, model, &test_sim_cancel, testio::SimKind::Texture);
        });
    }
    {
        // The Stop button: flag the runner thread, which stops + erases
        // the effect within its poll tick and then resets the UI state
        // itself (its completion path). A stray click after the runner
        // already finished finds the cell empty and does nothing.
        let test_sim_cancel = test_sim_cancel.clone();
        app.on_test_sim_stop(move || {
            if let Some(cancel) = test_sim_cancel.lock().unwrap().as_ref() {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        });
    }

    worker.request(Request::LoadCategory(get(&current_category)));

    // Info is the startup category, and the live input monitor is normally
    // started by the category-change handler. Nothing changes category on
    // the way in, so start the reader here too, or the page would sit on
    // "Scanning /dev/input for the wheel..." forever.
    if get(&current_category) == Category::Info {
        start_test_monitor(
            app.as_weak(),
            test_reader.clone(),
            test_device.clone(),
            test_model.clone(),
            test_usb.clone(),
        );
    }

    let outcome = app.run();
    // The reader thread must not outlive the window (it holds an open fd
    // and a Weak<App> that would just go stale).
    stop_test_monitor(&test_reader);
    outcome
}

#[cfg(test)]
mod overlay_debug_tests {
    use super::{command_result, overlay_debug_from};

    #[test]
    fn new_only() {
        assert_eq!(overlay_debug_from(Some("12".to_string()), None), Some(12.0));
    }

    #[test]
    fn old_alias_only() {
        assert_eq!(overlay_debug_from(None, Some("34".to_string())), Some(34.0));
    }

    #[test]
    fn new_wins_when_both_set() {
        assert_eq!(overlay_debug_from(Some("1".to_string()), Some("2".to_string())), Some(1.0));
    }

    #[test]
    fn neither_set_is_inert() {
        assert_eq!(overlay_debug_from(None, None), None);
    }

    #[test]
    fn unparsable_value_falls_back_to_zero() {
        assert_eq!(overlay_debug_from(Some("nope".to_string()), None), Some(0.0));
    }

    use std::os::unix::process::ExitStatusExt;
    use std::process::{ExitStatus, Output};

    fn output(code: i32, stdout: &str, stderr: &str) -> Output {
        Output {
            // from_raw takes a wait status, where the exit code is the
            // second byte: 0 is success, 256 is exit code 1.
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    /// Removing TrueForce from a game put the installer's own terminal
    /// output into the panel where that game's row had been:
    ///
    /// ```text
    ///   uninstalled /home/…/steamapps/compatdata/1881200/pfx
    ///
    /// [exit status: exit status: 0]
    /// ```
    ///
    /// A success has nothing to report, and the doubled label came from
    /// wrapping `ExitStatus` (which Displays as "exit status: 0") in
    /// another "exit status:".
    #[test]
    fn a_successful_command_reports_a_sentence_not_its_stdout() {
        let out = output(0, "uninstalled /home/someone/.steam/…/pfx\n", "");
        let text = command_result(&out, "TrueForce files removed from this game.");
        assert_eq!(text, "TrueForce files removed from this game.");
        assert!(!text.contains("uninstalled"), "the tool's own words leaked into the UI");
        assert!(!text.contains("exit status"), "a success has no status worth showing");
    }

    /// A failure is the case where the process's own words are the only
    /// diagnostic there is, so they are kept in full.
    #[test]
    fn a_failed_command_keeps_its_output_and_says_so_once() {
        let out = output(1, "", "cannot write to prefix: Permission denied\n");
        let text = command_result(&out, "TrueForce files removed from this game.");
        assert!(text.contains("Permission denied"), "the reason must survive: {text:?}");
        assert_eq!(text.matches("exit status").count(), 1, "stuttered status in {text:?}");
    }

    /// A failure that says nothing still has to say something.
    #[test]
    fn a_silent_failure_still_reports_the_status() {
        let text = command_result(&output(2, "", ""), "Done.");
        assert!(text.starts_with("Failed"), "{text:?}");
        assert!(text.contains('2'), "the exit code is all there is to go on: {text:?}");
    }
}
