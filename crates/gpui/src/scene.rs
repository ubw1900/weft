// todo("windows"): remove
#![cfg_attr(windows, allow(dead_code))]

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    AnimationStart, AtlasTextureId, AtlasTile, Background, BackgroundTag, Bounds, ContentMask,
    Corners, Edges, HitboxId, Hsla, LoopAnimation, NativeViewId, Path, PathTiles, Pixels, Point,
    Radians, ScaledPixels, ScrollLayerId, Size, TranslationAnimation, bounds_tree::BoundsTree,
    compositor::{NestedScroll, OpacityEffect},
    point,
};
use scheduler::Instant;
use smallvec::SmallVec;
use std::{
    fmt::Debug,
    iter::Peekable,
    ops::Range,
    slice,
    sync::{Arc, OnceLock},
};

#[expect(missing_docs)]
pub type DrawOrder = u32;

/// A boolean stored as a `u32` so that GPU-facing structs contain no
/// compiler-inserted padding bytes, which would be undefined behavior to
/// reinterpret as `&[u8]` when writing instance buffers. Guaranteed to be
/// `0` or `1` by construction; shaders read it as a `u32`/`uint`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct PaddedBool32(u32);

impl From<bool> for PaddedBool32 {
    fn from(value: bool) -> Self {
        PaddedBool32(value as u32)
    }
}

impl PaddedBool32 {
    /// The wrapped boolean.
    pub fn as_bool(self) -> bool {
        self.0 != 0
    }
}

/// A hardware scroll blit for partial presentation: copies pixels from `rect - offset` in the
/// previous frame to `rect` in the current frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollBlit {
    /// Destination rectangle in device pixels in the current frame.
    pub rect: Bounds<ScaledPixels>,
    /// Offset in device pixels from previous-frame source coordinates to current-frame coordinates.
    pub offset: Point<ScaledPixels>,
}

/// Dirty regions (and an optional hardware scroll blit) in device pixels for partial presentation.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PresentDamage {
    /// Regions in device pixels that must be cleared and redrawn.
    pub dirty_rects: SmallVec<[Bounds<ScaledPixels>; 4]>,
    /// Optional scroll blit to execute before redrawing `dirty_rects`.
    pub scroll: Option<ScrollBlit>,
}

/// Keeps touching scroll strips separate when their bounding box costs more pixels than both strips.
pub(crate) fn push_coalesced_rect(
    rects: &mut SmallVec<[Bounds<ScaledPixels>; 4]>,
    mut rect: Bounds<ScaledPixels>,
) {
    if rect.is_empty() {
        return;
    }
    let area = |bounds: &Bounds<ScaledPixels>| bounds.size.width.0 * bounds.size.height.0;
    loop {
        let nearby = rect.dilate(ScaledPixels(1.));
        let rect_area = area(&rect);
        let merge = rects.iter().enumerate().find_map(|(index, existing)| {
            if !nearby.intersects(existing) {
                return None;
            }
            let combined = rect.union(existing);
            (area(&combined) <= rect_area + area(existing)).then_some((index, combined))
        });
        let Some((index, combined)) = merge else {
            break;
        };
        rects.swap_remove(index);
        rect = combined;
    }
    rects.push(rect);
}

/// Returns whether `primitive` is a solid, unbordered, unrounded interior fill that completely
/// covers `viewport`, so vertically scrolling pixels inside `viewport` leaves it unchanged.
pub(crate) fn is_scroll_invariant_background(
    primitive: &Primitive,
    delta: Point<ScaledPixels>,
    clipped_bounds: Bounds<ScaledPixels>,
    viewport: Bounds<ScaledPixels>,
) -> bool {
    let Primitive::Quad(quad) = primitive else {
        return false;
    };
    if quad.background.tag != BackgroundTag::Solid {
        return false;
    }
    const EPSILON: f32 = 0.01;
    let viewport_left = viewport.origin.x.0;
    let viewport_top = viewport.origin.y.0;
    let viewport_right = viewport_left + viewport.size.width.0;
    let viewport_bottom = viewport_top + viewport.size.height.0;
    if clipped_bounds.origin.x.0 > viewport_left + EPSILON
        || clipped_bounds.origin.y.0 > viewport_top + EPSILON
        || clipped_bounds.origin.x.0 + clipped_bounds.size.width.0 < viewport_right - EPSILON
        || clipped_bounds.origin.y.0 + clipped_bounds.size.height.0 < viewport_bottom - EPSILON
    {
        return false;
    }
    let max_radius = quad
        .corner_radii
        .top_left
        .0
        .max(quad.corner_radii.top_right.0)
        .max(quad.corner_radii.bottom_right.0)
        .max(quad.corner_radii.bottom_left.0);
    let inner_left =
        quad.bounds.origin.x.0 + delta.x.0 + quad.border_widths.left.0.max(max_radius);
    let inner_top = quad.bounds.origin.y.0 + delta.y.0 + quad.border_widths.top.0.max(max_radius);
    let inner_right = quad.bounds.origin.x.0 + delta.x.0 + quad.bounds.size.width.0
        - quad.border_widths.right.0.max(max_radius);
    let inner_bottom = quad.bounds.origin.y.0 + delta.y.0 + quad.bounds.size.height.0
        - quad.border_widths.bottom.0.max(max_radius);
    inner_left <= viewport_left + EPSILON
        && inner_top <= viewport_top + EPSILON
        && inner_right >= viewport_right - EPSILON
        && inner_bottom >= viewport_bottom - EPSILON
}

#[derive(Clone, Copy)]
struct IntRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

fn subtract_int_rect(subject: IntRect, clip: IntRect, out: &mut SmallVec<[IntRect; 8]>) {
    if subject.left >= clip.right
        || subject.right <= clip.left
        || subject.top >= clip.bottom
        || subject.bottom <= clip.top
    {
        out.push(subject);
        return;
    }
    let inter_top = subject.top.max(clip.top);
    let inter_bottom = subject.bottom.min(clip.bottom);
    if subject.top < clip.top {
        out.push(IntRect {
            left: subject.left,
            top: subject.top,
            right: subject.right,
            bottom: clip.top,
        });
    }
    if subject.bottom > clip.bottom {
        out.push(IntRect {
            left: subject.left,
            top: clip.bottom,
            right: subject.right,
            bottom: subject.bottom,
        });
    }
    if subject.left < clip.left {
        out.push(IntRect {
            left: subject.left,
            top: inter_top,
            right: clip.left,
            bottom: inter_bottom,
        });
    }
    if subject.right > clip.right {
        out.push(IntRect {
            left: clip.right,
            top: inter_top,
            right: subject.right,
            bottom: inter_bottom,
        });
    }
}

/// Dilates, integer-snaps, and coalesces dirty rectangles against `viewport_size`.
/// Falls back to a full frame for empty, fragmented, or large damage regions.
pub(crate) fn normalize_dirty_rects(
    rects: &[Bounds<ScaledPixels>],
    viewport_size: (u32, u32),
) -> Option<SmallVec<[Bounds<ScaledPixels>; 4]>> {
    let width = viewport_size.0 as i32;
    let height = viewport_size.1 as i32;
    if width <= 0 || height <= 0 {
        return None;
    }
    let mut coalesced = SmallVec::<[Bounds<ScaledPixels>; 4]>::new();
    let mut disjoint = SmallVec::<[IntRect; 8]>::new();
    let mut pending = SmallVec::<[IntRect; 8]>::new();

    for &raw in rects {
        if raw.is_empty() {
            continue;
        }
        let dilated = raw.dilate(ScaledPixels(1.));
        let snapped = IntRect {
            left: (dilated.origin.x.0.floor() as i32).clamp(0, width),
            top: (dilated.origin.y.0.floor() as i32).clamp(0, height),
            right: ((dilated.origin.x.0 + dilated.size.width.0).ceil() as i32).clamp(0, width),
            bottom: ((dilated.origin.y.0 + dilated.size.height.0).ceil() as i32).clamp(0, height),
        };
        if snapped.left >= snapped.right || snapped.top >= snapped.bottom {
            continue;
        }
        push_coalesced_rect(
            &mut coalesced,
            Bounds {
                origin: point(
                    ScaledPixels(snapped.left as f32),
                    ScaledPixels(snapped.top as f32),
                ),
                size: Size {
                    width: ScaledPixels((snapped.right - snapped.left) as f32),
                    height: ScaledPixels((snapped.bottom - snapped.top) as f32),
                },
            },
        );

        pending.clear();
        pending.push(snapped);
        for &existing in &disjoint {
            let mut next = SmallVec::<[IntRect; 8]>::new();
            for piece in pending.drain(..) {
                subtract_int_rect(piece, existing, &mut next);
            }
            pending = next;
            if pending.is_empty() {
                break;
            }
        }
        disjoint.extend(pending.drain(..));
    }

    if disjoint.is_empty() || coalesced.len() > 16 {
        return None;
    }
    let dirty_area: u64 = disjoint
        .iter()
        .map(|rect| (rect.right - rect.left) as u64 * (rect.bottom - rect.top) as u64)
        .sum();
    let total_area = viewport_size.0 as u64 * viewport_size.1 as u64;
    // Partial redraw overhead isn't worthwhile once most of the window is dirty.
    if dirty_area * 4 >= total_area * 3 {
        return None;
    }
    Some(coalesced)
}

/// Computes the integer-aligned destination `scroll_rect` and initial newly-revealed `dirty_rects`
/// for a vertical scroll shift `dy` (device pixels, positive moves content down) within `viewport`.
pub(crate) fn compute_vertical_scroll_geometry(
    viewport: Bounds<ScaledPixels>,
    dy: i32,
    viewport_size: (u32, u32),
) -> Option<(Bounds<ScaledPixels>, SmallVec<[Bounds<ScaledPixels>; 4]>)> {
    if dy == 0 {
        return None;
    }
    let width = viewport_size.0 as f32;
    let height = viewport_size.1 as f32;
    if width <= 0. || height <= 0. {
        return None;
    }
    let left = viewport.origin.x.0.ceil().clamp(0., width);
    let top = viewport.origin.y.0.ceil().clamp(0., height);
    let right = (viewport.origin.x.0 + viewport.size.width.0)
        .floor()
        .clamp(0., width);
    let bottom = (viewport.origin.y.0 + viewport.size.height.0)
        .floor()
        .clamp(0., height);
    let inner_width = right - left;
    let inner_height = bottom - top;
    let abs_dy = dy.unsigned_abs() as f32;
    if inner_width <= 0. || inner_height <= abs_dy {
        return None;
    }

    let (scroll_rect, revealed) = if dy < 0 {
        (
            Bounds {
                origin: point(ScaledPixels(left), ScaledPixels(top)),
                size: Size {
                    width: ScaledPixels(inner_width),
                    height: ScaledPixels(inner_height - abs_dy),
                },
            },
            Bounds {
                origin: point(ScaledPixels(left), ScaledPixels(bottom - abs_dy)),
                size: Size {
                    width: ScaledPixels(inner_width),
                    height: ScaledPixels(abs_dy),
                },
            },
        )
    } else {
        (
            Bounds {
                origin: point(ScaledPixels(left), ScaledPixels(top + abs_dy)),
                size: Size {
                    width: ScaledPixels(inner_width),
                    height: ScaledPixels(inner_height - abs_dy),
                },
            },
            Bounds {
                origin: point(ScaledPixels(left), ScaledPixels(top)),
                size: Size {
                    width: ScaledPixels(inner_width),
                    height: ScaledPixels(abs_dy),
                },
            },
        )
    };

    let mut dirty_rects = SmallVec::<[Bounds<ScaledPixels>; 4]>::new();
    push_coalesced_rect(&mut dirty_rects, revealed);

    let outer_left = viewport.origin.x.0.floor().clamp(0., width);
    let outer_top = viewport.origin.y.0.floor().clamp(0., height);
    let outer_right = (viewport.origin.x.0 + viewport.size.width.0)
        .ceil()
        .clamp(0., width);
    let outer_bottom = (viewport.origin.y.0 + viewport.size.height.0)
        .ceil()
        .clamp(0., height);
    if outer_left < left {
        push_coalesced_rect(
            &mut dirty_rects,
            Bounds {
                origin: point(ScaledPixels(outer_left), ScaledPixels(outer_top)),
                size: Size {
                    width: ScaledPixels(left - outer_left),
                    height: ScaledPixels(outer_bottom - outer_top),
                },
            },
        );
    }
    if right < outer_right {
        push_coalesced_rect(
            &mut dirty_rects,
            Bounds {
                origin: point(ScaledPixels(right), ScaledPixels(outer_top)),
                size: Size {
                    width: ScaledPixels(outer_right - right),
                    height: ScaledPixels(outer_bottom - outer_top),
                },
            },
        );
    }
    if outer_top < top {
        push_coalesced_rect(
            &mut dirty_rects,
            Bounds {
                origin: point(ScaledPixels(outer_left), ScaledPixels(outer_top)),
                size: Size {
                    width: ScaledPixels(outer_right - outer_left),
                    height: ScaledPixels(top - outer_top),
                },
            },
        );
    }
    if bottom < outer_bottom {
        push_coalesced_rect(
            &mut dirty_rects,
            Bounds {
                origin: point(ScaledPixels(outer_left), ScaledPixels(bottom)),
                size: Size {
                    width: ScaledPixels(outer_right - outer_left),
                    height: ScaledPixels(outer_bottom - bottom),
                },
            },
        );
    }

    Some((scroll_rect, dirty_rects))
}

fn intersects_any(bounds: Bounds<ScaledPixels>, dirty_rects: &[Bounds<ScaledPixels>]) -> bool {
    dirty_rects
        .iter()
        .any(|dirty_rect| !bounds.intersect(dirty_rect).is_empty())
}

/// Operation storage has no links to earlier frames: reused spans point straight at immutable
/// chunks. This prevents retaining a chain of every frame that has replayed the same row.
#[derive(Clone, Default)]
pub(crate) struct PaintOperations {
    segments: Vec<PaintSegment>,
    len: usize,
    sealed: bool,
}

#[derive(Clone)]
struct PaintSegment {
    operations: Arc<PaintChunk>,
    range: Range<usize>,
    delta: Point<ScaledPixels>,
    end: usize,
}

/// Operations a run stops growing at, once its layers are closed.
const CULL_RUN_LEN: usize = 64;

/// Operations of a chunk a replay can skip together when none of them shows under the clip,
/// such as the rows and nested scroll content painted past the viewport for the compositor.
/// A run holds only primitives and whole layers, as each line of text is painted in a layer,
/// so skipping it leaves every stack as it was.
struct CullRun {
    start: usize,
    end: usize,
    /// The union of the run's layers and of its primitives within their own masks. Those
    /// their masks hide whole still add where they are, as a replay moving them by a
    /// fraction of a pixel finds them culled.
    bounds: Bounds<ScaledPixels>,
}

/// Where a replay is in a range of a chunk's operations, and the next run it may skip.
struct ReplayCursor<'a> {
    runs: &'a [CullRun],
    next: usize,
    index: usize,
    end: usize,
}

impl<'a> ReplayCursor<'a> {
    /// A run that starts before `range` replays like any other operations of it.
    fn new(runs: &'a [CullRun], range: Range<usize>) -> Self {
        Self {
            next: runs.partition_point(|run| run.start < range.start),
            runs,
            index: range.start,
            end: range.end,
        }
    }
}

/// Operations recorded one after another, which later frames replay by reference.
struct PaintChunk {
    operations: Vec<PaintOperation>,
    /// Computed the first time the chunk is replayed, for every later replay to reuse.
    local_orders: OnceLock<Box<[DrawOrder]>>,
    /// In order and disjoint; computed with `local_orders`.
    cull_runs: OnceLock<Box<[CullRun]>>,
    /// Translated content must be ordered at the offset sampled for the current frame.
    has_translation: bool,
    has_native_view: bool,
}

impl PaintChunk {
    fn new(operation: PaintOperation) -> Self {
        Self {
            has_translation: matches!(&operation, PaintOperation::BeginTranslation { .. }),
            has_native_view: matches!(
                &operation,
                PaintOperation::Primitive(Primitive::NativeView(_))
            ),
            operations: vec![operation],
            local_orders: OnceLock::new(),
            cull_runs: OnceLock::new(),
        }
    }

