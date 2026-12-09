//! The heap records that change rows, redone on the pages Straum keeps:
//! insert, delete, update, confirm of a speculative insert, bulk insert,
//! prune and truncate. Each reads its record's main data, a fixed struct
//! from `src/include/access/heapam_xlog.h` (`xl_heap_insert` and the
//! rest), then its block's data, the logged row, as `heap_xlog_insert`
//! and its siblings in `src/backend/access/heap/heapam_xlog.c` do. What a
//! record does to a row Straum reads becomes a [`HeapChange`].

use std::ops::Range;
use std::sync::Arc;

use super::super::{
    Block, Problem, Record, RelationFile, SlotNumber, WalError, read_u16, read_u32, u16_at,
};
use super::page::{
    HEADER_HOFF, HEADER_INFOMASK, HEADER_INFOMASK2, HEAP_HEADER, TUPLE_HEADER, tuple_from_header,
};
use super::{Heap, HeapChange, HeapTuple, INIT_PAGE, Page, page_id};
use crate::wal::at;

/// `SMGR_TRUNCATE_HEAP` in `xl_smgr_truncate.flags`: the table's own
/// pages were cut, not only its maps.
pub(super) const SMGR_TRUNCATE_HEAP: u32 = 0x0001;

/// `XLH_INSERT_IS_SPECULATIVE`: an `INSERT ... ON CONFLICT` row, not yet
/// known to stand.
pub(super) const INSERT_IS_SPECULATIVE: u8 = 0x04;
/// `XLH_DELETE_IS_SUPER`: the delete takes back a speculative insert.
pub(super) const DELETE_IS_SUPER: u8 = 0x08;
/// `XLH_UPDATE_PREFIX_FROM_OLD`: the new row's first bytes are the old
/// row's, and the record leaves them out.
pub(super) const UPDATE_PREFIX_FROM_OLD: u8 = 0x20;
/// `XLH_UPDATE_SUFFIX_FROM_OLD`: so are its last bytes.
pub(super) const UPDATE_SUFFIX_FROM_OLD: u8 = 0x40;

/// `XLHP_HAS_FREEZE_PLANS`: the prune data opens with freeze plans.
pub(super) const PRUNE_HAS_FREEZE_PLANS: u8 = 1 << 4;
/// `XLHP_HAS_REDIRECTIONS`: a list of redirected slots follows.
pub(super) const PRUNE_HAS_REDIRECTIONS: u8 = 1 << 5;
/// `XLHP_HAS_DEAD_ITEMS`: a list of dead slots follows.
pub(super) const PRUNE_HAS_DEAD_ITEMS: u8 = 1 << 6;
/// `XLHP_HAS_NOW_UNUSED_ITEMS`: a list of now unused slots follows.
pub(super) const PRUNE_HAS_NOW_UNUSED_ITEMS: u8 = 1 << 7;
/// `xlhp_freeze_plan`: `xmax`, `t_infomask2`, `t_infomask`, `frzflags`,
/// `ntuples`.
pub(super) const FREEZE_PLAN: usize = 12;
/// `xlhp_freeze_plans`: `nplans`, then plans aligned for their xids.
pub(super) const FREEZE_PLANS_HEADER: usize = 4;
/// `xlhp_prune_items.ntargets`, before the slots it counts.
pub(super) const PRUNE_ITEMS_COUNT: usize = 2;
/// `OffsetNumber`, a slot on a page.
pub(super) const OFFSET_NUMBER: usize = 2;
/// `xl_heap_prune`: `reason` then `flags`, a byte each, up to 18; from 19
/// `flags` alone, in two bytes.
pub(super) const PRUNE_SIZE: usize = 2;
/// `xl_heap_prune.flags` after `reason`, up to 18.
pub(super) const PRUNE_FLAGS_AFTER_REASON: usize = 1;
/// `xl_heap_prune.flags` first, from 19; its second byte is for the
/// visibility map.
pub(super) const PRUNE_FLAGS_FIRST: usize = 0;
/// The first major whose `xl_heap_prune` opens with its flags, dropping
/// the reason byte.
pub(super) const PRUNE_FLAGS_FIRST_MAJOR: u32 = 19;

