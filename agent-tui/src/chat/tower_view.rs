//! The same application and chat panes live beneath the desk or fill a small screen.
use super::*;
use Color::Rgb as C;
use ratatui::widgets::{BorderType, Padding};

const NIGHT: Color = C(16, 18, 34);
const INDIGO: Color = C(28, 31, 54);
const EDGE: Color = C(85, 88, 122);
const DIM: Color = C(166, 171, 201);
const INK: Color = C(60, 40, 44);
const VELLUM: Color = C(242, 218, 172);
const LIGHT: Color = C(255, 241, 203);
const BROWN: Color = C(133, 83, 55);
const GOLD: Color = C(255, 202, 115);
const MINT: Color = C(100, 231, 186);
const PINK: Color = C(255, 143, 160);
const WHITE: Color = C(236, 236, 252);
const LAVENDER: Color = C(195, 170, 255);

fn bar(frame: &mut Frame, area: Rect, left: Line<'_>, right: Line<'_>, color: Color) {
    frame.render_widget(Block::new().bg(color), area);
    let [a, b] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(right.width() as u16),
    ])
    .areas(area);
    frame.render_widget(Paragraph::new(left), a);
    frame.render_widget(Paragraph::new(right), b);
}

fn input(
    frame: &mut Frame,
    area: Rect,
    title: &'static str,
    text: &str,
    placeholder: &str,
    cursor: Option<usize>,
    paper: bool,
) {
    let active = cursor.is_some();
    let (bg, fg, accent, dim) = if paper {
        (
            if active { LIGHT } else { VELLUM },
            INK,
            C(153, 46, 51),
            BROWN,
        )
    } else {
        (INDIGO, WHITE, MINT, DIM)
    };
    let border = if active {
        accent
    } else if paper {
        C(190, 147, 99)
    } else {
        EDGE
    };
    let block = Block::bordered()
        .border_type(if active {
            BorderType::Double
        } else {
            BorderType::Rounded
        })
        .padding(Padding::horizontal(1))
        .bg(bg)
        .fg(fg)
        .border_style(Style::new().fg(border))
        .title(
            Line::from(title)
                .fg(if active { accent } else { dim })
                .bold(),
        );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let (before, after) = text.split_at(cursor.unwrap_or(0));
    let mut content = Text::from(before.split('\n').map(Line::from).collect::<Vec<_>>());
    if active {
        content.push_span(Span::styled("▏", Style::new().fg(accent).bold()));
    }
    let offset = Paragraph::new(content.clone())
        .wrap(Wrap { trim: false })
        .line_count(inner.width)
        .saturating_sub(inner.height as usize);
    if text.is_empty() {
        content.push_span(Span::styled(placeholder, Style::new().fg(dim).italic()));
    }
    for (i, line) in after.split('\n').enumerate() {
        if i == 0 {
            content.push_span(line)
        } else {
            content.push_line(line)
        }
    }
    frame.render_widget(
        Paragraph::new(content)
            .fg(fg)
            .wrap(Wrap { trim: false })
            .scroll((offset as u16, 0)),
        inner,
    );
}

fn transcript(chat: &Chat) -> Text<'_> {
    let mut lines = Vec::new();
    for message in chat.lines.iter().rev().take(32).rev() {
        let (name, color) = if message.author == Author::You {
            ("You", MINT)
        } else {
            (chat.name.as_str(), LAVENDER)
        };
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.push(Line::from(name).fg(color).bold());
        // Keep the proposal on the parchment; leave the conversation readable.
        let text = message.display_body().trim();
        if let Some((intro, _)) = message.proposal() {
            lines.extend(intro.trim_end().lines().map(Line::from));
            lines.push(Line::from("◆  Proposed paperwork").fg(GOLD));
        } else {
            lines.extend(text.lines().map(Line::from));
        }
    }
    if lines.is_empty() {
        lines.push(Line::from("What should your new agent do?"));
        lines.push(Line::default());
        lines.push(
            Line::from("Try “Review my release notes.”")
                .fg(DIM)
                .italic(),
        );
    }
    Text::from(lines)
}