    fn cull_runs(&self) -> &[CullRun] {
        self.cull_runs.get_or_init(|| {
            fn finish(runs: &mut Vec<CullRun>, start: usize, (end, bounds): Balanced) {
                if let Some(bounds) = bounds
                    && end > start
                {
                    runs.push(CullRun { start, end, bounds });
                }
            }
            // Where the run last had all its layers closed, with what it covered up to there.
            type Balanced = (usize, Option<Bounds<ScaledPixels>>);

            let mut runs = Vec::new();
            let mut start = 0;
            let mut depth = 0_usize;
            let mut bounds: Option<Bounds<ScaledPixels>> = None;
            let mut balanced: Balanced = (0, None);
            for (index, operation) in self.operations.iter().enumerate() {
                let covered = match operation {
                    PaintOperation::Primitive(primitive) => Some(
                        primitive
                            .paint_bounds()
                            .intersect(&primitive.content_mask().bounds),
                    ),
                    PaintOperation::StartLayer(layer) => {
                        depth += 1;
                        Some(*layer)
                    }
                    PaintOperation::EndLayer if depth > 0 => {
                        depth -= 1;
                        None
                    }
                    // Replayed as it is, along with what the run held since it last closed
                    // its layers, including a layer it ends that began before the run.
                    _ => {
                        finish(&mut runs, start, balanced);
                        start = index + 1;
                        depth = 0;
                        bounds = None;
                        balanced = (start, None);
                        continue;
                    }
                };
                if let Some(covered) = covered {
                    bounds = Some(bounds.map_or(covered, |bounds| bounds.union(&covered)));
                }
                if depth == 0 {
                    balanced = (index + 1, bounds);
                    if index + 1 - start >= CULL_RUN_LEN {
                        finish(&mut runs, start, balanced);
                        start = index + 1;
                        bounds = None;
                        balanced = (start, None);
                    }
                }
            }
            finish(&mut runs, start, balanced);
            runs.into_boxed_slice()
        })
    }

    /// For each operation, the draw order of its primitive or layer among the chunk's own, or 0
    /// for one that orders nothing or never shows. A primitive takes the order of the layer it is
    /// painted in, as when it was painted. Bounds aren't clipped: a replay can show what the clips
    /// it was painted in cut off. Content in a rotation is ordered by everything it covers at any
    /// angle, as its rotation animates.
    fn local_orders(&self) -> &[DrawOrder] {
        self.local_orders.get_or_init(|| {
            let mut tree = BoundsTree::<ScaledPixels>::default();
            let mut layers = Vec::new();
            let mut rotation_centers = Vec::new();
            self.operations
                .iter()
                .map(|operation| match operation {
                    PaintOperation::Primitive(primitive) => {
                        let bounds = rotation_centers
                            .iter()
                            .rev()
                            .fold(primitive.paint_bounds(), |bounds, center| {
                                rotation_hull(bounds, *center)
                            })
                            .intersect(&primitive.content_mask().bounds);
                        if bounds.is_empty() {
                            0
                        } else {
                            layers
                                .last()
                                .copied()
                                .unwrap_or_else(|| tree.insert(bounds))
                        }
                    }
                    PaintOperation::StartLayer(bounds) => {
                        let order = tree.insert(*bounds);
                        layers.push(order);
                        order
                    }
                    PaintOperation::EndLayer => {
                        layers.pop();
                        0
                    }
                    PaintOperation::BeginRotation { center, .. } => {
                        rotation_centers.push(*center);
                        0
                    }
                    PaintOperation::EndRotation => {
                        rotation_centers.pop();
                        0
                    }
                    _ => 0,
                })
                .collect()
        })
    }
}

/// The bounds `bounds` covers at any angle of a rotation around `center`.
pub(crate) fn rotation_hull(
    bounds: Bounds<ScaledPixels>,
    center: Point<ScaledPixels>,
) -> Bounds<ScaledPixels> {
    let radius = [
        bounds.origin,
        bounds.bottom_right(),
        point(bounds.right(), bounds.top()),
        point(bounds.left(), bounds.bottom()),
    ]
    .into_iter()
    .map(|corner| {
        let distance = corner - center;
        distance.x.0.hypot(distance.y.0)
    })
    .fold(0_f32, f32::max);
    Bounds {
        origin: center - point(ScaledPixels(radius), ScaledPixels(radius)),
        size: Size {
            width: ScaledPixels(radius * 2.),
            height: ScaledPixels(radius * 2.),
        },
    }
}

impl PaintOperations {
    fn push(&mut self, operation: PaintOperation) {
        if !self.sealed
            && let Some(segment) = self.segments.last_mut()
            && segment.delta == Point::default()
            && segment.range.end == segment.operations.operations.len()
            && let Some(chunk) = Arc::get_mut(&mut segment.operations)
        {
            chunk.has_translation |= matches!(&operation, PaintOperation::BeginTranslation { .. });
            chunk.has_native_view |= matches!(
                &operation,
                PaintOperation::Primitive(Primitive::NativeView(_))
            );
            chunk.operations.push(operation);
            // Orders and runs computed for the shorter chunk don't cover the new operation.
            chunk.local_orders.take();
            chunk.cull_runs.take();
            segment.range.end += 1;
            segment.end += 1;
            self.len += 1;
            return;
        }
        self.sealed = false;
        self.len += 1;
        self.segments.push(PaintSegment {
            operations: Arc::new(PaintChunk::new(operation)),
            range: 0..1,
            delta: Point::default(),
            end: self.len,
        });
    }

    pub(crate) fn extend_stationary_damage(
        &self,
        ranges: impl IntoIterator<Item = Range<usize>>,
        animations_only: bool,
        dirty: &mut SmallVec<[Bounds<ScaledPixels>; 4]>,
    ) -> bool {
        for range in ranges {
            if range.is_empty() {
                continue;
            }
            let segments = self.slices(range, Point::default());
            if segments.iter().any(|segment| segment.operations.has_native_view) {
                return false;
            }
            if let Some(bounds) = Self::raster_bounds_in_segments(segments, animations_only) {
                push_coalesced_rect(dirty, bounds);
            }
        }
        true
    }

    pub(crate) fn raster_bounds_in_range(
        &self,
        range: Range<usize>,
    ) -> Option<Bounds<ScaledPixels>> {
        Self::raster_bounds_in_segments(self.slices(range, Point::default()), false)
    }

