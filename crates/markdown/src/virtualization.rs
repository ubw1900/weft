//! Top-level block virtualization for long Markdown inside a scrolling parent.
//!
//! Blocks far from the visible region are replaced by placeholders sized from
//! geometry measured when the blocks were last built. Each block records its
//! own border-box height and the actual spacing to the previous block. The
//! spacing comes from layout rather than style margins, because block layout
//! collapses child margins through their parents (a list's last item margin,
//! a quote that starts with a heading).

use std::cell::{Cell, RefCell};
use std::collections::{VecDeque, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::mem::size_of;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use collections::HashMap;
use gpui::{
    AnyElement, App, DefiniteLength, Element, ElementId, GlobalElementId, InspectorElementId,
    LayoutId, Pixels, Point, StyleRefinement, TextStyle, TextStyleRefinement, Window,
};

use crate::parser::{MarkdownEvent, MarkdownTag, MarkdownTagEnd};
use crate::{HeadingLevelStyles, LineText, MarkdownStyle, ParsedMarkdown};

/// Lines in each part of a long top-level code block, which is split into blocks of its own so
/// that only the parts near the visible region are built. Shorter code blocks stay whole.
const CODE_SEGMENT_LINES: usize = 32;

/// A part of a long code block split into several blocks.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CodeSegment {
    /// The source of the lines it shows.
    pub(crate) lines: Range<usize>,
    pub(crate) first: bool,
    pub(crate) last: bool,
}

/// The geometry-relevant inputs that are known before layout. The container
/// width is only known in prepaint and is tracked separately.
#[derive(Clone, PartialEq)]
pub(crate) struct GeometryKey {
    rem_size: Pixels,
    scale_factor: f32,
    font_generation: usize,
    inherited_text_style: TextStyle,
    base_text_style: TextStyle,
    container_style: StyleRefinement,
    code_block: StyleRefinement,
    code_block_overflow_x_scroll: bool,
    inline_code: TextStyleRefinement,
    code_span_prefix_icon: bool,
    block_quote: TextStyleRefinement,
    link: TextStyleRefinement,
    heading: StyleRefinement,
    heading_level_styles: Option<HeadingLevelStyles>,
    paragraph_spacing: Pixels,
    paragraph_line_height: DefiniteLength,
    list_spacing: Pixels,
    table_cell_padding: Point<Pixels>,
    height_is_multiple_of_line_height: bool,
    table_columns_min_size: bool,
    soft_break_as_hard_break: bool,
    syntax: usize,
}

impl GeometryKey {
    pub(crate) fn new(style: &MarkdownStyle, window: &Window) -> Self {
        Self {
            rem_size: window.rem_size(),
            scale_factor: window.scale_factor(),
            font_generation: window.text_system().font_generation(),
            inherited_text_style: window.text_style(),
            base_text_style: style.base_text_style.clone(),
            container_style: style.container_style.clone(),
            code_block: style.code_block.clone(),
            code_block_overflow_x_scroll: style.code_block_overflow_x_scroll,
            inline_code: style.inline_code.clone(),
            code_span_prefix_icon: style.code_span_prefix_icon.is_some(),
            block_quote: style.block_quote.clone(),
            link: style.link.clone(),
            heading: style.heading.clone(),
            heading_level_styles: style.heading_level_styles.clone(),
            paragraph_spacing: style.paragraph_spacing,
            paragraph_line_height: style.paragraph_line_height,
            list_spacing: style.list_spacing,
            table_cell_padding: style.table_cell_padding,
            height_is_multiple_of_line_height: style.height_is_multiple_of_line_height,
            table_columns_min_size: style.table_columns_min_size,
            soft_break_as_hard_break: style.soft_break_as_hard_break,
            syntax: Arc::as_ptr(&style.syntax) as usize,
        }
    }
}

/// One top-level block, delimited by its `RootStart` and `RootEnd` events, or one part of a
/// long top-level code block.
pub(crate) struct BlockInfo {
    /// Event indices from `RootStart` through `RootEnd`, end exclusive. The parts of a code
    /// block share theirs.
    pub(crate) events: Range<usize>,
    pub(crate) source: Range<usize>,
    /// Covers the source and whether the block touches either end of the
    /// document, which changes the margins `push_div` forces to zero.
    fingerprint: u64,
    can_placeholder: bool,
    /// Source starts of the code blocks inside this block.
    pub(crate) code_blocks: Vec<usize>,
    pub(crate) segment: Option<CodeSegment>,
}

