// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! The `*` glob of record-name and channel-name patterns.

/// Match `name` against a `*` glob, ASCII case-insensitively. A `*`
/// stands for any run of characters, the empty run included; a bare `*`
/// matches every name. The literal pieces between stars must appear in
/// order: the first anchored at the start, the last at the end, the rest
/// anywhere in between.
pub(crate) fn matches(pattern: &str, name: &str) -> bool {
    matches_lowercase(&pattern.to_ascii_lowercase(), &name.to_ascii_lowercase())
}

/// As [`matches`], for a pattern and a name already in ASCII lowercase.
pub(crate) fn matches_lowercase(pattern: &str, name: &str) -> bool {
    let mut pieces = pattern.split('*');
    let first = pieces.next().unwrap_or_default();
    let Some(rest) = name.strip_prefix(first) else {
        return false;
    };
    let pieces: Vec<&str> = pieces.collect();
    let Some((last, middle)) = pieces.split_last() else {
        // No star at all: the pattern is a plain name.
        return rest.is_empty();
    };
    let Some(mut rest) = rest.strip_suffix(last) else {
        return false;
    };
    for piece in middle {
        match rest.find(piece) {
            Some(at) => rest = &rest[at + piece.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn anchors_ends_and_orders_pieces() {
        // Ends are anchored, middle pieces must appear in order.
        assert!(matches("http.*.header", "http.req.header"));
        assert!(matches("http.*.header", "http.a.b.header"));
        assert!(!matches("http.*.header", "http.header"));
        assert!(!matches("http.*.header", "http.req.headers"));
        assert!(matches("a*b*c", "abc"));
        assert!(matches("a*b*c", "a1b2c"));
        assert!(!matches("a*b*c", "acb"));
        assert!(!matches("a*b*c", "ab"));
        // A star matches the empty run, and leading/trailing stars work
        // as prefix/suffix.
        assert!(matches("req*", "req"));
        assert!(matches("*req", "req"));
        assert!(matches("*req*", "req"));
        assert!(!matches("*req*", "resp"));
        // Each piece is consumed once.
        assert!(!matches("a*a", "a"));
        assert!(matches("a*a", "aa"));
        // ASCII case-insensitive on both sides.
        assert!(matches("HTTP.*", "http.req"));
        assert!(matches("http.*", "HTTP.REQ"));
        // No star at all is an exact compare.
        assert!(matches("req", "REQ"));
        assert!(!matches("req", "request"));
    }

    #[test]
    fn bare_star_and_runs() {
        assert!(matches("*", "anything"));
        assert!(matches("*", "a-b.c"));
        assert!(matches("**", "x"));
        assert!(matches("a**b", "ab"));
        assert!(matches("a**b", "a-x-b"));
        assert!(!matches("a**b", "ba"));
    }
}
