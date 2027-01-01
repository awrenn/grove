//! Embed only reviewed documents explicitly listed in the public catalog.
use std::{collections::BTreeSet, env, fs, path::PathBuf};

fn main() {
    let root = "src/human/gateway/skills";
    println!("cargo:rerun-if-changed={root}/catalog.txt");
    let catalog = fs::read_to_string(format!("{root}/catalog.txt")).unwrap();
    let mut seen = BTreeSet::new();
    let mut bundle = String::new();
    for name in catalog.lines() {
        assert!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                && seen.insert(name),
            "Invalid or duplicate public skill {name:?}"
        );
        let path = format!("{root}/{name}/SKILL.md");
        println!("cargo:rerun-if-changed={path}");
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains('\0'), "Unexpected NUL in {path}");
        bundle.push_str(&text);
        bundle.push('\0');
    }
    assert!(!seen.is_empty(), "Empty public skill catalog");
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("skills"),
        bundle,
    )
    .unwrap();
}
