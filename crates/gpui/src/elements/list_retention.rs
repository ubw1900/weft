use super::*;
use crate::{HitboxId, PaintIndex, PrepaintStateIndex, TextStyle, WindowId, window::RowWindowReads};
use gpui_util::collections::{FxHashMap, FxHashSet, TypeIdHashSet};
use parking_lot::Mutex;
use std::{
    any::TypeId,
    cell::Cell,
    fs::File,
    io::Write as _,
    mem,
    sync::LazyLock,
    time::Instant as StatsInstant,
};

static ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("GPUI_LIST_RETENTION").is_none_or(|value| value != "0"));

/// `GPUI_LIST_RETENTION_STATS=1` logs rebuild reasons and timings for each retained list draw.
static STATS_ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("GPUI_LIST_RETENTION_STATS").is_some_and(|value| value != "0"));

// A dedicated stats file bypasses log filtering and rotation without overwriting older runs.
static STATS_FILE: LazyLock<Option<Mutex<Option<File>>>> = LazyLock::new(|| {
    let path = std::env::var_os("GPUI_LIST_RETENTION_STATS_FILE")?;
    let file = match File::options().write(true).create_new(true).open(&path) {
        Ok(file) => Some(file),
        Err(error) => {
            log::error!(
                "list retention stats: cannot create {path:?}: {error}; stats file output disabled"
            );
            None
        }
    };
    Some(Mutex::new(file))
});

fn log_stats(message: std::fmt::Arguments<'_>) {
    if let Some(output) = &*STATS_FILE {
        let mut output = output.lock();
        if let Some(file) = output.as_mut()
            && let Err(error) = writeln!(
                file,
                "{} [gpui::list_retention] {message}",
                chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f%:z"),
            )
        {
            log::error!("list retention stats: write failed: {error}; stats file output disabled");
            *output = None;
        }
    } else {
        log::info!("{message}");
    }
}

/// Views logged for each draw, slowest first.
#[cfg(feature = "profiler")]
const LOGGED_DRAW_VIEWS: usize = 8;

