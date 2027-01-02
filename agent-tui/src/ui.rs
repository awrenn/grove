mod navigation;
pub mod state;
mod wizard;
pub(crate) use wizard::draw as draw_wizard;
mod field;
pub(crate) mod portrait;
mod wall;
use crate::events::Link;
use crate::model::*;
use ratatui::{prelude::*, widgets::Paragraph};
use std::collections::HashSet;

const BG: Color = Color::Rgb(15, 20, 32);
const PANEL: Color = Color::Rgb(25, 34, 51);
const SELECT: Color = Color::Rgb(39, 61, 83);
const INK: Color = Color::Rgb(225, 232, 245);
const MUTED: Color = Color::Rgb(142, 161, 188);
const MINT: Color = Color::Rgb(100, 231, 186);
const SKY: Color = Color::Rgb(121, 197, 255);
const GOLD: Color = Color::Rgb(255, 202, 115);
const ROSE: Color = Color::Rgb(255, 138, 151);

use crate::appearance::{Rgb, glyphs, seed};

fn avatar<'a>(
    uid: &str,
    agent: Option<&'a Agent>,
    portrait: bool,
) -> (&'a str, Color, std::borrow::Cow<'static, str>, Color) {
    let look = glyphs(
        uid,
        agent.map_or(&serde_json::Value::Null, |a| &a.appearance),
        portrait,
    );
    let color = |Rgb(r, g, b)| Color::Rgb(r, g, b);
    (
        look.eyes,
        color(look.tint),
        look.hat,
        color(look.accent.unwrap_or(look.tint)),
    )
}

