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
//! POSIX classes `[[:digit:]]` (also `[[:^digit:]]`), collating symbols
//! `[[.a.]]` and equivalence classes `[[=a=]]` (single-character elements),
//! escapes `\d \D \w \W \s \S \t \n \r`, word boundaries `\b \B`, word
//! starts/ends `\< \>`, and backreferences `\1`..`\9` to earlier groups.
//! Matching is whole-string (anchored at both ends), mirroring GNU
//! `find -regex`.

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
    Group {
        index: usize,
        node: Box<Node>,
    },
    Backref(usize),
    WordBoundary {
        negated: bool,
    },
    WordStart,
    WordEnd,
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
    Equiv(char),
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
    group_count: usize,
    /// Whether each numbered group has been closed earlier in the current
    /// parse branch (GNU rejects forward/external-branch backreferences).
    defined: Vec<bool>,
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
        let base_defined = self.defined.clone();
        let mut merged = base_defined.clone();
        let mut branches = Vec::new();
        loop {
            // Groups defined in one alternation branch are not visible as
            // backreferences from another branch (glibc/GNU semantics).
            self.defined = base_defined.clone();
            self.defined.resize(self.group_count + 1, false);
            let branch = self.parse_seq()?;
            branches.push(branch);
            if self.defined.len() > merged.len() {
                merged.resize(self.defined.len(), false);
            }
            for (i, &is_defined) in self.defined.iter().enumerate() {
                if is_defined {
                    merged[i] = true;
                }
            }
            if self.at_alt() {
                if self.syntax == RegexSyntax::Extended {
                    self.next();
                } else {
                    self.next();
                    self.next();
                }
            } else {
                break;
            }
        }
        self.defined = merged;
        self.defined.resize(self.group_count + 1, false);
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
            self.group_count += 1;
            let index = self.group_count;
            self.defined.push(false);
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
            if self.defined.len() <= index {
                self.defined.resize(index + 1, false);
            }
            self.defined[index] = true;
            return Ok(Node::Group {
                index,
                node: Box::new(inner),
            });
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
            'b' => Ok(Node::WordBoundary { negated: false }),
            'B' => Ok(Node::WordBoundary { negated: true }),
            '<' => Ok(Node::WordStart),
            '>' => Ok(Node::WordEnd),
            '1'..='9' => {
                let index = (e as u8 - b'0') as usize;
                if index < self.defined.len() && self.defined[index] {
                    Ok(Node::Backref(index))
                } else {
                    Err("Invalid back reference".to_string())
                }
            }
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
    fn parse_range_end(&mut self) -> Result<char, String> {
        let hi = self
            .next()
            .ok_or_else(|| "Unmatched [, [^, [:, [., or [=".to_string())?;
        if hi == '\\' {
            let e = self
                .next()
                .ok_or_else(|| "Trailing backslash".to_string())?;
            let ch = match e {
                't' => '\t',
                'n' => '\n',
                'r' => '\r',
                other => other,
            };
            Ok(self.fold(ch))
        } else if hi == '[' && self.peek() == Some('.') {
            self.next();
            let mut name = String::new();
            let mut closed = false;
            while let Some(x) = self.next() {
                if x == '.' && self.peek() == Some(']') {
                    self.next();
                    closed = true;
                    break;
                }
                name.push(x);
            }
            if !closed {
                return Err("Unmatched [, [^, [:, [., or [=".to_string());
            }
            let mut chars = name.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) => Ok(self.fold(ch)),
                _ => Err("Invalid collation character".to_string()),
            }
        } else if hi == '[' && self.peek() == Some('=') {
            Err("Invalid range end".to_string())
        } else {
            Ok(self.fold(hi))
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
            if c == '[' && matches!(self.peek(), Some('.') | Some('=')) {
                let marker = self.next().unwrap();
                let mut name = String::new();
                let mut closed = false;
                while let Some(x) = self.next() {
                    if x == marker && self.peek() == Some(']') {
                        self.next();
                        closed = true;
                        break;
                    }
                    name.push(x);
                }
                if !closed {
                    return Err("Unmatched [, [^, [:, [., or [=".to_string());
                }
                let mut chars = name.chars();
                let one = match (chars.next(), chars.next()) {
                    (Some(ch), None) => self.fold(ch),
                    _ => return Err("Invalid collation character".to_string()),
                };
                if marker == '=' {
                    if self.peek() == Some('-') && self.at(1).is_some_and(|x| x != ']') {
                        return Err("Invalid range end".to_string());
                    }
                    items.push(ClassItem::Equiv(one));
                    continue;
                }
                // Single-character collating symbol: participates in ranges.
                if self.peek() == Some('-') && self.at(1).is_some_and(|x| x != ']') {
                    self.next();
                    let hi = self.parse_range_end()?;
                    items.push(ClassItem::Range(one, hi));
                } else {
                    items.push(ClassItem::Ch(one));
                }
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
                let hi = self.parse_range_end()?;
                items.push(ClassItem::Range(self.fold(ch), hi));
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
    group_count: usize,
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
            group_count: 0,
            defined: vec![false],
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
            group_count: p.group_count,
        })
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// Whole-string match (implicitly anchored at both ends like GNU find).
    pub fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let initial = State {
            pos: 0,
            caps: vec![None; self.group_count + 1],
        };
        let ends = collect(&self.root, &[initial], &chars, self.ignore_case);
        ends.iter().any(|st| st.pos == chars.len())
    }
}