/// Logs how long a window draw took, its phases and its slowest views, so the rows a list
/// logged for the same frame can be told apart from the rest of the draw.
#[cfg(feature = "profiler")]
pub(crate) fn log_draw_stats(
    window: WindowId,
    frame: u64,
    list_only: bool,
    draw: Duration,
    phases: crate::profiler::DrawPhases,
    views: &[crate::profiler::ViewTiming],
) {
    if !*STATS_ENABLED {
        return;
    }
    let ms = |duration: Duration| duration.as_secs_f64() * 1000.;
    // A draw that redraws only a list records no phases.
    let phases = if list_only {
        "list redraw".to_string()
    } else {
        format!(
            "request_layout {:.2} ms, prepaint {:.2} ms, paint {:.2} ms",
            ms(phases.request_layout),
            ms(phases.prepaint),
            ms(phases.paint),
        )
    };
    let mut views = views.to_vec();
    views.sort_unstable_by(|a, b| b.self_duration.cmp(&a.self_duration));
    let views = views
        .iter()
        .take(LOGGED_DRAW_VIEWS)
        .map(|view| {
            format!(
                "{} {} {:.2} ms",
                view.name,
                view.phase.as_str(),
                ms(view.self_duration)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    log_stats(format_args!(
        "frame draw: window {window:?}, frame {frame}, draw {:.2} ms ({phases}); slow views [{views}]",
        ms(draw),
    ));
}

/// Time a composited list spends building rows in a frame before it leaves new rows that only
/// the compositor would scroll into for the frames after.
const OVERDRAW_BUILD_BUDGET: Duration = Duration::from_millis(3);

#[derive(Default)]
pub(super) struct RowRetention {
    // Recording fresh rows stays enabled during a refresh; replay checks the window separately.
    pub enabled: bool,
    pub requested: bool,
    pub rows: FxHashMap<usize, RowRecord>,
    pub scale_factor: f32,
    pub scroll_remainder: Pixels,
    pub last_scroll_offset: Option<Pixels>,
    scroll_direction: f32,
    last_pointer: Option<Point<Pixels>>,
    /// The pointer stayed put over the list since it last drew, so rows moving under it keep
    /// the hover they painted.
    hold_hover: bool,
    /// Time spent building rows in the layout being drawn.
    built: Duration,
    /// Whether the layout being drawn left rows in its overdraw unbuilt.
    pub deferred_overdraw: bool,
    /// The text style the list's rows are drawn in, read once per draw and kept while it is
    /// unchanged, so each row compares it by pointer.
    text_style: Rc<TextStyle>,
    stats: RetentionStats,
}

/// Why a row was built instead of replayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum RebuildReason {
    /// Not drawn last frame, e.g. entering the viewport.
    New,
    /// Its height was invalidated.
    Remeasured,
    Resized,
    SkippedFrame,
    /// The row drew something replay can't reproduce, or `None` when the window can't
    /// replay rows this frame.
    NotRetainable(Option<RetainBlocker>),
    Context,
    Hover,
    /// State only its own elements draw changed, such as an element's hover.
    ElementState(&'static std::panic::Location<'static>),
    /// A global it read changed.
    GlobalNotify(TypeId),
    EntityNotify(EntityId),
    Focus,
    /// Window focus, activation or hover it read changed.
    WindowState,
    /// Its prepainted region no longer covers the viewport, or it can't move in whole pixels.
    Moved(&'static str),
}

/// What kept a row's last drawing from being replayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum RetainBlocker {
    /// The row asked for another frame while drawing, e.g. to animate, from this location.
    FrameRequest(Option<&'static std::panic::Location<'static>>),
    /// Output replay doesn't carry, such as an input handler.
    Output(&'static str),
}

impl RetainBlocker {
    fn frame_request(window: &Window) -> Self {
        Self::FrameRequest(window.last_row_rebuild_request.get())
    }
}

#[derive(Default)]
struct RetentionStats {
    list: usize,
    window: Option<WindowId>,
    frame: u64,
    bounds: Bounds<Pixels>,
    requested: bool,
    recording: bool,
    status: Option<&'static str>,
    records_before: usize,
    replayed: usize,
    rebuilt: Vec<RebuildReason>,
    prepaint: Duration,
    slowest_layout: Option<(usize, Duration)>,
    /// Where the draw's time went, for the breakdown each report ends with.
    breakdown: StatsBreakdown,
}

#[derive(Default)]
pub(super) struct StatsBreakdown {
    /// Laying out the rows, including building those not replayed.
    pub layout: Duration,
    /// Building rows that weren't replayed.
    build: Duration,
    /// Checking whether rows can be replayed.
    checks: Duration,
    /// Copying replayed rows' prepaint output.
    replay_prepaint: Duration,
    /// Copying replayed rows' paint output.
    pub replay_paint: Duration,
    /// Operations the scene visited and skipped as clipped away while replaying rows.
    pub scene_ops: (usize, usize),
}

impl RetentionStats {
    fn record(&mut self, reason: RebuildReason) {
        if *STATS_ENABLED {
            self.rebuilt.push(reason);
        }
    }

    fn record_layout(&mut self, index: usize, started: Option<StatsInstant>) {
        if let Some(started) = started {
            let elapsed = started.elapsed();
            self.breakdown.build += elapsed;
            if self.slowest_layout.is_none_or(|(_, slowest)| elapsed > slowest) {
                self.slowest_layout = Some((index, elapsed));
            }
        }
    }

    fn report(
        &mut self,
        layouts: &VecDeque<ItemLayout>,
        remaining: usize,
        paint_started: Option<StatsInstant>,
        cx: &App,
    ) {
        let paint = paint_started.map_or(Duration::ZERO, |started| started.elapsed());
        let prepaint = mem::take(&mut self.prepaint);
        let slowest_layout = mem::take(&mut self.slowest_layout);
        let replayed = mem::take(&mut self.replayed);
        let rebuilt = mem::take(&mut self.rebuilt);
        let breakdown = mem::take(&mut self.breakdown);
        if rebuilt.is_empty() && replayed == 0 && slowest_layout.is_none() {
            return;
        }
        let mut counts = FxHashMap::<String, usize>::default();
        for reason in &rebuilt {
            let label = match reason {
                RebuildReason::EntityNotify(entity) => {
                    #[cfg(feature = "profiler")]
                    let location = cx.notify_locations.get(entity).copied();
                    #[cfg(not(feature = "profiler"))]
                    let location: Option<&std::panic::Location> = {
                        let _ = cx;
                        None
                    };
                    match location {
                        Some(location) => format!("notify {entity:?} at {location}"),
                        None => format!("notify {entity:?}"),
                    }
                }
                RebuildReason::GlobalNotify(global_type) => {
                    #[cfg(feature = "profiler")]
                    let source = cx.global_notify_sources.get(global_type).copied();
                    #[cfg(not(feature = "profiler"))]
                    let source: Option<(&str, &std::panic::Location)> = {
                        let _ = global_type;
                        None
                    };
                    match source {
                        Some((global, location)) => format!("GlobalNotify {global} at {location}"),
                        None => "GlobalNotify".to_string(),
                    }
                }
                RebuildReason::ElementState(location) => format!("ElementState at {location}"),
                RebuildReason::Moved(reason) => format!("Moved: {reason}"),
                RebuildReason::NotRetainable(None) => "NotRetainable: window".to_string(),
                RebuildReason::NotRetainable(Some(RetainBlocker::FrameRequest(location))) => {
                    match location {
                        Some(location) => format!("NotRetainable: frame request at {location}"),
                        None => "NotRetainable: frame request".to_string(),
                    }
                }
                RebuildReason::NotRetainable(Some(RetainBlocker::Output(output))) => {
                    format!("NotRetainable: {output}")
                }
                reason => format!("{reason:?}"),
            };
            *counts.entry(label).or_default() += 1;
        }
        let mut counts = counts.into_iter().collect::<Vec<_>>();
        counts.sort_by(|a, b| b.1.cmp(&a.1));
        let summary = counts
            .iter()
            .map(|(label, count)| format!("{count} × {label}"))
            .collect::<Vec<_>>()
            .join(", ");
        let slowest = slowest_layout.map_or_else(
            || "none".to_string(),
            |(index, elapsed)| format!("row {index}: {:.2} ms", elapsed.as_secs_f64() * 1000.),
        );
        let retained = layouts.iter().filter(|item| item.retention.is_some()).count();
        let first = layouts.iter().map(|item| item.index).min();
        let last = layouts.iter().map(|item| item.index).max();
        let ms = |duration: Duration| duration.as_secs_f64() * 1000.;
        log_stats(format_args!(
            "list rows: {replayed} replayed, {} rebuilt ({summary}); prepaint {:.2} ms, paint {:.2} ms, slowest layout {slowest}; list {}, window {:?}, frame {}, requested {}, enabled {}, recording {}, status {:?}, records {} before, {remaining} unused -> {retained} retained, layouts {}, rows {:?}, bounds {:?}; breakdown: layout {:.2} ms (build {:.2} ms, checks {:.2} ms), replay prepaint {:.2} ms, replay paint {:.2} ms, scene ops {} visited / {} skipped",
            rebuilt.len(),
            prepaint.as_secs_f64() * 1000.,
            paint.as_secs_f64() * 1000.,
            self.list,
            self.window,
            self.frame,
            self.requested,
            self.status == Some("enabled"),
            self.recording,
            self.status,
            self.records_before,
            layouts.len(),
            first.zip(last),
            self.bounds,
            ms(breakdown.layout),
            ms(breakdown.build),
            ms(breakdown.checks),
            ms(breakdown.replay_prepaint),
            ms(breakdown.replay_paint),
            breakdown.scene_ops.0,
            breakdown.scene_ops.1,
        ));
    }
}

pub(super) struct RowRecord {
    frame: u64,
    sequence: u64,
    pub prepaint: Range<PrepaintStateIndex>,
    pub paint: Range<PaintIndex>,
    pub origin: Point<Pixels>,
    painted_origin: Point<Pixels>,
    region: Bounds<Pixels>,
    viewport: Bounds<Pixels>,
    size: Size<Pixels>,
    hitboxes: Vec<Hitbox>,
    /// Its hitboxes whose hover it read while drawing, the only ones whose hover changes
    /// what it draws.
    hover_reads: SmallVec<[HitboxId; 2]>,
    /// Those of `hover_reads` that painted as hovered.
    hovered: SmallVec<[HitboxId; 2]>,
    /// The focus inside it when it painted.
    focus: Option<FocusId>,
    /// Window state it read, which a window refresh for focus or activation leaves to it.
    window_reads: RowWindowReads,
    /// Element states the row used while it was built and laid out, before its recorded
    /// prepaint range, such as animation start times. Replays keep them alive.
    layout_states: Vec<(GlobalElementId, TypeId)>,
    /// Set through the row's [`ListRowInvalidator`] by listeners it painted.
    invalidated: Rc<Cell<Option<&'static std::panic::Location<'static>>>>,
    accessed: FxHashSet<EntityId>,
    globals: TypeIdHashSet,
    text_style: Rc<TextStyle>,
    rem_size: Pixels,
    scale_factor: f32,
    opacity: f32,
    pointer: Point<Pixels>,
    blocker: Option<RetainBlocker>,
    /// Shown away from where it was built, and away from the pointer, when the last press began.
    press_exempt: bool,
    /// The scrollers nested in it, which a replay moves with their scroll.
    nested: Vec<NestedRecord>,
    /// The hitboxes of each nested scroller's content from its prepaint, until its paint
    /// records `nested`.
    nested_hitboxes: Vec<(crate::ScrollLayerId, Range<usize>)>,
    /// The scroll thumbs it painted: the layer each follows, its ratio, and its scene
    /// operations relative to the row's first.
    thumbs: Vec<(crate::ScrollLayerId, f32, Range<usize>)>,
    /// The nested scrollers the replay of this frame moves, as indices into `nested`, with how
    /// far their content moves.
    nested_shifts: SmallVec<[(usize, Point<Pixels>); 1]>,
    /// Shown with a nested scroller moved since it was built, whose listeners still hold the
    /// positions they were built at.
    nested_moved: bool,
}

/// A scroller nested in a retained row, as the row last drew it.
struct NestedRecord {
    id: crate::ScrollLayerId,
    /// The hitboxes of its content, as indices into the row's.
    hitboxes: Range<usize>,
    /// Its scene operations, from its `BeginScrollLayer` through its `EndScrollLayer`, relative
    /// to the row's first.
    operations: Range<usize>,
    offset: std::rc::Weak<RefCell<Point<Pixels>>>,
    /// The offset and scroll the row last drew it at.
    drawn: Point<Pixels>,
    scroll: crate::compositor::NestedScroll,
    /// How far past its viewport it was painted when the row was built, in device pixels.
    built_margin: f32,
}

impl RowRecord {
    fn new(text_style: &Rc<TextStyle>, window: &Window, cx: &App) -> Self {
        Self {
            frame: window.draw_count,
            sequence: cx.notify_seq,
            prepaint: PrepaintStateIndex::default()..PrepaintStateIndex::default(),
            paint: PaintIndex::default()..PaintIndex::default(),
            origin: Point::default(),
            painted_origin: Point::default(),
            region: Bounds::default(),
            viewport: Bounds::default(),
            size: Size::default(),
            hitboxes: Vec::new(),
            hover_reads: SmallVec::new(),
            hovered: SmallVec::new(),
            focus: None,
            window_reads: RowWindowReads::default(),
            layout_states: Vec::new(),
            invalidated: Rc::default(),
            accessed: FxHashSet::default(),
            globals: TypeIdHashSet::default(),
            text_style: text_style.clone(),
            rem_size: window.rem_size(),
            scale_factor: window.scale_factor(),
            opacity: window.element_opacity,
            pointer: window.mouse_position(),
            blocker: None,
            press_exempt: false,
            nested: Vec::new(),
            nested_hitboxes: Vec::new(),
            thumbs: Vec::new(),
            nested_shifts: SmallVec::new(),
            nested_moved: false,
        }
    }

    pub(super) fn has_nested_shifts(&self) -> bool {
        !self.nested_shifts.is_empty()
    }

    /// Works out how far each scroller nested in the row moved since the row last drew, for its
    /// replay to move the content by, or why a replay can't show that.
    fn prepare_nested_shifts(&mut self, window: &Window) -> Option<&'static str> {
        self.nested_shifts.clear();
        let scale_factor = window.scale_factor();
        for (index, nested) in self.nested.iter().enumerate() {
            let Some(offset) = nested.offset.upgrade() else {
                continue;
            };
            let moved = *offset.borrow() - nested.drawn;
            let horizontal = nested.scroll.horizontal;
            let (along, across) = if horizontal {
                (moved.x, moved.y)
            } else {
                (moved.y, moved.x)
            };
            if across != Pixels::ZERO {
                return Some("nested scroller moved across its axis");
            }
            // Whole device pixels keep the replayed glyphs where a rebuild would draw them. The
            // fraction stays in the offset for a later replay or rebuild to show.
            let device = (along.0 * scale_factor).round();
            if device == 0. {
                continue;
            }
            // What stays painted past the viewport lets the compositor keep scrolling until the
            // main thread paints more. A glide hands back half the margin at a time, so a
            // quarter left lets it replay once before rebuilding.
            if nested.scroll.painted_margin - device.abs() < nested.built_margin / 4. {
                return Some("nested scroll left its painted region");
            }
            let scroll_top = nested.scroll.scroll_top - device;
            if scroll_top < -0.5 || scroll_top > nested.scroll.max_scroll + 0.5 {
                return Some("nested scroll past its end");
            }
            let along = px(device / scale_factor);
            let shift = if horizontal {
                point(along, Pixels::ZERO)
            } else {
                point(Pixels::ZERO, along)
            };
            self.nested_shifts.push((index, shift));
        }
        // The hitboxes of a scroller inside another would take only one of their moves.
        let nested = &self.nested;
        let overlapping = self.nested_shifts.iter().any(|(a, _)| {
            self.nested_shifts.iter().any(|(b, _)| {
                a != b
                    && nested[*a].operations.start < nested[*b].operations.end
                    && nested[*b].operations.start < nested[*a].operations.end
            })
        });
        if overlapping {
            self.nested_shifts.clear();
            return Some("nested scrollers moved together");
        }
        None
    }

    /// Why the row can't be replayed this frame, or `None` if it can. `text_style` is the
    /// list's [`RowRetention::text_style`].
    fn rebuild_reason(
        &self,
        text_style: &Rc<TextStyle>,
        window: &Window,
        cx: &App,
    ) -> Option<RebuildReason> {
        if self.frame + 1 != window.draw_count {
            return Some(RebuildReason::SkippedFrame);
        }
        if let Some(blocker) = self.blocker {
            return Some(RebuildReason::NotRetainable(Some(blocker)));
        }
        if let Some(location) = self.invalidated.get() {
            return Some(RebuildReason::ElementState(location));
        }
        if !window.can_retain_list_rows(cx) {
            return Some(RebuildReason::NotRetainable(None));
        }
        if (!Rc::ptr_eq(&self.text_style, text_style) && *self.text_style != **text_style)
            || self.rem_size != window.rem_size()
            || self.scale_factor != window.scale_factor()
            || self.opacity != window.element_opacity
        {
            return Some(RebuildReason::Context);
        }
        // Elements painting hover from state, or from the pointer itself, redraw the row through
        // their listeners; what is left is hover read from hitboxes, which only changes when the
        // hitboxes it read change hover, e.g. as the pointer crosses them or a freeze starts or
        // ends. Crossing its other hitboxes leaves what it draws as it was.
        if !window.list_hover_held()
            && self.hovered != window.hovered_hitboxes(&self.hover_reads)
        {
            return Some(RebuildReason::Hover);
        }
        if cx.global_notify_seq > self.sequence
            && let Some(global_type) = self.globals.iter().find(|global_type| {
                cx.global_notify_seq_by_type
                    .get(*global_type)
                    .is_some_and(|sequence| *sequence > self.sequence)
            })
        {
            return Some(RebuildReason::GlobalNotify(*global_type));
        }
        // Every notification advances `notify_seq`, so none since the row drew skips the lookups.
        if cx.notify_seq > self.sequence
            && let Some(entity) = self.accessed.iter().find(|entity| {
                cx.content_notify_seq
                    .get(*entity)
                    .is_some_and(|sequence| *sequence > self.sequence)
            })
        {
            return Some(RebuildReason::EntityNotify(*entity));
        }
        // Replays keep the focused element working, as the dispatch tree they copy carries
        // the focus; only focus entering, leaving or moving within the row changes its look.
        if window.list_row_focus(&self.prepaint) != self.focus {
            return Some(RebuildReason::Focus);
        }
        if !self.window_reads.hold(window, cx) {
            return Some(RebuildReason::WindowState);
        }
        None
    }

    /// Whether a pointer event at `position` has to rebuild the row. A `Press` also marks the
    /// rows it leaves alone, for the rest of that press to leave alone too.
    pub(super) fn needs_input_refresh(
        &mut self,
        refresh: RowInputRefresh,
        position: Point<Pixels>,
    ) -> bool {
        if self.painted_origin == self.origin && !self.nested_moved {
            // A press can land on it as it is, so moving during that press has to rebuild it.
            self.press_exempt = false;
            return false;
        }
        let painted = Bounds {
            origin: self.painted_origin,
            size: self.size,
        };
        let current = Bounds {
            origin: self.origin,
            size: self.size,
        };
        let hovers = current.contains(&position)
            || painted.contains(&self.pointer)
            || self.hitboxes.iter().any(|hitbox| {
                hitbox
                    .bounds
                    .intersect(&hitbox.content_mask.bounds)
                    .contains(&position)
            });
        // Its listeners test the pointer against where the row was built.
        let reaches = hovers || painted.contains(&position);
        match refresh {
            RowInputRefresh::Hover => hovers,
            RowInputRefresh::Press => {
                self.press_exempt = !reaches;
                reaches
            }
            RowInputRefresh::Pressed => !self.press_exempt || reaches,
            RowInputRefresh::All => true,
        }
    }

    fn move_blocker(
        &self,
        origin: Point<Pixels>,
        viewport: Bounds<Pixels>,
        window: &Window,
    ) -> Option<&'static str> {
        let delta = origin - self.origin;
        let scaled = delta.scale(window.scale_factor());
        let integral = (scaled.x.0 - scaled.x.0.round()).abs() < 0.001
            && (scaled.y.0 - scaled.y.0.round()).abs() < 0.001;
        let mut region = self.region;
        region.origin += delta;
        let old_bounds = Bounds {
            origin: self.origin,
            size: self.size,
        };
        let new_bounds = Bounds {
            origin,
            size: self.size,
        };
        // Only the part of the viewport the row covers has to have been prepared, so a row
        // prepared whole replays wherever it moves.
        let shown = new_bounds.intersect(&viewport);
        let pointer = window.mouse_position();
        // Moving under the pointer changes what it hovers, unless hover is frozen or held.
        if !integral {
            Some("fractional pixels")
        } else if self.viewport != viewport {
            Some("viewport changed")
        } else if !shown.is_empty() && region.intersect(&shown) != shown {
            Some("prepared region exhausted")
        } else if delta != Point::default()
            && !window.list_hover_frozen()
            && !window.list_hover_held()
            && (old_bounds.contains(&pointer) || new_bounds.contains(&pointer))
        {
            Some("pointer hover")
        } else {
            None
        }
    }
}

impl ItemLayout {
    /// Builds the row, recording it for replay when `retain` holds the list's text style.
    pub(super) fn fresh(
        index: usize,
        available: Size<AvailableSpace>,
        retain: Option<&Rc<TextStyle>>,
        boundary: &Option<(crate::WindowInvalidator, usize)>,
        render_item: &mut RenderItemFn,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let mut record = retain.map(|text_style| RowRecord::new(text_style, window, cx));
        let retain = retain.is_some();
        let row = record.as_ref().map(|record| ListRowInvalidator {
            invalidated: record.invalidated.clone(),
            boundary: boundary.clone(),
            owner: window.current_view(),
        });
        let building = mem::replace(&mut window.building_list_row, row);
        let animation_requests = window.row_rebuild_requests.get();
        let states_start = window.prepaint_element_states_len();
        let outer_reads = retain.then(|| window.begin_row_window_reads());
        let mut render = |cx: &mut App| {
            let mut element = render_item(index, window, cx);
            let size = element.layout_as_root(available, window, cx);
            (element, size)
        };
        let (((element, size), accessed), globals) = if retain {
            cx.detect_accessed_globals(|cx| cx.detect_accessed_entities(render))
        } else {
            ((render(cx), FxHashSet::default()), TypeIdHashSet::default())
        };
        window.building_list_row = building;
        if let Some(record) = record.as_mut()
            && let Some(outer_reads) = outer_reads
        {
            record.window_reads = window.end_row_window_reads(outer_reads);
            record.accessed = accessed;
            record.globals = globals;
            record.accessed.insert(window.current_view());
            record.layout_states = window.prepaint_element_states_since(states_start);
            record.blocker = (window.row_rebuild_requests.get() != animation_requests)
                .then(|| RetainBlocker::frame_request(window));
            record.size = size;
        }
        Self {
            index,
            element: Some(element),
            size,
            origin: Point::default(),
            retention: record,
        }
    }
}

impl StateInner {
    pub(super) fn layout_item(
        &mut self,
        index: usize,
        item: &ListItem,
        available: Size<AvailableSpace>,
        render_item: &mut RenderItemFn,
        window: &mut Window,
        cx: &mut App,
    ) -> ItemLayout {
        if self.retention.enabled {
            let record = self.retention.rows.remove(&index);
            let reason = if let Some(size) = item.size() {
                match record {
                    None => RebuildReason::New,
                    Some(record) if record.size != size => RebuildReason::Resized,
                    Some(record) => {
                        let started = RowRetention::stats_start();
                        let reason = record.rebuild_reason(&self.retention.text_style, window, cx);
                        self.retention.stats.breakdown.checks +=
                            RowRetention::stats_elapsed(started);
                        let Some(reason) = reason else {
                            return ItemLayout {
                                index,
                                element: None,
                                size,
                                origin: Point::default(),
                                retention: Some(record),
                            };
                        };
                        reason
                    }
                }
            } else {
                RebuildReason::Remeasured
            };
            self.retention.stats.record(reason);
        }
        let started = StatsInstant::now();
        let item = ItemLayout::fresh(
            index,
            available,
            self.retention
                .enabled
                .then_some(&self.retention.text_style),
            &self.boundary,
            render_item,
            window,
            cx,
        );
        self.retention.built += started.elapsed();
        self.retention
            .record_layout(index, RowRetention::stats_enabled().then_some(started));
        item
    }

    /// Starts accounting the rows a layout builds.
    pub(super) fn begin_layout_budget(&mut self) {
        self.retention.built = Duration::ZERO;
        self.retention.deferred_overdraw = false;
    }

    /// Whether to leave a new row that only the compositor would scroll into unbuilt this
    /// frame, as the rows built so far took the frame's budget. The list draws again in the
    /// next frame to build it, so a scroll that reveals many rows spreads their cost.
    pub(super) fn defer_overdraw_row(&mut self, index: usize, item: &ListItem) -> bool {
        let defer = self.composited
            && self.retention.enabled
            && item.size().is_some()
            && !self.retention.rows.contains_key(&index)
            && self.retention.built >= OVERDRAW_BUILD_BUDGET;
        self.retention.deferred_overdraw |= defer;
        defer
    }

    /// Whether to stop the layout at a row below the viewport that was never measured, as the
    /// rows built so far took the frame's budget. Unlike a measured row it can't be stepped
    /// over, since the rows past it are placed by its height, so they wait with it for the next
    /// frame. Revealing many rows at once, such as opening a fold, then builds only the visible
    /// ones before drawing instead of every new row of the overdraw.
    pub(super) fn defer_unmeasured_overdraw_row(&mut self) -> bool {
        let defer = self.composited
            && self.retention.enabled
            && self.retention.built >= OVERDRAW_BUILD_BUDGET;
        self.retention.deferred_overdraw |= defer;
        defer
    }

    pub(super) fn prepaint_retained_item(
        &mut self,
        item: &mut ItemLayout,
        origin: Point<Pixels>,
        bounds: Bounds<Pixels>,
        render_item: &mut RenderItemFn,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        if !self.retention.enabled || item.retention.is_none() {
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                if let Some(element) = item.element.as_mut() {
                    window.with_scroll_layer_prepaint(self.composited, |window| {
                        element.prepaint_at(origin, window, cx);
                    });
                }
            });
            return true;
        }
        let clip = bounds.intersect(&window.content_mask().bounds);
        if self.retention.hold_hover
            && item.element.is_none()
            && item
                .retention
                .as_ref()
                .is_some_and(|record| record.origin != origin)
        {
            window.hold_list_hover(cx);
        }
        let started = RowRetention::stats_start();
        let mut rebuild_reason = item
            .retention
            .as_ref()
            .filter(|_| item.element.is_none())
            .and_then(|record| {
                record
                    .rebuild_reason(&self.retention.text_style, window, cx)
                    .or_else(|| {
                        record.move_blocker(origin, clip, window).map(RebuildReason::Moved)
                    })
            });
        if rebuild_reason.is_none()
            && item.element.is_none()
            && let Some(record) = item.retention.as_mut()
        {
            rebuild_reason = record
                .prepare_nested_shifts(window)
                .map(RebuildReason::Moved);
        }
        self.retention.stats.breakdown.checks += RowRetention::stats_elapsed(started);
        if let Some(reason) = rebuild_reason {
            self.retention.stats.record(reason);
            let started = RowRetention::stats_start();
            let fresh = ItemLayout::fresh(
                item.index,
                size(bounds.size.width.into(), AvailableSpace::MinContent),
                Some(&self.retention.text_style),
                &self.boundary,
                render_item,
                window,
                cx,
            );
            self.retention.record_layout(item.index, started);
            if fresh.size != item.size {
                self.retention.clear_rows(
                    self.retention.stats.list,
                    format_args!(
                        "row {} resized during prepaint: {:?} -> {:?}",
                        item.index, item.size, fresh.size,
                    ),
                );
                return false;
            }
            *item = fresh;
        }
        let Some(record) = item.retention.as_mut() else {
            return true;
        };
        let replay_started = item
            .element
            .is_none()
            .then(RowRetention::stats_start)
            .flatten();
        if item.element.is_none() {
            // Kept outside the recorded range, which the next replay copies as it is.
            window.keep_element_states(&record.layout_states);
        }
        let mut region = bounds;
        let leading_screens = 1. - self.retention.scroll_direction * 0.5;
        region.origin.y -= bounds.size.height * leading_screens;
        region.size.height += bounds.size.height * 2.;
        let animation_requests = window.row_rebuild_requests.get();
        let start = window.prepaint_index();
        let (_, output) = window.with_list_row_region(clip, region, None, |window| {
            if let Some(element) = item.element.as_mut() {
                let outer_reads = window.begin_row_window_reads();
                let ((_, accessed), globals) = cx.detect_accessed_globals(|cx| {
                    cx.detect_accessed_entities(|cx| {
                        window.with_scroll_layer_prepaint(self.composited, |window| {
                            element.prepaint_at(origin, window, cx);
                        })
                    })
                });
                record
                    .window_reads
                    .extend(&window.end_row_window_reads(outer_reads));
                record.accessed.extend(accessed);
                record.globals.extend(globals);
            } else {
                let delta = origin - record.origin;
                let nested = record
                    .nested_shifts
                    .iter()
                    .filter_map(|&(index, shift)| {
                        let nested = &record.nested[index];
                        let mut viewport = window.rendered_scroll_layer_viewport(
                            record.paint.start.scene_index + nested.operations.start,
                        )?;
                        viewport.origin += delta;
                        Some((nested.hitboxes.clone(), shift, viewport))
                    })
                    .collect::<SmallVec<[_; 1]>>();
                window.reuse_prepaint_translated(
                    record.prepaint.clone(),
                    &record.hitboxes,
                    delta,
                    &nested,
                );
                cx.entities.extend_accessed(record.accessed.iter().copied());
            }
        });
        self.retention.stats.breakdown.replay_prepaint +=
            RowRetention::stats_elapsed(replay_started);
        let end = window.prepaint_index();
        record.prepaint = start..end;
        record.hitboxes = output.hitboxes;
        if item.element.is_some() {
            record.nested_hitboxes = output.nested_hitboxes;
        }
        if record.blocker.is_none() {
            record.blocker = window
                .list_row_prepaint_blocker(&record.prepaint)
                .map(RetainBlocker::Output)
                .or_else(|| {
                    (window.row_rebuild_requests.get() != animation_requests)
                        .then(|| RetainBlocker::frame_request(window))
                });
        }
        if item.element.is_some() {
            record.region = region;
        }
        record.viewport = clip;
        true
    }
}

