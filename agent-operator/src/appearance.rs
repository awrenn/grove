//! Shared wire vocabulary for Grove and the operator. Keep the order stable:
//! it also determines the fallback look for existing agent UIDs.
pub mod doodle;
pub const ANNOTATION: &str = "agents.grove/appearance";
#[path = "looks.rs"]
mod looks;
pub use looks::{glyphs, resolve, FIELDS};

pub fn seed(uid: &str) -> u32 {
    uid.bytes()
        .fold(2166136261u32, |h, b| (h ^ b as u32).wrapping_mul(16777619))
}

use serde_json::Value;

#[derive(Clone, Copy, PartialEq)]
pub struct Rgb(pub u8, pub u8, pub u8);
const BG: Rgb = Rgb(15, 20, 32);
const GOLD: Rgb = Rgb(255, 202, 115);

fn shade(Rgb(r, g, b): Rgb, Rgb(x, y, z): Rgb, p: u16) -> Rgb {
    let blend = |a: u8, b: u8| ((a as u16 * (100 - p) + b as u16 * p) / 100) as u8;
    Rgb(blend(r, x), blend(g, y), blend(b, z))
}

pub fn portrait(uid: &str, styles: &Value, phase: u128, plain: bool) -> impl Fn(i32, i32) -> Rgb {
    let looks::Look {
        eyes: expression,
        tint,
        hat,
        accent,
    } = glyphs(uid, styles, true);
    let hat_color = accent.unwrap_or(tint);
    let gold = Rgb(190, 143, 74);
    let ivory = Rgb(255, 246, 208);
    let blink = phase % 4800 < 180;
    let eye = |c| match c {
        _ if blink => [0, 0, 7],
        '-' => [0, 7, 0],
        'T' => [7, 2, 2],
        '*' => [5, 7, 5],
        '>' => [4, 2, 4],
        '<' => [1, 2, 1],
        '^' => [2, 5, 0],
        '×' => [5, 2, 5],
        '¬' => [0, 7, 1],
        '=' => [7, 0, 7],
        '°' | 'o' => [2, 5, 2],
        '◕' => [6, 7, 7],
        _ => [2, 7, 2],
    };
    let mut chars = expression.chars();
    let left = eye(chars.next().unwrap());
    let mouth = match chars.next().unwrap() {
        '3' => [6, 2, 6],
        'o' => [14, 17, 14],
        '~' => [0, 9, 22],
        '_' => [0, 0, 14],
        '.' => [0, 0, 4],
        'ω' => [0, 21, 10],
        _ => [0, 17, 14],
    };
    let right = eye(chars.next().unwrap());
    let hats: Vec<_> = hat.chars().collect();
    move |x: i32, y: i32| {
        let d = (x - 10).abs();
        let dark = shade(tint, BG, 65);
        let light = shade(tint, ivory, 40);
        // Crown, face, shaded jaw, then cloak and clasp.
        if y < 4 {
            let mark = hats[(x / 3) as usize];
            if matches!((mark, y), ('█', _) | ('▄', 2..) | ('▀', ..=1)) {
                return if x % 3 == 0 {
                    shade(hat_color, ivory, 40)
                } else if x % 3 == 2 {
                    shade(hat_color, BG, 65)
                } else {
                    hat_color
                };
            }
        }
        let radius = match y {
            4 => 5,
            5 => 7,
            6 | 13 => 8,
            7..=12 => 9,
            14 => 6,
            _ => -1,
        };
        if d <= radius {
            let eye = if x < 10 { left } else { right };
            if (8..=10).contains(&y)
                && (3..=5).contains(&d)
                && eye[(y - 8) as usize] & (4 >> ((x - 5) % 8)) != 0
            {
                return BG;
            }
            if (10..=12).contains(&y) && d <= 2 && mouth[(y - 10) as usize] & (16 >> (x - 8)) != 0 {
                return BG;
            }
            if y == 11 && (5..=6).contains(&d) {
                return shade(tint, Rgb(242, 100, 119), 50);
            }
            if d == radius || y == 14 {
                return dark;
            }
            if y == 5 || (x < 5 && y <= 8) {
                return light;
            }
            if x >= 17 || y >= 13 {
                return shade(tint, BG, 30);
            }
            return tint;
        }
        if y >= 15 && d <= y - 10 {
            if d == 0 && y == 16 {
                return ivory;
            }
            if d == 1 && y == 16 || d == 0 || d == y - 14 {
                return accent.unwrap_or(GOLD);
            }
            return dark;
        }
        if matches!((x, y), (2, 1) | (18, 3) | (1, 15) | (19, 14)) {
            return if (phase / 900).is_multiple_of(2) {
                ivory
            } else {
                gold
            };
        }
        if plain {
            BG
        } else {
            shade(BG, tint, (8 + y + (10 - d)) as u16)
        }
    }
}

