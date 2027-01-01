//! The adapter supplies the authenticated human and the stored message endpoints.
use vstd::prelude::*;
verus! {
pub fn may_reply(grant: bool, human_source: bool, inbound: bool) -> (ok: bool)
    ensures ok == (grant || (human_source && inbound)),
            !grant && ok ==> human_source && inbound,
{
    grant || (human_source && inbound)
}
}
