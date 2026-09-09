//! Pollable operations and chain merging for chunks backed by asynchronous storage.
//!
//! Synchronous chunk implementations opt in with `Pending = ()` and the default
//! methods. Storage implementations retain admission and read state in `Pending`.
//! The drivers preserve the active primitive even if it consumed all input before
//! returning `Pending`.

use super::{Chunk, ChunkBatch};
use crate::lattice::Lattice;
use std::collections::VecDeque;
use timely::progress::{frontier::AntichainRef, Antichain};

/// A chunk whose storage operations can yield to an external driver.
///
/// A pending primitive may already have changed its queues. Its caller must poll
/// that same primitive with the same queues, frontier, and `done` value until ready.
/// Implementations register the current waker before waiting. `Pending` owns all
/// retained resources and must safely release them if the operation is abandoned.
pub trait AsyncChunk: Chunk {
    /// Retained I/O state for one chunk operation. It must not borrow the trace.
    type Pending: Default;

    /// Prepare operation state from resident metadata before reading any input.
    fn pending_for(_left: &[Self], _right: &[Self]) -> Self::Pending {
        Self::Pending::default()
    }

    /// Poll a merge tick, retaining progress and registering a wakeup when blocked.
    fn poll_merge(
        _state: &mut Self::Pending,
        _cx: &mut std::task::Context<'_>,
        in1: &mut VecDeque<Self>,
        in2: &mut VecDeque<Self>,
        out: &mut VecDeque<Self>,
    ) -> std::task::Poll<()> {
        Self::merge(in1, in2, out);
        std::task::Poll::Ready(())
    }

    /// Poll timestamp advancement. `done` and `frontier` stay fixed while pending.
    fn poll_advance(
        _state: &mut Self::Pending,
        _cx: &mut std::task::Context<'_>,
        input: &mut VecDeque<Self>,
        frontier: AntichainRef<Self::Time>,
        done: bool,
        out: &mut VecDeque<Self>,
    ) -> std::task::Poll<()> {
        Self::advance(input, frontier, done, out);
        std::task::Poll::Ready(())
    }

    /// Poll extraction. The frontier and output queues stay fixed while pending.
    fn poll_extract(
        _state: &mut Self::Pending,
        _cx: &mut std::task::Context<'_>,
        input: &mut VecDeque<Self>,
        frontier: AntichainRef<Self::Time>,
        residual: &mut Antichain<Self::Time>,
        keep: &mut VecDeque<Self>,
        ship: &mut VecDeque<Self>,
    ) -> std::task::Poll<()> {
        Self::extract(input, frontier, residual, keep, ship);
        std::task::Poll::Ready(())
    }

    /// Poll settlement, preserving both carry and output across suspension.
    fn poll_settle(
        _state: &mut Self::Pending,
        _cx: &mut std::task::Context<'_>,
        input: &mut VecDeque<Self>,
        done: bool,
        out: &mut VecDeque<Self>,
    ) -> std::task::Poll<()> {
        Self::settle(input, done, out);
        std::task::Poll::Ready(())
    }
}

/// A pollable batcher whose outputs have already been settled.
pub type ChunkBatcher<Chu, C> =
    crate::batcher::asynchronous::MergeBatcher<Chu, ChunkMerger<C>, SettledChunks<C>>;

/// Seals a sorted, consolidated, settled chain without invoking storage operations.
///
/// The caller must settle the entire chain, including its final carry, beforehand.
pub struct SettledChunks<C>(std::marker::PhantomData<C>);

impl<C: Chunk> crate::batcher::merge::Sealer<C> for SettledChunks<C> {
    type Output = ChunkBatch<C>;

    fn seal(chain: &mut Vec<C>) -> Option<Self::Output> {
        if chain.is_empty() {
            None
        } else {
            Some(ChunkBatch::new(std::mem::take(chain)))
        }
    }
}

/// Merges and extracts chains while retaining the active storage primitive.
pub struct ChunkMerger<C: AsyncChunk> {
    merge: Option<ChainMerge<C>>,
    extract: Option<ChainExtract<C>>,
}

enum ChainPhase {
    Choose,
    Merge,
    Settle(bool),
}

struct ChainMerge<C: AsyncChunk> {
    a: VecDeque<C>,
    b: VecDeque<C>,
    staged: VecDeque<C>,
    settled: VecDeque<C>,
    io: C::Pending,
    phase: ChainPhase,
}
enum ExtractPhase {
    Choose,
    Extract,
    Keep(bool),
    Ship(bool),
}

struct ChainExtract<C: AsyncChunk> {
    input: VecDeque<C>,
    keep: VecDeque<C>,
    ship: VecDeque<C>,
    kept: VecDeque<C>,
    shipped: VecDeque<C>,
    io: C::Pending,
    phase: ExtractPhase,
}
impl<C: AsyncChunk> Default for ChunkMerger<C> {
    fn default() -> Self {
        Self {
            merge: None,
            extract: None,
        }
    }
}

