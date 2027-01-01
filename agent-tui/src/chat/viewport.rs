use super::*;
use crossterm::event::{KeyCode as K, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    widgets::{Block, Paragraph, Wrap},
};
#[cfg(test)]
use std::time::Duration;
use std::time::Instant;
impl Delivery {
    pub(super) fn label(self, now: i64, phase: Option<&str>) -> String {
        let Some(sent) = self.sent else {
            return "Ready".into();
        };
        let seconds = self.answered.unwrap_or(now).saturating_sub(sent).max(0);
        let time = if seconds < 60 {
            format!("{seconds}s")
        } else {
            format!("{}m {:02}s", seconds / 60, seconds % 60)
        };
        if self.waiting() {
            let state = match phase {
                Some("Pending" | "Provisioning") => "Starting agent",
                Some("Unknown") => "Run status unknown",
                Some("Cleaning") => "Finishing run",
                _ => "Waiting for reply",
            };
            format!("{state} · {time}")
        } else {
            format!("Replied in {time}")
        }
    }
}
impl Message {
    fn line(&self) -> String {
        let name = match &self.author {
            Author::You => "You",
            Author::Agent => "Agent",
            Author::Named(s) => s,
            Author::System => return self.text.clone(),
        };
        if let Some((intro, body)) = self.proposal() {
            return format!("{name:<5} {intro}\n◆ Proposed paperwork · {body}");
        }
        let body = self.display_body();
        if self.text.starts_with("Create subagent · reviewed request") && body != self.text {
            return format!("{name:<5} ◆ Submitted paperwork · {body}");
        }
        format!("{name:<5} {body}")
    }
}

#[derive(Default)]
enum Activity {
    #[default]
    Idle,
    Sending,
    Busy,
    Delivery(Delivery),
}

#[path = "tower.rs"]
mod tower;