impl RowRetention {
    pub fn enabled() -> bool {
        *ENABLED
    }

    pub(super) fn stats_enabled() -> bool {
        *STATS_ENABLED
    }

    /// Reads the text style the rows are drawn in, once per draw rather than once per row.
    pub(super) fn refresh_text_style(&mut self, window: &Window) {
        let text_style = window.text_style();
        if *self.text_style != text_style {
            self.text_style = Rc::new(text_style);
        }
    }

    pub(super) fn begin_stats(
        &mut self,
        list: usize,
        bounds: Bounds<Pixels>,
        config: &ListConfig,
        window: &Window,
        cx: &App,
    ) {
        if !*STATS_ENABLED {
            return;
        }
        let status = if !config.retain_rows {
            "not requested"
        } else if config.sizing_behavior != ListSizingBehavior::Auto {
            "sizing behavior"
        } else {
            window.list_row_retention_blocker(cx).unwrap_or("enabled")
        };
        let stats = &mut self.stats;
        stats.list = list;
        stats.window = Some(window.window_handle().window_id());
        stats.frame = window.draw_count;
        stats.bounds = bounds;
        stats.requested = config.retain_rows;
        stats.recording = self.enabled;
        stats.records_before = self.rows.len();
        if status == "window refresh" {
            log_stats(format_args!(
                "list retention refresh: list {list}, window {:?}, frame {}, recording {}, last request {:?}",
                stats.window,
                stats.frame,
                stats.recording,
                window.last_refresh_request,
            ));
        }
        if stats.status != Some(status) {
            log_stats(format_args!(
                "list retention state: list {list}, window {:?}, frame {}, {:?} -> {status}, requested {}, sizing {:?}, records {}, bounds {bounds:?}",
                stats.window,
                stats.frame,
                stats.status,
                config.retain_rows,
                config.sizing_behavior,
                stats.records_before,
            ));
            stats.status = Some(status);
        }
    }

