#!/usr/bin/env bash
# Differential test: compare this crate's find/xargs against GNU findutils
# on the same fixture tree. Intended for Linux / macOS / WSL / Git-Bash.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 1
BIN="$ROOT/target/debug"
if [ -x "$BIN/find.exe" ]; then
  RF_FIND="$BIN/find.exe"
  RF_XARGS="$BIN/xargs.exe"
else
  RF_FIND="$BIN/find"
  RF_XARGS="$BIN/xargs"
fi
if [ ! -x "$RF_FIND" ] || [ ! -x "$RF_XARGS" ]; then
  cargo build --quiet || exit 1
fi

# Locate GNU find/xargs (skip Windows' built-in find.exe which is not findutils).
GNU_FIND=""
GNU_XARGS=""
for cand in find /usr/bin/find /bin/find "/c/Program Files/Git/usr/bin/find.exe"; do
  if command -v "$cand" >/dev/null 2>&1 || [ -x "$cand" ]; then
    if "$cand" --version 2>/dev/null | grep -q "GNU findutils"; then
      GNU_FIND="$cand"
      break
    fi
  fi
done
for cand in xargs /usr/bin/xargs /bin/xargs "/c/Program Files/Git/usr/bin/xargs.exe"; do
  if command -v "$cand" >/dev/null 2>&1 || [ -x "$cand" ]; then
    if "$cand" --version 2>/dev/null | grep -q "GNU findutils"; then
      GNU_XARGS="$cand"
      break
    fi
  fi
done
if [ -z "$GNU_FIND" ] || [ -z "$GNU_XARGS" ]; then
  echo "SKIP: GNU findutils not found on this system"
  exit 0
fi
echo "GNU: $("$GNU_FIND" --version | head -1)"
echo "RUST: $RF_FIND"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$TMP/tree/sub/deep" "$TMP/tree/empty" "$TMP/tree/target"
printf 'hello' > "$TMP/tree/a.txt"
: > "$TMP/tree/b.log"
printf 'hello world' > "$TMP/tree/sub/c.txt"
printf 'x' > "$TMP/tree/sub/deep/d.txt"
printf '1234567890' > "$TMP/tree/sub/deep/e.log"
printf 'ignored' > "$TMP/tree/target/t.txt"
: > "$TMP/tree/old_a.dat"
: > "$TMP/tree/new_b.dat"
touch -t 202001020304.05 "$TMP/tree/old_a.dat" 2>/dev/null || true
touch -t 202101020304.05 "$TMP/tree/new_b.dat" 2>/dev/null || true
: > "$TMP/tree/two_days.dat"
: > "$TMP/tree/aa.txt"
: > "$TMP/tree/ab.txt"
: > "$TMP/tree/abab.txt"
: > "$TMP/tree/abaabb"
: > "$TMP/tree/foo"
: > "$TMP/tree/foo-bar"
: > "$TMP/tree/foo_bar"
: > "$TMP/tree/foobar"
: > "$TMP/tree/afoo"
if [ "$(uname -s 2>/dev/null)" = "Linux" ]; then
  : > "$TMP/tree/aA.txt"
fi
touch -d '2 days ago' "$TMP/tree/two_days.dat" 2>/dev/null || true
: > "$TMP/tree/yesterday.dat"
touch -d 'yesterday 12:00' "$TMP/tree/yesterday.dat" 2>/dev/null || true
: > "$TMP/tree/used_future.dat"
touch -a -d '+54 hours' "$TMP/tree/used_future.dat" 2>/dev/null || true
: > "$TMP/tree/used_recent.dat"
touch -a -t 202001020304.05 "$TMP/tree/used_recent.dat" 2>/dev/null || true
ln -s a.txt "$TMP/tree/link_a" 2>/dev/null || true
ln -s nowhere "$TMP/tree/broken" 2>/dev/null || true
: > "$TMP/tree/birth_old.dat"
sleep 0.05
: > "$TMP/tree/birth_new.dat"

# Fixtures for -ls/-fls formatting, %Z and interactive/error-path parity.
LSF="$TMP/lsfix"
mkdir -p "$LSF"
printf 'x' > "$LSF/small.txt"
dd if=/dev/null of="$LSF/big_sparse" bs=1 seek=123456789 2>/dev/null || true
touch -t 202001020304.05 "$LSF/small.txt" "$LSF/big_sparse" 2>/dev/null || true
: > "$LSF/future_half_hour"
touch -d '+30 minutes' "$LSF/future_half_hour" 2>/dev/null || true
: > "$LSF/old_181d"
touch -d '181 days ago' "$LSF/old_181d" 2>/dev/null || true
ln -s small.txt "$LSF/link_small" 2>/dev/null || true

# T4 fixtures: -files0-from lists, TZ/DST mtimes, error paths, plain scripts.
F0="$TMP/files0"
mkdir -p "$F0/d1" "$F0/d2" "$F0/emptydir"
printf 'one' > "$F0/d1/f1"
printf 'two' > "$F0/d2/f2"
: > "$F0/empty.list"
printf '%s\0%s\0' "$F0/d1" "$F0/d2" > "$F0/two.list"
printf '%s\0%s' "$F0/d1" "$F0/d2" > "$F0/no_tail.list"
printf '%s\0\0%s\0' "$F0/d1" "$F0/d2" > "$F0/gap.list"
printf '%s\0\0' "$F0/d1" > "$F0/trailing_gap.list"
printf '%s\0' "$F0/missing_root" > "$F0/missing_entry.list"
printf '\0' > "$F0/stdin_gap.list"

TZF="$TMP/tzfix"
mkdir -p "$TZF/spring" "$TZF/fall"
: > "$TZF/spring/before_gap"
: > "$TZF/spring/after_gap"
TZ=UTC0 touch -t 202103140629.00 "$TZF/spring/before_gap" 2>/dev/null || true
TZ=UTC0 touch -t 202103140631.00 "$TZF/spring/after_gap" 2>/dev/null || true
: > "$TZF/fall/before_fall"
: > "$TZF/fall/in_fall"
: > "$TZF/fall/after_fall"
TZ=UTC0 touch -t 202111070529.00 "$TZF/fall/before_fall" 2>/dev/null || true
TZ=UTC0 touch -t 202111070531.00 "$TZF/fall/in_fall" 2>/dev/null || true
TZ=UTC0 touch -t 202111070631.00 "$TZF/fall/after_fall" 2>/dev/null || true

NONEMPTY="$TMP/nonempty_dir"
mkdir -p "$NONEMPTY"
printf 'x' > "$NONEMPTY/child"
PRIVDIR="$TMP/priv_dir"
mkdir -p "$PRIVDIR/sub"
printf 'x' > "$PRIVDIR/sub/f"
PLAIN_EXEC="$TMP/plain_exec_script"
printf 'echo plain-script-ran\n' > "$PLAIN_EXEC"
chmod 755 "$PLAIN_EXEC" 2>/dev/null || true
NOEXEC_SCRIPT="$TMP/noexec_script"
printf '#!/bin/sh\necho nope\n' > "$NOEXEC_SCRIPT"
chmod 644 "$NOEXEC_SCRIPT" 2>/dev/null || true
BAD_INTERP="$TMP/bad_interp_script"
printf '#!/no/such/interpreter-rf\n' > "$BAD_INTERP"
chmod 755 "$BAD_INTERP" 2>/dev/null || true
CMDDIR="$TMP/cmd_dir"
mkdir -p "$CMDDIR"

PASS=0
FAIL=0
CMP_TMP="$TMP/cmp"
compare() {
  local desc="$1"; shift
  "$GNU_FIND" "$@" >"$CMP_TMP.gnu.out" 2>"$CMP_TMP.gnu.err"; local g=$?
  "$RF_FIND" "$@" >"$CMP_TMP.rf.out" 2>"$CMP_TMP.rf.err"; local r=$?
  # GNU find sorts nothing; sort both outputs for stable comparison.
  sort "$CMP_TMP.gnu.out" >"$CMP_TMP.gnu.sorted"
  sort "$CMP_TMP.rf.out" >"$CMP_TMP.rf.sorted"
  if diff -q "$CMP_TMP.gnu.sorted" "$CMP_TMP.rf.sorted" >/dev/null && [ "$g" = "$r" ]; then
    PASS=$((PASS+1))
    echo "PASS: $desc"
  else
    FAIL=$((FAIL+1))
    echo "FAIL: $desc (gnu exit=$g, rust exit=$r)"
    diff -u "$CMP_TMP.gnu.sorted" "$CMP_TMP.rf.sorted" | head -30
    head -3 "$CMP_TMP.rf.err"
  fi
}

