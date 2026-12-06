# Re-encoding an already imported library to AV1

Instructions for an agent (or a person) who wants to apply what the importer
now does on import - repair damaged videos, re-encode to AV1 on the Intel
GPUs - to recordings that were imported before, in `~/Videos/Microscope`.
The same settings work for other videos in `~/Videos`, but read
[Other videos](#other-videos-in-videos) first.

Everything here was tested with ffmpeg 9.1 on an Arrow Lake iGPU and two Arc
B580. Commands use `bash`; under `zsh` put arguments that come from variables in
arrays.

## Ground rules

1. **Never delete or overwrite a video before its replacement is verified**
   (see [Verify](#5-verify)), and do not delete originals at all unless the
   user explicitly asks you to. Move replaced files to a backup folder on the
   same filesystem: `~/Videos/.pre-av1/<same relative path>`.
2. **Leave these alone:**
   - `~/Videos/Microscope/.originalframes/` - the untouched camera originals,
     the importer's safety net, and its ledgers (`processed.txt`,
     `damaged.txt`);
   - the damaged segments the importer placed next to the recordings
     unchanged (every name in any `.originalframes/*/damaged.txt`) - they
     are the raw evidence and are meant to stay as they are;
   - files that are AV1 already (`ffprobe` says `codec_name=av1`);
   - files referenced by a Kdenlive project (`*.kdenlive` in `~/Videos`).
     The projects in `~/Videos` do use Microscope recordings
     (`airbox-soldering.kdenlive` uses
     `Microscope/2028-10-17_04-06-54_000001A-000004A.mp4`, as paths relative
     to the project). Kdenlive stores the clip's path and a hash of it; a re-encoded clip has
     the same frames and length, but Kdenlive will flag it as changed and
     its proxies and cached thumbnails are stale. Ask the user before
     touching these.
3. Keep the file name and the modification time (`touch -r`); the
   recordings are sorted by them.
4. Keep the original's frame count and duration. The commands below do
   (`-fps_mode passthrough`), and [Verify](#5-verify) checks it.
5. Never fall back to a software AV1 encoder (`libsvtav1`, `libaom-av1`,
   `librav1e`): if no GPU works, stop and report.

## The quick way: run the importer's own pipeline

The repository ships a small tool that runs the importer's stitcher - GPU
discovery, load check, ranking, repair, AV1 encode, verification - on a
folder of videos:

    cd ~/importer && cargo build --release --example stitch
    ./target/release/examples/stitch <folder> <out-folder>

Recordings that do not have the camera's raw segment name
(`YYYYMMDDhhmmss_NNNNNNX.MP4`) are each handled on their own and come out
under the same name, so it works on finished recordings too:

```bash
LIB=~/Videos/Microscope
STAGE=~/Videos/.av1-stage        # same filesystem: hard links, no copies
OUT=~/Videos/.av1-out
mkdir -p "$STAGE" "$OUT"

# Recordings only: top level and subfolders, not hidden folders, not AV1,
# not the damaged segments listed in the ledgers, not clips a Kdenlive
# project uses (the projects in ~/Videos do use Microscope recordings).
cat "$LIB"/.originalframes/*/damaged.txt 2>/dev/null | sort -u > /tmp/damaged.txt
grep -ho 'name="resource">[^<]*' ~/Videos/*.kdenlive 2>/dev/null |
    sed 's/.*>//' | xargs -rd '\n' -n1 basename | sort -u > /tmp/kdenlive-used.txt
find "$LIB" -path '*/.*' -prune -o -type f -iname '*.mp4' -print |
while read -r f; do
    grep -qxF "$(basename "$f")" /tmp/damaged.txt && continue
    grep -qxF "$(basename "$f")" /tmp/kdenlive-used.txt && continue
    [ "$(ffprobe -v error -select_streams v:0 -show_entries stream=codec_name -of csv=p=0 "$f")" = av1 ] && continue
    ln "$f" "$STAGE/" || echo "name clash or cross-device: $f"
done

./target/release/examples/stitch "$STAGE" "$OUT" > "$OUT/report.txt"
```

Notes:

- The tool only picks up `.mp4`. Names must be unique within one stage
  folder: stage each subfolder (`Secondary/`, ...) separately, with its own
  out folder.
- It writes a `processed.txt` into the stage folder and a `stitch.log` into
  the out folder; delete the stage folder afterwards (it holds only hard
  links).
- `report.txt` lists `damaged`, `repaired` and `unreadable` files; the log
  has the GPU ranking and what was cut out of every repaired file.
- Then [verify](#5-verify) and [swap](#6-swap-in-the-new-files) as below.

Use the manual steps when you need finer control (other containers, other
folders, a different quality), or when the tool cannot be built.

## Doing it by hand

### 1. Find the GPUs that can encode AV1

```bash
for d in /sys/class/drm/renderD*; do
    [ "$(cat $d/device/vendor)" = 0x8086 ] || continue
    drv=$(basename "$(readlink $d/device/driver)")        # i915 or xe
    pci=$(basename "$(readlink -f $d/device)")           # 0000:04:00.0
    dev=/dev/dri/$(basename $d)
    if ffmpeg -nostdin -v error -init_hw_device vaapi=va:$dev -init_hw_device qsv=qs@va \
         -filter_hw_device qs -f lavfi -i color=black:s=1280x720:r=30:d=0.5 \
         -vf format=nv12,hwupload=extra_hw_frames=16 -c:v av1_qsv -f null - ; then
        echo "$dev $pci $drv qsv"
    elif ffmpeg -nostdin -v error -init_hw_device vaapi=va:$dev -filter_hw_device va \
         -f lavfi -i color=black:s=1280x720:r=30:d=0.5 \
         -vf format=nv12,hwupload -c:v av1_vaapi -f null - ; then
        echo "$dev $pci $drv vaapi"
    fi
done
```

Only devices that print a line are usable. Prefer Quick Sync (`qsv`); it
gives about 40 % smaller files than `av1_vaapi` in ICQ mode at the same
setting.

### 2. Skip GPUs that are busy

Read the kernel's per-client engine counters twice, one second apart, and
take the busiest engine class per device (`drm-pdev` is the PCI address from
step 1). Skip a GPU at 80 % or more; if all are busy, use the least busy one
anyway. Processes of other users are only visible as root.

```python
import glob, re, time, collections
def sample():
    s = {}
    for f in glob.glob('/proc/[0-9]*/fdinfo/*'):
        try: t = open(f).read()
        except OSError: continue
        if 'drm-driver' not in t: continue
        kv = dict(l.split(':', 1) for l in t.splitlines() if ':' in l)
        key = (kv['drm-pdev'].strip(), kv.get('drm-client-id', '').strip())
        eng = collections.defaultdict(dict)
        for k, v in kv.items():
            n = int(v.split()[0]) if v.split() and v.split()[0].isdigit() else None
            if n is None: continue
            if m := re.match(r'drm-engine-capacity-(.+)', k): eng[m[1]]['cap'] = n
            elif m := re.match(r'drm-total-cycles-(.+)', k): eng[m[1]]['total'] = n
            elif m := re.match(r'drm-cycles-(.+)', k): eng[m[1]]['busy'] = n      # xe
            elif m := re.match(r'drm-engine-(.+)', k): eng[m[1]]['busy'] = n      # i915, ns
        s[key] = eng
    return s
a, t0 = sample(), time.time(); time.sleep(1); b, dt = sample(), time.time() - t0
load = collections.defaultdict(lambda: collections.defaultdict(float))
for key, eb in b.items():
    for cls, e in eb.items():
        ea = a.get(key, {}).get(cls)
        if not ea or 'busy' not in e: continue
        cap = e.get('cap', 1); d = e['busy'] - ea.get('busy', 0)
        frac = d / ((e['total'] - ea['total']) * cap) if 'total' in e and e['total'] > ea.get('total', 0) \
               else d / (dt * 1e9 * cap)
        load[key[0]][cls] += frac
for dev, c in load.items(): print(dev, round(max(c.values()) * 100), '%')
```

A device that is not printed has no visible client: it is idle (0 %).

### 3. Check every file, and repair the damaged ones

Decode once; any output on stderr means the file is damaged:

```bash
ffmpeg -nostdin -v error -i "$f" -map 0 -f null - 2> err.txt; [ -s err.txt ] && echo damaged
```

The typical damage is disk blocks that never reached the card: some packets
are partly zeros. To repair a damaged file, find its broken packets and cut
them out before the decoder sees them.

1. **List the packets** (byte position, size, keyframe flag) and **the
   frames that decode** (their packet position). Use `compact` output and
   read fields by name: CSV prints fields in ffprobe's order, not yours.

   ```bash
   ffprobe -v quiet -show_entries packet=stream_index,pts_time,pos,size,flags -of compact=p=0 "$f" > packets.txt
   ffprobe -v quiet -threads 0 -show_entries frame=stream_index,pkt_pos -of compact=p=0 "$f" > frames.txt
   ```

2. **A video packet is broken** when no frame came from it, or (H.264/HEVC)
   when its 4-byte-length-prefixed NAL units do not exactly fill it, or a
   NAL payload contains `00 00 00`, `00 00 01` or `00 00 02` (impossible in
   valid H.264/HEVC thanks to emulation prevention: this is how zeroed blocks
   show). **An audio packet is broken** when no frame came from it.
3. **Drop** each broken video packet and every packet after it up to the
   next intact keyframe (in the packet list's order, which is decode order:
   exactly the frames that depend on it); drop broken audio packets alone.
   If no video packet is left, the file cannot be repaired: leave it
   untouched and report it.
4. **Write the drop as a `noise` bitstream filter** on byte positions, as a
   binary search over the sorted, merged ranges (a flat `a+b+c...` sum fails
   beyond ~100 terms: ffmpeg's expression parser limits nesting), into a
   file. Commas inside the expression are escaped as `\,`:

   ```text
   noise=drop=if(lt(pos\,66847036)\,between(pos\,63384672\,66847035)\,between(pos\,70000000\,70100000))
   ```

   Pass it on the input side, loaded from the file (`-/option file` reads an
   option's value from a file; one argument may not exceed 128 KiB):
   `-/bsf:v drop-v.txt -/bsf:a drop-a.txt -i "$f"`.
5. **Fill the gaps** while re-encoding by repeating the neighbouring good
   frame, and hold the length with `-t`:
   - `fps=fps=<r_frame_rate>:start_time=0` repeats the first good frame over
     a gap at the start, and the previous frame over gaps inside;
   - add `tpad=stop_mode=clone:stop_duration=<seconds>` when the dropped
     part reaches the end of the file;
   - with GPU decoding put these filters first; with software decoding put
     them **after** `hwupload` (before it, ffmpeg runs out of upload
     surfaces).

   Without re-encoding, a stream copy with the same input options gives a
   playable file in which players hold the last frame across each gap.

The repaired file must decode without a single error, or it does not count
as repaired.

### 4. Encode

Settings (identical to the importer):

| | |
|---|---|
| encoder | `av1_qsv -preset slow -global_quality 26` (or `av1_vaapi -rc_mode ICQ -global_quality 26`) |
| keyframes | every 2 s: `-g <2 × fps>` |
| frames | `-fps_mode passthrough` (keep every frame and timestamp) |
| colour | `setparams=range=pc:color_primaries=...:color_trc=...:colorspace=...` from the source's `ffprobe` values (`yuvj420p` means `range=pc`); skip unknown ones |
| audio | `-c:a copy` |
| metadata | `-map_metadata 0`, `-video_track_timescale <source time_base denominator>` |

GPU decode (fast):

```bash
ffmpeg -nostdin -y -init_hw_device vaapi=va:$DEV -init_hw_device qsv=qs@va -filter_hw_device qs \
  -hwaccel vaapi -hwaccel_device va -hwaccel_output_format vaapi \
  -i "$f" -map 0:v:0 -map '0:a?' \
  -vf "setparams=range=pc:color_primaries=bt709:color_trc=bt709:colorspace=bt709,hwmap=derive_device=qsv,format=qsv" \
  -c:v av1_qsv -preset slow -global_quality 26 -g 120 -fps_mode passthrough \
  -c:a copy -map_metadata 0 -video_track_timescale 90000 "$dir/.$name.av1.partial.mp4"
```

If that fails, decode in software and upload (the encode stays on the GPU):
drop the three `-hwaccel*` options and use
`-vf "setparams=...,format=nv12,hwupload=extra_hw_frames=64"`.

For `av1_vaapi`: drop the `qsv` device, use `-filter_hw_device va`, no
`hwmap` filter, and `-c:v av1_vaapi -rc_mode ICQ -global_quality 26`.

**Parallelism.** Run two encodes per GPU at once (two give ~1.5× the
throughput of one, a third adds nothing), all GPUs at the same time. Give
out the largest files first, but start a file that is longer than all the
rest of the work divided over the GPUs first, on the fastest one. Near the
end, do not start a big file on a slow GPU if a faster one would finish it
sooner even after its current file. Measure speed as seconds of 4K60
video per second (`duration × width × height × fps / (3840 × 2160 × 60)`)
and only from clean files, not repaired ones. On the test machine every GPU
did ~1.8-1.9× realtime per stream on 4K60, ~11× realtime in all.

### 5. Verify

Before a new file replaces anything:

```bash
# Same length (within 0.5 s + 1 %), same frame count (except repaired files:
# the AV1 version has the full count again, a stream-copy repair fewer).
ffprobe -v error -show_entries format=duration:stream=codec_name,nb_frames -of compact "$new"
ffprobe -v error -show_entries format=duration:stream=codec_name,nb_frames -of compact "$old"
# Decodes without a single error.
[ -z "$(ffmpeg -nostdin -v error -i "$new" -map 0 -f null - 2>&1)" ] && echo clean
# Colour range kept (pc for the microscope's yuvj420p).
ffprobe -v error -select_streams v:0 -show_entries stream=color_range -of csv=p=0 "$new"
```

Check one frame by eye for each source type (`ffmpeg -ss 10 -i "$new"
-frames:v 1 check.png`). For a quality check against the source, VMAF on a
20 s stretch: 26 gave ~96 on 4K microscope footage.

### 6. Swap in the new files

```bash
rel=${old#$HOME/Videos/}
mkdir -p "$HOME/Videos/.pre-av1/$(dirname "$rel")"
touch -r "$old" "$new"                          # keep the modification time
mv "$old" "$HOME/Videos/.pre-av1/$rel"          # keep the old one
mv "$new" "$old"
```

A single-segment recording is a hard link to its original in
`.originalframes`; replacing the recording leaves the original untouched,
as intended. Report the space saved (`du -sh` before and after) and the
size of `.pre-av1`, and let the user decide when to delete it.

## Other videos in `~/Videos`

The same steps apply, with these differences:

- **Kdenlive projects** (`airbox-soldering.kdenlive`, ...): find the clips
  they use and skip them unless the user agrees:
  `grep -o 'name="resource">[^<]*' ~/Videos/*.kdenlive | sort -u`
  (paths are relative to the project file).
  Rendered outputs next to a project (`*.mkv`, `*.mp4` of the same name)
  are fine to re-encode.
- **Phone videos** (`VID_*.mp4`): often variable frame rate (keep
  `-fps_mode passthrough`), sometimes 10-bit or HDR - then upload as `p010`
  instead of `nv12`, keep `color_trc` (`arib-std-b67`, `smpte2084`), and
  check the result plays with the right colours. Keep the rotation metadata
  (`-map_metadata 0` does for MP4) and check a frame's orientation.
- **MKV and other containers**: write the same container type, or MP4 when
  every stream fits (AV1 + AAC/Opus); copy subtitle streams with
  `-map 0 -c:s copy` in MKV.
- **GIFs and very small or short clips** (WhatsApp `*.gif`, a few seconds):
  not worth it; AV1 saves little there.

## Expected results

On the importer's test footage (4K60 H.264 at 41 Mbit/s): AV1 at ~11.6
Mbit/s, 28 % of the original size for long recordings, 1.79 GB → 450 MB
over a mixed set; clips of a second or two keep 40-70 % of their size.
