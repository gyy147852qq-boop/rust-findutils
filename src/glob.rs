//! Shell-style wildcard matching for `find -name` / `-path` / `-iname`.
//!
//! Supported syntax: `*`, `?`, `[abc]`, `[a-z]`, `[!abc]` / `[^abc]`, `\x` escapes.
//! Unlike POSIX `fnmatch` with `FNM_PATHNAME`, `*` also matches path separators —
//! this matches GNU find's `-path` semantics.

/// Case sensitivity switch for pattern matching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Case {
    Sensitive,
    Insensitive,
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

fn eq(a: char, b: char, case: Case) -> bool {
    match case {
        Case::Sensitive => a == b,
        Case::Insensitive => lower(a) == lower(b),
    }
}

/// Match `text` against shell wildcard `pattern`.
pub fn wildcard_match(pattern: &str, text: &str, case: Case) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    match_here(&p, 0, &t, 0, case)
}

/// Match raw pattern/text bytes. Valid UTF-8 pairs keep the char-aware
/// matcher above; otherwise match byte-wise with ASCII case folding.
pub fn wildcard_match_raw(pattern: &[u8], text: &[u8], case: Case) -> bool {
    match (std::str::from_utf8(pattern), std::str::from_utf8(text)) {
        (Ok(p), Ok(t)) => wildcard_match(p, t, case),
        _ => wildcard_match_bytes(pattern, text, case),
    }
}

/// Byte-wise shell wildcard matching for non-UTF-8 paths/patterns.
pub fn wildcard_match_bytes(pattern: &[u8], text: &[u8], case: Case) -> bool {
    match_here_bytes(pattern, 0, text, 0, case)
}

fn lower_byte(b: u8, case: Case) -> u8 {
    match case {
        Case::Sensitive => b,
        Case::Insensitive if b.is_ascii_uppercase() => b + 32,
        Case::Insensitive => b,
    }
}

fn eq_byte(a: u8, b: u8, case: Case) -> bool {
    lower_byte(a, case) == lower_byte(b, case)
}

fn match_here_bytes(p: &[u8], pi: usize, t: &[u8], ti: usize, case: Case) -> bool {
    if pi == p.len() {
        return ti == t.len();
    }
    match p[pi] {
        b'*' => {
            let mut next = pi + 1;
            while next < p.len() && p[next] == b'*' {
                next += 1;
            }
            for k in ti..=t.len() {
                if match_here_bytes(p, next, t, k, case) {
                    return true;
                }
            }
            false
        }
        b'?' => ti < t.len() && match_here_bytes(p, pi + 1, t, ti + 1, case),
        b'\\' => {
            if pi + 1 < p.len() {
                ti < t.len()
                    && eq_byte(p[pi + 1], t[ti], case)
                    && match_here_bytes(p, pi + 2, t, ti + 1, case)
            } else {
                ti < t.len() && t[ti] == b'\\' && match_here_bytes(p, pi + 1, t, ti + 1, case)
            }
        }
        b'[' => {
            if ti >= t.len() {
                return false;
            }
            if let Some((matched, end)) = match_class_bytes(p, pi, t[ti], case) {
                matched && match_here_bytes(p, end, t, ti + 1, case)
            } else {
                t[ti] == b'[' && match_here_bytes(p, pi + 1, t, ti + 1, case)
            }
        }
        c => {
            ti < t.len() && eq_byte(c, t[ti], case) && match_here_bytes(p, pi + 1, t, ti + 1, case)
        }
    }
}

