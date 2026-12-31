//! Frames drawn off the main thread, after Chromium's compositor.
//!
//! At the end of each draw the window commits its paint operations and the composited scroll
//! layers in them. On every vsync the platform asks the compositor whether a new frame is due,
//! because a wheel scroll it handled itself moved a layer or an opacity animation advanced, and
//! rebuilds that frame from the last commit. This keeps scrolling and fades going while the main
//! thread is busy. Scroll the main thread hasn't drawn yet is handed back to it, and every commit
//! acknowledges what the main thread applied. Scrollers in a list's rows are layers nested in
//! the list's; a wheel sequence latches to the innermost one that could still move that way.

use crate::{
    Bounds, Pixels, Point, PresentDamage, ScaledPixels, Scene, SmoothScroll, ease_in_out, point,
    scene::{
        ComposeBase, ComposeStats, PaintOperation, PaintOperations, PartialCompose,
        push_coalesced_rect, rotation_hull,
    },
};
use gpui_util::collections::FxHashMap;
use parking_lot::Mutex;
use scheduler::Instant;
use smallvec::SmallVec;
use std::{
    collections::VecDeque,
    sync::{Arc, LazyLock, OnceLock},
    time::Duration,
};

/// Identifies a composited scroll layer across frames.
pub type ScrollLayerId = u64;

/// `GPUI_COMPOSITOR=0` keeps every frame on the main thread, for comparison.
pub(crate) static COMPOSITOR_ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("GPUI_COMPOSITOR").map_or(true, |value| value != "0"));

/// `GPUI_COMPOSITOR_STATS=1` logs the frames the compositor draws, where wheel notches went and
/// the scroll it hands back, once a second.
static STATS_ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("GPUI_COMPOSITOR_STATS").is_some_and(|value| value != "0"));

/// Logical pixels a composited layer scrolls per wheel line: Chromium's 100 per three-line notch
/// on Windows.
pub const WHEEL_PIXELS_PER_LINE: f32 = 100. / 3.;

/// A wheel sequence ends this long after its last notch (Chromium's
/// `kDefaultMouseWheelLatchingTransaction`).
const WHEEL_LATCH_TIMEOUT: Duration = Duration::from_millis(500);

/// Logical pixels the pointer may move from a sequence's first notch before the sequence ends
/// (Chromium's `kWheelLatchingSlopRegion`).
const WHEEL_LATCH_SLOP: f32 = 10.;

/// The layer a wheel sequence scrolls, chosen by its first notch.
struct WheelLatch {
    layer: ScrollLayerId,
    position: Point<ScaledPixels>,
    direction: f32,
    last_notch: Instant,
}

/// How long a wheel event seen by one input path waits for its copy on the other.
const WHEEL_PAIRING_WINDOW: Duration = Duration::from_millis(500);

/// An opacity transition the compositor samples by itself, so the main thread doesn't redraw
/// for every step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OpacityAnimation {
    /// When the transition had `from_progress`.
    pub start: Instant,
    /// The time from no progress to the end.
    pub duration: Duration,
    /// Progress in `0..=1` already made at `start`.
    pub from_progress: f32,
    /// The opacity at no progress.
    pub from_opacity: f32,
    /// The opacity at the end.
    pub to_opacity: f32,
}

impl OpacityAnimation {
    /// The eased opacity at `time`.
    pub fn value(&self, time: Instant) -> f32 {
        let progress = self.progress(time);
        self.from_opacity + (self.to_opacity - self.from_opacity) * ease_in_out(progress)
    }

    fn progress(&self, time: Instant) -> f32 {
        let elapsed = time.saturating_duration_since(self.start).as_secs_f32();
        (self.from_progress + elapsed / self.duration.as_secs_f32().max(f32::EPSILON)).min(1.)
    }

    fn end(&self) -> Instant {
        self.start + self.duration.mul_f32((1. - self.from_progress).max(0.))
    }
}

/// A repeating, paint-only animation that can be sampled off the main thread.
#[derive(Clone)]
pub struct LoopAnimation {
    /// The start of the first cycle.
    pub start: Instant,
    /// The length of each cycle. Zero holds the animation at its initial value.
    pub duration: Duration,
    /// Maps the cycle's phase in `0..1` to the animated value.
    pub easing: Arc<dyn Fn(f32) -> f32 + Send + Sync>,
}

impl LoopAnimation {
    /// Samples the animation without losing subsecond precision after long uptimes.
    pub fn value(&self, time: Instant) -> f32 {
        let phase = if self.duration.is_zero() {
            0.
        } else {
            let elapsed = time.saturating_duration_since(self.start);
            (elapsed.as_nanos() % self.duration.as_nanos()) as f64 / self.duration.as_nanos() as f64
        };
        (self.easing)(phase as f32)
    }
}

/// When a [`TranslationAnimation`] starts. A new (default) start is fixed at the time of the first
/// frame presented with the transition, as Chromium starts a composited animation, so a slow frame
/// can't put its first visible frame part way into the curve. Clones share the start, which the
/// caller can read once it is fixed.
#[derive(Clone, Debug, Default)]
pub struct AnimationStart(Arc<OnceLock<Instant>>);

impl AnimationStart {
    /// The start, once a frame showing the transition was presented.
    pub fn get(&self) -> Option<Instant> {
        self.0.get().copied()
    }

    pub(crate) fn resolve(&self, time: Instant) {
        self.0.get_or_init(|| time);
    }
}

/// A paint-only translation sampled by the compositor, in logical pixels.
#[derive(Clone, Debug)]
pub struct TranslationAnimation {
    /// When the transition starts; it holds the initial offset until then.
    pub start: AnimationStart,
    /// The time from the initial offset to the final offset. Zero uses the final offset.
    pub duration: Duration,
    /// The initial painting offset.
    pub from: Point<Pixels>,
    /// The final painting offset.
    pub to: Point<Pixels>,
    /// Maps normalized time to progress within `0..=1`.
    pub easing: fn(f32) -> f32,
}

impl TranslationAnimation {
    /// Samples the offset, holding at the endpoints outside the transition's duration.
    pub fn value(&self, time: Instant) -> Point<Pixels> {
        if self.duration.is_zero() {
            return self.to;
        }
        let Some(start) = self.start.get() else {
            return self.from;
        };
        let progress = (time.saturating_duration_since(start).as_secs_f32()
            / self.duration.as_secs_f32())
        .min(1.);
        let progress = if progress == 0. || progress == 1. {
            progress
        } else {
            (self.easing)(progress)
        };
        self.from + (self.to - self.from) * progress
    }

    /// When the transition ends, once it has started.
    pub(crate) fn end(&self) -> Option<Instant> {
        self.start.get().map(|start| start + self.duration)
    }
}

#[derive(Clone)]
pub(crate) enum OpacityEffect {
    Transition(OpacityAnimation),
    Loop(LoopAnimation),
}

impl OpacityEffect {
    pub(crate) fn value(&self, time: Instant) -> f32 {
        match self {
            Self::Transition(animation) => animation.value(time),
            Self::Loop(animation) => animation.value(time),
        }
    }

    fn span(&self) -> Option<(Instant, Option<Instant>)> {
        match self {
            Self::Transition(animation) => Some((animation.start, Some(animation.end()))),
            Self::Loop(animation) => {
                (!animation.duration.is_zero()).then_some((animation.start, None))
            }
        }
    }
}

/// Which input path delivered a wheel event. Each physical notch arrives on both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WheelSource {
    /// Raw input, read off the main thread.
    Raw,
    /// The window's own wheel message, read on the main thread.
    Window,
}

/// A composited list, or a scroller nested in one, as committed, in device pixels.
#[derive(Clone, Debug)]
pub(crate) struct ScrollLayerFrame {
    pub id: ScrollLayerId,
    /// Where the layer shows, before its enclosing layers' shifts.
    pub viewport: Bounds<ScaledPixels>,
    /// The layer whose content this one is part of.
    pub parent: Option<ScrollLayerId>,
    /// Distance from the top of the content to the top of the viewport.
    pub scroll_top: f32,
    pub max_scroll: f32,
    /// Distance of one wheel line.
    pub line_height: f32,
    /// Regions that handle wheel events themselves, moving with the content.
    pub non_fast: Vec<Bounds<ScaledPixels>>,
    /// Regions painted over the layer that stop wheel events reaching it.
    pub occluders: Vec<Bounds<ScaledPixels>>,
    /// For a scroller nested in a list row, how far past its viewport the content is painted.
    /// The main thread applies its scroll by redrawing the row, so it gets it when a glide ends
    /// or nears that edge instead of every frame. `None` for a list.
    pub painted_margin: Option<f32>,
    /// Scrolls sideways, so `scroll_top` and `max_scroll` measure from the left.
    pub horizontal: bool,
}

