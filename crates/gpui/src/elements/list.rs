//! A list element that can be used to render a large number of differently sized elements
//! efficiently. Clients of this API need to ensure that elements outside of the scrolled
//! area do not change their height for this element to function correctly. If your elements
//! do change height, notify the list element via [`ListState::splice`] or [`ListState::reset`].
//! In order to minimize re-renders, this element's state is stored intrusively
//! on your own views, so that your code can coordinate directly with the list element's cached state.
//!
//! If all of your elements are the same height, see [`crate::UniformList`] for a simpler API

use crate::{
    Along as _, AnyElement, App, AvailableSpace, Axis, Bounds, ContentMask, DispatchPhase, Edges,
    Element, EntityId, FocusHandle, FocusId, GlobalElementId, Hitbox, HitboxBehavior,
    InspectorElementId, Overflow, Pixels, Point, ScaledPixels, ScrollDelta, ScrollEvent, Size,
    SpringConfig, SpringState, Style, StyleRefinement, Styled, Window, point, px, size,
};
use refineable::Refineable as _;
use gpui_util::collections;
use scheduler::Instant;
use smallvec::SmallVec;
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    ops::Range,
    rc::Rc,
    time::Duration,
};
use sum_tree::{Bias, Dimensions, SumTree};

type RenderItemFn = dyn FnMut(usize, &mut Window, &mut App) -> AnyElement + 'static;

#[path = "list_retention.rs"]
mod retention;
#[cfg(feature = "profiler")]
pub(crate) use retention::log_draw_stats;
use retention::{RowRecord, RowRetention};

/// Construct a new list element
pub fn list(
    state: ListState,
    render_item: impl FnMut(usize, &mut Window, &mut App) -> AnyElement + 'static,
) -> List {
    List {
        state,
        config: ListConfig {
            render_item: Rc::new(RefCell::new(Box::new(render_item))),
            style: StyleRefinement::default(),
            sizing_behavior: ListSizingBehavior::default(),
            scroll_line_height: px(20.),
            retain_rows: false,
            composited: false,
            decoration: None,
        },
    }
}

/// A list element
pub struct List {
    state: ListState,
    config: ListConfig,
}

/// What a list element draws with, kept so the window can redraw the list on its own.
#[derive(Clone)]
pub(crate) struct ListConfig {
    render_item: Rc<RefCell<Box<RenderItemFn>>>,
    style: StyleRefinement,
    sizing_behavior: ListSizingBehavior,
    scroll_line_height: Pixels,
    retain_rows: bool,
    composited: bool,
    decoration: Option<Rc<dyn ListDecoration>>,
}

impl ListConfig {
    /// Retained rows make the list's output depend only on what its rows read.
    pub(crate) fn can_redraw_alone(&self) -> bool {
        self.retain_rows && self.sizing_behavior == ListSizingBehavior::Auto
    }
}

/// An element painted over a list as part of it, such as its scrollbar, so it follows the list
/// when the list is redrawn on its own.
pub trait ListDecoration: 'static {
    /// Builds the decoration for the list's bounds; it is laid out to fill them.
    fn compute(&self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) -> AnyElement;
}

impl List {
    /// Reuse unchanged rows while scrolling. Row content changes must notify their owning entity,
    /// refresh the corresponding items, or invalidate their measurements. Disabled by
    /// `GPUI_LIST_RETENTION=0`.
    ///
    /// A retained list is also redrawn without its owning view when only the list changed: on
    /// scrolls, [`ListState::request_redraw`], and notifications of entities only its rows read.
    /// The render callback must therefore read the view's current state rather than capturing
    /// it at render time.
    pub fn retain_rows(mut self) -> Self {
        self.config.retain_rows = RowRetention::enabled();
        self
    }

    /// Let the window's compositor scroll the retained rows by itself, as browsers scroll on
    /// their compositor thread: wheel scrolling and the scrollbar keep moving while the main
    /// thread is busy, which catches up later. Rows within about a screen of the viewport are
    /// painted for it to scroll into. Requires [`Self::retain_rows`]; without a compositor
    /// (see [`Window::has_compositor`]) the list scrolls as usual.
    pub fn composited_scroll(mut self) -> Self {
        self.config.composited = self.config.retain_rows;
        self
    }

    /// Set the sizing behavior for the list.
    pub fn with_sizing_behavior(mut self, behavior: ListSizingBehavior) -> Self {
        self.config.sizing_behavior = behavior;
        self
    }

    /// Set the pixel distance for each line of mouse wheel scrolling.
    pub fn with_scroll_line_height(mut self, height: Pixels) -> Self {
        self.config.scroll_line_height = height;
        self
    }

    /// Paint `decoration` over the list, filling its bounds.
    pub fn with_decoration(mut self, decoration: impl ListDecoration) -> Self {
        self.config.decoration = Some(Rc::new(decoration));
        self
    }
}

/// The list state that views must hold on behalf of the list element.
#[derive(Clone)]
pub struct ListState(Rc<RefCell<StateInner>>);

impl std::fmt::Debug for ListState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ListState")
    }
}

/// Row ranges refer to this window's scene for exactly one frame.
struct LastPaintedScroll {
    window_id: crate::WindowId,
    scene_start: usize,
    draw_count: u64,
    bounds: Bounds<Pixels>,
    scale_factor: f32,
    scroll_top: Pixels,
    painted_rows: collections::FxHashMap<usize, PaintedListRow>,
    untransformed: bool,
    decoration_range: Range<usize>,
    decoration_rects: SmallVec<[Bounds<ScaledPixels>; 4]>,
}

struct PaintedListRow {
    bounds: Bounds<Pixels>,
    paint: Range<usize>,
    animated: bool,
}

pub(crate) enum ListPaintUpdate {
    Stationary {
        old: Vec<Range<usize>>,
        new: Vec<Range<usize>>,
        replayed_animations: Vec<Range<usize>>,
    },
    Scroll(ListScrollUpdate),
}

/// Pure vertical scroll update reported by [`ListState::paint_list`].
pub(crate) struct ListScrollUpdate {
    pub viewport: Bounds<ScaledPixels>,
    pub scroll_rect: Bounds<ScaledPixels>,
    pub dy: i32,
    /// Dirty rects in the current frame for direct main-thread `Present1` (revealed strip,
    /// rebuilt rows, old/shifted/new decorations).
    pub dirty_rects: SmallVec<[Bounds<ScaledPixels>; 4]>,
    /// Dirty rects relative to a compositor frame that already scrolled the previous commit by
    /// `dy` (rebuilt rows and old/new decorations, without marking unchanged replayed rows dirty).
    pub commit_dirty_rects: SmallVec<[Bounds<ScaledPixels>; 4]>,
}

struct StateInner {
    last_layout_bounds: Option<Bounds<Pixels>>,
    last_padding: Option<Edges<Pixels>>,
    items: SumTree<ListItem>,
    // Reuse the off-screen focus lookup while both the item set and focus path stay unchanged.
    focused_item_cache: Option<(SmallVec<[FocusId; 8]>, Option<usize>)>,
    scroll_anchor: Option<ScrollAnchor>,
    alignment: ListAlignment,
    overdraw: Pixels,
    reset: bool,
    scroll_handler: Option<Box<dyn FnMut(&ListScrollEvent, &mut Window, &mut App)>>,
    scrollbar_drag_start_height: Option<Pixels>,
    measuring_behavior: ListMeasuringBehavior,
    item_measurement_ready: Option<Box<dyn Fn(usize, &App) -> bool>>,
    follow_state: FollowState,
    smooth_scroll: Option<SmoothScroll>,
    smooth_scroll_tick_scheduled: bool,
    /// See [`ListState::set_smooth_follow_tail`].
    smooth_follow_tail: bool,
    /// `None` jumps to the end instead of continuing the previous layout's glide.
    tail_glide_from: Option<TailGlide>,
    /// See [`ListState::hold_scroll_position`].
    scroll_position_held: bool,
    retention: RowRetention,
    /// Set while the last drawn frame can redraw this list on its own.
    boundary: Option<(crate::WindowInvalidator, usize)>,
    /// Whether the last paint put the rows in a composited scroll layer.
    composited: bool,
    scroll_line_height: Pixels,
    /// The list's own hitbox; hitboxes after it are painted over the list.
    hitbox_id: Option<crate::HitboxId>,
    last_painted_scroll: Option<LastPaintedScroll>,
}

struct TailGlide {
    frame: Instant,
    width: Option<Pixels>,
    height: Pixels,
    /// Position is the subpixel remainder relative to the painted scroll anchor. Keeping it
    /// relative lets rows above the viewport change height without moving the visible text.
    motion: SpringState,
}

// Critical damping carries velocity across line wraps without bouncing past the tail.
const TAIL_GLIDE_SPRING: SpringConfig = SpringConfig::new(676., 52., 1.);

/// Wheel notches being spread over several frames as a glide, on Chromium's wheel curve
/// (`cc::ScrollOffsetAnimationCurve`): an ease-in-out segment whose duration shrinks with its
/// distance, retargeted by each new notch with the speed it had. The compositor glides the same
/// way, in device pixels.
#[derive(Clone, Copy)]
pub(crate) struct SmoothScroll {
    /// Distance of the current segment, from where it started.
    delta: f32,
    elapsed: f32,
    duration: f32,
    curve: CubicBezier,
    /// Units of `delta` per logical pixel, for the duration, which Chromium sets in CSS pixels.
    scale: f32,
    pub(crate) pending: Pixels,
    /// `None` until the first frame of the animation.
    pub(crate) last_tick: Option<Instant>,
}

/// A CSS timing function from (0, 0) to (1, 1).
#[derive(Clone, Copy)]
struct CubicBezier {
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
}

impl CubicBezier {
    /// Chromium's ease-in-out, with the first control point scaled to start at `slope`. Capped so
    /// the curve never overshoots, which keeps it invertible for `set_remaining`.
    fn ease_in_out(slope: f32) -> Self {
        const X1: f32 = 0.42;
        Self {
            x1: X1,
            y1: X1 * slope.clamp(0., 1. / X1),
            x2: 0.58,
            y2: 1.,
        }
    }

    fn sample(a: f32, b: f32, u: f32) -> f32 {
        let v = 1. - u;
        3. * v * v * u * a + 3. * v * u * u * b + u * u * u
    }

    fn derivative(a: f32, b: f32, u: f32) -> f32 {
        let v = 1. - u;
        3. * v * v * a + 6. * v * u * (b - a) + 3. * u * u * (1. - b)
    }

    /// The curve parameter at progress `x`; x(u) is monotonic for control points in [0, 1].
    fn param_at(&self, x: f32) -> f32 {
        let (mut lo, mut hi) = (0f32, 1f32);
        for _ in 0..24 {
            let mid = (lo + hi) / 2.;
            if Self::sample(self.x1, self.x2, mid) < x {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        (lo + hi) / 2.
    }

    fn value(&self, x: f32) -> f32 {
        Self::sample(self.y1, self.y2, self.param_at(x))
    }

    fn slope(&self, x: f32) -> f32 {
        let u = self.param_at(x);
        let dx = Self::derivative(self.x1, self.x2, u);
        if dx.abs() < 1e-6 {
            0.
        } else {
            Self::derivative(self.y1, self.y2, u) / dx
        }
    }
}

impl SmoothScroll {
    /// A glide over `distance`, measured in units `scale` times a logical pixel.
    pub(crate) fn new(distance: f32, scale: f32) -> Self {
        Self {
            delta: distance,
            elapsed: 0.,
            duration: Self::segment_duration(distance / scale),
            curve: CubicBezier::ease_in_out(0.),
            scale,
            pending: px(0.),
            last_tick: None,
        }
    }

    /// Chromium's inverse-delta rule: 12 frames at 60 Hz up to 120 px, down to 6 from 480 px.
    fn segment_duration(logical_distance: f32) -> f32 {
        (14. - logical_distance.abs() / 60.).clamp(6., 12.) / 60.
    }

    fn progress(&self) -> f32 {
        if self.elapsed >= self.duration {
            1.
        } else {
            self.curve.value(self.elapsed / self.duration)
        }
    }

    /// Units per second.
    fn velocity(&self) -> f32 {
        if self.elapsed >= self.duration {
            0.
        } else {
            self.curve.slope(self.elapsed / self.duration) * self.delta / self.duration
        }
    }

    pub(crate) fn remaining(&self) -> Pixels {
        px(self.delta * (1. - self.progress()))
    }

    /// Advances by `dt` seconds.
    pub(crate) fn advance(&mut self, dt: f32) {
        self.elapsed += dt;
    }

    /// Extends the glide by `distance` in its direction, keeping its current speed.
    pub(crate) fn add(&mut self, distance: f32) {
        let velocity = self.velocity();
        let delta = self.remaining().0 + distance;
        let mut duration = Self::segment_duration(delta / self.scale);
        // Bounding by the time the current speed needs avoids a rubber-band slowdown.
        if velocity.abs() > 0.01 {
            let bound = delta / velocity * 2.5;
            if bound >= 0. {
                duration = duration.min(bound);
            }
        }
        duration = duration.max(1. / 240.);
        let slope = if delta.abs() > 0.01 {
            velocity * duration / delta
        } else {
            0.
        };
        self.curve = CubicBezier::ease_in_out(slope);
        self.delta = delta;
        self.elapsed = 0.;
        self.duration = duration;
    }

    /// Moves along the segment to where `remaining` (same direction, at most its distance) is
    /// left, after a caller adjusted the step it took.
    pub(crate) fn set_remaining(&mut self, remaining: f32) {
        if remaining == 0. || self.delta == 0. {
            self.elapsed = self.duration;
            return;
        }
        let progress = (1. - remaining / self.delta).clamp(0., 1.);
        let (mut lo, mut hi) = (0f32, 1f32);
        for _ in 0..24 {
            let mid = (lo + hi) / 2.;
            if self.curve.value(mid) < progress {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        self.elapsed = hi * self.duration;
    }
}

#[derive(Clone, Copy)]
struct ScrollAnchor {
    position: ListOffset,
    pending: Option<PendingScroll>,
    provisional: bool,
    pending_end: bool,
}

#[derive(Clone, Copy)]
enum PendingScroll {
    Absolute(Pixels),
    Proportional(f32),
}

enum ScrollAnchorMode {
    Absolute,
    Proportional,
}

/// Controls whether the list automatically follows new content at the end.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FollowMode {
    /// Normal scrolling — no automatic following.
    #[default]
    Normal,
    /// The list should auto-scroll along with the tail, when scrolled to bottom.
    Tail,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum FollowState {
    #[default]
    Normal,
    Tail {
        is_following: bool,
    },
}

impl FollowState {
    fn is_following(&self) -> bool {
        matches!(self, FollowState::Tail { is_following: true })
    }

    fn has_stopped_following(&self) -> bool {
        matches!(
            self,
            FollowState::Tail {
                is_following: false
            }
        )
    }

    fn start_following(&mut self) {
        if let FollowState::Tail {
            is_following: false,
        } = self
        {
            *self = FollowState::Tail { is_following: true };
        }
    }

    fn stop_following(&mut self) {
        if let FollowState::Tail { is_following: true } = self {
            *self = FollowState::Tail {
                is_following: false,
            };
        }
    }
}

/// Whether the list is scrolling from top to bottom or bottom to top.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ListAlignment {
    /// The list is scrolling from top to bottom, like most lists.
    Top,
    /// The list is scrolling from bottom to top, like a chat log.
    Bottom,
}

/// A scroll event that has been converted to be in terms of the list's items.
pub struct ListScrollEvent {
    /// The range of items currently visible in the list, after applying the scroll event.
    pub visible_range: Range<usize>,

    /// The number of items that are currently visible in the list, after applying the scroll event.
    pub count: usize,

    /// Whether the list has been scrolled.
    pub is_scrolled: bool,

    /// Whether the list is currently in follow-tail mode (auto-scrolling to end).
    pub is_following_tail: bool,
}

/// The sizing behavior to apply during layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ListSizingBehavior {
    /// The list should calculate its size based on the size of its items.
    Infer,
    /// The list should not calculate a fixed size.
    #[default]
    Auto,
}

/// The measuring behavior to apply during layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ListMeasuringBehavior {
    /// Measure all items in the list.
    /// Note: This can be expensive for the first frame in a large list.
    Measure(bool),
    /// Only measure visible items
    #[default]
    Visible,
}

impl ListMeasuringBehavior {
    fn reset(&mut self) {
        match self {
            ListMeasuringBehavior::Measure(has_measured) => *has_measured = false,
            ListMeasuringBehavior::Visible => {}
        }
    }
}

/// The horizontal sizing behavior to apply during layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ListHorizontalSizingBehavior {
    /// List items' width can never exceed the width of the list.
    #[default]
    FitList,
    /// List items' width may go over the width of the list, if any item is wider.
    Unconstrained,
}

struct LayoutItemsResponse {
    max_item_width: Pixels,
    scroll_top: ListOffset,
    item_layouts: VecDeque<ItemLayout>,
    /// The last layout is an off-screen focused item, kept only so its focus survives.
    has_offscreen_focused_item: bool,
    /// Height of the layouts before the scroll top's item, painted for the compositor.
    leading_height: Pixels,
}

struct ItemLayout {
    index: usize,
    element: Option<AnyElement>,
    size: Size<Pixels>,
    origin: Point<Pixels>,
    retention: Option<RowRecord>,
}

/// Frame state used by the [List] element after layout.
pub struct ListPrepaintState {
    hitbox: Hitbox,
    layout: LayoutItemsResponse,
    decoration: Option<AnyElement>,
}

#[derive(Clone)]
enum ListItem {
    Unmeasured {
        size_hint: Option<Size<Pixels>>,
        focus_handle: Option<FocusHandle>,
    },
    Measured {
        size: Size<Pixels>,
        focus_handle: Option<FocusHandle>,
    },
}

impl ListItem {
    fn with_measurement(&self, size: Size<Pixels>, ready: bool) -> Self {
        if ready {
            Self::Measured {
                size,
                focus_handle: self.focus_handle(),
            }
        } else {
            Self::Unmeasured {
                size_hint: Some(size),
                focus_handle: self.focus_handle(),
            }
        }
    }

    fn size(&self) -> Option<Size<Pixels>> {
        if let ListItem::Measured { size, .. } = self {
            Some(*size)
        } else {
            None
        }
    }

    fn size_hint(&self) -> Option<Size<Pixels>> {
        match self {
            ListItem::Measured { size, .. } => Some(*size),
            ListItem::Unmeasured { size_hint, .. } => *size_hint,
        }
    }

    fn focus_handle(&self) -> Option<FocusHandle> {
        match self {
            ListItem::Unmeasured { focus_handle, .. } | ListItem::Measured { focus_handle, .. } => {
                focus_handle.clone()
            }
        }
    }

    fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        match self {
            ListItem::Unmeasured { focus_handle, .. } | ListItem::Measured { focus_handle, .. } => {
                focus_handle
                    .as_ref()
                    .is_some_and(|handle| handle.contains_focused(window, cx))
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct ListItemSummary {
    count: usize,
    rendered_count: usize,
    unrendered_count: usize,
    height: Pixels,
    has_focus_handles: bool,
    has_unknown_height: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Count(usize);

#[derive(Clone, Debug, Default)]
struct Height(Pixels);

impl ListState {
    /// Redraw after moving this list without invalidating retained row content; a retained list
    /// redraws without `view` when it can (see [`Self::request_redraw`]). Use `App::notify`
    /// instead when the items themselves have changed.
    pub fn notify_scroll(&self, view: EntityId, cx: &mut App) {
        if self.0.borrow().retention.requested {
            self.request_redraw(view, cx);
        } else {
            cx.notify(view);
        }
    }

    /// Redraws the list without its owning `view` when the last frame allows it, for changes
    /// only its rows show. Refresh or remeasure the changed items first. Otherwise this is
    /// `App::notify_presentation_only(view)`.
    pub fn request_redraw(&self, view: EntityId, cx: &mut App) {
        // Rows that change while the list draws them can't reach its state.
        let boundary = self
            .0
            .try_borrow()
            .ok()
            .and_then(|state| state.boundary.clone());
        request_list_redraw(boundary, view, cx);
    }

    pub(crate) fn key(&self) -> usize {
        Rc::as_ptr(&self.0) as *const () as usize
    }

    pub(crate) fn set_boundary(&self, boundary: Option<crate::WindowInvalidator>) {
        let key = self.key();
        self.0.borrow_mut().boundary = boundary.map(|invalidator| (invalidator, key));
    }

    #[track_caller]
    pub(crate) fn refresh_retained_rows(
        &self,
        refresh: RowInputRefresh,
        position: Point<Pixels>,
    ) -> bool {
        let mut state = self.0.borrow_mut();
        let previous_count = state.retention.rows.len();
        state
            .retention
            .rows
            .retain(|_, record| !record.needs_input_refresh(refresh, position));
        state.retention.log_removed(
            self.key(),
            previous_count,
            format_args!("input refresh: {refresh:?} at {position:?}"),
        );
        state.retention.rows.len() != previous_count
    }

    /// Construct a new list state, for storage on a view.
    ///
    /// The overdraw parameter controls how much extra space is rendered
    /// above and below the visible area. Elements within this area will
    /// be measured even though they are not visible. This can help ensure
    /// that the list doesn't flicker or pop in when scrolling.
    #[track_caller]
    pub fn new(item_count: usize, alignment: ListAlignment, overdraw: Pixels) -> Self {
        let state = Self(Rc::new(RefCell::new(StateInner {
            last_layout_bounds: None,
            last_padding: None,
            items: SumTree::default(),
            focused_item_cache: None,
            scroll_anchor: None,
            alignment,
            overdraw,
            scroll_handler: None,
            reset: false,
            scrollbar_drag_start_height: None,
            measuring_behavior: ListMeasuringBehavior::default(),
            item_measurement_ready: None,
            composited: false,
            scroll_line_height: px(20.),
            hitbox_id: None,
            follow_state: FollowState::default(),
            smooth_scroll: None,
            smooth_scroll_tick_scheduled: false,
            smooth_follow_tail: false,
            tail_glide_from: None,
            scroll_position_held: false,
            retention: RowRetention::default(),
            boundary: None,
            last_painted_scroll: None,
        })));
        if RowRetention::stats_enabled() {
            log::info!(
                "list retention created: list {}, items {item_count}, caller {}",
                state.key(),
                std::panic::Location::caller(),
            );
        }
        state.splice(0..0, item_count);
        state
    }

    /// Set the list to measure all items in the list in the first layout phase.
    ///
    /// This is useful for ensuring that the scrollbar size is correct instead of based on only rendered elements.
    pub fn measure_all(self) -> Self {
        self.0.borrow_mut().measuring_behavior = ListMeasuringBehavior::Measure(false);
        self
    }

    /// Pre-populate every unmeasured item with a uniform height hint so the scrollbar thumb
    /// is correctly sized from the first frame, without measuring all items up front.
    ///
    /// As items are actually rendered their real heights replace the hint, so the scrollbar
    /// converges to the exact size over time. This is a cheaper alternative to [`Self::measure_all`]
    /// for lists where items have roughly uniform heights (e.g. table rows).
    pub fn with_uniform_item_height(self, height: Pixels) -> Self {
        self.apply_uniform_item_height(height);
        self
    }

    /// Reset this instantiation of the list state.
    ///
    /// Note that this will cause scroll events to be dropped until the next paint.
    #[track_caller]
    pub fn reset(&self, element_count: usize) {
        let old_count = {
            let state = &mut *self.0.borrow_mut();
            state.reset = true;
            state.retention.last_scroll_offset = None;
            state.cancel_smooth_scroll();
            state.measuring_behavior.reset();
            state.set_scroll_anchor(None);
            state.scrollbar_drag_start_height = None;
            state.last_painted_scroll = None;
            state.items.summary().count
        };

        if RowRetention::stats_enabled() && old_count != 0 {
            log::info!(
                "list retention reset: list {}, items {old_count} -> {element_count}, caller {}",
                self.key(),
                std::panic::Location::caller(),
            );
        }
        self.splice(0..old_count, element_count);
    }

    /// Reset the list to `element_count` items, pre-populating every item with a
    /// uniform height hint so the scrollbar thumb is correctly sized from the first
    /// frame even for off-screen items.
    #[track_caller]
    pub fn reset_with_uniform_height(&self, element_count: usize, height: Pixels) {
        self.reset(element_count);
        self.apply_uniform_item_height(height);
    }

    fn apply_uniform_item_height(&self, height: Pixels) {
        let size_hint = Size {
            width: px(0.),
            height,
        };
        let mut state = self.0.borrow_mut();
        let new_items = state
            .items
            .iter()
            .map(|item| ListItem::Unmeasured {
                size_hint: Some(item.size_hint().unwrap_or(size_hint)),
                focus_handle: item.focus_handle(),
            })
            .collect::<Vec<_>>();
        let mut tree = SumTree::default();
        tree.extend(new_items, ());
        state.items = tree;
    }

    /// Remeasure all items while preserving proportional scroll position.
    ///
    /// Use this when item heights may have changed (e.g., font size changes)
    /// but the number and identity of items remains the same.
    #[track_caller]
    pub fn remeasure(&self) {
        let count = self.item_count();
        self.remeasure_items_with_scroll_anchor(0..count, ScrollAnchorMode::Proportional);
    }

    /// Mark items in `range` as needing remeasurement while preserving
    /// the current scroll position. Unlike [`Self::splice`], this does
    /// not change the number of items or blow away `logical_scroll_top`.
    ///
    /// Use this when an item's content has changed and its rendered
    /// height may be different (e.g., streaming text, tool results
    /// loading), but the item itself still exists at the same index.
    #[track_caller]
    pub fn remeasure_items(&self, range: Range<usize>) {
        self.remeasure_items_with_scroll_anchor(range, ScrollAnchorMode::Absolute);
    }

    /// Rebuild the items in `range` on the next layout instead of reusing their retained rows,
    /// keeping their measured heights. Use this when only these items' content changed, so
    /// notifying the owning view doesn't rebuild every other retained row.
    #[track_caller]
    pub fn refresh_items(&self, range: Range<usize>) {
        let mut state = self.0.borrow_mut();
        let previous_count = state.retention.rows.len();
        state.retention.rows.retain(|index, _| !range.contains(index));
        state.retention.log_removed(
            self.key(),
            previous_count,
            format_args!("refresh items: {range:?}"),
        );
    }

    #[track_caller]
    fn remeasure_items_with_scroll_anchor(&self, range: Range<usize>, mode: ScrollAnchorMode) {
        let state = &mut *self.0.borrow_mut();
        let previous_count = state.retention.rows.len();
        state.retention.rows.retain(|index, _| !range.contains(index));
        state.retention.log_removed(
            self.key(),
            previous_count,
            format_args!("remeasure items: {range:?}"),
        );

        if let Some(anchor) = state.scroll_anchor.as_mut()
            && range.contains(&anchor.position.item_ix)
        {
            anchor.pending = match mode {
                ScrollAnchorMode::Absolute => {
                    Some(PendingScroll::Absolute(anchor.position.offset_in_item))
                }
                ScrollAnchorMode::Proportional => {
                    let mut cursor = state.items.cursor::<Count>(());
                    cursor.seek(&Count(anchor.position.item_ix), Bias::Right);
                    cursor
                        .item()
                        .and_then(|item| item.size())
                        .map(|size| {
                            let fraction = if size.height > px(0.) {
                                (anchor.position.offset_in_item / size.height).clamp(0., 1.)
                            } else {
                                0.
                            };
                            PendingScroll::Proportional(fraction)
                        })
                        .or(anchor.pending)
                }
            };
        }

        // Rebuild the tree, replacing items in the range with
        // Unmeasured copies that keep their focus handles.
        let new_items = {
            let mut cursor = state.items.cursor::<Count>(());
            let mut new_items = cursor.slice(&Count(range.start), Bias::Right);
            let invalidated = cursor.slice(&Count(range.end), Bias::Right);
            new_items.extend(
                invalidated.iter().map(|item| ListItem::Unmeasured {
                    size_hint: item.size_hint(),
                    focus_handle: item.focus_handle(),
                }),
                (),
            );
            new_items.append(cursor.suffix(), ());
            new_items
        };
        state.items = new_items;
        state.measuring_behavior.reset();
    }

    /// The number of items in this list.
    pub fn item_count(&self) -> usize {
        self.0.borrow().items.summary().count
    }

    /// The height the list gives the items in `range` when scrolling: their measured heights,
    /// or the size hints of those not measured yet.
    pub fn items_height(&self, range: Range<usize>) -> Pixels {
        let state = self.0.borrow();
        let top = |ix| {
            let (start, ..) = state
                .items
                .find::<ListItemSummary, _>((), &Count(ix), Bias::Right);
            start.height
        };
        top(range.end) - top(range.start)
    }

    /// Whether the list is scrolled to the end, or `None` if the list is
    /// not scrollable or the total content height is not yet known.
    pub fn is_scrolled_to_end(&self) -> Option<bool> {
        let state = self.0.borrow();
        let bounds = state.last_layout_bounds?;
        let summary = state.items.summary();
        if summary.has_unknown_height {
            return None;
        }
        let padding = state.last_padding.unwrap_or_default();
        let content_height = summary.height + padding.top + padding.bottom;
        let scroll_max = (content_height - bounds.size.height).max(px(0.));
        if scroll_max <= px(0.) {
            return None;
        }
        let scroll_top = state.scroll_top(&state.logical_scroll_top());
        Some(scroll_top >= scroll_max)
    }

    /// Inform the list state that the items in `old_range` have been replaced
    /// by `count` new items that must be recalculated.
    #[track_caller]
    pub fn splice(&self, old_range: Range<usize>, count: usize) {
        self.splice_focusable(old_range, (0..count).map(|_| None))
    }

    /// Register with the list state that the items in `old_range` have been replaced
    /// by new items. As opposed to [`Self::splice`], this method allows an iterator of optional focus handles
    /// to be supplied to properly integrate with items in the list that can be focused. If a focused item
    /// is scrolled out of view, the list will continue to render it to allow keyboard interaction.
    #[track_caller]
    pub fn splice_focusable(
        &self,
        old_range: Range<usize>,
        focus_handles: impl IntoIterator<Item = Option<FocusHandle>>,
    ) {
        let state = &mut *self.0.borrow_mut();
        let previous_count = state.retention.rows.len();
        // Earlier rows keep their indices and captured input handlers. Later rows may shift,
        // so their handlers must be rebuilt rather than replayed at a different index.
        state
            .retention
            .rows
            .retain(|index, _| *index < old_range.start);
        state.retention.log_removed(
            self.key(),
            previous_count,
            format_args!(
                "splice: {old_range:?}, invalidated suffix {}..",
                old_range.start,
            ),
        );
        state.retention.scroll_remainder = px(0.);

        let mut old_items = state.items.cursor::<Count>(());
        let mut new_items = old_items.slice(&Count(old_range.start), Bias::Right);
        old_items.seek_forward(&Count(old_range.end), Bias::Right);

        let mut spliced_count = 0;
        new_items.extend(
            focus_handles.into_iter().map(|focus_handle| {
                spliced_count += 1;
                ListItem::Unmeasured {
                    size_hint: None,
                    focus_handle,
                }
            }),
            (),
        );
        new_items.append(old_items.suffix(), ());
        drop(old_items);
        state.items = new_items;
        state.focused_item_cache = None;

        if let Some(anchor) = state.scroll_anchor.as_mut() {
            if anchor.provisional && old_range.start <= anchor.position.item_ix {
                anchor.provisional = false;
                anchor.pending = None;
            }
            if old_range.contains(&anchor.position.item_ix) {
                anchor.position = ListOffset {
                    item_ix: old_range.start,
                    offset_in_item: px(0.),
                };
                anchor.pending = None;
            } else if old_range.end <= anchor.position.item_ix {
                anchor.position.item_ix = anchor.position.item_ix - old_range.len() + spliced_count;
            }
        }
    }

    /// Set a handler that will be called when the list is scrolled.
    pub fn set_scroll_handler(
        &self,
        handler: impl FnMut(&ListScrollEvent, &mut Window, &mut App) + 'static,
    ) {
        self.0.borrow_mut().scroll_handler = Some(Box::new(handler))
    }

    /// Get the current scroll offset, in terms of the list's items.
    pub fn logical_scroll_top(&self) -> ListOffset {
        self.0.borrow().logical_scroll_top()
    }

    /// Scroll the list by the given offset
    pub fn scroll_by(&self, distance: Pixels) {
        if distance == px(0.) {
            return;
        }

        let current_offset = self.logical_scroll_top();
        let state = &mut *self.0.borrow_mut();
        state.cancel_smooth_scroll();

        if distance < px(0.) {
            state.follow_state.stop_following();
        }

        let mut cursor = state.items.cursor::<ListItemSummary>(());
        cursor.seek(&Count(current_offset.item_ix), Bias::Right);

        let start_pixel_offset = cursor.start().height + current_offset.offset_in_item;
        let new_pixel_offset = (start_pixel_offset + distance).max(px(0.));
        if new_pixel_offset > start_pixel_offset {
            cursor.seek_forward(&Height(new_pixel_offset), Bias::Right);
        } else {
            cursor.seek(&Height(new_pixel_offset), Bias::Right);
        }

        let scroll_top = ListOffset {
            item_ix: cursor.start().count,
            offset_in_item: new_pixel_offset - cursor.start().height,
        };
        drop(cursor);
        state.set_scroll_anchor(Some(scroll_top));
    }

    /// Queues a wheel-notch scroll to be applied over the next few frames
    /// instead of jumping by the whole notch at once.
    fn queue_smooth_scroll(&self, delta: Pixels, view: EntityId, window: &Window) {
        if delta == px(0.) {
            return;
        }
        let mut state = self.0.borrow_mut();
        if let Some(smooth) = state.smooth_scroll.as_mut() {
            // A tick is already scheduled; reversing direction drops the old remainder.
            if smooth.remaining().signum() == delta.signum() {
                smooth.add(delta.0);
            } else {
                *smooth = SmoothScroll {
                    last_tick: smooth.last_tick,
                    ..SmoothScroll::new(delta.0, 1.)
                };
            }
            return;
        }
        let pending = -state.retention.scroll_remainder;
        state.smooth_scroll = Some(SmoothScroll {
            pending,
            ..SmoothScroll::new(delta.0, 1.)
        });
        drop(state);
        self.schedule_smooth_scroll_tick(view, window);
    }

    fn schedule_smooth_scroll_tick(&self, view: EntityId, window: &Window) {
        let mut state = self.0.borrow_mut();
        // A cancelled animation can still have a callback queued when new input arrives.
        if std::mem::replace(&mut state.smooth_scroll_tick_scheduled, true) {
            return;
        }
        drop(state);
        let list_state = self.clone();
        window.on_next_frame(move |window, cx| list_state.tick_smooth_scroll(view, window, cx));
    }

    fn tick_smooth_scroll(&self, view: EntityId, window: &mut Window, cx: &mut App) {
        const SNAP_DISTANCE: f32 = 0.5;

        let mut state = self.0.borrow_mut();
        state.smooth_scroll_tick_scheduled = false;
        let Some(mut smooth) = state.smooth_scroll.take() else {
            return;
        };
        let Some(bounds) = state.last_layout_bounds else {
            return;
        };

        // Sample at the frame's vsync so each displayed frame advances by the same time step.
        let now = window.frame_time();
        let dt = match smooth.last_tick {
            Some(last_tick) => now.saturating_duration_since(last_tick),
            // The first step lands one frame after the notch.
            None => window
                .refresh_interval(cx)
                .unwrap_or(Duration::from_micros(16_667)),
        }
        .as_secs_f32();
        let x = smooth.remaining().0;
        smooth.advance(dt);
        let mut new_x = smooth.remaining().0;
        // Sub-pixel steps make rounding move rows only every few frames, which reads as
        // stutter near the end; always advance at least one device pixel per frame.
        let min_step = 1. / window.scale_factor();
        if (x - new_x) * x.signum() < min_step {
            new_x = x - min_step.min(x.abs()) * x.signum();
        }
        if new_x.abs() < SNAP_DISTANCE {
            new_x = 0.;
        }
        // The glide absorbs the adjustments above, so `remaining` matches what was scrolled.
        smooth.set_remaining(new_x);
        let step = px(x - new_x);
        smooth.pending += step;
        smooth.last_tick = Some(now);

        let scroll_top = state.logical_scroll_top();
        let before = state.scroll_top(&scroll_top);
        state.scroll(
            &scroll_top,
            bounds.size.height,
            point(px(0.), smooth.pending),
            view,
            window,
            cx,
        );
        let after = state.scroll_top(&state.logical_scroll_top());
        smooth.pending -= before - after;
        let padding = state.last_padding.unwrap_or_default();
        let maximum = (state.items.summary().height + padding.top + padding.bottom - bounds.size.height).max(px(0.));
        let at_edge = (after <= px(0.) && step > px(0.)) || (after >= maximum && step < px(0.));

        // Keep subpixel steps until they accumulate to a device pixel, but stop at the edges.
        let animating = !at_edge && smooth.remaining() != px(0.);
        if animating {
            state.smooth_scroll = Some(smooth);
        }
        drop(state);
        // Keep hover frozen until the motion settles, so rows aren't rebuilt mid-animation.
        window.extend_list_hover_freeze(cx);
        if animating {
            self.schedule_smooth_scroll_tick(view, window);
        }
    }

    /// Scroll the list to the very end (past the last item).
    ///
    /// Unlike [`scroll_to_reveal_item`], this uses the total item count as the
    /// anchor, so the list's layout pass will walk backwards from the end and
    /// always show the bottom of the last item — even when that item is still
    /// growing (e.g. during streaming).
    pub fn scroll_to_end(&self) {
        let state = &mut *self.0.borrow_mut();
        state.cancel_smooth_scroll();
        let item_count = state.items.summary().count;
        state.set_scroll_anchor(Some(ListOffset {
            item_ix: item_count,
            offset_in_item: px(0.),
        }));
    }

    /// Set the follow mode for the list. In `Tail` mode, the list
    /// will auto-scroll to the end and re-engage after the user
    /// scrolls back to the bottom. In `Normal` mode, no automatic
    /// following occurs.
    pub fn set_follow_mode(&self, mode: FollowMode) {
        if mode == FollowMode::Normal {
            self.pause_following_tail();
        }
        let state = &mut *self.0.borrow_mut();
        state.cancel_smooth_scroll();

        match mode {
            FollowMode::Normal => {
                state.follow_state = FollowState::Normal;
            }
            FollowMode::Tail => {
                state.follow_state = FollowState::Tail { is_following: true };
                if matches!(mode, FollowMode::Tail) {
                    let item_count = state.items.summary().count;
                    state.set_scroll_anchor(Some(ListOffset {
                        item_ix: item_count,
                        offset_in_item: px(0.),
                    }));
                }
            }
        }
    }

    /// While following the tail, glide to the end over a few frames when the content changes height
    /// instead of jumping there in one. Explicit scrolls, including [`Self::scroll_to_end`],
    /// still jump.
    pub fn set_smooth_follow_tail(&self, smooth: bool) {
        let state = &mut *self.0.borrow_mut();
        state.smooth_follow_tail = smooth;
        state.tail_glide_from = None;
    }

    /// Pause tail-following, freezing the list at its current scroll
    /// position. Unlike [`Self::set_follow_mode`] with [`FollowMode::Normal`],
    /// this keeps the list in `Tail` mode, so it will resume following
    /// automatically once the view returns to the bottom. No-op when the list
    /// isn't currently following.
    ///
    /// Useful when something other than the user grows an item (e.g. zooming a
    /// diagram) and the current position should stay put rather than snapping
    /// to the end.
    pub fn pause_following_tail(&self) {
        let state = &mut *self.0.borrow_mut();
        if state.follow_state.is_following()
            && let Some(anchor) = state.scroll_anchor.as_mut()
        {
            anchor.pending_end = false;
        }
        state.tail_glide_from = None;
        state.follow_state.stop_following();
    }

    /// Pin the list at its current scroll position while items above the end change height over
    /// several frames, e.g. a section animating open or shut under a header the user just clicked.
    ///
    /// Stronger than [`Self::pause_following_tail`]: the list won't resume following while still
    /// at the bottom, and won't scroll back when the content shrinks past the end of the viewport,
    /// leaving blank space instead. The hold ends with the next scroll that lands within the
    /// content, or any explicit scroll.
    pub fn hold_scroll_position(&self) {
        self.pause_following_tail();
        self.0.borrow_mut().scroll_position_held = true;
    }

    /// Sets a predicate queried after item layout to determine whether the measured height is stable.
    /// Measurements reported as `false` remain provisional and are retried on later layouts.
    /// The consumer must request a new frame when measurement becomes ready.
    pub fn set_item_measurement_readiness(&self, ready: impl Fn(usize, &App) -> bool + 'static) {
        self.0.borrow_mut().item_measurement_ready = Some(Box::new(ready));
    }

    /// Returns whether the list is currently actively following the
    /// tail (snapping to the end on each layout).
    pub fn is_following_tail(&self) -> bool {
        matches!(
            self.0.borrow().follow_state,
            FollowState::Tail { is_following: true }
        )
    }

    /// Scroll the list to the given offset
    pub fn scroll_to(&self, mut scroll_top: ListOffset) {
        let state = &mut *self.0.borrow_mut();
        state.cancel_smooth_scroll();
        let item_count = state.items.summary().count;
        if scroll_top.item_ix >= item_count {
            scroll_top.item_ix = item_count;
            scroll_top.offset_in_item = px(0.);
        }

        if scroll_top.item_ix < item_count {
            state.follow_state.stop_following();
        }

        state.set_scroll_anchor(Some(scroll_top));
    }

    /// Scroll the list to the given item, such that the item is fully visible.
    pub fn scroll_to_reveal_item(&self, ix: usize) {
        let state = &mut *self.0.borrow_mut();
        state.cancel_smooth_scroll();

        let mut scroll_top = state.logical_scroll_top();
        let height = state
            .last_layout_bounds
            .map_or(px(0.), |bounds| bounds.size.height);
        let padding = state.last_padding.unwrap_or_default();

        if ix <= scroll_top.item_ix {
            scroll_top.item_ix = ix;
            scroll_top.offset_in_item = px(0.);
        } else {
            let mut cursor = state.items.cursor::<ListItemSummary>(());
            cursor.seek(&Count(ix + 1), Bias::Right);
            let bottom = cursor.start().height + padding.top;
            let goal_top = px(0.).max(bottom - height + padding.bottom);

            cursor.seek(&Height(goal_top), Bias::Left);
            let start_ix = cursor.start().count;
            let start_item_top = cursor.start().height;

            if start_ix >= scroll_top.item_ix {
                scroll_top.item_ix = start_ix;
                scroll_top.offset_in_item = goal_top - start_item_top;
            }
        }

        state.set_scroll_anchor(Some(scroll_top));
    }

    /// Get the bounds for the given item in window coordinates, if it's
    /// been rendered.
    pub fn bounds_for_item(&self, ix: usize) -> Option<Bounds<Pixels>> {
        let state = &*self.0.borrow();

        let bounds = state.last_layout_bounds.unwrap_or_default();
        let padding = state.last_padding.unwrap_or_default();
        let scroll_top = state.logical_scroll_top();
        if ix < scroll_top.item_ix {
            return None;
        }

        let mut cursor = state.items.cursor::<Dimensions<Count, Height>>(());
        cursor.seek(&Count(scroll_top.item_ix), Bias::Right);

        let scroll_top = cursor.start().1.0 + scroll_top.offset_in_item;

        cursor.seek_forward(&Count(ix), Bias::Right);
        if let Some(&ListItem::Measured { size, .. }) = cursor.item() {
            let &Dimensions(Count(count), Height(top), _) = cursor.start();
            if count == ix {
                let top = bounds.top() + top - scroll_top;
                return Some(Bounds::from_corners(
                    point(bounds.left() + padding.left, top),
                    point(bounds.right() - padding.right, top + size.height),
                ));
            }
        }
        None
    }

    /// Call this method when the user starts dragging the scrollbar.
    ///
    /// This will prevent the height reported to the scrollbar from changing during the drag
    /// as items in the overdraw get measured, and help offset scroll position changes accordingly.
    pub fn scrollbar_drag_started(&self) {
        let mut state = self.0.borrow_mut();
        state.cancel_smooth_scroll();
        state.scrollbar_drag_start_height = Some(state.items.summary().height);
    }

    /// Called when the user stops dragging the scrollbar.
    ///
    /// See `scrollbar_drag_started`.
    pub fn scrollbar_drag_ended(&self) {
        self.0.borrow_mut().scrollbar_drag_start_height.take();
    }

    /// Returns `true` if the scrollbar is currently being dragged.
    ///
    /// This is set between [`scrollbar_drag_started`](Self::scrollbar_drag_started)
    /// and [`scrollbar_drag_ended`](Self::scrollbar_drag_ended) calls. Useful for
    /// consumers that need to distinguish scrollbar drags from wheel/trackpad scrolls,
    /// e.g. to suppress auto-scroll behavior during manual positioning.
    pub fn is_scrollbar_dragging(&self) -> bool {
        self.0.borrow().scrollbar_drag_start_height.is_some()
    }

    /// Set the offset from the scrollbar
    pub fn set_offset_from_scrollbar(&self, point: Point<Pixels>) {
        self.0.borrow_mut().set_offset_from_scrollbar(point);
    }

    /// Returns the maximum scroll offset according to the items we have measured.
    /// This value remains constant while dragging to prevent the scrollbar from moving away unexpectedly.
    pub fn max_offset_for_scrollbar(&self) -> Point<Pixels> {
        let state = self.0.borrow();
        point(Pixels::ZERO, state.max_scroll_offset())
    }

    /// Returns the current scroll offset adjusted for the scrollbar.
    ///
    /// The returned offset has a negative `y` component representing
    /// how far the content has scrolled.
    pub fn scroll_px_offset_for_scrollbar(&self) -> Point<Pixels> {
        let state = &self.0.borrow();

        if state.scroll_anchor.is_none() && state.alignment == ListAlignment::Bottom {
            return Point::new(px(0.), -state.max_scroll_offset());
        }

        let logical_scroll_top = state.logical_scroll_top();

        let mut cursor = state.items.cursor::<ListItemSummary>(());
        let summary: ListItemSummary =
            cursor.summary(&Count(logical_scroll_top.item_ix), Bias::Right);
        let offset = summary.height + logical_scroll_top.offset_in_item;

        Point::new(px(0.), -offset)
    }

    /// Return the bounds of the viewport in pixels.
    pub fn viewport_bounds(&self) -> Bounds<Pixels> {
        self.0.borrow().last_layout_bounds.unwrap_or_default()
    }

    /// Returns whether the item is entirely above the viewport, or `None` if
    /// the list has not measured enough layout to know.
    ///
    /// A zero-height viewport still yields a definitive answer: callers may
    /// size sibling UI based on this query (potentially squeezing the list
    /// itself to zero height), so returning `None` in that case would make
    /// the answer oscillate from frame to frame.
    pub fn item_is_above_viewport(&self, ix: usize) -> Option<bool> {
        let viewport_bounds = self.0.borrow().last_layout_bounds?;

        let scroll_top = self.logical_scroll_top();
        if ix < scroll_top.item_ix {
            // Rows before the logical scroll top have no item bounds, but
            // their position relative to the viewport is known from scroll state.
            return Some(true);
        }

        let item_bounds = self.bounds_for_item(ix)?;
        Some(item_bounds.bottom() <= viewport_bounds.top())
    }

    /// Returns whether the item is entirely below the viewport, or `None` if
    /// the list has not measured enough layout to know.
    ///
    /// See [`Self::item_is_above_viewport`] for why a zero-height viewport
    /// still yields a definitive answer.
    pub fn item_is_below_viewport(&self, ix: usize) -> Option<bool> {
        let viewport_bounds = self.0.borrow().last_layout_bounds?;

        let scroll_top = self.logical_scroll_top();
        if ix < scroll_top.item_ix {
            // Rows before the logical scroll top have no item bounds, but
            // their position relative to the viewport is known from scroll state.
            return Some(false);
        }

        let item_bounds = self.bounds_for_item(ix)?;
        Some(item_bounds.top() >= viewport_bounds.bottom())
    }
}

impl StateInner {
    /// Every explicit scroll comes through here, so it also ends a held position.
    fn cancel_smooth_scroll(&mut self) {
        self.smooth_scroll = None;
        self.scroll_position_held = false;
        self.retention.scroll_remainder = px(0.);
        self.tail_glide_from = None;
    }

    /// Where a list following its tail shows next while gliding to the end of its content,
    /// or `None` to jump to the end.
    fn tail_glide_step(
        &self,
        glide: TailGlide,
        available_width: Option<Pixels>,
        available_height: Pixels,
        padding: &Edges<Pixels>,
        window: &Window,
    ) -> Option<(ListOffset, SpringState)> {
        if !self.follow_state.is_following()
            || glide.width != available_width
            || glide.height != available_height
        {
            return None;
        }
        let anchor = self.scroll_anchor?.position;
        if anchor.item_ix >= self.items.summary().count {
            return None;
        }
        let position = self.scroll_top(&anchor);
        let end = (self.items.summary().height + padding.top + padding.bottom - available_height)
            .max(px(0.));
        let remaining = (end - position).0;
        if remaining == 0. {
            return Some((anchor, SpringState::default()));
        }
        let elapsed = window.frame_time().saturating_duration_since(glide.frame);
        if elapsed.is_zero() {
            return Some((anchor, glide.motion));
        }
        // A collapse can reverse the target while the last line is still scrolling into view.
        let motion = if glide.motion.velocity * remaining < 0. {
            SpringState::default()
        } else {
            glide.motion
        };
        // Time spent waiting for the next chunk isn't time spent scrolling toward it.
        let dt = elapsed.as_secs_f32().min(1. / 30.);
        let mut motion = TAIL_GLIDE_SPRING.step(motion, remaining, dt);
        let distance_left = (remaining - motion.position) * remaining.signum();
        let target = if distance_left <= 0.5 / window.scale_factor() {
            motion = SpringState::default();
            end
        } else {
            let snapped = self.snap_scroll_offset(position + px(motion.position));
            let target = snapped.max(position.min(end)).min(position.max(end));
            motion.position -= (target - position).0;
            target
        };
        let (start, ..) = self
            .items
            .find::<ListItemSummary, _>((), &Height(target), Bias::Right);
        Some((
            ListOffset {
                item_ix: start.count,
                offset_in_item: target - start.height,
            },
            motion,
        ))
    }

    fn snap_scroll_offset(&self, offset: Pixels) -> Pixels {
        if self.retention.requested {
            let scale = self.retention.scale_factor;
            px((offset.0 * scale).round() / scale)
        } else {
            offset
        }
    }

    fn max_scroll_offset(&self) -> Pixels {
        let bounds = self.last_layout_bounds.unwrap_or_default();
        let height = self
            .scrollbar_drag_start_height
            .unwrap_or_else(|| self.items.summary().height);
        let padding = self.last_padding.unwrap_or_default();
        (height + padding.top + padding.bottom - bounds.size.height).max(px(0.))
    }

    fn visible_range(
        items: &SumTree<ListItem>,
        height: Pixels,
        scroll_top: &ListOffset,
    ) -> Range<usize> {
        let mut cursor = items.cursor::<ListItemSummary>(());
        cursor.seek(&Count(scroll_top.item_ix), Bias::Right);
        let start_y = cursor.start().height + scroll_top.offset_in_item;
        cursor.seek_forward(&Height(start_y + height), Bias::Left);
        scroll_top.item_ix..cursor.start().count + 1
    }

    fn scroll(
        &mut self,
        scroll_top: &ListOffset,
        height: Pixels,
        delta: Point<Pixels>,
        current_view: EntityId,
        window: &mut Window,
        cx: &mut App,
    ) {
        // Drop scroll events after a reset, since we can't calculate
        // the new logical scroll top without the item heights
        if self.reset || delta.y == px(0.) {
            return;
        }

        let padding = self.last_padding.unwrap_or_default();
        let content_scroll_max =
            (self.items.summary().height + padding.top + padding.bottom - height).max(px(0.));
        // A held position can sit past the end of the content; scrolling back from it stays smooth.
        let scroll_max = if self.scroll_position_held {
            content_scroll_max.max(self.scroll_top(scroll_top))
        } else {
            content_scroll_max
        };
        let previous_position = self.logical_scroll_top();
        let previous_scroll_top = self.scroll_top(&previous_position);
        // A position at the end of the items stands for wherever that end lands. One at an item
        // past the end of the content was painted there, so pulling it back must redraw.
        let previous_scroll_top = if previous_position.item_ix < self.items.summary().count {
            previous_scroll_top
        } else {
            previous_scroll_top.min(scroll_max)
        };
        let was_scrolled = self.scroll_anchor.is_some();
        let previous_follow_state = self.follow_state;
        let requested_scroll_top = (self.scroll_top(scroll_top) - delta.y).max(px(0.)).min(scroll_max);
        let new_scroll_top = self.snap_scroll_offset(requested_scroll_top)
            .max(px(0.))
            .min(scroll_max);
        self.retention.scroll_remainder = requested_scroll_top - new_scroll_top;
        if new_scroll_top <= content_scroll_max {
            self.scroll_position_held = false;
        }

        let (start, ..) =
            self.items
                .find::<ListItemSummary, _>((), &Height(new_scroll_top), Bias::Right);
        let new_position = ListOffset {
            item_ix: start.count,
            offset_in_item: new_scroll_top - start.height,
        };
        if self.alignment == ListAlignment::Bottom && new_scroll_top == scroll_max {
            self.set_scroll_anchor(None);
        } else {
            self.set_scroll_anchor(Some(new_position));
        }

        if delta.y > px(0.) {
            self.tail_glide_from = None;
            self.follow_state.stop_following();
        }

        // Subpixel animation steps still accumulate, but need no redraw until they move a pixel.
        if previous_scroll_top == new_scroll_top
            && was_scrolled == self.scroll_anchor.is_some()
            && previous_follow_state == self.follow_state
        {
            return;
        }

        if let Some(handler) = self.scroll_handler.as_mut() {
            let visible_range = Self::visible_range(&self.items, height, &new_position);
            handler(
                &ListScrollEvent {
                    visible_range,
                    count: self.items.summary().count,
                    is_scrolled: self.scroll_anchor.is_some(),
                    is_following_tail: matches!(
                        self.follow_state,
                        FollowState::Tail { is_following: true }
                    ),
                },
                window,
                cx,
            );
        }

        if self.retention.requested {
            request_list_redraw(self.boundary.clone(), current_view, cx);
        } else {
            cx.notify(current_view);
        }
    }

    fn logical_scroll_top(&self) -> ListOffset {
        self.scroll_anchor
            .map(|anchor| anchor.position)
            .unwrap_or_else(|| match self.alignment {
                ListAlignment::Top => ListOffset {
                    item_ix: 0,
                    offset_in_item: px(0.),
                },
                ListAlignment::Bottom => ListOffset {
                    item_ix: self.items.summary().count,
                    offset_in_item: px(0.),
                },
            })
    }

    fn scroll_top(&self, logical_scroll_top: &ListOffset) -> Pixels {
        let (start, ..) = self.items.find::<ListItemSummary, _>(
            (),
            &Count(logical_scroll_top.item_ix),
            Bias::Right,
        );
        start.height + logical_scroll_top.offset_in_item
    }

    fn is_item_ready(&self, index: usize, cx: &App) -> bool {
        self.item_measurement_ready
            .as_ref()
            .is_none_or(|ready| ready(index, cx))
    }

    fn is_provisional(&self) -> bool {
        self.scroll_anchor.is_some_and(|anchor| anchor.provisional)
    }

    fn set_scroll_anchor(&mut self, position: Option<ListOffset>) {
        let Some(position) = position else {
            self.scroll_anchor = None;
            return;
        };
        let pending = self
            .scroll_anchor
            .and_then(|anchor| anchor.pending)
            .filter(|_| position.item_ix < self.items.summary().count)
            .and_then(|pending| match (pending, self.is_provisional()) {
                (PendingScroll::Absolute(_), _) | (_, true) => {
                    Some(PendingScroll::Absolute(position.offset_in_item))
                }
                (PendingScroll::Proportional(_), false) => {
                    let mut cursor = self.items.cursor::<Count>(());
                    cursor.seek(&Count(position.item_ix), Bias::Right);
                    cursor
                        .item()
                        .and_then(|item| item.size_hint())
                        .filter(|size| size.height > px(0.))
                        .map(|size| {
                            PendingScroll::Proportional(
                                (position.offset_in_item / size.height).clamp(0., 1.),
                            )
                        })
                }
            });
        self.scroll_anchor = Some(ScrollAnchor {
            position,
            pending,
            provisional: false,
            pending_end: false,
        });
    }

    fn layout_all_items(
        &mut self,
        available_width: Pixels,
        render_item: &mut RenderItemFn,
        window: &mut Window,
        cx: &mut App,
    ) {
        match &mut self.measuring_behavior {
            ListMeasuringBehavior::Visible => {
                return;
            }
            ListMeasuringBehavior::Measure(has_measured) => {
                if *has_measured {
                    return;
                }
                *has_measured = true;
            }
        }

        let cursor = self.items.cursor::<Count>(());
        let available_item_space = size(
            AvailableSpace::Definite(available_width),
            AvailableSpace::MinContent,
        );

        let mut measured_items = Vec::default();

        for (ix, item) in cursor.enumerate() {
            let size = item.size().unwrap_or_else(|| {
                let mut element = render_item(ix, window, cx);
                element.layout_as_root(available_item_space, window, cx)
            });

            measured_items.push(item.with_measurement(size, self.is_item_ready(ix, cx)));
        }

        self.items = SumTree::from_iter(measured_items, ());
        self.measuring_behavior =
            ListMeasuringBehavior::Measure(self.items.summary().unrendered_count == 0);
    }

    fn layout_items(
        &mut self,
        available_width: Option<Pixels>,
        available_height: Pixels,
        padding: &Edges<Pixels>,
        render_item: &mut RenderItemFn,
        window: &mut Window,
        cx: &mut App,
    ) -> LayoutItemsResponse {
        let old_items = self.items.clone();
        self.begin_layout_budget();
        let (leading_overdraw_limit, trailing_overdraw_limit) =
            self.retention.overdraw(self.overdraw);
        let mut measured_items = VecDeque::new();
        let mut item_layouts = VecDeque::new();
        let mut rendered_height = padding.top;
        let mut max_item_width = px(0.);
        let mut scroll_top = self.logical_scroll_top();

        let smooth_tail = self.smooth_follow_tail && !cx.reduce_motion();
        let tail_glide_from = self.tail_glide_from.take().filter(|_| smooth_tail);
        let mut tail_motion = SpringState::default();
        if self.follow_state.is_following()
            || self.scroll_anchor.is_some_and(|anchor| anchor.pending_end)
        {
            if let Some((next, motion)) = tail_glide_from.and_then(|glide| {
                self.tail_glide_step(glide, available_width, available_height, padding, window)
            }) {
                scroll_top = next;
                tail_motion = motion;
            } else {
                scroll_top = ListOffset {
                    item_ix: self.items.summary().count,
                    offset_in_item: px(0.),
                };
            }
            self.set_scroll_anchor(Some(scroll_top));
        }

        let preserve_anchor = scroll_top.item_ix < self.items.summary().count;
        if !preserve_anchor {
            self.follow_state.start_following();
        }
        let holds_position = self.scroll_position_held && preserve_anchor;
        let mut provisional = false;
        let mut rendered_focused_item = false;
        let mut has_offscreen_focused_item = false;

        let available_item_space = size(
            available_width.map_or(AvailableSpace::MaxContent, |width| {
                AvailableSpace::Definite(width)
            }),
            AvailableSpace::MinContent,
        );

        let mut cursor = old_items.cursor::<Count>(());

        // A composited list also paints its whole overdraw for the compositor to scroll into
        // while the main thread is busy, as Blink records a composited scroller's content well
        // past its viewport.
        let (leading_paint, trailing_paint) = if self.composited {
            (leading_overdraw_limit, trailing_overdraw_limit)
        } else {
            (px(0.), px(0.))
        };
        let mut leading_height = px(0.);

        // Render items after the scroll top, including those in the trailing overdraw
        cursor.seek(&Count(scroll_top.item_ix), Bias::Right);
        // Once a row of the painted overdraw is left unbuilt, so are the rows past it, which
        // would otherwise be laid out where it belongs.
        let mut trailing_deferred = false;
        for (ix, item) in cursor.by_ref().enumerate() {
            let visible_height = rendered_height - scroll_top.offset_in_item;
            if visible_height >= available_height + trailing_overdraw_limit {
                break;
            }

            let item_index = scroll_top.item_ix + ix;
            let in_painted_overdraw = visible_height >= available_height
                && visible_height < available_height + trailing_paint;
            if in_painted_overdraw && item.size().is_none() && self.defer_unmeasured_overdraw_row()
            {
                break;
            }
            if in_painted_overdraw && !trailing_deferred {
                trailing_deferred = self.defer_overdraw_row(item_index, item);
            }
            let (size, ready) = if (visible_height >= available_height + trailing_paint
                || trailing_deferred)
                && let Some(size) = item.size()
            {
                (size, self.is_item_ready(item_index, cx))
            } else {
                let item_layout = self.layout_item(
                    item_index, item, available_item_space, render_item, window, cx,
                );
                let element_size = item_layout.size;
                let ready = self.is_item_ready(item_index, cx);
                if ix == 0
                    && ready
                    && let Some(anchor) = self.scroll_anchor.as_mut()
                    && let Some(pending) = anchor.pending.take()
                {
                    scroll_top.offset_in_item = match pending {
                        PendingScroll::Absolute(offset) => offset.min(element_size.height),
                        PendingScroll::Proportional(fraction) => element_size.height * fraction,
                    };
                    anchor.position = scroll_top;
                }

                if visible_height < available_height + trailing_paint && !trailing_deferred {
                    item_layouts.push_back(item_layout);
                    if item.contains_focused(window, cx) {
                        rendered_focused_item = true;
                    }
                }
                (element_size, ready)
            };

            rendered_height += size.height;
            max_item_width = max_item_width.max(size.width);
            provisional |= !ready;
            measured_items.push_back(item.with_measurement(size, ready));
            if !ready && visible_height >= available_height {
                break;
            }
        }
        rendered_height += padding.bottom;

        // Prepare to start walking upward from the item at the scroll top.
        cursor.seek(&Count(scroll_top.item_ix), Bias::Right);

        // Filling immediately on a transient shrink would jump backward mid-glide. Only
        // override the glide if no content would remain visible after a large collapse.
        let visible_height = rendered_height - scroll_top.offset_in_item;
        let gliding = preserve_anchor && self.follow_state.is_following();
        if !provisional
            && !holds_position
            && (!gliding || visible_height <= padding.top + padding.bottom)
            && visible_height < available_height
        {
            let forward_layout_count = item_layouts.len();
            let forward_focused = rendered_focused_item;
            while rendered_height < available_height {
                cursor.prev();
                if let Some(item) = cursor.item() {
                    let item_index = cursor.start().0;
                    let item_layout = self.layout_item(
                        item_index, item, available_item_space, render_item, window, cx,
                    );
                    let element_size = item_layout.size;
                    let ready = self.is_item_ready(item_index, cx);
                    provisional |= !ready;
                    rendered_height += element_size.height;
                    measured_items.push_front(item.with_measurement(element_size, ready));
                    item_layouts.push_front(item_layout);
                    if item.contains_focused(window, cx) {
                        rendered_focused_item = true;
                    }
                    if preserve_anchor && provisional {
                        break;
                    }
                } else {
                    break;
                }
            }

            if preserve_anchor && provisional {
                item_layouts.drain(..item_layouts.len() - forward_layout_count);
                rendered_focused_item = forward_focused;
            } else {
                scroll_top = ListOffset {
                    item_ix: cursor.start().0,
                    offset_in_item: rendered_height - available_height,
                };

                match self.alignment {
                    ListAlignment::Top => {
                        scroll_top.offset_in_item = scroll_top.offset_in_item.max(px(0.));
                        self.set_scroll_anchor(Some(scroll_top));
                    }
                    ListAlignment::Bottom => {
                        scroll_top = ListOffset {
                            item_ix: cursor.start().0,
                            offset_in_item: rendered_height - available_height,
                        };
                        self.set_scroll_anchor(None);
                    }
                };
            }
        }

        if let Some(anchor) = self.scroll_anchor.as_mut() {
            anchor.provisional = preserve_anchor && provisional;
            anchor.pending_end = !preserve_anchor && provisional;
        }

        // Measure items in the leading overdraw
        if !provisional {
            let mut leading_overdraw = scroll_top.offset_in_item;
            let mut leading_deferred = false;
            while leading_overdraw < leading_overdraw_limit {
                cursor.prev();
                if let Some(item) = cursor.item() {
                    if leading_overdraw < leading_paint && !leading_deferred {
                        leading_deferred = self.defer_overdraw_row(cursor.start().0, item);
                    }
                    let size = if leading_overdraw < leading_paint && !leading_deferred {
                        let item_layout = self.layout_item(
                            cursor.start().0,
                            item,
                            available_item_space,
                            render_item,
                            window,
                            cx,
                        );
                        if item.contains_focused(window, cx) {
                            rendered_focused_item = true;
                        }
                        let size = item_layout.size;
                        leading_height += size.height;
                        item_layouts.push_front(item_layout);
                        size
                    } else if let ListItem::Measured { size, .. } = item {
                        *size
                    } else {
                        let mut element = render_item(cursor.start().0, window, cx);
                        element.layout_as_root(available_item_space, window, cx)
                    };

                    leading_overdraw += size.height;
                    let ready = self.is_item_ready(cursor.start().0, cx);
                    measured_items.push_front(item.with_measurement(size, ready));
                    if !ready {
                        break;
                    }
                } else {
                    break;
                }
            }
        }

        let measured_range = cursor.start().0..(cursor.start().0 + measured_items.len());
        let mut cursor = old_items.cursor::<Count>(());
        let mut new_items = cursor.slice(&Count(measured_range.start), Bias::Right);
        new_items.extend(measured_items, ());
        cursor.seek(&Count(measured_range.end), Bias::Right);
        new_items.append(cursor.suffix(), ());
        self.items = new_items;

        // If follow_tail mode is on but the user scrolled away
        // (is_following is false), check whether the current scroll
        // position has returned to the bottom.
        if !provisional && !holds_position && self.follow_state.has_stopped_following() {
            let padding = self.last_padding.unwrap_or_default();
            let total_height = self.items.summary().height + padding.top + padding.bottom;
            let scroll_offset = self.scroll_top(&scroll_top);
            if scroll_offset + available_height >= total_height - px(1.0) {
                self.follow_state.start_following();
            }
        }

        // If none of the visible items are focused, check if an off-screen item is focused
        // and include it to be rendered after the visible items so keyboard interaction continues
        // to work for it.
        if !rendered_focused_item {
            let focus_path = window.list_focus_path(cx);
            if self
                .focused_item_cache
                .as_ref()
                .is_none_or(|(path, _)| *path != focus_path)
            {
                let mut focused_index = None;
                if !focus_path.is_empty() {
                    let mut cursor = self
                        .items
                        .filter::<_, Count>((), |summary| summary.has_focus_handles);
                    cursor.next();
                    while let Some(item) = cursor.item() {
                        if item
                            .focus_handle()
                            .is_some_and(|handle| focus_path.contains(&handle.id))
                        {
                            focused_index = Some(cursor.start().0);
                            break;
                        }
                        cursor.next();
                    }
                }
                self.focused_item_cache = Some((focus_path, focused_index));
            }
            if let Some(item_index) = self.focused_item_cache.as_ref().and_then(|(_, ix)| *ix) {
                let started = RowRetention::stats_start();
                item_layouts.push_back(ItemLayout::fresh(
                    item_index,
                    available_item_space,
                    None,
                    &None,
                    render_item,
                    window,
                    cx,
                ));
                self.retention.record_layout(item_index, started);
                has_offscreen_focused_item = true;
            }
        }

        if smooth_tail && self.follow_state.is_following() {
            let end = (self.items.summary().height + padding.top + padding.bottom
                - available_height)
                .max(px(0.));
            let reached_end = self
                .items
                .last()
                .is_none_or(|item| item.size_hint().is_some());
            let position = self.scroll_top(&scroll_top).max(px(0.));
            let moving = (end - position).abs() >= px(0.5 / window.scale_factor());
            // A burst may extend past the measured overdraw. Glide through the known rows
            // while the next layout measures more, rather than jumping over the whole burst.
            if reached_end || (moving && end > position) || self.retention.deferred_overdraw {
                self.tail_glide_from = Some(TailGlide {
                    frame: window.frame_time(),
                    width: available_width,
                    height: available_height,
                    motion: if moving {
                        tail_motion
                    } else {
                        SpringState::default()
                    },
                });
            }
            // Deferred overdraw already schedules the next layout in `prepaint_list_contents`.
            if (!reached_end || moving) && !self.retention.deferred_overdraw {
                let boundary = self.boundary.clone();
                let view = window.current_view();
                window.on_next_frame(move |_, cx| request_list_redraw(boundary, view, cx));
            }
        }

        LayoutItemsResponse {
            max_item_width,
            scroll_top,
            item_layouts,
            has_offscreen_focused_item,
            leading_height,
        }
    }

    fn prepaint_items(
        &mut self,
        bounds: Bounds<Pixels>,
        padding: Edges<Pixels>,
        autoscroll: bool,
        render_item: &mut RenderItemFn,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<LayoutItemsResponse, ListOffset> {
        let item_width = bounds.size.width - padding.along(Axis::Horizontal);
        window.transact(|window| {
            match self.measuring_behavior {
                ListMeasuringBehavior::Measure(has_measured) if !has_measured => {
                    self.layout_all_items(item_width, render_item, window, cx);
                }
                _ => {}
            }

            let layout_started = RowRetention::stats_start();
            let mut layout_response = self.layout_items(
                Some(item_width),
                bounds.size.height,
                &padding,
                render_item,
                window,
                cx,
            );
            self.retention.breakdown().layout += RowRetention::stats_elapsed(layout_started);

            // Avoid honoring autoscroll requests from elements other than our children.
            window.take_autoscroll();

            // Only paint the visible items, if there is actually any space for them (taking padding into account)
            if bounds.size.height > padding.top + padding.bottom {
                let mut item_origin = bounds.origin + Point::new(padding.left, padding.top);
                item_origin.y -=
                    layout_response.scroll_top.offset_in_item + layout_response.leading_height;
                let offscreen_focused_ix = layout_response
                    .has_offscreen_focused_item
                    .then(|| layout_response.item_layouts.len() - 1);
                for (layout_ix, item) in layout_response.item_layouts.iter_mut().enumerate() {
                    // The visible rows can end above the bottom padding, which is still inside
                    // the clip, so keep the off-screen focused item below the viewport.
                    if Some(layout_ix) == offscreen_focused_ix {
                        item_origin.y = item_origin.y.max(bounds.bottom());
                    }
                    if !self.prepaint_retained_item(
                        item, item_origin, bounds, render_item, window, cx,
                    ) {
                        return Err(layout_response.scroll_top);
                    }
                    item.origin = item_origin;

                    if let Some(autoscroll_bounds) = window.take_autoscroll()
                        && autoscroll
                    {
                        if autoscroll_bounds.top() < bounds.top() {
                            let mut item_ix = item.index;
                            let mut offset_in_item = autoscroll_bounds.top() - item_origin.y;

                            // The requested top can sit above this item's own
                            // top. Walk into earlier items so the offset stays
                            // non-negative and no blank space appears above the
                            // list.
                            if offset_in_item < Pixels::ZERO {
                                let mut cursor = self.items.cursor::<Count>(());
                                cursor.seek(&Count(item_ix), Bias::Right);
                                while offset_in_item < Pixels::ZERO {
                                    cursor.prev();
                                    let Some(prev_item) = cursor.item() else {
                                        offset_in_item = Pixels::ZERO;
                                        break;
                                    };
                                    let size = prev_item.size().unwrap_or_else(|| {
                                        let mut element = render_item(cursor.start().0, window, cx);
                                        let item_available_size =
                                            size(item_width.into(), AvailableSpace::MinContent);
                                        element.layout_as_root(item_available_size, window, cx)
                                    });
                                    item_ix = cursor.start().0;
                                    offset_in_item += size.height;
                                }
                            }

                            return Err(ListOffset {
                                item_ix,
                                offset_in_item,
                            });
                        } else if autoscroll_bounds.bottom() > bounds.bottom() {
                            let mut cursor = self.items.cursor::<Count>(());
                            cursor.seek(&Count(item.index), Bias::Right);
                            let mut height = bounds.size.height - padding.top - padding.bottom;

                            // Account for the height of the element down until the autoscroll bottom.
                            height -= autoscroll_bounds.bottom() - item_origin.y;

                            // Keep decreasing the scroll top until we fill all the available space.
                            while height > Pixels::ZERO {
                                cursor.prev();
                                let Some(item) = cursor.item() else { break };

                                let size = item.size().unwrap_or_else(|| {
                                    let mut item = render_item(cursor.start().0, window, cx);
                                    let item_available_size =
                                        size(item_width.into(), AvailableSpace::MinContent);
                                    item.layout_as_root(item_available_size, window, cx)
                                });
                                height -= size.height;
                            }

                            return Err(ListOffset {
                                item_ix: cursor.start().0,
                                offset_in_item: if height < Pixels::ZERO {
                                    -height
                                } else {
                                    Pixels::ZERO
                                },
                            });
                        }
                    }

                    item_origin.y += item.size.height;
                }
            } else {
                layout_response.item_layouts.clear();
            }

            Ok(layout_response)
        })
    }

    // Scrollbar support

    fn set_offset_from_scrollbar(&mut self, point: Point<Pixels>) {
        self.cancel_smooth_scroll();
        let Some(bounds) = self.last_layout_bounds else {
            return;
        };
        let height = bounds.size.height;

        let padding = self.last_padding.unwrap_or_default();
        // Scrollbar drag positions are computed from the content height
        // captured at drag start, so map them back using the same height.
        let content_height = self
            .scrollbar_drag_start_height
            .unwrap_or_else(|| self.items.summary().height);
        let scroll_max = (content_height + padding.top + padding.bottom - height).max(px(0.));
        let new_scroll_top = self.snap_scroll_offset(-point.y).max(px(0.)).min(scroll_max);
        self.retention.scroll_remainder = px(0.);

        // If content grew during the drag, the frozen bottom is below the
        // live bottom. Treat dragging to the frozen end as resuming tail follow.
        let dragged_to_end =
            scroll_max > px(0.) && new_scroll_top >= (scroll_max - px(1.0)).max(px(0.));
        if dragged_to_end && matches!(self.follow_state, FollowState::Tail { .. }) {
            self.follow_state = FollowState::Tail { is_following: true };
            let item_count = self.items.summary().count;
            self.set_scroll_anchor(Some(ListOffset {
                item_ix: item_count,
                offset_in_item: px(0.),
            }));
            return;
        }

        self.follow_state.stop_following();

        if self.alignment == ListAlignment::Bottom && new_scroll_top == scroll_max {
            self.set_scroll_anchor(None);
        } else {
            let (start, _, _) =
                self.items
                    .find::<ListItemSummary, _>((), &Height(new_scroll_top), Bias::Right);

            let scroll_top = ListOffset {
                item_ix: start.count,
                offset_in_item: new_scroll_top - start.height,
            };
            self.set_scroll_anchor(Some(scroll_top));
        }
    }
}

impl std::fmt::Debug for ListItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unmeasured { .. } => write!(f, "Unrendered"),
            Self::Measured { size, .. } => f.debug_struct("已渲染").field("size", size).finish(),
        }
    }
}

/// An offset into the list's items, in terms of the item index and the number
/// of pixels off the top left of the item.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ListOffset {
    /// The index of an item in the list
    pub item_ix: usize,
    /// The number of pixels to offset from the item index.
    pub offset_in_item: Pixels,
}

impl Element for List {
    type RequestLayoutState = ();
    type PrepaintState = ListPrepaintState;

