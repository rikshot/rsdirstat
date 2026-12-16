use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use rsdirstat_protocol::{BreadcrumbEntry, ClientMessage, LayoutPayload, LayoutRect, RectKind, ServerMessage};

pub(crate) use rsdirstat_protocol::format_size;

/// `part` as a percentage of `whole`; 0 of nothing.
pub(crate) fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64 * 100.0
    }
}

/// The status line for a finished scan: how many directories it found and how long it took, the
/// size of the view, and whether the scan left out folders it couldn't read (stuck on one, or a
/// read that failed).
pub(crate) fn scan_summary(dir_count: u32, seconds: f64, root_size: u64, partial: bool) -> String {
    let mut summary = format!("{dir_count} dirs in {seconds:.1}s — {}", format_size(root_size));
    if partial {
        summary.push_str(" — incomplete: some folders couldn't be read (see the terminal)");
    }
    summary
}

/// CSS `hsl()` colour, formatted once per distinct value and then shared: there are only a few
/// hundred of them, so they live for the page's lifetime and rects can hold `&'static str`s.
pub(crate) fn hsl(hue: u16, saturation: u8, lightness: u8) -> &'static str {
    thread_local! {
        static CACHE: RefCell<HashMap<(u16, u8, u8), &'static str>> = RefCell::new(HashMap::new());
    }
    CACHE.with(|cache| {
        *cache
            .borrow_mut()
            .entry((hue, saturation, lightness))
            .or_insert_with(|| Box::leak(format!("hsl({hue},{saturation}%,{lightness}%)").into_boxed_str()))
    })
}

/// Join path components for display with the server's `separator`, adding none after a component
/// that already ends with one, such as a root of `/` or `C:\`.
pub(crate) fn join_path(parts: &[&str], separator: char) -> String {
    let mut path = String::new();
    for part in parts {
        if !path.is_empty() && !path.ends_with(separator) {
            path.push(separator);
        }
        path.push_str(part);
    }
    path
}

/// The treemap canvas's accessible name: the folder it shows, as the breadcrumb names it, so a
/// screen reader says where the view is after each zoom.
pub(crate) fn treemap_label(breadcrumb: &[BreadcrumbEntry], separator: char) -> String {
    if breadcrumb.is_empty() {
        return "Treemap".into();
    }
    let names: Vec<&str> = breadcrumb.iter().map(|entry| entry.name.as_str()).collect();
    format!("Treemap of {}", join_path(&names, separator))
}

/// The filter message for the toolbar's fields as typed: `extensions` comma-separated, `name` a
/// part of a name, and a minimum size of `min_value` times `min_unit` bytes (the unit menu's
/// values). A field that doesn't parse filters nothing, as an empty one doesn't.
pub(crate) fn filter_message(extensions: &str, name: &str, min_value: &str, min_unit: &str) -> ClientMessage {
    let extensions = extensions
        .split(',')
        .map(str::trim)
        .filter(|extension| !extension.is_empty())
        .map(Box::from)
        .collect();
    let min_value = min_value.parse::<f64>().unwrap_or(0.0);
    let min_unit = min_unit.parse::<u64>().unwrap_or(1);
    ClientMessage::Filter {
        extensions,
        min_size: (min_value * min_unit as f64).floor() as u64,
        name_pattern: name.trim().to_string(),
    }
}

/// Reconnection attempts before the page gives up: the server exits a few seconds after its last
/// tab leaves, so one that stays away this long is gone, and a tab that kept asking would never
/// say so.
const MAX_RECONNECT_ATTEMPTS: u32 = 10;

/// How long to wait, in ms, before reconnection attempt `attempt` (counted from 1), or `None` once
/// there have been `MAX_RECONNECT_ATTEMPTS`. The wait doubles from 1s up to a cap of 30s (1, 2, 4,
/// 8, 16, 30, 30, ...), so a server that is gone isn't asked again and again.
pub(crate) fn reconnect_delay(attempt: u32) -> Option<u32> {
    (attempt <= MAX_RECONNECT_ATTEMPTS).then(|| (1000u32 << attempt.saturating_sub(1).min(5)).min(30_000))
}

