//! The MCP dispatcher checks this decision at discovery and again at dispatch.
use vstd::prelude::*;
verus! {
pub fn allowed(inventory: bool, privileged: bool, granted: bool,
               restricted: bool, selected: bool) -> (ok: bool)
    ensures
        ok == (inventory && (!privileged || granted) && (!restricted || selected)),
        !inventory ==> !ok,
        privileged && !granted ==> !ok,
        restricted && !selected ==> !ok,
{
    inventory && (!privileged || granted) && (!restricted || selected)
}

pub fn change(present: bool, append: bool, create: bool, matches: bool,
              remove: bool, chars: u64, limit: u64) -> (ok: bool)
    ensures
        ok ==> chars <= limit,
        ok && remove ==> present && matches && !append && !create,
        ok && present && !append ==> matches && !create,
        ok && !present ==> !remove && (append || create),
{
    if chars > limit { return false; }
    if remove { return present && matches && !append && !create; }
    append || (if present { matches && !create } else { create })
}
}
