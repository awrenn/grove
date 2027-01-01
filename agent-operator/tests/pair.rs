use agent_operator::pair::{decide, Action, Owner, Peer};

#[test]
fn reconcile_creation_rotation_and_recovery() {
    let owner = 7;
    let peer = |id, current| Peer::Present {
        id,
        owner,
        current,
        ready: true,
    };
    assert_eq!(decide(owner, Owner::Pending, Peer::Absent), Action::Wait);
    assert_eq!(decide(owner, Owner::Ready, Peer::Absent), Action::Provision);
    assert_eq!(decide(owner, Owner::Ready, peer(8, true)), Action::Keep);
    assert_eq!(decide(owner, Owner::Pending, peer(8, false)), Action::Wait);
    assert_eq!(
        decide(owner, Owner::Ready, peer(8, false)),
        Action::Delete(8)
    );
    assert_eq!(decide(owner, Owner::Ready, Peer::Absent), Action::Provision);
    assert_eq!(decide(owner, Owner::Ready, peer(9, true)), Action::Keep);
    assert_eq!(
        decide(owner, Owner::Retired, peer(9, true)),
        Action::Delete(9)
    );
    assert_eq!(decide(owner, Owner::Retired, Peer::Absent), Action::Wait);
}

#[test]
fn either_runtime_can_finish_first() {
    use agent_operator::pair::may_launch;
    let peer = |ready| Peer::Present {
        id: 8,
        owner: 7,
        current: true,
        ready,
    };
    assert_eq!(decide(7, Owner::Starting, Peer::Absent), Action::Provision);
    for first in [Owner::Starting, Owner::Ready] {
        assert!(may_launch(7, 7, Owner::Starting, first, true));
        assert_eq!(
            decide(7, first, peer(first == Owner::Starting)),
            Action::Wait
        );
        assert_eq!(decide(7, Owner::Ready, peer(true)), Action::Keep);
        assert_eq!(decide(7, Owner::Retired, peer(false)), Action::Delete(8));
        assert!(!may_launch(7, 7, first, Owner::Retired, true));
        assert!(!may_launch(7, 7, first, Owner::Ready, false));
        assert!(!may_launch(7, 9, first, Owner::Ready, true));
    }
    assert!(!may_launch(7, 7, Owner::Ready, Owner::Starting, true));
}