struct BlockRecord {
    height: Pixels,
    /// Spacing to the previous block's border box, with the previous block's
    /// fingerprint when it was measured.
    gap_before: Option<(Pixels, u64)>,
    lines: Rc<[Rc<LineText>]>,
    retained_bytes: usize,
}

#[derive(Default)]
struct RecentBlockCaches {
    entries: VecDeque<RecentBlockCache>,
    retained_bytes: usize,
}

struct RecentBlockCache {
    window: gpui::WindowId,
    id: GlobalElementId,
    cache: Rc<RefCell<BlockCache>>,
    retained_bytes: usize,
}

#[derive(Default)]
struct GlobalRecentBlockCaches(RefCell<RecentBlockCaches>);

impl gpui::Global for GlobalRecentBlockCaches {}

/// Per-window, per-element block geometry, kept as element state.
#[derive(Default)]
pub(crate) struct BlockCache {
    // Recent geometry must not keep an obsolete parse alive after a message is removed.
    events: Option<std::sync::Weak<[(Range<usize>, MarkdownEvent)]>>,
    options: (bool, bool, bool),
    pub(crate) blocks: Vec<BlockInfo>,
    records: Vec<Option<BlockRecord>>,
    key: Option<GeometryKey>,
    width: Option<Pixels>,
    /// The last visible region, relative to the first block's top.
    last_visible: Option<Range<Pixels>>,
    scroll_delta: Pixels,
    offsets: Vec<Range<Pixels>>,
    prefix_bottoms: Vec<Pixels>,
    suffix_tops: Vec<Pixels>,
    required: Vec<usize>,
    index_valid: bool,
    measured_prefix: usize,
    progressive_limit: Option<usize>,
    measurement_pending: bool,
    retained_bytes: usize,
}

impl RecentBlockCaches {
    fn take(
        &mut self,
        window: gpui::WindowId,
        id: &GlobalElementId,
    ) -> Option<Rc<RefCell<BlockCache>>> {
        let index = self
            .entries
            .iter()
            .position(|entry| entry.window == window && entry.id == *id)?;
        let entry = self.entries.remove(index)?;
        self.retained_bytes -= entry.retained_bytes;
        Some(entry.cache)
    }
}

impl BlockCache {
    pub(crate) fn take_recent(
        id: &GlobalElementId,
        window: &Window,
        cx: &App,
    ) -> Option<Rc<RefCell<Self>>> {
        cx.try_global::<GlobalRecentBlockCaches>()?
            .0
            .borrow_mut()
            .take(window.window_handle().window_id(), id)
    }

    pub(crate) fn retain_recent(
        cache: &Rc<RefCell<Self>>,
        id: &GlobalElementId,
        window: &Window,
        cx: &mut App,
    ) {
        const MAX_ENTRIES: usize = 64;
        // Charge shared line and event allocations to each entry. Allocator and shared style
        // overhead are not measured, so this bounds accounted data rather than process memory.
        const MAX_BYTES: usize = 8 * 1024 * 1024;

        let retained_bytes = {
            let mut cache = cache.borrow_mut();
            cache.ensure_index();
            size_of::<Self>()
                + size_of::<RecentBlockCache>()
                + id.len() * size_of::<ElementId>()
                + cache.blocks.capacity() * size_of::<BlockInfo>()
                + cache.records.capacity() * size_of::<Option<BlockRecord>>()
                + cache.offsets.capacity() * size_of::<Range<Pixels>>()
                + cache.prefix_bottoms.capacity() * size_of::<Pixels>()
                + cache.suffix_tops.capacity() * size_of::<Pixels>()
                + cache.required.capacity() * size_of::<usize>()
                + cache.retained_bytes
        };
        if cx.try_global::<GlobalRecentBlockCaches>().is_none() {
            cx.set_global(GlobalRecentBlockCaches::default());
        }
        let mut recent = cx.global::<GlobalRecentBlockCaches>().0.borrow_mut();
        let window = window.window_handle().window_id();
        drop(recent.take(window, id));
        if retained_bytes > MAX_BYTES {
            return;
        }
        while recent.entries.len() >= MAX_ENTRIES
            || recent.retained_bytes + retained_bytes > MAX_BYTES
        {
            let Some(entry) = recent.entries.pop_front() else {
                break;
            };
            recent.retained_bytes -= entry.retained_bytes;
        }
        recent.retained_bytes += retained_bytes;
        recent.entries.push_back(RecentBlockCache {
            window,
            id: id.clone(),
            cache: cache.clone(),
            retained_bytes,
        });
    }