    fn raster_bounds_in_segments(
        segments: Vec<PaintSegment>,
        animations_only: bool,
    ) -> Option<Bounds<ScaledPixels>> {
        let mut opacity_depth = 0usize;
        let mut bounds: Option<Bounds<ScaledPixels>> = None;
        let mut clip_stack = SmallVec::<[Bounds<ScaledPixels>; 4]>::new();
        let mut rotation_centers = SmallVec::<[Point<ScaledPixels>; 2]>::new();
        for segment in segments {
            for operation in &segment.operations.operations[segment.range] {
                match operation {
                    PaintOperation::PushClip(clip)
                    | PaintOperation::BeginScrollLayer { viewport: clip, .. }
                    | PaintOperation::BeginTranslation { clip, .. } => {
                        let mut clip = *clip;
                        clip.origin += segment.delta;
                        let clipped = clip_stack
                            .last()
                            .map_or(clip, |parent| clip.intersect(parent));
                        // Even an overshooting translation cannot paint beyond its fixed clip.
                        if matches!(operation, PaintOperation::BeginTranslation { .. })
                            && !clipped.is_empty()
                        {
                            bounds = Some(bounds.map_or(clipped, |bounds| bounds.union(&clipped)));
                        }
                        clip_stack.push(clipped);
                    }
                    PaintOperation::PopClip
                    | PaintOperation::EndScrollLayer
                    | PaintOperation::EndTranslation => {
                        clip_stack.pop();
                    }
                    PaintOperation::BeginRotation { center, .. } => {
                        rotation_centers.push(*center + segment.delta);
                    }
                    PaintOperation::EndRotation => {
                        rotation_centers.pop();
                    }
                    PaintOperation::BeginOpacity(_) => opacity_depth += 1,
                    PaintOperation::EndOpacity => opacity_depth = opacity_depth.saturating_sub(1),
                    PaintOperation::Primitive(primitive) => {
                        if animations_only && opacity_depth == 0 && rotation_centers.is_empty() {
                            continue;
                        }
                        let mut primitive_bounds = primitive.raster_bounds();
                        primitive_bounds.origin += segment.delta;
                        if !rotation_centers.is_empty()
                            && matches!(
                                primitive,
                                Primitive::MonochromeSprite(_) | Primitive::SubpixelSprite(_)
                            )
                        {
                            // Rotation can bring pixels from outside the unrotated mask into it.
                            primitive_bounds = primitive.paint_bounds();
                            primitive_bounds.origin += segment.delta;
                            for &center in rotation_centers.iter().rev() {
                                primitive_bounds = rotation_hull(primitive_bounds, center);
                            }
                            let mut mask = primitive.content_mask().bounds;
                            mask.origin += segment.delta;
                            primitive_bounds = primitive_bounds.intersect(&mask);
                        }
                        if let Some(clip) = clip_stack.last() {
                            primitive_bounds = primitive_bounds.intersect(clip);
                        }
                        if !primitive_bounds.is_empty() {
                            bounds = Some(match bounds {
                                Some(existing) => existing.union(&primitive_bounds),
                                None => primitive_bounds,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        bounds
    }

    pub(crate) fn raster_rects_in_range(
        &self,
        range: Range<usize>,
    ) -> SmallVec<[Bounds<ScaledPixels>; 4]> {
        let mut rects = SmallVec::<[Bounds<ScaledPixels>; 4]>::new();
        let mut clip_stack = SmallVec::<[Bounds<ScaledPixels>; 4]>::new();
        let mut rotation_centers = SmallVec::<[Point<ScaledPixels>; 2]>::new();
        for segment in self.slices(range, Point::default()) {
            for operation in &segment.operations.operations[segment.range] {
                match operation {
                    PaintOperation::PushClip(clip) => {
                        let mut clip = *clip;
                        clip.origin += segment.delta;
                        let clipped = clip_stack
                            .last()
                            .map_or(clip, |parent| clip.intersect(parent));
                        clip_stack.push(clipped);
                    }
                    PaintOperation::BeginScrollLayer { viewport, .. } => {
                        let mut clip = *viewport;
                        clip.origin += segment.delta;
                        let clipped = clip_stack
                            .last()
                            .map_or(clip, |parent| clip.intersect(parent));
                        clip_stack.push(clipped);
                    }
                    PaintOperation::BeginTranslation { clip, .. } => {
                        let mut clip = *clip;
                        clip.origin += segment.delta;
                        let clipped = clip_stack
                            .last()
                            .map_or(clip, |parent| clip.intersect(parent));
                        clip_stack.push(clipped);
                    }
                    PaintOperation::PopClip
                    | PaintOperation::EndScrollLayer
                    | PaintOperation::EndTranslation => {
                        clip_stack.pop();
                    }
                    PaintOperation::BeginRotation { center, .. } => {
                        rotation_centers.push(*center + segment.delta);
                    }
                    PaintOperation::EndRotation => {
                        rotation_centers.pop();
                    }
                    PaintOperation::Primitive(primitive) => {
                        let mut primitive_bounds = primitive.raster_bounds();
                        primitive_bounds.origin += segment.delta;
                        for &center in rotation_centers.iter().rev() {
                            primitive_bounds = rotation_hull(primitive_bounds, center);
                        }
                        if let Some(clip) = clip_stack.last() {
                            primitive_bounds = primitive_bounds.intersect(clip);
                        }
                        if !primitive_bounds.is_empty() {
                            push_coalesced_rect(&mut rects, primitive_bounds);
                        }
                    }
                    _ => {}
                }
            }
        }
        rects
    }

    pub(crate) fn scroll_viewport_overlay_rects(
        &self,
        range: Range<usize>,
        viewport: Bounds<ScaledPixels>,
        ignore_invariant_background: bool,
    ) -> SmallVec<[Bounds<ScaledPixels>; 4]> {
        let mut rects = SmallVec::<[Bounds<ScaledPixels>; 4]>::new();
        let mut clip_stack = SmallVec::<[Bounds<ScaledPixels>; 4]>::new();
        let mut rotation_centers = SmallVec::<[Point<ScaledPixels>; 2]>::new();
        for segment in self.slices(range, Point::default()) {
            for operation in &segment.operations.operations[segment.range] {
                match operation {
                    PaintOperation::PushClip(clip) => {
                        let mut clip = *clip;
                        clip.origin += segment.delta;
                        let clipped = clip_stack
                            .last()
                            .map_or(clip, |parent| clip.intersect(parent));
                        clip_stack.push(clipped);
                    }
                    PaintOperation::BeginScrollLayer { viewport, .. } => {
                        let mut clip = *viewport;
                        clip.origin += segment.delta;
                        let clipped = clip_stack
                            .last()
                            .map_or(clip, |parent| clip.intersect(parent));
                        clip_stack.push(clipped);
                    }
                    PaintOperation::BeginTranslation { clip, .. } => {
                        let mut clip = *clip;
                        clip.origin += segment.delta;
                        let clipped = clip_stack
                            .last()
                            .map_or(clip, |parent| clip.intersect(parent));
                        clip_stack.push(clipped);
                    }
                    PaintOperation::PopClip
                    | PaintOperation::EndScrollLayer
                    | PaintOperation::EndTranslation => {
                        clip_stack.pop();
                    }
                    PaintOperation::BeginRotation { center, .. } => {
                        rotation_centers.push(*center + segment.delta);
                    }
                    PaintOperation::EndRotation => {
                        rotation_centers.pop();
                    }
                    PaintOperation::Primitive(primitive) => {
                        let mut primitive_bounds = primitive.raster_bounds();
                        primitive_bounds.origin += segment.delta;
                        for &center in rotation_centers.iter().rev() {
                            primitive_bounds = rotation_hull(primitive_bounds, center);
                        }
                        if let Some(clip) = clip_stack.last() {
                            primitive_bounds = primitive_bounds.intersect(clip);
                        }
                        let in_viewport = primitive_bounds.intersect(&viewport);
                        if in_viewport.is_empty() {
                            continue;
                        }
                        if ignore_invariant_background
                            && rotation_centers.is_empty()
                            && is_scroll_invariant_background(
                                primitive,
                                segment.delta,
                                primitive_bounds,
                                viewport,
                            )
                        {
                            continue;
                        }
                        push_coalesced_rect(&mut rects, in_viewport);
                    }
                    _ => {}
                }
            }
        }
        rects
    }

    fn slices(&self, range: Range<usize>, delta: Point<ScaledPixels>) -> Vec<PaintSegment> {
        let first = self
            .segments
            .partition_point(|segment| segment.end <= range.start);
        self.segments[first..]
            .iter()
            .take_while(|segment| segment.end - segment.range.len() < range.end)
            .map(|segment| {
                let start = segment.end - segment.range.len();
                PaintSegment {
                    operations: segment.operations.clone(),
                    range: segment.range.start + range.start.saturating_sub(start)
                        ..segment.range.start + (range.end.min(segment.end) - start),
                    delta: segment.delta + delta,
                    end: 0,
                }
            })
            .collect()
    }

    fn append(&mut self, mut segment: PaintSegment) {
        self.sealed = true;
        self.len += segment.range.len();
        if let Some(previous) = self.segments.last_mut()
            && Arc::ptr_eq(&previous.operations, &segment.operations)
            && previous.range.end == segment.range.start
            && previous.delta == segment.delta
        {
            previous.range.end = segment.range.end;
            previous.end = self.len;
            return;
        }
        segment.end = self.len;
        self.segments.push(segment);
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&PaintOperation, Point<ScaledPixels>)> {
        self.segments.iter().flat_map(|segment| {
            segment.operations.operations[segment.range.clone()]
                .iter()
                .map(move |operation| (operation, segment.delta))
        })
    }
}

/// Scene operations a row replay moves further than the rest of the row, see
/// [`Scene::replay_shifted`].
pub(crate) struct SceneShift {
    pub operations: Range<usize>,
    pub delta: Point<ScaledPixels>,
    /// For the content of a nested scroller, the scroll it now shows.
    pub scroll: Option<NestedScroll>,
}

#[derive(Default)]
#[expect(missing_docs)]
pub struct Scene {
    /// Shared with the compositor's commit of the frame, so committing copies nothing.
    paint_operations: Arc<PaintOperations>,
    replaying: bool,
    primitive_bounds: BoundsTree<ScaledPixels>,
    layer_stack: Vec<DrawOrder>,
    clip_stack: Vec<Bounds<ScaledPixels>>,
    pub shadows: Vec<Shadow>,
    pub quads: Vec<Quad>,
    pub paths: Vec<PaintedPath>,
    pub underlines: Vec<Underline>,
    pub monochrome_sprites: Vec<MonochromeSprite>,
    pub subpixel_sprites: Vec<SubpixelSprite>,
    pub polychrome_sprites: Vec<PolychromeSprite>,
    pub surfaces: Vec<PaintSurface>,
    pub native_views: Vec<PaintNativeView>,
    // A native view erases earlier content, so even primitives in an already-open layer
    // must be drawn above it afterwards. Scenes without native views keep their cached orders.
    native_view_order_floor: DrawOrder,
    /// Cumulative opacity of the enclosing compositor opacity animations.
    opacity_stack: Vec<f32>,
    rotation_stack: Vec<TransformationMatrix>,
    translation_stack: Vec<Point<ScaledPixels>>,
    /// When compositor animations are sampled for this scene's primitives.
    animation_time: Option<Instant>,
    /// A replay can paint different pixels at a later animation sample without rebuilding its row.
    pub(crate) animation_scopes: usize,
    /// The starts of the translations painted here that no presented frame has fixed yet.
    pending_starts: Vec<AnimationStart>,
    /// Whether the paint operations hold anything the compositor moves or animates.
    has_compositor_content: bool,
    /// Scratch space for [`Self::replay_placed`]: what the replayed primitives of each local
    /// order cover, and how far that order is raised.
    placed_levels: Vec<Option<Bounds<ScaledPixels>>>,
    placed_bases: Vec<DrawOrder>,
    /// Replayed operations visited, and skipped as clipped away, for list statistics.
    replay_visits: usize,
    replay_skips: usize,
}

#[expect(missing_docs)]
impl Scene {
    pub fn clear(&mut self) {
        match Arc::get_mut(&mut self.paint_operations) {
            Some(operations) => {
                operations.segments.clear();
                operations.len = 0;
                operations.sealed = false;
            }
            None => self.paint_operations = Arc::default(),
        }
        self.replaying = false;
        self.primitive_bounds.clear();
        self.layer_stack.clear();
        self.clip_stack.clear();
        self.opacity_stack.clear();
        self.rotation_stack.clear();
        self.translation_stack.clear();
        self.animation_time = None;
        self.pending_starts.clear();
        self.animation_scopes = 0;
        self.has_compositor_content = false;
        self.replay_visits = 0;
        self.replay_skips = 0;
        self.paths.clear();
        self.shadows.clear();
        self.quads.clear();
        self.underlines.clear();
        self.monochrome_sprites.clear();
        self.subpixel_sprites.clear();
        self.polychrome_sprites.clear();
        self.surfaces.clear();
        self.native_views.clear();
        self.native_view_order_floor = 0;
    }

    /// Copies only primitives whose raster bounds intersect `dirty_rect` into `out`,
    /// preserving each primitive vector's sorted draw order without re-sorting.
    pub fn filter_primitives_into(&self, dirty_rect: Bounds<ScaledPixels>, out: &mut Scene) {
        self.filter_primitives_into_rects(&[dirty_rect], out);
    }

    /// Copies only primitives whose raster bounds intersect at least one rect in `dirty_rects`
    /// into `out`, preserving each primitive vector's sorted draw order without re-sorting.
    pub fn filter_primitives_into_rects(
        &self,
        dirty_rects: &[Bounds<ScaledPixels>],
        out: &mut Scene,
    ) {
        out.shadows.clear();
        out.quads.clear();
        out.paths.clear();
        out.underlines.clear();
        out.monochrome_sprites.clear();
        out.subpixel_sprites.clear();
        out.polychrome_sprites.clear();
        out.surfaces.clear();
        out.native_views.clear();

        out.shadows.extend(
            self.shadows
                .iter()
                .filter(|shadow| {
                    let bounds = if shadow.inset != 0 {
                        shadow.element_bounds
                    } else {
                        shadow
                            .bounds
                            .dilate(ScaledPixels(3.0 * shadow.blur_radius.0))
                    };
                    intersects_any(bounds.intersect(&shadow.content_mask.bounds), dirty_rects)
                })
                .cloned(),
        );
        out.quads.extend(
            self.quads
                .iter()
                .filter(|quad| {
                    intersects_any(quad.bounds.intersect(&quad.content_mask.bounds), dirty_rects)
                })
                .cloned(),
        );
        out.paths.extend(
            self.paths
                .iter()
                .filter(|path| intersects_any(path.clipped_bounds(), dirty_rects))
                .cloned(),
        );
        out.underlines.extend(
            self.underlines
                .iter()
                .filter(|underline| {
                    intersects_any(
                        underline.bounds.intersect(&underline.content_mask.bounds),
                        dirty_rects,
                    )
                })
                .cloned(),
        );
        out.monochrome_sprites.extend(
            self.monochrome_sprites
                .iter()
                .filter(|sprite| {
                    let bounds = if sprite.transformation == TransformationMatrix::unit() {
                        sprite.bounds
                    } else {
                        transformed_bounds(sprite.bounds, sprite.transformation)
                    };
                    intersects_any(bounds.intersect(&sprite.content_mask.bounds), dirty_rects)
                })
                .cloned(),
        );
        out.subpixel_sprites.extend(
            self.subpixel_sprites
                .iter()
                .filter(|sprite| {
                    let bounds = if sprite.transformation == TransformationMatrix::unit() {
                        sprite.bounds
                    } else {
                        transformed_bounds(sprite.bounds, sprite.transformation)
                    };
                    intersects_any(bounds.intersect(&sprite.content_mask.bounds), dirty_rects)
                })
                .cloned(),
        );
        out.polychrome_sprites.extend(
            self.polychrome_sprites
                .iter()
                .filter(|sprite| {
                    intersects_any(
                        sprite.bounds.intersect(&sprite.content_mask.bounds),
                        dirty_rects,
                    )
                })
                .cloned(),
        );
        out.surfaces.extend(
            self.surfaces
                .iter()
                .filter(|surface| {
                    intersects_any(
                        surface.bounds.intersect(&surface.content_mask.bounds),
                        dirty_rects,
                    )
                })
                .cloned(),
        );
        out.native_views.extend(
            self.native_views
                .iter()
                .filter(|native_view| {
                    intersects_any(
                        native_view
                            .bounds
                            .intersect(&native_view.content_mask.bounds),
                        dirty_rects,
                    )
                })
                .cloned(),
        );
    }

    pub fn len(&self) -> usize {
        self.paint_operations.len
    }

    /// Separates independently retained rows so a small row cannot keep another row's large
    /// drawing alive through the chunk it shares with it.
    pub(crate) fn seal(&mut self) {
        Arc::make_mut(&mut self.paint_operations).sealed = true;
    }

    fn record(&mut self, operation: PaintOperation) {
        if !self.replaying {
            Arc::make_mut(&mut self.paint_operations).push(operation);
        }
    }

    pub fn push_layer(&mut self, bounds: Bounds<ScaledPixels>) {
        let order = self.primitive_bounds.insert(bounds);
        self.layer_stack.push(order);
        self.record(PaintOperation::StartLayer(bounds));
    }

    pub fn pop_layer(&mut self) {
        self.layer_stack.pop();
        self.record(PaintOperation::EndLayer);
    }

    pub(crate) fn push_clip(&mut self, bounds: Bounds<ScaledPixels>) {
        let clipped = self
            .clip_stack
            .last()
            .map_or(bounds, |clip| bounds.intersect(clip));
        self.clip_stack.push(clipped);
        self.record(PaintOperation::PushClip(bounds));
    }

    pub(crate) fn pop_clip(&mut self) {
        self.clip_stack.pop();
        self.record(PaintOperation::PopClip);
    }

    pub fn insert_primitive(&mut self, primitive: impl Into<Primitive>) {
        let primitive = primitive.into();
        if self.is_culled(&primitive) {
            return;
        }
        if !self.replaying {
            // Keep the original mask, opacity and transform for future scrolls and animations.
            self.record(PaintOperation::Primitive(primitive.clone()));
        }
        let Some((primitive, clipped_bounds)) = self.clip_primitive(primitive) else {
            return;
        };
        let is_native_view = matches!(&primitive, Primitive::NativeView(_));
        let order = if is_native_view || self.native_view_order_floor != 0 {
            // Layer orders reserved before the opening no longer describe its later
            // content. Record actual orders so subsequent overlaps stay above it too.
            let mut order = (self.primitive_bounds.max_intersecting(&clipped_bounds) + 1)
                .max(self.native_view_order_floor);
            if is_native_view
                && let Some(layer_order) = self.layer_stack.last()
            {
                order = order.max(layer_order + 1);
            }
            self.primitive_bounds.insert_with_order(clipped_bounds, order);
            order
        } else {
            self.layer_stack
                .last()
                .copied()
                .unwrap_or_else(|| self.primitive_bounds.insert(clipped_bounds))
        };
        if is_native_view {
            self.native_view_order_floor = order + 1;
        }
        self.push_primitive(primitive, order);
    }

    /// Whether `primitive` shows nothing, before any clip or rotation applies.
    fn is_culled(&self, primitive: &Primitive) -> bool {
        self.rotation_stack.is_empty()
            && primitive
                .paint_bounds()
                .intersect(&primitive.content_mask().bounds)
                .is_empty()
    }

    /// `primitive` clipped and rotated as it is drawn, with the bounds it covers, or `None` if
    /// nothing of it shows.
    fn clip_primitive(
        &self,
        mut primitive: Primitive,
    ) -> Option<(Primitive, Bounds<ScaledPixels>)> {
        if let Some(&translation) = self.translation_stack.last() {
            primitive.translate(translation);
        }
        if let Some(&clip) = self.clip_stack.last() {
            let mask = primitive.content_mask_mut();
            mask.bounds = mask.bounds.intersect(&clip);
        }
        if let Some(&rotation) = self.rotation_stack.last() {
            primitive.rotate(rotation);
        }
        let clipped_bounds = primitive
            .paint_bounds()
            .intersect(&primitive.content_mask().bounds);
        (!clipped_bounds.is_empty()).then_some((primitive, clipped_bounds))
    }

    fn push_primitive(&mut self, mut primitive: Primitive, order: DrawOrder) {
        *primitive.order_mut() = order;
        if let Some(&opacity) = self.opacity_stack.last() {
            primitive.multiply_opacity(opacity);
        }
        self.push_ordered(primitive);
    }

    pub(crate) fn set_animation_time(&mut self, time: Instant) {
        self.animation_time = Some(time);
    }

    /// Starts the translations this frame shows first, once the main thread presented it at `time`.
    pub(crate) fn start_translations(&self, time: Instant) {
        for start in &self.pending_starts {
            start.resolve(time);
        }
    }

    pub(crate) fn can_localize_list_damage(&self) -> bool {
        self.rotation_stack.is_empty()
            && self.translation_stack.is_empty()
            && self.opacity_stack.is_empty()
    }

    pub(crate) fn has_compositor_content(&self) -> bool {
        self.has_compositor_content
    }

    pub(crate) fn paint_operations(&self) -> &Arc<PaintOperations> {
        &self.paint_operations
    }

    /// Starts the content of a composited scroll layer, which is painted past `viewport` for the
    /// compositor to scroll into and shows only within it.
    pub(crate) fn begin_scroll_layer(
        &mut self,
        id: ScrollLayerId,
        viewport: Bounds<ScaledPixels>,
        nested: Option<NestedScroll>,
    ) {
        self.has_compositor_content = true;
        self.record(PaintOperation::BeginScrollLayer {
            id,
            viewport,
            nested,
        });
        let clipped = self
            .clip_stack
            .last()
            .map_or(viewport, |clip| viewport.intersect(clip));
        self.clip_stack.push(clipped);
    }

    pub(crate) fn end_scroll_layer(&mut self) {
        self.clip_stack.pop();
        self.record(PaintOperation::EndScrollLayer);
    }

    pub(crate) fn push_non_fast_scroll_region(&mut self, bounds: Bounds<ScaledPixels>) {
        self.record(PaintOperation::NonFastScrollRegion(bounds));
    }

    pub(crate) fn begin_scroll_thumb(&mut self, layer: ScrollLayerId, ratio: f32) {
        self.has_compositor_content = true;
        self.record(PaintOperation::BeginScrollThumb { layer, ratio });
    }

    pub(crate) fn end_scroll_thumb(&mut self) {
        self.record(PaintOperation::EndScrollThumb);
    }

    pub(crate) fn push_opacity(&mut self, animation: OpacityEffect) {
        self.animation_scopes += 1;
        self.has_compositor_content = true;
        let value = animation.value(self.animation_time.unwrap_or_else(Instant::now));
        let parent = self.opacity_stack.last().copied().unwrap_or(1.);
        self.opacity_stack.push(parent * value);
        self.record(PaintOperation::BeginOpacity(animation));
    }

    pub(crate) fn pop_opacity(&mut self) {
        self.opacity_stack.pop();
        self.record(PaintOperation::EndOpacity);
    }

    pub(crate) fn push_translation(
        &mut self,
        animation: TranslationAnimation,
        scale_factor: f32,
        clip: Bounds<ScaledPixels>,
    ) {
        self.animation_scopes += 1;
        self.has_compositor_content = true;
        let parent = self.translation_stack.last().copied().unwrap_or_default();
        let mut bounds = clip;
        bounds.origin += parent;
        let bounds = self
            .clip_stack
            .last()
            .map_or(bounds, |parent| bounds.intersect(parent));
        self.clip_stack.push(bounds);
        let offset = animation
            .value(self.animation_time.unwrap_or_else(Instant::now))
            .scale(scale_factor);
        self.translation_stack.push(parent + offset);
        if animation.start.get().is_none() {
            self.pending_starts.push(animation.start.clone());
        }
        self.record(PaintOperation::BeginTranslation {
            animation,
            scale_factor,
            clip,
        });
    }

    pub(crate) fn pop_translation(&mut self) {
        self.translation_stack.pop();
        self.clip_stack.pop();
        self.record(PaintOperation::EndTranslation);
    }

    pub(crate) fn push_rotation(&mut self, animation: LoopAnimation, center: Point<ScaledPixels>) {
        self.animation_scopes += 1;
        self.has_compositor_content = true;
        let angle = animation.value(self.animation_time.unwrap_or_else(Instant::now));
        let rotation = rotation_at(
            center + self.translation_stack.last().copied().unwrap_or_default(),
            angle,
        );
        let parent = self.rotation_stack.last().copied().unwrap_or_default();
        self.rotation_stack.push(parent.compose(rotation));
        self.record(PaintOperation::BeginRotation { animation, center });
    }

    pub(crate) fn pop_rotation(&mut self) {
        self.rotation_stack.pop();
        self.record(PaintOperation::EndRotation);
    }

    pub fn replay(&mut self, range: Range<usize>, prev_scene: &Scene) {
        self.replay_translated(range, prev_scene, Point::default());
    }

    pub(crate) fn replay_translated(
        &mut self,
        range: Range<usize>,
        prev_scene: &Scene,
        delta: Point<ScaledPixels>,
    ) {
        let segments = prev_scene.paint_operations.slices(range, delta);
        self.replaying = true;
        for segment in segments {
            let chunk = &*segment.operations;
            let mut cursor = ReplayCursor::new(chunk.cull_runs(), segment.range.clone());
            // In a layer every primitive takes the layer's order. Animated transforms need
            // ordering at the sampled position instead of the chunk's cached local orders.
            if self.layer_stack.is_empty()
                && self.rotation_stack.is_empty()
                && self.translation_stack.is_empty()
                && !chunk.has_translation
                && !chunk.has_native_view
                && self.native_view_order_floor == 0
            {
                self.replay_placed(
                    &chunk.operations,
                    chunk.local_orders(),
                    &mut cursor,
                    segment.delta,
                );
            } else {
                while let Some(index) = self.next_replayed(&mut cursor, segment.delta) {
                    self.replay_operation(&chunk.operations[index], segment.delta);
                }
            }
            Arc::make_mut(&mut self.paint_operations).append(segment);
        }
        self.replaying = false;
    }

    /// The id and viewport, where it was drawn, of the scroll layer whose `BeginScrollLayer` is
    /// operation `index`.
    pub(crate) fn scroll_layer_at(
        &self,
        index: usize,
    ) -> Option<(ScrollLayerId, Bounds<ScaledPixels>)> {
        let segment = self
            .paint_operations
            .slices(index..index + 1, Point::default())
            .into_iter()
            .next()?;
        match segment.operations.operations.get(segment.range.start)? {
            PaintOperation::BeginScrollLayer { id, viewport, .. } => {
                let mut viewport = *viewport;
                viewport.origin += segment.delta;
                Some((*id, viewport))
            }
            _ => None,
        }
    }

    /// Replays `range` as [`Self::replay_translated`] does, moving the operations of each of
    /// `shifts` by its delta as well. A shift with a scroll starts at a nested scroll layer's
    /// `BeginScrollLayer`, which is replaced by one at that scroll, its viewport left in place.
    pub(crate) fn replay_shifted(
        &mut self,
        range: Range<usize>,
        prev_scene: &Scene,
        delta: Point<ScaledPixels>,
        shifts: &[SceneShift],
    ) {
        if shifts.is_empty() {
            self.replay_translated(range, prev_scene, delta);
            return;
        }
        let mut boundaries = shifts
            .iter()
            .flat_map(|shift| [shift.operations.start, shift.operations.end])
            .chain([range.start, range.end])
            .filter(|index| range.start <= *index && *index <= range.end)
            .collect::<Vec<_>>();
        boundaries.sort_unstable();
        boundaries.dedup();
        for pair in boundaries.windows(2) {
            let (start, end) = (pair[0], pair[1]);
            let delta = shifts
                .iter()
                .filter(|shift| shift.operations.start <= start && end <= shift.operations.end)
                .fold(delta, |delta, shift| delta + shift.delta);
            let mut replay_start = start;
            if let Some(shift) = shifts.iter().find(|shift| shift.operations.start == start)
                && let Some(scroll) = shift.scroll
                && let Some((id, mut viewport)) = prev_scene.scroll_layer_at(start)
            {
                viewport.origin += delta - shift.delta;
                self.begin_scroll_layer(id, viewport, Some(scroll));
                replay_start += 1;
            }
            if replay_start < end {
                self.replay_translated(replay_start..end, prev_scene, delta);
            }
        }
    }

    /// The next operation of the cursor's range to replay, past the runs that, moved by
    /// `delta`, lie outside the current clip, whose primitives replay would clip away one at
    /// a time. Their layers only order primitives, none of which would be drawn. Rotated or
    /// translated content can move into view, so it is never skipped.
    fn next_replayed(
        &mut self,
        cursor: &mut ReplayCursor<'_>,
        delta: Point<ScaledPixels>,
    ) -> Option<usize> {
        while cursor.index < cursor.end {
            if let Some(run) = cursor.runs.get(cursor.next)
                && run.start == cursor.index
            {
                cursor.next += 1;
                if run.end <= cursor.end
                    && self.rotation_stack.is_empty()
                    && self.translation_stack.is_empty()
                    && let Some(clip) = self.clip_stack.last()
                {
                    let mut bounds = run.bounds;
                    bounds.origin += delta;
                    // Primitives are moved one at a time, whose rounding stays within a pixel.
                    if bounds.dilate(ScaledPixels(1.)).intersect(clip).is_empty() {
                        self.replay_skips += run.end - run.start;
                        cursor.index = run.end;
                        continue;
                    }
                }
            }
            self.replay_visits += 1;
            cursor.index += 1;
            return Some(cursor.index - 1);
        }
        None
    }

    /// How many replayed operations were visited and how many were skipped as clipped away,
    /// since the scene was cleared.
    pub(crate) fn replay_counts(&self) -> (usize, usize) {
        (self.replay_visits, self.replay_skips)
    }

    /// Replays operations of one chunk as [`Self::replay_operation`] does, except that its
    /// primitives aren't ordered one at a time against everything drawn before them, which is
    /// most of the cost of a replay. They keep their `local_orders` among one another: those of
    /// each local order are raised above whatever drawn before covers any of them, and at least
    /// as far as those of lower local orders. Everything drawn after them goes above those of each
    /// local order it covers. `operations` and `local_orders` are the whole chunk's, of which
    /// the cursor's range is replayed.
    fn replay_placed(
        &mut self,
        operations: &[PaintOperation],
        local_orders: &[DrawOrder],
        cursor: &mut ReplayCursor<'_>,
        delta: Point<ScaledPixels>,
    ) {
        debug_assert!(self.layer_stack.is_empty());
        let starts = self.primitive_counts();
        let mut levels = std::mem::take(&mut self.placed_levels);
        levels.clear();
        while let Some(index) = self.next_replayed(cursor, delta) {
            let local_order = local_orders[index];
            let bounds = match &operations[index] {
                PaintOperation::Primitive(primitive) => {
                    let mut primitive = primitive.clone();
                    primitive.translate(delta);
                    if self.is_culled(&primitive) {
                        continue;
                    }
                    let Some((primitive, bounds)) = self.clip_primitive(primitive) else {
                        continue;
                    };
                    self.push_primitive(primitive, local_order);
                    bounds
                }
                PaintOperation::StartLayer(bounds) => {
                    self.layer_stack.push(local_order);
                    let mut bounds = *bounds;
                    bounds.origin += delta;
                    bounds
                }
                PaintOperation::EndLayer => {
                    self.layer_stack.pop();
                    continue;
                }
                operation => {
                    self.replay_operation(operation, delta);
                    continue;
                }
            };
            let level = local_order as usize;
            if levels.len() <= level {
                levels.resize(level + 1, None);
            }
            levels[level] = Some(levels[level].map_or(bounds, |covered| covered.union(&bounds)));
        }
        let mut bases = std::mem::take(&mut self.placed_bases);
        bases.clear();
        let mut base = 0;
        for covered in &levels {
            if let Some(covered) = covered {
                base = base.max(self.primitive_bounds.max_intersecting(covered));
            }
            bases.push(base);
        }
        if base > 0 {
            self.raise_orders_since(&starts, &bases);
            // Layers left open hold orders the content painted in them next takes.
            for order in &mut self.layer_stack {
                *order += bases[*order as usize];
            }
        }
        for (level, covered) in levels.iter().enumerate() {
            if let Some(covered) = covered {
                self.primitive_bounds
                    .insert_with_order(*covered, bases[level] + level as DrawOrder);
            }
        }
        self.placed_levels = levels;
        self.placed_bases = bases;
    }

    /// How many primitives of each kind the scene holds.
    fn primitive_counts(&self) -> [usize; 8] {
        [
            self.shadows.len(),
            self.quads.len(),
            self.paths.len(),
            self.underlines.len(),
            self.monochrome_sprites.len(),
            self.subpixel_sprites.len(),
            self.polychrome_sprites.len(),
            self.surfaces.len(),
        ]
    }

    /// Raises each primitive added since [`Self::primitive_counts`] returned `starts`, whose
    /// order is a local order, by that order's entry in `bases`.
    fn raise_orders_since(&mut self, starts: &[usize; 8], bases: &[DrawOrder]) {
        let raise = |order: &mut DrawOrder| *order += bases[*order as usize];
        self.shadows[starts[0]..]
            .iter_mut()
            .for_each(|shadow| raise(&mut shadow.order));
        self.quads[starts[1]..]
            .iter_mut()
            .for_each(|quad| raise(&mut quad.order));
        self.paths[starts[2]..]
            .iter_mut()
            .for_each(|path| raise(&mut path.order));
        self.underlines[starts[3]..]
            .iter_mut()
            .for_each(|underline| raise(&mut underline.order));
        self.monochrome_sprites[starts[4]..]
            .iter_mut()
            .for_each(|sprite| raise(&mut sprite.order));
        self.subpixel_sprites[starts[5]..]
            .iter_mut()
            .for_each(|sprite| raise(&mut sprite.order));
        self.polychrome_sprites[starts[6]..]
            .iter_mut()
            .for_each(|sprite| raise(&mut sprite.order));
        self.surfaces[starts[7]..]
            .iter_mut()
            .for_each(|surface| raise(&mut surface.order));
    }

    fn replay_operation(&mut self, operation: &PaintOperation, delta: Point<ScaledPixels>) {
        match operation {
            PaintOperation::Primitive(primitive) => {
                let mut primitive = primitive.clone();
                primitive.translate(delta);
                self.insert_primitive(primitive);
            }
            PaintOperation::StartLayer(bounds) => {
                let mut bounds = *bounds;
                bounds.origin += delta;
                self.push_layer(bounds);
            }
            PaintOperation::EndLayer => self.pop_layer(),
            PaintOperation::PushClip(bounds) => {
                let mut bounds = *bounds;
                bounds.origin += delta;
                self.push_clip(bounds);
            }
            PaintOperation::PopClip => self.pop_clip(),
            PaintOperation::BeginScrollLayer {
                id,
                viewport,
                nested,
            } => {
                let mut viewport = *viewport;
                viewport.origin += delta;
                self.begin_scroll_layer(*id, viewport, *nested);
            }
            PaintOperation::EndScrollLayer => self.end_scroll_layer(),
            PaintOperation::NonFastScrollRegion(bounds) => {
                let mut bounds = *bounds;
                bounds.origin += delta;
                self.push_non_fast_scroll_region(bounds);
            }
            PaintOperation::BeginScrollThumb { layer, ratio } => {
                self.begin_scroll_thumb(*layer, *ratio)
            }
            PaintOperation::EndScrollThumb => self.end_scroll_thumb(),
            PaintOperation::BeginOpacity(animation) => self.push_opacity(animation.clone()),
            PaintOperation::EndOpacity => self.pop_opacity(),
            PaintOperation::BeginTranslation {
                animation,
                scale_factor,
                clip,
            } => {
                let mut clip = *clip;
                clip.origin += delta;
                self.push_translation(animation.clone(), *scale_factor, clip);
            }
            PaintOperation::EndTranslation => self.pop_translation(),
            PaintOperation::BeginRotation { animation, center } => {
                self.push_rotation(animation.clone(), *center + delta);
            }
            PaintOperation::EndRotation => self.pop_rotation(),
        }
    }

    pub(crate) fn can_replay_translated(&self, range: Range<usize>) -> bool {
        self.paint_operations
            .slices(range, Point::default())
            .iter()
            .all(|segment| {
                segment.operations.operations[segment.range.clone()]
                    .iter()
                    .all(|operation| {
                        !matches!(
                            operation,
                            PaintOperation::Primitive(Primitive::Surface(_) | Primitive::NativeView(_))
                        )
                    })
            })
    }

    pub fn finish(&mut self) {
        debug_assert!(self.clip_stack.is_empty(), "unbalanced scene clips");
        let keys = &mut Vec::new();
        sort_in_place(&mut self.shadows, keys, |shadow| (shadow.order, 0));
        sort_in_place(&mut self.quads, keys, |quad| (quad.order, 0));
        self.paths.sort_by_key(|path| path.order);
        sort_in_place(&mut self.underlines, keys, |underline| (underline.order, 0));
        sort_in_place(&mut self.monochrome_sprites, keys, |sprite| {
            (sprite.order, sprite.tile.texture_id.index)
        });
        sort_in_place(&mut self.subpixel_sprites, keys, |sprite| {
            (sprite.order, sprite.tile.texture_id.index)
        });
        sort_in_place(&mut self.polychrome_sprites, keys, |sprite| {
            (sprite.order, sprite.tile.texture_id.index)
        });
        self.surfaces.sort_by_key(|surface| surface.order);
        self.native_views.sort_by_key(|native_view| native_view.order);
        self.keep_first_painted_native_views();
    }

    /// A platform view can only occupy one place. Sorting by draw order need not keep
    /// its first painted occurrence first, so use the recorded operations to select it.
    fn keep_first_painted_native_views(&mut self) {
        let native_views = &self.native_views;
        let is_repeated = native_views.iter().enumerate().any(|(index, native_view)| {
            native_views[..index]
                .iter()
                .any(|earlier| earlier.id == native_view.id)
        });
        if !is_repeated {
            return;
        }
        let mut first_painted = Vec::new();
        for (operation, _) in self.paint_operations.iter() {
            if let PaintOperation::Primitive(Primitive::NativeView(native_view)) = operation
                && !first_painted.iter().any(|(id, _)| *id == native_view.id)
            {
                first_painted.push((native_view.id, native_view.hitbox_id));
            }
        }
        self.native_views
            .retain(|native_view| first_painted.contains(&(native_view.id, native_view.hitbox_id)));
    }

    #[cfg_attr(
        all(
            any(target_os = "linux", target_os = "freebsd"),
            not(any(feature = "x11", feature = "wayland"))
        ),
        allow(dead_code)
    )]
    pub fn batches(&self) -> impl Iterator<Item = PrimitiveBatch> + '_ {
        BatchIterator {
            shadows_start: 0,
            shadows_iter: self.shadows.iter().peekable(),
            quads_start: 0,
            quads_iter: self.quads.iter().peekable(),
            paths_start: 0,
            paths_iter: self.paths.iter().peekable(),
            underlines_start: 0,
            underlines_iter: self.underlines.iter().peekable(),
            monochrome_sprites_start: 0,
            monochrome_sprites_iter: self.monochrome_sprites.iter().peekable(),
            subpixel_sprites_start: 0,
            subpixel_sprites_iter: self.subpixel_sprites.iter().peekable(),
            polychrome_sprites_start: 0,
            polychrome_sprites_iter: self.polychrome_sprites.iter().peekable(),
            surfaces_start: 0,
            surfaces_iter: self.surfaces.iter().peekable(),
            native_views_start: 0,
            native_views_iter: self.native_views.iter().peekable(),
        }
    }

    /// Adds a primitive whose draw order is already final, in sorted order.
    fn push_ordered(&mut self, primitive: Primitive) {
        match primitive {
            Primitive::Shadow(value) => self.shadows.push(value),
            Primitive::Quad(value) => self.quads.push(value),
            Primitive::Path(value) => self.paths.push(value),
            Primitive::Underline(value) => self.underlines.push(value),
            Primitive::MonochromeSprite(value) => self.monochrome_sprites.push(value),
            Primitive::SubpixelSprite(value) => self.subpixel_sprites.push(value),
            Primitive::PolychromeSprite(value) => self.polychrome_sprites.push(value),
            Primitive::Surface(value) => self.surfaces.push(value),
            Primitive::NativeView(value) => self.native_views.push(value),
        }
    }
}

/// Sorts keys rather than moving large primitives during comparisons. The source index
/// breaks ties in draw order so equal keys retain their original paint order.
fn sort_in_place<T: Copy>(
    primitives: &mut [T],
    keys: &mut Vec<(u64, usize)>,
    key: impl Fn(&T) -> (u32, u32),
) {
    if primitives.is_sorted_by_key(&key) {
        return;
    }
    keys.clear();
    keys.extend(primitives.iter().enumerate().map(|(index, primitive)| {
        let (major, minor) = key(primitive);
        ((u64::from(major) << 32) | u64::from(minor), index)
    }));
    keys.sort_unstable();

    // Each target points to its source. Follow permutation cycles and mark visited slots in place.
    for start in 0..primitives.len() {
        if keys[start].1 == start {
            continue;
        }
        let displaced = primitives[start];
        let mut target = start;
        loop {
            let source = keys[target].1;
            keys[target].1 = target;
            if source == start {
                primitives[target] = displaced;
                break;
            }
            primitives[target] = primitives[source];
            target = source;
        }
    }
    debug_assert!(primitives.is_sorted_by_key(key));
}

/// What the compositor redraws a commit from, built once per commit: its primitives, ordered and
/// sorted, each referring to the scroll offset, clip and opacity it depends on, as Chromium's
/// property trees do. A frame then only moves, clips and fades the primitives that depend on
/// something that changed, without ordering or sorting anything again.
pub(crate) struct ComposeBase {
    /// Sorted as [`Scene::finish`] sorts each kind; `None` for primitives that never change.
    primitives: Vec<(Primitive, Option<PrimitiveNodes>)>,
    offsets: Vec<OffsetNode>,
    clips: Vec<ClipNode>,
    effects: Vec<EffectNode>,
    rotations: Vec<RotationNode>,
}

#[derive(Default)]
pub(crate) struct ComposeStats {
    pub dynamic_primitives: u64,
    pub culled_primitives: u64,
    pub path_tiles: u64,
    pub culled_path_tiles: u64,
}

#[derive(Clone, Copy)]
struct PrimitiveNodes {
    offset: u32,
    clip: Option<u32>,
    effect: Option<u32>,
    rotation: Option<u32>,
}

#[derive(Clone)]
enum OffsetNode {
    Root,
    /// The content of a scroll layer, moved up, or left when `horizontal`, by its shift.
    Layer {
        id: ScrollLayerId,
        horizontal: bool,
        parent: u32,
        viewport: Bounds<ScaledPixels>,
        first_order: DrawOrder,
    },
    /// A paint-only translation relative to the content around it.
    Translation {
        animation: TranslationAnimation,
        scale_factor: f32,
        parent: u32,
    },
    /// A scrollbar thumb, moved down by `ratio` of its layer's shift.
    Thumb {
        layer: ScrollLayerId,
        ratio: f32,
        parent: u32,
    },
}

/// A clip, in the coordinates of the content of offset node `offset`.
#[derive(Clone, Copy)]
struct ClipNode {
    bounds: Bounds<ScaledPixels>,
    offset: u32,
    parent: Option<u32>,
}

#[derive(Clone)]
struct EffectNode {
    animation: OpacityEffect,
    parent: Option<u32>,
}

struct RotationNode {
    animation: LoopAnimation,
    center: Point<ScaledPixels>,
    offset: u32,
    parent: Option<u32>,
}

fn rotation_at(center: Point<ScaledPixels>, turns: f32) -> TransformationMatrix {
    TransformationMatrix::unit()
        .translate(center)
        .rotate(Radians(turns * std::f32::consts::TAU))
        .translate(point(ScaledPixels(-center.x.0), ScaledPixels(-center.y.0)))
}

/// Draw orders handed out within one offset node. Its content keeps them however it moves, and
/// they sit above everything drawn before it where it shows and below everything drawn after.
struct OrderScope {
    offset: u32,
    tree: BoundsTree<ScaledPixels>,
    base: DrawOrder,
    /// The highest draw order in this scope and the scopes in it.
    max: DrawOrder,
    /// Where the content can show, unscrolled; `None` for a thumb, which shows along its track.
    region: Option<Bounds<ScaledPixels>>,
    content: Option<Bounds<ScaledPixels>>,
}

impl OrderScope {
    fn new(offset: u32, base: DrawOrder, region: Option<Bounds<ScaledPixels>>) -> Self {
        Self {
            offset,
            tree: BoundsTree::default(),
            base,
            max: base - 1,
            region,
            content: None,
        }
    }

    fn insert(&mut self, bounds: Bounds<ScaledPixels>) -> DrawOrder {
        let order = self.base - 1 + self.tree.insert(bounds);
        self.max = self.max.max(order);
        self.add_content(bounds);
        order
    }

    fn add_content(&mut self, bounds: Bounds<ScaledPixels>) {
        self.content = Some(
            self.content
                .map_or(bounds, |content| content.union(&bounds)),
        );
    }

    /// The first draw order of a scope opened in this one that shows within `region`, or
    /// anywhere for `None`.
    fn child_base(&mut self, region: Option<Bounds<ScaledPixels>>) -> DrawOrder {
        match region {
            Some(region) => self.base + self.tree.max_intersecting(&region),
            None => self.max + 1,
        }
    }

    /// Keeps whatever this scope draws next where `child` can show above all of it.
    fn close_child(&mut self, child: OrderScope) {
        if child.max < child.base {
            return;
        }
        // A thumb moves along a vertical track.
        let region = child.region.or_else(|| {
            child.content.map(|content| Bounds {
                origin: point(content.origin.x, ScaledPixels(-1e9)),
                size: Size {
                    width: content.size.width,
                    height: ScaledPixels(2e9),
                },
            })
        });
        if let Some(region) = region {
            self.tree
                .insert_with_order(region, child.max - (self.base - 1));
            self.add_content(region);
        }
        self.max = self.max.max(child.max);
    }
}

impl ComposeBase {
    pub(crate) fn new(operations: &PaintOperations) -> Self {
        let mut base = Self {
            primitives: Vec::new(),
            offsets: vec![OffsetNode::Root],
            clips: Vec::new(),
            effects: Vec::new(),
            rotations: Vec::new(),
        };
        let mut scopes = vec![OrderScope::new(0, 1, None)];
        let mut clip_stack: Vec<u32> = Vec::new();
        // Each clip as drawn unscrolled, for primitives that never move.
        let mut unscrolled_clips: Vec<Bounds<ScaledPixels>> = Vec::new();
        // Paint layers with the scope depth they were pushed at.
        let mut layer_stack: Vec<(DrawOrder, usize)> = Vec::new();
        let mut effect_stack: Vec<u32> = Vec::new();
        let mut rotation_stack: Vec<u32> = Vec::new();
        for (operation, delta) in operations.iter() {
            match operation {
                PaintOperation::Primitive(primitive) => {
                    let mut primitive = primitive.clone();
                    primitive.translate(delta);
                    let rotation = rotation_stack.last().copied();
                    let mut bounds = primitive.paint_bounds();
                    if let Some(rotation) = rotation {
                        let center = base.rotations[rotation as usize].center;
                        bounds = rotation_hull(bounds, center);
                    }
                    let bounds = bounds.intersect(&primitive.content_mask().bounds);
                    if bounds.is_empty() {
                        continue;
                    }
                    let depth = scopes.len();
                    let scope = scopes.last_mut().expect("root scope");
                    let clip = clip_stack.last().copied();
                    let effect = effect_stack.last().copied();
                    let moves = scope.offset != 0;
                    // Moving content keeps what its clips cut off at first; it may scroll in.
                    let order_bounds = match clip {
                        Some(clip) if !moves => bounds.intersect(&unscrolled_clips[clip as usize]),
                        _ => bounds,
                    };
                    if order_bounds.is_empty() {
                        continue;
                    }
                    let order = match layer_stack.last() {
                        Some(&(order, layer_depth)) if layer_depth == depth => order,
                        _ => scope.insert(order_bounds),
                    };
                    *primitive.order_mut() = order;
                    let nodes = if moves || effect.is_some() || rotation.is_some() {
                        Some(PrimitiveNodes {
                            offset: scope.offset,
                            clip,
                            effect,
                            rotation,
                        })
                    } else {
                        if let Some(clip) = clip {
                            let mask = primitive.content_mask_mut();
                            mask.bounds = mask.bounds.intersect(&unscrolled_clips[clip as usize]);
                        }
                        None
                    };
                    base.primitives.push((primitive, nodes));
                }
                PaintOperation::StartLayer(bounds) => {
                    let depth = scopes.len();
                    let mut bounds = *bounds;
                    bounds.origin += delta;
                    let order = scopes.last_mut().expect("root scope").insert(bounds);
                    layer_stack.push((order, depth));
                }
                PaintOperation::EndLayer => {
                    layer_stack.pop();
                }
                // Rows clip to the list's viewport, which stays put while its content moves.
                PaintOperation::PushClip(bounds) => {
                    let mut bounds = *bounds;
                    bounds.origin += delta;
                    base.push_clip(bounds, 0, &mut clip_stack, &mut unscrolled_clips);
                }
                PaintOperation::PopClip => {
                    clip_stack.pop();
                }
                PaintOperation::BeginScrollLayer {
                    id,
                    viewport,
                    nested,
                } => {
                    // A nested layer's viewport moves with the content of the layer around it.
                    let parent = scopes.last().expect("root scope").offset;
                    let mut viewport = *viewport;
                    viewport.origin += delta;
                    let unscrolled =
                        base.push_clip(viewport, parent, &mut clip_stack, &mut unscrolled_clips);
                    // A moving parent orders its content in unscrolled coordinates; intersecting
                    // with an outer fixed clip would truncate or empty the scope past the edge.
                    let region = if parent == 0 { unscrolled } else { viewport };
                    let offset = base.offsets.len() as u32;
                    let first = scopes
                        .last_mut()
                        .expect("root scope")
                        .child_base(Some(region));
                    base.offsets.push(OffsetNode::Layer {
                        id: *id,
                        horizontal: nested.is_some_and(|nested| nested.horizontal),
                        parent,
                        viewport: unscrolled,
                        first_order: first,
                    });
                    scopes.push(OrderScope::new(offset, first, Some(region)));
                }
                PaintOperation::BeginTranslation {
                    animation,
                    scale_factor,
                    clip,
                } => {
                    let parent = scopes.last().expect("root scope").offset;
                    let mut clip = *clip;
                    clip.origin += delta;
                    let unscrolled =
                        base.push_clip(clip, parent, &mut clip_stack, &mut unscrolled_clips);
                    let region = if parent == 0 { unscrolled } else { clip };
                    let offset = base.offsets.len() as u32;
                    base.offsets.push(OffsetNode::Translation {
                        animation: animation.clone(),
                        scale_factor: *scale_factor,
                        parent,
                    });
                    let first = scopes
                        .last_mut()
                        .expect("root scope")
                        .child_base(Some(region));
                    scopes.push(OrderScope::new(offset, first, Some(region)));
                }
                PaintOperation::BeginScrollThumb { layer, ratio } => {
                    let parent = scopes.last().expect("root scope").offset;
                    let offset = base.offsets.len() as u32;
                    base.offsets.push(OffsetNode::Thumb {
                        layer: *layer,
                        ratio: *ratio,
                        parent,
                    });
                    let first = scopes.last_mut().expect("root scope").child_base(None);
                    scopes.push(OrderScope::new(offset, first, None));
                }
                PaintOperation::EndScrollLayer
                | PaintOperation::EndScrollThumb
                | PaintOperation::EndTranslation => {
                    if matches!(
                        operation,
                        PaintOperation::EndScrollLayer | PaintOperation::EndTranslation
                    ) {
                        clip_stack.pop();
                    }
                    if scopes.len() > 1 {
                        let child = scopes.pop().expect("child scope");
                        scopes.last_mut().expect("root scope").close_child(child);
                    }
                }
                PaintOperation::NonFastScrollRegion(_) => {}
                PaintOperation::BeginOpacity(animation) => {
                    effect_stack.push(base.effects.len() as u32);
                    base.effects.push(EffectNode {
                        animation: animation.clone(),
                        parent: effect_stack.iter().rev().nth(1).copied(),
                    });
                }
                PaintOperation::EndOpacity => {
                    effect_stack.pop();
                }
                PaintOperation::BeginRotation { animation, center } => {
                    let parent = rotation_stack.last().copied();
                    rotation_stack.push(base.rotations.len() as u32);
                    base.rotations.push(RotationNode {
                        animation: animation.clone(),
                        center: *center + delta,
                        offset: scopes.last().expect("root scope").offset,
                        parent,
                    });
                }
                PaintOperation::EndRotation => {
                    rotation_stack.pop();
                }
            }
        }
        base.primitives
            .sort_by_key(|(primitive, _)| primitive.sort_key());
        base
    }

    /// Adds a clip in the coordinates of offset node `offset`; returns it as drawn unscrolled.
    fn push_clip(
        &mut self,
        bounds: Bounds<ScaledPixels>,
        offset: u32,
        clip_stack: &mut Vec<u32>,
        unscrolled_clips: &mut Vec<Bounds<ScaledPixels>>,
    ) -> Bounds<ScaledPixels> {
        let parent = clip_stack.last().copied();
        let unscrolled = parent.map_or(bounds, |parent| {
            bounds.intersect(&unscrolled_clips[parent as usize])
        });
        clip_stack.push(self.clips.len() as u32);
        self.clips.push(ClipNode {
            bounds,
            offset,
            parent,
        });
        unscrolled_clips.push(unscrolled);
        unscrolled
    }
}

#[derive(PartialEq)]
struct ComposeEval {
    offsets: Vec<Point<ScaledPixels>>,
    clips: Vec<Bounds<ScaledPixels>>,
    opacities: Vec<f32>,
    rotations: Vec<TransformationMatrix>,
}

pub(crate) struct PartialCompose<'a> {
    pub can_skip_unchanged: bool,
    pub previous_shift: &'a dyn Fn(ScrollLayerId) -> f32,
    pub previous_time: Instant,
    pub base_damage: &'a [Bounds<ScaledPixels>],
    pub viewport_size: (u32, u32),
}

impl ComposeBase {
    fn eval(&self, shift: &impl Fn(ScrollLayerId) -> f32, time: Instant) -> ComposeEval {
        let mut offsets: Vec<Point<ScaledPixels>> = Vec::with_capacity(self.offsets.len());
        for node in &self.offsets {
            let offset = match *node {
                OffsetNode::Root => Point::default(),
                OffsetNode::Layer {
                    id,
                    horizontal,
                    parent,
                    ..
                } => {
                    let mut offset = offsets[parent as usize];
                    if horizontal {
                        offset.x -= ScaledPixels(shift(id));
                    } else {
                        offset.y -= ScaledPixels(shift(id));
                    }
                    offset
                }
                OffsetNode::Translation {
                    ref animation,
                    scale_factor,
                    parent,
                } => offsets[parent as usize] + animation.value(time).scale(scale_factor),
                OffsetNode::Thumb {
                    layer,
                    ratio,
                    parent,
                } => {
                    let mut offset = offsets[parent as usize];
                    offset.y += ScaledPixels(shift(layer) * ratio);
                    offset
                }
            };
            offsets.push(offset);
        }
        let mut clips: Vec<Bounds<ScaledPixels>> = Vec::with_capacity(self.clips.len());
        for clip in &self.clips {
            let mut bounds = clip.bounds;
            bounds.origin += offsets[clip.offset as usize];
            let bounds = clip
                .parent
                .map_or(bounds, |parent| bounds.intersect(&clips[parent as usize]));
            clips.push(bounds);
        }
        let mut opacities: Vec<f32> = Vec::with_capacity(self.effects.len());
        for effect in &self.effects {
            let parent = effect
                .parent
                .map_or(1., |parent| opacities[parent as usize]);
            opacities.push(parent * effect.animation.value(time));
        }
        let mut rotations: Vec<TransformationMatrix> = Vec::with_capacity(self.rotations.len());
        for rotation in &self.rotations {
            let center = rotation.center + offsets[rotation.offset as usize];
            let matrix = rotation_at(center, rotation.animation.value(time));
            rotations.push(
                rotation
                    .parent
                    .map_or(matrix, |parent| rotations[parent as usize].compose(matrix)),
            );
        }
        ComposeEval {
            offsets,
            clips,
            opacities,
            rotations,
        }
    }

    fn compute_scroll_damage(
        &self,
        current: &ComposeEval,
        previous: &ComposeEval,
        partial: &PartialCompose<'_>,
    ) -> Option<PresentDamage> {
        let mut scroll_layer: Option<(u32, Bounds<ScaledPixels>, DrawOrder)> = None;
        for (index, node) in self.offsets.iter().enumerate() {
            let OffsetNode::Layer {
                horizontal,
                parent,
                viewport,
                first_order,
                ..
            } = *node
            else {
                continue;
            };
            let current_rel = current.offsets[index] - current.offsets[parent as usize];
            let previous_rel = previous.offsets[index] - previous.offsets[parent as usize];
            if current_rel == previous_rel {
                continue;
            }
            if horizontal || parent != 0 || scroll_layer.is_some() {
                return None;
            }
            scroll_layer = Some((index as u32, viewport, first_order));
        }
        let (scroll_offset_idx, viewport, first_order) = scroll_layer?;

        let delta = current.offsets[scroll_offset_idx as usize]
            - previous.offsets[scroll_offset_idx as usize];
        if delta.x.0 != 0. || delta.y.0 == 0. || (delta.y.0 - delta.y.0.round()).abs() >= 0.01 {
            return None;
        }
        let dy = delta.y.0.round() as i32;
        let (scroll_rect, mut dirty_rects) =
            compute_vertical_scroll_geometry(viewport, dy, partial.viewport_size)?;
        let scroll_delta = point(ScaledPixels(0.), ScaledPixels(dy as f32));

        let mut rigidly_scrolled = SmallVec::<[bool; 16]>::with_capacity(self.offsets.len());
        for (index, node) in self.offsets.iter().enumerate() {
            let is_rigid = if index as u32 == scroll_offset_idx {
                true
            } else {
                match *node {
                    OffsetNode::Root => false,
                    OffsetNode::Layer { parent, .. }
                    | OffsetNode::Translation { parent, .. }
                    | OffsetNode::Thumb { parent, .. } => {
                        let current_rel = current.offsets[index] - current.offsets[parent as usize];
                        let previous_rel =
                            previous.offsets[index] - previous.offsets[parent as usize];
                        rigidly_scrolled[parent as usize] && current_rel == previous_rel
                    }
                }
            };
            rigidly_scrolled.push(is_rigid);
        }

        let mut clip_compatible = SmallVec::<[bool; 16]>::with_capacity(self.clips.len());
        for clip in &self.clips {
            let offset_ok = clip.offset == 0 || rigidly_scrolled[clip.offset as usize];
            let parent_ok = clip
                .parent
                .is_none_or(|parent| clip_compatible[parent as usize]);
            clip_compatible.push(offset_ok && parent_ok);
        }

        let push_with_ghost =
            |dirty: &mut SmallVec<[Bounds<ScaledPixels>; 4]>, rect: Bounds<ScaledPixels>| {
                if rect.is_empty() {
                    return;
                }
                push_coalesced_rect(dirty, rect);
                let mut ghost = rect.intersect(&viewport);
                if !ghost.is_empty() {
                    ghost.origin += scroll_delta;
                    push_coalesced_rect(dirty, ghost.intersect(&scroll_rect));
                }
            };

        for &rect in partial.base_damage {
            push_with_ghost(&mut dirty_rects, rect);
        }

        for (primitive, nodes) in &self.primitives {
            let Some(nodes) = nodes else {
                let bounds = primitive.raster_bounds();
                let in_viewport = bounds.intersect(&viewport);
                if in_viewport.is_empty() {
                    continue;
                }
                if primitive.order() < first_order
                    && is_scroll_invariant_background(primitive, Point::default(), bounds, viewport)
                {
                    continue;
                }
                push_with_ghost(&mut dirty_rects, in_viewport);
                continue;
            };

            let is_rigid_scroll_member = rigidly_scrolled[nodes.offset as usize]
                && nodes
                    .clip
                    .is_none_or(|clip| clip_compatible[clip as usize]);
            let effect_changed = nodes.effect.is_some_and(|effect| {
                current.opacities[effect as usize] != previous.opacities[effect as usize]
            });
            let rotation_changed = nodes.rotation.is_some_and(|rotation| {
                current.rotations[rotation as usize] != previous.rotations[rotation as usize]
            });

            if is_rigid_scroll_member {
                if !effect_changed && !rotation_changed {
                    continue;
                }
                if nodes
                    .effect
                    .is_none_or(|effect| previous.opacities[effect as usize] > 0.)
                {
                    let mut shifted = primitive.dynamic_raster_bounds(
                        previous.offsets[nodes.offset as usize],
                        nodes
                            .rotation
                            .map(|rotation| previous.rotations[rotation as usize]),
                        nodes.clip.map(|clip| previous.clips[clip as usize]),
                    );
                    if !shifted.is_empty() {
                        shifted.origin += scroll_delta;
                        push_coalesced_rect(&mut dirty_rects, shifted.intersect(&scroll_rect));
                    }
                }
                if nodes
                    .effect
                    .is_none_or(|effect| current.opacities[effect as usize] > 0.)
                {
                    let bounds = primitive.dynamic_raster_bounds(
                        current.offsets[nodes.offset as usize],
                        nodes
                            .rotation
                            .map(|rotation| current.rotations[rotation as usize]),
                        nodes.clip.map(|clip| current.clips[clip as usize]),
                    );
                    push_coalesced_rect(&mut dirty_rects, bounds);
                }
                continue;
            }

            let offset_changed =
                current.offsets[nodes.offset as usize] != previous.offsets[nodes.offset as usize];
            let clip_changed = nodes
                .clip
                .is_some_and(|clip| current.clips[clip as usize] != previous.clips[clip as usize]);
            let changed = offset_changed || clip_changed || effect_changed || rotation_changed;
            let prev_visible = nodes
                .effect
                .is_none_or(|effect| previous.opacities[effect as usize] > 0.);
            let curr_visible = nodes
                .effect
                .is_none_or(|effect| current.opacities[effect as usize] > 0.);

            if prev_visible {
                let prev_bounds = primitive.dynamic_raster_bounds(
                    previous.offsets[nodes.offset as usize],
                    nodes
                        .rotation
                        .map(|rotation| previous.rotations[rotation as usize]),
                    nodes.clip.map(|clip| previous.clips[clip as usize]),
                );
                if changed {
                    push_with_ghost(&mut dirty_rects, prev_bounds);
                } else {
                    let in_viewport = prev_bounds.intersect(&viewport);
                    if !in_viewport.is_empty()
                        && !(primitive.order() < first_order
                            && nodes.rotation.is_none()
                            && is_scroll_invariant_background(
                                primitive,
                                previous.offsets[nodes.offset as usize],
                                prev_bounds,
                                viewport,
                            ))
                    {
                        push_with_ghost(&mut dirty_rects, in_viewport);
                    }
                }
            }
            if changed && curr_visible {
                let curr_bounds = primitive.dynamic_raster_bounds(
                    current.offsets[nodes.offset as usize],
                    nodes
                        .rotation
                        .map(|rotation| current.rotations[rotation as usize]),
                    nodes.clip.map(|clip| current.clips[clip as usize]),
                );
                push_coalesced_rect(&mut dirty_rects, curr_bounds);
            }
        }

        let dirty_rects = normalize_dirty_rects(&dirty_rects, partial.viewport_size)?;
        Some(PresentDamage {
            dirty_rects,
            scroll: Some(ScrollBlit {
                rect: scroll_rect,
                offset: scroll_delta,
            }),
        })
    }

    /// The frame with each composited scroll layer moved up by `shift` device pixels (its thumbs
    /// down in proportion) and opacity animations sampled at `time`.
    ///
    /// When `partial` is provided and the damaged region is smaller than most of the viewport,
    /// returns the snapped dirty rectangles (and optional scroll blit) and includes only
    /// primitives intersecting them. Returns `None` for a verified unchanged animation sample.
    pub(crate) fn compose<const COLLECT_STATS: bool>(
        &self,
        shift: impl Fn(ScrollLayerId) -> f32,
        time: Instant,
        partial: Option<PartialCompose<'_>>,
    ) -> Option<(Scene, Option<PresentDamage>, ComposeStats)> {
        let current = self.eval(&shift, time);
        let partial = partial.map(|partial| {
            let previous = self.eval(&partial.previous_shift, partial.previous_time);
            (partial, previous)
        });
        if let Some((partial, previous)) = &partial
            && partial.can_skip_unchanged
            && current == *previous
        {
            return None;
        }
        let damage = partial.and_then(|(partial, previous)| {
            if let Some(scroll_damage) = self.compute_scroll_damage(&current, &previous, &partial) {
                return Some(scroll_damage);
            }
            let mut dirty_rects = SmallVec::<[Bounds<ScaledPixels>; 4]>::new();
            for &rect in partial.base_damage {
                push_coalesced_rect(&mut dirty_rects, rect);
            }
            for (primitive, nodes) in &self.primitives {
                let Some(nodes) = nodes else {
                    continue;
                };
                let offset_changed = current.offsets[nodes.offset as usize]
                    != previous.offsets[nodes.offset as usize];
                let clip_changed = nodes.clip.is_some_and(|clip| {
                    current.clips[clip as usize] != previous.clips[clip as usize]
                });
                let effect_changed = nodes.effect.is_some_and(|effect| {
                    current.opacities[effect as usize] != previous.opacities[effect as usize]
                });
                let rotation_changed = nodes.rotation.is_some_and(|rotation| {
                    current.rotations[rotation as usize] != previous.rotations[rotation as usize]
                });
                if !(offset_changed || clip_changed || effect_changed || rotation_changed) {
                    continue;
                }
                if nodes
                    .effect
                    .is_none_or(|effect| previous.opacities[effect as usize] > 0.)
                {
                    let bounds = primitive.dynamic_raster_bounds(
                        previous.offsets[nodes.offset as usize],
                        nodes
                            .rotation
                            .map(|rotation| previous.rotations[rotation as usize]),
                        nodes.clip.map(|clip| previous.clips[clip as usize]),
                    );
                    push_coalesced_rect(&mut dirty_rects, bounds);
                }
                if nodes
                    .effect
                    .is_none_or(|effect| current.opacities[effect as usize] > 0.)
                {
                    let bounds = primitive.dynamic_raster_bounds(
                        current.offsets[nodes.offset as usize],
                        nodes
                            .rotation
                            .map(|rotation| current.rotations[rotation as usize]),
                        nodes.clip.map(|clip| current.clips[clip as usize]),
                    );
                    push_coalesced_rect(&mut dirty_rects, bounds);
                }
            }
            normalize_dirty_rects(&dirty_rects, partial.viewport_size).map(|dirty_rects| {
                PresentDamage {
                    dirty_rects,
                    scroll: None,
                }
            })
        });

        let dirty_rects = damage
            .as_ref()
            .map(|damage| damage.dirty_rects.as_slice());
        let mut scene = Scene::default();
        scene.animation_time = Some(time);
        let mut stats = ComposeStats::default();
        for (primitive, nodes) in &self.primitives {
            let Some(nodes) = nodes else {
                if let Some(dirty_rects) = dirty_rects
                    && !intersects_any(primitive.raster_bounds(), dirty_rects)
                {
                    continue;
                }
                scene.push_ordered(primitive.clone());
                continue;
            };
            if COLLECT_STATS {
                stats.dynamic_primitives += 1;
                if let Primitive::Path(path) = primitive {
                    stats.path_tiles += path.tile_count() as u64;
                }
            }
            if nodes
                .effect
                .is_some_and(|effect| current.opacities[effect as usize] <= 0.)
            {
                if COLLECT_STATS {
                    stats.culled_primitives += 1;
                    if let Primitive::Path(path) = primitive {
                        stats.culled_path_tiles += path.tile_count() as u64;
                    }
                }
                continue;
            }
            let mut primitive = primitive.clone();
            primitive.translate(current.offsets[nodes.offset as usize]);
            if let Some(rotation) = nodes.rotation {
                primitive.rotate(current.rotations[rotation as usize]);
            }
            if let Some(clip) = nodes.clip {
                let mask = primitive.content_mask_mut();
                mask.bounds = mask.bounds.intersect(&current.clips[clip as usize]);
            }
            if primitive
                .paint_bounds()
                .intersect(&primitive.content_mask().bounds)
                .is_empty()
                || dirty_rects
                    .is_some_and(|rects| !intersects_any(primitive.raster_bounds(), rects))
            {
                if COLLECT_STATS {
                    stats.culled_primitives += 1;
                    if let Primitive::Path(path) = &primitive {
                        stats.culled_path_tiles += path.tile_count() as u64;
                    }
                }
                continue;
            }
            if let Some(effect) = nodes.effect {
                primitive.multiply_opacity(current.opacities[effect as usize]);
            }
            scene.push_ordered(primitive);
        }
        debug_assert!(stats.culled_primitives <= stats.dynamic_primitives);
        debug_assert!(stats.culled_path_tiles <= stats.path_tiles);
        Some((scene, damage, stats))
    }
}

/// The depth step between consecutive quads in a frame with `quad_count` quads.
pub fn quad_depth_scale(quad_count: usize) -> f32 {
    let denominator = (quad_count.min((1 << 24) - 1) + 1).next_power_of_two();
    1.0 / denominator as f32
}

/// Maps a quad's index in [`Scene::quads`] to depth, with greater values closer.
pub fn quad_depth(quad_id: u32, scale: f32) -> f32 {
    ((quad_id + 1) as f32 * scale).min(1.0)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Default)]
#[cfg_attr(
    all(
        any(target_os = "linux", target_os = "freebsd"),
        not(any(feature = "x11", feature = "wayland"))
    ),
    allow(dead_code)
)]
pub(crate) enum PrimitiveKind {
    Shadow,
    #[default]
    Quad,
    Path,
    Underline,
    MonochromeSprite,
    SubpixelSprite,
    PolychromeSprite,
    Surface,
    NativeView,
}

