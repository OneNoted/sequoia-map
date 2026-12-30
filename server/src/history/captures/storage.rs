use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;

use bytemuck::{Pod, Zeroable};

pub(super) const BLOCK: usize = 128;

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Pod, Zeroable)]
#[repr(C)]
pub(super) struct Row {
    pub at: u32,
    pub rank: u32,
    pub territory: u32,
    pub guild: u32,
    pub previous: u32,
}

#[derive(Default)]
pub(super) struct Store {
    file: Option<File>,
    #[cfg(test)]
    pub(super) fail_writes: bool,
    next: u64,
    free: Vec<u64>,
}

impl Store {
    fn write(&mut self, rows: &[Row]) -> io::Result<u64> {
        #[cfg(test)]
        if self.fail_writes {
            return Err(io::ErrorKind::StorageFull.into());
        }
        let file = match &self.file {
            Some(file) => file,
            None => self.file.insert(tempfile::tempfile()?),
        };
        let offset = self.free.last().copied().unwrap_or(self.next);
        file.write_all_at(bytemuck::cast_slice(rows), offset)?;
        if self.free.pop().is_none() {
            self.next += size_of::<[Row; BLOCK]>() as u64;
        }
        Ok(offset)
    }

    fn read(&self, block: Block, buffer: &mut [Row; BLOCK]) -> io::Result<()> {
        self.file
            .as_ref()
            .ok_or_else(|| io::Error::other("missing capture file"))?
            .read_exact_at(
                bytemuck::cast_slice_mut(&mut buffer[..block.len as usize]),
                block.offset,
            )
    }
}

#[derive(Clone, Copy)]
struct Block {
    offset: u64,
    last: (u32, u32),
    end: u32,
    taken: u32,
    len: u32,
}

#[derive(Default)]
pub(super) struct List {
    blocks: Vec<Block>,
    tail: Vec<Row>,
    pub len: u32,
    pub taken: u32,
}

pub(super) struct Split {
    index: usize,
    left: Block,
    right: Option<Block>,
}

impl List {
    fn block(store: &mut Store, rows: &[Row], end: u32, taken: u32) -> io::Result<Block> {
        let last = rows
            .last()
            .ok_or_else(|| io::Error::other("empty capture block"))?;
        Ok(Block {
            offset: store.write(rows)?,
            last: (last.at, last.rank),
            end,
            taken,
            len: rows.len() as u32,
        })
    }

    fn seal(&mut self, store: &mut Store) -> io::Result<()> {
        if !self.tail.is_empty() {
            let block = Self::block(store, &self.tail, self.len, self.taken)?;
            self.blocks.push(block);
            self.tail.clear();
        }
        Ok(())
    }

    pub fn finish(&mut self, store: &mut Store) -> io::Result<()> {
        self.seal(store)?;
        self.tail = Vec::new();
        self.blocks.shrink_to_fit();
        Ok(())
    }

    pub fn expire(&mut self, store: &mut Store, cutoff: u32, keep_prior: bool) {
        let expired = self.blocks.partition_point(|block| block.last.0 < cutoff);
        let count = expired.saturating_sub(usize::from(keep_prior));
        if count == 0 {
            return;
        }
        let last = self.blocks[count - 1];
        store
            .free
            .extend(self.blocks.drain(..count).map(|b| b.offset));
        for block in &mut self.blocks {
            block.end -= last.end;
            block.taken -= last.taken;
        }
        self.len -= last.end;
        self.taken -= last.taken;
    }

    pub fn prepare(
        &mut self,
        store: &mut Store,
        row: Row,
        guild: u32,
    ) -> io::Result<Option<Split>> {
        if self.tail.len() == BLOCK {
            self.seal(store)?;
        }
        let key = (row.at, row.rank);
        if self.blocks.last().is_none_or(|b| b.last < key) {
            return Ok(None);
        }
        let index = self.blocks.partition_point(|b| b.last < key);
        let old = self.blocks[index];
        let mut rows = [Row::default(); BLOCK];
        store.read(old, &mut rows)?;
        let mut rows = rows[..old.len as usize].to_vec();
        rows.insert(rows.partition_point(|r| *r < row), row);
        let end = old.end + 1;
        let taken = old.taken + u32::from(row.guild == guild);
        let mut right = None;
        let mut left_end = end;
        let mut left_taken = taken;
        if rows.len() > BLOCK {
            let rest = rows.split_off(BLOCK / 2);
            left_end -= rest.len() as u32;
            left_taken -= rest.iter().filter(|r| r.guild == guild).count() as u32;
            right = Some(Self::block(store, &rest, end, taken)?);
        }
        let left = Self::block(store, &rows, left_end, left_taken)?;
        Ok(Some(Split { index, left, right }))
    }

    pub fn insert(&mut self, store: &mut Store, row: Row, guild: u32, split: Option<Split>) {
        let won = u32::from(row.guild == guild);
        self.len += 1;
        self.taken += won;
        if let Some(Split { index, left, right }) = split {
            store.free.push(self.blocks[index].offset);
            self.blocks[index] = left;
            for later in &mut self.blocks[index + 1..] {
                later.end += 1;
                later.taken += won;
            }
            if let Some(right) = right {
                self.blocks.insert(index + 1, right);
            }
        } else if self.tail.last().is_none_or(|last| *last < row) {
            self.tail.push(row);
        } else {
            let pos = self.tail.partition_point(|r| *r < row);
            self.tail.insert(pos, row);
        }
    }

