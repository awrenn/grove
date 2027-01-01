//! One run. Only the trusted adapter can report infrastructure and model events.
#[cfg(verus_keep_ghost)]
use verus_temporal_logic::{action::*, defs::*, rules::*, state_machine::*};
use vstd::prelude::*;

verus! {
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome { Succeeded, Failed, Cancelled, Lost }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase { Provisioning, Running, Cleaning(Outcome), Done(Outcome) }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    InfrastructureFailure,
    Rejected,
    // Authenticated harness claim with observed pod and process readiness.
    Claim(bool, bool),
    ModelSucceeded,
    ModelFailed,
    ConfirmedLoss,
    Cancel,
    Cleaned,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Effect { None, RetryProvision, Launch, Cleanup }

// Pre-admission only. A missed UID is inconclusive during watch recovery.
pub fn reject_missing_agent(deadline: i64, observed: i64, healthy: bool, known: bool) -> (reject: bool)
    ensures reject <==> healthy && !known && observed >= deadline,
{
    healthy && !known && observed >= deadline
}

// Both observations must come from successful inventory reads. Elapsed
// time alone does not constitute a second observation.
pub fn confirmed_absence(first: Option<i64>, observed: i64) -> (confirmed: bool)
    ensures confirmed <==> first is Some && observed as int - first->Some_0 as int >= 60,
{
    match first {
        Some(t) => (observed as i128) - (t as i128) >= 60,
        None => false,
    }
}

use Phase::*;
use Outcome::*;
use Event::*;

// The adapter distinguishes confirmed loss from an inconclusive observation.
pub open spec fn step(p: Phase, e: Event, root: bool) -> (Phase, Effect) {
    match (p, e) {
        (Provisioning, InfrastructureFailure) => (p, Effect::RetryProvision),
        (Provisioning, Rejected) => (Cleaning(Failed), Effect::Cleanup),
        (Provisioning, Claim(true, true)) => (Running, Effect::Launch),
        (Running, ModelSucceeded) => (Cleaning(Succeeded), Effect::Cleanup),
        (Running, ConfirmedLoss) => (Cleaning(Lost), Effect::Cleanup),
        (Running, ModelFailed) => (Cleaning(Failed), Effect::Cleanup),
        (Provisioning, Cancel) if root => (Cleaning(Cancelled), Effect::Cleanup),
        (Running, Cancel) if root => (Cleaning(Cancelled), Effect::Cleanup),
        (Cleaning(outcome), Cleaned) => (Done(outcome), Effect::None),
        (Cleaning(_), InfrastructureFailure) => (p, Effect::Cleanup),
        _ => (p, Effect::None),
    }
}

pub fn decide(p: Phase, e: Event, root: bool) -> (r: (Phase, Effect))
    ensures
        r == step(p, e, root),
        p == Running && e == ConfirmedLoss ==> r == (Cleaning(Lost), Effect::Cleanup),
        p == Cleaning(Lost) && e == Cleaned ==> r == (Done(Lost), Effect::None),
        p == Provisioning && r.0 == Running ==> e == Claim(true,true) && r.1 == Effect::Launch,
        p == Provisioning && e == InfrastructureFailure ==> r == (Provisioning,Effect::RetryProvision),
        p == Running && e == InfrastructureFailure ==> r == (Running,Effect::None),
        p is Done ==> r == (p, Effect::None),
        r.1 == Effect::Launch ==> p == Provisioning && e == Claim(true, true) && r.0 == Running,
        r.1 == Effect::RetryProvision ==> p == Provisioning,
        e == Cancel && !root ==> r == (p, Effect::None),
{
    match e {
        Cancel if root && matches!(p, Provisioning | Running) => (Cleaning(Cancelled), Effect::Cleanup),
        Rejected if matches!(p, Provisioning) => (Cleaning(Failed), Effect::Cleanup),
        Claim(true, true) if matches!(p, Provisioning) => (Running, Effect::Launch),
        ModelSucceeded if matches!(p, Running) => (Cleaning(Succeeded), Effect::Cleanup),
        ConfirmedLoss if matches!(p, Running) => (Cleaning(Lost), Effect::Cleanup),
        ModelFailed if matches!(p, Running) => (Cleaning(Failed), Effect::Cleanup),
        InfrastructureFailure => match p {
            Provisioning => (p, Effect::RetryProvision),
            Cleaning(_) => (p, Effect::Cleanup),
            _ => (p, Effect::None),
        },
        Cleaned => match p {
            Cleaning(outcome) => (Done(outcome), Effect::None),
            _ => (p, Effect::None),
        },
        _ => (p, Effect::None),
    }
}

// The counter is proof history only. The executable stores the phase.
pub ghost struct Trace {
    pub phase: Phase,
    pub launches: nat,
}
pub type Input = (Event, bool);

pub open spec fn machine() -> StateMachine<Trace, Input, Input, Effect, ()> {
    let action = Action {
        precondition: |_: Input, _: Trace| true,
        transition: |i: Input, s: Trace| {
            let (phase, effect) = step(s.phase, i.0, i.1);
            (Trace { phase, launches: s.launches + if effect == Effect::Launch { 1nat } else { 0nat } }, effect)
        },
    };
    StateMachine {
        init: |s: Trace| s.phase == Provisioning && s.launches == 0,
        actions: set![action],
        step_to_action: |_: ()| action,
        action_input: |_: (), input: Input| input,
    }
}

pub open spec fn next(s: Trace, t: Trace) -> bool {
    exists |i: Input| #[trigger] ((machine().step_to_action)(()).forward(i))(s, t)
}

pub open spec fn safe(s: Trace) -> bool {
    s.launches <= 1 && (s.phase == Provisioning ==> s.launches == 0)
        && (s.phase == Running ==> s.launches == 1)
        && (s.phase == Cleaning(Lost) || s.phase == Done(Lost) ==> s.launches == 1)
}

pub proof fn no_replay(behavior: TempPred<Trace>)
    requires
        behavior.entails(lift_state(machine().init)),
        behavior.entails(always(lift_action(|s,t| next(s,t)))),
    ensures behavior.entails(always(lift_state(|s| safe(s)))),
{
    assert forall |s: Trace, t: Trace| safe(s) && #[trigger] next(s, t) implies safe(t) by {
        let i = choose |i: Input| #[trigger] ((machine().step_to_action)(()).forward(i))(s, t);
        let _decision = step(s.phase, i.0, i.1);
    }
    init_invariant(behavior, machine().init, |s,t| next(s,t), |s| safe(s));
}

