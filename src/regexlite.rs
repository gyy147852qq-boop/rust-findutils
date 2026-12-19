//! A tiny dependency-free regex engine used by `find -regex` / `-iregex`.
//!
//! GNU find supports several regular expression syntaxes through `-regextype`.
//! This engine implements the practical core of three of them:
//!
//! * [`RegexSyntax::Emacs`] (GNU default, `findutils-default`, `emacs`):
//!   `+` and `?` are operators; grouping/alternation use `\(`, `\)`, `\|`;
//!   bare `(`, `)`, `|`, `{`, `}` and `\{m,n\}` are literals (GNU findutils'
//!   Emacs syntax does not implement interval operators).
//! * [`RegexSyntax::Basic`] (`posix-basic`, `grep`, `sed`, `ed`): like Emacs,
//!   except `+` and `?` also require a backslash (`\+`, `\?`), and intervals
//!   use `\{m,n\}`.
//! * [`RegexSyntax::Extended`] (`posix-extended`, `egrep`, `awk`, ...): bare
//!   `( ) | + ? {m,n}` are operators and backslashes quote them.
//!
//! Common to all syntaxes: `. ^ $ *`, bracket expressions `[abc]`, `[^a-z]`,
//! POSIX classes `[[:digit:]]` (also `[[:^digit:]]`), escapes `\d \D \w \W
//! \s \S \t \n \r`, and GNU-style `\w`/`\s` classes. Matching is whole-string
//! (anchored at both ends), mirroring GNU `find -regex`.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegexSyntax {
    Extended,
    Basic,
    Emacs,
}

impl RegexSyntax {
    /// Map a GNU `find -regextype` name to its supported syntax family.
    pub fn from_regextype(name: &str) -> Result<Self, String> {
        match name {
            "findutils-default" | "emacs" => Ok(RegexSyntax::Emacs),
            "ed" | "sed" | "grep" | "posix-basic" | "posix-minimal-basic" => {
                Ok(RegexSyntax::Basic)
            }
            "awk" | "gnu-awk" | "posix-awk" | "egrep" | "posix-egrep" | "posix-extended" => {
                Ok(RegexSyntax::Extended)
            }
            _ => Err(format!(
                "Unknown regular expression type '{name}'; valid types are 'findutils-default', 'ed', 'emacs', 'gnu-awk', 'grep', 'posix-awk', 'awk', 'posix-basic', 'posix-egrep', 'egrep', 'posix-extended', 'posix-minimal-basic', 'sed'"
            )),
        }
    }
}

#[derive(Clone, Debug)]
enum Node {
    Any,
    Char(char),
    Class {
        neg: bool,
        items: Vec<ClassItem>,
    },
    Start,
    End,
    Seq(Vec<Node>),
    Alt(Vec<Node>),
    Repeat {
        node: Box<Node>,
        min: usize,
        max: Option<usize>,
    },
}

#[derive(Clone, Copy, Debug)]
enum PosixClass {
    Alnum,
    Alpha,
    Blank,
    Cntrl,
    Digit,
    Graph,
    Lower,
    Print,
    Punct,
    Space,
    Upper,
    Xdigit,
}

impl PosixClass {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "alnum" => PosixClass::Alnum,
            "alpha" => PosixClass::Alpha,
            "blank" => PosixClass::Blank,
            "cntrl" => PosixClass::Cntrl,
            "digit" => PosixClass::Digit,
            "graph" => PosixClass::Graph,
            "lower" => PosixClass::Lower,
            "print" => PosixClass::Print,
            "punct" => PosixClass::Punct,
            "space" => PosixClass::Space,
            "upper" => PosixClass::Upper,
            "xdigit" => PosixClass::Xdigit,
            _ => return None,
        })
    }

    fn matches(self, c: char, ignore_case: bool) -> bool {
        // POSIX classes are defined for the C/POSIX locale's ASCII repertoire.
        match self {
            PosixClass::Alnum => c.is_ascii_alphanumeric(),
            PosixClass::Alpha => c.is_ascii_alphabetic(),
            PosixClass::Blank => c == ' ' || c == '\t',
            PosixClass::Cntrl => c.is_ascii_control(),
            PosixClass::Digit => c.is_ascii_digit(),
            PosixClass::Graph => c.is_ascii_graphic(),
            PosixClass::Lower => {
                if ignore_case {
                    c.is_ascii_alphabetic()
                } else {
                    c.is_ascii_lowercase()
                }
            }
            PosixClass::Print => c.is_ascii_graphic() || c == ' ',
            PosixClass::Punct => c.is_ascii_punctuation(),
            PosixClass::Space => matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c'),
            PosixClass::Upper => {
                if ignore_case {
                    c.is_ascii_alphabetic()
                } else {
                    c.is_ascii_uppercase()
                }
            }
            PosixClass::Xdigit => c.is_ascii_hexdigit(),
        }
    }
}

