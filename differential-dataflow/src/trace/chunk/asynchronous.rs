//! Pollable operations and chain merging for chunks backed by asynchronous storage.
//!
//! Synchronous chunk implementations opt in with `Pending = ()` and the default
//! methods. Storage implementations retain admission and read state in `Pending`.
//! The drivers preserve the active primitive even if it consumed all input before
//! returning `Pending`.

use super::{Chunk, ChunkBatch};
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
                        let work = self.extract.take().unwrap();
                        ship.extend(work.shipped);
                        kept.extend(work.kept);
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
