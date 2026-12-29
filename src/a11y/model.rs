//! What the accessibility tree says, and where that is in niri's layout (pure). A
//! toolkit reports an element's extents relative to its window (AT-SPI's WINDOW
//! coordinates); on Wayland its screen coordinates are meaningless. niri knows where the
//! window is, so an element's layout box is the window's place in the layout plus those
//! extents. That holds only when the toolkit's window origin is niri's window geometry,
//! which the frame guard checks: the frame's own WINDOW size must equal niri's
//! `window_size`. GTK 3 measures from its surface's shadow and Qt from inside its own
//! decorations, and both fail the guard with client-side decorations.

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use niri_ipc::{LogicalOutput, Output, Window, WindowLayout, Workspace};
use serde::Serialize;

use crate::coords::LayoutPt;

/// AT-SPI's roles, by number, in at-spi2-core 2.60's `AtspiRole` order, named in snake case.
const ROLES: [&str; 131] = [
    "invalid",
    "accelerator_label",
    "alert",
    "animation",
    "arrow",
    "calendar",
    "canvas",
    "check_box",
    "check_menu_item",
    "color_chooser",
    "column_header",
    "combo_box",
    "date_editor",
    "desktop_icon",
    "desktop_frame",
    "dial",
    "dialog",
    "directory_pane",
    "drawing_area",
    "file_chooser",
    "filler",
    "focus_traversable",
    "font_chooser",
    "frame",
    "glass_pane",
    "html_container",
    "icon",
    "image",
    "internal_frame",
    "label",
    "layered_pane",
    "list",
    "list_item",
    "menu",
    "menu_bar",
    "menu_item",
    "option_pane",
    "page_tab",
    "page_tab_list",
    "panel",
    "password_text",
    "popup_menu",
    "progress_bar",
    "button",
    "radio_button",
    "radio_menu_item",
    "root_pane",
    "row_header",
    "scroll_bar",
    "scroll_pane",
    "separator",
    "slider",
    "spin_button",
    "split_pane",
    "status_bar",
    "table",
    "table_cell",
    "table_column_header",
    "table_row_header",
    "tearoff_menu_item",
    "terminal",
    "text",
    "toggle_button",
    "tool_bar",
    "tool_tip",
    "tree",
    "tree_table",
    "unknown",
    "viewport",
    "window",
    "extended",
    "header",
    "footer",
    "paragraph",
    "ruler",
    "application",
    "autocomplete",
    "editbar",
    "embedded",
    "entry",
    "chart",
    "caption",
    "document_frame",
    "heading",
    "page",
    "section",
    "redundant_object",
    "form",
    "link",
    "input_method_window",
    "table_row",
    "tree_item",
    "document_spreadsheet",
    "document_presentation",
    "document_text",
    "document_web",
    "document_email",
    "comment",
    "list_box",
    "grouping",
    "image_map",
    "notification",
    "info_bar",
    "level_bar",
    "title_bar",
    "block_quote",
    "audio",
    "video",
    "definition",
    "article",
    "landmark",
    "log",
    "marquee",
    "math",
    "rating",
    "timer",
    "static",
    "math_fraction",
    "math_root",
    "subscript",
    "superscript",
    "description_list",
    "description_term",
    "description_value",
    "footnote",
    "content_deletion",
    "content_insertion",
    "mark",
    "suggestion",
    "push_button_menu",
    "switch",
];
/// AT-SPI's states, by bit, in `AtspiStateType` order, named in snake case.
const STATES: [&str; 44] = [
    "invalid",
    "active",
    "armed",
    "busy",
    "checked",
    "collapsed",
    "defunct",
    "editable",
    "enabled",
    "expandable",
    "expanded",
    "focusable",
    "focused",
    "has_tooltip",
    "horizontal",
    "iconified",
    "modal",
    "multi_line",
    "multiselectable",
    "opaque",
    "pressed",
    "resizable",
    "selectable",
    "selected",
    "sensitive",
    "showing",
    "single_line",
    "stale",
    "transient",
    "vertical",
    "visible",
    "manages_descendants",
    "indeterminate",
    "required",
    "truncated",
    "animated",
    "invalid_entry",
    "supports_autocompletion",
    "selectable_text",
    "is_default",
    "visited",
    "checkable",
    "has_popup",
    "read_only",
];

/// A role's name, or `unknown` for a number newer than this table.
pub(crate) fn role_name(role: u32) -> &'static str {
    usize::try_from(role)
        .ok()
        .and_then(|index| ROLES.get(index))
        .copied()
        .unwrap_or("unknown")
}

/// Whether `name` is a role this table knows, for checking a `role` argument.
pub(crate) fn is_role(name: &str) -> bool {
    ROLES.contains(&name)
}

/// What a compact `elements` line says for an element without `sensitive`, which AT-SPI
/// has no state for.
pub(crate) const DISABLED: &str = "disabled";

/// Whether `name` is a `state` argument: a name `States::names` gives, or `DISABLED`.
pub(crate) fn is_state(name: &str) -> bool {
    name == DISABLED || STATES.contains(&name)
}

/// An AT-SPI state, by its bit in the state set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Defunct = 6,
    Editable = 7,
    Showing = 25,
    Visible = 30,
}

/// A state set as `Accessible.GetState` returns it: two 32-bit words, low bits first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct States(u64);

impl States {
    pub(crate) fn from_words(words: &[u32]) -> Self {
        let word = |index: usize| u64::from(words.get(index).copied().unwrap_or(0));
        Self(word(0) | (word(1) << 32))
    }

    pub(crate) const fn has(self, state: State) -> bool {
        self.0 & (1 << state as u64) != 0
    }

    /// The set of the one state `names` gives `name`, for checking a `state` argument.
    pub(crate) fn named(name: &str) -> Option<Self> {
        let bit = STATES.iter().position(|state| *state == name)?;
        Some(Self(1 << bit))
    }

    /// Whether every state of `wanted` is set.
    pub(crate) const fn holds(self, wanted: Self) -> bool {
        self.0 & wanted.0 == wanted.0
    }

    /// Whether any state of `other` is set.
    const fn any(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    /// The names of the states set, in bit order. Bits past the table are left out.
    pub(crate) fn names(self) -> Vec<&'static str> {
        STATES
            .iter()
            .enumerate()
            .filter(|(bit, _)| self.0 & (1 << bit) != 0)
            .map(|(_, name)| *name)
            .collect()
    }

    /// The names of the states set now but not `before`, then of those cleared since.
    pub(crate) fn changes(self, before: Self) -> (Vec<&'static str>, Vec<&'static str>) {
        (
            Self(self.0 & !before.0).names(),
            Self(before.0 & !self.0).names(),
        )
    }
}

/// A rectangle as `Component.GetExtents` returns it: in logical pixels, but for a
/// Chromium page's objects, which `page_unit` tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct Extents {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

/// A rectangle in niri's layout space, in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(crate) struct LayoutBox {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) width: f64,
    pub(crate) height: f64,
}

impl LayoutBox {
    pub(crate) const fn centre(self) -> LayoutPt {
        LayoutPt {
            x: self.width.mul_add(0.5, self.x),
            y: self.height.mul_add(0.5, self.y),
        }
    }

    pub(crate) fn contains(self, point: LayoutPt) -> bool {
        (self.x..self.x + self.width).contains(&point.x)
            && (self.y..self.y + self.height).contains(&point.y)
    }
}

