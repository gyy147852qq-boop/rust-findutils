//! `find` — expression parser, evaluator and directory walker.
//!
//! Compatible subset of GNU findutils' `find`, implemented without external crates.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufRead, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::glob::{wildcard_match, Case};
use crate::regexlite::Regex;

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
    pub plus: bool,
    pub dir: bool,
    pub ok: bool,
    pending: RefCell<Vec<String>>,
    pending_dir: RefCell<Option<PathBuf>>,
    pending_bytes: Cell<usize>,
}

#[derive(Debug)]
pub enum Leaf {
    Name {
        pat: String,
        case: Case,
    },
    Path {
        pat: String,
        case: Case,
    },
    LName {
        pat: String,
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
        n: i64,
    },
    Newer {
        field: TimeField,
        reference: SystemTime,
    },
    Uid(Cmp, i64),
    Gid(Cmp, i64),
    User(String),
    Group(String),
    Nouser,
    Nogroup,
    Perm {
        mode: u32,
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
    Printf(String),
    Fprint {
        file: String,
        nul: bool,
    },
    Fprintf {
        file: String,
        format: String,
    },
    Ls,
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

struct ParserState {
    tokens: Vec<String>,
    pos: usize,
    cfg: FindConfig,
}

impl ParserState {
    fn peek(&self) -> Option<&str> {
        self.tokens.get(self.pos).map(|s| s.as_str())
    }
    fn next(&mut self) -> Option<String> {
        let t = self.tokens.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }
    fn take_arg(&mut self, pred: &str) -> Result<String, String> {
        self.next()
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
        if tok == "-fstype" {
            let _ = self.take_arg(&tok)?;
            return Ok(Expr::Leaf(Leaf::False));
        }

        if !tok.starts_with('-') {
            return Err(format!("paths must precede expression: `{tok}'"));
        }

        let leaf = match tok.as_str() {
            "-name" | "-iname" => {
                let pat = self.take_arg(&tok)?;
                let case = if tok == "-iname" {
                    Case::Insensitive
                } else {
                    Case::Sensitive
                };
                Leaf::Name { pat, case }
            }
            "-path" | "-wholename" | "-ipath" | "-iwholename" => {
                let pat = self.take_arg(&tok)?;
                let case = if tok.starts_with("-i") {
                    Case::Insensitive
                } else {
                    Case::Sensitive
                };
                Leaf::Path { pat, case }
            }
            "-lname" | "-ilname" => {
                let pat = self.take_arg(&tok)?;
                let case = if tok == "-ilname" {
                    Case::Insensitive
                } else {
                    Case::Sensitive
                };
                Leaf::LName { pat, case }
            }
            "-regex" | "-iregex" => {
                let pat = self.take_arg(&tok)?;
                let re = Regex::new(&pat, tok == "-iregex")?;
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
                let n: i64 = rest
                    .parse()
                    .map_err(|_| format!("invalid argument `{spec}' to `{tok}'"))?;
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
            "-newer" | "-anewer" | "-cnewer" => {
                let f = self.take_arg(&tok)?;
                let meta = fs::metadata(&f).map_err(|e| format!("'{f}': {e}"))?;
                let t = file_time(
                    &meta,
                    match tok.as_str() {
                        "-anewer" => TimeField::Access,
                        "-cnewer" => TimeField::Change,
                        _ => TimeField::Modify,
                    },
                )
                .unwrap_or(UNIX_EPOCH);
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
            "-user" => Leaf::User(self.take_arg(&tok)?),
            "-group" => Leaf::Group(self.take_arg(&tok)?),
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
                let (kind, digits) = if let Some(r) = spec.strip_prefix('-') {
                    (PermKind::All, r)
                } else if let Some(r) = spec.strip_prefix('/') {
                    (PermKind::Any, r)
                } else if let Some(r) = spec.strip_prefix('+') {
                    (PermKind::Any, r)
                } else {
                    (PermKind::Exact, spec.as_str())
                };
                let mode =
                    u32::from_str_radix(digits, 8).map_err(|_| format!("invalid mode `{spec}'"))?;
                Leaf::Perm { mode, kind }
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
                let f = self.take_arg(&tok)?;
                let meta = fs::metadata(&f).map_err(|e| format!("'{f}': {e}"))?;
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
            "-delete" => Leaf::Delete,
            "-printf" => Leaf::Printf(self.take_arg(&tok)?),
            "-fprint" => Leaf::Fprint {
                file: self.take_arg(&tok)?,
                nul: false,
            },
            "-fprint0" => Leaf::Fprint {
                file: self.take_arg(&tok)?,
                nul: true,
            },
            "-fprintf" => {
                let file = self.take_arg(&tok)?;
                let format = self.take_arg(&tok)?;
                Leaf::Fprintf { file, format }
            }
            "-prune" => Leaf::Prune,
            "-quit" => Leaf::Quit,
            "-exec" | "-execdir" | "-ok" | "-okdir" => {
                let dir = tok.ends_with("dir");
                let ok = tok.starts_with("-ok");
                let mut template: Vec<String> = Vec::new();
                let mut plus = false;
                loop {
                    let a = self
                        .next()
                        .ok_or_else(|| format!("missing argument to `{tok}'"))?;
                    if a == ";" {
                        break;
                    }
                    if a == "+" {
                        if template.last().map(|s| s.as_str()) != Some("{}") {
                            return Err(format!(
                                "only one instance of {{}} is supported with `{tok} ... +'"
                            ));
                        }
                        plus = true;
                        break;
                    }
                    template.push(a);
                }
                if template.is_empty() {
                    return Err(format!("missing command for `{tok}'"));
                }
                Leaf::Exec(ExecAction {
                    template,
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
    let mode = unix_mode(meta);
    let mut s = String::with_capacity(10);
    s.push(type_char(meta));
    let rwx = |bits: u32, out: &mut String| {
        out.push(if bits & 0o4 != 0 { 'r' } else { '-' });
        out.push(if bits & 0o2 != 0 { 'w' } else { '-' });
        out.push(if bits & 0o1 != 0 { 'x' } else { '-' });
    };
    rwx((mode >> 6) & 7, &mut s);
    rwx((mode >> 3) & 7, &mut s);
    rwx(mode & 7, &mut s);
    s
}

fn char_len(s: &str) -> usize {
    s.chars().count()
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
    depth: usize,
    lstat: Metadata,
    followed: RefCell<Option<Option<Metadata>>>,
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

pub struct Ctx {
    cfg: FindConfig,
    pub had_error: Cell<bool>,
    pub quit: Cell<bool>,
    pruned: Cell<bool>,
    current: RefCell<Option<Current>>,
    out: RefCell<BufWriter<io::Stdout>>,
    files: RefCell<HashMap<String, File>>,
    now: SystemTime,
    roots: Vec<String>,
}

impl Ctx {
    fn report(&self, path: &str, err: &io::Error) {
        self.had_error.set(true);
        let _ = writeln!(io::stderr(), "find: '{path}': {err}");
    }

    fn write_out(&self, bytes: &[u8]) {
        let mut out = self.out.borrow_mut();
        if out.write_all(bytes).is_err() {
            self.had_error.set(true);
        }
    }

    fn write_file(&self, name: &str, bytes: &[u8]) {
        let mut files = self.files.borrow_mut();
        if !files.contains_key(name) {
            match OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(name)
            {
                Ok(f) => {
                    files.insert(name.to_string(), f);
                }
                Err(e) => {
                    self.had_error.set(true);
                    let _ = writeln!(io::stderr(), "find: '{name}': {e}");
                    return;
                }
            }
        }
        if let Some(f) = files.get_mut(name) {
            if f.write_all(bytes).is_err() {
                self.had_error.set(true);
            }
        }
    }

    fn flush_files(&self) {
        for f in self.files.borrow_mut().values_mut() {
            let _ = f.flush();
        }
    }
}

/// Entry point for the `find` binary. Returns the process exit code.
pub fn run(args: Vec<String>) -> i32 {
    let posixly_correct = std::env::var_os("POSIXLY_CORRECT").is_some();
    let mut cfg = FindConfig {
        posixly_correct,
        ..FindConfig::default()
    };
    let mut roots: Vec<String> = Vec::new();
    let mut i = 0;
    // Leading options (-H/-L/-P/-O/-D).
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "-H" => {
                cfg.follow = Follow::Args;
                i += 1;
            }
            "-L" => {
                cfg.follow = Follow::Always;
                i += 1;
            }
            "-P" => {
                cfg.follow = Follow::Never;
                i += 1;
            }
            "-D" => {
                i += 2;
            }
            "-files0-from" => {
                if i + 1 >= args.len() {
                    let _ = writeln!(io::stderr(), "find: missing argument to `-files0-from'");
                    return 1;
                }
                cfg.files0_from = Some(args[i + 1].clone());
                i += 2;
            }
            s if s.starts_with("-O") => {
                i += 1;
            }
            _ => break,
        }
    }
    // Paths: everything until first expression token.
    while i < args.len() {
        let a = &args[i];
        if a == "-" || a.is_empty() {
            break;
        }
        if a.starts_with('-') || a == "(" || a == "!" || a == ")" || a == "," {
            break;
        }
        roots.push(a.clone());
        i += 1;
    }
    let expr_tokens: Vec<String> = args[i..].to_vec();
    if expr_tokens.is_empty() {
        if roots.is_empty() {
            // `find` with no args: list "." recursively like GNU.
        }
        if cfg.files0_from.is_none() {
            // default expression -print
        }
    }

    let mut p = ParserState {
        tokens: expr_tokens,
        pos: 0,
        cfg,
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
            p.tokens[p.pos]
        );
        return 1;
    }
    let mut cfg = p.cfg;
    let mut expr = expr;
    if !expr.has_action() {
        expr = Expr::And(
            Box::new(expr),
            Box::new(Expr::Leaf(Leaf::Print { nul: false })),
        );
    }
    if expr.uses_delete() {
        cfg.depth_first = true;
    }
    if roots.is_empty() && cfg.files0_from.is_none() {
        roots.push(".".to_string());
    }

    if let Some(source) = &cfg.files0_from {
        let data = if source == "-" {
            let mut buf = Vec::new();
            if let Err(e) = io::stdin().read_to_end(&mut buf) {
                let _ = writeln!(io::stderr(), "find: -: {e}");
                return 1;
            }
            buf
        } else {
            match fs::read(source) {
                Ok(b) => b,
                Err(e) => {
                    let _ = writeln!(io::stderr(), "find: '{source}': {e}");
                    return 1;
                }
            }
        };
        for chunk in data.split(|&b| b == 0) {
            if !chunk.is_empty() {
                roots.push(String::from_utf8_lossy(chunk).into_owned());
            }
        }
    }

    let now = if cfg.daystart {
        // Truncate `now` to the start of the current UTC day (approximation).
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        UNIX_EPOCH + std::time::Duration::from_secs(secs - secs % 86400)
    } else {
        SystemTime::now()
    };

    let ctx = Ctx {
        cfg,
        had_error: Cell::new(false),
        quit: Cell::new(false),
        pruned: Cell::new(false),
        current: RefCell::new(None),
        out: RefCell::new(BufWriter::new(io::stdout())),
        files: RefCell::new(HashMap::new()),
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
    let _ = ctx.out.borrow_mut().flush();
    if ctx.had_error.get() {
        1
    } else {
        0
    }
}

fn walk_root(ctx: &Ctx, expr: &Expr, root: &str, follow_arg: bool) {
    let path = PathBuf::from(root);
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
        root.to_string(),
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
                                ctx.report(&display, &e);
                            }
                            continue;
                        }
                    };
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    let child_path = entry.path();
                    let child_display = join_display(&display, &name_str);
                    let child_lstat = match fs::symlink_metadata(&child_path) {
                        Ok(m) => m,
                        Err(e) => {
                            if !ctx.cfg.ignore_readdir_race {
                                ctx.report(&child_display, &e);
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
                        depth + 1,
                        child_lstat,
                        child_descend,
                        root_dev,
                    );
                }
            }
            Err(e) => {
                if !ctx.cfg.ignore_readdir_race {
                    ctx.report(&display, &e);
                }
            }
        }
    }

    if ctx.cfg.depth_first && !ctx.quit.get() && depth >= ctx.cfg.min_depth {
        // Children have cleared `ctx.current`; restore this directory's entry.
        *ctx.current.borrow_mut() = Some(Current {
            path,
            display,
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
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| cur.display.clone());
            wildcard_match(pat, &name, *case)
        }
        Leaf::Path { pat, case } => wildcard_match(pat, &cur.display, *case),
        Leaf::LName { pat, case } => {
            if cur.lstat.file_type().is_symlink() {
                match fs::read_link(&cur.path) {
                    Ok(t) => wildcard_match(pat, &t.to_string_lossy(), *case),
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
            let delta = secs_between(t, ctx.now);
            let unit: i128 = if *minutes { 60 } else { 86400 };
            let q = delta.div_euclid(unit);
            cmp.apply(q, *n as i128)
        }
        Leaf::Newer { field, reference } => {
            let m = cur.meta(&ctx.cfg);
            match file_time(&m, *field) {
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
        Leaf::User(name) => {
            let m = cur.meta(&ctx.cfg);
            let _ = m;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                // Numeric uid only (no libc passwd lookups in this zero-dependency build).
                name.parse::<u32>().map(|v| v == m.uid()).unwrap_or(false)
            }
            #[cfg(not(unix))]
            {
                let _ = name;
                false
            }
        }
        Leaf::Group(name) => {
            let m = cur.meta(&ctx.cfg);
            let _ = m;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                name.parse::<u32>().map(|v| v == m.gid()).unwrap_or(false)
            }
            #[cfg(not(unix))]
            {
                let _ = name;
                false
            }
        }
        Leaf::Nouser | Leaf::Nogroup => false,
        Leaf::Perm { mode, kind } => {
            let m = cur.meta(&ctx.cfg);
            let fmode = unix_mode(&m);
            match kind {
                PermKind::Exact => fmode == *mode,
                PermKind::All => (fmode & *mode) == *mode,
                PermKind::Any => *mode == 0 || (fmode & *mode) != 0,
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
            let mut bytes = cur.display.as_bytes().to_vec();
            bytes.push(if *nul { 0 } else { b'\n' });
            ctx.write_out(&bytes);
            true
        }
        Leaf::Printf(fmt) => {
            let s = format_entry(fmt, ctx, cur);
            ctx.write_out(s.as_bytes());
            true
        }
        Leaf::Fprint { file, nul } => {
            let mut bytes = cur.display.as_bytes().to_vec();
            bytes.push(if *nul { 0 } else { b'\n' });
            ctx.write_file(file, &bytes);
            true
        }
        Leaf::Fprintf { file, format } => {
            let s = format_entry(format, ctx, cur);
            ctx.write_file(file, s.as_bytes());
            true
        }
        Leaf::Ls => {
            let s = format_ls(ctx, cur);
            ctx.write_out(s.as_bytes());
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
                    let _ = writeln!(io::stderr(), "find: cannot delete '{}': {e}", cur.display);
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

fn secs_between(earlier: SystemTime, later: SystemTime) -> i128 {
    match later.duration_since(earlier) {
        Ok(d) => d.as_secs() as i128,
        Err(e) => -(e.duration().as_secs() as i128),
    }
}

fn eval_exec(act: &ExecAction, ctx: &Ctx, cur: &Current) -> bool {
    if act.plus {
        let target = if act.dir {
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
            format!(
                "./{}",
                cur.path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            )
        } else {
            cur.display.clone()
        };
        {
            let mut pending = act.pending.borrow_mut();
            pending.push(target.clone());
            act.pending_bytes
                .set(act.pending_bytes.get() + target.len() + 1);
        }
        if act.pending_bytes.get() > 100_000 {
            flush_exec(ctx, act);
        }
        true
    } else {
        let mut args = Vec::with_capacity(act.template.len());
        for t in &act.template {
            if act.dir {
                let base = cur
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let rep = format!("./{base}");
                args.push(t.replace("{}", &rep));
            } else {
                args.push(t.replace("{}", &cur.display));
            }
        }
        if act.ok && !confirm_ok(&args) {
            return false;
        }
        let mut cmd = Command::new(&args[0]);
        cmd.args(&args[1..]).stdin(Stdio::null());
        if act.dir {
            let parent = cur
                .path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."));
            cmd.current_dir(parent);
        }
        match cmd.status() {
            Ok(st) => st.success(),
            Err(e) => {
                ctx.had_error.set(true);
                let _ = writeln!(io::stderr(), "find: '{}': {e}", args[0]);
                false
            }
        }
    }
}

fn confirm_ok(args: &[String]) -> bool {
    let mut prompt = String::from("< ");
    prompt.push_str(&args[0]);
    for a in &args[1..] {
        prompt.push(' ');
        prompt.push_str(a);
    }
    prompt.push_str(" ... ");
    prompt.push_str(&args[0]);
    for a in &args[1..] {
        prompt.push(' ');
        prompt.push_str(a);
    }
    prompt.push_str(" > ? ");
    let _ = write!(io::stderr(), "{prompt}");
    let _ = io::stderr().flush();
    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim(), "y" | "Y")
}

pub fn flush_exec(ctx: &Ctx, act: &ExecAction) {
    let pending: Vec<String> = std::mem::take(&mut *act.pending.borrow_mut());
    if pending.is_empty() {
        *act.pending_dir.borrow_mut() = None;
        return;
    }
    act.pending_bytes.set(0);
    let mut args: Vec<String> = Vec::new();
    for t in &act.template {
        if t == "{}" {
            continue; // placeholder replaced by the batch below
        }
        args.push(t.clone());
    }
    args.extend(pending);
    if act.ok && !confirm_ok(&args) {
        *act.pending_dir.borrow_mut() = None;
        return;
    }
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]).stdin(Stdio::null());
    if let Some(dir) = act.pending_dir.borrow_mut().take() {
        cmd.current_dir(dir);
    }
    match cmd.status() {
        Ok(st) => {
            if !st.success() {
                ctx.had_error.set(true);
            }
        }
        Err(e) => {
            ctx.had_error.set(true);
            let _ = writeln!(io::stderr(), "find: '{}': {e}", args[0]);
        }
    }
}

struct TmParts {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    epoch: i64,
}

fn system_time_parts(t: SystemTime) -> TmParts {
    let dur = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = dur.as_secs() as i64;
    // Civil-from-days algorithm (Howard Hinnant), UTC.
    let days = secs.div_euclid(86400);
    let sod = secs.rem_euclid(86400);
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
    TmParts {
        year,
        month: m as u32,
        day: d as u32,
        hour: (sod / 3600) as u32,
        minute: ((sod % 3600) / 60) as u32,
        second: (sod % 60) as u32,
        epoch: secs,
    }
}

fn format_entry(fmt: &str, ctx: &Ctx, cur: &Current) -> String {
    let mut out = String::new();
    let chars: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            i += 1;
            if i >= chars.len() {
                break;
            }
            match chars[i] {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                '0' => out.push('\0'),
                'a' => out.push('\x07'),
                'b' => out.push('\x08'),
                'f' => out.push('\x0c'),
                'v' => out.push('\x0b'),
                '\\' => out.push('\\'),
                'c' => break,
                d if ('0'..='7').contains(&d) => {
                    let mut val = d.to_digit(8).unwrap();
                    let mut count = 1;
                    while count < 3 && i + 1 < chars.len() && ('0'..='7').contains(&chars[i + 1]) {
                        i += 1;
                        val = val * 8 + chars[i].to_digit(8).unwrap();
                        count += 1;
                    }
                    if let Some(ch) = char::from_u32(val) {
                        out.push(ch);
                    }
                }
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            i += 1;
            continue;
        }
        if c != '%' {
            out.push(c);
            i += 1;
            continue;
        }
        i += 1;
        if i >= chars.len() {
            break;
        }
        // Skip flags and field width.
        while i < chars.len()
            && (chars[i].is_ascii_digit()
                || chars[i] == '-'
                || chars[i] == '+'
                || chars[i] == '#'
                || chars[i] == '0'
                || chars[i] == ' ')
        {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let d = chars[i];
        let meta = cur.meta(&ctx.cfg);
        match d {
            '%' => out.push('%'),
            'p' => out.push_str(&cur.display),
            'f' => out.push_str(
                cur.path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .as_deref()
                    .unwrap_or(&cur.display),
            ),
            'h' => {
                let h = cur
                    .path
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let h = if h.is_empty() { ".".to_string() } else { h };
                out.push_str(&h);
            }
            'P' => {
                let s = strip_root(&cur.display, &ctx.roots);
                out.push_str(&s);
            }
            's' => out.push_str(&meta.len().to_string()),
            'm' => out.push_str(&format!("{:o}", unix_mode(&meta))),
            'M' => out.push_str(&mode_string(&meta)),
            'y' => out.push(type_char(&meta)),
            'Y' => {
                if cur.lstat.file_type().is_symlink() {
                    match fs::metadata(&cur.path) {
                        Ok(m) => out.push(type_char(&m)),
                        Err(_) => out.push('N'),
                    }
                } else {
                    out.push(type_char(&meta));
                }
            }
            'l' => {
                if cur.lstat.file_type().is_symlink() {
                    if let Ok(t) = fs::read_link(&cur.path) {
                        out.push_str(&t.to_string_lossy());
                    }
                }
            }
            'd' => out.push_str(&cur.depth.to_string()),
            'i' => {
                let (_, ino) = dev_ino(&meta);
                out.push_str(&ino.to_string());
            }
            'n' => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    out.push_str(&meta.nlink().to_string());
                }
                #[cfg(not(unix))]
                {
                    out.push('1');
                }
            }
            'b' | 'k' => {
                let blocks = meta.len().div_ceil(512);
                let v = if d == 'k' {
                    meta.len().div_ceil(1024)
                } else {
                    blocks
                };
                out.push_str(&v.to_string());
            }
            'u' | 'g' => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    out.push_str(&(if d == 'u' { meta.uid() } else { meta.gid() }).to_string());
                }
                #[cfg(not(unix))]
                {
                    let _ = &meta;
                    out.push('0');
                }
            }
            'T' | 'A' | 'C' => {
                i += 1;
                if i >= chars.len() {
                    break;
                }
                let field = match d {
                    'T' => TimeField::Modify,
                    'A' => TimeField::Access,
                    _ => TimeField::Change,
                };
                let t = file_time(&meta, field).unwrap_or(UNIX_EPOCH);
                let parts = system_time_parts(t);
                let sub = chars[i];
                match sub {
                    '@' => {
                        let dur = t.duration_since(UNIX_EPOCH).unwrap_or_default();
                        out.push_str(&format!("{}.{:06}", dur.as_secs(), dur.subsec_micros()));
                    }
                    'Y' => out.push_str(&format!("{:04}", parts.year)),
                    'm' => out.push_str(&format!("{:02}", parts.month)),
                    'd' => out.push_str(&format!("{:02}", parts.day)),
                    'H' => out.push_str(&format!("{:02}", parts.hour)),
                    'M' => out.push_str(&format!("{:02}", parts.minute)),
                    'S' => out.push_str(&format!("{:02}", parts.second)),
                    'a' => out.push_str(&weekday_abbr(parts.epoch)),
                    'b' => out.push_str(&month_abbr(parts.month)),
                    'j' => out.push_str(&format!(
                        "{:03}",
                        day_of_year(parts.year, parts.month, parts.day)
                    )),
                    'F' => out.push_str(&format!(
                        "{:04}-{:02}-{:02}",
                        parts.year, parts.month, parts.day
                    )),
                    'T' => out.push_str(&format!(
                        "{:02}:{:02}:{:02}",
                        parts.hour, parts.minute, parts.second
                    )),
                    other => {
                        out.push('%');
                        out.push(d);
                        out.push(other);
                    }
                }
            }
            other => {
                out.push('%');
                out.push(other);
            }
        }
        i += 1;
    }
    out
}

fn strip_root(display: &str, roots: &[String]) -> String {
    for r in roots {
        if let Some(rest) = display.strip_prefix(r.as_str()) {
            let rest = rest
                .trim_start_matches(std::path::MAIN_SEPARATOR)
                .trim_start_matches('/');
            if display.len() == r.len() {
                return ".".to_string();
            }
            return rest.to_string();
        }
    }
    display.to_string()
}

fn weekday_abbr(epoch_secs: i64) -> String {
    // 1970-01-01 was a Thursday (index 4 with Sunday = 0).
    let idx = (epoch_secs.div_euclid(86400) + 4).rem_euclid(7) as usize;
    ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][idx].to_string()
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

fn format_ls(ctx: &Ctx, cur: &Current) -> String {
    let meta = cur.meta(&ctx.cfg);
    let (_, ino) = dev_ino(&meta);
    let blocks = meta.len().div_ceil(512);
    let mt = meta.modified().ok().map(system_time_parts);
    let date = match mt {
        Some(p) => format!(
            "{} {:>2} {:02}:{:02}",
            month_abbr(p.month),
            p.day,
            p.hour,
            p.minute
        ),
        None => "??? ?? ??:??".to_string(),
    };
    let (uid, gid) = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            (meta.uid(), meta.gid())
        }
        #[cfg(not(unix))]
        {
            (0u32, 0u32)
        }
    };
    let mut s = format!(
        "{:>7} {:>6} {} {:>3} {:>5} {:>5} {:>8} {} {}",
        ino,
        blocks,
        mode_string(&meta),
        {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                meta.nlink()
            }
            #[cfg(not(unix))]
            {
                1u64
            }
        },
        uid,
        gid,
        meta.len(),
        date,
        cur.display
    );
    if cur.lstat.file_type().is_symlink() {
        if let Ok(t) = fs::read_link(&cur.path) {
            s.push_str(" -> ");
            s.push_str(&t.to_string_lossy());
        }
    }
    s.push('\n');
    let _ = char_len(&s);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_parts_epoch() {
        let p = system_time_parts(UNIX_EPOCH);
        assert_eq!((p.year, p.month, p.day), (1970, 1, 1));
        assert_eq!(weekday_abbr(0), "Thu");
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
}