#[derive(Clone)]
pub(crate) enum PaintOperation {
    Primitive(Primitive),
    StartLayer(Bounds<ScaledPixels>),
    EndLayer,
    PushClip(Bounds<ScaledPixels>),
    PopClip,
    /// Starts the rows of a composited list, or the content of a scroller nested in one, which
    /// the compositor moves within `viewport` by the scroll the main thread hasn't drawn yet.
    BeginScrollLayer {
        id: ScrollLayerId,
        viewport: Bounds<ScaledPixels>,
        /// Set for a nested scroller, whose layer the commit builds from this.
        nested: Option<NestedScroll>,
    },
    EndScrollLayer,
    /// Bounds in a scroll layer whose wheel events the main thread must handle.
    NonFastScrollRegion(Bounds<ScaledPixels>),
    /// Starts a scrollbar thumb, moving `ratio` pixels per pixel its layer scrolls.
    BeginScrollThumb {
        layer: ScrollLayerId,
        ratio: f32,
    },
    EndScrollThumb,
    /// Starts content whose opacity the compositor samples from the animation every frame.
    BeginOpacity(OpacityEffect),
    EndOpacity,
    /// Starts translated content, keeping its ancestor clip in the parent's coordinates.
    BeginTranslation {
        animation: TranslationAnimation,
        scale_factor: f32,
        clip: Bounds<ScaledPixels>,
    },
    EndTranslation,
    BeginRotation {
        animation: LoopAnimation,
        center: Point<ScaledPixels>,
    },
    EndRotation,
}

