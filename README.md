# microscope-importer

Helper tool to import footage automatically from Adonstar microscopes.

![last commit](https://img.shields.io/github/last-commit/Alacrity-Education/microscope-importer?style=flat-square) ![last release](https://img.shields.io/github/v/release/Alacrity-Education/microscope-importer?style=flat-square) ![language](https://img.shields.io/github/languages/top/Alacrity-Education/microscope-importer?style=flat-square) [![blazingly fast](https://blazingly.fast/api/badge.svg?repo=Alacrity-Education%2Fmicroscope-importer)](https://blazingly.fast) ![license](https://img.shields.io/github/license/Alacrity-Education/microscope-importer?style=flat-square) ![status](https://img.shields.io/badge/status-working-green?style=flat-square) ![repo size](https://img.shields.io/github/repo-size/Alacrity-Education/microscope-importer?style=flat-square) [![CI](https://img.shields.io/github/actions/workflow/status/Alacrity-Education/microscope-importer/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/Alacrity-Education/microscope-importer/actions/workflows/ci.yml)

## Introduction

Our microscopes record to an SD card, and they do not record a session as one
video: the camera cuts a new file every 1, 2, 3, 5, 10, 15 or 20 minutes. A
morning at the bench is a few hundred files named after the camera clock,
mixed with the photos taken along the way, in a folder layout that differs
from one model to the next. Getting that onto a computer as watchable
recordings meant copying everything by hand, working out which files belong
together and joining them, without losing quality and without mixing up two
sessions.

microscope-importer does all of it. It is a terminal application that lists
every SD card attached to the computer, mounted or not. Pick a card and press
Enter: the photos go to `~/Pictures/Microscope`, the videos are copied off, the
card is unmounted so you can take it out, and the segments are joined back into
whole recordings in `~/Videos/Microscope`, re-encoded to AV1 on the machine's
Intel GPUs to save disk space (or as a lossless stream copy without one). Several
cards can be imported at the same time, each in its own box with a progress
bar, transfer rate and time estimate.

## Demo

Two cards imported at once; the one on top has already been taken out of the
reader while its videos are still being stitched:

```
 🔬 Microscope Importer   photos ~/Pictures/Microscope   videos ~/Videos/Microscope   2 imports running
 Insert SD cards at any time - each one gets its own box below.

╭   sdc1  “MICROSCOPE”  31.26 GB  exfat  Mass Storage Device  [removed] ────────────────────────────────╮
│ Removed, Stitching videos...  Black filler for damaged 20281013211244_000034A.MP4                     │
│ ███████████████████████████████████████████████████▉       55.3%                                      │
│                                                                                                       │
│ ⚙ encoding    ETA 41s    total 2.99 GB    2.03 GB left to stitch                                      │
│ photos 4/4   videos 11/11                                                                             │
╰───────────────────────────────────────────────────────────────────────────────────────────────────────╯
┏ ▶ sdd1  “CARD2”  31.90 GB  vfat  Generic SD/MMC  [not mounted] ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━┓
┃  ✔ Can remove SD card   Stitching videos…  Checking videos 4/6                                        ┃
┃ ████████████████████████████████████████▋                    32.2%                                    ┃
┃                                                                                                       ┃
┃ ⚙ 59.3 MB/s    ETA 25s    total 1.56 GB    1.56 GB left to stitch                                     ┃
┃ photos 1/1   videos 6/6                                                                               ┃
┗━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━┛

  ↑↓  select    Enter  import    x  dismiss    q  quit
```

## Features

- Find every SD card as soon as it is inserted, mounted or not, and mount it
  when the import starts. Disks that carry the running system are never
  offered.
- Import several cards at the same time, each with its own progress bar,
  percentage, transfer rate, time left, total size and data left.
- Search the card recursively, whatever its folder layout, for photos
  (`jpg`, `jpeg`, `png`) and videos (`mp4`). Photos are copied first.
- Unmount the card as soon as everything is copied: **Can remove SD card**
  shows while the videos are still being stitched. A card taken out at that
  point stays on screen as **Removed, Stitching videos...** until it is done.
- Join the camera's 1, 2, 3, 5, 10, 15 or 20 minute segments back into whole
  recordings.
- Re-encode the recordings to high-quality AV1 on Intel GPUs, integrated and
  discrete, all of them at once: about a quarter of the camera's size at
  VMAF ~96. GPUs that cannot encode AV1 or are busy with something else are
  left alone; the work is spread by each GPU's measured speed. Never in
  software: without a capable GPU the recordings are lossless stream copies.
- Never interleave two sessions, even when the camera clock was reset at a
  power cycle: segments only join when the file counter goes up by one.
- Decode every video once and repair damaged segments: the broken packets
  and the frames depending on them are cut out (a short freeze when
  re-encoding), everything else is kept. Only a segment without one intact
  frame becomes black video with a note naming the file, so the recording
  keeps its length. The damaged file is placed next to the recording,
  unchanged.
- Keep every original in a hidden folder, never copy a file twice (checksums
  decide on a name collision), never stitch a video twice.
- Leave the card empty for the next session: once everything is copied and
  verified, the imported files are deleted from it. Nothing is deleted
  before every file's copy has been read back from disk and matched by
  checksum, and files that are not photos or videos stay.
- Estimate honestly: the progress bar and the ETA cover copying *and*
  stitching, with per-stage speeds that are measured while the import runs
  and remembered for the next one.

## Getting started

Install the release package for your distribution. On Arch (x86_64):

    curl -fsSL -o /tmp/microscope-importer.pkg.tar.zst "$(curl -fsSL https://api.github.com/repos/Alacrity-Education/microscope-importer/releases/latest | grep -o 'https://[^"]*\.pkg\.tar\.zst' | head -1)" && sudo pacman -U /tmp/microscope-importer.pkg.tar.zst

