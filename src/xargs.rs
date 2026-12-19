//! `xargs` — input tokenizer, batcher and parallel command runner.
//!
//! Compatible with the commonly used GNU xargs options and exit-code contract:
//! 0 success, 123 if any invocation exited 1–125, 124 if an invocation exited 255,
//! 125 if killed by a signal, 126 if the command could not be run,
//! 127 if the command was not found, 1 for other errors.

use std::fs::File;
use std::io::{self, Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

const DEFAULT_MAX_CHARS: usize = 131_072;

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub text: String,
    pub at_line_end: bool,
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

fn parse_usize(name: &str, val: &str) -> Result<usize, String> {
    val.parse::<usize>()
        .map_err(|_| format!("invalid number `{val}' for {name}"))
}

fn parse_delim(name: &str, val: &str) -> Result<u8, String> {
    let bytes = val.as_bytes();
    if bytes.len() == 1 {
        return Ok(bytes[0]);
    }
    if let Some(hex) = val.strip_prefix("\\x") {
        if !hex.is_empty() && hex.len() <= 2 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                return Ok(v);
            }
        }
        return Err(format!("invalid delimiter `{val}' for {name}"));
    }
    if let Some(rest) = val.strip_prefix('\\') {
        return match rest {
            "n" => Ok(b'\n'),
            "t" => Ok(b'\t'),
            "0" => Ok(0),
            "r" => Ok(b'\r'),
            // \NNN is an octal character code (GNU xargs); \0 also lands here for "00".."077".
            _ if !rest.is_empty()
                && rest.len() <= 3
                && rest.bytes().all(|b| (b'0'..=b'7').contains(&b)) =>
            {
                u8::from_str_radix(rest, 8)
                    .map_err(|_| format!("invalid delimiter `{val}' for {name}"))
            }
            _ => Err(format!("invalid delimiter `{val}' for {name}")),
        };
    }
    Err(format!(
        "invalid delimiter `{val}' for {name} (must be a single character)"
    ))
}

/// Parse command-line arguments into options + command vector.
fn warn_exclusive(prev: &str, new: &str) {
    eprintln!(
        "xargs: warning: options {prev} and {new} are mutually exclusive, ignoring previous {prev} value"
    );
}

fn set_replace(o: &mut XargsOptions, v: String) {
    if o.max_args.is_some() {
        warn_exclusive("--max-args", "--replace/-I/-i");
        o.max_args = None;
    }
    if o.max_lines.is_some() {
        warn_exclusive("--max-lines", "--replace/-I/-i");
        o.max_lines = None;
    }
    o.replace_str = Some(v);
}

fn set_max_args(o: &mut XargsOptions, n: usize) -> Result<(), String> {
    if n == 0 {
        return Err("value 0 for -n is invalid".to_string());
    }
    if o.replace_str.is_some() {
        warn_exclusive("--replace", "--max-args/-n");
        o.replace_str = None;
    }
    if o.max_lines.is_some() {
        warn_exclusive("--max-lines", "--max-args/-n");
        o.max_lines = None;
    }
    o.max_args = Some(n);
    Ok(())
}

fn set_max_lines(o: &mut XargsOptions, n: usize) -> Result<(), String> {
    if n == 0 {
        return Err("value 0 for -L is invalid".to_string());
    }
    if o.replace_str.is_some() {
        warn_exclusive("--replace", "--max-lines/-L");
        o.replace_str = None;
    }
    if o.max_args.is_some() {
        warn_exclusive("--max-args", "--max-lines/-L");
        o.max_args = None;
    }
    o.max_lines = Some(n);
    Ok(())
}

