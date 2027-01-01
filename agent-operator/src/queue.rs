//! One serialized admission decision. The adapter supplies a consistent snapshot
//! and commits the selected queue mutation before releasing the store lock.
use vstd::prelude::*;

verus! {
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision { Start, Enqueue, Wait, Reject }

pub open spec fn after(depth: u64, queued: bool, d: Decision) -> int {
    match d {
        Decision::Enqueue => depth as int + 1,
        Decision::Start if queued => depth as int - 1,
        _ => depth as int,
    }
}

// A lower limit drains existing work without evicting it. A caller that
// already has a reservation can only start at the head of an idle queue.
pub fn decide(depth: u64, limit: u64, busy: bool, queued: bool, head: bool) -> (d: Decision)
    ensures
        d == Decision::Start <==> !busy && (if queued { head && depth > 0 } else { depth == 0 }),
        d == Decision::Enqueue <==> !queued && (busy || depth > 0) && depth < limit,
        d == Decision::Reject <==> !queued && (busy || depth > 0) && depth >= limit,
        d == Decision::Wait ==> queued,
        after(depth, queued, d) >= 0,
        depth <= limit ==> after(depth, queued, d) <= limit,
        depth > limit ==> after(depth, queued, d) <= depth,
        d == Decision::Reject ==> after(depth, queued, d) == depth,
{
    if queued {
        if !busy && head && depth > 0 { Decision::Start } else { Decision::Wait }
    } else if !busy && depth == 0 {
        Decision::Start
    } else if depth < limit {
        Decision::Enqueue
    } else {
        Decision::Reject
    }
}
}

verus! {
// A parent owns both observed active children and reservations for submissions
// that the watch has not yet observed. The adapter serializes each transition.
pub open spec fn child_room(active: nat, pending: nat) -> bool {
    active + pending < 3
}

pub fn child_available(observed: usize, reserved: usize) -> (ok: bool)
    ensures
        ok <==> child_room(observed as nat, reserved as nat),
        ok ==> observed as int + reserved as int + 1 <= 3,
{
    observed < 3 && reserved < 3 - observed
}

pub enum ChildStep { Reserve, Observe, Finish, Release }

pub proof fn child_bound(active: nat, pending: nat, step: ChildStep)
    requires active + pending <= 3,
    ensures ({
        let (a, p) = match step {
            ChildStep::Reserve if child_room(active, pending) => (active as int, pending + 1),
            ChildStep::Observe if pending > 0 => (active as int + 1, (pending - 1) as nat),
            ChildStep::Finish if active > 0 => (active - 1, pending),
            ChildStep::Release if pending > 0 => (active as int, (pending - 1) as nat),
            _ => (active as int, pending),
        };
        0 <= a && a + p <= 3
    }),
{}
}