fn phase_color(s: &str) -> Color {
    match s {
        "Running" => MINT,
        "Failed" | "Lost" | "Rejected" | "Deleting" => ROSE,
        "Idle" | "Succeeded" => MUTED,
        _ => GOLD,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Page {
    #[default]
    Tree,
    Runs,
    Field,
}

#[derive(Default)]
pub struct View {
    pub links: Vec<Link>,
    pub connected: Option<bool>,
    pub chat_bubble: Option<&'static str>,
    pub page: Page,
    meadow: field::Meadow,
    sidebar: bool,
    field_collapsed: bool,
    pub cave: bool,
    show_suspended: bool,
    outside: String,
    pub folded: HashSet<String>,
    pub selected: String,
    pub offset: usize,
}

impl View {
    pub fn toggle_sidebar(&mut self) {
        if self.page == Page::Field {
            self.field_collapsed = !self.field_collapsed
        } else {
            self.sidebar = !self.sidebar
        }
    }
    pub fn pulse(&mut self, link: Link) {
        self.links
            .retain(|old| old.source != link.source || old.destination != link.destination);
        self.links.insert(0, link);
        self.links.truncate(3);
    }
    pub fn toggle_suspended(&mut self, f: &Fleet) {
        self.show_suspended = !self.show_suspended;
        self.step(f, 0);
    }
    fn hidden<'a>(&self, f: &'a Fleet) -> HashSet<&'a str> {
        f.agents
            .iter()
            .filter(|a| !a.visible(self.show_suspended))
            .map(|a| a.uid.as_str())
            .collect()
    }
    fn residents<'a>(&self, f: &'a Fleet) -> impl Iterator<Item = &'a Agent> + use<'a> {
        let cave = self.cave;
        let show = self.show_suspended;
        f.agents
            .iter()
            .filter(move |a| a.sleeping() == cave && a.visible(show))
    }
    pub fn toggle_cave(&mut self, f: &Fleet) {
        if self.page != Page::Field {
            self.open(f, Page::Field);
        }
        if self.cave {
            self.selected = std::mem::take(&mut self.outside);
        } else {
            self.outside = self.selected.clone();
        }
        self.cave = !self.cave;
        self.step(f, 0);
    }
    fn ids<'a>(&self, f: &'a Fleet) -> Vec<&'a str> {
        if self.page == Page::Field {
            self.residents(f).map(|a| a.uid.as_str()).collect()
        } else if self.page == Page::Runs {
            let hidden = self.hidden(f);
            f.runs
                .iter()
                .filter(|r| !hidden.contains(r.agent.as_str()))
                .map(|r| r.uid.as_str())
                .collect()
        } else {
            f.filtered_tree(&self.folded, self.show_suspended)
                .iter()
                .map(|r| r.agent.uid.as_str())
                .collect()
        }
    }
    pub fn refresh(&mut self, f: &Fleet, chat_uid: Option<&str>) {
        if let Some(agent) = chat_uid
            .and_then(|uid| f.agent(uid))
            .filter(|a| a.visible(self.show_suspended))
        {
            self.open(f, Page::Field);
            if self.cave != agent.sleeping() {
                self.toggle_cave(f);
            }
            self.selected.clone_from(&agent.uid);
        } else {
            self.step(f, 0);
        }
    }
    pub fn step(&mut self, f: &Fleet, delta: isize) {
        let ids = self.ids(f);
        if ids.is_empty() {
            self.selected.clear();
            return;
        }
        let current = ids.iter().position(|id| *id == self.selected).unwrap_or(0);
        self.selected = ids[current.saturating_add_signed(delta).min(ids.len() - 1)].into();
    }
    pub fn switch(&mut self, f: &Fleet) {
        self.open(
            f,
            match self.page {
                Page::Tree => Page::Runs,
                Page::Runs => Page::Field,
                Page::Field => Page::Tree,
            },
        );
    }
    pub fn open(&mut self, f: &Fleet, page: Page) {
        if self.page == page {
            return;
        }
        if self.page == Page::Runs {
            self.selected = f
                .runs
                .iter()
                .find(|r| r.uid == self.selected)
                .map(|r| r.agent.clone())
                .unwrap_or_default();
        } else if page == Page::Runs {
            self.selected = f
                .runs
                .iter()
                .find(|r| r.agent == self.selected)
                .map(|r| r.uid.clone())
                .unwrap_or_default();
        }
        self.cave = false;
        self.page = page;
        if page == Page::Tree && !self.ids(f).contains(&self.selected.as_str()) {
            self.folded.clear();
        }
        self.offset = 0;
        self.step(f, 0);
    }
    pub fn fold(&mut self, f: &Fleet, collapse: Option<bool>) {
        if self.page != Page::Tree {
            return;
        }
        if let Some(row) = f
            .filtered_tree(&self.folded, self.show_suspended)
            .iter()
            .find(|r| r.agent.uid == self.selected)
        {
            let closed = self.folded.contains(&self.selected);
            if collapse == Some(true) && (closed || !row.has_children) {
                if f.agent(&row.agent.owner)
                    .is_some_and(|a| a.visible(self.show_suspended))
                {
                    self.selected = row.agent.owner.clone();
                }
            } else if collapse.unwrap_or(!closed) && row.has_children {
                self.folded.insert(self.selected.clone());
            } else {
                self.folded.remove(&self.selected);
            }
        }
    }
}

struct Canvas<'a> {
    buf: &'a mut Buffer,
    w: u16,
    h: u16,
}
impl Canvas<'_> {
    fn band(&mut self, y: u16, color: Color) {
        self.buf
            .set_style(Rect::new(0, y, self.w, 1), Style::new().bg(color));
    }
    fn text(&mut self, x: u16, y: u16, end: u16, s: &str, color: Color) {
        if y < self.h && x < end.min(self.w) {
            self.buf.set_stringn(
                x,
                y,
                s,
                (end.min(self.w) - x) as usize,
                Style::new().fg(color),
            );
        }
    }
}

pub fn draw(frame: &mut Frame, f: &Fleet, v: &mut View, target: &str, status: &str, error: bool) {
    draw_in(frame, frame.area(), f, v, target, status, error);
}

pub fn chat_layout(area: Rect) -> (Rect, Rect) {
    let width = (area.width / 5 * 2)
        .clamp(26, 78)
        .min(area.width.saturating_sub(29));
    let field = area.width - width;
    (
        Rect::new(0, 0, field, area.height),
        Rect::new(field, 0, width, area.height.saturating_sub(1)),
    )
}