impl Tower {
    fn response<'a>(&self, chat: &'a Chat) -> Option<&'a Message> {
        let id = self.submitted?;
        chat.lines
            .iter()
            .rev()
            .take(32)
            .find(|m| m.author == Author::Agent && m.reply_to == Some(id))
    }

    fn state(&self, reply: Option<&Message>, fleet: &Fleet) -> (&'static str, Color) {
        match self.page {
            Page::Review => ("REVIEW", GOLD),
            Page::Filing => ("SENDING", GOLD),
            Page::Done if self.submitted.is_none() => ("UNCONFIRMED", PINK),
            Page::Done => {
                let Some(reply) = reply else {
                    return ("SUBMITTED", GOLD);
                };
                let name = &self.fields[0];
                if let Some((uid, owner)) = reply
                    .text
                    .lines()
                    .next()
                    .and_then(|line| line.strip_prefix(&format!("Created {name} · ")))
                    .and_then(|s| s.split_once(" · "))
                    && let Ok(i) = fleet.agents.binary_search_by(|a| a.name.cmp(name))
                    && fleet.agents[i].uid == uid
                    && !owner.is_empty()
                    && fleet.agents[i].owner == owner
                    && fleet.agents[i].state != "Deleting"
                {
                    ("CREATED", MINT)
                } else if reply.text.starts_with(&format!("Revise {name} · ")) {
                    ("REVISE", GOLD)
                } else if reply.text.starts_with(&format!("Declined {name} · ")) {
                    ("DECLINED", PINK)
                } else {
                    ("REPLIED", LAVENDER)
                }
            }
            _ => ("DRAFT", GOLD),
        }
    }

    fn document(&self) -> Text<'_> {
        let mut lines = Vec::new();
        let stamp = C(153, 46, 51);
        for (key, title) in [
            ("name", "Agent name"),
            ("capabilities", "Capabilities"),
            ("instructions", "Instructions"),
            ("access", "Your requested access"),
        ] {
            let field = &self.review[key];
            lines.push(Line::from(title).fg(BROWN).bold());
            if let Some(text) = field.as_str() {
                lines.extend(text.split('\n').map(Line::from));
            } else {
                lines.push(Line::from(field.to_string()));
            }
            lines.push(Line::default());
        }
        lines.push(
            Line::from(if let Some(id) = self.submitted {
                format!("── ◆  Application #{id}  ◆ ──")
            } else {
                "── ◆  Grove registry  ◆ ──".into()
            })
            .centered()
            .fg(stamp),
        );
        Text::from(lines)
    }

    fn paperwork(&self, frame: &mut Frame, area: Rect, state: &str, color: Color) {
        let [heading, sheet] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
        bar(
            frame,
            heading,
            Line::from(" ◆ Paperwork").fg(GOLD).bold(),
            match self.page {
                Page::ReviewButton => Line::from(" [Review] ").fg(NIGHT).bg(MINT).bold(),
                Page::Talk | Page::Edit(_) => Line::from(" [Review] ").fg(GOLD).bold(),
                _ => Line::from(format!(" {state} ")).fg(NIGHT).bg(color).bold(),
            },
            C(77, 49, 52),
        );
        if matches!(self.page, Page::Review | Page::Filing | Page::Done) {
            let page = Block::bordered()
                .border_type(BorderType::Rounded)
                .padding(Padding::horizontal(1))
                .bg(VELLUM)
                .fg(INK)
                .border_style(Style::new().fg(BROWN))
                .title(Line::from(" Agent application ").fg(INK).bold());
            let inner = page.inner(sheet);
            frame.render_widget(page, sheet);
            let paper = Paragraph::new(self.document())
                .fg(INK)
                .wrap(Wrap { trim: false });
            let end = paper
                .line_count(inner.width)
                .saturating_sub(inner.height as usize);
            frame.render_widget(paper.scroll((self.scroll.min(end as u16), 0)), inner);
            return;
        }
        let [sheet, access] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(sheet);
        let active = self.page == Page::Edit(3);
        let role = ["User + Operator", "User only", "None"][self.access];
        frame.render_widget(
            Paragraph::new(format!(" Access  {role}"))
                .fg(if active { LIGHT } else { INK })
                .bg(if active { BROWN } else { VELLUM })
                .bold(),
            access,
        );
        let caps = if sheet.height >= 16 { 4 } else { 3 };
        let rects: [Rect; 3] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Length(caps),
            Constraint::Fill(1),
        ])
        .areas(sheet);
        let fields = [
            (" Agent name ", "e.g. night-owl"),
            (" Capabilities ", "None"),
            (" Instructions ", "Role and limits"),
        ];
        for (i, (title, placeholder)) in fields.into_iter().enumerate() {
            let cursor =
                (self.page == Page::Edit(i)).then_some(self.cursor.unwrap_or(self.fields[i].len()));
            input(
                frame,
                rects[i],
                title,
                &self.fields[i],
                placeholder,
                cursor,
                true,
            );
        }
    }

    fn conversation(&self, chat: &Chat, frame: &mut Frame, area: Rect, reply: Option<&Message>) {
        let locked = matches!(self.page, Page::Filing | Page::Done);
        let height = if locked {
            0
        } else if area.height >= 17 {
            4
        } else {
            3
        };
        let [heading, body, edit] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(height),
        ])
        .areas(area);
        let status = match chat.activity {
            Activity::Delivery(d) if !chat.dead => d.label(chrono::Utc::now().timestamp(), None),
            _ => chat.status.to_owned(),
        };
        let short = if chat.dead {
            "Offline"
        } else if chat.bubble().is_some() {
            "Waiting"
        } else if chat.ready {
            "Ready"
        } else {
            "…"
        };
        let full = status.chars().count() + 5 + chat.name.len() <= area.width as usize;
        bar(
            frame,
            heading,
            Line::from(format!(" ✦ {}", chat.name)).fg(LAVENDER).bold(),
            Line::from(format!("{} ", if full { &status } else { short })).fg(if chat.dead {
                PINK
            } else {
                MINT
            }),
            INDIGO,
        );
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(EDGE))
            .bg(INDIGO)
            .padding(Padding::horizontal(1))
            .title(Line::from(if locked { " Decision " } else { " Tower chat " }).fg(DIM));
        let inner = block.inner(body);
        frame.render_widget(block, body);
        let content = if let Some(reply) = reply {
            Text::from(reply.text.as_str())
        } else if locked {
            if self.submitted.is_some() && !chat.dead {
                Text::from(vec![
                    Line::from("✦  Awaiting a decision").fg(GOLD).bold(),
                    Line::default(),
                    Line::from("Stay here for the reply. Reopening starts a fresh conversation.")
                        .fg(DIM),
                ])
            } else {
                Text::from(self.note.as_str())
            }
        } else {
            transcript(chat)
        };
        let history = Paragraph::new(content).fg(WHITE).wrap(Wrap { trim: false });
        let end = history
            .line_count(inner.width)
            .saturating_sub(inner.height as usize) as u16;
        let offset = if chat.lines.is_empty() && !locked {
            0
        } else if locked {
            self.scroll.min(end)
        } else {
            end.saturating_sub(chat.scroll)
        };
        frame.render_widget(history.scroll((offset, 0)), inner);
        if !locked {
            input(
                frame,
                edit,
                " Chat ",
                &chat.draft,
                "Ask a question…",
                (self.page == Page::Talk).then_some(chat.draft.len()),
                false,
            );
        }
    }

    pub(in crate::chat::viewport) fn draw(&self, chat: &Chat, frame: &mut Frame, fleet: &Fleet) {
        let area = frame.area();
        frame.render_widget(Block::new().bg(NIGHT).fg(WHITE), area);
        if let Some(reason) = chat.tower_blocked(fleet, area) {
            frame.render_widget(Paragraph::new(reason).fg(GOLD), area);
            return;
        }
        let reply = self.response(chat);
        let (state, color) = self.state(reply, fleet);
        let scene = area.width >= 88 && area.height >= 28;
        let [title, stage, work, note, keys] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(if scene { 12 } else { 0 }),
            Constraint::Fill(1),
            Constraint::Length(2),
            Constraint::Length(1),
        ])
        .areas(area);
        let [name, place] =
            Layout::horizontal([Constraint::Length(19), Constraint::Fill(1)]).areas(title);
        frame.render_widget(Paragraph::new(" ✧ Wizard Tower").fg(GOLD).bold(), name);
        frame.render_widget(
            Paragraph::new(format!("{} / {} ", self.context, self.namespace))
                .fg(DIM)
                .right_aligned(),
            place,
        );
        if scene && let Some(host) = chat.host(fleet) {
            crate::ui::draw_wizard(
                frame,
                stage,
                host,
                chat.opened.elapsed().as_millis(),
                self.helpers,
                self.filed_at.map(|t| t.elapsed().as_millis()),
                state == "CREATED",
            );
        }
        let [form, _, talk] = Layout::horizontal([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(work);
        self.paperwork(frame, form, state, color);
        self.conversation(chat, frame, talk, reply);
        let info = if chat.dead && self.submitted.is_some() {
            "Disconnected · check Tree before retrying"
        } else if reply.is_some() {
            "Decision received"
        } else if self.page == Page::Edit(3)
            && !self.note.starts_with("Use ")
            && !self.note.starts_with("Instructions required")
        {
            "Space or ← → changes access · the creator may override your request"
        } else if self.page == Page::Edit(1) && self.note.starts_with("Describe") {
            "Comma-separated grants, e.g. message.send · leave blank for none"
        } else if chat.dead && self.page == Page::Talk {
            chat.status
        } else {
            &self.note
        };
        frame.render_widget(
            Paragraph::new(format!(" {info}"))
                .fg(color)
                .wrap(Wrap { trim: false }),
            note,
        );
        let legend = match self.page {
            Page::Review => " Enter submit   Esc edit   PgUp/Dn scroll",
            Page::Filing => " Sending…",
            Page::Done if state == "REVISE" => " Tab revise   Esc leave   PgUp/Dn scroll",
            Page::Done => " Esc leave   PgUp/Dn scroll",
            Page::ReviewButton => " Tab/Shift+Tab move   Enter review   Esc leave",
            Page::Talk => " Tab/Shift+Tab move   Enter ask   Esc leave",
            Page::Edit(2) => " Tab/Shift+Tab move   Enter newline   Esc leave",
            Page::Edit(3) => " Tab/Shift+Tab move   ← → access   Esc leave",
            Page::Edit(_) => " Tab/Shift+Tab move   Esc leave",
        };
        frame.render_widget(Paragraph::new(legend).fg(MINT).bg(INDIGO), keys);
    }
}
