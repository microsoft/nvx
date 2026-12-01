//! The tests of the URLs of the GitHub client's requests.

use super::*;

#[test]
fn locations_resolve_as_rfc_3986_resolves_references() {
    // The examples of RFC 3986, section 5.4, with `http:g` as a strict parser resolves it.
    let base = "http://a/b/c/d;p?q";
    for (reference, expected) in [
        ("g:h", "g:h"),
        ("g", "http://a/b/c/g"),
        ("./g", "http://a/b/c/g"),
        ("g/", "http://a/b/c/g/"),
        ("/g", "http://a/g"),
        ("//g", "http://g"),
        ("?y", "http://a/b/c/d;p?y"),
        ("g?y", "http://a/b/c/g?y"),
        ("#s", "http://a/b/c/d;p?q#s"),
        ("g#s", "http://a/b/c/g#s"),
        ("g?y#s", "http://a/b/c/g?y#s"),
        (";x", "http://a/b/c/;x"),
        ("g;x", "http://a/b/c/g;x"),
        ("g;x?y#s", "http://a/b/c/g;x?y#s"),
        ("", "http://a/b/c/d;p?q"),
        (".", "http://a/b/c/"),
        ("./", "http://a/b/c/"),
        ("..", "http://a/b/"),
        ("../", "http://a/b/"),
        ("../g", "http://a/b/g"),
        ("../..", "http://a/"),
        ("../../", "http://a/"),
        ("../../g", "http://a/g"),
        ("../../../g", "http://a/g"),
        ("../../../../g", "http://a/g"),
        ("/./g", "http://a/g"),
        ("/../g", "http://a/g"),
        ("g.", "http://a/b/c/g."),
        (".g", "http://a/b/c/.g"),
        ("g..", "http://a/b/c/g.."),
        ("..g", "http://a/b/c/..g"),
        ("./../g", "http://a/b/g"),
        ("./g/.", "http://a/b/c/g/"),
        ("g/./h", "http://a/b/c/g/h"),
        ("g/../h", "http://a/b/c/h"),
        ("g;x=1/./y", "http://a/b/c/g;x=1/y"),
        ("g;x=1/../y", "http://a/b/c/y"),
        ("g?y/./x", "http://a/b/c/g?y/./x"),
        ("g?y/../x", "http://a/b/c/g?y/../x"),
        ("g#s/./x", "http://a/b/c/g#s/./x"),
        ("g#s/../x", "http://a/b/c/g#s/../x"),
        ("http:g", "http:g"),
    ] {
        assert_eq!(resolved(base, reference), expected, "{reference}");
    }
    // The scheme turns lowercase, and the rest stays as it is.
    assert_eq!(
        resolved(
            "https://api.github.com/repos/octo/nvx/releases/assets/7",
            "HTTPS://Objects.Example.com:443/a/../b?sig=x%2Fy%3D#top"
        ),
        "https://Objects.Example.com:443/b?sig=x%2Fy%3D#top"
    );
    assert_eq!(resolved("http://[::1]:8080", "x"), "http://[::1]:8080/x");
}

#[test]
fn origins_compare_schemes_and_authorities_in_lowercase() {
    assert_eq!(
        origin("HTTPS://API.GitHub.com/repos?x#y").as_deref(),
        Some("https://api.github.com")
    );
    assert_eq!(
        origin("https://api.github.com:443/x").as_deref(),
        Some("https://api.github.com:443")
    );
    assert_ne!(
        origin("https://api.github.com/x"),
        origin("https://objects.githubusercontent.com/x")
    );
    assert_ne!(
        origin("https://api.github.com/x"),
        origin("http://api.github.com/x")
    );
    assert_eq!(origin("api.github.com/x"), None);
}
