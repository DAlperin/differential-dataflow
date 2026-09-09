//! Pollable batch merging contracts, independent of trace scheduling.
//!
//! A driver owns the work allowance, published inputs, and wakeup integration.
//! A merger owns progress through a single merge. No executor or storage policy
//! is prescribed. Synchronous spines continue to use their existing contracts.

use crate::lattice::Lattice;
use std::rc::Rc;
use std::task::{Context, Poll};
use timely::progress::{frontier::AntichainRef, Timestamp};

/// A batch that supports merging through an external polling driver.
pub trait Batch: Sized {
    /// The timestamp type of the batch's updates.
    type Time: Timestamp + Lattice;
    /// The retained state of one merge.
    type Merger: Merger<Self>;

    /// Number of updates, available without reading paged bodies.
    fn len(&self) -> usize;

    /// Whether the batch contains no updates.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Whether a merge completed or exhausted its current CPU allowance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeStatus {
    /// More work is needed and the driver must supply another allowance.
    InProgress,
    /// All output is ready for extraction.
    Complete,
}

/// A merge that can suspend independently of its CPU work allowance.
///
/// Inputs must remain alive and unchanged until completion. `Pending` may follow
/// partial progress, including consumed fuel, and must register the current waker.
/// Waiting itself consumes no fuel. A driver must preserve the remaining allowance
/// across suspension, and the merger must observe completion even at zero fuel.
/// Dropping a merger abandons its output and releases its retained resources.
pub trait Merger<B: Batch> {
    /// Begin merging consecutive batches at a fixed compaction frontier.
    fn new(left: &B, right: &B, frontier: AntichainRef<B::Time>) -> Self;

    /// Perform admitted work, decrementing `fuel` only for work actually done.
    fn poll_work(
        &mut self,
        left: &B,
        right: &B,
        cx: &mut Context<'_>,
        fuel: &mut isize,
    ) -> Poll<MergeStatus>;

    /// Extract the result after `poll_work` reports `Complete`.
    fn done(self) -> Option<B>;
}

impl<B: Batch> Batch for Rc<B> {
    type Time = B::Time;
    type Merger = RcMerger<B>;

    fn len(&self) -> usize {
        (**self).len()
    }
}

/// Forwards a merge while preserving reference-counted batch ownership.
pub struct RcMerger<B: Batch> {
    inner: B::Merger,
}

impl<B: Batch> Merger<Rc<B>> for RcMerger<B> {
    fn new(left: &Rc<B>, right: &Rc<B>, frontier: AntichainRef<B::Time>) -> Self {
        Self {
            inner: B::Merger::new(left, right, frontier),
        }
    }

    fn poll_work(
        &mut self,
        left: &Rc<B>,
        right: &Rc<B>,
        cx: &mut Context<'_>,
        fuel: &mut isize,
    ) -> Poll<MergeStatus> {
        self.inner.poll_work(left, right, cx, fuel)
    }

    fn done(self) -> Option<Rc<B>> {
        self.inner.done().map(Rc::new)
    }
}
