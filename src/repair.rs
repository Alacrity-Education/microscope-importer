//! Repairing damaged camera files.
//!
//! The typical damage is a run of disk blocks that never reached the card:
//! the container is intact, but a few packets are (partly) zeros. A decoder
//! skips such a packet and the frames after it, which predict from it, smear
//! until the next keyframe; players hide this, the checking decode reports
//! it.
//!
//! A damaged file is analysed packet by packet. A video packet is broken
//! when
//!
//! * its NAL units do not exactly fill it, or one carries the forbidden bit,
//!   or its payload holds `00 00 00`, `00 00 01` or `00 00 02` - sequences
//!   H.264 and HEVC never contain (emulation prevention), which is how
//!   zeroed blocks show; or
//! * decoding it yields no frame.
//!
//! An audio packet is broken when decoding it yields no frame.
//!
//! Every broken video packet is dropped together with the packets after it
//! up to the next intact keyframe (in decode order: exactly the frames that
//! depend on it); broken audio packets are dropped on their own. The drop
//! happens on the input side of ffmpeg (`-bsf noise=drop=...` on the byte
//! position of each packet), so the decoder never sees damaged data:
//!
//! * re-encoding to AV1, the gap is filled by repeating the last good frame
//!   (the first good one for a gap at the start, the last one for a gap at
//!   the end): a short freeze instead of a smear;
//! * as a stream copy, the packets are simply left out: players hold the
//!   last frame across the gap.
//!
//! A file with no intact video frame at all cannot be repaired.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{bail, Context, Result};

use crate::stitch::{Cancelled, Probe};

/// What to drop from a damaged file, and what is left.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Damage {
    /// Byte positions of the video packets to drop, as inclusive ranges.
    pub video_drop: Vec<(u64, u64)>,
    /// Byte positions of the audio packets to drop.
    pub audio_drop: Vec<u64>,
    /// Video packets that are broken themselves.
    pub broken: usize,
    /// Video frames kept and in all.
    pub kept: usize,
    pub frames: usize,
    /// Seconds of video at the end that are dropped (filled by repeating
    /// the last frame when re-encoding).
    pub tail_secs: f64,
}

impl Damage {
    /// One line for the log.
    pub fn describe(&self) -> String {
        format!(
            "{} broken video packet(s), {} of {} frames kept, {} audio packet(s) dropped",
            self.broken,
            self.kept,
            self.frames,
            self.audio_drop.len()
        )
    }
}

/// One packet of a stream, in decode order.
#[derive(Clone, Debug, PartialEq)]
pub struct Packet {
    pub pts: f64,
    pub pos: u64,
    pub size: u64,
    pub key: bool,
}

/// Whether a length-prefixed (MP4-style) H.264/HEVC packet is intact.
/// `header` is the NAL header length: 1 for H.264, 2 for HEVC.
pub fn nal_packet_ok(data: &[u8], header: usize) -> bool {
    let mut rest = data;
    if rest.is_empty() {
        return false;
    }
    while !rest.is_empty() {
        if rest.len() < 4 {
            return false;
        }
        let len = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        rest = &rest[4..];
        if len < header || len > rest.len() {
            return false;
        }
        let (nal, tail) = rest.split_at(len);
        rest = tail;
        if nal[0] & 0x80 != 0 {
            return false;
        }
        // Emulation prevention: 00 00 followed by 00, 01 or 02 never occurs.
        if nal[header..]
            .windows(3)
            .any(|w| w[0] == 0 && w[1] == 0 && w[2] <= 2)
        {
            return false;
        }
    }
    true
}

/// Packets to drop: every broken packet and those after it up to the next
/// intact keyframe. Returns indices into `packets`, in order.
pub fn drop_set(packets: &[Packet], broken: &HashSet<usize>) -> Vec<usize> {
    let mut out = Vec::new();
    let mut dropping = false;
    for (i, p) in packets.iter().enumerate() {
        if broken.contains(&i) {
            dropping = true;
        } else if p.key {
            dropping = false;
        }
        if dropping {
            out.push(i);
        }
    }
    out
}

/// Turn dropped packet indices into inclusive byte ranges: consecutive
/// packets whose positions increase share one range.
pub fn ranges(packets: &[Packet], drop: &[usize]) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    let mut last: Option<usize> = None;
    for &i in drop {
        let p = &packets[i];
        let end = p.pos + p.size.max(1) - 1;
        match (last, out.last_mut()) {
            (Some(l), Some(r)) if l + 1 == i && p.pos > r.1 => r.1 = end,
            _ => out.push((p.pos, end)),
        }
        last = Some(i);
    }
    out
}

