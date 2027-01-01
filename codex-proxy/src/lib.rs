//! Security decisions used by the Codex Proxy WebSocket adapter. The adapter owns
//! authentication, thread/turn lookup, atomicity and wire encoding.
use vstd::prelude::*;
verus! {
#[derive(Clone,Copy,PartialEq,Eq,Debug)]
pub enum Action { Standard, Start, Steer, Interrupt, Denied }

#[derive(Clone,Copy,PartialEq,Eq,Debug)]
pub enum Decision { Forward, Begin, Continue, Reject }

pub fn decide(authorized: bool, action: Action, active: bool, matching_turn: bool,
              initiator: bool) -> (out: Decision)
    ensures
        out is Begin <==> authorized && action is Start && !active,
        out is Continue <==> authorized && action is Steer && active && matching_turn,
        out is Forward <==> authorized && (action is Standard || (action is Interrupt && active && matching_turn && initiator)),
        !authorized ==> out is Reject,
        action is Denied ==> out is Reject,
        active ==> !(out is Begin),
{
    match action {
        Action::Standard if authorized => Decision::Forward,
        Action::Start if authorized && !active => Decision::Begin,
        Action::Steer if authorized && active && matching_turn => Decision::Continue,
        Action::Interrupt if authorized && active && matching_turn && initiator => Decision::Forward,
        _ => Decision::Reject,
    }
}

// The signing adapter can create a new billing grant only on Begin.
// A steering participant must reuse the initiator's entire opaque grant.
pub fn billing<'a>(decision: Decision, original: &'a str, fresh: &'a str) -> (out: &'a str)
    ensures
        decision is Continue ==> out@ == original@,
        decision is Begin ==> out@ == fresh@,
        !(decision is Begin) && !(decision is Continue) ==> out@.len() == 0,
{
    match decision {
        Decision::Continue => original,
        Decision::Begin => fresh,
        _ => { proof { reveal_strlit(""); } "" },
    }
}
}