#[derive(Clone, Debug)]
enum ClassItem {
    Ch(char),
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
    Posix(PosixClass, bool),
}

#[derive(Clone, Copy)]
enum Quant {
    Star,
    Plus,
    Quest,
    Bounds(usize, Option<usize>),
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
    ignore_case: bool,
    syntax: RegexSyntax,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }
    fn at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }
    fn next(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }
    fn fold(&self, c: char) -> char {
        if self.ignore_case {
            c.to_lowercase().next().unwrap_or(c)
        } else {
            c
        }
    }
    fn at_alt(&self) -> bool {
        match self.syntax {
            RegexSyntax::Extended => self.at(0) == Some('|'),
            RegexSyntax::Basic | RegexSyntax::Emacs => {
                self.at(0) == Some('\\') && self.at(1) == Some('|')
            }
        }
    }
    fn at_group_close(&self) -> bool {
        match self.syntax {
            RegexSyntax::Extended => self.at(0) == Some(')'),
            RegexSyntax::Basic | RegexSyntax::Emacs => {
                self.at(0) == Some('\\') && self.at(1) == Some(')')
            }
        }
    }
    fn at_group_open(&self) -> bool {
        match self.syntax {
            RegexSyntax::Extended => self.at(0) == Some('('),
            RegexSyntax::Basic | RegexSyntax::Emacs => {
                self.at(0) == Some('\\') && self.at(1) == Some('(')
            }
        }
    }
    fn parse_alt(&mut self) -> Result<Node, String> {
        let mut branches = vec![self.parse_seq()?];
        while self.at_alt() {
            if self.syntax == RegexSyntax::Extended {
                self.next();
            } else {
                self.next();
                self.next();
            }
            branches.push(self.parse_seq()?);
        }
        Ok(if branches.len() == 1 {
            branches.pop().unwrap()
        } else {
            Node::Alt(branches)
        })
    }
    fn parse_seq(&mut self) -> Result<Node, String> {
        let mut nodes = Vec::new();
        while self.pos < self.chars.len() {
            if self.at_group_close() || self.at_alt() {
                break;
            }
            let atom = self.parse_atom()?;
            let node = self.parse_quantifier(atom)?;
            nodes.push(node);
        }
        Ok(if nodes.len() == 1 {
            nodes.pop().unwrap()
        } else {
            Node::Seq(nodes)
        })
    }
    fn parse_atom(&mut self) -> Result<Node, String> {
        if self.at_group_open() {
            if self.syntax == RegexSyntax::Extended {
                self.next();
            } else {
                self.next();
                self.next();
            }
            let inner = self.parse_alt()?;
            if !self.at_group_close() {
                return Err("Unmatched ( or \\(".to_string());
            }
            if self.syntax == RegexSyntax::Extended {
                self.next();
            } else {
                self.next();
                self.next();
            }
            return Ok(inner);
        }
        let c = self
            .next()
            .ok_or_else(|| "Unexpected end of pattern".to_string())?;
        match c {
            '.' => Ok(Node::Any),
            '^' => Ok(Node::Start),
            '$' => Ok(Node::End),
            '\\' => self.parse_escape_atom(),
            '[' => self.parse_class(),
            '*' => Err("Invalid preceding regular expression".to_string()),
            '+' | '?' => {
                if self.syntax == RegexSyntax::Basic {
                    Ok(Node::Char(self.fold(c)))
                } else {
                    Err("Invalid preceding regular expression".to_string())
                }
            }
            ')' if self.syntax == RegexSyntax::Extended => Err("Unmatched ) or \\)".to_string()),
            '(' if self.syntax == RegexSyntax::Extended => Err("Unmatched ( or \\(".to_string()),
            other => Ok(Node::Char(self.fold(other))),
        }
    }
    fn parse_escape_atom(&mut self) -> Result<Node, String> {
        let e = self
            .next()
            .ok_or_else(|| "Trailing backslash".to_string())?;
        match e {
            'd' => Ok(Node::Class {
                neg: false,
                items: vec![ClassItem::Digit(false)],
            }),
            'D' => Ok(Node::Class {
                neg: true,
                items: vec![ClassItem::Digit(false)],
            }),
            'w' => Ok(Node::Class {
                neg: false,
                items: vec![ClassItem::Word(false)],
            }),
            'W' => Ok(Node::Class {
                neg: true,
                items: vec![ClassItem::Word(false)],
            }),
            's' => Ok(Node::Class {
                neg: false,
                items: vec![ClassItem::Space(false)],
            }),
            'S' => Ok(Node::Class {
                neg: true,
                items: vec![ClassItem::Space(false)],
            }),
            't' => Ok(Node::Char('\t')),
            'n' => Ok(Node::Char('\n')),
            'r' => Ok(Node::Char('\r')),
            '+' | '?' if self.syntax == RegexSyntax::Basic => {
                Err("Invalid preceding regular expression".to_string())
            }
            '{' if self.syntax != RegexSyntax::Extended => {
                // A stray `\{` without a preceding atom is treated literally.
                Ok(Node::Char(self.fold('{')))
            }
            '(' | ')' | '|' if self.syntax != RegexSyntax::Extended => {
                // Grouping/alternation escapes are consumed by the sequence and
                // alternation parser; reaching here means an unmatched token.
                Err("Unmatched ) or \\)".to_string())
            }
            other => Ok(Node::Char(self.fold(other))),
        }
    }
    fn parse_class(&mut self) -> Result<Node, String> {
        let mut neg = false;
        if self.peek() == Some('^') {
            neg = true;
            self.next();
        }
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let c = self
                .next()
                .ok_or_else(|| "Unmatched [, [^, [:, [., or [=".to_string())?;
            if c == ']' && !first {
                break;
            }
            first = false;
            if c == '[' && self.peek() == Some(':') {
                self.next();
                let mut name = String::new();
                let mut closed = false;
                while let Some(x) = self.next() {
                    if x == ':' && self.peek() == Some(']') {
                        self.next();
                        closed = true;
                        break;
                    }
                    name.push(x);
                }
                if !closed {
                    return Err("Invalid character class name".to_string());
                }
                let (class_neg, class_name) = match name.strip_prefix('^') {
                    Some(rest) => (true, rest),
                    None => (false, name.as_str()),
                };
                let kind = PosixClass::from_name(class_name)
                    .ok_or_else(|| "Invalid character class name".to_string())?;
                items.push(ClassItem::Posix(kind, class_neg));
                continue;
            }
            let ch = if c == '\\' {
                let e = self
                    .next()
                    .ok_or_else(|| "Trailing backslash".to_string())?;
                match e {
                    'd' => {
                        items.push(ClassItem::Digit(false));
                        continue;
                    }
                    'D' => {
                        items.push(ClassItem::Digit(true));
                        continue;
                    }
                    'w' => {
                        items.push(ClassItem::Word(false));
                        continue;
                    }
                    'W' => {
                        items.push(ClassItem::Word(true));
                        continue;
                    }
                    's' => {
                        items.push(ClassItem::Space(false));
                        continue;
                    }
                    'S' => {
                        items.push(ClassItem::Space(true));
                        continue;
                    }
                    't' => '\t',
                    'n' => '\n',
                    'r' => '\r',
                    other => other,
                }
            } else {
                c
            };
            if self.peek() == Some('-') && self.at(1).is_some_and(|x| x != ']') {
                self.next(); // '-'
                let hi = self
                    .next()
                    .ok_or_else(|| "Unmatched [, [^, [:, [., or [=".to_string())?;
                let hi = if hi == '\\' {
                    self.next()
                        .ok_or_else(|| "Trailing backslash".to_string())?
                } else {
                    hi
                };
                items.push(ClassItem::Range(self.fold(ch), self.fold(hi)));
            } else {
                items.push(ClassItem::Ch(self.fold(ch)));
            }
        }
        Ok(Node::Class { neg, items })
    }
    fn take_interval_numbers(&mut self) -> Result<(usize, Option<usize>), String> {
        let mut digits = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                digits.push(c);
                self.next();
            } else {
                break;
            }
        }
        if digits.is_empty() {
            return Err("Invalid content of \\{\\}".to_string());
        }
        let min: usize = digits
            .parse()
            .map_err(|_| "Invalid content of \\{\\}".to_string())?;
        let max = if self.peek() == Some(',') {
            self.next();
            let mut digits2 = String::new();
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() {
                    digits2.push(c);
                    self.next();
                } else {
                    break;
                }
            }
            if digits2.is_empty() {
                None
            } else {
                Some(
                    digits2
                        .parse::<usize>()
                        .map_err(|_| "Invalid content of \\{\\}".to_string())?,
                )
            }
        } else {
            Some(min)
        };
        if let Some(m) = max {
            if m < min {
                return Err("Invalid content of \\{\\}".to_string());
            }
        }
        Ok((min, max))
    }
    fn take_escaped_interval(&mut self) -> Result<Option<Quant>, String> {
        // Caller guarantees `at(0) == '\\'`, `at(1) == '{'`, `at(2)` is a digit.
        self.next(); // backslash
        self.next(); // '{'
        let (min, max) = self.take_interval_numbers()?;
        if self.at(0) == Some('\\') && self.at(1) == Some('}') {
            self.next();
            self.next();
            Ok(Some(Quant::Bounds(min, max)))
        } else {
            Err("Invalid content of \\{\\}".to_string())
        }
    }
    fn take_bare_interval(&mut self) -> Result<Option<Quant>, String> {
        // Caller guarantees `at(0) == '{'` and `at(1)` is a digit.
        self.next(); // '{'
        let (min, max) = self.take_interval_numbers()?;
        if self.at(0) == Some('}') {
            self.next();
            Ok(Some(Quant::Bounds(min, max)))
        } else {
            Err("Invalid content of \\{\\}".to_string())
        }
    }
    fn take_quantifier(&mut self) -> Result<Option<Quant>, String> {
        let c = match self.peek() {
            Some(c) => c,
            None => return Ok(None),
        };
        match c {
            '*' => {
                self.next();
                Ok(Some(Quant::Star))
            }
            '+' | '?' if self.syntax != RegexSyntax::Basic => {
                self.next();
                Ok(Some(if c == '+' { Quant::Plus } else { Quant::Quest }))
            }
            '\\' => {
                let e = self.at(1);
                match self.syntax {
                    RegexSyntax::Basic => match e {
                        Some('+') => {
                            self.next();
                            self.next();
                            Ok(Some(Quant::Plus))
                        }
                        Some('?') => {
                            self.next();
                            self.next();
                            Ok(Some(Quant::Quest))
                        }
                        Some('{') if self.at(2).is_some_and(|x| x.is_ascii_digit()) => {
                            self.take_escaped_interval()
                        }
                        _ => Ok(None),
                    },
                    RegexSyntax::Emacs => Ok(None),
                    RegexSyntax::Extended => Ok(None),
                }
            }
            '{' if self.syntax == RegexSyntax::Extended
                && self.at(1).is_some_and(|x| x.is_ascii_digit()) =>
            {
                self.take_bare_interval()
            }
            _ => Ok(None),
        }
    }
    fn quantifier_ahead(&self) -> bool {
        match self.peek() {
            Some('*') => true,
            Some('+') | Some('?') => self.syntax != RegexSyntax::Basic,
            Some('{') => {
                self.syntax == RegexSyntax::Extended
                    && self.at(1).is_some_and(|x| x.is_ascii_digit())
            }
            Some('\\') => match self.syntax {
                RegexSyntax::Basic => match self.at(1) {
                    Some('+') | Some('?') => true,
                    Some('{') => self.at(2).is_some_and(|x| x.is_ascii_digit()),
                    _ => false,
                },
                RegexSyntax::Emacs => false,
                RegexSyntax::Extended => false,
            },
            _ => false,
        }
    }
    fn parse_quantifier(&mut self, atom: Node) -> Result<Node, String> {
        let q = match self.take_quantifier()? {
            Some(q) => q,
            None => return Ok(atom),
        };
        let node = match q {
            Quant::Star => Node::Repeat {
                node: Box::new(atom),
                min: 0,
                max: None,
            },
            Quant::Plus => Node::Repeat {
                node: Box::new(atom),
                min: 1,
                max: None,
            },
            Quant::Quest => Node::Repeat {
                node: Box::new(atom),
                min: 0,
                max: Some(1),
            },
            Quant::Bounds(min, max) => Node::Repeat {
                node: Box::new(atom),
                min,
                max,
            },
        };
        if self.quantifier_ahead() {
            return Err("Invalid preceding regular expression".to_string());
        }
        Ok(node)
    }
}