/// `xl_heap_insert`: `offnum`, then `flags`.
pub(super) const INSERT_SIZE: usize = 3;
/// `xl_heap_insert.offnum`.
pub(super) const INSERT_SLOT: Range<usize> = 0..2;
/// `xl_heap_insert.flags`.
pub(super) const INSERT_FLAGS: usize = 2;
/// `xl_heap_confirm`: `offnum`.
pub(super) const CONFIRM_SIZE: usize = 2;
/// `xl_heap_confirm.offnum`.
pub(super) const CONFIRM_SLOT: Range<usize> = 0..2;
/// `xl_heap_delete`: `xmax`, `offnum`, `infobits_set`, `flags`.
pub(super) const DELETE_SIZE: usize = 8;
/// `xl_heap_delete.offnum`.
pub(super) const DELETE_SLOT: Range<usize> = 4..6;
/// `xl_heap_delete.flags`.
pub(super) const DELETE_FLAGS: usize = 7;
/// `xl_heap_update`: `old_xmax`, `old_offnum`, `old_infobits_set`,
/// `flags`, `new_xmax`, `new_offnum`.
pub(super) const UPDATE_SIZE: usize = 14;
/// `xl_heap_update.old_offnum`.
pub(super) const UPDATE_OLD_SLOT: Range<usize> = 4..6;
/// `xl_heap_update.flags`.
pub(super) const UPDATE_FLAGS: usize = 7;
/// `xl_heap_update.new_offnum`.
pub(super) const UPDATE_NEW_SLOT: Range<usize> = 12..14;
/// The update's prefix and suffix lengths, each a `uint16`, before its
/// `xl_heap_header`.
pub(super) const UPDATE_SHARED_LENGTH: usize = 2;
/// `xl_heap_multi_insert`: `flags`, `ntuples`, then the offsets when the
/// page isn't started afresh.
pub(super) const MULTI_INSERT_SIZE: usize = 4;
/// `xl_heap_multi_insert.ntuples`.
pub(super) const MULTI_INSERT_COUNT: Range<usize> = 2..4;
/// `xl_multi_insert_tuple`: `datalen`, then the `xl_heap_header` fields,
/// each at a 2-byte boundary.
pub(super) const MULTI_INSERT_TUPLE: usize = 7;
/// `xl_multi_insert_tuple.datalen`.
pub(super) const MULTI_INSERT_TUPLE_LENGTH: Range<usize> = 0..2;
/// `xl_multi_insert_tuple` starts at a 2-byte boundary (`SHORTALIGN`).
pub(super) const MULTI_INSERT_TUPLE_ALIGNMENT: usize = 2;
/// `xl_smgr_truncate`: `blkno`, `rlocator`, `flags`.
pub(super) const TRUNCATE_SIZE: usize = 20;
/// `xl_smgr_truncate.blkno`: the first page cut off.
pub(super) const TRUNCATE_BLOCK: Range<usize> = 0..4;
/// `xl_smgr_truncate.rlocator.spcOid`.
pub(super) const TRUNCATE_TABLESPACE: Range<usize> = 4..8;
/// `xl_smgr_truncate.rlocator.dbOid`.
pub(super) const TRUNCATE_DATABASE: Range<usize> = 8..12;
/// `xl_smgr_truncate.rlocator.relNumber`.
pub(super) const TRUNCATE_RELATION: Range<usize> = 12..16;
/// `xl_smgr_truncate.flags`.
pub(super) const TRUNCATE_FLAGS: Range<usize> = 16..20;

/// The block a heap record changes: for an update, the new row's page.
pub(super) const MAIN_BLOCK: u8 = 0;
/// An update's old row's page, when it is another than the new row's.
pub(super) const OLD_ROW_BLOCK: u8 = 1;

/// What one record does to the pages: the blocks a full-page image
/// already set, and the row changes so far.
pub(super) struct Edit {
    /// Bit `block.id` is set when a full-page image already set that
    /// block's page, so redo leaves it be. `block.id` is at most 32.
    pub(super) restored: u64,
    /// The changes to rows Straum reads, in record order.
    pub(super) changes: Vec<HeapChange>,
}

impl Edit {
    /// Redo changes the block's page: no image already set it.
    fn redoes(&self, block: &Block) -> bool {
        self.restored & (1_u64 << block.id) == 0
    }
}