    fn id(&self) -> Option<crate::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (crate::LayoutId, Self::RequestLayoutState) {
        let layout_id = match self.config.sizing_behavior {
            ListSizingBehavior::Infer => {
                let mut style = Style::default();
                style.overflow.y = Overflow::Scroll;
                style.refine(&self.config.style);
                window.with_text_style(style.text_style().cloned(), |window| {
                    let state = &mut *self.state.0.borrow_mut();

                    let available_height = if let Some(last_bounds) = state.last_layout_bounds {
                        last_bounds.size.height
                    } else {
                        // If we don't have the last layout bounds (first render),
                        // we might just use the overdraw value as the available height to layout enough items.
                        state.overdraw
                    };
                    let padding = content_insets(
                        &style,
                        state.last_layout_bounds.unwrap_or_default().size,
                        window.rem_size(),
                    );

                    let layout_response = state.layout_items(
                        None,
                        available_height,
                        &padding,
                        &mut **self.config.render_item.borrow_mut(),
                        window,
                        cx,
                    );
                    let max_element_width = layout_response.max_item_width;

                    let summary = state.items.summary();
                    let total_height = summary.height;

                    window.request_keyed_measured_layout(
                        style,
                        (max_element_width, total_height),
                        move |known_dimensions, available_space, _window, _cx| {
                            let width =
                                known_dimensions
                                    .width
                                    .unwrap_or(match available_space.width {
                                        AvailableSpace::Definite(x) => x,
                                        AvailableSpace::MinContent | AvailableSpace::MaxContent => {
                                            max_element_width
                                        }
                                    });
                            let height = match available_space.height {
                                AvailableSpace::Definite(height) => total_height.min(height),
                                AvailableSpace::MinContent | AvailableSpace::MaxContent => {
                                    total_height
                                }
                            };
                            size(width, height)
                        },
                    )
                })
            }
            ListSizingBehavior::Auto => {
                let mut style = Style::default();
                style.refine(&self.config.style);
                window.with_text_style(style.text_style().cloned(), |window| {
                    window.request_layout(style, None, cx)
                })
            }
        };
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> ListPrepaintState {
        self.state.prepaint_list(bounds, &self.config, window, cx)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<crate::Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.state
            .paint_list(bounds, prepaint, &self.config, None, window, cx);
    }
}

fn request_list_redraw(
    boundary: Option<(crate::WindowInvalidator, usize)>,
    view: EntityId,
    cx: &mut App,
) {
    match boundary {
        Some((invalidator, key)) => invalidator.invalidate_list(key, view),
        None => cx.notify_presentation_only(view),
    }
}

/// Which retained rows a pointer event rebuilds among those shown away from where they were
/// built, whose mouse listeners still hold the positions they were built at.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RowInputRefresh {
    /// The pointer moved with no button held: the rows it is over, or was when they were built.
    Hover,
    /// A press began with no other button held: the rows it lands on. The others can't take
    /// part in it.
    Press,
    /// A press continues or ends: the rows that could take part in it, and those now under
    /// the pointer.
    Pressed,
    /// Every such row.
    All,
}

/// Rebuilds one retained row for state only it shows, such as hover, without invalidating the
/// view that owns the list and so every other row. See [`Window::list_row_invalidator`].
#[derive(Clone)]
pub struct ListRowInvalidator {
    invalidated: Rc<Cell<Option<&'static std::panic::Location<'static>>>>,
    boundary: Option<(crate::WindowInvalidator, usize)>,
    owner: EntityId,
}

impl ListRowInvalidator {
    pub(crate) fn owner(&self) -> EntityId {
        self.owner
    }