# Like compare(), but also requires identical stderr and unsorted stdout
# (for diagnostics emitted in a fixed order). LC_ALL=C fixes GNU's diagnostic
# quote characters (`'...'`) so they match this crate's ASCII quoting on any
# host locale.
compare_find_full() {
  local desc="$1"; shift
  LC_ALL=C "$GNU_FIND" "$@" >"$CMP_TMP.gnu.out" 2>"$CMP_TMP.gnu.err"; local g=$?
  LC_ALL=C "$RF_FIND" "$@" >"$CMP_TMP.rf.out" 2>"$CMP_TMP.rf.err"; local r=$?
  if diff -q "$CMP_TMP.gnu.out" "$CMP_TMP.rf.out" >/dev/null \
     && diff -q "$CMP_TMP.gnu.err" "$CMP_TMP.rf.err" >/dev/null \
     && [ "$g" = "$r" ]; then
    PASS=$((PASS+1))
    echo "PASS: $desc"
  else
    FAIL=$((FAIL+1))
    echo "FAIL: $desc (gnu exit=$g, rust exit=$r)"
    diff -u "$CMP_TMP.gnu.out" "$CMP_TMP.rf.out" | head -20
    diff -u "$CMP_TMP.gnu.err" "$CMP_TMP.rf.err" | head -20
  fi
}

# Like compare_find_full, but forces TZ for both binaries (for -newerXY
# local-time and DST boundary checks).
compare_find_tz_full() {
  local desc="$1"; local tzval="$2"; shift 2
  TZ="$tzval" LC_ALL=C "$GNU_FIND" "$@" >"$CMP_TMP.gnu.out" 2>"$CMP_TMP.gnu.err"; local g=$?
  TZ="$tzval" LC_ALL=C "$RF_FIND" "$@" >"$CMP_TMP.rf.out" 2>"$CMP_TMP.rf.err"; local r=$?
  if diff -q "$CMP_TMP.gnu.out" "$CMP_TMP.rf.out" >/dev/null \
     && diff -q "$CMP_TMP.gnu.err" "$CMP_TMP.rf.err" >/dev/null \
     && [ "$g" = "$r" ]; then
    PASS=$((PASS+1))
    echo "PASS: $desc"
  else
    FAIL=$((FAIL+1))
    echo "FAIL: $desc (gnu exit=$g, rust exit=$r)"
    diff -u "$CMP_TMP.gnu.out" "$CMP_TMP.rf.out" | head -20
    diff -u "$CMP_TMP.gnu.err" "$CMP_TMP.rf.err" | head -20
  fi
}

# Like compare_find_full, but feeds the given file to standard input.
compare_find_file_stdin_full() {
  local desc="$1"; local stdinfile="$2"; shift 2
  LC_ALL=C "$GNU_FIND" "$@" <"$stdinfile" >"$CMP_TMP.gnu.out" 2>"$CMP_TMP.gnu.err"; local g=$?
  LC_ALL=C "$RF_FIND" "$@" <"$stdinfile" >"$CMP_TMP.rf.out" 2>"$CMP_TMP.rf.err"; local r=$?
  # GNU findutils 4.9.x releases differ on whether the -ok/-files0-from
  # conflict diagnostics end with an extra blank line; ignore blank lines.
  sed '/^$/d' "$CMP_TMP.gnu.err" > "$CMP_TMP.gnu.errn"
  sed '/^$/d' "$CMP_TMP.rf.err" > "$CMP_TMP.rf.errn"
  if diff -q "$CMP_TMP.gnu.out" "$CMP_TMP.rf.out" >/dev/null \
     && diff -q "$CMP_TMP.gnu.errn" "$CMP_TMP.rf.errn" >/dev/null \
     && [ "$g" = "$r" ]; then
    PASS=$((PASS+1))
    echo "PASS: $desc"
  else
    FAIL=$((FAIL+1))
    echo "FAIL: $desc (gnu exit=$g, rust exit=$r)"
    diff -u "$CMP_TMP.gnu.out" "$CMP_TMP.rf.out" | head -20
    diff -u "$CMP_TMP.gnu.errn" "$CMP_TMP.rf.errn" | head -20
  fi
}

T="$TMP/tree"
# Non-UTF-8 file name fixture (Linux only; Git-Bash/MSYS remaps raw bytes).
if [ "$(uname -s 2>/dev/null)" = "Linux" ]; then
  BADNAME="$(printf 'bad_\377.txt')"
  printf 'data' > "$TMP/tree/$BADNAME" 2>/dev/null || true
  compare "non-UTF-8 print0"              "$T" -name 'bad_*.txt' -print0
  compare "non-UTF-8 printf %f"            "$T" -name 'bad_*.txt' -printf '%f|%s\n'
  compare "non-UTF-8 exec"                 "$T" -name 'bad_*.txt' -exec printf '<%s>' {} ';'
  RAWDIR="$TMP/raw_dir_$(printf '\377')"
  mkdir -p "$RAWDIR"
  printf 'x' > "$RAWDIR/ok.txt"
  compare "non-UTF-8 starting point"       "$RAWDIR" -name 'ok.txt' -printf '%p|%P|%H\n'
  RAWLIST="$TMP/raw_list_$(printf '\376')"
  printf '%s\0' "$RAWDIR" > "$RAWLIST"
  # -files0-from was added in GNU findutils 4.9.0.
  if "$GNU_FIND" -files0-from /dev/null -maxdepth 0 >/dev/null 2>&1; then
    compare "non-UTF-8 -files0-from"       -files0-from "$RAWLIST" -name 'ok.txt' -printf '%p|%P|%H\n'
  fi
  RAWEXECARG="$(printf 'A\376{}B\375')"
  compare "non-UTF-8 -exec argument"       "$RAWDIR" -name 'ok.txt' -exec printf '[%s]' "$RAWEXECARG" ';'
  RAWSAME="$RAWDIR/same_$(printf '\373')"
  printf 'x' > "$RAWSAME"
  compare "non-UTF-8 -samefile path"       "$RAWDIR" -samefile "$RAWSAME" -printf '%f\n'
  RAWREF="$TMP/ref_$(printf '\372')"
  : > "$RAWREF"
  touch -d '2000-01-01' "$RAWREF" 2>/dev/null || true
  compare "non-UTF-8 -newer reference"     "$RAWDIR" -name 'ok.txt' -newer "$RAWREF" -print
  compare "non-UTF-8 -newermm reference"   "$RAWDIR" -name 'ok.txt' -newermm "$RAWREF" -print
  RAWOUT_G="$TMP/fout_g_$(printf '\371')"
  RAWOUT_R="$TMP/fout_r_$(printf '\371')"
  "$GNU_FIND" "$RAWDIR" -name 'ok.txt' -fprint "$RAWOUT_G" >/dev/null 2>&1; FG=$?
  "$RF_FIND" "$RAWDIR" -name 'ok.txt' -fprint "$RAWOUT_R" >/dev/null 2>&1; FR=$?
  if [ "$FG" = "$FR" ] && cmp -s "$RAWOUT_G" "$RAWOUT_R"; then
    PASS=$((PASS+1))
    echo "PASS: non-UTF-8 -fprint destination"
  else
    FAIL=$((FAIL+1))
    echo "FAIL: non-UTF-8 -fprint destination (gnu exit=$FG, rust exit=$FR)"
  fi
  RAWPAT="pat_$(printf '\377')"
  printf 'x' > "$RAWDIR/$RAWPAT"
  printf 'x' > "$RAWDIR/pat_$(printf '\376')"
  compare "non-UTF-8 -name pattern"        "$RAWDIR" -name "$RAWPAT" -printf '%f\n'
  compare "non-UTF-8 -path pattern"        "$RAWDIR" -path "$RAWDIR/$RAWPAT" -printf '%f\n'
  ln -s "target_$(printf '\377')" "$RAWDIR/link_a"
  ln -s "target_$(printf '\376')" "$RAWDIR/link_b"
  compare "non-UTF-8 -lname pattern"       "$RAWDIR" -lname "target_$(printf '\377')" -printf '%f\n'
  compare "non-UTF-8 -ilname pattern"      "$RAWDIR" -ilname "TARGET_$(printf '\377')" -printf '%f\n'
  RAWFMT="$(printf 'A\377B\376|\\377|\\400|\\777|\\1234|\\z|%%f|\\371\nX')"
  compare "non-UTF-8 -printf format and octal" "$RAWDIR" -name 'ok.txt' -printf "$RAWFMT"
  RAWPRINTF_G="$TMP/fprintf_g_$(printf '\370')"
  RAWPRINTF_R="$TMP/fprintf_r_$(printf '\370')"
  "$GNU_FIND" "$RAWDIR" -name 'ok.txt' -fprintf "$RAWPRINTF_G" "$RAWFMT" >/dev/null 2>&1; FG=$?
  "$RF_FIND" "$RAWDIR" -name 'ok.txt' -fprintf "$RAWPRINTF_R" "$RAWFMT" >/dev/null 2>&1; FR=$?
  if [ "$FG" = "$FR" ] && cmp -s "$RAWPRINTF_G" "$RAWPRINTF_R"; then
    PASS=$((PASS+1))
    echo "PASS: non-UTF-8 -fprintf format and octal"
  else
    FAIL=$((FAIL+1))
    echo "FAIL: non-UTF-8 -fprintf format and octal (gnu exit=$FG, rust exit=$FR)"
  fi
  # T4: diagnostics quote non-UTF-8 paths in C-locale style (\377, \n),
  # including -delete failures, instead of emitting U+FFFD or raw newlines.
  RAWMISS="$TMP/miss_$(printf '\377')"
  compare_find_full "non-UTF-8 missing path diagnostic" "$RAWMISS"
  RAW_NL_PATH="$TMP/miss_x"$'\n'"y"
  compare_find_full "newline missing path diagnostic" "$RAW_NL_PATH"
  DELDIR_RAW="$TMP/del_$(printf '\376')"
  mkdir -p "$DELDIR_RAW"
  printf 'x' > "$DELDIR_RAW/child"
  compare_find_full "non-UTF-8 -delete error diagnostic" "$DELDIR_RAW" -maxdepth 0 -delete
