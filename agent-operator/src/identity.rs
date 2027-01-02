//! Decisions over authenticated facts. SQLite serializes each decision and mutation.
use vstd::prelude::*;
verus! {
/// Authorization after resolving authenticated subjects and Agent label selectors.
pub fn permitted(admin: bool, operator: bool, user: bool, mutation: bool, protected: bool) -> (ok: bool)
    ensures
        ok && !admin && mutation ==> operator && !protected,
        ok && !admin ==> operator || user,
        !mutation && (admin || operator || user) ==> ok,
        admin ==> ok,
{
    admin || if mutation { operator && !protected } else { operator || user }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Approval { Bootstrap, NewUser, Device }

// Keep the individual facts visible in the proof obligations.
#[allow(clippy::too_many_arguments)]
pub fn approve(initialized: bool, bootstrap_secret: bool, active: bool, admin: bool,
               existing: bool, same_user: bool, pending: bool, kind: Approval) -> (allowed: bool)
    ensures
        allowed ==> pending,
        allowed && existing ==> active && same_user && kind == Approval::Device,
        allowed && !existing && initialized ==> active && admin && kind == Approval::NewUser,
        allowed && !initialized ==> bootstrap_secret && kind == Approval::Bootstrap,
        allowed && kind == Approval::Bootstrap ==> !initialized && !existing,
{
    if !pending { return false; }
    match kind {
        Approval::Bootstrap => !initialized && !existing && bootstrap_secret,
        Approval::NewUser => initialized && !existing && active && admin,
        Approval::Device => initialized && existing && active && same_user,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Delivery { Offered, Claimed, Accepted, Finished }

pub fn advance(current: Delivery, requested: Delivery, bound: bool) -> (next: Delivery)
    ensures
        !bound ==> next == current,
        next == Delivery::Claimed && current != Delivery::Claimed ==> bound && current == Delivery::Offered,
        current != Delivery::Offered ==> next != Delivery::Offered,
        current == Delivery::Finished ==> next == current,
        next == Delivery::Accepted && current != Delivery::Accepted ==> bound && current == Delivery::Claimed,
        next == Delivery::Finished && current != Delivery::Finished ==> bound && current == Delivery::Accepted,
{
    if !bound { return current; }
    match (current,requested) {
        (Delivery::Offered,Delivery::Claimed) |
        (Delivery::Claimed,Delivery::Accepted) |
        (Delivery::Accepted,Delivery::Finished) => requested,
        _ => current,
    }
}
}

verus! {
/// Credentials authenticate an account. Only the account carries grants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootKind { Certificate, Ssh, Api, Oidc, Passkey }

pub fn manage_root(active:bool, admin:bool, owner:bool, exists:bool,
    kind:RootKind, replacing:bool) -> (ok:bool)
    ensures
        ok ==> active,
        ok && !exists ==> admin && !replacing,
        ok && !admin ==> owner && exists,
        ok && replacing ==> exists && (kind == RootKind::Ssh || kind == RootKind::Api),
        ok && !owner && exists ==> admin && (kind == RootKind::Ssh || kind == RootKind::Api),
{
    let recoverable = matches!(kind, RootKind::Ssh | RootKind::Api);
    active && (!replacing || (exists && recoverable)) &&
        (if exists {owner || (admin && recoverable)} else {admin})
}

/// Proof verification and the clock are supplied by trusted adapters.
pub fn may_issue(proof:RootKind, registered:RootKind, active:bool, revoked:bool, expires:i64, now:i64) -> (ok:bool)
    ensures ok == (proof == registered && active && !revoked && (expires == 0 || now < expires))
{
    let matches = matches!((proof,registered),
        (RootKind::Certificate,RootKind::Certificate) | (RootKind::Api,RootKind::Api)
        | (RootKind::Ssh,RootKind::Ssh) | (RootKind::Oidc,RootKind::Oidc) | (RootKind::Passkey,RootKind::Passkey)
    );
    matches && active && !revoked && (expires == 0 || now < expires)
}

/// Expiry is checked at admission. Account revision changes fence both
/// existing connections and future admissions.
pub fn live(active:bool, issued_revision:i64, current_revision:i64) -> (ok:bool)
    ensures ok == (active && issued_revision == current_revision)
{
    active && issued_revision == current_revision
}

pub fn admit_session(active:bool, issued_revision:i64, current_revision:i64,
    issued:i64, expires:i64, now:i64) -> (ok:bool)
    ensures
        ok ==> active && issued_revision == current_revision,
        ok ==> 0 <= issued <= now < expires,
        ok ==> expires - issued <= 86400,
        current_revision > issued_revision ==> !ok,
{
    live(active,issued_revision,current_revision) && issued >= 0 && issued <= now &&
        now < expires && expires - issued <= 86400
}
}
