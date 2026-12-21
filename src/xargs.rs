//! `xargs` — input tokenizer, batcher and parallel command runner.
//!
//! Compatible with the commonly used GNU xargs options and exit-code contract:
//! 0 success, 123 if any invocation exited 1–125, 124 if an invocation exited 255,
//! 125 if killed by a signal, 126 if the command could not be run,
//! 127 if the command was not found, 1 for other errors.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

const DEFAULT_MAX_CHARS: usize = 131_072;
const POSIX_ARG_MAX_MIN: usize = 4096;
const POSIX_ARG_MAX_HEADROOM: usize = 2048;
const MAX_PROC_MAX: i64 = 2_147_483_647;

#[cfg(unix)]
extern "C" {
    fn sysconf(name: i32) -> i64;
}

fn system_arg_max() -> Option<usize> {
    #[cfg(unix)]
    {
        // _SC_ARG_MAX is 0 on Linux and 1 on macOS/BSD.
        #[cfg(target_os = "linux")]
        const SC_ARG_MAX: i32 = 0;
        #[cfg(not(target_os = "linux"))]
        const SC_ARG_MAX: i32 = 1;
        let v = unsafe { sysconf(SC_ARG_MAX) };
        if v > 0 {
            return Some(v as usize);
        }
    }
    None
}

#[cfg(unix)]
fn os_str_bytes_len(s: &std::ffi::OsStr) -> usize {
    use std::os::unix::ffi::OsStrExt;
    s.as_bytes().len()
}

#[cfg(not(unix))]
fn os_str_bytes_len(s: &std::ffi::OsStr) -> usize {
    s.to_string_lossy().len()
}

/// GNU's `bc_size_of_environment`: sum of each `NAME=VALUE\0` entry.
fn environment_size() -> usize {
    std::env::vars_os()
        .map(|(k, v)| os_str_bytes_len(&k) + 1 + os_str_bytes_len(&v) + 1)
        .sum()
}

struct ExecLimits {
    env_size: usize,
    posix_arg_size_max: usize,
    posix_arg_size_min: usize,
}

fn compute_exec_limits() -> Option<ExecLimits> {
    // GNU falls back to a large buffer when sysconf has no answer; keep the
    // same fallback on platforms without sysconf (e.g. native Windows).
    let arg_max = system_arg_max().unwrap_or(2_097_152);
    let env_size = environment_size();
    if env_size > arg_max || env_size.saturating_add(POSIX_ARG_MAX_HEADROOM) >= arg_max {
        return None;
    }
    Some(ExecLimits {
        env_size,
        posix_arg_size_max: arg_max - env_size - POSIX_ARG_MAX_HEADROOM,
        posix_arg_size_min: POSIX_ARG_MAX_MIN,
    })
}

fn sensible_arg_max(posix_arg_size_max: usize) -> usize {
    if DEFAULT_MAX_CHARS > posix_arg_size_max {
        posix_arg_size_max
    } else if DEFAULT_MAX_CHARS < POSIX_ARG_MAX_MIN {
        POSIX_ARG_MAX_MIN
    } else {
        DEFAULT_MAX_CHARS
    }
}

#[derive(Clone, Debug)]
pub struct XargsOptions {
    pub null: bool,
    pub delimiter: Option<u8>,
    pub max_args: Option<usize>,
    pub max_lines: Option<usize>,
    pub replace_str: Option<String>,
    pub max_procs: usize,
    pub no_run_if_empty: bool,
    pub verbose: bool,
    pub max_chars: usize,
    pub exit_if_size: bool,
    pub eof_str: Option<String>,
    pub input_file: Option<String>,
    pub slot_var: Option<String>,
    pub interactive: bool,
    pub open_tty: bool,
    pub show_limits: bool,
    pub help: bool,
    pub version: bool,
}

impl Default for XargsOptions {
    fn default() -> Self {
        XargsOptions {
            null: false,
            delimiter: None,
            max_args: None,
            max_lines: None,
            replace_str: None,
            max_procs: 1,
            no_run_if_empty: false,
            verbose: false,
            max_chars: DEFAULT_MAX_CHARS,
            exit_if_size: false,
            eof_str: None,
            input_file: None,
            slot_var: None,
            interactive: false,
            open_tty: false,
            show_limits: false,
            help: false,
            version: false,
        }
    }
}

/// One child argv entry, kept as raw bytes so non-UTF-8 input survives on Unix.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Arg {
    bytes: Vec<u8>,
}

impl Arg {
    fn from_str(s: &str) -> Self {
        Arg {
            bytes: s.as_bytes().to_vec(),
        }
    }
    fn from_bytes(bytes: Vec<u8>) -> Self {
        Arg { bytes }
    }
    fn from_os_string(s: OsString) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            Arg {
                bytes: s.into_vec(),
            }
        }
        #[cfg(not(unix))]
        {
            Arg::from_str(&s.to_string_lossy())
        }
    }
    fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
    fn to_lossy(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
    fn to_os_string(&self) -> OsString {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(self.bytes.clone())
        }
        #[cfg(not(unix))]
        {
            OsString::from(String::from_utf8_lossy(&self.bytes).into_owned())
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub text: String,
    /// Exact argument bytes after NUL truncation (`text` is the lossy view).
    pub bytes: Vec<u8>,
    pub at_line_end: bool,
    /// Whether this token ends a line that counts towards `-L`.
    /// A physical line ending in blank characters is continued on the next
    /// physical line by GNU xargs, so its trailing token does not count.
    pub counts_line: bool,
    /// Number of input bytes GNU stores in its line buffer for this token
    /// (before NUL truncation); used for the `-s` read-buffer limit.
    pub stored_len: usize,
}

impl Token {
    fn new(bytes: Vec<u8>, at_line_end: bool, counts_line: bool, stored_len: usize) -> Self {
        let text = String::from_utf8_lossy(&bytes).into_owned();
        Token {
            text,
            bytes,
            at_line_end,
            counts_line,
            stored_len,
        }
    }
}

static NUL_WARNED: AtomicBool = AtomicBool::new(false);

fn warn_nul_once() {
    if !NUL_WARNED.swap(true, Ordering::Relaxed) {
        let _ = writeln!(
            io::stderr(),
            "xargs: WARNING: a NUL character occurred in the input.  It cannot be passed through in the argument list.  Did you mean to use the --null option?"
        );
    }
}

const USAGE: &str = "\
Usage: xargs [OPTION]... COMMAND [INITIAL-ARGS]...
Run COMMAND with arguments read from standard input.

  -0, --null                 items are separated by NUL, not whitespace
  -a, --arg-file=FILE        read items from FILE instead of standard input
  -d, --delimiter=DELIM      items are separated by DELIM (single char, or \\xHH)
  -E END                     set logical EOF string
  -e[END]                    set logical EOF string (no END disables it)
  -I R, --replace[=R]        replace R in initial-args with the input line
  -i[R]                      same as -I R, default R is {}
  -L N, --max-lines=N        use at most N input lines per command
  -l[N]                      same as -L N
  -n N, --max-args=N         use at most N arguments per command
  -P N, --max-procs=N        run up to N processes at a time (0 = as many as possible)
      --process-slot-var=NAME  set environment variable NAME to a per-worker slot id
  -o, --open-tty             reopen stdin as /dev/tty (or CONIN$) in the child
  -p, --interactive          prompt before running each command
  -r, --no-run-if-empty      do not run COMMAND if input is empty
  -s N, --max-chars=N        limit command line length to N characters
  -t, --verbose              print COMMAND before executing it
  -x, --exit                 exit if the size limit (-s) is exceeded
      --show-limits          display limits on command-line length
      --help                 display this help and exit
      --version              output version information and exit

Exit status: 0 ok; 123 if any invocation exited 1-125; 124 if an invocation
exited 255; 125 if killed by a signal; 126 if COMMAND cannot be run;
127 if COMMAND is not found; 1 for other errors.";

/// Parse diagnostics: `hint` controls whether GNU's `Try 'xargs --help' ...`
/// usage line follows the message (getopt errors print it, `die` errors do not).
#[derive(Clone, Debug, PartialEq, Eq)]
struct CliError {
    msg: String,
    hint: bool,
    /// Optional raw-byte diagnostics (for arguments that are not valid UTF-8).
    raw: Option<Vec<u8>>,
}

impl CliError {
    fn usage(msg: impl Into<String>) -> Self {
        CliError {
            msg: msg.into(),
            hint: true,
            raw: None,
        }
    }
    fn die(msg: impl Into<String>) -> Self {
        CliError {
            msg: msg.into(),
            hint: false,
            raw: None,
        }
    }
    fn with_raw(mut self, raw: Vec<u8>) -> Self {
        self.raw = Some(raw);
        self
    }
}

/// GNU xargs `parse_num`: strtol-style base-10 parsing with clamp/usage
/// diagnostics. Non-fatal range violations print a warning and clamp.
fn parse_num(
    raw: &str,
    option: char,
    min: i64,
    max: Option<i64>,
    fatal: bool,
) -> Result<usize, CliError> {
    let b = raw.as_bytes();
    let mut i = 0usize;
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        i += 1;
    }
    let mut neg = false;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        neg = b[i] == b'-';
        i += 1;
    }
    let digits_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i == digits_start || i != b.len() {
        return Err(CliError::usage(format!(
            "invalid number \"{raw}\" for -{option} option"
        )));
    }
    let mut acc: i128 = 0;
    for &d in &b[digits_start..i] {
        acc = acc * 10 + (d - b'0') as i128;
        if acc > i64::MAX as i128 + 1 {
            acc = i64::MAX as i128 + 1;
        }
    }
    let val = if neg { -acc } else { acc };
    let val = val.clamp(i64::MIN as i128, i64::MAX as i128);
    if val < min as i128 {
        let msg = format!("value {raw} for -{option} option should be >= {min}");
        if fatal {
            return Err(CliError::usage(msg));
        }
        eprintln!("xargs: {msg}");
        return Ok(min as usize);
    }
    if let Some(max) = max {
        if val > max as i128 {
            let msg = format!("value {raw} for -{option} option should be <= {max}");
            if fatal {
                return Err(CliError::usage(msg));
            }
            eprintln!("xargs: {msg}");
            return Ok(max as usize);
        }
    }
    Ok(val as usize)
}

/// C `strtoul` subset used by GNU's octal/hex delimiter escapes. Returns the
/// value and the index of the first unconsumed byte (`0` when no digits).
fn c_strtoul(s: &[u8], base: u32) -> (u64, usize) {
    let mut i = 0usize;
    while i < s.len() && matches!(s[i], b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        i += 1;
    }
    let mut neg = false;
    if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
        neg = s[i] == b'-';
        i += 1;
    }
    if base == 16 && i + 1 < s.len() && s[i] == b'0' && (s[i + 1] == b'x' || s[i + 1] == b'X') {
        i += 2;
    }
    let digits_start = i;
    let mut val: u64 = 0;
    let mut overflow = false;
    while i < s.len() {
        let d = match s[i] {
            b'0'..=b'9' => (s[i] - b'0') as u32,
            b'a'..=b'f' => (s[i] - b'a' + 10) as u32,
            b'A'..=b'F' => (s[i] - b'A' + 10) as u32,
            _ => break,
        };
        if d >= base {
            break;
        }
        val = match val
            .checked_mul(base as u64)
            .and_then(|v| v.checked_add(d as u64))
        {
            Some(v) => v,
            None => {
                overflow = true;
                u64::MAX
            }
        };
        i += 1;
    }
    if i == digits_start {
        return (0, 0);
    }
    if overflow {
        val = u64::MAX;
    }
    if neg {
        val = val.wrapping_neg();
    }
    (val, i)
}