fi

# -files0-from was added in GNU findutils 4.9.0; run only when supported.
if "$GNU_FIND" -files0-from /dev/null -maxdepth 0 >/dev/null 2>&1; then
  compare_find_full "files0-from empty list" -files0-from "$F0/empty.list" -print
  compare_find_full "files0-from missing list" -files0-from "$F0/missing.list" -print
  compare_find_full "files0-from two roots" -files0-from "$F0/two.list" -maxdepth 0 -print
  compare_find_full "files0-from no trailing NUL" -files0-from "$F0/no_tail.list" -maxdepth 0 -print
  compare_find_full "files0-from empty record middle" -files0-from "$F0/gap.list" -maxdepth 0 -print
  compare_find_full "files0-from trailing empty record" -files0-from "$F0/trailing_gap.list" -maxdepth 0 -print
  compare_find_full "files0-from missing entry continues" -files0-from "$F0/missing_entry.list" -maxdepth 0 -print
  compare_find_full "files0-from directory list error" -files0-from "$F0/d1" -print
  compare_find_full "files0-from extra operand" "$F0/d1" -files0-from "$F0/two.list" -print
  compare_find_full "files0-from path after option" -files0-from "$F0/two.list" "$F0/d1" -print
  compare_find_full "files0-from after option position" -maxdepth 0 -files0-from "$F0/two.list" -print
  compare_find_full "files0-from leading --" -- -files0-from "$F0/two.list" -maxdepth 0 -print
  compare_find_full "files0-from exec plus" -files0-from "$F0/two.list" -maxdepth 0 -exec echo {} +
  compare_find_file_stdin_full "files0-from stdin list" "$F0/two.list" -files0-from - -maxdepth 0 -print
  compare_find_file_stdin_full "files0-from stdin no trailing NUL" "$F0/no_tail.list" -files0-from - -maxdepth 0 -print
  compare_find_file_stdin_full "files0-from stdin empty" /dev/null -files0-from - -print
  compare_find_file_stdin_full "files0-from stdin empty record" "$F0/stdin_gap.list" -files0-from - -print
  compare_find_file_stdin_full "files0-from stdin ok conflict" "$F0/two.list" -files0-from - -ok echo {} ';'
  compare_find_file_stdin_full "files0-from stdin okdir conflict" "$F0/two.list" -files0-from - -okdir echo {} ';'
  compare_find_file_stdin_full "files0-from same file ok conflict" "$F0/two.list" -files0-from "$F0/two.list" -ok echo {} ';'
fi