    fn ensure_index(&mut self) {
        if self.index_valid {
            return;
        }
        self.offsets.clear();
        self.prefix_bottoms.clear();
        self.suffix_tops.clear();
        self.required.clear();
        let mut top = Pixels::ZERO;
        let mut maximum_bottom = Pixels::MIN;
        for block in 0..self.blocks.len() {
            top += self.gap(block).unwrap_or_default();
            let bottom = top
                + self
                    .record(block)
                    .map_or(Pixels::ZERO, |record| record.height);
            self.offsets.push(top..bottom);
            maximum_bottom = maximum_bottom.max(bottom);
            self.prefix_bottoms.push(maximum_bottom);
            if !self.can_placeholder(block) {
                self.required.push(block);
            }
            top = bottom;
        }
        // Prefix maxima and suffix minima also handle overlapping blocks from negative margins.
        self.suffix_tops.resize(self.blocks.len(), Pixels::ZERO);
        let mut minimum_top = Pixels::MAX;
        for block in (0..self.blocks.len()).rev() {
            minimum_top = minimum_top.min(self.offsets[block].start);
            self.suffix_tops[block] = minimum_top;
        }
        self.index_valid = true;
    }

    fn intersecting_blocks(&self, visible: &Range<Pixels>) -> Range<usize> {
        let first = self
            .prefix_bottoms
            .partition_point(|bottom| *bottom < visible.start);
        let end = self.suffix_tops.partition_point(|top| *top <= visible.end);
        first..end.max(first)
    }
}

