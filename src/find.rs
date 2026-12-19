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
    pending: RefCell<Vec<OsString>>,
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
    User(u32),
    Group(u32),
    Nouser,
    Nogroup,
    Fstype(String),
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
fn strip_root_raw<'a>(raw: &'a [u8], roots: &[String]) -> &'a [u8] {
    for r in roots {
        let rb = r.as_bytes();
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
const USAGE: &str = "\
Usage: find [-H] [-L] [-P] [-D debugopts] [-Olevel] [path...] [expression]

Default path is the current directory; default expression is -print.
Expression may consist of: operators, options, tests, and actions.

Operators (decreasing precedence; -and is implicit where no others are given):
      ( EXPR )   ! EXPR   -not EXPR   EXPR1 -a EXPR2   EXPR1 -and EXPR2
      EXPR1 -o EXPR2   EXPR1 -or EXPR2   EXPR1 , EXPR2

Positional options (always true): -daystart -follow -regextype

Normal options (always true, specified before other expressions):
      -depth --help -maxdepth LEVELS -mindepth LEVELS -mount -noleaf
      --version -xdev -ignore_readdir_race -noignore_readdir_race

Tests (N can be +N or -N or N):
      -atime N -ctime N -mtime N -amin N -cmin N -mmin N
      -empty -executable -false -fstype TYPE -gid N -group NAME
      -ilname PATTERN -iname PATTERN -inum N -ipath PATTERN -iregex PATTERN
      -links N -lname PATTERN -name PATTERN -newer FILE -nogroup -nouser
      -path PATTERN -perm [-/]MODE -readable -regex PATTERN -samefile FILE
      -size N[cwbkMG] -true -type [bcdpflsD] -uid N -user NAME -writable

Actions:
      -delete -exec COMMAND ; -exec COMMAND {} + -execdir COMMAND ;
      -execdir COMMAND {} + -fls FILE -fprint FILE -fprint0 FILE
      -fprintf FILE FORMAT -ls -ok COMMAND ; -okdir COMMAND ;
      -print -print0 -printf FORMAT -prune -quit

Exit status: 0 success; 1 an error occurred.";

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
            "--version" => {
                println!("find (rust-findutils) {}", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            "--help" => {
                println!("{USAGE}");
                return 0;
            }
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
        root.as_bytes().to_vec(),
        root.as_bytes().to_vec(),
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
                                ctx.report(&display, &e);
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
            filesystem_type(&m) == *ty
        }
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
            .template
            .iter()
            .map(|t| subst_template(t, &dir_raw))
            .collect();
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
                let _ = writeln!(io::stderr(), "find: '{}': {e}", args[0].to_string_lossy());
                false
            }
        }
    }
}

/// Replace every `{}` in a template argument with raw path bytes.
fn subst_template(t: &str, raw: &[u8]) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let tb = t.as_bytes();
        let mut out = Vec::with_capacity(tb.len() + raw.len());
        let mut i = 0;
        while i < tb.len() {
            if tb[i] == b'{' && i + 1 < tb.len() && tb[i + 1] == b'}' {
                out.extend_from_slice(raw);
                i += 2;
            } else {
                out.push(tb[i]);
                i += 1;
            }
        }
        OsString::from_vec(out)
    }
    #[cfg(not(unix))]
    {
        let rep = String::from_utf8_lossy(raw);
        OsString::from(t.replace("{}", &rep))
    }
}

fn confirm_ok(args: &[OsString]) -> bool {
    let rendered: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let line = rendered.join(" ");
    let prompt = format!("< {line} ... {line} > ? ");
    let _ = write!(io::stderr(), "{prompt}");
    let _ = io::stderr().flush();
    let mut answer = String::new();
    if io::stdin().lock().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim(), "y" | "Y")
}

