# syncopus

syncopus mirrors a directory. It reencodes FLAC, WAV, and AIFF files to Opus with `opusenc`, and copies every other file. A file is written only when the destination is missing or the source is strictly newer.

It runs on Windows, Linux, macOS, and BSD.

## Requirements

- [opus-tools](https://www.opus-codec.org/downloads/), so `opusenc` is on `PATH`
- Rust 1.85 or newer, to build

## Build

```sh
cargo build --release
```

The binary is `target/release/syncopus` (`syncopus.exe` on Windows).

## Usage

```text
syncopus [OPTIONS] <SOURCE_DIR> <DESTINATION_DIR>
```

```sh
syncopus ~/Music /mnt/player/Music
syncopus -b 96 -j 4 -n D:\FLAC E:\Opus
```

| Option | Description |
| --- | --- |
| `-b`, `--bitrate <KBPS>` | Opus bitrate in kbps. Default: `128`. |
| `-j`, `--jobs <N>` | Parallel encodes and copies. Default: half of the available CPUs, at least 1. |
| `-n`, `--no-pictures` | Pass `--discard-pictures` to `opusenc`. |
| `-h`, `--help` | Print help. |
| `-V`, `--version` | Print version. |

The destination directory is created if it does not exist.

## What gets written

These extensions are reencoded to `.opus`, matched without regard to case: `flac`, `wav`, `wave`, `aiff`, `aif`, `aifc`. `Album/Track.FLAC` becomes `Album/Track.opus`. The encoder is invoked as:

```text
opusenc --quiet --bitrate <KBPS> --vbr [--discard-pictures] <source> <output>
```

Every other regular file is copied to the same relative path. Empty directories are created. Hidden files are included. Directory symlinks are not followed, and other non-regular files are skipped.

Lossless formats `opusenc` cannot read, such as ALAC, WavPack, and APE, are copied unchanged.

If two source files would produce the same destination path (`Song.flac` and `Song.wav` both become `Song.opus`), syncopus keeps the newer source and leaves the other one alone.

## Updates

Comparison uses each file's modified time:

- The destination file is missing: write it.
- The source is strictly newer: replace the destination.
- The destination is newer or the same age: leave it alone.

Files that exist only in the destination are left in place. syncopus does not delete them.

Each output is written to a temporary name in the destination directory, then renamed into place after the encode or copy succeeds. A failure deletes that temporary file and leaves any previous destination file as it was. On Windows the existing name is removed immediately before the rename. On Unix the rename replaces it in one step.

The source and destination must be different directories, and neither may contain the other.

## Output

While files are processed, progress is redrawn on one stderr line:

```text
 3/10  30%
```

Files already up to date count as done from the start. The line then advances as each copy or encode finishes. After the run, stdout prints:

```text
encoded 2, copied 5, skipped 3, failed 0
```

The process exits 0 when every file succeeded. It exits 1 when a file fails, or when the run cannot start (missing `opusenc`, a bad path, or overlapping directories). Per-file failures are printed after the progress line, and the rest of the files are still processed.
