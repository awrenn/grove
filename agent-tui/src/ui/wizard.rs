//! The tower study. All positions are relative to a twelve-row stage.
use super::*;
use Color::Rgb as C;

const STONE: Color = C(49, 45, 76);
const COPPER: Color = C(187, 117, 76);
const OAK: Color = C(97, 55, 58);
const SHADOW: Color = C(29, 21, 42);
const PAPER: Color = C(255, 231, 174);
const LILAC: Color = C(191, 158, 255);
const GLASS: Color = C(52, 67, 124);

struct Stage<'a> {
    buf: &'a mut Buffer,
    area: Rect,
}

impl Stage<'_> {
    fn paint(&mut self, x: u16, y: u16, ink: Color, ground: Color, s: &str) {
        self.buf.set_stringn(
            self.area.x + x,
            self.area.y + y,
            s,
            (self.area.width - x) as usize,
            Style::new().fg(ink).bg(ground),
        );
    }
    fn row(&mut self, x: u16, y: u16, ink: Color, s: &str) {
        self.buf.set_stringn(
            self.area.x + x,
            self.area.y + y,
            s,
            (self.area.width - x) as usize,
            Style::new().fg(ink),
        );
    }
    fn arch(&mut self, x: u16, moon: bool, beat: u128) {
        let frame = C(106, 94, 151);
        for (i, line) in [
            "    ▄███▄    ",
            "  ▄█▀   ▀█▄  ",
            " ▟▀   │   ▀▙ ",
            " █    │    █ ",
            " █────┼────█ ",
            " █    │    █ ",
            " █▟▄▟▄│▄▙▄▙█ ",
            "▀▀▀▀▀▀▀▀▀▀▀▀▀",
        ]
        .iter()
        .enumerate()
        {
            let y = i as u16;
            if (1..=6).contains(&y) {
                let (left, w) = if y == 1 { (5, 3) } else { (2, 9) };
                self.paint(x + left, y, frame, GLASS, &" ".repeat(w));
            }
            self.row(x, y, frame, line);
        }
        self.row(
            x + 3,
            3,
            if moon { PAPER } else { SKY },
            if moon { "☾" } else { "✧" },
        );
        self.row(
            x + 8,
            2,
            SKY,
            if beat.is_multiple_of(2) { "✦" } else { "·" },
        );
        self.row(x + 9, 5, LILAC, "·");
        self.row(x + 4, 5, SKY, "*");
    }
    fn shelves(&mut self, x: u16) {
        self.paint(x, 0, COPPER, OAK, "▟▀▀▀▀▀▀▀▀▀▀▀▀▙");
        for i in 0..3 {
            let y = 1 + i * 3;
            for dy in 0..2 {
                self.paint(x, y + dy, OAK, SHADOW, "▌            ▐");
                for j in 0..12 {
                    let color = [MINT, ROSE, SKY, LILAC, GOLD, COPPER]
                        [((x + i * 5 + j * 7 + j / 3) % 6) as usize];
                    let mark = match ((x / 4 + i + j * 3) % 5, dy) {
                        (0, 0) => "▄",
                        (1, 0) => "▗",
                        (2, _) => "╲",
                        (3, 1) => "╫",
                        (_, 1) => "▊",
                        _ => "▛",
                    };
                    self.row(x + 1 + j, y + dy, color, mark);
                }
            }
            self.paint(x, y + 2, COPPER, OAK, "▛▀▀▀▀▀▀▀▀▀▀▀▀▜");
        }
    }
    fn curios(&mut self, x: u16, beat: u128) {
        self.shelves(x);
        for (y, ink, object) in [
            (1, LILAC, "  ╱╲    ╱╲  "),
            (2, SKY, " ◇▟▙◇  ◇▟▙◇ "),
            (7, PAPER, "  ╥  ▐▌  ╥  "),
            (8, MINT, " ◖█◗ ▟▙ ◖█◗ "),
        ] {
            self.paint(x + 1, y, ink, SHADOW, object);
        }
        self.row(
            x + 5,
            1,
            GOLD,
            if beat.is_multiple_of(2) { "✧" } else { "·" },
        );
    }
    fn cabinet(&mut self, x: u16, delivered: bool, created: bool) {
        for (i, line) in [
            "▟▀▀▀▀▀▀▀▀▀▀▀▀▙",
            "▌  REGISTRY  ▐",
            "▌╒══════════╕▐",
            "▌│          │▐",
            "▌╘══════════╛▐",
            "▌╭────┬────╮ ▐",
            "▌│ ▬  │ ▬  │ ▐",
            "▌├────┼────┤ ▐",
            "▌│ ▬  │ ▬  │ ▐",
            "▀▀▀▀▀▀▀▀▀▀▀▀▀▀",
        ]
        .iter()
        .enumerate()
        {
            self.paint(x, i as u16, if i == 1 { GOLD } else { COPPER }, OAK, line);
        }
        self.paint(
            x + 2,
            3,
            if created { MINT } else { PAPER },
            SHADOW,
            if created {
                " ✦ FILED ✦"
            } else if delivered {
                "   ▤ ◆ ▤  "
            } else {
                "          "
            },
        );
    }
    fn candle(&mut self, x: u16, y: u16, beat: u128) {
        self.row(
            x,
            y,
            if beat.is_multiple_of(3) { PAPER } else { GOLD },
            if beat.is_multiple_of(2) {
                " ˄ "
            } else {
                " ᐧ "
            },
        );
        self.row(x, y + 1, PAPER, " ▐ ");
        self.row(x, y + 2, GOLD, "╰╨╯");
    }
    fn desk(&mut self, c: u16, host: &Agent, elapsed: u128, thinking: bool) {
        let (eyes, robe, _, hat) = avatar(&host.uid, Some(host), true);
        let eyes = if elapsed % 4800 < 160 { "-ᴗ-" } else { eyes };
        let beat = elapsed / 300;
        // Folded hat, brim, eyes, beard and the clasp of the robe.
        self.row(c - 1, 0, hat, "▄█▀▀▄");
        self.row(c - 2, 1, hat, "▟██▄  ✦");
        self.row(c - 3, 2, hat, "▟█████▙");
        self.row(c - 4, 3, hat, "▟███████▙");
        self.row(c - 2, 2, GOLD, "✧");
        self.row(c - 7, 4, hat, "▀▀███████████▀▀");
        self.paint(c - 3, 5, INK, SHADOW, &format!("▐ {eyes} ▌"));
        self.row(c - 4, 6, INK, "╭╲▜███▛╱╮");
        self.row(c - 6, 7, robe, "▟███▄╲ ╱▄███▙");
        self.row(c - 1, 7, PAPER, "▜█▛");
        self.row(c - 7, 8, robe, "▟█████████████▙");
        self.row(c, 8, GOLD, "◆");
        self.row(
            c + 6,
            6,
            MINT,
            if thinking && beat.is_multiple_of(2) {
                "  ╱✧"
            } else {
                " ╱✧ "
            },
        );
        self.row(c + 6, 7, GOLD, "╱");
        self.candle(c - 11, 6, beat);
        self.candle(c + 19, 6, beat + 1);
        self.paint(
            c - 23,
            9,
            GOLD,
            OAK,
            "▛▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▜",
        );
        self.paint(
            c - 22,
            10,
            COPPER,
            OAK,
            "▌╭────────────╮ ╭───────────╮ ╭────────────╮▐",
        );
        self.paint(
            c - 22,
            11,
            COPPER,
            OAK,
            "▌╰─────◆──────╯ ╰─────◆─────╯ ╰─────◆──────╯▐",
        );
        self.paint(c - 5, 9, PAPER, OAK, "▱════╧════▱");
        let mut plaque: String = host
            .name
            .chars()
            .take(10)
            .collect::<String>()
            .to_ascii_uppercase();
        if host.name.chars().count() > 10 {
            plaque.pop();
            plaque.push('…');
        }
        self.row(c - 5, 10, PAPER, &format!("{plaque:^11}"));
    }
    fn cat(&mut self, c: u16, elapsed: u128) {
        let beat = elapsed / 300;
        self.row(c - 18, 6, LILAC, "▗▖   ▗▖");
        self.paint(
            c - 18,
            7,
            LILAC,
            SHADOW,
            if elapsed % 5300 < 230 {
                "▐ -ω- ▌"
            } else {
                "▐ •ω• ▌"
            },
        );
        self.row(
            c - 21,
            8,
            LILAC,
            if beat % 4 < 2 {
                "╰──▟█▀▀▀█▙"
            } else {
                " ╰─▟█▀▀▀█▙"
            },
        );
        self.row(c - 15, 8, GOLD, "◆");
    }
    fn owl(&mut self, c: u16, dest: u16, elapsed: u128, progress: f64, carrying: bool) {
        let flight = progress > 0.0 && progress < 1.0;
        let x = ((c + 14) as f64 + (dest as f64 - (c + 14) as f64) * progress).round() as u16;
        let arc = (progress * std::f64::consts::PI).sin();
        let y = 6 - (progress * 5.0 + arc * 1.6).round() as u16;
        let up = (elapsed / 170).is_multiple_of(2);
        let wing = if flight || !carrying {
            if up {
                "╲ ▗▄ ▄▖ ╱"
            } else {
                "  ▗▄ ▄▖  "
            }
        } else {
            "  ▗▄ ▄▖  "
        };
        self.row(x - 4, y, MINT, wing);
        self.paint(
            x - 2,
            y + 1,
            MINT,
            SHADOW,
            if elapsed % 3800 < 140 {
                "▐-▾-▌"
            } else {
                "▐◉▾◉▌"
            },
        );
        self.row(x, y + 1, GOLD, "▾");
        self.row(
            x - 3,
            y + 2,
            MINT,
            if flight && !up {
                "╱▝▀▀▀▘╲"
            } else {
                " ▝▀▀▀▘ "
            },
        );
        if carrying {
            self.paint(x - 2, y + 2, OAK, PAPER, "╲ ◆ ╱");
            self.row(x - 6, y + 2, GOLD, "· ✧");
        }
    }
}