fn match_class_bytes(p: &[u8], pi: usize, ch: u8, case: Case) -> Option<(bool, usize)> {
    let mut i = pi + 1;
    let mut negate = false;
    if i < p.len() && (p[i] == b'!' || p[i] == b'^') {
        negate = true;
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    while i < p.len() {
        if p[i] == b']' && !first {
            return Some((matched != negate, i + 1));
        }
        first = false;
        if p[i] == b'[' && i + 1 < p.len() && p[i + 1] == b':' {
            if let Some(end) = find_char_class_end_bytes(p, i + 2) {
                if byte_in_posix_class(&p[i + 2..end], ch) {
                    matched = true;
                }
                i = end + 2;
                continue;
            }
        }
        let lo = if p[i] == b'\\' && i + 1 < p.len() {
            i += 1;
            p[i]
        } else {
            p[i]
        };
        if i + 2 < p.len() && p[i + 1] == b'-' && p[i + 2] != b']' {
            let hi = if p[i + 2] == b'\\' && i + 3 < p.len() {
                i += 1;
                p[i + 2]
            } else {
                p[i + 2]
            };
            let (c, l, h) = (
                lower_byte(ch, case),
                lower_byte(lo, case),
                lower_byte(hi, case),
            );
            if l <= c && c <= h {
                matched = true;
            }
            i += 3;
            continue;
        }
        if eq_byte(lo, ch, case) {
            matched = true;
        }
        i += 1;
    }
    None
}

fn find_char_class_end_bytes(p: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 1 < p.len() {
        if p[i] == b':' && p[i + 1] == b']' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn byte_in_posix_class(name: &[u8], ch: u8) -> bool {
    match name {
        b"alpha" => ch.is_ascii_alphabetic(),
        b"alnum" => ch.is_ascii_alphanumeric(),
        b"digit" => ch.is_ascii_digit(),
        b"lower" => ch.is_ascii_lowercase(),
        b"upper" => ch.is_ascii_uppercase(),
        b"space" => ch.is_ascii_whitespace(),
        b"blank" => ch == b' ' || ch == b'\t',
        b"punct" => ch.is_ascii_punctuation(),
        b"xdigit" => ch.is_ascii_hexdigit(),
        b"print" => (0x20..=0x7e).contains(&ch),
        b"graph" => (0x21..=0x7e).contains(&ch),
        b"cntrl" => ch < 0x20 || ch == 0x7f,
        _ => false,
    }
}

fn match_here(p: &[char], pi: usize, t: &[char], ti: usize, case: Case) -> bool {
    if pi == p.len() {
        return ti == t.len();
    }
    match p[pi] {
        '*' => {
            // Collapse consecutive stars.
            let mut next = pi + 1;
            while next < p.len() && p[next] == '*' {
                next += 1;
            }
            // Try matching zero or more characters.
            for k in ti..=t.len() {
                if match_here(p, next, t, k, case) {
                    return true;
                }
            }
            false
        }
        '?' => ti < t.len() && match_here(p, pi + 1, t, ti + 1, case),
        '\\' => {
            if pi + 1 < p.len() {
                ti < t.len() && eq(p[pi + 1], t[ti], case) && match_here(p, pi + 2, t, ti + 1, case)
            } else {
                ti < t.len() && t[ti] == '\\' && match_here(p, pi + 1, t, ti + 1, case)
            }
        }
        '[' => {
            if ti >= t.len() {
                return false;
            }
            if let Some((matched, end)) = match_class(p, pi, t[ti], case) {
                matched && match_here(p, end, t, ti + 1, case)
            } else {
                // Unterminated '[' is treated as a literal.
                t[ti] == '[' && match_here(p, pi + 1, t, ti + 1, case)
            }
        }
        c => ti < t.len() && eq(c, t[ti], case) && match_here(p, pi + 1, t, ti + 1, case),
    }
}

/// Try to parse a bracket expression starting at `p[pi] == '['`.
/// Returns `(matched_char, index_after_closing_bracket)`, or `None` if unterminated.
fn match_class(p: &[char], pi: usize, ch: char, case: Case) -> Option<(bool, usize)> {
    let mut i = pi + 1;
    let mut negate = false;
    if i < p.len() && (p[i] == '!' || p[i] == '^') {
        negate = true;
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    while i < p.len() {
        if p[i] == ']' && !first {
            return Some((matched != negate, i + 1));
        }
        first = false;
        // POSIX character classes like [:alpha:]
        if p[i] == '[' && i + 1 < p.len() && p[i + 1] == ':' {
            if let Some(end) = find_char_class_end(p, i + 2) {
                let name: String = p[i + 2..end].iter().collect();
                if char_in_posix_class(&name, ch) {
                    matched = true;
                }
                i = end + 2;
                continue;
            }
        }
        let lo = if p[i] == '\\' && i + 1 < p.len() {
            i += 1;
            p[i]
        } else {
            p[i]
        };
        // Range a-z
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            let hi = if p[i + 2] == '\\' && i + 3 < p.len() {
                i += 1;
                p[i + 2]
            } else {
                p[i + 2]
            };
            let (c, l, h) = match case {
                Case::Sensitive => (ch, lo, hi),
                Case::Insensitive => (lower(ch), lower(lo), lower(hi)),
            };
            if l <= c && c <= h {
                matched = true;
            }
            i += 3;
            continue;
        }
        if eq(lo, ch, case) {
            matched = true;
        }
        i += 1;
    }
    None
}

fn find_char_class_end(p: &[char], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 1 < p.len() {
        if p[i] == ':' && p[i + 1] == ']' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn char_in_posix_class(name: &str, ch: char) -> bool {
    match name {
        "alpha" => ch.is_alphabetic(),
        "alnum" => ch.is_alphanumeric(),
        "digit" => ch.is_ascii_digit(),
        "lower" => ch.is_lowercase(),
        "upper" => ch.is_uppercase(),
        "space" => ch.is_whitespace(),
        "blank" => ch == ' ' || ch == '\t',
        "punct" => ch.is_ascii_punctuation(),
        "xdigit" => ch.is_ascii_hexdigit(),
        "print" => !ch.is_control(),
        "graph" => !ch.is_control() && !ch.is_whitespace(),
        "cntrl" => ch.is_control(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_star_and_question() {
        assert!(wildcard_match("*.rs", "main.rs", Case::Sensitive));
        assert!(!wildcard_match("*.rs", "main.RS", Case::Sensitive));
        assert!(wildcard_match("*.rs", "main.RS", Case::Insensitive));
        assert!(wildcard_match("a?c", "abc", Case::Sensitive));
        assert!(!wildcard_match("a?c", "ac", Case::Sensitive));
    }

    #[test]
    fn star_matches_slashes_for_paths() {
        assert!(wildcard_match("a/*/c", "a/b/d/c", Case::Sensitive));
        assert!(wildcard_match(
            "*src/*.rs",
            "proj/src/lib.rs",
            Case::Sensitive
        ));
    }

    #[test]
    fn classes_and_ranges() {
        assert!(wildcard_match(
            "file[0-9].txt",
            "file7.txt",
            Case::Sensitive
        ));
        assert!(!wildcard_match(
            "file[0-9].txt",
            "filex.txt",
            Case::Sensitive
        ));
        assert!(wildcard_match("[!a]*", "bcd", Case::Sensitive));
        assert!(!wildcard_match("[!a]*", "abc", Case::Sensitive));
        assert!(wildcard_match("[[:digit:]]*", "3ab", Case::Sensitive));
    }

    #[test]
    fn escapes_and_unterminated_class() {
        assert!(wildcard_match("a\\*b", "a*b", Case::Sensitive));
        assert!(!wildcard_match("a\\*b", "axb", Case::Sensitive));
        assert!(wildcard_match("[abc", "[abc", Case::Sensitive));
    }

    #[test]
    fn byte_matching_distinguishes_invalid_bytes() {
        assert!(wildcard_match_bytes(
            b"a\xff.txt",
            b"a\xff.txt",
            Case::Sensitive
        ));
        assert!(!wildcard_match_bytes(
            b"a\xff.txt",
            b"a\xfe.txt",
            Case::Sensitive
        ));
        assert!(wildcard_match_bytes(
            b"a?.txt",
            b"a\xff.txt",
            Case::Sensitive
        ));
        assert!(wildcard_match_bytes(
            b"A\xff.TXT",
            b"a\xff.txt",
            Case::Insensitive
        ));
        assert!(wildcard_match_bytes(b"[\xff]", b"\xff", Case::Sensitive));
    }

    #[test]
    fn raw_matching_keeps_utf8_char_semantics() {
        assert!(wildcard_match_raw(
            "é?".as_bytes(),
            "éx".as_bytes(),
            Case::Sensitive
        ));
        assert!(wildcard_match_raw(b"x\xff", b"x\xff", Case::Sensitive));
        assert!(!wildcard_match_raw(b"x\xff", b"x\xfe", Case::Sensitive));
    }
}
