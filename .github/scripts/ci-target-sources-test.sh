#!/usr/bin/env bash
# Tests for ci-target-sources.py, with real cargo builds of a small crate in
# checkouts that share one target directory, as runner registrations share a
# cache slot.
set -uo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SUT="${CI_TARGET_SOURCES_SUT:-$here/ci-target-sources.py}"
EXPECTED_CASES=23
command -v cargo >/dev/null || { echo "FAIL - cargo is not on PATH"; exit 1; }
T=$(realpath "$(mktemp -d)"); trap 'rm -rf "$T"' EXIT
unset CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR RUSTFLAGS
export CARGO_TERM_COLOR=never # the job sets `always`, which splits the words matched below
cases=0 failed=0 out=""
check() { cases=$((cases + 1)); if eval "$2"; then echo "ok   - $1"; else failed=$((failed + 1)); echo "FAIL - $1"; printf '%s\n' "$out" | sed 's/^/      | /' | tail -n 15; fi; }

lib() { printf 'pub fn word() -> &%sstatic str { "%s" }\n' "'" "$2" > "$T/$1/src/lib.rs"; }
version() { printf '[package]\nname = "demo"\nversion = "%s"\nedition = "2021"\n[workspace]\n' "$2" > "$T/$1/Cargo.toml"; }
checkout() { # name word: a checkout whose files are two hours old
  local d="$T/$1"
  mkdir -p "$d/src/bin" "$d/tests"
  version "$1" 0.1.0; lib "$1" "$2"
  printf '/target\nCargo.lock\n' > "$d/.gitignore"
  printf 'fn main() {}\n' > "$d/src/bin/tool.rs"
  printf 'odd\n' > "$d/src/"$'a "file"\t\\n.txt'
  cat > "$d/tests/t.rs" <<'R'
#[test]
fn t() {
    println!("word={}", demo::word());
    let bin = env!("CARGO_BIN_EXE_tool");
    println!("bin={bin} ran={}", std::process::Command::new(bin).status().is_ok());
}
R
  # One variable per file, so each name in the script's pattern is needed.
  cat > "$d/tests/d.rs" <<'R'
#[test]
fn d() {
    println!("dir={}.", env!("CARGO_MANIFEST_DIR"));
}
R
  cat > "$d/tests/m.rs" <<'R'
#[test]
fn m() {
    println!("tmp={}.", env!("CARGO_TARGET_TMPDIR"));
}
R
  ln -s "$T/target" "$d/target"
  git -C "$d" init -q; aged "$1"
}
aged() { git -C "$T/$1" add -A; find "$T/$1" -path "$T/$1/.git" -prune -o -type f -exec touch -d '2 hours ago' {} +; }
begin() { out=$(cd "$T/$1" && python3 -I -B "$SUT" target 2>&1); }
build() { out=$(cd "$T/$1" && cargo test -v --offline --test t --test d --test m -- --nocapture 2>&1); }
job() { begin "$1"; build "$1"; }
says() { printf '%s\n' "$out" | grep -Fq -- "$1"; }
fresh_slot() { rm -rf "$T/target"; mkdir "$T/target"; }

# The control: without the script the second checkout is served the first's.
fresh_slot; checkout a good; checkout b bad
build a; build b
check "(control) without the script, b tests a's code" 'says "word=good"'
check "(control) ...and has a's directory compiled in" 'says "dir=$T/a."'

fresh_slot
begin a; check "(first) with no record every file counts as changed" 'says "8 of 8 files differ"'
build a
begin b; check "(contents) the file that differs is counted, and the three that name a cargo directory" 'says "4 of 8 files differ"'
build b; check "(contents) b tests its own code" 'says "word=bad"'
begin b; check "(same checkout) nothing is counted" 'says "0 of 8 files differ"'
build b; check "(same checkout) ...and nothing is rebuilt" 'says "Fresh demo" && ! says "Dirty demo" && ! says "Compiling demo"'

