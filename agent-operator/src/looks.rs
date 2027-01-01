//! Names are persisted on Agent annotations. Only the first 10/6/6 entries
//! participate in UID defaults, so adding options leaves existing looks intact.
use super::Rgb;
use serde_json::Value;
use std::borrow::Cow;

const FACES: &[(&str, &str)] = &[
    ("smile", "•ᴗ•"),
    ("happy", "^‿^"),
    ("serious", "•_•"),
    ("curious", "o.o"),
    ("bright", "◕‿◕"),
    ("skeptical", "¬.¬"),
    ("dizzy", "×_×"),
    ("content", "=ᴗ="),
    ("surprised", "°ᴗ°"),
    ("cat", "•ω•"),
    ("wink", "-ᴗ•"),
    ("laugh", ">o<"),
    ("dreamy", "*ᴗ*"),
    ("sleepy", "-.-"),
    ("worried", "o~o"),
    ("tearful", "T_T"),
    ("mischief", "^ω-"),
    ("focused", ">_<"),
    ("whistle", "•3•"),
    ("delighted", "^o^"),
];
const COLORS: &[(&str, Rgb)] = &[
    ("sky", Rgb(121, 197, 255)),
    ("mint", Rgb(100, 231, 186)),
    ("gold", super::GOLD),
    ("rose", Rgb(255, 138, 151)),
    ("violet", Rgb(199, 164, 255)),
    ("pink", Rgb(246, 156, 220)),
    ("ember", Rgb(255, 124, 76)),
    ("peach", Rgb(255, 187, 154)),
    ("lime", Rgb(188, 234, 98)),
    ("jade", Rgb(48, 201, 148)),
    ("ice", Rgb(152, 242, 255)),
    ("indigo", Rgb(136, 151, 255)),
    ("pearl", Rgb(250, 243, 219)),
    ("silver", Rgb(179, 198, 213)),
];
const HATS: &[(&str, &str)] = &[
    ("crest", "  ▄█▄  "),
    ("ears", "▄     ▄"),
    ("horns", " ▄   ▄ "),
    ("antennae", " ▀▄ ▄▀ "),
    ("halo", " ▄▀▀▀▄ "),
    ("tufts", " ▄█ █▄ "),
    ("crown", " █▄█▄█ "),
    ("sprout", "  ▀▄▀  "),
    ("wings", "▀▄   ▄▀"),
    ("bow", " ▄▀▄▀▄ "),
    ("brim", "▄▄███▄▄"),
    ("mushroom", "▄▀▀█▀▀▄"),
    ("wave", "▄▀▄ ▄▀▄"),
    ("spikes", "█▄█▄█▄█"),
    ("comb", "  ███▄ "),
    ("none", "       "),
];

fn lookup<T: Copy>(list: &[(&str, T)], key: &str) -> Option<T> {
    list.iter().find(|p| p.0 == key).map(|p| p.1)
}

fn face(value: &str) -> Option<&str> {
    if let Some(preset) = lookup(FACES, value) {
        return Some(preset);
    }
    let mut chars = value.chars();
    let eye = |c| "•^o◕¬×=°-<>*T".contains(c);
    (eye(chars.next()?)
        && "ᴗ‿_.ωo~3".contains(chars.next()?)
        && eye(chars.next()?)
        && chars.next().is_none())
    .then_some(value)
}

fn stencil(value: &str) -> bool {
    value.split_once('/').is_some_and(|(a, b)| {
        a.len() == 7 && b.len() == 7 && a.bytes().chain(b.bytes()).all(|c| matches!(c, b'.' | b'#'))
    })
}

fn hat(value: &str) -> Cow<'static, str> {
    if let Some(preset) = lookup(HATS, value) {
        return Cow::Borrowed(preset);
    }
    let (top, bottom) = value.split_once('/').expect("validated stencil");
    Cow::Owned(
        top.bytes()
            .zip(bottom.bytes())
            .map(|(a, b)| match (a, b) {
                (b'#', b'#') => '█',
                (b'#', _) => '▀',
                (_, b'#') => '▄',
                _ => ' ',
            })
            .collect(),
    )
}