/// GNU `get_char_oct_or_hex_escape` diagnostics for `-d` escapes.
fn parse_oct_or_hex_escape(s: &[u8]) -> Result<u8, CliError> {
    let s_str = String::from_utf8_lossy(s).into_owned();
    let make_raw = |suffix: &[u8]| -> Vec<u8> {
        let mut v = b"Invalid escape sequence ".to_vec();
        v.extend_from_slice(s);
        v.extend_from_slice(b" in input delimiter specification");
        v.extend_from_slice(suffix);
        v
    };
    let (base, p_start, is_hex) = if s[1] == b'x' {
        (16u32, 2usize, true)
    } else if s[1].is_ascii_digit() {
        (8u32, 1usize, false)
    } else {
        return Err(CliError::die(format!(
            "Invalid escape sequence {s_str} in input delimiter specification."
        ))
        .with_raw(make_raw(b".")));
    };
    let (val, consumed) = c_strtoul(&s[p_start..], base);
    if val > u8::MAX as u64 {
        let max = if is_hex { "ff" } else { "377" };
        return Err(CliError::die(format!(
            "Invalid escape sequence {s_str} in input delimiter specification; character values must not exceed {max}."
        ))
        .with_raw(make_raw(
            format!("; character values must not exceed {max}.").as_bytes(),
        )));
    }
    let end = p_start + consumed;
    if end < s.len() {
        let trailing = String::from_utf8_lossy(&s[end..]).into_owned();
        let mut suffix = b"; trailing characters ".to_vec();
        suffix.extend_from_slice(&s[end..]);
        suffix.extend_from_slice(b" not recognised.");
        return Err(CliError::die(format!(
            "Invalid escape sequence {s_str} in input delimiter specification; trailing characters {trailing} not recognised."
        ))
        .with_raw(make_raw(&suffix)));
    }
    Ok(val as u8)
}

/// Parse GNU xargs `-d` delimiter specifications with GNU diagnostics.
/// Takes the raw argument bytes: GNU accepts any single byte (even one that
/// is not valid UTF-8) as a delimiter.
fn parse_delim(val: &[u8]) -> Result<u8, CliError> {
    let bytes = val;
    if bytes.len() == 1 {
        return Ok(bytes[0]);
    }
    if bytes.first() == Some(&b'\\') && bytes.len() >= 2 {
        match bytes[1] {
            b'a' => return Ok(0x07),
            b'b' => return Ok(0x08),
            b'f' => return Ok(0x0c),
            b'n' => return Ok(b'\n'),
            b'r' => return Ok(b'\r'),
            b't' => return Ok(b'\t'),
            b'v' => return Ok(0x0b),
            b'\\' => return Ok(b'\\'),
            _ => return parse_oct_or_hex_escape(bytes),
        }
    }
    let lossy = String::from_utf8_lossy(val);
    let mut raw = b"Invalid input delimiter specification ".to_vec();
    raw.extend_from_slice(val);
    raw.extend_from_slice(
        b": the delimiter must be either a single character or an escape sequence starting with \\.",
    );
    Err(CliError::die(format!(
        "Invalid input delimiter specification {lossy}: the delimiter must be either a single character or an escape sequence starting with \\."
    ))
    .with_raw(raw))
}

fn warn_exclusive(option: &str, offending: &str) {
    eprintln!(
        "xargs: warning: options {offending} and {option} are mutually exclusive, ignoring previous {offending} value"
    );
}

fn set_replace(o: &mut XargsOptions, v: String) {
    if o.max_args.is_some() {
        warn_exclusive("--replace/-I/-i", "--max-args");
        o.max_args = None;
    }
    if o.max_lines.is_some() {
        warn_exclusive("--replace/-I/-i", "--max-lines");
        o.max_lines = None;
    }
    o.replace_str = Some(v);
}

fn set_max_args(o: &mut XargsOptions, n: usize) {
    if o.max_lines.is_some() {
        warn_exclusive("--max-args/-n", "--max-lines");
        o.max_lines = None;
    }
    if o.replace_str.is_some() {
        if n == 1 {
            // GNU ignores `-n 1` when it follows -I/-i (sv.gnu.org/patch/?1500).
            return;
        }
        warn_exclusive("--max-args/-n", "--replace");
        o.replace_str = None;
    }
    o.max_args = Some(n);
}

fn set_max_lines(o: &mut XargsOptions, n: usize, label: &str) {
    if o.max_args.is_some() {
        warn_exclusive(label, "--max-args");
        o.max_args = None;
    }
    if o.replace_str.is_some() {
        warn_exclusive(label, "--replace");
        o.replace_str = None;
    }
    o.max_lines = Some(n);
}

/// Parsed command line with raw byte views alongside the public lossy options.
struct Cli {
    opts: XargsOptions,
    cmd: Vec<Arg>,
    input_file: Option<Arg>,
    replace: Option<Arg>,
    eof: Option<Arg>,
    slot_var: Option<Arg>,
}