pub struct Chat {
    tower: Option<tower::Tower>,
    activity: Activity,
    name: String,
    via: String,
    uid: String,
    opened: Instant,
    threads: Vec<String>,
    selected: usize,
    preferred: Option<String>,
    confirmed: Option<String>,
    lines: Vec<Message>,
    draft: String,
    scroll: u16,
    status: &'static str,
    ready: bool,
    pending: bool,
    sending: bool,
    dead: bool,
    capabilities: Capabilities,
    invalidation: Option<Invalidate>,
    changed: bool,
    latest_event: i64,
    cursor: i64,
    tx: tokio::sync::mpsc::Sender<Action>,
    rx: mpsc::Receiver<Update>,
}
impl Chat {
    pub fn open(session: Session) -> Self {
        let Session {
            name,
            uid,
            label: via,
            capabilities,
            invalidate: invalidation,
            tx,
            rx,
        } = session;
        Self {
            tower: None,
            activity: Activity::Idle,
            name,
            via,
            uid,
            opened: Instant::now(),
            threads: vec![],
            selected: 0,
            preferred: None,
            confirmed: None,
            lines: vec![],
            draft: String::new(),
            scroll: 0,
            status: "Connecting…",
            ready: false,
            pending: true,
            sending: false,
            dead: false,
            capabilities,
            invalidation,
            changed: false,
            latest_event: 0,
            cursor: 0,
            tx,
            rx,
        }
    }
    pub fn bubble(&self) -> Option<&'static str> {
        let waiting = match self.activity {
            Activity::Idle => false,
            Activity::Sending | Activity::Busy => true,
            Activity::Delivery(reply) => reply.waiting(),
        };
        if self.dead || !waiting {
            return None;
        }
        let phase = (self.opened.elapsed().as_millis() / 320 % 3) as usize;
        Some(["(·  )", "(·· )", "(···)"][phase])
    }
    pub fn prefer_thread(&mut self, id: Option<String>) {
        self.preferred = id;
    }
    pub fn confirmed_thread(&self) -> Option<&str> {
        self.confirmed.as_deref()
    }
    pub fn agent_uid(&self) -> &str {
        &self.uid
    }
    fn read(&mut self) {
        if let Some(id) = self.threads.get(self.selected) {
            self.pending = self.tx.try_send(Action::Read(id.clone())).is_ok();
        }
    }
    pub fn invalidate(&mut self, event: Option<&crate::events::Link>) {
        if let Some(id) = self.invalidation.and_then(|map| map(&self.uid, event)) {
            if id <= 0 {
                self.changed = true
            } else if id > self.cursor {
                self.latest_event = self.latest_event.max(id)
            }
        }
    }
    pub fn tick(&mut self) {
        while !self.dead {
            match self.rx.try_recv() {
                Ok(Update::Waking) => self.status = "Waking agent…",
                Ok(Update::Threads(ids)) => {
                    self.selected = self
                        .preferred
                        .take()
                        .and_then(|preferred| ids.iter().position(|id| *id == preferred))
                        .unwrap_or_default();
                    self.threads = ids;
                    if self.threads.is_empty() && !self.capabilities.create {
                        self.pending = false;
                        self.ready = false;
                        self.status = "No accessible threads";
                    } else if self.threads.is_empty() {
                        self.status = "First send starts a new thread";
                        self.ready = true;
                        self.pending = false;
                    } else {
                        self.read()
                    }
                }
                Ok(Update::Created(id)) => {
                    self.threads = vec![id];
                    self.selected = 0;
                }
                Ok(Update::Changed(id)) => {
                    if self.threads.get(self.selected) == Some(&id) {
                        self.changed = true
                    }
                }
                Ok(Update::History(thread)) => {
                    if self.threads.get(self.selected) == Some(&thread.id) {
                        if self.tower.is_none() {
                            self.confirmed = Some(thread.id);
                        }
                        self.cursor = thread.cursor;
                        if self.latest_event <= self.cursor {
                            self.latest_event = 0;
                        }
                        self.lines = thread.messages;
                        if let Some(tower) = &mut self.tower {
                            tower.receive(&self.lines);
                        }
                        self.pending = false;
                        self.ready = thread.can_send;
                        self.activity = if thread.busy {
                            Activity::Busy
                        } else if thread.can_send && thread.delivery.sent.is_some() {
                            Activity::Delivery(thread.delivery)
                        } else {
                            Activity::Idle
                        };
                        self.status = thread.status;
                    }
                }
                Ok(Update::TemporaryChildren(count)) => {
                    if let Some(tower) = &mut self.tower {
                        tower.helpers = std::array::from_fn(|i| i < count);
                    }
                }
                Ok(receipt @ (Update::Sent | Update::MailReceipt(_))) => {
                    if let (Some(tower), Update::MailReceipt(id)) = (&mut self.tower, receipt) {
                        tower.accepted(id);
                    }
                    self.draft.clear();
                    self.sending = false;
                    self.scroll = 0;
                    self.status = "Accepted"
                }
                Ok(Update::Failed(msg)) => {
                    self.status = msg;
                    self.dead = true
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(_) => {
                    self.dead = true;
                    self.status = if self.sending {
                        "Send unconfirmed · check history"
                    } else if self.threads.is_empty() {
                        "No accessible threads"
                    } else {
                        "Disconnected"
                    }
                }
            }
        }
        if let Some(tower) = &mut self.tower {
            if self.dead {
                tower.disconnected(self.status);
            } else if !self.pending && tower.poll(&self.activity) {
                self.changed = true;
            }
        }
        if !self.dead && !self.pending && (self.changed || self.latest_event > 0) {
            self.changed = false;
            self.latest_event = 0;
            self.read()
        }
    }
    pub fn key(&mut self, key: KeyEvent) -> bool {
        if self
            .tower
            .as_mut()
            .is_some_and(|t| t.reopen_revision(&self.lines, key))
        {
            return false;
        }
        if self.tower.as_ref().is_some_and(|t| t.submit_key(key)) {
            self.file_application();
            return false;
        }
        if let Some(tower) = &mut self.tower
            && let Some(exit) = tower.key(key, self.sending && !self.dead)
        {
            return exit;
        }
        match key.code {
            K::Esc => return self.dead || !self.sending,
            K::PageUp => self.scroll = self.scroll.saturating_add(8),
            K::PageDown => self.scroll = self.scroll.saturating_sub(8),
            _ if self.dead || self.sending => {}
            K::Tab | K::BackTab
                if self.capabilities.switch
                    && self.threads.len() > 1
                    && !self.pending
                    && self.draft.is_empty() =>
            {
                let n = self.threads.len();
                self.selected =
                    if key.code == K::BackTab || key.modifiers.contains(KeyModifiers::SHIFT) {
                        (self.selected + n - 1) % n
                    } else {
                        (self.selected + 1) % n
                    };
                self.lines.clear();
                self.ready = false;
                self.scroll = 0;
                self.activity = Activity::Idle;
                self.status = "Reading…";
                self.read()
            }
            K::Enter if self.ready && !self.pending && !self.draft.trim().is_empty() => {
                let action = match self.threads.get(self.selected) {
                    Some(id) => Action::Send(
                        id.clone(),
                        match &mut self.tower {
                            Some(tower) => tower.prompt(&self.draft),
                            None => self.draft.clone(),
                        },
                    ),
                    None if self.capabilities.create && self.threads.is_empty() => {
                        Action::Start(self.draft.clone())
                    }
                    None => return false,
                };
                if let Action::Send(_, body) = &action
                    && body.len() > 32768
                    && let Some(tower) = &mut self.tower
                {
                    tower.too_long();
                    return false;
                }
                if self.tx.try_send(action).is_ok() {
                    self.sending = true;
                    self.pending = true;
                    self.activity = Activity::Sending;
                    self.status = "Sending…"
                }
            }
            K::Backspace => {
                self.draft.pop();
            }
            K::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => self.draft.clear(),
            K::Char(c)
                if !c.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
            {
                self.draft.push(c)
            }
            _ => {}
        }
        false
    }
    pub fn draw(&self, frame: &mut Frame, area: Rect, fleet: &crate::model::Fleet) {
        if let Some(tower) = &self.tower {
            return tower.draw(self, frame, fleet);
        }
        if area.width < 3 || area.height < 9 {
            return;
        }
        crate::ui::chat_shortcuts(frame, self.capabilities.switch && self.threads.len() > 1);
        let panel = Block::default()
            .borders(ratatui::widgets::Borders::LEFT)
            .border_style(Style::default().fg(Color::DarkGray))
            .style(Style::default().bg(Color::Rgb(19, 26, 40)).fg(Color::White));
        let inner = panel.inner(area);
        frame.render_widget(panel, area);
        let (pw, ph) = match (inner.width, inner.height) {
            (46.., 24..) => (23, 11),
            (33.., 18..) => (17, 9),
            (24.., 15..) => (11, 7),
            _ => (0, 3),
        };
        let [header, body, input] = Layout::vertical([
            Constraint::Length(ph),
            Constraint::Min(1),
            Constraint::Length(3),
        ])
        .areas(inner);
        let [title, portrait] =
            Layout::horizontal([Constraint::Min(1), Constraint::Length(pw)]).areas(header);
        if pw > 0 {
            crate::ui::portrait::draw(
                frame,
                portrait,
                &self.uid,
                fleet.agent(&self.uid),
                self.opened.elapsed().as_millis(),
            );
        }
        let [head, status] = Layout::vertical([
            Constraint::Length(if pw > 0 || !self.via.is_empty() { 2 } else { 1 }),
            Constraint::Min(1),
        ])
        .areas(title);
        let id = self
            .threads
            .get(self.selected)
            .map(|s| clean(s).chars().take(8).collect::<String>())
            .unwrap_or_default();
        frame.render_widget(
            Paragraph::new(format!(" {}  {}\n {}", self.name, id, self.via))
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(Color::LightCyan)),
            head,
        );
        frame.render_widget(
            Paragraph::new(
                if let Activity::Delivery(reply) = self.activity
                    && self.ready
                    && !self.dead
                    && !self.sending
                {
                    let phase = fleet
                        .runs
                        .iter()
                        .find(|r| r.agent == self.uid && r.active())
                        .map(|r| r.phase.as_str());
                    format!(" {}", reply.label(chrono::Utc::now().timestamp(), phase))
                } else {
                    format!(" {}", self.status)
                },
            )
            .wrap(Wrap { trim: false })
            .style(Style::default().fg(Color::LightYellow)),
            status,
        );
        let msgs = if self.lines.is_empty() && self.ready && !self.threads.is_empty() {
            Paragraph::new("Send a message to start a conversation.")
                .style(Style::default().fg(Color::DarkGray))
        } else {
            Paragraph::new(
                self.lines
                    .iter()
                    .map(Message::line)
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            )
        }
        .wrap(Wrap { trim: false });
        let offset = (msgs.line_count(body.width).min(u16::MAX as usize) as u16)
            .saturating_sub(body.height)
            .saturating_sub(self.scroll);
        frame.render_widget(msgs.scroll((offset, 0)), body);
        let label = " Message ";
        let draft = Paragraph::new(self.draft.as_str()).block(Block::bordered().title(label));
        let length = Paragraph::new(self.draft.as_str()).line_width();
        let pos = length.saturating_sub(input.width.saturating_sub(3) as usize);
        frame.render_widget(draft.scroll((0, pos as u16)), input);
        if !self.dead && !self.sending {
            let cursor = (length.saturating_sub(pos) as u16).min(input.width.saturating_sub(3));
            frame.set_cursor_position((input.x + 1 + cursor, input.y + 1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{Agent, Fleet},
        ui::{self, Page, View},
    };
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn tower_refreshes_on_events_and_reconnect_even_during_a_read() {
        let (tx, mut commands) = tokio::sync::mpsc::channel(1);
        let (updates, rx) = mpsc::channel();
        let mut chat = Chat {
            tower: None,
            activity: Activity::Idle,
            name: "nova".into(),
            via: String::new(),
            uid: "a".into(),
            opened: Instant::now(),
            threads: vec!["tower-key".into()],
            selected: 0,
            preferred: None,
            confirmed: None,
            lines: vec![],
            draft: String::new(),
            scroll: 0,
            status: "Ready",
            ready: true,
            pending: false,
            sending: false,
            dead: false,
            capabilities: Capabilities::default(),
            invalidation: Some(super::super::mailbox::invalidate),
            changed: false,
            latest_event: 0,
            cursor: 0,
            tx,
            rx,
        };
        let link = |id: &str| crate::events::Link {
            id: 7,
            source: id.into(),
            destination: "human:alice".into(),
            at: Instant::now(),
        };
        chat.invalidate(Some(&link("b")));
        chat.tick();
        assert!(commands.try_recv().is_err());
        chat.invalidate(Some(&link("a")));
        chat.tick();
        assert!(matches!(commands.try_recv(), Ok(Action::Read(_))));
        chat.invalidate(None);
        chat.tick();
        assert!(commands.try_recv().is_err());
        let history = |cursor, sent, answered| {
            updates
                .send(Update::History(Thread {
                    id: "tower-key".into(),
                    messages: vec![Message::new(Author::Agent, "prior")],
                    can_send: true,
                    busy: false,
                    status: "Ready",
                    cursor,
                    delivery: Delivery { sent, answered },
                }))
                .unwrap()
        };
        history(0, None, None);
        chat.tick();
        assert!(matches!(commands.try_recv(), Ok(Action::Read(_))));
        history(0, None, None);
        chat.tick();
        chat.draft = "hello".into();
        chat.key(KeyEvent::new(K::Enter, KeyModifiers::NONE));
        assert!(matches!(commands.try_recv(), Ok(Action::Send(_, _))));
        assert!(chat.bubble().is_some());
        chat.invalidate(Some(&link("a")));
        updates.send(Update::Sent).unwrap();
        chat.tick();
        assert!(chat.bubble().is_some());
        history(7, Some(100), None);
        chat.opened = Instant::now() - Duration::from_secs(90);
        chat.tick();
        chat.invalidate(Some(&link("a")));
        chat.tick();
        assert!(
            commands.try_recv().is_err(),
            "send history already contains event 7"
        );
        assert!(chat.bubble().is_some());
        // A newer event arriving while history is in flight must trigger
        // another read even if the first request returns an older page.
        chat.invalidate(None);
        chat.tick();
        assert!(matches!(commands.try_recv(), Ok(Action::Read(_))));
        chat.invalidate(Some(&crate::events::Link { id: 8, ..link("a") }));
        history(7, Some(100), None);
        chat.tick();
        assert!(matches!(commands.try_recv(), Ok(Action::Read(_))));
        history(8, Some(100), Some(190));
        chat.tick();
        assert!(chat.bubble().is_none());
        history(9, Some(200), None);
        chat.tick();
        assert!(chat.bubble().is_some());
        chat.draft = "unsent".into();
        chat.key(KeyEvent::new(K::Char('u'), KeyModifiers::CONTROL));
        assert!(chat.draft.is_empty() && chat.bubble().is_some());
        assert!(commands.try_recv().is_err());
    }

    fn live_panel() -> Chat {
        Chat {
            tower: None,
            activity: Activity::Idle,
            name: "nova".into(),
            via: String::new(),
            uid: "a".into(),
            opened: Instant::now(),
            threads: vec!["thread-1".into()],
            selected: 0,
            preferred: None,
            confirmed: None,
            lines: vec![Message::new(Author::Agent, "Hello")],
            draft: "draft".into(),
            scroll: 0,
            status: "Idle",
            ready: true,
            pending: false,
            sending: false,
            dead: false,
            capabilities: Capabilities {
                create: true,
                switch: true,
            },
            invalidation: None,
            changed: false,
            latest_event: 0,
            cursor: 0,
            tx: tokio::sync::mpsc::channel(1).0,
            rx: mpsc::channel().1,
        }
    }

    #[test]
    fn prefer_only_an_available_thread_and_wait_for_its_history() {
        for (preferred, expected) in [("second", "second"), ("missing", "first")] {
            let (tx, mut commands) = tokio::sync::mpsc::channel(1);
            let (updates, rx) = mpsc::channel();
            let mut chat = Chat {
                tx,
                rx,
                ..live_panel()
            };
            chat.prefer_thread(Some(preferred.into()));
            updates
                .send(Update::Threads(vec!["first".into(), "second".into()]))
                .unwrap();
            chat.tick();
            assert!(matches!(commands.try_recv(),Ok(Action::Read(id)) if id == expected));
            assert!(chat.confirmed_thread().is_none());
            updates
                .send(Update::History(Thread {
                    id: expected.into(),
                    messages: vec![],
                    can_send: true,
                    busy: false,
                    status: "Ready",
                    cursor: 0,
                    delivery: Delivery::default(),
                }))
                .unwrap();
            chat.tick();
            assert_eq!(chat.confirmed_thread(), Some(expected));
        }
    }

    #[test]
    fn thread_navigation_wraps_both_ways_and_protects_drafts() {
        for (key, expected) in [(K::Tab, "second"), (K::BackTab, "third")] {
            let (tx, mut commands) = tokio::sync::mpsc::channel(1);
            let mut panel = Chat {
                tx,
                threads: vec!["first".into(), "second".into(), "third".into()],
                ..live_panel()
            };
            let event = KeyEvent::new(key, KeyModifiers::NONE);
            panel.key(event);
            assert_eq!(panel.draft, "draft");
            assert!(commands.try_recv().is_err());
            panel.draft.clear();
            panel.key(event);
            assert!(matches!(commands.try_recv(), Ok(Action::Read(id)) if id == expected));
        }
    }

    #[test]
    fn empty_live_sidebar_starts_once_and_keeps_draft_until_receipt() {
        let (tx, mut commands) = tokio::sync::mpsc::channel(2);
        let (updates, rx) = mpsc::channel();
        let mut panel = Chat {
            tx,
            rx,
            ready: false,
            pending: true,
            threads: vec![],
            lines: vec![],
            ..live_panel()
        };
        updates.send(Update::Threads(vec![])).unwrap();
        panel.tick();
        assert!(commands.try_recv().is_err());
        let enter = KeyEvent::new(K::Enter, KeyModifiers::NONE);
        panel.key(enter);
        panel.key(enter);
        assert!(matches!(commands.try_recv(),Ok(Action::Start(text)) if text=="draft"));
        assert!(commands.try_recv().is_err());
        updates.send(Update::Created("new".into())).unwrap();
        panel.tick();
        assert_eq!(panel.draft, "draft");
        assert_eq!(panel.threads, ["new"]);
        updates.send(Update::Sent).unwrap();
        updates
            .send(Update::History(Thread {
                id: "new".into(),
                messages: vec![],
                can_send: true,
                busy: false,
                status: "Idle",
                cursor: 0,
                delivery: Delivery::default(),
            }))
            .unwrap();
        panel.tick();
        assert!(panel.draft.is_empty());
        panel.draft = "again".into();
        panel.key(enter);
        assert!(
            matches!(commands.try_recv(),Ok(Action::Send(id,text)) if id=="new" && text=="again")
        );
    }

    #[test]
    fn keys_field_and_chat_share_one_view() {
        let fleet = Fleet {
            agents: vec![Agent {
                uid: "a".into(),
                name: "nova".into(),
                owner: String::new(),
                runtime: String::new(),
                appearance: Default::default(),
                doodles: Default::default(),
                profiles: "messaging".into(),
                state: "Enabled".into(),
                inactive: false,
            }],
            ..Default::default()
        };
        let mut view = View::default();
        view.open(&fleet, Page::Field);
        let panel = live_panel();
        for width in [48, 64, 80, 100, 140] {
            let mut term = Terminal::new(TestBackend::new(width, 24)).unwrap();
            term.draw(|frame| {
                let (field, side) = ui::chat_layout(frame.area());
                ui::draw_in(frame, field, &fleet, &mut view, "cluster", "live", false);
                panel.draw(frame, side, &fleet);
            })
            .unwrap();
            let rows: Vec<String> = term
                .backend()
                .buffer()
                .content
                .chunks(width as usize)
                .map(|row| row.iter().map(|c| c.symbol()).collect())
                .collect();
            let head = &rows[0];
            assert!(head.contains("GROVE"));
            if width >= 80 {
                assert!(head.contains("◆"));
                assert!(rows[1].contains("▀"));
            }
            assert!(head.find("GROVE").unwrap() < head.find("nova").unwrap());
            assert!(rows.iter().any(|s| s.contains("Agent Hello")));
            assert!(rows.iter().any(|s| s.contains("draft")));
            assert!(rows.last().unwrap().starts_with(" Esc Close"));
            assert!(rows.last().unwrap().contains("Enter Send"));
            assert!(rows.iter().any(|s| s.contains("Cave")));
            if width >= 100 {
                assert!(head.contains("Order"));
            }
        }
    }
}