pub fn parse_args(args: &[String]) -> Result<(XargsOptions, Vec<String>), String> {
    let mut o = XargsOptions::default();
    let mut cmd: Vec<String> = Vec::new();
    let mut i = 0;
    let mut only_positional = false;
    while i < args.len() {
        let a = args[i].clone();
        if only_positional {
            cmd.push(a);
            i += 1;
            continue;
        }
        if a == "--" {
            only_positional = true;
            i += 1;
            continue;
        }
        if a == "-" || !a.starts_with('-') {
            // First non-option begins COMMAND; everything after is positional.
            only_positional = true;
            cmd.push(a);
            i += 1;
            continue;
        }
        // Clustered short options such as -0rt, -rn2, -I{} or -P0.
        if !a.starts_with("--") && a.len() > 2 {
            let bytes = a.as_bytes();
            let mut j = 1usize;
            while j < bytes.len() {
                let c = bytes[j] as char;
                let rest = &a[j + 1..];
                match c {
                    '0' => o.null = true,
                    'r' => o.no_run_if_empty = true,
                    't' => o.verbose = true,
                    'x' => o.exit_if_size = true,
                    'o' => o.open_tty = true,
                    'p' => {
                        o.interactive = true;
                        o.verbose = true;
                    }
                    'e' => {
                        if rest.is_empty() {
                            o.eof_str = None;
                        } else {
                            o.eof_str = Some(rest.to_string());
                            break;
                        }
                    }
                    'i' => {
                        let v = if rest.is_empty() {
                            "{}".to_string()
                        } else {
                            rest.to_string()
                        };
                        set_replace(&mut o, v);
                        break;
                    }
                    'a' | 'd' | 'E' | 'I' | 'l' | 'L' | 'n' | 'P' | 's' => {
                        let v = if rest.is_empty() {
                            i += 1;
                            match args.get(i) {
                                Some(v) => v.clone(),
                                None => {
                                    return Err(format!("option `-{c}' requires an argument"));
                                }
                            }
                        } else {
                            rest.to_string()
                        };
                        match c {
                            'a' => o.input_file = Some(v),
                            'd' => {
                                o.delimiter = Some(parse_delim("-d", &v)?);
                                o.null = o.delimiter == Some(0);
                            }
                            'E' => o.eof_str = if v.is_empty() { None } else { Some(v) },
                            'I' => set_replace(&mut o, v),
                            'l' => {
                                let n = parse_usize("-l", &v)?;
                                set_max_lines(&mut o, n)?;
                            }
                            'L' => {
                                let n = parse_usize("-L", &v)?;
                                set_max_lines(&mut o, n)?;
                            }
                            'n' => {
                                let n = parse_usize("-n", &v)?;
                                set_max_args(&mut o, n)?;
                            }
                            'P' => {
                                let n = parse_usize("-P", &v)?;
                                // GNU treats 0 as "as many processes as possible".
                                o.max_procs = if n == 0 { usize::MAX } else { n };
                            }
                            's' => {
                                let n = parse_usize("-s", &v)?;
                                if n == 0 {
                                    return Err("value 0 for -s is invalid".to_string());
                                }
                                o.max_chars = n;
                            }
                            _ => unreachable!(),
                        }
                        break;
                    }
                    _ => return Err(format!("unrecognized option `{a}'")),
                }
                j += 1;
            }
            i += 1;
            continue;
        }
        let need_next = |i: &mut usize, name: &str| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("option `{name}' requires an argument"))
        };
        let (name, attached): (&str, Option<&str>) = match a.find('=') {
            Some(eq) if a.starts_with("--") => (&a[..eq], Some(&a[eq + 1..])),
            _ => (a.as_str(), None),
        };
        match name {
            "-0" | "--null" => o.null = true,
            "-r" | "--no-run-if-empty" => o.no_run_if_empty = true,
            "-t" | "--verbose" => o.verbose = true,
            "-x" | "--exit" => o.exit_if_size = true,
            "-o" | "--open-tty" => o.open_tty = true,
            "-p" | "--interactive" => {
                o.interactive = true;
                o.verbose = true;
            }
            "--show-limits" => o.show_limits = true,
            "--help" => o.help = true,
            "--version" => o.version = true,
            "-a" | "--arg-file" => {
                o.input_file = Some(match attached {
                    Some(v) => v.to_string(),
                    None => need_next(&mut i, name)?,
                });
            }
            "-d" | "--delimiter" => {
                let v = match attached {
                    Some(v) => v.to_string(),
                    None => need_next(&mut i, name)?,
                };
                o.delimiter = Some(parse_delim(name, &v)?);
                o.null = o.delimiter == Some(0);
            }
            "-E" | "--eof" => {
                let v = match attached {
                    Some(v) => v.to_string(),
                    None => need_next(&mut i, name)?,
                };
                o.eof_str = if v.is_empty() { None } else { Some(v) };
            }
            "-e" => {
                o.eof_str = None; // disables EOF string when no argument attached
            }
            "-n" | "--max-args" => {
                let v = match attached {
                    Some(v) => v.to_string(),
                    None => need_next(&mut i, name)?,
                };
                let n = parse_usize(name, &v)?;
                set_max_args(&mut o, n)?;
            }
            "-L" | "--max-lines" => {
                let v = match attached {
                    Some(v) => v.to_string(),
                    None => need_next(&mut i, name)?,
                };
                let n = parse_usize(name, &v)?;
                set_max_lines(&mut o, n)?;
            }
            "-l" => {
                let v = attached
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "1".to_string());
                let n = parse_usize(name, &v)?;
                set_max_lines(&mut o, n)?;
            }
            "-P" | "--max-procs" => {
                let v = match attached {
                    Some(v) => v.to_string(),
                    None => need_next(&mut i, name)?,
                };
                let n = parse_usize(name, &v)?;
                // GNU treats 0 as "as many processes as possible".
                o.max_procs = if n == 0 { usize::MAX } else { n };
            }
            "--process-slot-var" => {
                let v = match attached {
                    Some(v) => v.to_string(),
                    None => need_next(&mut i, name)?,
                };
                if v.is_empty() {
                    return Err(
                        "option `--process-slot-var' requires a non-empty variable name"
                            .to_string(),
                    );
                }
                o.slot_var = Some(v);
            }
            "-s" | "--max-chars" => {
                let v = match attached {
                    Some(v) => v.to_string(),
                    None => need_next(&mut i, name)?,
                };
                let n = parse_usize(name, &v)?;
                if n == 0 {
                    return Err("value 0 for -s is invalid".to_string());
                }
                o.max_chars = n;
            }
            "-I" | "--replace" => {
                let v = match attached {
                    Some(v) => v.to_string(),
                    None => need_next(&mut i, name)?,
                };
                set_replace(&mut o, v);
            }
            "-i" => {
                let v = attached
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "{}".to_string());
                set_replace(&mut o, v);
            }
            other => return Err(format!("unrecognized option `{other}'")),
        }
        i += 1;
    }
    Ok((o, cmd))
}

