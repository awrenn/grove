//! Trusted adapters authenticate the response and parse UUIDs before this check.
use vstd::prelude::*;

verus! {
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Member { Agent, Tools }

#[derive(Clone, Copy)]
pub struct Assignment {
    pub agent: u128,
    pub run: u128,
    pub attempt: u128,
    pub member: Member,
}

pub fn permits(expected: Assignment, issued: Assignment) -> (ok: bool)
    ensures ok <==> expected.agent != 0 && expected.run != 0 && expected.attempt != 0
        && expected.agent == issued.agent
        && expected.run == issued.run && expected.attempt == issued.attempt
        && expected.member == issued.member,
{
    expected.agent != 0 && expected.run != 0 && expected.attempt != 0
        && expected.agent == issued.agent && expected.run == issued.run && expected.attempt == issued.attempt
        && matches!((expected.member, issued.member),
            (Member::Agent, Member::Agent) | (Member::Tools, Member::Tools))
}

/// Facts supplied by the trusted Linux adapter after OpenShell applies its
/// mandatory filesystem policy. No syscall success is inferred from an ID.
pub struct Process {
    pub uid: u32,
    pub gid: u32,
    pub no_new_privs: bool,
    pub descriptors_sealed: bool,
}

pub fn admit(expected: Assignment, issued: Assignment, uid: u32, gid: u32, process: Process)
    -> (ok: bool)
    ensures ok <==> expected.agent != 0 && expected.run != 0 && expected.attempt != 0
        && expected.agent == issued.agent && expected.run == issued.run
        && expected.attempt == issued.attempt && expected.member == issued.member
        && uid != 0 && gid != 0 && process.uid == uid && process.gid == gid
        && process.no_new_privs && process.descriptors_sealed,
{
    permits(expected, issued) && uid != 0 && gid != 0 && process.uid == uid
        && process.gid == gid && process.no_new_privs && process.descriptors_sealed
}
}
