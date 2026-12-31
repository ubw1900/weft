//! The list of a thread's entries, where a long assistant message takes several rows.

use std::{cell::RefCell, ops::Range, rc::Rc};

use gpui::{App, Bounds, EntityId, FocusHandle, FollowMode, ListOffset, ListState, Pixels};

/// The source range of a content block that a part shows all of.
pub(crate) const WHOLE_BLOCK: Range<usize> = 0..usize::MAX;

/// Where a part of an assistant message after its first starts: the top-level block at
/// `source` in the Markdown of content block `block` of chunk `chunk`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RowStart {
    pub chunk: usize,
    pub block: usize,
    pub source: usize,
}

/// The part of an entry one row shows: from `start` until `end`, where `None` is the start
/// or the end of the entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct EntryPart {
    pub start: Option<RowStart>,
    pub end: Option<RowStart>,
    /// Which part of the entry this is, from 0.
    pub index: usize,
}

impl EntryPart {
    pub const WHOLE: Self = Self {
        start: None,
        end: None,
        index: 0,
    };

    pub fn is_first(&self) -> bool {
        self.start.is_none()
    }

    pub fn is_last(&self) -> bool {
        self.end.is_none()
    }

    /// Whether some of chunk `chunk` shows in this part.
    pub fn has_chunk(&self, chunk: usize) -> bool {
        self.start.is_none_or(|start| start.chunk <= chunk)
            && self.end.is_none_or(|end| chunk <= end.chunk)
    }

    /// Whether chunk `chunk` begins in this part, which then shows its headers.
    pub fn begins_chunk(&self, chunk: usize) -> bool {
        self.start.is_none_or(|start| start.chunk < chunk)
    }

    /// The source range of the Markdown in content block `block` of chunk `chunk` whose
    /// top-level blocks this part shows: [`WHOLE_BLOCK`] for all of them, `None` for none.
    pub fn block_range(&self, chunk: usize, block: usize) -> Option<Range<usize>> {
        let at = (chunk, block);
        let start = match self.start {
            Some(start) if (start.chunk, start.block) > at => return None,
            Some(start) if (start.chunk, start.block) == at => start.source,
            _ => WHOLE_BLOCK.start,
        };
        let end = match self.end {
            Some(end) if (end.chunk, end.block) < at => return None,
            Some(end) if (end.chunk, end.block) == at => end.source,
            _ => WHOLE_BLOCK.end,
        };
        Some(start..end)
    }
}

/// The thread's list addressed by entry, the way the rest of the thread view knows it. Each
/// entry is a row, except that a long assistant message is one row per part, so a change in
/// one part, such as the pointer entering a code block, only rebuilds the row showing it.
#[derive(Clone)]
pub(crate) struct EntryListState {
    rows: ListState,
    entries: Rc<RefCell<EntryRows>>,
}

struct EntryRows {
    /// The starts of each entry's parts after the first.
    part_starts: Vec<Rc<[RowStart]>>,
    /// The first row of each entry, followed by the number of rows.
    first_rows: Vec<usize>,
}

impl EntryRows {
    fn reindex_from(&mut self, entry: usize) {
        let mut row = self.first_rows.get(entry).copied().unwrap_or(0);
        self.first_rows.truncate(entry);
        for starts in &self.part_starts[entry..] {
            self.first_rows.push(row);
            row += starts.len() + 1;
        }
        self.first_rows.push(row);
    }

    fn first_row(&self, entry: usize) -> usize {
        self.first_rows[entry.min(self.part_starts.len())]
    }

    fn rows(&self, entries: Range<usize>) -> Range<usize> {
        self.first_row(entries.start)..self.first_row(entries.end)
    }

    /// The entry a row shows, and which of its parts.
    fn entry_at(&self, row: usize) -> (usize, usize) {
        let entry = self
            .first_rows
            .partition_point(|first| *first <= row)
            .saturating_sub(1);
        (entry, row - self.first_rows[entry])
    }

    fn part(&self, entry: usize, part: usize) -> EntryPart {
        let Some(starts) = self.part_starts.get(entry) else {
            return EntryPart::WHOLE;
        };
        EntryPart {
            start: part
                .checked_sub(1)
                .and_then(|ix| starts.get(ix))
                .copied(),
            end: starts.get(part).copied(),
            index: part,
        }
    }
}

