# rust-findutils

[![CI](https://github.com/gyy147852qq-boop/rust-findutils/actions/workflows/ci.yml/badge.svg)](https://github.com/gyy147852qq-boop/rust-findutils/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A dependency-free Rust reimplementation of GNU findutils: **`find`** and **`xargs`**, with compatible command-line semantics, expressions, exit codes and parallel execution.

- Zero runtime dependencies (`std` only), single-pass build with `cargo build --release`
- Cross-platform: Windows and Unix-like systems (Linux / macOS / WSL)
- Byte-faithful Unix path handling: non-UTF-8 file names are printed, substituted into `-exec ... {}` and passed to child processes without lossy conversion; find also keeps raw bytes for starting points, the `-files0-from` file path/entries, `-exec*` command/arguments, `-fprint*` destination file names, `-newer*`/`-samefile` reference paths, `-name`/`-iname`/`-path`/`-ipath`/`-wholename`/`-iwholename`/`-lname`/`-ilname` patterns and path/target bytes (byte-wise matching with ASCII case folding when non-UTF-8), and `-printf`/`-fprintf` format strings and octal escapes; xargs carries both input items and its own command-line arguments (`-a FILE`, `-I`, `-E`, `--process-slot-var`, COMMAND and INITIAL-ARGS) as raw bytes on Unix (default/quote tokenization, `-0`, `-d`, `-I`, `-E`, child argv, `-t` trace and `-s` accounting)
- **v0.1.21 — T1–T4 compatibility wrap-up**: completes the four-part GNU compatibility hardening pass (T1 expression/glob/regex semantics, T2 `-printf`/`-ls`/`-exec`/`-ok` formatting and diagnostics, T3 xargs tokenizer/batching/option parsing and `-files0-from`, T4 edge-case regression and differential coverage). T4 adds regression tests and GNU differential cases for non-UTF-8 diagnostics and raw bytes, `-files0-from` error/argument combinations, `-newerXY` local time/TZ/DST boundaries, and signal/exit-status/spawn failure handling, and fixes the incompatibilities those tests exposed (see Limitations and the differential suite).
- 48–50 unit tests + 53–88 end-to-end CLI tests (53 Windows, 79 macOS, 88 Linux) + a differential test script against GNU findutils (421 on GNU 4.8; 443 on GNU 4.9 in the C locale, up to 450 when birth-time probes are available)

## Prebuilt binaries

Every `v*` tag triggers the **Release** workflow, which cross-builds and attaches binaries for:

| Platform | Target triple |
| --- | --- |
| Linux x86_64 (glibc) | `x86_64-unknown-linux-gnu` |
| Linux x86_64 (static musl) | `x86_64-unknown-linux-musl` |
| Linux aarch64 | `aarch64-unknown-linux-gnu` |
| macOS Apple Silicon | `aarch64-apple-darwin` |
| macOS Intel | `x86_64-apple-darwin` |
| Windows x86_64 | `x86_64-pc-windows-msvc` |

Download the `.tar.gz` (Unix) or `.zip` (Windows) from the [Releases](https://github.com/gyy147852qq-boop/rust-findutils/releases) page; each archive contains the `find` and `xargs` binaries. The `x86_64-unknown-linux-gnu` build is produced on Ubuntu 24.04 and needs glibc ≥ 2.39; on older distributions use the static `x86_64-unknown-linux-musl` build.

## Build & Install

```bash
git clone https://github.com/gyy147852qq-boop/rust-findutils.git
cd rust-findutils
cargo build --release
# binaries:
#   target/release/find
#   target/release/xargs
cargo install --path .
```

## `find`

```text
find [-H] [-L] [-P] [-D debugopts] [-Olevel] [path...] [expression]
```

### Traversal options

| Option | Description |
| --- | --- |
| `-P` | Never follow symbolic links (default) |
| `-L` | Follow symbolic links |
| `-H` | Follow symbolic links only while processing command-line arguments |
| `-maxdepth N` / `-mindepth N` | Limit the depth of the traversal |
| `-depth` / `-d` | Process directory contents before the directory itself |
| `-xdev` / `-mount` | Do not descend into directories on other filesystems |
| `-follow` | Deprecated form of `-L` |
| `-ignore_readdir_race` | Do not report errors for files that vanish during traversal |
| `-daystart` | Measure `-mtime`/`-atime`/`-ctime`/`-mmin`/`-amin`/`-cmin` from local midnight (GNU timestamp-window semantics) |
| `-files0-from FILE` | Read NUL-separated starting points from `FILE` (`-` means stdin); an empty list yields zero roots, unreadable/missing lists are fatal, zero-length records are diagnosed with their 1-based record number while other records continue (final exit status 1), and command-line path operands cannot be combined with it; with `-ok`/`-okdir`, stdin cannot be sourced from `-` or the same file as `FILE` |

### Tests (predicates)

| Predicate | Description |
| --- | --- |
| `-name PATTERN` / `-iname PATTERN` | Match the basename against a shell wildcard (`* ? [...]`, `[!...]`, `\`) |
| `-path PATTERN` / `-ipath` / `-wholename` / `-iwholename` | Match the whole path (`*` crosses `/`) |
| `-lname PATTERN` / `-ilname` | Match the target of a symbolic link |
| `-regex PATTERN` / `-iregex` | Whole-path regular expression match; default syntax is GNU Emacs regex, configurable with `-regextype` (see Limitations) |
| `-regextype TYPE` | Positional option: select regex syntax for subsequent `-regex`/`-iregex` tests. Accepts GNU type names mapped to Emacs (`findutils-default`, `emacs`), Basic (`posix-basic`, `posix-minimal-basic`, `grep`, `sed`, `ed`) and Extended (`posix-extended`, `posix-egrep`, `egrep`, `awk`, `gnu-awk`, `posix-awk`) syntax families |
| `-type c` / `-xtype c` | File type: `f` file, `d` dir, `l` symlink, `b` block, `c` char, `p` FIFO, `s` socket, `D` door |
| `-size [+-]N[cwbkMG]` | Size in bytes `c`, 2-byte words `w`, 512-byte blocks `b`, KiB `k`, MiB `M`, GiB `G` |
| `-mtime N` / `-atime` / `-ctime` | Modification / access / status-change time in 24h periods (`+N`, `-N`, `N`); `N` may be fractional (e.g. `1.5`), following GNU's exact-timestamp window model |
| `-mmin N` / `-amin` / `-cmin` | Same, in minutes; fractional values supported |
| `-used N` | Access time relative to status-change time in 24h periods (`+N`, `-N`, `N`, fractional allowed); never matches when atime is older than ctime |
| `-newer FILE` / `-anewer` / `-cnewer` | Modification / access / change time newer than `FILE`'s modification time (sub-second precision) |
| `-newerXY REF` | `X` is the timestamp compared (`a` access, `B` birth/creation, `c` change, `m` modify); `Y` is `a`/`B`/`c`/`m` (reference file timestamp) or `t` (parse `REF` as a date/time instead of a file). Supported date forms include ISO `YYYY-MM-DD`, `YYYY/MM/DD`, US `MM/DD/YYYY`, compact `YYYYMMDD`, month names (`Jan 2 2020`, `2 Jan 2020`, `January 2, 2020`, `02-Jan-2020`, plus GNU's month-leading forms `Jan 2 20` / `Jan 2, 20`), optional times (including bare hour/HHMM and `noon`/`midnight`), `am`/`pm`, fractional seconds, timezone names/offsets (date-only numeric offsets such as `2020-01-02 +0800` are accepted as an extension), `@EPOCH[.frac]`, time-only `HH:MM[:SS]`, and GNU-style relative times (`now`/`today`/`yesterday`/`tomorrow`/`noon`/`midnight`, optional time or shifts, `N units [ago]`, `next`/`last <unit\|weekday>`, weekday names with optional times). Wall-clock local times that fall inside a spring-forward DST gap are rejected as unparseable (matching GNU); ambiguous fall-back times resolve to their first occurrence. See Limitations |
| `-uid N` / `-gid N` | Numeric owner / group id with comparison prefixes |
| `-user NAME` / `-group NAME` | Match owner / group by name (from `/etc/passwd` / `/etc/group`) or numeric id; unknown names are an error |
| `-nouser` / `-nogroup` | True when the file's uid / gid has no entry in `/etc/passwd` / `/etc/group` |
| `-fstype TYPE` | Match the filesystem type of the file (Linux: from `/proc/self/mountinfo`; `unknown` when not listed) |
| `-perm [-/]MODE` | Permission bits: octal (`644`) or symbolic (`u=rw,g=r,o=r`, `-u+w`, `/g+w`, `a=r`, `u+s`, `+t`, multiple ops per clause, class copies such as `u=rw,g=r,o=g` and `u=rw,g=u`, directory-aware `X`); `-MODE` all bits set, `/MODE` any bit set; the obsolete `+MODE` spelling is rejected as in GNU findutils 4.9 |
| `-links [+-]N` | Hard link count (Unix) |
| `-inum [+-]N` / `-samefile FILE` | Inode number / same inode (Unix) |
| `-readable` / `-writable` / `-executable` | Permission checks |
| `-empty` | Empty regular file or empty directory |
| `-true` / `-false` | Constant results |

### Actions

| Action | Description |
| --- | --- |
| `-print` / `-print0` | Print path followed by newline / NUL (default action when no other action is given) |
| `-printf FORMAT` | Formatted output: `%p %f %h %P %s %m %M %y %Y %l %d %i %n %u %g %U %G %b %k %D %F %H %S %a %c %t %Z`, `%T*` (also `%A*`/`%C*`/`%B*`): `@ + c s R r I l p k M S d e m Y y b B h j a u w U W V G g D x X z Z F T n t %`, escapes `\a \b \f \n \r \t \v \\`, octal `\NNN` (emitted as one raw byte, truncated modulo 256), `\c`; on Unix the format string and literal bytes are copied from raw argv bytes; supports printf-style flags/width/precision such as `%10s`, `%-10f`, `%.3f`, `%06d`, `%+d`, `%#m`, `%8S`. `%u`/`%g` print owner/group names, `%U`/`%G` numeric ids, `%D` device number, `%F` filesystem type, `%H` the starting point, `%S` sparseness (`blocks*512/size`, C `%g` formatting); time directives use local time, C-locale names/formats (matching GNU findutils 4.9.x in a C/C.UTF-8 locale) and GNU's 10-digit fractional seconds; `%B*` prints the file birth time (empty when the filesystem does not report one) |
| `-fprint FILE` / `-fprint0 FILE` / `-fprintf FILE FORMAT` | Write results to a file (truncated on first write) |
| `-ls` | `ls -dils`-style listing with GNU column layout: inode, 1K blocks from `st_blocks`, mode, links, owner/group names, size (or `major, minor` for character/block devices), local timestamp (HH:MM for mtimes within 6×30 days in the past and up to one hour in the future, year otherwise) and path; columns widen as values overflow them, shared with `-fls`; followed symlinks (`-L`/`-H` args) list the target without ` -> ` |
| `-fls FILE` | Write the same `-ls`-style listing to `FILE` instead of stdout (truncated on first write); write/open failures are reported as `find: 'FILE': REASON` and set exit status 1 |
| `-delete` | Delete matched entries (implies `-depth`; non-empty directories are reported as errors) |
| `-exec CMD ... \;` | Run command once per matched file, replacing every occurrence of `{}` |
| `-exec CMD ... {} +` | Run command once with as many matched files as possible appended at `{}` (batched, ~100 KB cap) |
| `-execdir` / `-ok` / `-okdir` | Same as `-exec`, running in the file's directory with `./basename`; `-ok*` prompts `< COMMAND ... PATHNAME > ? ` on stderr and reads answers from stdin (first character `y`/`Y`; the child gets `/dev/null` on stdin, while `-exec` inherits find's stdin); like GNU find, `{} +` is only accepted for `-exec`/`-execdir`, and `-execdir` refuses to run when `PATH` contains `.`, an empty entry or a relative path |
| `-prune` | Do not descend into the current directory (no-op under `-depth`) |
| `-quit` | Stop expression evaluation and traversal immediately (suppresses the implicit `-print` and any following predicates; exit status stays 0 unless an earlier error occurred) |

### Operators

`( expr )`, `! expr` / `-not expr`, `expr1 expr2` (implicit `-and` / `-a`), `expr1 -o expr2` (`-or`), `expr1 , expr2` (comma: evaluate both, result of the right side).

### Exit status

`0` success, `1` an error occurred (missing path, permission failure, unknown predicate, output write failure, failed `-exec ... {} +` batch, `-delete` failure, `-files0-from` zero-length record, etc.). As with GNU findutils 4.8, a failing or unspawnable single `-exec ... \;`/`-execdir`/`-ok` command makes the action false but does not change find's exit status (its diagnostic is still printed), and a child killed by a signal is reported as `find: 'CMD' terminated by signal N`. Executable plain-text files without a shebang (ENOEXEC) are retried through `/bin/sh` with the original argv, matching GNU's `execvp` fallback. File-name diagnostics quote raw path bytes in GNU's C-locale style (`'...'`, `\377`, `\n`) rather than lossy text.

## `xargs`

```text
xargs [OPTION]... COMMAND [INITIAL-ARGS]...
```

| Option | Description |
| --- | --- |
| `-0`, `--null` | Items are separated by NUL bytes, quotes/backslashes are literal |
| `-a FILE`, `--arg-file=FILE` | Read items from `FILE` instead of stdin (`-` means stdin) |
| `-d DELIM`, `--delimiter=DELIM` | Single-character item delimiter, or a backslash escape: C escapes (`\a \b \f \n \r \t \v \\`), octal (`\0`, `\101`) or `\x` hex (`\x3a`); invalid escapes, over-range values and trailing characters are fatal with GNU's wording |
| `-E END` / `-e[END]` / `--eof[=END]` | Logical end-of-file string; matching item and everything after it is ignored (including later malformed input); ignored with a warning when `-0`/`-d` is used |
| `-I R`, `--replace[=R]` / `-i[R]` | Replace occurrences of `R` (default `{}`) in initial args; one physical input line per command, preserving internal/trailing whitespace and stripping leading whitespace and quote delimiters; no command is run when there is no non-blank input line |
| `-L N`, `--max-lines[=N]` / `-l[N]` | Use at most `N` logical input lines per command (a physical line ending in space/tab continues onto the next line); bare `-l`/`--max-lines` means `1`; implies `-x` |
| `-n N`, `--max-args=N` | Use at most `N` arguments per command |
| `-P N`, `--max-procs=N` | Run up to `N` processes in parallel (`0` = as many as possible) |
| `--process-slot-var=NAME` | Set `NAME` in each child to a per-worker slot id (0, 1, ...); a name containing `=` is rejected (``option --process-slot-var may not be set to a value which includes `='``) and an empty name fails with `failed to unset environment variable : Invalid argument` |
| `-o`, `--open-tty` | Reopen stdin as `/dev/tty` (`CONIN$` on Windows) in the child command |
| `-p`, `--interactive` | Prompt before running each command |
| `-r`, `--no-run-if-empty` | Do not run the command if the input is empty |
| `-s N`, `--max-chars=N` | Limit the command line to `N` bytes including NUL separators (default 128 KiB); values `< 1` or above the system maximum warn and clamp instead of aborting |
| `-x`, `--exit` | Fail with `argument list too long` instead of splitting batches when the `-s` limit is exceeded; only has an effect together with `-n` or `-L`/`-I` (which imply it) |
| `-t`, `--verbose` | Print each command to stderr before running it |
| `--show-limits` | Print environment size, POSIX `ARG_MAX` bounds, buffer size and maximum parallelism to stderr, then continue running normally |
| `--help`, `--version` | Informational output |

Default command is `echo`. Input tokenization follows GNU xargs: whitespace-separated, with single/double quotes and backslash escapes (backslashes inside quotes are literal; a trailing backslash at EOF is dropped; an escaped newline is kept inside the argument; CR is an ordinary character). NUL bytes in default/replace mode trigger a one-time warning and truncate the affected item; `-d` truncates items at embedded NULs silently. An unmatched quote is an error after already-completed arguments have been executed. `-I`/`--replace` substitutes only inside INITIAL-ARGS, never the COMMAND name; an empty replacement string matches GNU (no input lines means no error, INITIAL-ARGS present fails with `command too long`, and no INITIAL-ARGS runs the bare command once per input line). A following `-n1` after `-I{}` (or `-i`) is silently ignored, keeping replace mode as GNU does. Short options may be clustered (`-0rt`, `-rn2`, `-I{}`). GNU `getopt_long` unambiguous long-option abbreviations are accepted (for example `--max-a=2`, `--verb`, `--repl`); ambiguous prefixes are rejected with GNU's `option '...' is ambiguous; possibilities: ...` list (in GNU's `--max-lines --max-args --max-chars --max-procs` order), and unknown options, missing/forbidden option arguments and invalid or out-of-range numbers reproduce GNU's wording plus the `Try 'xargs --help' for more information.` hint (`invalid number "X" for -n option`, `value 0 for -n option should be >= 1`, `value X for -n option should be <= 2147483647`, `-P` accepts `0`–`2147483647`; leading whitespace and an optional `+` sign are accepted; `-s` below `1` or above the system limit only warns and clamps). The diagnostic label for `-l`/`--max-lines` errors is `-l`, and warnings name the previous option as GNU does (`--max-lines` after `-L`, `--max-lines/-l` after `-l`/`--max-lines`). Optional arguments for `--eof[=END]`, `--replace[=R]`, `-l[N]` and `--max-lines[=N]` are only taken when attached (`--eof=END`, `--replace=R`, `-l3`, `--max-lines=2`): bare `--eof`/`--replace`/`-l`/`--max-lines` leave the next argv as COMMAND and use their defaults (no EOF string, `{}`, one line), and a trailing `l` in a short-option cluster such as `-rl` also defaults to one line. `-I`/`-i`, `-n` and `-L`/`-l`/`--max-lines` are mutually exclusive: the last one given wins and a GNU-style warning is printed to stderr naming the offending previous option and the new one. `-E` combined with `-0`/`-d` prints GNU's `the -E option has no effect if -0 or -d is used.` warning. Size limits and batch boundaries follow GNU's `buildcmd`: the `-s` budget counts the command name and every argument as bytes plus one NUL byte; when the next argument would overflow, the pending batch is run and a new one starts. With `-x` (or `-L`/`-I`, which imply exit-if-size) the overflow becomes a fatal `argument list too long`; an argument that cannot fit even into an empty batch reports `cannot fit single argument within argument list size limit`; an input item longer than the `-s`-derived read buffer reports `argument line too long` (completed batches still run first unless exit-if-size is active); replace-mode expansion reports `argument list too long` or `command too long` for oversized expanded command lines. `-s` above the POSIX maximum is clamped with a warning (`value ... for -s option should be <= ...`) and execution continues. `--show-limits` prints environment size, POSIX `ARG_MAX` bounds, buffer size and maximum parallelism. Missing `-a` files, child spawn failures and `-o`/`-p` terminal errors print the raw OS message without Rust's `(os error N)` suffix. An invocation killed by a signal prints `xargs: PROG: terminated by signal N` and exits 125; an invocation exiting with status 255 prints `xargs: PROG: exited with status 255; aborting` and exits 124. Both statuses (as well as spawn failures 126/127) stop remaining batches in sequential mode and signal parallel workers to stop. Read errors on the input source (for example `-a DIRECTORY` or a directory on stdin) are treated as EOF like GNU. Executable plain-text files without a shebang are retried through `/bin/sh` (ENOEXEC). `-d` accepts any single raw byte delimiter on Unix; diagnostics for non-UTF-8 arguments (option names, delimiters, `-a` paths and COMMAND) preserve raw bytes (with GNU C-locale quoting for `-a` paths) instead of replacing them with U+FFFD. `-t`/`-p` echo commands using GNU's shell-escape quoting (single/double quotes, `$'...'` escapes for control characters and invalid UTF-8 bytes, and `?`-prompts for `-p`). On Unix, input items and xargs's own argv are carried as raw bytes end-to-end (including `-a FILE`, the `-I` replacement pattern, `-E` matching, `--process-slot-var`, COMMAND/INITIAL-ARGS, `-0`/`-d`, child argv, trace quoting and `-s` accounting), so non-UTF-8 file names from `find -print0` and non-UTF-8 CLI arguments survive; on Windows child argv is Unicode and non-UTF-8 input bytes are converted lossily. If environment variables alone exhaust `ARG_MAX`, xargs reports `environment is too large for exec` and exits 1.

### Exit status

| Code | Meaning |
| --- | --- |
| `0` | Success |
| `123` | Any invocation of COMMAND exited with status 1–125 (remaining batches still run) |
| `124` | An invocation exited with status 255 (aborts immediately, skipping later batches) |
| `125` | COMMAND was killed by a signal (reports the signal number and aborts) |
| `126` | COMMAND could not be run (for example not executable or a directory) |
| `127` | COMMAND was not found |
| `1` | Any other error (usage, bad input, line too long) |

## Examples

```bash
# Find Rust sources modified in the last day and count lines per file
find . -name '*.rs' -mtime -1 -exec wc -l {} +

# Prune target directories while searching
find . -name target -prune -o -type f -name '*.rs' -print

# Safely handle arbitrary file names
find . -type f -print0 | xargs -0 -P 4 -n 20 gzip

# Batch with line-level replacement
find . -name '*.txt' | xargs -I {} sh -c 'echo "== {}"; head -1 "{}"'

# Delete files bottom-up
find ./build -name '*.o' -delete
```

## Testing

```bash
cargo test              # 48–50 unit tests + CLI tests: 53 on Windows, 79 on macOS, 88 on Linux
bash scripts/compare-gnu.sh   # differential test against GNU findutils (421 on GNU 4.8; 443 on GNU 4.9 in the C locale, up to 450 with birth-time probes)
cargo test --target x86_64-unknown-linux-musl   # static-musl build is also exercised in CI
```

The differential script builds a fixture tree, runs the same command lines through GNU `find`/`xargs` and through this crate, and diffs stdout, stderr (for diagnostic cases), and exit codes. `-files0-from` cases are skipped automatically on GNU findutils 4.8 (the option was added in 4.9); birth-time cases are probed at runtime.

## Limitations / Differences from GNU findutils

- `-regex` / `-iregex` use the built-in regex engine. It matches GNU's default Emacs syntax (`+ ? *` bare operators; `\(...\)`, `\|` escaped grouping/alternation; braces are literal, as in GNU findutils) and maps all GNU `-regextype` names to Emacs, Basic or Extended syntax. Supported across those syntax families: bracket ranges, POSIX classes (`[[:digit:]]`, `[[:^alpha:]]`), Extended `{m,n}` / Basic `\{m,n\}` interval quantifiers, `\d \w \s` escapes, backreferences `\1`–`\9` (undefined, forward, or cross-alternation-branch references fail compilation with GNU's `Invalid back reference`), word-boundary assertions (`\b`, `\B`, `\<`, `\>`), and single-character collating symbols / equivalence classes (`[[.x.]]`, `[[=x=]]`, collating ranges such as `[[.a.]-[.z.]]`; multi-character names fail with `Invalid collation character` and equivalence classes cannot be range endpoints, matching GNU in the C locale). Remaining gap: locale-dependent POSIX classes and multi-character collating elements outside the C locale (classes use the C locale ASCII set). Version 0.1.4 and earlier treated `-regex` as extended syntax by default; 0.1.5 follows GNU's Emacs default, so use `-regextype posix-extended` for bare `(...)`/`(...|...)`/`{m,n}` patterns.
- `-user NAME` / `-group NAME` and `-nouser` / `-nogroup` read `/etc/passwd` and `/etc/group` directly (no NSS/LDAP/OpenDirectory lookup) in this zero-dependency build, so accounts that exist only in a directory service are not resolved; on non-Unix platforms they never match.
- `-perm` on Windows approximates mode bits from the read-only flag (files `444`/`666`, directories `777`).
- `-printf` time directives (`%a %c %t %T* %A* %C* %B*`) always use English C-locale names and formats; GNU findutils 4.9.x formats `%Tx`/`%TX`/`%Tc` with the active locale's `strftime` data instead.
- `-newerXY` with `Y=t` implements the common GNU `parse_datetime` forms listed above (`YYYY-MM-DD`, `YY-MM-DD`, `YYYY/MM/DD`, `MM/DD/YYYY`, `MM/DD/YY`, `YYYYMMDD`, month names, `am`/`pm`, bare hour/HHMM times, timezone abbreviations/offsets, relative units, `next`/`last`, weekdays) rather than the full grammar. Exactly two-digit years use the POSIX 69/68 pivot in numeric, day-month and comma-year forms; month-leading dates follow GNU's reading (`Jan 2 20` is Jan 2 of the current year at 20:00, `Jan 2, 20` is 2020, `Jan 2 202` is year 202); relative months/years apply calendar arithmetic (day overflow normalizes into the next month, local clock preserved), days/weeks/fortnights shift calendar dates, and hours/minutes/seconds add elapsed time, matching GNU's grouping and DST handling. Wall-clock local times inside a spring-forward DST gap (for example `2021-03-14 02:30` in `America/New_York`) are rejected with GNU's `I cannot figure out how to interpret ...` error and exit status 1; ambiguous fall-back wall-clock times resolve to their first occurrence (matching GNU's `mktime` choice). Extensions beyond GNU (GNU findutils 4.8 rejects them): `noon`/`midnight` keywords (today 12:00 / 00:00 local, also accepted after explicit dates and relative bases, with optional timezone) and date-only explicit numeric offsets (`2020-01-02 +0800` = midnight in that zone). Not supported: locale-specific month/day names, non-Gregorian calendars, and GNU's mixed absolute-date-plus-relative-shift forms (such as `2020-01-02 + 1 day` or `2020-01-02 1 day ago`). Unparseable dates are an error, as with GNU find.
- `-fstype` resolves the filesystem type on Linux via `/proc/self/mountinfo` (by device major:minor); other platforms, and devices not listed there, report `unknown` in `%F`; `-fstype` never matches an undetermined filesystem (even the literal `unknown`), matching GNU find.
- `-printf` supports the directives listed above; GNU's other floating-point/scientific conversions are not implemented. `%Z` queries the SELinux context through the `security.selinux` extended attribute (`lgetxattr`/`getxattr` on Linux, honouring `-P`/`-L`/`-H` and GNU's link fallback); when the lookup fails (for example on an unlabeled filesystem, or on non-Linux platforms where GNU's stub fails with `ENOTSUP` on every file) it expands to the empty string, prints `find: getfilecon failed: 'PATH': REASON` to stderr and sets exit status 1, matching GNU findutils built with libselinux. Width/precision/flags follow C `printf` semantics for integer, string and `%S` directives. Format strings are validated once at parse time with GNU-style diagnostics: unrecognized `\` escapes and `%` directives warn and print literally (preserving modifier prefixes), missing `%T`/`%A`/`%C`/`%B` subcharacters warn and print literally, unknown time subcharacters print `%<sub>` with width/flags applied, and a trailing `%` (or modifiers with no directive) is a fatal error with exit status 1.
- `-ls`/`-fls` follow GNU's `listfile.c`: column widths start at GNU's defaults (inode 9, 1K blocks 6, links 3, owner/group 8, major/minor 3, size 8) and widen when a value overflows, shared across both actions for the whole run; character/block devices print `major, minor` decoded from `st_rdev` in place of the size; timestamps use the process start time with GNU's 6×30-day window and one-hour future slop; a followed symlink (`-L`, or a command-line argument under `-H`) lists the target without ` -> target`. Block counts on Unix come from `st_blocks` (`%b` = 512-byte blocks, `%k` = 1K blocks) and fall back to size-rounded-up blocks on non-Unix platforms. Output errors are diagnosed GNU-style: stdout failures print `find: 'standard output': REASON` followed by `find: write error` at exit, and destination failures print `find: 'FILE': REASON` once; all set exit status 1.
- On Unix, `-print`, `-print0`, `-printf`, `-ls`, `-fls`, `-fprint*`, `-exec*` and `-delete` operate on raw path bytes, so non-UTF-8 file names survive round trips; starting points from argv and the `-files0-from` file path/entries are also kept as raw bytes. `-exec*` command paths and arguments (with raw `{}` substitution), `-fprint*`/`-fls` destination file names, `-printf`/`-fprintf` format strings (literal bytes copied verbatim, octal escapes emitted as one raw byte), and `-newer*`/`-samefile` reference file paths keep raw argv bytes as well. Matching for `-name`/`-iname`/`-path`/`-ipath`/`-wholename`/`-iwholename`/`-lname`/`-ilname` operates on raw pattern and path/target bytes (valid UTF-8 pairs keep Unicode character matching; non-UTF-8 data falls back to byte-wise matching with ASCII case folding). File-name diagnostics (missing roots, traversal errors, `-delete` failures, `-files0-from` messages, and xargs `-a`/spawn diagnostics) quote raw bytes in GNU's C-locale style (`\377`, `\n`) instead of a lossy UTF-8 view. `-regex`/`-iregex` patterns and matching, ordering, and remaining command-line arguments still use a lossy UTF-8 view.
- On x86_64 GNU findutils builds, `xargs -d` stores the delimiter in a signed `char`, so a single-byte delimiter in the range `0x80`–`0xff` fails to split input (the whole input becomes one item); this crate treats the delimiter as an unsigned byte and splits normally while matching GNU's acceptance and raw-byte diagnostics. GNU's `-files0-from` was added in 4.9; the differential suite probes for it and skips those cases on 4.8.
- `-ok`/`-okdir` follow GNU 4.8: the prompt is `< COMMAND ... PATHNAME > ? ` (command word as written, pathname as traversed) and answers are read from standard input using gnulib `yesno`/`rpmatch` semantics in the C locale (any line whose first character is `y` or `Y` accepts, so `yes` is accepted and a leading space is not); the child's stdin is `/dev/null` for `-ok*` while `-exec*` inherits find's stdin, and the `{} +` terminator is a parse error (`missing argument to \`-ok'`) for `-ok`/`-okdir`. xargs `-p` prints GNU's `failed to open ... for reading` error and exits 1 when the terminal cannot be opened (after printing the pending command line, matching GNU's stderr). Error diagnostics use GNU's ASCII C-locale quoting (`'...'`) with the raw OS message text (no Rust `(os error N)` suffix).
- `-O` optimization levels and `-D` debug options are accepted and ignored.
- xargs `-s` accounting and batching follow GNU `buildcmd` byte accounting (command and each argument counted as bytes + NUL) and the `-s`-derived tokenizer read budget; `--show-limits` and `-s` clamping use the system `ARG_MAX` minus the environment size and 2048-byte headroom. The differential suite covers the boundary/error ordering against GNU 4.8; exotic argument-size combinations outside it may still split differently.
- On Windows, xargs command-line arguments and input items are Unicode; any non-Unicode bytes are converted lossily (Unix keeps raw bytes end-to-end).
- xargs `-o` opens `/dev/tty` (`CONIN$` on Windows) in the child; when no controlling terminal is available it prints an error and exits 1 instead of aborting like GNU.
- Birth-time (`B`) support relies on the platform metadata API (`statx`/`st_birthtime`/Win32 creation time). When the filesystem does not report a birth time, `%B` prints nothing (GNU 4.9's `%B@` emits a degenerate negative timestamp), `-newerXY` with `X=B` does not match, and a reference file with `Y=B` is an error.

## License

MIT — see [LICENSE](LICENSE).