On Debian 13 and Ubuntu 24.04 or newer (amd64):

    curl -fsSL -o /tmp/microscope-importer.deb "$(curl -fsSL https://api.github.com/repos/Alacrity-Education/microscope-importer/releases/latest | grep -o 'https://[^"]*_amd64\.deb' | head -1)" && sudo apt install /tmp/microscope-importer.deb

The package pulls in what the program drives at run time: `ffmpeg` (with
libx264 and drawtext, as both distributions ship it), `udisks2` for mounting
and unmounting as a normal user and `util-linux` for `lsblk`. The AV1
re-encode needs the Intel media driver and the oneVPL GPU runtime
(`intel-media-driver` and `vpl-gpu-rt` on Arch, `intel-media-va-driver-non-free`
and `libmfx-gen1.2` on Debian/Ubuntu), and access to `/dev/dri/renderD*`
(the `render` group). The font of the
note on black filler (DejaVu Sans Bold, [licence](assets/DejaVuSans-LICENSE.txt))
is compiled in. Linux only.

Or build from source, with cargo and rustc 1.85 or newer:

    cargo build --release       # target/release/microscope-importer
    cargo install --path .      # or a microscope-importer on the PATH

First run:

1. Run `microscope-importer` in a terminal (or start *Microscope Importer*
   from the application menu).
2. Insert the card. It appears in its own box.
3. Select it with `↑`/`↓` and press `Enter`.
4. When the box says **Can remove SD card**, take the card out, insert the
   next one and press `Enter` on it too.
5. The recordings are in `~/Videos/Microscope`, the photos in
   `~/Pictures/Microscope`.

## How it works

### An import

1. **Mount** the card through udisks if it is not mounted yet.
2. **Scan** it recursively for photos and videos. Hidden entries are skipped,
   which also skips macOS `._` files and `.Trashes`.
3. **Copy the photos** to `~/Pictures/Microscope`.
4. **Copy the videos** to `~/Videos/Microscope/.originalframes/<card>/`, where
   `<card>` is the card's filesystem UUID.