#[derive(Clone)]
#[expect(missing_docs)]
pub enum Primitive {
    Shadow(Shadow),
    Quad(Quad),
    Path(PaintedPath),
    Underline(Underline),
    MonochromeSprite(MonochromeSprite),
    SubpixelSprite(SubpixelSprite),
    PolychromeSprite(PolychromeSprite),
    Surface(PaintSurface),
    NativeView(PaintNativeView),
}

#[expect(missing_docs)]
impl Primitive {
    fn order(&self) -> DrawOrder {
        match self {
            Self::Shadow(value) => value.order,
            Self::Quad(value) => value.order,
            Self::Path(value) => value.order,
            Self::Underline(value) => value.order,
            Self::MonochromeSprite(value) => value.order,
            Self::SubpixelSprite(value) => value.order,
            Self::PolychromeSprite(value) => value.order,
            Self::Surface(value) => value.order,
            Self::NativeView(value) => value.order,
        }
    }

    fn order_mut(&mut self) -> &mut DrawOrder {
        match self {
            Self::Shadow(value) => &mut value.order,
            Self::Quad(value) => &mut value.order,
            Self::Path(value) => &mut value.order,
            Self::Underline(value) => &mut value.order,
            Self::MonochromeSprite(value) => &mut value.order,
            Self::SubpixelSprite(value) => &mut value.order,
            Self::PolychromeSprite(value) => &mut value.order,
            Self::Surface(value) => &mut value.order,
            Self::NativeView(value) => &mut value.order,
        }
    }

