//! `find` — expression parser, evaluator and directory walker.
//!
//! Compatible subset of GNU findutils' `find`, implemented without external crates.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufRead, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::glob::{wildcard_match_raw, Case};
use crate::regexlite::{Regex, RegexSyntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Follow {
    Never,  // -P (default)
    Args,   // -H
    Always, // -L
}

#[derive(Clone, Debug)]
pub struct FindConfig {
    pub follow: Follow,
    pub max_depth: Option<usize>,
    pub min_depth: usize,
    pub depth_first: bool,
    pub xdev: bool,
    pub ignore_readdir_race: bool,
    pub daystart: bool,
    pub files0_from: Option<String>,
    pub posixly_correct: bool,
}

impl Default for FindConfig {
    fn default() -> Self {
        FindConfig {
            follow: Follow::Never,
            max_depth: None,
            min_depth: 0,
            depth_first: false,
            xdev: false,
            ignore_readdir_race: false,
            daystart: false,
            files0_from: None,
            posixly_correct: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmp {
    Less,
    Equal,
    Greater,
}

impl Cmp {
    fn apply(self, value: i128, target: i128) -> bool {
        match self {
            Cmp::Less => value < target,
            Cmp::Equal => value == target,
            Cmp::Greater => value > target,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizeUnit {
    Bytes,
    Words,
    Blocks512,
    KiB,
    MiB,
    GiB,
}

impl SizeUnit {
    fn factor(self) -> u128 {
        match self {
            SizeUnit::Bytes => 1,
            SizeUnit::Words => 2,
            SizeUnit::Blocks512 => 512,
            SizeUnit::KiB => 1024,
            SizeUnit::MiB => 1024 * 1024,
            SizeUnit::GiB => 1024 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeField {
    Access,
    Modify,
    Change,
    Birth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermKind {
    Exact,
    All,
    Any,
}

#[derive(Debug)]
pub struct ExecAction {
    pub template: Vec<String>,
    /// Raw argv bytes of the command template on Unix (lossy bytes elsewhere).
    template_raw: Vec<Vec<u8>>,
    pub plus: bool,
    pub dir: bool,
    pub ok: bool,
    pending: RefCell<Vec<OsString>>,
    pending_dir: RefCell<Option<PathBuf>>,
    pending_bytes: Cell<usize>,
}

#[derive(Debug)]
pub enum Leaf {
    Name {
        pat: Vec<u8>,
        case: Case,
    },
    Path {
        pat: Vec<u8>,
        case: Case,
    },
    LName {
        pat: Vec<u8>,
        case: Case,
    },
    Regex(Regex),
    Type(char),
    XType(char),
    Size {
        unit: SizeUnit,
        cmp: Cmp,
        n: i64,
    },
    Time {
        field: TimeField,
        minutes: bool,
        cmp: Cmp,
        n: f64,
    },
    Used {
        cmp: Cmp,
        n: f64,
    },
    Newer {
        field: TimeField,
        reference: SystemTime,
    },
    Uid(Cmp, i64),
    Gid(Cmp, i64),
    User(u32),
    Group(u32),
    Nouser,
    Nogroup,
    Fstype(String),
    Perm {
        mode: u32,
        mode_dir: u32,
        kind: PermKind,
    },
    Links(Cmp, i64),
    Inum(Cmp, i64),
    SameFile {
        dev: u64,
        ino: u64,
    },
    Readable,
    Writable,
    Executable,
    Empty,
    True,
    False,
    Print {
        nul: bool,
    },
    Printf(Vec<u8>),
    Fprint {
        file: Vec<u8>,
        nul: bool,
    },
    Fprintf {
        file: Vec<u8>,
        format: Vec<u8>,
    },
    Ls,
    Fls {
        file: Vec<u8>,
    },
    Delete,
    Exec(ExecAction),
    Prune,
    Quit,
}

#[derive(Debug)]
pub enum Expr {
    Leaf(Leaf),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Comma(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
}

impl Expr {
    fn has_action(&self) -> bool {
        match self {
            Expr::Leaf(l) => matches!(
                l,
                Leaf::Print { .. }
                    | Leaf::Printf(_)
                    | Leaf::Fprint { .. }
                    | Leaf::Fprintf { .. }
                    | Leaf::Ls
                    | Leaf::Fls { .. }
                    | Leaf::Delete
                    | Leaf::Exec(_)
            ),
            Expr::And(a, b) | Expr::Or(a, b) | Expr::Comma(a, b) => {
                a.has_action() || b.has_action()
            }
            Expr::Not(a) => a.has_action(),
        }
    }

    fn uses_delete(&self) -> bool {
        match self {
            Expr::Leaf(Leaf::Delete) => true,
            Expr::Leaf(_) => false,
            Expr::And(a, b) | Expr::Or(a, b) | Expr::Comma(a, b) => {
                a.uses_delete() || b.uses_delete()
            }
            Expr::Not(a) => a.uses_delete(),
        }
    }

    fn uses_ok(&self) -> bool {
        match self {
            Expr::Leaf(Leaf::Exec(e)) => e.ok,
            Expr::Leaf(_) => false,
            Expr::And(a, b) | Expr::Or(a, b) | Expr::Comma(a, b) => a.uses_ok() || b.uses_ok(),
            Expr::Not(a) => a.uses_ok(),
        }
    }

    fn collect_plus_execs<'a>(&'a self, out: &mut Vec<&'a ExecAction>) {
        match self {
            Expr::Leaf(Leaf::Exec(e)) if e.plus => out.push(e),
            Expr::Leaf(_) => {}
            Expr::And(a, b) | Expr::Or(a, b) | Expr::Comma(a, b) => {
                a.collect_plus_execs(out);
                b.collect_plus_execs(out);
            }
            Expr::Not(a) => a.collect_plus_execs(out),
        }
    }
}

#[derive(Clone)]
struct Token {
    raw: Vec<u8>,
    text: String,
}

struct ParserState {
    tokens: Vec<Token>,
    pos: usize,
    cfg: FindConfig,
    regextype: RegexSyntax,
    files0_from_raw: Option<Vec<u8>>,
    /// Name of the most recently parsed predicate/option, for GNU's
    /// "possible unquoted pattern after predicate" diagnostic.
    last_pred: String,
}

impl ParserState {
    fn peek(&self) -> Option<&str> {
        self.tokens.get(self.pos).map(|t| t.text.as_str())
    }
    fn next(&mut self) -> Option<String> {
        self.next_raw()
            .map(|raw| String::from_utf8_lossy(&raw).into_owned())
    }
    fn next_raw(&mut self) -> Option<Vec<u8>> {
        let t = self.tokens.get(self.pos).map(|t| t.raw.clone());
        if t.is_some() {
            self.pos += 1;
        }
        t
    }
    fn take_arg(&mut self, pred: &str) -> Result<String, String> {
        self.next()
            .ok_or_else(|| format!("missing argument to `{pred}'"))
    }
    fn take_arg_raw(&mut self, pred: &str) -> Result<Vec<u8>, String> {
        self.next_raw()
            .ok_or_else(|| format!("missing argument to `{pred}'"))
    }

    fn parse_comma(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_or()?;
        while self.peek() == Some(",") {
            self.next();
            let right = self.parse_or()?;
            left = Expr::Comma(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_and()?;
        while matches!(self.peek(), Some("-o") | Some("-or")) {
            self.next();
            let right = self.parse_and()?;
            left = Expr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn starts_primary(&self) -> bool {
        match self.peek() {
            None => false,
            Some(t) => !matches!(t, "-o" | "-or" | "-a" | "-and" | ")" | ","),
        }
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_not()?;
        loop {
            match self.peek() {
                Some("-a") | Some("-and") => {
                    self.next();
                    let right = self.parse_not()?;
                    left = Expr::And(Box::new(left), Box::new(right));
                }
                Some(t) if !t.is_empty() && self.starts_primary() => {
                    let right = self.parse_not()?;
                    left = Expr::And(Box::new(left), Box::new(right));
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Expr, String> {
        if matches!(self.peek(), Some("!") | Some("-not")) {
            self.next();
            let inner = self.parse_not()?;
            return Ok(Expr::Not(Box::new(inner)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        let tok = match self.next() {
            Some(t) => t,
            None => return Err("expected an expression".to_string()),
        };
        if tok == "(" {
            let inner = self.parse_comma()?;
            match self.next() {
                Some(ref t) if t == ")" => return Ok(inner),
                _ => return Err("missing `)'".to_string()),
            }
        }
        if tok == ")" {
            return Err("unexpected `)'".to_string());
        }
        if tok.starts_with('-') {
            self.last_pred = tok.clone();
        }
        if tok == "-files0-from" {
            let raw = self.take_arg_raw(&tok)?;
            self.cfg.files0_from = Some(String::from_utf8_lossy(&raw).into_owned());
            self.files0_from_raw = Some(raw);
            return Ok(Expr::Leaf(Leaf::True));
        }
        if tok == "-maxdepth" || tok == "-mindepth" {
            let v = self.take_arg(&tok)?;
            let n: usize = v
                .parse()
                .map_err(|_| format!("invalid argument `{v}' to `{tok}'"))?;
            if tok == "-maxdepth" {
                self.cfg.max_depth = Some(n);
            } else {
                self.cfg.min_depth = n;
            }
            return Ok(Expr::Leaf(Leaf::True));
        }
        if tok == "-depth" || tok == "-d" {
            self.cfg.depth_first = true;
            return Ok(Expr::Leaf(Leaf::True));
        }
        if tok == "-xdev" || tok == "-mount" {
            self.cfg.xdev = true;
            return Ok(Expr::Leaf(Leaf::True));
        }
        if tok == "-ignore_readdir_race" {
            self.cfg.ignore_readdir_race = true;
            return Ok(Expr::Leaf(Leaf::True));
        }
        if tok == "-noignore_readdir_race" {
            self.cfg.ignore_readdir_race = false;
            return Ok(Expr::Leaf(Leaf::True));
        }
        if tok == "-daystart" {
            self.cfg.daystart = true;
            return Ok(Expr::Leaf(Leaf::True));
        }
        if tok == "-follow" {
            self.cfg.follow = Follow::Always;
            return Ok(Expr::Leaf(Leaf::True));
        }
        if tok == "-noleaf" || tok == "-warn" || tok == "-nowarn" {
            return Ok(Expr::Leaf(Leaf::True));
        }
        if tok == "-regextype" {
            let name = self.take_arg(&tok)?;
            self.regextype = RegexSyntax::from_regextype(&name)?;
            return Ok(Expr::Leaf(Leaf::True));
        }
        if !tok.starts_with('-') {
            let mut msg = format!("paths must precede expression: `{tok}'");
            if let Some(t) = self.tokens.get(self.pos.wrapping_sub(1)) {
                if Path::new(&os_from_raw(&t.raw)).exists() {
                    msg.push_str(&format!(
                        "\nfind: possible unquoted pattern after predicate `{}'?",
                        self.last_pred
                    ));
                }
            }
            return Err(msg);
        }

        let leaf = match tok.as_str() {
            "-name" | "-iname" => {
                let pat = self.take_arg_raw(&tok)?;
                let case = if tok == "-iname" {
                    Case::Insensitive
                } else {
                    Case::Sensitive
                };
                Leaf::Name { pat, case }
            }
            "-path" | "-wholename" | "-ipath" | "-iwholename" => {
                let pat = self.take_arg_raw(&tok)?;
                let case = if tok.starts_with("-i") {
                    Case::Insensitive
                } else {
                    Case::Sensitive
                };
                Leaf::Path { pat, case }
            }
            "-lname" | "-ilname" => {
                let pat = self.take_arg_raw(&tok)?;
                let case = if tok == "-ilname" {
                    Case::Insensitive
                } else {
                    Case::Sensitive
                };
                Leaf::LName { pat, case }
            }
            "-regex" | "-iregex" => {
                let pat = self.take_arg(&tok)?;
                let re = Regex::new_with_syntax(&pat, tok == "-iregex", self.regextype)
                    .map_err(|e| format!("failed to compile regular expression '{pat}': {e}"))?;
                Leaf::Regex(re)
            }
            "-type" | "-xtype" => {
                let kind = self.take_arg(&tok)?;
                let valid = "fdlbcpsD";
                if kind.chars().count() != 1 || !kind.chars().all(|c| valid.contains(c)) {
                    return Err(format!("Unknown argument to {tok}: {kind}"));
                }
                let c = kind.chars().next().unwrap();
                if tok == "-type" {
                    Leaf::Type(c)
                } else {
                    Leaf::XType(c)
                }
            }
            "-size" => {
                let spec = self.take_arg(&tok)?;
                let (cmp, rest) = parse_cmp_prefix(&spec)
                    .map_err(|e| format!("invalid -size argument `{spec}': {e}"))?;
                let (num_part, unit) = split_size_unit(rest)?;
                let n: i64 = num_part
                    .parse()
                    .map_err(|_| format!("invalid argument `{spec}' to `-size'"))?;
                Leaf::Size { unit, cmp, n }
            }
            "-mtime" | "-atime" | "-ctime" | "-mmin" | "-amin" | "-cmin" => {
                let spec = self.take_arg(&tok)?;
                let (cmp, rest) = parse_cmp_prefix(&spec)
                    .map_err(|e| format!("invalid argument `{spec}' to `{tok}': {e}"))?;
                let n: f64 = rest
                    .parse()
                    .map_err(|_| format!("invalid argument `{spec}' to `{tok}'"))?;
                if !n.is_finite() {
                    return Err(format!("invalid argument `{spec}' to `{tok}'"));
                }
                let field = match tok.as_str() {
                    "-mtime" | "-mmin" => TimeField::Modify,
                    "-atime" | "-amin" => TimeField::Access,
                    _ => TimeField::Change,
                };
                Leaf::Time {
                    field,
                    minutes: tok.ends_with("min"),
                    cmp,
                    n,
                }
            }
            "-used" => {
                let spec = self.take_arg(&tok)?;
                let (cmp, rest) = parse_cmp_prefix(&spec)
                    .map_err(|e| format!("invalid argument `{spec}' to `-used': {e}"))?;
                let n: f64 = rest
                    .parse()
                    .map_err(|_| format!("invalid argument `{spec}' to `-used'"))?;
                if !n.is_finite() {
                    return Err(format!("invalid argument `{spec}' to `-used'"));
                }
                Leaf::Used { cmp, n }
            }
            "-newer" | "-anewer" | "-cnewer" => {
                let f = self.take_arg_raw(&tok)?;
                let path = PathBuf::from(os_from_raw(&f));
                let disp = String::from_utf8_lossy(&f);
                let meta = fs::metadata(&path).map_err(|e| format!("'{disp}': {e}"))?;
                // GNU compares the current file's access/change/modify time with
                // the reference file's modification time.
                let t = file_time(&meta, TimeField::Modify).unwrap_or(UNIX_EPOCH);
                let field = match tok.as_str() {
                    "-anewer" => TimeField::Access,
                    "-cnewer" => TimeField::Change,
                    _ => TimeField::Modify,
                };
                Leaf::Newer {
                    field,
                    reference: t,
                }
            }
            t if t.starts_with("-newer") => {
                let bytes = t.as_bytes();
                if bytes.len() != 8 {
                    return Err(format!("invalid predicate `{t}'"));
                }
                let x = match bytes[6] {
                    b'a' => TimeField::Access,
                    b'B' => TimeField::Birth,
                    b'm' => TimeField::Modify,
                    b'c' => TimeField::Change,
                    _ => return Err(format!("invalid predicate `{t}'")),
                };
                let y = match bytes[7] {
                    b'a' => Some(TimeField::Access),
                    b'B' => Some(TimeField::Birth),
                    b'm' => Some(TimeField::Modify),
                    b'c' => Some(TimeField::Change),
                    b't' => None,
                    _ => return Err(format!("invalid predicate `{t}'")),
                };
                let arg_raw = self.take_arg_raw(&tok)?;
                let arg = String::from_utf8_lossy(&arg_raw);
                let reference = match y {
                    None => parse_date_string(&arg).ok_or_else(|| {
                        format!("I cannot figure out how to interpret '{arg}' as a date or time")
                    })?,
                    Some(field) => {
                        let path = PathBuf::from(os_from_raw(&arg_raw));
                        let meta = fs::metadata(&path).map_err(|e| format!("'{arg}': {e}"))?;
                        let ts = if matches!(field, TimeField::Birth) {
                            birth_time_for_path(&path, &meta, true)
                        } else {
                            file_time(&meta, field)
                        };
                        match ts {
                            Some(ts) => ts,
                            None if matches!(field, TimeField::Birth) => {
                                return Err(format!("Cannot obtain birth time of file '{arg}'"));
                            }
                            None => UNIX_EPOCH,
                        }
                    }
                };
                Leaf::Newer {
                    field: x,
                    reference,
                }
            }
            "-user" => {
                let spec = self.take_arg(&tok)?;
                Leaf::User(
                    resolve_user(&spec)
                        .ok_or_else(|| format!("'{spec}' is not the name of a known user"))?,
                )
            }
            "-group" => {
                let spec = self.take_arg(&tok)?;
                Leaf::Group(
                    resolve_group(&spec)
                        .ok_or_else(|| format!("'{spec}' is not the name of an existing group"))?,
                )
            }
            "-fstype" => Leaf::Fstype(self.take_arg(&tok)?),
            "-uid" => {
                let spec = self.take_arg(&tok)?;
                let (cmp, rest) = parse_cmp_prefix(&spec)?;
                let n: i64 = rest
                    .parse()
                    .map_err(|_| format!("invalid argument `{spec}' to `-uid'"))?;
                Leaf::Uid(cmp, n)
            }
            "-gid" => {
                let spec = self.take_arg(&tok)?;
                let (cmp, rest) = parse_cmp_prefix(&spec)?;
                let n: i64 = rest
                    .parse()
                    .map_err(|_| format!("invalid argument `{spec}' to `-gid'"))?;
                Leaf::Gid(cmp, n)
            }
            "-nouser" => Leaf::Nouser,
            "-nogroup" => Leaf::Nogroup,
            "-perm" => {
                let spec = self.take_arg(&tok)?;
                let (kind, rest) = if let Some(r) = spec.strip_prefix('-') {
                    (PermKind::All, r)
                } else if let Some(r) = spec.strip_prefix('/') {
                    (PermKind::Any, r)
                } else {
                    (PermKind::Exact, spec.as_str())
                };
                // GNU rejects the obsolete `+NUMERIC` spelling.
                if rest.starts_with('+')
                    && rest.as_bytes().get(1).is_some_and(|b| b.is_ascii_digit())
                {
                    return Err(format!("invalid mode `{spec}'"));
                }
                let (mode, mode_dir) = if !rest.is_empty()
                    && rest.bytes().all(|b| (b'0'..=b'7').contains(&b))
                {
                    let m = u32::from_str_radix(rest, 8)
                        .map_err(|_| format!("invalid mode `{spec}'"))?;
                    (m, m)
                } else {
                    parse_symbolic_modes(rest).ok_or_else(|| format!("invalid mode `{spec}'"))?
                };
                Leaf::Perm {
                    mode,
                    mode_dir,
                    kind,
                }
            }
            "-links" => {
                let spec = self.take_arg(&tok)?;
                let (cmp, rest) = parse_cmp_prefix(&spec)?;
                let n: i64 = rest
                    .parse()
                    .map_err(|_| format!("invalid argument `{spec}' to `-links'"))?;
                Leaf::Links(cmp, n)
            }
            "-inum" => {
                let spec = self.take_arg(&tok)?;
                let (cmp, rest) = parse_cmp_prefix(&spec)?;
                let n: i64 = rest
                    .parse()
                    .map_err(|_| format!("invalid argument `{spec}' to `-inum'"))?;
                Leaf::Inum(cmp, n)
            }
            "-samefile" => {
                let f = self.take_arg_raw(&tok)?;
                let path = PathBuf::from(os_from_raw(&f));
                let disp = String::from_utf8_lossy(&f);
                let meta = fs::metadata(&path).map_err(|e| format!("'{disp}': {e}"))?;
                let (dev, ino) = dev_ino(&meta);
                Leaf::SameFile { dev, ino }
            }
            "-readable" => Leaf::Readable,
            "-writable" => Leaf::Writable,
            "-executable" => Leaf::Executable,
            "-empty" => Leaf::Empty,
            "-true" => Leaf::True,
            "-false" => Leaf::False,
            "-print" => Leaf::Print { nul: false },
            "-print0" => Leaf::Print { nul: true },
            "-ls" => Leaf::Ls,
            "-fls" => Leaf::Fls {
                file: self.take_arg_raw(&tok)?,
            },
            "-delete" => Leaf::Delete,
            "-printf" => {
                let format = self.take_arg_raw(&tok)?;
                validate_printf_format(&format)?;
                Leaf::Printf(format)
            }
            "-fprint" => Leaf::Fprint {
                file: self.take_arg_raw(&tok)?,
                nul: false,
            },
            "-fprint0" => Leaf::Fprint {
                file: self.take_arg_raw(&tok)?,
                nul: true,
            },
            "-fprintf" => {
                let file = self.take_arg_raw(&tok)?;
                let format = self.take_arg_raw(&tok)?;
                validate_printf_format(&format)?;
                Leaf::Fprintf { file, format }
            }
            "-prune" => Leaf::Prune,
            "-quit" => Leaf::Quit,
            "-exec" | "-execdir" | "-ok" | "-okdir" => {
                let dir = tok.ends_with("dir");
                let ok = tok.starts_with("-ok");
                let mut template: Vec<String> = Vec::new();
                let mut template_raw: Vec<Vec<u8>> = Vec::new();
                let mut plus = false;
                loop {
                    let a = self
                        .next_raw()
                        .ok_or_else(|| format!("missing argument to `{tok}'"))?;
                    if a.as_slice() == b";" {
                        break;
                    }
                    // GNU only accepts the `{} +` terminator for -exec and
                    // -execdir; for -ok/-okdir a `+` is an ordinary argument
                    // and a missing ';' is a parse error.
                    if !ok && a.as_slice() == b"+" {
                        if template_raw.last().map(|s| s.as_slice()) != Some(b"{}".as_slice()) {
                            return Err(format!(
                                "only one instance of {{}} is supported with `{tok} ... +'"
                            ));
                        }
                        plus = true;
                        break;
                    }
                    template.push(String::from_utf8_lossy(&a).into_owned());
                    template_raw.push(a);
                }
                if template.is_empty() {
                    return Err(format!("missing command for `{tok}'"));
                }
                Leaf::Exec(ExecAction {
                    template,
                    template_raw,
                    plus,
                    dir,
                    ok,
                    pending: RefCell::new(Vec::new()),
                    pending_dir: RefCell::new(None),
                    pending_bytes: Cell::new(0),
                })
            }
            other => return Err(format!("unknown predicate `{other}'")),
        };
        Ok(Expr::Leaf(leaf))
    }
}

fn parse_cmp_prefix(s: &str) -> Result<(Cmp, &str), String> {
    if let Some(rest) = s.strip_prefix('+') {
        Ok((Cmp::Greater, rest))
    } else if let Some(rest) = s.strip_prefix('-') {
        Ok((Cmp::Less, rest))
    } else {
        Ok((Cmp::Equal, s))
    }
}

// Flags for a compiled symbolic mode operation (mirrors gnulib modechange.c).
const MC_ORDINARY: u8 = 0;
const MC_COPY: u8 = 1;
const MC_X_IF_ANY_X: u8 = 2;
const CHMOD_MODE_BITS: u32 = 0o7777;
const WHO_U: u32 = 0o4700; // setuid | rwx for user
const WHO_G: u32 = 0o2070; // setgid | rwx for group
const WHO_O: u32 = 0o1007; // sticky | rwx for other

struct ModeChange {
    op: u8,
    flag: u8,
    affected: u32,
    value: u32,
    mentioned: u32,
}

/// Compile a chmod-style symbolic mode (`u=rw,g=u`, `-u+w`, `/g+w`, `a+X`,
/// `u+s`, `+t`, ...) the way GNU `mode_compile` does.
fn compile_symbolic_mode(spec: &str) -> Option<Vec<ModeChange>> {
    let b = spec.as_bytes();
    if b.is_empty() {
        return None;
    }
    let mut changes = Vec::new();
    let mut i = 0usize;
    loop {
        let mut affected: u32 = 0;
        while i < b.len() {
            match b[i] {
                b'u' => affected |= WHO_U,
                b'g' => affected |= WHO_G,
                b'o' => affected |= WHO_O,
                b'a' => affected |= CHMOD_MODE_BITS,
                b'=' | b'+' | b'-' => break,
                _ => return None,
            }
            i += 1;
        }
        loop {
            if i >= b.len() {
                return None;
            }
            let op = b[i];
            if !matches!(op, b'=' | b'+' | b'-') {
                return None;
            }
            i += 1;
            let mut value: u32 = 0;
            let mentioned: u32;
            let mut flag = MC_ORDINARY;
            if i < b.len() && (b'0'..=b'7').contains(&b[i]) {
                // Octal mode is only valid without a who list and must end
                // the clause.
                if affected != 0 {
                    return None;
                }
                let mut oct: u32 = 0;
                while i < b.len() && (b'0'..=b'7').contains(&b[i]) {
                    oct = oct * 8 + (b[i] - b'0') as u32;
                    if oct > CHMOD_MODE_BITS {
                        return None;
                    }
                    i += 1;
                }
                if i < b.len() && b[i] != b',' {
                    return None;
                }
                value = oct;
                affected = CHMOD_MODE_BITS;
                mentioned = CHMOD_MODE_BITS;
            } else if i < b.len() && matches!(b[i], b'u' | b'g' | b'o') {
                // Copy permissions from the named class.
                value = match b[i] {
                    b'u' => 0o700,
                    b'g' => 0o070,
                    _ => 0o007,
                };
                i += 1;
                flag = MC_COPY;
                mentioned = if affected != 0 {
                    affected & value
                } else {
                    value
                };
            } else {
                loop {
                    if i >= b.len() {
                        break;
                    }
                    match b[i] {
                        b'r' => value |= 0o444,
                        b'w' => value |= 0o222,
                        b'x' => value |= 0o111,
                        b'X' => flag = MC_X_IF_ANY_X,
                        b's' => value |= 0o6000,
                        b't' => value |= 0o1000,
                        _ => break,
                    }
                    i += 1;
                }
                mentioned = if affected != 0 {
                    affected & value
                } else {
                    value
                };
            }
            changes.push(ModeChange {
                op,
                flag,
                affected,
                value,
                mentioned,
            });
            if i >= b.len() || !matches!(b[i], b'=' | b'+' | b'-') {
                break;
            }
        }
        if i >= b.len() {
            return Some(changes);
        }
        if b[i] != b',' {
            return None;
        }
        i += 1;
        if i >= b.len() {
            return None;
        }
    }
}

/// Apply compiled changes to an all-zero base mode, like GNU `mode_adjust`
/// does when compiling `-perm` (oldmode 0, umask 0). `dir` controls `X` and
/// setuid/setgid handling.
fn apply_symbolic_mode(changes: &[ModeChange], dir: bool) -> u32 {
    let mut newmode: u32 = 0;
    for ch in changes {
        let omit_change = (if dir { 0o6000 } else { 0 }) & !ch.mentioned;
        let mut value = ch.value;
        match ch.flag {
            MC_ORDINARY => {}
            MC_COPY => {
                value &= newmode;
                let mut spread = value;
                if value & 0o444 != 0 {
                    spread |= 0o444;
                }
                if value & 0o222 != 0 {
                    spread |= 0o222;
                }
                if value & 0o111 != 0 {
                    spread |= 0o111;
                }
                value = spread;
            }
            _ => {
                // MC_X_IF_ANY_X (only remaining flag): add execute bits when
                // the mode already has any, or the target is a directory.
                if (newmode & 0o111) != 0 || dir {
                    value |= 0o111;
                }
            }
        }
        let effective = if ch.affected != 0 {
            ch.affected
        } else {
            CHMOD_MODE_BITS
        };
        value &= effective & !omit_change;
        match ch.op {
            b'=' => {
                let preserved = (if ch.affected != 0 {
                    !ch.affected & CHMOD_MODE_BITS
                } else {
                    0
                }) | omit_change;
                newmode = ((newmode & preserved) | value) & CHMOD_MODE_BITS;
            }
            b'+' => newmode = (newmode | value) & CHMOD_MODE_BITS,
            b'-' => newmode &= !value,
            _ => {}
        }
    }
    newmode
}

/// Parse a symbolic mode for `-perm`. Returns `(non_dir_mask, dir_mask)` to
/// mirror GNU's two `mode_adjust` calls (the `X` class differs for dirs).
fn parse_symbolic_modes(spec: &str) -> Option<(u32, u32)> {
    let changes = compile_symbolic_mode(spec)?;
    Some((
        apply_symbolic_mode(&changes, false),
        apply_symbolic_mode(&changes, true),
    ))
}

fn split_size_unit(rest: &str) -> Result<(&str, SizeUnit), String> {
    if rest.is_empty() {
        return Err("empty size".to_string());
    }
    let last = rest.chars().last().unwrap();
    match last {
        'c' => Ok((&rest[..rest.len() - 1], SizeUnit::Bytes)),
        'w' => Ok((&rest[..rest.len() - 1], SizeUnit::Words)),
        'b' => Ok((&rest[..rest.len() - 1], SizeUnit::Blocks512)),
        'k' => Ok((&rest[..rest.len() - 1], SizeUnit::KiB)),
        'M' => Ok((&rest[..rest.len() - 1], SizeUnit::MiB)),
        'G' => Ok((&rest[..rest.len() - 1], SizeUnit::GiB)),
        c if c.is_ascii_digit() => Ok((rest, SizeUnit::Blocks512)),
        c => Err(format!("invalid suffix `{c}'")),
    }
}

fn file_time(meta: &Metadata, field: TimeField) -> Option<SystemTime> {
    match field {
        TimeField::Access => meta.accessed().ok(),
        TimeField::Modify => meta.modified().ok(),
        TimeField::Birth => meta.created().ok(),
        TimeField::Change => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let secs = meta.ctime();
                let nsecs = meta.ctime_nsec() as u32;
                if secs >= 0 {
                    Some(UNIX_EPOCH + std::time::Duration::new(secs as u64, nsecs))
                } else {
                    None
                }
            }
            #[cfg(not(unix))]
            {
                meta.created().ok()
            }
        }
    }
}

/// Ask the Linux kernel for a file's birth time with statx(2). Rust std's
/// `Metadata::created()` currently returns Unsupported on musl targets, so
/// this FFI fallback keeps `%B` and `-newerXY` (B) working in static builds.
#[cfg(target_os = "linux")]
fn statx_birth_time(path: &Path, follow: bool) -> Option<SystemTime> {
    use std::ffi::{c_char, c_int, c_uint, CString};
    use std::os::unix::ffi::OsStrExt;

    #[repr(C, align(8))]
    struct RawStatx {
        raw: [u8; 256],
    }
    unsafe extern "C" {
        fn statx(
            dirfd: c_int,
            pathname: *const c_char,
            flags: c_int,
            mask: c_uint,
            buf: *mut RawStatx,
        ) -> c_int;
    }

    const AT_FDCWD: c_int = -100;
    const AT_SYMLINK_NOFOLLOW: c_int = 0x100;
    const STATX_BTIME: c_uint = 0x800;

    let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut buf = RawStatx { raw: [0u8; 256] };
    let flags = if follow { 0 } else { AT_SYMLINK_NOFOLLOW };
    let rc = unsafe { statx(AT_FDCWD, cpath.as_ptr(), flags, STATX_BTIME, &mut buf) };
    if rc != 0 {
        return None;
    }
    let mask = u32::from_ne_bytes(buf.raw[0..4].try_into().ok()?);
    if mask & STATX_BTIME == 0 {
        return None;
    }
    // struct statx: stx_btime starts at byte offset 80 (tv_sec i64, tv_nsec u32).
    let sec = i64::from_ne_bytes(buf.raw[80..88].try_into().ok()?);
    let nsec = u32::from_ne_bytes(buf.raw[88..92].try_into().ok()?);
    if nsec >= 1_000_000_000 {
        return None;
    }
    if sec >= 0 {
        UNIX_EPOCH.checked_add(std::time::Duration::new(sec as u64, nsec))
    } else {
        let base = UNIX_EPOCH.checked_sub(std::time::Duration::new(sec.unsigned_abs(), 0))?;
        base.checked_add(std::time::Duration::new(0, nsec))
    }
}

fn birth_time_for_path(path: &Path, meta: &Metadata, follow: bool) -> Option<SystemTime> {
    if let Ok(t) = meta.created() {
        return Some(t);
    }
    #[cfg(target_os = "linux")]
    {
        statx_birth_time(path, follow)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, follow);
        None
    }
}

fn birth_time_for_current(cur: &Current, ctx: &Ctx, meta: &Metadata) -> Option<SystemTime> {
    let follow = ctx.cfg.follow != Follow::Never && cur.lstat.file_type().is_symlink();
    birth_time_for_path(&cur.path, meta, follow)
}

fn dev_ino(meta: &Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        (0, 0)
    }
}

pub fn type_char(meta: &Metadata) -> char {
    let ft = meta.file_type();
    if ft.is_dir() {
        'd'
    } else if ft.is_symlink() {
        'l'
    } else if ft.is_file() {
        'f'
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            if ft.is_block_device() {
                'b'
            } else if ft.is_char_device() {
                'c'
            } else if ft.is_fifo() {
                'p'
            } else if ft.is_socket() {
                's'
            } else {
                '?'
            }
        }
        #[cfg(not(unix))]
        {
            '?'
        }
    }
}

fn unix_mode(meta: &Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        if meta.permissions().readonly() {
            0o444
        } else if meta.is_dir() {
            0o777
        } else {
            0o666
        }
    }
}

fn mode_string(meta: &Metadata) -> String {
    let ft = meta.file_type();
    let first = if ft.is_dir() {
        'd'
    } else if ft.is_symlink() {
        'l'
    } else if ft.is_file() {
        '-'
    } else {
        type_char(meta)
    };
    let mode = unix_mode(meta);
    let mut s = String::with_capacity(10);
    s.push(first);
    let rwx = |bits: u32, out: &mut String, special: bool, set_ch: char, clr_ch: char| {
        out.push(if bits & 0o4 != 0 { 'r' } else { '-' });
        out.push(if bits & 0o2 != 0 { 'w' } else { '-' });
        if special {
            out.push(if bits & 0o1 != 0 { set_ch } else { clr_ch });
        } else {
            out.push(if bits & 0o1 != 0 { 'x' } else { '-' });
        }
    };
    let setuid = mode & 0o4000 != 0;
    let setgid = mode & 0o2000 != 0;
    let sticky = mode & 0o1000 != 0;
    rwx((mode >> 6) & 7, &mut s, setuid, 's', 'S');
    rwx((mode >> 3) & 7, &mut s, setgid, 's', 'S');
    rwx(mode & 7, &mut s, sticky, 't', 'T');
    s
}
fn join_display(parent: &str, name: &str) -> String {
    if parent.ends_with('/') || (cfg!(windows) && parent.ends_with('\\')) {
        format!("{parent}{name}")
    } else {
        format!("{parent}{}{name}", std::path::MAIN_SEPARATOR)
    }
}

struct Current {
    path: PathBuf,
    display: String,
    /// Raw path bytes as they should be printed: on Unix this preserves
    /// non-UTF-8 file names byte-for-byte; on Windows it equals `display`.
    raw: Vec<u8>,
    /// Starting point this entry was reached from (`%H`), as raw bytes.
    start: Vec<u8>,
    depth: usize,
    lstat: Metadata,
    followed: RefCell<Option<Option<Metadata>>>,
}

/// Extract raw bytes of an `OsStr` (byte-exact on Unix, lossy UTF-8 elsewhere).
fn os_bytes(s: &OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        s.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        s.to_string_lossy().into_owned().into_bytes()
    }
}

/// Build an `OsString` from raw path bytes (byte-exact on Unix).
fn os_from_raw(raw: &[u8]) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(raw.to_vec())
    }
    #[cfg(not(unix))]
    {
        OsString::from(String::from_utf8_lossy(raw).into_owned())
    }
}

/// Join a parent raw path and a child file name into new raw path bytes.
fn join_raw(parent: &[u8], name: &OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let nb = name.as_bytes();
        let mut v = Vec::with_capacity(parent.len() + 1 + nb.len());
        v.extend_from_slice(parent);
        if !parent.ends_with(b"/") {
            v.push(b'/');
        }
        v.extend_from_slice(nb);
        v
    }
    #[cfg(not(unix))]
    {
        let mut v = String::from_utf8_lossy(parent).into_owned();
        if !(v.ends_with('/') || v.ends_with('\\')) {
            v.push(std::path::MAIN_SEPARATOR);
        }
        v.push_str(&name.to_string_lossy());
        v.into_bytes()
    }
}

fn is_path_sep(b: u8) -> bool {
    b == b'/' || (cfg!(windows) && b == b'\\')
}

/// Basename of a raw path (bytes).
fn raw_file_name(raw: &[u8]) -> &[u8] {
    let mut end = raw.len();
    while end > 1 && is_path_sep(raw[end - 1]) {
        end -= 1;
    }
    match raw[..end].iter().rposition(|&b| is_path_sep(b)) {
        Some(p) => &raw[p + 1..end],
        None => &raw[..end],
    }
}

/// Dirname of a raw path (bytes), `.` when there is no directory part.
fn raw_parent(raw: &[u8]) -> &[u8] {
    let fname = raw_file_name(raw);
    if fname.len() == raw.len() {
        return b".";
    }
    let mut end = raw.len() - fname.len();
    while end > 1 && is_path_sep(raw[end - 1]) {
        end -= 1;
    }
    if end == 0 {
        b"/"
    } else {
        &raw[..end]
    }
}

/// Strip the first matching starting-point prefix from a raw path (`%P`).
fn strip_root_raw<'a>(raw: &'a [u8], roots: &[Vec<u8>]) -> &'a [u8] {
    for rb in roots {
        if rb.is_empty() {
            continue;
        }
        if raw.starts_with(rb) {
            if raw.len() == rb.len() {
                return b".";
            }
            let mut rest = &raw[rb.len()..];
            while rest.first().is_some_and(|&b| is_path_sep(b)) {
                rest = &rest[1..];
            }
            return rest;
        }
    }
    raw
}

/// Real on-disk block count (512-byte units) from `st_blocks` on Unix;
/// falls back to size-rounded-up blocks on other platforms.
fn blocks_512(meta: &Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.blocks()
    }
    #[cfg(not(unix))]
    {
        meta.len().div_ceil(512)
    }
}

impl Current {
    fn meta(&self, cfg: &FindConfig) -> Metadata {
        if cfg.follow != Follow::Never && self.lstat.file_type().is_symlink() {
            let mut slot = self.followed.borrow_mut();
            if slot.is_none() {
                *slot = Some(fs::metadata(&self.path).ok());
            }
            if let Some(Some(m)) = slot.as_ref() {
                return m.clone();
            }
        }
        self.lstat.clone()
    }

    fn xtype_meta(&self, cfg: &FindConfig) -> Metadata {
        if self.lstat.file_type().is_symlink() {
            if cfg.follow != Follow::Never {
                return self.lstat.clone();
            }
            let mut slot = self.followed.borrow_mut();
            if slot.is_none() {
                *slot = Some(fs::metadata(&self.path).ok());
            }
            if let Some(Some(m)) = slot.as_ref() {
                return m.clone();
            }
        }
        self.lstat.clone()
    }
}

/// Column widths for GNU-compatible `-ls`/`-fls` output. GNU's listfile
/// widens each column as soon as a printed value overflows it, and the
/// widened widths persist for the rest of the run (shared between `-ls` and
/// `-fls`).
struct LsWidths {
    inode: usize,
    blocks: usize,
    nlink: usize,
    owner: usize,
    group: usize,
    major: usize,
    minor: usize,
    size: usize,
}

impl Default for LsWidths {
    fn default() -> Self {
        LsWidths {
            inode: 9,
            blocks: 6,
            nlink: 3,
            owner: 8,
            group: 8,
            major: 3,
            minor: 3,
            size: 8,
        }
    }
}

pub struct Ctx {
    cfg: FindConfig,
    pub had_error: Cell<bool>,
    pub quit: Cell<bool>,
    pruned: Cell<bool>,
    current: RefCell<Option<Current>>,
    out: RefCell<BufWriter<io::Stdout>>,
    files: RefCell<HashMap<Vec<u8>, File>>,
    /// Destinations for which a write error has already been reported.
    failed_files: RefCell<Vec<Vec<u8>>>,
    /// Program start time (GNU `options.start_time`), used by `-ls`.
    start_time: SystemTime,
    ls_widths: RefCell<LsWidths>,
    stdout_error: Cell<bool>,
    now: SystemTime,
    roots: Vec<Vec<u8>>,
}

impl Ctx {
    fn report(&self, raw: &[u8], err: &io::Error) {
        self.had_error.set(true);
        let _ = writeln!(
            io::stderr(),
            "find: {}: {}",
            quote_err_filename(raw),
            gnu_error_text(err)
        );
    }

    fn report_stdout_error(&self, err: &io::Error) {
        self.had_error.set(true);
        if !self.stdout_error.get() {
            self.stdout_error.set(true);
            let _ = writeln!(
                io::stderr(),
                "find: 'standard output': {}",
                gnu_error_text(err)
            );
        }
    }

    fn report_file_error(&self, name: &[u8], err: &io::Error) {
        self.had_error.set(true);
        let mut failed = self.failed_files.borrow_mut();
        if failed.iter().any(|n| n == name) {
            return;
        }
        failed.push(name.to_vec());
        let _ = writeln!(
            io::stderr(),
            "find: {}: {}",
            quote_err_filename(name),
            gnu_error_text(err)
        );
    }

    fn write_out(&self, bytes: &[u8]) {
        if self.stdout_error.get() {
            return;
        }
        let mut out = self.out.borrow_mut();
        if let Err(e) = out.write_all(bytes) {
            drop(out);
            self.report_stdout_error(&e);
        }
    }

    fn write_file(&self, name: &[u8], bytes: &[u8]) {
        if self.failed_files.borrow().iter().any(|n| n == name) {
            return;
        }
        let mut files = self.files.borrow_mut();
        if !files.contains_key(name) {
            match OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(os_from_raw(name))
            {
                Ok(f) => {
                    files.insert(name.to_vec(), f);
                }
                Err(e) => {
                    drop(files);
                    self.report_file_error(name, &e);
                    return;
                }
            }
        }
        let res = match files.get_mut(name) {
            Some(f) => f.write_all(bytes),
            None => Ok(()),
        };
        if let Err(e) = res {
            drop(files);
            self.report_file_error(name, &e);
        }
    }

    fn flush_files(&self) {
        let mut errs: Vec<(Vec<u8>, io::Error)> = Vec::new();
        {
            let mut files = self.files.borrow_mut();
            for (name, f) in files.iter_mut() {
                if let Err(e) = f.flush() {
                    errs.push((name.clone(), e));
                }
            }
        }
        for (name, e) in &errs {
            self.report_file_error(name, e);
        }
    }
}

/// Format an I/O error the way GNU's `error()` does: the raw OS message
/// without Rust's ` (os error N)` suffix.
fn gnu_error_text(err: &io::Error) -> String {
    let s = err.to_string();
    match s.rfind(" (os error ") {
        Some(i) if s.ends_with(')') => s[..i].to_string(),
        _ => s,
    }
}

/// Quote a file name for diagnostics like GNU's `safely_quote_err_filename`
/// in the C locale (single quotes, C-style escapes for special characters).
pub(crate) fn quote_err_filename(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('\'');
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        match b {
            b'\\' => out.push_str("\\\\"),
            b'\'' => out.push_str("\\'"),
            b'\n' => out.push_str("\\n"),
            b'\t' => out.push_str("\\t"),
            b'\r' => out.push_str("\\r"),
            0x08 => out.push_str("\\b"),
            0x0c => out.push_str("\\f"),
            b if (0x20..=0x7e).contains(&b) => out.push(b as char),
            _ => {
                // Keep valid UTF-8 sequences (locale quoting style keeps
                // printable multibyte characters); escape stray bytes.
                if let Ok(s) = std::str::from_utf8(&raw[i..]) {
                    if let Some(ch) = s.chars().next() {
                        out.push(ch);
                        i += ch.len_utf8();
                        continue;
                    }
                }
                out.push_str(&format!("\\{b:03o}"));
            }
        }
        i += 1;
    }
    out.push('\'');
    out
}

/// Entry point for the `find` binary. Returns the process exit code.
const USAGE: &str = "\
Usage: find [-H] [-L] [-P] [-D debugopts] [-Olevel] [path...] [expression]

Default path is the current directory; default expression is -print.
Expression may consist of: operators, options, tests, and actions.

Operators (decreasing precedence; -and is implicit where no others are given):
      ( EXPR )   ! EXPR   -not EXPR   EXPR1 -a EXPR2   EXPR1 -and EXPR2
      EXPR1 -o EXPR2   EXPR1 -or EXPR2   EXPR1 , EXPR2

Positional options (always true): -daystart -follow -regextype TYPE

Normal options (always true, specified before other expressions):
      -depth --help -maxdepth LEVELS -mindepth LEVELS -mount -noleaf
      --version -xdev -ignore_readdir_race -noignore_readdir_race

Tests (N can be +N or -N or N):
      -atime N -ctime N -mtime N -amin N -cmin N -mmin N -used N
      -empty -executable -false -fstype TYPE -gid N -group NAME
      -ilname PATTERN -iname PATTERN -inum N -ipath PATTERN -iregex PATTERN
      -links N -lname PATTERN -name PATTERN -newer FILE -newerXY REF -nogroup
      -nouser -path PATTERN -perm [-/]MODE -readable -regex PATTERN
      -samefile FILE
      -size N[cwbkMG] -true -type [bcdpflsD] -uid N -user NAME -writable

Actions:
      -delete -exec COMMAND ; -exec COMMAND {} + -execdir COMMAND ;
      -execdir COMMAND {} + -fls FILE -fprint FILE -fprint0 FILE
      -fprintf FILE FORMAT -ls -ok COMMAND ; -okdir COMMAND ;
      -print -print0 -printf FORMAT -prune -quit

Exit status: 0 success; 1 an error occurred.";

pub fn run(args: Vec<String>) -> i32 {
    let os: Vec<OsString> = args.into_iter().map(OsString::from).collect();
    run_os(os)
}

/// Entry point for the `find` binary. On Unix, starting points and the
/// `-files0-from` file path / entries keep raw argv bytes; expression tokens
/// are still parsed from a lossy UTF-8 view.
pub fn run_os(args: Vec<OsString>) -> i32 {
    let raw_args: Vec<Vec<u8>> = args.iter().map(|a| os_bytes(a.as_os_str())).collect();
    let posixly_correct = std::env::var_os("POSIXLY_CORRECT").is_some();
    let mut cfg = FindConfig {
        posixly_correct,
        ..FindConfig::default()
    };
    let mut roots: Vec<Vec<u8>> = Vec::new();
    let mut files0_from_raw: Option<Vec<u8>> = None;
    let mut last_pred = "(".to_string();
    let mut i = 0;
    // Leading options (-H/-L/-P/-O/-D/-files0-from).
    while i < raw_args.len() {
        let a = raw_args[i].as_slice();
        if a == b"--version" {
            println!("find (rust-findutils) {}", env!("CARGO_PKG_VERSION"));
            return 0;
        } else if a == b"--help" {
            println!("{USAGE}");
            return 0;
        } else if a == b"-H" {
            cfg.follow = Follow::Args;
            i += 1;
        } else if a == b"-L" {
            cfg.follow = Follow::Always;
            i += 1;
        } else if a == b"-P" {
            cfg.follow = Follow::Never;
            i += 1;
        } else if a == b"-D" {
            i += 2;
        } else if a == b"-files0-from" {
            if i + 1 >= raw_args.len() {
                let _ = writeln!(io::stderr(), "find: missing argument to `-files0-from'");
                return 1;
            }
            let next = &raw_args[i + 1];
            cfg.files0_from = Some(String::from_utf8_lossy(next).into_owned());
            files0_from_raw = Some(next.clone());
            last_pred = "-files0-from".to_string();
            i += 2;
        } else if a == b"--" {
            // GNU ignores a leading `--` option terminator.
            i += 1;
        } else if a.starts_with(b"-O") {
            i += 1;
        } else {
            break;
        }
    }
    // Paths: everything until first expression token. GNU parses
    // `-files0-from` as a global option inside the expression, so any
    // operand following it is a "paths must precede expression" error.
    while files0_from_raw.is_none() && i < raw_args.len() {
        let a = raw_args[i].as_slice();
        if a == b"-" || a.is_empty() {
            break;
        }
        if a.starts_with(b"-") || a == b"(" || a == b"!" || a == b")" || a == b"," {
            break;
        }
        roots.push(a.to_vec());
        i += 1;
    }
    let expr_tokens: Vec<Token> = raw_args[i..]
        .iter()
        .map(|b| Token {
            raw: b.clone(),
            text: String::from_utf8_lossy(b).into_owned(),
        })
        .collect();
    let mut p = ParserState {
        tokens: expr_tokens,
        pos: 0,
        cfg,
        regextype: RegexSyntax::Emacs,
        files0_from_raw: None,
        last_pred,
    };
    // No expression at all: implicit `-print` (matches `.` recursively by default).
    let expr = if p.tokens.is_empty() {
        Expr::Leaf(Leaf::True)
    } else {
        match p.parse_comma() {
            Ok(e) => e,
            Err(e) => {
                let _ = writeln!(io::stderr(), "find: {e}");
                return 1;
            }
        }
    };
    if p.pos < p.tokens.len() {
        let _ = writeln!(
            io::stderr(),
            "find: paths must precede expression: `{}'",
            p.tokens[p.pos].text
        );
        return 1;
    }
    let mut cfg = p.cfg;
    let mut expr = expr;
    let files0_from_raw = files0_from_raw.or_else(|| p.files0_from_raw.take());
    // GNU: starting points on the command line cannot be combined with
    // -files0-from (diagnosed after the expression parses).
    if !roots.is_empty() && files0_from_raw.is_some() {
        let _ = writeln!(
            io::stderr(),
            "find: extra operand {}",
            quote_err_filename(&roots[0])
        );
        let _ = writeln!(
            io::stderr(),
            "find: file operands cannot be combined with -files0-from"
        );
        return 1;
    }
    if !expr.has_action() {
        expr = Expr::And(
            Box::new(expr),
            Box::new(Expr::Leaf(Leaf::Print { nul: false })),
        );
    }
    if expr.uses_delete() {
        cfg.depth_first = true;
    }
    if roots.is_empty() && files0_from_raw.is_none() {
        roots.push(b".".to_vec());
    }

    let mut files0_error = false;
    if let Some(source) = &files0_from_raw {
        let uses_ok = expr.uses_ok();
        let from_stdin = source.as_slice() == b"-";
        if from_stdin && uses_ok {
            let _ = writeln!(
                io::stderr(),
                "find: option -files0-from reading from standard input cannot be combined with -ok, -okdir\n"
            );
            return 1;
        }
        let mut data = Vec::new();
        if from_stdin {
            if let Err(e) = io::stdin().read_to_end(&mut data) {
                let _ = writeln!(
                    io::stderr(),
                    "find: '(standard input)': read error: {}",
                    gnu_error_text(&e)
                );
                return 1;
            }
        } else {
            let path = os_from_raw(source);
            let mut f = match fs::File::open(&path) {
                Ok(f) => f,
                Err(e) => {
                    let _ = writeln!(
                        io::stderr(),
                        "find: cannot open {} for reading: {}",
                        quote_err_filename(source),
                        gnu_error_text(&e)
                    );
                    return 1;
                }
            };
            if let Err(e) = f.read_to_end(&mut data) {
                let _ = writeln!(
                    io::stderr(),
                    "find: {}: read error: {}",
                    quote_err_filename(source),
                    gnu_error_text(&e)
                );
                return 1;
            }
            if uses_ok && same_as_stdin(Path::new(&path)) {
                let _ = writeln!(
                    io::stderr(),
                    "find: option -files0-from: standard input must not refer to the same file when combined with -ok, -okdir: {}\n",
                    quote_err_filename(source)
                );
                return 1;
            }
        }
        let qname = if from_stdin {
            "'(standard input)'".to_string()
        } else {
            quote_err_filename(source)
        };
        let mut record = 0usize;
        let mut start = 0usize;
        while start < data.len() {
            let (chunk, next) = match data[start..].iter().position(|&b| b == 0) {
                Some(off) => (&data[start..start + off], start + off + 1),
                None => (&data[start..], data.len()),
            };
            record += 1;
            if chunk.is_empty() {
                let _ = writeln!(
                    io::stderr(),
                    "find: {qname}:{record}: invalid zero-length file name"
                );
                files0_error = true;
            } else {
                roots.push(chunk.to_vec());
            }
            start = next;
        }
    }

    let now_sys = SystemTime::now();
    let now = if cfg.daystart {
        // GNU -daystart measures from local midnight.
        start_of_local_day(now_sys)
    } else {
        now_sys
    };

    let ctx = Ctx {
        cfg,
        had_error: Cell::new(files0_error),
        quit: Cell::new(false),
        pruned: Cell::new(false),
        current: RefCell::new(None),
        out: RefCell::new(BufWriter::new(io::stdout())),
        files: RefCell::new(HashMap::new()),
        failed_files: RefCell::new(Vec::new()),
        start_time: now_sys,
        ls_widths: RefCell::new(LsWidths::default()),
        stdout_error: Cell::new(false),
        now,
        roots: roots.clone(),
    };

    for (idx, root) in roots.iter().enumerate() {
        let follow = match ctx.cfg.follow {
            Follow::Always => true,
            Follow::Args => idx == 0,
            Follow::Never => false,
        };
        walk_root(&ctx, &expr, root, follow);
        if ctx.quit.get() {
            break;
        }
    }

    // Flush pending `-exec ... {} +` batches.
    let mut plus_actions = Vec::new();
    expr.collect_plus_execs(&mut plus_actions);
    for act in plus_actions {
        flush_exec(&ctx, act);
    }
    ctx.flush_files();
    let flush_result = ctx.out.borrow_mut().flush();
    if let Err(e) = &flush_result {
        ctx.report_stdout_error(e);
    }
    if ctx.stdout_error.get() {
        // Mirrors gnulib's close_stdout diagnostic at exit.
        let _ = writeln!(io::stderr(), "find: write error");
    }
    if ctx.had_error.get() {
        1
    } else {
        0
    }
}

/// Whether `path` refers to the same open file as standard input (used for
/// GNU's -files0-from / -ok conflict check).
#[cfg(unix)]
fn same_as_stdin(path: &Path) -> bool {
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::MetadataExt;
    unsafe extern "C" {
        fn dup(fd: i32) -> i32;
    }
    let Ok(a) = fs::metadata(path) else {
        return false;
    };
    // fstat a dup of fd 0 directly: /dev/stdin and /dev/fd/0 are not
    // dependable on every Unix (notably macOS runners).
    let fd = unsafe { dup(0) };
    if fd < 0 {
        return false;
    }
    // SAFETY: dup returned a fresh descriptor that we own.
    let stdin_file = unsafe { fs::File::from_raw_fd(fd) };
    let Ok(b) = stdin_file.metadata() else {
        return false;
    };
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_as_stdin(_path: &Path) -> bool {
    false
}

fn walk_root(ctx: &Ctx, expr: &Expr, root: &[u8], follow_arg: bool) {
    let root_display = String::from_utf8_lossy(root).into_owned();
    let path = PathBuf::from(os_from_raw(root));
    let lstat = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) => {
            ctx.report(root, &e);
            return;
        }
    };
    let stat_for_descend = || -> Result<Metadata, io::Error> {
        let is_link = lstat.file_type().is_symlink();
        match ctx.cfg.follow {
            Follow::Always => {
                if is_link {
                    fs::metadata(&path).or_else(|_| Ok(lstat.clone()))
                } else {
                    Ok(lstat.clone())
                }
            }
            Follow::Args | Follow::Never => {
                if follow_arg && is_link {
                    fs::metadata(&path).or_else(|_| Ok(lstat.clone()))
                } else {
                    Ok(lstat.clone())
                }
            }
        }
    };
    let m = match stat_for_descend() {
        Ok(m) => m,
        Err(e) => {
            ctx.report(root, &e);
            return;
        }
    };
    let root_dev = dev_id(&m);
    process(
        ctx,
        expr,
        path,
        root_display,
        root.to_vec(),
        root.to_vec(),
        0,
        lstat,
        Some(m),
        root_dev,
    );
}

fn dev_id(m: &Metadata) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(m.dev())
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn process(
    ctx: &Ctx,
    expr: &Expr,
    path: PathBuf,
    display: String,
    raw: Vec<u8>,
    start: Vec<u8>,
    depth: usize,
    lstat: Metadata,
    descend_meta: Option<Metadata>,
    root_dev: Option<u64>,
) {
    if ctx.quit.get() {
        return;
    }
    let mut is_dir = false;
    let mut descend_ok = true;
    if let Some(dm) = &descend_meta {
        is_dir = dm.file_type().is_dir();
        if ctx.cfg.xdev && depth > 0 {
            if let (Some(rd), Some(d)) = (root_dev, dev_id(dm)) {
                if rd != d {
                    descend_ok = false;
                }
            }
        }
    }
    *ctx.current.borrow_mut() = Some(Current {
        path: path.clone(),
        display: display.clone(),
        raw: raw.clone(),
        start: start.clone(),
        depth,
        lstat: lstat.clone(),
        followed: RefCell::new(None),
    });

    let mut pruned = false;
    if !ctx.cfg.depth_first && depth >= ctx.cfg.min_depth {
        let _ = eval(expr, ctx);
        pruned = ctx.pruned.replace(false);
    }

    let can_descend = is_dir
        && !pruned
        && descend_ok
        && !ctx.quit.get()
        && ctx.cfg.max_depth.is_none_or(|max| depth < max);

    if can_descend {
        match fs::read_dir(&path) {
            Ok(rd) => {
                for entry in rd {
                    if ctx.quit.get() {
                        break;
                    }
                    let entry = match entry {
                        Ok(e) => e,
                        Err(e) => {
                            if !ctx.cfg.ignore_readdir_race {
                                ctx.report(&raw, &e);
                            }
                            continue;
                        }
                    };
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    let child_path = entry.path();
                    let child_display = join_display(&display, &name_str);
                    let child_raw = join_raw(&raw, &name);
                    let child_lstat = match fs::symlink_metadata(&child_path) {
                        Ok(m) => m,
                        Err(e) => {
                            if !ctx.cfg.ignore_readdir_race {
                                ctx.report(&child_raw, &e);
                            }
                            continue;
                        }
                    };
                    let child_descend = build_descend_meta(ctx, &child_path, &child_lstat);
                    process(
                        ctx,
                        expr,
                        child_path,
                        child_display,
                        child_raw,
                        start.clone(),
                        depth + 1,
                        child_lstat,
                        child_descend,
                        root_dev,
                    );
                }
            }
            Err(e) => {
                if !ctx.cfg.ignore_readdir_race {
                    ctx.report(&raw, &e);
                }
            }
        }
    }

    if ctx.cfg.depth_first && !ctx.quit.get() && depth >= ctx.cfg.min_depth {
        // Children have cleared `ctx.current`; restore this directory's entry.
        *ctx.current.borrow_mut() = Some(Current {
            path,
            display,
            raw,
            start,
            depth,
            lstat,
            followed: RefCell::new(None),
        });
        let _ = eval(expr, ctx);
        ctx.pruned.set(false);
    }
    *ctx.current.borrow_mut() = None;
}

fn build_descend_meta(ctx: &Ctx, path: &Path, lstat: &Metadata) -> Option<Metadata> {
    if lstat.file_type().is_symlink() {
        if ctx.cfg.follow == Follow::Always {
            Some(fs::metadata(path).unwrap_or_else(|_| lstat.clone()))
        } else {
            None
        }
    } else if lstat.is_dir() {
        Some(lstat.clone())
    } else {
        None
    }
}

fn eval(expr: &Expr, ctx: &Ctx) -> bool {
    // GNU's -quit exits immediately from the predicate itself; stop
    // evaluating any remaining tests/actions of the current expression.
    if ctx.quit.get() {
        return true;
    }
    match expr {
        Expr::Leaf(l) => eval_leaf(l, ctx),
        Expr::And(a, b) => eval(a, ctx) && eval(b, ctx),
        Expr::Or(a, b) => eval(a, ctx) || eval(b, ctx),
        Expr::Comma(a, b) => {
            eval(a, ctx);
            eval(b, ctx)
        }
        Expr::Not(a) => !eval(a, ctx),
    }
}

fn eval_leaf(leaf: &Leaf, ctx: &Ctx) -> bool {
    let cur_ref = ctx.current.borrow();
    let cur = match cur_ref.as_ref() {
        Some(c) => c,
        None => return false,
    };
    match leaf {
        Leaf::True => true,
        Leaf::False => false,
        Leaf::Name { pat, case } => {
            let name = cur
                .path
                .file_name()
                .map(os_bytes)
                .unwrap_or_else(|| cur.raw.clone());
            wildcard_match_raw(pat, &name, *case)
        }
        Leaf::Path { pat, case } => wildcard_match_raw(pat, &cur.raw, *case),
        Leaf::LName { pat, case } => {
            if cur.lstat.file_type().is_symlink() {
                match fs::read_link(&cur.path) {
                    Ok(t) => wildcard_match_raw(pat, &os_bytes(t.as_os_str()), *case),
                    Err(_) => false,
                }
            } else {
                false
            }
        }
        Leaf::Regex(re) => re.is_match(&cur.display),
        Leaf::Type(c) => {
            let m = cur.meta(&ctx.cfg);
            type_matches(type_char(&m), *c)
        }
        Leaf::XType(c) => {
            let m = cur.xtype_meta(&ctx.cfg);
            type_matches(type_char(&m), *c)
        }
        Leaf::Size { unit, cmp, n } => {
            let m = cur.meta(&ctx.cfg);
            let size = m.len() as u128;
            let factor = unit.factor();
            let blocks = size.div_ceil(factor) as i128;
            cmp.apply(blocks, *n as i128)
        }
        Leaf::Time {
            field,
            minutes,
            cmp,
            n,
        } => {
            let m = cur.meta(&ctx.cfg);
            let t = match file_time(&m, *field) {
                Some(t) => t,
                None => return false,
            };
            let unit: f64 = if *minutes { 60.0 } else { 86_400.0 };
            // GNU's cur_day_start is start_of_day - 1 day normally, or local
            // midnight with -daystart; minute predicates add one day back.
            let base_shift = match (ctx.cfg.daystart, *minutes) {
                (false, false) => 86_400.0,
                (false, true) => 0.0,
                (true, false) => 0.0,
                (true, true) => -86_400.0,
            };
            let delta = time_delta(t, ctx.now) + base_shift; // file time - reference base
            let x = delta + *n * unit;
            match cmp {
                // Exact N: (N * unit, (N+1) * unit] from the base reference.
                Cmp::Equal => x > 0.0 && x <= unit,
                // +N: file timestamp before now - (N+1) * unit.
                Cmp::Greater => x < 0.0,
                // -N: GNU parse_time shifts day-based origins by DAYSECS-1.
                Cmp::Less => {
                    let adjust = if *minutes { 0.0 } else { 86_399.0 };
                    x - adjust > 0.0
                }
            }
        }
        Leaf::Used { cmp, n } => {
            let m = cur.meta(&ctx.cfg);
            let (at, ct) = match (
                file_time(&m, TimeField::Access),
                file_time(&m, TimeField::Change),
            ) {
                (Some(a), Some(c)) => (a, c),
                _ => return false,
            };
            if at < ct {
                return false;
            }
            let diff = time_delta(at, ct); // atime - ctime, >= 0
            let x = *n * 86_400.0 - diff;
            match cmp {
                Cmp::Equal => x > 0.0 && x <= 86_400.0,
                Cmp::Greater => x < 0.0, // +N: diff > N days
                Cmp::Less => x > 0.0,    // -N: diff < N days
            }
        }
        Leaf::Newer { field, reference } => {
            let m = cur.meta(&ctx.cfg);
            let t = if matches!(field, TimeField::Birth) {
                birth_time_for_current(cur, ctx, &m)
            } else {
                file_time(&m, *field)
            };
            match t {
                Some(t) => t > *reference,
                None => false,
            }
        }
        Leaf::Uid(cmp, n) => {
            let m = cur.meta(&ctx.cfg);
            let _ = m;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                cmp.apply(m.uid() as i128, *n as i128)
            }
            #[cfg(not(unix))]
            {
                let _ = (cmp, n);
                false
            }
        }
        Leaf::Gid(cmp, n) => {
            let m = cur.meta(&ctx.cfg);
            let _ = m;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                cmp.apply(m.gid() as i128, *n as i128)
            }
            #[cfg(not(unix))]
            {
                let _ = (cmp, n);
                false
            }
        }
        Leaf::User(uid) => {
            let m = cur.meta(&ctx.cfg);
            let _ = m;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                m.uid() == *uid
            }
            #[cfg(not(unix))]
            {
                let _ = uid;
                false
            }
        }
        Leaf::Group(gid) => {
            let m = cur.meta(&ctx.cfg);
            let _ = m;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                m.gid() == *gid
            }
            #[cfg(not(unix))]
            {
                let _ = gid;
                false
            }
        }
        Leaf::Nouser => {
            let m = cur.meta(&ctx.cfg);
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                uid_name(m.uid()).is_none()
            }
            #[cfg(not(unix))]
            {
                let _ = m;
                false
            }
        }
        Leaf::Nogroup => {
            let m = cur.meta(&ctx.cfg);
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                gid_name(m.gid()).is_none()
            }
            #[cfg(not(unix))]
            {
                let _ = m;
                false
            }
        }
        Leaf::Fstype(ty) => {
            let m = cur.meta(&ctx.cfg);
            filesystem_type(&m).as_deref() == Some(ty.as_str())
        }
        Leaf::Perm {
            mode,
            mode_dir,
            kind,
        } => {
            let m = cur.meta(&ctx.cfg);
            let fmode = unix_mode(&m);
            let pm = if m.is_dir() { *mode_dir } else { *mode };
            match kind {
                PermKind::Exact => (fmode & 0o7777) == pm,
                PermKind::All => (fmode & pm) == pm,
                PermKind::Any => pm == 0 || (fmode & pm) != 0,
            }
        }
        Leaf::Links(cmp, n) => {
            let m = cur.meta(&ctx.cfg);
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                cmp.apply(m.nlink() as i128, *n as i128)
            }
            #[cfg(not(unix))]
            {
                let _ = (m, cmp, n);
                cmp.apply(1, *n as i128)
            }
        }
        Leaf::Inum(cmp, n) => {
            let m = cur.meta(&ctx.cfg);
            let _ = &m;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                cmp.apply(m.ino() as i128, *n as i128)
            }
            #[cfg(not(unix))]
            {
                let _ = (cmp, n);
                false
            }
        }
        Leaf::SameFile { dev, ino } => {
            let m = cur.meta(&ctx.cfg);
            let (d, i) = dev_ino(&m);
            cfg!(unix) && d == *dev && i == *ino
        }
        Leaf::Readable => {
            let m = cur.meta(&ctx.cfg);
            let _ = &m;
            #[cfg(unix)]
            {
                unix_mode(&m) & 0o444 != 0
            }
            #[cfg(not(unix))]
            {
                File::open(&cur.path).is_ok()
            }
        }
        Leaf::Writable => {
            let m = cur.meta(&ctx.cfg);
            #[cfg(unix)]
            {
                unix_mode(&m) & 0o222 != 0
            }
            #[cfg(not(unix))]
            {
                let _ = &m;
                !m.permissions().readonly()
            }
        }
        Leaf::Executable => {
            let m = cur.meta(&ctx.cfg);
            #[cfg(unix)]
            {
                unix_mode(&m) & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                let _ = &m;
                m.is_dir()
                    || cur.path.extension().is_some_and(|e| {
                        let e = e.to_string_lossy().to_lowercase();
                        matches!(e.as_str(), "exe" | "bat" | "cmd" | "com" | "ps1")
                    })
            }
        }
        Leaf::Empty => {
            let m = cur.meta(&ctx.cfg);
            if m.file_type().is_symlink() {
                false
            } else if m.is_dir() {
                fs::read_dir(&cur.path)
                    .map(|mut it| it.next().is_none())
                    .unwrap_or(false)
            } else {
                m.len() == 0
            }
        }
        Leaf::Print { nul } => {
            let mut bytes = cur.raw.clone();
            bytes.push(if *nul { 0 } else { b'\n' });
            ctx.write_out(&bytes);
            true
        }
        Leaf::Printf(fmt) => {
            let bytes = format_entry(fmt, ctx, cur);
            ctx.write_out(&bytes);
            true
        }
        Leaf::Fprint { file, nul } => {
            let mut bytes = cur.raw.clone();
            bytes.push(if *nul { 0 } else { b'\n' });
            ctx.write_file(file, &bytes);
            true
        }
        Leaf::Fprintf { file, format } => {
            let bytes = format_entry(format, ctx, cur);
            ctx.write_file(file, &bytes);
            true
        }
        Leaf::Ls => {
            let bytes = format_ls(ctx, cur);
            ctx.write_out(&bytes);
            true
        }
        Leaf::Fls { file } => {
            let bytes = format_ls(ctx, cur);
            ctx.write_file(file, &bytes);
            true
        }
        Leaf::Delete => {
            let m = &cur.lstat;
            let res = if m.file_type().is_dir() {
                fs::remove_dir(&cur.path)
            } else {
                fs::remove_file(&cur.path)
            };
            match res {
                Ok(()) => true,
                Err(e) => {
                    ctx.had_error.set(true);
                    let _ = writeln!(
                        io::stderr(),
                        "find: cannot delete {}: {}",
                        quote_err_filename(&cur.raw),
                        gnu_error_text(&e)
                    );
                    false
                }
            }
        }
        Leaf::Prune => {
            if !ctx.cfg.depth_first {
                ctx.pruned.set(true);
            }
            true
        }
        Leaf::Quit => {
            ctx.quit.set(true);
            true
        }
        Leaf::Exec(act) => eval_exec(act, ctx, cur),
    }
}

