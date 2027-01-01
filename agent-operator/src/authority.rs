//! Check resolved capability sets, including every literal and expanded profile grant.
use vstd::prelude::*;

verus! {
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cap {
    Extension(u32, bool), MessageSend, DirectoryPublish, DirectoryHistory, Delegate(u8),
    MemoryReadDescendants, MemoryCloneDescendants, ManageAgents, ManageAllAgents,
    ScheduleSelf, ScheduleAgents, ManageAllSchedules,
}
use Cap::*;

// A None request checks for authority to create even a powerless agent.
pub open spec fn covers(grant: Cap, request: Option<Cap>) -> bool {
    match request {
        None => matches!(grant, Delegate(d) if d > 0),
        Some(Delegate(m)) => matches!(grant, Delegate(n) if 0 < m && m < n),
        Some(Extension(_, true) | MessageSend | DirectoryPublish | DirectoryHistory | MemoryReadDescendants | MemoryCloneDescendants) => request == Some(grant),
        Some(Extension(_, false) | ManageAgents | ManageAllAgents |
             ScheduleSelf | ScheduleAgents | ManageAllSchedules) => false,
    }
}

fn permits(grant: Cap, request: Option<Cap>) -> (ok: bool)
    ensures ok == covers(grant, request)
{
    match request {
        None => matches!(grant, Delegate(d) if d > 0),
        Some(Delegate(m)) => matches!(grant, Delegate(n) if 0 < m && m < n),
        Some(Extension(id, true)) => matches!(grant, Extension(g, true) if g == id),
        Some(MemoryReadDescendants) => matches!(grant, MemoryReadDescendants),
        Some(MemoryCloneDescendants) => matches!(grant, MemoryCloneDescendants),
        Some(MessageSend) => matches!(grant, MessageSend),
        Some(DirectoryPublish) => matches!(grant, DirectoryPublish),
        Some(DirectoryHistory) => matches!(grant, DirectoryHistory),
        Some(Extension(_, false) | ManageAgents | ManageAllAgents |
             ScheduleSelf | ScheduleAgents | ManageAllSchedules) => false,
    }
}

pub open spec fn allowed(p: Seq<Cap>, request: Option<Cap>) -> bool {
    exists |j: int| 0 <= j < p.len() && #[trigger] covers(p[j], request)
}

fn has_grant(parent: &[Cap], request: Option<Cap>) -> (ok: bool)
    ensures ok == allowed(parent@, request)
{
    let mut j = 0;
    while j < parent.len()
        invariant
            j <= parent.len(),
            forall |k: int| 0 <= k < j ==> ! #[trigger] covers(parent@[k], request),
        decreases parent.len() - j
    {
        if permits(parent[j], request) {
            assert(covers(parent@[j as int], request));
            return true;
        }
        j += 1;
    }
    false
}

pub fn can_delegate(parent: &[Cap], child: &[Cap]) -> (ok: bool)
    ensures ok == (allowed(parent@, None) &&
        forall |k: int| 0 <= k < child.len() ==> #[trigger] allowed(parent@, Some(child@[k])))
{
    if !has_grant(parent, None) { return false; }
    let mut i = 0;
    while i < child.len()
        invariant
            i <= child.len(),
            forall |k: int| 0 <= k < i ==> #[trigger] allowed(parent@, Some(child@[k])),
        decreases child.len() - i
    {
        if !has_grant(parent, Some(child[i])) {
            assert(!allowed(parent@, Some(child@[i as int])));
            return false;
        }
        i += 1;
    }
    true
}
}
