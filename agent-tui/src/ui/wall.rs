//! Pictures remain on the wall when their artists wake up.
use super::{Canvas, Color, GOLD, MINT, ROSE, SKY, field::short_name};
use crate::model::Fleet;
use std::time::Duration;

const PAPER: Color = Color::Rgb(247, 230, 192);
const INK: Color = Color::Rgb(53, 40, 64);

fn pigment(symbol: u8) -> Color {
    match symbol {
        b'#' => INK,
        b'r' => Color::Rgb(207, 59, 74),
        b'g' => Color::Rgb(35, 148, 105),
        b'b' => Color::Rgb(55, 102, 191),
        b'y' => Color::Rgb(242, 166, 28),
        b'p' => Color::Rgb(147, 79, 187),
        b'w' => Color::White,
        _ => PAPER,
    }
}

pub(super) fn draw(c: &mut Canvas, fleet: &Fleet, elapsed: Duration) {
    let pictures: Vec<_> = fleet
        .agents
        .iter()
        .flat_map(|a| a.doodles.values().map(move |art| (&a.name, art)))
        .collect();
    let cols = usize::from(c.w / 16).min(pictures.len());
    if cols == 0 {
        return;
    }
    let page = (elapsed.as_secs() / 9) as usize % pictures.len().div_ceil(cols);
    let group = pictures.chunks(cols).nth(page).unwrap();
    let left = (c.w - 16 * group.len() as u16) / 2;
    for (i, (artist, bitmap)) in group.iter().enumerate() {
        let x = left + i as u16 * 16 + 1;
        let magnet = [ROSE, SKY, MINT, GOLD][(page * cols + i) % 4];
        let rows: Vec<_> = bitmap.split('/').map(str::as_bytes).collect();
        let top = (10 - rows.len()) / 2;
        let inset = (14 - rows[0].len()) / 2;
        let pixel = |u: usize, v: usize| {
            rows.get(v.wrapping_sub(top))
                .and_then(|row| row.get(u.wrapping_sub(inset)))
                .map_or(PAPER, |b| pigment(*b))
        };
        for dx in 0..14 {
            let col = x + dx as u16;
            c.buf[(col, 3)]
                .set_symbol(if dx == 6 { "●" } else { "▄" })
                .set_fg(if dx == 6 { magnet } else { PAPER });
            for dy in 0..5 {
                c.buf[(col, 4 + dy as u16)]
                    .set_symbol("▀")
                    .set_fg(pixel(dx, dy * 2))
                    .set_bg(pixel(dx, dy * 2 + 1));
            }
            c.buf[(col, 9)].set_symbol("▀").set_fg(PAPER);
        }
        let name = short_name(artist, 14);
        c.text(
            x + (14 - name.chars().count() as u16) / 2,
            10,
            x + 14,
            &name,
            magnet,
        );
    }
}