/// Where the tooltip goes, as `(left, top)`, for the pointer at `pointer`: 14px below and right of
/// it, or flipped to above or left of it on an axis where it would come within 8px of the window's
/// edge. `tooltip` is the tooltip's size and `window` the window's inner size.
pub(crate) fn tooltip_position(pointer: (f64, f64), tooltip: (f64, f64), window: (f64, f64)) -> (f64, f64) {
    let place = |pointer: f64, size: f64, window: f64| {
        let after = pointer + 14.0;
        if after + size > window - 8.0 {
            pointer - size - 8.0
        } else {
            after
        }
    };
    (
        place(pointer.0, tooltip.0, window.0),
        place(pointer.1, tooltip.1, window.1),
    )
}

/// The font size, in px, of a file's name in a rect with `available_width` × `available_height`
/// inside its padding, or `None` if the rect has no room for a label. As large as lets a name of
/// `name_chars` characters fit across and fill under half the height, within 9 to 14px.
pub(crate) fn leaf_font_size(available_width: f64, available_height: f64, name_chars: usize) -> Option<i32> {
    if available_width <= 28.0 || available_height <= 13.0 {
        return None;
    }
    let fit = (available_width / (name_chars.max(1) as f64 * 0.6)).min(available_height * 0.45);
    Some(fit.clamp(9.0, 14.0).round() as i32)
}

/// A laid-out rect ready to draw: geometry (in f64 layout space) plus the colours derived from its
/// hue. This is the single rect representation used throughout the client.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RenderRect {
    pub id: u64,
    pub parent_id: u64,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub name: String,
    pub size: u64,
    pub kind: RectKind,
    /// A container's header strip (see `LayoutRect::header_height`); 0 for every other rect.
    pub header_height: f64,
    pub mtime: i64,
    pub depth: u8,
    /// Body colour: a dark shade for a container (its children draw on top), a vivid one otherwise.
    pub fill: &'static str,
    /// Header-strip colour; only drawn for containers.
    pub header_fill: &'static str,
}

impl RenderRect {
    pub(crate) fn from_wire(rect: LayoutRect) -> Self {
        let (fill, header_fill) = if rect.kind.is_container() {
            (hsl(rect.hue, 25, 13), hsl(rect.hue, 35, 20))
        } else {
            let vivid = hsl(rect.hue, 62, 38);
            (vivid, vivid)
        };
        Self {
            id: rect.id,
            parent_id: rect.parent_id,
            x: rect.x.into(),
            y: rect.y.into(),
            w: rect.w.into(),
            h: rect.h.into(),
            header_height: rect.header_height().into(),
            name: rect.name,
            size: rect.size,
            kind: rect.kind,
            mtime: rect.mtime,
            depth: rect.depth,
            fill,
            header_fill,
        }
    }

    /// What identifies this rect from one layout to the next: a folder's id, or a file's (or
    /// "(other files)" block's) folder and name. No file is named "", so the two can't collide.
    fn key(&self) -> (u64, &str) {
        if self.kind.is_dir() {
            (self.id, "")
        } else {
            (self.parent_id, &self.name)
        }
    }

    pub(crate) fn bounds(&self) -> Bounds {
        Bounds {
            x: self.x,
            y: self.y,
            w: self.w,
            h: self.h,
        }
    }

    pub(crate) fn look(&self) -> Look {
        Look {
            fill: self.fill,
            header_fill: self.header_fill,
            header_height: self.header_height,
        }
    }
}

/// A rect's box, in layout space.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Bounds {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Bounds {
    /// The box `progress` (0 to 1) of the way from this one to `to`.
    fn lerp(self, to: Self, progress: f64) -> Self {
        Self {
            x: self.x + (to.x - self.x) * progress,
            y: self.y + (to.y - self.y) * progress,
            w: self.w + (to.w - self.w) * progress,
            h: self.h + (to.h - self.h) * progress,
        }
    }

    /// The box of no size at this one's centre, which a rect grows from as it enters a zoom and
    /// shrinks to as it leaves one.
    fn center(self) -> Self {
        Self {
            x: self.x + self.w * 0.5,
            y: self.y + self.h * 0.5,
            w: 0.0,
            h: 0.0,
        }
    }
}

/// How a rect is drawn, apart from where: its colours and its header strip. All a zoom frame needs
/// of a rect besides its box, as it draws no labels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Look {
    pub fill: &'static str,
    pub header_fill: &'static str,
    pub header_height: f64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HoverState {
    pub hovered_index: usize,
    pub hovered_ancestor_indices: Vec<usize>,
    pub path_text: String,
}