/// Why an element has no layout box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Unmappable {
    /// The window's accessible frame isn't the size niri gives the window, so the
    /// toolkit's window coordinates start elsewhere.
    FrameSizeMismatch,
    /// The element isn't showing and visible, its floating window's workspace isn't the
    /// one shown on its output, or niri's overview is open.
    NotShowing,
    /// A fullscreen window covers the element's floating window: niri hides a workspace's
    /// floating windows while its active window is a fullscreen tiled one.
    #[serde(rename = "not_showing")]
    Covered,
    /// Another floating window on the element's workspace lies over the element's centre,
    /// above or below its own: niri 26.04 doesn't report which floating window is on top.
    #[serde(rename = "not_showing")]
    Overlapped,
    /// niri switched a workspace, opened or closed the overview, or moved, resized,
    /// floated or opened the element's window a moment ago, or changed what is shown since
    /// the element was placed, so the view may still be moving. Only an aim gives it.
    #[serde(rename = "not_showing")]
    Moving,
    /// niri moved or resized the element's window again within the settle interval of
    /// the time before, so it may keep moving and waiting may not help. Only an aim gives
    /// it.
    #[serde(rename = "not_showing")]
    Restless,
    /// The element is in a web page whose extents are in a unit the server can't tell: its
    /// document is neither the size and place of the object that holds it nor those times
    /// the output's scale.
    PageScaleUnknown,
    /// The window is tiled: niri 26.04 gives only floating windows a place in their
    /// workspace's view, so where a tiled one is on screen isn't known.
    Tiled,
    /// The element's centre is off its window's output: niri lets a floating window
    /// reach past its output's edge, and shows that part nowhere.
    #[serde(rename = "not_showing")]
    OffOutput,
    /// The element's centre is outside its web page's document, as under a browser's
    /// toolbar once the page is scrolled: Chromium hides a web object only when nothing of
    /// it is left in the page.
    #[serde(rename = "not_showing")]
    OffPage,
    /// The element has no area.
    Empty,
    /// The element's centre is outside the screenshot the pointer aims through.
    OutsideScreenshot,
    /// The screenshot the pointer aims through is of another output than the element's
    /// window. Only an aim gives it.
    #[serde(rename = "outside_screenshot")]
    OtherOutput,
}

/// Where a placed window's geometry starts in the layout, and the output it is shown on.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Origin {
    pub(crate) at: LayoutPt,
    /// The output's name.
    pub(crate) output: String,
    /// The output's place and size in the layout.
    pub(crate) area: LogicalOutput,
    /// The tiles of the other floating windows on the window's workspace, in the layout.
    /// niri 26.04 reports no stacking order, and the active one isn't always on top, so any
    /// of them may cover the window.
    pub(crate) floating: Vec<LayoutBox>,
}

/// What niri reports for the call about where windows are shown: its workspaces, its
/// outputs, its other windows, and whether the overview is open.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Scene<'a> {
    pub(crate) workspaces: &'a [Workspace],
    pub(crate) outputs: &'a BTreeMap<String, Output>,
    pub(crate) windows: &'a [Window],
    pub(crate) overview_open: bool,
}

/// Where `window`'s geometry starts in the layout and the output it is shown on, from the
/// `scene` niri reports, or why that isn't known. A tile in the scrolling layout is never placed (`Tiled`), wherever its
/// workspace is, even on no output: niri 26.04 gives it no place, and a place derived from
/// where the view is heading would be wrong while the view scrolls. A floating window is
/// placed only on the active workspace of its output (`NotShowing` otherwise, on no output
/// too): niri reports its place on every workspace, shown or not, and the shown
/// workspace's windows are where a hidden one's would be. Nor while the overview is open,
/// which zooms the workspaces out and leaves that place as it was, nor while a fullscreen
/// window covers it (`Covered`). The tiles of the workspace's other floating windows come
/// with it, for `place` to keep elements under them unplaced.
pub(crate) fn origin(window: &Window, scene: &Scene<'_>) -> Result<Origin, Unmappable> {
    if window.layout.pos_in_scrolling_layout.is_some() {
        return Err(Unmappable::Tiled);
    }
    if scene.overview_open {
        return Err(Unmappable::NotShowing);
    }
    let workspace = window
        .workspace_id
        .and_then(|id| scene.workspaces.iter().find(|workspace| workspace.id == id))
        .filter(|workspace| workspace.is_active)
        .ok_or(Unmappable::NotShowing)?;
    let (name, area) = workspace
        .output
        .as_ref()
        .and_then(|name| Some((name, scene.outputs.get(name)?.logical?)))
        .ok_or(Unmappable::NotShowing)?;
    if covered(workspace, &area, scene.windows) {
        return Err(Unmappable::Covered);
    }
    let floating = scene
        .windows
        .iter()
        .filter(|other| other.id != window.id && other.workspace_id == window.workspace_id)
        .filter_map(|other| floating_tile(&area, other))
        .collect();
    Ok(Origin {
        at: window_origin(&area, &window.layout)?,
        output: name.clone(),
        area,
        floating,
    })
}

/// Where `window`'s tile is in the layout, on the output whose layout area is `output`,
/// if it floats and niri gives it a place.
pub(crate) fn floating_tile(output: &LogicalOutput, window: &Window) -> Option<LayoutBox> {
    if window.layout.pos_in_scrolling_layout.is_some() {
        return None;
    }
    tile(output, &window.layout)
}

/// Where a floating window's tile is in the layout, if niri gives it a place.
fn tile(output: &LogicalOutput, layout: &WindowLayout) -> Option<LayoutBox> {
    let (x, y) = layout.tile_pos_in_workspace_view?;
    let (width, height) = layout.tile_size;
    Some(LayoutBox {
        x: f64::from(output.x) + x,
        y: f64::from(output.y) + y,
        width,
        height,
    })
}

/// Whether `workspace`'s active window hides its floating windows (`hides_floating`).
fn covered(workspace: &Workspace, output: &LogicalOutput, windows: &[Window]) -> bool {
    windows
        .iter()
        .filter(|window| Some(window.id) == workspace.active_window_id)
        .any(|window| hides_floating(output, window))
}

/// Whether `active`, a workspace's active window, is a tiled one as large as `output`, as
/// a fullscreen window is. niri then draws none of the workspace's floating windows and
/// sends the pointer to the fullscreen one (`Workspace::is_floating_visible`). IPC doesn't
/// say whether a window is fullscreen, so a tiled window that fills the output some other
/// way counts too, and so does one whose workspace niri shows its floating windows above.
pub(crate) fn hides_floating(output: &LogicalOutput, active: &Window) -> bool {
    let (width, height) = active.layout.tile_size;
    active.layout.pos_in_scrolling_layout.is_some()
        && width >= f64::from(output.width) - 1.0
        && height >= f64::from(output.height) - 1.0
}

/// Where a floating window's geometry starts in the layout: the output's origin, plus the
/// tile's place in the workspace's view, plus the window's offset in its tile.
fn window_origin(output: &LogicalOutput, layout: &WindowLayout) -> Result<LayoutPt, Unmappable> {
    let (tile_x, tile_y) = layout
        .tile_pos_in_workspace_view
        .ok_or(Unmappable::NotShowing)?;
    let (offset_x, offset_y) = layout.window_offset_in_tile;
    Ok(LayoutPt {
        x: f64::from(output.x) + tile_x + offset_x,
        y: f64::from(output.y) + tile_y + offset_y,
    })
}

/// The frame guard: the frame's WINDOW extents are niri's window size, give or take a
/// pixel of rounding.
pub(crate) const fn frame_fits(frame: Extents, window_size: (i32, i32)) -> bool {
    (frame.width - window_size.0).abs() <= 1 && (frame.height - window_size.1).abs() <= 1
}

/// The web page an element is in: the WINDOW extents of the outermost `document_web` at
/// or above it, and of the object that holds that document, each `None` without a
/// Component interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Page {
    pub(crate) document: Option<Extents>,
    pub(crate) container: Option<Extents>,
}

