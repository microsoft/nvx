use super::*;

#[test]
fn a_normal_relative_path_has_only_nonempty_components_other_than_dot_and_dot_dot() {
    for path in [
        "a",
        "a/b",
        "a/b/c",
        "...",
        ".a",
        "a.",
        "..a/b..",
        "a/.b/c",
        "caf\u{e9}/\u{fc}ber",
    ] {
        assert!(normal_relative(path.as_bytes()), "{path:?}");
    }
    assert!(normal_relative(b"\xff/\xfe"));
}

#[test]
fn a_path_with_an_empty_dot_or_dot_dot_component_is_not_normal_relative() {
    for path in [
        "", "/", "//", "/a", "a/", "/a/", "a//b", ".", "..", "./a", "a/.", "a/./b", "../a", "a/..",
        "a/../b",
    ] {
        assert!(!normal_relative(path.as_bytes()), "{path:?}");
    }
}