5. **Clear** the card: the imported files are deleted from it.
6. **Unmount** the card.
7. **Check** every video by decoding it once with ffmpeg.
8. **Pick GPUs** for the AV1 encode (see below).
9. **Encode** every segment to AV1 and **stitch** the recordings into
   `~/Videos/Microscope`.

Every file is copied through a hidden `.part` name and hashed (BLAKE3) on
the way. Once it is flushed to disk it is dropped from the page cache and read
back; only a copy whose checksum matches gets its real name, and it keeps the
card's modification time. When a
file of the same name is already in the destination, checksums (BLAKE3)
decide: the same file is skipped, a different one is imported as
`IMG_0001_1.JPG` (then `_2`, `_3`...). Files of different sizes are known to
differ without hashing. Before anything is copied the free space on the
destination is checked.

The card is cleared only after *every* file was copied and verified (or found
to be in the library already, by checksum); a failed or cancelled import
deletes nothing. Only the imported photos and videos are deleted - folders
and any other files on the card stay. A card that cannot be written to (the
write-protect switch) is reported in its box, and the import still
completes.

### Stitching

The microscope names its files `YYYYMMDDhhmmss_NNNNNNX.MP4`: start time, file
counter, channel letter. Two files are one recording when

* the earlier one has the full segment length (1, 2, 3, 5, 10, 15 or 20
  minutes, give or take 1.5 s, detected per recording),
* the counter goes up by exactly one and the channel letter matches,
* the later one starts at most 2 s after the earlier one ends, and
* both have the same codec, resolution, frame rate and audio format.

A recording is joined with ffmpeg's concat demuxer as a stream copy - of the
AV1 encodes of its segments, or of the camera's own files when nothing is
re-encoded. The result is checked before it gets its name: its duration has
to match the sum of its segments, and so does its frame count. Without
re-encoding, recordings of a single file are hard links to the original, so
they take no extra space. Videos that do not follow the camera's naming are
imported under their own name.

### AV1 re-encode

The recordings are re-encoded to AV1 at constant quality
(`av1_qsv -preset slow -global_quality 26`, keyframe every 2 s, audio copied
unchanged). On 4K60 microscope footage this is about 12 Mbit/s instead of
the camera's 41, at a VMAF of ~96 against the original. Only Intel GPUs are
used, never a software encoder:

1. **Find** every Intel render node (`/dev/dri/renderD*`, driver `i915` or
   `xe`), integrated or discrete.
2. **Test** each with a short AV1 encode, through Quick Sync, else VA-API.
   Only GPUs that pass are used (tested once per program start).
3. **Measure the load** of each over one second, from the kernel's DRM client
   statistics (`/proc/*/fdinfo`, the busiest engine class). A GPU at 80 % or
   more is busy with something else and skipped; the importer's own encodes
   do not count. If every GPU is busy, the least busy one is used anyway.
   Processes of other users are only visible when running as root.
