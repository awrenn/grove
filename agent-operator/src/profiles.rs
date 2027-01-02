//! Pure configuration expansion. The caller supplies the current revocation set.
use crate::authority::Cap;
use Cap::*;

pub fn resolve(literal: &[Cap], revoked: &[Cap]) -> Result<Vec<Cap>, &'static str> {
    let mut caps = Vec::new();
    let mut add = |c| {
        if !revoked.contains(&c) && !caps.contains(&c) {
            caps.push(c);
        }
    };
    for &cap in literal {
        if cap == Delegate(0) {
            return Err("zero delegation depth");
        }
        add(cap);
    }
    Ok(caps)
}