fn type_matches(actual: char, wanted: char) -> bool {
    if wanted == 'D' {
        actual == 'd'
    } else {
        actual == wanted
    }
}

/// Signed difference `later - earlier` in seconds, including sub-second part.
fn time_delta(later: SystemTime, earlier: SystemTime) -> f64 {
    match later.duration_since(earlier) {
        Ok(d) => d.as_secs_f64(),
        Err(e) => -e.duration().as_secs_f64(),
    }
}

fn eval_exec(act: &ExecAction, ctx: &Ctx, cur: &Current) -> bool {
    if act.dir {
        if let Some(msg) = execdir_path_violation() {
            if !ctx.had_error.get() {
                let _ = writeln!(io::stderr(), "find: {msg}");
            }
            ctx.had_error.set(true);
            ctx.quit.set(true);
            return false;
        }
    }
    if act.plus {
        let target: OsString = if act.dir {
            let parent = cur
                .path
                .parent()
                .map(|p| {
                    if p.as_os_str().is_empty() {
                        PathBuf::from(".")
                    } else {
                        p.to_path_buf()
                    }
                })
                .unwrap_or_else(|| PathBuf::from("."));
            let mut cur_dir = act.pending_dir.borrow_mut();
            if let Some(prev) = cur_dir.as_ref() {
                if *prev != parent {
                    drop(cur_dir);
                    flush_exec(ctx, act);
                    *act.pending_dir.borrow_mut() = Some(parent.clone());
                }
            } else {
                *cur_dir = Some(parent.clone());
            }
            let mut v = b"./".to_vec();
            if let Some(n) = cur.path.file_name() {
                v.extend_from_slice(&os_bytes(n));
            }
            os_from_raw(&v)
        } else {
            os_from_raw(&cur.raw)
        };
        {
            let mut pending = act.pending.borrow_mut();
            act.pending_bytes
                .set(act.pending_bytes.get() + target.len() + 1);
            pending.push(target);
        }
        if act.pending_bytes.get() > 100_000 {
            flush_exec(ctx, act);
        }
        true
    } else {
        let dir_raw: Vec<u8> = if act.dir {
            let mut v = b"./".to_vec();
            if let Some(n) = cur.path.file_name() {
                v.extend_from_slice(&os_bytes(n));
            }
            v
        } else {
            cur.raw.clone()
        };
        let args: Vec<OsString> = act
            .template_raw
            .iter()
            .map(|t| subst_template(t, &dir_raw))
            .collect();
        if act.ok && !confirm_ok(&act.template_raw[0], &cur.raw) {
            return false;
        }
        // GNU closes/reopens stdin on /dev/null in the child of -ok/-okdir
        // so it cannot consume answers meant for find; -exec inherits it.
        let cwd = if act.dir {
            Some(
                cur.path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| PathBuf::from(".")),
            )
        } else {
            None
        };
        match run_external(&args, act.ok, cwd.as_deref()) {
            Ok(st) => {
                report_child_status(ctx, &args[0], &st, false);
                st.success()
            }
            Err(e) => {
                // GNU's child reports the exec failure and exits 1; for the
                // `;` form the parent treats that like any failing command
                // (expression false, find's exit status unchanged).
                let _ = writeln!(
                    io::stderr(),
                    "find: {}: {}",
                    quote_err_filename(&os_bytes(args[0].as_os_str())),
                    gnu_error_text(&e)
                );
                false
            }
        }
    }
}

