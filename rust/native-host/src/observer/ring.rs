//! The audit ring: retained records stored by value in shared chunks.
//!
//! One allocation per chunk of rows instead of one per record keeps the ring
//! out of the small-object pages the cache and the query path use, so a flush
//! of either can return its pages. Readers take the chunks, not the rows: a
//! snapshot costs one reference per chunk. A row evicted from the head chunk
//! stays allocated until the whole chunk is evicted.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use super::RetainedAuditRecord;

const CHUNK_ROWS: usize = 1024;

struct Chunk {
    rows: Vec<RetainedAuditRecord>,
}

#[derive(Default)]
pub(super) struct AuditRing {
    chunks: VecDeque<Arc<Chunk>>,
    /// Rows of the first chunk that were already evicted.
    head: usize,
    len: usize,
    chunk_rows: usize,
}

impl AuditRing {
    /// An empty ring whose chunks fit `capacity` (allocated on first use).
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            chunk_rows: capacity.clamp(1, CHUNK_ROWS),
            ..Self::default()
        }
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    #[cfg(test)]
    pub(super) fn chunk_rows(&self) -> usize {
        self.chunk_rows
    }

    #[cfg(test)]
    pub(super) fn allocated_chunks(&self) -> usize {
        self.chunks.len()
    }

    /// Makes room for one row at the tail. `false` when an allocation failed;
    /// the ring is then unchanged.
    pub(super) fn reserve_one(&mut self) -> bool {
        let rows = self.chunk_rows;
        if let Some(tail) = self.chunks.back_mut()
            && tail.rows.len() < rows
        {
            if Arc::get_mut(tail).is_none() {
                // A reader still holds the tail chunk: continue in a copy.
                let mut copy = Vec::new();
                if copy.try_reserve_exact(rows).is_err() {
                    return false;
                }
                copy.extend(tail.rows.iter().cloned());
                *tail = Arc::new(Chunk { rows: copy });
            }
            return true;
        }
        let mut fresh = Vec::new();
        if self.chunks.try_reserve(1).is_err() || fresh.try_reserve_exact(rows).is_err() {
            return false;
        }
        self.chunks.push_back(Arc::new(Chunk { rows: fresh }));
        true
    }

    /// Appends a row after [`Self::reserve_one`], first evicting the oldest
    /// when the ring holds `capacity` rows; returns the evicted row's elapsed time.
    pub(super) fn push(
        &mut self,
        record: RetainedAuditRecord,
        capacity: usize,
    ) -> Option<Duration> {
        let evicted = if self.len >= capacity {
            self.evict()
        } else {
            None
        };
        let tail = self.chunks.back_mut().expect("reserve_one made a tail");
        Arc::get_mut(tail)
            .expect("reserve_one made the tail unique")
            .rows
            .push(record);
        self.len += 1;
        evicted
    }

    fn evict(&mut self) -> Option<Duration> {
        let elapsed = self.chunks.front()?.rows.get(self.head)?.elapsed();
        self.head += 1;
        self.len -= 1;
        if self.head == self.chunk_rows {
            self.chunks.pop_front();
            self.head = 0;
        }
        Some(elapsed)
    }

    pub(super) fn iter(&self) -> impl DoubleEndedIterator<Item = &RetainedAuditRecord> {
        let head = self.head;
        self.chunks
            .iter()
            .enumerate()
            .flat_map(move |(index, chunk)| &chunk.rows[if index == 0 { head } else { 0 }..])
    }

    /// The rows as they are now, for a reader off the lock.
    pub(super) fn rows(&self) -> Result<AuditRows, ()> {
        let mut chunks = Vec::new();
        chunks.try_reserve(self.chunks.len()).map_err(|_| ())?;
        chunks.extend(self.chunks.iter().cloned());
        Ok(AuditRows {
            chunks,
            head: self.head,
            len: self.len,
            chunk_rows: self.chunk_rows,
        })
    }
}

/// A reader's view of the ring, oldest row first.
pub(crate) struct AuditRows {
    chunks: Vec<Arc<Chunk>>,
    head: usize,
    len: usize,
    chunk_rows: usize,
}

impl AuditRows {
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn iter(&self) -> impl DoubleEndedIterator<Item = &RetainedAuditRecord> {
        let head = self.head;
        self.chunks
            .iter()
            .enumerate()
            .flat_map(move |(index, chunk)| &chunk.rows[if index == 0 { head } else { 0 }..])
    }
}

impl std::ops::Index<usize> for AuditRows {
    type Output = RetainedAuditRecord;

    fn index(&self, index: usize) -> &RetainedAuditRecord {
        assert!(index < self.len, "audit row {index} out of {}", self.len);
        let position = self.head + index;
        &self.chunks[position / self.chunk_rows].rows[position % self.chunk_rows]
    }
}