impl ScrollLayerFrame {
    fn nested(&self) -> bool {
        self.painted_margin.is_some()
    }

    /// How far its content is drawn up and to the left for a shift of `shift`.
    fn shift_point(&self, shift: f32) -> Point<ScaledPixels> {
        if self.horizontal {
            point(ScaledPixels(shift), ScaledPixels(0.))
        } else {
            point(ScaledPixels(0.), ScaledPixels(shift))
        }
    }
}

/// Where a scroller nested in a composited list stood when painted, in device pixels, along the
/// axis it scrolls.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct NestedScroll {
    pub scroll_top: f32,
    pub max_scroll: f32,
    pub line_height: f32,
    /// How far past each edge of the viewport the content is painted.
    pub painted_margin: f32,
    pub horizontal: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct VisibilityTransform {
    layer: ScrollLayerId,
    /// Shift multiplier along the axis: `-1.0` for scroll layer content, `+ratio` for a thumb.
    scale: f32,
    horizontal: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum AnimationVisibility {
    /// Visible regardless of scroll shifts, with its unshifted screen-space raster bounds
    /// when known (or `None` when unbounded).
    Always(Option<Bounds<ScaledPixels>>),
    /// Visible when `bounds` shifted by `transform` intersects `clip`.
    Clipped {
        bounds: Bounds<ScaledPixels>,
        clip: Bounds<ScaledPixels>,
        transform: VisibilityTransform,
    },
}

fn union_optional_bounds(
    a: Option<Bounds<ScaledPixels>>,
    b: Option<Bounds<ScaledPixels>>,
) -> Option<Bounds<ScaledPixels>> {
    match (a, b) {
        (Some(a), Some(b)) if a.is_empty() => Some(b),
        (Some(a), Some(b)) if b.is_empty() => Some(a),
        (Some(a), Some(b)) => Some(a.union(&b)),
        _ => None,
    }
}

impl AnimationVisibility {
    fn is_visible(&self, shifts: &[(ScrollLayerId, f32)]) -> bool {
        match *self {
            Self::Always(_) => true,
            Self::Clipped {
                mut bounds,
                clip,
                transform,
            } => {
                let shift = shifts
                    .iter()
                    .find_map(|(layer, shift)| (*layer == transform.layer).then_some(*shift))
                    .unwrap_or(0.);
                let delta = ScaledPixels(shift * transform.scale);
                if transform.horizontal {
                    bounds.origin.x += delta;
                } else {
                    bounds.origin.y += delta;
                }
                !bounds.intersect(&clip).is_empty()
            }
        }
    }

    fn unshifted_bounds(&self) -> Option<Bounds<ScaledPixels>> {
        match *self {
            Self::Always(bounds) => bounds,
            Self::Clipped { bounds, clip, .. } => Some(bounds.intersect(&clip)),
        }
    }

    fn merge(&mut self, other: Self) -> bool {
        match (*self, other) {
            (Self::Always(a), Self::Always(b)) => {
                *self = Self::Always(union_optional_bounds(a, b));
                true
            }
            (Self::Always(a), Self::Clipped { bounds, clip, .. }) => {
                *self = Self::Always(union_optional_bounds(a, Some(bounds.intersect(&clip))));
                true
            }
            (Self::Clipped { bounds, clip, .. }, Self::Always(b)) => {
                *self = Self::Always(union_optional_bounds(Some(bounds.intersect(&clip)), b));
                true
            }
            (
                Self::Clipped {
                    bounds,
                    clip,
                    transform,
                },
                Self::Clipped {
                    bounds: other_bounds,
                    clip: other_clip,
                    transform: other_transform,
                },
            ) if clip == other_clip
                && transform == other_transform
                && bounds.dilate(ScaledPixels(1.)).intersects(&other_bounds) =>
            {
                *self = Self::Clipped {
                    bounds: bounds.union(&other_bounds),
                    clip,
                    transform,
                };
                true
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct TrackedAnimation {
    start: Instant,
    end: Option<Instant>,
    visibility: AnimationVisibility,
}

#[derive(Clone, Debug)]
struct TrackedTranslation {
    animation: TranslationAnimation,
    visibility: AnimationVisibility,
}

#[derive(Clone, Copy)]
enum ClipKind {
    Fixed,
    FirstLayer,
    Deeper,
}

fn push_intersected_clip(
    stack: &mut SmallVec<[Bounds<ScaledPixels>; 4]>,
    bounds: Bounds<ScaledPixels>,
) {
    let clipped = stack
        .last()
        .map_or(bounds, |parent| bounds.intersect(parent));
    stack.push(clipped);
}

fn pop_tracked_clip(
    clip_kinds: &mut SmallVec<[ClipKind; 4]>,
    fixed_clips: &mut SmallVec<[Bounds<ScaledPixels>; 4]>,
    layer_clips: &mut SmallVec<[Bounds<ScaledPixels>; 4]>,
) {
    match clip_kinds.pop() {
        Some(ClipKind::Fixed) => {
            fixed_clips.pop();
        }
        Some(ClipKind::FirstLayer) => {
            layer_clips.pop();
        }
        Some(ClipKind::Deeper) | None => {}
    }
}

fn extend_visibility(slot: &mut Option<AnimationVisibility>, visibility: AnimationVisibility) {
    match slot {
        None => *slot = Some(visibility),
        Some(existing) => match (*existing, visibility) {
            (AnimationVisibility::Always(a), AnimationVisibility::Always(b)) => {
                *existing = AnimationVisibility::Always(union_optional_bounds(a, b));
            }
            (
                AnimationVisibility::Always(a),
                AnimationVisibility::Clipped { bounds, clip, .. },
            ) => {
                *existing = AnimationVisibility::Always(union_optional_bounds(
                    a,
                    Some(bounds.intersect(&clip)),
                ));
            }
            (
                AnimationVisibility::Clipped { bounds, clip, .. },
                AnimationVisibility::Always(b),
            ) => {
                *existing = AnimationVisibility::Always(union_optional_bounds(
                    Some(bounds.intersect(&clip)),
                    b,
                ));
            }
            (
                AnimationVisibility::Clipped {
                    bounds,
                    clip,
                    transform,
                },
                AnimationVisibility::Clipped {
                    bounds: other_bounds,
                    clip: other_clip,
                    transform: other_transform,
                },
            ) if clip == other_clip && transform == other_transform => {
                *existing = AnimationVisibility::Clipped {
                    bounds: bounds.union(&other_bounds),
                    clip,
                    transform,
                };
            }
            (
                AnimationVisibility::Clipped { bounds, clip, .. },
                AnimationVisibility::Clipped {
                    bounds: other_bounds,
                    clip: other_clip,
                    ..
                },
            ) => {
                *existing = AnimationVisibility::Always(union_optional_bounds(
                    Some(bounds.intersect(&clip)),
                    Some(other_bounds.intersect(&other_clip)),
                ));
            }
        },
    }
}

fn push_tracked_animation(
    animations: &mut SmallVec<[TrackedAnimation; 4]>,
    start: Instant,
    end: Option<Instant>,
    visibility: AnimationVisibility,
) {
    for existing in animations.iter_mut() {
        if existing.start == start
            && existing.end == end
            && existing.visibility.merge(visibility)
        {
            return;
        }
    }
    animations.push(TrackedAnimation {
        start,
        end,
        visibility,
    });
}

/// What the main thread drew, for the compositor to redraw with its own scroll and animations.
pub(crate) struct CompositorCommit {
    pub operations: Arc<PaintOperations>,
    pub layers: Vec<ScrollLayerFrame>,
    /// When each opacity and rotation animation in the operations starts changing and when it
    /// ends, together with where it can become visible.
    animations: SmallVec<[TrackedAnimation; 4]>,
    /// The translations in the operations, whose spans are known only once they start.
    translations: SmallVec<[TrackedTranslation; 2]>,
    /// When the main thread sampled the animations in the frame.
    sampled_at: Instant,
    /// Device pixels per logical pixel.
    pub scale_factor: f32,
    /// Regions changed relative to the previous commit, or `None` when the full window changed.
    damage: Option<CommitDamage>,
    /// Built by the first frame the compositor draws from this commit.
    base: OnceLock<ComposeBase>,
}

impl CompositorCommit {
    pub fn new(
        operations: Arc<PaintOperations>,
        mut layers: Vec<ScrollLayerFrame>,
        scale_factor: f32,
        sampled_at: Instant,
        damage: Option<CommitDamage>,
    ) -> Self {
        let mut animations = SmallVec::<[TrackedAnimation; 4]>::new();
        let mut translations = SmallVec::<[TrackedTranslation; 2]>::new();
        let mut layer_stack = SmallVec::<[Option<usize>; 2]>::new();
        let mut fixed_clips = SmallVec::<[Bounds<ScaledPixels>; 4]>::new();
        let mut layer_clips = SmallVec::<[Bounds<ScaledPixels>; 4]>::new();
        let mut clip_kinds = SmallVec::<[ClipKind; 4]>::new();
        let mut transforms = SmallVec::<[VisibilityTransform; 2]>::new();
        let mut rotation_centers = SmallVec::<[Point<ScaledPixels>; 2]>::new();
        let mut animation_stack =
            SmallVec::<[Option<(Instant, Option<Instant>, Option<AnimationVisibility>)>; 4]>::new();
        let mut translation_stack =
            SmallVec::<[Option<(TranslationAnimation, Option<AnimationVisibility>)>; 2]>::new();
        let mut translation_depth = 0usize;
        for (operation, delta) in operations.iter() {
            match operation {
                PaintOperation::Primitive(primitive) => {
                    if animation_stack.is_empty() && translation_stack.is_empty() {
                        continue;
                    }
                    let bounds = if rotation_centers.is_empty() {
                        let mut bounds = primitive.raster_bounds();
                        bounds.origin += delta;
                        bounds
                    } else {
                        let mut bounds = primitive.paint_bounds();
                        bounds.origin += delta;
                        for &center in rotation_centers.iter().rev() {
                            bounds = rotation_hull(bounds, center);
                        }
                        let mut mask = primitive.content_mask().bounds;
                        mask.origin += delta;
                        bounds.intersect(&mask)
                    };
                    if bounds.is_empty() {
                        continue;
                    }
                    let visibility = match transforms.len() {
                        0 => match fixed_clips.last() {
                            Some(clip) if clip.is_empty() => None,
                            Some(clip) if translation_depth == 0 => {
                                let visible = bounds.intersect(clip);
                                (!visible.is_empty())
                                    .then_some(AnimationVisibility::Always(Some(visible)))
                            }
                            Some(&clip) => Some(AnimationVisibility::Always(Some(clip))),
                            None if translation_depth == 0 => {
                                Some(AnimationVisibility::Always(Some(bounds)))
                            }
                            None => Some(AnimationVisibility::Always(None)),
                        },
                        1 => {
                            let transform = transforms[0];
                            match fixed_clips.last() {
                                Some(clip) if clip.is_empty() => None,
                                Some(&clip) => {
                                    if translation_depth > 0 {
                                        match layer_clips.last() {
                                            Some(&layer_clip) if !layer_clip.is_empty() => {
                                                Some(AnimationVisibility::Clipped {
                                                    bounds: layer_clip,
                                                    clip,
                                                    transform,
                                                })
                                            }
                                            Some(_) => None,
                                            None => Some(AnimationVisibility::Always(Some(clip))),
                                        }
                                    } else {
                                        let effective_bounds = layer_clips
                                            .last()
                                            .map_or(bounds, |layer_clip| {
                                                bounds.intersect(layer_clip)
                                            });
                                        (!effective_bounds.is_empty()).then_some(
                                            AnimationVisibility::Clipped {
                                                bounds: effective_bounds,
                                                clip,
                                                transform,
                                            },
                                        )
                                    }
                                }
                                None => {
                                    if translation_depth > 0 {
                                        match layer_clips.last() {
                                            Some(&layer_clip) if !layer_clip.is_empty() => {
                                                Some(AnimationVisibility::Always(Some(layer_clip)))
                                            }
                                            Some(_) => None,
                                            None => Some(AnimationVisibility::Always(None)),
                                        }
                                    } else {
                                        let effective_bounds = layer_clips
                                            .last()
                                            .map_or(bounds, |layer_clip| {
                                                bounds.intersect(layer_clip)
                                            });
                                        (!effective_bounds.is_empty()).then_some(
                                            AnimationVisibility::Always(Some(effective_bounds)),
                                        )
                                    }
                                }
                            }
                        }
                        _ => {
                            let transform = transforms[0];
                            match fixed_clips.last() {
                                Some(clip) if clip.is_empty() => None,
                                Some(&clip) => match layer_clips.last() {
                                    Some(&layer_clip) if !layer_clip.is_empty() => {
                                        Some(AnimationVisibility::Clipped {
                                            bounds: layer_clip,
                                            clip,
                                            transform,
                                        })
                                    }
                                    Some(_) => None,
                                    None => Some(AnimationVisibility::Always(Some(clip))),
                                },
                                None => match layer_clips.last() {
                                    Some(&layer_clip) if !layer_clip.is_empty() => {
                                        Some(AnimationVisibility::Always(Some(layer_clip)))
                                    }
                                    Some(_) => None,
                                    None => Some(AnimationVisibility::Always(None)),
                                },
                            }
                        }
                    };
                    if let Some(visibility) = visibility {
                        for entry in animation_stack.iter_mut().flatten() {
                            extend_visibility(&mut entry.2, visibility);
                        }
                        for entry in translation_stack.iter_mut().flatten() {
                            extend_visibility(&mut entry.1, visibility);
                        }
                    }
                }
                PaintOperation::PushClip(bounds) => {
                    let mut bounds = *bounds;
                    bounds.origin += delta;
                    push_intersected_clip(&mut fixed_clips, bounds);
                    clip_kinds.push(ClipKind::Fixed);
                }
                PaintOperation::PopClip => {
                    pop_tracked_clip(&mut clip_kinds, &mut fixed_clips, &mut layer_clips);
                }
                PaintOperation::BeginOpacity(animation) => {
                    animation_stack.push(
                        animation
                            .span()
                            .map(|(start, end)| (start, end, None)),
                    );
                }
                PaintOperation::EndOpacity => {
                    if let Some(Some((start, end, Some(visibility)))) = animation_stack.pop() {
                        push_tracked_animation(&mut animations, start, end, visibility);
                    }
                }
                PaintOperation::BeginTranslation {
                    animation, clip, ..
                } => {
                    let mut clip = *clip;
                    clip.origin += delta;
                    match transforms.len() {
                        0 => {
                            push_intersected_clip(&mut fixed_clips, clip);
                            clip_kinds.push(ClipKind::Fixed);
                        }
                        1 => {
                            push_intersected_clip(&mut layer_clips, clip);
                            clip_kinds.push(ClipKind::FirstLayer);
                        }
                        _ => clip_kinds.push(ClipKind::Deeper),
                    }
                    translation_depth += 1;
                    translation_stack.push(
                        (!animation.duration.is_zero()).then(|| (animation.clone(), None)),
                    );
                }
                PaintOperation::EndTranslation => {
                    translation_depth = translation_depth.saturating_sub(1);
                    pop_tracked_clip(&mut clip_kinds, &mut fixed_clips, &mut layer_clips);
                    if let Some(Some((animation, Some(visibility)))) = translation_stack.pop() {
                        translations.push(TrackedTranslation {
                            animation,
                            visibility,
                        });
                    }
                }
                PaintOperation::BeginRotation { animation, center } => {
                    rotation_centers.push(*center + delta);
                    animation_stack.push(
                        (!animation.duration.is_zero()).then_some((animation.start, None, None)),
                    );
                }
                PaintOperation::EndRotation => {
                    rotation_centers.pop();
                    if let Some(Some((start, end, Some(visibility)))) = animation_stack.pop() {
                        push_tracked_animation(&mut animations, start, end, visibility);
                    }
                }
                PaintOperation::BeginScrollLayer {
                    id,
                    viewport,
                    nested,
                } => {
                    let mut shifted_viewport = *viewport;
                    shifted_viewport.origin += delta;
                    match transforms.len() {
                        0 => {
                            push_intersected_clip(&mut fixed_clips, shifted_viewport);
                            clip_kinds.push(ClipKind::Fixed);
                        }
                        1 => {
                            push_intersected_clip(&mut layer_clips, shifted_viewport);
                            clip_kinds.push(ClipKind::FirstLayer);
                        }
                        _ => clip_kinds.push(ClipKind::Deeper),
                    }
                    let horizontal = nested.is_some_and(|nested| nested.horizontal);
                    transforms.push(VisibilityTransform {
                        layer: *id,
                        scale: -1.,
                        horizontal,
                    });
                    let parent = layer_stack
                        .last()
                        .copied()
                        .flatten()
                        .map(|ix| layers[ix].id);
                    // Nested layers come from the operations, so rows replayed from an earlier
                    // frame keep theirs.
                    let ix = match nested {
                        Some(nested) => {
                            layers.push(ScrollLayerFrame {
                                id: *id,
                                viewport: shifted_viewport,
                                parent,
                                scroll_top: nested.scroll_top,
                                max_scroll: nested.max_scroll,
                                line_height: nested.line_height,
                                non_fast: Vec::new(),
                                occluders: Vec::new(),
                                painted_margin: Some(nested.painted_margin),
                                horizontal: nested.horizontal,
                            });
                            Some(layers.len() - 1)
                        }
                        None => layers.iter().position(|layer| layer.id == *id),
                    };
                    if let Some(ix) = ix {
                        layers[ix].parent = parent;
                    }
                    layer_stack.push(ix);
                }
                PaintOperation::EndScrollLayer => {
                    layer_stack.pop();
                    transforms.pop();
                    pop_tracked_clip(&mut clip_kinds, &mut fixed_clips, &mut layer_clips);
                }
                PaintOperation::BeginScrollThumb { layer, ratio } => {
                    transforms.push(VisibilityTransform {
                        layer: *layer,
                        scale: *ratio,
                        horizontal: false,
                    });
                }
                PaintOperation::EndScrollThumb => {
                    transforms.pop();
                }
                PaintOperation::NonFastScrollRegion(bounds) => {
                    if let Some(&Some(ix)) = layer_stack.last() {
                        let mut bounds = *bounds;
                        bounds.origin += delta;
                        layers[ix].non_fast.push(bounds);
                    }
                }
                PaintOperation::StartLayer(_) | PaintOperation::EndLayer => {}
            }
        }
        Self {
            operations,
            layers,
            animations,
            translations,
            sampled_at,
            scale_factor,
            damage,
            base: OnceLock::new(),
        }
    }
}

#[derive(Default)]
struct LayerScroll {
    /// Scrolled by the compositor and not yet taken by the main thread, positive downwards.
    unsent: f32,
    /// Taken by the main thread and not yet part of a commit.
    in_flight: f32,
    glide: Option<SmoothScroll>,
    /// A glide waiting for the main thread to paint past the current margin.
    waiting_for_paint: bool,
}

impl LayerScroll {
    /// How far the compositor draws the layer past its committed position, in whole pixels.
    fn shift(&self) -> f32 {
        (self.in_flight + self.unsent).round()
    }
}

struct WheelEvent {
    at: Instant,
    delta: i16,
    horizontal: bool,
    handled: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct CommitDamage {
    pub rects: SmallVec<[Bounds<ScaledPixels>; 4]>,
    /// Row raster bounds are in main-thread coordinates, not an independently shifted layer's.
    pub unshifted_only: bool,
}

#[derive(Clone, Debug, Default)]
enum PendingDamage {
    None,
    Region(CommitDamage),
    #[default]
    Full,
}

impl PendingDamage {
    fn merge(&mut self, damage: Option<&CommitDamage>) {
        match (self, damage) {
            (slot @ Self::None, Some(regions)) => {
                if !regions.rects.is_empty() {
                    *slot = Self::Region(regions.clone());
                }
            }
            (Self::Region(existing), Some(regions)) => {
                existing.unshifted_only |= regions.unshifted_only;
                for &region in &regions.rects {
                    push_coalesced_rect(&mut existing.rects, region);
                }
            }
            (Self::Full, Some(_)) => {}
            (slot, None) => *slot = Self::Full,
        }
    }
}

#[derive(Default)]
struct CompositorState {
    commit: Option<Arc<CompositorCommit>>,
    layers: FxHashMap<ScrollLayerId, LayerScroll>,
    raw_wheel: VecDeque<WheelEvent>,
    window_wheel: VecDeque<WheelEvent>,
    latch: Option<WheelLatch>,
    /// The scroll layer shifts and animation time of the last frame the compositor drew.
    presented: Option<(SmallVec<[(ScrollLayerId, f32); 2]>, Instant)>,
    /// Only compositor submissions record the exact animation sample of the displayed commit.
    can_reuse_sample: bool,
    /// Unpresented main-thread commit damage relative to the last presented frame.
    pending_damage: PendingDamage,
    /// Commit damage accumulated while a compositor draw is in flight, so a concurrent
    /// main-thread commit keeps localized damage instead of forcing a full redraw next vsync.
    damage_while_drawing: Option<PendingDamage>,
    /// Monotonic counter incremented on each vsync tick.
    tick_generation: u64,
    /// The `tick_generation` the compositor has claimed to draw or already presented, used to
    /// prevent a duplicate main-thread present within the same vsync.
    compositor_active_generation: Option<u64>,
    /// Set when the main thread left a frame for the compositor to present.
    present_requested: bool,
    last_tick: Option<Instant>,
    last_scroll: Option<Instant>,
    /// When either thread last successfully submitted a frame, for `GPUI_COMPOSITOR_STATS`.
    last_present: Option<Instant>,
    /// Whether a glide was running at the last tick, so a frame was due after it.
    frame_due: bool,
    stats: Stats,
}

/// What `GPUI_COMPOSITOR_STATS` logs, summed over about a second so the log keeps whole scenes.
#[derive(Default)]
struct Stats {
    since: Option<std::time::Instant>,
    frames: u32,
    scrolled_frames: u32,
    compose: Duration,
    compose_max: Duration,
    base_builds: u32,
    base_build: Duration,
    base_build_max: Duration,
    frame_compose: Duration,
    frame_compose_max: Duration,
    composition: ComposeStats,
    /// Wheel notches by where they went: a scroller nested in a list, a list, the main thread.
    wheel_nested: u32,
    wheel_list: u32,
    wheel_main: u32,
    /// Nested glides cut short at the edge of what was painted.
    painted_edge_stops: u32,
    handed_back: f32,
    hand_backs: u32,
    dropped: u32,
    /// Vsyncs while a glide ran, those after which nothing was presented (as Chromium counts
    /// delayed frames), ticks that found the renderer busy, and frames the main thread presented.
    scroll_vsyncs: u32,
    missed: u32,
    renderer_busy: u32,
    main_presents: u32,
}

impl Stats {
    fn report_if_due(&mut self) {
        let since = *self.since.get_or_insert_with(std::time::Instant::now);
        if since.elapsed() < Duration::from_secs(1) {
            return;
        }
        let ms = |duration: Duration| duration.as_secs_f64() * 1000.;
        log::info!(
            "compositor: {} frames ({} scrolled), compose avg {:.2} ms max {:.2} ms; wheel {} nested {} list {} main, {} painted-edge stops; handed back {:.0} px in {} steps, {} dropped; scroll {} vsyncs, {} missed, {} renderer busy, {} main presents; window {:.0} ms",
            self.frames,
            self.scrolled_frames,
            ms(self.compose) / f64::from(self.frames.max(1)),
            ms(self.compose_max),
            self.wheel_nested,
            self.wheel_list,
            self.wheel_main,
            self.painted_edge_stops,
            self.handed_back,
            self.hand_backs,
            self.dropped,
            self.scroll_vsyncs,
            self.missed,
            self.renderer_busy,
            self.main_presents,
            ms(since.elapsed()),
        );
        if self.frames > 0 {
            log::info!(
                "compositor phases: {} frames, base builds {}, build avg {:.2} ms max {:.2} ms; frame compose avg {:.2} ms max {:.2} ms; dynamic primitives {}, culled {}; path vertices {}, culled {}",
                self.frames,
                self.base_builds,
                ms(self.base_build) / f64::from(self.base_builds.max(1)),
                ms(self.base_build_max),
                ms(self.frame_compose) / f64::from(self.frames),
                ms(self.frame_compose_max),
                self.composition.dynamic_primitives,
                self.composition.culled_primitives,
                self.composition.path_tiles,
                self.composition.culled_path_tiles,
            );
        }
        *self = Self {
            since: Some(std::time::Instant::now()),
            ..Self::default()
        };
    }
}

/// Shared between a window on the main thread and the platform's compositor thread.
#[derive(Default)]
pub struct WindowCompositor {
    state: Mutex<CompositorState>,
}

impl WindowCompositor {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Replaces the frame the compositor draws from. Scroll the main thread took is now part of
    /// it, so only what the compositor scrolled since stays as a shift.
    pub(crate) fn commit(&self, commit: CompositorCommit) {
        let mut state = self.state.lock();
        let state = &mut *state;
        state
            .layers
            .retain(|id, _| commit.layers.iter().any(|layer| layer.id == *id));
        let mut baked_in_flight = SmallVec::<[(ScrollLayerId, f32); 2]>::new();
        for layer in &commit.layers {
            if *STATS_ENABLED && let Some(margin) = layer.painted_margin {
                let previous = state.commit.as_ref().and_then(|commit| {
                    commit
                        .layers
                        .iter()
                        .find(|previous| previous.id == layer.id)
                });
                if previous.is_none_or(|previous| {
                    previous.painted_margin != layer.painted_margin
                        || previous.viewport.size != layer.viewport.size
                }) {
                    log::info!(
                        "compositor layer: {} viewport {:.0}x{:.0} px, prepared +/- {:.0} px, max scroll {:.0} px",
                        layer.id,
                        layer.viewport.size.width.0,
                        layer.viewport.size.height.0,
                        margin,
                        layer.max_scroll,
                    );
                }
            }
            let scroll = state.layers.entry(layer.id).or_default();
            if scroll.in_flight != 0. {
                baked_in_flight.push((layer.id, scroll.in_flight));
            }
            scroll.in_flight = 0.;
            scroll.waiting_for_paint = false;
            clamp_unsent(scroll, layer);
        }
        let layers_match_previous = state.commit.as_ref().is_some_and(|previous| {
            previous.layers.len() == commit.layers.len()
                && commit
                    .layers
                    .iter()
                    .all(|layer| previous.layers.iter().any(|prev| prev.id == layer.id))
        });
        let layers_match = state.presented.as_ref().is_some_and(|(presented, _)| {
            presented.len() == commit.layers.len()
                && commit
                    .layers
                    .iter()
                    .all(|layer| presented.iter().any(|(id, _)| *id == layer.id))
        });
        let mut fractional_scroll_damage = CommitDamage {
            rects: SmallVec::new(),
            unshifted_only: false,
        };
        if layers_match {
            if let Some((presented, _)) = state.presented.as_mut() {
                for (id, shift) in presented.iter_mut() {
                    let scroll_delta = state
                        .commit
                        .as_ref()
                        .and_then(|previous| {
                            let old_layer = previous.layers.iter().find(|layer| layer.id == *id)?;
                            let new_layer = commit.layers.iter().find(|layer| layer.id == *id)?;
                            Some((new_layer.scroll_top - old_layer.scroll_top, new_layer.viewport))
                        })
                        .or_else(|| {
                            baked_in_flight
                                .iter()
                                .find(|(baked_id, _)| baked_id == id)
                                .and_then(|(_, baked)| {
                                    let new_layer =
                                        commit.layers.iter().find(|layer| layer.id == *id)?;
                                    Some((*baked, new_layer.viewport))
                                })
                        });
                    if let Some((delta, viewport)) = scroll_delta {
                        if (delta - delta.round()).abs() >= 0.01 {
                            push_coalesced_rect(&mut fractional_scroll_damage.rects, viewport);
                        }
                        *shift = (*shift - delta).round();
                    }
                }
            }
            state.pending_damage.merge(commit.damage.as_ref());
            if !fractional_scroll_damage.rects.is_empty() {
                state.pending_damage.merge(Some(&fractional_scroll_damage));
            }
        } else {
            state.pending_damage = PendingDamage::Full;
        }
        if let Some(drawing_damage) = state.damage_while_drawing.as_mut() {
            if layers_match_previous {
                drawing_damage.merge(commit.damage.as_ref());
                if !fractional_scroll_damage.rects.is_empty() {
                    drawing_damage.merge(Some(&fractional_scroll_damage));
                }
            } else {
                *drawing_damage = PendingDamage::Full;
            }
        }
        // Retry on the compositor if the main thread cannot present the new commit.
        state.present_requested = true;
        state.can_reuse_sample = false;
        state.commit = Some(Arc::new(commit));
    }

    /// Drops the committed frame, e.g. when the main thread draws without composited content or
    /// the textures it refers to were lost with the GPU device.
    pub fn clear(&self) {
        let mut state = self.state.lock();
        state.commit = None;
        state.layers.clear();
        state.presented = None;
        state.pending_damage = PendingDamage::Full;
        state.damage_while_drawing = None;
        state.compositor_active_generation = None;
        state.present_requested = false;
        state.last_scroll = None;
    }

    /// The latest wheel or glide step, including input handled without the main thread.
    pub(crate) fn last_scroll_time(&self) -> Option<Instant> {
        self.state.lock().last_scroll
    }

    /// Takes the scroll the compositor did since the main thread last asked, in device pixels.
    /// It stays drawn as a shift until a commit includes it or [`Self::discard_in_flight`].
    /// `for_input` stops glides and synchronizes every layer before a pointer press or release.
    pub(crate) fn take_scroll(&self, for_input: bool) -> SmallVec<[(ScrollLayerId, f32); 2]> {
        let mut state = self.state.lock();
        let state = &mut *state;
        let mut taken = SmallVec::new();
        for (id, scroll) in &mut state.layers {
            if for_input {
                scroll.glide = None;
                scroll.waiting_for_paint = false;
            }
            let painted_margin = state.commit.as_ref().and_then(|commit| {
                commit
                    .layers
                    .iter()
                    .find(|layer| layer.id == *id)
                    .and_then(|layer| layer.painted_margin)
            });
            let due = painted_margin
                .is_none_or(|margin| scroll.glide.is_none() || scroll.unsent.abs() >= margin / 2.);
            if scroll.unsent != 0. && due {
                // During an active glide, hand the main thread whole device pixels so its list
                // scroll aligns with the compositor's rounded shift and preserves `Present1`
                // scroll blits without forcing whole-list commit damage.
                let delta = if !for_input && scroll.glide.is_some() {
                    scroll.unsent.trunc()
                } else {
                    scroll.unsent
                };
                if delta != 0. {
                    scroll.in_flight += delta;
                    taken.push((*id, delta));
                    scroll.unsent -= delta;
                }
            }
        }
        if for_input && *STATS_ENABLED && !taken.is_empty() {
            log::info!("compositor input sync: {} layers", taken.len());
        }
        taken
    }

    /// The main thread couldn't apply the scroll it took for `id`; stop drawing it.
    pub(crate) fn discard_in_flight(&self, id: ScrollLayerId) {
        if let Some(scroll) = self.state.lock().layers.get_mut(&id) {
            scroll.in_flight = 0.;
        }
    }

    /// A shifted layer, an active glide, a translation, or a vsync the compositor already
    /// claimed or presented leaves presenting to the compositor. So does presenting a cached
    /// frame whose opacity or rotation has advanced since the main thread drew it.
    pub(crate) fn take_present(&self, replaying_frame: bool) -> bool {
        let mut state = self.state.lock();
        let state = &mut *state;
        let Some(commit) = state.commit.as_ref() else {
            return false;
        };
        let shifted = state.layers.values().any(|scroll| scroll.shift() != 0.);
        let gliding = state
            .layers
            .values()
            .any(|scroll| scroll.glide.is_some() && !scroll.waiting_for_paint);
        let needs_compositor_sample = shifted
            || gliding
            || commit.translations.iter().any(|translation| {
                translation.visibility.is_visible(&[])
                    && translation
                        .animation
                        .end()
                        .is_none_or(|end| commit.sampled_at < end)
            })
            || (replaying_frame
                && commit.animations.iter().any(|animation| {
                    animation.visibility.is_visible(&[])
                        && animation.end.is_none_or(|end| commit.sampled_at < end)
                        && animation.start <= Instant::now()
                }));
        if needs_compositor_sample {
            state.present_requested = true;
            return true;
        }
        state.compositor_active_generation == Some(state.tick_generation)
    }

    /// Reconciles main-thread damage with any unpresented compositor damage or active animations,
    /// returning the combined presentation damage or `None` when the full window must be drawn.
    pub(crate) fn main_present_damage(
        &self,
        main_damage: Option<PresentDamage>,
    ) -> Option<PresentDamage> {
        let mut damage = main_damage?;
        let state = self.state.lock();
        let Some(commit) = state.commit.as_ref() else {
            return Some(damage);
        };
        let scroll = damage.scroll;
        let push_rect = |dirty_rects: &mut SmallVec<[Bounds<ScaledPixels>; 4]>,
                         rect: Bounds<ScaledPixels>| {
            if rect.is_empty() {
                return;
            }
            push_coalesced_rect(dirty_rects, rect);
            if let Some(scroll) = scroll {
                let mut ghost = rect;
                ghost.origin += scroll.offset;
                push_coalesced_rect(dirty_rects, ghost.intersect(&scroll.rect));
            }
        };
        match &state.pending_damage {
            PendingDamage::None => {}
            PendingDamage::Region(regions) => {
                if regions.unshifted_only && state.presented.as_ref().is_none_or(|(shifts, _)| {
                    shifts.iter().any(|(_, shift)| *shift != 0.)
                }) {
                    return None;
                }
                for &region in &regions.rects {
                    push_rect(&mut damage.dirty_rects, region);
                }
            }
            PendingDamage::Full => return None,
        }
        // `main_presented()` resets recorded layer shifts to zero, so any layer that was last
        // presented with a non-zero shift must also lie within `damage` (and invalidates a
        // main-thread scroll blit because the previous frame did not sit at shift 0).
        if let Some((presented_shifts, _)) = &state.presented {
            for &(layer_id, prev_shift) in presented_shifts {
                if prev_shift != 0. {
                    let layer = commit.layers.iter().find(|layer| layer.id == layer_id)?;
                    if !layer.viewport.is_empty() {
                        if let Some(blit) = damage.scroll.take() {
                            // The shifted layer can be a nested scroller, smaller than the blit.
                            push_coalesced_rect(&mut damage.dirty_rects, blit.rect);
                        }
                        push_coalesced_rect(&mut damage.dirty_rects, layer.viewport);
                    }
                }
            }
        }
        // `main_presented()` advances `presented_at` to now, so any animation that changed since
        // the previous present must also lie within `damage` (or force a full-window draw).
        let previous_at = state.presented.as_ref().map(|(_, at)| *at);
        let now = Instant::now();
        for animation in &commit.animations {
            if animation.start <= now
                && previous_at.is_none_or(|prev| animation.end.is_none_or(|end| prev < end))
            {
                let visible = animation.visibility.unshifted_bounds()?;
                push_rect(&mut damage.dirty_rects, visible);
            }
        }
        for translation in &commit.translations {
            if previous_at.is_none_or(|prev| {
                translation
                    .animation
                    .end()
                    .is_none_or(|end| prev < end)
            }) {
                let visible = translation.visibility.unshifted_bounds()?;
                push_rect(&mut damage.dirty_rects, visible);
            }
        }
        Some(damage)
    }

    /// Records a main-thread frame only after the platform successfully submits it.
    pub fn main_presented(&self) {
        let mut state = self.state.lock();
        let Some(commit) = state.commit.as_ref() else {
            return;
        };
        let unshifted = commit.layers.iter().map(|layer| (layer.id, 0.)).collect();
        let now = Instant::now();
        state.presented = Some((unshifted, now));
        state.can_reuse_sample = false;
        state.pending_damage = PendingDamage::None;
        state.damage_while_drawing = None;
        state.present_requested = false;
        if *STATS_ENABLED {
            state.last_present = Some(now);
            state.stats.main_presents += u32::from(state.frame_due);
        }
    }

    /// Counts a tick whose frame wasn't drawn because the main thread held the renderer.
    pub fn renderer_busy(&self) {
        let mut state = self.state.lock();
        state.present_requested = true;
        state.compositor_active_generation = None;
        state.damage_while_drawing = None;
        if *STATS_ENABLED {
            state.stats.renderer_busy += 1;
        }
    }

    /// Handles a wheel notch over the window at `position` (device pixels) if it lands on a
    /// composited layer. Both input paths report every notch; the second copy gets the first's
    /// answer. Returns whether the compositor scrolled, so the caller must drop the event.
    /// `delta` is positive towards the top, or with `horizontal` towards the left.
    pub fn wheel(
        &self,
        source: WheelSource,
        position: Point<ScaledPixels>,
        delta: i16,
        horizontal: bool,
        lines_per_notch: f32,
    ) -> bool {
        let now = Instant::now();
        let mut state = self.state.lock();
        let state = &mut *state;
        for queue in [&mut state.raw_wheel, &mut state.window_wheel] {
            while queue
                .front()
                .is_some_and(|event| now.saturating_duration_since(event.at) > WHEEL_PAIRING_WINDOW)
            {
                queue.pop_front();
            }
        }
        let (own, other) = match source {
            WheelSource::Raw => (&mut state.raw_wheel, &mut state.window_wheel),
            WheelSource::Window => (&mut state.window_wheel, &mut state.raw_wheel),
        };
        if let Some(ix) = other
            .iter()
            .position(|event| event.delta == delta && event.horizontal == horizontal)
        {
            return other.remove(ix).is_some_and(|event| event.handled);
        }
        let nested = state.commit.as_ref().and_then(|commit| {
            scroll_layer_at(
                commit,
                &mut state.layers,
                &mut state.latch,
                now,
                position,
                delta,
                horizontal,
                lines_per_notch,
            )
        });
        if *STATS_ENABLED {
            let stats = &mut state.stats;
            match nested {
                Some(true) => stats.wheel_nested += 1,
                Some(false) => stats.wheel_list += 1,
                None => stats.wheel_main += 1,
            }
            stats.report_if_due();
        }
        let handled = nested.is_some();
        if handled {
            state.last_scroll = Some(now);
        }
        own.push_back(WheelEvent {
            at: now,
            delta,
            horizontal,
            handled,
        });
        handled
    }

    /// Advances wheel glides to `now`. Returns whether the frame to draw now differs from the
    /// last one the compositor presented.
    pub fn tick(&self, now: Instant) -> bool {
        let mut state = self.state.lock();
        let state = &mut *state;
        state.tick_generation = state.tick_generation.wrapping_add(1);
        let Some(commit) = state.commit.clone() else {
            state.last_tick = Some(now);
            return false;
        };
        let previous_tick = state.last_tick;
        let dt = previous_tick
            .map_or(1. / 60., |last| {
                now.saturating_duration_since(last).as_secs_f32()
            })
            .min(0.1);
        state.last_tick = Some(now);
        if *STATS_ENABLED {
            let presented_since = |tick: Instant| state.last_present.is_some_and(|at| at > tick);
            if state.frame_due && previous_tick.is_some_and(|tick| !presented_since(tick)) {
                state.stats.missed += 1;
            }
            state.frame_due = state.layers.values().any(|scroll| scroll.glide.is_some());
            state.stats.scroll_vsyncs += u32::from(state.frame_due);
        }
        for layer in &commit.layers {
            if let Some(scroll) = state.layers.get_mut(&layer.id) {
                if scroll.glide.is_some() {
                    state.last_scroll = Some(now);
                }
                state.stats.painted_edge_stops += u32::from(advance_glide(scroll, layer, dt));
            }
        }
        let shifts = shifts(&commit, &state.layers);
        // A frame the main thread presented since the last vsync already shows the animation.
        // Opacity holds still before an animation starts, e.g. a fade scheduled for later.
        let due = |start: Instant, end: Option<Instant>| {
            start <= now
                && state.presented.as_ref().is_none_or(|(_, presented_at)| {
                    end.is_none_or(|end| *presented_at < end)
                        && previous_tick.is_none_or(|tick| *presented_at <= tick)
                })
        };
        // A translation no frame has shown yet starts with this one.
        let animating = commit.animations.iter().any(|animation| {
            animation.visibility.is_visible(&shifts) && due(animation.start, animation.end)
        }) || commit.translations.iter().any(|translation| {
            translation.visibility.is_visible(&shifts)
                && translation
                    .animation
                    .start
                    .get()
                    .is_none_or(|start| due(start, translation.animation.end()))
        });
        let moved = state.presented.as_ref().map_or(
            shifts.iter().any(|(_, shift)| *shift != 0.),
            |(presented, _)| *presented != shifts,
        );
        let requested = std::mem::take(&mut state.present_requested);
        if requested || moved {
            state.can_reuse_sample = false;
        }
        let should_draw = requested || moved || animating;
        if should_draw {
            state.compositor_active_generation = Some(state.tick_generation);
        }
        should_draw
    }

    /// Composes the frame sampled at `now` and submits it through `present`.
    /// When `partial_viewport` is `Some((width, height))` and damage is localized, `present`
    /// receives the dirty rectangles (and optional scroll blit) in device pixels and `Scene`
    /// contains only primitives intersecting those dirty rectangles. The callback returns whether
    /// the platform successfully submitted the frame.
    pub fn draw(
        &self,
        now: Instant,
        partial_viewport: Option<(u32, u32)>,
        present: impl FnOnce(&Scene, Option<&PresentDamage>) -> bool,
    ) {
        let (commit, shifts, tick_generation, previous_presented, pending_damage, can_reuse_sample) = {
            let mut state = self.state.lock();
            let Some(commit) = state.commit.clone() else {
                return;
            };
            let shifts = shifts(&commit, &state.layers);
            state.damage_while_drawing = Some(PendingDamage::None);
            (
                commit,
                shifts,
                state.tick_generation,
                state.presented.clone(),
                state.pending_damage.clone(),
                state.can_reuse_sample && !state.present_requested,
            )
        };
        let stats_enabled = *STATS_ENABLED;
        let started = stats_enabled.then(std::time::Instant::now);
        let mut build_elapsed = None;
        let base = commit.base.get_or_init(|| {
            let started = stats_enabled.then(std::time::Instant::now);
            let base = ComposeBase::new(&commit.operations);
            build_elapsed = started.map(|started| started.elapsed());
            base
        });
        let compose_started = stats_enabled.then(std::time::Instant::now);
        let shift = |id| {
            shifts
                .iter()
                .find_map(|(layer, shift)| (*layer == id).then_some(*shift))
                .unwrap_or(0.)
        };
        let previous_shift_fn = |id| {
            previous_presented
                .as_ref()
                .and_then(|(prev_shifts, _)| {
                    prev_shifts
                        .iter()
                        .find_map(|(layer, shift)| (*layer == id).then_some(*shift))
                })
                .unwrap_or(0.)
        };
        let partial_compose = match (partial_viewport, &previous_presented, &pending_damage) {
            (Some(viewport_size), Some((previous_shifts, previous_time)), PendingDamage::None) => {
                Some(PartialCompose {
                    can_skip_unchanged: can_reuse_sample && *previous_shifts == shifts,
                    previous_shift: &previous_shift_fn,
                    previous_time: *previous_time,
                    base_damage: &[],
                    viewport_size,
                })
            }
            (
                Some(viewport_size),
                Some((previous_shifts, previous_time)),
                PendingDamage::Region(base_damage),
            ) if !base_damage.unshifted_only
                || previous_shifts.iter().chain(&shifts).all(|(_, shift)| *shift == 0.) =>
            {
                Some(PartialCompose {
                    can_skip_unchanged: false,
                    previous_shift: &previous_shift_fn,
                    previous_time: *previous_time,
                    base_damage: &base_damage.rects,
                    viewport_size,
                })
            }
            _ => None,
        };
        // Keep the per-primitive counters out of the normal rendering path.
        let composed = if stats_enabled {
            base.compose::<true>(shift, now, partial_compose)
        } else {
            base.compose::<false>(shift, now, partial_compose)
        };
        let Some((scene, damage, composition)) = composed else {
            let mut state = self.state.lock();
            state.damage_while_drawing = None;
            if state
                .commit
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &commit))
            {
                state.presented = Some((shifts, now));
            }
            if state.compositor_active_generation == Some(tick_generation) {
                state.compositor_active_generation = None;
            }
            return;
        };
        let compose_elapsed = compose_started.map(|started| started.elapsed());
        let elapsed = started.map(|started| started.elapsed());
        if !present(&scene, damage.as_ref()) {
            let mut state = self.state.lock();
            state.present_requested = true;
            state.damage_while_drawing = None;
            if state.compositor_active_generation == Some(tick_generation) {
                state.compositor_active_generation = None;
            }
            return;
        }
        // A translation starts with the first frame shown with it, which sampled it at its start.
        for translation in &commit.translations {
            if translation.visibility.is_visible(&shifts) {
                translation.animation.start.resolve(now);
            }
        }
        let scrolled = shifts.iter().any(|(_, shift)| *shift != 0.);
        let mut state = self.state.lock();
        let drawing_damage = state.damage_while_drawing.take();
        if state
            .commit
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &commit))
        {
            state.presented = Some((shifts, now));
            state.can_reuse_sample = true;
            state.pending_damage = PendingDamage::None;
            state.present_requested = false;
        } else if let Some(current) = state.commit.as_ref() {
            let layers_match = current.layers.len() == commit.layers.len()
                && current
                    .layers
                    .iter()
                    .all(|layer| commit.layers.iter().any(|old| old.id == layer.id));
            if layers_match {
                let remapped_shifts = current
                    .layers
                    .iter()
                    .map(|current_layer| {
                        let old_layer = commit
                            .layers
                            .iter()
                            .find(|old| old.id == current_layer.id);
                        let old_shift = shifts
                            .iter()
                            .find_map(|(id, shift)| (*id == current_layer.id).then_some(*shift))
                            .unwrap_or(0.);
                        let scroll_delta = old_layer
                            .map_or(0., |old| current_layer.scroll_top - old.scroll_top);
                        (current_layer.id, (old_shift - scroll_delta).round())
                    })
                    .collect();
                state.presented = Some((remapped_shifts, now));
                state.pending_damage = drawing_damage.unwrap_or(PendingDamage::Full);
            } else {
                state.presented = None;
                state.pending_damage = PendingDamage::Full;
            }
        } else {
            state.presented = None;
            state.pending_damage = PendingDamage::Full;
        }
        if tick_generation != 0 {
            state.compositor_active_generation = Some(tick_generation);
        }
        if let Some(elapsed) = elapsed {
            // A successful submission is not proof that the display scanned this frame out.
            state.last_present = Some(Instant::now());
            let stats = &mut state.stats;
            stats.frames += 1;
            stats.scrolled_frames += u32::from(scrolled);
            stats.compose += elapsed;
            stats.compose_max = stats.compose_max.max(elapsed);
            if let Some(elapsed) = build_elapsed {
                stats.base_builds += 1;
                stats.base_build += elapsed;
                stats.base_build_max = stats.base_build_max.max(elapsed);
            }
            if let Some(elapsed) = compose_elapsed {
                stats.frame_compose += elapsed;
                stats.frame_compose_max = stats.frame_compose_max.max(elapsed);
            }
            stats.composition.dynamic_primitives += composition.dynamic_primitives;
            stats.composition.culled_primitives += composition.culled_primitives;
            stats.composition.path_tiles += composition.path_tiles;
            stats.composition.culled_path_tiles += composition.culled_path_tiles;
            stats.report_if_due();
        }
    }

    /// Counts scroll handed back to the main thread for `GPUI_COMPOSITOR_STATS`.
    pub(crate) fn log_taken(&self, distance: f32, applied: bool) {
        if *STATS_ENABLED {
            let mut state = self.state.lock();
            let stats = &mut state.stats;
            stats.handed_back += distance.abs();
            stats.hand_backs += 1;
            stats.dropped += u32::from(!applied);
            stats.report_if_due();
        }
    }
}

fn shifts(
    commit: &CompositorCommit,
    layers: &FxHashMap<ScrollLayerId, LayerScroll>,
) -> SmallVec<[(ScrollLayerId, f32); 2]> {
    commit
        .layers
        .iter()
        .map(|layer| {
            let shift = layers.get(&layer.id).map_or(0., LayerScroll::shift);
            debug_assert!(
                layer
                    .painted_margin
                    .is_none_or(|margin| shift.abs() <= margin + 0.5)
            );
            (layer.id, shift)
        })
        .collect()
}

/// Queues a notch on the layer the current wheel sequence latched to, or else on the innermost
/// layer under `position` that can still move that way, else on the list holding it, as browsers
/// chain a wheel from a scroller at its end to the one around it only between sequences. Like
/// `ListState` does for its own wheel glide. Returns whether that layer is nested, or `None` when
/// the main thread must handle the notch.
fn scroll_layer_at(
    commit: &CompositorCommit,
    layers: &mut FxHashMap<ScrollLayerId, LayerScroll>,
    latch: &mut Option<WheelLatch>,
    now: Instant,
    position: Point<ScaledPixels>,
    delta: i16,
    horizontal: bool,
    lines_per_notch: f32,
) -> Option<bool> {
    // The layers under the pointer from the list inwards, each with how far up and left its
    // content is drawn, its enclosing layers' shifts included.
    let mut chain = SmallVec::<[(&ScrollLayerFrame, Point<ScaledPixels>); 2]>::new();
    let mut parent = None;
    let mut enclosing_shift = Point::default();
    loop {
        let Some(layer) = commit.layers.iter().find(|layer| {
            layer.parent == parent && moved_up(layer.viewport, enclosing_shift).contains(&position)
        }) else {
            break;
        };
        enclosing_shift += layer.shift_point(layers.get(&layer.id).map_or(0., LayerScroll::shift));
        chain.push((layer, enclosing_shift));
        parent = Some(layer.id);
    }
    let Some(&(list, _)) = chain.first() else {
        return None;
    };
    let in_non_fast = chain.iter().any(|(layer, drawn_up)| {
        layer
            .non_fast
            .iter()
            .any(|region| moved_up(*region, *drawn_up).contains(&position))
    });
    if in_non_fast
        || list
            .occluders
            .iter()
            .any(|region| region.contains(&position))
    {
        return None;
    }
    // A notch forward (positive) scrolls towards the top.
    let direction = -(delta as f32).signum();
    let slop = WHEEL_LATCH_SLOP * commit.scale_factor;
    let latched = latch
        .as_ref()
        .filter(|latch| {
            now.saturating_duration_since(latch.last_notch) <= WHEEL_LATCH_TIMEOUT
                && (position.x - latch.position.x).0.abs() <= slop
                && (position.y - latch.position.y).0.abs() <= slop
        })
        .and_then(|latch| {
            let (layer, _) = chain
                .iter()
                .find(|(layer, _)| layer.id == latch.layer && layer.horizontal == horizontal)?;
            let can_move = !layer.nested() || can_scroll(layer, layers.get(&layer.id), direction);
            // Turning back with nowhere to go ends the sequence, as Chromium does.
            (can_move || latch.direction == direction).then_some((*layer, can_move))
        });
    let (layer, can_move) = match latched {
        Some(latched) => latched,
        None => {
            let innermost = chain.iter().rev().map(|(layer, _)| *layer).find(|layer| {
                layer.horizontal == horizontal
                    && (!layer.nested() || can_scroll(layer, layers.get(&layer.id), direction))
            });
            // Sideways wheels over no sideways scroller are the main thread's.
            let layer = match innermost {
                Some(layer) => layer,
                None if horizontal => return None,
                None => list,
            };
            *latch = Some(WheelLatch {
                layer: layer.id,
                position,
                direction,
                last_notch: now,
            });
            (layer, true)
        }
    };
    if let Some(latch) = latch.as_mut() {
        latch.last_notch = now;
        latch.direction = direction;
    }
    // A latched scroller at its end swallows the notch instead of passing it on.
    if !can_move {
        return Some(layer.nested());
    }
    let scroll = layers.entry(layer.id).or_default();
    let distance = -(delta as f32 / 120.) * lines_per_notch * layer.line_height;
    match scroll.glide.as_mut() {
        Some(glide) if glide.remaining().0.signum() == distance.signum() => glide.add(distance),
        _ => {
            scroll.waiting_for_paint = false;
            scroll.glide = Some(SmoothScroll::new(distance, commit.scale_factor));
        }
    }
    Some(layer.nested())
}

fn moved_up(
    mut bounds: Bounds<ScaledPixels>,
    distance: Point<ScaledPixels>,
) -> Bounds<ScaledPixels> {
    bounds.origin -= distance;
    bounds
}

/// Whether `layer` can still move `direction` (positive downwards) past where its queued
/// scroll takes it.
fn can_scroll(layer: &ScrollLayerFrame, scroll: Option<&LayerScroll>, direction: f32) -> bool {
    const EDGE: f32 = 0.5;
    let target = layer.scroll_top
        + scroll.map_or(0., |scroll| {
            scroll.in_flight
                + scroll.unsent
                + scroll
                    .glide
                    .as_ref()
                    .map_or(0., |glide| glide.remaining().0)
        });
    if direction < 0. {
        target > EDGE
    } else {
        target < layer.max_scroll - EDGE
    }
}

/// Moves `scroll` along its glide by `dt` seconds, stopping at the layer's ends. Returns whether a
/// nested layer stopped at the edge of what was painted of it rather than of its content.
fn advance_glide(scroll: &mut LayerScroll, layer: &ScrollLayerFrame, dt: f32) -> bool {
    const SNAP_DISTANCE: f32 = 0.5;
    if scroll.waiting_for_paint {
        return false;
    }
    let Some(mut glide) = scroll.glide.take() else {
        return false;
    };
    let x = glide.remaining().0;
    glide.advance(dt);
    let mut new_x = glide.remaining().0;
    // At least one device pixel per frame, as the list's own glide does.
    if (x - new_x) * x.signum() < 1. {
        new_x = x - 1f32.min(x.abs()) * x.signum();
    }
    if new_x.abs() < SNAP_DISTANCE {
        new_x = 0.;
    }
    glide.set_remaining(new_x);
    let before = scroll.unsent;
    scroll.unsent += x - new_x;
    clamp_unsent(scroll, layer);
    let at_edge = ((scroll.unsent - before) - (x - new_x)).abs() > 0.01;
    let drawn_top = layer.scroll_top + scroll.in_flight + scroll.unsent;
    let needs_paint =
        at_edge && layer.nested() && drawn_top > 0.5 && drawn_top < layer.max_scroll - 0.5;
    if needs_paint {
        // Clamping to prepared pixels must not discard the rest of the wheel distance.
        glide.set_remaining(x - (scroll.unsent - before));
        scroll.waiting_for_paint = true;
    }
    if needs_paint || (!at_edge && new_x != 0.) {
        scroll.glide = Some(glide);
    }
    needs_paint
}

/// Keeps the drawn position within the committed content, and a nested scroller within what was
/// painted of it until the main thread paints more.
fn clamp_unsent(scroll: &mut LayerScroll, layer: &ScrollLayerFrame) {
    let top = layer.scroll_top + scroll.in_flight;
    let (mut min, mut max) = (0., layer.max_scroll.max(0.));
    if let Some(margin) = layer.painted_margin {
        min = (layer.scroll_top - margin).max(min);
        max = (layer.scroll_top + margin).min(max);
    }
    scroll.unsent = (top + scroll.unsent).clamp(min, max.max(min)) - top;
}