/// One rect's part in a zoom: its box moves from `from` to `to`, drawn with `look`. A rect in both
/// layouts moves from where it was to where it goes; one only in the new layout grows from its
/// centre, and one only in the old shrinks to its centre. Either way it keeps the look of the rect
/// it becomes or, leaving, was.
#[derive(Clone, Copy, Debug, PartialEq)]
struct InterpolationStep {
    from: Bounds,
    to: Bounds,
    look: Look,
    depth: u8,
}

/// A navigation zoom, worked out once, when the layout it zooms to arrives, so that each of its
/// frames only moves boxes, and none allocates or sorts anything.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InterpolationPlan {
    /// In the order a frame draws them, as a settled view draws its rects: by depth, a parent's
    /// body before the children on top of it, then by fill, so each colour is set about once.
    steps: Vec<InterpolationStep>,
    /// The indices into `steps` of the rects with a header strip, by its colour: the strips are
    /// drawn in a pass of their own, after the bodies.
    headers: Vec<usize>,
}

/// The topmost (last-drawn) rect under the cursor that `accept` takes.
fn topmost(rects: &[RenderRect], mouse_x: f64, mouse_y: f64, accept: impl Fn(&RenderRect) -> bool) -> Option<usize> {
    rects
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, rect)| (accept(rect) && hit_test(rect, mouse_x, mouse_y)).then_some(index))
}

pub(crate) fn find_rect_index(rects: &[RenderRect], mouse_x: f64, mouse_y: f64) -> Option<usize> {
    topmost(rects, mouse_x, mouse_y, |_| true)
}

/// The topmost folder under the cursor.
pub(crate) fn find_navigable_target_index(rects: &[RenderRect], mouse_x: f64, mouse_y: f64) -> Option<usize> {
    topmost(rects, mouse_x, mouse_y, |rect| rect.kind.is_dir())
}

pub(crate) fn build_rect_index(rects: &[RenderRect]) -> HashMap<u64, usize> {
    let mut id_to_index = HashMap::with_capacity(rects.len());
    for (index, rect) in rects.iter().enumerate() {
        if rect.kind.is_dir() {
            id_to_index.insert(rect.id, index);
        }
    }
    id_to_index
}

/// The hover state of the rect at `hovered_index`.
pub(crate) fn build_hover_state(
    rects: &[RenderRect],
    id_to_index: &HashMap<u64, usize>,
    breadcrumb: &[BreadcrumbEntry],
    separator: char,
    hovered_index: usize,
) -> HoverState {
    let hovered_rect = &rects[hovered_index];
    let parent_index = |rect: &RenderRect| id_to_index.get(&rect.parent_id).copied();
    // No more steps than there are rects: a well-formed layout's parents end at its root, but a
    // malformed one's could go round in a circle, and the page would hang on the first hover.
    let hovered_ancestor_indices: Vec<usize> =
        std::iter::successors(parent_index(hovered_rect), |&index| parent_index(&rects[index]))
            .take(rects.len())
            .filter(|&index| rects[index].kind.is_container())
            .collect();

    let mut parts: Vec<&str> = Vec::with_capacity(breadcrumb.len() + hovered_ancestor_indices.len() + 1);
    parts.extend(breadcrumb.iter().map(|entry| entry.name.as_str()));
    parts.extend(
        hovered_ancestor_indices
            .iter()
            .rev()
            .map(|&index| rects[index].name.as_str()),
    );
    parts.push(&hovered_rect.name);
    let path_text = join_path(&parts, separator);

    HoverState {
        hovered_index,
        hovered_ancestor_indices,
        path_text,
    }
}

impl InterpolationPlan {
    pub(crate) fn new(from: &[RenderRect], to: &[RenderRect]) -> Self {
        let from_by_key: HashMap<_, _> = from.iter().map(|rect| (rect.key(), rect)).collect();
        let mut seen = HashSet::with_capacity(to.len());
        let mut steps = Vec::with_capacity(to.len() + from.len());

        for to_rect in to {
            seen.insert(to_rect.key());
            let to_bounds = to_rect.bounds();
            steps.push(InterpolationStep {
                from: from_by_key
                    .get(&to_rect.key())
                    .map_or(to_bounds.center(), |from_rect| from_rect.bounds()),
                to: to_bounds,
                look: to_rect.look(),
                depth: to_rect.depth,
            });
        }
        for from_rect in from.iter().filter(|rect| !seen.contains(&rect.key())) {
            let from_bounds = from_rect.bounds();
            steps.push(InterpolationStep {
                from: from_bounds,
                to: from_bounds.center(),
                look: from_rect.look(),
                depth: from_rect.depth,
            });
        }

        // Colours are interned (`hsl`), so equal ones are the same string: grouping them by
        // address groups them as well as comparing their text, at a fraction of the cost. Stable,
        // so rects that tie keep their layout order.
        steps.sort_by_key(|step| (step.depth, step.look.fill.as_ptr()));
        let mut headers: Vec<usize> = (0..steps.len())
            .filter(|&index| steps[index].look.header_height > 0.0)
            .collect();
        headers.sort_by_key(|&index| steps[index].look.header_fill.as_ptr());
        Self { steps, headers }
    }