impl BlockCache {
    /// Rebuilds the block table when the parse changes, keeping the records of
    /// blocks whose start and fingerprint are unchanged. With `split_code_blocks`,
    /// each long top-level code block becomes blocks of `CODE_SEGMENT_LINES` lines.
    pub(crate) fn sync(
        &mut self,
        parsed: &ParsedMarkdown,
        render_mermaid_diagrams: bool,
        custom_code_blocks: bool,
        split_code_blocks: bool,
    ) {
        let options = (render_mermaid_diagrams, custom_code_blocks, split_code_blocks);
        if self.options == options
            && self
                .events
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
                .is_some_and(|events| Arc::ptr_eq(&events, &parsed.events))
        {
            return;
        }
        self.events = Some(Arc::downgrade(&parsed.events));
        self.options = options;

        let markdown_end = parsed.events.last().map_or(0, |(range, _)| range.end);
        let mut blocks = Vec::new();
        let mut current: Option<BlockInfo> = None;
        for (index, (range, event)) in parsed.events.iter().enumerate() {
            match event {
                MarkdownEvent::RootStart => {
                    current = Some(BlockInfo {
                        events: index..index,
                        source: range.clone(),
                        fingerprint: 0,
                        can_placeholder: true,
                        code_blocks: Vec::new(),
                        segment: None,
                    });
                }
                MarkdownEvent::RootEnd(_) => {
                    if let Some(mut block) = current.take() {
                        block.events.end = index + 1;
                        let segments = (split_code_blocks && block.can_placeholder)
                            .then(|| code_segments(parsed, &block.events))
                            .flatten();
                        match segments {
                            Some(segments) => {
                                for segment in segments {
                                    // The first and last parts hold the fences.
                                    let start = if segment.first {
                                        block.source.start
                                    } else {
                                        segment.lines.start
                                    };
                                    let end = if segment.last {
                                        block.source.end
                                    } else {
                                        segment.lines.end
                                    };
                                    let source = start..end;
                                    let mut hasher = DefaultHasher::new();
                                    parsed.source[source.clone()].hash(&mut hasher);
                                    (source.start == 0).hash(&mut hasher);
                                    (source.end == markdown_end).hash(&mut hasher);
                                    (segment.first, segment.last).hash(&mut hasher);
                                    blocks.push(BlockInfo {
                                        events: block.events.clone(),
                                        source,
                                        fingerprint: hasher.finish(),
                                        can_placeholder: true,
                                        code_blocks: block.code_blocks.clone(),
                                        segment: Some(segment),
                                    });
                                }
                            }
                            None => {
                                let mut hasher = DefaultHasher::new();
                                parsed.source[block.source.clone()].hash(&mut hasher);
                                (block.source.start == 0).hash(&mut hasher);
                                (block.source.end == markdown_end).hash(&mut hasher);
                                block.fingerprint = hasher.finish();
                                blocks.push(block);
                            }
                        }
                    }
                }
                MarkdownEvent::Start(
                    MarkdownTag::Image { .. }
                    | MarkdownTag::Table(_)
                    | MarkdownTag::HtmlBlock
                    | MarkdownTag::FootnoteDefinition(_)
                    | MarkdownTag::MetadataBlock(_),
                )
                | MarkdownEvent::Html => {
                    if let Some(block) = &mut current {
                        block.can_placeholder = false;
                    }
                }
                MarkdownEvent::Start(MarkdownTag::CodeBlock { .. }) => {
                    if let Some(block) = &mut current {
                        if custom_code_blocks
                            || (render_mermaid_diagrams
                                && parsed.mermaid_diagrams.contains_key(&range.start))
                        {
                            block.can_placeholder = false;
                        }
                        block.code_blocks.push(range.start);
                    }
                }
                _ => {}
            }
        }

        let mut old_records: HashMap<(usize, u64), BlockRecord> = self
            .blocks
            .iter()
            .zip(self.records.drain(..))
            .filter_map(|(block, record)| Some(((block.source.start, block.fingerprint), record?)))
            .collect();
        self.records = blocks
            .iter()
            .map(|block| old_records.remove(&(block.source.start, block.fingerprint)))
            .collect();
        self.blocks = blocks;
        self.measured_prefix = self
            .records
            .iter()
            .take_while(|record| record.is_some())
            .count();
        self.retained_bytes = parsed.events.len() * size_of::<(Range<usize>, MarkdownEvent)>()
            + self
                .blocks
                .iter()
                .map(|block| block.code_blocks.capacity() * size_of::<usize>())
                .sum::<usize>()
            + self
                .records
                .iter()
                .flatten()
                .map(|record| record.retained_bytes)
                .sum::<usize>();
        self.index_valid = false;
    }

    /// The block after the parts of the split code block whose first part is `block`.
    pub(crate) fn segments_end(&self, block: usize) -> usize {
        let events = &self.blocks[block].events;
        block
            + self.blocks[block..]
                .iter()
                .take_while(|info| info.events == *events)
                .count()
    }

    /// The block that the source index falls in, as
    /// [`ParsedMarkdown::root_block_for_source_index`] finds its top-level block.
    pub(crate) fn block_for_source_index(&self, source_index: usize) -> Option<usize> {
        (!self.blocks.is_empty()).then(|| {
            self.blocks
                .partition_point(|block| block.source.start <= source_index)
                .saturating_sub(1)
        })
    }

    fn clear_records(&mut self) {
        for record in &mut self.records {
            if let Some(record) = record.take() {
                self.retained_bytes -= record.retained_bytes;
            }
        }
        self.measured_prefix = 0;
        self.index_valid = false;
    }

    fn record(&self, block: usize) -> Option<&BlockRecord> {
        self.records.get(block)?.as_ref()
    }

    fn gap(&self, block: usize) -> Option<Pixels> {
        let (gap, previous) = self.record(block)?.gap_before?;
        (block > 0 && self.blocks[block - 1].fingerprint == previous).then_some(gap)
    }

    /// Whether the block can be replaced by a placeholder. The first and last
    /// blocks are always built because their margins can collapse through the
    /// container, where they cannot be measured. Zero-height neighbors are
    /// excluded because margins collapse through them.
    fn can_placeholder(&self, block: usize) -> bool {
        block > 0
            && block + 1 < self.blocks.len()
            && self.blocks[block].can_placeholder
            && (block - 1..=block + 1).all(|ix| {
                self.record(ix)
                    .is_some_and(|record| record.height > Pixels::ZERO)
            })
            && self.gap(block).is_some()
            && self.gap(block + 1).is_some()
    }