/// Where a prune record keeps its flags, which moved in 19.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PruneLayout {
    /// 17 and 18: a reason byte, then the flags byte.
    ReasonThenFlags,
    /// 19 on: the flags in two bytes, the second for the visibility map.
    FlagsFirst,
}

impl PruneLayout {
    /// The layout PostgreSQL `major` writes.
    pub(super) fn of_major(major: u32) -> PruneLayout {
        if major >= PRUNE_FLAGS_FIRST_MAJOR {
            PruneLayout::FlagsFirst
        } else {
            PruneLayout::ReasonThenFlags
        }
    }

    fn flags_at(self) -> usize {
        match self {
            PruneLayout::ReasonThenFlags => PRUNE_FLAGS_AFTER_REASON,
            PruneLayout::FlagsFirst => PRUNE_FLAGS_FIRST,
        }
    }
}

/// The record's main data, if it holds at least `length` bytes.
fn main_data(record: &Record, length: usize) -> Result<&[u8], WalError> {
    let main = record.main_data();
    if main.len() < length {
        return Err(at(record.lsn, Problem::ShortHeapRecord));
    }
    Ok(main)
}

/// The record's block with this id, if it has one.
fn block_with_id(record: &Record, id: u8) -> Option<&Block> {
    for block in &record.blocks {
        if block.id == id {
            return Some(block);
        }
    }
    None
}

/// The record's main block, which every heap record has.
fn main_block(record: &Record) -> Result<&Block, WalError> {
    let Some(block) = block_with_id(record, MAIN_BLOCK) else {
        return Err(at(record.lsn, Problem::HeapRecordWithoutPage));
    };
    Ok(block)
}

impl Heap {
    fn page_mut(&mut self, lsn: u64, block: &Block) -> Result<&mut Page, WalError> {
        let Some(page) = self.pages.get_mut(&page_id(block)) else {
            return Err(at(lsn, Problem::PageWithoutImage));
        };
        Ok(page)
    }

    /// The page `block` names, to read, or the error `page_mut` gives.
    fn page_for(&self, lsn: u64, block: &Block) -> Result<&Page, WalError> {
        let Some(page) = self.pages.get(&page_id(block)) else {
            return Err(at(lsn, Problem::PageWithoutImage));
        };
        Ok(page)
    }

    /// A copy of the row in `slot`; the copy shares the row's bytes.
    fn row(&self, lsn: u64, block: &Block, slot: SlotNumber) -> Result<HeapTuple, WalError> {
        let Some(tuple) = self.page_for(lsn, block)?.get(slot) else {
            return Err(at(lsn, Problem::MissingRow));
        };
        Ok(tuple.clone())
    }

    fn put(
        &mut self,
        lsn: u64,
        block: &Block,
        slot: SlotNumber,
        tuple: HeapTuple,
    ) -> Result<(), WalError> {
        let page = self.page_mut(lsn, block)?;
        page.set(slot, tuple).ok_or(at(lsn, Problem::RowInSlotZero))
    }

    pub(super) fn insert(&mut self, record: &Record, edit: &mut Edit) -> Result<(), WalError> {
        let main = main_data(record, INSERT_SIZE)?;
        let slot = read_u16(&main[INSERT_SLOT]);
        let flags = main[INSERT_FLAGS];
        let block = main_block(record)?;
        if !self.is_tracked(block) {
            return Ok(());
        }
        if edit.redoes(block) {
            let Some(tuple) = header_and_body(record.block_data(block)) else {
                return Err(at(record.lsn, Problem::ShortHeapRecord));
            };
            self.put(record.lsn, block, slot, tuple)?;
        }
        if flags & INSERT_IS_SPECULATIVE == 0 {
            let new = self.row(record.lsn, block, slot)?;
            edit.changes.push(HeapChange::Insert {
                file: block.file,
                new,
            });
        }
        Ok(())
    }

    /// A speculative insert stands: `INSERT ... ON CONFLICT` found no
    /// conflict, and the row it put in counts.
    pub(super) fn confirm(&mut self, record: &Record, edit: &mut Edit) -> Result<(), WalError> {
        let main = main_data(record, CONFIRM_SIZE)?;
        let slot = read_u16(&main[CONFIRM_SLOT]);
        let block = main_block(record)?;
        if !self.is_tracked(block) {
            return Ok(());
        }
        let new = self.row(record.lsn, block, slot)?;
        edit.changes.push(HeapChange::Insert {
            file: block.file,
            new,
        });
        Ok(())
    }