/// Report a child's signal death the way GNU find does. `multiple` is true
/// for `-exec ... {} +` batches, where any failure also sets exit status 1.
fn report_child_status(ctx: &Ctx, program: &OsStr, st: &std::process::ExitStatus, multiple: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = st.signal() {
            let _ = writeln!(
                io::stderr(),
                "find: {} terminated by signal {sig}",
                quote_err_filename(&os_bytes(program))
            );
            if multiple {
                ctx.had_error.set(true);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (ctx, program, multiple);
    }
    let _ = st.success();
}

/// Replace every `{}` in a raw template argument with raw path bytes.
fn subst_template(t: &[u8], raw: &[u8]) -> OsString {
    let mut out = Vec::with_capacity(t.len() + raw.len());
    let mut i = 0;
    while i < t.len() {
        if t[i] == b'{' && i + 1 < t.len() && t[i + 1] == b'}' {
            out.extend_from_slice(raw);
            i += 2;
        } else {
            out.push(t[i]);
            i += 1;
        }
    }
    os_from_raw(&out)
}

/// GNU `-ok` prompt: `< COMMAND ... PATHNAME > ? ` (the command word as
/// written and the path being considered), answered from standard input; any
/// line whose first character is `y` or `Y` accepts (gnulib yesno/`rpmatch`
/// in the C locale).
fn confirm_ok(program: &[u8], path: &[u8]) -> bool {
    let stderr = io::stderr();
    let mut h = stderr.lock();
    let _ = h.write_all(b"< ");
    let _ = h.write_all(program);
    let _ = h.write_all(b" ... ");
    let _ = h.write_all(path);
    let _ = h.write_all(b" > ? ");
    drop(h);
    let _ = io::stderr().flush();
    let mut answer = Vec::new();
    match io::stdin().lock().read_until(b'\n', &mut answer) {
        Ok(0) | Err(_) => false,
        Ok(_) => ok_answer_accepts(&answer),
    }
}

/// gnulib `yesno()`/`rpmatch` in the C locale: affirmative when the first
/// character of the line is `y` or `Y` (so "yes" is accepted and a leading
/// space is not).
fn ok_answer_accepts(line: &[u8]) -> bool {
    matches!(line.first(), Some(b'y' | b'Y'))
}

pub fn flush_exec(ctx: &Ctx, act: &ExecAction) {
    let pending: Vec<OsString> = std::mem::take(&mut *act.pending.borrow_mut());
    if pending.is_empty() {
        *act.pending_dir.borrow_mut() = None;
        return;
    }
    act.pending_bytes.set(0);
    let mut args: Vec<OsString> = Vec::new();
    for t in &act.template_raw {
        if t.as_slice() == b"{}" {
            continue; // placeholder replaced by the batch below
        }
        args.push(os_from_raw(t));
    }
    args.extend(pending);
    let cwd = act.pending_dir.borrow_mut().take();
    match run_external(&args, false, cwd.as_deref()) {
        Ok(st) => {
            if !st.success() {
                report_child_status(ctx, &args[0], &st, true);
                ctx.had_error.set(true);
            }
        }
        Err(e) => {
            ctx.had_error.set(true);
            let _ = writeln!(
                io::stderr(),
                "find: {}: {}",
                quote_err_filename(&os_bytes(args[0].as_os_str())),
                gnu_error_text(&e)
            );
        }
    }
}

/// Run an external command, retrying through `/bin/sh` when the exec fails
/// with ENOEXEC, like execvp(3) (used by GNU find for executable text files
/// without a `#!` line).
fn run_external(
    args: &[OsString],
    stdin_null: bool,
    current_dir: Option<&Path>,
) -> io::Result<std::process::ExitStatus> {
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]);
    if stdin_null {
        cmd.stdin(Stdio::null());
    }
    if let Some(d) = current_dir {
        cmd.current_dir(d);
    }
    let err = match cmd.status() {
        Ok(st) => return Ok(st),
        Err(e) => e,
    };
    #[cfg(unix)]
    if err.raw_os_error() == Some(8) {
        let mut sh = Command::new("/bin/sh");
        sh.arg(&args[0]);
        sh.args(&args[1..]);
        if stdin_null {
            sh.stdin(Stdio::null());
        }
        if let Some(d) = current_dir {
            sh.current_dir(d);
        }
        return sh.status();
    }
    Err(err)
}