/// How many of the element's units make a logical pixel on an output at `scale`: 1 for
/// an element in no page. Chromium gives its own views, the frame among them, in logical
/// pixels, but a web page and everything in it, its frames' pages too, in the output's
/// pixels: the place in the frame times the scale. Nothing on the bus names the unit, but a
/// page's document has the size and place of the view that holds it, so its extents tell:
/// the container's own in logical pixels, or the container's times `scale` in the output's
/// (docs/decisions.md). At scale 1 the two units are one. A document that is neither, or
/// both, or that has no extents, leaves the unit unknown.
pub(crate) fn page_unit(page: Option<Page>, scale: f64) -> Result<f64, Unmappable> {
    let Some(page) = page else {
        return Ok(1.0);
    };
    if (scale - 1.0).abs() < f64::EPSILON {
        return Ok(1.0);
    }
    let (Some(document), Some(container)) = (page.document, page.container) else {
        return Err(Unmappable::PageScaleUnknown);
    };
    match (
        times(document, container, 1.0),
        times(document, container, scale),
    ) {
        (true, false) => Ok(1.0),
        (false, true) => Ok(scale),
        _ => Err(Unmappable::PageScaleUnknown),
    }
}

/// Whether `document` is `container` times `by`, give or take a pixel of rounding, and
/// `container` has an area.
fn times(document: Extents, container: Extents, by: f64) -> bool {
    let near =
        |part: i32, whole: i32| (f64::from(whole).mul_add(-by, f64::from(part))).abs() <= 1.0;
    container.width > 0
        && container.height > 0
        && near(document.x, container.x)
        && near(document.y, container.y)
        && near(document.width, container.width)
        && near(document.height, container.height)
}

/// What decides whether an element can be aimed at.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Placement {
    pub(crate) states: States,
    pub(crate) extents: Extents,
    pub(crate) frame_fits: bool,
    pub(crate) origin: Result<Origin, Unmappable>,
    /// The web page it is in, if any.
    pub(crate) page: Option<Page>,
}

/// The element's box in the layout, or why it has none: its extents, in its page's unit
/// (`page_unit`) when it is in one, from the window's origin.
pub(crate) fn place(placement: Placement) -> Result<LayoutBox, Unmappable> {
    let Placement {
        states,
        extents,
        frame_fits,
        origin,
        page,
    } = placement;
    if !(states.has(State::Showing) && states.has(State::Visible)) {
        return Err(Unmappable::NotShowing);
    }
    if extents.width <= 0 || extents.height <= 0 {
        return Err(Unmappable::Empty);
    }
    if !frame_fits {
        return Err(Unmappable::FrameSizeMismatch);
    }
    let origin = origin?;
    let unit = page_unit(page, origin.area.scale)?;
    let found = laid(origin.at, extents, unit);
    let centre = found.centre();
    if !on(&origin.area, centre) {
        return Err(Unmappable::OffOutput);
    }
    let document = page.and_then(|page| page.document);
    if document.is_some_and(|document| !laid(origin.at, document, unit).contains(centre)) {
        return Err(Unmappable::OffPage);
    }
    if origin.floating.iter().any(|tile| tile.contains(centre)) {
        return Err(Unmappable::Overlapped);
    }
    Ok(found)
}

/// `extents`, in `unit`s to the logical pixel, from the window's origin `at`.
fn laid(at: LayoutPt, extents: Extents, unit: f64) -> LayoutBox {
    LayoutBox {
        x: at.x + f64::from(extents.x) / unit,
        y: at.y + f64::from(extents.y) / unit,
        width: f64::from(extents.width) / unit,
        height: f64::from(extents.height) / unit,
    }
}

/// Whether `point` lies on the output whose layout area is `area`.
fn on(area: &LogicalOutput, point: LayoutPt) -> bool {
    let (x, y) = (f64::from(area.x), f64::from(area.y));
    (x..x + f64::from(area.width)).contains(&point.x)
        && (y..y + f64::from(area.height)).contains(&point.y)
}

/// One of an application's top-level frames.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Frame<'a> {
    pub(crate) extents: Extents,
    /// The frame's accessible name, which toolkits set to the window title.
    pub(crate) name: &'a str,
}

/// The frame that is niri's window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Picked {
    /// The frame at this index passes the frame guard.
    Fits(usize),
    /// The application's only frame, or the only one with the window's title, fails it.
    Mismatch(usize),
}

/// One of niri's windows of the application, as frames are matched to it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Shape<'a> {
    pub(crate) size: (i32, i32),
    pub(crate) title: Option<&'a str>,
}

/// Why no frame is niri's window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoFrame {
    /// The application has no frames.
    None,
    /// Several frames fit, and the title doesn't tell them apart.
    Ambiguous(usize),
    /// The frame of the window's size doesn't have the window's title, and another frame
    /// does: the size and the title point at different frames.
    Contradicted,
    /// Another of the application's windows could be the picked frame as well: no other
    /// frame has its size, and the titles don't tell the two windows apart.
    Shared,
}