    /// A delete only marks the row, so it stays on the page until a prune.
    pub(super) fn delete(&mut self, record: &Record, edit: &mut Edit) -> Result<(), WalError> {
        let main = main_data(record, DELETE_SIZE)?;
        let slot = read_u16(&main[DELETE_SLOT]);
        let flags = main[DELETE_FLAGS];
        let block = main_block(record)?;
        if !self.is_tracked(block) {
            return Ok(());
        }
        let old = self.row(record.lsn, block, slot)?;
        // A super-delete takes back a speculative insert no one saw.
        if flags & DELETE_IS_SUPER == 0 {
            edit.changes.push(HeapChange::Delete {
                file: block.file,
                old,
            });
        }
        Ok(())
    }

    /// The main block is the new row's page, block 1 the old row's when it
    /// is another.
    pub(super) fn update(&mut self, record: &Record, edit: &mut Edit) -> Result<(), WalError> {
        let main = main_data(record, UPDATE_SIZE)?;
        let old_slot = read_u16(&main[UPDATE_OLD_SLOT]);
        let flags = main[UPDATE_FLAGS];
        let new_slot = read_u16(&main[UPDATE_NEW_SLOT]);
        let new_block = main_block(record)?;
        if !self.is_tracked(new_block) {
            return Ok(());
        }
        let old_block = match block_with_id(record, OLD_ROW_BLOCK) {
            Some(block) => block,
            None => new_block,
        };
        let old = self.row(record.lsn, old_block, old_slot)?;
        if edit.redoes(new_block) {
            let Some(new) = updated(record.block_data(new_block), flags, &old) else {
                return Err(at(record.lsn, Problem::UpdateMisfit));
            };
            self.put(record.lsn, new_block, new_slot, new)?;
        }
        let new = self.row(record.lsn, new_block, new_slot)?;
        edit.changes.push(HeapChange::Update {
            file: new_block.file,
            old,
            new,
        });
        Ok(())
    }

    /// `COPY` and other bulk inserts: many rows into one page.
    pub(super) fn multi_insert(
        &mut self,
        record: &Record,
        edit: &mut Edit,
    ) -> Result<(), WalError> {
        let main = main_data(record, MULTI_INSERT_SIZE)?;
        let Some(slots) = multi_insert_slots(record, main) else {
            return Err(at(record.lsn, Problem::ShortHeapRecord));
        };
        let block = main_block(record)?;
        if !self.is_tracked(block) {
            return Ok(());
        }
        let count = slots.len();
        let redoes = edit.redoes(block);
        let page = self.page_mut(record.lsn, block)?;
        edit.changes.reserve(count);
        if redoes {
            let max_slot = slots.max_slot();
            if max_slot > page.tuples.len() {
                page.tuples.reserve(max_slot - page.tuples.len());
            }
            let data = record.block_data(block);
            let mut offset: usize = 0;
            for index in 0..count {
                let slot = slots.slot(index);
                let Some(tuple) = next_multi_insert_tuple(data, &mut offset) else {
                    return Err(at(record.lsn, Problem::ShortHeapRecord));
                };
                page.set(slot, tuple.clone())
                    .ok_or(at(record.lsn, Problem::RowInSlotZero))?;
                edit.changes.push(HeapChange::Insert {
                    file: block.file,
                    new: tuple,
                });
            }
            if offset != data.len() {
                return Err(at(record.lsn, Problem::ShortHeapRecord));
            }
        } else {
            for index in 0..count {
                let slot = slots.slot(index);
                let Some(new) = page.get(slot).cloned() else {
                    return Err(at(record.lsn, Problem::MissingRow));
                };
                edit.changes.push(HeapChange::Insert {
                    file: block.file,
                    new,
                });
            }
        }
        Ok(())
    }