impl<C: AsyncChunk + Default + 'static> crate::batcher::asynchronous::Merger for ChunkMerger<C> {
    type Chunk = C;
    type Time = C::Time;

    fn poll_merge(
        &mut self,
        a: &mut Vec<C>,
        b: &mut Vec<C>,
        output: &mut Vec<C>,
        _stash: &mut Vec<C>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        use std::task::{ready, Poll};
        let work = self.merge.get_or_insert_with(|| ChainMerge {
            io: C::pending_for(a, b),
            a: std::mem::take(a).into(),
            b: std::mem::take(b).into(),
            staged: VecDeque::new(),
            settled: VecDeque::new(),
            phase: ChainPhase::Choose,
        });
        loop {
            match work.phase {
                ChainPhase::Choose => {
                    work.phase = if !work.a.is_empty() && !work.b.is_empty() {
                        ChainPhase::Merge
                    } else if let Some(tail) = work.a.pop_front().or_else(|| work.b.pop_front()) {
                        work.staged.push_back(tail);
                        ChainPhase::Settle(false)
                    } else {
                        ChainPhase::Settle(true)
                    };
                }
                ChainPhase::Merge => {
                    ready!(C::poll_merge(
                        &mut work.io,
                        cx,
                        &mut work.a,
                        &mut work.b,
                        &mut work.staged
                    ));
                    work.phase = ChainPhase::Settle(false);
                }
                ChainPhase::Settle(done) => {
                    ready!(C::poll_settle(
                        &mut work.io,
                        cx,
                        &mut work.staged,
                        done,
                        &mut work.settled
                    ));
                    if done {
                        output.extend(self.merge.take().unwrap().settled);
                        return Poll::Ready(());
                    }
                    work.phase = ChainPhase::Choose;
                }
            }
        }
    }

    fn poll_extract(
        &mut self,
        input: &mut Vec<C>,
        upper: AntichainRef<C::Time>,
        frontier: &mut Antichain<C::Time>,
        ship: &mut Vec<C>,
        kept: &mut Vec<C>,
        _stash: &mut Vec<C>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        use std::task::{ready, Poll};
        let work = self.extract.get_or_insert_with(|| ChainExtract {
            io: C::pending_for(input, &[]),
            input: std::mem::take(input).into(),
            keep: VecDeque::new(),
            ship: VecDeque::new(),
            kept: VecDeque::new(),
            shipped: VecDeque::new(),
            phase: ExtractPhase::Choose,
        });
        loop {
            match work.phase {
                ExtractPhase::Choose => {
                    work.phase = if work.input.is_empty() {
                        ExtractPhase::Keep(true)
                    } else {
                        ExtractPhase::Extract
                    };
                }
                ExtractPhase::Extract => {
                    ready!(C::poll_extract(
                        &mut work.io,
                        cx,
                        &mut work.input,
                        upper,
                        frontier,
                        &mut work.keep,
                        &mut work.ship
                    ));
                    work.phase = ExtractPhase::Keep(false);
                }
                ExtractPhase::Keep(done) => {
                    ready!(C::poll_settle(
                        &mut work.io,
                        cx,
                        &mut work.keep,
                        done,
                        &mut work.kept
                    ));
                    work.phase = ExtractPhase::Ship(done);
                }
                ExtractPhase::Ship(done) => {
                    ready!(C::poll_settle(
                        &mut work.io,
                        cx,
                        &mut work.ship,
                        done,
                        &mut work.shipped
                    ));
                    if done {
                        let finished = self.extract.take().unwrap();
                        ship.extend(finished.shipped);
                        kept.extend(finished.kept);
                        return Poll::Ready(());
                    }
                    work.phase = ExtractPhase::Choose;
                }
            }
        }
    }

    fn len(chunk: &C) -> usize {
        chunk.len()
    }
}

impl<C: AsyncChunk + 'static> crate::trace::asynchronous::Batch for ChunkBatch<C> {
    type Time = C::Time;
    type Merger = ChunkBatchMerger<C>;

    fn len(&self) -> usize {
        self.chunks.iter().map(C::len).sum()
    }
}

enum BatchMergePhase {
    Choose,
    Merge,
    Account,
    Advance,
    Settle,
}

