# rust-findutils

[![CI](https://github.com/gyy147852qq-boop/rust-findutils/actions/workflows/ci.yml/badge.svg)](https://github.com/gyy147852qq-boop/rust-findutils/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A dependency-free Rust reimplementation of GNU findutils: **`find`** and **`xargs`**, with compatible command-line semantics, expressions, exit codes and parallel execution.

- Zero runtime dependencies (`std` only), single-pass build with `cargo build --release`
- Cross-platform: Windows and Unix-like systems (Linux / macOS / WSL)
- Byte-faithful Unix path handling: non-UTF-8 file names are printed, substituted into `-exec ... {}` and passed to child processes without lossy conversion
- 18 unit tests + 26–34 end-to-end CLI tests + a differential test script against GNU findutils (75+ cases)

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
| `-daystart` | Measure `-mtime`/`-atime`/`-ctime` from the start of today (UTC approximation) |
| `-files0-from FILE` | Read NUL-separated starting points from `FILE` (`-` means stdin) |

### Tests (predicates)

| Predicate | Description |
| --- | --- |
| `-name PATTERN` / `-iname PATTERN` | Match the basename against a shell wildcard (`* ? [...]`, `[!...]`, `\`) |
| `-path PATTERN` / `-ipath` / `-wholename` / `-iwholename` | Match the whole path (`*` crosses `/`) |
| `-lname PATTERN` / `-ilname` | Match the target of a symbolic link |
| `-regex PATTERN` / `-iregex` | Whole-path regular expression match (ERE subset, see Limitations) |
| `-type c` / `-xtype c` | File type: `f` file, `d` dir, `l` symlink, `b` block, `c` char, `p` FIFO, `s` socket, `D` door |
| `-size [+-]N[cwbkMG]` | Size in bytes `c`, 2-byte words `w`, 512-byte blocks `b`, KiB `k`, MiB `M`, GiB `G` |
| `-mtime N` / `-atime` / `-ctime` | Modification / access / status-change time in 24h periods (`+N`, `-N`, `N`) |
| `-mmin N` / `-amin` / `-cmin` | Same, in minutes |
| `-newer FILE` / `-anewer` / `-cnewer` | Modification / access / change time newer than `FILE` (sub-second precision) |
| `-uid N` / `-gid N` | Numeric owner / group id with comparison prefixes |
| `-user NAME` / `-group NAME` | Match owner / group by name (from `/etc/passwd` / `/etc/group`) or numeric id; unknown names are an error |
| `-nouser` / `-nogroup` | True when the file's uid / gid has no entry in `/etc/passwd` / `/etc/group` |
| `-fstype TYPE` | Match the filesystem type of the file (Linux: from `/proc/self/mountinfo`; `unknown` when not listed) |
| `-perm [-/]MODE` | Permission bits (octal): exact, `-MODE` all bits set, `/MODE` any bit set |
| `-links [+-]N` | Hard link count (Unix) |
| `-inum [+-]N` / `-samefile FILE` | Inode number / same inode (Unix) |
| `-readable` / `-writable` / `-executable` | Permission checks |
| `-empty` | Empty regular file or empty directory |
| `-true` / `-false` | Constant results |

### Actions

| Action | Description |
| --- | --- |
| `-print` / `-print0` | Print path followed by newline / NUL (default action when no other action is given) |
| `-printf FORMAT` | Formatted output: `%p %f %h %P %s %m %M %y %Y %l %d %i %n %u %g %U %G %b %k %D %F %H %S`, `%T@ %TY %Tm %Td %TH %TM %TS %Ta %Tb %Tj %TF %TT` (also `%A*`/`%C*`), escapes `\n \t \0 \xHH`/octal, `\c`; supports printf-style flags/width/precision such as `%10s`, `%-10f`, `%.3f`, `%06d`, `%+d`, `%#m`, `%8S`. `%u`/`%g` print owner/group names, `%U`/`%G` numeric ids, `%D` device number, `%F` filesystem type, `%H` the starting point, `%S` sparseness (`blocks*512/size`, C `%g` formatting) |
| `-fprint FILE` / `-fprint0 FILE` / `-fprintf FILE FORMAT` | Write results to a file (truncated on first write) |
| `-ls` | `ls -dils`-style listing with GNU column layout: inode, 1K blocks from `st_blocks`, mode, links, owner/group names, size, timestamp and path |
| `-delete` | Delete matched entries (implies `-depth`; non-empty directories are reported as errors) |
| `-exec CMD ... \;` | Run command once per matched file, replacing every occurrence of `{}` |
| `-exec CMD ... {} +` | Run command once with as many matched files as possible appended at `{}` (batched, ~100 KB cap) |
| `-execdir` / `-ok` / `-okdir` | Same as `-exec`, running in the file's directory with `./basename`; `-ok*` asks for confirmation; like GNU find, `-execdir` refuses to run when `PATH` contains `.`, an empty entry or a relative path |
| `-prune` | Do not descend into the current directory (no-op under `-depth`) |
| `-quit` | Stop traversal immediately (exit status 0) |

### Operators

`( expr )`, `! expr` / `-not expr`, `expr1 expr2` (implicit `-and` / `-a`), `expr1 -o expr2` (`-or`), `expr1 , expr2` (comma: evaluate both, result of the right side).

### Exit status

`0` success, `1` an error occurred (missing path, permission failure, unknown predicate, failed `-exec` command, etc.).

## `xargs`

```text
xargs [OPTION]... COMMAND [INITIAL-ARGS]...
```

| Option | Description |
| --- | --- |
| `-0`, `--null` | Items are separated by NUL bytes, quotes/backslashes are literal |
| `-a FILE`, `--arg-file=FILE` | Read items from `FILE` instead of stdin |
| `-d DELIM`, `--delimiter=DELIM` | Single-character (or `\xHH` / `\n` / `\t` / `\0`) item delimiter |
| `-E END` / `-e[END]` | Logical end-of-file string; matching item and everything after it is ignored |
| `-I R`, `--replace[=R]` / `-i[R]` | Replace occurrences of `R` (default `{}`) in initial args; one input line per command |
| `-L N`, `--max-lines=N` / `-l[N]` | Use at most `N` logical input lines per command |
| `-n N`, `--max-args=N` | Use at most `N` arguments per command |
| `-P N`, `--max-procs=N` | Run up to `N` processes in parallel |
| `-p`, `--interactive` | Prompt before running each command |
| `-r`, `--no-run-if-empty` | Do not run the command if the input is empty |
| `-s N`, `--max-chars=N` | Limit the command line to `N` characters (default 128 KiB) |
| `-x`, `--exit` | Exit with an error if the `-s` limit would be exceeded |
| `-t`, `--verbose` | Print each command to stderr before running it |
| `--show-limits`, `--help`, `--version` | Informational output |

Default command is `echo`. Input tokenization follows GNU xargs: whitespace-separated, with single quotes, double quotes and backslash escapes; an unmatched quote is an error.

### Exit status

| Code | Meaning |
| --- | --- |
| `0` | Success |
| `123` | Any invocation of COMMAND exited with status 1–125 |
| `124` | An invocation exited with status 255 (processing stops) |
| `125` | COMMAND was killed by a signal |
| `126` | COMMAND could not be run |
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
cargo test              # 18 unit tests + CLI tests: 26 on Windows, 32 on macOS, 34 on Linux
bash scripts/compare-gnu.sh   # differential test against GNU findutils (Linux/macOS/WSL/Git-Bash)
```

The differential script builds a fixture tree, runs the same command lines through GNU `find`/`xargs` and through this crate, and diffs stdout and exit codes.

## Limitations / Differences from GNU findutils

- `-regex` / `-iregex` use a built-in extended-regex subset (`. ^ $ * + ? | () [] [^] \d \w \s`), not the full Emacs regex syntax GNU find uses by default.
- `-user NAME` / `-group NAME` and `-nouser` / `-nogroup` read `/etc/passwd` and `/etc/group` directly (no NSS/LDAP/OpenDirectory lookup) in this zero-dependency build, so accounts that exist only in a directory service are not resolved; on non-Unix platforms they never match.
- `-perm` on Windows approximates mode bits from the read-only flag (files `444`/`666`, directories `777`).
- `-daystart` truncates the current time to the UTC day boundary instead of local midnight.
- `-fstype` resolves the filesystem type on Linux via `/proc/self/mountinfo` (by device major:minor); other platforms, and devices not listed there, report `unknown`.
- `-printf` supports the directives listed above; GNU's other floating-point/scientific conversions and `%Z` are not implemented. Width/precision/flags follow C `printf` semantics for integer, string and `%S` directives.
- `-ls` prints a GNU-sized `ls -dils` line with owner/group names, but timestamps are UTC (no local timezone database), whereas GNU `-ls` shows local time. Block counts on Unix come from `st_blocks` (`%b` = 512-byte blocks, `%k` = 1K blocks), and fall back to size-rounded-up blocks on non-Unix platforms.
- On Unix, `-print`, `-print0`, `-printf`, `-ls`, `-fprint*`, `-exec*` and `-delete` operate on raw path bytes, so non-UTF-8 file names survive round trips; pattern matching (`-name`, `-path`, `-regex`, ...) and ordering still use a lossy UTF-8 view, and non-UTF-8 *command-line arguments* (starting points, patterns) are converted lossily at startup.
- `-ok`/`-okdir`/`-p` read confirmation from the terminal (`/dev/tty` / `CONIN$`), falling back to "no" when unavailable.
- `-O` optimization levels and `-D` debug options are accepted and ignored.
- xargs `-s` accounting is a byte-count approximation of GNU's `execvp` `ARG_MAX` accounting; it is deterministic but may split batches slightly differently.

## License

MIT — see [LICENSE](LICENSE).