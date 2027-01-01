//! The adapter authenticates the workspace and reads both immutable OpenShell
//! IDs. A name alone never authorizes adopting or deleting a tools sandbox.
use vstd::prelude::*;

verus! {
// Starting is an admitted operator run with an assigned physical sandbox.
// Pending covers owners whose identity or admission has not been confirmed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Owner { Pending, Starting, Ready, Retired }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Peer {
    Absent,
    Present { id: u128, owner: u128, current: bool, ready: bool },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action { Wait, Provision, Keep, Delete(u128), Reject }

pub open spec fn complete(uid: u128, state: Owner, peer: Peer) -> bool {
    uid != 0 && state == Owner::Ready && peer is Present &&
    peer->Present_owner == uid && peer->Present_current &&
    peer->Present_ready && peer->Present_id != 0 && peer->Present_id != uid
}

// A key is the actual workload or peer name. Two UUIDs can map to the
// same peer name. Both keys must be free before a paired mutation starts.
#[cfg(verus_keep_ghost)]
pub struct Keys { pub workload: int, pub peer: int }

#[cfg(verus_keep_ghost)]
pub open spec fn available(held: Set<int>, k: Keys) -> bool {
    !held.contains(k.workload) && !held.contains(k.peer)
}
#[cfg(verus_keep_ghost)]
pub open spec fn acquire(held: Set<int>, k: Keys) -> Set<int> {
    held.insert(k.workload).insert(k.peer)
}
#[cfg(verus_keep_ghost)]
pub proof fn exclude_conflicts(held: Set<int>, a: Keys, b: Keys)
    ensures
        available(acquire(held,a), b) <==>
            available(held,b) && a.workload != b.workload && a.peer != b.peer &&
            a.workload != b.peer && a.peer != b.workload,
        !available(acquire(held,a), a),
{}

#[cfg(verus_keep_ghost)]
pub proof fn independent_mutations(held: Set<int>, pairs: Map<int,(Owner,Peer)>,
    a: Keys, b: Keys, after_a: (Owner,Peer), after_b: (Owner,Peer))
    requires available(held,a), available(acquire(held,a),b)
    ensures
        available(acquire(held,b),a),
        acquire(acquire(held,a),b) == acquire(acquire(held,b),a),
        pairs.insert(a.workload,after_a).insert(b.workload,after_b)
            == pairs.insert(b.workload,after_b).insert(a.workload,after_a),
        pairs.insert(a.workload,after_a).insert(b.workload,after_b)[a.workload] == after_a,
{
    exclude_conflicts(held,a,b);
    exclude_conflicts(held,b,a);
    assert(acquire(acquire(held,a),b) =~= acquire(acquire(held,b),a));
    assert(pairs.insert(a.workload,after_a).insert(b.workload,after_b)
            =~= pairs.insert(b.workload,after_b).insert(a.workload,after_a));
}

// For a single physical pair the readiness events are independent. A late
// readiness signal cannot revive a retired owner. Identity replacement is
// handled separately by may_launch and may_remove.
#[cfg(verus_keep_ghost)]
pub enum Signal { AgentReady, ToolsReady, Retire }

#[cfg(verus_keep_ghost)]
pub open spec fn observe(state: (Owner, Peer), signal: Signal) -> (Owner, Peer) {
    match signal {
        Signal::AgentReady if state.0 == Owner::Starting => (Owner::Ready, state.1),
        Signal::ToolsReady => match state.1 {
            Peer::Present { id, owner, current, .. } =>
                (state.0, Peer::Present { id, owner, current, ready: true }),
            Peer::Absent => state,
        },
        Signal::Retire => (Owner::Retired, state.1),
        _ => state,
    }
}

#[cfg(verus_keep_ghost)]
pub proof fn signals_commute(uid: u128, state: (Owner, Peer), a: Signal, b: Signal)
    ensures
        observe(observe(state,a),b) == observe(observe(state,b),a),
        observe(observe(state,a),a) == observe(state,a),
        a == Signal::Retire || b == Signal::Retire ==>
            !complete(uid, observe(observe(state,a),b).0, observe(observe(state,a),b).1),
        state.0 == Owner::Retired ==> observe(state,a).0 == Owner::Retired,
{}

pub fn decide(uid: u128, state: Owner, peer: Peer) -> (a: Action)
    ensures
        a == Action::Provision <==> uid != 0 && (state == Owner::Starting || state == Owner::Ready) && peer == Peer::Absent,
        a == Action::Keep <==> complete(uid, state, peer),
        state == Owner::Starting && peer is Present ==> a == Action::Wait || a == Action::Reject,
        state == Owner::Retired ==> a != Action::Provision && a != Action::Keep,
        a is Delete ==> peer is Present && peer->Present_owner == uid && uid != 0 &&
            peer->Present_id == a->Delete_0 && a->Delete_0 != 0 &&
            (state == Owner::Retired || (state == Owner::Ready && !peer->Present_current)),
        peer is Present && peer->Present_owner != uid ==> a == Action::Reject,
{
    if uid == 0 { return Action::Reject; }
    match peer {
        Peer::Absent => if matches!(state, Owner::Ready | Owner::Starting) { Action::Provision } else { Action::Wait },
        Peer::Present { id, owner, current, ready } => {
            if owner != uid || id == 0 || id == uid { return Action::Reject; }
            match state {
                Owner::Pending | Owner::Starting => Action::Wait,
                Owner::Ready if current => if ready { Action::Keep } else { Action::Wait },
                _ => Action::Delete(id),
            }
        }
    }
}

// Revalidate a launch after asynchronous admission. The same owner may finish
// starting in the meantime. Retirement, identity changes and regressions fail closed.
pub fn may_launch(expected: u128, live: u128, before: Owner, after: Owner, active: bool) -> (ok: bool)
    ensures
        ok <==> active && expected != 0 && expected == live &&
            ((before == Owner::Starting && (after == Owner::Starting || after == Owner::Ready)) ||
             (before == Owner::Ready && after == Owner::Ready)),
        !active || after == Owner::Retired || expected != live ==> !ok,
{
    active && expected != 0 && expected == live &&
        match before {
            Owner::Starting => matches!(after, Owner::Starting | Owner::Ready),
            Owner::Ready => matches!(after, Owner::Ready),
            _ => false,
        }
}

pub fn may_remove(expected: u128, owner: u128, live: u128, live_owner: u128) -> (ok: bool)
    ensures ok <==> expected != 0 && owner != 0 && expected != owner &&
        expected == live && owner == live_owner,
{
    expected != 0 && owner != 0 && expected != owner && expected == live && owner == live_owner
}
}