pub fn chat_shortcuts(frame: &mut Frame, switch: bool) {
    let mut keys = vec![("Esc", "Close"), ("Enter", "Send")];
    if switch {
        keys.push(("Tab/Shift+Tab", "Thread"));
    }
    keys.push(("Pg↑↓", "Scroll"));
    shortcut_bar(frame, keys);
}

fn shortcuts(frame: &mut Frame, v: &View, f: &Fleet) {
    let mut entries = Vec::new();
    entries.extend([("↑↓", "Move"), ("Tab", "View")]);
    let selected = f.agent(&v.selected);
    let retired = selected.is_some_and(Agent::retired);
    if v.page != Page::Runs && !retired {
        entries.push(("m", "Chat"));
        entries.push(("u", "Resources"));
    }
    entries.push(("b", "Order"));
    entries.push((
        "S",
        if frame.area().width < 58 {
            if v.show_suspended { "Hide" } else { "Show" }
        } else if v.show_suspended {
            "Hide suspended/retired"
        } else {
            "Show suspended/retired"
        },
    ));
    if v.page != Page::Runs {
        if !retired {
            let suspended = selected.is_some_and(|a| a.state == "Suspended");
            entries.push(("s", if suspended { "Resume" } else { "Suspend" }));
            if selected.is_some_and(|a| a.name != "shepherd" && a.state != "Deleting") {
                entries.push(("R", "Retire"));
            }
            entries.push(("w", "Create subagent"));
        }
    } else {
        entries.push(("PgUp/PgDn", "History"));
    }
    entries.push(("z", if v.cave { "Exit" } else { "Cave" }));
    if v.page == Page::Tree {
        entries.push(("←→", "Fold"));
    }
    entries.extend([("r", "Refresh"), ("q", "Quit")]);
    shortcut_bar(frame, entries);
}
fn shortcut_bar(frame: &mut Frame, entries: Vec<(&str, &str)>) {
    let width = frame.area().width;
    let bar = Rect::new(0, frame.area().height - 1, width, 1);
    let mut spans = vec![Span::raw(" ")];
    let mut used = 1;
    let gap = if width >= 76 { "  " } else { " " };
    for (key, action) in entries {
        let len = key.chars().count() + 1 + action.len();
        if used + len > usize::from(width) {
            continue;
        }
        spans.push(Span::styled(key, Style::new().fg(MINT).bold()));
        spans.push(Span::styled(
            format!(" {action}{gap}"),
            Style::new().fg(INK),
        ));
        used += len + gap.len();
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).bg(PANEL), bar);
}