struct TmParts {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    /// 0 = Sunday .. 6 = Saturday
    wday: u32,
    /// 0-based day of year
    yday: u32,
    /// Seconds east of UTC (local time offset at this instant).
    gmtoff: i64,
    zone: String,
    epoch: i64,
    nsec: u32,
}

/// Split a `SystemTime` into signed epoch seconds and nanoseconds.
fn epoch_parts(t: SystemTime) -> (i64, u32) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            if d.subsec_nanos() == 0 {
                (-(d.as_secs() as i64), 0)
            } else {
                (-(d.as_secs() as i64) - 1, 1_000_000_000 - d.subsec_nanos())
            }
        }
    }
}

fn from_epoch_parts(secs: i64, nsec: u32) -> SystemTime {
    if secs >= 0 {
        UNIX_EPOCH + std::time::Duration::new(secs as u64, nsec)
    } else if nsec == 0 {
        UNIX_EPOCH - std::time::Duration::from_secs((-secs) as u64)
    } else {
        UNIX_EPOCH - std::time::Duration::new((-secs - 1) as u64, 1_000_000_000 - nsec)
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 {
        month as i64 - 3
    } else {
        month as i64 + 9
    };
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Inverse of `days_from_civil`: (year, month 1-12, day 1-31).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// UTC civil fields with zero offset; used as a fallback and for tests.
fn utc_parts(secs: i64, nsec: u32) -> TmParts {
    let days = secs.div_euclid(86400);
    let sod = secs.rem_euclid(86400);
    let (year, month, day) = civil_from_days(days);
    TmParts {
        year,
        month,
        day,
        hour: (sod / 3600) as u32,
        minute: ((sod % 3600) / 60) as u32,
        second: (sod % 60) as u32,
        wday: (days + 4).rem_euclid(7) as u32,
        yday: day_of_year(year, month, day) - 1,
        gmtoff: 0,
        zone: "UTC".to_string(),
        epoch: secs,
        nsec,
    }
}

#[cfg(unix)]
#[repr(C)]
struct CTm {
    tm_sec: std::os::raw::c_int,
    tm_min: std::os::raw::c_int,
    tm_hour: std::os::raw::c_int,
    tm_mday: std::os::raw::c_int,
    tm_mon: std::os::raw::c_int,
    tm_year: std::os::raw::c_int,
    tm_wday: std::os::raw::c_int,
    tm_yday: std::os::raw::c_int,
    tm_isdst: std::os::raw::c_int,
    tm_gmtoff: std::os::raw::c_long,
    tm_zone: *const std::os::raw::c_char,
}

#[cfg(unix)]
extern "C" {
    fn localtime_r(time: *const i64, result: *mut CTm) -> *mut CTm;
}

#[cfg(unix)]
fn local_offset_at(secs: i64) -> i64 {
    unsafe {
        let mut tm: CTm = std::mem::zeroed();
        if localtime_r(&secs, &mut tm).is_null() {
            0
        } else {
            tm.tm_gmtoff as i64
        }
    }
}

#[cfg(windows)]
#[repr(C)]
struct WinFileTime {
    low: u32,
    high: u32,
}

#[cfg(windows)]
#[repr(C)]
struct WinSystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[cfg(windows)]
extern "system" {
    fn FileTimeToSystemTime(ft: *const WinFileTime, st: *mut WinSystemTime) -> i32;
    fn SystemTimeToFileTime(st: *const WinSystemTime, ft: *mut WinFileTime) -> i32;
    fn SystemTimeToTzSpecificLocalTime(
        tz: *const std::ffi::c_void,
        utc: *const WinSystemTime,
        local: *mut WinSystemTime,
    ) -> i32;
}

#[cfg(windows)]
fn win_filetime_to_i64(ft: &WinFileTime) -> i64 {
    (((ft.high as u64) << 32) | ft.low as u64) as i64
}

#[cfg(windows)]
fn win_local_parts(secs: i64) -> Option<TmParts> {
    // FILETIME counts 100-ns intervals since 1601-01-01 UTC.
    let ticks = secs.checked_add(11_644_473_600)?.checked_mul(10_000_000)?;
    if ticks < 0 || ticks / 10_000_000 > i64::MAX / 10 {
        return None;
    }
    let ft = WinFileTime {
        low: ticks as u32,
        high: (ticks >> 32) as u32,
    };
    unsafe {
        let mut utc = std::mem::zeroed::<WinSystemTime>();
        if FileTimeToSystemTime(&ft, &mut utc) == 0 {
            return None;
        }
        let mut local = std::mem::zeroed::<WinSystemTime>();
        if SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0 {
            return None;
        }
        let mut lft = std::mem::zeroed::<WinFileTime>();
        if SystemTimeToFileTime(&local, &mut lft) == 0 {
            return None;
        }
        let lsecs = win_filetime_to_i64(&lft) / 10_000_000 - 11_644_473_600;
        let year = local.year as i64;
        let month = local.month as u32;
        let day = local.day as u32;
        let gmtoff = lsecs - secs;
        Some(TmParts {
            year,
            month,
            day,
            hour: local.hour as u32,
            minute: local.minute as u32,
            second: local.second as u32,
            wday: local.day_of_week as u32,
            yday: day_of_year(year, month, day) - 1,
            gmtoff,
            zone: format_offset_short(gmtoff),
            epoch: secs,
            nsec: 0,
        })
    }
}

#[cfg(windows)]
fn local_offset_at(secs: i64) -> i64 {
    win_local_parts(secs).map(|p| p.gmtoff).unwrap_or(0)
}

#[cfg(not(any(unix, windows)))]
fn local_offset_at(_secs: i64) -> i64 {
    0
}

/// Break a `SystemTime` into local-time civil fields (timezone-aware).
fn local_time_parts(t: SystemTime) -> TmParts {
    let (secs, nsec) = epoch_parts(t);
    #[cfg(unix)]
    unsafe {
        let mut tm: CTm = std::mem::zeroed();
        if !localtime_r(&secs, &mut tm).is_null() {
            let zone = if tm.tm_zone.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(tm.tm_zone)
                    .to_string_lossy()
                    .into_owned()
            };
            return TmParts {
                year: tm.tm_year as i64 + 1900,
                month: (tm.tm_mon + 1) as u32,
                day: tm.tm_mday as u32,
                hour: tm.tm_hour as u32,
                minute: tm.tm_min as u32,
                second: tm.tm_sec as u32,
                wday: tm.tm_wday as u32,
                yday: tm.tm_yday as u32,
                gmtoff: tm.tm_gmtoff as i64,
                zone,
                epoch: secs,
                nsec,
            };
        }
    }
    #[cfg(windows)]
    {
        if let Some(mut p) = win_local_parts(secs) {
            p.nsec = nsec;
            return p;
        }
    }
    utc_parts(secs, nsec)
}

/// Convert local wall-clock fields to Unix seconds. Returns `None` for a
/// wall-clock time that does not exist in the local timezone (the DST
/// spring-forward gap), matching GNU parse_datetime's mktime check.
fn local_to_epoch(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<i64> {
    let naive = days_from_civil(year, month, day) * 86400
        + hour as i64 * 3600
        + minute as i64 * 60
        + second as i64;
    let off = local_offset_at(naive);
    let guess = naive - off;
    let off2 = local_offset_at(guess);
    for cand in [guess, naive - off2] {
        let p = local_time_parts(from_epoch_parts(cand, 0));
        if p.year == year
            && p.month == month
            && p.day == day
            && p.hour == hour
            && p.minute == minute
            && p.second == second
        {
            return Some(cand);
        }
    }
    None
}

/// Lenient local-time conversion used for internal day starts where GNU
/// does not reject gap times (normalizes forward like mktime).
fn local_to_epoch_lenient(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> i64 {
    if let Some(t) = local_to_epoch(year, month, day, hour, minute, second) {
        return t;
    }
    let naive = days_from_civil(year, month, day) * 86400
        + hour as i64 * 3600
        + minute as i64 * 60
        + second as i64;
    let off = local_offset_at(naive);
    let guess = naive - off;
    let off2 = local_offset_at(guess);
    if off2 == off {
        guess
    } else {
        naive - off2
    }
}

fn start_of_local_day(t: SystemTime) -> SystemTime {
    let p = local_time_parts(t);
    from_epoch_parts(local_to_epoch_lenient(p.year, p.month, p.day, 0, 0, 0), 0)
}

/// Format a UTC offset as `+HHMM` / `-HHMM`.
fn format_offset_compact(gmtoff: i64) -> String {
    let sign = if gmtoff < 0 { '-' } else { '+' };
    let abs = gmtoff.abs();
    let h = abs / 3600;
    let m = (abs % 3600) / 60;
    format!("{sign}{h:02}{m:02}")
}

/// Format a UTC offset as `+HH` when whole hours, else `+HH:MM`.
#[cfg(windows)]
fn format_offset_short(gmtoff: i64) -> String {
    let sign = if gmtoff < 0 { '-' } else { '+' };
    let abs = gmtoff.abs();
    let h = abs / 3600;
    let m = (abs % 3600) / 60;
    if m == 0 {
        format!("{sign}{h:02}")
    } else {
        format!("{sign}{h:02}:{m:02}")
    }
}

/// ISO-8601 week-based year and week number for a date.
fn iso_week_parts(year: i64, month: u32, day: u32, wday: u32) -> (i64, u32) {
    let daynum = days_from_civil(year, month, day);
    // 0 = Monday .. 6 = Sunday; the week's Thursday decides the ISO year.
    let monday_idx = ((wday + 6) % 7) as i64;
    let thursday = daynum + (3 - monday_idx);
    let (iso_year, _, _) = civil_from_days(thursday);
    let jan1 = days_from_civil(iso_year, 1, 1);
    let week = ((thursday - jan1) / 7 + 1) as u32;
    (iso_year, week)
}

/// Parse `@EPOCH[.fraction]` seconds since the Unix epoch.
fn parse_epoch_number(s: &str) -> Option<SystemTime> {
    let (neg, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((a, b)) => (a, b),
        None => (rest, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let secs: i64 = if int_part.is_empty() {
        0
    } else {
        int_part.parse().ok()?
    };
    let mut nanos: u32 = 0;
    let mut scale: u32 = 100_000_000;
    for b in frac_part.bytes().take(9) {
        nanos += (b - b'0') as u32 * scale;
        scale /= 10;
    }
    Some(if neg {
        from_epoch_parts(-secs, 0) - std::time::Duration::from_nanos(nanos as u64)
    } else {
        from_epoch_parts(secs, nanos)
    })
}

struct DateCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> DateCursor<'a> {
    fn new(s: &'a str) -> Self {
        DateCursor {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }
    fn at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }
    fn eat(&mut self, c: u8) -> bool {
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn digits(&mut self, min: usize, max: usize) -> Option<i64> {
        let start = self.pos;
        while self.pos < self.bytes.len()
            && self.pos - start < max
            && self.bytes[self.pos].is_ascii_digit()
        {
            self.pos += 1;
        }
        if self.pos - start < min {
            return None;
        }
        std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()?
            .parse()
            .ok()
    }
    fn year_digits(&mut self, min: usize, max: usize) -> Option<i64> {
        let start = self.pos;
        while self.pos < self.bytes.len()
            && self.pos - start < max
            && self.bytes[self.pos].is_ascii_digit()
        {
            self.pos += 1;
        }
        let len = self.pos - start;
        if len < min {
            self.pos = start;
            return None;
        }
        let value: i64 = std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()?
            .parse()
            .ok()?;
        // GNU parse_datetime applies the POSIX 1969/2068 pivot only to
        // exactly two-digit years; one-, three- and four-digit years are
        // literal.
        Some(if len == 2 {
            if value >= 69 {
                1900 + value
            } else {
                2000 + value
            }
        } else {
            value
        })
    }
    fn skip_spaces(&mut self) {
        while matches!(self.peek(), Some(b' ') | Some(b'\t')) {
            self.pos += 1;
        }
    }
    fn alpha_word(&mut self) -> Option<String> {
        let start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_alphabetic() {
            self.pos += 1;
        }
        if self.pos == start {
            return None;
        }
        Some(
            std::str::from_utf8(&self.bytes[start..self.pos])
                .ok()?
                .to_ascii_lowercase(),
        )
    }
}

fn month_from_name(name: &str) -> Option<u32> {
    Some(match name {
        "jan" | "january" => 1,
        "feb" | "february" => 2,
        "mar" | "march" => 3,
        "apr" | "april" => 4,
        "may" => 5,
        "jun" | "june" => 6,
        "jul" | "july" => 7,
        "aug" | "august" => 8,
        "sep" | "sept" | "september" => 9,
        "oct" | "october" => 10,
        "nov" | "november" => 11,
        "dec" | "december" => 12,
        _ => return None,
    })
}

fn weekday_from_name(name: &str) -> Option<u32> {
    Some(match name {
        "sun" | "sunday" => 0,
        "mon" | "monday" => 1,
        "tue" | "tues" | "tuesday" => 2,
        "wed" | "weds" | "wednesday" => 3,
        "thu" | "thur" | "thurs" | "thursday" => 4,
        "fri" | "friday" => 5,
        "sat" | "saturday" => 6,
        _ => return None,
    })
}

fn tz_abbrev_offset(word: &str) -> Option<i64> {
    let up = word.to_ascii_uppercase();
    Some(match up.as_str() {
        "Z" | "UT" | "UTC" | "GMT" | "WET" => 0,
        "WEST" | "BST" | "CET" | "MET" | "WAT" => 3600,
        "CEST" | "MEST" | "EET" | "CAT" | "SAST" => 2 * 3600,
        "EEST" | "MSK" | "EAT" => 3 * 3600,
        "MSD" => 4 * 3600,
        "IST" => 5 * 3600 + 30 * 60,
        "SGT" => 8 * 3600,
        "JST" | "KST" => 9 * 3600,
        "GST" => 10 * 3600,
        "NZST" => 12 * 3600,
        "NZDT" => 13 * 3600,
        "BRST" => -2 * 3600,
        "NDT" => -(2 * 3600 + 30 * 60),
        "ADT" | "ART" | "BRT" => -3 * 3600,
        "NST" => -(3 * 3600 + 30 * 60),
        "AST" | "EDT" => -4 * 3600,
        "EST" | "CDT" => -5 * 3600,
        "CST" | "MDT" => -6 * 3600,
        "MST" | "PDT" => -7 * 3600,
        "PST" | "AKDT" => -8 * 3600,
        "AKST" => -9 * 3600,
        "HST" => -10 * 3600,
        "SST" => -12 * 3600,
        _ => return None,
    })
}

fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn valid_date(year: i64, month: u32, day: u32) -> bool {
    (1..=12).contains(&month) && day >= 1 && day <= days_in_month(year, month)
}

/// Parse `HH[:MM[:SS[.fraction]]] [am|pm]` (or `HH am|pm`).
fn parse_clock(c: &mut DateCursor) -> Option<(u32, u32, u32, u32)> {
    let hour_raw = c.digits(1, 2)?;
    let mut minute = 0i64;
    let mut second = 0i64;
    let mut nanos = 0u32;
    let mut has_colon = false;
    if c.eat(b':') {
        has_colon = true;
        minute = c.digits(2, 2)?;
        if c.eat(b':') {
            second = c.digits(1, 2)?;
            if c.eat(b'.') {
                let start = c.pos;
                while c.pos < c.bytes.len() && c.bytes[c.pos].is_ascii_digit() {
                    c.pos += 1;
                }
                if c.pos == start {
                    return None;
                }
                let frac = std::str::from_utf8(&c.bytes[start..c.pos]).ok()?;
                let mut scale: u32 = 100_000_000;
                for b in frac.bytes().take(9) {
                    nanos += (b - b'0') as u32 * scale;
                    scale /= 10;
                }
            }
        }
    }
    c.skip_spaces();
    let mut ampm: Option<bool> = None; // Some(true) = PM, Some(false) = AM
    if let (Some(a), Some(b)) = (c.at(0), c.at(1)) {
        let a = a.to_ascii_lowercase();
        let b = b.to_ascii_lowercase();
        if (a == b'a' && b == b'm') || (a == b'p' && b == b'm') {
            let next = c.at(2);
            if !next.is_some_and(|x| x.is_ascii_alphanumeric()) {
                c.pos += 2;
                ampm = Some(a == b'p');
            }
        }
    }
    let hour = if let Some(is_pm) = ampm {
        if !(1..=12).contains(&hour_raw) {
            return None;
        }
        let mut h = hour_raw as u32;
        if is_pm {
            if h != 12 {
                h += 12;
            }
        } else if h == 12 {
            h = 0;
        }
        h
    } else {
        if !has_colon {
            return None;
        }
        if hour_raw > 23 {
            return None;
        }
        hour_raw as u32
    };
    if minute > 59 || second > 60 {
        return None;
    }
    Some((hour, minute as u32, second as u32, nanos))
}

/// Parse an optional timezone suffix (`Z`, `UTC`, `CST`, `+08:00`, `-0500`, ...).
fn parse_tz_opt(c: &mut DateCursor) -> Option<i64> {
    c.skip_spaces();
    let save = c.pos;
    match c.peek() {
        Some(b'+') | Some(b'-') => {
            let sign = if c.peek() == Some(b'-') { -1i64 } else { 1i64 };
            c.pos += 1;
            let oh = match c.digits(1, 2) {
                Some(v) => v,
                None => {
                    c.pos = save;
                    return None;
                }
            };
            let mut om = 0i64;
            if c.eat(b':') || c.peek().is_some_and(|b| b.is_ascii_digit()) {
                om = match c.digits(2, 2) {
                    Some(v) => v,
                    None => {
                        c.pos = save;
                        return None;
                    }
                };
            }
            if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
                c.pos = save;
                return None;
            }
            Some(sign * (oh * 3600 + om * 60))
        }
        Some(b) if b.is_ascii_alphabetic() => {
            let word = match c.alpha_word() {
                Some(w) => w,
                None => {
                    c.pos = save;
                    return None;
                }
            };
            match tz_abbrev_offset(&word) {
                Some(off) => Some(off),
                None => {
                    c.pos = save;
                    None
                }
            }
        }
        _ => None,
    }
}

/// Recognize the `noon` / `midnight` time-of-day keywords.
fn clock_keyword(c: &mut DateCursor) -> Option<(u32, u32, u32, u32)> {
    let save = c.pos;
    let word = c.alpha_word()?;
    let clock = match word.as_str() {
        "noon" => (12, 0, 0, 0),
        "midnight" => (0, 0, 0, 0),
        _ => {
            c.pos = save;
            return None;
        }
    };
    Some(clock)
}

/// Parse an optional clock at the cursor: `HH[:MM[:SS[.frac]]] [am|pm]`, a
/// bare ISO-8601 hour/minute (`20`, `0304`) as GNU parse_datetime reads it
/// after a date, or the `noon` / `midnight` keywords. The cursor is left in
/// place when no clock is recognized.
fn parse_time_opt(c: &mut DateCursor) -> Option<(u32, u32, u32, u32)> {
    let save = c.pos;
    let mut run = 0usize;
    while c.at(run).is_some_and(|b| b.is_ascii_digit()) {
        run += 1;
    }
    if run > 0 {
        let next = c.at(run);
        if next == Some(b':') || matches!(next, Some(b'a' | b'A' | b'p' | b'P')) {
            return parse_clock(c);
        }
        if run <= 2 {
            let hour = c.digits(1, 2)?;
            if hour > 23 {
                c.pos = save;
                return None;
            }
            return Some((hour as u32, 0, 0, 0));
        }
        if run <= 4 {
            let v = c.digits(3, 4)?;
            let (hour, minute) = (v / 100, v % 100);
            if hour > 23 || minute > 59 {
                c.pos = save;
                return None;
            }
            return Some((hour as u32, minute as u32, 0, 0));
        }
        c.pos = save;
        return None;
    }
    clock_keyword(c)
}

/// Assemble a calendar date and time with an optional timezone suffix.
fn finish_date_with_clock(
    c: &mut DateCursor,
    year: i64,
    month: u32,
    day: u32,
    clock: (u32, u32, u32, u32),
) -> Option<SystemTime> {
    let (hour, minute, second, nanos) = clock;
    if !valid_date(year, month, day) {
        return None;
    }
    // GNU parse_datetime accepts a named timezone after a bare date but only
    // allows numeric offsets when a time was given. Accepting date-only
    // numeric offsets (`2020-01-02 +0800`) is a documented extension.
    let offset = parse_tz_opt(c);
    c.skip_spaces();
    if c.pos != c.bytes.len() {
        return None;
    }
    let epoch = match offset {
        Some(off) => {
            days_from_civil(year, month, day) * 86400
                + hour as i64 * 3600
                + minute as i64 * 60
                + second as i64
                - off
        }
        None => local_to_epoch(year, month, day, hour, minute, second)?,
    };
    Some(from_epoch_parts(epoch, nanos))
}

/// Complete a parsed calendar date with an optional time and timezone.
fn finish_date_time(c: &mut DateCursor, year: i64, month: u32, day: u32) -> Option<SystemTime> {
    if !valid_date(year, month, day) {
        return None;
    }
    let had_t = matches!(c.peek(), Some(b'T') | Some(b't'));
    if had_t {
        c.pos += 1;
    }
    c.skip_spaces();
    if had_t && !c.peek().is_some_and(|b| b.is_ascii_digit()) {
        return None;
    }
    let clock_save = c.pos;
    let (hour, minute, second, nanos) = match parse_time_opt(c) {
        Some(clock) => {
            c.skip_spaces();
            clock
        }
        None => {
            c.pos = clock_save;
            (0, 0, 0, 0)
        }
    };
    finish_date_with_clock(c, year, month, day, (hour, minute, second, nanos))
}

fn current_local_year() -> i64 {
    local_time_parts(SystemTime::now()).year
}

/// Parse month-leading dates: `Jan 2 2020`, `Jan 2, 2020`, `Jan 2 202`
/// (three or more digits are a literal year), `Jan 2, 20` (comma form takes
/// a two-digit year with the POSIX 69/68 pivot), `Jan 2` (current year), and
/// GNU's bare-number reading `Jan 2 20` (one or two digits are a time of day,
/// so this is Jan 2 of the current year at 20:00). A year may also follow the
/// time (`Jan 2 20 2020`, `Jan 2 20:30 2020`).
fn parse_month_leading_date(c: &mut DateCursor) -> Option<SystemTime> {
    let save = c.pos;
    let word = c.alpha_word()?;
    let month = match month_from_name(&word) {
        Some(m) => m,
        None => {
            c.pos = save;
            return None;
        }
    };
    let before = c.pos;
    c.skip_spaces();
    if c.pos == before {
        c.pos = save;
        return None;
    }
    let day = match c.digits(1, 2) {
        Some(d) => d as u32,
        None => {
            c.pos = save;
            return None;
        }
    };
    c.skip_spaces();
    let had_comma = c.eat(b',');
    if had_comma {
        c.skip_spaces();
        let year = match c.year_digits(1, 4) {
            Some(y) => y,
            None => {
                c.pos = save;
                return None;
            }
        };
        return finish_date_time(c, year, month, day);
    }
    if !c.peek().is_some_and(|b| b.is_ascii_digit()) {
        return finish_date_time(c, current_local_year(), month, day);
    }
    let mut run = 0usize;
    while c.at(run).is_some_and(|b| b.is_ascii_digit()) {
        run += 1;
    }
    if run >= 3 {
        if run > 4 {
            c.pos = save;
            return None;
        }
        let year = match c.digits(3, 4) {
            Some(y) => y,
            None => {
                c.pos = save;
                return None;
            }
        };
        return finish_date_time(c, year, month, day);
    }
    // One or two digits: GNU parse_datetime reads a bare hour (or a clock
    // when followed by `:`/am/pm) and defaults the year to the current one.
    let (hour, minute, second, nanos) =
        if c.at(run) == Some(b':') || matches!(c.at(run), Some(b'a' | b'A' | b'p' | b'P')) {
            match parse_clock(c) {
                Some(clock) => clock,
                None => {
                    c.pos = save;
                    return None;
                }
            }
        } else {
            let hour = match c.digits(1, 2) {
                Some(h) => h,
                None => {
                    c.pos = save;
                    return None;
                }
            };
            if hour > 23 {
                c.pos = save;
                return None;
            }
            (hour as u32, 0, 0, 0)
        };
    let mut year = current_local_year();
    let before_next = c.pos;
    c.skip_spaces();
    if c.peek().is_some_and(|b| b.is_ascii_digit()) {
        let mut run2 = 0usize;
        while c.at(run2).is_some_and(|b| b.is_ascii_digit()) {
            run2 += 1;
        }
        if c.at(run2) == Some(b':') || run2 > 4 {
            c.pos = save;
            return None;
        }
        year = match c.year_digits(1, 4) {
            Some(y) => y,
            None => {
                c.pos = save;
                return None;
            }
        };
    } else {
        c.pos = before_next;
    }
    finish_date_with_clock(c, year, month, day, (hour, minute, second, nanos))
}

fn try_parse_day_month(c: &mut DateCursor) -> Option<(i64, u32, u32)> {
    let save = c.pos;
    let day = c.digits(1, 2)?;
    if !matches!(c.peek(), Some(b'-') | Some(b' ') | Some(b'/')) {
        c.pos = save;
        return None;
    }
    c.pos += 1;
    c.skip_spaces();
    let word = match c.alpha_word() {
        Some(w) => w,
        None => {
            c.pos = save;
            return None;
        }
    };
    let month = match month_from_name(&word) {
        Some(m) => m,
        None => {
            c.pos = save;
            return None;
        }
    };
    let before_sep = c.pos;
    c.skip_spaces();
    let comma = c.eat(b',');
    if comma {
        c.skip_spaces();
    } else if c.pos == before_sep && !(c.eat(b'-') || c.eat(b'/')) {
        c.pos = save;
        return None;
    }
    let year = match c.year_digits(1, 4) {
        Some(y) => y,
        None => {
            c.pos = save;
            return None;
        }
    };
    Some((year, month, day as u32))
}

/// Parse an absolute date/time:
/// `YYYY-MM-DD`, `YYYY/MM/DD`, `MM/DD/YYYY`, `YYYYMMDD`, month-name forms
/// (`Jan 2 2020`, `2 Jan 2020`, `January 2, 2020`, `02-Jan-2020`, plus GNU's
/// month-leading two-digit-number forms such as `Jan 2 20` and `Jan 2, 20`),
/// and time-only `HH:MM[:SS[.frac]]` / `H[:MM]am|pm` (today), each with
/// optional time, `noon`/`midnight`, and timezone names/offsets.
fn parse_absolute_date(s: &str) -> Option<SystemTime> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut c = DateCursor::new(trimmed);
    if let Some(t) = parse_month_leading_date(&mut c) {
        return Some(t);
    }
    c = DateCursor::new(trimmed);
    if let Some((year, month, day)) = try_parse_day_month(&mut c) {
        return finish_date_time(&mut c, year, month, day);
    }
    if !trimmed.as_bytes()[0].is_ascii_digit() {
        return None;
    }
    c = DateCursor::new(trimmed);
    let mut run = 0usize;
    while run < c.bytes.len() && c.bytes[run].is_ascii_digit() {
        run += 1;
    }
    if run == 8 && c.bytes.get(8).is_none_or(|b| !b.is_ascii_digit()) {
        let text = std::str::from_utf8(&c.bytes[..8]).ok()?;
        let year: i64 = text[0..4].parse().ok()?;
        let month: u32 = text[4..6].parse().ok()?;
        let day: u32 = text[6..8].parse().ok()?;
        c.pos = 8;
        return finish_date_time(&mut c, year, month, day);
    }
    let year_first = (1..=4).contains(&run)
        && (matches!(c.bytes.get(run), Some(b'-'))
            || (run == 4 && matches!(c.bytes.get(run), Some(b'/'))));
    if year_first {
        let year = if run == 2 {
            let y: i64 = std::str::from_utf8(&c.bytes[..2]).ok()?.parse().ok()?;
            if y >= 69 {
                1900 + y
            } else {
                2000 + y
            }
        } else {
            std::str::from_utf8(&c.bytes[..run]).ok()?.parse().ok()?
        };
        c.pos = run + 1;
        let month = c.digits(1, 2)? as u32;
        if !matches!(c.peek(), Some(b'-') | Some(b'/')) {
            return None;
        }
        c.pos += 1;
        let day = c.digits(1, 2)? as u32;
        return finish_date_time(&mut c, year, month, day);
    }
    if (1..=2).contains(&run) {
        match c.bytes.get(run).copied() {
            Some(b'/') => {
                let month = c.digits(1, 2)? as u32;
                c.pos += 1;
                let day = c.digits(1, 2)? as u32;
                if !c.eat(b'/') {
                    return None;
                }
                let year = c.year_digits(1, 4)?;
                return finish_date_time(&mut c, year, month, day);
            }
            Some(b':') => {
                let (h, mi, se, ns) = parse_clock(&mut c)?;
                c.skip_spaces();
                let offset = parse_tz_opt(&mut c);
                c.skip_spaces();
                if c.pos != c.bytes.len() {
                    return None;
                }
                let now = SystemTime::now();
                let today = local_time_parts(now);
                let epoch = match offset {
                    Some(off) => {
                        days_from_civil(today.year, today.month, today.day) * 86400
                            + h as i64 * 3600
                            + mi as i64 * 60
                            + se as i64
                            - off
                    }
                    None => local_to_epoch(today.year, today.month, today.day, h, mi, se)?,
                };
                return Some(from_epoch_parts(epoch, ns));
            }
            Some(b) if b.is_ascii_alphabetic() => {
                let (h, mi, se, ns) = parse_clock(&mut c)?;
                c.skip_spaces();
                let offset = parse_tz_opt(&mut c);
                c.skip_spaces();
                if c.pos != c.bytes.len() {
                    return None;
                }
                let now = SystemTime::now();
                let today = local_time_parts(now);
                let epoch = match offset {
                    Some(off) => {
                        days_from_civil(today.year, today.month, today.day) * 86400
                            + h as i64 * 3600
                            + mi as i64 * 60
                            + se as i64
                            - off
                    }
                    None => local_to_epoch(today.year, today.month, today.day, h, mi, se)?,
                };
                return Some(from_epoch_parts(epoch, ns));
            }
            _ => {}
        }
    }
    None
}

fn add_seconds(t: SystemTime, secs: i64) -> Option<SystemTime> {
    if secs >= 0 {
        t.checked_add(std::time::Duration::from_secs(secs as u64))
    } else {
        t.checked_sub(std::time::Duration::from_secs((-secs) as u64))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelUnit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Fortnight,
    Month,
    Year,
}

fn parse_time_unit(unit: &str) -> Option<RelUnit> {
    Some(match unit.trim_end_matches('s') {
        "second" | "sec" => RelUnit::Second,
        "minute" | "min" => RelUnit::Minute,
        "hour" => RelUnit::Hour,
        "day" => RelUnit::Day,
        "week" => RelUnit::Week,
        "fortnight" => RelUnit::Fortnight,
        "month" => RelUnit::Month,
        "year" => RelUnit::Year,
        _ => return None,
    })
}

/// Parse one or more `[+|-]N unit` terms, with an optional trailing `ago`.
fn parse_relative_terms(c: &mut DateCursor) -> Option<Vec<(i64, RelUnit)>> {
    let mut terms = Vec::new();
    loop {
        let save = c.pos;
        c.skip_spaces();
        let sign = match c.peek() {
            Some(b'+') => {
                c.pos += 1;
                Some(1i64)
            }
            Some(b'-') => {
                c.pos += 1;
                Some(-1i64)
            }
            _ => None,
        };
        c.skip_spaces();
        let num = match c.digits(1, 18) {
            Some(n) => n,
            None => {
                c.pos = save;
                break;
            }
        };
        c.skip_spaces();
        let unit = match c.alpha_word() {
            Some(w) => w,
            None => {
                c.pos = save;
                break;
            }
        };
        let unit = match parse_time_unit(&unit) {
            Some(v) => v,
            None => {
                c.pos = save;
                break;
            }
        };
        terms.push((sign.unwrap_or(1) * num, unit));
        let save2 = c.pos;
        c.skip_spaces();
        if let Some(w) = c.alpha_word() {
            if w == "ago" {
                // GNU parse_datetime attaches `ago` to the immediately
                // preceding relative item only.
                if let Some(last) = terms.last_mut() {
                    last.0 = -last.0;
                }
                break;
            }
            c.pos = save2;
        } else {
            c.pos = save2;
        }
    }
    if terms.is_empty() {
        return None;
    }
    Some(terms)
}

/// Shift a local wall-clock time by calendar months. The day-of-month is
/// kept and overflow normalizes into the following month (GNU parse_datetime
/// turns 2020-01-31 + 1 month into 2020-03-02), while the local clock fields
/// survive DST transitions unchanged.
fn shift_local_months(base: SystemTime, months: i64) -> Option<SystemTime> {
    let p = local_time_parts(base);
    let month_index = p
        .year
        .checked_mul(12)?
        .checked_add(p.month as i64 - 1)?
        .checked_add(months)?;
    let year = month_index.div_euclid(12);
    if !(-1_000_000..=1_000_000).contains(&year) {
        return None;
    }
    let month = (month_index.rem_euclid(12) + 1) as u32;
    let day_num = days_from_civil(year, month, 1).checked_add(p.day as i64 - 1)?;
    let (year, month, day) = civil_from_days(day_num);
    let epoch = local_to_epoch(year, month, day, p.hour, p.minute, p.second)?;
    Some(from_epoch_parts(epoch, p.nsec))
}

/// Shift a local wall-clock time by calendar days, preserving the local
/// hour/minute/second across DST transitions.
fn shift_local_days(base: SystemTime, days: i64) -> Option<SystemTime> {
    let p = local_time_parts(base);
    let day_num = days_from_civil(p.year, p.month, p.day).checked_add(days)?;
    let (year, month, day) = civil_from_days(day_num);
    let epoch = local_to_epoch(year, month, day, p.hour, p.minute, p.second)?;
    Some(from_epoch_parts(epoch, p.nsec))
}

/// Apply relative terms with GNU's grouping: years/months first, then
/// calendar days/weeks/fortnights, then elapsed hours/minutes/seconds.
fn apply_terms(base: SystemTime, terms: &[(i64, RelUnit)]) -> Option<SystemTime> {
    let mut months = 0i64;
    let mut days = 0i64;
    let mut seconds = 0i64;
    for &(n, unit) in terms {
        match unit {
            RelUnit::Year => months = months.checked_add(n.checked_mul(12)?)?,
            RelUnit::Month => months = months.checked_add(n)?,
            RelUnit::Fortnight => days = days.checked_add(n.checked_mul(14)?)?,
            RelUnit::Week => days = days.checked_add(n.checked_mul(7)?)?,
            RelUnit::Day => days = days.checked_add(n)?,
            RelUnit::Hour => seconds = seconds.checked_add(n.checked_mul(3600)?)?,
            RelUnit::Minute => seconds = seconds.checked_add(n.checked_mul(60)?)?,
            RelUnit::Second => seconds = seconds.checked_add(n)?,
        }
    }
    let mut base = base;
    if months != 0 {
        base = shift_local_months(base, months)?;
    }
    if days != 0 {
        base = shift_local_days(base, days)?;
    }
    if seconds != 0 {
        base = add_seconds(base, seconds)?;
    }
    Some(base)
}

fn date_with_clock(
    base: SystemTime,
    hour: u32,
    minute: u32,
    second: u32,
    nanos: u32,
    offset: Option<i64>,
) -> Option<SystemTime> {
    let p = local_time_parts(base);
    let epoch = match offset {
        Some(off) => {
            days_from_civil(p.year, p.month, p.day) * 86400
                + hour as i64 * 3600
                + minute as i64 * 60
                + second as i64
                - off
        }
        None => local_to_epoch(p.year, p.month, p.day, hour, minute, second)?,
    };
    Some(from_epoch_parts(epoch, nanos))
}

fn clock_then_end(c: &mut DateCursor, base: SystemTime) -> Option<SystemTime> {
    let (h, mi, se, ns) = parse_time_opt(c)?;
    c.skip_spaces();
    let offset = parse_tz_opt(c);
    c.skip_spaces();
    if c.pos != c.bytes.len() {
        return None;
    }
    date_with_clock(base, h, mi, se, ns, offset)
}

fn weekday_base(wd: u32, mode: i8) -> SystemTime {
    let now = SystemTime::now();
    let today = local_time_parts(now);
    let today_wd = today.wday;
    let delta: i64 = if mode > 0 {
        let mut d = ((wd + 7 - today_wd) % 7) as i64;
        if d == 0 {
            d = 7;
        }
        d
    } else if mode < 0 {
        let mut d = ((today_wd + 7 - wd) % 7) as i64;
        if d == 0 {
            d = 7;
        }
        -d
    } else {
        ((wd + 7 - today_wd) % 7) as i64
    };
    let days = days_from_civil(today.year, today.month, today.day) + delta;
    let (year, month, day) = civil_from_days(days);
    from_epoch_parts(local_to_epoch_lenient(year, month, day, 0, 0, 0), 0)
}

/// Parse GNU-style relative time expressions: `now`/`today`/`yesterday`/
/// `tomorrow` with optional time or shifts, `N units [ago]`, `next`/`last`
/// <unit|weekday>, and weekday names. The `noon` / `midnight` keywords are
/// accepted wherever a clock may follow a base (`tomorrow noon`,
/// `2020-01-02 midnight`) and also stand alone as today 12:00 / 00:00.
fn parse_relative_datetime(s: &str) -> Option<SystemTime> {
    let mut c = DateCursor::new(s);
    let first = c.alpha_word();
    if let Some(word) = first {
        match word.as_str() {
            "now" | "today" | "yesterday" | "tomorrow" => {
                let now = SystemTime::now();
                let base = match word.as_str() {
                    "now" | "today" => now,
                    "yesterday" => add_seconds(now, -86_400)?,
                    _ => add_seconds(now, 86_400)?,
                };
                c.skip_spaces();
                if c.pos == c.bytes.len() {
                    return Some(base);
                }
                if matches!(c.peek(), Some(b'+') | Some(b'-')) {
                    let terms = parse_relative_terms(&mut c)?;
                    let shifted = apply_terms(base, &terms)?;
                    c.skip_spaces();
                    if c.pos == c.bytes.len() {
                        return Some(shifted);
                    }
                    return clock_then_end(&mut c, shifted);
                }
                return clock_then_end(&mut c, base);
            }
            "noon" | "midnight" => {
                let hour = if word == "noon" { 12 } else { 0 };
                let now = SystemTime::now();
                c.skip_spaces();
                if c.pos == c.bytes.len() {
                    return date_with_clock(now, hour, 0, 0, 0, None);
                }
                let tz_save = c.pos;
                if let Some(off) = parse_tz_opt(&mut c) {
                    c.skip_spaces();
                    if c.pos == c.bytes.len() {
                        return date_with_clock(now, hour, 0, 0, 0, Some(off));
                    }
                    return None;
                }
                c.pos = tz_save;
                if matches!(c.peek(), Some(b'+') | Some(b'-')) {
                    let base = date_with_clock(now, hour, 0, 0, 0, None)?;
                    let terms = parse_relative_terms(&mut c)?;
                    let shifted = apply_terms(base, &terms)?;
                    c.skip_spaces();
                    if c.pos == c.bytes.len() {
                        return Some(shifted);
                    }
                    return clock_then_end(&mut c, shifted);
                }
                return None;
            }
            "next" | "last" => {
                let mode = if word == "next" { 1i8 } else { -1i8 };
                c.skip_spaces();
                let second = c.alpha_word()?;
                let base = if let Some(wd) = weekday_from_name(&second) {
                    weekday_base(wd, mode)
                } else {
                    let unit = parse_time_unit(&second)?;
                    apply_terms(SystemTime::now(), &[(mode as i64, unit)])?
                };
                c.skip_spaces();
                if c.pos == c.bytes.len() {
                    return Some(base);
                }
                return clock_then_end(&mut c, base);
            }
            _ => {
                if let Some(wd) = weekday_from_name(&word) {
                    let base = weekday_base(wd, 0);
                    c.skip_spaces();
                    if c.pos == c.bytes.len() {
                        return Some(base);
                    }
                    return clock_then_end(&mut c, base);
                }
                return None;
            }
        }
    }
    if matches!(c.peek(), Some(b'+') | Some(b'-') | Some(b'0'..=b'9')) {
        let terms = parse_relative_terms(&mut c)?;
        let base = apply_terms(SystemTime::now(), &terms)?;
        c.skip_spaces();
        if c.pos == c.bytes.len() {
            return Some(base);
        }
        return clock_then_end(&mut c, base);
    }
    None
}

/// Parse a date/time specification for `-newerXt` predicates.
/// Supported: `@EPOCH[.frac]`, GNU-style relative forms (`now`, `today`,
/// `yesterday [TIME]`, `tomorrow [TIME]`, `noon`, `midnight`, `N units
/// [ago]`, `next`/`last` `<unit|weekday>`, weekday names with optional
/// times), and absolute forms with optional times, am/pm, timezone
/// names/offsets (including date-only numeric offsets), and GNU's
/// month-leading two-digit-number readings.
fn parse_date_string(spec: &str) -> Option<SystemTime> {
    let s = spec.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix('@') {
        return parse_epoch_number(rest);
    }
    let lower = s.to_ascii_lowercase();
    if let Some(t) = parse_relative_datetime(&lower) {
        return Some(t);
    }
    parse_absolute_date(s)
}

#[derive(Default, Clone, Copy)]
struct FmtSpec {
    left: bool,
    zero: bool,
    plus: bool,
    space: bool,
    alt: bool,
    width: Option<usize>,
    prec: Option<usize>,
}

/// Emit a string-ish field (`%p`, `%f`, `%M`, ...) with GNU printf-style
/// precision (truncation) and width padding.
fn push_string_field(out: &mut Vec<u8>, val: &[u8], spec: &FmtSpec) {
    let val = match spec.prec {
        Some(p) if val.len() > p => &val[..p],
        _ => val,
    };
    let width = spec.width.unwrap_or(0);
    let pad = width.saturating_sub(val.len());
    if spec.left {
        out.extend_from_slice(val);
        out.extend(std::iter::repeat_n(b' ', pad));
    } else {
        out.extend(std::iter::repeat_n(b' ', pad));
        out.extend_from_slice(val);
    }
}

/// Emit an integer field with flags (`-`, `+`, space, `0`, `#`), width and precision.
fn push_preformatted_num(out: &mut Vec<u8>, digits: &str, spec: &FmtSpec) {
    let (neg, body_digits) = match digits.strip_prefix('-') {
        Some(d) => (true, d),
        None => (false, digits),
    };
    let sign: &str = if neg {
        "-"
    } else if spec.plus {
        "+"
    } else if spec.space {
        " "
    } else {
        ""
    };
    let min_digits = spec.prec.unwrap_or(0);
    let digits_padded = if body_digits.len() < min_digits {
        format!(
            "{}{}",
            "0".repeat(min_digits - body_digits.len()),
            body_digits
        )
    } else {
        body_digits.to_string()
    };
    let width = spec.width.unwrap_or(0);
    let pad = width.saturating_sub(sign.len() + digits_padded.len());
    if spec.left {
        out.extend_from_slice(sign.as_bytes());
        out.extend_from_slice(digits_padded.as_bytes());
        out.extend(std::iter::repeat_n(b' ', pad));
    } else if spec.zero && spec.prec.is_none() {
        out.extend_from_slice(sign.as_bytes());
        out.extend(std::iter::repeat_n(b'0', pad));
        out.extend_from_slice(digits_padded.as_bytes());
    } else {
        out.extend(std::iter::repeat_n(b' ', pad));
        out.extend_from_slice(sign.as_bytes());
        out.extend_from_slice(digits_padded.as_bytes());
    }
}

fn warn_printf(msg: &[u8]) {
    let stderr = io::stderr();
    let mut h = stderr.lock();
    let _ = h.write_all(b"find: warning: ");
    let _ = h.write_all(msg);
    let _ = h.write_all(b"\n");
}

/// Validate a `-printf`/`-fprintf` format string once at parse time, matching
/// GNU findutils' warnings and fatal errors. Unrecognized escapes/directives
/// are still rendered literally by `format_entry`.
fn validate_printf_format(fmt: &[u8]) -> Result<(), String> {
    let mut i = 0;
    while i < fmt.len() {
        let c = fmt[i];
        if c == b'\\' {
            i += 1;
            if i >= fmt.len() {
                warn_printf(b"escape `\\' followed by nothing at all");
                break;
            }
            match fmt[i] {
                b'n' | b't' | b'r' | b'a' | b'b' | b'f' | b'v' | b'\\' | b'c' => i += 1,
                b'0'..=b'7' => {
                    let mut count = 1;
                    i += 1;
                    while count < 3 && i < fmt.len() && (b'0'..=b'7').contains(&fmt[i]) {
                        i += 1;
                        count += 1;
                    }
                }
                other => {
                    let mut msg = b"unrecognized escape `\\".to_vec();
                    msg.push(other);
                    msg.push(b'\'');
                    warn_printf(&msg);
                    i += 1;
                }
            }
            continue;
        }
        if c != b'%' {
            i += 1;
            continue;
        }
        i += 1;
        if i >= fmt.len() {
            return Err("error: % at end of format string".to_string());
        }
        while let Some(b'-' | b'+' | b' ' | b'#' | b'0') = fmt.get(i) {
            i += 1;
        }
        while matches!(fmt.get(i).copied(), Some(b'0'..=b'9')) {
            i += 1;
        }
        if fmt.get(i) == Some(&b'.') {
            i += 1;
            while matches!(fmt.get(i).copied(), Some(b'0'..=b'9')) {
                i += 1;
            }
        }
        if i >= fmt.len() {
            return Err("error: the format directive `%\0' is reserved for future use".to_string());
        }
        let d = fmt[i];
        match d {
            b'%' => i += 1,
            b'T' | b'A' | b'C' | b'B' => {
                if i + 1 >= fmt.len() {
                    let mut msg = b"format directive `%".to_vec();
                    msg.push(d);
                    msg.extend_from_slice(b"' should be followed by another character");
                    warn_printf(&msg);
                    i += 1;
                } else {
                    i += 2;
                }
            }
            b'p' | b'f' | b'h' | b'P' | b's' | b'm' | b'M' | b'y' | b'Y' | b'l' | b'd' | b'i'
            | b'n' | b'b' | b'k' | b'u' | b'g' | b'U' | b'G' | b'D' | b'F' | b'H' | b'S' | b'a'
            | b'c' | b't' | b'Z' => i += 1,
            other => {
                let mut msg = b"unrecognized format directive `%".to_vec();
                msg.push(other);
                msg.push(b'\'');
                warn_printf(&msg);
                i += 1;
            }
        }
    }
    Ok(())
}

fn format_entry(fmt: &[u8], ctx: &Ctx, cur: &Current) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < fmt.len() {
        let c = fmt[i];
        if c == b'\\' {
            i += 1;
            if i >= fmt.len() {
                out.push(b'\\');
                break;
            }
            match fmt[i] {
                b'n' => out.push(b'\n'),
                b't' => out.push(b'\t'),
                b'r' => out.push(b'\r'),
                b'a' => out.push(0x07),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0c),
                b'v' => out.push(0x0b),
                b'\\' => out.push(b'\\'),
                b'c' => break,
                d @ b'0'..=b'7' => {
                    let mut val = (d - b'0') as u32;
                    let mut count = 1;
                    while count < 3 && i + 1 < fmt.len() && (b'0'..=b'7').contains(&fmt[i + 1]) {
                        i += 1;
                        val = val * 8 + (fmt[i] - b'0') as u32;
                        count += 1;
                    }
                    // GNU find emits octal escapes as a single raw byte,
                    // truncating values above 0377 (e.g. \400 -> 0x00).
                    out.push(val as u8);
                }
                other => {
                    out.push(b'\\');
                    out.push(other);
                }
            }
            i += 1;
            continue;
        }
        if c != b'%' {
            out.push(c);
            i += 1;
            continue;
        }
        let pct_start = i;
        i += 1;
        if i >= fmt.len() {
            out.extend_from_slice(&fmt[pct_start..i]);
            break;
        }
        // Parse flags, field width and precision: %[flags][width][.precision]d
        let mut spec = FmtSpec::default();
        loop {
            match fmt.get(i) {
                Some(b'-') => {
                    spec.left = true;
                    i += 1;
                }
                Some(b'+') => {
                    spec.plus = true;
                    i += 1;
                }
                Some(b' ') => {
                    spec.space = true;
                    i += 1;
                }
                Some(b'#') => {
                    spec.alt = true;
                    i += 1;
                }
                Some(b'0') => {
                    spec.zero = true;
                    i += 1;
                }
                _ => break,
            }
        }
        let mut width_digits = String::new();
        while let Some(&d) = fmt.get(i) {
            if d.is_ascii_digit() {
                width_digits.push(d as char);
                i += 1;
            } else {
                break;
            }
        }
        if !width_digits.is_empty() {
            spec.width = width_digits.parse().ok();
        }
        if fmt.get(i) == Some(&b'.') {
            i += 1;
            let mut prec_digits = String::new();
            while let Some(&d) = fmt.get(i) {
                if d.is_ascii_digit() {
                    prec_digits.push(d as char);
                    i += 1;
                } else {
                    break;
                }
            }
            spec.prec = Some(prec_digits.parse().unwrap_or(0));
        }
        if i >= fmt.len() {
            out.extend_from_slice(&fmt[pct_start..i]);
            break;
        }
        let had_mods = i > pct_start + 1;
        let d = fmt[i] as char;
        let meta = cur.meta(&ctx.cfg);
        match d {
            '%' => {
                if had_mods {
                    // GNU keeps the modifier prefix and drops the trailing `%`.
                    out.extend_from_slice(&fmt[pct_start..i]);
                } else {
                    out.push(b'%');
                }
            }
            'p' => push_string_field(&mut out, &cur.raw, &spec),
            'f' => push_string_field(&mut out, raw_file_name(&cur.raw), &spec),
            'h' => push_string_field(&mut out, raw_parent(&cur.raw), &spec),
            'P' => push_string_field(&mut out, strip_root_raw(&cur.raw, &ctx.roots), &spec),
            's' => push_preformatted_num(&mut out, &meta.len().to_string(), &spec),
            'm' => {
                let mode = unix_mode(&meta);
                let mut oct = format!("{mode:o}");
                if spec.alt && mode != 0 {
                    oct.insert(0, '0');
                }
                push_preformatted_num(&mut out, &oct, &spec);
            }
            'M' => push_string_field(&mut out, mode_string(&meta).as_bytes(), &spec),
            'y' => push_string_field(&mut out, &[type_char(&meta) as u8], &spec),
            'Y' => {
                let ch = if cur.lstat.file_type().is_symlink() {
                    match fs::metadata(&cur.path) {
                        Ok(m) => type_char(&m),
                        Err(_) => 'N',
                    }
                } else {
                    type_char(&meta)
                };
                push_string_field(&mut out, &[ch as u8], &spec);
            }
            'l' => {
                if cur.lstat.file_type().is_symlink() {
                    if let Ok(t) = fs::read_link(&cur.path) {
                        push_string_field(&mut out, &os_bytes(t.as_os_str()), &spec);
                    }
                }
            }
            'd' => push_preformatted_num(&mut out, &cur.depth.to_string(), &spec),
            'i' => {
                let (_, ino) = dev_ino(&meta);
                push_preformatted_num(&mut out, &ino.to_string(), &spec);
            }
            'n' => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    push_preformatted_num(&mut out, &meta.nlink().to_string(), &spec);
                }
                #[cfg(not(unix))]
                {
                    let _ = &meta;
                    push_preformatted_num(&mut out, "1", &spec);
                }
            }
            'b' => push_preformatted_num(&mut out, &blocks_512(&meta).to_string(), &spec),
            'k' => {
                push_preformatted_num(&mut out, &blocks_512(&meta).div_ceil(2).to_string(), &spec)
            }
            'u' | 'g' => {
                let name = {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        if d == 'u' {
                            uid_display(meta.uid())
                        } else {
                            gid_display(meta.gid())
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = &meta;
                        "0".to_string()
                    }
                };
                push_string_field(&mut out, name.as_bytes(), &spec);
            }
            'U' | 'G' => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let v = if d == 'U' { meta.uid() } else { meta.gid() };
                    push_preformatted_num(&mut out, &v.to_string(), &spec);
                }
                #[cfg(not(unix))]
                {
                    let _ = &meta;
                    push_preformatted_num(&mut out, "0", &spec);
                }
            }
            'D' => {
                let dev = dev_id(&meta).unwrap_or(0);
                push_preformatted_num(&mut out, &dev.to_string(), &spec);
            }
            'F' => {
                let ty = filesystem_type(&meta).unwrap_or_else(|| "unknown".to_string());
                push_string_field(&mut out, ty.as_bytes(), &spec);
            }
            'H' => push_string_field(&mut out, &cur.start, &spec),
            'Z' => match selinux_context(ctx, cur) {
                Ok(v) => push_string_field(&mut out, &v, &spec),
                Err(msg) => {
                    // GNU expands a failed getfilecon to the empty string,
                    // reports the error on stderr and sets exit status 1.
                    push_string_field(&mut out, b"", &spec);
                    ctx.had_error.set(true);
                    let _ = writeln!(
                        io::stderr(),
                        "find: getfilecon failed: {}: {msg}",
                        quote_err_filename(&cur.raw)
                    );
                }
            },
            'S' => {
                let size = meta.len();
                let ratio = if size == 0 {
                    1.0
                } else {
                    (blocks_512(&meta) * 512) as f64 / size as f64
                };
                let s = format_g(ratio, spec.prec.unwrap_or(6));
                let mut sp = spec;
                sp.prec = None;
                sp.zero = false;
                push_string_field(&mut out, s.as_bytes(), &sp);
            }
            'a' | 'c' | 't' => {
                let field = match d {
                    'a' => TimeField::Access,
                    'c' => TimeField::Change,
                    _ => TimeField::Modify,
                };
                let t = file_time(&meta, field).unwrap_or(UNIX_EPOCH);
                let p = local_time_parts(t);
                let s = format!(
                    "{} {} {:>2} {:02}:{:02}:{:02}.{:09}0 {:04}",
                    weekday_abbr(p.wday),
                    month_abbr(p.month),
                    p.day,
                    p.hour,
                    p.minute,
                    p.second,
                    p.nsec,
                    p.year
                );
                push_string_field(&mut out, s.as_bytes(), &spec);
            }
            'T' | 'A' | 'C' | 'B' => {
                i += 1;
                if i >= fmt.len() {
                    out.extend_from_slice(&fmt[pct_start..i]);
                    break;
                }
                let sub_byte = fmt[i];
                let field = match d {
                    'T' => TimeField::Modify,
                    'A' => TimeField::Access,
                    'C' => TimeField::Change,
                    _ => TimeField::Birth,
                };
                let t_opt = if matches!(field, TimeField::Birth) {
                    birth_time_for_current(cur, ctx, &meta)
                } else {
                    file_time(&meta, field)
                };
                let sub = sub_byte as char;
                if d == 'B' && t_opt.is_none() {
                    // GNU prints nothing for %B when the filesystem does not
                    // report a birth time.
                    i += 1;
                    continue;
                }
                let t = t_opt.unwrap_or(UNIX_EPOCH);
                let p = local_time_parts(t);
                let h12 = {
                    let h = p.hour % 12;
                    if h == 0 {
                        12
                    } else {
                        h
                    }
                };
                let ampm = if p.hour < 12 { "AM" } else { "PM" };
                let frac = format!("{:09}0", p.nsec);
                let hms = format!("{:02}:{:02}:{:02}", p.hour, p.minute, p.second);
                let iso = iso_week_parts(p.year, p.month, p.day, p.wday);
                let val: Option<String> = match sub {
                    '@' => Some(format!("{}.{}", p.epoch, frac)),
                    'Y' => Some(format!("{:04}", p.year)),
                    'm' => Some(format!("{:02}", p.month)),
                    'd' => Some(format!("{:02}", p.day)),
                    'e' => Some(format!("{:>2}", p.day)),
                    'H' => Some(format!("{:02}", p.hour)),
                    'k' => Some(format!("{:>2}", p.hour)),
                    'I' => Some(format!("{:02}", h12)),
                    'l' => Some(format!("{:>2}", h12)),
                    'p' => Some(ampm.to_string()),
                    'M' => Some(format!("{:02}", p.minute)),
                    'S' => Some(format!("{:02}", p.second)),
                    'a' => Some(weekday_abbr(p.wday)),
                    'A' => Some(weekday_full(p.wday)),
                    'b' | 'h' => Some(month_abbr(p.month)),
                    'B' => Some(month_full(p.month)),
                    'j' => Some(format!("{:03}", day_of_year(p.year, p.month, p.day))),
                    'F' => Some(format!("{:04}-{:02}-{:02}", p.year, p.month, p.day)),
                    'T' => Some(hms.clone()),
                    'R' => Some(format!("{:02}:{:02}", p.hour, p.minute)),
                    'r' => Some(format!("{:02}:{:02}:{:02} {ampm}", h12, p.minute, p.second)),
                    'D' => Some(format!(
                        "{:02}/{:02}/{:02}",
                        p.month,
                        p.day,
                        p.year.rem_euclid(100)
                    )),
                    // GNU findutils 4.9.x formats %Tx/%TX/%Tc via the C-locale
                    // strftime %x/%X/%c expansions (with nanoseconds inserted
                    // into %TX after the seconds digits).
                    'x' => Some(format!(
                        "{:02}/{:02}/{:02}",
                        p.month,
                        p.day,
                        p.year.rem_euclid(100)
                    )),
                    'X' => Some(format!("{hms}.{frac}")),
                    'c' => Some(format!(
                        "{} {} {:>2} {:02}:{:02}:{:02} {:04}",
                        weekday_abbr(p.wday),
                        month_abbr(p.month),
                        p.day,
                        p.hour,
                        p.minute,
                        p.second,
                        p.year
                    )),
                    's' => Some(p.epoch.to_string()),
                    '+' => Some(format!(
                        "{:04}-{:02}-{:02}+{hms}.{frac}",
                        p.year, p.month, p.day
                    )),
                    'z' => Some(format_offset_compact(p.gmtoff)),
                    'Z' => Some(p.zone.clone()),
                    'u' => Some(if p.wday == 0 {
                        "7".to_string()
                    } else {
                        p.wday.to_string()
                    }),
                    'w' => Some(p.wday.to_string()),
                    'U' => Some(format!("{:02}", (p.yday + 7 - p.wday) / 7)),
                    'W' => {
                        let monday_wday = (p.wday + 6) % 7;
                        Some(format!("{:02}", (p.yday + 7 - monday_wday) / 7))
                    }
                    'V' => Some(format!("{:02}", iso.1)),
                    'G' => Some(format!("{:04}", iso.0)),
                    'g' => Some(format!("{:02}", iso.0.rem_euclid(100))),
                    'n' => Some("\n".to_string()),
                    't' => Some("\t".to_string()),
                    '%' => Some("%".to_string()),
                    _ => None,
                };
                match val {
                    Some(v) => push_string_field(&mut out, v.as_bytes(), &spec),
                    None => push_string_field(&mut out, &[b'%', sub_byte], &spec),
                }
            }
            other => {
                let _ = other;
                out.extend_from_slice(&fmt[pct_start..=i]);
            }
        }
        i += 1;
    }
    out
}