    /// How [`Scene::finish`] sorts primitives, with their kind first.
    fn sort_key(&self) -> (PrimitiveKind, DrawOrder, u32) {
        match self {
            Self::Shadow(value) => (PrimitiveKind::Shadow, value.order, 0),
            Self::Quad(value) => (PrimitiveKind::Quad, value.order, 0),
            Self::Path(value) => (PrimitiveKind::Path, value.order, 0),
            Self::Underline(value) => (PrimitiveKind::Underline, value.order, 0),
            Self::MonochromeSprite(value) => (
                PrimitiveKind::MonochromeSprite,
                value.order,
                value.tile.texture_id.index,
            ),
            Self::SubpixelSprite(value) => (
                PrimitiveKind::SubpixelSprite,
                value.order,
                value.tile.texture_id.index,
            ),
            Self::PolychromeSprite(value) => (
                PrimitiveKind::PolychromeSprite,
                value.order,
                value.tile.texture_id.index,
            ),
            Self::Surface(value) => (PrimitiveKind::Surface, value.order, 0),
            Self::NativeView(value) => (PrimitiveKind::NativeView, value.order, 0),
        }
    }

    fn content_mask_mut(&mut self) -> &mut ContentMask<ScaledPixels> {
        match self {
            Self::Shadow(value) => &mut value.content_mask,
            Self::Quad(value) => &mut value.content_mask,
            Self::Path(value) => &mut value.paint.content_mask,
            Self::Underline(value) => &mut value.content_mask,
            Self::MonochromeSprite(value) => &mut value.content_mask,
            Self::SubpixelSprite(value) => &mut value.content_mask,
            Self::PolychromeSprite(value) => &mut value.content_mask,
            Self::Surface(value) => &mut value.content_mask,
            Self::NativeView(value) => &mut value.content_mask,
        }
    }

    fn translate(&mut self, delta: Point<ScaledPixels>) {
        if delta == Point::default() {
            return;
        }
        let bounds = match self {
            Self::Shadow(value) => {
                value.element_bounds.origin += delta;
                &mut value.bounds
            }
            Self::Quad(value) => &mut value.bounds,
            Self::Path(value) => {
                value.offset += point(delta.x.0, delta.y.0);
                value.paint.bounds.origin += delta;
                &mut value.bounds
            }
            Self::Underline(value) => &mut value.bounds,
            Self::MonochromeSprite(value) => {
                value.transformation = value.transformation.keep_moved_by(delta);
                &mut value.bounds
            }
            Self::SubpixelSprite(value) => {
                value.transformation = value.transformation.keep_moved_by(delta);
                &mut value.bounds
            }
            Self::PolychromeSprite(value) => &mut value.bounds,
            Self::Surface(value) => &mut value.bounds,
            Self::NativeView(value) => &mut value.bounds,
        };
        bounds.origin += delta;
        self.content_mask_mut().bounds.origin += delta;
    }