pub fn edit(mut next: Value, input: &Value, preview: bool) -> Result<Value, &'static str> {
    use serde_json::json;
    if !input.as_object().is_some_and(|v| {
        v.keys().all(|k| {
            matches!(k.as_str(), "action" | "view" | "reset") || FIELDS.contains(&k.as_str())
        })
    }) {
        return Err("Use only view, reset, color, expression, headpiece and accent.");
    }
    let view = match input.get("view").map_or(Some("avatar"), Value::as_str) {
        Some("portrait") => "portrait",
        Some("avatar") => "avatar",
        _ => return Err("Choose avatar or portrait for view."),
    };
    let reset = input
        .get("reset")
        .map_or(Some(false), Value::as_bool)
        .ok_or("Use true or false for reset.")?;

    let mut changed = false;
    for field in FIELDS {
        let value = &input[field];
        if value.is_null() {
            continue;
        }
        if reset {
            return Err("Use reset without feature changes.");
        }
        if !value.as_str().is_some_and(|v| looks::valid(field, v)) {
            return Err(match field {
                "expression" => "Choose a preset expression or a three-character face like ^ω-.",
                "headpiece" => {
                    "Choose a preset headpiece or two seven-pixel rows like .#...#./..###.. using . and #."
                }
                "accent" => "Choose a named accent color or match.",
                _ => "Choose a named avatar color.",
            });
        }
        if !next[view].is_object() {
            next[view] = json!({})
        }
        next[view][field] = value.clone();
        changed = true;
    }
    if !changed && !reset && !preview {
        return Err("Choose at least one feature or set reset to true.");
    }
    if reset {
        next.as_object_mut().unwrap().remove(view);
    }
    Ok(next)
}

/// Fixed open-eye frame. Pipes and tool results use half blocks without terminal escapes.
pub fn render(uid: &str, styles: &Value, ansi: bool) -> String {
    use std::fmt::Write;
    let looks::Look {
        eyes,
        tint,
        hat,
        accent,
    } = glyphs(uid, styles, false);
    let label = |large| {
        let [face, color, hat, accent] = resolve(uid, styles, large);
        let mut label = format!("{color} {face} {hat}");
        if accent != "match" {
            write!(label, " · {accent} trim").unwrap();
        }
        label
    };
    let mut out = format!("Avatar · {}\n", label(false));
    let Rgb(r, g, b) = accent.unwrap_or(tint);
    if ansi {
        write!(out, "\x1b[38;2;{r};{g};{b}m").unwrap();
    }
    writeln!(out, "{hat}").unwrap();
    if ansi && accent.is_some() {
        let Rgb(r, g, b) = tint;
        write!(out, "\x1b[38;2;{r};{g};{b}m").unwrap();
    }
    write!(out, "▐ {eyes} ▌\n ▀▀ ▀  ").unwrap();
    if ansi {
        out.push_str("\x1b[0m");
    }
    write!(
        out,
        "\nPortrait · {}\n◆═════════════════════◆\n",
        label(true)
    )
    .unwrap();
    let pixel = portrait(uid, styles, 400, !ansi);
    for row in 0..9 {
        out.push('║');
        for x in 0..21 {
            let top = pixel(x, 2 * row);
            let bottom = pixel(x, 2 * row + 1);
            if ansi {
                let (Rgb(r, g, b), Rgb(i, j, k)) = (top, bottom);
                write!(out, "\x1b[38;2;{r};{g};{b};48;2;{i};{j};{k}m▀").unwrap();
            } else {
                out.push(match (top != BG, bottom != BG) {
                    (true, true) => '█',
                    (false, true) => '▄',
                    (true, false) => '▀',
                    _ => ' ',
                });
            }
        }
        if ansi {
            out.push_str("\x1b[0m");
        }
        out.push_str("║\n");
    }
    out.push_str("◆═════════════════════◆");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn render_is_offline_and_keeps_the_two_views_distinct() {
        let defaults = edit(json!({}), &json!({}), true).unwrap();
        let base = edit(
            defaults,
            &json!({"expression":"cat","color":"mint","headpiece":"ears"}),
            true,
        )
        .unwrap();
        let styles = edit(
            base.clone(),
            &json!({"view":"portrait","color":"rose","expression":"happy"}),
            true,
        )
        .unwrap();
        let preview = render("grove", &styles, false);
        assert!(preview.contains("▐ •ω• ▌"));
        assert!(preview.contains("Portrait · rose happy ears"));
        assert!(!preview.contains('\x1b'));
        assert!(render("grove", &styles, true).contains("\x1b[38;2;"));
        assert_eq!(
            edit(styles, &json!({"view":"portrait","reset":true}), true).unwrap(),
            base
        );
        assert!(edit(json!({}), &json!({"headpiece":"\x1b[31m"}), true).is_err());
        assert!(edit(json!({}), &json!({"target":"someone"}), true).is_err());
    }
}