    /// Chooses the blocks to build in request layout: everything when the
    /// geometry is unknown, otherwise the blocks that cannot be placeholders,
    /// the autoscroll target, and the blocks near the last visible region.
    pub(crate) fn plan(
        &mut self,
        key: GeometryKey,
        build_all: bool,
        autoscroll_block: Option<usize>,
        progressive: bool,
    ) -> Vec<bool> {
        if self.key.as_ref() != Some(&key) {
            self.key = Some(key);
            self.clear_records();
            self.width = None;
            self.last_visible = None;
            self.scroll_delta = Pixels::ZERO;
        }
        self.ensure_index();
        self.progressive_limit =
            (progressive && !build_all).then(|| self.measurement_limit(autoscroll_block));
        let limit = self.progressive_limit.unwrap_or(self.blocks.len());

        let Some(visible) = self.last_visible.clone().filter(|_| !build_all) else {
            return (0..self.blocks.len()).map(|block| block < limit).collect();
        };
        let overscan = (visible.end - visible.start) / 2.;
        let bias = self.scroll_delta.max(-overscan / 2.).min(overscan / 2.);
        let predicted = visible.start - overscan + bias..visible.end + overscan + bias;
        let mut real = vec![false; self.blocks.len()];
        for &block in &self.required {
            real[block] = true;
        }
        for block in self.intersecting_blocks(&predicted) {
            let span = &self.offsets[block];
            if span.end >= predicted.start && span.start <= predicted.end {
                real[block] = true;
            }
        }
        if let Some(block) = autoscroll_block.and_then(|block| real.get_mut(block)) {
            *block = true;
        }
        if self.progressive_limit.is_some() && self.measured_prefix < self.blocks.len() {
            real[self.measured_prefix.saturating_sub(1)..limit].fill(true);
        }
        for (block, real) in real.iter_mut().enumerate().skip(limit) {
            *real &= self.record(block).is_some();
        }
        real
    }

    fn measurement_limit(&self, autoscroll_block: Option<usize>) -> usize {
        debug_assert!(self.measured_prefix <= self.blocks.len());
        // Bound both the number of roots and their source size: grep output has many small
        // roots, while code fences can contain much more work in a single root.
        let mut end = self.measured_prefix;
        let mut bytes = 0;
        while end < self.blocks.len() && end < self.measured_prefix + 32 {
            bytes += self.blocks[end].source.len();
            end += 1;
            if bytes >= 8 * 1024 {
                break;
            }
        }
        end.max(autoscroll_block.map_or(0, |block| block + 2))
            .min(self.blocks.len())
    }

    /// Chooses the blocks to build when prepaint rebuilds the tree.
    pub(crate) fn rebuild_plan(&mut self, needed: &[bool]) -> Vec<bool> {
        self.ensure_index();
        let mut real = needed.to_vec();
        for &block in &self.required {
            real[block] = true;
        }
        if let Some(limit) = self.progressive_limit {
            for (block, real) in real.iter_mut().enumerate().skip(limit) {
                *real &= self.record(block).is_some();
            }
        }
        real
    }

    pub(crate) fn schedule_measurement(
        cache: &Rc<RefCell<Self>>,
        markdown: &gpui::Entity<crate::Markdown>,
        window: &Window,
    ) {
        let mut state = cache.borrow_mut();
        if state.progressive_limit.is_none()
            || state.measured_prefix == state.blocks.len()
            || state.measurement_pending
        {
            return;
        }
        state.measurement_pending = true;
        let cache = cache.clone();
        let markdown = markdown.clone();
        window.on_next_frame(move |_, cx| {
            cache.borrow_mut().measurement_pending = false;
            markdown.update(cx, |markdown, cx| markdown.notify_render(cx));
        });
    }

    /// Returns the top margin, height, and bottom margin of a placeholder for
    /// blocks `first..=last`, all of which can be placeholders.
    pub(crate) fn run_geometry(&self, first: usize, last: usize) -> (Pixels, Pixels, Pixels) {
        (
            self.gap(first).unwrap_or_default(),
            self.offsets[last].end - self.offsets[first].start,
            self.gap(last + 1).unwrap_or_default(),
        )
    }