    #[track_caller]
    pub(super) fn log_removed(
        &self,
        list: usize,
        previous_count: usize,
        reason: std::fmt::Arguments<'_>,
    ) {
        if self.rows.len() != previous_count {
            self.log_invalidation(list, previous_count, reason);
        }
    }

    #[track_caller]
    fn log_invalidation(&self, list: usize, previous_count: usize, reason: std::fmt::Arguments<'_>) {
        if *STATS_ENABLED {
            // Mutations outside drawing refer to the last layout, not a new frame.
            log_stats(format_args!(
                "list retention invalidated: list {list}, last layout window {:?} frame {}, records {previous_count} -> {}, reason {reason}, caller {}",
                self.stats.window,
                self.stats.frame,
                self.rows.len(),
                std::panic::Location::caller(),
            ));
        }
    }

    #[track_caller]
    pub(super) fn clear_rows(&mut self, list: usize, reason: std::fmt::Arguments<'_>) {
        let previous_count = self.rows.len();
        self.rows.clear();
        self.log_invalidation(list, previous_count, reason);
    }

    pub(super) fn stats_start() -> Option<StatsInstant> {
        (*STATS_ENABLED).then(StatsInstant::now)
    }

    pub(super) fn stats_elapsed(started: Option<StatsInstant>) -> Duration {
        started.map_or(Duration::ZERO, |started| started.elapsed())
    }