fn fold(c: char, ignore_case: bool) -> char {
    if ignore_case {
        c.to_lowercase().next().unwrap_or(c)
    } else {
        c
    }
}

#[derive(Clone, PartialEq, Eq)]
struct State {
    pos: usize,
    caps: Vec<Option<(usize, usize)>>,
}

fn push_state(list: &mut Vec<State>, st: State) {
    if !list.contains(&st) {
        list.push(st);
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Return every match state reachable after matching `node` from `states`.
fn collect(node: &Node, states: &[State], chars: &[char], ic: bool) -> Vec<State> {
    match node {
        Node::Seq(nodes) => {
            let mut cur = states.to_vec();
            for n in nodes {
                let next = collect(n, &cur, chars, ic);
                if next.is_empty() {
                    return Vec::new();
                }
                cur = next;
            }
            cur
        }
        Node::Alt(branches) => {
            let mut out = Vec::new();
            for b in branches {
                for st in collect(b, states, chars, ic) {
                    push_state(&mut out, st);
                }
            }
            out
        }
        Node::Repeat { node, min, max } => {
            // Breadth-first expansion; bounded by string length for `max = None`.
            let mut results = Vec::new();
            for start in states {
                let mut frontier = vec![start.clone()];
                let mut count = 0usize;
                if *min == 0 {
                    push_state(&mut results, start.clone());
                }
                let hard_max = max.unwrap_or(chars.len() + 1);
                while !frontier.is_empty() && count < hard_max {
                    let next = collect(node, &frontier, chars, ic);
                    count += 1;
                    if count >= *min {
                        for st in &next {
                            push_state(&mut results, st.clone());
                        }
                    }
                    if next == frontier {
                        // Zero-width repeated match: stop to avoid infinite loops.
                        break;
                    }
                    frontier = next;
                }
            }
            results
        }
        Node::Group { index, node } => {
            let mut out = Vec::new();
            for st in states {
                let start_pos = st.pos;
                for mut end in collect(node, std::slice::from_ref(st), chars, ic) {
                    if end.caps.len() <= *index {
                        end.caps.resize(index + 1, None);
                    }
                    end.caps[*index] = Some((start_pos, end.pos));
                    push_state(&mut out, end);
                }
            }
            out
        }
        Node::Any => {
            let mut out = Vec::new();
            for st in states {
                if st.pos < chars.len() {
                    let mut next = st.clone();
                    next.pos += 1;
                    push_state(&mut out, next);
                }
            }
            out
        }
        Node::Char(c) => {
            let mut out = Vec::new();
            for st in states {
                if st.pos < chars.len() && fold(chars[st.pos], ic) == *c {
                    let mut next = st.clone();
                    next.pos += 1;
                    push_state(&mut out, next);
                }
            }
            out
        }
        Node::Class { neg, items } => {
            let mut out = Vec::new();
            for st in states {
                if st.pos >= chars.len() {
                    continue;
                }
                let raw = chars[st.pos];
                let ch = fold(raw, ic);
                let mut hit = false;
                for item in items {
                    let m = match item {
                        ClassItem::Ch(c) => ch == *c,
                        ClassItem::Range(lo, hi) => *lo <= ch && ch <= *hi,
                        ClassItem::Equiv(c) => ch == *c,
                        ClassItem::Digit(negated) => raw.is_ascii_digit() != *negated,
                        ClassItem::Word(negated) => is_word_char(raw) != *negated,
                        ClassItem::Space(negated) => raw.is_whitespace() != *negated,
                        ClassItem::Posix(kind, negated) => kind.matches(raw, ic) != *negated,
                    };
                    if m {
                        hit = true;
                        break;
                    }
                }
                if hit != *neg {
                    let mut next = st.clone();
                    next.pos += 1;
                    push_state(&mut out, next);
                }
            }
            out
        }
        Node::Start => {
            let mut out = Vec::new();
            for st in states {
                if st.pos == 0 {
                    push_state(&mut out, st.clone());
                }
            }
            out
        }
        Node::End => {
            let mut out = Vec::new();
            for st in states {
                if st.pos == chars.len() {
                    push_state(&mut out, st.clone());
                }
            }
            out
        }
        Node::WordBoundary { negated } => {
            let mut out = Vec::new();
            for st in states {
                let prev = st.pos > 0 && is_word_char(chars[st.pos - 1]);
                let next = st.pos < chars.len() && is_word_char(chars[st.pos]);
                let boundary = prev != next;
                if boundary != *negated {
                    push_state(&mut out, st.clone());
                }
            }
            out
        }
        Node::WordStart => {
            let mut out = Vec::new();
            for st in states {
                let prev = st.pos > 0 && is_word_char(chars[st.pos - 1]);
                let next = st.pos < chars.len() && is_word_char(chars[st.pos]);
                if !prev && next {
                    push_state(&mut out, st.clone());
                }
            }
            out
        }
        Node::WordEnd => {
            let mut out = Vec::new();
            for st in states {
                let prev = st.pos > 0 && is_word_char(chars[st.pos - 1]);
                let next = st.pos < chars.len() && is_word_char(chars[st.pos]);
                if prev && !next {
                    push_state(&mut out, st.clone());
                }
            }
            out
        }
        Node::Backref(index) => {
            let mut out = Vec::new();
            for st in states {
                let Some(Some((start, end))) = st.caps.get(*index).copied() else {
                    continue;
                };
                let len = end.saturating_sub(start);
                if st.pos + len > chars.len() {
                    continue;
                }
                let matched =
                    (0..len).all(|i| fold(chars[start + i], ic) == fold(chars[st.pos + i], ic));
                if matched {
                    let mut next = st.clone();
                    next.pos += len;
                    push_state(&mut out, next);
                }
            }
            out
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

    #[test]
    fn backreferences_in_each_syntax() {
        // Extended: bare groups + `\1`.
        assert!(m(".*(.)\\1\\.txt", "./aa.txt"));
        assert!(!m(".*(.)\\1\\.txt", "./ab.txt"));
        assert!(m(".*(ab)\\1.*", "xxabab.txt"));
        assert!(m("(a)\\1", "aa"));
        assert!(!m("(a)\\1", "ab"));
        // Basic and Emacs: escaped groups + `\1`.
        assert!(ms(RegexSyntax::Basic, ".*\\(.\\)\\1\\.txt", "./aa.txt"));
        assert!(!ms(RegexSyntax::Basic, ".*\\(.\\)\\1\\.txt", "./ab.txt"));
        assert!(ms(RegexSyntax::Emacs, ".*\\(.\\)\\1\\.txt", "./aa.txt"));
        assert!(!ms(RegexSyntax::Emacs, ".*\\(.\\)\\1\\.txt", "./ab.txt"));
        // A repeated group captures its final iteration.
        assert!(ms(RegexSyntax::Emacs, ".*\\(a\\)*\\1.*", "./abaabb"));
        assert!(ms(RegexSyntax::Extended, "(a)*\\1", "aa"));
        // Backreference matching follows case folding under -iregex.
        let r = Regex::new("(a)\\1", true).unwrap();
        assert!(r.is_match("aA"));

        // Invalid references mirror GNU's compile-time errors.
        for (pat, syntax) in [
            ("(a)\\1", RegexSyntax::Emacs),
            ("(a)\\1", RegexSyntax::Basic),
            ("\\(a\\)\\1", RegexSyntax::Extended),
            ("\\1(a)", RegexSyntax::Extended),
            ("(a)\\2", RegexSyntax::Extended),
            ("(a)|\\1", RegexSyntax::Extended),
            (".*\\(a\\)\\|\\1.*", RegexSyntax::Emacs),
        ] {
            let err = Regex::new_with_syntax(pat, false, syntax).unwrap_err();
            assert_eq!(err, "Invalid back reference", "pattern {pat}");
        }
    }

    #[test]
    fn word_boundaries_and_edges() {
        for syntax in [
            RegexSyntax::Emacs,
            RegexSyntax::Basic,
            RegexSyntax::Extended,
        ] {
            assert!(ms(syntax, ".*\\bfoo\\b.*", "./foo"));
            assert!(ms(syntax, ".*\\bfoo\\b.*", "./foo-bar"));
            assert!(!ms(syntax, ".*\\bfoo\\b.*", "./foo_bar"));
            assert!(!ms(syntax, ".*\\bfoo\\b.*", "./afoo"));
            assert!(ms(syntax, ".*\\Bfoo.*", "./afoo"));
            assert!(!ms(syntax, ".*\\Bfoo.*", "./foo"));
            assert!(ms(syntax, ".*\\<foo.*", "./foo_bar"));
            assert!(ms(syntax, ".*\\<foo.*", "./foobar"));
            assert!(!ms(syntax, ".*\\<foo.*", "./afoo"));
            assert!(ms(syntax, ".*foo\\>.*", "./afoo"));
            assert!(ms(syntax, ".*foo\\>.*", "./foo-bar"));
            assert!(!ms(syntax, ".*foo\\>.*", "./foobar"));
        }
        // `_` is a word character, so `foo_bar` has no boundary after `foo`.
        assert!(!m("\\bfoo\\b_bar", "foo_bar"));
        assert!(m(".*\\Bfoo\\b", "afoo"));
        // At string edges, `\B` matches the empty string and `\b` does not.
        assert!(!m("\\b", ""));
        assert!(m("\\B", ""));
    }

    #[test]
    fn collating_symbols_and_equivalence_classes() {
        for syntax in [
            RegexSyntax::Emacs,
            RegexSyntax::Basic,
            RegexSyntax::Extended,
        ] {
            assert!(ms(syntax, ".*[[.a.]]\\.txt", "./a.txt"));
            assert!(!ms(syntax, ".*[[.a.]]\\.txt", "./b.txt"));
            assert!(ms(syntax, ".*[[=a=]]\\.txt", "./a.txt"));
            assert!(!ms(syntax, ".*[[=a=]]\\.txt", "./b.txt"));
            assert!(ms(syntax, ".*[[.a.]-[.c.]]\\.txt", "./b.txt"));
            assert!(!ms(syntax, ".*[[.a.]-[.c.]]\\.txt", "./d.txt"));
        }
        for (pat, err_msg) in [
            ("[[.ch.]]", "Invalid collation character"),
            ("[[.ab.]]", "Invalid collation character"),
            ("[[=ab=]]", "Invalid collation character"),
            ("[[..]]", "Invalid collation character"),
            ("[[==]]", "Invalid collation character"),
            ("[[=a=]-[=b=]]", "Invalid range end"),
            ("[[=a=]-z]", "Invalid range end"),
        ] {
            let err = Regex::new(pat, false).unwrap_err();
            assert_eq!(err, err_msg, "pattern {pat}");
        }
        // Collating symbols work in ranges with ordinary endpoints too.
        assert!(m("[[.a.]-c]", "b"));
        assert!(m("[a-[.c.]]", "b"));
        // Equivalence classes honour -iregex folding.
        let r = Regex::new("[[=a=]]", true).unwrap();
        assert!(r.is_match("A"));
    }
}