    fn rotate(&mut self, rotation: TransformationMatrix) {
        match self {
            Self::MonochromeSprite(sprite) => {
                sprite.transformation = rotation.compose(sprite.transformation)
            }
            Self::SubpixelSprite(sprite) => {
                sprite.transformation = rotation.compose(sprite.transformation)
            }
            _ => {}
        }
    }

    pub(crate) fn paint_bounds(&self) -> Bounds<ScaledPixels> {
        let matrix = match self {
            Self::MonochromeSprite(sprite) => sprite.transformation,
            Self::SubpixelSprite(sprite) => sprite.transformation,
            _ => return *self.bounds(),
        };
        if matrix == TransformationMatrix::unit() {
            return *self.bounds();
        }
        transformed_bounds(*self.bounds(), matrix)
    }

    /// The device-pixel bounds this primitive can touch on screen, clipped to its `content_mask`.
    /// Unlike [`Self::paint_bounds`], this includes an outer shadow's Gaussian blur tail and uses
    /// `element_bounds` for inset shadows.
    pub(crate) fn raster_bounds(&self) -> Bounds<ScaledPixels> {
        let bounds = match self {
            Self::Shadow(shadow) => {
                if shadow.inset != 0 {
                    shadow.element_bounds
                } else {
                    shadow
                        .bounds
                        .dilate(ScaledPixels(3.0 * shadow.blur_radius.0))
                }
            }
            _ => self.paint_bounds(),
        };
        bounds.intersect(&self.content_mask().bounds)
    }

    fn dynamic_raster_bounds(
        &self,
        offset: Point<ScaledPixels>,
        rotation: Option<TransformationMatrix>,
        clip: Option<Bounds<ScaledPixels>>,
    ) -> Bounds<ScaledPixels> {
        let mut bounds = match (rotation, self) {
            (Some(rotation), Self::MonochromeSprite(sprite)) => {
                let mut bounds = sprite.bounds;
                bounds.origin += offset;
                let matrix = rotation.compose(sprite.transformation.keep_moved_by(offset));
                transformed_bounds(bounds, matrix)
            }
            (Some(rotation), Self::SubpixelSprite(sprite)) => {
                let mut bounds = sprite.bounds;
                bounds.origin += offset;
                let matrix = rotation.compose(sprite.transformation.keep_moved_by(offset));
                transformed_bounds(bounds, matrix)
            }
            _ => {
                let mut bounds = self.raster_bounds();
                bounds.origin += offset;
                return match clip {
                    Some(clip) => bounds.intersect(&clip),
                    None => bounds,
                };
            }
        };
        let mut mask = self.content_mask().bounds;
        mask.origin += offset;
        bounds = bounds.intersect(&mask);
        match clip {
            Some(clip) => bounds.intersect(&clip),
            None => bounds,
        }
    }

    fn multiply_opacity(&mut self, factor: f32) {
        match self {
            Self::Shadow(value) => value.color = value.color.opacity(factor),
            Self::Quad(value) => {
                value.background = value.background.opacity(factor);
                value.border_color = value.border_color.opacity(factor);
            }
            Self::Path(value) => value.paint.color = value.paint.color.opacity(factor),
            Self::Underline(value) => value.color = value.color.opacity(factor),
            Self::MonochromeSprite(value) => value.color = value.color.opacity(factor),
            Self::SubpixelSprite(value) => value.color = value.color.opacity(factor),
            Self::PolychromeSprite(value) => value.opacity *= factor.clamp(0., 1.),
            Self::Surface(_) | Self::NativeView(_) => {}
        }
    }

    pub fn bounds(&self) -> &Bounds<ScaledPixels> {
        match self {
            Primitive::Shadow(shadow) => &shadow.bounds,
            Primitive::Quad(quad) => &quad.bounds,
            Primitive::Path(path) => &path.bounds,
            Primitive::Underline(underline) => &underline.bounds,
            Primitive::MonochromeSprite(sprite) => &sprite.bounds,
            Primitive::SubpixelSprite(sprite) => &sprite.bounds,
            Primitive::PolychromeSprite(sprite) => &sprite.bounds,
            Primitive::Surface(surface) => &surface.bounds,
            Primitive::NativeView(native_view) => &native_view.bounds,
        }
    }

    pub fn content_mask(&self) -> &ContentMask<ScaledPixels> {
        match self {
            Primitive::Shadow(shadow) => &shadow.content_mask,
            Primitive::Quad(quad) => &quad.content_mask,
            Primitive::Path(path) => &path.paint.content_mask,
            Primitive::Underline(underline) => &underline.content_mask,
            Primitive::MonochromeSprite(sprite) => &sprite.content_mask,
            Primitive::SubpixelSprite(sprite) => &sprite.content_mask,
            Primitive::PolychromeSprite(sprite) => &sprite.content_mask,
            Primitive::Surface(surface) => &surface.content_mask,
            Primitive::NativeView(native_view) => &native_view.content_mask,
        }
    }
}

fn transformed_bounds(
    bounds: Bounds<ScaledPixels>,
    matrix: TransformationMatrix,
) -> Bounds<ScaledPixels> {
    let corners = [
        bounds.origin,
        bounds.bottom_right(),
        point(bounds.right(), bounds.top()),
        point(bounds.left(), bounds.bottom()),
    ];
    let mut minimum = point(ScaledPixels(f32::INFINITY), ScaledPixels(f32::INFINITY));
    let mut maximum = point(
        ScaledPixels(f32::NEG_INFINITY),
        ScaledPixels(f32::NEG_INFINITY),
    );
    for corner in corners {
        let [[a, b], [c, d]] = matrix.rotation_scale;
        let x = a * corner.x.0 + b * corner.y.0 + matrix.translation[0];
        let y = c * corner.x.0 + d * corner.y.0 + matrix.translation[1];
        minimum.x.0 = minimum.x.0.min(x);
        minimum.y.0 = minimum.y.0.min(y);
        maximum.x.0 = maximum.x.0.max(x);
        maximum.y.0 = maximum.y.0.max(y);
    }
    Bounds {
        origin: minimum,
        size: Size {
            width: maximum.x - minimum.x,
            height: maximum.y - minimum.y,
        },
    }
}

#[cfg_attr(
    all(
        any(target_os = "linux", target_os = "freebsd"),
        not(any(feature = "x11", feature = "wayland"))
    ),
    allow(dead_code)
)]
struct BatchIterator<'a> {
    shadows_start: usize,
    shadows_iter: Peekable<slice::Iter<'a, Shadow>>,
    quads_start: usize,
    quads_iter: Peekable<slice::Iter<'a, Quad>>,
    paths_start: usize,
    paths_iter: Peekable<slice::Iter<'a, PaintedPath>>,
    underlines_start: usize,
    underlines_iter: Peekable<slice::Iter<'a, Underline>>,
    monochrome_sprites_start: usize,
    monochrome_sprites_iter: Peekable<slice::Iter<'a, MonochromeSprite>>,
    subpixel_sprites_start: usize,
    subpixel_sprites_iter: Peekable<slice::Iter<'a, SubpixelSprite>>,
    polychrome_sprites_start: usize,
    polychrome_sprites_iter: Peekable<slice::Iter<'a, PolychromeSprite>>,
    surfaces_start: usize,
    surfaces_iter: Peekable<slice::Iter<'a, PaintSurface>>,
    native_views_start: usize,
    native_views_iter: Peekable<slice::Iter<'a, PaintNativeView>>,
}

impl<'a> Iterator for BatchIterator<'a> {
    type Item = PrimitiveBatch;