    /// Records the container width, returning whether it changed. A change
    /// invalidates every record because heights depend on the width.
    pub(crate) fn set_width(&mut self, width: Pixels, autoscroll_block: Option<usize>) -> bool {
        let changed = self.width.is_some_and(|old| old != width);
        if changed {
            self.clear_records();
            if self.progressive_limit.is_some() {
                self.progressive_limit = Some(self.measurement_limit(autoscroll_block));
            }
        }
        self.width = Some(width);
        changed
    }

    pub(crate) fn set_last_visible(&mut self, visible: Option<Range<Pixels>>) {
        if let (Some(previous), Some(visible)) = (&self.last_visible, &visible) {
            let delta = visible.start - previous.start;
            if delta != Pixels::ZERO {
                self.scroll_delta = delta;
            }
        }
        self.last_visible = visible;
    }

    /// Groups the lines built this frame by block.
    pub(crate) fn split_lines(
        &self,
        lines: &[Rc<LineText>],
        real: &[bool],
    ) -> Vec<Option<Rc<[Rc<LineText>]>>> {
        let mut groups = vec![Vec::new(); self.blocks.len()];
        for line in lines {
            let source_start = line.source_start();
            let block = self
                .blocks
                .partition_point(|block| block.source.start <= source_start)
                .saturating_sub(1);
            groups[block].push(line.clone());
        }
        groups
            .into_iter()
            .zip(real)
            .map(|(lines, real)| real.then(|| lines.into()))
            .collect()
    }

    /// Joins built lines and the recorded lines of placeholder blocks in
    /// source order, so text queries cover the whole document.
    pub(crate) fn merge_lines(
        &self,
        block_lines: &[Option<Rc<[Rc<LineText>]>>],
        real: &[bool],
    ) -> Rc<[Rc<LineText>]> {
        let mut merged = Vec::new();
        for (block, lines) in block_lines.iter().enumerate() {
            let lines = if real[block] {
                lines.as_deref()
            } else {
                self.record(block).map(|record| &*record.lines)
            };
            merged.extend(lines.into_iter().flatten().cloned());
        }
        merged.into()
    }
}

/// Splits the top-level block of `events` into parts of `CODE_SEGMENT_LINES` lines when it is
/// a single code block of at least twice that, or returns `None`.
fn code_segments(parsed: &ParsedMarkdown, events: &Range<usize>) -> Option<Vec<CodeSegment>> {
    let [
        _,
        (_, MarkdownEvent::Start(MarkdownTag::CodeBlock { metadata, .. })),
        text @ ..,
        (_, MarkdownEvent::End(MarkdownTagEnd::CodeBlock)),
        _,
    ] = &parsed.events[events.clone()]
    else {
        return None;
    };
    // Parts slice the source, which substituted text doesn't render as it is.
    if metadata.line_count < CODE_SEGMENT_LINES * 2
        || !text
            .iter()
            .all(|(_, event)| matches!(event, MarkdownEvent::Text))
    {
        return None;
    }
    let content = metadata.content_range.clone();
    let mut starts = vec![content.start];
    for (line, (offset, _)) in parsed.source[content.clone()].match_indices('\n').enumerate() {
        let next = content.start + offset + 1;
        if (line + 1) % CODE_SEGMENT_LINES == 0 && next < content.end {
            starts.push(next);
        }
    }
    if starts.len() < 2 {
        return None;
    }
    let count = starts.len();
    Some(
        starts
            .iter()
            .enumerate()
            .map(|(index, &start)| CodeSegment {
                lines: start..starts.get(index + 1).copied().unwrap_or(content.end),
                first: index == 0,
                last: index + 1 == count,
            })
            .collect(),
    )
}

pub(crate) struct BlockProbeSlot {
    /// One real block, or the run of blocks a placeholder replaces.
    pub(crate) blocks: Range<usize>,
    pub(crate) layout_id: Rc<Cell<Option<LayoutId>>>,
}

/// Records the layout id of a root-level child without adding a layout node.
pub(crate) struct BlockProbe {
    pub(crate) child: AnyElement,
    pub(crate) layout_id: Rc<Cell<Option<LayoutId>>>,
}