fn lossy_bytes(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn next_short_arg(args: &[Arg], i: &mut usize, c: u8) -> Result<Vec<u8>, CliError> {
    *i += 1;
    args.get(*i)
        .map(|a| a.as_bytes().to_vec())
        .ok_or_else(|| CliError::usage(format!("option requires an argument -- '{}'", c as char)))
}

fn next_long_arg(args: &[Arg], i: &mut usize, canon: &str) -> Result<Vec<u8>, CliError> {
    *i += 1;
    args.get(*i)
        .map(|a| a.as_bytes().to_vec())
        .ok_or_else(|| CliError::usage(format!("option '{canon}' requires an argument")))
}

// Same order as GNU xargs 4.8 `longopts[]`: getopt_long lists ambiguous
// prefix possibilities in this order.
const LONG_OPTIONS: &[&str] = &[
    "--null",
    "--arg-file",
    "--delimiter",
    "--eof",
    "--replace",
    "--max-lines",
    "--max-args",
    "--open-tty",
    "--interactive",
    "--no-run-if-empty",
    "--max-chars",
    "--verbose",
    "--show-limits",
    "--exit",
    "--max-procs",
    "--process-slot-var",
    "--version",
    "--help",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum LongArg {
    None,
    Required,
    Optional,
}

fn long_arg_kind(canon: &str) -> LongArg {
    match canon {
        "--eof" | "--replace" | "--max-lines" => LongArg::Optional,
        "--arg-file" | "--delimiter" | "--max-args" | "--max-chars" | "--max-procs"
        | "--process-slot-var" => LongArg::Required,
        _ => LongArg::None,
    }
}

/// Resolve an exact long option or an unambiguous GNU `getopt_long` prefix.
/// `display` is the full argv token (including any `=value`) used in
/// getopt_long diagnostics.
fn resolve_long_option(name: &str, display: &str) -> Result<&'static str, CliError> {
    if let Some(exact) = LONG_OPTIONS.iter().find(|&&opt| opt == name) {
        return Ok(exact);
    }
    let mut matches = LONG_OPTIONS
        .iter()
        .copied()
        .filter(|opt| opt.starts_with(name));
    match (matches.next(), matches.next()) {
        (Some(opt), None) => Ok(opt),
        (Some(_), Some(_)) => {
            let list = LONG_OPTIONS
                .iter()
                .copied()
                .filter(|opt| opt.starts_with(name))
                .map(|opt| format!("'{opt}'"))
                .collect::<Vec<_>>()
                .join(" ");
            Err(CliError::usage(format!(
                "option '{display}' is ambiguous; possibilities: {list}"
            )))
        }
        _ => Err(CliError::usage(format!("unrecognized option '{display}'"))),
    }
}

fn parse_cli_raw(args: &[Arg]) -> Result<Cli, CliError> {
    let mut o = XargsOptions::default();
    let mut cmd: Vec<Arg> = Vec::new();
    let mut raw_input: Option<Arg> = None;
    let mut raw_replace: Option<Arg> = None;
    let mut raw_eof: Option<Arg> = None;
    let mut raw_slot: Option<Arg> = None;
    let posix_max: Option<i64> = compute_exec_limits().map(|l| l.posix_arg_size_max as i64);
    let mut i = 0usize;
    let mut only_positional = false;
    while i < args.len() {
        let a = &args[i];
        let bytes = a.as_bytes();
        if only_positional {
            cmd.push(a.clone());
            i += 1;
            continue;
        }
        if bytes == b"--" {
            only_positional = true;
            i += 1;
            continue;
        }
        if bytes == b"-" || !bytes.starts_with(b"-") {
            // First non-option begins COMMAND; everything after is positional.
            only_positional = true;
            cmd.push(a.clone());
            i += 1;
            continue;
        }
        let lossy = a.to_lossy();
        if bytes.starts_with(b"--") {
            let (name_bytes, attached): (&[u8], Option<&[u8]>) =
                match bytes.iter().position(|&b| b == b'=') {
                    Some(eq) => (&bytes[..eq], Some(&bytes[eq + 1..])),
                    None => (bytes, None),
                };
            let name_str = match std::str::from_utf8(name_bytes) {
                Ok(s) => s,
                Err(_) => {
                    let mut raw = b"unrecognized option '".to_vec();
                    raw.extend_from_slice(bytes);
                    raw.push(b'\'');
                    return Err(
                        CliError::usage(format!("unrecognized option '{lossy}'")).with_raw(raw)
                    );
                }
            };
            let canon = resolve_long_option(name_str, &lossy)?;
            let kind = long_arg_kind(canon);
            if kind == LongArg::None && attached.is_some() {
                return Err(CliError::usage(format!(
                    "option '{canon}' doesn't allow an argument"
                )));
            }
            let value: Option<Vec<u8>> = match kind {
                LongArg::None => None,
                LongArg::Required => Some(match attached {
                    Some(v) => v.to_vec(),
                    None => next_long_arg(args, &mut i, canon)?,
                }),
                LongArg::Optional => attached.map(|v| v.to_vec()),
            };
            match canon {
                "--null" => o.null = true,
                "--open-tty" => o.open_tty = true,
                "--interactive" => {
                    o.interactive = true;
                    o.verbose = true;
                }
                "--no-run-if-empty" => o.no_run_if_empty = true,
                "--verbose" => o.verbose = true,
                "--show-limits" => o.show_limits = true,
                "--exit" => o.exit_if_size = true,
                "--help" => o.help = true,
                "--version" => o.version = true,
                "--arg-file" => {
                    let v = value.unwrap_or_default();
                    raw_input = Some(Arg::from_bytes(v.clone()));
                    o.input_file = Some(lossy_bytes(&v));
                }
                "--delimiter" => {
                    let raw = value.unwrap_or_default();
                    let d = parse_delim(&raw)?;
                    o.delimiter = Some(d);
                    o.null = d == 0;
                }
                "--max-args" => {
                    let v = lossy_bytes(&value.unwrap_or_default());
                    let n = parse_num(&v, 'n', 1, None, true)?;
                    set_max_args(&mut o, n);
                }
                "--max-chars" => {
                    let v = lossy_bytes(&value.unwrap_or_default());
                    let n = parse_num(&v, 's', 1, posix_max, false)?;
                    o.max_chars = n;
                }
                "--max-procs" => {
                    let v = lossy_bytes(&value.unwrap_or_default());
                    let n = parse_num(&v, 'P', 0, Some(MAX_PROC_MAX), true)?;
                    // GNU treats 0 as "as many processes as possible".
                    o.max_procs = if n == 0 { usize::MAX } else { n };
                }
                "--process-slot-var" => {
                    let v = value.unwrap_or_default();
                    if v.contains(&b'=') {
                        return Err(CliError::die(
                            "option --process-slot-var may not be set to a value which includes `='",
                        ));
                    }
                    if v.is_empty() {
                        return Err(CliError::die(
                            "failed to unset environment variable : Invalid argument",
                        ));
                    }
                    o.slot_var = Some(lossy_bytes(&v));
                    raw_slot = Some(Arg::from_bytes(v));
                }
                "--eof" => match value {
                    Some(v) if !v.is_empty() => {
                        o.eof_str = Some(lossy_bytes(&v));
                        raw_eof = Some(Arg::from_bytes(v));
                    }
                    _ => {
                        o.eof_str = None;
                        raw_eof = None;
                    }
                },
                "--replace" => {
                    // GNU `--replace[=R]`: only `--replace=R` sets R; bare
                    // `--replace` uses `{}` and leaves the next argv as COMMAND.
                    let v = value.unwrap_or_else(|| b"{}".to_vec());
                    raw_replace = Some(Arg::from_bytes(v.clone()));
                    set_replace(&mut o, lossy_bytes(&v));
                }
                "--max-lines" => {
                    // GNU maps --max-lines to the optional-argument `-l`.
                    let n = match value {
                        Some(v) => parse_num(&lossy_bytes(&v), 'l', 1, None, true)?,
                        None => 1,
                    };
                    set_max_lines(&mut o, n, "--max-lines/-l");
                }
                other => return Err(CliError::usage(format!("unrecognized option '{other}'"))),
            }
            i += 1;
            continue;
        }
        // Clustered short options such as -0rt, -rn2, -I{} or -P0.
        let mut j = 1usize;
        while j < bytes.len() {
            let c = bytes[j];
            let rest = &bytes[j + 1..];
            match c {
                b'0' => o.null = true,
                b'r' => o.no_run_if_empty = true,
                b't' => o.verbose = true,
                b'x' => o.exit_if_size = true,
                b'o' => o.open_tty = true,
                b'p' => {
                    o.interactive = true;
                    o.verbose = true;
                }
                b'e' => {
                    if rest.is_empty() {
                        o.eof_str = None;
                        raw_eof = None;
                    } else {
                        raw_eof = Some(Arg::from_bytes(rest.to_vec()));
                        o.eof_str = Some(lossy_bytes(rest));
                    }
                    break;
                }
                b'i' => {
                    let v = if rest.is_empty() {
                        b"{}".to_vec()
                    } else {
                        rest.to_vec()
                    };
                    raw_replace = Some(Arg::from_bytes(v.clone()));
                    set_replace(&mut o, lossy_bytes(&v));
                    break;
                }
                b'l' => {
                    let owned = if rest.is_empty() {
                        b"1".to_vec()
                    } else {
                        rest.to_vec()
                    };
                    let n = parse_num(&lossy_bytes(&owned), 'l', 1, None, true)?;
                    set_max_lines(&mut o, n, "--max-lines/-l");
                    break;
                }
                b'a' | b'd' | b'E' | b'I' | b'L' | b'n' | b'P' | b's' => {
                    let owned = if rest.is_empty() {
                        next_short_arg(args, &mut i, c)?
                    } else {
                        rest.to_vec()
                    };
                    let v = lossy_bytes(&owned);
                    match c {
                        b'a' => {
                            raw_input = Some(Arg::from_bytes(owned));
                            o.input_file = Some(v);
                        }
                        b'd' => {
                            let d = parse_delim(&owned)?;
                            o.delimiter = Some(d);
                            o.null = d == 0;
                        }
                        b'E' => {
                            if owned.is_empty() {
                                o.eof_str = None;
                                raw_eof = None;
                            } else {
                                raw_eof = Some(Arg::from_bytes(owned));
                                o.eof_str = Some(v);
                            }
                        }
                        b'I' => {
                            raw_replace = Some(Arg::from_bytes(owned));
                            set_replace(&mut o, v);
                        }
                        b'L' => {
                            let n = parse_num(&v, 'L', 1, None, true)?;
                            set_max_lines(&mut o, n, "-L");
                        }
                        b'n' => {
                            let n = parse_num(&v, 'n', 1, None, true)?;
                            set_max_args(&mut o, n);
                        }
                        b'P' => {
                            let n = parse_num(&v, 'P', 0, Some(MAX_PROC_MAX), true)?;
                            // GNU treats 0 as "as many processes as possible".
                            o.max_procs = if n == 0 { usize::MAX } else { n };
                        }
                        b's' => {
                            let n = parse_num(&v, 's', 1, posix_max, false)?;
                            o.max_chars = n;
                        }
                        _ => unreachable!(),
                    }
                    break;
                }
                _ => {
                    return Err(CliError::usage(format!(
                        "invalid option -- '{}'",
                        c as char
                    )))
                }
            }
            j += 1;
        }
        i += 1;
    }
    // Mutually exclusive options clear the public lossy fields in set_*;
    // keep the raw views in sync so execution follows the winning option.
    if o.replace_str.is_none() {
        raw_replace = None;
    }
    if o.eof_str.is_none() {
        raw_eof = None;
    }
    Ok(Cli {
        opts: o,
        cmd,
        input_file: raw_input,
        replace: raw_replace,
        eof: raw_eof,
        slot_var: raw_slot,
    })
}

fn parse_args_os(args: &[OsString]) -> Result<Cli, CliError> {
    let raw: Vec<Arg> = args.iter().cloned().map(Arg::from_os_string).collect();
    parse_cli_raw(&raw)
}

/// Parse command-line arguments into options + a lossy command vector.
///
/// `run_os` / `xargs` keep raw argv bytes on Unix; this wrapper preserves the
/// public string-based API for callers and tests.
pub fn parse_args(args: &[String]) -> Result<(XargsOptions, Vec<String>), String> {
    let os: Vec<OsString> = args.iter().map(OsString::from).collect();
    let cli = parse_args_os(&os).map_err(|e| e.msg)?;
    Ok((cli.opts, cli.cmd.iter().map(Arg::to_lossy).collect()))
}

/// Tokenize xargs input bytes according to the options.
pub fn tokenize(input: &[u8], opts: &XargsOptions) -> Result<Vec<Token>, String> {
    let eof = opts.eof_str.as_deref().map(str::as_bytes);
    let replace = opts.replace_str.as_deref().map(str::as_bytes);
    let (tokens, error) = tokenize_partial_raw(input, opts, eof, replace, None);
    match error {
        Some(e) => Err(e),
        None => Ok(tokens),
    }
}

/// Tokenize while retaining tokens completed before a syntax error, so the
/// caller can mimic GNU xargs executing them before dying. `eof`/`replace`
/// carry the raw command-line bytes so non-UTF-8 values work on Unix.
/// `limit` bounds how many bytes one item may occupy in GNU's line buffer
/// (`arg_max - initial_arg_cost - 1`); exceeding it raises "argument line too
/// long" while keeping earlier tokens.
fn tokenize_partial_raw(
    input: &[u8],
    opts: &XargsOptions,
    eof: Option<&[u8]>,
    replace: Option<&[u8]>,
    limit: Option<isize>,
) -> (Vec<Token>, Option<String>) {
    if opts.null || opts.delimiter.is_some() {
        let delim = opts.delimiter.unwrap_or(0);
        let truncate_nul = delim != 0;
        let mut tokens = Vec::new();
        let mut start = 0usize;
        let mut raw_len: isize = 0;
        for (idx, &b) in input.iter().enumerate() {
            if b == delim {
                tokens.push(Token::new(
                    slice_bytes(&input[start..idx], truncate_nul),
                    true,
                    true,
                    idx - start,
                ));
                start = idx + 1;
                raw_len = 0;
            } else {
                if let Some(lim) = limit {
                    if raw_len >= lim {
                        return (tokens, Some("argument line too long".to_string()));
                    }
                }
                raw_len += 1;
            }
        }
        if start < input.len() {
            tokens.push(Token::new(
                slice_bytes(&input[start..], truncate_nul),
                true,
                true,
                input.len() - start,
            ));
        }
        return (tokens, None);
    }
    if replace.is_some() {
        tokenize_replace(input, eof, limit)
    } else {
        tokenize_default(input, eof, limit)
    }
}

fn token_matches_eof(tokens: &mut Vec<Token>, eof: Option<&[u8]>, token: Token) -> bool {
    if eof.is_some_and(|e| e == token.bytes.as_slice()) {
        return true;
    }
    tokens.push(token);
    false
}

#[cfg(test)]
fn tokenize_partial(input: &[u8], opts: &XargsOptions) -> (Vec<Token>, Option<String>) {
    let eof = opts.eof_str.as_deref().map(str::as_bytes);
    let replace = opts.replace_str.as_deref().map(str::as_bytes);
    tokenize_partial_raw(input, opts, eof, replace, None)
}

fn slice_bytes(raw: &[u8], truncate_nul: bool) -> Vec<u8> {
    let end = if truncate_nul {
        raw.iter().position(|&b| b == 0).unwrap_or(raw.len())
    } else {
        raw.len()
    };
    raw[..end].to_vec()
}

fn buf_bytes(buf: &[u8]) -> Vec<u8> {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    buf[..end].to_vec()
}

fn is_c_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn is_c_blank(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokState {
    Space,
    Norm,
    Quote(u8),
    Backslash,
}

fn unmatched_quote_err(q: u8) -> String {
    let kind = if q == b'"' { "double" } else { "single" };
    format!(
        "unmatched {kind} quote; by default quotes are special to xargs unless you use the -0 option"
    )
}

fn tokenize_default(
    input: &[u8],
    eof: Option<&[u8]>,
    limit: Option<isize>,
) -> (Vec<Token>, Option<String>) {
    let mut tokens: Vec<Token> = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut item_started = false;
    let mut state = TokState::Space;
    let mut last_c: Option<u8> = None;
    let mut error: Option<String> = None;
    let mut stopped = false;
    'input: for &c in input {
        let prev_c = last_c;
        last_c = Some(c);
        if state == TokState::Space {
            if is_c_space(c) {
                continue;
            }
            state = TokState::Norm;
        }
        match state {
            TokState::Space => unreachable!(),
            TokState::Norm => match c {
                b'\n' => {
                    if item_started {
                        let counts_line = !prev_c.is_some_and(is_c_blank);
                        let stored = buf.len();
                        let token = Token::new(buf_bytes(&buf), true, counts_line, stored);
                        if token_matches_eof(&mut tokens, eof, token) {
                            stopped = true;
                            break 'input;
                        }
                        buf.clear();
                        item_started = false;
                    }
                    state = TokState::Space;
                    // A completed line starts a new read_line() call in GNU
                    // xargs, which resets its previous-character tracker.
                    last_c = None;
                }
                b' ' | b'\t' => {
                    if item_started {
                        let stored = buf.len();
                        let token = Token::new(buf_bytes(&buf), false, false, stored);
                        if token_matches_eof(&mut tokens, eof, token) {
                            stopped = true;
                            break 'input;
                        }
                        buf.clear();
                        item_started = false;
                    }
                    state = TokState::Space;
                }
                b'\'' | b'"' => state = TokState::Quote(c),
                b'\\' => state = TokState::Backslash,
                0 => {
                    warn_nul_once();
                    item_started = true;
                    {
                        if let Some(lim) = limit {
                            if (buf.len() as isize) >= lim {
                                error = Some("argument line too long".to_string());
                                break 'input;
                            }
                        }
                        buf.push(0);
                    }
                }
                _ => {
                    item_started = true;
                    {
                        if let Some(lim) = limit {
                            if (buf.len() as isize) >= lim {
                                error = Some("argument line too long".to_string());
                                break 'input;
                            }
                        }
                        buf.push(c);
                    }
                }
            },
            TokState::Quote(q) => {
                if c == b'\n' {
                    error = Some(unmatched_quote_err(q));
                    break 'input;
                }
                if c == q {
                    state = TokState::Norm;
                    item_started = true;
                } else {
                    if c == 0 {
                        warn_nul_once();
                    }
                    item_started = true;
                    {
                        if let Some(lim) = limit {
                            if (buf.len() as isize) >= lim {
                                error = Some("argument line too long".to_string());
                                break 'input;
                            }
                        }
                        buf.push(c);
                    }
                }
            }
            TokState::Backslash => {
                state = TokState::Norm;
                if c == 0 {
                    warn_nul_once();
                }
                item_started = true;
                {
                    if let Some(lim) = limit {
                        if (buf.len() as isize) >= lim {
                            error = Some("argument line too long".to_string());
                            break 'input;
                        }
                    }
                    buf.push(c);
                }
            }
        }
    }
    if stopped {
        return (tokens, None);
    }
    if error.is_none() {
        if let TokState::Quote(q) = state {
            error = Some(unmatched_quote_err(q));
        }
    }
    if error.is_none() && item_started {
        let stored = buf.len();
        tokens.push(Token::new(buf_bytes(&buf), true, true, stored));
    }
    (tokens, error)
}

fn tokenize_replace(
    input: &[u8],
    eof: Option<&[u8]>,
    limit: Option<isize>,
) -> (Vec<Token>, Option<String>) {
    let mut tokens: Vec<Token> = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut line_started = false;
    let mut state = TokState::Space;
    let mut error: Option<String> = None;
    let mut stopped = false;
    'input: for &c in input {
        if state == TokState::Space {
            if is_c_space(c) {
                continue;
            }
            state = TokState::Norm;
        }
        match state {
            TokState::Space => unreachable!(),
            TokState::Norm => match c {
                b'\n' => {
                    if line_started {
                        let stored = buf.len();
                        let token = Token::new(buf_bytes(&buf), true, true, stored);
                        if token_matches_eof(&mut tokens, eof, token) {
                            stopped = true;
                            break 'input;
                        }
                        buf.clear();
                        line_started = false;
                    }
                    state = TokState::Space;
                }
                b'\\' => state = TokState::Backslash,
                b'\'' | b'"' => state = TokState::Quote(c),
                _ => {
                    if c == 0 {
                        warn_nul_once();
                    }
                    line_started = true;
                    {
                        if let Some(lim) = limit {
                            if (buf.len() as isize) >= lim {
                                error = Some("argument line too long".to_string());
                                break 'input;
                            }
                        }
                        buf.push(c);
                    }
                }
            },
            TokState::Quote(q) => {
                if c == b'\n' {
                    error = Some(unmatched_quote_err(q));
                    break 'input;
                }
                if c == q {
                    state = TokState::Norm;
                    line_started = true;
                } else {
                    if c == 0 {
                        warn_nul_once();
                    }
                    line_started = true;
                    {
                        if let Some(lim) = limit {
                            if (buf.len() as isize) >= lim {
                                error = Some("argument line too long".to_string());
                                break 'input;
                            }
                        }
                        buf.push(c);
                    }
                }
            }
            TokState::Backslash => {
                state = TokState::Norm;
                if c == 0 {
                    warn_nul_once();
                }
                line_started = true;
                {
                    if let Some(lim) = limit {
                        if (buf.len() as isize) >= lim {
                            error = Some("argument line too long".to_string());
                            break 'input;
                        }
                    }
                    buf.push(c);
                }
            }
        }
    }
    if stopped {
        return (tokens, None);
    }
    if error.is_none() {
        if let TokState::Quote(q) = state {
            error = Some(unmatched_quote_err(q));
        }
    }
    if error.is_none() && line_started {
        let stored = buf.len();
        tokens.push(Token::new(buf_bytes(&buf), true, true, stored));
    }
    (tokens, error)
}

