#!/usr/bin/env python3
"""Make cargo rebuild what a shared target was built from differently.

    ci-target-sources.py <target dir>

Run it in the checkout, under the slot's lock, before the first cargo command.

WHY. A self-hosted job builds in a cache slot that every runner registration of
the account shares, each from its own checkout directory. cargo decides whether
a build is fresh by comparing file times, and a checkout leaves the times of
files it did not change alone. So a file whose content differs from what the
slot was built from can still be older than that build. cargo then reports
Fresh and the job tests another checkout's code. The directory is not
compared either: env!("CARGO_MANIFEST_DIR") and env!("CARGO_BIN_EXE_<name>")
stay the paths of the checkout that compiled them. Both were reproduced with
cargo 1.95.0 on 2026-12-26; the second is why
cli_gen_workflow_check_and_import_refusals failed with "No such file" in runs
51933621426 and 51933785896.

HOW. A record inside the target holds, for each tracked file, its content's id
and the time the slot last changed TO that content. A file whose id matches gets
the recorded time; any other gets the time now, and a new entry. So a file is
never older than the last build made from other content, whichever of the crate's
builds in the target that was: a target keeps one per dependency set, and a job
refreshes only its own. "Now" is never earlier than the newest build in the
target, so a clock that stepped back does not break this. A Rust file that names one of cargo's directory
variables has the checkout directory in its id. The record is written before
anything is built, so a job stopped at any point leaves it right.

The record lives in the target, so clearing the target clears it. A job that
builds in the target without running this breaks the guarantee; rust-ci.yml
renamed the slot's entry when this arrived so that older workflow versions do
not.
"""

import glob
import json
import os
import re
import subprocess
import sys
import time

RECORD = ".ci-target-sources.json"
# The name in quotes, as env!() takes it, so that prose naming it costs nothing;
# include_dir!() and its like take it with a `$`.
DIRECTORY_VARIABLE = re.compile(rb'"\$?CARGO_(MANIFEST_DIR|BIN_EXE_|TARGET_TMPDIR)')


def tracked():
    """(mode, blob, path) of every tracked file; submodules have no content."""
    out = subprocess.run(["git", "ls-files", "-s", "-z"], check=True, stdout=subprocess.PIPE).stdout
    for row in filter(None, out.split(b"\0")):
        meta, path = row.split(b"\t", 1)
        mode, blob, _stage = meta.decode().split(" ")
        if mode != "160000":
            yield mode, blob, os.fsdecode(path)


def load(record):
    try:
        with open(record, encoding="utf-8", errors="surrogateescape") as f:
            return {path: (str(i), int(t)) for path, (i, t) in json.load(f).items()}
    except FileNotFoundError:
        return {}
    except (ValueError, TypeError, AttributeError, OverflowError) as e:
        print(f"ci-target-sources: unreadable record ({e}); every file counts as changed")
        return {}


def newest_build(target):
    """The latest file time cargo compares sources with, 0 if none."""
    newest = 0
    for profile in ("*", "*/*"):  # target/debug, target/<triple>/debug
        for path in glob.iglob(os.path.join(glob.escape(target), profile, ".fingerprint", "*", "*")):
            newest = max(newest, os.stat(path).st_mtime_ns)
    return newest


def main(argv):
    if len(argv) != 2:
        print("usage: ci-target-sources.py <target dir>", file=sys.stderr)
        return 2
    target = os.path.realpath(argv[1])
    if not os.path.isdir(target):
        print(f"ci-target-sources: {argv[1]} is not a directory", file=sys.stderr)
        return 1
    top = subprocess.run(["git", "rev-parse", "--show-toplevel"], check=True, stdout=subprocess.PIPE).stdout
    root = os.fsdecode(top[:-1])
    os.chdir(root)

    ids, links = {}, set()
    for mode, blob, path in tracked():
        ids[path] = f"{mode} {blob}"
        if mode == "120000":
            links.add(path)
        elif path.endswith(".rs"):
            with open(path, "rb") as f:
                if DIRECTORY_VARIABLE.search(f.read()):
                    ids[path] += f" {root}"
    if not ids:
        print(f"ci-target-sources: git lists no files in {root}", file=sys.stderr)
        return 1

    record = os.path.join(target, RECORD)
    then = load(record)
    # The clock may have stepped back since the last build.
    now = max([time.time_ns(), newest_build(target) + 1] + [t + 1 for _, t in then.values()])
    changed = {path for path, i in ids.items() if then.get(path, ("", 0))[0] != i}
    if changed & links:
        # A link that moved changes what cargo reads under other names too.
        changed = set(ids)
    entries = {path: (i, now if path in changed else then[path][1]) for path, i in ids.items()}

    for path, (_, t) in entries.items():
        if path not in links:
            os.utime(path, ns=(t, t))
    with open(record + ".new", "w", encoding="utf-8", errors="surrogateescape") as f:
        json.dump(entries, f, ensure_ascii=False)
        f.flush()
        os.fsync(f.fileno())
    os.replace(record + ".new", record)
    print(f"ci-target-sources: {len(changed)} of {len(ids)} files differ from what this target was built from")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