    /// Whether both rebuild the same drawing of a row.
    pub(crate) fn is_same_row(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.invalidated, &other.invalidated)
    }

    /// Rebuilds the row in the next frame that draws the list, and requests that frame.
    #[track_caller]
    pub fn invalidate(&self, cx: &mut App) {
        if self.invalidated.get().is_none() {
            self.invalidated.set(Some(std::panic::Location::caller()));
        }
        request_list_redraw(self.boundary.clone(), self.owner, cx);
    }

    /// Requests a frame that draws the list, leaving the row to replay if it still can.
    pub(crate) fn request_redraw(&self, cx: &mut App) {
        request_list_redraw(self.boundary.clone(), self.owner, cx);
    }
}

impl ListState {
    /// Identifies this list's composited scroll layer.
    pub fn layer_id(&self) -> crate::ScrollLayerId {
        Rc::as_ptr(&self.0) as usize as crate::ScrollLayerId
    }

    /// The list as a composited scroll layer of the frame it was last drawn in, at `bounds`.
    pub(crate) fn compositor_layer(
        &self,
        bounds: Bounds<Pixels>,
        scale_factor: f32,
        hitboxes: &[crate::Hitbox],
    ) -> Option<crate::compositor::ScrollLayerFrame> {
        let state = self.0.borrow();
        if !state.composited {
            return None;
        }
        let viewport = bounds.scale(scale_factor);
        let logical_scroll_top = state.logical_scroll_top();
        let scroll_top = state.scroll_top(&logical_scroll_top);
        let mut max_scroll = state.max_scroll_offset();
        // A held or provisional layout leaves the viewport past the end of the content, where it
        // was painted. Clamping it would leave the compositor no room to scroll back while it
        // still takes the wheel from the main thread.
        if logical_scroll_top.item_ix < state.items.summary().count {
            max_scroll = max_scroll.max(scroll_top);
        }
        let scroll_top = scroll_top.min(max_scroll);
        // Hitboxes inserted after the list's are in front of it; those blocking the mouse keep
        // the wheel from the list, as the main thread's hit test does.
        let occluders = state
            .hitbox_id
            .and_then(|id| hitboxes.iter().position(|hitbox| hitbox.id == id))
            .map(|ix| {
                hitboxes[ix + 1..]
                    .iter()
                    .filter(|hitbox| hitbox.behavior == HitboxBehavior::BlockMouse)
                    .map(|hitbox| {
                        hitbox
                            .bounds
                            .intersect(&hitbox.content_mask.bounds)
                            .scale(scale_factor)
                    })
                    .filter(|region| region.intersects(&viewport))
                    .collect()
            })
            .unwrap_or_default();
        Some(crate::compositor::ScrollLayerFrame {
            id: self.layer_id(),
            viewport,
            // Set from where the commit finds its layer.
            parent: None,
            scroll_top: scroll_top.0 * scale_factor,
            max_scroll: max_scroll.0 * scale_factor,
            line_height: state.scroll_line_height.0 * scale_factor,
            non_fast: Vec::new(),
            occluders,
            painted_margin: None,
            horizontal: false,
        })
    }