fn weekday_abbr(wday: u32) -> String {
    const W: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    W.get(wday as usize % 7).unwrap_or(&"???").to_string()
}

fn weekday_full(wday: u32) -> String {
    const W: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    W.get(wday as usize % 7).unwrap_or(&"???").to_string()
}

fn month_full(month: u32) -> String {
    const M: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    M.get(month.saturating_sub(1) as usize)
        .unwrap_or(&"???")
        .to_string()
}

fn month_abbr(month: u32) -> String {
    const M: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    M.get(month.saturating_sub(1) as usize)
        .unwrap_or(&"???")
        .to_string()
}

fn day_of_year(year: i64, month: u32, day: u32) -> u32 {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let cum: [u32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    cum.get(month.saturating_sub(1) as usize)
        .copied()
        .unwrap_or(0)
        + day
        + if leap && month > 2 { 1 } else { 0 }
}

/// Escape a path the way GNU find's `-ls` does: C-style escapes for control
/// characters, backslash, space and double quote, `\OOO` for other
/// non-printable or non-ASCII bytes, printable ASCII unchanged.
fn ls_escape(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    for &b in raw {
        match b {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b' ' => out.extend_from_slice(b"\\ "),
            b'"' => out.extend_from_slice(b"\\\""),
            0x08 => out.extend_from_slice(b"\\b"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\n' => out.extend_from_slice(b"\\n"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b if (0x20..=0x7e).contains(&b) => out.push(b),
            _ => out.extend_from_slice(format!("\\{b:03o}").as_bytes()),
        }
    }
    out
}

fn ls_pad_right(out: &mut Vec<u8>, s: &str, width: &mut usize) {
    out.extend(std::iter::repeat_n(b' ', width.saturating_sub(s.len())));
    out.extend_from_slice(s.as_bytes());
    if s.len() > *width {
        *width = s.len();
    }
}

fn ls_pad_left(out: &mut Vec<u8>, s: &str, width: usize) {
    out.extend_from_slice(s.as_bytes());
    out.extend(std::iter::repeat_n(b' ', width.saturating_sub(s.len())));
}

/// Decode `st_rdev` into `(major, minor)` using the platform's `dev_t` layout.
#[cfg(unix)]
fn rdev_major_minor(rdev: u64) -> (u64, u64) {
    #[cfg(target_os = "linux")]
    {
        let (maj, min) = dev_major_minor(rdev);
        (maj as u64, min as u64)
    }
    #[cfg(target_os = "macos")]
    {
        ((rdev >> 24) & 0xff, rdev & 0xff_ffff)
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        ((rdev >> 8) & 0xff, rdev & 0xff)
    }
}

/// GNU listfile's six-month timestamp window: 6*30 days into the past and
/// one hour of slop into the future.
fn ls_is_recent(mtime: i64, now: i64) -> bool {
    mtime >= now - 15_552_000 && mtime <= now + 3_600
}

fn format_ls(ctx: &Ctx, cur: &Current) -> Vec<u8> {
    let meta = cur.meta(&ctx.cfg);
    let (_, ino) = dev_ino(&meta);
    // GNU `find -ls` reports disk usage in 1K blocks, derived from st_blocks.
    let kblocks = blocks_512(&meta).div_ceil(2);
    let now_secs = epoch_parts(ctx.start_time).0;
    let mt = meta.modified().ok().map(local_time_parts);
    let date = match mt {
        Some(p) => {
            // GNU list_file: HH:MM for timestamps up to 6*30 days old and at
            // most one hour in the future (NFS clock skew slop), else the year.
            let recent = ls_is_recent(p.epoch, now_secs);
            if recent {
                format!(
                    "{} {:>2} {:02}:{:02}",
                    month_abbr(p.month),
                    p.day,
                    p.hour,
                    p.minute
                )
            } else {
                format!("{} {:>2}  {:>4}", month_abbr(p.month), p.day, p.year)
            }
        }
        None => "??? ?? ????".to_string(),
    };
    #[cfg(unix)]
    let (owner_name, owner_id) = {
        use std::os::unix::fs::MetadataExt;
        let uid = meta.uid();
        (uid_name(uid), Some(uid))
    };
    #[cfg(not(unix))]
    let (owner_name, owner_id): (Option<&'static str>, Option<u32>) = (None, None);
    #[cfg(unix)]
    let (group_name, group_id) = {
        use std::os::unix::fs::MetadataExt;
        let gid = meta.gid();
        (gid_name(gid), Some(gid))
    };
    #[cfg(not(unix))]
    let (group_name, group_id): (Option<&'static str>, Option<u32>) = (None, None);
    let nlink = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            meta.nlink()
        }
        #[cfg(not(unix))]
        {
            1u64
        }
    };

    let mut out: Vec<u8> = Vec::new();
    let mut w = ctx.ls_widths.borrow_mut();
    ls_pad_right(&mut out, &ino.to_string(), &mut w.inode);
    out.push(b' ');
    ls_pad_right(&mut out, &kblocks.to_string(), &mut w.blocks);
    out.push(b' ');
    out.extend_from_slice(mode_string(&meta).as_bytes());
    out.push(b' ');
    ls_pad_right(&mut out, &nlink.to_string(), &mut w.nlink);
    out.push(b' ');

    // Owner: GNU widens owner_width before printing a resolved name; for an
    // unknown numeric id it prints with a fixed width of 8 (plus the trailing
    // space counted in the width update).
    match owner_name {
        Some(name) => {
            let len = name.chars().count();
            if len > w.owner {
                w.owner = len;
            }
            ls_pad_left(&mut out, name, w.owner);
            out.push(b' ');
        }
        None => {
            let s = owner_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "0".to_string());
            out.extend_from_slice(s.as_bytes());
            out.extend(std::iter::repeat_n(b' ', 8usize.saturating_sub(s.len())));
            out.push(b' ');
            let chars_out = 8usize.max(s.len()) + 1;
            if chars_out > w.owner {
                w.owner = chars_out;
            }
        }
    }

    // Group: resolved names widen group_width before printing; numeric ids
    // are printed left-aligned in the current width.
    match group_name {
        Some(name) => {
            let len = name.chars().count();
            if len > w.group {
                w.group = len;
            }
            ls_pad_left(&mut out, name, w.group);
            out.push(b' ');
        }
        None => {
            let s = group_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "0".to_string());
            ls_pad_left(&mut out, &s, w.group);
            out.push(b' ');
            if s.len() > w.group {
                w.group = s.len();
            }
        }
    }

    // Size column, or GNU's `major, minor` pair for character/block devices.
    #[cfg(unix)]
    let dev_nums: Option<(u64, u64)> = {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let ft = meta.file_type();
        if ft.is_char_device() || ft.is_block_device() {
            Some(rdev_major_minor(meta.rdev()))
        } else {
            None
        }
    };
    #[cfg(not(unix))]
    let dev_nums: Option<(u64, u64)> = None;
    if let Some((maj, min)) = dev_nums {
        ls_pad_right(&mut out, &maj.to_string(), &mut w.major);
        out.extend_from_slice(b", ");
        ls_pad_right(&mut out, &min.to_string(), &mut w.minor);
    } else {
        ls_pad_right(&mut out, &meta.len().to_string(), &mut w.size);
    }
    out.push(b' ');
    out.extend_from_slice(date.as_bytes());
    out.push(b' ');
    drop(w);

    out.extend_from_slice(&ls_escape(&cur.raw));
    if meta.file_type().is_symlink() {
        if let Ok(t) = fs::read_link(&cur.path) {
            out.extend_from_slice(b" -> ");
            out.extend_from_slice(&ls_escape(&os_bytes(t.as_os_str())));
        }
    }
    out.push(b'\n');
    out
}

