//! End-to-end CLI tests for the `find` and `xargs` binaries.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

const FIND: &str = env!("CARGO_BIN_EXE_find");
const XARGS: &str = env!("CARGO_BIN_EXE_xargs");

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempTree {
    root: PathBuf,
}

impl TempTree {
    fn new(tag: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "rust-findutils-cli-{}-{}-{}",
            tag,
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        TempTree { root }
    }
    fn file(&self, rel: &str, content: &str) {
        let p = self.root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }
    fn dir(&self, rel: &str) {
        fs::create_dir_all(self.root.join(rel)).unwrap();
    }
    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }
    /// Absolute path with the platform separator, matching `find` output.
    fn s(&self, rel: &str) -> String {
        let mut out = self.root.to_string_lossy().into_owned();
        if !rel.is_empty() {
            for comp in rel.split('/') {
                out.push(std::path::MAIN_SEPARATOR);
                out.push_str(comp);
            }
        }
        out
    }
    fn root_s(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn out_lines(o: &Output) -> Vec<String> {
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .map(|s| s.trim_end_matches('\r').trim_matches('"').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

#[cfg(unix)]
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn run_find(args: &[&str]) -> Output {
    Command::new(FIND).args(args).output().unwrap()
}

fn run_xargs(args: &[String], stdin_data: &[u8]) -> Output {
    let mut child = Command::new(XARGS)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Diagnostics such as option errors make xargs exit without draining stdin;
    // ignore the resulting EPIPE and let the assertions inspect its output.
    if let Err(e) = child.stdin.as_mut().unwrap().write_all(stdin_data) {
        assert_eq!(
            e.kind(),
            std::io::ErrorKind::BrokenPipe,
            "failed writing stdin: {e}"
        );
    }
    child.wait_with_output().unwrap()
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn run_find_stdin(args: &[&str], stdin_data: &[u8]) -> Output {
    let mut child = Command::new(FIND)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Err(e) = child.stdin.as_mut().unwrap().write_all(stdin_data) {
        assert_eq!(
            e.kind(),
            std::io::ErrorKind::BrokenPipe,
            "failed writing stdin: {e}"
        );
    }
    child.wait_with_output().unwrap()
}

#[cfg(unix)]
fn run_find_raw(args: &[&std::ffi::OsStr]) -> Output {
    Command::new(FIND).args(args).output().unwrap()
}

#[cfg(unix)]
fn run_xargs_raw(args: &[&std::ffi::OsStr], stdin_data: &[u8]) -> Output {
    let mut child = Command::new(XARGS)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Err(e) = child.stdin.as_mut().unwrap().write_all(stdin_data) {
        assert_eq!(
            e.kind(),
            std::io::ErrorKind::BrokenPipe,
            "failed writing stdin: {e}"
        );
    }
    child.wait_with_output().unwrap()
}

/// A portable "echo" prefix: `echo` on Unix, `cmd /C echo` on Windows.
fn echo_cmd() -> Vec<String> {
    if cfg!(windows) {
        vec!["cmd".into(), "/C".into(), "echo".into()]
    } else {
        vec!["echo".into()]
    }
}

/// Bytes GNU xargs charges for COMMAND: every argument's length plus its NUL.
fn argv_cost(cmd: &[String]) -> usize {
    cmd.iter().map(|a| a.len() + 1).sum()
}

fn build_tree() -> TempTree {
    let t = TempTree::new("tree");
    t.file("a.txt", "hello");
    t.file("b.log", "");
    t.file("sub/c.txt", "hello world");
    t.file("sub/deep/d.txt", "x");
    t.file("sub/deep/e.log", "1234567890");
    t.dir("empty_dir");
    t
}

#[test]
fn find_walks_tree_default_print() {
    let t = build_tree();
    let o = run_find(&[&t.root_s()]);
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let got = sorted(out_lines(&o));
    let expected = sorted(vec![
        t.s(""),
        t.s("a.txt"),
        t.s("b.log"),
        t.s("sub"),
        t.s("sub/c.txt"),
        t.s("sub/deep"),
        t.s("sub/deep/d.txt"),
        t.s("sub/deep/e.log"),
        t.s("empty_dir"),
    ]);
    assert_eq!(got, expected);
}

#[test]
fn find_name_iname_type_and_operators() {
    let t = build_tree();
    let o = run_find(&[&t.root_s(), "-name", "*.txt"]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![t.s("a.txt"), t.s("sub/c.txt"), t.s("sub/deep/d.txt")])
    );

    let o = run_find(&[&t.root_s(), "-iname", "*.TXT", "-type", "f"]);
    assert_eq!(out_lines(&o).len(), 3);

    let o = run_find(&[&t.root_s(), "-type", "d"]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![t.s(""), t.s("sub"), t.s("sub/deep"), t.s("empty_dir")])
    );

    // Grouping + OR + NOT
    let o = run_find(&[
        &t.root_s(),
        "(",
        "-name",
        "*.txt",
        "-o",
        "-name",
        "*.log",
        ")",
        "-type",
        "f",
        "-not",
        "-name",
        "d.txt",
    ]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![
            t.s("a.txt"),
            t.s("b.log"),
            t.s("sub/c.txt"),
            t.s("sub/deep/e.log")
        ])
    );
}

#[test]
fn find_maxdepth_mindepth() {
    let t = build_tree();
    let o = run_find(&[&t.root_s(), "-maxdepth", "1"]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![
            t.s(""),
            t.s("a.txt"),
            t.s("b.log"),
            t.s("sub"),
            t.s("empty_dir")
        ])
    );
    let o = run_find(&[&t.root_s(), "-mindepth", "2", "-type", "f"]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![
            t.s("sub/c.txt"),
            t.s("sub/deep/d.txt"),
            t.s("sub/deep/e.log")
        ])
    );
}

#[test]
fn find_path_and_regex() {
    let t = build_tree();
    let o = run_find(&[&t.root_s(), "-path", "*sub*", "-type", "f"]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![
            t.s("sub/c.txt"),
            t.s("sub/deep/d.txt"),
            t.s("sub/deep/e.log")
        ])
    );

    let o = run_find(&[&t.root_s(), "-regex", ".*\\.log"]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![t.s("b.log"), t.s("sub/deep/e.log")])
    );

    // GNU find's default -regex syntax is Emacs: grouping/alternation need
    // backslashes, so bare parentheses are literals and match nothing here.
    let all_text = sorted(vec![
        t.s("a.txt"),
        t.s("b.log"),
        t.s("sub/c.txt"),
        t.s("sub/deep/d.txt"),
        t.s("sub/deep/e.log"),
    ]);
    let o = run_find(&[&t.root_s(), "-regex", ".*\\.\\(log\\|txt\\)"]);
    assert_eq!(sorted(out_lines(&o)), all_text);
    let o = run_find(&[&t.root_s(), "-regex", ".*\\.(log|txt)"]);
    assert!(out_lines(&o).is_empty());

    // -regextype switches to ERE-like extended syntax for subsequent tests.
    let o = run_find(&[
        &t.root_s(),
        "-regextype",
        "posix-extended",
        "-regex",
        ".*\\.(log|txt)",
    ]);
    assert_eq!(sorted(out_lines(&o)), all_text);
    let o = run_find(&[
        &t.root_s(),
        "-regextype",
        "egrep",
        "-regex",
        ".*[a-z]{1}\\.log",
    ]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![t.s("b.log"), t.s("sub/deep/e.log")])
    );
    let o = run_find(&[
        &t.root_s(),
        "-regextype",
        "posix-basic",
        "-regex",
        ".*[\\\\/]\\(a\\|b\\)\\.\\(txt\\|log\\)",
    ]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![t.s("a.txt"), t.s("b.log")])
    );
    // POSIX character classes work in every syntax family.
    let o = run_find(&[
        &t.root_s(),
        "-regextype",
        "awk",
        "-regex",
        ".*[\\\\/][[:alpha:]]\\.log",
    ]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![t.s("b.log"), t.s("sub/deep/e.log")])
    );

    let o = run_find(&[&t.root_s(), "-regextype", "bogus", "-regex", ".*"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("Unknown regular expression type 'bogus'"));
    let o = run_find(&[&t.root_s(), "-regextype", "posix-extended", "-regex", "("]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("failed to compile regular expression '('"));
}

#[test]
fn find_regex_backrefs_boundaries_and_collating() {
    let t = TempTree::new("regex");
    for name in [
        "aa.txt", "ab.txt", "foo", "foo-bar", "foo_bar", "foobar", "afoo",
    ] {
        t.file(name, "");
    }

    // Backreferences work in Emacs, Basic, and Extended syntaxes.
    let o = run_find(&[&t.root_s(), "-regex", ".*[\\\\/]\\(.\\)\\1\\.txt"]);
    assert_eq!(out_lines(&o), vec![t.s("aa.txt")]);
    let o = run_find(&[
        &t.root_s(),
        "-regextype",
        "posix-basic",
        "-regex",
        ".*[\\\\/]\\(.\\)\\1\\.txt",
    ]);
    assert_eq!(out_lines(&o), vec![t.s("aa.txt")]);
    let o = run_find(&[
        &t.root_s(),
        "-regextype",
        "posix-extended",
        "-regex",
        ".*[\\\\/](.)\\1\\.txt",
    ]);
    assert_eq!(out_lines(&o), vec![t.s("aa.txt")]);

    // Word boundaries, starts, and ends treat `_` as a word character.
    let o = run_find(&[&t.root_s(), "-regex", ".*[\\\\/]foo\\b.*"]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![t.s("foo"), t.s("foo-bar")])
    );
    let o = run_find(&[&t.root_s(), "-regex", ".*[\\\\/]\\<foo.*"]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![
            t.s("foo"),
            t.s("foo-bar"),
            t.s("foo_bar"),
            t.s("foobar")
        ])
    );
    let o = run_find(&[&t.root_s(), "-regex", ".*[\\\\/].*foo\\>.*"]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![t.s("afoo"), t.s("foo"), t.s("foo-bar")])
    );
    let o = run_find(&[&t.root_s(), "-regex", ".*[\\\\/]a\\Bfoo.*"]);
    assert_eq!(out_lines(&o), vec![t.s("afoo")]);

    // Single-character collating symbols, equivalence classes, and ranges.
    let o = run_find(&[&t.root_s(), "-regex", ".*[\\\\/][[.a.]]a\\.txt"]);
    assert_eq!(out_lines(&o), vec![t.s("aa.txt")]);
    let o = run_find(&[&t.root_s(), "-regex", ".*[\\\\/][[=a=]]a\\.txt"]);
    assert_eq!(out_lines(&o), vec![t.s("aa.txt")]);
    let o = run_find(&[&t.root_s(), "-regex", ".*[\\\\/][[.a.]-[.b.]].*\\.txt"]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![t.s("aa.txt"), t.s("ab.txt")])
    );
    // Extended syntax keeps the same POSIX class operators.
    let o = run_find(&[
        &t.root_s(),
        "-regextype",
        "posix-extended",
        "-regex",
        ".*[\\\\/][[=a=]][[=a=]]\\.txt",
    ]);
    assert_eq!(out_lines(&o), vec![t.s("aa.txt")]);

    // Malformed references/collating elements fail compilation like GNU.
    let o = run_find(&[&t.root_s(), "-regex", "\\1"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr)
        .contains("failed to compile regular expression '\\1': Invalid back reference"));
    let o = run_find(&[&t.root_s(), "-regex", ".*\\(a\\)\\|\\1.*"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("Invalid back reference"));
    let o = run_find(&[&t.root_s(), "-regex", "[[.ch.]]"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("Invalid collation character"));
    let o = run_find(&[&t.root_s(), "-regex", "[[=a=]-[=b=]]"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("Invalid range end"));
}

#[test]
fn find_size_and_empty() {
    let t = build_tree();
    let o = run_find(&[&t.root_s(), "-type", "f", "-size", "0c"]);
    assert_eq!(out_lines(&o), vec![t.s("b.log")]);

    let o = run_find(&[&t.root_s(), "-type", "f", "-size", "+5c"]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![t.s("sub/c.txt"), t.s("sub/deep/e.log")])
    );

    let o = run_find(&[&t.root_s(), "-type", "f", "-size", "-5c"]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![t.s("b.log"), t.s("sub/deep/d.txt")])
    );

    let o = run_find(&[&t.root_s(), "-empty"]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![t.s("b.log"), t.s("empty_dir")])
    );
}

#[test]
fn find_delete_files_and_tree() {
    let t = build_tree();
    let o = run_find(&[&t.root_s(), "-name", "*.log", "-delete"]);
    assert!(o.status.success());
    assert!(!t.path("b.log").exists());
    assert!(!t.path("sub/deep/e.log").exists());
    assert!(t.path("a.txt").exists());

    // A non-empty directory cannot be deleted with -delete (same as GNU find).
    let o = run_find(&[&t.root_s(), "-name", "deep", "-delete"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(t.path("sub/deep").exists());

    // -delete implies -depth, so a whole tree is removed bottom-up.
    let t2 = TempTree::new("delete");
    t2.file("nested/a/b/file.txt", "x");
    let o = run_find(&[&t2.root_s(), "-delete"]);
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(!t2.path("nested").exists());
}

#[test]
fn find_prune() {
    let t = build_tree();
    let o = run_find(&[
        &t.root_s(),
        "-name",
        "sub",
        "-prune",
        "-o",
        "-type",
        "f",
        "-print",
    ]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![t.s("a.txt"), t.s("b.log")])
    );
}

#[test]
fn find_printf_format() {
    let t = build_tree();
    let o = run_find(&[&t.root_s(), "-name", "a.txt", "-printf", "%f|%y|%s|%d\\n"]);
    assert_eq!(out_lines(&o), vec!["a.txt|f|5|1"]);
    let o = run_find(&[&t.root_s(), "-name", "c.txt", "-printf", "%P|%h\\n"]);
    let lines = out_lines(&o);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with("sub"), "got {lines:?}");
    assert!(lines[0].contains("c.txt|"), "got {lines:?}");
}

#[test]
fn find_exec_semicolon_and_plus() {
    let t = build_tree();
    let mut args: Vec<String> = vec![t.root_s(), "-name".into(), "*.log".into(), "-exec".into()];
    args.extend(echo_cmd());
    args.push("ITEM:{}".into());
    args.push(";".into());
    let arg_refs: Vec<&str> = args.iter().map(|x| x.as_str()).collect();
    let o = run_find(&arg_refs);
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("b.log"), "stdout={text}");
    assert!(text.contains("e.log"), "stdout={text}");

    // `-exec ... {} +` batches matches into a single invocation.
    let mut args: Vec<String> = vec![t.root_s(), "-name".into(), "*.log".into(), "-exec".into()];
    args.extend(echo_cmd());
    args.push("{}".into());
    args.push("+".into());
    let arg_refs: Vec<&str> = args.iter().map(|x| x.as_str()).collect();
    let o = run_find(&arg_refs);
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("b.log"), "stdout={text}");
    assert!(text.contains("e.log"), "stdout={text}");
}

#[test]
fn find_print0_pipes_into_xargs_null() {
    let t = build_tree();
    let find_out = run_find(&[&t.root_s(), "-type", "f", "-name", "*.txt", "-print0"]);
    assert!(find_out.status.success());
    assert_eq!(find_out.stdout.iter().filter(|&&b| b == 0).count(), 3);

    let mut args = s(&["-0", "-I", "{}"]);
    args.extend(echo_cmd());
    args.push("GOT:{}".into());
    let o = run_xargs(&args, &find_out.stdout);
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let text = String::from_utf8_lossy(&o.stdout);
    for f in ["a.txt", "c.txt", "d.txt"] {
        assert!(text.contains(f), "missing {f} in {text}");
    }
}

#[test]
fn find_newer_and_mtime_and_quit() {
    let t = build_tree();
    std::thread::sleep(std::time::Duration::from_millis(30));
    let marker = t.path("marker");
    fs::write(&marker, "m").unwrap();
    // Nothing is strictly newer than the just-written marker.
    let o = run_find(&[&t.root_s(), "-newer", &marker.to_string_lossy()]);
    assert!(out_lines(&o).is_empty(), "got {:?}", out_lines(&o));

    std::thread::sleep(std::time::Duration::from_millis(30));
    t.file("later.txt", "later");
    let o = run_find(&[&t.root_s(), "-newer", &marker.to_string_lossy()]);
    // The root directory's mtime changes when later.txt is created inside it.
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![t.s(""), t.s("later.txt")])
    );

    let o = run_find(&[&t.root_s(), "-name", "a.txt", "-mtime", "0"]);
    assert_eq!(out_lines(&o), vec![t.s("a.txt")]);
    let o = run_find(&[&t.root_s(), "-name", "a.txt", "-mtime", "+1"]);
    assert!(out_lines(&o).is_empty());

    let o = run_find(&[&t.root_s(), "-name", "a.txt", "-print", "-quit"]);
    assert_eq!(out_lines(&o), vec![t.s("a.txt")]);
}