    /// Scrolls by `distance` the compositor already scrolled the list by itself. Returns whether
    /// the list moved.
    pub(crate) fn apply_compositor_scroll(
        &self,
        distance: Pixels,
        owner: EntityId,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let mut state = self.0.borrow_mut();
        let Some(bounds) = state.last_layout_bounds else {
            return false;
        };
        let scroll_top = state.logical_scroll_top();
        let before = state.scroll_top(&scroll_top);
        state.scroll(
            &scroll_top,
            bounds.size.height,
            point(px(0.), -distance),
            owner,
            window,
            cx,
        );
        state.scroll_top(&state.logical_scroll_top()) != before
    }

    /// Keeps the rows of a list that a cached view's reuse copied this frame replayable.
    pub(crate) fn carry_over_rows(
        &self,
        reused_paint: &Range<crate::PaintIndex>,
        paint_to: &crate::PaintIndex,
        reused_prepaint: &[(Range<crate::PrepaintStateIndex>, crate::PrepaintStateIndex)],
        frame: u64,
    ) {
        self.0
            .borrow_mut()
            .retention
            .carry_over(reused_paint, paint_to, reused_prepaint, frame);
    }

    /// Prepaints the list in its element's bounds; also how the window redraws it on its own.
    pub(crate) fn prepaint_list(
        &self,
        bounds: Bounds<Pixels>,
        config: &ListConfig,
        window: &mut Window,
        cx: &mut App,
    ) -> ListPrepaintState {
        window.prepaint_list_boundary(self, config, bounds, cx, |window, cx| {
            self.prepaint_list_contents(bounds, config, window, cx)
        })
    }

    pub(crate) fn paint_list(
        &self,
        bounds: Bounds<Pixels>,
        prepaint: &mut ListPrepaintState,
        config: &ListConfig,
        previous_scene_start: Option<usize>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<ListPaintUpdate> {
        window.paint_list_boundary(self, cx, |window, cx| {
            self.paint_list_contents(bounds, prepaint, config, previous_scene_start, window, cx)
        })
    }

    fn prepaint_list_contents(
        &self,
        bounds: Bounds<Pixels>,
        config: &ListConfig,
        window: &mut Window,
        cx: &mut App,
    ) -> ListPrepaintState {
        let started = RowRetention::stats_start();
        window.invalidate_list_row_capture();
        let mut guard = self.0.borrow_mut();
        let state = &mut *guard;
        state.reset = false;
        state.retention.requested = config.retain_rows;
        state.retention.enabled = config.retain_rows
            && config.sizing_behavior == ListSizingBehavior::Auto
            && window.list_row_capture_blocker(cx).is_none();
        if state.retention.enabled {
            state.retention.refresh_text_style(window);
        }
        state
            .retention
            .begin_stats(self.key(), bounds, config, window, cx);
        if !state.retention.enabled {
            let previous_count = state.retention.rows.len();
            state.retention.rows.clear();
            state.retention.log_removed(
                self.key(),
                previous_count,
                format_args!("retention disabled"),
            );
        }
        state.retention.scale_factor = window.scale_factor();
        state.composited = config.composited
            && config.sizing_behavior == ListSizingBehavior::Auto
            && window.has_compositor();
        state.scroll_line_height = config.scroll_line_height;

        let mut style = Style::default();
        style.refine(&config.style);

        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        state.hitbox_id = Some(hitbox.id);

        let padding = content_insets(&style, bounds.size, window.rem_size());
        let last_item_width = state
            .last_layout_bounds
            .zip(state.last_padding)
            .map(|(last_bounds, last_padding)| {
                last_bounds.size.width - last_padding.along(Axis::Horizontal)
            });
        // Insets change the width available to each row, just like resizing the list.
        if last_item_width
            .is_none_or(|width| width != bounds.size.width - padding.along(Axis::Horizontal))
        {
            let previous_bounds = state.last_layout_bounds;
            state.retention.clear_rows(
                self.key(),
                format_args!("width changed: {previous_bounds:?} -> {bounds:?}"),
            );
            let new_items = SumTree::from_iter(
                state.items.iter().map(|item| ListItem::Unmeasured {
                    size_hint: None,
                    focus_handle: item.focus_handle(),
                }),
                (),
            );

            state.items = new_items;
            state.measuring_behavior.reset();
        }

        let scroll_offset = state.scroll_top(&state.logical_scroll_top());
        state.retention.prepare_for_scroll(scroll_offset);
        state.retention.prepare_for_pointer(bounds, window);
        let mut autoscroll = true;
        let layout = loop {
            match state.prepaint_items(
                bounds,
                padding,
                autoscroll,
                &mut **config.render_item.borrow_mut(),
                window,
                cx,
            ) {
                Ok(layout) => break layout,
                Err(autoscroll_request) => {
                    state.retention.clear_rows(
                        self.key(),
                        format_args!("autoscroll retry: {autoscroll_request:?}"),
                    );
                    state.set_scroll_anchor(Some(autoscroll_request));
                    autoscroll = false;
                }
            }
        };

        if state.retention.deferred_overdraw {
            let list = self.clone();
            let owner = window.current_view();
            window.on_next_frame(move |_, cx| list.request_redraw(owner, cx));
        }
        state.retention.record_prepaint(started);
        state.last_layout_bounds = Some(bounds);
        state.last_padding = Some(padding);
        drop(guard);
        // Decorations read the list state, so they are laid out after it is released.
        let decoration = config.decoration.as_ref().map(|decoration| {
            let mut element = decoration.compute(bounds, window, cx);
            element.layout_as_root(bounds.size.into(), window, cx);
            element.prepaint_at(bounds.origin, window, cx);
            element
        });
        ListPrepaintState {
            hitbox,
            layout,
            decoration,
        }
    }

    fn paint_list_contents(
        &self,
        bounds: Bounds<Pixels>,
        prepaint: &mut ListPrepaintState,
        config: &ListConfig,
        previous_scene_start: Option<usize>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<ListPaintUpdate> {
        let scene_start = window.next_frame.scene.len();
        let paint_started = RowRetention::stats_start();
        let current_view = window.current_view();

        // Register the scroll listener before painting children so that, in
        // the bubble phase (which runs in reverse registration order),
        // children's scroll-wheel handlers run first and can stop propagation
        // to prevent the list from scrolling. This matches the ordering of
        // div-based scroll containers.
        let list_state = self.clone();
        let height = bounds.size.height;
        let logical_scroll_top = prepaint.layout.scroll_top;
        let hitbox_id = prepaint.hitbox.id;
        let scroll_line_height = config.scroll_line_height;
        let mut accumulated_scroll_delta = ScrollDelta::default();
        let (scroll_top, scroll_remainder, boundary) = {
            let state = self.0.borrow();
            let raw_scroll_top = state.scroll_top(&logical_scroll_top);
            let mut max_scroll = state.max_scroll_offset();
            if logical_scroll_top.item_ix < state.items.summary().count {
                max_scroll = max_scroll.max(raw_scroll_top);
            }
            (
                raw_scroll_top.min(max_scroll),
                state.retention.scroll_remainder,
                state.boundary.clone(),
            )
        };
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hitbox_id.should_handle_scroll(window) {
                // Wheel notches jump a whole step at once; animate them like browsers do.
                if !event.delta.precise() && !cx.reduce_motion() {
                    let delta = event.delta.pixel_delta(scroll_line_height).y;
                    list_state.queue_smooth_scroll(delta, current_view, window);
                    return;
                }
                accumulated_scroll_delta = accumulated_scroll_delta.coalesce(event.delta);
                let mut pixel_delta = accumulated_scroll_delta.pixel_delta(scroll_line_height);
                let mut state = list_state.0.borrow_mut();
                if pixel_delta.y != px(0.) {
                    state.smooth_scroll = None;
                }
                pixel_delta.y -= scroll_remainder;
                state.scroll(
                    &logical_scroll_top,
                    height,
                    pixel_delta,
                    current_view,
                    window,
                    cx,
                )
            }
        });

        let pure_replays: SmallVec<[bool; 16]> = prepaint
            .layout
            .item_layouts
            .iter()
            .map(|item| {
                item.element.is_none()
                    && item
                        .retention
                        .as_ref()
                        .is_some_and(|record| !record.has_nested_shifts())
            })
            .collect();

        let mut stale = false;
        let composited = self.0.borrow().composited;
        let scene_ops = window.next_frame.scene.replay_counts();
        let mut replay_paint = Duration::ZERO;
        let mut current_painted_rows = collections::FxHashMap::default();
        let untransformed = window.next_frame.scene.can_localize_list_damage();
        let mut paint_rows = |window: &mut Window, stale: &mut bool| {
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                for item in &mut prepaint.layout.item_layouts {
                    let started = item
                        .element
                        .is_none()
                        .then(RowRetention::stats_start)
                        .flatten();
                    let start = window.next_frame.scene.len();
                    let animation_scopes = window.next_frame.scene.animation_scopes;
                    *stale |= RowRetention::paint_item(item, &boundary, current_view, window, cx);
                    current_painted_rows.insert(
                        item.index,
                        PaintedListRow {
                            bounds: Bounds::new(item.origin, item.size),
                            paint: start..window.next_frame.scene.len(),
                            animated: window.next_frame.scene.animation_scopes != animation_scopes,
                        },
                    );
                    replay_paint += RowRetention::stats_elapsed(started);
                }
            });
        };
        if composited {
            window.with_scroll_layer(self.layer_id(), bounds, None, |window| {
                paint_rows(window, &mut stale)
            });
        } else {
            paint_rows(window, &mut stale);
        }
        {
            let mut state = self.0.borrow_mut();
            let (visited, skipped) = window.next_frame.scene.replay_counts();
            let breakdown = state.retention.breakdown();
            breakdown.replay_paint = replay_paint;
            breakdown.scene_ops = (visited - scene_ops.0, skipped - scene_ops.1);
            state
                .retention
                .report_stats(&prepaint.layout.item_layouts, paint_started, cx);
            state.retention.rows.clear();
            state.retention.rows.extend(
                prepaint.layout.item_layouts.iter_mut().filter_map(|item| {
                    item.retention.take().map(|record| (item.index, record))
                }),
            );
        }
        let decoration_scene_start = window.next_frame.scene.len();
        if let Some(decoration) = prepaint.decoration.as_mut() {
            decoration.paint(window, cx);
        }
        let decoration_scene_end = window.next_frame.scene.len();
        let new_decoration_rects = window
            .next_frame
            .scene
            .paint_operations()
            .raster_rects_in_range(decoration_scene_start..decoration_scene_end);
        let scale_factor = window.scale_factor();
        let decoration_range = decoration_scene_start..decoration_scene_end;
        let scroll_update = {
            let mut state = self.0.borrow_mut();
            let previous = state.last_painted_scroll.take();
            let retention_enabled = state.retention.enabled;
            let update = previous.and_then(|previous| {
                if previous_scene_start != Some(previous.scene_start)
                    || !retention_enabled
                    || previous.window_id != window.window_handle().window_id()
                    || previous.draw_count + 1 != window.draw_count
                    || previous.bounds != bounds
                    || previous.scale_factor != scale_factor
                {
                    return None;
                }
                let dy_f = (previous.scroll_top.0 - scroll_top.0) * scale_factor;
                if dy_f == 0. {
                    if !untransformed || !previous.untransformed {
                        return None;
                    }
                    let mut old_rows = previous.painted_rows;
                    let mut old = vec![previous.decoration_range];
                    let mut new = vec![decoration_range.clone()];
                    let mut replayed_animations = Vec::new();
                    for (item, replay) in prepaint.layout.item_layouts.iter().zip(&pure_replays) {
                        let current = current_painted_rows.get(&item.index)?;
                        if let Some(previous) = old_rows.remove(&item.index) {
                            if *replay
                                && previous.bounds == current.bounds
                                && previous.animated == current.animated
                            {
                                if current.animated {
                                    replayed_animations.push(current.paint.clone());
                                }
                                continue;
                            }
                            old.push(previous.paint);
                        }
                        new.push(current.paint.clone());
                    }
                    old.extend(old_rows.into_values().map(|row| row.paint));
                    return Some(ListPaintUpdate::Stationary {
                        old,
                        new,
                        replayed_animations,
                    });
                }
                if (dy_f - dy_f.round()).abs() >= 0.01 {
                    return None;
                }
                let dy = dy_f.round() as i32;
                let viewport = bounds
                    .intersect(&window.content_mask().bounds)
                    .scale(scale_factor);
                let viewport_size = (
                    (window.viewport_size.width.0 * scale_factor).round().max(0.) as u32,
                    (window.viewport_size.height.0 * scale_factor).round().max(0.) as u32,
                );
                let (scroll_rect, mut dirty_rects) =
                    crate::scene::compute_vertical_scroll_geometry(viewport, dy, viewport_size)?;
                let mut commit_dirty_rects = SmallVec::<[Bounds<ScaledPixels>; 4]>::new();
                let scroll_delta = point(ScaledPixels(0.), ScaledPixels(dy as f32));
                let mut matched_previous = collections::FxHashSet::default();

                for (item, &is_pure_replay) in
                    prepaint.layout.item_layouts.iter().zip(pure_replays.iter())
                {
                    let row_bounds = Bounds::new(item.origin, item.size);
                    let matched = is_pure_replay
                        && previous
                            .painted_rows
                            .get(&item.index)
                            .is_some_and(|old| {
                                old.bounds.size == item.size
                                    && old.bounds.origin.x == item.origin.x
                                    && ((item.origin.y.0 - old.bounds.origin.y.0) * scale_factor
                                        - dy as f32)
                                        .abs()
                                        < 0.01
                            });
                    if matched {
                        matched_previous.insert(item.index);
                        continue;
                    }
                    let visible = row_bounds.scale(scale_factor).intersect(&viewport);
                    // A rebuilt row can paint outside its layout bounds. Only copy pixels
                    // shared by both frames when those rows were replayed unchanged.
                    if visible.intersects(&scroll_rect) {
                        return None;
                    }
                    if !visible.is_empty() {
                        crate::scene::push_coalesced_rect(&mut dirty_rects, visible);
                        crate::scene::push_coalesced_rect(&mut commit_dirty_rects, visible);
                    }
                }

                for (&old_ix, old) in &previous.painted_rows {
                    if matched_previous.contains(&old_ix) {
                        continue;
                    }
                    let mut shifted = old.bounds.scale(scale_factor);
                    shifted.origin += scroll_delta;
                    if shifted.intersects(&scroll_rect) {
                        return None;
                    }
                }

                for &old_decor in &previous.decoration_rects {
                    crate::scene::push_coalesced_rect(&mut dirty_rects, old_decor);
                    crate::scene::push_coalesced_rect(&mut commit_dirty_rects, old_decor);
                    let mut ghost = old_decor.intersect(&viewport);
                    if !ghost.is_empty() {
                        ghost.origin += scroll_delta;
                        crate::scene::push_coalesced_rect(
                            &mut dirty_rects,
                            ghost.intersect(&scroll_rect),
                        );
                    }
                }
                for &new_decor in &new_decoration_rects {
                    crate::scene::push_coalesced_rect(&mut dirty_rects, new_decor);
                    crate::scene::push_coalesced_rect(&mut commit_dirty_rects, new_decor);
                }

                Some(ListPaintUpdate::Scroll(ListScrollUpdate {
                    viewport,
                    scroll_rect,
                    dy,
                    dirty_rects,
                    commit_dirty_rects,
                }))
            });
            state.last_painted_scroll = Some(LastPaintedScroll {
                window_id: window.window_handle().window_id(),
                scene_start,
                draw_count: window.draw_count,
                bounds,
                scale_factor,
                scroll_top,
                painted_rows: current_painted_rows,
                untransformed,
                decoration_range,
                decoration_rects: new_decoration_rects,
            });
            update
        };
        if config.retain_rows {
            window.register_retained_list(bounds, self.clone(), stale);
        }
        scroll_update
    }
}

fn content_insets(style: &Style, size: Size<Pixels>, rem_size: Pixels) -> Edges<Pixels> {
    let padding = style.padding.to_pixels(size.into(), rem_size);
    let border = style.border_widths.to_pixels(rem_size);

    padding + border
}

impl Styled for List {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.config.style
    }
}

impl sum_tree::Item for ListItem {
    type Summary = ListItemSummary;

    fn summary(&self, _: ()) -> Self::Summary {
        match self {
            ListItem::Unmeasured {
                size_hint,
                focus_handle,
            } => ListItemSummary {
                count: 1,
                rendered_count: 0,
                unrendered_count: 1,
                height: if let Some(size) = size_hint {
                    size.height
                } else {
                    px(0.)
                },
                has_focus_handles: focus_handle.is_some(),
                has_unknown_height: size_hint.is_none(),
            },
            ListItem::Measured {
                size, focus_handle, ..
            } => ListItemSummary {
                count: 1,
                rendered_count: 1,
                unrendered_count: 0,
                height: size.height,
                has_focus_handles: focus_handle.is_some(),
                has_unknown_height: false,
            },
        }
    }
}

impl sum_tree::ContextLessSummary for ListItemSummary {
    fn zero() -> Self {
        Default::default()
    }

    fn add_summary(&mut self, summary: &Self) {
        self.count += summary.count;
        self.rendered_count += summary.rendered_count;
        self.unrendered_count += summary.unrendered_count;
        self.height += summary.height;
        self.has_focus_handles |= summary.has_focus_handles;
        self.has_unknown_height |= summary.has_unknown_height;
    }
}

impl<'a> sum_tree::Dimension<'a, ListItemSummary> for Count {
    fn zero(_cx: ()) -> Self {
        Default::default()
    }