    pub fn before(&self, store: &Store, key: (u32, u32), guild: u32) -> io::Result<(u32, u32)> {
        if key == (0, 0) || self.len == 0 {
            return Ok((0, 0));
        }
        let index = self.blocks.partition_point(|b| b.last < key);
        let (end, taken) = self.blocks[..index]
            .last()
            .map_or((0, 0), |b| (b.end, b.taken));
        let mut block = [Row::default(); BLOCK];
        let rows = self.rows(store, index, &mut block)?;
        let n = rows.partition_point(|r| (r.at, r.rank) < key);
        let wins = rows[..n].iter().filter(|r| r.guild == guild).count();
        Ok((end + n as u32, taken + wins as u32))
    }

    fn rows<'a>(
        &'a self,
        store: &Store,
        index: usize,
        buffer: &'a mut [Row; BLOCK],
    ) -> io::Result<&'a [Row]> {
        if let Some(&block) = self.blocks.get(index) {
            store.read(block, buffer)?;
            Ok(&buffer[..block.len as usize])
        } else {
            Ok(&self.tail)
        }
    }

    pub fn predecessor(&self, store: &Store, row: Row) -> io::Result<Option<Row>> {
        let index = self.blocks.partition_point(|b| b.last < (row.at, row.rank));
        let mut buffer = [Row::default(); BLOCK];
        let rows = self.rows(store, index, &mut buffer)?;
        let pos = rows.partition_point(|r| *r < row);
        if pos > 0 {
            return Ok(Some(rows[pos - 1]));
        }
        let Some(&block) = self.blocks[..index].last() else {
            return Ok(None);
        };
        store.read(block, &mut buffer)?;
        Ok(Some(buffer[block.len as usize - 1]))
    }

    pub fn get(&self, store: &Store, pos: u32) -> io::Result<Row> {
        let index = self.blocks.partition_point(|b| b.end <= pos);
        let start = self.blocks[..index].last().map_or(0, |b| b.end);
        let mut buffer = [Row::default(); BLOCK];
        self.rows(store, index, &mut buffer)?
            .get((pos - start) as usize)
            .copied()
            .ok_or_else(|| io::Error::other("missing capture row"))
    }

    pub fn visit(
        &self,
        store: &Store,
        range: Range<u32>,
        mut visit: impl FnMut(&[Row]),
    ) -> io::Result<()> {
        if range.is_empty() {
            return Ok(());
        }
        if range.end > self.len {
            return Err(io::Error::other("capture range exceeds list"));
        }
        let mut index = self.blocks.partition_point(|b| b.end <= range.start);
        let mut start = self.blocks[..index].last().map_or(0, |b| b.end);
        let mut buffer = [Row::default(); BLOCK];
        while start < range.end {
            let rows = self.rows(store, index, &mut buffer)?;
            let from = range.start.saturating_sub(start) as usize;
            let to = rows.len().min((range.end - start) as usize);
            visit(&rows[from..to]);
            start += rows.len() as u32;
            index += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shuffled_late_rows_match_a_sorted_list_before_and_after_sealing() {
        for mut seed in 1..=8u32 {
            let mut keys: Vec<_> = (0..512).collect();
            for i in (1..keys.len()).rev() {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                keys.swap(i, seed as usize % (i + 1));
            }
            let mut store = Store::default();
            let mut list = List::default();
            let mut sorted = Vec::new();
            for key in keys {
                let row = Row {
                    at: key / 4,
                    rank: key % 4,
                    guild: key % 3,
                    ..Row::default()
                };
                let split = list.prepare(&mut store, row, 1).unwrap();
                list.insert(&mut store, row, 1, split);
                sorted.push(row);
            }
            sorted.sort_unstable();
            let check = |list: &List, store: &Store| {
                let mut taken = 0;
                for (n, &row) in sorted.iter().enumerate() {
                    assert_eq!(
                        list.before(store, (row.at, row.rank), 1).unwrap(),
                        (n as u32, taken)
                    );
                    assert!(list.get(store, n as u32).unwrap() == row);
                    taken += u32::from(row.guild == 1);
                }
            };
            check(&list, &store);
            list.finish(&mut store).unwrap();
            check(&list, &store);
        }
    }

    #[test]
    fn positions_and_side_counts_survive_sealing_splitting_and_reusing_blocks() {
        let mut store = Store::default();
        let mut list = List::default();
        let mut expected = Vec::new();
        let keys = (0..640)
            .map(|i| i * 2)
            .chain((0..640).rev().map(|i| i * 2 + 1));
        for key in keys {
            let row = Row {
                at: key / 9,
                rank: key % 9,
                guild: key % 3,
                ..Row::default()
            };
            let split = list.prepare(&mut store, row, 1).unwrap();
            list.insert(&mut store, row, 1, split);
            expected.push(row);
            if key == 1278 {
                list.finish(&mut store).unwrap();
            }
        }
        expected.sort_unstable();
        assert_eq!(list.len, 1280);
        let mut taken = 0;
        for (i, &row) in expected.iter().enumerate() {
            assert!(list.get(&store, i as u32).unwrap() == row);
            assert!(
                list.predecessor(&store, row).unwrap() == i.checked_sub(1).map(|p| expected[p])
            );
            assert_eq!(
                list.before(&store, (row.at, row.rank), 1).unwrap(),
                (i as u32, taken)
            );
            taken += u32::from(row.guild == 1);
        }
        assert_eq!(list.taken, taken);
        let mut pages = Vec::new();
        list.visit(&store, 124..1260, |rows| pages.extend_from_slice(rows))
            .unwrap();
        assert!(pages == expected[124..1260]);
        assert!(store.next <= (list.blocks.len() + 2) as u64 * size_of::<[Row; BLOCK]>() as u64);
    }
}