compare "default walk"                    "$T"
compare "name glob"                       "$T" -name '*.txt'
compare "iname glob"                      "$T" -iname '*.TXT'
compare "type f"                          "$T" -type f
compare "type d"                          "$T" -type d
compare "type l"                          "$T" -type l
compare "maxdepth 1"                      "$T" -maxdepth 1
compare "maxdepth 2 type f"              "$T" -maxdepth 2 -type f
compare "mindepth 2"                      "$T" -mindepth 2
compare "depth + name"                    "$T" -depth -name '*.txt'
compare "prune target"                   "$T" -name target -prune -o -type f -print
compare "not + and"                       "$T" -type f ! -name '*.log' -a -name '*.txt'
compare "or + grouping"                  "$T" \( -name '*.txt' -o -name '*.log' \) -type f
compare "comma operator"                 "$T" -name a.txt -printf '%f,' -o -name b.log -printf '%f,'
compare_find_full "printf unknown escapes"        "$T" -maxdepth 0 -printf "A\\xB\\8\\"
compare_find_full "printf unknown directive"       "$T" -maxdepth 0 -printf "A%5.2qB"
compare_find_full "printf percent with modifiers"  "$T" -maxdepth 0 -printf "A%5%B"
compare_find_full "printf time sub unknown"        "$T" -maxdepth 0 -printf "A%10TqB"
compare_find_full "printf time sub missing"        "$T" -maxdepth 0 -printf "A%10T"
compare_find_full "printf trailing percent"        "$T" -maxdepth 0 -printf "A%"
compare_find_full "printf trailing modifier"       "$T" -maxdepth 0 -printf "A%10"
compare_find_full "printf warnings across branches" "$T" -maxdepth 0 -printf "A%q" -o -printf "B\\x"
compare_find_full "printf time sub percent"        "$T" -maxdepth 0 -printf "%T%%"
compare "size 0c"                         "$T" -type f -size 0c
compare "size +5c"                        "$T" -type f -size +5c
compare "size -5c"                        "$T" -type f -size -5c
compare "size 1k blocks"                 "$T" -type f -size 1
compare "empty"                           "$T" -empty
compare "path glob"                       "$T" -path '*sub*' -type f
compare "regex"                           "$T" -regex '.*\.log'
compare "iregex"                          "$T" -iregex '.*\.LOG'
compare "regex default emacs alternation" "$T" -regex '.*\(a\.txt\|b\.log\)'
compare "regex default bare parens literal" "$T" -regex '.*\(txt|log\)'
compare "regex default emacs plus"        "$T" -regex '.*[a-z]+\.log'
compare "regextype posix-extended"        "$T" -regextype posix-extended -regex '.*(a\.txt|b\.log)'
compare "regextype posix-extended iregex" "$T" -regextype posix-extended -iregex '.*(A\.TXT|B\.LOG)'
compare "regextype egrep interval"        "$T" -regextype egrep -regex '.*[a-z]{1}\.log'
compare "regextype posix-basic"           "$T" -regextype posix-basic -regex '.*\(a\.txt\|b\.log\)'
compare "regextype posix-basic interval"  "$T" -regextype posix-basic -regex '.*[a-z]\{1\}\.log'
compare "regextype awk posix class"       "$T" -regextype awk -regex '.*[[:alpha:]]\.log'
compare "regextype emacs brace literal"   "$T" -regextype emacs -regex '.*[a-z]\{1\}\.log'
compare "regex invalid expression"        "$T" -regextype posix-extended -regex '('
compare "regextype unknown"               "$T" -regextype bogus -regex '.*'
compare "regex emacs backref"             "$T" -regex '.*\(.\)\1\.txt'
compare "regex emacs repeated group backref" "$T" -regex '.*\(a\)*\1.*'
compare "regex emacs pair backref"        "$T" -regex '.*\(ab\)*\1.*'
compare "regex basic backref"             "$T" -regextype posix-basic -regex '.*\(.\)\1\.txt'
compare "regex extended backref"          "$T" -regextype posix-extended -regex '.*(.)\1\.txt'
compare "regex extended backref iregex"   "$T" -regextype posix-extended -iregex '.*(a)\1.*'
compare "regex emacs word boundary"       "$T" -regex '.*\bfoo\b.*'
compare "regex emacs non-boundary"        "$T" -regex '.*\Bfoo.*'
compare "regex emacs word start"          "$T" -regex '.*\<foo.*'
compare "regex emacs word end"            "$T" -regex '.*foo\>.*'
compare "regex basic word boundary"       "$T" -regextype posix-basic -regex '.*\bfoo\b.*'
compare "regex extended word edges"       "$T" -regextype posix-extended -regex '.*\<foo\>.*'
compare "regex emacs collating symbol"    "$T" -regex '.*[[.a.]]\.txt'
compare "regex emacs equivalence class"   "$T" -regex '.*[[=a=]]\.txt'
compare "regex emacs collating range"     "$T" -regex '.*[[.a.]-[.b.]]\..*'
compare "regex extended equivalence"      "$T" -regextype posix-extended -regex '.*[[=a=]]\.txt'
compare "regex invalid backref"           "$T" -regex '\1'
compare "regex stale branch backref"      "$T" -regex '.*\(a\)\|\1.*'
compare "regex invalid collating element" "$T" -regex '[[.ch.]]'
compare "regex equivalence range error"   "$T" -regex '[[=a=]-[=b=]]'
compare "lname"                           "$T" -lname 'a.txt'
compare "mtime 0"                         "$T" -name a.txt -mtime 0
compare "mtime +1"                        "$T" -name a.txt -mtime +1
compare "mmin -5"                         "$T" -name a.txt -mmin -5
compare "mtime fractional"                "$T" -name two_days.dat -mtime 1.5
compare "mtime fractional -2.5"           "$T" -name two_days.dat -mtime -2.5
compare "mtime two_days +1"               "$T" -name two_days.dat -mtime +1
compare "mmin fractional"                 "$T" -name two_days.dat -mmin 2880.5
compare "daystart mtime 0"                "$T" -daystart -mtime 0
compare "daystart mtime 1"                "$T" -daystart -mtime 1
compare "daystart mmin 0"                 "$T" -daystart -mmin 0
compare "used 2"                          "$T" -used 2
compare "used 3"                          "$T" -used 3
compare "used 1"                          "$T" -used 1
compare "used +1"                         "$T" -used +1
compare "used -3"                         "$T" -used -3
compare "used 2.5"                        "$T" -used 2.5
compare "used 0"                          "$T" -used 0
compare "newer"                           "$T" -newer "$T/a.txt" -type f
compare "perm -644"                       "$T" -name a.txt -perm -644
compare "perm symbolic exact"             "$T" -name a.txt -perm u=rw,g=r,o=r
compare "perm symbolic copy g"            "$T" -name a.txt -perm u=rw,g=r,o=g
compare "perm symbolic copy u"            "$T" -perm u=rw,g=u,o=u
compare "perm symbolic copy o"            "$T" -perm u=rw,o=u
compare "perm symbolic a=rwxX"            "$T" -perm a=rwxX
compare "perm symbolic a=rX"              "$T" -perm a=rX
compare "perm symbolic /a=X"              "$T" -perm /a=X
compare "perm symbolic -a=X"              "$T" -perm -a=X
compare "perm symbolic +u+w"              "$T" -perm +u+w
compare "perm symbolic +rw"               "$T" -perm +rw
compare "perm symbolic -u+w"              "$T" -perm -u+w
compare "perm symbolic multi op"          "$T" -perm u+r,g+w,o+x
compare "uid"                             "$T" -uid "$(id -u)"
compare "ls all"                           "$T" -ls
compare "daystart mtime 0"                 "$T" -daystart -mtime 0
compare "newerXY mtime date"              "$T" -newermt '2020-06-01'
compare "newerXY future date"             "$T" -newermt '2030-01-01'
compare "newerXY epoch"                   "$T" -newermt '@1600000000'
compare "newerXY compact date"            "$T" -newermt '20200102' -printf '%f\n'
compare "newerXY slash date"              "$T" -newermt '01/02/2020' -printf '%f\n'
compare "newerXY month name"              "$T" -newermt 'Jan 2 2020 03:04:05' -printf '%f\n'
compare "newerXY day month"               "$T" -newermt '2 Jan 2020 03:04:05' -printf '%f\n'
compare "newerXY month comma"             "$T" -newermt 'January 2, 2020 03:04:05' -printf '%f\n'
compare "newerXY day-month-year"          "$T" -newermt '02-Jan-2020 03:04:05' -printf '%f\n'
compare "newerXY ampm"                    "$T" -newermt '2020-01-02 3:04:05pm' -printf '%f\n'
compare "newerXY timezone name"           "$T" -newermt '2020-01-02 03:04:05 UTC' -printf '%f\n'
compare "newerXY timezone offset"         "$T" -newermt '2020-01-02 03:04:05 +0800' -printf '%f\n'
compare "newerXY today"                   "$T" -newermt 'today' -type f -printf '%f\n'
compare "newerXY yesterday"               "$T" -newermt 'yesterday' -type f -printf '%f\n'
compare "newerXY yesterday time"          "$T" -newermt 'yesterday 12:00' -type f -printf '%f\n'
compare "newerXY relative ago"            "$T" -newermt '2 days ago' -type f -printf '%f\n'
compare "newerXY relative future"         "$T" -newermt '2 days' -type f -printf '%f\n'
compare "newerXY weekday"                 "$T" -newermt 'Monday' -type f -printf '%f\n'
compare "newerXY next weekday"            "$T" -newermt 'next Monday' -type f -printf '%f\n'
compare "newerXY last weekday time"       "$T" -newermt 'last Monday 08:00' -type f -printf '%f\n'
compare "newerXY invalid calendar"        "$T" -newermt '2020-02-30' -type f -printf '%f\n'
compare "newerXY two-digit slash year"    "$T" -newermt '01/02/20' -type f -printf '%f\n'
compare "newerXY two-digit slash 68"      "$T" -newermt '01/02/68' -type f -printf '%f\n'
compare "newerXY two-digit slash 69"      "$T" -newermt '01/02/69' -type f -printf '%f\n'
compare "newerXY two-digit hyphen year"   "$T" -newermt '20-01-02' -type f -printf '%f\n'
compare "newerXY two-digit day month"     "$T" -newermt '2 Jan 20' -type f -printf '%f\n'
compare "newerXY month-leading day"        "$T" -newermt 'Jan 2' -type f -printf '%f\n'
compare "newerXY month-leading hour"       "$T" -newermt 'Jan 2 20:30' -type f -printf '%f\n'
compare "newerXY month-leading year hour"  "$T" -newermt 'Jan 2 2020 20' -type f -printf '%f\n'
compare "newerXY month-leading hour year"  "$T" -newermt 'Jan 2 20 2020' -type f -printf '%f\n'
compare "newerXY month-leading comma year" "$T" -newermt 'Jan 2, 20' -type f -printf '%f\n'
compare "newerXY month-leading comma 69"   "$T" -newermt 'Jan 2, 69' -type f -printf '%f\n'
compare "newerXY month-leading bad hour"   "$T" -newermt 'Jan 2 24' -type f -printf '%f\n'
compare "newerXY bare hour time"           "$T" -newermt '2020-01-02 20' -type f -printf '%f\n'
compare "newerXY compact hhmm time"        "$T" -newermt '2020-01-02 0304' -type f -printf '%f\n'
compare "newerXY timezone AST"            "$T" -newermt '2020-01-02 00:00:00 AST' -type f -printf '%f\n'
compare "newerXY timezone IST"            "$T" -newermt '2020-01-02 00:00:00 IST' -type f -printf '%f\n'
compare "newerXY timezone NST"            "$T" -newermt '2020-01-02 00:00:00 NST' -type f -printf '%f\n'
compare "newerXY timezone NZDT"           "$T" -newermt '2020-01-02 00:00:00 NZDT' -type f -printf '%f\n'
compare "newerXY relative month"          "$T" -newermt '1 month ago' -type f -printf '%f\n'
compare "newerXY relative fortnight"      "$T" -newermt '2 fortnights ago' -type f -printf '%f\n'
# T4: local time, TZ switching, explicit offsets and DST boundaries.
compare_find_tz_full "newerXY NY local before gap" "America/New_York" "$TZF/spring" -type f -newermt '2021-03-14 01:30' -printf '%f\n'
compare_find_tz_full "newerXY UTC same wall clock" "UTC0" "$TZF/spring" -type f -newermt '2021-03-14 01:30' -printf '%f\n'
compare_find_tz_full "newerXY Kolkata half-hour zone" "Asia/Kolkata" "$TZF/spring" -type f -newermt '2021-03-14 12:00' -printf '%f\n'
compare_find_tz_full "newerXY NY explicit -0500 offset" "America/New_York" "$TZF/spring" -type f -newermt '2021-03-14 01:30:00 -0500' -printf '%f\n'
compare_find_tz_full "newerXY NY spring gap rejected" "America/New_York" "$TZF/spring" -newermt '2021-03-14 02:30'
compare_find_tz_full "newerXY Berlin spring gap rejected" "Europe/Berlin" "$TZF/spring" -newermt '2021-03-28 02:30'
compare_find_tz_full "newerXY UTC no spring gap" "UTC0" "$TZF/spring" -type f -newermt '2021-03-14 02:30' -printf '%f\n'
compare_find_tz_full "newerXY NY fall ambiguity" "America/New_York" "$TZF/fall" -type f -newermt '2021-11-07 01:30' -printf '%f\n'
compare_find_tz_full "newerXY NY fall EDT" "America/New_York" "$TZF/fall" -type f -newermt '2021-11-07 01:30 EDT' -printf '%f\n'
compare_find_tz_full "newerXY NY fall EST" "America/New_York" "$TZF/fall" -type f -newermt '2021-11-07 01:30 EST' -printf '%f\n'
compare_find_tz_full "newerXY UTC fall" "UTC0" "$TZF/fall" -type f -newermt '2021-11-07 01:30' -printf '%f\n'
compare_find_tz_full "newerXY invalid date not-a-date" "America/New_York" "$TZF/spring" -newermt 'not-a-date'
compare_find_tz_full "newerXY invalid calendar 2021-02-29" "UTC0" "$TZF/spring" -newermt '2021-02-29'
compare_find_tz_full "newerXY invalid hour 25:00" "UTC0" "$TZF/spring" -newermt '2021-03-14 25:00'
compare "neweram ref"                     "$T" -neweram "$T/new_b.dat"
compare "newerct date"                    "$T" -newerct '2020-06-01 00:00:00'
compare "perm symbolic exact"             "$T" -name a.txt -perm u=rw,g=r,o=r
compare "perm symbolic no"                "$T" -name a.txt -perm u=rw
compare "perm symbolic all"               "$T" -name a.txt -perm -u+w
compare "perm symbolic any"               "$T" -name a.txt -perm /g+w
compare "user by name"                    "$T" -user "$(id -un)"
compare "group by name"                   "$T" -group "$(id -gn)"
compare "user numeric"                    "$T" -user "$(id -u)"
compare "nouser"                          "$T" -nouser
compare "nogroup"                         "$T" -nogroup
compare "links 1"                         "$T" -type f -links 1
compare "print0"                          "$T" -name '*.txt' -print0
compare "printf %f|%y|%s"                 "$T" -type f -printf '%f|%y|%s|%d\n'
compare "printf %P"                       "$T" -name c.txt -printf '%P\n'
compare "printf time %TY"                 "$T" -name a.txt -printf '%TY\n'
compare "printf width+prec"               "$T" -type f -printf '[%10s][%-10s][%.3f][%06d][%+d]\n'
compare "printf %M|%m width"              "$T" -name a.txt -printf '[%-12M][%4m][%#m]\n'
compare "printf %b|%k"                    "$T" -type f -printf '%b|%k\n'
compare "printf %h|%P width"              "$T" -name d.txt -printf '[%h][%.4P]\n'
compare "printf ctime-style"               "$T" -name a.txt -printf 'a=[%a]\nc=[%c]\nt=[%t]\n'
compare "printf time directives"           "$T" -name a.txt -printf '%T+|%Ts|%Tz|%TZ|%TR|%Tr|%TI|%Tp|%TD|%Tu|%Tw|%TU|%TW|%TV|%TG|%Tg|%Th|%Tk|%Tl|%T@\n'
# %Tx/%TX/%Tc changed output between findutils 4.8 and 4.9 (the latter uses
# C-locale strftime %x/%X/%c); only compare them against GNU 4.9+.
if find --version 2>/dev/null | head -n 1 | grep -qE '4\.(9|1[0-9]|[2-9][0-9])\.'; then
    compare "printf time locale directives" "$T" -name a.txt -printf '%Tc|%Tx|%TX\n'
