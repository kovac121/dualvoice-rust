//! Compile-time table generator for `va-core`:
//! - `pinyin_table.rs`: static `[&str; 20992]` lookup table for U+4E00..=U+9FFF
//! - `t2s_table.rs`: static OpenCC `t2s` char & phrase tables

use std::env;
use std::fs;
use std::io::Write;
use std::path::Path;

fn main() {
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let out_dir = env::var("OUT_DIR").expect("OUT_DIR");
    let data_dir = Path::new(&manifest_dir).join("data");
    let out_path = Path::new(&out_dir);

    println!("cargo:rerun-if-changed=data/pinyin_cjk.txt");
    println!("cargo:rerun-if-changed=data/t2s_chars.tsv");
    println!("cargo:rerun-if-changed=data/t2s_phrases.tsv");

    generate_pinyin(
        &data_dir.join("pinyin_cjk.txt"),
        &out_path.join("pinyin_table.rs"),
    );
    generate_t2s(
        &data_dir.join("t2s_chars.tsv"),
        &data_dir.join("t2s_phrases.tsv"),
        &out_path.join("t2s_table.rs"),
    );
}

fn generate_pinyin(src: &Path, dst: &Path) {
    let raw = fs::read_to_string(src).expect("read pinyin_cjk.txt");
    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(
        lines.len(),
        20_992,
        "expected 20992 CJK entries (U+4E00..=U+9FFF)"
    );

    let mut out = fs::File::create(dst).expect("create pinyin_table.rs");
    writeln!(out, "pub const CJK_START: u32 = 0x4E00;").unwrap();
    writeln!(out, "pub const CJK_END: u32 = 0x9FFF;").unwrap();
    writeln!(out, "pub static CJK_PINYIN: [&str; 20992] = [").unwrap();
    for syl in lines {
        writeln!(out, "    {syl:?},").unwrap();
    }
    writeln!(out, "];").unwrap();
}

fn generate_t2s(chars_src: &Path, phrases_src: &Path, dst: &Path) {
    let chars_raw = fs::read_to_string(chars_src).expect("read t2s_chars.tsv");
    let mut char_rows: Vec<(char, &str)> = Vec::new();
    for line in chars_raw.lines() {
        if line.is_empty() {
            continue;
        }
        let (k, v) = line.split_once('\t').expect("valid tsv row");
        let mut iter = k.chars();
        let ch = iter.next().expect("nonempty key");
        assert!(
            iter.next().is_none(),
            "expected single char in t2s_chars.tsv: {k}"
        );
        char_rows.push((ch, v));
    }
    char_rows.sort_by_key(|(ch, _)| *ch);

    let phrases_raw = fs::read_to_string(phrases_src).expect("read t2s_phrases.tsv");
    let mut phrase_rows: Vec<(&str, &str)> = Vec::new();
    let mut max_phrase_chars: usize = 0;
    for line in phrases_raw.lines() {
        if line.is_empty() {
            continue;
        }
        let (k, v) = line.split_once('\t').expect("valid phrase row");
        max_phrase_chars = max_phrase_chars.max(k.chars().count());
        phrase_rows.push((k, v));
    }
    phrase_rows.sort_by_key(|(k, _)| *k);

    let mut out = fs::File::create(dst).expect("create t2s_table.rs");
    writeln!(
        out,
        "pub const T2S_MAX_PHRASE_CHARS: usize = {max_phrase_chars};"
    )
    .unwrap();
    writeln!(out, "pub static T2S_CHARS: &[(char, &str)] = &[").unwrap();
    for (ch, v) in char_rows {
        writeln!(out, "    ({ch:?}, {v:?}),").unwrap();
    }
    writeln!(out, "];").unwrap();
    writeln!(out, "pub static T2S_PHRASES: &[(&str, &str)] = &[").unwrap();
    for (k, v) in phrase_rows {
        writeln!(out, "    ({k:?}, {v:?}),").unwrap();
    }
    writeln!(out, "];").unwrap();
}