/// The `noise` bitstream filter expression that drops the packets in the
/// given sorted, disjoint byte ranges. ffmpeg's expression parser limits
/// nesting to about a hundred levels, so instead of a sum of thousands of
/// terms this is a binary search over the ranges: nesting and the work per
/// packet grow with the logarithm of their number.
pub fn drop_expr(ranges: &[(u64, u64)]) -> String {
    match ranges {
        [] => "0".into(),
        [(a, b)] => format!("between(pos\\,{a}\\,{b})"),
        _ => {
            let m = ranges.len() / 2;
            format!(
                "if(lt(pos\\,{})\\,{}\\,{})",
                ranges[m].0,
                drop_expr(&ranges[..m]),
                drop_expr(&ranges[m..])
            )
        }
    }
}

/// ffmpeg input options (before `-i`) that drop the damaged packets. The
/// filter settings can be far longer than a command-line argument may be,
/// so they are written next to `stem` and loaded from there (`-/bsf`).
pub fn input_args(d: &Damage, stem: &Path) -> Result<Vec<OsString>> {
    let mut args = Vec::new();
    let mut audio: Vec<(u64, u64)> = d.audio_drop.iter().map(|&p| (p, p)).collect();
    audio.sort_unstable();
    for (stream, ranges) in [("v", &d.video_drop), ("a", &audio)] {
        if ranges.is_empty() {
            continue;
        }
        let file = stem.with_extension(format!("{stream}.bsf"));
        std::fs::write(&file, format!("noise=drop={}", drop_expr(ranges)))
            .with_context(|| format!("cannot write {}", file.display()))?;
        args.push(format!("-/bsf:{stream}").into());
        args.push(file.into());
    }
    Ok(args)
}

/// Run ffprobe and return its CSV lines, killing it on cancel.
fn ffprobe_lines(args: &[&str], path: &Path, cancel: &AtomicBool) -> Result<Vec<String>> {
    let mut child = Command::new("ffprobe")
        .args(["-v", "quiet"])
        .args(args)
        .args(["-of", "compact=p=0"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("cannot run ffprobe")?;
    let _own = crate::gpu::OwnPid::new(child.id());
    let mut lines = Vec::new();
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Cancelled.into());
        }
        let Ok(line) = line else { break };
        lines.push(line);
    }
    child.wait()?;
    Ok(lines)
}

/// The `key=value` fields of one line of ffprobe's compact output.
fn fields(line: &str) -> std::collections::HashMap<&str, &str> {
    line.split('|').filter_map(|f| f.split_once('=')).collect()
}

fn packets_of(lines: &[String], stream: u64) -> Vec<Packet> {
    lines
        .iter()
        .filter_map(|l| {
            let f = fields(l);
            if f.get("stream_index")?.parse::<u64>().ok()? != stream {
                return None;
            }
            Some(Packet {
                pts: f
                    .get("pts_time")
                    .and_then(|t| t.parse().ok())
                    .unwrap_or(f64::NAN),
                pos: f.get("pos")?.parse().ok()?,
                size: f.get("size")?.parse().ok()?,
                key: f.get("flags").is_some_and(|k| k.starts_with('K')),
            })
        })
        .collect()
}