/// Picks the frame that is niri's `window` among an application's frames, deciding for
/// the app's `others` windows together: the one that passes the frame guard, or failing
/// that the only frame. When several qualify, only the one whose name is the window's
/// title is taken. A size match never overrides the title: a frame of the window's size
/// without its title, beside another frame with it, is `Contradicted`, as when the
/// window's own frame is larger, with client-side decorations, and another window of the
/// app happens to have its size. Nor does it bind a frame another window could own, with
/// the same title or one of the titles unknown, as two "Untitled" documents are: that is
/// `Shared`.
pub(crate) fn pick_frame(
    frames: &[Frame<'_>],
    window: Shape<'_>,
    others: &[Shape<'_>],
) -> Result<Picked, NoFrame> {
    let fitting: Vec<usize> = (0..frames.len())
        .filter(|&index| {
            frames
                .get(index)
                .is_some_and(|frame| frame_fits(frame.extents, window.size))
        })
        .collect();
    let picked = if fitting.is_empty() {
        let all: Vec<usize> = (0..frames.len()).collect();
        Picked::Mismatch(only(frames, &all, window.title)?)
    } else {
        let picked = only(frames, &fitting, window.title)?;
        if titled_elsewhere(frames, picked, window.title) {
            return Err(NoFrame::Contradicted);
        }
        Picked::Fits(picked)
    };
    let (Picked::Fits(index) | Picked::Mismatch(index)) = picked;
    if shared(frames, index, window.title, others) {
        return Err(NoFrame::Shared);
    }
    Ok(picked)
}

/// Whether the frame at `picked` lacks `title` while another frame has it.
fn titled_elsewhere(frames: &[Frame<'_>], picked: usize, title: Option<&str>) -> bool {
    let Some(title) = title else {
        return false;
    };
    let named = |index: usize| frames.get(index).is_some_and(|frame| frame.name == title);
    !named(picked) && (0..frames.len()).any(named)
}

/// Whether another window of the app could be the frame at `picked` instead of the
/// window titled `title`. Only `others` whose titles are the same or unknown count. For
/// each of their sizes, when more of them have that size, within a pixel, than other frames
/// fit it, one of them has no frame of its own and could be the picked one.
fn shared(frames: &[Frame<'_>], picked: usize, title: Option<&str>, others: &[Shape<'_>]) -> bool {
    let alike: Vec<(i32, i32)> = others
        .iter()
        .filter(|other| match (title, other.title) {
            (Some(title), Some(other)) => title == other,
            _ => true,
        })
        .map(|other| other.size)
        .collect();
    alike.iter().any(|&size| {
        // Within a pixel, as the frame guard counts sizes, so tiled siblings whose heights
        // round apart count as one size.
        let need = alike
            .iter()
            .filter(|other| (other.0 - size.0).abs() <= 1 && (other.1 - size.1).abs() <= 1)
            .count();
        let have = frames
            .iter()
            .enumerate()
            .filter(|(index, frame)| *index != picked && frame_fits(frame.extents, size))
            .count();
        need > have
    })
}

/// The one candidate, or the one whose name is `title`.
fn only(frames: &[Frame<'_>], candidates: &[usize], title: Option<&str>) -> Result<usize, NoFrame> {
    match candidates {
        [] => Err(NoFrame::None),
        [one] => Ok(*one),
        several => {
            let titled: Vec<usize> = several
                .iter()
                .copied()
                .filter(|&index| {
                    frames
                        .get(index)
                        .is_some_and(|frame| title.is_some_and(|title| frame.name == title))
                })
                .collect();
            match titled.as_slice() {
                [one] => Ok(*one),
                _ => Err(NoFrame::Ambiguous(several.len())),
            }
        }
    }
}

/// The `elements` filters: an exact role name, text the name contains, ignoring case, and
/// whether only interactive elements count; and for `wait_for`, states the element has.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Filter {
    pub(crate) role: Option<String>,
    /// Lowercased.
    name_contains: Option<String>,
    /// Only elements with actions or editable text, unless a role was asked for.
    pub(crate) interactive_only: bool,
    /// States the element has, and states it lacks.
    states: States,
    lacking: States,
}

impl Filter {
    pub(crate) fn new(
        role: Option<String>,
        name_contains: Option<&str>,
        interactive_only: bool,
    ) -> Self {
        Self {
            role,
            name_contains: name_contains.map(str::to_lowercase),
            interactive_only,
            states: States::default(),
            lacking: States::default(),
        }
    }

    /// The same filter, for elements that have the state named `name` too, or with
    /// `DISABLED`, that lack `sensitive`; none when `is_state` refuses `name`.
    pub(crate) fn with_state(mut self, name: &str) -> Option<Self> {
        if name == DISABLED {
            self.lacking = States::named("sensitive")?;
        } else {
            self.states = States::named(name)?;
        }
        Some(self)
    }

    pub(crate) fn matches(&self, role: &str, name: &str, states: States) -> bool {
        states.holds(self.states)
            && !states.any(self.lacking)
            && self.role.as_deref().is_none_or(|wanted| wanted == role)
            && self
                .name_contains
                .as_deref()
                .is_none_or(|part| name.to_lowercase().contains(part))
    }
}

/// An element as a ref keeps it, to check again before aiming at it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Kept {
    pub(crate) role: u32,
    pub(crate) window: u64,
    pub(crate) pid: i32,
    /// The action names it listed, which `activate_element` chooses from.
    pub(crate) actions: Vec<String>,
    /// Where it was in its window's tree, to tell it apart from another object that took
    /// its path, as a virtualized list reuses its rows: each object from the frame's child
    /// down to the element, the element last. Never logged or returned.
    pub(crate) lineage: Vec<Link>,
    /// Whether the record it acts on is bound to the ref. Never logged or returned.
    pub(crate) row: Row,
}

/// How a ref is bound to the record its element acts on, as a list's `Delete` button
/// acts on its row's record, from the nearest row around it: a list item, table row or
/// tree item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Row {
    /// The lineage binds it: its row has a name, which the lineage keeps as it keeps every
    /// name above the element, or it sits in no row and no other element of the whole
    /// tree has its role and name.
    Lineage,
    /// It is a named row itself, so its own name is compared for the pointer tools too.
    Own,
    /// Nothing on the bus binds it to a record, so the ref is never acted on.
    Unbound(Unbound),
}

/// Why nothing binds a ref to its record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Unbound {
    /// Its row has no name.
    UnnamedRow,
    /// It sits in no row, and other elements read have its role and name, as when a
    /// toolkit puts a list's rows on the bus without containers.
    Repeated,
    /// It sits in no row, and the walk didn't read the whole tree, since it was cut short
    /// or a node was gone before it was read, so it can't tell whether another element has
    /// its role and name.
    CutShort,
}

/// One object on the way from a window's frame down to an element: its path, its index
/// among its parent's children, and its accessible name's hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Link {
    pub(crate) path: String,
    pub(crate) index: i32,
    pub(crate) name: NameHash,
}

/// A hash of an accessible name, to tell whether the name changed without keeping it.
/// Kept in memory only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NameHash(u64);

impl NameHash {
    pub(crate) fn of(name: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        name.hash(&mut hasher);
        Self(hasher.finish())
    }
}

/// The element and its window as they are now.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Fresh {
    pub(crate) role: u32,
    pub(crate) placement: Placement,
}

/// Why a ref can't be aimed at any more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refused {
    /// The element is gone or is now something else.
    Stale(String),
    Unmappable(Unmappable),
}

/// Checks a kept element against how it is now: the same role, then a layout box.
pub(crate) fn recheck(kept: &Kept, fresh: Fresh) -> Result<LayoutBox, Refused> {
    if fresh.role != kept.role {
        return Err(Refused::Stale(format!(
            "the element was a {} and is now a {}",
            role_name(kept.role),
            role_name(fresh.role)
        )));
    }
    place(fresh.placement).map_err(Refused::Unmappable)
}

#[cfg(test)]
mod tests {
    use niri_ipc::Transform;

    use super::*;

    const SHOWN: States = States((1 << 25) | (1 << 30));

    fn output(x: i32, y: i32, scale: f64) -> LogicalOutput {
        LogicalOutput {
            x,
            y,
            width: 960,
            height: 720,
            scale,
            transform: Transform::Flipped180,
        }
    }

    fn layout(tile: Option<(f64, f64)>, offset: (f64, f64)) -> WindowLayout {
        WindowLayout {
            pos_in_scrolling_layout: None,
            tile_size: (400.0, 300.0),
            window_size: (400, 300),
            tile_pos_in_workspace_view: tile,
            window_offset_in_tile: offset,
        }
    }

    const fn extents(x: i32, y: i32, width: i32, height: i32) -> Extents {
        Extents {
            x,
            y,
            width,
            height,
        }
    }

    /// A placement whose window starts at `origin` on an output far larger than any test's
    /// boxes.
    fn placement(extents: Extents, origin: Result<LayoutPt, Unmappable>) -> Placement {
        let area = LogicalOutput {
            x: -10_000,
            y: -10_000,
            width: 20_000,
            height: 20_000,
            ..output(0, 0, 1.0)
        };
        Placement {
            states: SHOWN,
            extents,
            frame_fits: true,
            origin: origin.map(|at| Origin {
                at,
                output: "DP-1".to_owned(),
                area,
                floating: Vec::new(),
            }),
            page: None,
        }
    }

    #[test]
    fn a_box_is_the_windows_place_in_the_layout_plus_its_window_extents() {
        // GTK 4 with CSD at scale 1: the Primary button, its tile at (20, 54).
        let origin = window_origin(&output(0, 0, 1.0), &layout(Some((20.0, 54.0)), (0.0, 0.0)));
        let primary = place(placement(extents(40, 109, 320, 34), origin)).unwrap();
        assert_eq!(
            primary,
            LayoutBox {
                x: 60.0,
                y: 163.0,
                width: 320.0,
                height: 34.0
            }
        );
        assert_eq!(primary.centre(), LayoutPt { x: 220.0, y: 180.0 });
    }

    #[test]
    fn fractional_tile_positions_offsets_and_output_origins_carry_through() {
        // At scale 1.5 niri places tiles at fractional logical positions.
        let origin = window_origin(
            &output(-1280, 100, 1.5),
            &layout(Some((57.333_333, 65.333_333)), (1.5, 2.25)),
        )
        .unwrap();
        let found = place(placement(extents(40, 70, 320, 34), Ok(origin))).unwrap();
        assert!((found.x - (-1280.0 + 57.333_333 + 1.5 + 40.0)).abs() < 1e-9);
        assert!((found.y - (100.0 + 65.333_333 + 2.25 + 70.0)).abs() < 1e-9);
        assert!((found.centre().x - (found.x + 160.0)).abs() < 1e-9);
    }