fi
# Birth time (%B / -newerXY with B) requires GNU findutils 4.9+ built with
# statx/st_birthtime support; probe at runtime and skip otherwise.
# GNU findutils 4.8 parses %B/-newerXY B but reports -1/no birth time; only
# compare when the host GNU build actually exposes a valid birth timestamp.
BIRTH_PROBE="$("$GNU_FIND" "$T/a.txt" -maxdepth 0 -printf '%B@' 2>/dev/null)"
case "$BIRTH_PROBE" in
  -*|'') ;;
  *)
    compare "printf birth %B@" "$T" -name a.txt -printf '%B@\n'
    compare "printf birth calendar" "$T" -name a.txt -printf '%BY-%Bm-%Bd %BH:%BM:%BS|%B+|%Bz|%BZ\n'
    compare "newerBB newer" "$T" -newerBB "$T/birth_old.dat" -printf '%f\n'
    compare "newerBB reference is old" "$T" -newerBB "$T/birth_new.dat" -printf '%f\n'
    compare "newerBt date" "$T" -newerBt '2020-01-01' -type f -printf '%f\n'
    compare "newerBt future" "$T" -newerBt '2030-01-01' -type f
    compare "newermB ref" "$T" -newermB "$T/birth_old.dat" -name birth_new.dat
    ;;
esac
compare "printf identity"                 "$T" -type f -printf '%f|%D|%F|%H|%S|%u|%g|%U|%G\n'
compare "printf %S width+prec"            "$T" -type f -printf '[%8S][%.3S][%-8S][%10.2S]\n'
compare "fstype unknown"                  "$T" -name a.txt -fstype unknown
compare "fstype nosuchfs"                 "$T" -name a.txt -fstype nosuchfs
compare "exec ; echo"                     "$T" -name '*.log' -exec echo ITEM {} ';'
compare "exec + echo"                     "$T" -name '*.log' -exec echo BATCH {} +
compare "execdir ; pwd"                   "$T" -name c.txt -execdir pwd ';'
compare "fprint"                          "$T" -name '*.log' -fprint "$CMP_TMP.fp"
if [ -f "$CMP_TMP.fp" ]; then rm -f "$CMP_TMP.fp"; fi
FLS_G="$CMP_TMP.fls.gnu"
FLS_R="$CMP_TMP.fls.rf"
rm -f "$FLS_G" "$FLS_R"
"$GNU_FIND" "$T" -name '*.log' -fls "$FLS_G" >"$CMP_TMP.gnu.out" 2>/dev/null; FG=$?
"$RF_FIND" "$T" -name '*.log' -fls "$FLS_R" >"$CMP_TMP.rf.out" 2>/dev/null; FR=$?
if [ "$FG" = "$FR" ] && diff -q "$CMP_TMP.gnu.out" "$CMP_TMP.rf.out" >/dev/null \
   && diff -q "$FLS_G" "$FLS_R" >/dev/null; then
  PASS=$((PASS+1))
  echo "PASS: fls"
else
  FAIL=$((FAIL+1))
  echo "FAIL: fls (gnu exit=$FG, rust exit=$FR)"
  diff -u "$FLS_G" "$FLS_R" | head -20
fi
rm -f "$FLS_G" "$FLS_R"
compare "quit"                            "$T" -name a.txt -print -quit
# T4: -quit short-circuits both the expression and remaining traversal.
compare_find_full "quit suppresses implicit print" "$T/a.txt" -quit
compare_find_full "quit before print"             "$T/a.txt" -quit -print
compare_find_full "quit under negation"           "$T/a.txt" ! -quit
compare_find_full "quit after missing root"       "$TMP/no-such-quit" "$T/a.txt" -quit
compare "true/false"                      "$T" -name a.txt -true -o -name b.log -false
compare "missing path exit code"          "$TMP/does-not-exist"
# T4: partial failure, -delete errors and unreadable directories.
compare_find_full "missing root continues to valid root" "$TMP/no-such-partial" "$T/a.txt" -maxdepth 0 -print
compare_find_full "delete non-empty directory error" "$NONEMPTY" -maxdepth 0 -delete
chmod 000 "$PRIVDIR" 2>/dev/null || true
compare_find_full "unreadable directory diagnostic" "$PRIVDIR" -print
chmod 755 "$PRIVDIR" 2>/dev/null || true

# -ls/-fls parity: GNU's six-month window (6*30 days, +1h future slop),
# dynamic column widening, and `major, minor` for device nodes.
compare "ls future half hour shows hh:mm"  "$LSF/future_half_hour" -ls
compare "ls 181 days shows year"           "$LSF/old_181d" -ls
compare "ls sparse widens size column"     "$LSF/big_sparse" "$LSF/small.txt" -ls
compare "ls symlink listing"               "$LSF/link_small" -ls
compare "ls followed symlink"              -L "$LSF/link_small" -ls
compare "ls followed symlink -H"           -H "$LSF/link_small" -ls
if [ -c /dev/null ]; then
  compare "ls char device major minor"     /dev/null -ls
fi

# -printf %Z: GNU expands to empty when getfilecon fails, still exits 1.
compare "printf %Z failure expansion"      "$T" -name a.txt -printf '%Z|%y\n'
compare "printf %Z width and precision"    "$T" -name a.txt -printf '[%10Z][%-4Z][%.2Z]\n'

# -exec/-ok error paths: signal diagnostics, spawn failures, `+` exit status.
compare_find_full "ok plus rejected"          "$T" -name a.txt -ok echo {} +
compare_find_full "exec missing command ;"    "$T" -name a.txt -exec /no/such/cmd-rf {} ';'
compare_find_full "exec missing command +"    "$T" -name a.txt -exec /no/such/cmd-rf {} +
compare_find_full "exec signal ;"             "$T" -name a.txt -exec sh -c 'kill -TERM $$' {} ';'
compare_find_full "exec signal +"             "$T" -name a.txt -exec sh -c 'kill -KILL $$' {} +
# T4: non-zero child exits, non-executable targets and ENOEXEC sh fallback.
compare_find_full "exec child exit 3 ;"       "$T/a.txt" -exec sh -c 'exit 3' {} ';'
compare_find_full "exec child exit 3 +"       "$T/a.txt" -exec sh -c 'exit 3' {} +
compare_find_full "exec non-executable file ;" "$T/a.txt" -exec "$NOEXEC_SCRIPT" {} ';'
compare_find_full "exec non-executable file +" "$T/a.txt" -exec "$NOEXEC_SCRIPT" {} +
compare_find_full "exec plain script fallback ;" "$T/a.txt" -exec "$PLAIN_EXEC" {} ';'
compare_find_full "exec plain script fallback +" "$T/a.txt" -exec "$PLAIN_EXEC" {} +

# Interactive -ok: prompt shape, yesno answers, child stdin, -okdir path.
compare_find_stdin() {
  local desc="$1"; local input="$2"; shift 2
  printf '%b' "$input" | LC_ALL=C "$GNU_FIND" "$@" >"$CMP_TMP.gnu.out" 2>"$CMP_TMP.gnu.err"; local g=$?
  printf '%b' "$input" | LC_ALL=C "$RF_FIND" "$@" >"$CMP_TMP.rf.out" 2>"$CMP_TMP.rf.err"; local r=$?
  if diff -q "$CMP_TMP.gnu.out" "$CMP_TMP.rf.out" >/dev/null \
     && diff -q "$CMP_TMP.gnu.err" "$CMP_TMP.rf.err" >/dev/null \
     && [ "$g" = "$r" ]; then
    PASS=$((PASS+1))
    echo "PASS: $desc"
  else
    FAIL=$((FAIL+1))
    echo "FAIL: $desc (gnu exit=$g, rust exit=$r)"
    diff -u "$CMP_TMP.gnu.out" "$CMP_TMP.rf.out" | head -20
    diff -u "$CMP_TMP.gnu.err" "$CMP_TMP.rf.err" | head -20
  fi
}
compare_find_stdin "ok prompt and yes accepted"    "yes\n" "$T/a.txt" -ok echo GOT {} ';'
compare_find_stdin "ok prompt and n rejected"      "n\n"   "$T/a.txt" -ok echo GOT {} ';'
compare_find_stdin "ok rejects leading space"      " y\n"  "$T/a.txt" -ok echo GOT {} ';'
compare_find_stdin "okdir prompt uses pathname"    "n\n"   "$T/sub" -okdir echo GOT {} ';'
compare_find_stdin "ok child stdin is /dev/null"   "y\nSECRET\n" "$T/a.txt" -ok sh -c 'read x && echo GOT:$x || echo NOINPUT' {} ';'
compare_find_stdin "exec inherits stdin ;"         "HELLO\n" "$T/a.txt" -exec sh -c 'read x && echo GOT:$x || echo NOINPUT' {} ';'
compare_find_stdin "exec inherits stdin +"         "HELLO\n" "$T/a.txt" -exec sh -c 'read x && echo GOT:$x || echo NOINPUT' {} '+'

