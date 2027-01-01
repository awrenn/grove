//! Live observations. The trusted adapters establish the peer and supply only
//! committed facts. No client request can construct a fact or choose its UIDs.
use crate::lifecycle::Outcome;
use vstd::prelude::*;

verus! {
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind { MessageSent, AgentSpawned, RunStarted, RunFinished }

#[derive(Clone, Debug)]
pub enum Fact {
    Message { id: i64, source: String, destination: String, sent_at: i64 },
    Spawn { owner: String, agent: String },
    Start { agent: String, run: String },
    Finish { agent: String, run: String, outcome: Outcome },
}

pub open spec fn kind(f: Fact) -> Kind {
    match f {
        Fact::Message { .. } => Kind::MessageSent,
        Fact::Spawn { .. } => Kind::AgentSpawned,
        Fact::Start { .. } => Kind::RunStarted,
        Fact::Finish { .. } => Kind::RunFinished,
    }
}

#[derive(Default)]
pub struct Filter {
    pub messages: bool,
    pub spawns: bool,
    pub starts: bool,
    pub finishes: bool,
}

pub open spec fn accepts(f: Filter, k: Kind) -> bool {
    match k {
        Kind::MessageSent => f.messages,
        Kind::AgentSpawned => f.spawns,
        Kind::RunStarted => f.starts,
        Kind::RunFinished => f.finishes,
    }
}

pub struct Subscription {
    filter: Filter,
    admitted: bool,
}

impl Subscription {
    pub closed spec fn authorized(self) -> bool { self.admitted }
    pub closed spec fn requested(self) -> Filter { self.filter }

    pub fn connect(observer: bool, filter: Filter) -> (s: Option<Self>)
        ensures
            s.is_some() <==> observer && (filter.messages || filter.spawns || filter.starts || filter.finishes),
            s.is_some() ==> s.unwrap().authorized() && s.unwrap().requested() == filter,
    {
        if observer && (filter.messages || filter.spawns || filter.starts || filter.finishes) {
            Some(Self { admitted: observer, filter })
        } else { None }
    }

    // Subscribers can only observe the exact immutable fact passed by the
    // commit adapter. There is no store, acknowledgement or command output.
    pub fn deliver<'a>(&self, committed: &'a Fact) -> (event: Option<&'a Fact>)
        ensures
            event.is_some() <==> self.authorized() && accepts(self.requested(), kind(*committed)),
            event.is_some() ==> *event.unwrap() == *committed,
    {
        let selected = match committed {
            Fact::Message { .. } => self.filter.messages,
            Fact::Spawn { .. } => self.filter.spawns,
            Fact::Start { .. } => self.filter.starts,
            Fact::Finish { .. } => self.filter.finishes,
        };
        if self.admitted && selected { Some(committed) } else { None }
    }
}

// A live receiver starts at the current tail. A receive advances one position,
// or the transport drops the receiver. No transition mutates the committed log.
pub ghost struct Receiver {
    pub subscription: Subscription,
    pub next: nat,
    pub sent: Seq<int>,
}

pub open spec fn valid(r: Receiver, log: Seq<Fact>) -> bool {
    &&& r.subscription.authorized()
    &&& r.next <= log.len()
    &&& forall|i:int| 0 <= i < r.sent.len() ==> {
        &&& 0 <= #[trigger] r.sent[i] < r.next
        &&& accepts(r.subscription.requested(), kind(log[r.sent[i]]))
    }
    &&& forall|i:int,j:int| 0 <= i < j < r.sent.len() ==> r.sent[i] < r.sent[j]
}

pub proof fn live_edge(s: Subscription, log: Seq<Fact>)
    requires s.authorized()
    ensures valid(Receiver {subscription:s, next:log.len(), sent:Seq::empty()}, log)
{}

pub open spec fn receive(r: Receiver, log: Seq<Fact>) -> Receiver {
    let i = r.next as int;
    let selected = accepts(r.subscription.requested(), kind(log[i]));
    Receiver {subscription:r.subscription, next:r.next+1, sent:if selected {r.sent.push(i)} else {r.sent}}
}

pub proof fn append_preserves(r: Receiver, log: Seq<Fact>, committed: Fact)
    requires valid(r,log)
    ensures valid(r,log.push(committed))
{
    assert forall|i:int| 0 <= i < r.sent.len() implies
        log.push(committed)[#[trigger] r.sent[i]] == log[r.sent[i]] by {}
}

pub proof fn ordered_delivery(r: Receiver, log: Seq<Fact>)
    requires valid(r,log), r.next < log.len()
    ensures valid(receive(r,log),log)
{
    let out = receive(r,log);
    assert forall|i:int,j:int| 0 <= i < j < out.sent.len()
        implies out.sent[i] < out.sent[j] by {
        if j < r.sent.len() {
            assert(r.sent[i] < r.sent[j]);
        } else {
            assert(r.sent[i] < r.next);
        }
    }
}
}
