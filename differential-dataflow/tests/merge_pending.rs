use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use differential_dataflow::trace::asynchronous::{Batch, MergeStatus, Merger, RcMerger};
use timely::progress::{frontier::AntichainRef, Antichain};

// This batch and merger deliberately have no synchronous spine implementation.
struct AsyncBatch {
    count: usize,
    resource: Rc<()>,
}

impl Batch for AsyncBatch {
    type Time = u64;
    type Merger = AsyncMerge;

    fn len(&self) -> usize {
        self.count
    }
}

struct AsyncMerge {
    count: usize,
    resource: Rc<()>,
    started: bool,
}

impl Merger<AsyncBatch> for AsyncMerge {
    fn new(left: &AsyncBatch, right: &AsyncBatch, _: AntichainRef<u64>) -> Self {
        Self {
            count: left.count + right.count,
            resource: Rc::clone(&left.resource),
            started: false,
        }
    }

    fn poll_work(
        &mut self,
        _: &AsyncBatch,
        _: &AsyncBatch,
        cx: &mut Context<'_>,
        fuel: &mut isize,
    ) -> Poll<MergeStatus> {
        if self.started {
            return Poll::Ready(MergeStatus::Complete);
        }
        if *fuel <= 0 {
            return Poll::Ready(MergeStatus::InProgress);
        }
        *fuel -= 1;
        self.started = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    fn done(self) -> Option<AsyncBatch> {
        Some(AsyncBatch {
            count: self.count,
            resource: self.resource,
        })
    }
}

#[test]
fn reference_counted_merger_resumes_at_zero_fuel() {
    let resource = Rc::new(());
    let left = Rc::new(AsyncBatch {
        count: 2,
        resource: Rc::clone(&resource),
    });
    let right = Rc::new(AsyncBatch {
        count: 3,
        resource: Rc::clone(&resource),
    });
    let mut merger = RcMerger::new(&left, &right, Antichain::from_elem(0).borrow());
    let mut fuel = 1;
    let mut cx = Context::from_waker(Waker::noop());
    assert!(merger
        .poll_work(&left, &right, &mut cx, &mut fuel)
        .is_pending());
    assert_eq!(fuel, 0);
    assert_eq!(
        merger.poll_work(&left, &right, &mut cx, &mut fuel),
        Poll::Ready(MergeStatus::Complete)
    );
    assert_eq!(fuel, 0);
    assert_eq!(merger.done().unwrap().len(), 5);
}

#[test]
fn dropping_pending_merger_releases_resources_without_consuming_sources() {
    let resource = Rc::new(());
    let left = Rc::new(AsyncBatch {
        count: 2,
        resource: Rc::clone(&resource),
    });
    let right = Rc::new(AsyncBatch {
        count: 3,
        resource: Rc::clone(&resource),
    });
    let before = Rc::strong_count(&resource);
    let mut merger = RcMerger::new(&left, &right, Antichain::from_elem(0).borrow());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(merger
        .poll_work(&left, &right, &mut cx, &mut 1)
        .is_pending());
    assert_eq!(Rc::strong_count(&resource), before + 1);
    drop(merger);
    assert_eq!(Rc::strong_count(&resource), before);
    assert_eq!(left.len(), 2);
    assert_eq!(right.len(), 3);
}
