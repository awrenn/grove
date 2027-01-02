//! Per immutable Agent UID. Clocks, authenticated identities, linearizable
//! Lease snapshots and successful runtime observations are adapter inputs.
#[cfg(verus_keep_ghost)]
use verus_temporal_logic::{action::*, defs::*, rules::*};
use vstd::prelude::*;

verus! {
// The adapter supplies observations for one Agent UID and one archive attempt.
// Only completion persisted by a prior reconciliation can authorize release.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HomeAction { Block, Retain, Release }

pub fn retired_home(retired: bool, protected: bool, verified: bool, same_destination: bool,
                    dedicated: bool, owned: bool) -> (action: HomeAction)
    ensures
        action != HomeAction::Block ==> retired && !protected && verified && same_destination,
        action == HomeAction::Release ==> dedicated && owned,
        action == HomeAction::Retain ==> !dedicated,
        retired && !protected && verified && same_destination && dedicated && owned
            ==> action == HomeAction::Release,
{
    if !retired || protected || !verified || !same_destination {
        HomeAction::Block
    } else if !dedicated {
        HomeAction::Retain
    } else if owned {
        HomeAction::Release
    } else {
        HomeAction::Block
    }
}

pub open spec fn demand(live: bool, warm: bool, queued: bool) -> bool {
    live || (warm && !queued)
}

pub fn demanded(last: i64, until: i64, now: i64, queued: bool) -> (b: bool)
    ensures b == demand(last > now, until > now, queued)
{
    last > now || (until > now && !queued)
}

// The adapter closes the socket before its commitment can expire. The
// margin includes clock skew, scheduling delay and a bounded close attempt.
pub fn can_forward(now: i64, deadline: i64) -> (b: bool)
    ensures b == (now as int + 10 < deadline as int)
{
    now as i128 + 10 < deadline as i128
}

pub fn route_ok(requested: u128, authorized: u128, grant: u128, owner: u128,
                ready: bool, valid: bool) -> (b: bool)
    ensures b == (requested == authorized && grant == owner && ready && valid)
{
    requested == authorized && grant == owner && ready && valid
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum Slot { Sleeping, Starting, Serving, Draining }
use Slot::*;
pub open spec fn advance(slot: Slot, wanted: bool) -> Slot {
    match slot {
        Sleeping if wanted => Starting,
        Starting if wanted => Serving,
        Starting => Draining,
        Serving if !wanted => Draining,
        Draining => Sleeping,
        _ => slot,
    }
}
pub fn reconcile(slot: Slot, wanted: bool) -> (r: Slot)
    ensures r == advance(slot,wanted)
{
    match slot {
        Sleeping if wanted => Starting,
        Starting if wanted => Serving,
        Starting => Draining,
        Serving if !wanted => Draining,
        Draining => Sleeping,
        _ => slot,
    }
}

// A single field represents the admission slot already serialized by Grove.
// A fresh incarnation is never assigned to an old connection identifier.
pub ghost struct Joint {
    pub slot: Slot,
    pub epoch: nat,
    pub rev: nat,
    pub holders: Set<nat>,
    pub bound: Map<nat,nat>,
    pub warm: bool,
    pub queued: bool,
}
pub ghost enum Input {
    Acquire(nat,nat,bool), Renew(nat,nat), ReleaseOrExpire(nat,nat),
    Cool(nat), Queue(bool), Attach(nat,nat,bool), Reconcile, Crash,
}
#[cfg(verus_keep_ghost)]
use Input::*;
pub open spec fn wanted(s: Joint) -> bool {
    demand(!s.holders.is_empty(),s.warm,s.queued)
}
pub open spec fn transition(s: Joint,i: Input) -> Joint {
    match i {
        Acquire(id,v,true) if v == s.rev && !s.bound.contains_key(id) =>
            Joint { holders:s.holders.insert(id), rev:s.rev+1, ..s },
        Renew(id,v) if v == s.rev && s.holders.contains(id) =>
            Joint { rev:s.rev+1, ..s },
        ReleaseOrExpire(id,v) if v == s.rev && s.holders.contains(id) =>
            Joint { holders:s.holders.remove(id), warm:true, rev:s.rev+1, ..s },
        Cool(v) if v == s.rev => Joint { warm:false, rev:s.rev+1, ..s },
        Queue(q) => Joint {queued:q,..s},
        Attach(id,run,true) if s.slot == Serving && s.epoch == run
            && s.holders.contains(id) && !s.bound.contains_key(id) =>
            Joint { bound:s.bound.insert(id,run), ..s },
        Reconcile => Joint {slot:advance(s.slot,wanted(s)),
            epoch:if s.slot == Sleeping && wanted(s) {s.epoch+1} else {s.epoch}, ..s},
        // Gateway crash leaves demand until expiry. Operator crash preserves
        // both durable resources. Stale CAS attempts stutter.
        _ => s,
    }
}
pub open spec fn next(s: Joint,t: Joint) -> bool {
    exists |i:Input| #[trigger] transition(s,i) == t
}
pub open spec fn pinned(s: Joint,id:nat) -> bool {
    s.bound.contains_key(id) && s.holders.contains(id) ==>
        s.slot == Serving && s.bound[id] == s.epoch
}
pub proof fn safety(spec:TempPred<Joint>,id:nat)
    requires spec.entails(lift_state(|s:Joint| s.slot == Sleeping && s.bound == Map::empty())),
        spec.entails(always(lift_action(|s,t| next(s,t))))
    ensures spec.entails(always(lift_state(|s| pinned(s,id))))
{
    let init = |s:Joint| s.slot == Sleeping && s.bound == Map::empty();
    assert forall |s:Joint,t:Joint| pinned(s,id) && #[trigger] next(s,t)
        implies pinned(t,id) by {
        let i = choose |i:Input| #[trigger] transition(s,i) == t;
        if s.holders.contains(id) { assert(!s.holders.is_empty()); }
        match i { Acquire(k,_,_) | Attach(k,_,_) => { if k == id {} }, _ => {} }
    }
    init_invariant(spec,init,|s,t|next(s,t),|s|pinned(s,id));
}

pub proof fn no_rebind(s:Joint,i:Input,id:nat)
    ensures s.bound.contains_key(id) ==> transition(s,i).bound.contains_key(id)
        && transition(s,i).bound[id] == s.bound[id],
        !s.holders.is_empty() && s.slot == Serving ==> transition(s,i).slot == Serving,
        transition(s,i).epoch > s.epoch ==> s.slot == Sleeping && transition(s,i).slot == Starting
{
    match i { Attach(k,_,_) => { if k == id {} }, _ => {} }
}

// Releasing or expiring a different connection cannot break the
// surviving replica's pin, even if queued work has arrived.
pub proof fn surviving_holder(s:Joint, id:nat, other:nat, v:nat)
    requires id != other, pinned(s,id), s.holders.contains(id), s.bound.contains_key(id)
    ensures ({
        let t = transition(s,ReleaseOrExpire(other,v));
        let u = transition(t,Reconcile);
        u.holders.contains(id) && u.bound.contains_key(id) && u.bound[id] == s.bound[id]
            && u.slot == Serving && u.epoch == s.epoch
    })
{
    let t = transition(s,ReleaseOrExpire(other,v));
    assert(t.holders.contains(id));
    assert(!t.holders.is_empty());
}

// Lease writes are linearized at the apiserver's resourceVersion CAS.
// Losing a race with expiry cannot resurrect a session via delayed renewal.
pub proof fn stale_write(s: Joint, v:nat, id:nat)
    requires v != s.rev
    ensures transition(s,Acquire(id,v,true)) == s,
        transition(s,Renew(id,v)) == s,
        transition(s,ReleaseOrExpire(id,v)) == s,
        transition(s,Cool(v)) == s
{}
pub proof fn no_resurrection(s:Joint,id:nat)
    requires s.holders.contains(id)
    ensures ({
        let expired = transition(s,ReleaseOrExpire(id,s.rev));
        !expired.holders.contains(id)
        && transition(expired,Renew(id,expired.rev)) == expired
    })
{}

// Clocks are integer seconds. Max operator lead and the time to stop
// forwarding together must fit inside the ten second safety margin.
pub proof fn fence_before_expiry(gateway:int, operator:int, deadline:int, delay:nat)
    requires gateway+10 < deadline, operator + delay <= gateway+10
    ensures operator + delay < deadline
{}

// Relate one admitted incarnation to the run lifecycle. A Done run
// leaves the slot. The next admission creates a fresh Provisioning run.
#[cfg(verus_keep_ghost)]
use crate::lifecycle::{Phase, Event, Effect, step};
pub open spec fn projects(p:Phase) -> Slot {
    match p {
        Phase::Provisioning => Starting,
        Phase::Running => Serving,
        Phase::Cleaning(_) => Draining,
        Phase::Done(_) => Sleeping,
    }
}

// Witness the lifecycle event for each successful reconciliation.
// InfrastructureFailure on Running represents an inconclusive read (stutter).
pub open spec fn witness(p:Phase,d:bool) -> Event {
    match p {
        Phase::Provisioning if d => Event::Claim(true,true),
        Phase::Provisioning => Event::Cancel,
        Phase::Running if !d => Event::ModelSucceeded,
        Phase::Cleaning(_) => Event::Cleaned,
        _ => Event::InfrastructureFailure,
    }
}
pub proof fn run_refinement(s:Joint,p:Phase)
    requires projects(p) == s.slot, s.slot != Sleeping
    ensures ({
        let (q,e) = step(p,witness(p,wanted(s)),true);
        let t = transition(s,Reconcile);
        projects(q) == t.slot && t.epoch == s.epoch
            && (e == Effect::Launch <==> s.slot == Starting && t.slot == Serving)
            && (e == Effect::Cleanup <==> t.slot == Draining)
    })
{
    match p {
        Phase::Provisioning | Phase::Running => { if wanted(s) {} },
        _ => {}
    }
}

pub open spec fn controller() -> Action<Joint,(),()> {
    Action { precondition: |_:(),_:Joint| true,
        transition: |_:(),s:Joint| (transition(s,Reconcile),()) }
}
pub open spec fn stable(s:Joint,t:Joint,d:bool) -> bool {
    next(s,t) && wanted(s) == d && wanted(t) == d
}
// Under stable demand, fair reconciliation includes successful provisioning
// and cleanup. Other replicas may keep interleaving CAS operations.
pub proof fn progress(spec: TempPred<Joint>, d:bool, p:Slot)
    requires spec.entails(always(lift_action(|s,t| stable(s,t,d)))),
        spec.entails(controller().weak_fairness(()))
    ensures spec.entails(lift_state(|s:Joint| s.slot == p)
        .leads_to(lift_state(|s:Joint| s.slot == advance(p,d))))
{
    let pre = |s:Joint| s.slot == p;
    let post = |s:Joint| s.slot == advance(p,d);
    let a = controller();
    let enabled = lift_state(pre).implies(lift_state(a.pre(())));
    assert forall |ex:Execution<Joint>| #[trigger] spec.satisfied_by(ex)
        implies always(enabled).satisfied_by(ex) by {
        assert forall |i:nat| #[trigger] enabled.satisfied_by(ex.suffix(i)) by {}
    }
    assert forall |s:Joint,t:Joint| pre(s) && #[trigger] stable(s,t,d)
        implies pre(t) || post(t) by {
        let i = choose |i:Input| #[trigger] transition(s,i) == t;
    }
    a.wf1((),spec,|s,t|stable(s,t,d),pre,post);
}
pub proof fn convergence(spec:TempPred<Joint>,d:bool,p:Slot)
    requires spec.entails(always(lift_action(|s,t|stable(s,t,d)))),
        spec.entails(controller().weak_fairness(()))
    ensures spec.entails(lift_state(|s:Joint|s.slot == p)
        .leads_to(lift_state(|s:Joint|s.slot == (if d {Serving} else {Sleeping}))))
{
    let q = advance(p,d);
    let r = advance(q,d);
    let at = |x:Slot| lift_state(|s:Joint|s.slot == x);
    progress(spec,d,p);
    progress(spec,d,q);
    progress(spec,d,r);
    leads_to_trans(spec,at(p),at(q),at(r));
    leads_to_trans(spec,at(p),at(r),at(advance(r,d)));
    assert(advance(r,d) == (if d {Serving} else {Sleeping}));
}
}