    /// Pruning, vacuuming and freezing: the slots whose rows go.
    pub(super) fn prune(&mut self, record: &Record, edit: &Edit) -> Result<(), WalError> {
        let main = main_data(record, PRUNE_SIZE)?;
        let block = main_block(record)?;
        if !self.is_tracked(block) || !edit.redoes(block) {
            return Ok(());
        }
        let flags = main[self.prune_layout.flags_at()];
        let Some(gone) = prune_slots(record.block_data(block), flags) else {
            return Err(at(record.lsn, Problem::ShortHeapRecord));
        };
        // From 19 a visibility-map set is logged as a prune that removes
        // nothing and, without data checksums, brings no page image: no
        // page is needed for it.
        if gone.is_empty() {
            return Ok(());
        }
        let page = self.page_mut(record.lsn, block)?;
        for slot in gone {
            page.remove(slot);
        }
        Ok(())
    }

    /// `VACUUM` cut empty pages off the end of a relation.
    pub(super) fn truncate(&mut self, record: &Record) -> Result<(), WalError> {
        let main = main_data(record, TRUNCATE_SIZE)?;
        let first_gone = read_u32(&main[TRUNCATE_BLOCK]);
        let file = RelationFile {
            tablespace: read_u32(&main[TRUNCATE_TABLESPACE]),
            database: read_u32(&main[TRUNCATE_DATABASE]),
            relation: read_u32(&main[TRUNCATE_RELATION]),
        };
        // A truncate of any file on the server comes here: walk the kept
        // pages only for a tracked one.
        if read_u32(&main[TRUNCATE_FLAGS]) & SMGR_TRUNCATE_HEAP == 0
            || !self.tracked.contains(&file)
        {
            return Ok(());
        }
        let bytes = &mut self.bytes;
        self.pages.retain(|id, page| {
            if id.file == file && id.block >= first_gone {
                *bytes -= page.counted;
                false
            } else {
                true
            }
        });
        Ok(())
    }
}

/// The slots a bulk insert fills, borrowed from the record without copying.
// 'a: borrows the listed slot bytes from `main` for one record.
enum MultiInsertSlots<'a> {
    Sequential(u16),
    Listed(&'a [[u8; OFFSET_NUMBER]]),
}

impl MultiInsertSlots<'_> {
    fn len(&self) -> usize {
        match self {
            MultiInsertSlots::Sequential(count) => usize::from(*count),
            MultiInsertSlots::Listed(offsets) => offsets.len(),
        }
    }

    fn slot(&self, index: usize) -> SlotNumber {
        match self {
            MultiInsertSlots::Sequential(_) => {
                SlotNumber::try_from(index + 1).expect("multi-insert count fits in u16")
            }
            MultiInsertSlots::Listed(offsets) => u16::from_le_bytes(offsets[index]),
        }
    }

    fn max_slot(&self) -> usize {
        match self {
            MultiInsertSlots::Sequential(count) => usize::from(*count),
            MultiInsertSlots::Listed(offsets) => {
                let mut highest: usize = 0;
                for offset in *offsets {
                    highest = highest.max(usize::from(u16::from_le_bytes(*offset)));
                }
                highest
            }
        }
    }
}

/// The slots a bulk insert fills: 1 on for a page it starts afresh, else
/// the list after `xl_heap_multi_insert`.
fn multi_insert_slots<'a>(record: &Record, main: &'a [u8]) -> Option<MultiInsertSlots<'a>> {
    let count = read_u16(&main[MULTI_INSERT_COUNT]);
    if record.info & INIT_PAGE != 0 {
        return Some(MultiInsertSlots::Sequential(count));
    }
    let end = MULTI_INSERT_SIZE + OFFSET_NUMBER * usize::from(count);
    let listed = main.get(MULTI_INSERT_SIZE..end)?;
    let (offsets, _) = listed.as_chunks::<OFFSET_NUMBER>();
    Some(MultiInsertSlots::Listed(offsets))
}

/// One list a prune record may carry: there if `flag` is set, each item
/// `slots_each` slots long.
struct PruneList {
    flag: u8,
    slots_each: usize,
}

/// The lists after the freeze plans, in order. A redirection is two slots,
/// from and to; Straum keeps the first.
const PRUNE_LISTS: [PruneList; 3] = [
    PruneList {
        flag: PRUNE_HAS_REDIRECTIONS,
        slots_each: 2,
    },
    PruneList {
        flag: PRUNE_HAS_DEAD_ITEMS,
        slots_each: 1,
    },
    PruneList {
        flag: PRUNE_HAS_NOW_UNUSED_ITEMS,
        slots_each: 1,
    },
];