    fn add_summary(&mut self, summary: &'a ListItemSummary, _: ()) {
        self.0 += summary.count;
    }
}

impl<'a> sum_tree::Dimension<'a, ListItemSummary> for Height {
    fn zero(_cx: ()) -> Self {
        Default::default()
    }

    fn add_summary(&mut self, summary: &'a ListItemSummary, _: ()) {
        self.0 += summary.height;
    }
}

impl sum_tree::SeekTarget<'_, ListItemSummary, ListItemSummary> for Count {
    fn cmp(&self, other: &ListItemSummary, _: ()) -> std::cmp::Ordering {
        Ord::cmp(&self.0, &other.count)
    }
}

impl sum_tree::SeekTarget<'_, ListItemSummary, ListItemSummary> for Height {
    fn cmp(&self, other: &ListItemSummary, _: ()) -> std::cmp::Ordering {
        Ord::cmp(&self.0, &other.height)
    }
}

#[cfg(test)]
mod test {

    use gpui::{ScrollDelta, ScrollEvent};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use crate::{
        self as gpui, AnyElement, AppContext, Bounds, Context, Element, FollowMode,
        InteractiveElement, IntoElement, ListOffset, ListSizingBehavior, ListState, ParentElement,
        Pixels, Render, Styled, TestAppContext, VisualTestContext, Window, canvas, div, list,
        point, px, size,
    };

