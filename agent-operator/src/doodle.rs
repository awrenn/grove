//! One named indexed bitmap per Agent annotation. Only fixed palette symbols reach Grove.
pub const PREFIX: &str = "doodles.agents.grove/";
pub const LIMIT: usize = 3;
pub const WIDTH: usize = 12;
pub const HEIGHT: usize = 10;
pub const PALETTE: &[u8] = b".#rgbypw";

pub fn valid_key(key: &str) -> bool {
    (1..=20).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !key.starts_with('-')
        && !key.ends_with('-')
}

/// Errors contain coordinates and limits only. Never echo an untrusted pixel.
pub fn validate(bitmap: &str) -> Result<(), String> {
    let mut width = None;
    let mut painted = false;
    for (i, row) in bitmap.split('/').enumerate() {
        let line = i + 1;
        if line > HEIGHT {
            return Err(format!("Use at most {HEIGHT} rows separated by /."));
        }
        if let Some(column) = row.bytes().position(|b| !PALETTE.contains(&b)) {
            return Err(format!(
                "Invalid pixel at row {line}, column {}. Use only . # r g b y p w and separate rows with /.",
                column + 1
            ));
        }
        let pixels = row.len();
        if !(1..=WIDTH).contains(&pixels) {
            return Err(format!(
                "Row {line} has {pixels} pixels. Use 1 to {WIDTH} pixels per row."
            ));
        }
        let expected = *width.get_or_insert(pixels);
        if pixels != expected {
            let unit = if pixels == 1 { "pixel" } else { "pixels" };
            return Err(format!(
                "Row {line} has {pixels} {unit}. Expected {expected} to match row 1. Use . for blank pixels."
            ));
        }
        painted |= row.bytes().any(|b| b != b'.');
    }
    if !painted {
        return Err(
            "Draw at least one pixel using # r g b y p w. An empty string removes the drawing."
                .into(),
        );
    }
    Ok(())
}

pub fn collect<'a, V: AsRef<str> + ?Sized + 'a>(
    items: impl Iterator<Item = (&'a String, &'a V)>,
) -> std::collections::BTreeMap<String, String> {
    items
        .filter_map(|(name, value)| {
            let value = value.as_ref();
            let key = name.strip_prefix(PREFIX)?;
            (valid_key(key) && validate(value).is_ok()).then(|| (key.to_owned(), value.to_owned()))
        })
        .take(LIMIT)
        .collect()
}