impl Element for BlockProbe {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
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
    ) -> (LayoutId, Self::RequestLayoutState) {
        let layout_id = self.child.request_layout(window, cx);
        self.layout_id.set(Some(layout_id));
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: gpui::Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: gpui::Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}

/// The virtualization state of one built tree.
pub(crate) struct VirtualBlocks {
    pub(crate) cache: Rc<RefCell<BlockCache>>,
    pub(crate) real: Vec<bool>,
    pub(crate) probes: Vec<BlockProbeSlot>,
    pub(crate) block_lines: Vec<Option<Rc<[Rc<LineText>]>>>,
    pub(crate) root_layout_id: Option<LayoutId>,
}

impl VirtualBlocks {
    /// The vertical extent of every block in this tree. Blocks inside a
    /// placeholder are positioned from their records.
    pub(crate) fn spans(&self, window: &mut Window) -> Vec<Option<Range<Pixels>>> {
        let cache = self.cache.borrow();
        let mut spans: Vec<Option<Range<Pixels>>> = vec![None; self.real.len()];
        for probe in &self.probes {
            let Some(layout_id) = probe.layout_id.get() else {
                continue;
            };
            let bounds = window.layout_bounds(layout_id);
            if self.real[probe.blocks.start] {
                let span = spans[probe.blocks.start].get_or_insert(bounds.top()..bounds.bottom());
                span.start = span.start.min(bounds.top());
                span.end = span.end.max(bounds.bottom());
            } else {
                let mut top = bounds.top();
                for block in probe.blocks.clone() {
                    if block > probe.blocks.start {
                        top += cache.gap(block).unwrap_or_default();
                    }
                    let height = cache
                        .record(block)
                        .map_or(Pixels::ZERO, |record| record.height);
                    spans[block] = Some(top..top + height);
                    top += height;
                }
            }
        }
        spans
    }

    /// The origin of the first block, used to align a rebuilt tree.
    pub(crate) fn first_block_origin(&self, window: &mut Window) -> Option<Point<Pixels>> {
        let probe = self.probes.iter().find(|probe| probe.blocks.start == 0)?;
        Some(window.layout_bounds(probe.layout_id.get()?).origin)
    }

    /// Updates the records of the blocks built in this tree.
    pub(crate) fn refresh_records(&self, spans: &[Option<Range<Pixels>>]) {
        let mut cache = self.cache.borrow_mut();
        while cache.measured_prefix < self.real.len()
            && (self.real[cache.measured_prefix] || cache.record(cache.measured_prefix).is_some())
        {
            cache.measured_prefix += 1;
        }
        for block in 0..self.real.len() {
            if !self.real[block] {
                continue;
            }
            let Some(span) = spans[block].clone() else {
                if let Some(record) = cache.records[block].take() {
                    cache.retained_bytes -= record.retained_bytes;
                    cache.index_valid = false;
                }
                continue;
            };
            let gap_before = if block == 0 {
                None
            } else if self.real[block - 1] {
                spans[block - 1].as_ref().map(|previous| {
                    (
                        span.start - previous.end,
                        cache.blocks[block - 1].fingerprint,
                    )
                })
            } else {
                // The placeholder before this block was sized from this gap.
                cache.record(block).and_then(|record| record.gap_before)
            };
            let height = span.end - span.start;
            let previous = cache.records[block].take();
            if previous
                .as_ref()
                .is_none_or(|record| record.height != height || record.gap_before != gap_before)
            {
                cache.index_valid = false;
            }
            if let Some(record) = previous {
                cache.retained_bytes -= record.retained_bytes;
            }
            let lines = self.block_lines[block].clone().unwrap_or_default();
            let retained_bytes = lines.len() * size_of::<Rc<LineText>>()
                + lines
                    .iter()
                    .map(|line| {
                        size_of::<LineText>()
                            + 2 * size_of::<usize>()
                            + line.text.len()
                            + line.source_mappings.capacity() * size_of::<crate::SourceMapping>()
                    })
                    .sum::<usize>();
            cache.retained_bytes += retained_bytes;
            cache.records[block] = Some(BlockRecord {
                height,
                gap_before,
                lines,
                retained_bytes,
            });
        }
    }
}
