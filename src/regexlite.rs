//! A tiny dependency-free regex engine used by `find -regex` / `-iregex`.
//!
//! GNU find defaults to Emacs regex syntax; for practicality this engine accepts
//! the widely used extended subset: `. ^ $ * + ? | () [] [^] \d \w \s`.
//! Matching is whole-string (anchored at both ends), mirroring GNU `find -regex`.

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

#[derive(Clone, Debug)]
enum ClassItem {
    Ch(char),
    Range(char, char),
    Digit,
    Word,
    Space,
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
    ignore_case: bool,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }
    fn next(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }
    fn parse_alt(&mut self) -> Result<Node, String> {
        let mut branches = vec![self.parse_seq()?];
        while self.peek() == Some('|') {
            self.next();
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
        while let Some(c) = self.peek() {
            if c == ')' || c == '|' {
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
        let c = self
            .next()
            .ok_or_else(|| "unexpected end of pattern".to_string())?;
        match c {
            '.' => Ok(Node::Any),
            '^' => Ok(Node::Start),
            '$' => Ok(Node::End),
            '\\' => {
                let e = self
                    .next()
                    .ok_or_else(|| "trailing backslash".to_string())?;
                Ok(match e {
                    'd' => Node::Class {
                        neg: false,
                        items: vec![ClassItem::Digit],
                    },
                    'D' => Node::Class {
                        neg: true,
                        items: vec![ClassItem::Digit],
                    },
                    'w' => Node::Class {
                        neg: false,
                        items: vec![ClassItem::Word],
                    },
                    'W' => Node::Class {
                        neg: true,
                        items: vec![ClassItem::Word],
                    },
                    's' => Node::Class {
                        neg: false,
                        items: vec![ClassItem::Space],
                    },
                    'S' => Node::Class {
                        neg: true,
                        items: vec![ClassItem::Space],
                    },
                    't' => Node::Char('\t'),
                    'n' => Node::Char('\n'),
                    'r' => Node::Char('\r'),
                    other => Node::Char(self.fold(other)),
                })
            }
            '(' => {
                let inner = self.parse_alt()?;
                if self.next() != Some(')') {
                    return Err("unmatched '('".to_string());
                }
                Ok(inner)
            }
            '[' => self.parse_class(),
            '*' | '+' | '?' => Err(format!("nothing to repeat before '{c}'")),
            other => Ok(Node::Char(self.fold(other))),
        }
    }
    fn fold(&self, c: char) -> char {
        if self.ignore_case {
            c.to_lowercase().next().unwrap_or(c)
        } else {
            c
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
            let c = self.next().ok_or_else(|| "unterminated '['".to_string())?;
            if c == ']' && !first {
                break;
            }
            first = false;
            let ch = if c == '\\' {
                let e = self
                    .next()
                    .ok_or_else(|| "trailing backslash in class".to_string())?;
                match e {
                    'd' => {
                        items.push(ClassItem::Digit);
                        continue;
                    }
                    'w' => {
                        items.push(ClassItem::Word);
                        continue;
                    }
                    's' => {
                        items.push(ClassItem::Space);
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
            if self.peek() == Some('-') && self.chars.get(self.pos + 1).is_some_and(|&x| x != ']') {
                self.next(); // '-'
                let hi = self
                    .next()
                    .ok_or_else(|| "unterminated range".to_string())?;
                let hi = if hi == '\\' {
                    self.next()
                        .ok_or_else(|| "trailing backslash in range".to_string())?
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
    fn parse_quantifier(&mut self, atom: Node) -> Result<Node, String> {
        let node = match self.peek() {
            Some('*') => {
                self.next();
                Node::Repeat {
                    node: Box::new(atom),
                    min: 0,
                    max: None,
                }
            }
            Some('+') => {
                self.next();
                Node::Repeat {
                    node: Box::new(atom),
                    min: 1,
                    max: None,
                }
            }
            Some('?') => {
                self.next();
                Node::Repeat {
                    node: Box::new(atom),
                    min: 0,
                    max: Some(1),
                }
            }
            _ => return Ok(atom),
        };
        if matches!(self.peek(), Some('*' | '+' | '?')) {
            return Err("nested quantifier".to_string());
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
    pub fn new(pattern: &str, ignore_case: bool) -> Result<Self, String> {
        let mut p = Parser {
            chars: pattern.chars().collect(),
            pos: 0,
            ignore_case,
        };
        let root = p.parse_alt()?;
        if p.pos != p.chars.len() {
            return Err(format!(
                "unexpected '{}' at position {}",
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
            let ch = fold(chars[pos], ic);
            let mut hit = false;
            for item in items {
                let m = match item {
                    ClassItem::Ch(c) => ch == *c,
                    ClassItem::Range(lo, hi) => *lo <= ch && ch <= *hi,
                    ClassItem::Digit => chars[pos].is_ascii_digit(),
                    ClassItem::Word => chars[pos].is_alphanumeric() || chars[pos] == '_',
                    ClassItem::Space => chars[pos].is_whitespace(),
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
    fn case_insensitive() {
        let r = Regex::new("[a-z]+", true).unwrap();
        assert!(r.is_match("ABC"));
    }
}