/// The slots a prune record's lists name: freeze plans first, at the
/// alignment of their transaction ids, then redirected, dead and now
/// unused slots, each list there only if its flag says so.
fn prune_slots(data: &[u8], flags: u8) -> Option<Vec<SlotNumber>> {
    let mut at = 0;
    if flags & PRUNE_HAS_FREEZE_PLANS != 0 {
        at += FREEZE_PLANS_HEADER + FREEZE_PLAN * count_at(data, at)?;
    }
    let mut gone = Vec::new();
    for list in &PRUNE_LISTS {
        if flags & list.flag == 0 {
            continue;
        }
        let item = OFFSET_NUMBER * list.slots_each;
        let start = at + PRUNE_ITEMS_COUNT;
        let items = data.get(start..start + item * count_at(data, at)?)?;
        for slots in items.chunks_exact(item) {
            gone.push(read_u16(slots));
        }
        at = start + items.len();
    }
    Some(gone)
}

/// The `uint16` count at `at`.
fn count_at(data: &[u8], at: usize) -> Option<usize> {
    Some(usize::from(u16_at(data, at)?))
}

/// `xl_heap_header` then the row from its null bitmap on.
fn header_and_body(data: &[u8]) -> Option<HeapTuple> {
    let header = data.get(..HEAP_HEADER)?;
    Some(tuple_from_header(header, &data[HEAP_HEADER..]))
}

/// The new row of an update, as `heap_xlog_update` puts it together: the
/// logged bytes, with the prefix and suffix it shares with the old row
/// taken from that.
fn updated(data: &[u8], flags: u8, old: &HeapTuple) -> Option<HeapTuple> {
    let mut offset = 0;
    let mut prefix = 0;
    if flags & UPDATE_PREFIX_FROM_OLD != 0 {
        prefix = count_at(data, offset)?;
        offset += UPDATE_SHARED_LENGTH;
    }
    let mut suffix = 0;
    if flags & UPDATE_SUFFIX_FROM_OLD != 0 {
        suffix = count_at(data, offset)?;
        offset += UPDATE_SHARED_LENGTH;
    }
    let header = data.get(offset..offset + HEAP_HEADER)?;
    let infomask2 = read_u16(&header[HEADER_INFOMASK2]);
    let infomask = read_u16(&header[HEADER_INFOMASK]);
    let hoff = header[HEADER_HOFF];
    let logged = &data[offset + HEAP_HEADER..];
    let body: Arc<[u8]> = if prefix == 0 && suffix == 0 {
        Arc::from(logged)
    } else {
        // The shared prefix goes after the null bitmap, the suffix last.
        let (bitmap, shared_prefix) = if prefix > 0 {
            let bitmap = usize::from(hoff).checked_sub(TUPLE_HEADER)?;
            (bitmap, old.columns()?.get(..prefix)?)
        } else {
            (0, &[][..])
        };
        let (logged_bitmap, logged_rest) = (logged.get(..bitmap)?, &logged[bitmap..]);
        let shared_suffix = &old.body[old.body.len().checked_sub(suffix)?..];
        // Collected straight into the `Arc`, one copy: through a `Vec` it was
        // two (`physical_wal_bench`).
        logged_bitmap
            .iter()
            .chain(shared_prefix)
            .chain(logged_rest)
            .chain(shared_suffix)
            .copied()
            .collect()
    };
    Some(HeapTuple {
        infomask2,
        infomask,
        hoff,
        body,
    })
}