/// Analyse a damaged file. `None`: no intact video frame, it cannot be
/// repaired.
pub fn analyse(path: &Path, probe: &Probe, cancel: &AtomicBool) -> Result<Option<Damage>> {
    let vindex = probe.video["index"]
        .as_u64()
        .context("no video stream index")?;
    let aindex = probe.audio.as_ref().and_then(|a| a["index"].as_u64());
    let codec = probe.video["codec_name"].as_str().unwrap_or("");
    let header = match codec {
        "h264" => Some(1),
        "hevc" => Some(2),
        _ => None,
    };

    let lines = ffprobe_lines(
        &[
            "-show_entries",
            "packet=stream_index,pts_time,pos,size,flags",
        ],
        path,
        cancel,
    )?;
    let video = packets_of(&lines, vindex);
    let audio = aindex.map(|a| packets_of(&lines, a)).unwrap_or_default();
    if video.is_empty() {
        return Ok(None);
    }

    // Decode once: packets that give no frame are broken.
    let frames = ffprobe_lines(
        &[
            "-threads",
            "0",
            "-show_entries",
            "frame=stream_index,pkt_pos",
        ],
        path,
        cancel,
    )?;
    let mut decoded: HashSet<(u64, u64)> = HashSet::new();
    for l in &frames {
        let f = fields(l);
        if let (Some(s), Some(p)) = (f.get("stream_index"), f.get("pkt_pos")) {
            if let (Ok(s), Ok(p)) = (s.parse(), p.parse()) {
                decoded.insert((s, p));
            }
        }
    }
    if decoded.is_empty() {
        bail!("ffprobe decoded nothing in {}", path.display());
    }

    let mut broken: HashSet<usize> = HashSet::new();
    let mut file = File::open(path)?;
    let mut buf = Vec::new();
    for (i, p) in video.iter().enumerate() {
        if !decoded.contains(&(vindex, p.pos)) {
            broken.insert(i);
            continue;
        }
        if let Some(h) = header {
            buf.resize(p.size as usize, 0);
            file.seek(SeekFrom::Start(p.pos))?;
            if file.read_exact(&mut buf).is_err() || !nal_packet_ok(&buf, h) {
                broken.insert(i);
            }
        }
    }
    let drop = drop_set(&video, &broken);
    let kept = video.len() - drop.len();
    if kept == 0 {
        return Ok(None);
    }
    // Dropped video at the end, up to the file's duration.
    let last_kept = (0..video.len())
        .filter(|i| drop.binary_search(i).is_err())
        .map(|i| video[i].pts)
        .filter(|t| t.is_finite())
        .fold(0.0, f64::max);
    let frame_secs = probe.duration / video.len() as f64;
    let tail_secs = (probe.duration - last_kept - frame_secs).max(0.0);
    let audio_drop = aindex
        .map(|a| {
            audio
                .iter()
                .filter(|p| !decoded.contains(&(a, p.pos)))
                .map(|p| p.pos)
                .collect()
        })
        .unwrap_or_default();
    Ok(Some(Damage {
        video_drop: ranges(&video, &drop),
        audio_drop,
        broken: broken.len(),
        kept,
        frames: video.len(),
        tail_secs,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nal(payload: &[u8]) -> Vec<u8> {
        let mut v = (payload.len() as u32).to_be_bytes().to_vec();
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn checks_nal_structure_and_zero_runs() {
        let good = [nal(&[0x65, 1, 2, 0, 0, 3, 0, 9]), nal(&[0x06, 5, 5])].concat();
        assert!(nal_packet_ok(&good, 1));
        // Zeroed blocks inside a NAL.
        assert!(!nal_packet_ok(&nal(&[0x41, 7, 0, 0, 0, 0, 8]), 1));
        assert!(!nal_packet_ok(&nal(&[0x41, 7, 0, 0, 1, 8]), 1));
        // Zero length prefix (the real card damage), overlong, forbidden bit.
        assert!(!nal_packet_ok(&[0, 0, 0, 0, 0x41, 1, 2], 1));
        assert!(!nal_packet_ok(&[0, 0, 0, 9, 0x41, 1], 1));
        assert!(!nal_packet_ok(&nal(&[0xC1, 1]), 1));
        assert!(!nal_packet_ok(&[], 1));
        // HEVC: two header bytes.
        assert!(nal_packet_ok(&nal(&[0x26, 0x01, 0xAF, 0, 0, 3]), 2));
    }

    fn packets(keys: &str) -> Vec<Packet> {
        keys.chars()
            .enumerate()
            .map(|(i, c)| Packet {
                pts: i as f64,
                pos: 100 * i as u64,
                size: 50,
                key: c == 'K',
            })
            .collect()
    }

    #[test]
    fn drops_from_a_broken_packet_to_the_next_intact_keyframe() {
        let p = packets("KPPPKPPPKPP");
        // Broken P at 2: drop 2,3. Broken keyframe at 8: drop 8..end.
        let broken: HashSet<usize> = [2, 8].into();
        let d = drop_set(&p, &broken);
        assert_eq!(d, vec![2, 3, 8, 9, 10]);
        assert_eq!(ranges(&p, &d), vec![(200, 349), (800, 1049)]);
        // A broken keyframe followed by a broken one: on to the third.
        let broken: HashSet<usize> = [0, 4].into();
        assert_eq!(drop_set(&p, &broken), vec![0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(
            drop_expr(&[(1, 2), (5, 9)]),
            "if(lt(pos\\,5)\\,between(pos\\,1\\,2)\\,between(pos\\,5\\,9))"
        );
        assert_eq!(drop_expr(&[]), "0");
        // Thousands of ranges nest only a few dozen parentheses deep.
        let many: Vec<(u64, u64)> = (0..5000).map(|i| (i * 10, i * 10 + 5)).collect();
        let (mut level, mut deepest) = (0usize, 0);
        for c in drop_expr(&many).chars() {
            match c {
                '(' => {
                    level += 1;
                    deepest = deepest.max(level);
                }
                ')' => level -= 1,
                _ => {}
            }
        }
        assert!(deepest < 40, "{deepest}");
    }
}

#[cfg(test)]
mod parse_tests {
    use super::*;

    #[test]
    fn reads_ffprobe_compact_lines_in_any_field_order() {
        let lines = vec![
            "stream_index=0|pts_time=0.000000|size=50|pos=48|flags=K__".to_owned(),
            "stream_index=1|pts_time=0.000000|size=9|pos=98|flags=K__".to_owned(),
            "stream_index=0|pos=107|pts_time=0.033333|flags=___|size=20".to_owned(),
        ];
        let v = packets_of(&lines, 0);
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].pos, v[0].size, v[0].key), (48, 50, true));
        assert_eq!((v[1].pos, v[1].size, v[1].key), (107, 20, false));
    }
}