/// Query the SELinux security context of a file via the `security.selinux`
/// extended attribute, mirroring libselinux's `lgetfilecon`/`getfilecon`
/// (which themselves wrap `lgetxattr`/`getxattr`).
#[cfg(target_os = "linux")]
fn getxattr_selinux(path: &[u8], follow: bool) -> Result<Vec<u8>, i32> {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_void};
    extern "C" {
        fn getxattr(
            path: *const c_char,
            name: *const c_char,
            value: *mut c_void,
            size: usize,
        ) -> isize;
        fn lgetxattr(
            path: *const c_char,
            name: *const c_char,
            value: *mut c_void,
            size: usize,
        ) -> isize;
    }
    let cpath = CString::new(path).map_err(|_| 22)?; // EINVAL
    let cname = b"security.selinux\0";
    let mut buf = vec![0u8; 256];
    let query =
        |f: unsafe extern "C" fn(*const c_char, *const c_char, *mut c_void, usize) -> isize,
         buf: &mut Vec<u8>|
         -> Result<Vec<u8>, i32> {
            loop {
                let r = unsafe {
                    f(
                        cpath.as_ptr(),
                        cname.as_ptr() as *const c_char,
                        buf.as_mut_ptr() as *mut c_void,
                        buf.len(),
                    )
                };
                if r >= 0 {
                    let mut v = buf[..r as usize].to_vec();
                    while v.last() == Some(&0) {
                        v.pop();
                    }
                    return Ok(v);
                }
                let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if errno == 34 && buf.len() < (1 << 20) {
                    // ERANGE: grow the buffer and retry.
                    buf.resize(buf.len() * 2, 0);
                    continue;
                }
                return Err(errno);
            }
        };
    match query(if follow { getxattr } else { lgetxattr }, &mut buf) {
        Ok(v) => Ok(v),
        // GNU's fallback_getfilecon() retries the link itself when following
        // fails because the target does not exist.
        Err(2) | Err(20) if follow => query(lgetxattr, &mut buf),
        Err(e) => Err(e),
    }
}