/// Tokenize xargs input bytes according to the options.
pub fn tokenize(input: &[u8], opts: &XargsOptions) -> Result<Vec<Token>, String> {
    if opts.null || opts.delimiter.is_some() {
        let delim = opts.delimiter.unwrap_or(0);
        let mut tokens = Vec::new();
        let mut start = 0usize;
        for (idx, &b) in input.iter().enumerate() {
            if b == delim {
                tokens.push(Token {
                    text: String::from_utf8_lossy(&input[start..idx]).into_owned(),
                    at_line_end: true,
                });
                start = idx + 1;
            }
        }
        if start < input.len() {
            tokens.push(Token {
                text: String::from_utf8_lossy(&input[start..]).into_owned(),
                at_line_end: true,
            });
        }
        return Ok(apply_eof(tokens, opts));
    }

    let mut tokens: Vec<Token> = Vec::new();
    let mut cur = String::new();
    let mut has_token = false;
    let mut quote: Option<u8> = None;
    let mut i = 0usize;
    let n = input.len();
    let is_blank = |b: u8| b == b' ' || b == b'\t' || b == b'\r';
    while i < n {
        let b = input[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
                i += 1;
            } else if q == b'"' && b == b'\\' {
                if i + 1 < n {
                    cur.push(input[i + 1] as char);
                    i += 2;
                } else {
                    return Err("backslash at EOF".to_string());
                }
            } else {
                push_byte(&mut cur, b, input, &mut i);
            }
            continue;
        }
        if b == b'\'' || b == b'"' {
            quote = Some(b);
            has_token = true;
            i += 1;
            continue;
        }
        if b == b'\\' {
            has_token = true;
            if i + 1 < n {
                cur.push(input[i + 1] as char);
                i += 2;
            } else {
                return Err("backslash at EOF".to_string());
            }
            continue;
        }
        if is_blank(b) || b == b'\n' {
            if has_token {
                // A token ends here. Look ahead past blanks to see if the
                // logical line ends at a newline.
                let mut j = i;
                while j < n && is_blank(input[j]) {
                    j += 1;
                }
                let at_line_end = if j < n && input[j] == b'\n' {
                    i = j + 1;
                    true
                } else {
                    false
                };
                tokens.push(Token {
                    text: std::mem::take(&mut cur),
                    at_line_end,
                });
                has_token = false;
                if !at_line_end {
                    i += 1;
                }
            } else {
                // Skip leading blanks / consecutive newlines.
                i += 1;
            }
            continue;
        }
        has_token = true;
        push_byte(&mut cur, b, input, &mut i);
    }
    if let Some(q) = quote {
        let ch = q as char;
        return Err(format!("unmatched {ch} quote; by default quotes are special to xargs unless you use the -0 option"));
    }
    if has_token {
        tokens.push(Token {
            text: cur,
            at_line_end: true,
        });
    }
    Ok(apply_eof(tokens, opts))
}