impl EntryListState {
    pub fn new(rows: ListState) -> Self {
        let mut entries = EntryRows {
            part_starts: vec![Rc::from([]); rows.item_count()],
            first_rows: Vec::new(),
        };
        entries.reindex_from(0);
        Self {
            rows,
            entries: Rc::new(RefCell::new(entries)),
        }
    }

    /// The list of rows, to draw and for what follows its scrolling.
    pub fn rows(&self) -> &ListState {
        &self.rows
    }

    /// The entry the list's row `row` shows, and the part of it.
    pub fn row_entry(&self, row: usize) -> (usize, EntryPart) {
        let entries = self.entries.borrow();
        let (entry, part) = entries.entry_at(row);
        (entry, entries.part(entry, part))
    }

    /// The starts of the parts after the first of entry `ix`.
    pub fn part_starts(&self, ix: usize) -> Rc<[RowStart]> {
        self.entries
            .borrow()
            .part_starts
            .get(ix)
            .cloned()
            .unwrap_or_else(|| Rc::from([]))
    }

    /// Shows entry `ix` in one row per part, starting the parts after the first at `starts`.
    /// The rows of the parts before the first one that changes keep their measurements and
    /// what they retained.
    #[track_caller]
    pub fn set_part_starts(&self, ix: usize, starts: Vec<RowStart>) {
        let (changed_row, removed, added) = {
            let mut entries = self.entries.borrow_mut();
            let Some(old) = entries.part_starts.get(ix) else {
                return;
            };
            if **old == *starts {
                return;
            }
            let kept = old
                .iter()
                .zip(&starts)
                .take_while(|(old, new)| old == new)
                .count();
            let removed = old.len() - kept;
            let added = starts.len() - kept;
            let changed_row = entries.first_row(ix) + kept;
            entries.part_starts[ix] = starts.into();
            if removed != added {
                entries.reindex_from(ix);
            }
            (changed_row, removed, added)
        };
        // The part the kept ones are followed by now ends elsewhere, and the rows after it
        // show other parts.
        self.rows.remeasure_items(changed_row..changed_row + 1);
        if removed > 0 || added > 0 {
            let start = changed_row + 1;
            self.rows.splice(start..start + removed, added);
        }
    }

    /// Remeasures the row showing part `part` of entry `ix` alone.
    #[track_caller]
    pub fn remeasure_part(&self, ix: usize, part: usize) {
        let row = self.entries.borrow().first_row(ix) + part;
        self.rows.remeasure_items(row..row + 1);
    }

    /// Scrolls to the top of part `part` of entry `ix`.
    pub fn scroll_to_part(&self, ix: usize, part: usize) {
        let row = self.entries.borrow().first_row(ix) + part;
        self.rows.scroll_to(ListOffset {
            item_ix: row,
            offset_in_item: Pixels::ZERO,
        });
    }

    pub fn item_count(&self) -> usize {
        self.entries.borrow().part_starts.len()
    }

    #[track_caller]
    pub fn splice(&self, old_range: Range<usize>, count: usize) {
        self.splice_focusable(old_range, (0..count).map(|_| None));
    }

    /// An entry's focus handle goes to its first row.
    #[track_caller]
    pub fn splice_focusable(
        &self,
        old_range: Range<usize>,
        focus_handles: impl IntoIterator<Item = Option<FocusHandle>>,
    ) {
        let focus_handles = focus_handles.into_iter().collect::<Vec<_>>();
        let old_rows = {
            let mut entries = self.entries.borrow_mut();
            let old_rows = entries.rows(old_range.clone());
            let first_changed = old_range.start;
            entries.part_starts.splice(
                old_range,
                focus_handles.iter().map(|_| Rc::<[RowStart]>::from([])),
            );
            entries.reindex_from(first_changed);
            old_rows
        };
        self.rows.splice_focusable(old_rows, focus_handles);
    }

    #[track_caller]
    pub fn remeasure_items(&self, range: Range<usize>) {
        let rows = self.entries.borrow().rows(range);
        self.rows.remeasure_items(rows);
    }