/// Result of a `%Z` lookup: the context on success, or the strerror text of
/// the failure (GNU prints `getfilecon failed: '<path>': <reason>`).
fn selinux_context(ctx: &Ctx, cur: &Current) -> Result<Vec<u8>, String> {
    #[cfg(target_os = "linux")]
    {
        let follow =
            ctx.cfg.follow == Follow::Always || (ctx.cfg.follow == Follow::Args && cur.depth == 0);
        match getxattr_selinux(&cur.raw, follow) {
            Ok(v) => Ok(v),
            Err(e) => Err(gnu_error_text(&io::Error::from_raw_os_error(e))),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // findutils built without libselinux stubs getfilecon with ENOTSUP.
        let _ = (ctx, cur);
        Err("Operation not supported".to_string())
    }
}

/// Parse `/etc/passwd` or `/etc/group` style colon-separated id databases.
#[cfg(unix)]
fn parse_id_database(path: &str) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    if let Ok(content) = fs::read_to_string(path) {
        for line in content.lines() {
            let mut parts = line.split(':');
            let name = parts.next().unwrap_or("");
            if parts.next().is_none() {
                continue;
            }
            if let Some(id) = parts.next().and_then(|s| s.parse::<u32>().ok()) {
                if !name.is_empty() && !name.starts_with('+') && !name.starts_with('-') {
                    out.push((name.to_string(), id));
                }
            }
        }
    }
    out
}

#[cfg(unix)]
fn passwd_database() -> &'static Vec<(String, u32)> {
    static DB: std::sync::OnceLock<Vec<(String, u32)>> = std::sync::OnceLock::new();
    DB.get_or_init(|| parse_id_database("/etc/passwd"))
}

#[cfg(unix)]
fn group_database() -> &'static Vec<(String, u32)> {
    static DB: std::sync::OnceLock<Vec<(String, u32)>> = std::sync::OnceLock::new();
    DB.get_or_init(|| parse_id_database("/etc/group"))
}

#[cfg(unix)]
fn uid_name(uid: u32) -> Option<&'static str> {
    passwd_database()
        .iter()
        .find(|(_, id)| *id == uid)
        .map(|(name, _)| name.as_str())
}

#[cfg(unix)]
fn gid_name(gid: u32) -> Option<&'static str> {
    group_database()
        .iter()
        .find(|(_, id)| *id == gid)
        .map(|(name, _)| name.as_str())
}

#[cfg(unix)]
fn uid_display(uid: u32) -> String {
    uid_name(uid)
        .map(str::to_string)
        .unwrap_or_else(|| uid.to_string())
}

#[cfg(unix)]
fn gid_display(gid: u32) -> String {
    gid_name(gid)
        .map(str::to_string)
        .unwrap_or_else(|| gid.to_string())
}

/// Resolve a `-user` argument: all-digit strings are numeric uids, otherwise
/// the name is looked up in `/etc/passwd`.
fn resolve_user(spec: &str) -> Option<u32> {
    if !spec.is_empty() && spec.bytes().all(|b| b.is_ascii_digit()) {
        return spec.parse::<u32>().ok();
    }
    #[cfg(unix)]
    {
        passwd_database()
            .iter()
            .find(|(name, _)| name == spec)
            .map(|(_, id)| *id)
    }
    #[cfg(not(unix))]
    {
        let _ = spec;
        None
    }
}

/// Resolve a `-group` argument like `resolve_user`, using `/etc/group`.
fn resolve_group(spec: &str) -> Option<u32> {
    if !spec.is_empty() && spec.bytes().all(|b| b.is_ascii_digit()) {
        return spec.parse::<u32>().ok();
    }
    #[cfg(unix)]
    {
        group_database()
            .iter()
            .find(|(name, _)| name == spec)
            .map(|(_, id)| *id)
    }
    #[cfg(not(unix))]
    {
        let _ = spec;
        None
    }
}

/// Map a Linux `dev_t` to `(major, minor)` using glibc's encoding.
#[cfg(target_os = "linux")]
fn dev_major_minor(dev: u64) -> (u32, u32) {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    (major as u32, minor as u32)
}

/// Filesystem type for a file, from `/proc/self/mountinfo` on Linux.
/// Falls back to `"unknown"` when the device is not listed or on other platforms.
fn filesystem_type(meta: &Metadata) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        static MOUNTS: std::sync::OnceLock<HashMap<(u32, u32), String>> =
            std::sync::OnceLock::new();
        let table = MOUNTS.get_or_init(|| {
            let mut map = HashMap::new();
            if let Ok(content) = fs::read_to_string("/proc/self/mountinfo") {
                for line in content.lines() {
                    let mut fields = line.split_whitespace();
                    let _id = fields.next();
                    let _parent = fields.next();
                    let dev_field = match fields.next() {
                        Some(d) => d,
                        None => continue,
                    };
                    let (maj, min) = match dev_field.split_once(':') {
                        Some((a, b)) => (a.parse::<u32>().ok(), b.parse::<u32>().ok()),
                        None => (None, None),
                    };
                    let (maj, min) = match (maj, min) {
                        (Some(a), Some(b)) => (a, b),
                        _ => continue,
                    };
                    // After the optional fields comes a lone "-" token, then the fs type.
                    let rest: Vec<&str> = fields.collect();
                    if let Some(pos) = rest.iter().position(|&t| t == "-") {
                        if let Some(ty) = rest.get(pos + 1) {
                            map.entry((maj, min)).or_insert_with(|| (*ty).to_string());
                        }
                    }
                }
            }
            map
        });
        let (maj, min) = dev_major_minor(meta.dev());
        table.get(&(maj, min)).cloned()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = meta;
        None
    }
}

/// Format a floating-point number like C's `%g` with the given precision.
fn format_g(value: f64, prec: usize) -> String {
    let prec = prec.max(1);
    if value == 0.0 {
        return "0".to_string();
    }
    if !value.is_finite() {
        return if value.is_nan() {
            "nan".to_string()
        } else if value > 0.0 {
            "inf".to_string()
        } else {
            "-inf".to_string()
        };
    }
    let mut exp = value.abs().log10().floor() as i32;
    // Rounding can bump the exponent (e.g. 9.999999 -> 10): read it back from
    // the rounded scientific representation.
    let rounded = format!("{:.*e}", prec - 1, value);
    if let Some((_, e)) = rounded.split_once('e') {
        if let Ok(e2) = e.parse::<i32>() {
            exp = e2;
        }
    }
    if exp < -4 || exp >= prec as i32 {
        let mantissa = value / 10f64.powi(exp);
        let mut m = format!("{:.*}", prec - 1, mantissa);
        if m.contains('.') {
            while m.ends_with('0') {
                m.pop();
            }
            if m.ends_with('.') {
                m.pop();
            }
        }
        format!("{m}e{exp:+03}")
    } else {
        let decimals = (prec as i32 - 1 - exp).max(0) as usize;
        let mut s = format!("{value:.decimals$}");
        if s.contains('.') {
            while s.ends_with('0') {
                s.pop();
            }
            if s.ends_with('.') {
                s.pop();
            }
        }
        s
    }
}

