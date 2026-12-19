"""Install or restore the macOS client without launching it or touching user data."""

import argparse
import fcntl
import os
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile
from datetime import datetime

APP = "Shutong.app"
PREFIX = ".shutong-backup."


def verify(app):
    if app.is_symlink() or not (app / "Contents/MacOS").is_dir():
        raise ValueError(f"Invalid application bundle: {app}")
    with (app / "Contents/Info.plist").open("rb") as stream:
        info = plistlib.load(stream)
    if info.get("CFBundleIdentifier") != "com.shutong.desktop":
        raise ValueError("Unexpected bundle identifier")
    subprocess.run(["/usr/bin/codesign", "--verify", "--deep", "--strict", app], check=True)
    return info.get("CFBundleShortVersionString", "unknown")


def history(root):
    # Include the six-character IDs used by the previous shell installer.
    backups = [p for p in root.glob(PREFIX + "*")
               if re.fullmatch(r"[a-zA-Z0-9_-]{6,8}", p.name[len(PREFIX):])
               and not p.is_symlink() and p.is_dir() and p.stat().st_uid == os.getuid()
               and (p / APP).is_dir() and not (p / APP).is_symlink()]
    return sorted(backups, key=lambda p: p.stat().st_mtime_ns, reverse=True)


def describe(app):
    try:
        return verify(app)
    except (OSError, ValueError, plistlib.InvalidFileException, subprocess.CalledProcessError):
        return "unverified"


def install(root, source, backups):
    destination = root / APP
    if destination.is_symlink() or (destination.exists() and not destination.is_dir()):
        raise ValueError("Unexpected installation path")
    version = verify(source)
    with tempfile.TemporaryDirectory(prefix=".shutong-install.", dir=root) as stage:
        candidate = Path(stage) / APP
        subprocess.run(["/usr/bin/ditto", source, candidate], check=True)
        verify(candidate)
        status = subprocess.run(["/usr/bin/pgrep", "-f",
                                 "^" + re.escape(str(destination / "Contents/MacOS")) + "/"],
                                stdout=subprocess.DEVNULL).returncode
        if status != 1:
            raise ValueError("Quit Shutong before installing or restoring the client.")
        previous = None
        if destination.exists():
            previous = Path(tempfile.mkdtemp(prefix=PREFIX, dir=root))
            destination.rename(previous / APP)
        try:
            candidate.rename(destination)
        except BaseException:
            if previous:
                (previous / APP).rename(destination)
            raise
    print(f"Installed Shutong {version}. User data was not changed.")
    if previous:
        print(f"Undo: bash scripts/install_app.sh --rollback {previous.name[len(PREFIX):]}")
        # Rotate only known app bundles after a successful replacement.
        for old in backups[1:]:
            try:
                shutil.rmtree(old / APP)
                old.rmdir()
            except OSError as error:
                print(f"Could not prune {old}: {error}", file=sys.stderr)


def main(root, argv):
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_mutually_exclusive_group(required=True)
    actions.add_argument("bundle", nargs="?", type=Path)
    actions.add_argument("--list", action="store_true", help="Show installed and backup versions")
    actions.add_argument("--rollback", nargs="?", const="", metavar="ID",
                         help="Restore the most recent backup or a listed ID")
    args = parser.parse_args(argv)
    fd = os.open(root, os.O_RDONLY)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        backups = history(root)
        if args.list:
            app = root / APP
            print("Installed:", describe(app) if app.exists() else "none")
            if not backups:
                print("No local backups available.")
            for backup in backups:
                date = datetime.fromtimestamp(backup.stat().st_mtime).isoformat(timespec="seconds")
                print(backup.name[len(PREFIX):], date, describe(backup / APP))
            return
        source = args.bundle
        if args.rollback is not None:
            matches = [p for p in backups if not args.rollback or p.name == PREFIX + args.rollback]
            if not matches:
                raise ValueError("No matching backup. Run --list to see available IDs.")
            source = matches[0] / APP
        install(root, source, backups)
    finally:
        os.close(fd)


if __name__ == "__main__":
    try:
        main(Path("/Applications"), sys.argv[1:])
    except (OSError, ValueError, plistlib.InvalidFileException, subprocess.CalledProcessError) as exc:
        sys.exit(f"Installation failed: {exc}")
