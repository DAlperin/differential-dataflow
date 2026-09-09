use std::collections::VecDeque;
use std::task::{Context, Poll, Waker};

use differential_dataflow::batcher::asynchronous::Merger as ChainMerger;
use differential_dataflow::trace::asynchronous::{MergeStatus, Merger};
use differential_dataflow::trace::chunk::asynchronous::ChunkBatchMerger;
use differential_dataflow::trace::chunk::asynchronous::{AsyncChunk, ChunkMerger};
use differential_dataflow::trace::chunk::ChunkBatch;
use differential_dataflow::trace::chunk::{vec::VecChunk, Chunk};
use timely::container::PushInto;
use timely::progress::{frontier::AntichainRef, Antichain};

type Inner = VecChunk<u64, (), u64, i64>;

#[derive(Clone, Default)]
struct Delayed(Inner);

#[derive(Default)]
struct Pending {
    operation: Option<&'static str>,
}

impl Pending {
    // Complete the primitive's mutation before suspending. Its input may now be
    // empty, but the driver must still poll the same primitive to completion.
    fn poll(&mut self, operation: &'static str, cx: &Context<'_>, work: impl FnOnce()) -> Poll<()> {
        if let Some(saved) = self.operation.take() {
            assert_eq!(saved, operation, "resumed a different primitive");
            Poll::Ready(())
        } else {
            work();
            self.operation = Some(operation);
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

fn raw(queue: &mut VecDeque<Delayed>) -> VecDeque<Inner> {
    queue.drain(..).map(|c| c.0).collect()
}

fn restore(queue: &mut VecDeque<Delayed>, chunks: VecDeque<Inner>) {
    queue.extend(chunks.into_iter().map(Delayed));
}

impl Chunk for Delayed {
    type Time = u64;
    const TARGET: usize = Inner::TARGET;
    fn len(&self) -> usize {
        self.0.len()
    }

    fn merge(a: &mut VecDeque<Self>, b: &mut VecDeque<Self>, out: &mut VecDeque<Self>) {
        let (mut aa, mut bb, mut result) = (raw(a), raw(b), VecDeque::new());
        Inner::merge(&mut aa, &mut bb, &mut result);
        restore(a, aa);
        restore(b, bb);
        restore(out, result);
    }

    fn advance(
        input: &mut VecDeque<Self>,
        frontier: AntichainRef<u64>,
        done: bool,
        out: &mut VecDeque<Self>,
    ) {
        let (mut aa, mut result) = (raw(input), VecDeque::new());
        Inner::advance(&mut aa, frontier, done, &mut result);
        restore(input, aa);
        restore(out, result);
    }

    fn extract(
        input: &mut VecDeque<Self>,
        frontier: AntichainRef<u64>,
        residual: &mut Antichain<u64>,
        keep: &mut VecDeque<Self>,
        ship: &mut VecDeque<Self>,
    ) {
        let (mut aa, mut kept, mut shipped) = (raw(input), VecDeque::new(), VecDeque::new());
        Inner::extract(&mut aa, frontier, residual, &mut kept, &mut shipped);
        restore(input, aa);
        restore(keep, kept);
        restore(ship, shipped);
    }

    fn settle(input: &mut VecDeque<Self>, done: bool, out: &mut VecDeque<Self>) {
        let (mut aa, mut result) = (raw(input), VecDeque::new());
        Inner::settle(&mut aa, done, &mut result);
        restore(input, aa);
        restore(out, result);
    }
}

impl AsyncChunk for Delayed {
    type Pending = Pending;

    fn poll_merge(
        state: &mut Pending,
        cx: &mut Context<'_>,
        a: &mut VecDeque<Self>,
        b: &mut VecDeque<Self>,
        out: &mut VecDeque<Self>,
    ) -> Poll<()> {
        state.poll("merge", cx, || Self::merge(a, b, out))
    }

    fn poll_advance(
        state: &mut Pending,
        cx: &mut Context<'_>,
        input: &mut VecDeque<Self>,
        frontier: AntichainRef<u64>,
        done: bool,
        out: &mut VecDeque<Self>,
    ) -> Poll<()> {
        state.poll("advance", cx, || Self::advance(input, frontier, done, out))
    }

    fn poll_extract(
        state: &mut Pending,
        cx: &mut Context<'_>,
        input: &mut VecDeque<Self>,
        frontier: AntichainRef<u64>,
        residual: &mut Antichain<u64>,
        keep: &mut VecDeque<Self>,
        ship: &mut VecDeque<Self>,
    ) -> Poll<()> {
        state.poll("extract", cx, || {
            Self::extract(input, frontier, residual, keep, ship)
        })
    }

    fn poll_settle(
        state: &mut Pending,
        cx: &mut Context<'_>,
        input: &mut VecDeque<Self>,
        done: bool,
        out: &mut VecDeque<Self>,
    ) -> Poll<()> {
        state.poll("settle", cx, || Self::settle(input, done, out))
    }
}

fn chunk(rows: &[(u64, u64, i64)]) -> Delayed {
    let mut chunk = Inner::default();
    for &(key, time, diff) in rows {
        chunk.push_into(((key, ()), time, diff));
    }
    Delayed(chunk)
}

fn rows(chunks: &[Delayed]) -> Vec<((u64, ()), u64, i64)> {
    chunks
        .iter()
        .flat_map(|c| c.0.as_slice().iter().copied())
        .collect()
}

fn finish(mut poll: impl FnMut(&mut Context<'_>) -> Poll<()>) {
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..1000 {
        if poll(&mut cx).is_ready() {
            return;
        }
    }
    panic!("chunk operation did not complete");
}

#[test]
fn chain_merge_and_extraction_resume_before_reusing_state() {
    let mut a = vec![chunk(&[(0, 0, 1), (1, 3, 1)])];
    let mut b = vec![chunk(&[(0, 0, -1), (2, 1, 1)])];
    let mut merger = ChunkMerger::<Delayed>::default();
    let (mut merged, mut stash) = (Vec::new(), Vec::new());
    finish(|cx| merger.poll_merge(&mut a, &mut b, &mut merged, &mut stash, cx));
    assert_eq!(rows(&merged), vec![((1, ()), 3, 1), ((2, ()), 1, 1)]);
    let (mut ship, mut kept, mut frontier) = (Vec::new(), Vec::new(), Antichain::new());
    finish(|cx| {
        merger.poll_extract(
            &mut merged,
            Antichain::from_elem(2).borrow(),
            &mut frontier,
            &mut ship,
            &mut kept,
            &mut stash,
            cx,
        )
    });
    assert_eq!(rows(&ship), vec![((2, ()), 1, 1)]);
    assert_eq!(rows(&kept), vec![((1, ()), 3, 1)]);
    assert_eq!(frontier, Antichain::from_elem(3));
}

#[derive(Default)]
struct Chunker<const FINISH_ONLY: bool> {
    queued: VecDeque<Delayed>,
    ready: Delayed,
}

impl<const FINISH_ONLY: bool> timely::container::ContainerBuilder for Chunker<FINISH_ONLY> {
    type Container = Delayed;

    fn extract(&mut self) -> Option<&mut Delayed> {
        if FINISH_ONLY {
            None
        } else {
            self.finish()
        }
    }

    fn finish(&mut self) -> Option<&mut Delayed> {
        self.ready = self.queued.pop_front()?;
        Some(&mut self.ready)
    }
}

impl<const FINISH_ONLY: bool> PushInto<&mut Vec<Delayed>> for Chunker<FINISH_ONLY> {
    fn push_into(&mut self, input: &mut Vec<Delayed>) {
        self.queued.extend(input.drain(..));
    }
}

type Batcher<const FINISH_ONLY: bool> =
    differential_dataflow::trace::chunk::asynchronous::ChunkBatcher<Chunker<FINISH_ONLY>, Delayed>;

#[test]
fn batcher_resumes_insertion_and_reports_consolidated_retained_frontier() {
    use differential_dataflow::batcher::asynchronous::Batcher as _;
    let mut batcher = Batcher::<false>::new(None, 0);
    let mut input = vec![
        chunk(&[(1, 1, 1), (2, 5, 1)]),
        chunk(&[(2, 5, -1), (3, 7, 1)]),
    ];
    finish(|cx| batcher.poll_insert(&mut input, cx));
    assert!(input.is_empty());
    let mut result = None;
    finish(|cx| {
        batcher
            .poll_extract(Antichain::from_elem(3).borrow(), cx)
            .map(|value| result = Some(value))
    });
    let (batch, frontier) = result.take().unwrap();
    assert_eq!(rows(&batch.unwrap().chunks), vec![((1, ()), 1, 1)]);
    assert_eq!(frontier, Antichain::from_elem(7));
    finish(|cx| {
        batcher
            .poll_extract(Antichain::new().borrow(), cx)
            .map(|value| result = Some(value))
    });
    let (remaining_batch, remaining_frontier) = result.take().unwrap();
    assert_eq!(
        rows(&remaining_batch.unwrap().chunks),
        vec![((3, ()), 7, 1)]
    );
    assert!(remaining_frontier.is_empty());
}

#[test]
#[should_panic(expected = "extraction frontier changed while pending")]
fn extraction_frontier_is_fixed_while_flushing_the_chunker() {
    use differential_dataflow::batcher::asynchronous::Batcher as _;
    let mut batcher = Batcher::<true>::new(None, 0);
    let mut input = vec![chunk(&[(1, 1, 1)]), chunk(&[(2, 2, 1)])];
    let mut cx = Context::from_waker(Waker::noop());
    assert!(batcher.poll_insert(&mut input, &mut cx).is_ready());
    assert!(batcher
        .poll_extract(Antichain::from_elem(3).borrow(), &mut cx)
        .is_pending());
    let _ = batcher.poll_extract(Antichain::from_elem(4).borrow(), &mut cx);
}

#[test]
#[should_panic(expected = "cannot insert during extraction")]
fn insertion_cannot_interrupt_a_pending_chunker_flush() {
    use differential_dataflow::batcher::asynchronous::Batcher as _;
    let mut batcher = Batcher::<true>::new(None, 0);
    let mut input = vec![chunk(&[(1, 1, 1)]), chunk(&[(2, 2, 1)])];
    let mut cx = Context::from_waker(Waker::noop());
    assert!(batcher.poll_insert(&mut input, &mut cx).is_ready());
    assert!(batcher
        .poll_extract(Antichain::from_elem(3).borrow(), &mut cx)
        .is_pending());
    let _ = batcher.poll_insert(&mut input, &mut cx);
}

#[test]
fn batch_merge_resumes_each_phase_after_consuming_input() {
    let a = ChunkBatch {
        chunks: vec![chunk(&[(0, 0, 1), (1, 0, 2)]), chunk(&[(2, 0, 1)])],
    };
    let b = ChunkBatch {
        chunks: vec![chunk(&[(0, 1, -1), (1, 1, 3)]), chunk(&[(3, 1, 1)])],
    };
    let mut merge = ChunkBatchMerger::new(&a, &b, Antichain::from_elem(2).borrow());
    let mut fuel = 1;
    let mut yields = 0;
    finish(|cx| match merge.poll_work(&a, &b, cx, &mut fuel) {
        Poll::Pending => {
            yields += 1;
            Poll::Pending
        }
        Poll::Ready(MergeStatus::InProgress) => {
            assert!(fuel <= 0);
            fuel = 1;
            Poll::Pending
        }
        Poll::Ready(MergeStatus::Complete) => Poll::Ready(()),
    });
    assert!(yields >= 3);
    assert_eq!(
        rows(&merge.done().unwrap().chunks),
        vec![((1, ()), 2, 5), ((2, ()), 2, 1), ((3, ()), 2, 1)]
    );
}

#[test]
fn batch_merge_does_not_begin_io_without_fuel() {
    let a = ChunkBatch::new(vec![chunk(&[(0, 0, 1)])]);
    let b = ChunkBatch::new(vec![chunk(&[(0, 1, -1)])]);
    let mut merger = ChunkBatchMerger::new(&a, &b, Antichain::from_elem(2).borrow());
    let mut cx = Context::from_waker(Waker::noop());
    let mut fuel = 0;
    assert_eq!(
        merger.poll_work(&a, &b, &mut cx, &mut fuel),
        Poll::Ready(MergeStatus::InProgress)
    );
    fuel = 1;
    assert!(merger.poll_work(&a, &b, &mut cx, &mut fuel).is_pending());
    assert_eq!(fuel, 1, "waiting for a primitive consumed fuel");
    finish(
        |context| match merger.poll_work(&a, &b, context, &mut fuel) {
            Poll::Ready(MergeStatus::Complete) => Poll::Ready(()),
            Poll::Ready(MergeStatus::InProgress) => {
                fuel = 1;
                Poll::Pending
            }
            Poll::Pending => Poll::Pending,
        },
    );
    assert!(merger.done().is_none());
}

#[test]
#[should_panic(expected = "batch merge is not complete")]
fn pending_merge_cannot_publish_partial_output() {
    let a = ChunkBatch::new(vec![chunk(&[(0, 0, 1)])]);
    let b = ChunkBatch::new(vec![chunk(&[(0, 1, -1)])]);
    let mut merger = ChunkBatchMerger::new(&a, &b, Antichain::from_elem(2).borrow());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(merger.poll_work(&a, &b, &mut cx, &mut 1).is_pending());
    let _ = merger.done();
}