fn arg_cost(a: &Arg) -> usize {
    a.as_bytes().len() + 1
}

fn replace_all_bytes(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    if needle.is_empty() {
        // Preserve the previous str::replace("", ...) behavior for valid
        // UTF-8 arguments; invalid input is left untouched.
        return match std::str::from_utf8(haystack) {
            Ok(s) => s
                .replace("", &String::from_utf8_lossy(replacement))
                .into_bytes(),
            Err(_) => haystack.to_vec(),
        };
    }
    let mut out = Vec::with_capacity(haystack.len());
    let mut i = 0usize;
    while i < haystack.len() {
        if haystack[i..].starts_with(needle) {
            out.extend_from_slice(replacement);
            i += needle.len();
        } else {
            out.push(haystack[i]);
            i += 1;
        }
    }
    out
}

/// How the token stream ended. GNU xargs executes as it reads; when reading
/// stops with an error, `exec_if_possible()` flushes pending arguments only in
/// plain splitting mode (never with `-I`, and never when `-x` is in effect).
#[derive(Clone, Copy, PartialEq, Eq)]
enum BuildEnd {
    Eof,
    Error { flush_pending: bool },
}

struct Built {
    batches: Vec<Vec<Arg>>,
    error: Option<String>,
}

/// Byte-preserving batch builder used by `run_os`. `replace` carries the raw
/// `-I` pattern bytes so non-UTF-8 command-line values work on Unix.
fn build_batches_raw(
    tokens: &[Token],
    opts: &XargsOptions,
    base_args: &[Arg],
    replace: Option<&[u8]>,
    end: BuildEnd,
) -> Built {
    let base: Vec<Arg> = base_args.to_vec();
    let base_cost: usize = base.iter().map(arg_cost).sum();
    let mut batches: Vec<Vec<Arg>> = Vec::new();

    if let Some(rep) = replace {
        // One logical line per invocation; substitute rep in base_args.
        let mut lines: Vec<(Vec<Vec<u8>>, usize)> = Vec::new();
        let mut cur: Vec<Vec<u8>> = Vec::new();
        let mut cur_stored = 0usize;
        for t in tokens {
            cur.push(t.bytes.clone());
            cur_stored += t.stored_len;
            if t.at_line_end {
                lines.push((std::mem::take(&mut cur), cur_stored));
                cur_stored = 0;
            }
        }
        if !cur.is_empty() {
            lines.push((cur, cur_stored));
        }
        let cmd_cost = base.first().map(arg_cost).unwrap_or(0);
        // GNU xargs -I does not execute the command at all when no
        // non-blank input line was read (even without -r).
        for (line_idx, (line, stored)) in lines.into_iter().enumerate() {
            let err = |batches: Vec<Vec<Arg>>, msg: &str| Built {
                batches,
                error: Some(msg.to_string()),
            };
            // read_line()'s buffer holds arg_max - cmd_initial_argv_chars - 1
            // bytes; on the first line the command has not been pushed yet.
            let offset: isize = if line_idx == 0 {
                opts.max_chars as isize - 1
            } else {
                opts.max_chars as isize - cmd_cost as isize - 1
            };
            if stored as isize > offset {
                return err(batches, "argument line too long");
            }
            let mut replacement = Vec::new();
            for (i, part) in line.iter().enumerate() {
                if i > 0 {
                    replacement.push(b' ');
                }
                replacement.extend_from_slice(part);
            }
            if cmd_cost > opts.max_chars {
                return err(
                    batches,
                    "cannot fit single argument within argument list size limit",
                );
            }
            let args: Vec<Arg> = if rep.is_empty() {
                // GNU xargs: an empty replacement string with INITIAL-ARGS
                // fails with "command too long"; without them the command
                // still runs once per input line with no extra arguments.
                if base.len() > 1 {
                    return err(batches, "command too long");
                }
                base.clone()
            } else {
                // `-I` substitutes only in INITIAL-ARGS, never in COMMAND.
                let mut args = Vec::with_capacity(base.len());
                let mut chars = 0usize;
                if let Some((command, initial)) = base.split_first() {
                    args.push(command.clone());
                    chars += cmd_cost;
                    for a in initial {
                        let sub = replace_all_bytes(a.as_bytes(), rep, &replacement);
                        // bc_do_insert() builds the substituted argument in a
                        // buffer of arg_max - 1 bytes before it is pushed.
                        if sub.len() + 1 >= opts.max_chars {
                            return err(batches, "command too long");
                        }
                        chars += sub.len() + 1;
                        if chars > opts.max_chars {
                            return err(batches, "argument list too long");
                        }
                        args.push(Arg::from_bytes(sub));
                    }
                }
                args
            };
            batches.push(args);
        }
        return Built {
            batches,
            error: None,
        };
    }

    let max_args = opts.max_args;
    let max_lines = opts.max_lines;
    let exit_if_size = opts.exit_if_size;
    if base_cost > opts.max_chars {
        return Built {
            batches,
            error: Some("cannot fit single argument within argument list size limit".to_string()),
        };
    }
    let mut cur: Vec<Arg> = Vec::new();
    let mut cur_cost = base_cost;
    let mut cur_lines = 0usize;

    let flush = |cur: &mut Vec<Arg>,
                 cur_cost: &mut usize,
                 cur_lines: &mut usize,
                 batches: &mut Vec<Vec<Arg>>| {
        if !cur.is_empty() {
            let mut args = base.to_vec();
            args.append(cur);
            batches.push(args);
        }
        *cur_cost = base_cost;
        *cur_lines = 0;
    };

    for t in tokens {
        let arg = Arg::from_bytes(t.bytes.clone());
        let cost = arg_cost(&arg);
        if cur_cost + cost > opts.max_chars {
            if cur.is_empty() {
                return Built {
                    batches,
                    error: Some(
                        "cannot fit single argument within argument list size limit".to_string(),
                    ),
                };
            }
            // `-x` only has an effect together with -n or -L (buildcmd.c),
            // and -L implies it. Without those it is a plain flush.
            if max_lines.is_some() || (exit_if_size && max_args.is_some()) {
                return Built {
                    batches,
                    error: Some("argument list too long".to_string()),
                };
            }
            flush(&mut cur, &mut cur_cost, &mut cur_lines, &mut batches);
        }
        // GNU limits run at push time: the overflow check above happens
        // first, then the argument-count limit, then the append.
        if max_args.is_some_and(|m| cur.len() >= m) {
            flush(&mut cur, &mut cur_cost, &mut cur_lines, &mut batches);
        }
        cur.push(arg);
        cur_cost += cost;
        if max_args.is_some_and(|m| cur.len() == m) {
            flush(&mut cur, &mut cur_cost, &mut cur_lines, &mut batches);
        }
        if t.counts_line {
            cur_lines += 1;
            if max_lines.is_some_and(|m| cur_lines == m) {
                flush(&mut cur, &mut cur_cost, &mut cur_lines, &mut batches);
            }
        }
    }
    match end {
        BuildEnd::Eof => {
            flush(&mut cur, &mut cur_cost, &mut cur_lines, &mut batches);
            if batches.is_empty() && !opts.no_run_if_empty {
                batches.push(base);
            }
        }
        BuildEnd::Error { flush_pending } => {
            if flush_pending {
                flush(&mut cur, &mut cur_cost, &mut cur_lines, &mut batches);
            }
        }
    }
    Built {
        batches,
        error: None,
    }
}

/// Split tokens into command batches according to -I, -n, -L, -s and -x.
/// The returned strings are a lossy view; `run` uses the byte-preserving
/// builder directly so non-UTF-8 arguments survive on Unix.
pub fn build_batches(
    tokens: &[Token],
    opts: &XargsOptions,
    base_args: &[String],
) -> Result<Vec<Vec<String>>, String> {
    let base: Vec<Arg> = base_args.iter().map(|s| Arg::from_str(s)).collect();
    let replace = opts.replace_str.as_deref().map(str::as_bytes);
    let built = build_batches_raw(tokens, opts, &base, replace, BuildEnd::Eof);
    if let Some(e) = built.error {
        return Err(e);
    }
    Ok(built
        .batches
        .into_iter()
        .map(|args| args.into_iter().map(|a| a.to_lossy()).collect())
        .collect())
}

fn ansi_c_escape_byte(b: u8) -> String {
    match b {
        0x07 => "\\a".to_string(),
        0x08 => "\\b".to_string(),
        0x09 => "\\t".to_string(),
        0x0a => "\\n".to_string(),
        0x0b => "\\v".to_string(),
        0x0c => "\\f".to_string(),
        0x0d => "\\r".to_string(),
        _ => format!("\\{b:03o}"),
    }
}

