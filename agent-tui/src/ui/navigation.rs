//! Stateless navigation decisions shared by the native and browser clients.
//! Callers resolve identities against their visible rows before crossing the ABI.
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// A missing candidate is represented by len. An empty list has no row zero,
/// so callers must use a checked lookup on the result.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(index =>
    ensures
        len > 0 ==> index < len,
        exact < len ==> index == exact,
        exact >= len && same_agent < len ==> index == same_agent,
        exact >= len && same_agent >= len ==> index == 0,
))]
#[cfg_attr(target_arch = "wasm32", unsafe(no_mangle))]
pub extern "C" fn choose_row(len: usize, exact: usize, same_agent: usize) -> usize {
    if exact < len {
        exact
    } else if same_agent < len {
        same_agent
    } else {
        0
    }
}

/// Follow a visible agent across a sleep transition. Otherwise retain the view.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(cave =>
    ensures
        visible ==> cave == sleeping,
        !visible ==> cave == previous,
))]
#[cfg_attr(target_arch = "wasm32", unsafe(no_mangle))]
pub extern "C" fn restore_cave(previous: bool, visible: bool, sleeping: bool) -> bool {
    if visible { sleeping } else { previous }
}