pub const FIELDS: [&str; 4] = ["expression", "color", "headpiece", "accent"];
pub fn valid(field: &str, value: &str) -> bool {
    match field {
        "expression" => face(value).is_some(),
        "color" => lookup(COLORS, value).is_some(),
        "headpiece" => lookup(HATS, value).is_some() || stencil(value),
        "accent" => value == "match" || lookup(COLORS, value).is_some(),
        _ => false,
    }
}

pub fn resolve<'a>(uid: &str, styles: &'a Value, portrait: bool) -> [&'a str; 4] {
    let hash = super::seed(uid) as usize;
    let defaults = [
        FACES[hash % 10].0,
        COLORS[(hash >> 8) % 6].0,
        HATS[(hash >> 16) % 6].0,
        "match",
    ];
    std::array::from_fn(|i| {
        let field = FIELDS[i];
        let choice = |view: &str| styles[view][field].as_str().filter(|s| valid(field, s));
        (if portrait { choice("portrait") } else { None })
            .or_else(|| choice("avatar"))
            .unwrap_or(defaults[i])
    })
}

pub struct Look<'a> {
    pub eyes: &'a str,
    pub tint: Rgb,
    pub hat: Cow<'static, str>,
    pub accent: Option<Rgb>,
}

pub fn glyphs<'a>(uid: &str, styles: &'a Value, large: bool) -> Look<'a> {
    let [expression, color, headpiece, accent] = resolve(uid, styles, large);
    Look {
        eyes: face(expression).unwrap(),
        tint: lookup(COLORS, color).unwrap(),
        hat: hat(headpiece),
        accent: lookup(COLORS, accent),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appearance::{edit, portrait, render};
    use serde_json::json;

    #[test]
    fn defaults_retain_uid_ranges_and_all_presets_fit() {
        for uid in ["grove", "bird", "shepherd", "12345"] {
            let h = super::super::seed(uid) as usize;
            let old = resolve(uid, &Value::Null, false);
            assert_eq!(
                old,
                [
                    FACES[h % 10].0,
                    COLORS[(h >> 8) % 6].0,
                    HATS[(h >> 16) % 6].0,
                    "match"
                ]
            );
        }
        for (name, symbols) in FACES {
            assert_eq!(symbols.chars().count(), 3);
            assert!(face(symbols).is_some(), "{name}");
        }
        for (name, pixels) in HATS {
            assert_eq!(pixels.chars().count(), 7, "{name}");
            assert!(pixels.chars().all(|c| " ▀▄█".contains(c)));
        }
    }

    #[test]
    fn custom_art_is_inherited_and_eyes_are_independent() {
        let input =
            json!({"expression":"^ω-","color":"jade","accent":"ice","headpiece":"#..#..#/.#####."});
        let style = edit(json!({}), &input, true).unwrap();
        let look = glyphs("a", &style, false);
        assert_eq!(look.hat, "▀▄▄█▄▄▀");
        assert_eq!(look.eyes, "^ω-");
        let pixel = portrait("a", &style, 400, false);
        assert!(pixel(6, 8) != pixel(14, 8));
        assert!(pixel(1, 0) == look.accent.unwrap());
        assert!(
            render("a", &style, false).contains("Portrait · jade ^ω- #..#..#/.#####. · ice trim")
        );
        let altered = edit(
            style.clone(),
            &json!({"view":"portrait","accent":"match","expression":"wink"}),
            false,
        )
        .unwrap();
        assert_eq!(glyphs("a", &altered, true).eyes, "-ᴗ•");
        assert!(glyphs("a", &altered, true).accent.is_none());
        assert_eq!(glyphs("a", &altered, false).eyes, "^ω-");
        assert_eq!(
            edit(altered, &json!({"view":"portrait","reset":true}), false).unwrap(),
            style
        );
    }

    #[test]
    fn reject_unbounded_art_and_ignore_malformed_annotations() {
        for bad in [
            json!({"expression":"^ω-\n"}),
            json!({"expression":"^🚀-"}),
            json!({"headpiece":"#######/......"}),
            json!({"headpiece":"......./......\u{1b}"}),
            json!({"accent":"#ff0000"}),
            json!({"color":"match"}),
        ] {
            assert!(edit(json!({}), &bad, true).is_err());
            assert_eq!(
                render("a", &json!({"avatar":bad}), false),
                render("a", &Value::Null, false)
            );
        }
    }
}