/// Quote an argument the way GNU xargs does for `-t`/`-p` (gnulib
/// `shell_escape_quoting_style`).
fn quote_for_trace(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    if s.chars().any(|c| c.is_control()) {
        let mut out = String::new();
        let mut chars = s.chars().peekable();
        while let Some(&ch) = chars.peek() {
            if ch.is_control() {
                if out.is_empty() {
                    out.push_str("''");
                }
                out.push_str("$'");
                while let Some(&c) = chars.peek() {
                    if !c.is_control() {
                        break;
                    }
                    chars.next();
                    let mut buf = [0u8; 4];
                    for b in c.encode_utf8(&mut buf).bytes() {
                        out.push_str(&ansi_c_escape_byte(b));
                    }
                }
                out.push('\'');
            } else {
                out.push('\'');
                while let Some(&c) = chars.peek() {
                    if c.is_control() {
                        break;
                    }
                    chars.next();
                    if c == '\'' {
                        out.push_str("'\\''");
                    } else {
                        out.push(c);
                    }
                }
                out.push('\'');
            }
        }
        return out;
    }
    let unquoted_safe = |c: char, first: bool| -> bool {
        if c.is_ascii_alphanumeric() {
            return true;
        }
        if !c.is_ascii() {
            return !c.is_control();
        }
        if matches!(c, '~' | '#') {
            return !first;
        }
        matches!(
            c,
            '%' | '+' | ',' | '-' | '.' | '/' | ':' | '@' | '_' | '{' | '}' | ']'
        )
    };
    if s.chars().enumerate().all(|(i, c)| unquoted_safe(c, i == 0)) {
        return s.to_string();
    }
    if s.contains('\'')
        && s.chars()
            .all(|c| !matches!(c, '"' | '$' | '`' | '\\' | '!'))
    {
        return format!("\"{s}\"");
    }
    let mut out = String::from("'");
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

#[derive(Clone, Copy)]
enum TraceUnit {
    Char(char),
    Invalid(u8),
}

/// Byte-oriented version of [`quote_for_trace`]: invalid UTF-8 bytes are
/// escaped in `$'\ooo'` runs like control bytes, matching GNU in the C locale.
fn quote_for_trace_bytes(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return quote_for_trace(s);
    }
    let mut units = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match std::str::from_utf8(&bytes[i..]) {
            Ok(rest) => {
                units.extend(rest.chars().map(TraceUnit::Char));
                break;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                if valid > 0 {
                    if let Ok(prefix) = std::str::from_utf8(&bytes[i..i + valid]) {
                        units.extend(prefix.chars().map(TraceUnit::Char));
                    }
                    i += valid;
                }
                let bad_len = e.error_len().unwrap_or(bytes.len() - i).max(1);
                for _ in 0..bad_len {
                    if i < bytes.len() {
                        units.push(TraceUnit::Invalid(bytes[i]));
                        i += 1;
                    }
                }
            }
        }
    }
    let is_escape = |u: TraceUnit| match u {
        TraceUnit::Invalid(_) => true,
        TraceUnit::Char(c) => c.is_control(),
    };
    let mut out = String::new();
    let mut j = 0usize;
    while j < units.len() {
        if is_escape(units[j]) {
            if out.is_empty() {
                out.push_str("''");
            }
            out.push_str("$'");
            while j < units.len() && is_escape(units[j]) {
                match units[j] {
                    TraceUnit::Char(c) => {
                        let mut buf = [0u8; 4];
                        for b in c.encode_utf8(&mut buf).bytes() {
                            out.push_str(&ansi_c_escape_byte(b));
                        }
                    }
                    TraceUnit::Invalid(b) => out.push_str(&ansi_c_escape_byte(b)),
                }
                j += 1;
            }
            out.push('\'');
        } else {
            out.push('\'');
            while j < units.len() && !is_escape(units[j]) {
                if let TraceUnit::Char(c) = units[j] {
                    if c == '\'' {
                        out.push_str("'\\''");
                    } else {
                        out.push(c);
                    }
                }
                j += 1;
            }
            out.push('\'');
        }
    }
    out
}

fn normalize_exit(code: i32) -> i32 {
    match code {
        0 => 0,
        255 => 124,
        _ => 123,
    }
}

fn exit_rank(code: i32) -> u8 {
    match code {
        124 => 6,
        127 => 5,
        126 => 4,
        125 => 3,
        123 => 2,
        1 => 1,
        _ => 0,
    }
}

struct Agg {
    code: i32,
}

impl Agg {
    fn merge(&mut self, c: i32) {
        if exit_rank(c) > exit_rank(self.code) {
            self.code = c;
        }
    }
}

fn confirm_interactive(args: &[Arg]) -> Result<bool, io::Error> {
    let line = args
        .iter()
        .map(|a| quote_for_trace_bytes(a.as_bytes()))
        .collect::<Vec<_>>()
        .join(" ");
    // GNU xargs prints the command line before opening /dev/tty, so a failed
    // open leaves just the command text followed by the error on stderr.
    let _ = write!(io::stderr(), "{line}");
    let _ = io::stderr().flush();
    let mut tty = if cfg!(windows) {
        File::open("CONIN$")?
    } else {
        File::open("/dev/tty")?
    };
    let _ = write!(io::stderr(), "?...");
    let _ = io::stderr().flush();
    let mut b = [0u8; 1];
    let answer = match tty.read(&mut b) {
        Ok(1) => {
            // Drain up to the end of the answer line, like GNU xargs, so
            // subsequent prompts don't read the leftover newline.
            let mut extra = [0u8; 1];
            while let Ok(1) = tty.read(&mut extra) {
                if extra[0] == b'\n' {
                    break;
                }
            }
            matches!(b[0], b'y' | b'Y')
        }
        _ => false,
    };
    Ok(answer)
}

fn run_one(args: &[Arg], opts: &XargsOptions, slot: usize, slot_var: Option<&OsStr>) -> i32 {
    if opts.interactive {
        match confirm_interactive(args) {
            Ok(true) => {}
            Ok(false) => return 0,
            Err(e) => {
                let tty = if cfg!(windows) { "CONIN$" } else { "/dev/tty" };
                let msg = e.to_string();
                let msg = msg.split(" (os error ").next().unwrap_or(&msg);
                let _ = writeln!(
                    io::stderr(),
                    "xargs: failed to open {tty} for reading: {msg}"
                );
                return -1;
            }
        }
    } else if opts.verbose {
        let line = args
            .iter()
            .map(|a| quote_for_trace_bytes(a.as_bytes()))
            .collect::<Vec<_>>()
            .join(" ");
        let _ = writeln!(io::stderr(), "{line}");
    }
    // Open the replacement stdin before spawning; GNU fails here with
    // status 1 (and no command output) when there is no controlling tty.
    let tty: Option<File> = if opts.open_tty {
        let tty = if cfg!(windows) { "CONIN$" } else { "/dev/tty" };
        match File::open(tty) {
            Ok(f) => Some(f),
            Err(e) => {
                let _ = writeln!(io::stderr(), "xargs: {tty}: {}", strerror_text(&e));
                return 1;
            }
        }
    } else {
        None
    };
    let prog_bytes = args[0].as_bytes();
    match spawn_child(args, slot, slot_var, tty.as_ref()) {
        Ok(st) => status_code(st, prog_bytes),
        Err(e) => {
            print_raw_err(&[b"xargs: ", prog_bytes, b": ", strerror_text(&e).as_bytes()]);
            if e.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            }
        }
    }
}

/// Spawn one xargs child, retrying through `/bin/sh` on ENOEXEC like
/// execvp(3) (GNU xargs uses execvp for command scripts without `#!`).
fn spawn_child(
    args: &[Arg],
    slot: usize,
    slot_var: Option<&OsStr>,
    tty: Option<&File>,
) -> io::Result<ExitStatus> {
    let mut cmd = build_child_command(args, slot, slot_var, tty, None);
    let err = match cmd.status() {
        Ok(st) => return Ok(st),
        Err(e) => e,
    };
    #[cfg(unix)]
    if err.raw_os_error() == Some(8) {
        let sh = OsStr::new("/bin/sh");
        let mut cmd = build_child_command(args, slot, slot_var, tty, Some(sh));
        return cmd.status();
    }
    Err(err)
}

fn build_child_command(
    args: &[Arg],
    slot: usize,
    slot_var: Option<&OsStr>,
    tty: Option<&File>,
    via_sh: Option<&OsStr>,
) -> Command {
    let mut cmd = if let Some(sh) = via_sh {
        let mut c = Command::new(sh);
        c.arg(args[0].to_os_string());
        c
    } else {
        Command::new(args[0].to_os_string())
    };
    for a in &args[1..] {
        cmd.arg(a.to_os_string());
    }
    match tty {
        Some(f) => match f.try_clone() {
            Ok(clone) => {
                cmd.stdin(Stdio::from(clone));
            }
            Err(_) => {
                cmd.stdin(Stdio::null());
            }
        },
        None => {
            cmd.stdin(Stdio::null());
        }
    }
    if let Some(var) = slot_var {
        cmd.env(var, slot.to_string());
    }
    cmd
}

fn status_code(st: ExitStatus, prog: &[u8]) -> i32 {
    if let Some(c) = st.code() {
        if c == 255 {
            print_raw_err(&[b"xargs: ", prog, b": exited with status 255; aborting"]);
            return 124;
        }
        return normalize_exit(c);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = st.signal() {
            let msg = format!(": terminated by signal {sig}");
            print_raw_err(&[b"xargs: ", prog, msg.as_bytes()]);
            return 125;
        }
    }
    print_raw_err(&[b"xargs: ", prog, b": terminated by signal"]);
    125
}

