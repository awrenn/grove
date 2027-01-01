//! Built-in chat plugins. Only this contract crosses into the viewport.
pub mod codex;
mod mailbox;
mod viewport;
use anyhow::Result;
pub use mailbox::identity_rpc;
pub(crate) use mailbox::session;
pub use mailbox::{auth, identity, prepare_session};
pub(crate) use mailbox::{device_tls, directory};
use std::sync::mpsc;
pub use viewport::Chat;

pub struct Target {
    pub context: String,
    pub namespace: String,
    pub name: String,
    pub uid: String,
}

#[derive(Default, Clone, Copy)]
struct Capabilities {
    create: bool,
    reset: bool,
    switch: bool,
}
/// A plugin may also use fleet events to invalidate a cached transcript.
type Invalidate = fn(&str, Option<&crate::events::Link>) -> Option<i64>;

trait Backend: Send + 'static {
    fn label(&self) -> String;
    fn capabilities(&self) -> Capabilities;
    fn invalidation(&self) -> Option<Invalidate> {
        None
    }
    async fn run(self, target: Target, commands: Commands, updates: &Updates) -> Result<()>;
}
type Commands = tokio::sync::mpsc::Receiver<Action>;
type Updates = mpsc::Sender<Update>;

pub struct Session {
    name: String,
    uid: String,
    label: String,
    capabilities: Capabilities,
    invalidate: Option<Invalidate>,
    tx: tokio::sync::mpsc::Sender<Action>,
    rx: mpsc::Receiver<Update>,
}
impl Session {
    pub fn inbox(target: Target) -> Self {
        Self::start(target, mailbox::Inbox(None))
    }
    fn start(target: Target, backend: impl Backend) -> Self {
        let (tx, commands) = tokio::sync::mpsc::channel(1);
        let (updates, rx) = mpsc::channel();
        let session = Self {
            name: target.name.clone(),
            uid: target.uid.clone(),
            label: backend.label(),
            capabilities: backend.capabilities(),
            invalidate: backend.invalidation(),
            tx,
            rx,
        };
        std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                let _ = updates.send(Update::Failed("Chat worker unavailable"));
                return;
            };
            // Disconnecting the channel preserves an unconfirmed draft.
            let _ = rt.block_on(backend.run(target, commands, &updates));
        });
        session
    }
}

enum Action {
    Start(String),
    Reset,
    Read(String),
    Send(String, String),
}
enum Update {
    Waking,
    Created(String),
    Reset,
    Rejected(&'static str),
    Threads(Vec<String>),
    History(Thread),
    Changed(String),
    Sent,
    MailReceipt(i64),
    TemporaryChildren(usize),
    Failed(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Author {
    You,
    Agent,
    Named(String),
    System,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Message {
    reply_to: Option<i64>,
    author: Author,
    text: String,
}
impl Message {
    fn new(author: Author, text: &str) -> Self {
        Self {
            author,
            reply_to: None,
            text: clean(text),
        }
    }
}
fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

#[derive(Default, Clone, Copy)]
struct Delivery {
    sent: Option<i64>,
    answered: Option<i64>,
}
impl Delivery {
    fn waiting(self) -> bool {
        self.sent.is_some() && self.answered.is_none()
    }
}
struct Thread {
    id: String,
    messages: Vec<Message>,
    can_send: bool,
    busy: bool,
    status: &'static str,
    cursor: i64,
    delivery: Delivery,
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;
    impl Backend for Echo {
        fn label(&self) -> String {
            "fixture".into()
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
        async fn run(self, _: Target, mut rx: Commands, tx: &Updates) -> Result<()> {
            tx.send(Update::Threads(vec!["room".into()]))?;
            while let Some(command) = rx.recv().await {
                let (id, messages) = match command {
                    Action::Read(id) => (id, vec![]),
                    Action::Send(id, body) => {
                        tx.send(Update::Sent)?;
                        (id, vec![Message::new(Author::Agent, &body)])
                    }
                    _ => panic!("unsupported command"),
                };
                tx.send(Update::History(Thread {
                    id,
                    messages,
                    can_send: true,
                    busy: false,
                    status: "Ready",
                    cursor: 0,
                    delivery: Delivery::default(),
                }))?;
            }
            Ok(())
        }
    }

    #[test]
    fn independent_backend_speaks_only_in_threads_and_messages() {
        let session = Session::start(
            Target {
                context: String::new(),
                namespace: String::new(),
                name: "test".into(),
                uid: "a".into(),
            },
            Echo,
        );
        let next = || {
            session
                .rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap()
        };
        assert!(matches!(next(),Update::Threads(ids) if ids==["room"]));
        session
            .tx
            .blocking_send(Action::Read("room".into()))
            .unwrap();
        assert!(matches!(next(),Update::History(t) if t.can_send && t.messages.is_empty()));
        session
            .tx
            .blocking_send(Action::Send("room".into(), "hello".into()))
            .unwrap();
        assert!(matches!(next(), Update::Sent));
        assert!(
            matches!(next(),Update::History(t) if t.messages==[Message::new(Author::Agent,"hello")])
        );
    }
}