// Conditional progress only. The environment must eventually report successful
// cleanup while it remains enabled. No fairness assumption forces a model to exit.
pub open spec fn cleanup_action(outcome: Outcome) -> Action<Trace, Input, Effect> {
    Action {
        precondition: |_: Input, s: Trace| s.phase == Cleaning(outcome),
        transition: ((machine().step_to_action)(())).transition,
    }
}

pub proof fn cleanup_progress(behavior: TempPred<Trace>, outcome: Outcome)
    requires
        behavior.entails(always(lift_action(|s,t| next(s,t)))),
        behavior.entails(cleanup_action(outcome).weak_fairness((Cleaned, false))),
    ensures
        behavior.entails(lift_state(|s: Trace| s.phase == Cleaning(outcome))
            .leads_to(lift_state(|s: Trace| s.phase == Done(outcome)))),
{
    let pre = |s: Trace| s.phase == Cleaning(outcome);
    let post = |s: Trace| s.phase == Done(outcome);
    let action = cleanup_action(outcome);
    let enabled = lift_state(pre).implies(lift_state(action.pre((Cleaned, false))));
    assert forall |ex: Execution<Trace>| #[trigger] behavior.satisfied_by(ex)
        implies always(enabled).satisfied_by(ex) by {
        assert forall |i: nat| #[trigger] enabled.satisfied_by(ex.suffix(i)) by {}
    }
    assert forall |s: Trace, t: Trace| pre(s) && #[trigger] next(s, t)
        implies pre(t) || post(t) by {
        let i = choose |i: Input| #[trigger] ((machine().step_to_action)(()).forward(i))(s, t);
    }
    action.wf1((Cleaned, false), behavior, |s,t|next(s,t), pre, post);
}
}