/// A pollable batch merger that merges updates and advances
/// their times to the compaction frontier, a fuel-bounded step at a time.
///
/// Each step pipelines [`merge`](Chunk::merge) → [`advance`](Chunk::advance) →
/// [`settle`](Chunk::settle) and settles its output, so a suspended merge holds only
/// graded chunks. The sources are read by cloning (a cheap refcount bump) and must be
/// supplied unchanged on every call.
pub struct ChunkBatchMerger<C: AsyncChunk> {
    /// Compaction frontier supplied at construction.
    frontier: Antichain<C::Time>,
    /// Input deques, refilled from the sources (clones) head-of-list at a time.
    in1: VecDeque<C>,
    in2: VecDeque<C>,
    /// Next source chunk to clone into `in1` / `in2`.
    idx1: usize,
    idx2: usize,
    /// `advance`'s input: the merge output plus advance's withheld carry at the front.
    merged: VecDeque<C>,
    /// `advance`'s output and `settle`'s input: merged-and-advanced chunks, with
    /// settle's withheld sub-`TARGET` carry at the front.
    advanced: VecDeque<C>,
    /// `settle`'s output: the committed, graded result, grown by `work`. Graded at
    /// every yield, so a suspended merge holds well-formed (spillable) chunk state.
    settled: VecDeque<C>,
    /// Set once both sources are drained and advance's and settle's final flushes ran.
    complete: bool,
    io: C::Pending,
    phase: BatchMergePhase,
    work: usize,
    produced: VecDeque<C>,
}

impl<C> crate::trace::asynchronous::Merger<ChunkBatch<C>> for ChunkBatchMerger<C>
where
    C: AsyncChunk + 'static,
    C::Time: timely::progress::Timestamp + Lattice + Ord + 'static,
{
    fn new(
        source1: &ChunkBatch<C>,
        source2: &ChunkBatch<C>,
        frontier: AntichainRef<C::Time>,
    ) -> Self {
        Self {
            frontier: frontier.to_owned(),
            in1: VecDeque::new(),
            in2: VecDeque::new(),
            idx1: 0,
            idx2: 0,
            merged: VecDeque::new(),
            advanced: VecDeque::new(),
            settled: VecDeque::new(),
            complete: false,
            io: C::pending_for(&source1.chunks, &source2.chunks),
            phase: BatchMergePhase::Choose,
            work: 0,
            produced: VecDeque::new(),
        }
    }

    fn poll_work(
        &mut self,
        source1: &ChunkBatch<C>,
        source2: &ChunkBatch<C>,
        cx: &mut std::task::Context<'_>,
        fuel: &mut isize,
    ) -> std::task::Poll<crate::trace::asynchronous::MergeStatus> {
        use crate::trace::asynchronous::MergeStatus;
        use std::task::{ready, Poll};
        loop {
            match self.phase {
                BatchMergePhase::Choose => {
                    if self.complete {
                        return Poll::Ready(MergeStatus::Complete);
                    }
                    if *fuel <= 0 {
                        return Poll::Ready(MergeStatus::InProgress);
                    }
                    const BURST: usize = 8;
                    while self.in1.len() < BURST && self.idx1 < source1.chunks.len() {
                        self.in1.push_back(source1.chunks[self.idx1].clone());
                        self.idx1 += 1;
                    }
                    while self.in2.len() < BURST && self.idx2 < source2.chunks.len() {
                        self.in2.push_back(source2.chunks[self.idx2].clone());
                        self.idx2 += 1;
                    }
                    if !self.in1.is_empty() && !self.in2.is_empty() {
                        self.phase = BatchMergePhase::Merge;
                    } else {
                        if let Some(chunk) = self.in1.pop_front().or_else(|| self.in2.pop_front()) {
                            self.produced.push_back(chunk);
                        } else {
                            self.complete = true;
                        }
                        self.phase = BatchMergePhase::Account;
                    }
                }
                BatchMergePhase::Merge => {
                    ready!(C::poll_merge(
                        &mut self.io,
                        cx,
                        &mut self.in1,
                        &mut self.in2,
                        &mut self.produced
                    ));
                    self.phase = BatchMergePhase::Account;
                }
                BatchMergePhase::Account => {
                    self.work = self.produced.iter().map(C::len).sum();
                    self.merged.append(&mut self.produced);
                    self.phase = BatchMergePhase::Advance;
                }
                BatchMergePhase::Advance => {
                    ready!(C::poll_advance(
                        &mut self.io,
                        cx,
                        &mut self.merged,
                        self.frontier.borrow(),
                        self.complete,
                        &mut self.advanced
                    ));
                    self.phase = BatchMergePhase::Settle;
                }
                BatchMergePhase::Settle => {
                    ready!(C::poll_settle(
                        &mut self.io,
                        cx,
                        &mut self.advanced,
                        self.complete,
                        &mut self.settled
                    ));
                    *fuel -= self.work as isize;
                    self.phase = BatchMergePhase::Choose;
                }
            }
        }
    }

    fn done(self) -> Option<ChunkBatch<C>> {
        assert!(
            self.complete && matches!(self.phase, BatchMergePhase::Choose),
            "batch merge is not complete"
        );
        debug_assert!(self.merged.is_empty() && self.advanced.is_empty());
        if self.settled.is_empty() {
            None
        } else {
            Some(ChunkBatch::new(self.settled.into()))
        }
    }
}