    pub(super) fn breakdown(&mut self) -> &mut StatsBreakdown {
        &mut self.stats.breakdown
    }

    pub(super) fn record_layout(&mut self, index: usize, started: Option<StatsInstant>) {
        self.stats.record_layout(index, started);
    }

    pub(super) fn record_prepaint(&mut self, started: Option<StatsInstant>) {
        if let Some(started) = started {
            self.stats.prepaint += started.elapsed();
        }
    }

    pub(super) fn report_stats(
        &mut self,
        layouts: &VecDeque<ItemLayout>,
        paint_started: Option<StatsInstant>,
        cx: &App,
    ) {
        if *STATS_ENABLED {
            self.stats.replayed = layouts.iter().filter(|item| item.element.is_none()).count();
            self.stats.report(layouts, self.rows.len(), paint_started, cx);
        }
    }

    /// Moves the rows drawn last frame to where a cached view's reuse copied them in this one,
    /// so the next frame that draws the list replays them instead of rebuilding every row.
    pub(super) fn carry_over(
        &mut self,
        reused_paint: &Range<PaintIndex>,
        paint_to: &PaintIndex,
        reused_prepaint: &[(Range<PrepaintStateIndex>, PrepaintStateIndex)],
        frame: u64,
    ) {
        for record in self.rows.values_mut() {
            if record.frame + 1 != frame || !PaintIndex::range_contains(reused_paint, &record.paint)
            {
                continue;
            }
            let Some((reused, prepaint_to)) = reused_prepaint
                .iter()
                .find(|(reused, _)| PrepaintStateIndex::range_contains(reused, &record.prepaint))
            else {
                continue;
            };
            let prepaint = PrepaintStateIndex::moved(&record.prepaint, &reused.start, prepaint_to);
            let paint = PaintIndex::moved(&record.paint, &reused_paint.start, paint_to);
            if let (Some(prepaint), Some(paint)) = (prepaint, paint) {
                record.prepaint = prepaint;
                record.paint = paint;
                record.frame = frame;
            }
        }
    }