# Output write failures: /dev/full reports the stream, exits 1.
if [ "$(uname -s 2>/dev/null)" = "Linux" ] && [ -c /dev/full ] && [ -w /dev/full ]; then
  LC_ALL=C "$GNU_FIND" "$T/a.txt" -ls >/dev/full 2>"$CMP_TMP.gnu.err"; g=$?
  LC_ALL=C "$RF_FIND" "$T/a.txt" -ls >/dev/full 2>"$CMP_TMP.rf.err"; r=$?
  if diff -q "$CMP_TMP.gnu.err" "$CMP_TMP.rf.err" >/dev/null && [ "$g" = "$r" ]; then
    PASS=$((PASS+1))
    echo "PASS: ls stdout /dev/full diagnostic and exit"
  else
    FAIL=$((FAIL+1))
    echo "FAIL: ls stdout /dev/full (gnu exit=$g, rust exit=$r)"
    diff -u "$CMP_TMP.gnu.err" "$CMP_TMP.rf.err" | head -20
  fi
  for wr_mode in fls fprintf; do
    if [ "$wr_mode" = fls ]; then
      LC_ALL=C "$GNU_FIND" "$T/a.txt" -fls /dev/full >"$CMP_TMP.gnu.out" 2>"$CMP_TMP.gnu.err"; g=$?
      LC_ALL=C "$RF_FIND" "$T/a.txt" -fls /dev/full >"$CMP_TMP.rf.out" 2>"$CMP_TMP.rf.err"; r=$?
    else
      LC_ALL=C "$GNU_FIND" "$T/a.txt" -fprintf /dev/full '%p\n' >"$CMP_TMP.gnu.out" 2>"$CMP_TMP.gnu.err"; g=$?
      LC_ALL=C "$RF_FIND" "$T/a.txt" -fprintf /dev/full '%p\n' >"$CMP_TMP.rf.out" 2>"$CMP_TMP.rf.err"; r=$?
    fi
    if diff -q "$CMP_TMP.gnu.out" "$CMP_TMP.rf.out" >/dev/null \
       && diff -q "$CMP_TMP.gnu.err" "$CMP_TMP.rf.err" >/dev/null \
       && [ "$g" = "$r" ]; then
      PASS=$((PASS+1))
      echo "PASS: $wr_mode /dev/full diagnostic and exit"
    else
      FAIL=$((FAIL+1))
      echo "FAIL: $wr_mode /dev/full (gnu exit=$g, rust exit=$r)"
      diff -u "$CMP_TMP.gnu.err" "$CMP_TMP.rf.err" | head -20
    fi
  done
fi

# -execdir must refuse a PATH containing the current directory or relative entries.
OLD_PATH="$PATH"
PATH="/usr/bin:."
export PATH
compare "execdir unsafe PATH dot"         "$T" -name a.txt -execdir echo {} ';'
PATH="/usr/bin:rel"
export PATH
compare "execdir unsafe PATH relative"    "$T" -name a.txt -execdir echo {} ';'
PATH="$OLD_PATH"
export PATH
compare "execdir safe absolute PATH"      "$T" -name c.txt -execdir pwd ';'

# xargs differential tests
compare_xargs() {
  local desc="$1"; local input="$2"; shift 2
  printf '%b' "$input" | "$GNU_XARGS" "$@" >"$CMP_TMP.gnu.out" 2>/dev/null; local g=$?
  printf '%b' "$input" | "$RF_XARGS" "$@" >"$CMP_TMP.rf.out" 2>/dev/null; local r=$?
  case "$desc" in
    *slot*) sort -u "$CMP_TMP.gnu.out" -o "$CMP_TMP.gnu.out"; sort -u "$CMP_TMP.rf.out" -o "$CMP_TMP.rf.out" ;;
    *-P*) sort "$CMP_TMP.gnu.out" -o "$CMP_TMP.gnu.out"; sort "$CMP_TMP.rf.out" -o "$CMP_TMP.rf.out" ;;
  esac
  if diff -q "$CMP_TMP.gnu.out" "$CMP_TMP.rf.out" >/dev/null && [ "$g" = "$r" ]; then
    PASS=$((PASS+1))
    echo "PASS: xargs $desc"
  else
    FAIL=$((FAIL+1))
    echo "FAIL: xargs $desc (gnu exit=$g, rust exit=$r)"
    diff -u "$CMP_TMP.gnu.out" "$CMP_TMP.rf.out" | head -20
  fi
}

