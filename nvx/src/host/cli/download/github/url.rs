//! The URLs of the requests of the GitHub client: their origins, which decide whether a request
//! carries the token, and the resolution of a redirect's `location` against the URL of its
//! request, as RFC 3986 defines it.

/// Returns the origin of `url`, its scheme and authority in lowercase, if it has them.
pub(super) fn origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    Some(format!(
        "{}://{}",
        scheme.to_ascii_lowercase(),
        authority.to_ascii_lowercase()
    ))
}

/// The components of a URI reference, as RFC 3986 splits it (appendix B).
struct Reference<'a> {
    /// The scheme, if it has one.
    scheme: Option<&'a str>,
    /// The authority, if it has one, which may be empty.
    authority: Option<&'a str>,
    /// The path, which may be empty.
    path: &'a str,
    /// The query, if it has one, which may be empty.
    query: Option<&'a str>,
    /// The fragment, if it has one, which may be empty.
    fragment: Option<&'a str>,
}

impl<'a> Reference<'a> {
    /// Returns the components of `text`.
    fn of(text: &'a str) -> Self {
        let (text, fragment) = split_at_first(text, '#');
        let (text, query) = split_at_first(text, '?');
        let (scheme, text) = match text.split_once(':') {
            Some((scheme, rest)) if is_scheme(scheme) => (Some(scheme), rest),
            _ => (None, text),
        };
        let (authority, path) = match text.strip_prefix("//") {
            Some(rest) => {
                let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
                (Some(authority), path)
            }
            None => (None, text),
        };
        Self {
            scheme,
            authority,
            path,
            query,
            fragment,
        }
    }
}

/// Returns `text` up to its first `delimiter`, and what follows that, if it has one.
fn split_at_first(text: &str, delimiter: char) -> (&str, Option<&str>) {
    text.split_once(delimiter)
        .map_or((text, None), |(head, tail)| (head, Some(tail)))
}

/// Returns whether `text` is a scheme: a letter, then letters, digits, `+`, `-`, and `.`.
fn is_scheme(text: &str) -> bool {
    let mut bytes = text.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"+-.".contains(&byte))
}

/// Returns `reference`, a URI reference such as the `location` header of a redirect, resolved
/// against the absolute URL `base` as RFC 3986 resolves it (section 5.2), with its scheme in
/// lowercase, the canonical form in which [`GitHub::get`](super::GitHub::get) expects HTTPS URLs.
pub(super) fn resolved(base: &str, reference: &str) -> String {
    let base = Reference::of(base);
    let reference = Reference::of(reference);
    let (authority, path, query) = if reference.scheme.is_some() || reference.authority.is_some() {
        (
            reference.authority,
            without_dot_segments(reference.path),
            reference.query,
        )
    } else if reference.path.is_empty() {
        (
            base.authority,
            base.path.to_owned(),
            reference.query.or(base.query),
        )
    } else if reference.path.starts_with('/') {
        (
            base.authority,
            without_dot_segments(reference.path),
            reference.query,
        )
    } else {
        (
            base.authority,
            without_dot_segments(&merged(&base, reference.path)),
            reference.query,
        )
    };
    let mut target = String::new();
    if let Some(scheme) = reference.scheme.or(base.scheme) {
        target.push_str(&scheme.to_ascii_lowercase());
        target.push(':');
    }
    if let Some(authority) = authority {
        target.push_str("//");
        target.push_str(authority);
    }
    target.push_str(&path);
    for (delimiter, component) in [('?', query), ('#', reference.fragment)] {
        if let Some(component) = component {
            target.push(delimiter);
            target.push_str(component);
        }
    }
    target
}

/// Returns the relative path `path` merged with the path of `base`, as RFC 3986 merges them
/// (section 5.2.3).
fn merged(base: &Reference<'_>, path: &str) -> String {
    if base.authority.is_some() && base.path.is_empty() {
        return format!("/{path}");
    }
    let directory = &base.path[..base.path.rfind('/').map_or(0, |slash| slash + 1)];
    format!("{directory}{path}")
}

/// Returns `path` without its `.` and `..` segments, as RFC 3986 removes them (section 5.2.4).
fn without_dot_segments(path: &str) -> String {
    let mut input = path;
    let mut output = String::with_capacity(path.len());
    while !input.is_empty() {
        if let Some(rest) = input
            .strip_prefix("../")
            .or_else(|| input.strip_prefix("./"))
        {
            input = rest;
        } else if let Some(rest) = after_segment(input, ".") {
            input = rest;
        } else if let Some(rest) = after_segment(input, "..") {
            input = rest;
            output.truncate(output.rfind('/').unwrap_or(0));
        } else if input == "." || input == ".." {
            input = "";
        } else {
            let start = usize::from(input.starts_with('/'));
            let end = input[start..]
                .find('/')
                .map_or(input.len(), |slash| start + slash);
            output.push_str(&input[..end]);
            input = &input[end..];
        }
    }
    output
}

/// Returns the rest of `path` after `/` and the whole segment `segment` that start it, as a path
/// that starts with `/`, if they start it.
fn after_segment<'a>(path: &'a str, segment: &str) -> Option<&'a str> {
    let rest = path.strip_prefix('/')?.strip_prefix(segment)?;
    if rest.is_empty() {
        Some("/")
    } else {
        rest.starts_with('/').then_some(rest)
    }
}

#[cfg(test)]
mod tests;