fn execute_batches(batches: Vec<Vec<Arg>>, opts: &XargsOptions, slot_var: Option<&OsStr>) -> i32 {
    // `-P 0` is stored as usize::MAX ("as many as possible"); one worker per
    // batch is the effective upper bound and keeps channel sizing finite.
    let max_procs = opts.max_procs.min(batches.len()).max(1);
    if max_procs <= 1 || batches.len() <= 1 {
        let mut agg = Agg { code: 0 };
        for b in &batches {
            let c = run_one(b, opts, 0, slot_var);
            if c < 0 {
                return 1;
            }
            agg.merge(c);
            if matches!(c, 124..=127) {
                break;
            }
        }
        return agg.code;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let (job_tx, job_rx) = mpsc::sync_channel::<Vec<Arg>>(max_procs.saturating_mul(2));
    let job_rx = Arc::new(std::sync::Mutex::new(job_rx));
    let (res_tx, res_rx) = mpsc::channel::<i32>();
    let opts_ref = opts.clone();
    let slot_var_owned: Option<OsString> = slot_var.map(|s| s.to_os_string());
    let mut handles = Vec::new();
    for slot in 0..max_procs {
        let rx = Arc::clone(&job_rx);
        let tx = res_tx.clone();
        let stop_flag = Arc::clone(&stop);
        let o = opts_ref.clone();
        let slot_var_thread = slot_var_owned.clone();
        handles.push(thread::spawn(move || loop {
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            let job = {
                let guard = rx.lock().unwrap();
                guard.recv()
            };
            let job = match job {
                Ok(j) => j,
                Err(_) => break,
            };
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            let c = run_one(&job, &o, slot, slot_var_thread.as_deref());
            if c < 0 || matches!(c, 124..=127) {
                stop_flag.store(true, Ordering::SeqCst);
            }
            let _ = tx.send(c);
        }));
    }
    drop(res_tx);
    drop(job_rx);
    let total = batches.len();
    let mut sent = 0usize;
    // Sending may block when the bounded channel is full; drain results in a
    // separate thread only if needed. Simpler approach: send all first — the
    // channel capacity is max_procs*2, so send in a helper thread.
    let sender = thread::spawn({
        let stop_flag = Arc::clone(&stop);
        move || {
            for b in batches {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                if job_tx.send(b).is_err() {
                    break;
                }
                sent += 1;
            }
            drop(job_tx);
            sent
        }
    });
    let mut agg = Agg { code: 0 };
    let mut done = 0usize;
    let mut prompt_error = false;
    for c in res_rx {
        if c < 0 {
            prompt_error = true;
            stop.store(true, Ordering::SeqCst);
            continue;
        }
        agg.merge(c);
        done += 1;
        if matches!(c, 124..=127) {
            stop.store(true, Ordering::SeqCst);
        }
    }
    let _ = sender.join();
    for h in handles {
        let _ = h.join();
    }
    let _ = (total, done);
    if prompt_error {
        1
    } else {
        agg.code
    }
}

/// Entry point for string callers; equivalent to `run_os` for UTF-8 argv.
pub fn run(args: Vec<String>) -> i32 {
    run_os(args.into_iter().map(OsString::from).collect())
}

/// Entry point for the `xargs` binary. Returns the process exit code.
/// On Unix, `OsString` argv bytes are preserved verbatim for COMMAND,
/// INITIAL-ARGS, `-a FILE`, `-I`/`-E` patterns and `--process-slot-var`.
pub fn run_os(args: Vec<OsString>) -> i32 {
    let Cli {
        mut opts,
        cmd,
        input_file,
        replace,
        eof,
        slot_var,
    } = match parse_args_os(&args) {
        Ok(v) => v,
        Err(e) => {
            if let Some(raw) = &e.raw {
                print_raw_err(&[b"xargs: ", raw]);
            } else {
                let _ = writeln!(io::stderr(), "xargs: {}", e.msg);
            }
            if e.hint {
                let _ = writeln!(io::stderr(), "Try 'xargs --help' for more information.");
            }
            return 1;
        }
    };
    if opts.help {
        println!("{USAGE}");
        return 0;
    }
    if opts.version {
        println!("xargs (rust-findutils) {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    if opts.eof_str.is_some() && (opts.null || opts.delimiter.is_some()) {
        let _ = writeln!(
            io::stderr(),
            "xargs: warning: the -E option has no effect if -0 or -d is used.\n"
        );
    }
    let limits = match compute_exec_limits() {
        Some(l) => l,
        None => {
            let _ = writeln!(io::stderr(), "xargs: environment is too large for exec");
            return 1;
        }
    };
    if opts.max_chars == DEFAULT_MAX_CHARS {
        opts.max_chars = sensible_arg_max(limits.posix_arg_size_max);
    }
    if opts.max_chars > limits.posix_arg_size_max {
        let _ = writeln!(
            io::stderr(),
            "xargs: value {} for -s option should be <= {}",
            opts.max_chars,
            limits.posix_arg_size_max
        );
        opts.max_chars = limits.posix_arg_size_max;
    }
    // GNU opens -a FILE before printing --show-limits and reading input.
    enum InputSrc {
        Stdin,
        File(File),
    }
    let mut input_src = InputSrc::Stdin;
    if let Some(a) = input_file.as_ref() {
        if a.as_bytes() != b"-" {
            match File::open(a.to_os_string()) {
                Ok(f) => input_src = InputSrc::File(f),
                Err(e) => {
                    let _ = writeln!(
                        io::stderr(),
                        "xargs: Cannot open input file {}: {}",
                        crate::find::quote_err_filename(a.as_bytes()),
                        strerror_text(&e)
                    );
                    return 1;
                }
            }
        }
    }
    if opts.show_limits {
        let _ = writeln!(
            io::stderr(),
            "Your environment variables take up {} bytes",
            limits.env_size
        );
        let _ = writeln!(
            io::stderr(),
            "POSIX upper limit on argument length (this system): {}",
            limits.posix_arg_size_max
        );
        let _ = writeln!(
            io::stderr(),
            "POSIX smallest allowable upper limit on argument length (all systems): {}",
            limits.posix_arg_size_min
        );
        let _ = writeln!(
            io::stderr(),
            "Maximum length of command we could actually use: {}",
            limits.posix_arg_size_max.saturating_sub(limits.env_size)
        );
        let _ = writeln!(
            io::stderr(),
            "Size of command buffer we are actually using: {}",
            opts.max_chars
        );
        let _ = writeln!(
            io::stderr(),
            "Maximum parallelism (--max-procs must be no greater): {MAX_PROC_MAX}"
        );
    }
    let base_args: Vec<Arg> = if cmd.is_empty() {
        vec![Arg::from_str("echo")]
    } else {
        cmd
    };
    let replace_mode = opts.replace_str.is_some();
    let base_cost: usize = base_args.iter().map(arg_cost).sum();
    if !replace_mode && base_cost > opts.max_chars {
        // GNU pushes INITIAL-ARGS right after --show-limits, before reading.
        let _ = writeln!(
            io::stderr(),
            "xargs: cannot fit single argument within argument list size limit"
        );
        return 1;
    }
    let mut input = Vec::new();
    // GNU xargs reads with getc()/getdelim() and treats I/O errors as EOF
    // (e.g. `-a DIR` runs the command with empty input and exits 0).
    let _ = match input_src {
        InputSrc::File(mut file) => file.read_to_end(&mut input),
        InputSrc::Stdin => io::stdin().lock().read_to_end(&mut input),
    };
    let eof_bytes = eof.as_ref().map(|a| a.as_bytes());
    let rep_bytes = replace.as_ref().map(|a| a.as_bytes());
    // read_line()/read_string() stop with "argument line too long" once an
    // item would overflow arg_max - initial_arg_cost - 1 bytes.
    let token_limit: Option<isize> = if replace_mode {
        None
    } else {
        Some(opts.max_chars as isize - base_cost as isize - 1)
    };
    let (tokens, token_error) =
        tokenize_partial_raw(&input, &opts, eof_bytes, rep_bytes, token_limit);
    // GNU's exec_if_possible() flushes pending arguments on a tokenizer error
    // unless -I or -x/-L is in effect.
    let exit_if_size_now = opts.exit_if_size || replace_mode || opts.max_lines.is_some();
    let end = match &token_error {
        None => BuildEnd::Eof,
        Some(_) => BuildEnd::Error {
            flush_pending: !exit_if_size_now,
        },
    };
    let built = build_batches_raw(&tokens, &opts, &base_args, rep_bytes, end);
    let slot_var_os: Option<OsString> = slot_var.as_ref().map(Arg::to_os_string);
    let code = if built.batches.is_empty() {
        0
    } else {
        execute_batches(built.batches, &opts, slot_var_os.as_deref())
    };
    if let Some(e) = built.error {
        let _ = writeln!(io::stderr(), "xargs: {e}");
        return 1;
    }
    if let Some(e) = token_error {
        // GNU xargs flushes completed arguments before reporting a syntax
        // error and exits with status 1.
        let _ = writeln!(io::stderr(), "xargs: {e}");
        return 1;
    }
    code
}

/// Write a diagnostic composed of raw byte fragments plus a newline.
fn print_raw_err(parts: &[&[u8]]) {
    let stderr = io::stderr();
    let mut h = stderr.lock();
    for p in parts {
        let _ = h.write_all(p);
    }
    let _ = h.write_all(b"\n");
}

fn strerror_text(e: &io::Error) -> String {
    let s = e.to_string();
    match s.find(" (os error ") {
        Some(idx) => s[..idx].to_string(),
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(input: &str, opts: &XargsOptions) -> Vec<String> {
        tokenize(input.as_bytes(), opts)
            .unwrap()
            .into_iter()
            .map(|t| t.text)
            .collect()
    }

    #[test]
    fn default_tokenization_handles_quotes_and_escapes() {
        let o = XargsOptions::default();
        assert_eq!(toks("a b c", &o), vec!["a", "b", "c"]);
        assert_eq!(
            toks("'hello world' \"x y\" z\\ w", &o),
            vec!["hello world", "x y", "z w"]
        );
        assert_eq!(toks("a\"b\"c ''", &o), vec!["abc", ""]);
    }

    #[test]
    fn unmatched_quote_is_error() {
        let o = XargsOptions::default();
        assert!(tokenize(b"a 'b c", &o).is_err());
        assert!(tokenize(b"a \"b", &o).is_err());
    }

    #[test]
    fn null_mode_splits_on_nul() {
        let o = XargsOptions {
            null: true,
            ..Default::default()
        };
        let t = tokenize(b"a b\0c\0\0d\0", &o).unwrap();
        assert_eq!(
            t.iter().map(|x| x.text.as_str()).collect::<Vec<_>>(),
            vec!["a b", "c", "", "d"]
        );
    }

    #[test]
    fn logical_lines_tracked() {
        let o = XargsOptions::default();
        let t = tokenize(b"a b\nc d\ne", &o).unwrap();
        assert!(!t[0].at_line_end);
        assert!(t[1].at_line_end);
        assert!(t[3].at_line_end);
        assert!(t[4].at_line_end);
    }

    #[test]
    fn batching_by_max_args_and_lines() {
        let o = XargsOptions {
            max_args: Some(2),
            ..Default::default()
        };
        let t = tokenize(b"a b c d e", &o).unwrap();
        let b = build_batches(&t, &o, &["echo".to_string()]).unwrap();
        assert_eq!(b.len(), 3);
        assert_eq!(b[0], vec!["echo", "a", "b"]);
        assert_eq!(b[2], vec!["echo", "e"]);

        let o2 = XargsOptions {
            max_lines: Some(1),
            ..Default::default()
        };
        let t2 = tokenize(b"a b\nc d\n", &o2).unwrap();
        let b2 = build_batches(&t2, &o2, &["echo".to_string()]).unwrap();
        assert_eq!(b2, vec![vec!["echo", "a", "b"], vec!["echo", "c", "d"]]);
    }

    #[test]
    fn replace_mode_substitutes_per_line() {
        let o = XargsOptions {
            replace_str: Some("{}".to_string()),
            ..Default::default()
        };
        let t = tokenize(b"one two\nthree\n", &o).unwrap();
        let b = build_batches(&t, &o, &["echo".to_string(), "x={}".to_string()]).unwrap();
        assert_eq!(b, vec![vec!["echo", "x=one two"], vec!["echo", "x=three"]]);
    }

    #[test]
    fn empty_input_and_no_run_if_empty() {
        let o = XargsOptions::default();
        let t = tokenize(b"", &o).unwrap();
        let b = build_batches(&t, &o, &["echo".to_string()]).unwrap();
        assert_eq!(b, vec![vec!["echo"]]);

        let o2 = XargsOptions {
            no_run_if_empty: true,
            ..Default::default()
        };
        let b2 = build_batches(&t, &o2, &["echo".to_string()]).unwrap();
        assert!(b2.is_empty());
    }

    #[test]
    fn parse_options_with_attached_values() {
        let args: Vec<String> = ["-n2", "-P3", "-I{}", "echo", "hi"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (o, cmd) = parse_args(&args).unwrap();
        // Last of -n/-I wins: -I{} clears the earlier -n2.
        assert_eq!(o.max_args, None);
        assert_eq!(o.max_procs, 3);
        assert_eq!(o.replace_str.as_deref(), Some("{}"));
        assert_eq!(cmd, vec!["echo", "hi"]);
    }

    #[test]
    fn delimiter_escapes_and_slot_var() {
        assert_eq!(parse_delim(b"\\72").unwrap(), b':');
        assert_eq!(parse_delim(b"\\x3a").unwrap(), b':');
        assert_eq!(parse_delim(b"\\n").unwrap(), b'\n');
        assert_eq!(parse_delim(b"\\a").unwrap(), 0x07);
        assert_eq!(parse_delim(b"\\b").unwrap(), 0x08);
        assert_eq!(parse_delim(b"\\f").unwrap(), 0x0c);
        assert_eq!(parse_delim(b"\\v").unwrap(), 0x0b);
        assert_eq!(parse_delim(b"\\r").unwrap(), b'\r');
        assert_eq!(parse_delim(b"\\t").unwrap(), b'\t');
        assert_eq!(parse_delim(b"\\t"), parse_delim(b"\\t"));
        assert_eq!(parse_delim(b"\\\\").unwrap(), b'\\');
        assert_eq!(parse_delim(b"\\0").unwrap(), 0);
        assert_eq!(parse_delim(b"\\101").unwrap(), b'A');
        // GNU treats a bare \x as NUL and accepts 0x-prefixed hex after \x.
        assert_eq!(parse_delim(b"\\x").unwrap(), 0);
        assert_eq!(parse_delim(b"\\x0").unwrap(), 0);
        assert_eq!(parse_delim(b"\\x000041").unwrap(), b'A');
        // Raw single bytes above 0x7f are valid delimiters (byte-oriented,
        // not decoded through UTF-8).
        assert_eq!(parse_delim(&[0xff]).unwrap(), 0xff);
        assert_eq!(parse_delim(&[0x80]).unwrap(), 0x80);
        let e = parse_delim(b"a\xff").unwrap_err();
        assert_eq!(
            e.raw.as_deref(),
            Some(&b"Invalid input delimiter specification a\xff: the delimiter must be either a single character or an escape sequence starting with \\."[..])
        );
        let e = parse_delim(b"ab").unwrap_err();
        assert_eq!(
            e.msg,
            "Invalid input delimiter specification ab: the delimiter must be either a single character or an escape sequence starting with \\."
        );
        assert!(!e.hint);
        let e = parse_delim(b"\\q").unwrap_err();
        assert_eq!(
            e.msg,
            "Invalid escape sequence \\q in input delimiter specification."
        );
        let e = parse_delim(b"\\xZZ").unwrap_err();
        assert_eq!(
            e.msg,
            "Invalid escape sequence \\xZZ in input delimiter specification; trailing characters ZZ not recognised."
        );
        let e = parse_delim(b"\\777").unwrap_err();
        assert_eq!(
            e.msg,
            "Invalid escape sequence \\777 in input delimiter specification; character values must not exceed 377."
        );
        let e = parse_delim(b"\\x100").unwrap_err();
        assert_eq!(
            e.msg,
            "Invalid escape sequence \\x100 in input delimiter specification; character values must not exceed ff."
        );
        let args: Vec<String> = ["-P", "0", "--process-slot-var=SLOT", "echo"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (o, _) = parse_args(&args).unwrap();
        assert_eq!(o.max_procs, usize::MAX);
        assert_eq!(o.slot_var.as_deref(), Some("SLOT"));
    }

    #[test]
    fn clustered_short_options_and_open_tty() {
        let args: Vec<String> = ["-0rt", "-n2", "echo"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (o, cmd) = parse_args(&args).unwrap();
        assert!(o.null && o.no_run_if_empty && o.verbose);
        assert_eq!(o.max_args, Some(2));
        assert_eq!(cmd, vec!["echo"]);

        let args: Vec<String> = ["-rn", "3", "echo"].iter().map(|s| s.to_string()).collect();
        let (o, _) = parse_args(&args).unwrap();
        assert!(o.no_run_if_empty);
        assert_eq!(o.max_args, Some(3));

        let args: Vec<String> = ["-o", "echo"].iter().map(|s| s.to_string()).collect();
        let (o, _) = parse_args(&args).unwrap();
        assert!(o.open_tty);

        let args: Vec<String> = ["-rn2", "-o", "echo"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (o, _) = parse_args(&args).unwrap();
        assert!(o.open_tty && o.no_run_if_empty);
        assert_eq!(o.max_args, Some(2));
    }

    #[test]
    fn optional_long_args_and_trailing_l_in_cluster() {
        let parse = |v: &[&str]| {
            let a: Vec<String> = v.iter().map(|s| s.to_string()).collect();
            parse_args(&a).unwrap()
        };
        // Bare --replace uses the default `{}` and leaves COMMAND intact.
        let (o, cmd) = parse(&["--replace", "printf", "[%s]", "{}"]);
        assert_eq!(o.replace_str.as_deref(), Some("{}"));
        assert_eq!(cmd, vec!["printf", "[%s]", "{}"]);
        let (o, _) = parse(&["--replace=R", "echo", "R"]);
        assert_eq!(o.replace_str.as_deref(), Some("R"));
        // Bare --eof clears the EOF string instead of consuming COMMAND.
        let (o, cmd) = parse(&["--eof", "printf", "[%s]"]);
        assert_eq!(o.eof_str, None);
        assert_eq!(cmd, vec!["printf", "[%s]"]);
        let (o, _) = parse(&["--eof=STOP", "echo"]);
        assert_eq!(o.eof_str.as_deref(), Some("STOP"));
        let (o, _) = parse(&["-E", "STOP", "echo"]);
        assert_eq!(o.eof_str.as_deref(), Some("STOP"));
        // A trailing `l` in a short-option cluster defaults to one line.
        let (o, cmd) = parse(&["-rl", "echo"]);
        assert!(o.no_run_if_empty);
        assert_eq!(o.max_lines, Some(1));
        assert_eq!(cmd, vec!["echo"]);
        let (o, _) = parse(&["-rl3", "echo"]);
        assert_eq!(o.max_lines, Some(3));
        // GNU getopt_long accepts unambiguous long-option prefixes.
        let (o, _) = parse(&["--max-a=2", "echo"]);
        assert_eq!(o.max_args, Some(2));
        let (o, _) = parse(&["--verb", "echo"]);
        assert!(o.verbose);
        let (o, _) = parse(&["--repl=R", "echo", "R"]);
        assert_eq!(o.replace_str.as_deref(), Some("R"));
        let args: Vec<String> = ["--max=2", "echo"].iter().map(|s| s.to_string()).collect();
        assert!(parse_args(&args).is_err());
    }

    #[test]
    fn mutually_exclusive_limits_last_wins() {
        let parse = |v: &[&str]| {
            let a: Vec<String> = v.iter().map(|s| s.to_string()).collect();
            parse_args(&a).unwrap().0
        };
        let o = parse(&["-I{}", "-n", "2", "echo"]);
        assert_eq!(o.replace_str, None);
        assert_eq!(o.max_args, Some(2));
        let o = parse(&["-n", "2", "-I{}", "echo"]);
        assert_eq!(o.max_args, None);
        assert_eq!(o.replace_str.as_deref(), Some("{}"));
        let o = parse(&["-I{}", "-L2", "echo"]);
        assert_eq!(o.replace_str, None);
        assert_eq!(o.max_lines, Some(2));
        let o = parse(&["-L2", "-I{}", "echo"]);
        assert_eq!(o.max_lines, None);
        assert_eq!(o.replace_str.as_deref(), Some("{}"));
        let o = parse(&["-L2", "-n1", "echo"]);
        assert_eq!(o.max_lines, None);
        assert_eq!(o.max_args, Some(1));
    }

    #[test]
    fn default_tokenization_gnu_corner_cases() {
        let o = XargsOptions::default();
        // NUL truncates the current item at output time but does not stop
        // tokenizing later items on the same line.
        assert_eq!(toks("a b\0c d\n", &o), vec!["a", "b", "d"]);
        assert_eq!(toks("a b \0c\n", &o), vec!["a", "b", ""]);
        assert_eq!(toks("\"q\0w\" x\n", &o), vec!["q", "x"]);
        // Backslashes inside either quote style are literal in GNU xargs.
        assert_eq!(toks("\"a\\ b\" 'c\\ d'\n", &o), vec!["a\\ b", "c\\ d"]);
        // Backslash-newline embeds a newline in the argument.
        assert_eq!(toks("a\\\nb\n", &o), vec!["a\nb"]);
        // A trailing backslash at EOF is dropped without an error.
        assert_eq!(toks("a\\", &o), vec!["a"]);
        // CR is an ordinary character, not a separator.
        assert_eq!(toks("a\r\n", &o), vec!["a\r"]);
        // Nothing but the trailing backslash produces no token.
        assert!(toks("\\", &o).is_empty());
    }

    #[test]
    fn logical_line_counting_skips_trailing_blank_lines() {
        let o = XargsOptions {
            max_lines: Some(1),
            ..Default::default()
        };
        let t = tokenize(b"a \nb\nc\n", &o).unwrap();
        assert_eq!(
            t.iter().map(|x| x.text.as_str()).collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
        assert!(!t[0].at_line_end);
        assert!(t[1].at_line_end && t[1].counts_line);
        assert!(t[2].counts_line);
        let b = build_batches(&t, &o, &["echo".to_string()]).unwrap();
        assert_eq!(
            b,
            vec![
                vec!["echo".to_string(), "a".to_string(), "b".to_string()],
                vec!["echo".to_string(), "c".to_string()],
            ]
        );
        // -L implies -x while active, but losing -L to a later -n clears
        // the implicit -x (an explicit -x still sticks).
        let o = XargsOptions {
            max_args: Some(2),
            max_chars: 12,
            ..Default::default()
        };
        let t = tokenize(b"aaaaa b\n", &o).unwrap();
        let b = build_batches(&t, &o, &["echo".to_string()]).unwrap();
        assert_eq!(b.len(), 2);
        let o = XargsOptions {
            max_lines: Some(1),
            max_chars: 12,
            ..Default::default()
        };
        let t = tokenize(b"aaaaa b\n", &o).unwrap();
        assert!(build_batches(&t, &o, &["echo".to_string()]).is_err());
    }

    #[test]
    fn replace_tokenization_preserves_whitespace() {
        let o = XargsOptions {
            replace_str: Some("{}".to_string()),
            ..Default::default()
        };
        assert_eq!(toks("a   b\t c\n", &o), vec!["a   b\t c"]);
        assert_eq!(toks("  lead  x  \n", &o), vec!["lead  x  "]);
        assert_eq!(toks("a \"b c\" d\n", &o), vec!["a b c d"]);
        assert_eq!(toks("a 'b c' d\n", &o), vec!["a b c d"]);
        assert_eq!(toks("a \nb\nc\n", &o), vec!["a ", "b", "c"]);
        assert_eq!(toks("a\0b\nc\n", &o), vec!["a", "c"]);
        assert_eq!(toks("\"\"\nx\n", &o), vec!["", "x"]);
        assert!(toks("", &o).is_empty());
        assert!(toks("   \n\n", &o).is_empty());
        assert!(toks("\\", &o).is_empty());
        assert_eq!(toks("a\\\nb\n", &o), vec!["a\nb"]);
        let empty = build_batches(&[], &o, &["echo".to_string()]).unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn delimiter_mode_truncates_embedded_nul_without_warning() {
        let o = XargsOptions {
            delimiter: Some(b':'),
            ..Default::default()
        };
        assert_eq!(toks("a\0b:c\n", &o), vec!["a", "c\n"]);
        let o = XargsOptions {
            null: true,
            eof_str: Some("STOP".to_string()),
            ..Default::default()
        };
        assert_eq!(toks("a\0STOP\0b\0", &o), vec!["a", "STOP", "b"]);
    }

    #[test]
    fn syntax_error_keeps_completed_tokens_and_gnu_wording() {
        let o = XargsOptions::default();
        let (t, err) = tokenize_partial(b"a b \"c\n", &o);
        assert_eq!(
            t.iter().map(|x| x.text.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert_eq!(
            err.as_deref(),
            Some(
                "unmatched double quote; by default quotes are special to xargs unless you use the -0 option"
            )
        );
        let (t, err) = tokenize_partial(b"a 'b\n", &o);
        assert_eq!(
            t.iter().map(|x| x.text.as_str()).collect::<Vec<_>>(),
            vec!["a"]
        );
        assert!(err.unwrap().starts_with("unmatched single quote"));
        let o = XargsOptions {
            replace_str: Some("{}".to_string()),
            ..Default::default()
        };
        let (t, err) = tokenize_partial(b"good\nbad \"q\n", &o);
        assert_eq!(
            t.iter().map(|x| x.text.as_str()).collect::<Vec<_>>(),
            vec!["good"]
        );
        assert!(err.is_some());
    }

    #[test]
    fn eof_string_stops_before_later_syntax_errors() {
        let o = XargsOptions {
            eof_str: Some("STOP".to_string()),
            ..Default::default()
        };
        assert_eq!(toks("one\nSTOP\na \"b\n", &o), vec!["one"]);
        assert_eq!(toks("one STOP two\n", &o), vec!["one"]);
        let o = XargsOptions {
            eof_str: Some("STOP".to_string()),
            replace_str: Some("{}".to_string()),
            ..Default::default()
        };
        assert_eq!(toks("one\nSTOP\na \"b\n", &o), vec!["one"]);
    }

    #[test]
    fn trace_quoting_matches_gnu_shell_escape() {
        assert_eq!(quote_for_trace(""), "''");
        assert_eq!(quote_for_trace("abc"), "abc");
        assert_eq!(quote_for_trace("a b"), "'a b'");
        assert_eq!(quote_for_trace("a'b"), "\"a'b\"");
        assert_eq!(quote_for_trace("a\"b"), "'a\"b'");
        assert_eq!(quote_for_trace("a$b"), "'a$b'");
        assert_eq!(quote_for_trace("a\\b"), "'a\\b'");
        assert_eq!(quote_for_trace("a!b"), "'a!b'");
        assert_eq!(quote_for_trace("a=1"), "'a=1'");
        assert_eq!(quote_for_trace("~x"), "'~x'");
        assert_eq!(quote_for_trace("a~b"), "a~b");
        assert_eq!(quote_for_trace("#x"), "'#x'");
        assert_eq!(quote_for_trace("a#b"), "a#b");
        assert_eq!(quote_for_trace("a%+,-./:@_{}]"), "a%+,-./:@_{}]");
        assert_eq!(quote_for_trace("a\tb"), "'a'$'\\t''b'");
        assert_eq!(quote_for_trace("a\nb"), "'a'$'\\n''b'");
        assert_eq!(quote_for_trace("a\x01b"), "'a'$'\\001''b'");
        assert_eq!(quote_for_trace("\ta"), "''$'\\t''a'");
        assert_eq!(quote_for_trace("a'\"b"), "'a'\\''\"b'");
        assert_eq!(quote_for_trace("ümlaut"), "ümlaut");
        assert_eq!(quote_for_trace("café x"), "'café x'");
        assert_eq!(quote_for_trace("café\tx"), "'café'$'\\t''x'");
    }

    #[test]
    fn exec_limits_are_consistent() {
        let Some(lim) = compute_exec_limits() else {
            return;
        };
        let arg_max = system_arg_max().unwrap_or(2_097_152);
        assert_eq!(
            lim.posix_arg_size_max + lim.env_size + POSIX_ARG_MAX_HEADROOM,
            arg_max
        );
        assert_eq!(lim.posix_arg_size_min, 4096);
        assert!(lim.posix_arg_size_max >= lim.posix_arg_size_min);
        let buf = sensible_arg_max(lim.posix_arg_size_max);
        assert!(buf >= lim.posix_arg_size_min);
        assert!(buf <= lim.posix_arg_size_max.max(lim.posix_arg_size_min));
        assert_eq!(sensible_arg_max(1_000_000), DEFAULT_MAX_CHARS);
        assert_eq!(sensible_arg_max(100_000), 100_000);
    }

    #[test]
    fn tokenize_retains_raw_non_utf8_bytes() {
        let o = XargsOptions::default();
        let t = tokenize(b"a\xffb c\n", &o).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].bytes, b"a\xffb");
        assert_eq!(t[1].bytes, b"c");
        // The public lossy text view still works for display/API users.
        assert_eq!(t[0].text, "a\u{fffd}b");

        let o0 = XargsOptions {
            null: true,
            ..Default::default()
        };
        let t0 = tokenize(b"x\xffy\0z\0", &o0).unwrap();
        assert_eq!(t0[0].bytes, b"x\xffy");
        assert_eq!(t0[1].bytes, b"z");

        let od = XargsOptions {
            delimiter: Some(b':'),
            ..Default::default()
        };
        let td = tokenize(b"a\xff\0b:c!", &od).unwrap();
        assert_eq!(td[0].bytes, b"a\xff");
        assert_eq!(td[1].bytes, b"c!");

        let oi = XargsOptions {
            replace_str: Some("{}".to_string()),
            ..Default::default()
        };
        let ti = tokenize(b"p\xffq r\n", &oi).unwrap();
        assert_eq!(ti[0].bytes, b"p\xffq r");

        // -E matches raw bytes, not the lossy replacement-character view.
        let oe = XargsOptions {
            eof_str: Some("a\u{fffd}b".to_string()),
            ..Default::default()
        };
        let te = tokenize(b"a\xffb\nnext\n", &oe).unwrap();
        assert_eq!(te.len(), 2);
        assert_eq!(te[0].bytes, b"a\xffb");
    }

    fn build_ok(b: Built) -> Vec<Vec<Arg>> {
        assert!(b.error.is_none(), "unexpected error: {:?}", b.error);
        b.batches
    }

    fn raw_base(parts: &[&str]) -> Vec<Arg> {
        parts.iter().map(|s| Arg::from_str(s)).collect()
    }

    #[test]
    fn raw_batches_preserve_non_utf8_and_replace() {
        let o = XargsOptions {
            max_args: Some(1),
            ..Default::default()
        };
        let t = tokenize(b"a\xffb c\n", &o).unwrap();
        let b = build_ok(build_batches_raw(
            &t,
            &o,
            &raw_base(&["printf", "<%s>"]),
            None,
            BuildEnd::Eof,
        ));
        assert_eq!(b.len(), 2);
        assert_eq!(b[0][2].as_bytes(), b"a\xffb");
        assert_eq!(b[1][2].as_bytes(), b"c");
        // Public helper still exposes the lossy string view.
        let lossy = build_batches(&t, &o, &["printf".to_string()]).unwrap();
        assert_eq!(lossy[0][1], "a\u{fffd}b");

        let oi = XargsOptions {
            replace_str: Some("{}".to_string()),
            max_chars: 1000,
            ..Default::default()
        };
        let ti = tokenize(b"p\xffq r\n", &oi).unwrap();
        let bi = build_ok(build_batches_raw(
            &ti,
            &oi,
            &raw_base(&["echo", "pre-{}", "{}"]),
            Some(b"{}"),
            BuildEnd::Eof,
        ));
        assert_eq!(bi[0][0].as_bytes(), b"echo");
        assert_eq!(bi[0][1].as_bytes(), b"pre-p\xffq r");
        assert_eq!(bi[0][2].as_bytes(), b"p\xffq r");

        // -s accounting counts raw bytes (2 + NUL = 3), not the 3-byte
        // replacement character in the lossy view.
        let tc = tokenize(b"x\xff\n", &XargsOptions::default()).unwrap();
        let oc = XargsOptions {
            max_chars: 5,
            ..Default::default()
        };
        let bc = build_ok(build_batches_raw(
            &tc,
            &oc,
            &raw_base(&["e"]),
            None,
            BuildEnd::Eof,
        ));
        assert_eq!(bc.len(), 1);
        assert_eq!(bc[0][1].as_bytes(), b"x\xff");
    }

    #[test]
    fn replace_mode_skips_command_and_handles_empty_pattern() {
        let oi = XargsOptions {
            replace_str: Some("{}".to_string()),
            max_chars: 1000,
            ..Default::default()
        };
        let ti = tokenize(b"X\n", &oi).unwrap();
        let bi = build_ok(build_batches_raw(
            &ti,
            &oi,
            &raw_base(&["ec{}", "hi{}"]),
            Some(b"{}"),
            BuildEnd::Eof,
        ));
        assert_eq!(bi[0][0].as_bytes(), b"ec{}");
        assert_eq!(bi[0][1].as_bytes(), b"hiX");

        let oe = XargsOptions {
            replace_str: Some(String::new()),
            max_chars: 1000,
            ..Default::default()
        };
        let te = tokenize(b"X\n", &oe).unwrap();
        let be_err = build_batches_raw(
            &te,
            &oe,
            &raw_base(&["echo", "hi"]),
            Some(b""),
            BuildEnd::Eof,
        );
        assert_eq!(be_err.error.as_deref(), Some("command too long"));
        assert!(be_err.batches.is_empty());
        let be = build_ok(build_batches_raw(
            &te,
            &oe,
            &raw_base(&["echo"]),
            Some(b""),
            BuildEnd::Eof,
        ));
        assert_eq!(be.len(), 1);
        assert_eq!(be[0].len(), 1);
        assert_eq!(be[0][0].as_bytes(), b"echo");
        let te_empty = tokenize(b"", &oe).unwrap();
        assert!(build_ok(build_batches_raw(
            &te_empty,
            &oe,
            &raw_base(&["echo", "hi"]),
            Some(b""),
            BuildEnd::Eof,
        ))
        .is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn cli_argv_retains_raw_non_utf8_bytes() {
        use std::os::unix::ffi::OsStringExt;

        let os = |b: &[u8]| OsString::from_vec(b.to_vec());
        // -I PATTERN, attached and separate forms, plus COMMAND/INITIAL-ARGS.
        let cli = parse_args_os(&[
            os(b"-I"),
            os(b"R\xff"),
            os(b"tool\xfe"),
            os(b"pre-R\xff-suf"),
        ])
        .unwrap();
        assert_eq!(cli.replace.as_ref().unwrap().as_bytes(), b"R\xff");
        assert_eq!(cli.cmd[0].as_bytes(), b"tool\xfe");
        assert_eq!(cli.cmd[1].as_bytes(), b"pre-R\xff-suf");
        // The public lossy option field remains populated for API callers.
        assert_eq!(cli.opts.replace_str.as_deref(), Some("R\u{fffd}"));

        // -E raw sentinel, -a raw input path, --process-slot-var raw name.
        let cli = parse_args_os(&[
            os(b"-E"),
            os(b"E\xff"),
            os(b"-a"),
            os(b"/tmp/in\xff"),
            os(b"--process-slot-var=SLOT\xff"),
            os(b"--replace={\xff}"),
            os(b"echo"),
        ])
        .unwrap();
        assert_eq!(cli.eof.as_ref().unwrap().as_bytes(), b"E\xff");
        assert_eq!(cli.input_file.as_ref().unwrap().as_bytes(), b"/tmp/in\xff");
        assert_eq!(cli.slot_var.as_ref().unwrap().as_bytes(), b"SLOT\xff");
        assert_eq!(cli.replace.as_ref().unwrap().as_bytes(), b"{\xff}");

        // Short attached form -I{} and long --eof=... keep raw bytes too.
        let cli = parse_args_os(&[os(b"-0EB\xff"), os(b"--eof=C\xfe"), os(b"echo")]).unwrap();
        assert_eq!(cli.eof.as_ref().unwrap().as_bytes(), b"C\xfe");
        // -n clears an earlier -I; the raw pattern must be dropped as well.
        let cli = parse_args_os(&[os(b"-I"), os(b"R\xff"), os(b"-n2"), os(b"echo")]).unwrap();
        assert!(cli.opts.replace_str.is_none());
        assert!(cli.replace.is_none());
        // -e clears a prior -E raw sentinel.
        let cli = parse_args_os(&[os(b"-E"), os(b"E\xff"), os(b"-e"), os(b"echo")]).unwrap();
        assert!(cli.eof.is_none());
    }

    #[test]
    fn trace_quoting_handles_invalid_utf8() {
        assert_eq!(quote_for_trace_bytes(b"a\xffb"), "'a'$'\\377''b'");
        assert_eq!(quote_for_trace_bytes(b"\xff"), "''$'\\377'");
        assert_eq!(quote_for_trace_bytes(b"a\xffb c"), "'a'$'\\377''b c'");
        assert_eq!(quote_for_trace_bytes(b"\xff\xfe"), "''$'\\377\\376'");
        // Valid UTF-8 still goes through the Unicode-aware path.
        assert_eq!(quote_for_trace_bytes("café".as_bytes()), "café");
        assert_eq!(quote_for_trace_bytes(b"caf\xc3\xa9"), "café");
    }
}