    /// An element of a floating window whose tile is at `tile`, on a 1280x720 output at
    /// `scale`, as in the nested runs.
    fn floating(extents: Extents, tile: (f64, f64), scale: f64, page: Option<Page>) -> Placement {
        let area = LogicalOutput {
            width: 1280,
            height: 720,
            ..output(0, 0, scale)
        };
        Placement {
            states: SHOWN,
            extents,
            frame_fits: true,
            origin: Ok(Origin {
                at: LayoutPt {
                    x: tile.0,
                    y: tile.1,
                },
                output: "winit".to_owned(),
                area,
                floating: Vec::new(),
            }),
            page,
        }
    }

    const fn page(document: Extents, container: Extents) -> Page {
        Page {
            document: Some(document),
            container: Some(container),
        }
    }

    /// A nested run's floating window: the output's scale, where its tile was, the page's
    /// document and the view holding it, the field's extents, and the field where the
    /// screenshot showed it, in the layout.
    struct Measured {
        scale: f64,
        tile: (f64, f64),
        document: Extents,
        container: Extents,
        field: Extents,
        shown: (f64, f64, f64, f64),
    }

    /// Helium 0.19.2.1's, then Chrome for Testing 153's, whose infobar puts the page 56
    /// pixels down.
    const MEASURED: [Measured; 8] = [
        Measured {
            scale: 1.0,
            tile: (66.0, 66.0),
            document: extents(0, 0, 616, 654),
            container: extents(0, 0, 616, 654),
            field: extents(40, 40, 200, 30),
            shown: (106.0, 106.0, 200.0, 30.0),
        },
        Measured {
            scale: 1.25,
            tile: (66.4, 65.6),
            document: extents(0, 0, 610, 638),
            container: extents(0, 0, 488, 510),
            field: extents(50, 50, 250, 38),
            shown: (106.4, 105.6, 200.0, 30.4),
        },
        Measured {
            scale: 1.5,
            tile: (66.0, 66.0),
            document: extents(0, 0, 603, 621),
            container: extents(0, 0, 402, 414),
            field: extents(60, 60, 300, 45),
            shown: (106.0, 106.67, 200.0, 29.33),
        },
        Measured {
            scale: 2.0,
            tile: (66.0, 66.0),
            document: extents(0, 0, 592, 588),
            container: extents(0, 0, 296, 294),
            field: extents(80, 80, 400, 60),
            shown: (106.0, 106.0, 200.0, 30.0),
        },
        Measured {
            scale: 1.0,
            tile: (66.0, 66.0),
            document: extents(0, 56, 616, 598),
            container: extents(0, 56, 616, 598),
            field: extents(40, 96, 200, 30),
            shown: (106.0, 162.0, 200.0, 30.0),
        },
        Measured {
            scale: 1.25,
            tile: (66.4, 65.6),
            document: extents(0, 70, 610, 568),
            container: extents(0, 56, 488, 454),
            field: extents(50, 120, 250, 38),
            shown: (106.4, 161.6, 200.0, 30.4),
        },
        Measured {
            scale: 1.5,
            tile: (66.0, 66.0),
            document: extents(0, 84, 603, 537),
            container: extents(0, 56, 402, 358),
            field: extents(60, 144, 300, 45),
            shown: (106.0, 162.67, 200.0, 29.33),
        },
        Measured {
            scale: 2.0,
            tile: (66.0, 66.0),
            document: extents(0, 112, 592, 476),
            container: extents(0, 56, 296, 238),
            field: extents(80, 192, 400, 60),
            shown: (106.0, 162.0, 200.0, 30.0),
        },
    ];

    // The bug: with server-side decorations Chromium's frame is the window's size, so the
    // frame guard passed, and its page's extents, in the output's pixels, were placed as
    // logical ones. At scale 1.5 the field the screenshot showed at (106, 106.67) 200x29.33
    // was listed at (126, 126) 300x45, and a click by its ref landed below it.
    #[test]
    fn a_pages_elements_are_placed_where_the_screenshot_shows_them_at_every_scale() {
        for run in MEASURED {
            let page = Some(page(run.document, run.container));
            let found = place(floating(run.field, run.tile, run.scale, page)).unwrap();
            let (x, y, width, height) = run.shown;
            for (got, want) in [
                (found.x, x),
                (found.y, y),
                (found.width, width),
                (found.height, height),
            ] {
                assert!((got - want).abs() <= 1.0, "{}: {found:?}", run.scale);
            }
        }
    }

    // Chromium leaves a web object `showing` until nothing of it is left in the page, so a
    // link scrolled half under a browser's toolbar was placed with its centre on the
    // toolbar, where a click by its ref would land. At every scale and frame shape
    // measured, a field whose centre is a pixel above or left of its document is refused,
    // and one a pixel inside is placed.
    #[test]
    fn a_pages_element_whose_centre_is_outside_the_page_is_never_placed() {
        for run in MEASURED {
            let page = Some(page(run.document, run.container));
            let (top, left) = (run.document.y, run.document.x);
            let (half_height, half_width) = (run.field.height / 2, run.field.width / 2);
            for (y, x, refused) in [
                (
                    top - half_height - 1,
                    run.field.x,
                    Some(Unmappable::OffPage),
                ),
                (
                    run.field.y,
                    left - half_width - 1,
                    Some(Unmappable::OffPage),
                ),
                (top - half_height + 1, run.field.x, None),
                (run.field.y, left - half_width + 1, None),
            ] {
                let field = Extents { x, y, ..run.field };
                let found = place(floating(field, run.tile, run.scale, page));
                assert_eq!(found.err(), refused, "{}", run.scale);
            }
        }
    }

    // Chromium's own views, outside any page, stay in logical pixels at every scale: Chrome
    // for Testing's infobar link at 245,16 141x23 in a window 402 wide at scale 1.5.
    // Dividing every element's extents by the scale would move such a control to two
    // thirds of its distance from the window's corner.
    #[test]
    fn an_element_outside_any_page_keeps_its_logical_pixels() {
        let link = place(floating(extents(245, 16, 141, 23), (66.0, 66.0), 1.5, None)).unwrap();
        assert_eq!(
            link,
            LayoutBox {
                x: 311.0,
                y: 82.0,
                width: 141.0,
                height: 23.0
            }
        );
    }

    // Where the page's unit can't be told, its elements get no box rather than a guess: a
    // document narrower than its view in either unit; one with no extents; and a view so
    // small both units fit. A box from the wrong unit would send a click elsewhere.
    #[test]
    fn a_page_whose_unit_cant_be_told_is_never_placed() {
        let container = extents(0, 56, 402, 358);
        let field = extents(60, 144, 300, 45);
        let unknown = [
            Some(page(extents(0, 84, 360, 537), container)),
            Some(page(extents(0, 56, 300, 358), container)),
            Some(Page {
                document: None,
                container: Some(container),
            }),
            Some(Page {
                document: Some(extents(0, 84, 603, 537)),
                container: None,
            }),
            Some(page(extents(0, 0, 0, 0), extents(0, 0, 0, 0))),
            Some(page(extents(0, 0, 3, 3), extents(0, 0, 2, 2))),
        ];
        for page in unknown {
            assert_eq!(
                place(floating(field, (66.0, 66.0), 1.5, page)),
                Err(Unmappable::PageScaleUnknown),
                "{page:?}"
            );
            // At scale 1 both units are one, so nothing about the page needs telling.
            assert_ne!(
                place(floating(field, (66.0, 66.0), 1.0, page)),
                Err(Unmappable::PageScaleUnknown),
                "{page:?}"
            );
        }
    }

    // With client-side decorations Chromium's frame is larger than the window by its
    // shadow, 32 by 42 pixels in every run, and where the window starts in it isn't on the
    // bus, so the frame guard still refuses, though the page's unit is known: Helium at
    // scale 1.5, its frame 434x456 for a 402x414 window.
    #[test]
    fn a_page_in_a_frame_with_client_side_decorations_is_still_refused() {
        let csd = Placement {
            frame_fits: frame_fits(extents(0, 0, 434, 456), (402, 414)),
            ..floating(
                extents(474, 109, 150, 45),
                (66.0, 66.0),
                1.5,
                Some(page(extents(24, 49, 603, 587), extents(16, 33, 402, 391))),
            )
        };
        assert_eq!(place(csd), Err(Unmappable::FrameSizeMismatch));
    }

