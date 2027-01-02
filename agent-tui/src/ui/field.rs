//! A cell is roughly twice as tall as it is wide. Keep continuous positions
//! between frames, then check the actual terminal footprints before moving.
use super::*;
use std::time::Instant;

const GRASS: Color = Color::Rgb(15, 40, 47);
const LEAF: Color = Color::Rgb(43, 99, 90);
const STEM: Color = Color::Rgb(30, 74, 69);
const DUSK: Color = Color::Rgb(18, 30, 51);

#[derive(Default)]
pub(super) struct Meadow {
    pub cave: bool,
    pub(super) show_suspended: bool,
    pub(super) chat_bubble: Option<&'static str>,
    last: Option<Instant>,
    time: f32,
    wall_since: Option<Instant>,
    size: (u16, u16, u16),
    friends: Vec<Friend>,
}

struct Friend {
    uid: String,
    x: f32,
    y: f32,
    phase: f32,
    asleep: bool,
    work: Option<Work>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Work {
    Typing,
    Reading,
    Juggling,
    Singing,
}

impl Work {
    fn random() -> Self {
        use rand::seq::SliceRandom;
        *[Self::Typing, Self::Reading, Self::Juggling, Self::Singing]
            .choose(&mut rand::thread_rng())
            .unwrap()
    }

    // Stay inside the sprite footprint, leaving the hat and message row clear.
    fn draw(self, c: &mut Canvas, x: u16, y: u16, roomy: bool, t: f32) {
        let frame = (t * 5.) as usize % 8;
        if !roomy {
            let glyph = match self {
                Self::Typing => ["▥", "▤"],
                Self::Reading => ["◧", "◨"],
                Self::Juggling => ["●", "○"],
                Self::Singing => ["♪", "♫"],
            };
            c.text(x + 5, y, x + 6, glyph[frame / 4], GOLD);
            return;
        }
        match self {
            Self::Typing => {
                c.text(x - 3, y + 1, x + 4, "╰▥▥▥▥▥╯", SKY);
                let key = x - 2 + [0, 3, 1, 2, 4, 1, 3, 2][frame];
                c.text(key, y + 1, key + 1, "▀", GOLD);
            }
            Self::Reading => {
                let book = ["╰──┴──╯", "╰──┴─╱╯", "╰──┴╱─╯", "╰─╲┴──╯"];
                c.text(x - 3, y + 1, x + 4, book[frame / 2], GOLD);
            }
            Self::Juggling => {
                for (offset, color) in [(0, ROSE), (3, GOLD), (6, SKY)] {
                    let (dx, lift) = [
                        (0, 0),
                        (1, 1),
                        (3, 2),
                        (6, 2),
                        (9, 2),
                        (11, 1),
                        (12, 0),
                        (11, 0),
                        (1, 0),
                    ][((t * 7.) as usize + offset) % 9];
                    let col = x - 6 + dx;
                    c.text(col, y - lift, col + 1, "●", color);
                }
            }
            Self::Singing => {
                for (col, beat, note, color) in [
                    (x - 6, frame, "♪", SKY),
                    (x + 6, (frame + 4) % 8, "♫", ROSE),
                ] {
                    c.text(col, y - beat as u16 / 3, col + 1, note, color);
                }
            }
        }
    }
}

impl Friend {
    fn pos(&self) -> (u16, u16) {
        (self.x.round() as u16, self.y.round() as u16)
    }
}

#[derive(Clone, Copy)]
struct Field {
    width: u16,
    top: u16,
    bottom: u16,
    stride: u16,
    height: u16,
}

impl Field {
    fn new(w: u16, h: u16, count: usize) -> Self {
        let mut field = Self {
            width: w,
            top: if h >= 27 { 6 } else { 3 },
            bottom: h - 1,
            stride: 15,
            height: 5,
        };
        if field.capacity() < count + count / 4 || h < 15 {
            field.top = 3;
            field.height = 3;
            field.stride = 11;
        }
        field
    }
    fn capacity(self) -> usize {
        usize::from(self.width / self.stride) * usize::from((self.bottom - self.top) / self.height)
    }
    fn roomy(self) -> bool {
        self.height == 5
    }
    fn spawn(self, agents: &[&Agent]) -> Vec<Friend> {
        let cols = self.width / self.stride;
        let rows = (self.bottom - self.top) / self.height;
        let mut slots: Vec<_> = (0..self.capacity()).collect();
        agents
            .iter()
            .map(|agent| {
                let h = seed(&agent.uid);
                let idx = slots.swap_remove(h as usize % slots.len());
                let col = idx % cols as usize;
                let row = idx / cols as usize;
                let x = (col as f32 + 0.5) * self.width as f32 / cols as f32 - 0.5;
                let y = self.top as f32
                    + (row as f32 + 0.5) * (self.bottom - self.top) as f32 / rows as f32
                    - self.height as f32 / 2.;
                Friend {
                    uid: agent.uid.clone(),
                    x,
                    y,
                    asleep: false,
                    work: None,
                    phase: (h % 10007) as f32 / 113.,
                }
            })
            .collect()
    }
    fn overlaps(self, a: (u16, u16), b: (u16, u16)) -> bool {
        a.0.abs_diff(b.0) < self.stride && a.1.abs_diff(b.1) < self.height
    }
}

impl Meadow {
    fn advance(&mut self, field: Field, links: &[Link], dt: f32) {
        self.time += dt;
        for i in 0..self.friends.len() {
            let p = &self.friends[i];
            if p.asleep || p.work.is_some() {
                continue;
            }
            let peer = links.iter().find_map(|e| {
                let id = if e.source == p.uid {
                    &e.destination
                } else if e.destination == p.uid {
                    &e.source
                } else {
                    return None;
                };
                self.friends.iter().find(|other| &other.uid == id)
            });
            let t = self.time + p.phase;
            let (vx, vy) = if let Some(other) = peer {
                let dx = other.x - p.x;
                let dy = (other.y - p.y) * 2.;
                let speed = 18. / dx.hypot(dy).max(18.);
                (dx * speed, dy * speed / 2.)
            } else {
                // Meander in slow arcs, taking independent rests.
                let bearing = t * 0.53 + (t * 0.93).sin() + p.phase;
                let speed = if (t * 1.37).sin() < -0.55 { 0. } else { 3.8 };
                (bearing.cos() * speed, bearing.sin() * speed / 2.)
            };
            let half = (field.stride / 2) as f32;
            let x = (p.x + vx * dt).clamp(half, field.width as f32 - half - 1.);
            let y = (p.y + vy * dt).clamp(field.top as f32, (field.bottom - field.height) as f32);
            // Slide along an occupied footprint instead of crossing it.
            for (nx, ny) in [(x, y), (x, p.y), (p.x, y)] {
                let cell = (nx.round() as u16, ny.round() as u16);
                if self
                    .friends
                    .iter()
                    .enumerate()
                    .all(|(j, q)| i == j || !field.overlaps(cell, q.pos()))
                {
                    self.friends[i].x = nx;
                    self.friends[i].y = ny;
                    break;
                }
            }
        }
    }

