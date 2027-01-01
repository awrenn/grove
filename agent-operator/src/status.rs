//! Observe one admitted invocation. The adapter supplies validated, durable
//! facts. No observation authorizes launch, cancellation, or replay.
use crate::lifecycle::Outcome;
#[cfg(verus_keep_ghost)]
use verus_temporal_logic::{action::*, defs::*, rules::*, state_machine::*};
use vstd::prelude::*;

verus! {
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode { OnDemand, Persistent }

// A sandbox can outlive its canonical main process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Instance {
    pub sandbox: u128,
    pub process: u128,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invocation {
    pub agent: u128,
    pub run: u128,
    pub instance: Instance,
    pub mode: Mode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Runtime {
    Unobserved,
    Ready(Instance),
    Exited(Instance, i32),
    // Definitive loss of the instance, e.g. replacement. A transient
    // failure to query the gateway is Unobserved.
    Lost(Instance),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub agent: u128,
    pub run: u128,
    pub instance: Instance,
    pub outcome: Outcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    InFlight,
    Unknown,
    Finished(Outcome),
}

pub open spec fn matches_receipt(inv: Invocation, receipt: Receipt) -> bool {
    receipt.agent == inv.agent && receipt.run == inv.run && receipt.instance == inv.instance
}

pub open spec fn project(inv: Invocation, prior: Progress, runtime: Runtime,
                         receipt: Option<Receipt>) -> Progress {
    if prior is Finished {
        prior
    } else if inv.mode == Mode::Persistent && receipt is Some
            && matches_receipt(inv, receipt->Some_0) {
        Progress::Finished(receipt->Some_0.outcome)
    } else {
        match runtime {
            Runtime::Exited(i, code) if i == inv.instance => {
                if inv.mode == Mode::OnDemand {
                    Progress::Finished(if code == 0 { Outcome::Succeeded } else { Outcome::Failed })
                } else {
                    Progress::Unknown
                }
            },
            Runtime::Lost(i) if i == inv.instance => Progress::Unknown,
            _ => prior,
        }
    }
}

fn same(a: Instance, b: Instance) -> (eq: bool)
    ensures eq <==> a == b,
{
    a.sandbox == b.sandbox && a.process == b.process
}

pub fn observe(inv: Invocation, prior: Progress, runtime: Runtime,
               receipt: Option<Receipt>) -> (next: Progress)
    ensures
        next == project(inv, prior, runtime, receipt),
        prior is Finished ==> next == prior,
        prior is Unknown ==> !(next is InFlight),
        !(prior is Finished) && next is Finished && inv.mode == Mode::Persistent
            ==> receipt is Some && matches_receipt(inv, receipt->Some_0)
                && next == Progress::Finished(receipt->Some_0.outcome),
        !(prior is Finished) && next == Progress::Finished(Outcome::Succeeded)
            && inv.mode == Mode::OnDemand ==> runtime == Runtime::Exited(inv.instance, 0),
{
    if matches!(prior, Progress::Finished(_)) {
        return prior;
    }
    if let (Mode::Persistent, Some(r)) = (inv.mode, receipt) {
        if r.agent == inv.agent && r.run == inv.run && same(r.instance, inv.instance) {
            return Progress::Finished(r.outcome);
        }
    }
    match runtime {
        Runtime::Exited(i, code) if same(i, inv.instance) => match inv.mode {
            Mode::Persistent => Progress::Unknown,
            Mode::OnDemand => Progress::Finished(if code == 0 {
                Outcome::Succeeded
            } else {
                Outcome::Failed
            }),
        },
        Runtime::Lost(i) if same(i, inv.instance) => Progress::Unknown,
        _ => prior,
    }
}

// Anvil trace for a single persistent invocation. The first matching receipt
// fixes the outcome across arbitrary runtime churn and conflicting observations.
pub ghost struct Trace {
    pub invocation: Invocation,
    pub progress: Progress,
    pub first: Option<Outcome>,
}
pub type Input = (Runtime, Option<Receipt>);

pub open spec fn machine() -> StateMachine<Trace, Input, Input, (), ()> {
    let action = Action {
        precondition: |_: Input, _: Trace| true,
        transition: |i: Input, s: Trace| {
            let first = match (s.first, i.1) {
                (None, Some(r)) if matches_receipt(s.invocation, r) => Some(r.outcome),
                _ => s.first,
            };
            (Trace {
                invocation: s.invocation,
                progress: project(s.invocation, s.progress, i.0, i.1),
                first,
            }, ())
        },
    };
    StateMachine {
        init: |s: Trace| s.invocation.mode == Mode::Persistent &&
            s.progress == Progress::InFlight && s.first == None,
        actions: set![action],
        step_to_action: |_: ()| action,
        action_input: |_: (), i: Input| i,
    }
}

pub open spec fn next(s: Trace, t: Trace) -> bool {
    exists |i: Input| #[trigger] ((machine().step_to_action)(()).forward(i))(s, t)
}

pub open spec fn consistent(s: Trace) -> bool {
    s.invocation.mode == Mode::Persistent && match s.first {
        None => !(s.progress is Finished),
        Some(outcome) => s.progress == Progress::Finished(outcome),
    }
}

pub proof fn receipt_history(behavior: TempPred<Trace>)
    requires
        behavior.entails(lift_state(machine().init)),
        behavior.entails(always(lift_action(|s,t| next(s,t)))),
    ensures behavior.entails(always(lift_state(|s| consistent(s)))),
{
    assert forall |s: Trace, t: Trace| consistent(s) && #[trigger] next(s,t) implies consistent(t) by {
        let i = choose |i: Input| #[trigger] ((machine().step_to_action)(()).forward(i))(s,t);
        let _result = project(s.invocation, s.progress, i.0, i.1);
    }
    init_invariant(behavior, machine().init, |s,t| next(s,t), |s| consistent(s));
}
}