    #[gpui::test]
    fn test_autoscroll_above_item_top_renders_items_above(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(5, crate::ListAlignment::Top, px(10.));
        state.scroll_to(gpui::ListOffset {
            item_ix: 2,
            offset_in_item: px(0.),
        });

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |ix, _, _| {
                    if ix == 2 {
                        // Request an autoscroll whose top sits 30px above item 2's
                        // own top, mimicking a scroll-margin overshoot.
                        canvas(
                            |bounds, window, _| {
                                window.request_autoscroll(Bounds::from_corners(
                                    point(bounds.left(), bounds.top() - px(30.)),
                                    point(bounds.right(), bounds.top() + px(5.)),
                                ));
                            },
                            |_, _, _, _| {},
                        )
                        .h(px(20.))
                        .w_full()
                        .into_any()
                    } else {
                        div().h(px(20.)).w_full().into_any()
                    }
                })
                .w_full()
                .h_full()
            }
        }

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(60.)), |_, cx| {
            cx.new(|_| TestView(state.clone())).into_any_element()
        });

        // 30px above item 2's top, with 20px items, lands 10px into item 0.
        let scroll_top = state.logical_scroll_top();
        assert!(
            scroll_top.offset_in_item >= px(0.),
            "offset_in_item 不能为负数(会在上方留下空白),得到 {:?}",
            scroll_top.offset_in_item,
        );
        assert_eq!(scroll_top.item_ix, 0);
        assert_eq!(scroll_top.offset_in_item, px(10.));
    }

    #[gpui::test]
    fn test_reset_after_paint_before_scroll(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(5, crate::ListAlignment::Top, px(10.));

        // Ensure that the list is scrolled to the top
        state.scroll_to(gpui::ListOffset {
            item_ix: 0,
            offset_in_item: px(0.0),
        });

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(10.)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        // Paint
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(20.)), |_, cx| {
            cx.new(|_| TestView(state.clone())).into_any_element()
        });

        // Reset
        state.reset(5);

        // And then receive a scroll event _before_ the next paint
        cx.simulate_event(ScrollEvent {
            position: point(px(1.), px(1.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(-500.))),
            ..Default::default()
        });

        // Scroll position should stay at the top of the list
        assert_eq!(state.logical_scroll_top().item_ix, 0);
        assert_eq!(state.logical_scroll_top().offset_in_item, px(0.));
    }

    #[gpui::test]
    fn test_scroll_by_positive_and_negative_distance(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(5, crate::ListAlignment::Top, px(10.));

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(20.)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        // Paint
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, cx| {
            cx.new(|_| TestView(state.clone())).into_any_element()
        });

        // Test positive distance: start at item 1, move down 30px
        state.scroll_by(px(30.));

        // Should move to item 2
        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 1);
        assert_eq!(offset.offset_in_item, px(10.));

        // Test negative distance: start at item 2, move up 30px
        state.scroll_by(px(-30.));

        // Should move back to item 1
        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 0);
        assert_eq!(offset.offset_in_item, px(0.));

        // Test zero distance
        state.scroll_by(px(0.));
        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 0);
        assert_eq!(offset.offset_in_item, px(0.));
    }

    #[gpui::test]
    fn test_child_scroll_handler_can_stop_list_scroll(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(5, crate::ListAlignment::Top, px(10.));
        let child_saw_event = Rc::new(Cell::new(false));

        struct TestView {
            state: ListState,
            child_saw_event: Rc<Cell<bool>>,
        }
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let child_saw_event = self.child_saw_event.clone();
                list(self.state.clone(), move |_, _, _| {
                    let child_saw_event = child_saw_event.clone();
                    div()
                        .h(px(20.))
                        .w_full()
                        .on_scroll(move |_, _, cx| {
                            child_saw_event.set(true);
                            cx.stop_propagation();
                        })
                        .into_any()
                })
                .w_full()
                .h_full()
            }
        }

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, cx| {
            cx.new(|_| TestView {
                state: state.clone(),
                child_saw_event: child_saw_event.clone(),
            })
            .into_any_element()
        });

        cx.simulate_event(ScrollEvent {
            position: point(px(50.), px(10.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(-30.))),
            ..Default::default()
        });

        assert!(
            child_saw_event.get(),
            "子视图的滚轮处理器应该运行"
        );
        // The child stopped propagation, so the list must not have scrolled.
        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 0);
        assert_eq!(offset.offset_in_item, px(0.));
    }

    #[gpui::test]
    fn test_item_viewport_queries_return_none_before_layout(_cx: &mut TestAppContext) {
        let state = ListState::new(5, crate::ListAlignment::Top, px(10.)).measure_all();

        assert_eq!(state.item_is_above_viewport(0), None);
        assert_eq!(state.item_is_below_viewport(0), None);
    }

    #[gpui::test]
    fn test_item_viewport_queries_before_logical_scroll_top(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(5, crate::ListAlignment::Top, px(10.)).measure_all();

        state.scroll_to(gpui::ListOffset {
            item_ix: 2,
            offset_in_item: px(0.),
        });
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(20.)), |_, cx| {
            cx.new(|_| TestListView(state.clone())).into_any_element()
        });

        assert_eq!(state.item_is_above_viewport(1), Some(true));
        assert_eq!(state.item_is_below_viewport(1), Some(false));
    }

    #[gpui::test]
    fn test_item_viewport_queries_measured_item_inside_viewport(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(5, crate::ListAlignment::Top, px(10.)).measure_all();

        state.scroll_to(gpui::ListOffset {
            item_ix: 2,
            offset_in_item: px(0.),
        });
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(20.)), |_, cx| {
            cx.new(|_| TestListView(state.clone())).into_any_element()
        });

        assert_eq!(state.item_is_above_viewport(2), Some(false));
        assert_eq!(state.item_is_below_viewport(2), Some(false));
    }

    #[gpui::test]
    fn test_item_viewport_queries_measured_item_above_viewport(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(5, crate::ListAlignment::Top, px(10.)).measure_all();

        state.scroll_to(gpui::ListOffset {
            item_ix: 2,
            offset_in_item: px(20.),
        });
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(20.)), |_, cx| {
            cx.new(|_| TestListView(state.clone())).into_any_element()
        });

        assert_eq!(state.item_is_above_viewport(2), Some(true));
        assert_eq!(state.item_is_below_viewport(2), Some(false));
    }

    #[gpui::test]
    fn test_item_viewport_queries_measured_item_below_viewport(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(5, crate::ListAlignment::Top, px(10.)).measure_all();

        state.scroll_to(gpui::ListOffset {
            item_ix: 2,
            offset_in_item: px(0.),
        });
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(20.)), |_, cx| {
            cx.new(|_| TestListView(state.clone())).into_any_element()
        });

        assert_eq!(state.item_is_above_viewport(3), Some(false));
        assert_eq!(state.item_is_below_viewport(3), Some(true));
    }

    #[gpui::test]
    fn test_item_viewport_queries_remain_stable_with_zero_height_viewport(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(5, crate::ListAlignment::Top, px(10.)).measure_all();

        state.scroll_to(gpui::ListOffset {
            item_ix: 2,
            offset_in_item: px(0.),
        });
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(20.)), |_, cx| {
            cx.new(|_| TestListView(state.clone())).into_any_element()
        });

        assert_eq!(state.item_is_above_viewport(3), Some(false));
        assert_eq!(state.item_is_below_viewport(3), Some(true));

        // Squeeze the list to zero height, e.g. because a sibling element
        // (sized based on the queries above) consumed all the space. The
        // answers must remain definitive rather than becoming `None`,
        // otherwise the sibling's size can oscillate between frames.
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(0.)), |_, cx| {
            cx.new(|_| TestListView(state.clone())).into_any_element()
        });

        assert_eq!(state.item_is_above_viewport(1), Some(true));
        assert_eq!(state.item_is_below_viewport(1), Some(false));
        assert_eq!(state.item_is_above_viewport(3), Some(false));
        assert_eq!(state.item_is_below_viewport(3), Some(true));
    }

    #[gpui::test]
    fn test_item_viewport_queries_after_scroll_to_end_before_layout(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(5, crate::ListAlignment::Top, px(10.)).measure_all();

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(20.)), |_, cx| {
            cx.new(|_| TestListView(state.clone())).into_any_element()
        });

        state.scroll_to_end();

        assert_eq!(state.logical_scroll_top().item_ix, state.item_count());
        assert_eq!(state.item_is_above_viewport(0), Some(true));
        assert_eq!(state.item_is_below_viewport(0), Some(false));
    }

    #[gpui::test]
    fn test_measure_all_after_width_change(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(10, crate::ListAlignment::Top, px(0.)).measure_all();

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(50.)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let view = cx.update(|_, cx| cx.new(|_| TestView(state.clone())));

        // First draw at width 100: all 10 items measured (total 500px).
        // Viewport is 200px, so max scroll offset should be 300px.
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        assert_eq!(state.max_offset_for_scrollbar().y, px(300.));

        // Second draw at a different width: items get invalidated.
        // Without the fix, max_offset would drop because unmeasured items
        // contribute 0 height.
        cx.draw(point(px(0.), px(0.)), size(px(200.), px(200.)), |_, _| {
            view.into_any_element()
        });
        assert_eq!(state.max_offset_for_scrollbar().y, px(300.));
    }

    #[gpui::test]
    fn test_remeasure(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        // Create a list with 10 items, each 100px tall. We'll keep a reference
        // to the item height so we can later change the height and assert how
        // `ListState` handles it.
        let item_height = Rc::new(Cell::new(100usize));
        let state = ListState::new(10, crate::ListAlignment::Top, px(10.));

        struct TestView {
            state: ListState,
            item_height: Rc<Cell<usize>>,
        }

        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let height = self.item_height.get();
                list(self.state.clone(), move |_, _, _| {
                    div().h(px(height as f32)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let state_clone = state.clone();
        let item_height_clone = item_height.clone();
        let view = cx.update(|_, cx| {
            cx.new(|_| TestView {
                state: state_clone,
                item_height: item_height_clone,
            })
        });

        // Simulate scrolling 40px inside the element with index 2. Since the
        // original item height is 100px, this equates to 40% inside the item.
        state.scroll_to(gpui::ListOffset {
            item_ix: 2,
            offset_in_item: px(40.),
        });

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });

        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 2);
        assert_eq!(offset.offset_in_item, px(40.));

        // Update the `item_height` to be 50px instead of 100px so we can assert
        // that the scroll position is proportionally preserved, that is,
        // instead of 40px from the top of item 2, it should be 20px, since the
        // item's height has been halved.
        item_height.set(50);
        state.remeasure();

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.into_any_element()
        });

        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 2);
        assert_eq!(offset.offset_in_item, px(20.));
    }

    #[gpui::test]
    fn test_remeasure_item_preserves_scroll_offset(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let item_height = Rc::new(Cell::new(100usize));
        let state = ListState::new(20, crate::ListAlignment::Top, px(10.));

        struct TestView {
            state: ListState,
            item_height: Rc<Cell<usize>>,
        }

        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let height = self.item_height.get();
                list(self.state.clone(), move |index, _, _| {
                    let height = if index == 5 { height } else { 100 };
                    div().h(px(height as f32)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let state_clone = state.clone();
        let item_height_clone = item_height.clone();
        let view = cx.update(|_, cx| {
            cx.new(|_| TestView {
                state: state_clone,
                item_height: item_height_clone,
            })
        });

        state.scroll_to(gpui::ListOffset {
            item_ix: 5,
            offset_in_item: px(40.),
        });

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });

        item_height.set(200);
        state.remeasure_items(5..6);

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.into_any_element()
        });

        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 5);
        assert_eq!(offset.offset_in_item, px(40.));
    }

    #[gpui::test]
    fn test_provisional_item_heights_keep_scroll_anchor(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let state = ListState::new(20, crate::ListAlignment::Top, px(100.));
        let painted = Rc::new(RefCell::new(Vec::new()));
        let first_rendered = Rc::new(Cell::new(None::<usize>));
        let ready = item_readiness(&state, false);
        state.set_follow_mode(FollowMode::Tail);
        state.scroll_to(list_offset(10, 40.));

        for (height, measurement_ready) in [(0., false), (100., false), (100., true)] {
            ready.set(measurement_ready);
            painted.borrow_mut().clear();
            first_rendered.set(None);
            draw_list(
                &state,
                200.,
                {
                    let painted = painted.clone();
                    let first_rendered = first_rendered.clone();
                    move |index| {
                        first_rendered.set(Some(first_rendered.get().unwrap_or(index).min(index)));
                        painted_item(index, height, &painted)
                    }
                },
                cx,
            );
            assert_eq!(state.logical_scroll_top(), list_offset(10, 40.));
            assert!(!state.is_following_tail());
            assert_eq!(
                first_rendered.get(),
                Some(if measurement_ready { 9 } else { 10 })
            );
            if height > 0. {
                assert_eq!(
                    painted.borrow().as_slice(),
                    &[
                        (10, px(-40.), px(60.)),
                        (11, px(60.), px(160.)),
                        (12, px(160.), px(260.)),
                    ]
                );
            }
        }
    }

    #[gpui::test]
    fn test_unready_measurements_preserve_pending_fraction(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        for (provisional_height, destination, final_height, expected_offset) in [
            (Some(200.), None, 200., 100.),
            (None, Some(40.), 200., 80.),
            (Some(200.), Some(50.), 200., 50.),
            (Some(0.), Some(40.), 20., 20.),
            (Some(10.), Some(40.), 100., 40.),
            (Some(200.), Some(50.), 300., 50.),
        ] {
            let state = ListState::new(10, crate::ListAlignment::Top, px(0.));
            let painted = Rc::new(RefCell::new(Vec::new()));
            let draw = |height, cx: &mut VisualTestContext| {
                painted.borrow_mut().clear();
                let painted = painted.clone();
                draw_list(
                    &state,
                    200.,
                    move |index| {
                        painted_item(index, if index == 5 { height } else { 100. }, &painted)
                    },
                    cx,
                );
            };
            let ready = item_readiness(&state, true);
            state.scroll_to(list_offset(5, 50.));
            draw(100., cx);
            ready.set(false);
            state.remeasure();
            if let Some(height) = provisional_height {
                for height in [0., height, height] {
                    draw(height, cx);
                    assert_eq!(state.logical_scroll_top(), list_offset(5, 50.));
                }
            }
            if let Some(offset) = destination {
                state.scroll_to(list_offset(5, offset));
            }
            ready.set(true);
            for _ in 0..2 {
                draw(final_height, cx);
                assert_eq!(state.logical_scroll_top(), list_offset(5, expected_offset));
                assert_eq!(
                    painted.borrow().first().copied(),
                    Some((5, px(-expected_offset), px(final_height - expected_offset)))
                );
            }
        }
    }

    #[gpui::test]
    fn test_navigation_cancels_provisional_and_paints_destination(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        for measured in [false, true] {
            let navigations: [(&str, fn(&ListState), usize, f32); 7] = [
                (
                    "scroll_to",
                    |state| state.scroll_to(list_offset(12, 0.)),
                    12,
                    0.,
                ),
                ("end", ListState::scroll_to_end, 19, 150.),
                ("down", |state| state.scroll_by(px(5000.)), 19, 150.),
                (
                    "up",
                    |state| state.scroll_by(px(-5000.)),
                    if measured { 0 } else { 6 },
                    0.,
                ),
                (
                    "reveal_below",
                    |state| state.scroll_to_reveal_item(10),
                    10,
                    150.,
                ),
                (
                    "reveal_above",
                    |state| state.scroll_to_reveal_item(0),
                    0,
                    0.,
                ),
                (
                    "follow_tail",
                    |state| state.set_follow_mode(FollowMode::Tail),
                    19,
                    150.,
                ),
            ];
            for (name, navigate, destination, top) in navigations {
                let state = ListState::new(20, crate::ListAlignment::Top, px(0.));
                let state = if measured { state.measure_all() } else { state };
                let painted = Rc::new(RefCell::new(Vec::new()));
                let draw = |cx: &mut VisualTestContext| {
                    painted.borrow_mut().clear();
                    let painted = painted.clone();
                    draw_list(
                        &state,
                        200.,
                        move |index| {
                            painted_item(index, if index == 5 { 0. } else { 50. }, &painted)
                        },
                        cx,
                    );
                };
                state.set_item_measurement_readiness(|index, _| index != 5);
                state.scroll_to(list_offset(5, 20.));
                state.remeasure_items(5..6);
                draw(cx);
                assert!(state.0.borrow().is_provisional(), "{name}");
                navigate(&state);
                assert!(!state.0.borrow().is_provisional(), "{name}");
                draw(cx);
                assert!(!state.0.borrow().is_provisional(), "{name}");
                assert_eq!(
                    painted
                        .borrow()
                        .iter()
                        .find(|(index, _, _)| *index == destination)
                        .copied(),
                    Some((destination, px(top), px(top + 50.))),
                    "{name}, measured={measured}",
                );
            }
        }

        let navigations: [(&str, fn(&ListState)); 6] = [
            ("end_sentinel", |state| state.scroll_to(list_offset(3, 0.))),
            ("scroll_to_end", ListState::scroll_to_end),
            ("follow_tail", |state| {
                state.set_follow_mode(FollowMode::Tail)
            }),
            ("horizontal", ListState::scroll_to_end),
            ("pause_tail", |state| {
                state.set_follow_mode(FollowMode::Tail)
            }),
            ("disable_tail", |state| {
                state.set_follow_mode(FollowMode::Tail)
            }),
        ];
        for (name, navigate) in navigations {
            let state = ListState::new(3, crate::ListAlignment::Top, px(0.)).measure_all();
            let ready = item_readiness(&state, false);
            let painted = Rc::new(RefCell::new(Vec::new()));
            let draw = |height, cx: &mut VisualTestContext| {
                painted.borrow_mut().clear();
                let painted = painted.clone();
                draw_list(
                    &state,
                    200.,
                    move |index| painted_item(index, height, &painted),
                    cx,
                );
            };
            navigate(&state);
            for (height, measurement_ready, expected) in [
                (
                    100.,
                    false,
                    [(1, px(0.), px(100.)), (2, px(100.), px(200.))],
                ),
                (
                    150.,
                    true,
                    [(1, px(-100.), px(50.)), (2, px(50.), px(200.))],
                ),
            ] {
                if measurement_ready {
                    match name {
                        "horizontal" => cx.simulate_event(ScrollEvent {
                            position: point(px(50.), px(100.)),
                            delta: ScrollDelta::Pixels(point(px(20.), px(0.))),
                            ..ScrollEvent::default()
                        }),
                        "pause_tail" => state.pause_following_tail(),
                        "disable_tail" => state.set_follow_mode(FollowMode::Normal),
                        _ => {}
                    }
                }
                ready.set(measurement_ready);
                draw(height, cx);
                if !measurement_ready {
                    assert_eq!(
                        state.scroll_px_offset_for_scrollbar().y,
                        px(-100.),
                        "{name}"
                    );
                    assert_eq!(state.logical_scroll_top(), list_offset(1, 0.), "{name}");
                    assert_eq!(state.item_is_above_viewport(2), None, "{name}");
                }
                let paused = name == "pause_tail" || name == "disable_tail";
                let expected = if measurement_ready && paused {
                    [(1, px(0.), px(150.)), (2, px(150.), px(300.))]
                } else {
                    expected
                };
                assert_eq!(
                    state.is_following_tail(),
                    name == "follow_tail" || (paused && !measurement_ready),
                    "{name}"
                );
                assert_eq!(painted.borrow().as_slice(), &expected, "{name}");
            }
            ready.set(false);
            navigate(&state);
            draw(150., cx);
            state.scroll_by(px(-20.));
            draw(150., cx);
            assert_eq!(state.logical_scroll_top(), list_offset(1, 80.), "{name}");
            assert!(!state.is_following_tail(), "{name}");
            assert_eq!(
                painted.borrow().as_slice(),
                &[(1, px(-80.), px(70.)), (2, px(70.), px(220.)),],
                "{name}"
            );
        }
    }

    #[gpui::test]
    fn test_unready_overdraw_and_backfill_preserve_scroll_anchor(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        for (overdraw, anchor, unready_item) in
            [(100., list_offset(0, 0.), 2), (0., list_offset(2, 40.), 1)]
        {
            let state = ListState::new(3, crate::ListAlignment::Top, px(overdraw));
            let ready = Rc::new(Cell::new(false));
            state.set_item_measurement_readiness({
                let ready = ready.clone();
                move |index, _| index != unready_item || ready.get()
            });
            let painted = Rc::new(RefCell::new(Vec::new()));
            let draw = |height, cx: &mut VisualTestContext| {
                painted.borrow_mut().clear();
                let painted = painted.clone();
                draw_list(
                    &state,
                    200.,
                    move |index| {
                        let height = if index == unready_item { height } else { 100. };
                        painted_item(index, height, &painted)
                    },
                    cx,
                );
            };
            state.set_follow_mode(FollowMode::Tail);
            state.scroll_to(anchor);
            draw(0., cx);
            assert_eq!(state.logical_scroll_top(), anchor);
            assert!(!state.is_following_tail());
            assert_eq!(
                *painted.borrow(),
                if unready_item == 2 {
                    vec![(0, px(0.), px(100.)), (1, px(100.), px(200.))]
                } else {
                    vec![(2, px(-40.), px(60.))]
                }
            );
            ready.set(true);
            draw(500., cx);
            if unready_item == 2 {
                assert_eq!(state.logical_scroll_top(), anchor);
                assert!(!state.is_following_tail());
                assert_eq!(state.max_offset_for_scrollbar().y, px(500.));
                assert_eq!(
                    painted.borrow().as_slice(),
                    &[(0, px(0.), px(100.)), (1, px(100.), px(200.))]
                );
            } else {
                assert_eq!(state.logical_scroll_top(), list_offset(1, 400.));
                assert!(state.is_following_tail());
                assert_eq!(
                    painted.borrow().as_slice(),
                    &[(1, px(-400.), px(100.)), (2, px(100.), px(200.))]
                );
            }
        }
    }

    #[gpui::test]
    fn test_unready_overdraw_stops_at_first_pending_item(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        for anchor in [0, 10] {
            let state = ListState::new(13, crate::ListAlignment::Top, px(100.));
            let ready = Rc::new(Cell::new(false));
            let initially_ready = move |index| {
                if anchor == 0 { index < 2 } else { index >= 10 }
            };
            state.set_item_measurement_readiness({
                let ready = ready.clone();
                move |index, _| initially_ready(index) || ready.get()
            });
            state.scroll_to(list_offset(anchor, 0.));
            let rendered = Rc::new(RefCell::new(Vec::new()));
            let painted = Rc::new(RefCell::new(Vec::new()));
            let expected_frames = if anchor == 0 {
                [vec![0, 1, 2], vec![0, 1, 2], vec![0, 1, 2], vec![0, 1]]
            } else {
                [
                    vec![10, 11, 12, 9],
                    vec![10, 11, 9],
                    vec![10, 11, 9],
                    vec![10, 11],
                ]
            };
            for (frame, expected_rendered) in expected_frames.into_iter().enumerate() {
                let measurement_ready = frame >= 2;
                ready.set(measurement_ready);
                rendered.borrow_mut().clear();
                painted.borrow_mut().clear();
                draw_list(
                    &state,
                    200.,
                    {
                        let rendered = rendered.clone();
                        let painted = painted.clone();
                        move |index| {
                            rendered.borrow_mut().push(index);
                            let height = if initially_ready(index) || measurement_ready {
                                100.
                            } else {
                                0.
                            };
                            painted_item(index, height, &painted)
                        }
                    },
                    cx,
                );
                assert_eq!(*rendered.borrow(), expected_rendered);
                assert_eq!(state.item_count(), 13);
                assert_eq!(state.logical_scroll_top(), list_offset(anchor, 0.));
                assert_eq!(
                    painted.borrow().as_slice(),
                    &[(anchor, px(0.), px(100.)), (anchor + 1, px(100.), px(200.))]
                );
            }
        }
    }

    #[gpui::test]
    fn test_scrollbar_and_reset_do_not_resurrect_provisional(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let state = ListState::new(20, crate::ListAlignment::Top, px(0.));
        let painted = Rc::new(RefCell::new(Vec::new()));
        let draw = |cx: &mut VisualTestContext| {
            painted.borrow_mut().clear();
            let painted = painted.clone();
            draw_list(
                &state,
                200.,
                move |index| painted_item(index, if index == 5 { 0. } else { 50. }, &painted),
                cx,
            );
        };
        state.set_item_measurement_readiness(|index, _| index != 5);
        assert!(!state.0.borrow().is_provisional());
        state.set_follow_mode(FollowMode::Tail);
        for intervening_frame in [false, true] {
            state.scroll_to(list_offset(5, 20.));
            state.remeasure_items(5..6);
            draw(cx);
            state.scrollbar_drag_started();
            if intervening_frame {
                draw(cx);
                assert!(state.0.borrow().is_provisional());
            }
            state.set_offset_from_scrollbar(point(px(0.), px(-10_000.)));
            assert!(!state.0.borrow().is_provisional());
            state.scrollbar_drag_ended();
            assert!(!state.is_scrollbar_dragging());
            draw(cx);
            assert_eq!(
                painted.borrow().last().copied(),
                Some((19, px(150.), px(200.)))
            );
            assert!(!state.0.borrow().is_provisional());
            state.scroll_to(list_offset(5, 20.));
            assert!(!state.0.borrow().is_provisional());
            draw(cx);
            assert!(state.0.borrow().is_provisional());
            assert_eq!(state.logical_scroll_top(), list_offset(5, 20.));
        }
        state.remeasure_items(5..6);
        state.reset(20);
        assert!(!state.0.borrow().is_provisional());
        draw(cx);
        assert!(!state.0.borrow().is_provisional());
        assert_eq!(state.logical_scroll_top(), ListOffset::default());
        assert_eq!(
            painted.borrow().first().copied(),
            Some((0, px(0.), px(50.)))
        );
    }

    #[gpui::test]
    fn test_splice_preserves_only_surviving_scroll_offsets(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let painted = Rc::new(RefCell::new(Vec::new()));
        let draw = |state: &ListState, height, cx: &mut VisualTestContext| {
            painted.borrow_mut().clear();
            let painted = painted.clone();
            draw_list(
                state,
                200.,
                move |index| painted_item(index, height, &painted),
                cx,
            );
        };
        for (provisional, replacement_count) in [(true, 0), (false, 1)] {
            let state = ListState::new(20, crate::ListAlignment::Top, px(0.));
            let ready = item_readiness(&state, !provisional);
            state.scroll_to(list_offset(8, 50.));
            state.remeasure_items(8..9);
            if provisional {
                draw(&state, 100., cx);
            }
            state.splice(8..9, replacement_count);
            assert!(!state.0.borrow().is_provisional());
            ready.set(true);
            draw(&state, 100., cx);
            assert_eq!(state.logical_scroll_top(), list_offset(8, 0.));
            assert_eq!(
                painted.borrow().first().copied(),
                Some((8, px(0.), px(100.)))
            );
        }
        let state = ListState::new(20, crate::ListAlignment::Top, px(0.)).measure_all();
        state.scroll_to(list_offset(8, 50.));
        draw(&state, 100., cx);
        state.remeasure();
        state.splice(0..2, 0);
        draw(&state, 80., cx);
        assert_eq!(state.logical_scroll_top(), list_offset(6, 40.));
        assert_eq!(
            painted.borrow().first().copied(),
            Some((6, px(-40.), px(40.)))
        );
        let ready = item_readiness(&state, false);
        state.remeasure_items(6..7);
        state.splice(8..10, 3);
        draw(&state, 100., cx);
        assert!(state.0.borrow().is_provisional());
        assert_eq!(state.logical_scroll_top(), list_offset(6, 40.));
        state.splice(0..0, 2);
        assert!(!state.0.borrow().is_provisional());
        draw(&state, 100., cx);
        assert!(state.0.borrow().is_provisional());
        assert_eq!(state.logical_scroll_top(), list_offset(8, 40.));
        ready.set(true);
        draw(&state, 100., cx);
        assert_eq!(state.logical_scroll_top(), list_offset(8, 40.));
        assert_eq!(
            painted.borrow().first().copied(),
            Some((8, px(-40.), px(60.)))
        );
    }

    #[gpui::test]
    fn test_child_autoscroll_overrides_pending_and_release_fills_viewport(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        for (count, child, request, expected, released) in [
            (10, 2, 40.0..45.0, list_offset(2, 40.), list_offset(2, 40.)),
            (3, 2, 40.0..45.0, list_offset(2, 40.), list_offset(1, 0.)),
            (10, 4, 80.0..90.0, list_offset(2, 90.), list_offset(2, 90.)),
            (10, 2, -130.0..5.0, list_offset(0, 70.), list_offset(0, 70.)),
            (10, 2, -250.0..5.0, list_offset(0, 0.), list_offset(0, 0.)),
        ] {
            let state = ListState::new(count, crate::ListAlignment::Top, px(0.));
            let requested = Rc::new(Cell::new(false));
            let painted = Rc::new(RefCell::new(Vec::new()));
            let draw = |cx: &mut VisualTestContext| {
                painted.borrow_mut().clear();
                let painted = painted.clone();
                let requested = requested.clone();
                let request = request.clone();
                draw_list(
                    &state,
                    200.,
                    move |index| {
                        let painted = painted.clone();
                        let requested = requested.clone();
                        let request = request.clone();
                        canvas(
                            move |bounds, window, _| {
                                if index == child && !requested.replace(true) {
                                    window.request_autoscroll(Bounds::from_corners(
                                        point(bounds.left(), bounds.top() + px(request.start)),
                                        point(bounds.right(), bounds.top() + px(request.end)),
                                    ));
                                }
                            },
                            move |bounds, _, _, _| {
                                painted
                                    .borrow_mut()
                                    .push((index, bounds.top(), bounds.bottom()));
                            },
                        )
                        .h(px(100.))
                        .w_full()
                        .into_any()
                    },
                    cx,
                );
            };
            let ready = item_readiness(&state, false);
            state.scroll_to(list_offset(2, 50.));
            state.remeasure_items(2..3);
            for _ in 0..2 {
                draw(cx);
                assert!(requested.get());
                assert!(state.0.borrow().is_provisional());
                assert_eq!(state.logical_scroll_top(), expected);
                assert_eq!(
                    painted.borrow().first().copied(),
                    Some((
                        expected.item_ix,
                        -expected.offset_in_item,
                        px(100.) - expected.offset_in_item,
                    ))
                );
            }
            ready.set(true);
            draw(cx);
            assert!(!state.0.borrow().is_provisional());
            assert_eq!(state.logical_scroll_top(), released);
            let visible_count = if released.offset_in_item == px(0.) {
                2
            } else {
                3
            };
            assert_eq!(
                painted.borrow().as_slice(),
                (0..visible_count)
                    .map(|index| {
                        let top = px(index as f32 * 100.) - released.offset_in_item;
                        (released.item_ix + index, top, top + px(100.))
                    })
                    .collect::<Vec<_>>()
                    .as_slice()
            );
        }
    }

    #[gpui::test]
    fn test_remeasure_then_scroll_does_not_revert_scroll_position(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(20, crate::ListAlignment::Top, px(10.));

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(100.)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let view = {
            let state = state.clone();
            cx.update(|_, cx| cx.new(|_| TestView(state)))
        };

        state.scroll_to(gpui::ListOffset {
            item_ix: 5,
            offset_in_item: px(40.),
        });

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });

        state.remeasure_items(5..6);

        cx.simulate_event(ScrollEvent {
            position: point(px(50.), px(100.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(-30.))),
            ..Default::default()
        });

        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 5);
        assert_eq!(offset.offset_in_item, px(70.));

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.into_any_element()
        });

        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 5);
        assert_eq!(
            offset.offset_in_item,
            px(70.),
            "重新测量后的滚动不应被过期的待处理滚动还原"
        );
    }

    #[gpui::test]
    fn test_scroll_after_remeasure_clamps_to_shrunk_item_height(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        for provisional in [false, true] {
            let state = ListState::new(20, crate::ListAlignment::Top, px(10.));
            let painted = Rc::new(RefCell::new(Vec::new()));
            let draw = |height, cx: &mut VisualTestContext| {
                painted.borrow_mut().clear();
                let painted = painted.clone();
                draw_list(
                    &state,
                    200.,
                    move |index| {
                        painted_item(index, if index == 5 { height } else { 100. }, &painted)
                    },
                    cx,
                );
            };
            let ready = item_readiness(&state, true);
            state.scroll_to(list_offset(5, 40.));
            draw(100., cx);
            ready.set(!provisional);
            state.remeasure_items(5..6);
            if provisional {
                draw(100., cx);
            }
            ready.set(true);
            cx.simulate_event(ScrollEvent {
                position: point(px(50.), px(100.)),
                delta: ScrollDelta::Pixels(point(px(0.), px(-30.))),
                ..ScrollEvent::default()
            });
            assert_eq!(state.logical_scroll_top(), list_offset(5, 70.));
            for _ in 0..2 {
                draw(50., cx);
                assert_eq!(state.logical_scroll_top(), list_offset(5, 50.));
                assert_eq!(
                    painted
                        .borrow()
                        .iter()
                        .find(|(index, _, _)| *index == 6)
                        .copied(),
                    Some((6, px(0.), px(100.)))
                );
            }
        }
    }

    #[gpui::test]
    fn test_follow_tail_stays_at_bottom_as_items_grow(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        // 10 items, each 50px tall → 500px total content, 200px viewport.
        // With follow-tail on, the list should always show the bottom.
        let item_height = Rc::new(Cell::new(50usize));
        let state = ListState::new(10, crate::ListAlignment::Top, px(0.));

        struct TestView {
            state: ListState,
            item_height: Rc<Cell<usize>>,
        }
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let height = self.item_height.get();
                list(self.state.clone(), move |_, _, _| {
                    div().h(px(height as f32)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let state_clone = state.clone();
        let item_height_clone = item_height.clone();
        let view = cx.update(|_, cx| {
            cx.new(|_| TestView {
                state: state_clone,
                item_height: item_height_clone,
            })
        });

        state.set_follow_mode(FollowMode::Tail);

        // First paint — items are 50px, total 500px, viewport 200px.
        // Follow-tail should anchor to the end.
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });

        // The scroll should be at the bottom: the last visible items fill the
        // 200px viewport from the end of 500px of content (offset 300px).
        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 6);
        assert_eq!(offset.offset_in_item, px(0.));
        assert!(state.is_following_tail());

        // Simulate items growing (e.g. streaming content makes each item taller).
        // 10 items × 80px = 800px total.
        item_height.set(80);
        state.remeasure();

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.into_any_element()
        });

        // After growth, follow-tail should have re-anchored to the new end.
        // 800px total − 200px viewport = 600px offset → item 7 at offset 40px,
        // but follow-tail anchors to item_count (10), and layout walks back to
        // fill 200px, landing at item 7 (7 × 80 = 560, 800 − 560 = 240 > 200,
        // so item 8: 8 × 80 = 640, 800 − 640 = 160 < 200 → keeps walking →
        // item 7: offset = 800 − 200 = 600, item_ix = 600/80 = 7, remainder 40).
        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 7);
        assert_eq!(offset.offset_in_item, px(40.));
        assert!(state.is_following_tail());
    }

    #[gpui::test]
    fn test_pause_following_tail_reengages_when_still_at_bottom(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        // 10 items × 50px = 500px total, 200px viewport.
        let state = ListState::new(10, crate::ListAlignment::Top, px(0.));

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(50.)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let view = cx.update(|_, cx| cx.new(|_| TestView(state.clone())));
        state.set_follow_mode(FollowMode::Tail);

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        assert!(state.is_following_tail());

        // Pausing while the view is still at the bottom (e.g. a no-op zoom)
        // must not strand follow-tail: the next layout has to re-engage so the
        // invariant "在底部 + 新内容 => 可见" is preserved.
        state.pause_following_tail();
        assert!(!state.is_following_tail());

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.into_any_element()
        });
        assert!(
            state.is_following_tail(),
            "在底部暂停必须在下一个布局中重新启用尾部跟随"
        );
    }

    #[gpui::test]
    fn test_pause_following_tail_freezes_off_bottom(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        // 10 items, 200px viewport. Item height is adjustable to simulate a
        // diagram block growing/shrinking on zoom.
        let item_height = Rc::new(Cell::new(50usize));
        let state = ListState::new(10, crate::ListAlignment::Top, px(0.));

        struct TestView {
            state: ListState,
            item_height: Rc<Cell<usize>>,
        }
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let height = self.item_height.get();
                list(self.state.clone(), move |_, _, _| {
                    div().h(px(height as f32)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let view = cx.update(|_, cx| {
            cx.new(|_| TestView {
                state: state.clone(),
                item_height: item_height.clone(),
            })
        });
        state.set_follow_mode(FollowMode::Tail);

        // At the bottom: 500px content, 200px viewport → top at item 6.
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        assert_eq!(state.logical_scroll_top().item_ix, 6);
        assert!(state.is_following_tail());

        // Pause, then grow items (a zoom-in that pushes content below the fold).
        // The frozen top must stay put rather than snapping to the new end, and
        // following stays paused since we're no longer at the bottom.
        state.pause_following_tail();
        item_height.set(80);
        state.remeasure();
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 6);
        assert_eq!(offset.offset_in_item, px(0.));
        assert!(
            !state.is_following_tail(),
            "当冻结的顶部不在底部时,暂停的列表不应重新启用"
        );

        // Shrink back (zoom-out) so the frozen top once again reaches the
        // bottom: follow-tail must re-engage on its own.
        item_height.set(50);
        state.remeasure();
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.into_any_element()
        });
        assert!(
            state.is_following_tail(),
            "返回到底部必须恢复尾部跟随"
        );
    }

    #[gpui::test]
    fn test_follow_tail_disengages_on_user_scroll(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        // 10 items × 50px = 500px total, 200px viewport.
        let state = ListState::new(10, crate::ListAlignment::Top, px(0.));

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(50.)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        state.set_follow_mode(FollowMode::Tail);

        // Paint with follow-tail — scroll anchored to the bottom.
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, cx| {
            cx.new(|_| TestView(state.clone())).into_any_element()
        });
        assert!(state.is_following_tail());

        // Simulate the user scrolling up.
        // This should disengage follow-tail.
        cx.simulate_event(ScrollEvent {
            position: point(px(50.), px(100.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(100.))),
            ..Default::default()
        });

        assert!(
            !state.is_following_tail(),
            "用户向起始位置滚动时, follow-tail 应当取消"
        );
    }

    #[gpui::test]
    fn test_follow_tail_disengages_on_scrollbar_reposition(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        // 10 items × 50px = 500px total, 200px viewport.
        let state = ListState::new(10, crate::ListAlignment::Top, px(0.)).measure_all();

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(50.)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let view = cx.update(|_, cx| cx.new(|_| TestView(state.clone())));

        state.set_follow_mode(FollowMode::Tail);

        // Paint with follow-tail — scroll anchored to the bottom.
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        assert!(state.is_following_tail());

        // Simulate the scrollbar moving the viewport to the middle.
        state.set_offset_from_scrollbar(point(px(0.), px(-150.)));

        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 3);
        assert_eq!(offset.offset_in_item, px(0.));
        assert!(
            !state.is_following_tail(),
            "当滚动条手动重新定位列表时, follow-tail 应当取消"
        );

        // A subsequent draw should preserve the user's manual position instead
        // of snapping back to the end.
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.into_any_element()
        });

        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 3);
        assert_eq!(offset.offset_in_item, px(0.));
    }

    #[gpui::test]
    fn test_scrollbar_drag_with_growing_content(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let last_item_height = Rc::new(Cell::new(50usize));
        let state = ListState::new(10, crate::ListAlignment::Top, px(0.)).measure_all();

        struct TestView {
            state: ListState,
            last_item_height: Rc<Cell<usize>>,
        }
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let last_item_height = self.last_item_height.clone();
                list(self.state.clone(), move |index, _, _| {
                    let height = if index == 9 {
                        last_item_height.get()
                    } else {
                        50
                    };
                    div().h(px(height as f32)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let view = cx.update(|_, cx| {
            cx.new(|_| TestView {
                state: state.clone(),
                last_item_height: last_item_height.clone(),
            })
        });

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });

        state.scrollbar_drag_started();

        state.set_offset_from_scrollbar(point(px(0.), px(-150.)));
        let scrollbar_offset_before_growth = state.scroll_px_offset_for_scrollbar();

        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 3);
        assert_eq!(offset.offset_in_item, px(0.));

        last_item_height.set(550);
        state.remeasure_items(9..10);
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });

        assert_eq!(state.max_offset_for_scrollbar().y, px(300.));
        assert_eq!(
            state.scroll_px_offset_for_scrollbar(),
            scrollbar_offset_before_growth
        );

        state.set_offset_from_scrollbar(point(px(0.), px(-150.)));
        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 3);
        assert_eq!(offset.offset_in_item, px(0.));
    }

    #[gpui::test]
    fn test_set_follow_tail_snaps_to_bottom(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        // 10 items × 50px = 500px total, 200px viewport.
        let state = ListState::new(10, crate::ListAlignment::Top, px(0.));

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(50.)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let view = cx.update(|_, cx| cx.new(|_| TestView(state.clone())));

        // Scroll to the middle of the list (item 3).
        state.scroll_to(gpui::ListOffset {
            item_ix: 3,
            offset_in_item: px(0.),
        });

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });

        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 3);
        assert_eq!(offset.offset_in_item, px(0.));
        assert!(!state.is_following_tail());

        // Enable follow-tail — this should immediately snap the scroll anchor
        // to the end, like the user just sent a prompt.
        state.set_follow_mode(FollowMode::Tail);

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.into_any_element()
        });

        // After paint, scroll should be at the bottom.
        // 500px total − 200px viewport = 300px offset → item 6, offset 0.
        let offset = state.logical_scroll_top();
        assert_eq!(offset.item_ix, 6);
        assert_eq!(offset.offset_in_item, px(0.));
        assert!(state.is_following_tail());
    }

    #[gpui::test]
    fn test_smooth_follow_tail_glides_to_appended_items(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        // 10 items × 50px = 500px total, 200px viewport. The overdraw measures appended items.
        let state = ListState::new(10, crate::ListAlignment::Top, px(1000.));

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(50.)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let view = cx.update(|_, cx| cx.new(|_| TestView(state.clone())));
        state.set_follow_mode(FollowMode::Tail);
        state.set_smooth_follow_tail(true);
        let scroll_offset =
            |offset: ListOffset| offset.item_ix as f32 * 50. + offset.offset_in_item.0;

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        assert_eq!(scroll_offset(state.logical_scroll_top()), 300.);

        // Two more items put the end at 400px. The frame that first lays them out stays put.
        state.splice(10..10, 2);
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        assert_eq!(scroll_offset(state.logical_scroll_top()), 300.);
        assert!(state.is_following_tail());

        // The next frames move toward the end without reaching it at once.
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        let offset = scroll_offset(state.logical_scroll_top());
        assert!(offset > 300. && offset < 400., "offset {offset}");
        assert!(state.is_following_tail());

        // An explicit scroll to the end jumps there.
        state.scroll_to_end();
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.into_any_element()
        });
        assert_eq!(scroll_offset(state.logical_scroll_top()), 400.);
        assert!(state.is_following_tail());
    }

    #[gpui::test]
    fn test_smooth_follow_tail_stops_on_user_scroll(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        // 10 items × 50px = 500px total, 200px viewport. The overdraw measures appended items.
        let state = ListState::new(10, crate::ListAlignment::Top, px(1000.));

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(50.)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let view = cx.update(|_, cx| cx.new(|_| TestView(state.clone())));
        state.set_follow_mode(FollowMode::Tail);
        state.set_smooth_follow_tail(true);
        let scroll_offset =
            |offset: ListOffset| offset.item_ix as f32 * 50. + offset.offset_in_item.0;

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        state.splice(10..10, 2);
        for _ in 0..2 {
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
                view.clone().into_any_element()
            });
        }
        let gliding_offset = scroll_offset(state.logical_scroll_top());
        assert!(gliding_offset < 400., "offset {gliding_offset}");

        // Scrolling up mid-glide stops following, and the list stays where the user left it.
        cx.simulate_event(ScrollEvent {
            position: point(px(50.), px(100.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(100.))),
            ..Default::default()
        });
        assert!(!state.is_following_tail());
        let scrolled_offset = scroll_offset(state.logical_scroll_top());
        assert_eq!(scrolled_offset, gliding_offset - 100.);

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.into_any_element()
        });
        assert_eq!(scroll_offset(state.logical_scroll_top()), scrolled_offset);
        assert!(!state.is_following_tail());
    }

    #[gpui::test]
    fn test_bottom_aligned_scrollbar_offset_at_end(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        const ITEMS: usize = 10;
        const ITEM_SIZE: f32 = 50.0;

        let state = ListState::new(
            ITEMS,
            crate::ListAlignment::Bottom,
            px(ITEMS as f32 * ITEM_SIZE),
        );

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(ITEM_SIZE)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, cx| {
            cx.new(|_| TestView(state.clone())).into_any_element()
        });

        // Bottom-aligned lists start pinned to the end: logical_scroll_top returns
        // item_ix == item_count, meaning no explicit scroll position has been set.
        assert_eq!(state.logical_scroll_top().item_ix, ITEMS);

        let max_offset = state.max_offset_for_scrollbar();
        let scroll_offset = state.scroll_px_offset_for_scrollbar();

        assert_eq!(
            -scroll_offset.y, max_offset.y,
            "当列表固定在底部时, 滚动条偏移量 ({}) 应等于最大偏移量 ({})",
            -scroll_offset.y, max_offset.y,
        );
    }

    /// When the user scrolls away from the bottom during follow_tail,
    /// follow_tail suspends. If they scroll back to the bottom, the
    /// next paint should re-engage follow_tail using fresh measurements.
    #[gpui::test]
    fn test_follow_tail_reengages_when_scrolled_back_to_bottom(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        // 10 items × 50px = 500px total, 200px viewport.
        let state = ListState::new(10, crate::ListAlignment::Top, px(0.));

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(50.)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let view = cx.update(|_, cx| cx.new(|_| TestView(state.clone())));

        state.set_follow_mode(FollowMode::Tail);

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        assert!(state.is_following_tail());

        // Scroll up — follow_tail should suspend (not fully disengage).
        cx.simulate_event(ScrollEvent {
            position: point(px(50.), px(100.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(50.))),
            ..Default::default()
        });
        assert!(!state.is_following_tail());

        // Scroll back down to the bottom.
        cx.simulate_event(ScrollEvent {
            position: point(px(50.), px(100.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(-10000.))),
            ..Default::default()
        });

        // After a paint, follow_tail should re-engage because the
        // layout confirmed we're at the true bottom.
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        assert!(
            state.is_following_tail(),
            "滚动回到底部后,尾部跟随应重新启用"
        );
    }

    /// When an item is spliced to unmeasured (0px) while follow_tail
    /// is suspended, the re-engagement check should still work correctly
    #[gpui::test]
    fn test_follow_tail_reengagement_not_fooled_by_unmeasured_items(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        // 20 items × 50px = 1000px total, 200px viewport, 1000px
        // overdraw so all items get measured during the follow_tail
        // paint (matching realistic production settings).
        let state = ListState::new(20, crate::ListAlignment::Top, px(1000.));

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(50.)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let view = cx.update(|_, cx| cx.new(|_| TestView(state.clone())));

        state.set_follow_mode(FollowMode::Tail);

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        assert!(state.is_following_tail());

        // Scroll up a meaningful amount — suspends follow_tail.
        // 20 items × 50px = 1000px. viewport 200px. scroll_max = 800px.
        // Scrolling up 200px puts us at 600px, clearly not at bottom.
        cx.simulate_event(ScrollEvent {
            position: point(px(50.), px(100.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(200.))),
            ..Default::default()
        });
        assert!(!state.is_following_tail());

        // Invalidate the last item (simulates EntryUpdated calling
        // remeasure_items). This makes items.summary().height
        // temporarily wrong (0px for the invalidated item).
        state.remeasure_items(19..20);

        // Paint — layout re-measures the invalidated item with its true
        // height. The re-engagement check uses these fresh measurements.
        // Since we scrolled 200px up from the 800px max, we're at
        // ~600px — NOT at the bottom, so follow_tail should NOT
        // re-engage.
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        assert!(
            !state.is_following_tail(),
            "follow_tail should not falsely re-engage due to an unmeasured item \
             reducing items.summary().height"
        );
    }

    #[gpui::test]
    fn test_follow_tail_reengages_after_scrollbar_disengagement(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        // 10 items × 50px = 500px total, 200px viewport, scroll_max = 300px.
        let state = ListState::new(10, crate::ListAlignment::Top, px(0.)).measure_all();

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(50.)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let view = cx.update(|_, cx| cx.new(|_| TestView(state.clone())));

        state.set_follow_mode(FollowMode::Tail);
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        assert!(state.is_following_tail());

        // Drag the scrollbar up to the middle — follow_tail should suspend.
        state.set_offset_from_scrollbar(point(px(0.), px(-150.)));
        assert!(!state.is_following_tail());

        // Drag the scrollbar back to the bottom — follow_tail should re-engage
        // on the next paint.
        state.set_offset_from_scrollbar(point(px(0.), px(-300.)));
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.into_any_element()
        });
        assert!(
            state.is_following_tail(),
            "通过滚动条滚动回底部后,尾部跟随模式应该重新启用"
        );
    }

    #[gpui::test]
    fn test_follow_tail_reengages_after_scrollbar_drag_to_bottom_while_growing(
        cx: &mut TestAppContext,
    ) {
        let cx = cx.add_empty_window();

        let state = ListState::new(10, crate::ListAlignment::Top, px(0.)).measure_all();

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(50.)).w_full().into_any()
                })
                .w_full()
                .h_full()
            }
        }

        let view = cx.update(|_, cx| cx.new(|_| TestView(state.clone())));

        state.set_follow_mode(FollowMode::Tail);
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });
        assert!(state.is_following_tail());

        state.scrollbar_drag_started();

        state.splice(10..10, 10);
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.clone().into_any_element()
        });

        state.set_offset_from_scrollbar(point(px(0.), px(-300.)));
        state.scrollbar_drag_ended();

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            view.into_any_element()
        });

        assert!(
            state.is_following_tail(),
            "follow_tail should re-engage when the user drags the scrollbar to \
             the bottom of its track, even when content has grown during the drag \
             (so frozen_bottom < live_bottom)"
        );
    }

    #[gpui::test]
    fn test_horizontal_padding_insets_items(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(10, crate::ListAlignment::Top, px(0.)).measure_all();
        let item_bounds = Rc::new(RefCell::new(Vec::new()));

        struct TestView {
            state: ListState,
            item_bounds: Rc<RefCell<Vec<Bounds<Pixels>>>>,
        }
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let item_bounds = self.item_bounds.clone();
                list(self.state.clone(), move |_, _, _| {
                    let item_bounds = item_bounds.clone();
                    canvas(
                        move |bounds, _, _| item_bounds.borrow_mut().push(bounds),
                        |_, _, _, _| {},
                    )
                    .w_full()
                    .aspect_ratio(2.)
                    .into_any()
                })
                .pl(px(10.))
                .pr(px(30.))
                .w_full()
                .h_full()
            }
        }

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, cx| {
            cx.new(|_| TestView {
                state: state.clone(),
                item_bounds: item_bounds.clone(),
            })
            .into_any_element()
        });

        for bounds in item_bounds.borrow().iter() {
            assert_eq!(bounds.origin.x, px(10.));
            assert_eq!(bounds.size.width, px(60.));
        }
        // Each item is 60px wide, so 30px tall: 300px in total.
        assert_eq!(state.max_offset_for_scrollbar().y, px(200.));
    }

    #[gpui::test]
    fn test_inferred_width_includes_horizontal_padding(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(2, crate::ListAlignment::Top, px(10.));
        let full_width_item_bounds = Rc::new(RefCell::new(None));

        struct TestView {
            state: ListState,
            full_width_item_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
        }
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let full_width_item_bounds = self.full_width_item_bounds.clone();
                div().flex().size_full().child(
                    list(self.state.clone(), move |ix, _, _| {
                        if ix == 0 {
                            div().w(px(50.)).h(px(20.)).into_any()
                        } else {
                            let full_width_item_bounds = full_width_item_bounds.clone();
                            canvas(
                                move |bounds, _, _| {
                                    *full_width_item_bounds.borrow_mut() = Some(bounds)
                                },
                                |_, _, _, _| {},
                            )
                            .h(px(20.))
                            .w_full()
                            .into_any()
                        }
                    })
                    .with_sizing_behavior(ListSizingBehavior::Infer)
                    .pl(px(10.))
                    .pr(px(30.))
                    .h_full(),
                )
            }
        }

        cx.draw(point(px(0.), px(0.)), size(px(200.), px(100.)), |_, cx| {
            cx.new(|_| TestView {
                state: state.clone(),
                full_width_item_bounds: full_width_item_bounds.clone(),
            })
            .into_any_element()
        });

        let bounds = full_width_item_bounds
            .borrow()
            .expect("item 1 was not painted");
        assert_eq!(bounds.origin.x, px(10.));
        assert_eq!(bounds.size.width, px(50.));
    }

    #[gpui::test]
    fn test_autoscroll_above_item_top_with_horizontal_padding(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(5, crate::ListAlignment::Top, px(0.));
        state.scroll_to(gpui::ListOffset {
            item_ix: 2,
            offset_in_item: px(0.),
        });

        struct TestView(ListState);
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |ix, _, _| {
                    if ix == 2 {
                        canvas(
                            |bounds, window, _| {
                                window.request_autoscroll(Bounds::from_corners(
                                    point(bounds.left(), bounds.top() - px(30.)),
                                    point(bounds.right(), bounds.top() + px(5.)),
                                ));
                            },
                            |_, _, _, _| {},
                        )
                        .w_full()
                        .aspect_ratio(2.)
                        .into_any()
                    } else {
                        div().w_full().aspect_ratio(2.).into_any()
                    }
                })
                .pl(px(10.))
                .pr(px(30.))
                .w_full()
                .h_full()
            }
        }

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(60.)), |_, cx| {
            cx.new(|_| TestView(state.clone())).into_any_element()
        });

        // Items are 60px wide, so 30px tall: 30px above item 2 is the top of item 1.
        let scroll_top = state.logical_scroll_top();
        assert_eq!(scroll_top.item_ix, 1);
        assert_eq!(scroll_top.offset_in_item, px(0.));
    }

    #[gpui::test]
    fn test_horizontal_padding_change_remeasures_items(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(10, crate::ListAlignment::Top, px(0.)).measure_all();

        struct TestView {
            state: ListState,
            padding_right: Pixels,
        }
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.state.clone(), |_, _, _| {
                    div().w_full().aspect_ratio(2.).into_any()
                })
                .pl(px(10.))
                .pr(self.padding_right)
                .w_full()
                .h_full()
            }
        }

        // The list width stays at 100px while the padding shrinks, so items go
        // from 60px wide (30px tall) to 80px wide (40px tall).
        for (padding_right, expected_max_offset) in [(px(30.), px(200.)), (px(10.), px(300.))] {
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, cx| {
                cx.new(|_| TestView {
                    state: state.clone(),
                    padding_right,
                })
                .into_any_element()
            });
            assert_eq!(state.max_offset_for_scrollbar().y, expected_max_offset);
        }
    }

    #[gpui::test]
    fn test_border_and_padding_inset_items(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let state = ListState::new(10, crate::ListAlignment::Top, px(0.)).measure_all();
        let item_bounds = Rc::new(RefCell::new(Vec::new()));

        struct TestView {
            state: ListState,
            item_bounds: Rc<RefCell<Vec<Bounds<Pixels>>>>,
        }
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let item_bounds = self.item_bounds.clone();
                list(self.state.clone(), move |_, _, _| {
                    let item_bounds = item_bounds.clone();
                    canvas(
                        move |bounds, _, _| item_bounds.borrow_mut().push(bounds),
                        |_, _, _, _| {},
                    )
                    .w_full()
                    .aspect_ratio(2.)
                    .into_any()
                })
                .border_l_4()
                .pl(px(6.))
                .border_r_8()
                .pr(px(22.))
                .w_full()
                .h_full()
            }
        }

        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, cx| {
            cx.new(|_| TestView {
                state: state.clone(),
                item_bounds: item_bounds.clone(),
            })
            .into_any_element()
        });

        let painted_bounds = item_bounds.borrow();
        assert!(!painted_bounds.is_empty());
        for bounds in painted_bounds.iter() {
            assert_eq!(bounds.origin.x, px(10.));
            assert_eq!(bounds.size.width, px(60.));
        }
        assert_eq!(state.max_offset_for_scrollbar().y, px(200.));

        let reported_bounds = state.bounds_for_item(0).expect("item 0 should be measured");
        assert_eq!(reported_bounds.origin.x, px(10.));
        assert_eq!(reported_bounds.size.width, px(60.));
    }

    fn draw_list(
        state: &ListState,
        viewport_height: f32,
        render_item: impl Fn(usize) -> AnyElement + 'static,
        cx: &mut VisualTestContext,
    ) {
        cx.draw(
            point(px(0.), px(0.)),
            size(px(100.), px(viewport_height)),
            |_, cx| {
                cx.new(|_| TestView {
                    state: state.clone(),
                    render_item: Rc::new(render_item),
                })
                .into_any_element()
            },
        );
    }

    fn painted_item(
        index: usize,
        height: f32,
        painted: &Rc<RefCell<Vec<(usize, Pixels, Pixels)>>>,
    ) -> AnyElement {
        let painted = painted.clone();
        canvas(
            |_, _, _| {},
            move |bounds, _, _, _| {
                painted
                    .borrow_mut()
                    .push((index, bounds.top(), bounds.bottom()));
            },
        )
        .h(px(height))
        .w_full()
        .into_any()
    }

    fn item_readiness(state: &ListState, ready: bool) -> Rc<Cell<bool>> {
        let ready = Rc::new(Cell::new(ready));
        state.set_item_measurement_readiness({
            let ready = ready.clone();
            move |_, _| ready.get()
        });
        ready
    }

    fn list_offset(item_ix: usize, offset: f32) -> ListOffset {
        ListOffset {
            item_ix,
            offset_in_item: px(offset),
        }
    }

    struct TestView {
        state: ListState,
        render_item: Rc<dyn Fn(usize) -> AnyElement>,
    }

    impl Render for TestView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let render_item = self.render_item.clone();
            list(self.state.clone(), move |index, _, _| render_item(index))
                .w_full()
                .h_full()
        }
    }

    struct TestListView(ListState);
    impl Render for TestListView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            list(self.0.clone(), |_, _, _| {
                div().h(px(20.)).w_full().into_any()
            })
            .w_full()
            .h_full()
        }
    }
}