    fn next(&mut self) -> Option<Self::Item> {
        let mut orders_and_kinds = [
            (
                self.shadows_iter.peek().map(|s| s.order),
                PrimitiveKind::Shadow,
            ),
            (self.quads_iter.peek().map(|q| q.order), PrimitiveKind::Quad),
            (
                self.paths_iter.peek().map(|path| path.order),
                PrimitiveKind::Path,
            ),
            (
                self.underlines_iter.peek().map(|u| u.order),
                PrimitiveKind::Underline,
            ),
            (
                self.monochrome_sprites_iter.peek().map(|s| s.order),
                PrimitiveKind::MonochromeSprite,
            ),
            (
                self.subpixel_sprites_iter.peek().map(|s| s.order),
                PrimitiveKind::SubpixelSprite,
            ),
            (
                self.polychrome_sprites_iter.peek().map(|s| s.order),
                PrimitiveKind::PolychromeSprite,
            ),
            (
                self.surfaces_iter.peek().map(|s| s.order),
                PrimitiveKind::Surface,
            ),
            (
                self.native_views_iter
                    .peek()
                    .map(|native_view| native_view.order),
                PrimitiveKind::NativeView,
            ),
        ];
        orders_and_kinds.sort_by_key(|(order, kind)| (order.unwrap_or(u32::MAX), *kind));

        let first = orders_and_kinds[0];
        let second = orders_and_kinds[1];
        let (batch_kind, max_order_and_kind) = if first.0.is_some() {
            (first.1, (second.0.unwrap_or(u32::MAX), second.1))
        } else {
            return None;
        };

        match batch_kind {
            PrimitiveKind::Shadow => {
                let shadows_start = self.shadows_start;
                let mut shadows_end = shadows_start + 1;
                self.shadows_iter.next();
                while self
                    .shadows_iter
                    .next_if(|shadow| (shadow.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    shadows_end += 1;
                }
                self.shadows_start = shadows_end;
                Some(PrimitiveBatch::Shadows(shadows_start..shadows_end))
            }
            PrimitiveKind::Quad => {
                let quads_start = self.quads_start;
                let mut quads_end = quads_start + 1;
                self.quads_iter.next();
                while self
                    .quads_iter
                    .next_if(|quad| (quad.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    quads_end += 1;
                }
                self.quads_start = quads_end;
                Some(PrimitiveBatch::Quads(quads_start..quads_end))
            }
            PrimitiveKind::Path => {
                let paths_start = self.paths_start;
                let mut paths_end = paths_start + 1;
                self.paths_iter.next();
                while self
                    .paths_iter
                    .next_if(|path| (path.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    paths_end += 1;
                }
                self.paths_start = paths_end;
                Some(PrimitiveBatch::Paths(paths_start..paths_end))
            }
            PrimitiveKind::Underline => {
                let underlines_start = self.underlines_start;
                let mut underlines_end = underlines_start + 1;
                self.underlines_iter.next();
                while self
                    .underlines_iter
                    .next_if(|underline| (underline.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    underlines_end += 1;
                }
                self.underlines_start = underlines_end;
                Some(PrimitiveBatch::Underlines(underlines_start..underlines_end))
            }
            PrimitiveKind::MonochromeSprite => {
                let texture_id = self.monochrome_sprites_iter.peek().unwrap().tile.texture_id;
                let sprites_start = self.monochrome_sprites_start;
                let mut sprites_end = sprites_start + 1;
                self.monochrome_sprites_iter.next();
                while self
                    .monochrome_sprites_iter
                    .next_if(|sprite| {
                        (sprite.order, batch_kind) < max_order_and_kind
                            && sprite.tile.texture_id == texture_id
                    })
                    .is_some()
                {
                    sprites_end += 1;
                }
                self.monochrome_sprites_start = sprites_end;
                Some(PrimitiveBatch::MonochromeSprites {
                    texture_id,
                    range: sprites_start..sprites_end,
                })
            }
            PrimitiveKind::SubpixelSprite => {
                let texture_id = self.subpixel_sprites_iter.peek().unwrap().tile.texture_id;
                let sprites_start = self.subpixel_sprites_start;
                let mut sprites_end = sprites_start + 1;
                self.subpixel_sprites_iter.next();
                while self
                    .subpixel_sprites_iter
                    .next_if(|sprite| {
                        (sprite.order, batch_kind) < max_order_and_kind
                            && sprite.tile.texture_id == texture_id
                    })
                    .is_some()
                {
                    sprites_end += 1;
                }
                self.subpixel_sprites_start = sprites_end;
                Some(PrimitiveBatch::SubpixelSprites {
                    texture_id,
                    range: sprites_start..sprites_end,
                })
            }
            PrimitiveKind::PolychromeSprite => {
                let texture_id = self.polychrome_sprites_iter.peek().unwrap().tile.texture_id;
                let sprites_start = self.polychrome_sprites_start;
                let mut sprites_end = sprites_start + 1;
                self.polychrome_sprites_iter.next();
                while self
                    .polychrome_sprites_iter
                    .next_if(|sprite| {
                        (sprite.order, batch_kind) < max_order_and_kind
                            && sprite.tile.texture_id == texture_id
                    })
                    .is_some()
                {
                    sprites_end += 1;
                }
                self.polychrome_sprites_start = sprites_end;
                Some(PrimitiveBatch::PolychromeSprites {
                    texture_id,
                    range: sprites_start..sprites_end,
                })
            }
            PrimitiveKind::Surface => {
                let surfaces_start = self.surfaces_start;
                let mut surfaces_end = surfaces_start + 1;
                self.surfaces_iter.next();
                while self
                    .surfaces_iter
                    .next_if(|surface| (surface.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    surfaces_end += 1;
                }
                self.surfaces_start = surfaces_end;
                Some(PrimitiveBatch::Surfaces(surfaces_start..surfaces_end))
            }
            PrimitiveKind::NativeView => {
                let native_views_start = self.native_views_start;
                let mut native_views_end = native_views_start + 1;
                self.native_views_iter.next();
                while self
                    .native_views_iter
                    .next_if(|native_view| (native_view.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    native_views_end += 1;
                }
                self.native_views_start = native_views_end;
                Some(PrimitiveBatch::NativeViews(
                    native_views_start..native_views_end,
                ))
            }
        }
    }
}

#[derive(Debug)]
#[cfg_attr(
    all(
        any(target_os = "linux", target_os = "freebsd"),
        not(any(feature = "x11", feature = "wayland"))
    ),
    allow(dead_code)
)]
#[allow(missing_docs)]
pub enum PrimitiveBatch {
    Shadows(Range<usize>),
    Quads(Range<usize>),
    Paths(Range<usize>),
    Underlines(Range<usize>),
    MonochromeSprites {
        texture_id: AtlasTextureId,
        range: Range<usize>,
    },
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    SubpixelSprites {
        texture_id: AtlasTextureId,
        range: Range<usize>,
    },
    PolychromeSprites {
        texture_id: AtlasTextureId,
        range: Range<usize>,
    },
    Surfaces(Range<usize>),
    NativeViews(Range<usize>),
}

impl PrimitiveBatch {
    #[expect(missing_docs)]
    pub fn label(&self) -> String {
        match self {
            Self::Shadows(range) => format!("阴影 ({})", range.len()),
            Self::Quads(range) => format!("四边形 ({})", range.len()),
            Self::Paths(range) => format!("路径 ({})", range.len()),
            Self::Underlines(range) => format!("下划线 ({})", range.len()),
            Self::MonochromeSprites { texture_id, range } => {
                format!("单色精灵 ({}) 在图集 {}", range.len(), texture_id.index)
            }
            Self::SubpixelSprites { texture_id, range } => {
                format!("子像素精灵 ({}) 在图集 {}", range.len(), texture_id.index)
            }
            Self::PolychromeSprites { texture_id, range } => {
                format!("多色精灵 ({}) 在图集 {}", range.len(), texture_id.index)
            }
            Self::Surfaces(range) => format!("表面 ({})", range.len()),
            Self::NativeViews(range) => format!("原生视图 ({})", range.len()),
        }
    }
}

#[derive(Default, Debug, Copy, Clone)]
#[repr(C)]
#[expect(missing_docs)]
pub struct Quad {
    pub order: DrawOrder,
    pub border_style: BorderStyle,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub background: Background,
    pub border_color: Hsla,
    pub corner_radii: Corners<ScaledPixels>,
    pub border_widths: Edges<ScaledPixels>,
}

impl From<Quad> for Primitive {
    fn from(quad: Quad) -> Self {
        Primitive::Quad(quad)
    }
}

#[derive(Debug, Copy, Clone)]
#[repr(C)]
#[expect(missing_docs)]
pub struct Underline {
    pub order: DrawOrder,
    pub pad: u32, // align to 8 bytes
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub color: Hsla,
    pub thickness: ScaledPixels,
    pub wavy: PaddedBool32,
}

impl From<Underline> for Primitive {
    fn from(underline: Underline) -> Self {
        Primitive::Underline(underline)
    }
}

#[derive(Debug, Copy, Clone)]
#[repr(C)]
#[expect(missing_docs)]
pub struct Shadow {
    pub order: DrawOrder,
    pub blur_radius: ScaledPixels,
    pub bounds: Bounds<ScaledPixels>,
    pub corner_radii: Corners<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub color: Hsla,
    pub element_bounds: Bounds<ScaledPixels>,
    pub element_corner_radii: Corners<ScaledPixels>,
    /// 0 = drop shadow (rendered outside the element), 1 = inset shadow (rendered inside).
    pub inset: u32,
    pub pad: u32, // align to 8 bytes
}

impl From<Shadow> for Primitive {
    fn from(shadow: Shadow) -> Self {
        Primitive::Shadow(shadow)
    }
}

/// The style of a border.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[repr(C)]
pub enum BorderStyle {
    /// A solid border.
    #[default]
    Solid = 0,
    /// A dashed border.
    Dashed = 1,
}

/// A data type representing a 2 dimensional transformation that can be applied to an element.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct TransformationMatrix {
    /// 2x2 matrix containing rotation and scale,
    /// stored row-major
    pub rotation_scale: [[f32; 2]; 2],
    /// translation vector
    pub translation: [f32; 2],
}

impl Eq for TransformationMatrix {}

impl TransformationMatrix {
    /// The unit matrix, has no effect.
    pub fn unit() -> Self {
        Self {
            rotation_scale: [[1.0, 0.0], [0.0, 1.0]],
            translation: [0.0, 0.0],
        }
    }

    /// Move the origin by a given point
    pub fn translate(self, point: Point<ScaledPixels>) -> Self {
        self.compose(Self {
            rotation_scale: [[1.0, 0.0], [0.0, 1.0]],
            translation: [point.x.0, point.y.0],
        })
    }

    /// Clockwise rotation in radians around the origin
    pub fn rotate(self, angle: Radians) -> Self {
        self.compose(Self {
            rotation_scale: [
                [angle.0.cos(), -angle.0.sin()],
                [angle.0.sin(), angle.0.cos()],
            ],
            translation: [0.0, 0.0],
        })
    }

    /// Scale around the origin
    pub fn scale(self, size: Size<f32>) -> Self {
        self.compose(Self {
            rotation_scale: [[size.width, 0.0], [0.0, size.height]],
            translation: [0.0, 0.0],
        })
    }

    /// Perform matrix multiplication with another transformation
    /// to produce a new transformation that is the result of
    /// applying both transformations: first, `other`, then `self`.
    #[inline]
    pub fn compose(self, other: TransformationMatrix) -> TransformationMatrix {
        if other == Self::unit() {
            return self;
        }
        // Perform matrix multiplication
        TransformationMatrix {
            rotation_scale: [
                [
                    self.rotation_scale[0][0] * other.rotation_scale[0][0]
                        + self.rotation_scale[0][1] * other.rotation_scale[1][0],
                    self.rotation_scale[0][0] * other.rotation_scale[0][1]
                        + self.rotation_scale[0][1] * other.rotation_scale[1][1],
                ],
                [
                    self.rotation_scale[1][0] * other.rotation_scale[0][0]
                        + self.rotation_scale[1][1] * other.rotation_scale[1][0],
                    self.rotation_scale[1][0] * other.rotation_scale[0][1]
                        + self.rotation_scale[1][1] * other.rotation_scale[1][1],
                ],
            ],
            translation: [
                self.translation[0]
                    + self.rotation_scale[0][0] * other.translation[0]
                    + self.rotation_scale[0][1] * other.translation[1],
                self.translation[1]
                    + self.rotation_scale[1][0] * other.translation[0]
                    + self.rotation_scale[1][1] * other.translation[1],
            ],
        }
    }

    /// The transformation for a sprite whose bounds moved by `delta`, so that it still lands
    /// `delta` from where it was: the matrix applies to the sprite's window position.
    fn keep_moved_by(self, delta: Point<ScaledPixels>) -> Self {
        if self == Self::unit() {
            return self;
        }
        let [[a, b], [c, d]] = self.rotation_scale;
        let mut moved = self;
        moved.translation[0] += delta.x.0 - (a * delta.x.0 + b * delta.y.0);
        moved.translation[1] += delta.y.0 - (c * delta.x.0 + d * delta.y.0);
        moved
    }

    /// Apply transformation to a point, mainly useful for debugging
    pub fn apply(&self, point: Point<Pixels>) -> Point<Pixels> {
        let input = [point.x.0, point.y.0];
        let mut output = self.translation;
        for (i, output_cell) in output.iter_mut().enumerate() {
            for (k, input_cell) in input.iter().enumerate() {
                *output_cell += self.rotation_scale[i][k] * *input_cell;
            }
        }
        Point::new(output[0].into(), output[1].into())
    }
}

impl Default for TransformationMatrix {
    fn default() -> Self {
        Self::unit()
    }
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
#[expect(missing_docs)]
pub struct MonochromeSprite {
    pub order: DrawOrder,
    pub pad: u32,
    pub tile: AtlasTile,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub color: Hsla,
    pub transformation: TransformationMatrix,
}

impl From<MonochromeSprite> for Primitive {
    fn from(sprite: MonochromeSprite) -> Self {
        Primitive::MonochromeSprite(sprite)
    }
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
#[expect(missing_docs)]
pub struct SubpixelSprite {
    pub order: DrawOrder,
    pub pad: u32, // align to 8 bytes
    pub tile: AtlasTile,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub color: Hsla,
    pub transformation: TransformationMatrix,
}

impl From<SubpixelSprite> for Primitive {
    fn from(sprite: SubpixelSprite) -> Self {
        Primitive::SubpixelSprite(sprite)
    }
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PolychromeSprite {
    pub order: DrawOrder,
    pub pad: u32,
    pub tile: AtlasTile,
    pub grayscale: PaddedBool32,
    pub opacity: f32,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub corner_radii: Corners<ScaledPixels>,
}

impl From<PolychromeSprite> for Primitive {
    fn from(sprite: PolychromeSprite) -> Self {
        Primitive::PolychromeSprite(sprite)
    }
}

#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct PaintSurface {
    pub order: DrawOrder,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub image_buffer: objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>,
}

impl From<PaintSurface> for Primitive {
    fn from(surface: PaintSurface) -> Self {
        Primitive::Surface(surface)
    }
}

/// A native view's opening in the rendered scene. It replaces earlier drawing
/// within its clip, and drawing after it covers the native view.
#[derive(Clone, Copy, Debug)]
pub struct PaintNativeView {
    /// The view's position among the scene's other primitives.
    pub order: DrawOrder,
    /// The view these bounds belong to.
    pub id: NativeViewId,
    /// The hitbox that decides whether a mouse position reaches the view.
    pub hitbox_id: HitboxId,
    /// Where the view is laid out, before clipping.
    pub bounds: Bounds<ScaledPixels>,
    /// The clip applied to the view.
    pub content_mask: ContentMask<ScaledPixels>,
    /// The color shown where the platform view has not caught up with these bounds.
    pub background: Hsla,
}

impl From<PaintNativeView> for Primitive {
    fn from(native_view: PaintNativeView) -> Self {
        Primitive::NativeView(native_view)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PathCurve {
    pub p0: Point<f32>,
    pub p1: Point<f32>,
    pub a: Point<f32>,
    pub b: Point<f32>,
    pub sign: f32,
    pub pad: u32, // align to 8 bytes
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PathPaint {
    /// The path's bounds, in device pixels.
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub color: Background,
    pub even_odd: PaddedBool32,
    pub pad: u32, // align to 8 bytes
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PathTile {
    pub paint: u32,
    pub curve_start: u32,
    pub curve_count: u32,
    pub backdrop: i32,
    pub top_left: Point<f32>,
    pub bottom_right: Point<f32>,
    pub reference: Point<f32>,
    pub curves_top_left: Point<f32>,
    pub curves_bottom_right: Point<f32>,
}

#[derive(Clone, Debug)]
#[expect(missing_docs)]
pub struct PaintedPath {
    order: DrawOrder,
    bounds: Bounds<ScaledPixels>,
    tiles: Arc<PathTiles>,
    offset: Point<f32>,
    paint: PathPaint,
}

#[expect(missing_docs)]
impl PaintedPath {
    /// Bins `path` into tiles, to be filled with `color` within `content_mask`.
    pub fn new(
        path: Path,
        scale_factor: f32,
        content_mask: ContentMask<Pixels>,
        color: Background,
    ) -> Self {
        let content_mask = content_mask.scale(scale_factor);
        let mut tiles = path.bin(scale_factor);
        tiles.retain_visible(content_mask.bounds);
        let paint = PathPaint {
            bounds: tiles.bounds(),
            content_mask,
            color,
            even_odd: path.even_odd().into(),
            pad: 0,
        };
        Self {
            order: 0,
            bounds: tiles.painted_bounds(),
            tiles: Arc::new(tiles),
            offset: Point::default(),
            paint,
        }
    }

    /// Returns the painted bounds clipped to the content mask, in device pixels.
    pub fn clipped_bounds(&self) -> Bounds<ScaledPixels> {
        self.bounds.intersect(&self.paint.content_mask.bounds)
    }

    pub fn tile_count(&self) -> usize {
        self.tiles.tiles().len()
    }

    pub fn append_to(
        &self,
        paints: &mut Vec<PathPaint>,
        curves: &mut Vec<PathCurve>,
        tiles: &mut Vec<PathTile>,
    ) {
        let paint_index = paints.len() as u32;
        let curve_start = curves.len() as u32;
        paints.push(self.paint);
        curves.extend(self.tiles.curves().iter().map(|curve| PathCurve {
            p0: curve.p0 + self.offset,
            p1: curve.p1 + self.offset,
            ..*curve
        }));
        tiles.extend(self.tiles.tiles().iter().map(|tile| PathTile {
            paint: paint_index,
            curve_start: curve_start + tile.curve_start,
            top_left: tile.top_left + self.offset,
            bottom_right: tile.bottom_right + self.offset,
            reference: tile.reference + self.offset,
            curves_top_left: tile.curves_top_left + self.offset,
            curves_bottom_right: tile.curves_bottom_right + self.offset,
            ..*tile
        }));
    }
}

/// What a renderer uploads a scene's paths from, kept across frames so filling it
/// doesn't allocate.
#[derive(Default)]
#[expect(missing_docs)]
pub struct PathBuffers {
    pub paints: Vec<PathPaint>,
    pub curves: Vec<PathCurve>,
    pub tiles: Vec<PathTile>,
}

impl PathBuffers {
    /// Replaces the contents with those of `paths`.
    pub fn fill(&mut self, paths: &[PaintedPath]) {
        self.paints.clear();
        self.curves.clear();
        self.tiles.clear();
        for path in paths {
            path.append_to(&mut self.paints, &mut self.curves, &mut self.tiles);
        }
    }
}

impl From<PaintedPath> for Primitive {
    fn from(path: PaintedPath) -> Self {
        Primitive::Path(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(x: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(ScaledPixels(x), ScaledPixels(0.)),
            size: Size {
                width: ScaledPixels(10.),
                height: ScaledPixels(10.),
            },
        }
    }

    fn quad(x: f32) -> Quad {
        Quad {
            bounds: square(x),
            content_mask: ContentMask { bounds: square(x) },
            ..Quad::default()
        }
    }

    fn native_view(hitbox_id: HitboxId, x: f32) -> PaintNativeView {
        PaintNativeView {
            order: 0,
            id: NativeViewId::for_test(1),
            hitbox_id,
            bounds: square(x),
            content_mask: ContentMask { bounds: square(x) },
            background: Hsla::default(),
        }
    }

    #[test]
    fn cached_present_does_not_replay_an_older_opacity_sample() {
        use crate::compositor::{CompositorCommit, WindowCompositor};
        use std::time::Duration;

        let compositor = WindowCompositor::new();
        let start = Instant::now();
        let mut scene = Scene::default();
        scene.set_animation_time(start);
        scene.push_opacity(OpacityEffect::Loop(LoopAnimation {
            start,
            duration: Duration::from_secs(1),
            easing: Arc::new(|phase| phase),
        }));
        scene.insert_primitive(quad(0.));
        scene.pop_opacity();
        scene.finish();
        compositor.commit(CompositorCommit::new(
            scene.paint_operations().clone(),
            Vec::new(),
            1.,
            start,
            None,
        ));
        assert!(!compositor.take_present(false));
        compositor.main_presented();
        compositor.draw(start + Duration::from_millis(500), None, |_, _| true);
        assert!(compositor.take_present(true));

        compositor.clear();
        assert!(!compositor.take_present(true));
    }

    #[test]
    fn native_view_splits_an_open_layer() {
        let mut scene = Scene::default();
        scene.push_layer(square(0.));
        scene.insert_primitive(quad(0.));
        scene.insert_primitive(native_view(HitboxId::placeholder(), 0.));
        scene.insert_primitive(quad(0.));
        scene.pop_layer();
        scene.finish();

        assert_eq!(
            scene.batches().map(|batch| batch.label()).collect::<Vec<_>>(),
            ["四边形 (1)", "原生视图 (1)", "四边形 (1)"]
        );
    }

    #[test]
    fn overlaps_after_a_native_view_keep_their_actual_orders() {
        let mut scene = Scene::default();
        scene.push_layer(square(0.));
        scene.push_layer(square(0.));
        scene.insert_primitive(native_view(HitboxId::placeholder(), 0.));
        scene.insert_primitive(quad(0.));
        scene.pop_layer();
        scene.insert_primitive(quad(0.));
        scene.pop_layer();
        scene.insert_primitive(quad(0.));
        scene.finish();

        let mut previous = scene.native_views.first().expect("native view").order;
        for quad in &scene.quads {
            assert!(quad.order > previous);
            previous = quad.order;
        }
    }

    #[test]
    fn native_view_replay_preserves_layer_boundaries() {
        let mut source = Scene::default();
        source.push_layer(square(0.));
        source.insert_primitive(quad(0.));
        source.insert_primitive(native_view(HitboxId::placeholder(), 0.));
        source.insert_primitive(quad(0.));
        source.pop_layer();
        source.finish();

        let mut replayed = Scene::default();
        replayed.replay(0..source.len(), &source);
        replayed.finish();
        assert_eq!(
            source.batches().map(|batch| batch.label()).collect::<Vec<_>>(),
            replayed.batches().map(|batch| batch.label()).collect::<Vec<_>>()
        );
        assert_eq!(
            source.quads.iter().map(|quad| quad.order).collect::<Vec<_>>(),
            replayed.quads.iter().map(|quad| quad.order).collect::<Vec<_>>()
        );
    }

    #[test]
    fn cached_native_free_content_replays_above_a_native_view() {
        let mut source = Scene::default();
        source.insert_primitive(quad(0.));
        source.insert_primitive(quad(0.));
        source.finish();

        let mut replayed = Scene::default();
        replayed.replay(0..source.len(), &source);
        replayed.clear();
        replayed.insert_primitive(native_view(HitboxId::placeholder(), 0.));
        replayed.replay(0..source.len(), &source);
        replayed.finish();
        let mut previous = replayed.native_views.first().expect("native view").order;
        for quad in &replayed.quads {
            assert!(quad.order > previous);
            previous = quad.order;
        }

        replayed.clear();
        replayed.replay(0..source.len(), &source);
        replayed.finish();
        assert!(replayed.native_views.is_empty());
        assert_eq!(replayed.native_view_order_floor, 0);
        assert_eq!(
            source.quads.iter().map(|quad| quad.order).collect::<Vec<_>>(),
            replayed.quads.iter().map(|quad| quad.order).collect::<Vec<_>>()
        );
    }

    #[test]
    fn repeated_native_view_keeps_the_first_painted_hitbox_when_replayed() {
        let first = HitboxId::placeholder();
        let mut source = Scene::default();
        source.insert_primitive(native_view(first, 0.));
        source.insert_primitive(native_view(first.next(), 20.));
        source.finish();

        let mut replayed = Scene::default();
        replayed.replay(0..source.len(), &source);
        replayed.finish();
        assert_eq!(replayed.native_views.len(), 1);
        let shown = replayed.native_views.first().expect("native view");
        assert_eq!(shown.hitbox_id, first);
        assert_eq!(shown.bounds, square(0.));
        assert!(!replayed.can_replay_translated(0..replayed.len()));
    }
}