pub fn flush_exec(ctx: &Ctx, act: &ExecAction) {
    let pending: Vec<OsString> = std::mem::take(&mut *act.pending.borrow_mut());
    if pending.is_empty() {
        *act.pending_dir.borrow_mut() = None;
        return;
    }
    act.pending_bytes.set(0);
    let mut args: Vec<OsString> = Vec::new();
    for t in &act.template {
        if t == "{}" {
            continue; // placeholder replaced by the batch below
        }
        args.push(OsString::from(t));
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
            let _ = writeln!(io::stderr(), "find: '{}': {e}", args[0].to_string_lossy());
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

fn format_entry(fmt: &str, ctx: &Ctx, cur: &Current) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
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
                'n' => out.push(b'\n'),
                't' => out.push(b'\t'),
                'r' => out.push(b'\r'),
                '0' => out.push(0),
                'a' => out.push(0x07),
                'b' => out.push(0x08),
                'f' => out.push(0x0c),
                'v' => out.push(0x0b),
                '\\' => out.push(b'\\'),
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
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                }
                other => {
                    out.push(b'\\');
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
                }
            }
            i += 1;
            continue;
        }
        if c != '%' {
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            i += 1;
            continue;
        }
        i += 1;
        if i >= chars.len() {
            break;
        }
        // Parse flags, field width and precision: %[flags][width][.precision]d
        let mut spec = FmtSpec::default();
        loop {
            match chars.get(i) {
                Some('-') => {
                    spec.left = true;
                    i += 1;
                }
                Some('+') => {
                    spec.plus = true;
                    i += 1;
                }
                Some(' ') => {
                    spec.space = true;
                    i += 1;
                }
                Some('#') => {
                    spec.alt = true;
                    i += 1;
                }
                Some('0') => {
                    spec.zero = true;
                    i += 1;
                }
                _ => break,
            }
        }
        let mut width_digits = String::new();
        while let Some(d) = chars.get(i) {
            if d.is_ascii_digit() {
                width_digits.push(*d);
                i += 1;
            } else {
                break;
            }
        }
        if !width_digits.is_empty() {
            spec.width = width_digits.parse().ok();
        }
        if chars.get(i) == Some(&'.') {
            i += 1;
            let mut prec_digits = String::new();
            while let Some(d) = chars.get(i) {
                if d.is_ascii_digit() {
                    prec_digits.push(*d);
                    i += 1;
                } else {
                    break;
                }
            }
            spec.prec = Some(prec_digits.parse().unwrap_or(0));
        }
        if i >= chars.len() {
            break;
        }
        let d = chars[i];
        let meta = cur.meta(&ctx.cfg);
        match d {
            '%' => out.push(b'%'),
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
                let ty = filesystem_type(&meta);
                push_string_field(&mut out, ty.as_bytes(), &spec);
            }
            'H' => push_string_field(&mut out, &cur.start, &spec),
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
                let val: Option<String> = match sub {
                    '@' => {
                        let dur = t.duration_since(UNIX_EPOCH).unwrap_or_default();
                        Some(format!("{}.{:06}", dur.as_secs(), dur.subsec_micros()))
                    }
                    'Y' => Some(format!("{:04}", parts.year)),
                    'm' => Some(format!("{:02}", parts.month)),
                    'd' => Some(format!("{:02}", parts.day)),
                    'H' => Some(format!("{:02}", parts.hour)),
                    'M' => Some(format!("{:02}", parts.minute)),
                    'S' => Some(format!("{:02}", parts.second)),
                    'a' => Some(weekday_abbr(parts.epoch)),
                    'b' => Some(month_abbr(parts.month)),
                    'j' => Some(format!(
                        "{:03}",
                        day_of_year(parts.year, parts.month, parts.day)
                    )),
                    'F' => Some(format!(
                        "{:04}-{:02}-{:02}",
                        parts.year, parts.month, parts.day
                    )),
                    'T' => Some(format!(
                        "{:02}:{:02}:{:02}",
                        parts.hour, parts.minute, parts.second
                    )),
                    _ => None,
                };
                match val {
                    Some(v) => push_string_field(&mut out, v.as_bytes(), &spec),
                    None => {
                        out.push(b'%');
                        out.push(d as u8);
                        out.push(sub as u8);
                    }
                }
            }
            other => {
                out.push(b'%');
                let mut buf = [0u8; 4];
                out.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
            }
        }
        i += 1;
    }
    out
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

fn format_ls(ctx: &Ctx, cur: &Current) -> Vec<u8> {
    let meta = cur.meta(&ctx.cfg);
    let (_, ino) = dev_ino(&meta);
    // GNU `find -ls` reports disk usage in 1K blocks, derived from st_blocks.
    let kblocks = blocks_512(&meta).div_ceil(2);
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
    let owner = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            uid_display(meta.uid())
        }
        #[cfg(not(unix))]
        {
            "0".to_string()
        }
    };
    let group = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            gid_display(meta.gid())
        }
        #[cfg(not(unix))]
        {
            "0".to_string()
        }
    };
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
    let mut out = format!(
        "{:>9} {:>6} {} {:>3} {:<8} {:<8} {:>8} {} ",
        ino,
        kblocks,
        mode_string(&meta),
        nlink,
        owner,
        group,
        meta.len(),
        date,
    )
    .into_bytes();
    out.extend_from_slice(&cur.raw);
    if cur.lstat.file_type().is_symlink() {
        if let Ok(t) = fs::read_link(&cur.path) {
            out.extend_from_slice(b" -> ");
            out.extend_from_slice(&os_bytes(t.as_os_str()));
        }
    }
    out.push(b'\n');
    out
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
fn filesystem_type(meta: &Metadata) -> String {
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
        table
            .get(&(maj, min))
            .cloned()
            .unwrap_or_else(|| "unknown".to_string())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = meta;
        "unknown".to_string()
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