compare_xargs "default echo"        "a b c\n"
compare_xargs "-n 2"                "a b c d e\n" -n 2
compare_xargs "-n 1 quotes"         "'a b' \"c d\" e\\ f\n" -n 1
compare_xargs "-L 1"                "a b\nc d\n" -L 1
compare_xargs "-L 2"                "a\nb\nc\nd\ne\n" -L 2
compare_xargs "-I {}"               "one\ntwo words\n" -I {} printf '[%s]\n' {}
compare_xargs "-i"                  "x\ny\n" -i printf '<%s>\n' {}
compare_xargs "-0"                  "a b\0c\0" -0 -n 1 printf '%s\n'
compare_xargs "-d :"                "x:y:z" -d : -n 1 printf '%s\n'
compare_xargs "-E STOP"             "a\nSTOP\nb\n" -E STOP printf '%s\n'
compare_xargs "empty default"       "" printf 'RAN\n'
compare_xargs "empty -r"            "" -r printf 'RAN\n'
compare_xargs "unmatched quote"     "'oops\n" printf '%s\n'
compare_xargs "-P 4 -n 2"           "0\n1\n2\n3\n4\n5\n" -P 4 -n 2 sh -c 'echo "$@"' _
compare_xargs "exit 123"            "a\n" false
compare_xargs "exit 127"            "a\n" no-such-command-xyz
compare_xargs "-s too small"        "a\nb\n" -s 4 -x printf '%s\n'
# Print only the assigned slot: which item lands in which slot is scheduling-dependent.
# Keep each child alive briefly so both slots are guaranteed to overlap.
compare_xargs "slot var -P 2"       "a\nb\nc\n" -P 2 -n 1 --process-slot-var=SLOT sh -c 'echo "$SLOT"; sleep 0.05' _
compare_xargs "-a - stdin"          "x y\n" -a - -n 1 echo
compare_xargs "-d octal"            "a:b:" -d '\72' -n 1 echo
compare_xargs "-P 0"                "1\n2\n3\n" -P 0 -n 1 echo
compare_xargs "cluster -0rt"         "a\0b\0" -0rt echo
compare_xargs "cluster -rn2"         "a b c d e\n" -rn2 echo
compare_xargs "cluster -rn 2"        "a b c d e\n" -rn 2 echo
compare_xargs "cluster -rl default"  "a b\nc d\n" -rl echo
compare_xargs "cluster -rl3"         "a\nb\nc\nd\ne\n" -rl3 echo
compare_xargs "long --replace optional arg" "one\ntwo words\n" --replace printf '[%s]\n' {}
compare_xargs "long --replace=R"     "one\ntwo words\n" --replace=R printf '[%s]\n' pre-R
compare_xargs "long --eof optional arg" "a\nSTOP\nb\n" --eof echo MARK
compare_xargs "long --eof=STOP"      "a\nSTOP\nb\n" --eof=STOP echo MARK
compare_xargs "abbrev --max-a=2"     "a b c\n" --max-a=2 echo
compare_xargs "abbrev --repl"        "one\ntwo words\n" --repl printf '[%s]\n' pre-{}-post
compare_xargs "abbrev --verb"        "a b c\n" --verb echo
compare_xargs "conflict -I then -n"  "a b\n" -I{} -n 2 echo {}
compare_xargs "conflict -n then -I"  "a b\n" -n 2 -I{} echo {}
compare_xargs "conflict -L then -I"  "a b\n" -L 1 -I{} echo {}
compare_xargs "conflict -I then -L"  "a b\n" -I{} -L 1 echo {}
compare_xargs "-I implies -x"        "abcdefgh\n" -I{} -s 6 echo {}
compare_xargs "default NUL truncation"      "a b\0c d\n" printf '[%s]\n'
compare_xargs "default NUL empty token"     "a b \0c\n" printf '[%s]\n'
compare_xargs "default NUL inside quotes"   "\"q\0w\" x\n" printf '[%s]\n'
compare_xargs "double quote backslash"      "\"a\\ b\"\n" printf '[%s]\n'
compare_xargs "single quote backslash"      "'a\\ b'\n" printf '[%s]\n'
compare_xargs "CRLF kept in token"          $'a\r\nb\r\n' printf '[%s]\n'
compare_xargs "EOF trailing backslash"      $'a\\' printf '[%s]\n'
compare_xargs "escaped newline in token"    $'a\\\nb\n' printf '[%s]\n'
compare_xargs "-L trailing blank continues" "a \nb\nc\n" -L 1 printf '[%s]\n'
compare_xargs "-L trailing tab continues"   $'a\t\nb\n' -L 1 printf '[%s]\n'
compare_xargs "-L implies -x"               "a b\n" -L 1 -s 5 echo
compare_xargs "-n clears -L implied -x"     "aaaaa b\n" -L 1 -n 2 -s 12 echo
compare_xargs "-I preserves spacing"        "a   b\t c\n" -I{} printf '[%s]\n' {}
compare_xargs "-I strips leading only"      "  lead  x  \n" -I{} printf '[%s]\n' {}
compare_xargs "-I quotes stripped"          "a \"b c\" d\n" -I{} printf '[%s]\n' {}
compare_xargs "-I physical lines"           "a \nb\nc\n" -I{} printf '[%s]\n' {}
compare_xargs "-I NUL truncates line"       "a\0b\nc\n" -I{} printf '[%s]\n' {}
compare_xargs "-I empty input no run"       "" -I{} printf '[%s]\n' 'x{}y'
compare_xargs "-I whitespace-only no run"   "   \n" -I{} echo MARK
compare_xargs "-I empty quoted line"        "\"\"\nx\n" -I{} printf '[%s]\n' {}
compare_xargs "-I escaped newline"          $'a\\\nb\nc\n' -I{} printf '[%s]\n' {}
compare_xargs "-I lone backslash EOF"       $'\\' -I{} printf '[%s]\n' {}
compare_xargs "-d NUL silent truncation"    "a\0b:c\n" -d : -n1 printf '<%s>\n'
compare_xargs "unmatched quote partial exec" "a \"b\n" printf '[%s]\n'
compare_xargs "-I unmatched partial exec"   "good\nbad \"q\n" -I{} printf '[%s]\n' {}
compare_xargs "-E STOP ignores malformed tail" "one\nSTOP\na \"b\n" -E STOP printf '<%s>\n'
compare_xargs "empty --replace= no initial args" "a\nb\n" --replace= echo
# -s/exit-if-size/tokenizer/replace-mode boundaries.
compare_xargs "-x alone has no effect on -s overflow" "aaaa bbbb cc\n" -s 13 -x echo
compare_xargs "-x with -n dies on -s overflow"  "aaaa bbbb cc\n" -s 13 -x -n 10 echo
compare_xargs "-L implies -x on -s overflow"    "aaaa bbbb cc\n" -s 13 -L 10 echo
compare_xargs "-I implies -x on -s overflow"    "XXXX\n" -I{} -s 8 echo {}
compare_xargs "-s 0 clamps with warning"        "a\n" -s 0 echo
compare_xargs "minimal -s fits exactly"         "a\n" -s 6 echo
compare_xargs "minimal -s overflows"            "ab\n" -s 7 echo
compare_xargs "argument line too long plain"    "aaaaaaaa\n" -s 8 echo
compare_xargs "argument line too long -x -n"    "aaaaaaaa\n" -s 8 -x -n 1 echo
compare_xargs "line too long keeps prior batch" "ok aaaaaaaa zz\n" -s 12 echo
compare_xargs "line too long drops pending -x -n" "ok aaaaaaaa zz\n" -s 12 -x -n 2 echo
compare_xargs "cannot fit single argument"      "a\n" -s 4 echo
compare_xargs "replace command too long"        "X\n" -I "" -s 12 echo hi
compare_xargs "-I -n1 keeps replace silently"   "a b\n" -I{} -n 1 printf '[%s]\n' {}
compare_xargs "-i -n1 keeps replace silently"   "a b\n" -i -n 1 printf '[%s]\n' {}
compare_xargs "--max-lines bare defaults to 1"  "a b\nc d\n" --max-lines echo
compare_xargs "--max-lines=2"                   "a\nb\nc\nd\ne\n" --max-lines=2 echo
compare_xargs "-l2 attached"                    "a b\nc d\ne\n" -l2 echo
compare_xargs "-l optional arg leaves command"  "a b\nc d\n" -l 2 echo
compare_xargs "cluster -rl2 attached"           "a b\nc d\ne\n" -rl2 echo
compare_xargs "-d tab escape"                   $'a\tb\t' -d '\t' -n1 printf '<%s>\n'
compare_xargs "-d newline escape"               $'a\nb\n' -d '\n' -n1 printf '<%s>\n'
compare_xargs "-d hex escape"                   "a:b:" -d '\x3a' -n1 printf '<%s>\n'
compare_xargs "-d bare hex is NUL"              "a\0b" -d '\x' -n1 printf '<%s>\n'
compare_xargs "two args after -s and -n"        "a b\n" -s 13 -n 1 echo
# Compare stdout, stderr and exit code under an identical minimal environment
# (needed for --show-limits/ARG_MAX numbers and -t trace quoting).
compare_xargs_full() {
  local desc="$1"; local input="$2"; shift 2
  printf '%b' "$input" | env -i LC_ALL=C PATH="$OLD_PATH" "$GNU_XARGS" "$@" >"$CMP_TMP.gnu.out" 2>"$CMP_TMP.gnu.err"; local g=$?
  printf '%b' "$input" | env -i LC_ALL=C PATH="$OLD_PATH" "$RF_XARGS" "$@" >"$CMP_TMP.rf.out" 2>"$CMP_TMP.rf.err"; local r=$?
  if diff -q "$CMP_TMP.gnu.out" "$CMP_TMP.rf.out" >/dev/null \
     && diff -q "$CMP_TMP.gnu.err" "$CMP_TMP.rf.err" >/dev/null \
     && [ "$g" = "$r" ]; then
    PASS=$((PASS+1))
    echo "PASS: xargs $desc"
  else
    FAIL=$((FAIL+1))
    echo "FAIL: xargs $desc (gnu exit=$g, rust exit=$r)"
    diff -u "$CMP_TMP.gnu.out" "$CMP_TMP.rf.out" | head -20
    diff -u "$CMP_TMP.gnu.err" "$CMP_TMP.rf.err" | head -20
  fi
}

