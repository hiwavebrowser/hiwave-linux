//! Linux-carried: CSS `content` string escapes, through the self-free applier seam.
use super::*;

fn content_of(value: &str) -> Option<String> {
    let mut s = ComputedStyle::default();
    Engine::apply_style_property_impl(&mut s, "content", value);
    s.content
}

#[test]
fn hex_escapes_decode_to_the_code_point() {
    assert_eq!(content_of(r#""\f13a""#).as_deref(), Some("\u{f13a}"));
    assert_eq!(content_of(r#"'\2022 '"#).as_deref(), Some("\u{2022}"));
    assert_eq!(content_of(r#""\41\42 C""#).as_deref(), Some("ABC"));
    assert_eq!(content_of(r#""\1F600""#).as_deref(), Some("\u{1F600}"));
}

#[test]
fn only_one_whitespace_after_a_hex_escape_is_swallowed() {
    assert_eq!(content_of(r#""\2022  x""#).as_deref(), Some("\u{2022} x"));
}

#[test]
fn at_most_six_hex_digits_are_consumed() {
    assert_eq!(content_of(r#""\0000411""#).as_deref(), Some("A1"));
}

#[test]
fn invalid_code_points_become_the_replacement_character() {
    assert_eq!(content_of(r#""\0""#).as_deref(), Some("\u{FFFD}"));
    assert_eq!(content_of(r#""\D800""#).as_deref(), Some("\u{FFFD}"));
    assert_eq!(content_of(r#""\110000""#).as_deref(), Some("\u{FFFD}"));
}

#[test]
fn quote_and_backslash_escapes_and_line_continuations() {
    assert_eq!(content_of(r#""\"q\"""#).as_deref(), Some("\"q\""));
    assert_eq!(content_of(r#"'\''"#).as_deref(), Some("'"));
    assert_eq!(content_of(r#""a\\b""#).as_deref(), Some("a\\b"));
    assert_eq!(content_of("\"a\\\nb\"").as_deref(), Some("ab"));
}

#[test]
fn the_second_declaration_decodes_too() {
    // Second-call rule: a style that already carries decoded content must
    // be replaced, not appended to or left stale.
    let mut s = ComputedStyle::default();
    Engine::apply_style_property_impl(&mut s, "content", r#""\f13a""#);
    Engine::apply_style_property_impl(&mut s, "content", r#""\2022""#);
    assert_eq!(s.content.as_deref(), Some("\u{2022}"));
    Engine::apply_style_property_impl(&mut s, "content", "none");
    assert_eq!(s.content, None);
}

#[test]
fn plain_strings_are_unchanged() {
    assert_eq!(content_of(r#""hello world""#).as_deref(), Some("hello world"));
    assert_eq!(content_of(r#""""#).as_deref(), Some(""));
}
