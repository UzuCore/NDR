"""Create/remove the isolated NTFS fixture used by qa_ndr_large_listing.ps1.

The directory is fixed below this repository's target. Never run against a
user-selected folder. All created entries are empty regular files.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import stat
import time

ROOT = Path(__file__).resolve().parents[1] / "target" / "batch2080-fixture"
OWNER = "NDR-batch2080-fixture"
MARKER = ROOT / "owner.json"
LIST = ROOT / "list"
EMPTY = ROOT / "empty"
NAME = re.compile(r"file-[0-9]{7}\.txt\Z")


def reject_reparse(path):
    st = path.lstat()
    if stat.S_ISLNK(st.st_mode) or getattr(st, "st_file_attributes", 0) & 0x400:
        raise RuntimeError(f"Unexpected reparse point: {path}")
    return st


def owned():
    if not ROOT.is_dir() or not MARKER.is_file():
        raise RuntimeError("Missing owned fixture")
    for path in (ROOT, MARKER, LIST, EMPTY):
        reject_reparse(path)
    if json.loads(MARKER.read_text(encoding="utf-8"))["owner"] != OWNER:
        raise RuntimeError("Invalid owned fixture marker")
    if not LIST.is_dir() or not EMPTY.is_dir() or any(EMPTY.iterdir()):
        raise RuntimeError("Unexpected fixture contents")


def validate_entry(entry):
    if not NAME.fullmatch(entry.name):
        raise RuntimeError(f"Unexpected fixture entry: {entry.name}")
    st = entry.stat(follow_symlinks=False)
    if not stat.S_ISREG(st.st_mode) or st.st_size != 0 or getattr(st, "st_file_attributes", 0) & 0x400:
        raise RuntimeError(f"Not an empty owned regular file: {entry.name}")


def create(count):
    if not ROOT.exists():
        ROOT.mkdir(parents=True)
        MARKER.write_text(json.dumps({"owner": OWNER, "created": time.time()}), encoding="utf-8")
        LIST.mkdir()
        EMPTY.mkdir()
    owned()
    with os.scandir(LIST) as items:
        existing = 0
        for entry in items:
            validate_entry(entry)
            existing += 1
    if existing > count:
        raise RuntimeError("Fixture exceeds requested count; use explicit cleanup")
    started = time.monotonic()
    for i in range(existing, count):
        if i % 10000 == 0:
            if shutil.disk_usage(ROOT).free <= 5 * 1024**3:
                raise RuntimeError("Disk safety threshold reached")
            print(f"FIXTURE {i}/{count} elapsed={time.monotonic()-started:.1f}s", flush=True)
        with (LIST / f"file-{i:07d}.txt").open("xb"):
            pass
    print(f"FIXTURE {count}/{count} elapsed={time.monotonic()-started:.1f}s", flush=True)


def cleanup():
    owned()
    if {p.name for p in ROOT.iterdir()} != {"owner.json", "list", "empty"}:
        raise RuntimeError("Unexpected owned fixture root contents")
    # Validate the entire fixture before unlinking anything; then check each
    # entry again during removal. Do not recursively delete other trees.
    with os.scandir(LIST) as items:
        count = 0
        for entry in items:
            validate_entry(entry)
            count += 1
    with os.scandir(LIST) as items:
        removed = 0
        for entry in items:
            validate_entry(entry)
            os.unlink(entry.path)
            removed += 1
            if removed % 100000 == 0:
                print(f"CLEANUP {removed}/{count}", flush=True)
    LIST.rmdir()
    EMPTY.rmdir()
    MARKER.unlink()
    ROOT.rmdir()
    print(f"CLEANUP {removed}/{count} complete", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--count", type=int, default=1000000)
    parser.add_argument("--cleanup", action="store_true")
    args = parser.parse_args()
    if not 1 <= args.count <= 1000000:
        parser.error("count must be between 1 and 1000000")
    cleanup() if args.cleanup else create(args.count)