# The same tree in another directory: only the directory differs.
checkout c bad; mv "$T/b/target" "$T/b/target.gone"
begin c; check "(directory) only the files that name a cargo directory are counted" 'says "3 of 8 files differ"'
build c
check "(directory) its own directory is compiled in" 'says "dir=$T/c."'
check "(directory) its own temporary directory is compiled in" 'says "tmp=$T/c/target/tmp."'
check "(directory) its helper runs though b has no target link" 'says "bin=$T/c/target/debug/tool ran=true"'
mv "$T/b/target.gone" "$T/b/target"

# A target keeps one build per dependency set or version. A job that builds a
# second one must not make the first one's old contents look current.
fresh_slot; job a
lib c new; version c 0.2.0; aged c; job c
lib b new; aged b; job b
check "(two builds) a build two jobs back is not taken for this tree" 'says "word=new"'

# The clock steps back an hour after a build: every time in the target, and in
# the record, is then in the future.
fresh_slot; job a
find "$T/target" -type f -exec touch -d '1 hour' {} +
python3 - "$T/target/.ci-target-sources.json" <<'P'
import json, sys
r = json.load(open(sys.argv[1]))
json.dump({p: [i, t + 3590 * 10**9] for p, (i, t) in r.items()}, open(sys.argv[1], "w"))
P
job b; check "(clock) b tests its own code after the clock stepped back" 'says "word=new"'

# Stopped jobs: the record is written, the build is not made.
fresh_slot; job a; begin b; begin a; build a
check "(stopped) a after a stopped b tests its own code" 'says "word=good"'
begin b; job b; check "(stopped) b after a stopped b tests its own code" 'says "word=new"'

# A file removed and put back unchanged, with a job in between.
job a; cp "$T/a/tests/t.rs" "$T/t.rs"; git -C "$T/a" rm -q --cached tests/t.rs; rm "$T/a/tests/t.rs"; begin a
mkdir -p "$T/a/tests"; cp "$T/t.rs" "$T/a/tests/t.rs"; aged a
begin a; check "(re-added) a file that comes back counts as changed" 'says "1 of 8 files differ"'

# A tracked link that moves to another file.
mv "$T/a/src/lib.rs" "$T/a/src/one.rs"; sed 's/good/two/' "$T/a/src/one.rs" > "$T/a/src/two.rs"
ln -s one.rs "$T/a/src/lib.rs"; aged a; job a; check "(link) the linked file is built" 'says "word=good"'
ln -sfn two.rs "$T/a/src/lib.rs"; aged a; job a; check "(link) a link that moved is followed" 'says "word=two"'

printf '{"src/lib.rs": 3' > "$T/target/.ci-target-sources.json"; begin a
check "(damaged) an unreadable record counts every file as changed" 'says "unreadable record" && says "10 of 10 files differ"'

printf '{"src/lib.rs": ["x", Infinity]}' > "$T/target/.ci-target-sources.json"; begin a
check "(damaged) so does a record whose time is not a number" 'says "unreadable record"'

mkdir "$T/empty"; git -C "$T/empty" init -q; mkdir "$T/other"
out=$(cd "$T/empty" && python3 -I -B "$SUT" "$T/other" 2>&1); check "(refuse) a checkout with no files fails" "[ $? = 1 ]"
out=$(cd "$T/a" && python3 -I -B "$SUT" "$T/none" 2>&1); check "(refuse) a target that is not there fails" "[ $? = 1 ]"
out=$(cd "$T/a" && python3 -I -B "$SUT" 2>&1); check "(refuse) a missing argument is a usage error" "[ $? = 2 ]"

if [ "$cases" -ne "$EXPECTED_CASES" ]; then echo "FAIL - $cases cases ran, this file defines $EXPECTED_CASES"; failed=$((failed + 1)); fi
echo; echo "$cases cases, $failed failed"; [ "$failed" -eq 0 ]