    /// Write into `frame` the boxes of the rects `progress` (0 to 1) of the way through the zoom,
    /// in the order to draw them. Only the boxes, into a buffer the animation keeps from frame to
    /// frame: how each is drawn doesn't change, and is in `look`.
    pub(crate) fn interpolate_into(&self, progress: f64, frame: &mut Vec<Bounds>) {
        let progress = progress.clamp(0.0, 1.0);
        frame.clear();
        frame.extend(self.steps.iter().map(|step| step.from.lerp(step.to, progress)));
    }

    /// How to draw the rect at `index` of a frame.
    pub(crate) fn look(&self, index: usize) -> &Look {
        &self.steps[index].look
    }

    /// The indices into a frame of the rects with a header strip, in the order to draw the strips.
    pub(crate) fn headers(&self) -> &[usize] {
        &self.headers
    }
}

fn hit_test(rect: &RenderRect, mouse_x: f64, mouse_y: f64) -> bool {
    mouse_x >= rect.x && mouse_x < rect.x + rect.w && mouse_y >= rect.y && mouse_y < rect.y + rect.h
}

/// Sanity checks run both natively (`cargo test`) and inside the browser (the `runBrowserTests`
/// export, driven by the e2e suite), where they also prove the wire codec works under wasm32.
pub(crate) fn self_checks() -> Vec<(&'static str, bool)> {
    let breadcrumb = vec![BreadcrumbEntry {
        id: 7,
        name: "root".into(),
    }];
    let rects = vec![LayoutRect {
        id: 42,
        parent_id: 7,
        x: 10.0,
        y: 20.0,
        w: 100.0,
        h: 60.0,
        name: "src".into(),
        hue: 120,
        size: 5_000,
        depth: 2,
        kind: RectKind::Container,
        mtime: 1_700_000_000,
    }];
    let layout = ServerMessage::Layout(LayoutPayload {
        root_size: 10_000,
        dir_count: 3,
        scan_done: true,
        partial: false,
        scan_ms: 1_500,
        separator: '/',
        breadcrumb: breadcrumb.clone(),
        rects: rects.clone(),
    });
    let hit_rect = RenderRect::from_wire(rects[0].clone());

    vec![
        ("formatSize zero", format_size(0) == "0 B"),
        ("formatSize kib", format_size(1024) == "1.00 KiB"),
        ("hsl", hsl(120, 50, 40) == "hsl(120,50%,40%)"),
        ("hitTest", hit_test(&hit_rect, 35.0, 35.0)),
        (
            "viewport roundtrip",
            matches!(
                ClientMessage::decode(&ClientMessage::Viewport { width: 800.0, height: 600.0 }.encode()),
                Some(ClientMessage::Viewport { width, height }) if width == 800.0 && height == 600.0
            ),
        ),
        (
            "navigate roundtrip",
            matches!(
                ClientMessage::decode(&ClientMessage::Navigate { id: 42 }.encode()),
                Some(ClientMessage::Navigate { id }) if id == 42
            ),
        ),
        (
            "layout roundtrip",
            matches!(
                ServerMessage::decode(&layout.encode()),
                Some(ServerMessage::Layout(decoded))
                    if decoded.root_size == 10_000
                        && decoded.dir_count == 3
                        && decoded.scan_done
                        && decoded.breadcrumb == breadcrumb
                        && decoded.rects == rects
            ),
        ),
        (
            "join a path under /",
            join_path(&["/", "usr", "lib"], '/') == "/usr/lib",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(id: u64, parent_id: u64, x: f64, y: f64, w: f64, h: f64, name: &str) -> RenderRect {
        RenderRect {
            id,
            parent_id,
            x,
            y,
            w,
            h,
            name: name.into(),
            size: 100,
            kind: RectKind::Container,
            header_height: 18.0,
            mtime: 0,
            depth: 1,
            fill: "",
            header_fill: "",
        }
    }

    fn wire_rect(kind: RectKind) -> LayoutRect {
        LayoutRect {
            id: 1,
            w: 100.0,
            h: 100.0,
            name: "x".into(),
            hue: 120,
            size: 1,
            kind,
            ..LayoutRect::default()
        }
    }

    #[test]
    fn self_checks_pass() {
        let failures: Vec<_> = self_checks().into_iter().filter(|(_, ok)| !ok).collect();
        assert!(failures.is_empty(), "failed: {failures:?}");
    }

    #[test]
    fn percent_of_nothing_is_zero() {
        assert_eq!(percent(1, 4), 25.0);
        assert_eq!(percent(1, 0), 0.0);
    }

    #[test]
    fn scan_summary_says_when_a_scan_is_incomplete() {
        assert_eq!(scan_summary(12, 3.25, 2048, false), "12 dirs in 3.2s — 2.00 KiB");
        assert_eq!(
            scan_summary(12, 3.25, 2048, true),
            "12 dirs in 3.2s — 2.00 KiB — incomplete: some folders couldn't be read (see the terminal)"
        );
    }

    #[test]
    fn hit_test_is_half_open() {
        let r = rect(1, 0, 10.0, 20.0, 50.0, 30.0, "r");
        assert!(hit_test(&r, 10.0, 20.0));
        assert!(!hit_test(&r, 60.0, 50.0));
    }

    #[test]
    fn join_path_uses_the_servers_separator_once() {
        assert_eq!(join_path(&["/"], '/'), "/");
        assert_eq!(join_path(&["/", "usr", "lib"], '/'), "/usr/lib");
        assert_eq!(join_path(&["projects", "src", "main.rs"], '/'), "projects/src/main.rs");
        // Regression: a Windows drive root showed as `C:\/Windows/System32`.
        assert_eq!(
            join_path(&["C:\\", "Windows", "System32"], '\\'),
            "C:\\Windows\\System32"
        );
        // And any other Windows root as `projects/src`.
        assert_eq!(join_path(&["projects", "src"], '\\'), "projects\\src");
    }

    #[test]
    fn from_wire_shades_containers_darker() {
        let container = RenderRect::from_wire(wire_rect(RectKind::Container));
        assert_eq!(container.fill, "hsl(120,25%,13%)");
        assert_eq!(container.header_fill, "hsl(120,35%,20%)");
        assert_eq!(container.header_height, 15.0, "computed from the size, not sent");

        let file = RenderRect::from_wire(wire_rect(RectKind::File));
        assert_eq!(file.fill, "hsl(120,62%,38%)");
        assert_eq!(file.header_height, 0.0);
    }

    #[test]
    fn find_rect_index_prefers_last_matching_rect() {
        let rects = vec![
            rect(1, 0, 0.0, 0.0, 10.0, 10.0, "a"),
            rect(2, 0, 0.0, 0.0, 10.0, 10.0, "b"),
        ];
        assert_eq!(find_rect_index(&rects, 5.0, 5.0), Some(1));
    }

    #[test]
    fn find_navigable_target_skips_files_and_aggregates() {
        let mut files = rect(10, 0, 0.0, 0.0, 10.0, 10.0, "(other files)");
        files.kind = RectKind::OtherFiles;
        let mut file = rect(11, 0, 0.0, 0.0, 10.0, 10.0, "file");
        file.kind = RectKind::File;
        let dir = rect(3, 0, 0.0, 0.0, 10.0, 10.0, "dir");
        let rects = vec![dir, files, file];
        assert_eq!(find_navigable_target_index(&rects, 5.0, 5.0), Some(0));
    }

    #[test]
    fn build_hover_state_includes_breadcrumb_and_ancestors() {
        let root = rect(1, 0, 0.0, 0.0, 100.0, 100.0, "src");
        let child = rect(2, 1, 10.0, 10.0, 40.0, 40.0, "nested");
        let mut leaf = rect(10, 2, 15.0, 15.0, 10.0, 10.0, "main.rs");
        leaf.kind = RectKind::File;
        leaf.header_height = 0.0;
        let breadcrumb = vec![BreadcrumbEntry {
            id: 0,
            name: "/tmp".into(),
        }];
        let rects = [root, child, leaf];
        let hovered = find_rect_index(&rects, 16.0, 16.0).unwrap();
        let hover = build_hover_state(&rects, &build_rect_index(&rects), &breadcrumb, '/', hovered);
        assert_eq!(hover.hovered_index, 2);
        assert_eq!(hover.hovered_ancestor_indices, vec![1, 0]);
        assert_eq!(hover.path_text, "/tmp/src/nested/main.rs");
    }

    /// A hovered rect's ancestors are found by walking up its parents, which a malformed layout
    /// could make go round in a circle: the walk stops anyway.
    #[test]
    fn build_hover_state_survives_a_cycle_of_parents() {
        let rects = [
            rect(1, 2, 0.0, 0.0, 100.0, 100.0, "a"),
            rect(2, 1, 0.0, 0.0, 50.0, 50.0, "b"),
        ];
        let hover = build_hover_state(&rects, &build_rect_index(&rects), &[], '/', 1);
        assert_eq!(hover.hovered_ancestor_indices.len(), rects.len());
    }

    /// The boxes of the frame `progress` of the way through `plan`.
    fn frame(plan: &InterpolationPlan, progress: f64) -> Vec<Bounds> {
        let mut frame = vec![Bounds::default(); 7];
        plan.interpolate_into(progress, &mut frame);
        frame
    }

    fn bounds(x: f64, y: f64, w: f64, h: f64) -> Bounds {
        Bounds { x, y, w, h }
    }

    /// Files arrive without ids and are matched by folder and name: the same file moves between
    /// layouts, and a same-named file in another folder is a different one.
    #[test]
    fn interpolation_matches_files_by_folder_and_name() {
        let file = |parent, name: &str, x| {
            let mut rect = rect(0, parent, x, 0.0, 10.0, 10.0, name);
            rect.kind = RectKind::File;
            rect
        };
        let from = vec![file(7, "a.rs", 0.0), file(7, "b.rs", 10.0)];
        let to = vec![file(7, "b.rs", 50.0), file(8, "a.rs", 90.0)];
        assert_eq!(
            frame(&InterpolationPlan::new(&from, &to), 0.5),
            [
                bounds(30.0, 0.0, 10.0, 10.0), // 7/b.rs moves
                bounds(92.5, 2.5, 5.0, 5.0),   // 8/a.rs enters
                bounds(2.5, 2.5, 5.0, 5.0),    // 7/a.rs exits
            ]
        );
    }

    #[test]
    fn interpolate_rects_handles_matches_and_exits() {
        let from = vec![
            rect(1, 0, 0.0, 0.0, 100.0, 50.0, "a"),
            rect(2, 0, 100.0, 0.0, 50.0, 50.0, "b"),
        ];
        let to = vec![
            rect(1, 0, 50.0, 50.0, 50.0, 25.0, "a"),
            rect(3, 0, 0.0, 0.0, 20.0, 20.0, "c"),
        ];
        let plan = InterpolationPlan::new(&from, &to);
        assert_eq!(
            frame(&plan, 0.5),
            [
                bounds(25.0, 25.0, 75.0, 37.5),  // a moves
                bounds(5.0, 5.0, 10.0, 10.0),    // c grows from its centre
                bounds(112.5, 12.5, 25.0, 25.0), // b shrinks to its centre
            ]
        );
        // From exactly the old layout to exactly the new one, whatever the progress says.
        assert_eq!(
            frame(&plan, -1.0),
            [
                bounds(0.0, 0.0, 100.0, 50.0),
                bounds(10.0, 10.0, 0.0, 0.0),
                bounds(100.0, 0.0, 50.0, 50.0),
            ]
        );
        assert_eq!(
            frame(&plan, 2.0),
            [
                bounds(50.0, 50.0, 50.0, 25.0),
                bounds(0.0, 0.0, 20.0, 20.0),
                bounds(125.0, 25.0, 0.0, 0.0),
            ]
        );
    }

    /// A frame is drawn as a settled view is, parents first, so the plan sorts its rects by depth
    /// once, and with them the rects whose header strips are drawn after.
    #[test]
    fn interpolation_plan_is_in_drawing_order() {
        let at = |id, depth, x| {
            let mut rect = rect(id, 0, x, 0.0, 10.0, 10.0, "r");
            rect.depth = depth;
            rect.fill = hsl(u16::from(depth), 50, 50);
            rect.header_fill = hsl(u16::from(depth), 60, 60);
            if depth == 3 {
                rect.kind = RectKind::Dir;
                rect.header_height = 0.0;
            }
            rect
        };
        let to = vec![at(1, 3, 0.0), at(2, 1, 10.0), at(3, 2, 20.0), at(4, 1, 30.0)];
        let plan = InterpolationPlan::new(&to, &to);
        let xs: Vec<f64> = frame(&plan, 1.0).iter().map(|bounds| bounds.x).collect();
        assert_eq!(xs, [10.0, 30.0, 20.0, 0.0]);
        let fills: Vec<&str> = (0..xs.len()).map(|index| plan.look(index).fill).collect();
        assert_eq!(
            fills,
            ["hsl(1,50%,50%)", "hsl(1,50%,50%)", "hsl(2,50%,50%)", "hsl(3,50%,50%)"]
        );
        let mut headers = plan.headers().to_vec();
        headers.sort_unstable();
        assert_eq!(headers, [0, 1, 2], "the folder drawn as one block has no strip");
    }

    #[test]
    fn treemap_label_names_the_folder_in_view() {
        assert_eq!(treemap_label(&[], '/'), "Treemap");
        let breadcrumb = [
            BreadcrumbEntry {
                id: 1,
                name: "/".into(),
            },
            BreadcrumbEntry {
                id: 2,
                name: "usr".into(),
            },
        ];
        assert_eq!(treemap_label(&breadcrumb, '/'), "Treemap of /usr");
    }

    #[test]
    fn filter_message_reads_the_toolbar() {
        assert_eq!(
            filter_message(" mp4, ,JPG ,", "  main ", "1.5", "1024"),
            ClientMessage::Filter {
                extensions: vec!["mp4".into(), "JPG".into()],
                min_size: 1536,
                name_pattern: "main".into(),
            }
        );
        // Empty or unreadable fields filter nothing.
        assert_eq!(
            filter_message("", "", "", "MiB"),
            ClientMessage::Filter {
                extensions: Vec::new(),
                min_size: 0,
                name_pattern: String::new(),
            }
        );
        assert!(matches!(
            filter_message("", "", "2", "x"),
            ClientMessage::Filter { min_size: 2, .. }
        ));
        assert!(matches!(
            filter_message("", "", "-3", "1"),
            ClientMessage::Filter { min_size: 0, .. }
        ));
    }

    #[test]
    fn reconnect_delay_backs_off_then_gives_up() {
        let delays: Vec<Option<u32>> = (1..=11).map(reconnect_delay).collect();
        assert_eq!(
            delays,
            [1, 2, 4, 8, 16, 30, 30, 30, 30, 30]
                .map(|seconds| Some(seconds * 1000))
                .into_iter()
                .chain([None])
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn tooltip_flips_away_from_the_windows_edges() {
        let window = (1000.0, 800.0);
        let tooltip = (200.0, 100.0);
        assert_eq!(tooltip_position((100.0, 100.0), tooltip, window), (114.0, 114.0));
        // Too near the right edge: left of the pointer, still below it.
        assert_eq!(tooltip_position((900.0, 100.0), tooltip, window), (692.0, 114.0));
        // Too near the bottom: above it.
        assert_eq!(tooltip_position((100.0, 700.0), tooltip, window), (114.0, 592.0));
        // Exactly fitting with the margin stays.
        assert_eq!(tooltip_position((778.0, 678.0), tooltip, window), (792.0, 692.0));
    }

    #[test]
    fn leaf_font_size_fits_the_name_within_bounds() {
        assert_eq!(leaf_font_size(28.0, 100.0, 3), None, "too narrow");
        assert_eq!(leaf_font_size(100.0, 13.0, 3), None, "too low");
        assert_eq!(leaf_font_size(300.0, 300.0, 3), Some(14), "at most 14px");
        assert_eq!(leaf_font_size(30.0, 300.0, 40), Some(9), "at least 9px");
        // 120px for 10 characters is 20px each across, but 24px high allows 10.8px.
        assert_eq!(leaf_font_size(120.0, 24.0, 10), Some(11));
        // 66px for 10 characters is 11px each.
        assert_eq!(leaf_font_size(66.0, 100.0, 10), Some(11));
        // An empty name counts as one character.
        assert_eq!(leaf_font_size(100.0, 100.0, 0), Some(14));
    }
}
