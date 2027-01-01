//! The field avatar at portrait scale, drawn two pixel rows per cell.
use super::{GOLD, seed};
use crate::appearance::{Rgb, portrait};
use ratatui::{
    prelude::*,
    widgets::{Block, BorderType},
};

pub fn draw(
    frame: &mut Frame,
    area: Rect,
    uid: &str,
    agent: Option<&crate::model::Agent>,
    elapsed: u128,
) {
    let styles = agent.map_or(&serde_json::Value::Null, |a| &a.appearance);
    let pixel = portrait(uid, styles, elapsed + u128::from(seed(uid)), false);
    let color = |Rgb(r, g, b)| Color::Rgb(r, g, b);
    let gold = Color::Rgb(190, 143, 74);
    let panel = Block::bordered()
        .border_type(BorderType::Double)
        .border_style(Style::new().fg(gold));
    let inside = panel.inner(area);
    frame.render_widget(panel, area);
    let buf = frame.buffer_mut();
    for x in [area.left(), area.right() - 1] {
        for y in [area.top(), area.bottom() - 1] {
            buf[(x, y)].set_symbol("◆").set_fg(GOLD);
        }
    }
    for row in 0..inside.height {
        for col in 0..inside.width {
            // Keep both pupils and the mouth when the sidebar is narrow.
            let x = if inside.width == 9 {
                [0, 3, 6, 8, 10, 12, 14, 17, 20][usize::from(col)]
            } else {
                (i32::from(col) * 20 + i32::from(inside.width - 1) / 2)
                    / i32::from(inside.width - 1)
            };
            let y = |i: u16| {
                let line = row * 2 + i;
                if inside.height == 5 {
                    [0, 2, 4, 6, 8, 9, 10, 12, 14, 16][usize::from(line)]
                } else {
                    i32::from(line) * 18 / i32::from(inside.height * 2)
                }
            };
            buf[(inside.x + col, inside.y + row)]
                .set_symbol("▀")
                .set_fg(color(pixel(x, y(0))))
                .set_bg(color(pixel(x, y(1))));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn portrait_keeps_the_field_tint_and_blinks_at_each_size() {
        let uid = "63e5bca6-cf52-4c90-acae-c00aaf3a0edd";
        let (_, tint, _, _) = crate::ui::avatar(uid, None, true);
        let blink = 4800 - u128::from(seed(uid)) % 4800;
        for (width, height) in [(11, 7), (17, 9), (23, 11)] {
            let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut snapshot = |time| {
                term.draw(|frame| draw(frame, frame.area(), uid, None, time))
                    .unwrap();
                term.backend().buffer().clone()
            };
            let open = snapshot(blink + 400);
            assert!(open.content.iter().any(|c| c.fg == tint || c.bg == tint));
            assert_ne!(open, snapshot(blink));
        }
    }
}