    #[test]
    fn the_frame_guard_allows_a_pixel_of_rounding_and_nothing_more() {
        let fits = |width, height| frame_fits(extents(0, 0, width, height), (400, 300));
        assert!(fits(400, 300));
        assert!(fits(401, 299));
        assert!(fits(399, 301));
        // GTK 3 measures from its shadow, Qt from inside its decorations.
        assert!(!fits(452, 352));
        assert!(!fits(394, 267));
        assert!(!fits(402, 300));
    }

    #[test]
    fn hidden_empty_and_unplaced_elements_have_no_box() {
        let origin = Ok(LayoutPt { x: 0.0, y: 0.0 });
        let hidden = Placement {
            states: States(1 << 30),
            ..placement(extents(1, 1, 10, 10), origin)
        };
        assert_eq!(place(hidden), Err(Unmappable::NotShowing));
        // Qt lists widgets on hidden tabs with no size.
        assert_eq!(
            place(placement(extents(0, 0, 0, 0), origin)),
            Err(Unmappable::Empty)
        );
        let mismatch = Placement {
            frame_fits: false,
            ..placement(extents(66, 131, 320, 34), origin)
        };
        assert_eq!(place(mismatch), Err(Unmappable::FrameSizeMismatch));
        // A floating window niri gives no place has none in the view.
        let unshown = window_origin(&output(0, 0, 1.0), &layout(None, (0.0, 0.0)));
        assert_eq!(unshown, Err(Unmappable::NotShowing));
        assert_eq!(
            place(placement(extents(1, 1, 10, 10), unshown)),
            Err(Unmappable::NotShowing)
        );
    }

    fn window_on(workspace: Option<u64>, layout: WindowLayout) -> Window {
        Window {
            id: 1,
            title: None,
            app_id: None,
            pid: None,
            workspace_id: workspace,
            is_focused: false,
            is_floating: layout.pos_in_scrolling_layout.is_none(),
            is_urgent: false,
            layout,
            focus_timestamp: None,
        }
    }

    fn workspace(id: u64, output: Option<&str>, active: bool) -> Workspace {
        Workspace {
            id,
            idx: 1,
            name: None,
            output: output.map(str::to_owned),
            is_urgent: false,
            is_active: active,
            is_focused: active,
            active_window_id: None,
        }
    }

    /// Outputs by name, each on at `(x, y)` or off.
    fn outputs(outputs: &[(&str, Option<(i32, i32)>)]) -> BTreeMap<String, Output> {
        outputs
            .iter()
            .map(|&(name, at)| {
                let output = Output {
                    name: name.to_owned(),
                    make: String::new(),
                    model: String::new(),
                    serial: None,
                    physical_size: None,
                    modes: Vec::new(),
                    current_mode: None,
                    is_custom_mode: false,
                    vrr_supported: false,
                    vrr_enabled: false,
                    max_bpc: None,
                    logical: at.map(|(x, y)| output(x, y, 1.0)),
                };
                (name.to_owned(), output)
            })
            .collect()
    }