    pub(super) fn draw(
        &mut self,
        c: &mut Canvas,
        f: &Fleet,
        residents: &[&Agent],
        selected: &str,
        links: &[Link],
        error: Option<&str>,
    ) {
        let field = Field::new(c.w, c.h, residents.len());
        let mut field = field;
        if c.h >= 14 {
            field.top = field.top.max(5);
        }
        let show = self.show_suspended;
        let agents_in_view = f.agents.iter().filter(|a| a.visible(show));
        let wall = self.cave
            && c.w >= 16
            && field.bottom >= 12 + field.height
            && agents_in_view.clone().any(|a| !a.doodles.is_empty());
        if wall {
            field.top = 12;
        } else {
            self.wall_since = None;
        }
        let cap = field.capacity();
        let current = residents
            .iter()
            .position(|a| a.uid == selected)
            .unwrap_or(0);
        let start = current / cap * cap;
        let agents = &residents[start..residents.len().min(start + cap)];
        if self.size != (c.w, c.h, field.top)
            || !self
                .friends
                .iter()
                .map(|p| &p.uid)
                .eq(agents.iter().map(|a| &a.uid))
        {
            self.friends = field.spawn(agents);
            self.size = (c.w, c.h, field.top);
        }
        // A scheduled invocation and its resident can be running together.
        let mut running = std::collections::HashMap::new();
        for run in f.runs.iter().filter(|r| r.phase == "Running") {
            *running.entry(run.agent.as_str()).or_insert(false) |=
                run.activity.as_deref() == Some("Busy");
        }
        for p in &mut self.friends {
            let busy = running.get(p.uid.as_str());
            p.asleep = self.cave || busy.is_none();
            if !self.cave && busy == Some(&true) {
                p.work.get_or_insert_with(Work::random);
            } else {
                p.work = None;
            }
        }
        let now = Instant::now();
        let dt = self
            .last
            .replace(now)
            .map_or(0., |last| now.duration_since(last).as_secs_f32().min(0.15));
        if !self.cave {
            self.advance(field, links, dt);
        }
        if self.cave {
            for y in 2..field.bottom {
                c.band(y, Color::Rgb(31, 26, 47));
            }
            for x in (0..c.w).step_by(3) {
                c.text(x, 2, c.w, "▀▼▀", Color::Rgb(86, 72, 114));
                if !wall && field.top >= 5 && x % 4 == 0 {
                    c.text(x + 1, 3, c.w, "╹", MUTED);
                }
            }
            if wall {
                super::wall::draw(
                    c,
                    agents_in_view,
                    now.duration_since(*self.wall_since.get_or_insert(now)),
                );
            }
            let title = if c.w < 20 {
                format!(" Cave · {} ", residents.len())
            } else {
                format!(" Sleeping cave · {} ", residents.len())
            };
            c.text(1, 2, c.w, &title, GOLD);
        } else {
            scenery(c, field, self.time);
            let count = agents_in_view.count() - residents.len();
            if c.w < 32 {
                c.text(1, 2, c.w, &format!("◢█∩█◣ Cave {count}"), GOLD);
            } else if field.top >= 5 {
                c.text(2, field.top - 3, c.w, "    ▄███▄    ", MUTED);
                c.text(2, field.top - 2, c.w, "  ▄██▀ ▀██▄  ", MUTED);
                c.text(2, field.top - 1, c.w, " ◢██▌   ▐██◣ ", MUTED);
                c.text(
                    16,
                    field.top - 2,
                    c.w,
                    &format!("Cave · {count} asleep"),
                    GOLD,
                );
            } else {
                c.text(2, 2, c.w, &format!("◢█∩█◣  z Cave · {count} asleep"), GOLD);
            }
        }
        for link in links.iter().rev() {
            let locate = |uid: &str| self.friends.iter().find(|p| p.uid == uid).map(Friend::pos);
            if let (Some(a), Some(b)) = (locate(&link.source), locate(&link.destination)) {
                path(c, a, b, link.at.elapsed().as_secs_f32());
            }
        }
        for (p, a) in self.friends.iter().zip(agents) {
            let active = links
                .iter()
                .find(|e| e.source == a.uid || e.destination == a.uid);
            let role = active.map(|e| (e.source == a.uid, e.at.elapsed().as_secs_f32()));
            let (x, y) = p.pos();
            let t = self.time + p.phase;
            let hop = !p.asleep
                && p.work.is_none()
                && field.roomy()
                && ((t * 4.3).sin() > 0.74 || role.is_some_and(|(_, age)| age < 0.35));
            let face_y = y + if field.roomy() { 2 - u16::from(hop) } else { 1 };
            let (eyes, tint, hat, accent) = avatar(&p.uid, Some(a), false);
            let accent = if p.asleep { MUTED } else { accent };
            let tint = if p.asleep { MUTED } else { tint };
            let eyes = match role {
                _ if p.asleep => "–ᴗ–",
                Some((true, age)) if age < 1.8 => "•o•",
                Some((false, age)) if (1.3..3.).contains(&age) => "^ᴗ^",
                _ if t.rem_euclid(5.1) < 0.17 => "–ᴗ–",
                _ => eyes,
            };
            if field.roomy() {
                c.text(x - 3, face_y - 1, x + 4, &hat, accent);
                let feet = if p.asleep {
                    " ▀▀ ▀▀ "
                } else if hop {
                    " ▀   ▀ "
                } else if (t * 6.).sin() > 0. {
                    " ▀▀ ▀  "
                } else {
                    "  ▀ ▀▀ "
                };
                c.text(x - 3, face_y + 1, x + 4, feet, tint);
            } else {
                c.text(x - 3, y, x + 4, &hat, accent);
            }
            let sides = if a.uid == selected {
                ("›▐", "▌‹")
            } else {
                (" ▐", "▌ ")
            };
            c.text(
                x - 4,
                face_y,
                x + 5,
                &format!("{} {eyes} {}", sides.0, sides.1),
                tint,
            );
            c.buf.set_style(
                Rect::new(x - 2, face_y, 5, 1),
                Style::new().fg(BG).bg(tint).bold(),
            );
            if let Some(work) = p.work {
                work.draw(c, x, face_y, field.roomy(), t);
            }
            if let Some(badge) = self.chat_bubble.filter(|_| a.uid == selected) {
                c.text(x, face_y - 1, x + 5, badge, GOLD);
            } else if p.asleep {
                c.text(x + 2, face_y - 1, x + 5, "zZ", SKY);
            } else if let Some((sending, age)) = role {
                let badge = if active.is_some_and(|e| e.destination.starts_with("human:")) {
                    "( ✉ )"
                } else if sending {
                    "(···)"
                } else if age >= 1.3 {
                    "( ! )"
                } else {
                    "( · )"
                };
                c.text(x, face_y - 1, x + 5, badge, GOLD);
            }
            let name = short_name(&a.name, usize::from(field.stride - 3));
            let left = x - (name.chars().count() / 2) as u16;
            let line = y + field.height - 1;
            c.text(
                left - 1,
                line,
                c.w,
                &" ".repeat(name.chars().count() + 2),
                GRASS,
            );
            c.text(
                left,
                line,
                c.w,
                &name,
                if selected == a.uid { GOLD } else { INK },
            );
            if p.work.is_some() {
                c.text(left - 1, line, left, "✦", GOLD);
            } else if !p.asleep {
                c.text(left - 1, line, left, "●", MINT);
            }
        }
        if residents.is_empty() {
            c.text(
                2,
                field.top,
                c.w,
                if self.cave {
                    "Cave is empty"
                } else {
                    "No agents outside"
                },
                MUTED,
            );
        }
        c.band(c.h - 1, PANEL);
        if let Some(msg) = error {
            c.text(1, c.h - 1, c.w, msg, ROSE);
        } else if let Some(a) = residents.get(current) {
            let state = if a.inactive && !a.retired() && a.state != "Suspended" {
                "Idle 30m+"
            } else {
                &a.state
            };
            let detail = match self.friends[current - start].work {
                Some(work) => format!("{}    Busy · {work:?}    {}", a.name, a.profiles),
                None => format!("{}    {}    {}", a.name, state, a.profiles),
            };
            c.text(
                2,
                c.h - 1,
                if residents.len() > cap {
                    c.w - 13
                } else {
                    c.w - 1
                },
                &detail,
                GOLD,
            );
            if residents.len() > cap {
                c.text(
                    c.w - 11,
                    c.h - 1,
                    c.w,
                    &format!("{}/{}", start / cap + 1, residents.len().div_ceil(cap)),
                    SKY,
                );
            }
        }
    }
}

pub(super) fn short_name(name: &str, max: usize) -> String {
    if let Some(tail) = name.strip_prefix("child-") {
        return format!(
            "{}·{}",
            if max >= 10 { "child" } else { "kid" },
            tail.chars().take(4).collect::<String>()
        );
    }
    if name.len() <= max {
        return name.into();
    }
    if let Some(short) = name.strip_prefix("chat-") {
        return format!("@{}", short.chars().take(max - 1).collect::<String>());
    }
    if let Some((_, suffix)) = name.split_once('-')
        && suffix.len() <= max
    {
        return suffix.replace('-', " ");
    }
    format!("{}…", name.chars().take(max - 1).collect::<String>())
}

fn path(c: &mut Canvas, a: (u16, u16), b: (u16, u16), age: f32) {
    // For stacked friends take the path around their nameplates.
    let stacked = a.0.abs_diff(b.0) < 15;
    let side = if a.0.max(b.0) + 12 < c.w { 1. } else { -1. };
    let sign = if b.0 > a.0 { 1. } else { -1. };
    let start = a.0 as f32 + 5. * if stacked { side } else { sign };
    let finish = b.0 as f32 + 5. * if stacked { side } else { -sign };
    let steps = (a.0.abs_diff(b.0) as usize)
        .max(a.1.abs_diff(b.1) as usize * 2)
        .max(12);
    let point = |t: f32| {
        let arc = (std::f32::consts::PI * t).sin();
        let dx = if stacked { side * 6. * arc } else { 0. };
        let dy = if stacked { 0. } else { -1.8 * arc };
        let x = start + (finish - start) * t + dx;
        let y = a.1 as f32 + (b.1 as f32 - a.1 as f32) * t + 1. + dy;
        (x.round() as u16, y.round() as u16)
    };
    let tint = if age < 3. { GOLD } else { LEAF };
    for i in (0..steps).step_by(2) {
        let (x, y) = point(i as f32 / steps as f32);
        c.text(x, y, x + 1, "·", tint);
    }
    let (x, y) = point(1.);
    c.text(
        x,
        y,
        x + 1,
        if finish < b.0 as f32 { "▸" } else { "◂" },
        tint,
    );
    if age < 1.5 {
        let (x, y) = point(age / 1.5);
        c.text(x, y, x + 1, "◆", GOLD);
    }
}

fn scenery(c: &mut Canvas, field: Field, time: f32) {
    let w = c.w;
    for y in 2..field.bottom {
        c.band(y, if y < field.top - 1 { DUSK } else { GRASS });
    }
    if field.top > 3 {
        // Far hills and a staggered pine silhouette along the horizon.
        for x in 0..w {
            let d = x as f32;
            if x % 19 == 3 {
                c.text(x, 2, w, "✧", MUTED);
            }
            if x % 13 == 8 {
                c.text(x, 3, w, "·", SKY);
            }
            let hill = (d * 0.105).cos() + (d * 0.33).sin() * 0.4;
            c.text(
                x,
                4,
                w,
                if hill > 0.7 {
                    "█"
                } else if hill > 0. {
                    "▄"
                } else {
                    " "
                },
                Color::Rgb(33, 58, 80),
            );
            c.text(x, 5, w, "▀", Color::Rgb(33, 58, 80));
        }
        for x in (0..w - 4).step_by(5) {
            let tall = (x / 5) % 3 == 0;
            if (x / 5) % 7 == 3 || (x / 5) % 7 == 4 {
                continue;
            }
            let col = if tall { LEAF } else { STEM };
            if tall {
                c.text(x + 2, 3, w, "▲", col);
            }
            c.text(x + 1, 4, w, if tall { "◢█◣" } else { " ▲ " }, col);
            c.text(
                x,
                5,
                w,
                if tall {
                    "◢███◣"
                } else {
                    " ◢█◣ "
                },
                col,
            );
        }
        c.text(w - 14, 2, w, "☾", GOLD);
    }
    for y in field.top..field.bottom {
        for x in 0..w {
            let mut n = (u32::from(y) * 65536 + u32::from(x)).wrapping_mul(2654435761);
            n = (n ^ (n >> 16)).wrapping_mul(0x7feb352d);
            let (s, color) = match (n >> 16) % 181 {
                0 => ("✿", Color::Rgb(205, 125, 139)),
                1 => (
                    "✧",
                    if (time * 2. + (n % 73) as f32).sin() > 0.72 {
                        GOLD
                    } else {
                        STEM
                    },
                ),
                2..=4 => ("ˇ", LEAF),
                5..=9 => ("·", STEM),
                _ => continue,
            };
            c.text(x, y, w, s, color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn fleet(n: usize) -> Fleet {
        Fleet {
            agents: (0..n)
                .map(|i| Agent {
                    uid: i.to_string(),
                    name: format!("agent-with-long-name-{i}"),
                    owner: String::new(),
                    runtime: String::new(),
                    appearance: Default::default(),
                    doodles: Default::default(),
                    profiles: String::new(),
                    inactive: false,
                    state: "Enabled".into(),
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn cave_wall_rotates_awake_artists_and_reserves_sleeping_space() {
        let mut f = fleet(4);
        for (i, a) in f.agents.iter_mut().enumerate() {
            a.name = format!("artist-{i}");
            a.doodles.insert("moon".into(), "rb/gy".into());
        }
        f.agents[3].inactive = true;
        let mut v = View::default();
        v.open(&f, Page::Field);
        v.toggle_cave(&f);
        let mut term = Terminal::new(TestBackend::new(48, 24)).unwrap();
        let mut render = |v: &mut View| {
            term.draw(|frame| draw(frame, &f, v, "", "live", false))
                .unwrap();
            let cells = &term.backend().buffer().content;
            assert!(cells.iter().any(|c| c.symbol() == "▀"
                && c.fg == Color::Rgb(207, 59, 74)
                && c.bg == Color::Rgb(35, 148, 105)));
            cells[480..512]
                .iter()
                .map(|c| c.symbol())
                .collect::<String>()
        };
        assert!(render(&mut v).contains("artist-0"));
        assert_eq!(v.meadow.friends.len(), 1);
        assert!(v.meadow.friends[0].y >= 12.);
        v.meadow.wall_since = Some(Instant::now() - std::time::Duration::from_secs(10));
        assert!(render(&mut v).contains("artist-2"));
        for height in 10..25 {
            let mut small = Terminal::new(TestBackend::new(48, height)).unwrap();
            small
                .draw(|frame| draw(frame, &f, &mut v, "", "live", false))
                .unwrap();
            assert_eq!(v.meadow.friends.len(), 1);
        }
    }

    #[test]
    fn pending_bubble_survives_wake_without_a_recent_event() {
        let mut f = fleet(1);
        let mut v = View::default();
        v.open(&f, Page::Field);
        v.refresh(&f, Some("0"));
        v.chat_bubble = Some("(·· )");
        let mut term = Terminal::new(TestBackend::new(110, 34)).unwrap();
        let mut render = |f: &Fleet, v: &mut View| {
            term.draw(|frame| draw(frame, f, v, "", "live", false))
                .unwrap();
            term.backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect::<String>()
        };
        assert!(render(&f, &mut v).contains("(·· )"));
        f.runs.push(crate::model::Run {
            uid: "r".into(),
            name: "run".into(),
            agent: "0".into(),
            phase: "Running".into(),
            activity: Some("Busy".into()),
            started: String::new(),
        });
        assert!(render(&f, &mut v).contains("(·· )"));
        v.chat_bubble = None;
        v.pulse(Link {
            id: 7,
            source: "0".into(),
            destination: "human:alice".into(),
            at: Instant::now(),
        });
        let screen = render(&f, &mut v);
        assert!(screen.contains("( ✉ )"));
        assert!(!screen.contains("(···)"));
    }

    #[test]
    fn recently_idle_agent_sleeps_in_place_until_running() {
        let mut f = fleet(1);
        let mut v = View::default();
        v.open(&f, Page::Field);
        let mut term = Terminal::new(TestBackend::new(110, 34)).unwrap();
        term.draw(|frame| draw(frame, &f, &mut v, "", "live", false))
            .unwrap();
        assert!(!v.cave);
        let p = &v.meadow.friends[0];
        assert!(p.asleep);
        let pos = p.pos();
        for _ in 0..50 {
            v.meadow.advance(Field::new(110, 34, 1), &[], 0.1);
        }
        assert_eq!(pos, v.meadow.friends[0].pos());
        f.runs.push(crate::model::Run {
            uid: "r".into(),
            name: "run".into(),
            agent: "0".into(),
            phase: "Running".into(),
            activity: None,
            started: String::new(),
        });
        term.draw(|frame| draw(frame, &f, &mut v, "", "live", false))
            .unwrap();
        assert!(!v.meadow.friends[0].asleep);
    }

    #[test]
    fn busy_resident_animates_alongside_schedule_until_idle() {
        let mut f = fleet(2);
        let mut v = View::default();
        v.open(&f, Page::Field);
        let mut term = Terminal::new(TestBackend::new(110, 34)).unwrap();
        let mut render = |f: &Fleet, v: &mut View| {
            term.draw(|frame| draw(frame, f, v, "", "live", false))
                .unwrap();
            assert!(v.meadow.friends[1].work.is_none());
            v.meadow.friends[0].work
        };
        for uid in ["resident", "schedule"] {
            f.runs.push(crate::model::Run {
                uid: uid.into(),
                name: uid.into(),
                agent: "0".into(),
                phase: "Running".into(),
                activity: None,
                started: String::new(),
            });
        }
        assert_eq!(render(&f, &mut v), None);
        f.runs[0].activity = Some("Busy".into());
        let work = render(&f, &mut v).unwrap();
        f.runs.reverse();
        assert_eq!(render(&f, &mut v), Some(work));
        for state in ["Idle", "Unknown"] {
            f.runs[1].activity = Some(state.into());
            assert_eq!(render(&f, &mut v), None);
            assert!(!v.meadow.friends[0].asleep);
        }
        f.runs[1].phase = "Lost".into();
        f.runs[1].activity = Some("Busy".into());
        assert_eq!(render(&f, &mut v), None);
    }

    #[test]
    fn props_animate_without_touching_faces_bubbles_or_names() {
        for roomy in [true, false] {
            for work in [Work::Typing, Work::Reading, Work::Juggling, Work::Singing] {
                let mut frames = std::collections::HashSet::new();
                for i in 0..20 {
                    let mut buf = Buffer::empty(Rect::new(0, 0, 19, 6));
                    let mut c = Canvas {
                        buf: &mut buf,
                        w: 19,
                        h: 6,
                    };
                    work.draw(&mut c, 9, 3, roomy, i as f32 / 10.);
                    for (index, cell) in buf.content.iter().enumerate() {
                        if cell.symbol() == " " {
                            continue;
                        }
                        let dx = (index % 19).abs_diff(9);
                        let row = index / 19;
                        if roomy {
                            assert!(dx <= 7 && (1..=4).contains(&row));
                            assert!(row == 1 || row == 4 || dx > 4);
                        } else {
                            assert!(dx == 5 && row == 3);
                        }
                    }
                    frames.insert(buf.content.iter().map(|c| c.symbol()).collect::<String>());
                }
                assert!(frames.len() > 1, "{work:?}");
            }
        }
    }

    #[test]
    fn motion_respects_boundaries_and_neighbours() {
        let f = fleet(15);
        for (w, h) in [(48, 10), (80, 24), (104, 29), (128, 36)] {
            let field = Field::new(w, h, 15);
            let mut m = Meadow {
                friends: field.spawn(
                    &f.agents
                        .iter()
                        .take(field.capacity().min(15))
                        .collect::<Vec<_>>(),
                ),
                ..Default::default()
            };
            let links = [Link {
                id: 7,
                source: "0".into(),
                destination: "1".into(),
                at: Instant::now(),
            }];
            for step in 0..180 {
                m.advance(field, if step < 50 { &links } else { &[] }, 0.1);
                for (i, p) in m.friends.iter().enumerate() {
                    let (x, y) = p.pos();
                    assert!(x >= field.stride / 2 && x + field.stride / 2 < w);
                    assert!(y >= field.top && y + field.height <= field.bottom);
                    assert!(
                        !m.friends[..i]
                            .iter()
                            .any(|q| field.overlaps(p.pos(), q.pos()))
                    );
                }
            }
        }
    }

    #[test]
    fn real_link_moves_the_pair_together_and_draws_packet() {
        let f = fleet(2);
        let field = Field::new(110, 34, 2);
        let mut m = Meadow {
            friends: field.spawn(&f.agents.iter().collect::<Vec<_>>()),
            ..Default::default()
        };
        m.friends[0].x = 10.;
        m.friends[1].x = 100.;
        let links = [Link {
            id: 7,
            source: "0".into(),
            destination: "1".into(),
            at: Instant::now(),
        }];
        m.advance(field, &links, 0.1);
        assert!(m.friends[0].x > 10. && m.friends[1].x < 100.);
        let mut buf = Buffer::empty(Rect::new(0, 0, 110, 34));
        let mut c = Canvas {
            buf: &mut buf,
            w: 110,
            h: 34,
        };
        path(&mut c, (10, 9), (100, 9), 0.75);
        assert_eq!(c.buf[(55, 8)].symbol(), "◆");
        path(&mut c, (20, 8), (20, 14), 0.75);
        assert_eq!(c.buf[(31, 12)].symbol(), "◆");
        path(&mut c, (103, 14), (103, 8), 0.75);
        assert_eq!(c.buf[(92, 12)].symbol(), "◆");
    }

    #[test]
    fn open_chat_follows_its_agent_between_cave_and_field() {
        let mut f = fleet(25);
        f.agents[1].inactive = true;
        f.agents[24].inactive = true;
        let mut v = View::default();
        v.refresh(&f, Some("24"));
        assert!(v.cave);
        assert_eq!(v.selected, "24");

        f.agents[1].inactive = false;
        v.refresh(&f, Some("24"));
        assert!(v.cave);
        assert_eq!(v.selected, "24");

        f.agents[24].inactive = false;
        v.refresh(&f, Some("24"));
        assert!(!v.cave);
        assert_eq!(v.selected, "24");
        let mut term = Terminal::new(TestBackend::new(64, 15)).unwrap();
        term.draw(|frame| {
            let (field, _) = chat_layout(frame.area());
            draw_in(frame, field, &f, &mut v, "", "live", false);
        })
        .unwrap();
        assert!(v.meadow.friends.iter().any(|p| p.uid == "24"));

        f.agents[24].inactive = true;
        v.refresh(&f, Some("24"));
        assert!(v.cave);
        assert_eq!(v.selected, "24");

        // Closing chat leaves navigation under the user's control.
        f.agents[24].inactive = false;
        v.refresh(&f, None);
        assert!(v.cave);
        assert!(v.selected.is_empty());
    }

    #[test]
    fn suspended_filter_keeps_idle_agents_children_and_run_selection() {
        let mut f = fleet(3);
        f.agents[0].state = "Suspended".into();
        f.agents[1].owner = "0".into();
        f.agents[2].inactive = true;
        for uid in ["0", "1"] {
            f.runs.push(crate::model::Run {
                uid: format!("run-{uid}"),
                name: format!("job-{uid}"),
                agent: uid.into(),
                phase: "Running".into(),
                activity: None,
                started: String::new(),
            });
        }
        let mut v = View::default();
        v.refresh(&f, None);
        assert_eq!(v.ids(&f), ["1", "2"]);
        v.fold(&f, Some(true));
        assert_eq!(v.selected, "1");
        v.open(&f, Page::Runs);
        v.toggle_sidebar();
        assert_eq!(v.ids(&f), ["run-1"]);
        let mut term = Terminal::new(TestBackend::new(110, 32)).unwrap();
        term.draw(|frame| draw(frame, &f, &mut v, "", "live", false))
            .unwrap();
        let text = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(!text.contains("job-0"));
        assert!(text.contains("› 1 job-1"));
        assert!(text.contains("2 agents   ● 1 running"));
        v.toggle_suspended(&f);
        assert_eq!(v.ids(&f), ["run-0", "run-1"]);
        assert_eq!(v.selected, "run-1");
        v.toggle_cave(&f);
        assert_eq!(v.ids(&f), ["0", "2"]);
        v.toggle_suspended(&f);
        assert_eq!(v.ids(&f), ["2"]);
        assert_eq!(v.selected, "2");
        f.agents[2].state = "Suspended".into();
        v.refresh(&f, None);
        assert!(v.selected.is_empty());
        f.agents[0].state = "Enabled".into();
        v.open(&f, Page::Tree);
        assert_eq!(v.ids(&f), ["0", "1"]);
    }

    #[test]
    fn sleeping_agents_have_their_own_order() {
        let mut f = fleet(5);
        f.agents[1].state = "Suspended".into();
        f.agents[4].state = "Suspended".into();
        let mut v = View::default();
        v.toggle_suspended(&f);
        v.open(&f, Page::Field);
        v.step(&f, 1);
        assert_eq!(v.selected, "2");
        for size in [(48, 10), (64, 14), (100, 30)] {
            let mut term = Terminal::new(TestBackend::new(size.0, size.1)).unwrap();
            term.draw(|frame| draw(frame, &f, &mut v, "", "live", false))
                .unwrap();
            assert!(
                v.meadow
                    .friends
                    .iter()
                    .all(|a| a.uid != "1" && a.uid != "4")
            );
            v.toggle_cave(&f);
            assert_eq!(v.ids(&f), ["1", "4"]);
            v.step(&f, 1);
            assert_eq!(v.selected, "4");
            term.draw(|frame| draw(frame, &f, &mut v, "", "live", false))
                .unwrap();
            assert_eq!(v.meadow.friends.len(), 2);
            let text: String = term
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect();
            let footer: String = term
                .backend()
                .buffer()
                .content
                .iter()
                .rev()
                .take(size.0 as usize)
                .rev()
                .map(|c| c.symbol())
                .collect();
            assert!(footer.starts_with(" ↑↓ Move"));
            assert!(footer.contains("b Order"));
            assert!(!text.contains("b  collapse"));
            assert!(text.contains("Sleeping cave · 2"));
            assert!(text.contains("↑↓  Order"));
            assert!(text.contains("› 2 "));
            if size.0 == 100 {
                assert!(text.contains("  1 agent-with-long-name-1"));
                assert!(text.contains("› 2 agent-with-long-name-4"));
            }
            v.toggle_sidebar();
            term.draw(|frame| draw(frame, &f, &mut v, "", "live", false))
                .unwrap();
            let collapsed: String = term
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(!collapsed.contains("↑↓  Order"));
            v.toggle_sidebar();
            v.toggle_cave(&f);
            assert_eq!(v.selected, "2");
        }
    }

    #[test]
    fn resize_pages_keep_selection_and_animation() {
        let f = fleet(25);
        let mut v = View::default();
        v.open(&f, Page::Field);
        v.step(&f, isize::MAX);
        for (w, h) in [(48, 10), (100, 27), (132, 38), (64, 15)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            let before = v.meadow.time;
            v.meadow.last = Some(Instant::now() - std::time::Duration::from_millis(100));
            term.draw(|frame| draw(frame, &f, &mut v, "cluster", "live", false))
                .unwrap();
            assert!(v.meadow.friends.iter().any(|a| a.uid == "24"));
            assert!(v.meadow.time > before);
        }
        v.switch(&f);
        assert_eq!(v.selected, "24");
    }
}