/// Check `PATH` for entries that make `-execdir` unsafe, mirroring GNU find:
/// any empty component or relative path (including `.`) is rejected.
fn execdir_path_violation() -> Option<String> {
    #[cfg(unix)]
    {
        let path = std::env::var_os("PATH")?;
        for comp in path.to_string_lossy().split(':') {
            if comp.is_empty() || comp == "." {
                return Some("The current directory is included in the PATH environment variable, which is insecure in combination with the -execdir action of find.  Please remove that entry from $PATH".to_string());
            }
            if !comp.starts_with('/') {
                return Some(format!("The relative path '{comp}' is included in the PATH environment variable, which is insecure in combination with the -execdir action of find.  Please remove that entry from $PATH"));
            }
        }
        None
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_parts_epoch() {
        let p = utc_parts(0, 0);
        assert_eq!(
            (p.year, p.month, p.day, p.hour, p.minute, p.second),
            (1970, 1, 1, 0, 0, 0)
        );
        assert_eq!((p.wday, p.yday), (4, 0));
        assert_eq!(weekday_abbr(p.wday), "Thu");
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2020, 1, 1), 18262);
        assert_eq!(civil_from_days(18262), (2020, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }

    #[test]
    fn parse_iso_dates_and_epochs() {
        assert_eq!(
            parse_date_string("@1000000000"),
            Some(UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))
        );
        assert_eq!(parse_date_string("1970-01-01T00:00:00Z"), Some(UNIX_EPOCH));
        assert_eq!(
            parse_date_string("2020-01-02T03:04:05+00:00"),
            Some(
                UNIX_EPOCH
                    + std::time::Duration::from_secs(
                        (days_from_civil(2020, 1, 2) * 86400 + 3 * 3600 + 4 * 60 + 5) as u64
                    )
            )
        );
        let t = parse_date_string("2020-01-02 03:04:05.5").unwrap();
        let (secs, nsec) = epoch_parts(t);
        let p = local_time_parts(t);
        assert_eq!(
            (p.year, p.month, p.day, p.hour, p.minute, p.second, nsec),
            (2020, 1, 2, 3, 4, 5, 500_000_000)
        );
        // round-trips through the local timezone
        assert_eq!(local_to_epoch(2020, 1, 2, 3, 4, 5), Some(secs));
        assert!(parse_date_string("not-a-date").is_none());
        assert!(parse_date_string("2020-13-40").is_none());
    }

    #[test]
    fn parse_gnu_date_forms_and_relative_times() {
        use std::time::Duration;
        let parts = |spec: &str| local_time_parts(parse_date_string(spec).unwrap());
        let ymdhms = |p: &TmParts| (p.year, p.month, p.day, p.hour, p.minute, p.second);
        assert_eq!(ymdhms(&parts("20200102")), (2020, 1, 2, 0, 0, 0));
        assert_eq!(ymdhms(&parts("2020/01/02")), (2020, 1, 2, 0, 0, 0));
        assert_eq!(ymdhms(&parts("01/02/2020")), (2020, 1, 2, 0, 0, 0));
        // Exactly two-digit years use the POSIX 69/68 pivot; other digit
        // counts are literal years, matching GNU parse_datetime.
        assert_eq!(ymdhms(&parts("06/01/05")), (2005, 6, 1, 0, 0, 0));
        assert_eq!(ymdhms(&parts("06/01/68")), (2068, 6, 1, 0, 0, 0));
        assert_eq!(ymdhms(&parts("06/01/69")), (1969, 6, 1, 0, 0, 0));
        assert_eq!(ymdhms(&parts("24-06-01")), (2024, 6, 1, 0, 0, 0));
        assert_eq!(ymdhms(&parts("2 Jun 24")), (2024, 6, 2, 0, 0, 0));
        assert_eq!(ymdhms(&parts("02-Jun-69")), (1969, 6, 2, 0, 0, 0));
        // Windows SystemTime cannot represent years before 1601.
        #[cfg(unix)]
        assert_eq!(ymdhms(&parts("2 Jan 202")), (202, 1, 2, 0, 0, 0));
        for spec in [
            "Jan 2 2020",
            "Jan 2 2020 00:00:00",
            "2 Jan 2020",
            "January 2, 2020",
            "02-Jan-2020",
        ] {
            assert_eq!(ymdhms(&parts(spec)), (2020, 1, 2, 0, 0, 0), "{spec}");
        }
        assert_eq!(
            ymdhms(&parts("2020-01-02 3:04:05pm")),
            (2020, 1, 2, 15, 4, 5)
        );
        assert_eq!(
            ymdhms(&parts("2020-01-02 03:04:05 PM")),
            (2020, 1, 2, 15, 4, 5)
        );
        assert_eq!(ymdhms(&parts("2020-01-02 3pm")), (2020, 1, 2, 15, 0, 0));
        let t = parse_date_string("2020-01-02 03:04:05 UTC").unwrap();
        assert_eq!(
            epoch_parts(t).0,
            days_from_civil(2020, 1, 2) * 86400 + 3 * 3600 + 4 * 60 + 5
        );
        let t = parse_date_string("2020-01-02 03:04:05 CST").unwrap();
        assert_eq!(
            epoch_parts(t).0,
            days_from_civil(2020, 1, 2) * 86400 + 9 * 3600 + 4 * 60 + 5
        );
        let utc_noon = days_from_civil(2020, 1, 2) * 86400 + 12 * 3600;
        for spec in [
            "2020-01-02 08:00 AST",
            "2020-01-02 17:30 IST",
            "2020-01-02 08:30 NST",
            "2020-01-02 09:00 ART",
            "2020-01-02 09:00 BRT",
            "2020-01-02 23:00 NZDT",
        ] {
            let got = epoch_parts(parse_date_string(spec).unwrap()).0;
            let expected = if spec.ends_with("NZDT") {
                utc_noon - 2 * 3600
            } else {
                utc_noon
            };
            assert_eq!(got, expected, "{spec}");
        }
        assert_eq!(parse_time_unit("fortnights"), Some(RelUnit::Fortnight));
        // Calendar month/year shifts keep local clock fields and let
        // out-of-range days normalize into the next month (GNU behavior).
        let base = from_epoch_parts(local_to_epoch(2020, 1, 31, 12, 0, 0).unwrap(), 0);
        let parts_after = |terms: &[(i64, RelUnit)]| {
            let p = local_time_parts(apply_terms(base, terms).unwrap());
            (p.year, p.month, p.day, p.hour, p.minute)
        };
        assert_eq!(parts_after(&[(1, RelUnit::Month)]), (2020, 3, 2, 12, 0));
        assert_eq!(parts_after(&[(-1, RelUnit::Month)]), (2019, 12, 31, 12, 0));
        assert_eq!(
            parts_after(&[(1, RelUnit::Month), (1, RelUnit::Day)]),
            (2020, 3, 3, 12, 0)
        );
        assert_eq!(
            parts_after(&[(1, RelUnit::Day), (1, RelUnit::Month)]),
            (2020, 3, 3, 12, 0)
        );
        let leap = from_epoch_parts(local_to_epoch(2020, 2, 29, 12, 0, 0).unwrap(), 0);
        let p = local_time_parts(apply_terms(leap, &[(1, RelUnit::Year)]).unwrap());
        assert_eq!((p.year, p.month, p.day, p.hour), (2021, 3, 1, 12));
        // noon / midnight stand alone as today 12:00 / 00:00 local and work
        // after explicit dates or relative bases, with optional timezones.
        let today = local_time_parts(SystemTime::now());
        let noon = parts("noon");
        assert_eq!(
            (
                noon.year,
                noon.month,
                noon.day,
                noon.hour,
                noon.minute,
                noon.second
            ),
            (today.year, today.month, today.day, 12, 0, 0)
        );
        let midnight = parts("midnight");
        assert_eq!(
            (
                midnight.year,
                midnight.month,
                midnight.day,
                midnight.hour,
                midnight.minute,
                midnight.second
            ),
            (today.year, today.month, today.day, 0, 0, 0)
        );
        let expected_noon_utc =
            days_from_civil(today.year, today.month, today.day) * 86400 + 12 * 3600;
        assert_eq!(
            epoch_parts(parse_date_string("noon UTC").unwrap()).0,
            expected_noon_utc
        );
        assert_eq!(
            epoch_parts(parse_date_string("2020-01-02 noon UTC").unwrap()).0,
            days_from_civil(2020, 1, 2) * 86400 + 12 * 3600
        );
        assert_eq!(
            epoch_parts(parse_date_string("2020-01-02 midnight UTC").unwrap()).0,
            days_from_civil(2020, 1, 2) * 86400
        );
        let yest = local_time_parts(SystemTime::now() - Duration::from_secs(86_400));
        let p = parts("yesterday midnight");
        assert_eq!(
            (p.year, p.month, p.day, p.hour, p.minute, p.second),
            (yest.year, yest.month, yest.day, 0, 0, 0)
        );
        let tom = local_time_parts(SystemTime::now() + Duration::from_secs(86_400));
        let p = parts("tomorrow noon");
        assert_eq!(
            (p.year, p.month, p.day, p.hour, p.minute, p.second),
            (tom.year, tom.month, tom.day, 12, 0, 0)
        );
        let p = parts("next Monday noon");
        assert_eq!(p.wday, 1);
        assert_eq!((p.hour, p.minute, p.second), (12, 0, 0));
        // Date-only explicit numeric offsets resolve to midnight in that zone.
        assert_eq!(
            epoch_parts(parse_date_string("2020-01-02 +0800").unwrap()).0,
            days_from_civil(2020, 1, 2) * 86400 - 8 * 3600
        );
        assert_eq!(
            epoch_parts(parse_date_string("2020-01-02 -0500").unwrap()).0,
            days_from_civil(2020, 1, 2) * 86400 + 5 * 3600
        );
        assert_eq!(
            epoch_parts(parse_date_string("2020-01-02 +08:00").unwrap()).0,
            days_from_civil(2020, 1, 2) * 86400 - 8 * 3600
        );
        assert_eq!(
            epoch_parts(parse_date_string("Jan 2 2020 +0800").unwrap()).0,
            days_from_civil(2020, 1, 2) * 86400 - 8 * 3600
        );
        assert_eq!(
            epoch_parts(parse_date_string("20200102 +0800").unwrap()).0,
            days_from_civil(2020, 1, 2) * 86400 - 8 * 3600
        );
        // Month-leading dates: GNU reads a bare one/two-digit number as a
        // time of day in the current year, while comma forms take a
        // two-digit year with the POSIX 69/68 pivot.
        let cur_year = today.year;
        assert_eq!(ymdhms(&parts("Jan 2")), (cur_year, 1, 2, 0, 0, 0));
        assert_eq!(ymdhms(&parts("Jan 2 20")), (cur_year, 1, 2, 20, 0, 0));
        assert_eq!(ymdhms(&parts("Jan 2 5")), (cur_year, 1, 2, 5, 0, 0));
        assert_eq!(ymdhms(&parts("Jan 2 0:30")), (cur_year, 1, 2, 0, 30, 0));
        assert_eq!(ymdhms(&parts("Jan 2 3pm")), (cur_year, 1, 2, 15, 0, 0));
        assert_eq!(ymdhms(&parts("Jan 2 12am")), (cur_year, 1, 2, 0, 0, 0));
        assert_eq!(
            epoch_parts(parse_date_string("Jan 2 20 UTC").unwrap()).0,
            days_from_civil(cur_year, 1, 2) * 86400 + 20 * 3600
        );
        assert_eq!(
            epoch_parts(parse_date_string("Jan 2 20 +0800").unwrap()).0,
            days_from_civil(cur_year, 1, 2) * 86400 - 8 * 3600 + 20 * 3600
        );
        assert_eq!(ymdhms(&parts("Jan 2 2020 20")), (2020, 1, 2, 20, 0, 0));
        assert_eq!(ymdhms(&parts("Jan 2 20 2020")), (2020, 1, 2, 20, 0, 0));
        assert_eq!(ymdhms(&parts("Jan 2 5 2020")), (2020, 1, 2, 5, 0, 0));
        assert_eq!(ymdhms(&parts("Jan 2 20:30 2020")), (2020, 1, 2, 20, 30, 0));
        assert_eq!(ymdhms(&parts("Jan 2 3pm 2020")), (2020, 1, 2, 15, 0, 0));
        assert_eq!(ymdhms(&parts("Jan 2 5 12")), (2012, 1, 2, 5, 0, 0));
        assert_eq!(ymdhms(&parts("Jan 2, 20")), (2020, 1, 2, 0, 0, 0));
        assert_eq!(ymdhms(&parts("Jan 2, 68")), (2068, 1, 2, 0, 0, 0));
        assert_eq!(ymdhms(&parts("Jan 2, 69")), (1969, 1, 2, 0, 0, 0));
        assert_eq!(ymdhms(&parts("Jan 2, 20 12:00")), (2020, 1, 2, 12, 0, 0));
        #[cfg(unix)]
        assert_eq!(ymdhms(&parts("Jan 2, 202")), (202, 1, 2, 0, 0, 0));
        // Bare hour and compact HHMM after any date form (GNU behavior).
        assert_eq!(ymdhms(&parts("2020-01-02 20")), (2020, 1, 2, 20, 0, 0));
        assert_eq!(ymdhms(&parts("2020-01-02 0304")), (2020, 1, 2, 3, 4, 0));
        for bad in [
            "2020-02-30",
            "2019-02-29",
            "2020-13-01",
            "Jan 2 24",
            "Jan 2 99",
            "Jan 2 0am",
            "Jan 2, ",
            "Feb 29 2021",
            "2020-01-02 +2500",
            "2020-01-02 +0860",
            "Jan 2 20 12:00",
        ] {
            assert!(parse_date_string(bad).is_none(), "{bad}");
        }
        assert!(parse_date_string("2020-02-29").is_some());

        let now_s = epoch_parts(SystemTime::now()).0;
        let check_rel = |spec: &str, delta: i64| {
            let got = epoch_parts(parse_date_string(spec).unwrap()).0;
            let end = epoch_parts(SystemTime::now()).0;
            let lo = now_s + delta - 5;
            let hi = end + delta + 5;
            assert!(got >= lo && got <= hi, "{spec}: {got} outside {lo}..={hi}");
        };
        check_rel("now", 0);
        check_rel("today", 0);
        check_rel("yesterday", -86_400);
        check_rel("tomorrow", 86_400);
        check_rel("2 days ago", -2 * 86_400);
        check_rel("2 days", 2 * 86_400);
        check_rel("+2 days", 2 * 86_400);
        check_rel("-2 days", -2 * 86_400);
        check_rel("yesterday + 2 hours", -86_400 + 7_200);
        check_rel("today + 2 hours", 7_200);
        // GNU parse_datetime scopes `ago` to the immediately preceding item.
        check_rel("1 day 2 hours ago", 86_400 - 7_200);
        check_rel("next week", 7 * 86_400);
        check_rel("last week", -7 * 86_400);
        check_rel("2 fortnights", 28 * 86_400);
        check_rel("2 fortnights ago", -28 * 86_400);

        let now = SystemTime::now();
        let two_days_ago = now - Duration::from_secs(2 * 86_400);
        let p = parts("2 days ago 12:00");
        let base = local_time_parts(two_days_ago);
        assert_eq!(
            (p.year, p.month, p.day, p.hour, p.minute, p.second),
            (base.year, base.month, base.day, 12, 0, 0)
        );
        let yest = local_time_parts(now - Duration::from_secs(86_400));
        let p = parts("yesterday 12:00");
        assert_eq!(
            (p.year, p.month, p.day, p.hour, p.minute, p.second),
            (yest.year, yest.month, yest.day, 12, 0, 0)
        );

        let p = parts("Monday");
        assert_eq!(p.wday, 1);
        assert_eq!((p.hour, p.minute, p.second), (0, 0, 0));
        let mon_day = days_from_civil(p.year, p.month, p.day);
        let today = local_time_parts(SystemTime::now());
        let today_day = days_from_civil(today.year, today.month, today.day);
        assert!(mon_day >= today_day);
        let p = parts("next Monday");
        assert_eq!(p.wday, 1);
        let next_mon_day = days_from_civil(p.year, p.month, p.day);
        assert!(next_mon_day > today_day);
        assert_eq!(
            next_mon_day,
            if today.wday == 1 {
                mon_day + 7
            } else {
                mon_day
            }
        );
        let p = parts("last Monday");
        assert_eq!(p.wday, 1);
        let last_mon_day = days_from_civil(p.year, p.month, p.day);
        assert!(last_mon_day < today_day);
        assert_eq!(last_mon_day, mon_day - 7);
        let p = parts("last Friday 10:00");
        assert_eq!((p.wday, p.hour, p.minute), (5, 10, 0));
        let p = parts("next Monday 08:00");
        assert_eq!((p.wday, p.hour, p.minute), (1, 8, 0));
    }

    #[test]
    fn symbolic_perm_modes() {
        let same = |spec: &str| -> Option<u32> {
            let (file, dir) = parse_symbolic_modes(spec)?;
            assert_eq!(file, dir, "non-dir/dir masks differ for {spec}");
            Some(file)
        };
        assert_eq!(same("u=rw"), Some(0o600));
        assert_eq!(same("u=rw,g=r,o=r"), Some(0o644));
        assert_eq!(same("a=r"), Some(0o444));
        assert_eq!(same("u+w"), Some(0o200));
        assert_eq!(same("go+x"), Some(0o011));
        assert_eq!(same("u+s"), Some(0o4000));
        assert_eq!(same("+t"), Some(0o1000));
        assert_eq!(same("u=rwx,g=rx,o="), Some(0o750));
        assert_eq!(same("u=rw,g=u,o=u"), Some(0o666));
        assert_eq!(same("u=rw,o=u"), Some(0o606));
        assert_eq!(same("u=rwx,g=rwX"), Some(0o770));
        assert_eq!(same("a=rwxX"), Some(0o777));
        assert_eq!(same("u=rw,g=o"), Some(0o600));
        assert_eq!(same("u=g"), Some(0o000));
        assert_eq!(parse_symbolic_modes("a=X"), Some((0o000, 0o111)));
        assert_eq!(parse_symbolic_modes("u+X"), Some((0o000, 0o100)));
        assert!(same("u+q").is_none());
        assert!(same("").is_none());
        assert!(same("u+,").is_none());
    }

    #[test]
    fn parse_size_units() {
        assert_eq!(split_size_unit("10k").unwrap().1, SizeUnit::KiB);
        assert_eq!(split_size_unit("5").unwrap().1, SizeUnit::Blocks512);
        assert_eq!(split_size_unit("3M").unwrap().1, SizeUnit::MiB);
        assert!(split_size_unit("10Z").is_err());
    }

    #[test]
    fn cmp_prefix() {
        assert_eq!(parse_cmp_prefix("+3").unwrap(), (Cmp::Greater, "3"));
        assert_eq!(parse_cmp_prefix("-3").unwrap(), (Cmp::Less, "3"));
        assert_eq!(parse_cmp_prefix("3").unwrap(), (Cmp::Equal, "3"));
    }

    #[test]
    fn ls_timestamp_window_error_text_and_quoting() {
        assert!(ls_is_recent(1_000_000, 1_000_000));
        // 6*30 days into the past is inclusive; one second older is a year.
        assert!(ls_is_recent(1_000_000 - 15_552_000, 1_000_000));
        assert!(!ls_is_recent(1_000_000 - 15_552_001, 1_000_000));
        // Up to one hour in the future still shows HH:MM.
        assert!(ls_is_recent(1_000_000 + 3_600, 1_000_000));
        assert!(!ls_is_recent(1_000_000 + 3_601, 1_000_000));

        let e = io::Error::from_raw_os_error(2);
        let text = gnu_error_text(&e);
        assert!(!text.contains("os error"), "{text}");
        assert!(!text.is_empty());
        #[cfg(unix)]
        assert_eq!(text, "No such file or directory");
        assert_eq!(quote_err_filename(b"f"), "'f'");
        assert_eq!(quote_err_filename(b"a b'c"), "'a b\\'c'");
        assert_eq!(quote_err_filename(b"a\\b"), "'a\\\\b'");
        assert_eq!(quote_err_filename(b"a\tb"), "'a\\tb'");
        assert_eq!(quote_err_filename(b"a\nb"), "'a\\nb'");
        assert_eq!(quote_err_filename(b"a\xffb"), "'a\\377b'");
        assert_eq!(quote_err_filename(b"d\xfeb"), "'d\\376b'");
    }

    #[test]
    fn ok_answer_first_char_matches_gnulib_yesno() {
        for yes in [&b"y\n"[..], b"Y\n", b"yes\n", b"yolo", b"y"] {
            assert!(ok_answer_accepts(yes), "{:?}", String::from_utf8_lossy(yes));
        }
        for no in [&b"n\n"[..], b"no\n", b" y\n", b"\ny\n", b""] {
            assert!(!ok_answer_accepts(no), "{:?}", String::from_utf8_lossy(no));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn device_major_minor_encoding() {
        assert_eq!(dev_major_minor(0x0103), (1, 3)); // /dev/null
        assert_eq!(dev_major_minor(0x0ae5), (10, 229)); // /dev/fuse
        assert_eq!(dev_major_minor(0x88_00), (136, 0)); // /dev/pts/0 pts major
        let high = (0x3u64 << 8) | (0x1000u64 << 32) | 0x45;
        assert_eq!(dev_major_minor(high), (0x1003, 0x45));
        let (maj, min) = rdev_major_minor(0x0103);
        assert_eq!((maj, min), (1, 3));
    }
}