/// A compiled regular expression.
#[derive(Clone, Debug)]
pub struct Regex {
    root: Node,
    ignore_case: bool,
    source: String,
}

impl Regex {
    /// Compile using the extended (ERE-like) syntax. Kept for compatibility;
    /// `find` itself uses [`Regex::new_with_syntax`] with GNU's default Emacs
    /// syntax.
    pub fn new(pattern: &str, ignore_case: bool) -> Result<Self, String> {
        Self::new_with_syntax(pattern, ignore_case, RegexSyntax::Extended)
    }

    pub fn new_with_syntax(
        pattern: &str,
        ignore_case: bool,
        syntax: RegexSyntax,
    ) -> Result<Self, String> {
        let mut p = Parser {
            chars: pattern.chars().collect(),
            pos: 0,
            ignore_case,
            syntax,
        };
        let root = p.parse_alt()?;
        if p.pos != p.chars.len() {
            if p.at_group_close() {
                return Err("Unmatched ) or \\)".to_string());
            }
            return Err(format!(
                "Unexpected '{}' at position {}",
                p.chars[p.pos], p.pos
            ));
        }
        Ok(Regex {
            root,
            ignore_case,
            source: pattern.to_string(),
        })
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// Whole-string match (implicitly anchored at both ends like GNU find).
    pub fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let ends = collect(&self.root, &chars, 0, self.ignore_case);
        ends.contains(&chars.len())
    }
}