fn push_byte(cur: &mut String, b: u8, input: &[u8], i: &mut usize) {
    // Decode UTF-8 sequences properly; invalid bytes become replacement chars.
    if b < 0x80 {
        cur.push(b as char);
        *i += 1;
    } else {
        let len = if b >= 0xF0 {
            4
        } else if b >= 0xE0 {
            3
        } else if b >= 0xC0 {
            2
        } else {
            1
        };
        let end = (*i + len).min(input.len());
        cur.push_str(&String::from_utf8_lossy(&input[*i..end]));
        *i = end;
    }
}

fn apply_eof(mut tokens: Vec<Token>, opts: &XargsOptions) -> Vec<Token> {
    if let Some(eof) = &opts.eof_str {
        if let Some(pos) = tokens.iter().position(|t| &t.text == eof) {
            tokens.truncate(pos);
        }
    }
    tokens
}

fn arg_cost(s: &str) -> usize {
    s.len() + 1
}

/// Split tokens into command batches according to -I, -n, -L, -s and -x.
pub fn build_batches(
    tokens: &[Token],
    opts: &XargsOptions,
    base_args: &[String],
) -> Result<Vec<Vec<String>>, String> {
    let base_cost: usize = base_args.iter().map(|a| arg_cost(a)).sum();
    let mut batches: Vec<Vec<String>> = Vec::new();

    if let Some(rep) = &opts.replace_str {
        // One logical line per invocation; substitute rep in base_args.
        let mut lines: Vec<Vec<String>> = Vec::new();
        let mut cur: Vec<String> = Vec::new();
        for t in tokens {
            cur.push(t.text.clone());
            if t.at_line_end {
                lines.push(std::mem::take(&mut cur));
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
        if lines.is_empty() && !opts.no_run_if_empty {
            lines.push(Vec::new());
        }
        for line in lines {
            let replacement = line.join(" ");
            let args: Vec<String> = base_args
                .iter()
                .map(|a| a.replace(rep.as_str(), &replacement))
                .collect();
            let cost: usize = args.iter().map(|a| arg_cost(a)).sum();
            if cost > opts.max_chars {
                return Err(format!(
                    "command too long ({} > -s {})",
                    cost, opts.max_chars
                ));
            }
            batches.push(args);
        }
        return Ok(batches);
    }

    let max_args = opts.max_args;
    let max_lines = opts.max_lines;
    let mut cur: Vec<String> = Vec::new();
    let mut cur_cost = base_cost;
    let mut cur_lines = 0usize;

    let flush = |cur: &mut Vec<String>,
                 cur_cost: &mut usize,
                 cur_lines: &mut usize,
                 batches: &mut Vec<Vec<String>>| {
        if !cur.is_empty() {
            let mut args = base_args.to_vec();
            args.append(cur);
            batches.push(args);
        }
        *cur_cost = base_cost;
        *cur_lines = 0;
    };

    for t in tokens {
        let cost = arg_cost(&t.text);
        let would_exceed_args = max_args.is_some_and(|m| cur.len() >= m);
        let would_exceed_lines = max_lines.is_some_and(|m| cur_lines >= m);
        let would_exceed_chars = cur_cost + cost > opts.max_chars;
        if would_exceed_args || would_exceed_lines || would_exceed_chars {
            if opts.exit_if_size && would_exceed_chars && !would_exceed_args && !would_exceed_lines
            {
                return Err(format!(
                    "argument line too long: cannot fit `{}' within -s {}",
                    t.text, opts.max_chars
                ));
            }
            if cur.is_empty() && would_exceed_chars {
                return Err(format!(
                    "argument line too long: `{}' exceeds -s {}",
                    t.text, opts.max_chars
                ));
            }
            flush(&mut cur, &mut cur_cost, &mut cur_lines, &mut batches);
        }
        cur.push(t.text.clone());
        cur_cost += cost;
        if t.at_line_end {
            cur_lines += 1;
        }
    }
    flush(&mut cur, &mut cur_cost, &mut cur_lines, &mut batches);

    if batches.is_empty() && !opts.no_run_if_empty {
        batches.push(base_args.to_vec());
    }
    Ok(batches)
}

fn quote_for_trace(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:+@%,".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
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

fn confirm_interactive(args: &[String]) -> bool {
    let tty = File::open("/dev/tty").or_else(|_| File::open("CONIN$"));
    let mut tty = match tty {
        Ok(t) => t,
        Err(_) => return false,
    };
    let prompt = format!(
        "{} ?...",
        args.iter()
            .map(|a| quote_for_trace(a))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let _ = write!(io::stderr(), "{prompt}");
    let _ = io::stderr().flush();
    let mut b = [0u8; 1];
    match tty.read(&mut b) {
        Ok(1) => matches!(b[0], b'y' | b'Y'),
        _ => false,
    }
}

fn run_one(args: &[String], opts: &XargsOptions, slot: usize) -> i32 {
    if opts.verbose {
        let line = args
            .iter()
            .map(|a| quote_for_trace(a))
            .collect::<Vec<_>>()
            .join(" ");
        let _ = writeln!(io::stderr(), "{line}");
    }
    if opts.interactive && !confirm_interactive(args) {
        return 0;
    }
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]);
    if opts.open_tty {
        let tty = if cfg!(windows) { "CONIN$" } else { "/dev/tty" };
        match File::open(tty) {
            Ok(f) => {
                cmd.stdin(Stdio::from(f));
            }
            Err(e) => {
                let _ = writeln!(io::stderr(), "xargs: {tty}: {e}");
                return 1;
            }
        }
    } else {
        cmd.stdin(Stdio::null());
    }
    if let Some(var) = &opts.slot_var {
        cmd.env(var, slot.to_string());
    }
    match cmd.status() {
        Ok(st) => status_code(st, &args[0]),
        Err(e) => {
            let _ = writeln!(io::stderr(), "xargs: {}: {e}", args[0]);
            if e.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            }
        }
    }
}

fn status_code(st: ExitStatus, prog: &str) -> i32 {
    match st.code() {
        Some(c) => normalize_exit(c),
        None => {
            let _ = writeln!(io::stderr(), "xargs: {prog}: terminated by signal");
            125
        }
    }
}

fn execute_batches(batches: Vec<Vec<String>>, opts: &XargsOptions) -> i32 {
    // `-P 0` is stored as usize::MAX ("as many as possible"); one worker per
    // batch is the effective upper bound and keeps channel sizing finite.
    let max_procs = opts.max_procs.min(batches.len()).max(1);
    if max_procs <= 1 || batches.len() <= 1 {
        let mut agg = Agg { code: 0 };
        for b in &batches {
            let c = run_one(b, opts, 0);
            agg.merge(c);
            if c == 124 || c == 126 || c == 127 {
                break;
            }
        }
        return agg.code;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let (job_tx, job_rx) = mpsc::sync_channel::<Vec<String>>(max_procs.saturating_mul(2));
    let job_rx = Arc::new(std::sync::Mutex::new(job_rx));
    let (res_tx, res_rx) = mpsc::channel::<i32>();
    let opts_ref = opts.clone();
    let mut handles = Vec::new();
    for slot in 0..max_procs {
        let rx = Arc::clone(&job_rx);
        let tx = res_tx.clone();
        let stop_flag = Arc::clone(&stop);
        let o = opts_ref.clone();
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
            let c = run_one(&job, &o, slot);
            if c == 124 {
                stop_flag.store(true, Ordering::SeqCst);
            }
            let _ = tx.send(c);
        }));
    }
    drop(res_tx);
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
    for c in res_rx {
        agg.merge(c);
        done += 1;
        if c == 124 {
            stop.store(true, Ordering::SeqCst);
        }
    }
    let _ = sender.join();
    for h in handles {
        let _ = h.join();
    }
    let _ = (total, done);
    agg.code
}