#[test]
fn find_files0_from_and_fprint() {
    let t = build_tree();
    let list = t.path("roots.list");
    let content = format!("{}{}", t.s("a.txt"), '\0');
    fs::write(&list, content).unwrap();
    let o = run_find(&["-files0-from", &list.to_string_lossy(), "-print"]);
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec![t.s("a.txt")]);

    let outfile = t.path("out.txt");
    let o = run_find(&[
        &t.root_s(),
        "-name",
        "*.log",
        "-fprint",
        &outfile.to_string_lossy(),
    ]);
    assert!(o.status.success());
    assert!(out_lines(&o).is_empty());
    let written = sorted(
        fs::read_to_string(&outfile)
            .unwrap()
            .lines()
            .map(|x| x.to_string())
            .collect(),
    );
    assert_eq!(written, sorted(vec![t.s("b.log"), t.s("sub/deep/e.log")]));

    // -fls writes the same ls-style listing to a file instead of stdout.
    let lsfile = t.path("out.fls");
    let o = run_find(&[
        &t.root_s(),
        "-name",
        "*.log",
        "-fls",
        &lsfile.to_string_lossy(),
    ]);
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(out_lines(&o).is_empty());
    let listing = fs::read_to_string(&lsfile).unwrap();
    assert_eq!(listing.lines().count(), 2, "listing={listing}");
    assert!(listing.contains("b.log"), "listing={listing}");
    assert!(listing.contains("e.log"), "listing={listing}");
}

