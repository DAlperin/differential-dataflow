//! Pollable batch formation over sorted chains.
//!
//! The caller drives each insertion or extraction to completion before starting
//! another operation. Merge selection and ownership stay here while the merger
//! determines how to wait for storage. The synchronous batcher is independent.

use super::merge::Sealer;
use crate::logging::{BatcherEvent, Logger};
use std::task::{ready, Context, Poll};
use timely::container::{ContainerBuilder, PushInto};
use timely::progress::frontier::AntichainRef;
use timely::progress::{frontier::Antichain, Timestamp};

/// Batch formation that may suspend while retaining partially consumed input.
///
/// Finish each operation before starting another. After `Pending`, poll the same
/// operation with the same frontier and containers. Dropping a suspended batcher
/// abandons its retained input, so callers must also release the corresponding
/// progress capabilities. Implementations register the current waker when blocked.
pub trait Batcher<C> {
    /// The timestamp used to separate ready and retained updates.
    type Time;
    /// The batch released after extraction completes.
    type Output;

    /// Accept a container, retaining its identity until this operation completes.
    fn poll_insert(&mut self, container: &mut C, cx: &mut Context<'_>) -> Poll<()>;

    /// Extract at a fixed frontier and return the lower bound of retained times.
    fn poll_extract(
        &mut self,
        upper: AntichainRef<'_, Self::Time>,
        cx: &mut Context<'_>,
    ) -> Poll<(Option<Self::Output>, Antichain<Self::Time>)>;
}

/// Creates batches from chunks of sorted, consolidated tuples.
///
/// Chunking input is `Chu`'s business, merging chunks is `M`'s, and sealing the extracted chain
/// into a batch is `S`'s; the batcher's own work is the geometric ladder of chains and the
/// carve-by-frontier.
pub struct MergeBatcher<Chu, M: Merger, S> {
    /// Melds input containers into sorted, consolidated chunks.
    chunker: Chu,
    /// Sorted, consolidated chains, each paired with its cached summed update count.
    ///
    /// The cached count is the chain's *merge weight*: the geometric ladder weighs
    /// chains by updates, not chunk counts, since regrading decouples the two. A
    /// chain is immutable until merged, so the weight is computed once at push.
    ///
    /// Do not push/pop directly but use the corresponding functions ([`Self::chain_push`]/[`Self::chain_pop`]).
    chains: Vec<(usize, Vec<M::Chunk>)>,
    /// Stash of empty chunks, recycled through the merging process.
    stash: Vec<M::Chunk>,
    /// Merges consolidated chunks, and extracts the subset of an update chain that lies in an interval of time.
    merger: M,
    /// The lower-bound frontier of the data, after the last call to extract.
    frontier: Antichain<M::Time>,
    /// Logger for size accounting.
    logger: Option<Logger>,
    /// Timely operator ID.
    operator_id: usize,
    /// Seals each extracted chain into a batch.
    sealer: std::marker::PhantomData<S>,
    inserting: bool,
    extracting_upper: Option<Antichain<M::Time>>,
    merging: Option<(Vec<M::Chunk>, Vec<M::Chunk>, Vec<M::Chunk>)>,
    extracting: Option<(
        Antichain<M::Time>,
        Vec<M::Chunk>,
        Vec<M::Chunk>,
        Vec<M::Chunk>,
    )>,
}

impl<C, Chu, M, S> Batcher<C> for MergeBatcher<Chu, M, S>
where
    M: Merger<Time: Timestamp>,
    Chu: ContainerBuilder<Container = M::Chunk> + for<'a> PushInto<&'a mut C>,
    S: Sealer<M::Chunk>,
{
    type Time = M::Time;
    type Output = S::Output;

    fn poll_insert(&mut self, container: &mut C, cx: &mut Context<'_>) -> Poll<()> {
        assert!(
            self.extracting_upper.is_none(),
            "cannot insert during extraction"
        );
        if !self.inserting {
            self.chunker.push_into(container);
            self.inserting = true;
        }
        ready!(self.poll_ladder(false, cx));
        while let Some(chunk) = self.chunker.extract().map(std::mem::take) {
            if M::len(&chunk) > 0 {
                self.chain_push(vec![chunk]);
            }
            ready!(self.poll_ladder(false, cx));
        }
        self.inserting = false;
        Poll::Ready(())
    }

    fn poll_extract(
        &mut self,
        upper: AntichainRef<'_, M::Time>,
        cx: &mut Context<'_>,
    ) -> Poll<(Option<S::Output>, Antichain<M::Time>)> {
        assert!(!self.inserting, "finish insertion before extracting");
        let saved_upper = self
            .extracting_upper
            .get_or_insert_with(|| upper.to_owned());
        assert_eq!(
            saved_upper.borrow(),
            upper,
            "extraction frontier changed while pending"
        );
        if self.extracting.is_none() {
            ready!(self.poll_ladder(false, cx));
            while let Some(chunk) = self.chunker.finish().map(std::mem::take) {
                if M::len(&chunk) > 0 {
                    self.chain_push(vec![chunk]);
                }
                ready!(self.poll_ladder(false, cx));
            }
            ready!(self.poll_ladder(true, cx));
            let merged = self.chain_pop().unwrap_or_default();
            self.frontier.clear();
            self.extracting = Some((upper.to_owned(), merged, Vec::new(), Vec::new()));
        }
        let (saved, merged, readied, kept) = self.extracting.as_mut().unwrap();
        assert_eq!(
            saved.borrow(),
            upper,
            "extraction frontier changed while pending"
        );
        ready!(self.merger.poll_extract(
            merged,
            saved.borrow(),
            &mut self.frontier,
            readied,
            kept,
            &mut self.stash,
            cx
        ));
        let (_, _, mut ready_chain, retained_chain) = self.extracting.take().unwrap();
        if !retained_chain.is_empty() {
            self.chain_push(retained_chain);
        }
        self.stash.clear();
        self.extracting_upper = None;
        Poll::Ready((S::seal(&mut ready_chain), self.frontier.clone()))
    }
}

impl<Chu: Default, M: Merger, S> MergeBatcher<Chu, M, S> {
    /// Allocates a new empty batcher.
    ///
    /// The logger and operator identifier are used to report the batcher's memory footprint,
    /// attributed to the operator that owns it.
    pub fn new(logger: Option<Logger>, operator_id: usize) -> Self {
        Self {
            logger,
            operator_id,
            merger: M::default(),
            chunker: Chu::default(),
            chains: Vec::new(),
            stash: Vec::new(),
            frontier: Antichain::new(),
            sealer: std::marker::PhantomData,
            inserting: false,
            extracting_upper: None,
            merging: None,
            extracting: None,
        }
    }
}

impl<Chu, M: Merger, S> MergeBatcher<Chu, M, S> {
    fn poll_ladder(&mut self, all: bool, cx: &mut Context<'_>) -> Poll<()> {
        loop {
            if self.merging.is_none() {
                let n = self.chains.len();
                if n < 2 || (!all && self.chains[n - 1].0 < self.chains[n - 2].0 / 2) {
                    return Poll::Ready(());
                }
                let a = self.chain_pop().unwrap();
                let b = self.chain_pop().unwrap();
                self.merging = Some((a, b, Vec::new()));
            }
            let (a, b, output) = self.merging.as_mut().unwrap();
            ready!(self.merger.poll_merge(a, b, output, &mut self.stash, cx));
            let (_, _, merged) = self.merging.take().unwrap();
            self.chain_push(merged);
        }
    }