pub(crate) fn draw(
    frame: &mut Frame,
    area: Rect,
    host: &Agent,
    elapsed: u128,
    helpers: [bool; 3],
    delivery: Option<u128>,
    created: bool,
) {
    let w = area.width;
    let c = w / 2;
    let mut s = Stage {
        buf: frame.buffer_mut(),
        area,
    };
    let beat = elapsed / 580;
    for y in 0..12 {
        let bg = if y >= 9 { SHADOW } else { C(30, 27, 51) };
        s.paint(0, y, STONE, bg, &" ".repeat(w as usize));
        for x in ((y % 2) * 6..w - 1).step_by(12) {
            s.row(x, y, STONE, if y < 9 { "╵" } else { "╱" });
        }
    }
    for i in 0..w / 7 {
        let x = (i * 37 + 11) % w;
        s.row(
            x,
            (i * 17 + 3) % 8,
            if (beat + u128::from(i)).is_multiple_of(6) {
                GOLD
            } else {
                STONE
            },
            "✦",
        );
    }
    s.shelves(2);
    s.arch(c - 22, true, beat);
    s.arch(c + 10, false, beat + 1);
    s.desk(c, host, elapsed, helpers.contains(&true));
    let cabinet = w - 16;
    let t = delivery.unwrap_or_default();
    s.cabinet(cabinet, t >= 1550, created && t >= 1550);
    if w >= 110 {
        s.curios(17, beat);
        s.shelves(w - 31);
    }
    if helpers[0] {
        s.cat(c, elapsed);
    }
    if helpers[2] {
        let y = 2 + (beat % 2) as u16;
        s.row(c - 10, y, GOLD, "╲✧╱");
        s.paint(c - 11, y + 1, LILAC, SHADOW, "‹•ᴗ•›");
    }
    // Acknowledged paperwork gets its own brief delivery animation.
    // The courier vanishes at the registry, even while a decision is pending.
    if delivery.is_none() {
        s.paint(c + 12, 9, OAK, PAPER, "╲ ◆ ╱");
    }
    if delivery.is_some() && t < 1550 {
        s.owl(c, cabinet + 7, elapsed, t as f64 / 1550.0, true);
    } else if helpers[1] {
        s.owl(c, cabinet + 7, elapsed, 0.0, false);
    } else if (1550..2050).contains(&t) {
        s.row(cabinet - 3, 2, GOLD, "✦");
        s.row(cabinet - 1, 4, MINT, "✧");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn unnamed_helpers_leave_after_work_and_delivery() {
        let agent = Agent {
            name: "rowan".into(),
            uid: "root".into(),
            owner: String::new(),
            state: "Enabled".into(),
            profiles: String::new(),
            runtime: String::new(),
            inactive: false,
            appearance: Default::default(),
            doodles: Default::default(),
        };
        let mut term = Terminal::new(TestBackend::new(100, 12)).unwrap();
        let mut stage = |helpers, t, created| {
            term.draw(|f| draw(f, f.area(), &agent, 900, helpers, t, created))
                .unwrap();
            let mut row = String::new();
            for cells in term.backend().buffer().content.chunks(100) {
                for cell in cells {
                    row.push_str(cell.symbol());
                }
                row.push('\n');
            }
            row
        };
        let letter = |frame: &str| {
            assert_eq!(frame.matches("╲ ◆ ╱").count(), 1);
            frame
                .lines()
                .enumerate()
                .find_map(|(y, line)| line.find("╲ ◆ ╱").map(|i| (line[..i].chars().count(), y)))
                .unwrap()
        };
        let idle = stage([false; 3], None, false);
        assert!(idle.contains("ROWAN"));
        assert!(!idle.contains("•ω•") && !idle.contains("◉▾◉"));
        let busy = stage([true; 3], None, false);
        assert!(busy.contains("•ω•") && busy.contains("◉▾◉") && busy.contains("‹•ᴗ•›"));
        assert_eq!(stage([false; 3], None, false), idle);
        let start = letter(&idle);
        let mid = letter(&stage([false; 3], Some(800), false));
        assert!(mid.0 > start.0 && mid.1 < start.1);
        let waiting = stage([false; 3], Some(1800), false);
        assert!(waiting.contains("▤ ◆ ▤") && !waiting.contains("FILED"));
        let end = stage([false; 3], Some(3300), true);
        assert!(end.contains("FILED") && !end.contains("▐◉▾◉▌"));
    }
}