#[test]
fn find_errors_and_exit_codes() {
    let o = run_find(&["/definitely/not/here/xyz"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("find:"));

    let o = run_find(&[".", "-bogus-predicate"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("unknown predicate"));
}

#[cfg(unix)]
#[test]
fn find_unix_symlinks_and_perms() {
    use std::os::unix::fs::symlink;
    let t = build_tree();
    symlink(t.path("a.txt"), t.path("link_to_a")).unwrap();
    symlink("nonexistent-target", t.path("broken_link")).unwrap();

    let o = run_find(&[&t.root_s(), "-type", "l"]);
    assert_eq!(
        sorted(out_lines(&o)),
        sorted(vec![t.s("link_to_a"), t.s("broken_link")])
    );

    let o = run_find(&[&t.root_s(), "-lname", "*a.txt"]);
    assert_eq!(out_lines(&o), vec![t.s("link_to_a")]);

    let o = run_find(&[&t.root_s(), "-name", "link_to_a", "-xtype", "f"]);
    assert_eq!(out_lines(&o), vec![t.s("link_to_a")]);

    let o = run_find(&["-L", &t.root_s(), "-name", "link_to_a", "-type", "l"]);
    assert!(out_lines(&o).is_empty());
    let o = run_find(&["-L", &t.root_s(), "-name", "link_to_a", "-type", "f"]);
    assert_eq!(out_lines(&o), vec![t.s("link_to_a")]);

    let o = run_find(&[&t.root_s(), "-name", "a.txt", "-perm", "-444"]);
    assert_eq!(out_lines(&o), vec![t.s("a.txt")]);
    let o = run_find(&[&t.root_s(), "-name", "a.txt", "-perm", "777"]);
    assert!(out_lines(&o).is_empty());
}

#[test]
fn xargs_max_args_batching() {
    let mut args = s(&["-n", "2"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a b c d e\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["a b", "c d", "e"]);
}

#[test]
fn xargs_max_lines_batching() {
    let mut args = s(&["-L", "1"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a b\nc d\ne\n");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["a b", "c d", "e"]);

    let mut args = s(&["-L", "2"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a\nb\nc\nd\ne\n");
    assert_eq!(out_lines(&o), vec!["a b", "c d", "e"]);
}

#[test]
fn xargs_optional_long_args_and_abbreviations() {
    // Bare --replace defaults to {} and must not eat the command argument.
    let mut args = s(&["--replace"]);
    args.extend(echo_cmd());
    args.push("pre-{}-post".into());
    let o = run_xargs(&args, b"one\ntwo words\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["pre-one-post", "pre-two words-post"]);

    // --replace=R sets the replacement string.
    let mut args = s(&["--replace=R"]);
    args.extend(echo_cmd());
    args.push("pre-R-post".into());
    let o = run_xargs(&args, b"one\ntwo words\n");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["pre-one-post", "pre-two words-post"]);

    // Bare --eof leaves the next argument as COMMAND and disables the EOF token.
    let mut args = s(&["--eof"]);
    args.extend(echo_cmd());
    args.push("MARK".into());
    let o = run_xargs(&args, b"a\nSTOP\nb\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["MARK a STOP b"]);

    // --eof=STOP keeps the optional value and stops at the sentinel.
    let mut args = s(&["--eof=STOP"]);
    args.extend(echo_cmd());
    args.push("MARK".into());
    let o = run_xargs(&args, b"a\nSTOP\nb\n");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["MARK a"]);

    // A trailing -l in a short cluster defaults to one line and leaves the
    // following argument as COMMAND.
    let mut args = s(&["-rl"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a b\nc d\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["a b", "c d"]);

    // Unambiguous GNU long-option abbreviations.
    let mut args = s(&["--max-a=2"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a b c\n");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["a b", "c"]);

    let mut args = s(&["--repl"]);
    args.extend(echo_cmd());
    args.push("pre-{}-post".into());
    let o = run_xargs(&args, b"one\n");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["pre-one-post"]);

    // --max-lines takes an optional argument like -l: bare means one line.
    let mut args = s(&["--max-lines"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a b\nc d\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["a b", "c d"]);

    let mut args = s(&["--max-lines=2"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a\nb\nc\nd\ne\n");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["a b", "c d", "e"]);

    // Ambiguous abbreviations are rejected with exit status 1.
    let mut args = s(&["--max=2"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a b\n");
    assert_eq!(o.status.code(), Some(1));
}

#[cfg(unix)]
#[test]
fn xargs_replace_skips_command_and_matches_empty_pattern() {
    use std::os::unix::fs::PermissionsExt;
    let t = TempTree::new("xargs-replace-cmd");
    let script = t.path("echR");
    fs::write(&script, b"#!/bin/sh\nprintf 'CMD-RAN\\n'\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    // -I replaces in INITIAL-ARGS only; a matching pattern in COMMAND is
    // left untouched (GNU tries to run the literal command name).
    let args = s(&["-I", "R", &script.to_string_lossy(), "argR"]);
    let o = run_xargs(&args, b"X\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["CMD-RAN"]);

    // Empty replacement with INITIAL-ARGS fails like GNU.
    let o = run_xargs(&s(&["-I", "", "echo", "hi"]), b"X\n");
    assert_eq!(o.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("command too long"),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    // Empty replacement without INITIAL-ARGS runs the bare command once per
    // input line, producing one blank echo line each.
    let o = run_xargs(&s(&["--replace=", "echo"]), b"a\nb\n");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(o.stdout, b"\n\n");
    let o = run_xargs(&s(&["--replace=", "echo", "hi"]), b"");
    assert_eq!(o.status.code(), Some(0));
    assert!(o.stdout.is_empty());
}

#[test]
fn xargs_replace_mode() {
    let mut args = s(&["-I", "{}"]);
    args.extend(echo_cmd());
    args.push("pre-{}-post".into());
    let o = run_xargs(&args, b"one\ntwo words\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["pre-one-post", "pre-two words-post"]);

    let mut args = s(&["-i"]);
    args.extend(echo_cmd());
    args.push("[{}]".into());
    let o = run_xargs(&args, b"x\ny\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["[x]", "[y]"]);
}

#[test]
fn xargs_null_and_delimiter() {
    let mut args = s(&["-0", "-n", "1"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a b\0c\0");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["a b", "c"]);

    let mut args = s(&["-d", ":", "-n", "1"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"x:y:z");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["x", "y", "z"]);
}

#[test]
fn xargs_quotes_and_eof_and_no_run_if_empty() {
    let mut args = s(&["-n", "1"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"'a b' \"c d\" e\\ f\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["a b", "c d", "e f"]);

    let args = s(&["echo"]);
    let o = run_xargs(&args, b"'unterminated\n");
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("unmatched"));

    let mut args = s(&["-E", "STOP", "-n", "1"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a\nb\nSTOP\nc\n");
    assert_eq!(out_lines(&o), vec!["a", "b"]);

    let args = echo_cmd();
    let o = run_xargs(&args, b"");
    assert!(o.status.success());
    let mut args = s(&["-r"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"");
    assert!(o.status.success());
    assert!(out_lines(&o).is_empty());
    let mut args = s(&["-r"]);
    args.extend(echo_cmd());
    args.push("never".into());
    let o = run_xargs(&args, b"");
    assert!(out_lines(&o).is_empty());
}

#[test]
fn xargs_verbose_and_arg_file() {
    let t = TempTree::new("xargs");
    let f = t.path("input.txt");
    fs::write(&f, "p q\nr\n").unwrap();
    let mut args = s(&["-t", "-a", &f.to_string_lossy()]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["p q r"]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("echo p q r"), "stderr={err}");
}

#[test]
fn xargs_parallel_runs_all_batches() {
    let input: String = (0..20).map(|i| format!("{i}\n")).collect();
    let mut args = s(&["-P", "4", "-n", "2"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, input.as_bytes());
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    // Parallel child processes may interleave partial line writes on some
    // platforms (e.g. macOS /bin/echo), so compare the multiset of arguments
    // that reached the children rather than line boundaries.
    let text = String::from_utf8_lossy(&o.stdout);
    let mut got: Vec<String> = text
        .split_whitespace()
        .map(|w| w.trim_matches('"').to_string())
        .collect();
    got.sort();
    let mut expected: Vec<String> = (0..20).map(|i| i.to_string()).collect();
    expected.sort();
    assert_eq!(got, expected);
}

#[test]
fn xargs_exit_codes() {
    let args = s(&["definitely-not-a-real-command-xyz"]);
    let o = run_xargs(&args, b"a\n");
    assert_eq!(o.status.code(), Some(127));

    if cfg!(windows) {
        let o = run_xargs(&s(&["cmd", "/C", "exit 1"]), b"a\n");
        assert_eq!(o.status.code(), Some(123));
        let o = run_xargs(&s(&["cmd", "/C", "exit 255"]), b"a\n");
        assert_eq!(o.status.code(), Some(124));
    } else {
        let o = run_xargs(&s(&["false"]), b"a\n");
        assert_eq!(o.status.code(), Some(123));
        let o = run_xargs(&s(&["sh", "-c", "exit 255"]), b"a\n");
        assert_eq!(o.status.code(), Some(124));
    }
}

#[test]
fn xargs_size_limit() {
    let cmd = echo_cmd();
    let base = argv_cost(&cmd);
    let lim = |extra: usize| (base + extra).to_string();

    // -x only takes effect together with -n or -L; alone it is a plain flush.
    let mut args = s(&["-x", "-s", &lim(8)]);
    args.extend(cmd.clone());
    let o = run_xargs(&args, b"aaaa bbbb cc\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["aaaa", "bbbb cc"]);

    // -x with -n makes the same oversized item fatal.
    let mut args = s(&["-x", "-n", "10", "-s", &lim(8)]);
    args.extend(cmd.clone());
    let o = run_xargs(&args, b"aaaa bbbb cc\n");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: argument list too long\n"
    );

    // -L implies exit-if-size.
    let mut args = s(&["-L", "10", "-s", &lim(8)]);
    args.extend(cmd.clone());
    let o = run_xargs(&args, b"aaaa bbbb cc\n");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: argument list too long\n"
    );

    // Not even the command name fits into -s.
    let mut args = s(&["-s", &(base - 1).to_string()]);
    args.extend(cmd.clone());
    let o = run_xargs(&args, b"a\n");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: cannot fit single argument within argument list size limit\n"
    );
}

#[test]
fn xargs_argument_line_too_long() {
    let cmd = echo_cmd();
    let base = argv_cost(&cmd);
    let lim = (base + 7).to_string();
    // "ok" is buffered; the 8-byte item exceeds the 6-byte read budget.
    // Plain mode flushes the pending batch before reporting the error...
    let mut args = s(&["-s", &lim]);
    args.extend(cmd.clone());
    let o = run_xargs(&args, b"ok aaaaaaaa zz\n");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(out_lines(&o), vec!["ok"]);
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: argument line too long\n"
    );

    // ...while -x -n (exit-if-size) drops the pending batch.
    let mut args = s(&["-x", "-n", "2", "-s", &lim]);
    args.extend(cmd.clone());
    let o = run_xargs(&args, b"ok aaaaaaaa zz\n");
    assert_eq!(o.status.code(), Some(1));
    assert!(out_lines(&o).is_empty());
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: argument line too long\n"
    );
}

#[test]
fn xargs_replace_mode_size_and_arg_semantics() {
    // -I{} followed by -n1: GNU silently keeps replace mode.
    let mut args = s(&["-I{}", "-n", "1"]);
    args.extend(echo_cmd());
    args.push("pre-{}".into());
    let o = run_xargs(&args, b"a b\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["pre-a b"]);
    assert!(o.stderr.is_empty());

    // -i -n1 behaves the same way.
    let mut args = s(&["-i", "-n", "1"]);
    args.extend(echo_cmd());
    args.push("[{}]".into());
    let o = run_xargs(&args, b"x\n");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["[x]"]);

    // Replace mode reads whole lines up to -s-1 bytes.
    let o = run_xargs(&s(&["-I{}", "-s", "5", "echo"]), b"XXXXXX\n");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: argument line too long\n"
    );

    // The command name alone no longer fits into -s.
    let o = run_xargs(&s(&["-I{}", "-s", "4", "echo", "{}"]), b"X\n");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: cannot fit single argument within argument list size limit\n"
    );

    // The substituted argument pushes the built command line over -s.
    let o = run_xargs(&s(&["-I{}", "-s", "8", "echo", "{}"]), b"XXXX\n");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: argument list too long\n"
    );

    // Empty pattern with an initial argument: nothing fits into the command.
    let o = run_xargs(&s(&["-I", "", "-s", "12", "echo", "hi"]), b"X\n");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: command too long\n"
    );
}

#[test]
fn xargs_numeric_option_diagnostics() {
    let cases: &[(&[&str], &str)] = &[
        (
            &["-n", "x", "echo"],
            "xargs: invalid number \"x\" for -n option\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["-n", "0", "echo"],
            "xargs: value 0 for -n option should be >= 1\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["-n", "-3", "echo"],
            "xargs: value -3 for -n option should be >= 1\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["-L", "0", "echo"],
            "xargs: value 0 for -L option should be >= 1\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["-l0", "echo"],
            "xargs: value 0 for -l option should be >= 1\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["--max-lines=0", "echo"],
            "xargs: value 0 for -l option should be >= 1\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["--max-lines=x", "echo"],
            "xargs: invalid number \"x\" for -l option\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["-s", "x", "echo"],
            "xargs: invalid number \"x\" for -s option\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["-P", "2147483648", "echo"],
            "xargs: value 2147483648 for -P option should be <= 2147483647\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["-P", "x", "echo"],
            "xargs: invalid number \"x\" for -P option\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["-P", "-1", "echo"],
            "xargs: value -1 for -P option should be >= 0\nTry 'xargs --help' for more information.\n",
        ),
    ];
    for (argv, want) in cases {
        let o = run_xargs(&s(argv), b"a\n");
        assert_eq!(o.status.code(), Some(1), "argv={argv:?}");
        assert!(o.stdout.is_empty(), "argv={argv:?}");
        assert_eq!(
            String::from_utf8_lossy(&o.stderr).as_ref(),
            *want,
            "argv={argv:?}"
        );
    }

    // -s values below 1 are clamped with a warning instead of a usage error.
    let o = run_xargs(&s(&["-s", "0", "echo"]), b"a\n");
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.starts_with("xargs: value 0 for -s option should be >= 1\n"),
        "stderr={err}"
    );
    assert!(!err.contains("Try 'xargs --help'"), "stderr={err}");
    assert!(err.contains("cannot fit single argument"), "stderr={err}");

    // Leading whitespace and an explicit + sign are accepted.
    for n in ["+2", " 2"] {
        let mut args = s(&["-n", n]);
        args.extend(echo_cmd());
        let o = run_xargs(&args, b"a b c\n");
        assert!(o.status.success(), "n={n:?}");
        assert_eq!(out_lines(&o), vec!["a b", "c"], "n={n:?}");
    }
}

#[test]
fn xargs_option_diagnostics() {
    let cases: &[(&[&str], &str)] = &[
        (
            &["--zzz", "echo"],
            "xargs: unrecognized option '--zzz'\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["--max=2", "echo"],
            "xargs: option '--max=2' is ambiguous; possibilities: '--max-lines' '--max-args' '--max-chars' '--max-procs'\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["--e", "echo"],
            "xargs: option '--e' is ambiguous; possibilities: '--eof' '--exit'\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["--ver", "echo"],
            "xargs: option '--ver' is ambiguous; possibilities: '--verbose' '--version'\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["--verbose=1", "echo"],
            "xargs: option '--verbose' doesn't allow an argument\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["--max-args"],
            "xargs: option '--max-args' requires an argument\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["-n"],
            "xargs: option requires an argument -- 'n'\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["-Z", "echo"],
            "xargs: invalid option -- 'Z'\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["-zz", "--help"],
            "xargs: invalid option -- 'z'\nTry 'xargs --help' for more information.\n",
        ),
        (
            &["-n", "x", "--version"],
            "xargs: invalid number \"x\" for -n option\nTry 'xargs --help' for more information.\n",
        ),
    ];
    for (argv, want) in cases {
        let o = run_xargs(&s(argv), b"a\n");
        assert_eq!(o.status.code(), Some(1), "argv={argv:?}");
        assert!(o.stdout.is_empty(), "argv={argv:?}");
        assert_eq!(
            String::from_utf8_lossy(&o.stderr).as_ref(),
            *want,
            "argv={argv:?}"
        );
    }
}

#[test]
fn xargs_mutually_exclusive_warnings() {
    // -I then -n: -n wins, the replacement pattern is dropped and stays literal.
    let mut args = s(&["-I{}", "-n", "2"]);
    args.extend(echo_cmd());
    args.push("{}".into());
    let o = run_xargs(&args, b"a b\n");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["{} a b"]);
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: warning: options --replace and --max-args/-n are mutually exclusive, ignoring previous --replace value\n"
    );

    // -n then -I.
    let mut args = s(&["-n", "2", "-I{}"]);
    args.extend(echo_cmd());
    args.push("{}".into());
    let o = run_xargs(&args, b"a b\n");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["a b"]);
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: warning: options --max-args and --replace/-I/-i are mutually exclusive, ignoring previous --max-args value\n"
    );

    // -L then -n.
    let mut args = s(&["-L", "1", "-n", "2"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a b\n");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["a b"]);
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: warning: options --max-lines and --max-args/-n are mutually exclusive, ignoring previous --max-lines value\n"
    );

    // -n then -L.
    let mut args = s(&["-n", "2", "-L", "3"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a b\n");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["a b"]);
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: warning: options --max-args and -L are mutually exclusive, ignoring previous --max-args value\n"
    );

    // --max-lines=2 then -I.
    let mut args = s(&["--max-lines=2", "-I{}"]);
    args.extend(echo_cmd());
    args.push("{}".into());
    let o = run_xargs(&args, b"a b\n");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["a b"]);
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: warning: options --max-lines and --replace/-I/-i are mutually exclusive, ignoring previous --max-lines value\n"
    );
}

#[test]
fn xargs_slot_var_and_input_errors() {
    // '=' in --process-slot-var is rejected.
    let o = run_xargs(&s(&["--process-slot-var=A=B", "echo"]), b"a\n");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: option --process-slot-var may not be set to a value which includes `='\n"
    );

    // Empty slot variable name fails while unsetting variables.
    let o = run_xargs(&s(&["--process-slot-var=", "echo"]), b"a\n");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: failed to unset environment variable : Invalid argument\n"
    );

    // -E is ignored (with GNU's two trailing newlines) under -0/-d.
    let mut args = s(&["-0", "-E", "STOP"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a\0b\0");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["a b"]);
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).as_ref(),
        "xargs: warning: the -E option has no effect if -0 or -d is used.\n\n"
    );

    // -a with a missing file reports GNU's wording without the Rust suffix.
    let o = run_xargs(&s(&["-a", "/no/such/rf-input-file", "echo"]), b"");
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.starts_with("xargs: Cannot open input file '/no/such/rf-input-file': "),
        "stderr={err}"
    );
    assert!(!err.contains("os error"), "stderr={err}");
    if cfg!(unix) {
        assert_eq!(
            err.as_ref(),
            "xargs: Cannot open input file '/no/such/rf-input-file': No such file or directory\n"
        );
    }

    // A missing command is reported once in GNU's strerror wording.
    let o = run_xargs(&s(&["no-such-command-xyz"]), b"a\n");
    assert_eq!(o.status.code(), Some(127));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.starts_with("xargs: no-such-command-xyz: "),
        "stderr={err}"
    );
    assert!(!err.contains("os error"), "stderr={err}");
    if cfg!(unix) {
        assert_eq!(
            err.as_ref(),
            "xargs: no-such-command-xyz: No such file or directory\n"
        );
    }
}

#[test]
fn xargs_delimiter_escapes() {
    for (delim, input) in [
        ("\\t", &b"a\tb"[..]),
        ("\\n", &b"a\nb"[..]),
        ("\\x3a", &b"a:b"[..]),
        ("\\72", &b"a:b"[..]),
        ("\\x000a", &b"a\nb"[..]),
        ("\\\\", &b"a\\b"[..]),
    ] {
        let mut args = s(&["-d", delim, "-n", "1"]);
        args.extend(echo_cmd());
        let o = run_xargs(&args, input);
        assert!(
            o.status.success(),
            "delim={delim} stderr={}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(out_lines(&o), vec!["a", "b"], "delim={delim}");
    }

    // A bare \x is NUL, so it splits a NUL-separated input.
    let mut args = s(&["-d", "\\x", "-n", "1"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a\0b");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["a", "b"]);

    // Invalid delimiters are fatal and use GNU's wording.
    for (delim, want) in [
        (
            "",
            "xargs: Invalid input delimiter specification : the delimiter must be either a single character or an escape sequence starting with \\.\n",
        ),
        (
            "ab",
            "xargs: Invalid input delimiter specification ab: the delimiter must be either a single character or an escape sequence starting with \\.\n",
        ),
        (
            "\\q",
            "xargs: Invalid escape sequence \\q in input delimiter specification.\n",
        ),
        (
            "\\x100",
            "xargs: Invalid escape sequence \\x100 in input delimiter specification; character values must not exceed ff.\n",
        ),
        (
            "\\777",
            "xargs: Invalid escape sequence \\777 in input delimiter specification; character values must not exceed 377.\n",
        ),
        (
            "\\xZZ",
            "xargs: Invalid escape sequence \\xZZ in input delimiter specification; trailing characters ZZ not recognised.\n",
        ),
        (
            "\\0x",
            "xargs: Invalid escape sequence \\0x in input delimiter specification; trailing characters x not recognised.\n",
        ),
    ] {
        let o = run_xargs(&s(&["-d", delim, "-n", "1"]), b"a:b");
        assert_eq!(o.status.code(), Some(1), "delim={delim}");
        assert_eq!(
            String::from_utf8_lossy(&o.stderr).as_ref(),
            want,
            "delim={delim}"
        );
    }
}

#[test]
fn xargs_show_limits_writes_stderr_and_still_runs() {
    let mut args = s(&["--show-limits"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["a"]);
    let err = String::from_utf8_lossy(&o.stderr);
    for needle in [
        "Your environment variables take up",
        "bytes\nPOSIX upper limit on argument length (this system):",
        "POSIX smallest allowable upper limit on argument length (all systems): 4096",
        "Maximum length of command we could actually use:",
        "Size of command buffer we are actually using:",
        "Maximum parallelism (--max-procs must be no greater): 2147483647",
    ] {
        assert!(err.contains(needle), "missing {needle:?} in stderr={err}");
    }
    let buf_line = err
        .lines()
        .find(|l| l.starts_with("Size of command buffer we are actually using: "))
        .unwrap();
    let buf: usize = buf_line.rsplit(' ').next().unwrap().parse().unwrap();
    assert!(buf >= 4096, "buffer={buf}");
    assert!(o.stdout.starts_with(b"a"));
}

#[test]
fn xargs_oversized_s_limit_clamps_with_warning() {
    let mut args = s(&["-s", "999999999"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["a"]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("xargs: value 999999999 for -s option should be <= "),
        "stderr={err}"
    );
}

#[test]
fn xargs_trace_quotes_like_gnulib_shell_escape() {
    let mut args = s(&["-0", "-t", "-n", "1"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a b\0a'b\0plain\0");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let err = String::from_utf8_lossy(&o.stderr);
    let lines: Vec<&str> = err.lines().collect();
    assert_eq!(lines.len(), 3, "stderr={err}");
    assert!(lines[0].ends_with(" 'a b'"), "stderr={err}");
    assert!(lines[1].ends_with(" \"a'b\""), "stderr={err}");
    assert!(lines[2].ends_with(" plain"), "stderr={err}");
}

#[cfg(unix)]
#[test]
fn xargs_preserves_non_utf8_input_bytes() {
    // Default tokenization passes raw bytes through to the child argv.
    let o = run_xargs(&s(&["printf", "<%s>"]), b"a\xffb\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(o.stdout, b"<a\xffb>");

    // -0 and -d tokenize raw bytes without replacement-character loss.
    let o = run_xargs(&s(&["-0", "printf", "<%s>"]), b"x\xffy\0");
    assert!(o.status.success());
    assert_eq!(o.stdout, b"<x\xffy>");
    let o = run_xargs(&s(&["-d", ":", "printf", "<%s>"]), b"m\xffn:\xfe:");
    assert!(o.status.success());
    assert_eq!(o.stdout, b"<m\xffn><\xfe>");

    // -I substitutes the exact line bytes into the initial arguments.
    let o = run_xargs(&s(&["-I", "{}", "printf", "<%s>", "pre-{}"]), b"p\xffq\n");
    assert!(o.status.success());
    assert_eq!(o.stdout, b"<pre-p\xffq>");

    // -t quotes invalid UTF-8 bytes like GNU in the C locale.
    let o = run_xargs(&s(&["-0", "-t", "printf", "<%s>"]), b"a\xffb\0");
    assert!(o.status.success());
    assert_eq!(o.stdout, b"<a\xffb>");
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("'a'$'\\377''b'"),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
}

// On Linux, argv and filenames are raw bytes: xargs must preserve non-UTF-8
// bytes in its own options and command line as well as in stdin items.
#[cfg(target_os = "linux")]
#[test]
fn xargs_preserves_non_utf8_cli_argv() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let raw = |b: &[u8]| OsString::from_vec(b.to_vec());
    let t = TempTree::new("xargs-cli-raw");
    fs::write(t.root.join(raw(b"in_\xff.txt")), b"arg\xfe\n").unwrap();

    // Raw -a FILE path, raw INITIAL-ARGS, stdout passed through verbatim.
    let o = Command::new(XARGS)
        .arg("-a")
        .arg(t.root.join(raw(b"in_\xff.txt")))
        .arg("printf")
        .arg("<%s>")
        .arg(raw(b"init\xff"))
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(o.stdout, b"<init\xff><arg\xfe>");

    // Raw COMMAND path: a tiny shell script avoids multi-call binaries
    // (e.g. busybox on CI images) that choose their applet from argv[0].
    use std::os::unix::fs::PermissionsExt;
    let raw_cmd = t.root.join(raw(b"cmd_\xff"));
    fs::write(&raw_cmd, b"#!/bin/sh\nprintf '%s' \"$1\"\n").unwrap();
    fs::set_permissions(&raw_cmd, fs::Permissions::from_mode(0o755)).unwrap();
    let mut child = Command::new(XARGS)
        .arg(&raw_cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(b"z\xfe\n").unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(o.stdout, b"z\xfe");

    // Raw -I replacement pattern and raw -E logical EOF sentinel.
    let mut child = Command::new(XARGS)
        .args(["-I"])
        .arg(raw(b"R\xff"))
        .arg("printf")
        .arg("[%s]")
        .arg(raw(b"pre-R\xff-suf"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"val\xfe\n")
        .unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success());
    assert_eq!(o.stdout, b"[pre-val\xfe-suf]");

    let mut child = Command::new(XARGS)
        .args(["-E"])
        .arg(raw(b"STOP\xff"))
        .arg("printf")
        .arg("<%s>")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"a\nSTOP\xff\nb\n")
        .unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success());
    assert_eq!(o.stdout, b"<a>");

    // -t trace quotes invalid bytes from CLI argv, not just stdin items.
    let o = Command::new(XARGS)
        .arg("-t")
        .arg("printf")
        .arg("<%s>")
        .arg(raw(b"init\xff"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(o.status.success());
    assert_eq!(o.stdout, b"<init\xff>");
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("'init'$'\\377'"),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );

    // Raw --process-slot-var NAME reaches the child environment intact.
    let o = Command::new(XARGS)
        .arg("--process-slot-var")
        .arg(raw(b"SLOT_\xff"))
        .arg("env")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(
        o.stdout
            .windows(b"SLOT_\xff=0".len())
            .any(|w| w == b"SLOT_\xff=0"),
        "stdout={}",
        String::from_utf8_lossy(&o.stdout)
    );
}

#[test]
fn xargs_help_and_version() {
    let o = run_xargs(&s(&["--help"]), b"");
    assert!(o.status.success());
    assert!(String::from_utf8_lossy(&o.stdout).contains("Usage: xargs"));
    let o = run_xargs(&s(&["--version"]), b"");
    assert!(o.status.success());
    assert!(String::from_utf8_lossy(&o.stdout).contains("rust-findutils"));
}

#[test]
fn pipeline_find_into_xargs_sequential() {
    let t = build_tree();
    let find_out = run_find(&[&t.root_s(), "-type", "f", "-name", "*.txt"]);
    let mut args = s(&["-I", "{}"]);
    args.extend(echo_cmd());
    args.push("F:{}".into());
    let o = run_xargs(&args, &find_out.stdout);
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(
        text.contains("a.txt") && text.contains("c.txt") && text.contains("d.txt"),
        "{text}"
    );
}

#[cfg(unix)]
#[test]
fn find_execdir_unix() {
    let t = TempTree::new("execdir");
    t.file("sub/x.txt", "x");
    // `-execdir` passes ./basename and runs in the file's directory.
    let o = run_find(&[
        &t.root_s(),
        "-name",
        "x.txt",
        "-execdir",
        "sh",
        "-c",
        "echo {}; pwd",
        ";",
    ]);
    assert!(o.status.success());
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("./x.txt"), "stdout={text}");
    assert!(text.contains("sub"), "stdout={text}");
}

#[test]
fn find_printf_format_diagnostics_match_gnu() {
    let t = TempTree::new("printf-diag");
    t.file("a.txt", "x");
    t.file("b.txt", "y");

    // Warnings are emitted once per format string in parse order, while the
    // escapes/directives themselves are still printed literally.
    let o = run_find(&[&t.root_s(), "-name", "*.txt", "-printf", "A\\xB\\8\\"]);
    assert!(o.status.success());
    assert_eq!(o.stdout, b"A\\xB\\8\\A\\xB\\8\\");
    assert_eq!(
        o.stderr,
        b"find: warning: unrecognized escape `\\x'\n\
          find: warning: unrecognized escape `\\8'\n\
          find: warning: escape `\\' followed by nothing at all\n"
    );

    let o = run_find(&[&t.root_s(), "-name", "a.txt", "-printf", "A%5.2qB"]);
    assert!(o.status.success());
    assert_eq!(o.stdout, b"A%5.2qB");
    assert_eq!(
        o.stderr,
        b"find: warning: unrecognized format directive `%q'\n"
    );

    let o = run_find(&[
        &t.root_s(),
        "-name",
        "a.txt",
        "-printf",
        "A%5%B|%10TqC|%10T",
    ]);
    assert!(o.status.success());
    assert_eq!(o.stdout, b"A%5B|        %qC|%10T");
    assert_eq!(
        o.stderr,
        b"find: warning: format directive `%T' should be followed by another character\n"
    );

    let o = run_find(&[&t.root_s(), "-name", "a.txt", "-printf", "A%"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty());
    assert_eq!(o.stderr, b"find: error: % at end of format string\n");

    let o = run_find(&[&t.root_s(), "-name", "a.txt", "-printf", "%T%%"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty());
    assert_eq!(o.stderr, b"find: error: % at end of format string\n");

    let o = run_find(&[&t.root_s(), "-name", "a.txt", "-printf", "A%10"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty());
    assert_eq!(
        o.stderr,
        b"find: error: the format directive `%\x00' is reserved for future use\n"
    );

    // Parse-time warnings apply to -fprintf and to branches that never run.
    let out_s = t.s("never.out");
    let o = run_find(&[&t.root_s(), "-name", "nomatch", "-fprintf", &out_s, "B%q"]);
    assert!(o.status.success());
    assert!(o.stdout.is_empty());
    assert_eq!(
        o.stderr,
        b"find: warning: unrecognized format directive `%q'\n"
    );

    let o = run_find(&[
        &t.root_s(),
        "-maxdepth",
        "0",
        "-printf",
        "Z%q",
        "-o",
        "-printf",
        "Q\\x",
    ]);
    assert!(o.status.success());
    assert_eq!(o.stdout, b"Z%q");
    assert_eq!(
        o.stderr,
        b"find: warning: unrecognized format directive `%q'\n\
          find: warning: unrecognized escape `\\x'\n"
    );
}

#[test]
fn find_printf_width_and_precision() {
    let t = TempTree::new("printf-wp");
    t.file("abcdef.txt", "hi");
    let o = run_find(&[
        &t.root_s(),
        "-name",
        "abcdef.txt",
        "-printf",
        "%04d|%12f|%-12f|%.3f|%3s|%-3s|%3d\n",
    ]);
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).trim_end(),
        "0001|  abcdef.txt|abcdef.txt  |abc|  2|2  |  1"
    );
}

// Non-UTF-8 names can only be created on filesystems that accept raw bytes
// (Linux); macOS APFS rejects invalid UTF-8 with EILSEQ.
#[cfg(target_os = "linux")]
#[test]
fn find_preserves_non_utf8_file_names() {
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let t = TempTree::new("nonutf8");
    let raw_name = b"bad_\xff.txt".to_vec();
    let p = t.root.join(OsString::from_vec(raw_name.clone()));
    fs::write(&p, b"data").unwrap();

    let mut expected = t.root.as_os_str().as_bytes().to_vec();
    expected.push(b'/');
    expected.extend_from_slice(&raw_name);

    // -print0 emits the raw bytes untouched
    let o = Command::new(FIND)
        .arg(&t.root)
        .args(["-name", "bad_*.txt", "-print0"])
        .output()
        .unwrap();
    let mut expected0 = expected.clone();
    expected0.push(0);
    assert!(o.status.success());
    assert_eq!(o.stdout, expected0);

    // -printf %p / %f also keep raw bytes
    let o = Command::new(FIND)
        .arg(&t.root)
        .args(["-name", "bad_*.txt", "-printf", "%p\n"])
        .output()
        .unwrap();
    assert!(o.status.success());
    let mut with_nl = expected.clone();
    with_nl.push(b'\n');
    assert_eq!(o.stdout, with_nl);
    let o = Command::new(FIND)
        .arg(&t.root)
        .args(["-name", "bad_*.txt", "-printf", "%f\n"])
        .output()
        .unwrap();
    assert!(o.status.success());
    let mut name_nl = raw_name.clone();
    name_nl.push(b'\n');
    assert_eq!(o.stdout, name_nl);

    // -exec passes {} byte-for-byte to the child process
    let o = Command::new(FIND)
        .arg(&t.root)
        .args([
            "-name",
            "bad_*.txt",
            "-exec",
            "sh",
            "-c",
            "printf '%s' \"$1\"",
            "sh",
            "{}",
            ";",
        ])
        .output()
        .unwrap();
    assert!(o.status.success());
    assert_eq!(o.stdout, expected);
}

// GNU find keeps -printf/-fprintf format strings as raw argv bytes and emits
// octal escapes as single raw bytes (modulo 256), including NUL and >= 0x80.
#[cfg(target_os = "linux")]
#[test]
fn find_printf_format_bytes_and_octal_escapes_are_raw() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let t = TempTree::new("printf-rawfmt");
    fs::write(t.root.join("ok.txt"), b"x").unwrap();

    let fmt = b"A\xffB\xfe|\\377|\\400|\\777|\\1234|\\0\\a|\\z|pre_%f_post|\\n\\";
    let expected: Vec<u8> =
        b"A\xffB\xfe|\xff|\x00|\xff|S4|\x00\x07|\\z|pre_ok.txt_post|\n\\".to_vec();

    let o = Command::new(FIND)
        .arg(&t.root)
        .arg("-name")
        .arg("ok.txt")
        .arg("-printf")
        .arg(OsString::from_vec(fmt.to_vec()))
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(o.stdout, expected);

    let out_path = t.root.join(OsString::from_vec(b"fmtout_\xfd".to_vec()));
    let o = Command::new(FIND)
        .arg(&t.root)
        .arg("-name")
        .arg("ok.txt")
        .arg("-fprintf")
        .arg(&out_path)
        .arg(OsString::from_vec(fmt.to_vec()))
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(fs::read(&out_path).unwrap(), expected);
}

// GNU find on Unix treats starting points and -files0-from entries as raw
// path bytes: non-UTF-8 argv/file bytes must survive to traversal and output.
#[cfg(target_os = "linux")]
#[test]
fn find_preserves_non_utf8_starting_points_and_files0_from() {
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let t = TempTree::new("nonutf8roots");
    let raw_dir_name = b"dir_\xfe".to_vec();
    let raw_dir = t.root.join(OsString::from_vec(raw_dir_name.clone()));
    fs::create_dir(&raw_dir).unwrap();
    fs::write(raw_dir.join("ok.txt"), b"x").unwrap();

    let mut raw_root = t.root.as_os_str().as_bytes().to_vec();
    raw_root.push(b'/');
    raw_root.extend_from_slice(&raw_dir_name);
    let mut child = raw_root.clone();
    child.extend_from_slice(b"/ok.txt");
    let mut expected0 = child.clone();
    expected0.push(0);

    // Starting point passed as raw argv bytes (with and without -L).
    let o = Command::new(FIND)
        .arg(OsStr::from_bytes(&raw_root))
        .args(["-name", "ok.txt", "-print0"])
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(o.stdout, expected0);

    let mut expected_h = child.clone();
    expected_h.push(b'|');
    expected_h.extend_from_slice(&raw_root);
    let o = Command::new(FIND)
        .arg("-L")
        .arg(OsStr::from_bytes(&raw_root))
        .args(["-name", "ok.txt", "-printf", "%p|%H"])
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(o.stdout, expected_h);

    // -files0-from: both the list file path and its NUL-delimited entries keep
    // raw bytes.
    let raw_list = t.root.join(OsString::from_vec(b"list_\xfd".to_vec()));
    let mut list_data = raw_root.clone();
    list_data.push(0);
    fs::write(&raw_list, &list_data).unwrap();
    let o = Command::new(FIND)
        .arg("-files0-from")
        .arg(&raw_list)
        .args(["-name", "ok.txt", "-print0"])
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(o.stdout, expected0);

    // Same raw entries arriving on stdin via `-files0-from -`.
    let mut c = Command::new(FIND)
        .arg("-files0-from")
        .arg("-")
        .args(["-name", "ok.txt", "-print0"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(&list_data).unwrap();
    let o = c.wait_with_output().unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(o.stdout, expected0);
}

// -exec* command arguments, -fprint* destination paths and -newer*/-samefile
// reference paths must keep raw argv bytes on Unix too.
#[cfg(target_os = "linux")]
#[test]
fn find_preserves_non_utf8_expression_command_and_file_args() {
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::PermissionsExt;
    use std::time::SystemTime;

    let t = TempTree::new("nonutf8expr");
    let raw_dir = t.root.join(OsString::from_vec(b"dir_\xfe".to_vec()));
    fs::create_dir(&raw_dir).unwrap();
    let child = raw_dir.join("ok.txt");
    fs::write(&child, b"x").unwrap();
    let root_raw = raw_dir.as_os_str().as_bytes().to_vec();
    let mut child_raw = root_raw.clone();
    child_raw.extend_from_slice(b"/ok.txt");

    // Raw -exec command path, raw argument bytes and raw {} substitution.
    let raw_exec = t.root.join(OsString::from_vec(b"run_\xfc".to_vec()));
    fs::write(&raw_exec, b"#!/bin/sh\nprintf '<%s>' \"$@\"\n").unwrap();
    fs::set_permissions(&raw_exec, fs::Permissions::from_mode(0o755)).unwrap();
    let raw_arg = OsString::from_vec(b"pre_\xfb{}post_\xfa".to_vec());
    let o = Command::new(FIND)
        .arg(&raw_dir)
        .args(["-name", "ok.txt", "-exec"])
        .arg(&raw_exec)
        .arg(&raw_arg)
        .arg(";")
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let mut expected = b"<pre_\xfb".to_vec();
    expected.extend_from_slice(&child_raw);
    expected.extend_from_slice(b"post_\xfa>");
    assert_eq!(o.stdout, expected);

    // Raw template + path bytes in the batched `-exec ... {} +` form.
    let raw_prefix = OsString::from_vec(b"prefix_\xfb".to_vec());
    let o = Command::new(FIND)
        .arg(&raw_dir)
        .args(["-name", "ok.txt", "-exec"])
        .arg(&raw_exec)
        .arg(&raw_prefix)
        .args(["{}", "+"])
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let mut expected = b"<prefix_\xfb><".to_vec();
    expected.extend_from_slice(&child_raw);
    expected.push(b'>');
    assert_eq!(o.stdout, expected);

    // Raw -fprint / -fprint0 / -fprintf destination file names.
    let out_path = t.root.join(OsString::from_vec(b"out_\xfc".to_vec()));
    let o = Command::new(FIND)
        .arg(&raw_dir)
        .args(["-name", "ok.txt", "-fprint"])
        .arg(&out_path)
        .output()
        .unwrap();
    assert!(o.status.success());
    let mut expected = child_raw.clone();
    expected.push(b'\n');
    assert_eq!(fs::read(&out_path).unwrap(), expected);

    let out_path0 = t.root.join(OsString::from_vec(b"out0_\xfc".to_vec()));
    let o = Command::new(FIND)
        .arg(&raw_dir)
        .args(["-name", "ok.txt", "-fprint0"])
        .arg(&out_path0)
        .output()
        .unwrap();
    assert!(o.status.success());
    let mut expected = child_raw.clone();
    expected.push(0);
    assert_eq!(fs::read(&out_path0).unwrap(), expected);

    let out_fmt = t.root.join(OsString::from_vec(b"outfmt_\xfc".to_vec()));
    let o = Command::new(FIND)
        .arg(&raw_dir)
        .args(["-name", "ok.txt", "-fprintf"])
        .arg(&out_fmt)
        .args(["%p|%f\n"])
        .output()
        .unwrap();
    assert!(o.status.success());
    let mut expected = child_raw.clone();
    expected.extend_from_slice(b"|ok.txt\n");
    assert_eq!(fs::read(&out_fmt).unwrap(), expected);

    // Raw reference file paths for -newer, -newermm and -samefile.
    let raw_ref = t.root.join(OsString::from_vec(b"ref_\xfb".to_vec()));
    fs::write(&raw_ref, b"").unwrap();
    let f = fs::File::options().write(true).open(&raw_ref).unwrap();
    f.set_modified(SystemTime::UNIX_EPOCH).unwrap();
    drop(f);
    let mut expected0 = child_raw.clone();
    expected0.push(0);
    for pred in ["-newer", "-newermm"] {
        let o = Command::new(FIND)
            .arg(&raw_dir)
            .args(["-name", "ok.txt", pred])
            .arg(&raw_ref)
            .arg("-print0")
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "{pred} stderr={}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(o.stdout, expected0, "{pred}");
    }

    let hardlink = raw_dir.join("alias.txt");
    fs::hard_link(&raw_ref, &hardlink).unwrap();
    let o = Command::new(FIND)
        .arg(&raw_dir)
        .args(["-samefile"])
        .arg(&raw_ref)
        .arg("-print0")
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let mut expected = root_raw.clone();
    expected.extend_from_slice(b"/alias.txt");
    expected.push(0);
    assert_eq!(o.stdout, expected);
}

// -name/-path/-lname and their -i variants must match raw pattern bytes, not
// a lossy view where distinct invalid bytes collapse to one character.
#[cfg(target_os = "linux")]
#[test]
fn find_preserves_non_utf8_pattern_bytes() {
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::symlink;

    let t = TempTree::new("nonutf8pat");
    let raw_dir_path = t.root.join("dir");
    fs::create_dir(&raw_dir_path).unwrap();
    let raw_dir = raw_dir_path.as_os_str().as_bytes().to_vec();
    let name_a = b"x\xff.txt".to_vec();
    let name_b = b"x\xfe.txt".to_vec();
    fs::write(raw_dir_path.join(OsString::from_vec(name_a.clone())), b"x").unwrap();
    fs::write(raw_dir_path.join(OsString::from_vec(name_b)), b"x").unwrap();
    let mut expected_a = raw_dir.clone();
    expected_a.extend_from_slice(b"/x\xff.txt");
    let mut expected_a0 = expected_a.clone();
    expected_a0.push(0);

    for (opt, pat) in [("-name", name_a.clone()), ("-iname", b"X\xff.TXT".to_vec())] {
        let o = Command::new(FIND)
            .arg(&raw_dir_path)
            .arg(opt)
            .arg(OsString::from_vec(pat))
            .arg("-print0")
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "{opt} stderr={}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(o.stdout, expected_a0, "{opt}");
    }

    let mut path_pat = raw_dir.clone();
    path_pat.extend_from_slice(b"/x\xff.txt");
    let o = Command::new(FIND)
        .arg(&raw_dir_path)
        .arg("-path")
        .arg(OsString::from_vec(path_pat))
        .arg("-print0")
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(o.stdout, expected_a0);

    symlink(
        OsString::from_vec(b"target_\xff".to_vec()),
        raw_dir_path.join("l1"),
    )
    .unwrap();
    symlink(
        OsString::from_vec(b"target_\xfe".to_vec()),
        raw_dir_path.join("l2"),
    )
    .unwrap();
    let mut expected_l1 = raw_dir.clone();
    expected_l1.extend_from_slice(b"/l1");
    let mut expected_l1_0 = expected_l1;
    expected_l1_0.push(0);
    for (opt, pat) in [
        ("-lname", b"target_\xff".to_vec()),
        ("-ilname", b"TARGET_\xff".to_vec()),
    ] {
        let o = Command::new(FIND)
            .arg(&raw_dir_path)
            .arg(opt)
            .arg(OsString::from_vec(pat))
            .arg("-print0")
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "{opt} stderr={}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(o.stdout, expected_l1_0, "{opt}");
    }
}

#[cfg(unix)]
#[test]
fn find_ls_and_printf_disk_blocks_match_stat() {
    use std::os::unix::fs::MetadataExt;

    let t = TempTree::new("blocks");
    let content = "x".repeat(200_000);
    t.file("blob.bin", &content);
    let meta = fs::metadata(t.path("blob.bin")).unwrap();
    let blocks = meta.blocks();
    let kblocks = blocks.div_ceil(2);

    let o = run_find(&[&t.s("blob.bin"), "-printf", "%b %k"]);
    assert!(o.status.success());
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).trim_end(),
        format!("{blocks} {kblocks}")
    );

    let o = run_find(&[&t.s("blob.bin"), "-ls"]);
    assert!(o.status.success());
    let text = String::from_utf8_lossy(&o.stdout);
    let fields: Vec<&str> = text.split_whitespace().collect();
    // inode blocks mode nlink uid gid size date...
    assert_eq!(
        fields.get(1).copied(),
        Some(kblocks.to_string().as_str()),
        "expected 1K block count {kblocks} in -ls output: {text}"
    );
}

#[test]
fn find_help_and_version() {
    let o = run_find(&["--version"]);
    assert!(o.status.success());
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("rust-findutils"), "{text}");
    assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");

    let o = run_find(&["--help"]);
    assert!(o.status.success());
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("Usage: find"), "{text}");
    assert!(text.contains("-printf"), "{text}");
}

#[cfg(unix)]
fn id_output(flag: &str) -> String {
    let o = Command::new("id").arg(flag).output().unwrap();
    assert!(o.status.success());
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// Find the account name for `id` in a colon-separated id database file.
/// Returns `None` when the file is missing or has no entry with that id
/// (e.g. macOS CI runners whose `id -un` account lives in OpenDirectory only).
#[cfg(unix)]
fn lookup_id_name(path: &str, want: u32) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    for line in content.lines() {
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() >= 3 && parts[2].parse::<u32>().ok() == Some(want) {
            return Some(parts[0].to_string());
        }
    }
    None
}

#[cfg(unix)]
#[test]
fn find_user_and_group_names_resolve_against_id_database() {
    let uid: u32 = id_output("-u").parse().expect("numeric uid");
    let gid: u32 = id_output("-g").parse().expect("numeric gid");
    let user_name = lookup_id_name("/etc/passwd", uid);
    let group_name = lookup_id_name("/etc/group", gid);

    let t = TempTree::new("ids");
    t.file("owned.txt", "x");

    // Numeric uids always work, including GNU-style leading zeros.
    let padded = format!("00{uid}");
    let o = run_find(&[&t.root_s(), "-name", "owned.txt", "-user", &padded]);
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(String::from_utf8_lossy(&o.stdout).contains("owned.txt"));

    let o = run_find(&[
        &t.root_s(),
        "-name",
        "owned.txt",
        "-group",
        &gid.to_string(),
    ]);
    assert!(o.status.success());
    assert!(String::from_utf8_lossy(&o.stdout).contains("owned.txt"));

    if let Some(user) = &user_name {
        let o = run_find(&[&t.root_s(), "-name", "owned.txt", "-user", user]);
        assert!(
            o.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(String::from_utf8_lossy(&o.stdout).contains("owned.txt"));
    }
    if let Some(group) = &group_name {
        let o = run_find(&[&t.root_s(), "-name", "owned.txt", "-group", group]);
        assert!(o.status.success());
        assert!(String::from_utf8_lossy(&o.stdout).contains("owned.txt"));
    }

    // %u/%g print names when the id database knows the id, else the number.
    let exp_u = user_name.clone().unwrap_or_else(|| uid.to_string());
    let exp_g = group_name.clone().unwrap_or_else(|| gid.to_string());
    let o = run_find(&[&t.s("owned.txt"), "-printf", "%u|%g|%U|%G"]);
    assert!(o.status.success());
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).trim_end(),
        format!("{exp_u}|{exp_g}|{uid}|{gid}")
    );

    // -ls shows owner and group names when resolvable.
    let o = run_find(&[&t.s("owned.txt"), "-ls"]);
    assert!(o.status.success());
    let text = String::from_utf8_lossy(&o.stdout);
    let fields: Vec<&str> = text.split_whitespace().collect();
    assert_eq!(fields.get(4).copied(), Some(exp_u.as_str()), "{text}");
    assert_eq!(fields.get(5).copied(), Some(exp_g.as_str()), "{text}");

    // Unknown names are an error, as with GNU find.
    let o = run_find(&[&t.root_s(), "-user", "nosuchuserxyz"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("nosuchuserxyz"),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let o = run_find(&[&t.root_s(), "-group", "nosuchgroupxyz"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty());

    // -nouser/-nogroup are the exact complement of the id databases.
    let o = run_find(&[&t.root_s(), "-name", "owned.txt", "-nouser"]);
    assert!(o.status.success());
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).contains("owned.txt"),
        user_name.is_none()
    );
    let o = run_find(&[&t.root_s(), "-name", "owned.txt", "-nogroup"]);
    assert!(o.status.success());
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).contains("owned.txt"),
        group_name.is_none()
    );
}

#[cfg(unix)]
#[test]
fn find_printf_device_start_and_sparseness() {
    use std::os::unix::fs::MetadataExt;

    let t = TempTree::new("printf-meta");
    t.file("empty.bin", "");
    t.file("data.bin", "hello");

    let root_s = t.root_s();
    let o = run_find(&[&root_s, "-name", "data.bin", "-printf", "%H|%D|%S"]);
    assert!(o.status.success());
    let text = String::from_utf8_lossy(&o.stdout);
    let parts: Vec<&str> = text.trim_end().split('|').collect();
    assert_eq!(parts.len(), 3, "{text}");
    assert_eq!(parts[0], root_s.as_str());
    let meta = fs::metadata(t.path("data.bin")).unwrap();
    assert_eq!(parts[1], meta.dev().to_string());
    let ratio: f64 = parts[2].parse().expect("numeric %S");
    assert!(ratio > 0.0, "{text}");

    // %S for an empty file is defined as 1 by GNU find.
    let o = run_find(&[&t.s("empty.bin"), "-printf", "%S|%8S|%.3S"]);
    assert!(o.status.success());
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).trim_end(),
        "1|       1|1"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn find_fstype_filter_matches_printf() {
    let t = TempTree::new("fstype");
    t.file("f.bin", "x");
    let o = run_find(&[&t.s("f.bin"), "-printf", "%F"]);
    assert!(o.status.success());
    let ty = String::from_utf8_lossy(&o.stdout).trim().to_string();
    assert!(!ty.is_empty());

    // GNU `%F` prints "unknown" when the device is not in mountinfo, and
    // `-fstype` never matches an unknown filesystem (even literally "unknown").
    let o = run_find(&[&t.s("f.bin"), "-fstype", &ty]);
    assert!(o.status.success());
    if ty == "unknown" {
        assert!(o.stdout.is_empty(), "unknown fstype must not match");
    } else {
        assert!(String::from_utf8_lossy(&o.stdout).contains("f.bin"));
    }

    // Unknown filesystem types simply never match, without an error.
    let o = run_find(&[&t.s("f.bin"), "-fstype", "nosuchfs"]);
    assert!(o.status.success());
    assert!(o.stdout.is_empty());
}

#[cfg(unix)]
#[test]
fn find_execdir_rejects_unsafe_path() {
    let t = TempTree::new("execdir-path");
    t.file("f.txt", "x");

    for unsafe_path in ["/usr/bin:.", "/usr/bin:", "/usr/bin:rel"] {
        let o = Command::new(FIND)
            .env("PATH", unsafe_path)
            .arg(&t.root)
            .args(["-name", "f.txt", "-execdir", "echo", "{}", ";"])
            .output()
            .unwrap();
        assert_eq!(
            o.status.code(),
            Some(1),
            "PATH={unsafe_path} stderr={}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(o.stdout.is_empty(), "PATH={unsafe_path}");
        assert!(
            String::from_utf8_lossy(&o.stderr).contains("PATH"),
            "PATH={unsafe_path} stderr={}",
            String::from_utf8_lossy(&o.stderr)
        );
    }

    let o = Command::new(FIND)
        .env("PATH", "/usr/bin:/bin")
        .arg(&t.root)
        .args(["-name", "f.txt", "-execdir", "echo", "{}", ";"])
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(String::from_utf8_lossy(&o.stdout).contains("f.txt"));
}

#[cfg(unix)]
#[test]
fn find_local_times_and_ls_match_localtime() {
    let t = TempTree::new("local-time");
    t.file("old.bin", "x");
    let old = t.path("old.bin");
    let st = Command::new("touch")
        .env("TZ", "UTC0")
        .args(["-t", "202401020304.05"])
        .arg(&old)
        .status()
        .unwrap();
    assert!(st.success());

    let root = t.root_s();
    let o = Command::new(FIND)
        .env("TZ", "UTC0")
        .args([
            &root,
            "-name",
            "old.bin",
            "-printf",
            "%t|%T+|%Tc|%Tz|%TZ|%Ts|%Tx|%TU|%TW|%TV|%TG",
        ])
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(
        text.contains("Tue Jan  2 03:04:05.0000000000 2024|2024-01-02+03:04:05.0000000000|Tue Jan  2 03:04:05 2024|"),
        "{text}"
    );
    assert!(text.contains("|+0000|"), "{text}");
    assert!(
        text.ends_with("|1704164645|01/02/24|00|01|01|2024"),
        "{text}"
    );

    // Old timestamps show the year; recent ones show HH:MM from localtime.
    let o = Command::new(FIND)
        .env("TZ", "UTC0")
        .arg(&root)
        .args(["-name", "old.bin", "-ls"])
        .output()
        .unwrap();
    assert!(o.status.success());
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("Jan  2  2024"), "{text}");

    let before = Command::new("date")
        .args(["-u", "+%b %e %H:%M"])
        .output()
        .unwrap();
    // Create the recent file between the two `date` samples so its mtime
    // minute is guaranteed to match one of them even across a minute tick.
    t.file("new.bin", "y");
    let o = Command::new(FIND)
        .env("TZ", "UTC0")
        .arg(&root)
        .args(["-name", "new.bin", "-ls"])
        .output()
        .unwrap();
    let after = Command::new("date")
        .args(["-u", "+%b %e %H:%M"])
        .output()
        .unwrap();
    assert!(o.status.success());
    let text = String::from_utf8_lossy(&o.stdout);
    let b = String::from_utf8_lossy(&before.stdout).trim().to_string();
    let a = String::from_utf8_lossy(&after.stdout).trim().to_string();
    assert!(text.contains(&b) || text.contains(&a), "date={a} ls={text}");
}

#[cfg(unix)]
#[test]
fn find_newer_xy_and_date_errors() {
    let t = TempTree::new("newerxy");
    t.file("a.bin", "a");
    t.file("b.bin", "b");
    for (name, stamp) in [("a.bin", "202406011200.00"), ("b.bin", "202406011100.00")] {
        let st = Command::new("touch")
            .env("TZ", "UTC0")
            .args(["-t", stamp])
            .arg(t.path(name))
            .status()
            .unwrap();
        assert!(st.success());
    }
    let root = t.root_s();

    // -newermt parses an absolute date/time.
    let o = Command::new(FIND)
        .env("TZ", "UTC0")
        .args([&root, "-newermt", "2024-06-01 11:30:00", "-printf", "%f\n"])
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("a.bin"), "{text}");
    assert!(!text.contains("b.bin"), "{text}");

    // -newerXY compares the selected time of the current file with Y of REF.
    let o = run_find(&[&root, "-neweram", &t.s("b.bin"), "-printf", "%f\n"]);
    assert!(o.status.success());
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("a.bin") && !text.contains("b.bin"), "{text}");

    // @EPOCH reference: both fixtures are newer than 2024-01-02.
    let o = run_find(&[&root, "-newermt", "@1704164645", "-printf", "%f\n"]);
    assert!(o.status.success());
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("a.bin") && text.contains("b.bin"), "{text}");

    // Unparseable dates and malformed predicates are errors (exit 1).
    let o = run_find(&[&root, "-newermt", "not-a-date"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("cannot figure out"),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let o = run_find(&[&root, "-newerxy", "a.bin"]);
    assert_eq!(o.status.code(), Some(1));
}

#[test]
fn find_newer_xy_two_digit_years_timezones_and_calendar_units() {
    let t = TempTree::new("newerdates");
    t.file("target.bin", "x");
    t.file("month_old.bin", "x");
    t.file("month_new.bin", "x");
    t.file("fort_old.bin", "x");
    t.file("fort_new.bin", "x");
    let set_stamp = |name: &str, stamp: &str| {
        let st = Command::new("touch")
            .env("TZ", "UTC0")
            .args(["-t", stamp])
            .arg(t.path(name))
            .status()
            .unwrap();
        assert!(st.success());
    };
    set_stamp("target.bin", "202406011200.00");
    let set_age = |name: &str, days: u64| {
        let file = fs::File::options().write(true).open(t.path(name)).unwrap();
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400);
        file.set_modified(when).unwrap();
    };
    set_age("month_old.bin", 45);
    set_age("month_new.bin", 15);
    set_age("fort_old.bin", 30);
    set_age("fort_new.bin", 10);
    let root = t.root_s();
    let run = |args: &[&str]| {
        Command::new(FIND)
            .env("TZ", "UTC0")
            .args(args)
            .output()
            .unwrap()
    };

    // Two-digit years pivot at 69/68, and YY-MM-DD and DD-Mon-YY work too.
    for spec in [
        "06/01/24 12:00:00 UTC",
        "24-06-01 12:00:00 UTC",
        "1 Jun 24 12:00:00 UTC",
        "2024-06-01 08:00:00 AST",
        "2024-06-01 17:30:00 IST",
        "2024-06-01 08:30:00 NST",
    ] {
        let o = run(&[
            &root,
            "-newermt",
            spec,
            "-name",
            "target.bin",
            "-printf",
            "%f\n",
        ]);
        assert!(
            o.status.success(),
            "{spec}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(
            o.stdout.is_empty(),
            "{spec} unexpectedly matched: {:?}",
            o.stdout
        );
    }
    for spec in [
        "06/01/24 11:59:59 UTC",
        "06/01/69 00:00:00 UTC",
        "24-06-01 11:59:59 UTC",
        "2024-06-01 07:59:59 AST",
        "2024-06-01 17:29:59 IST",
        "2024-06-01 00:00:00 NZST",
    ] {
        let o = run(&[
            &root,
            "-newermt",
            spec,
            "-name",
            "target.bin",
            "-printf",
            "%f\n",
        ]);
        assert!(
            o.status.success(),
            "{spec}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&o.stdout).trim(),
            "target.bin",
            "{spec}"
        );
    }
    let o = run(&[
        &root,
        "-newermt",
        "06/01/68 00:00:00 UTC",
        "-name",
        "target.bin",
        "-printf",
        "%f\n",
    ]);
    assert!(o.status.success());
    assert!(o.stdout.is_empty());
    // Unknown abbreviations remain parse errors.
    let o = run(&[&root, "-newermt", "2024-06-01 00:00:00 HKT"]);
    assert_eq!(o.status.code(), Some(1));

    // Calendar months and fortnights rather than fixed 30/14-day seconds.
    let o = run(&[
        &root,
        "-newermt",
        "1 month ago",
        "-name",
        "month_*.bin",
        "-printf",
        "%f\n",
    ]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).trim(),
        "month_new.bin",
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
    let o = run(&[
        &root,
        "-newermt",
        "2 fortnights ago",
        "-name",
        "fort_*.bin",
        "-printf",
        "%f\n",
    ]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).trim(),
        "fort_new.bin",
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
}

#[cfg(unix)]
#[test]
fn find_newer_xy_noon_midnight_offsets_and_month_leading_dates() {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    let t = TempTree::new("newer-ext");
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let day_start = now_secs.div_euclid(86_400) * 86_400;
    let year_out = Command::new("date").args(["-u", "+%Y"]).output().unwrap();
    assert!(year_out.status.success());
    let cur_year: i64 = String::from_utf8_lossy(&year_out.stdout)
        .trim()
        .parse()
        .unwrap();
    let utc_epoch = |year: i64, month: i64, day: i64, hour: i64| -> i64 {
        let y = if month <= 2 { year - 1 } else { year };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = if month > 2 { month - 3 } else { month + 9 };
        let doy = (153 * mp + 2) / 5 + day - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        (era * 146097 + doe - 719468) * 86_400 + hour * 3_600
    };
    let set_mtime = |name: &str, secs: i64| {
        t.file(name, "x");
        let file = fs::File::options().write(true).open(t.path(name)).unwrap();
        let when = if secs >= 0 {
            UNIX_EPOCH + Duration::from_secs(secs as u64)
        } else {
            UNIX_EPOCH - Duration::from_secs((-secs) as u64)
        };
        file.set_modified(when).unwrap();
    };
    let off_epoch = utc_epoch(2020, 1, 2, 0) - 8 * 3_600;
    set_mtime("off_before", off_epoch - 1);
    set_mtime("off_eq", off_epoch);
    set_mtime("off_after", off_epoch + 1);
    set_mtime("mid_before", day_start - 1);
    set_mtime("mid_eq", day_start);
    set_mtime("mid_after", day_start + 1);
    let noon_epoch = day_start + 12 * 3_600;
    set_mtime("noon_before", noon_epoch - 1);
    set_mtime("noon_eq", noon_epoch);
    set_mtime("noon_after", noon_epoch + 1);
    let j2_epoch = utc_epoch(2020, 1, 2, 0);
    set_mtime("ml_before", j2_epoch - 1);
    set_mtime("ml_eq", j2_epoch);
    set_mtime("ml_after", j2_epoch + 1);
    let ml20_epoch = utc_epoch(2020, 1, 2, 20);
    set_mtime("mly_eq", ml20_epoch);
    set_mtime("mly_after", ml20_epoch + 1);
    let cur_epoch = utc_epoch(cur_year, 1, 2, 20);
    set_mtime("j2_before", cur_epoch - 1);
    set_mtime("j2_eq", cur_epoch);
    set_mtime("j2_after", cur_epoch + 1);

    let root = t.root_s();
    let run = |spec: &str, pattern: &str| {
        Command::new(FIND)
            .env("TZ", "UTC0")
            .args([&root, "-name", pattern, "-newermt", spec, "-printf", "%f\n"])
            .output()
            .unwrap()
    };
    for (spec, pattern, expected) in [
        ("midnight", "mid_*", "mid_after"),
        ("noon", "noon_*", "noon_after"),
        ("2020-01-02 +0800", "off_*", "off_after"),
        ("Jan 2, 20", "ml_*", "ml_after"),
        ("Jan 2 2020 20", "mly_*", "mly_after"),
        ("Jan 2 20", "j2_*", "j2_after"),
    ] {
        let o = run(spec, pattern);
        assert!(
            o.status.success(),
            "{spec}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(
            sorted(out_lines(&o)),
            vec![expected.to_string()],
            "{spec}: {}",
            String::from_utf8_lossy(&o.stdout)
        );
    }
    for bad in ["Jan 2 24", "Jan 2 99", "2020-01-02 +2500", "Jan 2, "] {
        let o = Command::new(FIND)
            .env("TZ", "UTC0")
            .args([&root, "-newermt", bad])
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(1), "{bad}");
        assert!(
            String::from_utf8_lossy(&o.stderr).contains("cannot figure out"),
            "{bad}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn find_perm_symbolic_modes() {
    use std::os::unix::fs::PermissionsExt;
    let t = TempTree::new("perm-sym");
    t.file("f.bin", "x");
    fs::set_permissions(t.path("f.bin"), fs::Permissions::from_mode(0o644)).unwrap();
    let cases = [
        ("u=rw", false),
        ("644", true),
        ("-u+w", true),
        ("/g+w", false),
        ("u=rw,g=r,o=r", true),
        ("u=rw,g=r", false),
        ("u=r", false),
        ("-u=r", true),
        ("a=r", false),
        ("/o+w", false),
        ("u+w", false),
        ("u=rw,g=r,o=g", true), // o=g copies group's r bit -> 644
        ("u=rw,g=u,o=u", false),
        ("+u+w", false),
    ];
    for (mode, expected) in cases {
        let o = run_find(&[&t.s("f.bin"), "-perm", mode]);
        assert!(
            o.status.success(),
            "mode={mode} stderr={}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&o.stdout).contains("f.bin"),
            expected,
            "mode={mode} stdout={}",
            String::from_utf8_lossy(&o.stdout)
        );
    }

    // `X` behaves differently for directories: a=rX compiles to 0444 for
    // regular files and 0555 for directories.
    t.file("ro.bin", "r");
    t.dir("rodir");
    fs::set_permissions(t.path("ro.bin"), fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(t.path("rodir"), fs::Permissions::from_mode(0o555)).unwrap();
    let o = run_find(&[&t.s("ro.bin"), "-perm", "a=rX"]);
    assert!(
        o.status.success() && String::from_utf8_lossy(&o.stdout).contains("ro.bin"),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let o = run_find(&[&t.s("rodir"), "-type", "d", "-perm", "a=rX"]);
    assert!(
        o.status.success() && String::from_utf8_lossy(&o.stdout).contains("rodir"),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    // GNU 4.9 rejects the obsolete +NUMERIC spelling.
    let o = run_find(&[&t.s("f.bin"), "-perm", "+644"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("invalid mode"),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    fs::set_permissions(t.path("rodir"), fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn find_fractional_time_predicates() {
    use std::fs::FileTimes;
    use std::time::{Duration, SystemTime};
    let t = TempTree::new("frac-time");
    t.file("two.dat", "x");
    let f = fs::OpenOptions::new()
        .write(true)
        .open(t.path("two.dat"))
        .unwrap();
    // 2 days + 1s sits near the middle of the 1-day-wide -mtime windows
    // (and of the fractional 1.5 / 2.5 windows) used below, so the test is
    // robust even when the machine is busy. Minute windows are only 60s wide
    // and are covered by the GNU differential script instead of wall-clock
    // assertions here.
    let modified = SystemTime::now() - Duration::from_secs(2 * 86_400 + 1);
    f.set_times(FileTimes::new().set_modified(modified))
        .unwrap();
    drop(f);
    let cases = [
        ("2", true),
        ("1", false),
        ("1.5", true),
        ("+1", true),
        ("+2", false),
        ("+2.5", false),
        ("-2", false),
        ("-2.5", true),
        ("-3", true),
    ];
    for (spec, expected) in cases {
        let flag = if spec.trim_start_matches(['+', '-']).parse::<f64>().unwrap() >= 100.0 {
            "-mmin"
        } else {
            "-mtime"
        };
        let o = run_find(&[&t.s("two.dat"), flag, spec]);
        assert!(
            o.status.success(),
            "spec={spec} stderr={}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&o.stdout).contains("two.dat"),
            expected,
            "flag={flag} spec={spec} stdout={}",
            String::from_utf8_lossy(&o.stdout)
        );
    }
    // Non-numeric or non-finite values are rejected.
    for spec in ["abc", "inf", "NaN"] {
        let o = run_find(&[&t.s("two.dat"), "-mtime", spec]);
        assert_eq!(o.status.code(), Some(1), "spec={spec}");
    }
}

#[cfg(unix)]
#[test]
fn find_used_predicate() {
    use std::fs::FileTimes;
    use std::time::{Duration, SystemTime};
    let t = TempTree::new("used");
    t.file("future.dat", "x");
    t.file("earlier.dat", "y");
    let now = SystemTime::now();
    let f = fs::OpenOptions::new()
        .write(true)
        .open(t.path("future.dat"))
        .unwrap();
    // 2 days 6 hours ahead: comfortably inside GNU's exact-day window.
    f.set_times(FileTimes::new().set_accessed(now + Duration::from_secs(54 * 3600)))
        .unwrap();
    drop(f);
    let f = fs::OpenOptions::new()
        .write(true)
        .open(t.path("earlier.dat"))
        .unwrap();
    f.set_times(FileTimes::new().set_accessed(now - Duration::from_secs(3600)))
        .unwrap();
    drop(f);
    let future = t.s("future.dat");
    let cases = [
        ("3", true),
        ("2", false),
        ("1", false),
        ("0", false),
        ("+1", true),
        ("+2", true),
        ("+2.5", false),
        ("-3", true),
        ("-2", false),
        ("-1", false),
        ("2.5", true),
        ("3.5", false),
    ];
    for (spec, expected) in cases {
        let o = run_find(&[&future, "-used", spec]);
        assert!(
            o.status.success(),
            "spec={spec} stderr={}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&o.stdout).contains("future.dat"),
            expected,
            "spec={spec} stdout={}",
            String::from_utf8_lossy(&o.stdout)
        );
    }
    // atime older than ctime never matches any -used test.
    for spec in ["0", "1", "-1", "+0"] {
        let o = run_find(&[&t.s("earlier.dat"), "-used", spec]);
        assert!(
            !o.status.success() || !String::from_utf8_lossy(&o.stdout).contains("earlier.dat"),
            "spec={spec}"
        );
    }
    let o = run_find(&[&future, "-used", "nope"]);
    assert_eq!(o.status.code(), Some(1));
}

#[test]
fn xargs_dash_a_stdin_octal_delimiter_and_p0() {
    // -a - reads items from stdin like GNU xargs.
    let mut args = s(&["-a", "-", "-n", "1"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"x y\n");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["x", "y"]);

    // -d '\72' is octal for ':'.
    let mut args = s(&["-d", "\\72", "-n", "1"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a:b:");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["a", "b"]);

    // -P 0 means "as many processes as possible".
    let mut args = s(&["-P", "0", "-n", "1"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"1\n2\n3\n");
    assert!(o.status.success());
    assert_eq!(sorted(out_lines(&o)), vec!["1", "2", "3"]);
}

#[cfg(unix)]
#[test]
fn xargs_process_slot_var() {
    // Overlap the two children so both worker slots are occupied before either
    // exits; otherwise one worker may finish both jobs sequentially and GNU
    // semantics allow both to reuse slot 0.
    let args = s(&[
        "-P",
        "2",
        "-n",
        "1",
        "--process-slot-var=SLOT",
        "sh",
        "-c",
        "sleep 0.3; echo \"$SLOT:$1\"",
        "_",
    ]);
    let o = run_xargs(&args, b"a\nb\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let lines = out_lines(&o);
    assert_eq!(lines.len(), 2, "{lines:?}");
    let mut slots: Vec<String> = lines
        .iter()
        .map(|l| l.split(':').next().unwrap().to_string())
        .collect();
    let mut vals: Vec<String> = lines
        .iter()
        .map(|l| l.split(':').nth(1).unwrap().to_string())
        .collect();
    slots.sort();
    vals.sort();
    assert_eq!(slots, vec!["0", "1"]);
    assert_eq!(vals, vec!["a", "b"]);
}

#[test]
fn xargs_clustered_options_and_conflicts() {
    // -rn2 combines -r and attached -n2.
    let mut args = s(&["-rn2"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a b c d e\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["a b", "c d", "e"]);

    // -0rt combines -0, -r and -t; verbose trace plus echo output.
    let mut args = s(&["-0rt"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"one\0two\0");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("one two"), "{text}");

    // -I conflicts with -n/-L: the later option wins and a warning is issued.
    let mut args = s(&["-I{}", "-n", "2"]);
    args.extend(echo_cmd());
    args.push("{}".into());
    let o = run_xargs(&args, b"a b\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("mutually exclusive"), "stderr={err}");
    // Later -n2 wins, so the literal `{}` remains an initial argument.
    assert_eq!(out_lines(&o), vec!["{} a b"]);

    let mut args = s(&["-n", "2", "-I{}"]);
    args.extend(echo_cmd());
    args.push("{}".into());
    let o = run_xargs(&args, b"a b\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("mutually exclusive"), "stderr={err}");
    assert_eq!(out_lines(&o), vec!["a b"]);
}

#[cfg(unix)]
#[test]
fn xargs_open_tty_option() {
    let args = s(&["-o", "echo", "ttyok"]);
    let o = run_xargs(&args, b"ignored\n");
    if o.status.success() {
        assert!(String::from_utf8_lossy(&o.stdout).contains("ttyok"));
    } else {
        // Headless environments have no controlling terminal.
        assert_eq!(o.status.code(), Some(1));
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("/dev/tty"), "stderr={err}");
    }
}

#[test]
fn find_birth_time_printf_and_newer() {
    let t = TempTree::new("birth");
    t.file("old.dat", "old");
    std::thread::sleep(std::time::Duration::from_millis(60));
    t.file("new.dat", "new");
    let o = run_find(&[&t.root_s(), "-name", "*.dat", "-printf", "%f|%B@|%BY\n"]);
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let lines = sorted(out_lines(&o));
    assert_eq!(
        lines.len(),
        2,
        "stdout={}",
        String::from_utf8_lossy(&o.stdout)
    );
    let mut birth_vals = Vec::new();
    for line in &lines {
        let parts: Vec<&str> = line.split('|').collect();
        assert_eq!(parts.len(), 3, "line={line}");
        let (sec, frac) = parts[1].split_once('.').expect("fractional birth epoch");
        assert!(
            sec.parse::<i64>().is_ok_and(|v| v > 1_000_000_000),
            "line={line}"
        );
        assert_eq!(frac.len(), 10, "line={line}");
        assert_eq!(parts[2].len(), 4, "line={line}");
        birth_vals.push((parts[0].to_string(), parts[1].parse::<f64>().unwrap()));
    }
    let old_birth = birth_vals
        .iter()
        .find(|(name, _)| name == "old.dat")
        .unwrap()
        .1;
    let new_birth = birth_vals
        .iter()
        .find(|(name, _)| name == "new.dat")
        .unwrap()
        .1;
    assert!(new_birth > old_birth, "old={old_birth} new={new_birth}");

    let old_path = t.s("old.dat");
    let o = run_find(&[
        &t.root_s(),
        "-type",
        "f",
        "-newerBB",
        &old_path,
        "-printf",
        "%f\n",
    ]);
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["new.dat"]);

    let o = run_find(&[
        &t.root_s(),
        "-type",
        "f",
        "-name",
        "new.dat",
        "-newermB",
        &old_path,
    ]);
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(String::from_utf8_lossy(&o.stdout).contains("new.dat"));

    let o = run_find(&[
        &t.root_s(),
        "-type",
        "f",
        "-name",
        "*.dat",
        "-newerBt",
        "2020-01-01",
        "-printf",
        "%f\n",
    ]);
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(sorted(out_lines(&o)), vec!["new.dat", "old.dat"]);
}

#[test]
fn xargs_gnu_tokenization_edges() {
    // NUL in default mode warns once and truncates the affected item, while
    // still tokenizing later items on the same line.
    let mut args = s(&["-n", "1"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a b\0c d\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["a", "b", "d"]);
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("WARNING: a NUL character"),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );

    // Backslashes inside quotes are literal.
    let mut args = s(&["-n", "1"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"\"a\\ b\"\n");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["a\\ b"]);

    // Trailing backslash at EOF is dropped rather than reported as an error.
    let mut args = s(&["-n", "1"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a\\");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(out_lines(&o), vec!["a"]);

    // Completed args execute before an unmatched-quote error, which uses
    // GNU's wording.
    let mut args = s(&["-n", "1"]);
    args.extend(echo_cmd());
    let o = run_xargs(&args, b"a \"b\n");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(out_lines(&o), vec!["a"]);
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("unmatched double quote"),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );

    // -I with no non-blank input does not run the command at all.
    let mut args = s(&["-I{}"]);
    args.extend(echo_cmd());
    args.push("x{}y".into());
    let o = run_xargs(&args, b"");
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(out_lines(&o).is_empty());
}

#[cfg(unix)]
#[test]
fn xargs_unix_whitespace_continuation_and_delimiter() {
    // -I keeps internal and trailing whitespace while stripping leading
    // whitespace and quote delimiters.
    let args = s(&["-I{}", "printf", "[%s]\\n", "{}"]);
    let o = run_xargs(&args, b"a   b\t c\n");
    assert!(o.status.success());
    assert_eq!(o.stdout, b"[a   b\t c]\n");
    let o = run_xargs(&args, b"  lead  x  \n");
    assert!(o.status.success());
    assert_eq!(o.stdout, b"[lead  x  ]\n");
    let o = run_xargs(&args, b"a \"b c\" d\n");
    assert!(o.status.success());
    assert_eq!(o.stdout, b"[a b c d]\n");
    let o = run_xargs(&args, b"a \nb\nc\n");
    assert!(o.status.success());
    assert_eq!(o.stdout, b"[a ]\n[b]\n[c]\n");
    let o = run_xargs(&args, b"a\0b\nc\n");
    assert!(o.status.success());
    assert_eq!(o.stdout, b"[a]\n[c]\n");
    assert!(String::from_utf8_lossy(&o.stderr).contains("WARNING: a NUL character"));

    // A physical line ending in blank continues on the next line for -L.
    let o = run_xargs(&s(&["-t", "-L", "1", "echo"]), b"a \nb\nc\n");
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec!["a b", "c"]);
    assert_eq!(String::from_utf8_lossy(&o.stderr), "echo a b\necho c\n");

    // -L implies -x.
    let o = run_xargs(&s(&["-L", "1", "-s", "12", "echo"]), b"aaaaa b\n");
    assert_eq!(o.status.code(), Some(1));

    // -E stops reading before a later malformed quote.
    let o = run_xargs(
        &s(&["-E", "STOP", "printf", "[%s]\\n"]),
        b"one\nSTOP\na \"b\n",
    );
    assert!(o.status.success());
    assert_eq!(o.stdout, b"[one]\n");

    // CR is kept inside tokens in default mode.
    let o = run_xargs(&s(&["-n", "1", "printf", "[%s]\\n"]), b"a\r\nb\r\n");
    assert!(o.status.success());
    assert_eq!(o.stdout, b"[a\r]\n[b\r]\n");

    // -d truncates items at embedded NUL bytes silently.
    let o = run_xargs(
        &s(&["-d", ":", "-n", "1", "printf", "<%s>\\n"]),
        b"a\0b:c\n",
    );
    assert!(o.status.success());
    assert_eq!(o.stdout, b"<a>\n<c\n>\n");
    assert!(o.stderr.is_empty());

    // -E has no effect (and warns) when -0 is used.
    let o = run_xargs(
        &s(&["-0", "-E", "STOP", "printf", "[%s]\\n"]),
        b"a\0STOP\0b\0",
    );
    assert!(o.status.success());
    assert_eq!(o.stdout, b"[a]\n[STOP]\n[b]\n");
    assert!(String::from_utf8_lossy(&o.stderr).contains("has no effect"));
}

#[test]
fn find_ls_recent_window_and_future_slop() {
    use std::time::{Duration, SystemTime};
    let t = TempTree::new("lswindow");
    for name in [
        "now.txt",
        "future30.txt",
        "future2h.txt",
        "old179.txt",
        "old181.txt",
    ] {
        t.file(name, "x");
    }
    let set_age = |name: &str, offset_secs: i64| {
        let file = fs::File::options().write(true).open(t.path(name)).unwrap();
        let when = if offset_secs >= 0 {
            SystemTime::now() + Duration::from_secs(offset_secs as u64)
        } else {
            SystemTime::now() - Duration::from_secs((-offset_secs) as u64)
        };
        file.set_modified(when).unwrap();
    };
    let day = 86_400i64;
    set_age("future30.txt", 30 * 60);
    set_age("future2h.txt", 2 * 3600);
    set_age("old179.txt", -179 * day);
    set_age("old181.txt", -181 * day);

    let ls_line = |name: &str| -> String {
        let o = run_find(&[&t.s(name), "-ls"]);
        assert!(
            o.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).trim_end().to_string()
    };
    // GNU listfile: 6*30 days into the past and up to one hour into the
    // future show HH:MM; older timestamps (and >1h in the future) show the year.
    let line = ls_line("future30.txt");
    assert!(
        !line.contains("  20"),
        "future +30min should show HH:MM: {line}"
    );
    let line = ls_line("old179.txt");
    assert!(
        !line.contains("  20"),
        "179 days old should show HH:MM: {line}"
    );
    let line = ls_line("old181.txt");
    assert!(
        line.contains("  20"),
        "181 days old should show the year: {line}"
    );
    let line = ls_line("future2h.txt");
    assert!(
        line.contains("  20"),
        "future +2h should show the year: {line}"
    );
}

#[test]
fn find_ls_dynamic_column_widths() {
    let t = TempTree::new("lswidth");
    t.file("small.txt", "x");
    // Sparse 9-digit file: GNU widens the size column to 9 for later lines.
    let big = fs::File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(t.path("big.bin"))
        .unwrap();
    big.set_len(123_456_789).unwrap();
    drop(big);

    let big_path = t.s("big.bin");
    let small_path = t.s("small.txt");
    let o = run_find(&[&big_path, &small_path, "-ls"]);
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let text = String::from_utf8_lossy(&o.stdout);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    // GNU `-ls` quotes names C-style, so Windows separators appear as `\\`.
    let ls_path = |p: &str| p.replace('\\', "\\\\");
    let big_name = lines[0]
        .find(&ls_path(&big_path))
        .expect("big path in ls line");
    let small_name = lines[1]
        .find(&ls_path(&small_path))
        .expect("small path in ls line");
    assert_eq!(
        big_name, small_name,
        "size column should stay 9 wide for later lines: {text}"
    );
}

#[cfg(unix)]
#[test]
fn find_ls_followed_symlink_has_no_arrow() {
    use std::os::unix::fs::symlink;
    let t = TempTree::new("lslink");
    t.file("target.txt", "x");
    symlink("target.txt", t.path("link")).unwrap();

    // Without -L the listing shows the link and ` -> target`.
    let o = run_find(&[&t.s("link"), "-ls"]);
    assert!(o.status.success());
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains(" -> target.txt"), "{text}");

    // With -L/-H the stat data is the target's, so GNU prints no arrow.
    for flag in ["-L", "-H"] {
        let o = run_find(&[flag, &t.s("link"), "-ls"]);
        assert!(o.status.success());
        let text = String::from_utf8_lossy(&o.stdout);
        assert!(text.contains(t.s("link").as_str()), "{text}");
        assert!(
            !text.contains(" -> "),
            "{flag} -ls must not show an arrow: {text}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn find_ls_device_nodes_show_major_minor() {
    let o = run_find(&["/dev/null", "-ls"]);
    assert!(
        o.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );
    let text = String::from_utf8_lossy(&o.stdout);
    // /dev/null is a char device with major 1, minor 3 and the mode type `c`.
    assert!(text.contains(" crw"), "{text}");
    assert!(text.contains(" 1,   3 "), "{text}");
    assert!(text.trim_end().ends_with("/dev/null"), "{text}");
}

#[test]
fn find_printf_selinux_context_matches_gnu() {
    let t = TempTree::new("selinux");
    t.file("f.txt", "x");
    let path = t.s("f.txt");
    // %Z must be a recognized directive (no parse-time warning).
    let o = run_find(&[&path, "-printf", "[%Z]\n"]);
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    let err = String::from_utf8_lossy(&o.stderr).into_owned();
    assert!(
        !err.contains("unrecognized format directive"),
        "stderr={err}"
    );
    if out == "[]\n" {
        // Unlabeled filesystem (no SELinux labels): GNU prints an empty
        // expansion, reports getfilecon failure and exits 1.
        assert_eq!(o.status.code(), Some(1), "stderr={err}");
        // Diagnostics use GNU's C-style filename quoting (`\` becomes `\\`).
        let quoted_path = path.replace('\\', "\\\\");
        assert!(
            err.contains(&format!("find: getfilecon failed: '{quoted_path}': ")),
            "stderr={err}"
        );
        let o = run_find(&[&path, "-printf", "[%10Z][%.2Z]\n"]);
        assert_eq!(String::from_utf8_lossy(&o.stdout), "[          ][]\n");
        assert_eq!(o.status.code(), Some(1));
    } else {
        // SELinux-enabled host with a label on the file.
        assert!(o.status.success(), "stderr={err}");
        assert!(
            out.starts_with('[') && out.ends_with("]\n") && out.len() > 3,
            "unexpected %Z output: {out:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn find_ok_prompt_yesno_and_plus_rejected() {
    let t = TempTree::new("ok");
    t.file("a.txt", "x");
    t.dir("oksub");
    t.file("oksub/only.txt", "x");
    let run_ok = |input: &str, args: &[&str]| -> Output {
        let mut child = Command::new(FIND)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Tolerate EPIPE when find exits before consuming all answers.
        if let Err(e) = child.stdin.as_mut().unwrap().write_all(input.as_bytes()) {
            assert_eq!(
                e.kind(),
                std::io::ErrorKind::BrokenPipe,
                "failed writing stdin: {e}"
            );
        }
        child.wait_with_output().unwrap()
    };
    let path = t.s("a.txt");

    // Prompt is `< COMMAND ... PATHNAME > ? ` (unexpanded command template).
    let o = run_ok("n\n", &[&path, "-ok", "echo", "GOT", "{}", ";"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(
        o.stdout.is_empty(),
        "{:?}",
        String::from_utf8_lossy(&o.stdout)
    );
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        format!("< echo ... {path} > ? ")
    );

    // gnulib yesno: the first character decides ("yes" accepts, " y" does not).
    let o = run_ok("yes\n", &[&path, "-ok", "echo", "GOT", "{}", ";"]);
    assert_eq!(out_lines(&o), vec![format!("GOT {path}")]);
    let o = run_ok(" y\n", &[&path, "-ok", "echo", "GOT", "{}", ";"]);
    assert!(o.stdout.is_empty());

    // -okdir prompts with the original pathname (starting point included).
    let sub = t.s("oksub");
    let o = run_ok("n\n", &[&sub, "-okdir", "echo", "GOT", "{}", ";"]);
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        format!("< echo ... {sub} > ? < echo ... {sub}/only.txt > ? ")
    );

    // GNU only accepts `{} +` for -exec/-execdir, not for -ok/-okdir.
    let o = run_ok("y\n", &[&path, "-ok", "echo", "{}", "+"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("missing argument to `-ok'"),
        "stderr={}",
        String::from_utf8_lossy(&o.stderr)
    );

    // The -ok child gets /dev/null on stdin so it cannot eat answers; -exec
    // and -exec ... + inherit find's stdin.
    let read_cmd = "read x && echo GOT:$x || echo NOINPUT";
    let o = run_ok(
        "y\nSECRET\n",
        &[&path, "-ok", "sh", "-c", read_cmd, "{}", ";"],
    );
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "NOINPUT");
    let o = run_ok(
        "HELLO\n",
        &[&path, "-exec", "sh", "-c", read_cmd, "{}", ";"],
    );
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "GOT:HELLO");
    let o = run_ok(
        "HELLO\n",
        &[&path, "-exec", "sh", "-c", read_cmd, "{}", "+"],
    );
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "GOT:HELLO");
}

#[cfg(unix)]
#[test]
fn find_exec_error_signal_and_exit_status() {
    let t = TempTree::new("execerr");
    t.file("a.txt", "x");
    let path = t.s("a.txt");

    // Spawn failure: GNU's child prints the error and exits 1; the `;` form
    // leaves find's exit status at 0, while `{} +` sets it to 1.
    let o = run_find(&[&path, "-exec", "/no/such/cmd-rf-t2", "{}", ";"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "find: '/no/such/cmd-rf-t2': No such file or directory\n"
    );
    let o = run_find(&[&path, "-exec", "/no/such/cmd-rf-t2", "{}", "+"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "find: '/no/such/cmd-rf-t2': No such file or directory\n"
    );

    // Signal termination is reported GNU-style; exit status is 0 for `;`
    // and 1 for `{} +`.
    let o = run_find(&[&path, "-exec", "sh", "-c", "kill -TERM $$", "{}", ";"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "find: 'sh' terminated by signal 15\n"
    );
    let o = run_find(&[&path, "-exec", "sh", "-c", "kill -KILL $$", "{}", "+"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "find: 'sh' terminated by signal 9\n"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn find_output_write_errors_report_and_exit_one() {
    use std::io::Read;
    let t = TempTree::new("devfull");
    t.file("a.txt", "x");
    let path = t.s("a.txt");

    // Writing -ls output to a full stdout fails: GNU reports the stream and
    // gnulib's close_stdout appends "write error", with exit status 1.
    let full = fs::File::options().write(true).open("/dev/full").unwrap();
    let mut child = Command::new(FIND)
        .arg(&path)
        .arg("-ls")
        .stdout(Stdio::from(full))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err_buf = Vec::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut err_buf)
        .unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(1));
    let err = String::from_utf8_lossy(&err_buf);
    assert!(
        err.contains("find: 'standard output': No space left on device"),
        "stderr={err}"
    );
    assert!(err.contains("find: write error"), "stderr={err}");

    // -fls / -fprintf to a full destination: one diagnostic naming the file.
    for args in [
        vec![path.as_str(), "-fls", "/dev/full"],
        vec![path.as_str(), "-fprintf", "/dev/full", "%p\n"],
    ] {
        let o = run_find(&args);
        assert_eq!(o.status.code(), Some(1), "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&o.stderr),
            "find: '/dev/full': No space left on device\n",
            "{args:?}"
        );
    }

    // Opening the destination fails; diagnostics omit Rust's "(os error N)".
    let bad = t.s("missing-dir/out.txt");
    let o = run_find(&[&path, "-fprint", &bad]);
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("No such file or directory"), "stderr={err}");
    assert!(!err.contains("os error"), "stderr={err}");
}

#[test]
fn find_files0_from_empty_missing_and_zero_length_entries() {
    let t = TempTree::new("files0");
    t.file("p1.txt", "1");
    t.file("p2.txt", "2");
    t.file("sp ace.txt", "3");
    let p1 = t.s("p1.txt");
    let p2 = t.s("p2.txt");
    let spaced = t.s("sp ace.txt");

    // An empty list processes zero starting points (it does not fall back to
    // the current directory), both for the implicit -print and explicit ones.
    let empty = t.path("empty.list");
    fs::write(&empty, b"").unwrap();
    let empty_s = empty.to_string_lossy().into_owned();
    let o = run_find(&["-files0-from", &empty_s, "-print"]);
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert!(o.stdout.is_empty());
    assert!(o.stderr.is_empty());
    let o = run_find(&["-files0-from", &empty_s]);
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert!(o.stdout.is_empty());

    // A missing list file is a fatal usage error naming the file.
    let missing = t.path("nope.list");
    let missing_s = missing.to_string_lossy().into_owned();
    let o = run_find(&["-files0-from", &missing_s, "-print"]);
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.starts_with("find: cannot open '"), "stderr={err}");
    assert!(err.contains("nope.list' for reading: "), "stderr={err}");
    assert!(!err.contains("os error"), "stderr={err}");

    // NUL-separated records work without a trailing NUL and with spaces.
    let list = t.path("ok.list");
    fs::write(&list, format!("{p1}\0{spaced}\0{p2}")).unwrap();
    let list_s = list.to_string_lossy().into_owned();
    let o = run_find(&["-files0-from", &list_s, "-maxdepth", "0", "-print"]);
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(out_lines(&o), vec![p1.clone(), spaced.clone(), p2.clone()]);

    // A zero-length record between/near other records is diagnosed with its
    // 1-based record number, the other records are still processed, and the
    // final exit status is 1.
    let gap = t.path("gap.list");
    fs::write(&gap, format!("{p1}\0\0{p2}\0\0")).unwrap();
    let gap_s = gap.to_string_lossy().into_owned();
    let o = run_find(&["-files0-from", &gap_s, "-maxdepth", "0", "-print"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(out_lines(&o), vec![p1.clone(), p2.clone()]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("gap.list':2: invalid zero-length file name"),
        "stderr={err}"
    );
    assert!(
        err.contains("gap.list':4: invalid zero-length file name"),
        "stderr={err}"
    );
    assert_eq!(err.lines().count(), 2, "stderr={err}");
    assert!(!err.contains("os error"), "stderr={err}");

    // A trailing NUL alone does not create an extra empty record.
    let trailing = t.path("trailing.list");
    fs::write(&trailing, format!("{p1}\0")).unwrap();
    let trailing_s = trailing.to_string_lossy().into_owned();
    let o = run_find(&["-files0-from", &trailing_s, "-maxdepth", "0", "-print"]);
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(out_lines(&o), vec![p1]);
    assert!(o.stderr.is_empty());
}

#[test]
fn find_files0_from_stdin_and_ok_conflict() {
    let t = TempTree::new("files0stdin");
    t.file("p1.txt", "1");
    t.file("p2.txt", "2");
    let p1 = t.s("p1.txt");
    let p2 = t.s("p2.txt");

    // `-files0-from -` reads NUL-separated names from standard input.
    let input = format!("{p1}\0{p2}");
    let o = run_find_stdin(
        &["-files0-from", "-", "-maxdepth", "0", "-print"],
        input.as_bytes(),
    );
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(out_lines(&o), vec![p1.clone(), p2.clone()]);
    assert!(o.stderr.is_empty());

    // Empty stdin produces no roots and succeeds.
    let o = run_find_stdin(&["-files0-from", "-", "-print"], b"");
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert!(o.stdout.is_empty());

    // A lone NUL is an invalid zero-length record on stdin.
    let o = run_find_stdin(&["-files0-from", "-", "-print"], b"\0");
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "find: '(standard input)':1: invalid zero-length file name\n"
    );

    // `-ok`/`-okdir` need the controlling terminal for answers and cannot be
    // combined with a root list that also comes from standard input.
    for pred in ["-ok", "-okdir"] {
        let o = run_find_stdin(&["-files0-from", "-", pred, "echo", "{}", ";"], b"");
        assert_eq!(o.status.code(), Some(1), "pred={pred}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(
            err.contains(
                "option -files0-from reading from standard input cannot be combined with -ok, -okdir"
            ),
            "pred={pred} stderr={err}"
        );
    }

    // Other actions are fine with stdin-sourced roots.
    let o = run_find_stdin(
        &["-files0-from", "-", "-maxdepth", "0", "-printf", "%p\n"],
        format!("{p1}\0").as_bytes(),
    );
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(out_lines(&o), vec![p1]);
}

#[test]
fn find_files0_from_operand_combination_and_exec() {
    let t = TempTree::new("files0ops");
    t.file("p1.txt", "1");
    t.file("p2.txt", "2");
    let p1 = t.s("p1.txt");
    let p2 = t.s("p2.txt");
    let list = t.path("roots.list");
    fs::write(&list, format!("{p1}\0{p2}\0")).unwrap();
    let list_s = list.to_string_lossy().into_owned();

    // Starting points before -files0-from are rejected.
    let o = run_find(&[&p1, "-files0-from", &list_s, "-print"]);
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("extra operand '"), "stderr={err}");
    assert!(
        err.contains("file operands cannot be combined with -files0-from"),
        "stderr={err}"
    );

    // A path appearing after -files0-from is parsed as expression syntax.
    let o = run_find(&["-files0-from", &list_s, &p1, "-print"]);
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("paths must precede expression: `"),
        "stderr={err}"
    );
    assert!(
        err.contains("possible unquoted pattern after predicate `-files0-from'?"),
        "stderr={err}"
    );

    // -files0-from is accepted in the predicate position after options.
    let o = run_find(&["-maxdepth", "0", "-files0-from", &list_s, "-print"]);
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(out_lines(&o), vec![p1.clone(), p2.clone()]);

    // A leading `--` ends option parsing and is otherwise ignored.
    let o = run_find(&["--", "-files0-from", &list_s, "-maxdepth", "0", "-print"]);
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(out_lines(&o), vec![p1.clone(), p2.clone()]);

    // `-exec ... {} +` is allowed with -files0-from and batches the roots.
    let mut cmd = Command::new(FIND);
    cmd.arg("-files0-from")
        .arg(&list_s)
        .args(["-maxdepth", "0", "-exec"])
        .args(echo_cmd())
        .args(["{}", "+"]);
    let o = cmd.output().unwrap();
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert!(o.stderr.is_empty(), "stderr={:?}", o.stderr);
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("p1.txt") && text.contains("p2.txt"), "{text}");
    assert_eq!(text.lines().count(), 1, "stdout={text}");
}

#[cfg(unix)]
#[test]
fn find_files0_from_unix_read_error_and_ok_same_stdin() {
    let t = TempTree::new("files0unix");
    t.file("p1.txt", "1");
    let p1 = t.s("p1.txt");
    let list = t.path("roots.list");
    fs::write(&list, format!("{p1}\0")).unwrap();
    let list_s = list.to_string_lossy().into_owned();

    // A directory passed as the root list fails on read with its own message.
    let dir = t.path("dir.list");
    fs::create_dir(&dir).unwrap();
    let dir_s = dir.to_string_lossy().into_owned();
    let o = run_find(&["-files0-from", &dir_s, "-print"]);
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("dir.list': read error: "), "stderr={err}");
    assert!(!err.contains("os error"), "stderr={err}");

    // When -ok/-okdir is active, stdin must not be the same file as the list.
    for pred in ["-ok", "-okdir"] {
        let stdin = fs::File::open(&list).unwrap();
        let o = Command::new(FIND)
            .args(["-files0-from", &list_s, pred, "echo", "{}", ";"])
            .stdin(Stdio::from(stdin))
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(1), "pred={pred}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(
            err.contains(
                "option -files0-from: standard input must not refer to the same file when combined with -ok, -okdir:"
            ),
            "pred={pred} stderr={err}"
        );
        assert!(err.contains("roots.list'"), "pred={pred} stderr={err}");
    }
}

#[test]
fn find_quit_short_circuits_expression_and_traversal() {
    let t = TempTree::new("quit");
    t.file("a.txt", "x");
    t.file("b.txt", "y");
    let a = t.s("a.txt");
    let b = t.s("b.txt");

    // -quit stops immediately: the implicit -print appended to the expression
    // is not evaluated, and explicit -print after it never runs.
    let o = run_find(&[&a, "-quit"]);
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert!(o.stdout.is_empty());
    assert!(o.stderr.is_empty());

    let o = run_find(&[&a, "-quit", "-print"]);
    assert!(o.status.success());
    assert!(o.stdout.is_empty());

    let o = run_find(&[&a, "-print", "-quit"]);
    assert!(o.status.success());
    assert_eq!(out_lines(&o), vec![a.clone()]);

    let o = run_find(&[&a, "!", "-quit"]);
    assert!(o.status.success());
    assert!(o.stdout.is_empty());

    // Traversal stops at the first root: a later existing root is not visited,
    // but a missing root already reported keeps exit status 1.
    let list = t.path("roots.list");
    fs::write(&list, format!("{a}\0{b}\0")).unwrap();
    let list_s = list.to_string_lossy().into_owned();
    let o = run_find(&["-files0-from", &list_s, "-print", "-quit"]);
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(out_lines(&o), vec![a.clone()]);

    // A missing first root is diagnosed and traversal continues to the next
    // root, which prints before -quit fires; the error keeps exit status 1.
    let missing = t.s("missing.txt");
    let o = run_find(&[&missing, &b, "-print", "-quit"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(out_lines(&o), vec![b.clone()]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("missing.txt'"), "stderr={err}");

    // With only the implicit -print, -quit on the missing root records the
    // error and stops before any later root can print.
    let o = run_find(&[&missing, &b, "-quit"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty(), "stdout={:?}", o.stdout);
}

#[cfg(unix)]
#[test]
fn find_newer_xy_tz_local_dst_offsets_and_invalid() {
    fn set_mtime(path: &std::path::Path, secs: u64) {
        let file = fs::File::options().write(true).open(path).unwrap();
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        file.set_modified(when).unwrap();
    }
    let run = |root: &str, tz: &str, spec: &str| {
        Command::new(FIND)
            .env("TZ", tz)
            .args([root, "-type", "f", "-newermt", spec, "-printf", "%f\n"])
            .output()
            .unwrap()
    };

    // Spring-forward fixture: 2021-03-14 06:29 and 06:31 UTC, i.e. around
    // 01:30 EST / 02:30 EDT (the 02:30 wall-clock hour does not exist).
    let spring = TempTree::new("tzspring");
    spring.file("before_gap", "x");
    spring.file("after_gap", "x");
    set_mtime(&spring.path("before_gap"), 1_615_703_340);
    set_mtime(&spring.path("after_gap"), 1_615_703_460);
    let root = spring.root_s();

    // 01:30 local in New York is 06:30 UTC (-05); only the 06:31 file is newer.
    let o = run(&root, "America/New_York", "2021-03-14 01:30");
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(sorted(out_lines(&o)), vec!["after_gap"]);

    // The same wall-clock string in UTC is 01:30 UTC, so both files are newer.
    let o = run(&root, "UTC0", "2021-03-14 01:30");
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(sorted(out_lines(&o)), vec!["after_gap", "before_gap"]);

    // A half-hour zone: 12:00 IST is 06:30 UTC, again selecting only 06:31.
    let o = run(&root, "Asia/Kolkata", "2021-03-14 12:00");
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(sorted(out_lines(&o)), vec!["after_gap"]);

    // An explicit numeric offset overrides the local zone.
    let o = run(&root, "America/New_York", "2021-03-14 01:30:00 -0500");
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(sorted(out_lines(&o)), vec!["after_gap"]);

    // A wall-clock time inside the spring-forward gap is rejected, matching
    // GNU (mktime would otherwise silently normalize it to 03:30).
    for (tz, spec) in [
        ("America/New_York", "2021-03-14 02:30"),
        ("Europe/Berlin", "2021-03-28 02:30"),
    ] {
        let o = run(&root, tz, spec);
        assert_eq!(o.status.code(), Some(1), "tz={tz} spec={spec}");
        assert_eq!(
            String::from_utf8_lossy(&o.stderr),
            format!("find: I cannot figure out how to interpret '{spec}' as a date or time\n")
        );
    }
    // The same string is a valid UTC time because UTC has no DST gaps.
    let o = run(&root, "UTC0", "2021-03-14 02:30");
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(sorted(out_lines(&o)), vec!["after_gap", "before_gap"]);

    // Fall-back fixture: 05:29, 05:31 and 06:31 UTC on 2021-11-07; 01:30
    // occurs twice in New York (05:30 EDT then 06:30 EST).
    let fall = TempTree::new("tzfall");
    fall.file("before_fall", "x");
    fall.file("in_fall", "x");
    fall.file("after_fall", "x");
    set_mtime(&fall.path("before_fall"), 1_636_262_940);
    set_mtime(&fall.path("in_fall"), 1_636_263_060);
    set_mtime(&fall.path("after_fall"), 1_636_266_660);
    let root = fall.root_s();

    // Ambiguous local time resolves to its first occurrence (EDT, 05:30 UTC).
    let o = run(&root, "America/New_York", "2021-11-07 01:30");
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(sorted(out_lines(&o)), vec!["after_fall", "in_fall"]);
    // Disambiguating with EDT gives the same instant...
    let o = run(&root, "America/New_York", "2021-11-07 01:30 EDT");
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(sorted(out_lines(&o)), vec!["after_fall", "in_fall"]);
    // ...while EST selects the second occurrence (06:30 UTC).
    let o = run(&root, "America/New_York", "2021-11-07 01:30 EST");
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(sorted(out_lines(&o)), vec!["after_fall"]);
    // In UTC the same string is long before every fixture.
    let o = run(&root, "UTC0", "2021-11-07 01:30");
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(
        sorted(out_lines(&o)),
        vec!["after_fall", "before_fall", "in_fall"]
    );

    // Invalid dates report the same wording and exit 1, regardless of TZ.
    for spec in ["not-a-date", "2021-02-29", "2021-03-14 25:00"] {
        let o = run(&root, "America/New_York", spec);
        assert_eq!(o.status.code(), Some(1), "spec={spec}");
        assert_eq!(
            String::from_utf8_lossy(&o.stderr),
            format!("find: I cannot figure out how to interpret '{spec}' as a date or time\n")
        );
    }
}

#[test]
fn find_delete_failure_and_partial_missing_errors() {
    let t = TempTree::new("delfail");
    t.dir("full");
    t.file("full/child.txt", "x");
    t.file("ok.txt", "x");

    // Deleting a non-empty directory fails with GNU's quoting and message,
    // without Rust's "(os error N)" suffix, and exits 1.
    let full = t.s("full");
    let o = run_find(&[&full, "-maxdepth", "0", "-delete"]);
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.starts_with("find: cannot delete '"), "stderr={err}");
    assert!(err.contains("full'"), "stderr={err}");
    assert!(err.to_lowercase().contains("empty"), "stderr={err}");
    assert!(!err.contains("os error"), "stderr={err}");

    // A missing starting point reports the error, continues with the next
    // root, and leaves the process exit status at 1.
    let missing = t.s("missing_root");
    let ok = t.s("ok.txt");
    let o = run_find(&[&missing, &ok, "-maxdepth", "0", "-print"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(out_lines(&o), vec![ok]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.starts_with("find: '"), "stderr={err}");
    assert!(err.contains("missing_root': "), "stderr={err}");
    assert!(!err.contains("os error"), "stderr={err}");
}

#[cfg(unix)]
#[test]
fn find_exec_script_fallback_and_non_exec_failures() {
    use std::os::unix::fs::PermissionsExt;
    let t = TempTree::new("execscript");
    t.file("a.txt", "x");
    let path = t.s("a.txt");

    // A plain executable file without a shebang hits ENOEXEC; find falls back
    // to /bin/sh just like GNU's execvp.
    let plain = t.path("plain_exec");
    fs::write(&plain, "echo plain-fallback-ok\n").unwrap();
    fs::set_permissions(&plain, fs::Permissions::from_mode(0o755)).unwrap();
    let plain_s = plain.to_string_lossy().into_owned();
    for term in [";", "+"] {
        let o = run_find(&[&path, "-exec", &plain_s, "{}", term]);
        assert!(o.status.success(), "term={term} stderr={:?}", o.stderr);
        assert_eq!(
            String::from_utf8_lossy(&o.stdout),
            "plain-fallback-ok\n",
            "term={term}"
        );
        assert!(o.stderr.is_empty(), "term={term} stderr={:?}", o.stderr);
    }

    // A non-executable file fails to spawn; `;` keeps find's exit status 0
    // while `{} +` makes it 1.
    let noexec = t.path("noexec.sh");
    fs::write(&noexec, "#!/bin/sh\necho nope\n").unwrap();
    fs::set_permissions(&noexec, fs::Permissions::from_mode(0o644)).unwrap();
    let noexec_s = noexec.to_string_lossy().into_owned();
    for (term, code) in [(";", 0), ("+", 1)] {
        let o = run_find(&[&path, "-exec", &noexec_s, "{}", term]);
        assert_eq!(o.status.code(), Some(code), "term={term}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("noexec.sh': "), "term={term} stderr={err}");
        assert!(
            err.contains("Permission denied"),
            "term={term} stderr={err}"
        );
        assert!(!err.contains("os error"), "term={term} stderr={err}");
    }

    // A child that exits non-zero without a signal is not reported as an error
    // message; only the `+` form propagates failure into find's exit status.
    for (term, code) in [(";", 0), ("+", 1)] {
        let o = run_find(&[&path, "-exec", "sh", "-c", "exit 7", "{}", term]);
        assert_eq!(o.status.code(), Some(code), "term={term}");
        assert!(o.stdout.is_empty());
        assert!(o.stderr.is_empty(), "term={term} stderr={:?}", o.stderr);
    }
}

#[cfg(unix)]
#[test]
fn find_non_utf8_error_paths_are_c_locale_escaped() {
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let t = TempTree::new("rawdiag");
    let base = t.root_s().into_bytes();

    // Missing non-UTF-8 path: GNU's C-locale quoting escapes the stray byte
    // as \377 instead of emitting U+FFFD or raw invalid bytes.
    let mut raw_missing = base.clone();
    raw_missing.extend_from_slice(b"/miss_\xff");
    let arg = OsStr::from_bytes(&raw_missing);
    let o = run_find_raw(&[arg]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        contains_bytes(&o.stderr, b"miss_\\377': "),
        "stderr={:?}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(!contains_bytes(&o.stderr, &[0xef, 0xbf, 0xbd]));

    // Newlines and other control characters are escaped too.
    let mut raw_nl = base.clone();
    raw_nl.extend_from_slice(b"/miss_x\ny");
    let arg = OsStr::from_bytes(&raw_nl);
    let o = run_find_raw(&[arg]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        contains_bytes(&o.stderr, b"miss_x\\ny': "),
        "stderr={:?}",
        String::from_utf8_lossy(&o.stderr)
    );

    // -delete failures quote the non-UTF-8 file name the same way and omit
    // Rust's "(os error N)" suffix.
    let mut raw_dir = base.clone();
    raw_dir.extend_from_slice(b"/d_\xfe");
    let raw_dir = OsString::from_vec(raw_dir);
    if let Err(e) = fs::create_dir(&raw_dir) {
        // APFS on macOS rejects non-UTF-8 file names with EILSEQ (92); the
        // missing-path diagnostics above still cover raw-byte quoting there.
        if e.raw_os_error() == Some(92) || e.kind() == std::io::ErrorKind::InvalidInput {
            return;
        }
        panic!("create_dir failed unexpectedly: {e:?}");
    }
    fs::write(std::path::Path::new(&raw_dir).join("child"), "x").unwrap();
    let o = run_find_raw(&[
        raw_dir.as_os_str(),
        OsStr::new("-maxdepth"),
        OsStr::new("0"),
        OsStr::new("-delete"),
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        contains_bytes(&o.stderr, b"cannot delete '"),
        "stderr={:?}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(
        contains_bytes(&o.stderr, b"d_\\376': "),
        "stderr={:?}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(
        contains_bytes(&o.stderr, b"Directory not empty"),
        "stderr={:?}",
        String::from_utf8_lossy(&o.stderr)
    );
    let err_text = String::from_utf8_lossy(&o.stderr);
    assert!(!err_text.contains("os error"), "stderr={err_text}");
}

#[cfg(unix)]
#[test]
fn xargs_signal_and_255_abort_remaining_batches() {
    let script_sig = r#"if [ "$1" = a ]; then kill -TERM $$; fi; echo "ran:$1""#;
    let o = run_xargs(&s(&["-n1", "sh", "-c", script_sig, "_"]), b"a\nb\n");
    assert_eq!(o.status.code(), Some(125));
    assert!(o.stdout.is_empty(), "stdout={:?}", o.stdout);
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "xargs: sh: terminated by signal 15\n"
    );

    let script_kill = r#"if [ "$1" = a ]; then kill -KILL $$; fi; echo "ran:$1""#;
    let o = run_xargs(&s(&["-n1", "sh", "-c", script_kill, "_"]), b"a\nb\n");
    assert_eq!(o.status.code(), Some(125));
    assert!(o.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "xargs: sh: terminated by signal 9\n"
    );

    // Exit status 255 aborts immediately with status 124 and skips later batches.
    let script_255 = r#"if [ "$1" = a ]; then exit 255; fi; echo "ran:$1""#;
    let o = run_xargs(&s(&["-n1", "sh", "-c", script_255, "_"]), b"a\nb\n");
    assert_eq!(o.status.code(), Some(124));
    assert!(o.stdout.is_empty(), "stdout={:?}", o.stdout);
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "xargs: sh: exited with status 255; aborting\n"
    );

    // Any other non-zero child exit (1..254) maps to 123, and remaining
    // batches still run.
    let script_fail = r#"echo "ran:$1"; exit 4"#;
    let o = run_xargs(&s(&["-n1", "sh", "-c", script_fail, "_"]), b"a\nb\n");
    assert_eq!(o.status.code(), Some(123));
    assert_eq!(out_lines(&o), vec!["ran:a", "ran:b"]);
    assert!(o.stderr.is_empty(), "stderr={:?}", o.stderr);
}

#[cfg(unix)]
#[test]
fn xargs_spawn_failures_script_fallback_and_non_exec() {
    use std::os::unix::fs::PermissionsExt;
    let t = TempTree::new("xargsspawn");

    // A plain script without a shebang is run via /bin/sh (ENOEXEC fallback).
    let plain = t.path("plain_exec");
    fs::write(&plain, "echo xargs-fallback-ok\n").unwrap();
    fs::set_permissions(&plain, fs::Permissions::from_mode(0o755)).unwrap();
    let plain_s = plain.to_string_lossy().into_owned();
    let o = run_xargs(&s(&[&plain_s]), b"a\n");
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(String::from_utf8_lossy(&o.stdout), "xargs-fallback-ok\n");
    assert!(o.stderr.is_empty());

    // Bad interpreter: exec fails with ENOENT and xargs exits 127.
    let badshebang = t.path("badshebang.sh");
    fs::write(&badshebang, "#!/no/such/interpreter-rf\n").unwrap();
    fs::set_permissions(&badshebang, fs::Permissions::from_mode(0o755)).unwrap();
    let bad_s = badshebang.to_string_lossy().into_owned();
    let o = run_xargs(&s(&[&bad_s]), b"a\n");
    assert_eq!(o.status.code(), Some(127));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("badshebang.sh: "), "stderr={err}");
    assert!(err.contains("No such file"), "stderr={err}");
    assert!(!err.contains("os error"), "stderr={err}");

    // Non-executable command: spawn fails with EACCES and xargs exits 126.
    let noexec = t.path("noexec.sh");
    fs::write(&noexec, "#!/bin/sh\necho nope\n").unwrap();
    fs::set_permissions(&noexec, fs::Permissions::from_mode(0o644)).unwrap();
    let noexec_s = noexec.to_string_lossy().into_owned();
    let o = run_xargs(&s(&[&noexec_s]), b"a\n");
    assert_eq!(o.status.code(), Some(126));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("noexec.sh: "), "stderr={err}");
    assert!(err.contains("Permission denied"), "stderr={err}");
    assert!(!err.contains("os error"), "stderr={err}");

    // A directory cannot be executed either.
    let dir = t.path("cmd_dir");
    fs::create_dir(&dir).unwrap();
    let dir_s = dir.to_string_lossy().into_owned();
    let o = run_xargs(&s(&[&dir_s]), b"a\n");
    assert_eq!(o.status.code(), Some(126));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("cmd_dir: "), "stderr={err}");
    assert!(!err.contains("os error"), "stderr={err}");
}

#[cfg(unix)]
#[test]
fn xargs_read_error_raw_delimiters_and_raw_diagnostics() {
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let t = TempTree::new("xargsraw");

    // Reading input from a directory fails at getc; GNU treats the error as
    // EOF, so the default command still runs once with no arguments.
    let o = run_xargs(&s(&["-a", &t.root_s(), "echo"]), b"");
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(o.stdout, b"\n");
    assert!(o.stderr.is_empty());

    // A raw single-byte delimiter above 0x7f is accepted and splits input
    // correctly (GNU's x86_64 build has a signed-char bug here, but its
    // diagnostic/acceptance behavior is still byte-based).
    let sep = OsString::from_vec(vec![0xff]);
    let o = run_xargs_raw(
        &[
            OsStr::new("-d"),
            sep.as_os_str(),
            OsStr::new("-n1"),
            OsStr::new("printf"),
            OsStr::new("<%s>\n"),
        ],
        b"a\xffb\xff",
    );
    assert!(o.status.success(), "stderr={:?}", o.stderr);
    assert_eq!(o.stdout, b"<a>\n<b>\n");
    assert!(o.stderr.is_empty());

    // Invalid multi-byte delimiter diagnostics preserve the raw bytes rather
    // than turning them into U+FFFD.
    let bad_delim = OsString::from_vec(b"a\xff".to_vec());
    let o = run_xargs_raw(
        &[
            OsStr::new("-d"),
            bad_delim.as_os_str(),
            OsStr::new("-n1"),
            OsStr::new("echo"),
        ],
        b"x\n",
    );
    assert_eq!(o.status.code(), Some(1));
    assert!(
        contains_bytes(&o.stderr, b"Invalid input delimiter specification a\xff:"),
        "stderr={:?}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(!contains_bytes(&o.stderr, &[0xef, 0xbf, 0xbd]));

    // A non-UTF-8 long option name is echoed raw in the diagnostic.
    let bad_opt = OsString::from_vec(b"--zz\xff".to_vec());
    let o = run_xargs_raw(&[bad_opt.as_os_str(), OsStr::new("echo")], b"");
    assert_eq!(o.status.code(), Some(1));
    assert!(
        contains_bytes(&o.stderr, b"unrecognized option '--zz\xff'"),
        "stderr={:?}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(!contains_bytes(&o.stderr, &[0xef, 0xbf, 0xbd]));

    // A missing non-UTF-8 command name keeps its raw bytes in the spawn
    // diagnostic and maps to exit status 127.
    let mut raw_cmd = t.root_s().into_bytes();
    raw_cmd.extend_from_slice(b"/no_\xffcmd");
    let raw_cmd = OsString::from_vec(raw_cmd);
    let o = run_xargs_raw(&[raw_cmd.as_os_str()], b"a\n");
    assert_eq!(o.status.code(), Some(127));
    let mut want = b"xargs: ".to_vec();
    want.extend_from_slice(raw_cmd.as_bytes());
    want.extend_from_slice(b": ");
    assert!(
        contains_bytes(&o.stderr, &want),
        "stderr={:?}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(!contains_bytes(&o.stderr, &[0xef, 0xbf, 0xbd]));

    // -a cannot open a missing raw-byte path: GNU-style quoted diagnostic.
    let mut raw_input = t.root_s().into_bytes();
    raw_input.extend_from_slice(b"/missing_\xff");
    let raw_input = OsString::from_vec(raw_input);
    let o = run_xargs_raw(
        &[OsStr::new("-a"), raw_input.as_os_str(), OsStr::new("echo")],
        b"",
    );
    assert_eq!(o.status.code(), Some(1));
    assert!(
        contains_bytes(&o.stderr, b"Cannot open input file '"),
        "stderr={:?}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(
        contains_bytes(&o.stderr, b"missing_\\377': "),
        "stderr={:?}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(!contains_bytes(&o.stderr, &[0xef, 0xbf, 0xbd]));
}