compare_xargs_full "empty -I with initial args" "X\n" -I "" echo hi
compare_xargs "-E ignored with -0"          "a\0STOP\0b\0" -0 -E STOP printf '<%s>\n'
compare_xargs_full "--show-limits stderr"   "a\n" --show-limits echo
compare_xargs_full "-s clamp warning"       "a\n" -s 999999999 echo
compare_xargs_full "-t shell escape trace"  "a b\0a\tb\0plain\0a'b\0" -0 -t -n 1 printf '[%s]\n'
# Option/number diagnostics, warning wording, error-path stderr alignment.
compare_xargs_full "number error -n x"          "a\n" -n x echo
compare_xargs_full "number error -n 0"          "a\n" -n 0 echo
compare_xargs_full "number error -n -3"         "a\n" -n -3 echo
compare_xargs_full "number -n +2 accepted"      "a b c\n" -n +2 echo
compare_xargs_full "number -n leading space"    "a b c\n" -n " 2" echo
compare_xargs_full "number -s x"                "a\n" -s x echo
compare_xargs_full "number -s 0 warning"        "a\n" -s 0 echo
compare_xargs_full "number -s -1 warning"       "a\n" -s -1 echo
compare_xargs_full "number -L 0 label"          "a\n" -L 0 echo
compare_xargs_full "number -l0 label"           "a b\n" -l0 echo
compare_xargs_full "number -l-3 label"          "a\n" -l-3 echo
compare_xargs_full "number --max-lines=0 label" "a\n" --max-lines=0 echo
compare_xargs_full "number --max-lines=x label" "a\n" --max-lines=x echo
compare_xargs_full "number -P 2147483648"       "a\n" -P 2147483648 echo
compare_xargs_full "number -P x"                "a\n" -P x echo
compare_xargs_full "number -P -1"               "a\n" -P -1 echo
compare_xargs_full "warning -I then -n"         "a b\n" -I{} -n 2 echo {}
compare_xargs_full "warning -n then -I"         "a b\n" -n 2 -I{} echo {}
compare_xargs_full "warning -L then -n"         "a b\n" -L 1 -n 2 echo
compare_xargs_full "warning -l2 then -n"        "a b\n" -l2 -n 3 echo
compare_xargs_full "warning --max-lines=2 then -I" "a b\n" --max-lines=2 -I{} echo {}
compare_xargs_full "warning -n then -L"         "a b\n" -n 2 -L 3 echo
compare_xargs_full "warning --max-lines bare then -n" "a b\n" --max-lines -n 2 echo
compare_xargs_full "warning -n then -l2"         "a b\n" -n 2 -l2 echo
compare_xargs_full "warning -I then -l2"         "a b\n" -I{} -l2 echo {}
compare_xargs "no warning -L then -l"           "a b\nc d\n" -L 2 -l3 echo
compare_xargs_full "slot var includes ="        "a\n" --process-slot-var=A=B echo
compare_xargs_full "slot var empty"             "a\n" --process-slot-var= echo
compare_xargs_full "slot var assigned"          "a\n" -P 1 --process-slot-var=MYSLOT sh -c 'echo "$MYSLOT"' _
compare_xargs_full "unknown long option"        "a\n" --zzz echo
compare_xargs_full "ambiguous long --max="      "a\n" --max=2 echo
compare_xargs_full "ambiguous long --e"         "a\n" --e echo
compare_xargs_full "ambiguous long --ver"       "a\n" --ver echo
compare_xargs_full "long option refuses argument" "a\n" --verbose=1 echo
compare_xargs_full "long option missing argument" "a\n" --max-args
compare_xargs_full "short option missing argument" "a\n" -n
compare_xargs_full "unknown short option"       "a\n" -Z echo
compare_xargs_full "bad option before --help"   "a\n" -zz --help
compare_xargs_full "bad number before --version" "a\n" -n x --version
compare_xargs_full "-E warning with -0"         $'a\0b\0' -0 -E STOP printf '<%s>\n'
compare_xargs_full "-E warning with -d"         "a:b:" -d : -E STOP printf '<%s>\n'
compare_xargs_full "-a missing input file"      "" -a /no/such/rf-input-file printf '<%s>\n'
compare_xargs_full "spawn missing command"      "a\n" no-such-command-xyz
compare_xargs_full "cannot fit single argument stderr" "a\n" -s 4 echo
compare_xargs_full "argument line too long stderr" "aaaaaaaa\n" -s 8 echo
compare_xargs_full "-x -n argument list too long stderr" "aaaa bbbb cc\n" -s 13 -x -n 10 echo
compare_xargs_full "-L argument list too long stderr" "aaaa bbbb cc\n" -s 13 -L 10 echo
compare_xargs_full "-I argument list too long stderr" "X\n" -I{} -s 8 echo {}
compare_xargs_full "-I replace command too long stderr" "X\n" -I "" -s 12 echo hi
compare_xargs_full "bad -d escape sequence"     "a\n" -d '\q' -n1 echo
compare_xargs_full "bad -d non-escape"          "a\n" -d ab -n1 echo
compare_xargs_full "bad -d hex overflow"        "a\n" -d '\x100' -n1 echo
compare_xargs_full "bad -d octal overflow"      "a\n" -d '\777' -n1 echo
compare_xargs_full "bad -d hex trailing"        "a\n" -d '\xZZ' -n1 echo
compare_xargs_full "bad -d empty"               "a\n" -d '' -n1 echo
# T4: signal/255 aborts, partial failure, spawn failures and ENOEXEC fallback.
compare_xargs_full "signal aborts remaining batches" "a\nb\n" -n1 sh -c 'if [ "$1" = a ]; then kill -TERM $$; fi; echo ran:$1' _
compare_xargs_full "exit 255 aborts remaining batches" "a\nb\n" -n1 sh -c 'if [ "$1" = a ]; then exit 255; fi; echo ran:$1' _
compare_xargs_full "child exit 4 continues batches" "a\nb\n" -n1 sh -c 'echo "ran:$1"; exit 4' _
compare_xargs_full "spawn bad shebang"          "a\n" "$BAD_INTERP"
compare_xargs_full "spawn non-executable command" "a\n" "$NOEXEC_SCRIPT"
compare_xargs_full "spawn directory command"    "a\n" "$CMDDIR"
compare_xargs_full "spawn plain script fallback" "a\n" "$PLAIN_EXEC"
if [ "$(uname -s 2>/dev/null)" = "Linux" ]; then
  # Directory input makes getc fail; GNU treats the read error as EOF.
  compare_xargs_full "-a directory read error as EOF" "" -a "$F0/emptydir" echo
fi

if [ "$(uname -s 2>/dev/null)" = "Linux" ]; then
  compare_xargs_full "non-UTF-8 default argv" "a\\xffb\n" printf '<%s>'
  compare_xargs_full "non-UTF-8 -0 argv" "x\\xffy\0" -0 printf '<%s>'
  compare_xargs_full "non-UTF-8 -d argv" "m\\xffn:\\xfe:" -d : printf '<%s>'
  compare_xargs_full "non-UTF-8 -I argv" "p\\xffq r\n" -I{} printf '<%s>' 'pre-{}'
  compare_xargs_full "non-UTF-8 -t trace" "a\\xffb\0\\xff\0" -0 -t -n 1 printf '<%s>'
  printf 'filearg\xfe\n' > "$TMP/raw_in_$'\xff'"
  compare_xargs_full "non-UTF-8 CLI -a file" "" -a "$TMP/raw_in_$'\xff'" printf '<%s>'
  compare_xargs_full "non-UTF-8 CLI initial-arg" "item\n" printf '<%s>' $'pre\xff'
  compare_xargs_full "non-UTF-8 CLI -I pattern" "line\n" -I $'R\xff' printf '[%s]' $'aR\xffb'
  compare_xargs_full "non-UTF-8 CLI -E sentinel" $'a\nSTOP\xff\nb\n' -E $'STOP\xff' printf '<%s>'
  compare_xargs_full "non-UTF-8 CLI -t trace" "" -t printf '<%s>' $'pre\xff'
  # T4: raw high-byte delimiters and raw diagnostics.
  compare_xargs_full "non-UTF-8 raw -d accepted" "abc\n" -d $'\377' -n1 printf '<%s>\n'
  compare_xargs_full "non-UTF-8 raw -d invalid diagnostic" "a\n" -d "$(printf 'a\377')" -n1 echo
  compare_xargs_full "non-UTF-8 raw long option diagnostic" "a\n" $'--zz\xff' echo
  compare_xargs_full "non-UTF-8 raw missing command diagnostic" "a\n" "$TMP/no_$(printf '\377')cmd"
  compare_xargs_full "non-UTF-8 CLI -a missing file diagnostic" "" -a "$TMP/miss_in_$(printf '\377')" echo
fi

# -o (--open-tty) needs a controlling terminal; exercise it under `script`
# when available (util-linux, Linux CI).
if [ "$(uname -s 2>/dev/null)" = "Linux" ] && command -v script >/dev/null 2>&1; then
  tty_out_gnu="$(script -qec "printf 'a b\n' | '$GNU_XARGS' -o sh -c 'test -t 0 && echo tty-stdin'" /dev/null 2>/dev/null | tr -d '\r')"
  tty_out_rf="$(script -qec "printf 'a b\n' | '$RF_XARGS' -o sh -c 'test -t 0 && echo tty-stdin'" /dev/null 2>/dev/null | tr -d '\r')"
  if [ "$tty_out_gnu" = "$tty_out_rf" ] && [ "$tty_out_rf" = "tty-stdin" ]; then
    PASS=$((PASS+1))
    echo "PASS: xargs -o reopens /dev/tty on child stdin"
  else
    FAIL=$((FAIL+1))
    echo "FAIL: xargs -o tty (gnu='$tty_out_gnu', rust='$tty_out_rf')"
  fi
  prompt_out_gnu="$(printf 'y\ny\n' | script -qec "printf 'a\nb\n' | '$GNU_XARGS' -p -n1 echo" /dev/null 2>/dev/null | tr -d '\r')"
  prompt_out_rf="$(printf 'y\ny\n' | script -qec "printf 'a\nb\n' | '$RF_XARGS' -p -n1 echo" /dev/null 2>/dev/null | tr -d '\r')"
  if [ "$prompt_out_gnu" = "$prompt_out_rf" ] && printf '%s' "$prompt_out_rf" | grep -Fq 'echo a?...'; then
    PASS=$((PASS+1))
    echo "PASS: xargs -p prompt and line draining match GNU"
  else
    FAIL=$((FAIL+1))
    echo "FAIL: xargs -p prompt (gnu='$prompt_out_gnu', rust='$prompt_out_rf')"
  fi
  if command -v setsid >/dev/null 2>&1; then
    printf 'a\n' | setsid -w "$GNU_XARGS" -p -n1 echo >"$CMP_TMP.gnu.out" 2>"$CMP_TMP.gnu.err"; g=$?
    printf 'a\n' | setsid -w "$RF_XARGS" -p -n1 echo >"$CMP_TMP.rf.out" 2>"$CMP_TMP.rf.err"; r=$?
    if diff -q "$CMP_TMP.gnu.out" "$CMP_TMP.rf.out" >/dev/null \
       && diff -q "$CMP_TMP.gnu.err" "$CMP_TMP.rf.err" >/dev/null \
       && [ "$g" = "$r" ]; then
      PASS=$((PASS+1))
      echo "PASS: xargs -p without controlling terminal matches GNU"
    else
      FAIL=$((FAIL+1))
      echo "FAIL: xargs -p no-tty (gnu exit=$g, rust exit=$r)"
      diff -u "$CMP_TMP.gnu.err" "$CMP_TMP.rf.err" | head -20
    fi
  fi
fi

echo
echo "Total: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]