/// Reads the next row of a bulk insert at a 2-byte boundary, advancing
/// `offset` past its bytes.
fn next_multi_insert_tuple(data: &[u8], offset: &mut usize) -> Option<HeapTuple> {
    *offset = offset.next_multiple_of(MULTI_INSERT_TUPLE_ALIGNMENT);
    let header = data.get(*offset..*offset + MULTI_INSERT_TUPLE)?;
    let length = usize::from(read_u16(&header[MULTI_INSERT_TUPLE_LENGTH]));
    *offset += MULTI_INSERT_TUPLE;
    let body = data.get(*offset..*offset + length)?;
    *offset += length;
    let heap_header = &header[MULTI_INSERT_TUPLE_LENGTH.end..];
    Some(tuple_from_header(heap_header, body))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::super::page::TUPLE_HEADER;
    use super::*;
    use crate::wal::heap::{HEAP_INSERT, HEAP2_MULTI_INSERT, SMGR_TRUNCATE};
    use crate::wal::test_support::{
        BlockSpec, FILE, ROW_HEADER, ROW_PADDING, Spec, TEST_LSN, assemble, decode,
    };
    use crate::wal::{RESOURCE_MANAGER_HEAP, RESOURCE_MANAGER_HEAP2, RESOURCE_MANAGER_STORAGE};

    fn record_at(lsn: u64, spec: &Spec) -> Record {
        let bytes = assemble(spec);
        let end = lsn + u64::try_from(bytes.len()).unwrap();
        decode(lsn, end, bytes).unwrap()
    }

    fn sample_tuple(columns: &[u8]) -> HeapTuple {
        let mut body = vec![0; ROW_PADDING];
        body.extend_from_slice(columns);
        HeapTuple {
            infomask2: 1,
            infomask: 0,
            hoff: ROW_HEADER,
            body: body.into(),
        }
    }

    fn logged_bytes(tuple: &HeapTuple) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&tuple.infomask2.to_le_bytes());
        bytes.extend_from_slice(&tuple.infomask.to_le_bytes());
        bytes.push(tuple.hoff);
        bytes.extend_from_slice(&tuple.body);
        bytes
    }

    #[test]
    fn updated_handles_plain_and_shared_prefix_suffix() {
        let old = sample_tuple(b"prefix-middle-suffix");
        let plain = sample_tuple(b"completely different");
        // Fast path: prefix == 0 && suffix == 0.
        assert_eq!(updated(&logged_bytes(&plain), 0, &old), Some(plain.clone()));
        // Prefix only.
        let mut data = 7_u16.to_le_bytes().to_vec();
        data.extend(logged_bytes(&sample_tuple(b"changed")));
        let expected_prefix = sample_tuple(b"prefix-changed");
        assert_eq!(
            updated(&data, UPDATE_PREFIX_FROM_OLD, &old),
            Some(expected_prefix)
        );
        // Suffix only.
        let mut data = 7_u16.to_le_bytes().to_vec();
        data.extend(logged_bytes(&sample_tuple(b"head")));
        let expected_suffix = sample_tuple(b"head-suffix");
        assert_eq!(
            updated(&data, UPDATE_SUFFIX_FROM_OLD, &old),
            Some(expected_suffix)
        );
        // Both prefix and suffix.
        let mut data = 7_u16.to_le_bytes().to_vec();
        data.extend(7_u16.to_le_bytes());
        data.extend(logged_bytes(&sample_tuple(b"NEW")));
        let expected_both = sample_tuple(b"prefix-NEW-suffix");
        let both_flags = UPDATE_PREFIX_FROM_OLD | UPDATE_SUFFIX_FROM_OLD;
        assert_eq!(updated(&data, both_flags, &old), Some(expected_both));
        // Negative cases: short header, suffix past old body, hoff below header.
        assert_eq!(updated(&[0; HEAP_HEADER - 1], 0, &old), None);
        let mut bad_suffix = 999_u16.to_le_bytes().to_vec();
        bad_suffix.extend(logged_bytes(&sample_tuple(b"x")));
        assert_eq!(updated(&bad_suffix, UPDATE_SUFFIX_FROM_OLD, &old), None);
        let mut bad_hoff = 1_u16.to_le_bytes().to_vec();
        let mut broken = sample_tuple(b"x");
        broken.hoff = u8::try_from(TUPLE_HEADER - 1).unwrap();
        bad_hoff.extend(logged_bytes(&broken));
        assert_eq!(updated(&bad_hoff, UPDATE_PREFIX_FROM_OLD, &old), None);
    }

    #[test]
    fn evict_and_truncate_keep_bytes_accounting_exact() {
        let mut heap = Heap::new(HashSet::from([FILE]), 18);
        let mut lsn = TEST_LSN;
        for number in 0..5_u32 {
            let row = sample_tuple(&vec![b'a'; usize::try_from(number + 1).unwrap() * 10]);
            let block = BlockSpec {
                id: MAIN_BLOCK,
                fork: 0,
                will_init: true,
                file: FILE,
                number,
                image: None,
                data: logged_bytes(&row),
            };
            let mut main = 1_u16.to_le_bytes().to_vec();
            main.push(0);
            let record = record_at(
                lsn,
                &Spec {
                    xid: 1,
                    resource_manager: RESOURCE_MANAGER_HEAP,
                    info: HEAP_INSERT | INIT_PAGE,
                    toplevel_xid: None,
                    origin: false,
                    blocks: vec![block],
                    main,
                },
            );
            lsn = record.next();
            heap.apply(&record).unwrap();
            assert_eq!(heap.bytes(), heap.recount());
        }
        // Truncate pages 3 and 4, keeping 0, 1 and 2.
        let mut main = Vec::new();
        main.extend_from_slice(&3_u32.to_le_bytes());
        main.extend_from_slice(&FILE.tablespace.to_le_bytes());
        main.extend_from_slice(&FILE.database.to_le_bytes());
        main.extend_from_slice(&FILE.relation.to_le_bytes());
        main.extend_from_slice(&SMGR_TRUNCATE_HEAP.to_le_bytes());
        let truncate = record_at(
            lsn,
            &Spec {
                xid: 0,
                resource_manager: RESOURCE_MANAGER_STORAGE,
                info: SMGR_TRUNCATE,
                toplevel_xid: None,
                origin: false,
                blocks: Vec::new(),
                main,
            },
        );
        heap.apply(&truncate).unwrap();
        assert_eq!(heap.pages().count(), 3);
        assert_eq!(heap.bytes(), heap.recount());
        // Evict pages 0 and 1 via their LSN, keeping page 2.
        let cutoff = heap
            .page(super::super::PageId {
                file: FILE,
                block: 1,
            })
            .unwrap()
            .lsn;
        heap.evict(cutoff);
        assert_eq!(heap.pages().count(), 1);
        assert_eq!(heap.bytes(), heap.recount());
    }

    #[test]
    fn multi_insert_streaming_checks_slot_zero_and_truncation() {
        let mut heap = Heap::new(HashSet::from([FILE]), 18);
        let row = sample_tuple(b"bulk");
        let mut data = Vec::new();
        data.extend_from_slice(&u16::try_from(row.body.len()).unwrap().to_le_bytes());
        data.extend_from_slice(&logged_bytes(&row));
        // Valid init-page multi_insert.
        let mut main = vec![0_u8; MULTI_INSERT_SIZE];
        main[MULTI_INSERT_COUNT].copy_from_slice(&1_u16.to_le_bytes());
        let ok = record_at(
            TEST_LSN,
            &Spec {
                xid: 1,
                resource_manager: RESOURCE_MANAGER_HEAP2,
                info: HEAP2_MULTI_INSERT | INIT_PAGE,
                toplevel_xid: None,
                origin: false,
                blocks: vec![BlockSpec {
                    id: MAIN_BLOCK,
                    fork: 0,
                    will_init: true,
                    file: FILE,
                    number: 0,
                    image: None,
                    data: data.clone(),
                }],
                main,
            },
        );
        assert_eq!(heap.apply(&ok).unwrap().len(), 1);
        assert_eq!(heap.bytes(), heap.recount());
        // Slot zero in listed slots fails with RowInSlotZero.
        let mut bad_main = vec![0_u8; MULTI_INSERT_SIZE];
        bad_main[MULTI_INSERT_COUNT].copy_from_slice(&1_u16.to_le_bytes());
        bad_main.extend_from_slice(&0_u16.to_le_bytes());
        let slot_zero = record_at(
            TEST_LSN + 64,
            &Spec {
                xid: 1,
                resource_manager: RESOURCE_MANAGER_HEAP2,
                info: HEAP2_MULTI_INSERT,
                toplevel_xid: None,
                origin: false,
                blocks: vec![BlockSpec {
                    id: MAIN_BLOCK,
                    fork: 0,
                    will_init: false,
                    file: FILE,
                    number: 0,
                    image: None,
                    data,
                }],
                main: bad_main,
            },
        );
        assert_eq!(
            heap.apply(&slot_zero),
            Err(at(TEST_LSN + 64, Problem::RowInSlotZero))
        );
    }
}