    /// A scene of `workspaces` on `outputs` with no other window.
    fn scene<'a>(
        workspaces: &'a [Workspace],
        outputs: &'a BTreeMap<String, Output>,
        overview_open: bool,
    ) -> Scene<'a> {
        Scene {
            workspaces,
            outputs,
            windows: &[],
            overview_open,
        }
    }

    #[test]
    fn a_floating_window_is_placed_only_on_the_workspace_its_output_shows() {
        let floating = layout(Some((20.0, 30.0)), (0.0, 0.0));
        let screens = outputs(&[("DP-1", Some((0, 0))), ("HDMI-A-1", Some((960, 0)))]);
        let shown = [
            workspace(1, Some("DP-1"), true),
            workspace(2, Some("HDMI-A-1"), true),
        ];
        let at = |id| {
            origin(
                &window_on(Some(id), floating.clone()),
                &scene(&shown, &screens, false),
            )
            .map(|origin| (origin.at, origin.output))
        };
        assert_eq!(
            at(1),
            Ok((LayoutPt { x: 20.0, y: 30.0 }, "DP-1".to_owned()))
        );
        let second = LayoutPt { x: 980.0, y: 30.0 };
        assert_eq!(at(2), Ok((second, "HDMI-A-1".to_owned())));
        // The overview zooms the workspaces out, and niri's place stays as it was.
        let zoomed = origin(
            &window_on(Some(1), floating.clone()),
            &scene(&shown, &screens, true),
        );
        assert_eq!(zoomed, Err(Unmappable::NotShowing));
        // niri still reports the window's place once another workspace is shown on its
        // output, where that workspace's windows now are.
        let hidden = [
            workspace(1, Some("DP-1"), false),
            workspace(3, Some("DP-1"), true),
        ];
        let behind = window_on(Some(1), floating.clone());
        assert_eq!(
            origin(&behind, &scene(&hidden, &screens, false)),
            Err(Unmappable::NotShowing)
        );
        // No workspace, an unknown one, one on no output or on an output that is off.
        let off = outputs(&[("DP-1", None)]);
        let nowhere = [workspace(1, None, true)];
        for (unplaced, workspaces, on) in [
            (window_on(None, floating.clone()), &shown[..], &screens),
            (window_on(Some(9), floating.clone()), &shown[..], &screens),
            (window_on(Some(1), floating.clone()), &nowhere[..], &screens),
            (window_on(Some(1), floating.clone()), &shown[..], &off),
        ] {
            assert_eq!(
                origin(&unplaced, &scene(workspaces, on, false)),
                Err(Unmappable::NotShowing),
                "{unplaced:?}"
            );
        }
    }

    // niri lets a floating window reach past its output's edge and shows that part on no
    // output, so an element whose centre is there has no box, even where another output
    // lies.
    #[test]
    fn an_element_past_its_windows_output_has_no_box() {
        let screens = outputs(&[("DP-1", Some((0, 0))), ("HDMI-A-1", Some((960, 0)))]);
        let shown = [
            workspace(1, Some("DP-1"), true),
            workspace(2, Some("HDMI-A-1"), true),
        ];
        let window = window_on(Some(1), layout(Some((700.0, 30.0)), (0.0, 0.0)));
        let at = |x| {
            place(Placement {
                origin: origin(&window, &scene(&shown, &screens, false)),
                ..placement(extents(x, 10, 20, 20), Ok(LayoutPt { x: 0.0, y: 0.0 }))
            })
        };
        // Centres at x 950 and 959 are on DP-1, one at 960 on HDMI-A-1, one at -10 on none.
        assert!(at(240).is_ok());
        assert_eq!(
            at(249).map(LayoutBox::centre).map(|centre| centre.x),
            Ok(959.0)
        );
        assert_eq!(at(250), Err(Unmappable::OffOutput));
        assert_eq!(at(-720), Err(Unmappable::OffOutput));
    }

    // niri draws no floating window of a workspace whose active window is a fullscreen
    // tiled one, and sends the pointer to that window.
    #[test]
    fn a_fullscreen_window_covers_its_workspaces_floating_windows() {
        let floating = window_on(Some(1), layout(Some((20.0, 30.0)), (0.0, 0.0)));
        let screens = outputs(&[("DP-1", Some((0, 0)))]);
        let other = |id, tiled: bool, size| {
            let mut window = window_on(
                Some(1),
                WindowLayout {
                    pos_in_scrolling_layout: tiled.then_some((1, 1)),
                    tile_size: size,
                    ..layout(Some((0.0, 0.0)), (0.0, 0.0))
                },
            );
            window.id = id;
            window
        };
        let windows = [
            other(5, true, (960.0, 720.0)),
            other(6, true, (959.5, 719.5)),
            other(7, true, (944.0, 704.0)),
            other(8, false, (960.0, 720.0)),
        ];
        let active = |id| {
            let mut shown = workspace(1, Some("DP-1"), true);
            shown.active_window_id = id;
            [shown]
        };
        let at = |id| {
            let workspaces = active(id);
            let scene = Scene {
                windows: &windows,
                ..scene(&workspaces, &screens, false)
            };
            origin(&floating, &scene).map(|origin| origin.at)
        };
        let placed = Ok(LayoutPt { x: 20.0, y: 30.0 });
        // Fullscreen, at a fractional scale too.
        assert_eq!(at(Some(5)), Err(Unmappable::Covered));
        assert_eq!(at(Some(6)), Err(Unmappable::Covered));
        // A column that leaves gaps, a floating window as large as the output, the
        // floating window itself active, or none.
        assert_eq!(at(Some(7)), placed);
        assert_eq!(at(Some(8)), placed);
        assert_eq!(at(Some(1)), placed);
        assert_eq!(at(None), placed);
    }

    // niri 26.04 reports no stacking order for floating windows, and the active one isn't
    // always on top: focus-follows-mouse activates a window without raising it, and a new
    // window can open on top without taking focus. An element whose centre lies in another
    // floating window's tile on its workspace has no box, focused or not. One clear of
    // that tile keeps its box, and so does one under a tiled window, which floating
    // windows are always drawn above, or under a window on another workspace.
    #[test]
    fn an_element_under_another_floating_window_has_no_box() {
        let screens = outputs(&[("DP-1", Some((0, 0)))]);
        let shown = [
            workspace(1, Some("DP-1"), true),
            workspace(2, Some("DP-1"), false),
        ];
        let window = window_on(Some(1), layout(Some((100.0, 100.0)), (0.0, 0.0)));
        let focused = Window {
            is_focused: true,
            ..window.clone()
        };
        // A 200x100 tile at (250, 150), over part of the window's.
        let other = |workspace, tiled: bool| Window {
            id: 2,
            ..window_on(
                Some(workspace),
                WindowLayout {
                    pos_in_scrolling_layout: tiled.then_some((1, 1)),
                    tile_size: (200.0, 100.0),
                    ..layout(Some((250.0, 150.0)), (0.0, 0.0))
                },
            )
        };
        let at = |aimed: &Window, others: &[Window], x| {
            let scene = Scene {
                windows: others,
                ..scene(&shown, &screens, false)
            };
            place(Placement {
                origin: origin(aimed, &scene),
                ..placement(extents(x, 50, 20, 20), Ok(LayoutPt { x: 0.0, y: 0.0 }))
            })
        };
        let above = [other(1, false)];
        // Centres at (260, 160), inside the other tile, and at (240, 160), left of it.
        assert_eq!(at(&window, &above, 150), Err(Unmappable::Overlapped));
        assert_eq!(at(&focused, &above, 150), Err(Unmappable::Overlapped));
        assert!(at(&window, &above, 130).is_ok());
        assert!(at(&window, &[other(1, true)], 150).is_ok());
        assert!(at(&window, &[other(2, false)], 150).is_ok());
    }

    #[test]
    fn a_tiled_window_is_never_placed_and_says_it_is_tiled() {
        let tiled = |tile| WindowLayout {
            pos_in_scrolling_layout: Some((2, 1)),
            ..layout(tile, (0.0, 0.0))
        };
        let screens = outputs(&[("DP-1", Some((0, 0)))]);
        let shown = [workspace(1, Some("DP-1"), true)];
        // niri 26.04 gives a tiled window no place in the view: the element is on
        // screen, so `not_showing` would send the agent looking for it.
        let unplaced = origin(
            &window_on(Some(1), tiled(None)),
            &scene(&shown, &screens, false),
        );
        assert_eq!(unplaced, Err(Unmappable::Tiled));
        assert_eq!(
            place(placement(
                extents(40, 70, 320, 34),
                unplaced.map(|origin| origin.at)
            )),
            Err(Unmappable::Tiled)
        );
        // A place niri gives a tiled window isn't trusted either.
        let given = window_on(Some(1), tiled(Some((16.0, 16.0))));
        assert_eq!(
            origin(&given, &scene(&shown, &screens, false)),
            Err(Unmappable::Tiled)
        );
        let overview = origin(
            &window_on(Some(1), tiled(None)),
            &scene(&shown, &screens, true),
        );
        assert_eq!(overview, Err(Unmappable::Tiled));
        // Whatever niri says of its workspace: tiled, it wouldn't be placed if shown.
        let hidden = [workspace(1, Some("DP-1"), false)];
        let nowhere = [workspace(1, None, true)];
        let off = outputs(&[("DP-1", None)]);
        for (workspace, workspaces, on) in [
            (Some(1), &hidden[..], &screens),
            (Some(1), &nowhere[..], &screens),
            (Some(1), &shown[..], &off),
            (Some(9), &shown[..], &screens),
            (None, &shown[..], &screens),
        ] {
            let window = window_on(workspace, tiled(None));
            assert_eq!(
                origin(&window, &scene(workspaces, on, false)),
                Err(Unmappable::Tiled),
                "{workspace:?} {workspaces:?}"
            );
        }
    }

    // Floating a tiled window fixes only `tiled`, so whatever else keeps an element from a
    // box is reported first: a hidden element, then one with no area, then a frame that
    // doesn't fit. A ref aimed checks the same placement as the listing.
    #[test]
    fn a_tiled_windows_element_says_what_floating_would_not_fix_first() {
        let showing = States(1 << 25);
        let visible = States(1 << 30);
        let fine = extents(40, 70, 320, 34);
        let cases = [
            (SHOWN, fine, true, Unmappable::Tiled),
            (showing, fine, true, Unmappable::NotShowing),
            (visible, fine, true, Unmappable::NotShowing),
            (States::default(), fine, true, Unmappable::NotShowing),
            (SHOWN, extents(40, 70, 0, 34), true, Unmappable::Empty),
            (SHOWN, extents(40, 70, 320, -1), true, Unmappable::Empty),
            (SHOWN, fine, false, Unmappable::FrameSizeMismatch),
            (showing, extents(0, 0, 0, 0), false, Unmappable::NotShowing),
            (SHOWN, extents(0, 0, 0, 0), false, Unmappable::Empty),
        ];
        let kept = Kept {
            role: 43,
            window: 1,
            pid: 4711,
            actions: Vec::new(),
            lineage: Vec::new(),
            row: Row::Lineage,
        };
        for (states, extents, frame_fits, reason) in cases {
            let placement = Placement {
                states,
                extents,
                frame_fits,
                origin: Err(Unmappable::Tiled),
                page: None,
            };
            assert_eq!(place(placement.clone()), Err(reason), "{placement:?}");
            let fresh = Fresh {
                role: 43,
                placement: placement.clone(),
            };
            assert_eq!(
                recheck(&kept, fresh),
                Err(Refused::Unmappable(reason)),
                "{placement:?}"
            );
        }
    }

    #[test]
    fn picks_the_frame_that_is_the_window() {
        let frame = |width, height, name| Frame {
            extents: extents(0, 0, width, height),
            name,
        };
        let size = (400, 300);
        let window = |title| Shape { size, title };
        let pick = |frames: &[Frame<'_>], title| pick_frame(frames, window(title), &[]);
        assert_eq!(
            pick(&[frame(200, 100, "about"), frame(400, 300, "main")], None),
            Ok(Picked::Fits(1))
        );
        // One frame that fails the guard is still the window, but unmappable.
        assert_eq!(
            pick(&[frame(452, 352, "gtk3")], Some("gtk3")),
            Ok(Picked::Mismatch(0))
        );
        let twins = [frame(400, 300, "one"), frame(400, 300, "two")];
        assert_eq!(pick(&twins, Some("two")), Ok(Picked::Fits(1)));
        assert_eq!(pick(&twins, Some("three")), Err(NoFrame::Ambiguous(2)));
        assert_eq!(pick(&twins, None), Err(NoFrame::Ambiguous(2)));
        // Two windows of one app: this one's frame is larger than niri's window, as with
        // client-side decorations, and the other's frame has this window's size.
        let mixed = [frame(450, 350, "this"), frame(400, 300, "other")];
        assert_eq!(pick(&mixed, Some("this")), Err(NoFrame::Contradicted));
        assert_eq!(pick(&mixed, Some("other")), Ok(Picked::Fits(1)));
        // A title no frame has leaves the size to decide.
        assert_eq!(pick(&mixed, Some("renamed")), Ok(Picked::Fits(1)));
        let unfit = [frame(10, 10, "a"), frame(20, 20, "b")];
        assert_eq!(pick(&unfit, Some("b")), Ok(Picked::Mismatch(1)));
        assert_eq!(pick(&[], None), Err(NoFrame::None));
    }

    #[test]
    fn a_frame_another_window_of_the_app_could_be_is_never_bound() {
        let frame = |width, height, name| Frame {
            extents: extents(0, 0, width, height),
            name,
        };
        let shape = |size, title| Shape { size, title };
        let this = shape((400, 300), Some("Untitled"));
        // The mixed case with one title: this window's frame is larger than niri's window,
        // as with client-side decorations, and the other window's frame has its size.
        let csd = [frame(450, 350, "Untitled"), frame(400, 300, "Untitled")];
        let other = shape((400, 300), Some("Untitled"));
        assert_eq!(pick_frame(&csd, this, &[other]), Err(NoFrame::Shared));
        assert_eq!(pick_frame(&csd, other, &[this]), Err(NoFrame::Shared));
        // Without a title on either side, the titles don't tell the windows apart either.
        let unnamed = [frame(450, 350, ""), frame(400, 300, "")];
        let untitled = shape((400, 300), None);
        assert_eq!(
            pick_frame(&unnamed, untitled, &[other]),
            Err(NoFrame::Shared)
        );
        assert_eq!(pick_frame(&csd, this, &[untitled]), Err(NoFrame::Shared));
        // An only frame that fails the guard could be the other window's as well.
        let lone = [frame(450, 350, "Untitled")];
        assert_eq!(
            pick_frame(&lone, this, &[shape((300, 200), Some("Untitled"))]),
            Err(NoFrame::Shared)
        );
        // Windows with server-side decorations, one title and different sizes each have a
        // frame of their own size, so each binds its own.
        let ssd = [frame(400, 300, "Untitled"), frame(300, 200, "Untitled")];
        let smaller = shape((300, 200), Some("Untitled"));
        assert_eq!(pick_frame(&ssd, this, &[smaller]), Ok(Picked::Fits(0)));
        assert_eq!(pick_frame(&ssd, smaller, &[this]), Ok(Picked::Fits(1)));
        // Two other windows of one size and one frame of that size left: one of them has
        // no frame of its own and could be the picked one.
        let three = [
            frame(450, 350, ""),
            frame(400, 300, ""),
            frame(350, 250, ""),
        ];
        let floating = shape((400, 300), None);
        let twins = [shape((350, 250), None), shape((350, 250), None)];
        assert_eq!(pick_frame(&three, floating, &twins), Err(NoFrame::Shared));
        let rounded = [shape((350, 250), None), shape((350, 251), None)];
        assert_eq!(pick_frame(&three, floating, &rounded), Err(NoFrame::Shared));
        // Distinct titles keep the title rule.
        let named = shape((400, 300), Some("Other"));
        assert_eq!(
            pick_frame(
                &[frame(450, 350, "x"), frame(400, 300, "Other")],
                named,
                &[this]
            ),
            Ok(Picked::Fits(1))
        );
    }

    #[test]
    fn filters_by_exact_role_and_name_text_in_any_case() {
        let none = States::default();
        let all = Filter::default();
        assert!(all.matches("label", "", none));
        let buttons = Filter::new(Some("button".to_owned()), Some("PRIMARY"), false);
        assert!(buttons.matches("button", "Primary: 3", none));
        assert!(!buttons.matches("button", "Second: 0", none));
        assert!(!buttons.matches("toggle_button", "Primary", none));
        assert!(is_role("check_box"));
        assert!(!is_role("push button"));
    }

    // A wait for a button to become enabled must not end on the disabled one.
    #[test]
    fn a_state_filter_needs_the_state_and_knows_the_listing_names() {
        let button = Filter::new(Some("button".to_owned()), None, false);
        let enabled = button.clone().with_state("enabled").unwrap();
        let on = States::from_words(&[(1 << 8) | (1 << 25)]);
        assert!(enabled.matches("button", "Save", on));
        assert!(!enabled.matches("button", "Save", States::from_words(&[1 << 25])));
        assert_eq!(
            States::named("checked"),
            Some(States::from_words(&[1 << 4]))
        );
        assert_eq!(
            States::named("read_only"),
            Some(States::from_words(&[0, 1 << 11]))
        );
        assert_eq!(States::named("disabled"), None);
        // `disabled` means what a compact line means by it: no `sensitive`.
        let disabled = button.with_state(DISABLED).unwrap();
        assert!(disabled.matches("button", "Save", States::from_words(&[1 << 25])));
        assert!(!disabled.matches("button", "Save", States::from_words(&[1 << 24])));
        assert!(is_state(DISABLED) && is_state("sensitive") && !is_state("greyed"));
        assert!(Filter::default().with_state("greyed").is_none());
    }

    #[test]
    fn roles_and_states_are_named_from_the_at_spi_tables() {
        assert_eq!(role_name(23), "frame");
        assert_eq!(role_name(43), "button");
        assert_eq!(role_name(61), "text");
        assert_eq!(role_name(130), "switch");
        assert_eq!(role_name(131), "unknown");
        let states = States::from_words(&[(1 << 8) | (1 << 25) | (1 << 30), 1 << 11]);
        assert!(states.has(State::Showing) && states.has(State::Visible));
        assert!(!States::from_words(&[1 << 30]).has(State::Showing));
        assert_eq!(
            states.names(),
            ["enabled", "showing", "visible", "read_only"]
        );
        assert_eq!(States::from_words(&[]), States::default());
        let pressed = States::from_words(&[(1 << 8) | (1 << 20) | (1 << 30)]);
        assert_eq!(
            pressed.changes(states),
            (vec!["pressed"], vec!["showing", "read_only"])
        );
        assert_eq!(states.changes(states), (vec![], vec![]));
    }

    #[test]
    fn a_kept_element_is_stale_once_it_changes_role_and_unmappable_once_hidden() {
        let kept = Kept {
            role: 43,
            window: 3,
            pid: 4711,
            actions: Vec::new(),
            lineage: Vec::new(),
            row: Row::Lineage,
        };
        let shown = placement(extents(40, 70, 320, 34), Ok(LayoutPt { x: 20.0, y: 20.0 }));
        let fresh = |role, placement| Fresh { role, placement };
        assert_eq!(
            recheck(&kept, fresh(43, shown.clone())).map(LayoutBox::centre),
            Ok(LayoutPt { x: 220.0, y: 107.0 })
        );
        assert!(matches!(
            recheck(&kept, fresh(29, shown.clone())),
            Err(Refused::Stale(detail)) if detail.contains("button") && detail.contains("label")
        ));
        let hidden = Placement {
            states: States::default(),
            ..shown
        };
        assert_eq!(
            recheck(&kept, fresh(43, hidden)),
            Err(Refused::Unmappable(Unmappable::NotShowing))
        );
    }
}
