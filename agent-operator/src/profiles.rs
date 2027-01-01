//! Pure configuration expansion. The caller supplies the current revocation set.
use crate::authority::Cap;
use Cap::*;

pub fn resolve(names: &[&str], literal: &[Cap], revoked: &[Cap]) -> Result<Vec<Cap>, &'static str> {
    let mut caps = Vec::new();
    let mut add = |c| {
        if !revoked.contains(&c) && !caps.contains(&c) {
            caps.push(c);
        }
    };
    for name in names {
        let profile: &[Cap] = match *name {
            "isolated" => &[],
            "messaging" => &[MessageSend],
            "self-scheduling" => &[ScheduleSelf],
            "orchestration" => &[Delegate(3), ScheduleAgents, ManageAgents],
            _ => return Err("unknown profile"),
        };
        profile.iter().copied().for_each(&mut add);
    }
    for &cap in literal {
        if cap == Delegate(0) {
            return Err("zero delegation depth");
        }
        add(cap);
    }
    Ok(caps)
}
