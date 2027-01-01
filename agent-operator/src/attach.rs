//! App-server access conveys shell authority. The trusted adapter authenticates
//! the peer and supplies a unique current binding from the runtime inventory.
//! Observation rights alone confer no attachment rights.
use vstd::prelude::*;

verus! {
pub enum Peer {
    Owner,
    EnrolledClient { workspace: String, namespace: String },
    Other,
}

#[derive(Clone)]
pub struct Binding {
    pub workspace: String,
    pub namespace: String,
    pub route: u128,
    pub sandbox: u128,
}

pub struct Live {
    pub binding: Binding,
    pub ready: bool,
    pub enrolled: bool,
}

pub open spec fn permitted(peer: Peer, request: u128, live: Live, key: Binding) -> bool {
    live.ready && request != 0 && request == live.binding.route &&
    live.binding.sandbox != 0 && key.sandbox == live.binding.sandbox &&
    key.route == request && key.workspace@ == live.binding.workspace@ &&
    key.namespace@ == live.binding.namespace@ &&
    match peer {
        Peer::Owner => true,
        Peer::EnrolledClient { workspace, namespace } => live.enrolled &&
            workspace@ == live.binding.workspace@ && namespace@ == live.binding.namespace@,
        Peer::Other => false,
    }
}

// A connection must still match the physical sandbox after opening the tunnel.
pub fn authorize(peer: &Peer, request: u128, live: &Live, key: &Binding) -> (ok: bool)
    ensures
        ok <==> permitted(*peer, request, *live, *key),
        key.sandbox != live.binding.sandbox ==> !ok,
        !live.enrolled && peer is EnrolledClient ==> !ok,
        peer is Other ==> !ok,
{
    let target = &live.binding;
    live.ready && request != 0 && request == target.route &&
    target.sandbox != 0 && key.sandbox == target.sandbox &&
    key.route == request && key.workspace == target.workspace &&
    key.namespace == target.namespace &&
    match peer {
        Peer::Owner => true,
        Peer::EnrolledClient { workspace, namespace } =>
            live.enrolled && *workspace == target.workspace && *namespace == target.namespace,
        Peer::Other => false,
    }
}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_and_access_scope() {
        let key = Binding {
            workspace: "w".into(),
            namespace: "team".into(),
            route: 1,
            sandbox: 2,
        };
        let mut live = Live {
            binding: key.clone(),
            ready: true,
            enrolled: true,
        };
        let enrolled_client = |w: &str, ns: &str| Peer::EnrolledClient {
            workspace: w.into(),
            namespace: ns.into(),
        };
        let client = enrolled_client("w", "team");
        assert!(authorize(&client, 1, &live, &key));
        assert!(!authorize(&Peer::Other, 1, &live, &key));
        assert!(!authorize(&enrolled_client("w", "work"), 1, &live, &key));
        assert!(!authorize(&enrolled_client("other", "team"), 1, &live, &key));
        assert!(!authorize(&client, 3, &live, &key));
        live.enrolled = false;
        assert!(!authorize(&client, 1, &live, &key));
        assert!(authorize(&Peer::Owner, 1, &live, &key));
        live.enrolled = true;
        live.binding.sandbox = 3;
        assert!(!authorize(&client, 1, &live, &key));
        assert!(!authorize(&Peer::Owner, 1, &live, &key));
        assert!(authorize(&client, 1, &live, &live.binding));
        live.ready = false;
        assert!(!authorize(&Peer::Owner, 1, &live, &live.binding));
    }
}