    pub(super) fn prepare_for_pointer(&mut self, bounds: Bounds<Pixels>, window: &Window) {
        let pointer = window.mouse_position();
        self.hold_hover = self.last_pointer == Some(pointer) && bounds.contains(&pointer);
        self.last_pointer = Some(pointer);
    }

    pub(super) fn prepare_for_scroll(&mut self, offset: Pixels) {
        if let Some(previous) = self.last_scroll_offset {
            let delta = offset - previous;
            if delta != Pixels::ZERO {
                self.scroll_direction = delta.0.signum();
            }
        } else {
            self.scroll_direction = 0.;
        }
        self.last_scroll_offset = Some(offset);
    }

    pub(super) fn overdraw(&self, overdraw: Pixels) -> (Pixels, Pixels) {
        let leading = if self.enabled {
            overdraw * (1. - self.scroll_direction * 0.5)
        } else {
            overdraw
        };
        (leading, overdraw * 2. - leading)
    }

    pub fn paint_item(
        item: &mut ItemLayout,
        boundary: &Option<(crate::WindowInvalidator, usize)>,
        owner: EntityId,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let Some(record) = item.retention.as_mut() else {
            if let Some(element) = item.element.as_mut() {
                element.paint(window, cx);
            }
            return false;
        };
        let delta = item.origin - record.origin;
        let mut region = record.region;
        if item.element.is_none() {
            region.origin += delta;
        }
        let animation_requests = window.row_rebuild_requests.get();
        let row = ListRowInvalidator {
            invalidated: record.invalidated.clone(),
            boundary: boundary.clone(),
            owner,
        };
        let viewport = record.viewport;
        let (paint, output) = window.with_list_row_region(viewport, region, Some(row), |window| {
            let start = window.paint_index();
            if let Some(element) = item.element.as_mut() {
                let outer_reads = window.begin_row_window_reads();
                let ((_, accessed), globals) = cx.detect_accessed_globals(|cx| {
                    cx.detect_accessed_entities(|cx| element.paint(window, cx))
                });
                record
                    .window_reads
                    .extend(&window.end_row_window_reads(outer_reads));
                record.accessed.extend(accessed);
                record.globals.extend(globals);
            } else {
                // Its entities were recorded by its prepaint replay, in every scope that also
                // collects paint's, so only prepaint records them.
                let scale_factor = window.scale_factor();
                let base = record.paint.start.scene_index;
                let mut shifts = Vec::new();
                for &(index, shift) in &record.nested_shifts {
                    let nested = &mut record.nested[index];
                    let device = shift.scale(scale_factor);
                    let horizontal = nested.scroll.horizontal;
                    let scrolled = -if horizontal { device.x.0 } else { device.y.0 };
                    nested.scroll.scroll_top += scrolled;
                    nested.scroll.painted_margin -= scrolled.abs();
                    nested.drawn += shift;
                    shifts.push(crate::scene::SceneShift {
                        operations: base + nested.operations.start..base + nested.operations.end,
                        delta: device,
                        scroll: Some(nested.scroll),
                    });
                    // Thumbs follow vertical scroll only, as the compositor moves them.
                    for (layer, ratio, operations) in &record.thumbs {
                        if *layer == nested.id && !horizontal {
                            shifts.push(crate::scene::SceneShift {
                                operations: base + operations.start..base + operations.end,
                                delta: point(
                                    crate::ScaledPixels(0.),
                                    crate::ScaledPixels(scrolled * ratio),
                                ),
                                scroll: None,
                            });
                        }
                    }
                }
                record.nested_moved |= !shifts.is_empty();
                record.nested_shifts.clear();
                window.reuse_paint_translated(record.paint.clone(), delta, &shifts);
            }
            start..window.paint_index()
        });
        if item.element.is_some() {
            let base = paint.start.scene_index;
            let nested_hitboxes = mem::take(&mut record.nested_hitboxes);
            record.nested = output
                .nested_layers
                .into_iter()
                .map(|layer| NestedRecord {
                    id: layer.id,
                    hitboxes: nested_hitboxes
                        .iter()
                        .find(|(id, _)| *id == layer.id)
                        .map_or(0..0, |(_, hitboxes)| hitboxes.clone()),
                    operations: layer.operations.start - base..layer.operations.end - base,
                    offset: layer.offset,
                    drawn: layer.drawn,
                    scroll: layer.scroll,
                    built_margin: layer.scroll.painted_margin,
                })
                .collect();
            record.thumbs = output
                .thumbs
                .into_iter()
                .map(|(layer, ratio, operations)| {
                    (layer, ratio, operations.start - base..operations.end - base)
                })
                .collect();
        }
        record.paint = paint;
        // A replay copies output that already passed this check and requests no frames, so
        // only a built row is scanned, which would otherwise walk every operation it painted.
        if item.element.is_some() && record.blocker.is_none() {
            record.blocker = window
                .list_row_paint_blocker(&record.paint)
                .map(RetainBlocker::Output)
                .or_else(|| {
                    (window.row_rebuild_requests.get() != animation_requests)
                        .then(|| RetainBlocker::frame_request(window))
                });
        }
        if item.element.is_some() {
            record.painted_origin = item.origin;
            // Reads of hitboxes outside the row, whose ids change as their views redraw, are
            // left out like before; their hover reaches the row through their listeners.
            record.hover_reads = record.window_reads.hover_reads(&record.hitboxes);
            record.hovered = window.hovered_hitboxes(&record.hover_reads);
            record.focus = window.drawn_list_row_focus(&record.prepaint);
        }
        let stale = record.painted_origin != item.origin || record.nested_moved;
        record.origin = item.origin;
        record.region = region;
        record.frame = window.draw_count;
        // Keep notifications made while this row was drawn visible to the next frame.
        if item.element.is_none() {
            record.sequence = window.last_draw_seq;
        }
        stale
    }
}