/// Entry point for the `xargs` binary. Returns the process exit code.
pub fn run(args: Vec<String>) -> i32 {
    let (opts, cmd) = match parse_args(&args) {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(io::stderr(), "xargs: {e}");
            let _ = writeln!(io::stderr(), "Try 'xargs --help' for more information.");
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
    if opts.show_limits {
        println!("Your environment variables suggest an upper system limit of -s about {DEFAULT_MAX_CHARS}.");
        println!("The -s option is currently set to {}.", opts.max_chars);
        return 0;
    }
    let base_args: Vec<String> = if cmd.is_empty() {
        vec!["echo".to_string()]
    } else {
        cmd
    };
    let mut input = Vec::new();
    let read_res = match opts.input_file.as_deref() {
        Some("-") | None => io::stdin().lock().read_to_end(&mut input).map(|_| ()),
        Some(f) => File::open(f).and_then(|mut file| file.read_to_end(&mut input).map(|_| ())),
    };
    if let Err(e) = read_res {
        let _ = writeln!(io::stderr(), "xargs: failed to read input: {e}");
        return 1;
    }
    let tokens = match tokenize(&input, &opts) {
        Ok(t) => t,
        Err(e) => {
            let _ = writeln!(io::stderr(), "xargs: {e}");
            return 1;
        }
    };
    let batches = match build_batches(&tokens, &opts, &base_args) {
        Ok(b) => b,
        Err(e) => {
            let _ = writeln!(io::stderr(), "xargs: {e}");
            return 1;
        }
    };
    if batches.is_empty() {
        return 0;
    }
    execute_batches(batches, &opts)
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
        assert_eq!(parse_delim("-d", "\\72").unwrap(), b':');
        assert_eq!(parse_delim("-d", "\\x3a").unwrap(), b':');
        assert_eq!(parse_delim("-d", "\\n").unwrap(), b'\n');
        assert_eq!(parse_delim("-d", "\\0").unwrap(), 0);
        assert_eq!(parse_delim("-d", "\\101").unwrap(), b'A');
        assert!(parse_delim("-d", "ab").is_err());
        assert!(parse_delim("-d", "\\xZZ").is_err());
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
}