    #[track_caller]
    pub fn refresh_items(&self, range: Range<usize>) {
        let rows = self.entries.borrow().rows(range);
        self.rows.refresh_items(rows);
    }

    pub fn scroll_to(&self, scroll_top: ListOffset) {
        // An offset past the first part's height lands in a later part.
        let row = self.entries.borrow().first_row(scroll_top.item_ix);
        self.rows.scroll_to(ListOffset {
            item_ix: row,
            offset_in_item: scroll_top.offset_in_item,
        });
    }

    pub fn logical_scroll_top(&self) -> ListOffset {
        let scroll_top = self.rows.logical_scroll_top();
        let (entry, first_row) = {
            let entries = self.entries.borrow();
            let (entry, _) = entries.entry_at(scroll_top.item_ix);
            (entry, entries.first_row(entry))
        };
        ListOffset {
            item_ix: entry,
            offset_in_item: scroll_top.offset_in_item
                + self.rows.items_height(first_row..scroll_top.item_ix),
        }
    }

    /// The bounds of the rows of entry `ix` that have been laid out.
    pub fn bounds_for_item(&self, ix: usize) -> Option<Bounds<Pixels>> {
        let rows = self.entries.borrow().rows(ix..ix + 1);
        rows.filter_map(|row| self.rows.bounds_for_item(row))
            .reduce(|bounds, row| bounds.union(&row))
    }

    /// A pending remeasure clears item bounds but keeps the last height for scrolling.
    pub fn part_is_visible(&self, entry: usize, part: usize) -> bool {
        let rows = self.entries.borrow().rows(entry..entry + 1);
        let row = rows.start + part;
        let scroll = self.rows.logical_scroll_top();
        if row >= rows.end || row < scroll.item_ix {
            return false;
        }
        let top = self.rows.items_height(scroll.item_ix..row) - scroll.offset_in_item;
        let height = self.rows.items_height(row..row + 1);
        height > Pixels::ZERO
            && top < self.rows.viewport_bounds().size.height
            && top + height > Pixels::ZERO
    }

    pub fn item_is_above_viewport(&self, ix: usize) -> Option<bool> {
        let rows = self.entries.borrow().rows(ix..ix + 1);
        self.rows
            .item_is_above_viewport(rows.end.saturating_sub(1).max(rows.start))
    }

    pub fn item_is_below_viewport(&self, ix: usize) -> Option<bool> {
        let row = self.entries.borrow().first_row(ix);
        self.rows.item_is_below_viewport(row)
    }

    /// `ready` is asked about entries.
    pub fn set_item_measurement_readiness(&self, ready: impl Fn(usize, &App) -> bool + 'static) {
        let entries = self.entries.clone();
        self.rows
            .set_item_measurement_readiness(move |row, cx| ready(entries.borrow().entry_at(row).0, cx));
    }

    pub fn request_redraw(&self, view: EntityId, cx: &mut App) {
        self.rows.request_redraw(view, cx);
    }

    pub fn set_follow_mode(&self, mode: FollowMode) {
        self.rows.set_follow_mode(mode);
    }

    pub fn set_smooth_follow_tail(&self, smooth: bool) {
        self.rows.set_smooth_follow_tail(smooth);
    }

    pub fn is_following_tail(&self) -> bool {
        self.rows.is_following_tail()
    }

    pub fn pause_following_tail(&self) {
        self.rows.pause_following_tail();
    }

    pub fn hold_scroll_position(&self) {
        self.rows.hold_scroll_position();
    }

    pub fn scroll_to_end(&self) {
        self.rows.scroll_to_end();
    }

    pub fn scroll_by(&self, distance: Pixels) {
        self.rows.scroll_by(distance);
    }

    pub fn viewport_bounds(&self) -> Bounds<Pixels> {
        self.rows.viewport_bounds()
    }

    #[cfg(test)]
    pub fn scrollbar_drag_started(&self) {
        self.rows.scrollbar_drag_started();
    }

    #[cfg(test)]
    pub fn scrollbar_drag_ended(&self) {
        self.rows.scrollbar_drag_ended();
    }

    #[cfg(test)]
    pub fn set_offset_from_scrollbar(&self, point: gpui::Point<Pixels>) {
        self.rows.set_offset_from_scrollbar(point);
    }
}