    /// Pop a chain and account size changes.
    #[inline]
    fn chain_pop(&mut self) -> Option<Vec<M::Chunk>> {
        let (_weight, chain) = self.chains.pop()?;
        self.account(chain.iter().map(Self::record), -1);
        Some(chain)
    }

    /// Push a chain and account size changes.
    ///
    /// Caches the chain's summed update count alongside it for the ladder.
    #[inline]
    fn chain_push(&mut self, chain: Vec<M::Chunk>) {
        let weight = chain.iter().map(M::len).sum();
        self.account(chain.iter().map(Self::record), 1);
        self.chains.push((weight, chain));
    }

    /// The `(records, size, capacity, allocations)` logger tuple for one chunk,
    /// assembled from the two focused `Merger` methods.
    #[inline]
    fn record(chunk: &M::Chunk) -> (usize, usize, usize, usize) {
        let (size, capacity, allocations) = M::allocation(chunk);
        (M::len(chunk), size, capacity, allocations)
    }

    /// Account size changes. Only performs work if a logger exists.
    ///
    /// Calculate the size based on the iterator passed along, with each attribute
    /// multiplied by `diff`. Usually, one wants to pass 1 or -1 as the diff.
    #[inline]
    fn account<I: IntoIterator<Item = (usize, usize, usize, usize)>>(&self, items: I, diff: isize) {
        if let Some(logger) = &self.logger {
            let (mut records, mut size, mut capacity, mut allocations) =
                (0isize, 0isize, 0isize, 0isize);
            for (records_, size_, capacity_, allocations_) in items {
                records = records.saturating_add_unsigned(records_);
                size = size.saturating_add_unsigned(size_);
                capacity = capacity.saturating_add_unsigned(capacity_);
                allocations = allocations.saturating_add_unsigned(allocations_);
            }
            logger.log(BatcherEvent {
                operator: self.operator_id,
                records_diff: records * diff,
                size_diff: size * diff,
                capacity_diff: capacity * diff,
                allocations_diff: allocations * diff,
            })
        }
    }
}

impl<Chu, M: Merger, S> Drop for MergeBatcher<Chu, M, S> {
    fn drop(&mut self) {
        // Cleanup chain to retract accounting information.
        while self.chain_pop().is_some() {}
    }
}

/// A trait to describe interesting moments in a merge batcher.
///
/// A pending call may consume input or publish partial output. Resume the same
/// operation without replacing its queues or frontier. Register the current waker
/// before returning `Pending`. Dropping the merger abandons retained work.
pub trait Merger: Default {
    /// The internal representation of chunks of data.
    type Chunk: Default;
    /// The type of time in frontiers to extract updates.
    type Time;
    /// Poll a chain merge, consuming input allocations at most once.
    fn poll_merge(
        &mut self,
        a: &mut Vec<Self::Chunk>,
        b: &mut Vec<Self::Chunk>,
        output: &mut Vec<Self::Chunk>,
        stash: &mut Vec<Self::Chunk>,
        cx: &mut Context<'_>,
    ) -> Poll<()>;

    /// Extract at a fixed frontier, preserving input and output state across suspension.
    #[allow(clippy::too_many_arguments)]
    fn poll_extract(
        &mut self,
        input: &mut Vec<Self::Chunk>,
        upper: AntichainRef<Self::Time>,
        frontier: &mut Antichain<Self::Time>,
        readied: &mut Vec<Self::Chunk>,
        kept: &mut Vec<Self::Chunk>,
        stash: &mut Vec<Self::Chunk>,
        cx: &mut Context<'_>,
    ) -> Poll<()>;

    /// The number of updates in a chunk.
    ///
    /// Drives the geometric ladder (chains are weighed by summed updates, not chunk
    /// counts, since regrading decouples the two) and the `records` field of the
    /// size logger.
    fn len(chunk: &Self::Chunk) -> usize;

    /// Backing-allocation figures for a chunk: `(size, capacity, allocations)`, for
    /// the size logger's memory telemetry.
    ///
    /// Defaults to zero — most chunk types do not track this. Override to report
    /// real figures (e.g. Materialize's memory accounting).
    fn allocation(_chunk: &Self::Chunk) -> (usize, usize, usize) {
        (0, 0, 0)
    }
}