4. **Encode** every segment of every recording as its own unit of work (a
   damaged segment's black filler too), two streams per GPU. Video is
   decoded on the GPU as well; if that fails, decoding falls back to the CPU
   while the encode stays on the GPU. A GPU whose encode fails is not used
   for the rest of the import and its unit goes to another one.
5. **Rank** the GPUs by the speed they reach while their streams run
   (seconds of 4K60-equivalent video per second, so the resolution of what a
   GPU happened to get does not count; repairs and filler, which repeat
   frames and encode far faster, do not count either). A free stream takes the largest unit it
   can finish before the projected end of the whole job; near the end, a
   slow GPU leaves a large unit to a faster one that would finish it sooner
   even after its current unit, so the import does not end with one long
   encode on the slowest GPU. The speeds are remembered in
   `~/.local/state/microscope-importer/gpu-speeds-4k60`, so the next import
   ranks the GPUs from the start.
6. **Join** a recording as soon as its last part is encoded, while the GPUs
   carry on with the others. Every part has to last as long as its segment
   and hold the same frames; a recording whose parts carry different AV1
   sequence headers, or that contains filler, is decoded once in full.

The originals in `.originalframes` are kept as before.

To re-encode recordings imported before this existed, see
[docs/reencode-existing-library.md](docs/reencode-existing-library.md).

### Damaged files

A segment that decodes with errors is analysed and **repaired**. The usual
damage is a few disk blocks that never reached the card (an SD card write
error, a card pulled while recording): the file is intact except for
packets that are partly zeros. Players such as mpv hide this; the frames
after such a packet smear until the next keyframe.

A video packet is broken when its NAL units do not exactly fill it, or its
payload holds `00 00 00`, `00 00 01` or `00 00 02` (sequences H.264 and HEVC
never contain - this is how zeroed blocks show), or decoding it gives no
frame; an audio packet is broken when decoding it gives no frame. Each
broken video packet is cut out together with the packets after it up to
the next intact keyframe - exactly the frames that depend on it - and
broken audio packets on their own. The cut happens before the decoder, by
byte position, so it never sees damaged data:

* re-encoding to AV1, the gap is filled by repeating the last good frame
  (the first good one if the gap is at the start): a short freeze instead
  of a smear, and the recording keeps its length and frame count;
* as a stream copy, the packets are left out: players hold the last frame
  across the gap.

On the real card damage this keeps 3557 of 3600 frames of a minute (a
run of zeros across two packets, 0.7 s up to the next keyframe).

A repaired segment has to decode cleanly. Only a segment without a single
intact video frame, or whose repair fails, is replaced in the recording by
black video and silence of the same length, encoded with the camera's
resolution, frame rate, pixel format and colour settings so it splices in
(with the GPU's AV1 encoder like the other parts when re-encoding; stream
parameters ffprobe cannot read from such a file are taken from the other
segments of the recording), and showing

> Source file - check original footage
> 20281013211244_000034A.MP4

A recording with a damaged segment in it is decoded once more as a whole
before it is accepted. The damaged file itself is always placed unchanged
next to the recordings, and it is listed in
`.originalframes/<card>/damaged.txt`. A file ffprobe cannot read at all is
left out of the recording (which splits there) and placed next to the
recordings the same way.

A damaged file beyond repair that is not joined with anything - a recording
of one segment - is not replaced by black: the recording is the damaged file
itself, unchanged.

### Progress and time estimate

The progress bar and the ETA cover the whole import. Each stage has its own
speed: copying off the card, decoding for the check, encoding black filler,
joining, and verifying recordings that contain filler. Each stage starts from
a calibrated rate and is pulled towards the rate it actually achieves while it
runs; the time left is the work left in every stage divided by its rate. The
rates measured by every import are remembered in
`~/.local/state/microscope-importer/calibration`, so the estimate fits the
machine and the card reader after a few imports.

The defaults were measured on a 24-core desktop with 4K60 H.264 footage at
41 Mbit/s on a hard disk:

| stage | default rate |
| --- | --- |
| copy off the card | 40 MB/s |
| check (full decode) | 100 MB/s |
| black filler (4K, x264 veryfast) | 4 s of video per second |
| join (stream copy) | 130 MB/s |
| verify (full decode) | 100 MB/s |
| AV1 re-encode, all GPUs together | 4 s of video per second |

The AV1 stage measured 10-11 s of 4K60 video per second on an Arrow Lake
iGPU plus two Arc B580 (two streams each).

## TUI controls

One screen: a box per card, the selected one with a thick cyan border.

| key | action |
| --- | --- |
| `↑`/`↓`, `k`/`j`, `Home`/`End` | select a card |
| `Enter` / `space` | import the selected card (again, after it finished) |
| `x` / `Delete` | clear a finished import, dismiss an error of a removed card |
| `q` / `Esc` / `Ctrl-C` | quit; while imports run it asks once more, then cancels them and removes their partial files |

| status | meaning |
| --- | --- |
| `● Ready` | press Enter to import |
| `⇣ Copying photos 3/12`, `⇣ Copying videos 37/157` | copying off the card |
| `🗑 Deleting imported files from the SD card…` | everything is copied and verified; clearing the card |
| `✔ Can remove SD card  Stitching videos…` | the card is unmounted, stitching runs from the copies |
| `AV1 on 3 GPUs: 4/10 clips  GPU 04:00 3.7×  iGPU 3.5×` | encoding; the GPUs fastest first, with their measured speed |
| `Analysing damaged 2028…_000024A.MP4` | finding what to cut out of a damaged video to repair it |
| `Removed, Stitching videos...` | the card was taken out; the box stays until stitching is done |
| `✔ Done` | finished; a removed card's box disappears after 15 s |
| `⚠ Unmount failed - eject manually` | something held the card open |
| `✘ …` | the import failed or was cancelled; the message says why |

## Output files

| path | content |
| --- | --- |
| `~/Pictures/Microscope/*` | the photos |
| `~/Videos/Microscope/2028-10-13_21-10-44_000032A-000038A.mp4` | a recording: start time, first and last segment |
| `~/Videos/Microscope/2028-10-13_02-20-27_000009A.mp4` | a recording of one segment (hard link) |
| `~/Videos/Microscope/20281013211244_000034A.MP4` | a damaged segment, unchanged |
| `~/Videos/Microscope/.originalframes/<card>/*.MP4` | the originals as they came off the card |
| `~/Videos/Microscope/.originalframes/<card>/processed.txt` | videos already stitched; they are not stitched again |
| `~/Videos/Microscope/.originalframes/<card>/damaged.txt` | damaged and unreadable videos |
| `~/.local/state/microscope-importer/import.log` | what every import did |
| `~/.local/state/microscope-importer/calibration` | the learned stage rates |
| `~/.local/state/microscope-importer/gpu-speeds-4k60` | the measured speed of every GPU, by PCI address |

## Configuration

| variable | purpose |
| --- | --- |
| `MICROSCOPE_IMPORTER_VIDEOS` | videos destination (default `~/Videos/Microscope`) |
| `MICROSCOPE_IMPORTER_PICTURES` | photos destination (default `~/Pictures/Microscope`) |
| `MICROSCOPE_IMPORTER_LOOP=1` | also list loop devices, to test with card images |
| `MICROSCOPE_IMPORTER_REENCODE=0` | no AV1 re-encode: recordings are stream copies |
| `MICROSCOPE_IMPORTER_AV1_QUALITY` | AV1 `global_quality`, lower is better (default 26) |
| `MICROSCOPE_IMPORTER_GPUS` | use only these GPUs: PCI addresses or `renderD` names, comma separated |

To try it without a card:

    truncate -s 4G card.img && mkfs.exfat -L TEST card.img
    udisksctl loop-setup -f card.img            # mount it, copy footage on, unmount
    MICROSCOPE_IMPORTER_LOOP=1 MICROSCOPE_IMPORTER_VIDEOS=/tmp/v MICROSCOPE_IMPORTER_PICTURES=/tmp/p microscope-importer
    udisksctl loop-delete -b /dev/loopN         # "takes the card out"

This project is built **entirely** with AI agents. It serves to automate a time-consuming process that we would have to do manually. Being a low-risk project (the originals are always kept, and nothing leaves the card before its copy is verified), we have taken the liberty to benchmark LLM's capabilities to write helper tools with a given specification and very minimal technical guidance.
Rust was chosen as a language whose compiler helps verify what the LLM does without many repetitive write-test-debug cycles.

## Contributing

Issues and pull requests go to
[GitHub](https://github.com/Alacrity-Education/microscope-importer).

`cargo test --release` runs the unit tests and end-to-end stitching tests
that generate small clips with ffmpeg (they skip themselves without ffmpeg);
the re-encode test also skips itself without an AV1-capable Intel GPU.
`cargo run --release --example stitch -- <folder> <out>` stitches a folder
of camera files the way an import does, without a card.

Releases are tagged `vX.Y.Z` on a commit whose `Cargo.toml` carries that
version, and the release workflow builds the Arch and Debian packages and
attaches them to the release.

## License

AGPL-3.0-or-later. See [LICENSE](LICENSE).