pub fn draw_in(
    frame: &mut Frame,
    area: Rect,
    f: &Fleet,
    v: &mut View,
    target: &str,
    status: &str,
    error: bool,
) {
    let h = area.height;
    let chat = area.width < frame.area().width;
    if frame.area().width < 48 || h < 10 {
        frame.render_widget(
            Paragraph::new("GROVE  ·  Need 48 × 10  ·  q quit").fg(GOLD),
            area,
        );
        return;
    }
    if !chat {
        shortcuts(frame, v, f);
    }
    let h = h - 1;
    let w = area.width;
    let hidden = v.hidden(f);
    let runs_in_view = f.runs.iter().filter(|r| !hidden.contains(r.agent.as_str()));
    let visible_runs = if v.page == Page::Runs {
        runs_in_view.clone().collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let rail = if v.page == Page::Field {
        if v.field_collapsed || w < 33 {
            0
        } else {
            (w / 3).clamp(15, 26)
        }
    } else if v.sidebar {
        w.saturating_sub(40).min(26)
    } else {
        0
    };
    let w = if rail >= 15 {
        let start = w - rail;
        let ids = v.ids(f);
        let at = ids
            .iter()
            .position(|id| *id == v.selected)
            .unwrap_or_default();
        let rows = usize::from(h - 3);
        let first = at
            .saturating_sub(rows / 2)
            .min(ids.len().saturating_sub(rows));
        let buf = frame.buffer_mut();
        buf.set_style(
            Rect::new(start, 0, rail, h),
            Style::new().bg(PANEL).fg(MUTED),
        );
        buf.set_stringn(
            start + 1,
            0,
            "↑↓  Order",
            rail as usize - 1,
            Style::new().fg(SKY).bold(),
        );
        for (i, id) in ids.iter().enumerate().skip(first).take(rows) {
            let name = if v.page == Page::Runs {
                visible_runs[i].name.as_str()
            } else {
                f.agent(id).map_or("", |a| a.name.as_str())
            };
            let name = if v.page == Page::Field && name.len() > usize::from(rail - 4) {
                field::short_name(name, usize::from(rail - 4))
            } else {
                name.to_owned()
            };
            let y = (i - first) as u16 + 2;
            let style = if i == at {
                Style::new().fg(GOLD).bg(SELECT).bold()
            } else {
                Style::new().fg(INK)
            };
            buf.set_style(Rect::new(start, y, rail, 1), style);
            buf.set_stringn(
                start,
                y,
                format!("{}{:>2} {}", if i == at { "›" } else { " " }, i + 1, name),
                rail as usize,
                style,
            );
        }
        w - rail
    } else {
        w
    };
    let area = Rect::new(0, 0, w, h);
    let mut c = Canvas {
        buf: frame.buffer_mut(),
        w,
        h,
    };
    c.buf.set_style(area, Style::new().bg(BG).fg(INK));
    c.band(0, PANEL);
    c.text(2, 0, 12, "◆ GROVE", MINT);
    if w >= 36 {
        c.text(12, 0, w - 25, target, MUTED);
        let live = runs_in_view.filter(|r| r.phase == "Running").count();
        c.text(
            w - 24,
            0,
            w,
            &format!(
                "{} agents   ● {} running",
                f.agents.len() - hidden.len(),
                live
            ),
            MINT,
        );
    }
    for (x, page, label) in [
        (2, Page::Tree, "1 Tree"),
        (11, Page::Runs, "2 Runs"),
        (20, Page::Field, "3 Field"),
    ] {
        c.text(x, 1, x + 8, label, if v.page == page { SKY } else { MUTED });
    }
    let runs = v.page == Page::Runs;

    let live_link = v
        .links
        .first()
        .and_then(|link| Some((f.agent(&link.source)?, f.agent(&link.destination)?)))
        .filter(|(a, b)| a.visible(v.show_suspended) && b.visible(v.show_suspended));
    if let Some((from, to)) = live_link {
        c.text(
            29,
            1,
            w,
            &format!("✦ {} → {}     ", from.name, to.name),
            GOLD,
        );
    } else {
        if !error {
            c.text(29, 1, 41, status, MUTED);
        }
        if let Some(ok) = v.connected {
            c.text(
                41,
                1,
                w,
                if ok { "● SSE" } else { "○ SSE offline" },
                if ok { MINT } else { GOLD },
            );
        }
    }
    if v.page == Page::Field {
        let residents = v.residents(f).collect::<Vec<_>>();
        v.meadow.cave = v.cave;
        v.meadow.show_suspended = v.show_suspended;
        v.meadow.chat_bubble = v.chat_bubble;
        v.meadow.draw(
            &mut c,
            f,
            &residents,
            &v.selected,
            &v.links,
            error.then_some(status),
        );
        return;
    }
    let tree = if runs {
        vec![]
    } else {
        f.filtered_tree(&v.folded, v.show_suspended)
    };
    let n = if runs { visible_runs.len() } else { tree.len() };
    let detail = if h >= 20 { 6 } else { 0 };
    let page = (h - 4 - detail) as usize;
    let index = if runs {
        visible_runs.iter().position(|r| r.uid == v.selected)
    } else {
        tree.iter().position(|r| r.agent.uid == v.selected)
    }
    .unwrap_or(0);
    v.offset = v
        .offset
        .min(index)
        .max((index + 1).saturating_sub(page))
        .min(n.saturating_sub(page));
    let extra = if w >= 110 {
        38
    } else if w >= 90 {
        30
    } else if w >= 70 {
        19
    } else {
        0
    };
    let state = w - extra - 13;
    let right = w - extra;
    let id_width = if w >= 88 { 10 } else { 0 };
    let id_x = state - id_width;
    let show_links = !runs && (!v.links.is_empty() || v.connected == Some(true));
    let end = if show_links { id_x - 8 } else { id_x };
    c.band(2, PANEL);
    if show_links {
        c.text(end, 2, id_x, "MAIL", GOLD);
    }
    c.text(id_x, 2, state, if runs { "RUN UID" } else { "UID" }, MUTED);
    c.text(
        3,
        2,
        state,
        if runs {
            "INVOCATION"
        } else {
            "AGENT  /  OWNER TREE"
        },
        MUTED,
    );
    c.text(state, 2, right, if runs { "PHASE" } else { "STATE" }, MUTED);
    c.text(right, 2, w, if runs { "AGENT" } else { "PROFILE" }, MUTED);
    if n == 0 {
        c.text(3, 4, w, "No resources to display", MUTED);
    }
    for (slot, i) in (v.offset..n).take(page).enumerate() {
        let y = 3 + slot as u16;
        if i == index {
            c.band(y, SELECT);
            c.text(0, y, 2, "▌", SKY);
        }
        let (uid, label, phase, info, x) = if runs {
            let r = visible_runs[i];
            (
                &r.agent,
                r.name.as_str(),
                r.phase.as_str(),
                f.agent(&r.agent).map_or("—", |a| a.name.as_str()),
                3,
            )
        } else {
            let row = &tree[i];
            let a = row.agent;
            let branch = &row.branch;
            let x = (branch.chars().count() as u16).min(end.saturating_sub(19)) + 2;
            c.text(2, y, x, branch, MUTED);
            let marker = if row.has_children {
                if v.folded.contains(&a.uid) {
                    "▸"
                } else {
                    "▾"
                }
            } else {
                " "
            };
            c.text(x, y, x + 1, marker, SKY);
            let phase = if a.state != "Enabled" {
                &a.state
            } else {
                f.runs
                    .iter()
                    .find(|r| r.agent == a.uid && r.active())
                    .map_or("Idle", |r| r.phase.as_str())
            };
            (&a.uid, a.name.as_str(), phase, a.profiles.as_str(), x + 2)
        };
        let (eyes, color, _, _) = avatar(uid, f.agent(uid), false);
        let eyes = if show_links {
            v.links
                .iter()
                .find_map(|link| {
                    let ms = link.at.elapsed().as_millis();
                    if link.source == *uid && ms < 450 {
                        Some("•o•")
                    } else if link.destination == *uid && (1200..2000).contains(&ms) {
                        Some("^ᴗ^")
                    } else {
                        None
                    }
                })
                .unwrap_or(eyes)
        } else {
            eyes
        };
        c.text(x, y, x + 5, &format!("[{eyes}]"), color);
        // Kubernetes names are ASCII. Keep both the prefix and generated suffix.
        let room = (end - x - 7) as usize;
        if label.is_ascii() && label.len() > room {
            let suffix = (room / 3).min(8);
            let shortened = format!(
                "{}…{}",
                &label[..room - suffix - 1],
                &label[label.len() - suffix..]
            );
            c.text(x + 6, y, end - 1, &shortened, INK);
        } else {
            c.text(x + 6, y, end - 1, label, INK);
        }
        let id = if runs { &visible_runs[i].uid } else { uid };
        c.text(id_x, y, id_x + id_width.saturating_sub(2), id, MUTED);
        c.text(state, y, right - 1, phase, phase_color(phase));
        c.text(right, y, w - 1, info, MUTED);
    }
    if show_links {
        let visible = &tree[v.offset..(v.offset + page).min(n)];
        let row = |uid: &str| {
            visible
                .iter()
                .position(|r| r.agent.uid == uid)
                .map(|i| i as u16 + 3)
        };
        for (lane, link) in v.links.iter().enumerate().rev() {
            if let (Some(from), Some(to)) = (row(&link.source), row(&link.destination)) {
                let ms = link.at.elapsed().as_millis();
                let color = if ms >= 3500 {
                    MUTED
                } else {
                    [GOLD, SKY, MINT][lane]
                };
                route(&mut c, end, from, to, 2 + 2 * lane as u16, ms, color);
            }
        }
    }
    if detail > 0 && n > 0 {
        let y = h - detail - 1;
        for i in y..h - 1 {
            c.band(i, PANEL);
        }
        let run = if runs {
            Some(visible_runs[index])
        } else {
            f.runs.iter().find(|r| r.agent == tree[index].agent.uid)
        };
        let uid = if runs {
            &visible_runs[index].agent
        } else {
            &tree[index].agent.uid
        };
        let a = f.agent(uid);
        let (eyes, color, hat, accent) = avatar(uid, f.agent(uid), false);
        for (i, line) in [
            hat.as_ref(),
            "▟█████▙",
            &format!("█ {eyes} █"),
            "▀█▄▄▄█▀",
            " ▀   ▀ ",
        ]
        .iter()
        .enumerate()
        {
            c.text(
                3,
                y + i as u16,
                11,
                line,
                if i == 0 { accent } else { color },
            );
        }
        let owner = a.map_or("—", |a| {
            if a.owner.is_empty() {
                "root"
            } else {
                f.agent(&a.owner).map_or("unresolved", |o| o.name.as_str())
            }
        });
        let name = a.map_or("Unresolved agent", |a| a.name.as_str());
        let mode = a.map(|a| a.runtime.as_str()).unwrap_or_default();
        let mut title = format!("{name}   /   {owner}");
        if !mode.is_empty() {
            title.push_str(&format!("   ·   {mode}"));
        }
        c.text(13, y, w, &title, color);
        c.text(13, y + 1, w, &format!("UID      {uid}"), MUTED);
        let count = f
            .runs
            .iter()
            .filter(|r| r.agent == *uid && r.active())
            .count();
        c.text(
            13,
            y + 2,
            w,
            &format!("Active   {count}    {}", a.map_or("", |a| &a.profiles)),
            INK,
        );
        if let Some(r) = run {
            c.text(
                13,
                y + 3,
                w,
                &format!("{}  {}  {}", r.phase, r.started, r.name),
                phase_color(&r.phase),
            );
        }
        let cron = f
            .schedules
            .get(uid)
            .map(|s| s.join(" · "))
            .unwrap_or_else(|| "—".into());
        c.text(13, y + 4, w, &format!("Cron     {cron}"), MUTED);
    }
    if error {
        c.band(h - 2, BG);
        c.text(1, h - 2, w, status, ROSE);
    }
    let pos = format!("{} / {n}", if n == 0 { 0 } else { index + 1 });
    if w >= 68 {
        c.text(w - 2 - pos.len() as u16, h - 1, w, &pos, MUTED);
    }
}

// Route in a dedicated column so hierarchy, names and state stay readable.
fn route(c: &mut Canvas, x: u16, from: u16, to: u16, width: u16, ms: u128, color: Color) {
    let top = from.min(to);
    let bottom = from.max(to);
    for y in top..=bottom {
        let corner = if y == top {
            "╮"
        } else if y == bottom {
            "╯"
        } else {
            "│"
        };
        c.text(x + width, y, x + width + 1, corner, color);
    }
    for row in [from, to] {
        c.text(x + 1, row, x + width, "──────", color);
    }
    c.text(x, from, x + 1, "●", color);
    c.text(x, to, x + 1, "◀", color);
    let length = width * 2 + bottom - top;
    if ms < 1200 {
        let step = (ms * u128::from(length) / 1200) as u16;
        let dx = width.min(step).min(length - step);
        let dy = step.saturating_sub(width).min(bottom - top);
        let y = if from < to { from + dy } else { from - dy };
        c.text(x + dx, y, x + dx + 1, "◆", INK);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use std::time::{Duration, Instant};

    #[test]
    fn tree_and_field_offer_one_chat_shortcut() {
        for page in [Page::Tree, Page::Field] {
            let view = View {
                page,
                ..Default::default()
            };
            for width in [48, 180] {
                let mut term = Terminal::new(TestBackend::new(width, 24)).unwrap();
                term.draw(|frame| shortcuts(frame, &view, &Fleet::default()))
                    .unwrap();
                let bar: String = term
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .collect();
                assert!(bar.contains("m Chat"));
                assert!(!bar.contains("Mail") && !bar.contains("M Live"));
            }
        }
    }

    #[test]
    fn retired_is_hidden_and_has_no_resume_or_chat_actions() {
        for state in ["Retiring", "Retired"] {
            let a = Agent {
                uid: "one".into(),
                name: "one".into(),
                state: state.into(),
                owner: String::new(),
                profiles: String::new(),
                runtime: String::new(),
                inactive: false,
                doodles: Default::default(),
                appearance: Default::default(),
            };
            assert!(a.sleeping() && !a.visible(false) && a.visible(true));
            let f = Fleet {
                agents: vec![a],
                ..Default::default()
            };
            let mut view = View::default();
            view.toggle_suspended(&f);
            assert_eq!(view.selected, "one");
            let mut term = Terminal::new(TestBackend::new(200, 24)).unwrap();
            term.draw(|frame| shortcuts(frame, &view, &f)).unwrap();
            let keys: String = term
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect();
            for action in ["m Chat", "s Resume", "s Suspend", "R Retire", "w Create"] {
                assert!(!keys.contains(action));
            }
        }
    }

    #[test]
    fn route_moves_in_both_directions() {
        for (from, to) in [(3, 7), (7, 3)] {
            let mut buf = Buffer::empty(Rect::new(0, 0, 12, 10));
            let mut c = Canvas {
                buf: &mut buf,
                w: 12,
                h: 10,
            };
            route(&mut c, 1, from, to, 2, 600, GOLD);
            assert_eq!(c.buf[(3, 5)].symbol(), "◆");
            assert_eq!(c.buf[(1, from)].symbol(), "●");
            assert_eq!(c.buf[(1, to)].symbol(), "◀");
        }
    }

    #[test]
    fn avatar_defaults_and_portrait_overrides() {
        let mut a = Agent {
            uid: "bird".into(),
            name: "bird".into(),
            owner: String::new(),
            state: "Enabled".into(),
            runtime: String::new(),
            profiles: String::new(),
            inactive: false,
            doodles: Default::default(),
            appearance: serde_json::json!({"avatar":{"expression":"cat","color":"mint","headpiece":"ears"},"portrait":{"color":"gold"}}),
        };
        assert_eq!(
            avatar("bird", Some(&a), false),
            ("•ω•", MINT, "▄     ▄".into(), MINT)
        );
        assert_eq!(
            avatar("bird", Some(&a), true),
            ("•ω•", GOLD, "▄     ▄".into(), GOLD)
        );
        a.appearance = serde_json::json!({"avatar":{"expression":"untrusted"}});
        assert_eq!(avatar("bird", Some(&a), true), avatar("bird", None, false));
    }

    #[test]
    fn folded_agents_do_not_draw_false_links() {
        let agent = |id: &str, owner: &str| Agent {
            uid: id.into(),
            name: id.into(),
            owner: owner.into(),
            state: "Enabled".into(),
            runtime: String::new(),
            appearance: Default::default(),
            doodles: Default::default(),
            profiles: String::new(),
            inactive: false,
        };
        let fleet = Fleet {
            agents: vec![agent("a", ""), agent("b", "a"), agent("c", "")],
            ..Default::default()
        };
        let mut v = View::default();
        v.pulse(Link {
            id: 7,
            source: "a".into(),
            destination: "b".into(),
            at: Instant::now() - Duration::from_secs(2),
        });
        for width in [48, 70, 88, 110] {
            for folded in [false, true] {
                v.folded.clear();
                if folded {
                    v.folded.insert("a".into());
                }
                let mut term = Terminal::new(TestBackend::new(width, 24)).unwrap();
                term.draw(|frame| draw(frame, &fleet, &mut v, "cluster", "live", false))
                    .unwrap();
                let text: String = term
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .collect();
                assert_eq!(text.contains("◀"), !folded);
                assert!(text.contains("a → b"));
            }
        }
    }
}