fn fold(c: char, ignore_case: bool) -> char {
    if ignore_case {
        c.to_lowercase().next().unwrap_or(c)
    } else {
        c
    }
}

/// Return every end position reachable after matching `node` starting at `pos`.
fn collect(node: &Node, chars: &[char], pos: usize, ic: bool) -> Vec<usize> {
    match node {
        Node::Any => {
            if pos < chars.len() {
                vec![pos + 1]
            } else {
                vec![]
            }
        }
        Node::Char(c) => {
            if pos < chars.len() && fold(chars[pos], ic) == *c {
                vec![pos + 1]
            } else {
                vec![]
            }
        }
        Node::Class { neg, items } => {
            if pos >= chars.len() {
                return vec![];
            }
            let raw = chars[pos];
            let ch = fold(raw, ic);
            let mut hit = false;
            for item in items {
                let m = match item {
                    ClassItem::Ch(c) => ch == *c,
                    ClassItem::Range(lo, hi) => *lo <= ch && ch <= *hi,
                    ClassItem::Digit(negated) => raw.is_ascii_digit() != *negated,
                    ClassItem::Word(negated) => (raw.is_alphanumeric() || raw == '_') != *negated,
                    ClassItem::Space(negated) => raw.is_whitespace() != *negated,
                    ClassItem::Posix(kind, negated) => kind.matches(raw, ic) != *negated,
                };
                if m {
                    hit = true;
                    break;
                }
            }
            if hit != *neg {
                vec![pos + 1]
            } else {
                vec![]
            }
        }
        Node::Start => {
            if pos == 0 {
                vec![pos]
            } else {
                vec![]
            }
        }
        Node::End => {
            if pos == chars.len() {
                vec![pos]
            } else {
                vec![]
            }
        }
        Node::Seq(nodes) => {
            let mut cur = vec![pos];
            for n in nodes {
                let mut next = Vec::new();
                for p in cur {
                    for e in collect(n, chars, p, ic) {
                        if !next.contains(&e) {
                            next.push(e);
                        }
                    }
                }
                if next.is_empty() {
                    return vec![];
                }
                cur = next;
            }
            cur
        }
        Node::Alt(branches) => {
            let mut out = Vec::new();
            for b in branches {
                for e in collect(b, chars, pos, ic) {
                    if !out.contains(&e) {
                        out.push(e);
                    }
                }
            }
            out
        }
        Node::Repeat { node, min, max } => {
            // Breadth-first expansion; bounded by string length for `max = None`.
            let mut results = Vec::new();
            let mut frontier = vec![pos];
            let mut count = 0usize;
            if *min == 0 {
                results.push(pos);
            }
            let hard_max = max.unwrap_or(chars.len() + 1);
            while !frontier.is_empty() && count < hard_max {
                let mut next = Vec::new();
                for p in &frontier {
                    for e in collect(node, chars, *p, ic) {
                        if !next.contains(&e) {
                            next.push(e);
                        }
                    }
                }
                count += 1;
                if count >= *min {
                    for e in &next {
                        if !results.contains(e) {
                            results.push(*e);
                        }
                    }
                }
                if next == frontier {
                    // Zero-width repeated match: stop to avoid infinite loops.
                    break;
                }
                frontier = next;
            }
            results
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(p: &str, t: &str) -> bool {
        Regex::new(p, false).unwrap().is_match(t)
    }

    fn ms(syntax: RegexSyntax, p: &str, t: &str) -> bool {
        Regex::new_with_syntax(p, false, syntax)
            .unwrap()
            .is_match(t)
    }

    #[test]
    fn literals_and_wildcards() {
        assert!(m("abc", "abc"));
        assert!(!m("abc", "abcd"));
        assert!(m("a.c", "abc"));
        assert!(m(".*\\.rs", "src/main.rs"));
        assert!(m("a+b", "aaab"));
        assert!(!m("a+b", "b"));
        assert!(m("ab?c", "ac"));
        assert!(m("ab?c", "abc"));
    }

    #[test]
    fn classes_anchors_alternation() {
        assert!(m("[a-z]+[0-9]+", "abc123"));
        assert!(!m("[^a-z]+", "abc"));
        assert!(m("(foo|bar)\\.txt", "bar.txt"));
        assert!(m("^exact$", "exact"));
        assert!(!m("\\d+", "12a"));
        assert!(m("\\w+", "ab_1"));
    }

    #[test]
    fn intervals() {
        assert!(m("a{2,3}", "aa"));
        assert!(m("a{2,3}", "aaa"));
        assert!(!m("a{2,3}", "a"));
        assert!(!m("a{2,3}", "aaaa"));
        assert!(m("a{2}", "aa"));
        assert!(!m("a{2}", "a"));
        assert!(m("a{2,}", "aaaaa"));
        assert!(m("x{0}y", "y"));
        assert!(m("(ab){2}", "abab"));
        assert!(Regex::new("a{3,2}", false).is_err());
        assert!(Regex::new("a{2", false).is_err());
    }

    #[test]
    fn posix_character_classes() {
        assert!(m("[[:digit:]]+", "123"));
        assert!(!m("[[:digit:]]+", "12a"));
        assert!(m("[[:alpha:]][[:alnum:]]*", "a1b2"));
        assert!(m("[[:upper:]][[:lower:]]+", "Abc"));
        assert!(!m("[[:upper:]][[:lower:]]+", "abc"));
        assert!(m("[[:space:]]", " "));
        assert!(m("[[:xdigit:]]+", "DEADbeef09"));
        assert!(m("[[:punct:]]", "!"));
        assert!(m("[[:^digit:]]+", "abc"));
        assert!(!m("[[:^digit:]]+", "a1"));
        assert!(Regex::new("[[:bogus:]]", false).is_err());
        let r = Regex::new_with_syntax("[[:upper:]]+", true, RegexSyntax::Extended).unwrap();
        assert!(r.is_match("abc"));
    }

    #[test]
    fn syntaxes_grouping_and_quantifiers() {
        // Extended: bare operators, escaped ones are literals.
        assert!(ms(RegexSyntax::Extended, "(foo|bar)+", "foobarfoo"));
        assert!(ms(RegexSyntax::Extended, "a\\+", "a+"));
        assert!(!ms(RegexSyntax::Extended, "a\\+", "aa"));
        assert!(ms(RegexSyntax::Extended, "a{1,2}", "aa"));
        // Basic: escaped operators, bare + ? ( ) | { } are literals.
        assert!(ms(RegexSyntax::Basic, "\\(foo\\|bar\\)\\+", "foobar"));
        assert!(ms(RegexSyntax::Basic, "(foo|bar)", "(foo|bar)"));
        assert!(ms(RegexSyntax::Basic, "a\\+", "aaa"));
        assert!(ms(RegexSyntax::Basic, "a+", "a+"));
        assert!(ms(RegexSyntax::Basic, "a\\{2\\}", "aa"));
        assert!(ms(RegexSyntax::Basic, "a{2}", "a{2}"));
        // Emacs (GNU find default): + ? are bare operators; grouping and
        // alternation need backslashes, and braces are literal characters
        // (GNU findutils' Emacs syntax does not implement intervals).
        assert!(ms(RegexSyntax::Emacs, "\\(foo\\|bar\\)", "bar"));
        assert!(ms(RegexSyntax::Emacs, "(foo|bar)", "(foo|bar)"));
        assert!(ms(RegexSyntax::Emacs, "a+", "aaa"));
        assert!(ms(RegexSyntax::Emacs, "a\\+", "a+"));
        assert!(ms(RegexSyntax::Emacs, "ab?", "a"));
        assert!(ms(RegexSyntax::Emacs, "a\\{2\\}", "a{2}"));
        assert!(!ms(RegexSyntax::Emacs, "a\\{2\\}", "aa"));
        assert!(ms(RegexSyntax::Emacs, "a{2}", "a{2}"));
    }

    #[test]
    fn regextype_mapping() {
        assert_eq!(
            RegexSyntax::from_regextype("emacs").unwrap(),
            RegexSyntax::Emacs
        );
        assert_eq!(
            RegexSyntax::from_regextype("findutils-default").unwrap(),
            RegexSyntax::Emacs
        );
        assert_eq!(
            RegexSyntax::from_regextype("posix-basic").unwrap(),
            RegexSyntax::Basic
        );
        assert_eq!(
            RegexSyntax::from_regextype("sed").unwrap(),
            RegexSyntax::Basic
        );
        assert_eq!(
            RegexSyntax::from_regextype("posix-extended").unwrap(),
            RegexSyntax::Extended
        );
        assert_eq!(
            RegexSyntax::from_regextype("awk").unwrap(),
            RegexSyntax::Extended
        );
        let err = RegexSyntax::from_regextype("bogus").unwrap_err();
        assert!(err.contains("Unknown regular expression type 'bogus'"));
        assert!(err.contains("posix-extended"));
    }

    #[test]
    fn case_insensitive() {
        let r = Regex::new("[a-z]+", true).unwrap();
        assert!(r.is_match("ABC"));
    }
}
