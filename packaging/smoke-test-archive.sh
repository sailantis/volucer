#!/usr/bin/env bash
#
# Unpack a release archive somewhere else entirely and run it.
#
# "This archive runs" is a hypothesis until something runs it. Extracting to a temporary directory
# rather than in place is deliberate: it catches a binary that only works next to the source
# checkout, a missing linked library, a missing trust store, and a file that was never marked
# executable. It also verifies the checksum the Composer downloader will verify, because a
# checksum that is only compared by other people's tooling is a checksum nobody has checked.
set -euo pipefail

: "${ARCHIVE:?ARCHIVE is not set}"

case "$ARCHIVE" in
    zip) extension=zip ;;
    *) extension=tar.gz ;;
esac

shopt -s nullglob
archives=(volucer-*."$extension")
shopt -u nullglob
if [ "${#archives[@]}" -ne 1 ]; then
    echo "::error::expected exactly one volucer-*.${extension}, found ${#archives[@]}" >&2
    exit 1
fi
archive="${archives[0]}"

if command -v sha256sum >/dev/null 2>&1; then
    sha256sum --check "${archive}.sha256"
else
    shasum -a 256 --check "${archive}.sha256"
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

case "$extension" in
    zip)
        # `unzip` is not on every host that has to run this: `v0.9.0` and `v0.10.0-rc.1` both died
        # on `windows-latest` with `unzip: command not found` before the release was published.
        # 7-Zip is the extractor `stage-archive.sh` already uses to build the zip, and the
        # Windows-bundled bsdtar reads zip too; both live outside Git Bash's PATH.
        if command -v unzip >/dev/null 2>&1; then
            unzip -q "$archive" -d "$work"
        elif command -v 7z >/dev/null 2>&1; then
            work_win="$work"
            command -v cygpath >/dev/null 2>&1 && work_win="$(cygpath -w "$work")"
            7z x -y "-o${work_win}" "$archive" >/dev/null
        elif [ -x "/c/Program Files/7-Zip/7z.exe" ]; then
            work_win="$work"
            command -v cygpath >/dev/null 2>&1 && work_win="$(cygpath -w "$work")"
            "/c/Program Files/7-Zip/7z.exe" x -y "-o${work_win}" "$archive" >/dev/null
        elif [ -x /c/Windows/System32/tar.exe ]; then
            /c/Windows/System32/tar.exe -xf "$archive" -C "$work"
        else
            echo "::error::no zip extractor on this host (tried unzip, 7z, Windows bsdtar)" >&2
            exit 1
        fi
        ;;
    *) tar -xzf "$archive" -C "$work" ;;
esac

binary="$(find "$work" -type f -name 'volucer' -o -type f -name 'volucer.exe' | head -n1)"
if [ -z "$binary" ]; then
    echo "::error::the archive ${archive} contains no volucer binary" >&2
    exit 1
fi

chmod +x "$binary" 2>/dev/null || true

"$binary" version
"$binary" --help >/dev/null

echo "ran ${binary} from ${archive}"
