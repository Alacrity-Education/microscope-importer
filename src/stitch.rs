//! Stitching the camera's fixed-length segments back into recordings.
//!
//! The microscope writes `YYYYMMDDhhmmss_NNNNNNX.MP4` (start time, file
//! counter, channel letter) and cuts a new file every 1, 2, 3, 5, 10, 15 or 20
//! minutes. Two files belong to the same recording when
//!
//!   * the earlier one has the full segment length (detected per recording),
//!   * the counter goes up by exactly one and the channel letter matches,
//!   * the next one starts at most 2 s after the earlier one ends, and
//!   * both have identical stream parameters.
//!
//! The counter condition also protects against a camera whose clock was
//! reset: footage of two sessions can never interleave.
//!
//! Recordings are joined with ffmpeg's concat demuxer as a stream copy: the
//! output carries the camera's packets unchanged. Every input is decoded once
//! beforehand; a damaged file is replaced by black video and silence of the
//! same length, with a note naming the file, encoded to match the camera's
//! stream parameters so it splices in. The damaged file itself is placed
//! unchanged next to the recordings as well.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use serde_json::Value;

use crate::estimate::StageKind;
use crate::gpu::{self, Gpu};
use crate::repair::{self, Damage};
use crate::schedule::{Board, Pick};
use crate::util::{self, days_from_civil, log, unique_path};

/// Segment lengths the camera can be set to, in seconds.
pub const SEGMENT_LENGTHS: [f64; 7] = [60.0, 120.0, 180.0, 300.0, 600.0, 900.0, 1200.0];
/// How far a full segment's duration may be off its nominal length.
pub const SEGMENT_TOLERANCE: f64 = 1.5;
/// Largest gap between two files of one recording, in seconds.
pub const MAX_GAP: f64 = 2.0;
/// First line of the note shown over the black filler.
pub const BLACK_NOTE: &str = "Source file - check original footage";
/// Names of the per-card ledgers kept next to the originals.
pub const PROCESSED_LEDGER: &str = "processed.txt";
pub const DAMAGED_LEDGER: &str = "damaged.txt";
/// Parallel decode checks; each ffmpeg is multi-threaded already.
const CHECK_WORKERS: usize = 3;

/// Error used to unwind an import the user cancelled.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// What a camera file name says about the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraName {
    /// The 14 digits as written.
    pub stamp: String,
    /// Seconds since the epoch, camera clock (time zone irrelevant).
    pub start: i64,
    pub counter: u32,
    pub channel: String,
}

/// Parse `YYYYMMDDhhmmss_NNNNNNX.mp4` (case-insensitive extension, the
/// channel letter is optional).
pub fn parse_name(name: &str) -> Option<CameraName> {
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".mp4")?;
    let (stamp, rest) = stem.split_once('_')?;
    if stamp.len() != 14 || !stamp.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits != 6 {
        return None;
    }
    let channel = &rest[6..];
    if channel.len() > 1 || !channel.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let n = |r: std::ops::Range<usize>| stamp[r].parse::<u32>().unwrap();
    let (y, mo, d, h, mi, s) = (n(0..4), n(4..6), n(6..8), n(8..10), n(10..12), n(12..14));
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 {
        return None;
    }
    let start = days_from_civil(y as i64, mo, d) * 86400 + (h * 3600 + mi * 60 + s) as i64;
    Some(CameraName {
        stamp: stamp.to_owned(),
        start,
        counter: rest[..6].parse().ok()?,
        channel: channel.to_ascii_uppercase(),
    })
}

/// The nominal segment length a duration corresponds to, if any.
pub fn segment_length(duration: f64) -> Option<f64> {
    SEGMENT_LENGTHS
        .iter()
        .copied()
        .find(|l| (duration - l).abs() <= SEGMENT_TOLERANCE)
}

/// What ffprobe says about a file.
#[derive(Clone, Debug)]
pub struct Probe {
    pub duration: f64,
    /// Codec parameters of all streams; files only join when they match.
    pub signature: String,
    pub video: Value,
    pub audio: Option<Value>,
    /// Number of video frames from the container index, if present.
    pub frames: Option<u64>,
}

pub fn probe(path: &Path) -> Option<Probe> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let info: Value = serde_json::from_slice(&out.stdout).ok()?;
    let duration: f64 = info["format"]["duration"].as_str()?.parse().ok()?;
    let streams = info["streams"].as_array()?;
    let video = streams.iter().find(|s| s["codec_type"] == "video")?.clone();
    let audio = streams.iter().find(|s| s["codec_type"] == "audio").cloned();
    let keys = [
        "codec_type",
        "codec_name",
        "profile",
        "width",
        "height",
        "pix_fmt",
        "r_frame_rate",
        "sample_rate",
        "channels",
    ];
    let signature = streams
        .iter()
        .map(|s| {
            keys.iter()
                .map(|k| s[*k].to_string())
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect::<Vec<_>>()
        .join(";");
    let frames = video["nb_frames"].as_str().and_then(|s| s.parse().ok());
    Some(Probe {
        duration,
        signature,
        video,
        audio,
        frames,
    })
}

/// One video file waiting to be stitched.
#[derive(Clone, Debug)]
pub struct Clip {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    pub cam: Option<CameraName>,
    pub probe: Option<Probe>,
    /// Decoding reported errors.
    pub bad: bool,
    /// For a damaged clip: the packets to drop to repair it; `None` if it
    /// cannot be repaired (no intact frame).
    pub repair: Option<Damage>,
}

impl Clip {
    pub fn new(path: PathBuf) -> Self {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Clip {
            size: fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
            cam: parse_name(&name),
            probe: None,
            bad: false,
            repair: None,
            name,
            path,
        }
    }

    fn duration(&self) -> f64 {
        self.probe.as_ref().map_or(0.0, |p| p.duration)
    }

    /// Damaged beyond repair: black filler stands in for it.
    fn filler(&self) -> bool {
        self.bad && self.repair.is_none()
    }

    fn end(&self) -> f64 {
        self.cam.as_ref().map_or(0.0, |c| c.start as f64) + self.duration()
    }
}

/// Whether two stream signatures match. A field ffprobe could not
/// determine (a file without a single decodable frame has no profile or
/// pixel format) matches anything.
pub fn signatures_match(a: &str, b: &str) -> bool {
    let unknown = |f: &str| f == "\"unknown\"" || f == "null";
    let (sa, sb): (Vec<&str>, Vec<&str>) = (a.split(';').collect(), b.split(';').collect());
    sa.len() == sb.len()
        && sa.iter().zip(&sb).all(|(x, y)| {
            let (fx, fy): (Vec<&str>, Vec<&str>) = (x.split(',').collect(), y.split(',').collect());
            fx.len() == fy.len()
                && fx
                    .iter()
                    .zip(&fy)
                    .all(|(p, q)| p == q || unknown(p) || unknown(q))
        })
}

/// A clip beyond repair may lack stream parameters ffprobe gets from
/// decoded frames; its filler borrows them from an intact clip of the same
/// recording.
fn borrow_params(clips: &mut [Clip], groups: &[Vec<usize>]) {
    const KEYS: [&str; 7] = [
        "profile",
        "pix_fmt",
        "color_range",
        "color_space",
        "color_transfer",
        "color_primaries",
        "time_base",
    ];
    for g in groups {
        let Some(donor) = g
            .iter()
            .find(|&&i| !clips[i].bad)
            .and_then(|&i| clips[i].probe.as_ref().map(|p| p.video.clone()))
        else {
            continue;
        };
        for &i in g {
            if !clips[i].filler() {
                continue;
            }
            if let Some(p) = clips[i].probe.as_mut() {
                for k in KEYS {
                    let missing = p.video[k].as_str().is_none_or(|v| v == "unknown");
                    if missing && !donor[k].is_null() {
                        p.video[k] = donor[k].clone();
                    }
                }
            }
        }
    }
}

/// Split clips into recordings. Clips without a camera name or without
/// probe data stay on their own. Returns groups of indices into `clips`,
/// in chronological order.
pub fn group(clips: &[Clip]) -> Vec<Vec<usize>> {
    let mut order: Vec<usize> = (0..clips.len()).collect();
    order.sort_by(|&a, &b| {
        let key = |c: &Clip| {
            c.cam
                .as_ref()
                .map(|n| (0, n.start, n.counter, c.name.clone()))
                .unwrap_or((1, 0, 0, c.name.clone()))
        };
        key(&clips[a]).cmp(&key(&clips[b]))
    });
    let mut groups: Vec<Vec<usize>> = Vec::new();
    // Per channel: index into `groups` of the recording that is still open.
    let mut open: HashMap<String, usize> = HashMap::new();
    for i in order {
        let clip = &clips[i];
        let (Some(cam), Some(probe)) = (&clip.cam, &clip.probe) else {
            groups.push(vec![i]);
            continue;
        };
        if let Some(&g) = open.get(&cam.channel) {
            let chain = &groups[g];
            let prev = &clips[*chain.last().unwrap()];
            let first = &clips[chain[0]];
            let seg = segment_length(prev.duration());
            let prev_cam = prev.cam.as_ref().unwrap();
            let gap = cam.start as f64 - prev.end();
            let joins = seg.is_some()
                && (chain.len() == 1 || seg == segment_length(first.duration()))
                && cam.counter == prev_cam.counter + 1
                && gap.abs() <= MAX_GAP
                && prev
                    .probe
                    .as_ref()
                    .is_some_and(|p| signatures_match(&p.signature, &probe.signature));
            if joins {
                groups[g].push(i);
                continue;
            }
        }
        open.insert(cam.channel.clone(), groups.len());
        groups.push(vec![i]);
    }
    groups
}

/// File name of a recording: `YYYY-MM-DD_hh-mm-ss_<first>-<last>.mp4`; a
/// file that is not a camera segment keeps its own name.
pub fn output_name(clips: &[&Clip]) -> String {
    let first = clips[0];
    let Some(cam) = &first.cam else {
        return first.name.clone();
    };
    let s = &cam.stamp;
    let mut name = format!(
        "{}-{}-{}_{}-{}-{}_{:06}{}",
        &s[0..4],
        &s[4..6],
        &s[6..8],
        &s[8..10],
        &s[10..12],
        &s[12..14],
        cam.counter,
        cam.channel
    );
    if clips.len() > 1 {
        if let Some(last) = &clips[clips.len() - 1].cam {
            name += &format!("-{:06}{}", last.counter, last.channel);
        }
    }
    name + ".mp4"
}

/// Receives progress from the stitcher.
pub trait Progress: Sync {
    fn stage(&self, kind: Option<StageKind>);
    fn set_total(&self, kind: StageKind, total: f64);
    fn advance(&self, kind: StageKind, amount: f64);
    fn detail(&self, text: String);
}

/// Outcome of stitching one card.
#[derive(Debug, Default)]
pub struct Report {
    pub outputs: Vec<PathBuf>,
    /// Decoded with errors: repaired, or replaced by black filler.
    pub damaged: Vec<String>,
    /// The damaged files that were repaired (the others got black filler,
    /// or are a recording of their own unchanged).
    pub repaired: Vec<String>,
    /// Could not be used at all; left out of every recording.
    pub unreadable: Vec<String>,
    /// Damaged and unreadable files placed unchanged next to the
    /// recordings, so whatever is still playable in them is at hand.
    pub as_is: Vec<PathBuf>,
}

struct FfOutput {
    success: bool,
    stderr: String,
}

/// Run ffmpeg, reporting the output timestamp it has reached (seconds).
fn run_ffmpeg(
    args: &[OsString],
    cancel: &AtomicBool,
    mut on_time: impl FnMut(f64),
) -> Result<FfOutput> {
    let mut child = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-nostats",
            "-progress",
            "pipe:1",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run ffmpeg (is it installed?)")?;
    let _own = gpu::OwnPid::new(child.id());
    let mut stderr = child.stderr.take().unwrap();
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf.truncate(64 * 1024);
        String::from_utf8_lossy(&buf).into_owned()
    });
    let stdout = BufReader::new(child.stdout.take().unwrap());
    for line in stdout.lines() {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = err_reader.join();
            return Err(Cancelled.into());
        }
        let Ok(line) = line else { break };
        if let Some(us) = line.strip_prefix("out_time_us=") {
            if let Ok(us) = us.trim().parse::<i64>() {
                on_time(us.max(0) as f64 / 1e6);
            }
        }
    }
    let status = child.wait()?;
    let stderr = err_reader.join().unwrap_or_default();
    if cancel.load(Ordering::Relaxed) {
        return Err(Cancelled.into());
    }
    Ok(FfOutput {
        success: status.success(),
        stderr,
    })
}

/// Fully decode a file; any reported error means it is damaged.
fn decodes_cleanly(
    path: &Path,
    duration: f64,
    cancel: &AtomicBool,
    mut on_fraction: impl FnMut(f64),
) -> Result<bool> {
    let args: Vec<OsString> = vec![
        "-i".into(),
        path.into(),
        "-map".into(),
        "0".into(),
        "-f".into(),
        "null".into(),
        "-".into(),
    ];
    let out = run_ffmpeg(&args, cancel, |t| {
        on_fraction((t / duration.max(0.001)).clamp(0.0, 1.0))
    })?;
    if !out.stderr.trim().is_empty() {
        log(format!(
            "decode errors in {}: {}",
            path.display(),
            out.stderr.lines().take(3).collect::<Vec<_>>().join(" | ")
        ));
    }
    Ok(out.success && out.stderr.trim().is_empty())
}

/// Whether a damaged clip can be replaced by black filler that splices into
/// a stream copy (H.264 video, AAC or no audio).
fn black_supported(clip: &Clip) -> bool {
    let Some(p) = &clip.probe else { return false };
    p.video["codec_name"] == "h264" && p.audio.as_ref().is_none_or(|a| a["codec_name"] == "aac")
}

/// Font of the note on the black filler, bundled so the note renders the
/// same everywhere, also on systems without any fonts installed.
const NOTE_FONT: &[u8] = include_bytes!("../assets/DejaVuSans-Bold.ttf");

/// A path as a single-quoted filtergraph option value.
fn filter_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

/// Frames per second of a video stream, rounded (at least 1).
fn fps_of(v: &Value) -> f64 {
    let fps = v["r_frame_rate"].as_str().unwrap_or("30/1");
    let (num, den) = fps.split_once('/').unwrap_or((fps, "1"));
    (num.parse::<f64>().unwrap_or(30.0) / den.parse::<f64>().unwrap_or(1.0))
        .round()
        .max(1.0)
}

/// MP4 track timescale of a video stream, so every part of a recording
/// uses the camera's.
fn timescale_of(v: &Value) -> String {
    v["time_base"]
        .as_str()
        .and_then(|t| t.split_once('/'))
        .map_or("90000", |(_, d)| d)
        .to_owned()
}

/// An AV1 encoder on a GPU, at a quality.
#[derive(Clone, Copy)]
struct Av1<'a> {
    gpu: &'a Gpu,
    quality: u32,
}

/// Encode black video + silence matching `clip`, with the note over it:
/// H.264 matching the camera's stream when `av1` is `None`, else AV1 on
/// that GPU matching the other re-encoded parts.
fn make_black(
    clip: &Clip,
    target: &Path,
    scratch: &Path,
    av1: Option<Av1>,
    cancel: &AtomicBool,
    mut on_secs: impl FnMut(f64),
) -> Result<()> {
    let p = clip.probe.as_ref().context("no stream information")?;
    let v = &p.video;
    let size = format!("{}x{}", v["width"], v["height"]);
    let fps = v["r_frame_rate"].as_str().unwrap_or("30/1");
    let gop = fps_of(v);
    let timescale = timescale_of(v);

    let font = scratch.join("note.ttf");
    fs::write(&font, NOTE_FONT)?;
    let mut filters = Vec::new();
    for (i, line) in [BLACK_NOTE, clip.name.as_str()].iter().enumerate() {
        let textfile = scratch.join(format!("note{i}.txt"));
        fs::write(&textfile, line)?;
        let y = if i == 0 {
            "h/2-text_h*1.3"
        } else {
            "h/2+text_h*0.3"
        };
        filters.push(format!(
            "drawtext=fontfile={}:textfile={}:fontcolor=white:fontsize=h/18:x=(w-text_w)/2:y={y}",
            filter_quote(&font),
            filter_quote(&textfile)
        ));
    }

    let mut args: Vec<OsString> = vec!["-y".into()];
    if let Some(a) = av1 {
        args.extend(gpu::device_args(a.gpu));
        // Full-range footage gets full-range black, then the same colour
        // tags as the re-encoded segments, then off to the GPU.
        if gpu::color_filter(v).is_some_and(|f| f.contains("range=pc")) {
            filters.push("scale=out_range=pc".into());
        }
        filters.extend(gpu::color_filter(v));
        filters.push(gpu::upload_filter(a.gpu));
        // Draw and upload one frame, then repeat it on the GPU: drawing
        // and uploading every 4K frame would make the filler slower than
        // re-encoding real footage.
        filters.insert(0, "trim=end_frame=1".into());
        filters.push(format!("loop=loop=-1:size=1,fps={fps}"));
    }
    args.extend(
        [
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            format!("color=black:s={size}:r={fps}"),
        ]
        .map(OsString::from),
    );
    if let Some(a) = &p.audio {
        let channels = a["channels"].as_u64().unwrap_or(1);
        let layout = match channels {
            1 => "mono".to_owned(),
            2 => "stereo".to_owned(),
            n => format!("{n}c"),
        };
        let rate = a["sample_rate"].as_str().unwrap_or("48000");
        args.extend(
            [
                "-f",
                "lavfi",
                "-i",
                &format!("anullsrc=r={rate}:cl={layout}"),
            ]
            .map(OsString::from),
        );
    }
    args.extend(
        [
            "-filter_complex",
            &format!("[0:v]{}[v]", filters.join(",")),
            "-map",
            "[v]",
            "-t",
            &format!("{:.6}", p.duration),
        ]
        .map(OsString::from),
    );
    if let Some(a) = av1 {
        args.extend(gpu::encoder_args(a.gpu, a.quality));
        args.extend(
            [
                "-g",
                &format!("{}", gop * 2.0),
                "-video_track_timescale",
                &timescale,
            ]
            .map(OsString::from),
        );
    } else {
        x264_black_args(&mut args, v, gop, &timescale);
    }
    if p.audio.is_some() {
        args.extend(["-map", "1:a", "-c:a", "aac", "-b:a", "64k"].map(OsString::from));
    }
    args.push(target.into());

    let mut last = 0.0;
    let out = run_ffmpeg(&args, cancel, |t| {
        let t = t.min(p.duration);
        on_secs(t - last);
        last = t;
    })?;
    on_secs(p.duration - last);
    if !out.success {
        bail!(
            "cannot encode black filler for {}: {}",
            clip.name,
            out.stderr.trim()
        );
    }
    Ok(())
}

/// H.264 settings that make the filler splice into the camera's stream.
fn x264_black_args(args: &mut Vec<OsString>, v: &Value, gop: f64, timescale: &str) {
    args.extend(
        [
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-tune",
            "stillimage",
            "-pix_fmt",
            v["pix_fmt"].as_str().unwrap_or("yuv420p"),
            "-bf",
            "0",
            "-g",
            &format!("{gop}"),
            // Every keyframe carries its own SPS/PPS, so the filler decodes
            // with its own parameter sets inside the camera's stream.
            "-x264-params",
            "repeat-headers=1",
            "-video_track_timescale",
            timescale,
        ]
        .map(OsString::from),
    );
    let profile = v["profile"].as_str().unwrap_or("").to_ascii_lowercase();
    let profile = if profile.contains("baseline") {
        Some("baseline")
    } else if profile.starts_with("main") {
        Some("main")
    } else if profile.starts_with("high") {
        Some("high")
    } else {
        None
    };
    if let Some(profile) = profile {
        args.extend(["-profile:v", profile].map(OsString::from));
    }
    for (opt, key) in [
        ("-color_range", "color_range"),
        ("-colorspace", "color_space"),
        ("-color_primaries", "color_primaries"),
        ("-color_trc", "color_transfer"),
    ] {
        if let Some(val) = v[key].as_str().filter(|s| *s != "unknown") {
            args.extend([opt, val].map(OsString::from));
        }
    }
}

/// Re-encode one clip to AV1 on a GPU: video decoded on the GPU too
/// (`hw_decode`) or in software and uploaded, audio copied unchanged.
fn transcode(
    clip: &Clip,
    target: &Path,
    av1: Av1,
    hw_decode: bool,
    cancel: &AtomicBool,
    mut on_secs: impl FnMut(f64),
) -> Result<FfOutput> {
    let p = clip.probe.as_ref().context("no stream information")?;
    let v = &p.video;
    let mut args: Vec<OsString> = vec!["-y".into()];
    args.extend(gpu::device_args(av1.gpu));
    let mut filters: Vec<String> = Vec::new();
    // A repaired clip: the damaged packets never reach the decoder, and the
    // gaps they leave are filled by repeating the neighbouring good frame.
    let fill = clip.repair.as_ref().map(|d| {
        let mut f = format!(
            "fps=fps={}:start_time=0",
            v["r_frame_rate"].as_str().unwrap_or("30/1")
        );
        if d.tail_secs > 0.0 {
            f += &format!(",tpad=stop_mode=clone:stop_duration={:.6}", d.tail_secs);
        }
        f
    });
    if hw_decode {
        args.extend(gpu::hw_decode_args());
        filters.extend(fill.clone());
        filters.extend(gpu::color_filter(v));
        filters.extend(gpu::hw_frames_filter(av1.gpu).map(String::from));
    } else {
        // Repeat frames after the upload: repeating them before it runs
        // out of upload surfaces.
        filters.extend(gpu::color_filter(v));
        filters.push(gpu::upload_filter(av1.gpu));
        filters.extend(fill.clone());
    }
    if let Some(d) = &clip.repair {
        args.extend(repair::input_args(d, target)?);
    }
    args.extend(["-i".into(), clip.path.clone().into()]);
    args.extend(["-map", "0:v:0", "-map", "0:a?"].map(OsString::from));
    if !filters.is_empty() {
        args.extend(["-vf".into(), filters.join(",").into()]);
    }
    args.extend(gpu::encoder_args(av1.gpu, av1.quality));
    if clip.repair.is_some() {
        args.extend(["-t".into(), format!("{:.6}", p.duration).into()]);
    }
    args.extend(
        [
            "-g",
            &format!("{}", fps_of(v) * 2.0),
            "-fps_mode",
            "passthrough",
            "-c:a",
            "copy",
            "-map_metadata",
            "0",
            "-video_track_timescale",
            &timescale_of(v),
        ]
        .map(OsString::from),
    );
    args.push(target.into());
    let mut last = 0.0;
    let out = run_ffmpeg(&args, cancel, |t| {
        let t = t.min(p.duration);
        on_secs(t - last);
        last = t;
    })?;
    if out.success {
        on_secs(p.duration - last);
    } else {
        // Nothing of a failed attempt counts.
        on_secs(-last);
    }
    Ok(out)
}

/// Check an encoded part against its source: same length, same frames.
fn check_part(part: &Path, clip: &Clip) -> Result<Probe> {
    let got = probe(part).with_context(|| format!("AV1 encode of {} is unreadable", clip.name))?;
    let want = clip.duration();
    if (got.duration - want).abs() > 0.5 + 0.01 * want {
        bail!(
            "AV1 encode of {} lasts {:.2}s, expected {want:.2}s",
            clip.name,
            got.duration
        );
    }
    if let (Some(w), Some(g)) = (clip.probe.as_ref().and_then(|p| p.frames), got.frames) {
        if !clip.bad && w != g {
            bail!("AV1 encode of {} has {g} frames, expected {w}", clip.name);
        }
    }
    Ok(got)
}

/// Encode one unit of work on a GPU into `target`: the clip re-encoded
/// (repaired if damaged), or black filler for a clip beyond repair. A failed
/// GPU decode is retried with software decoding (the encode stays on the
/// GPU). A repair that fails or does not decode cleanly gives way to black
/// filler. Returns the part's probe and whether it is filler.
fn encode_unit(
    clip: &Clip,
    target: &Path,
    scratch: &Path,
    av1: Av1,
    cancel: &AtomicBool,
    mut on_secs: impl FnMut(f64),
) -> Result<(Probe, bool)> {
    let black = |on_secs: &mut dyn FnMut(f64)| -> Result<(Probe, bool)> {
        fs::create_dir_all(scratch)?;
        make_black(clip, target, scratch, Some(av1), cancel, on_secs)?;
        Ok((check_part(target, clip)?, true))
    };
    if clip.filler() {
        return black(&mut on_secs);
    }
    let mut out = transcode(clip, target, av1, true, cancel, &mut on_secs)?;
    if !out.success {
        log(format!(
            "{}: GPU decode of {} failed, decoding in software: {}",
            av1.gpu.label(),
            clip.name,
            out.stderr.lines().take(3).collect::<Vec<_>>().join(" | ")
        ));
        out = transcode(clip, target, av1, false, cancel, &mut on_secs)?;
    }
    if clip.repair.is_some() {
        let repaired = out.success
            && check_part(target, clip).is_ok()
            && decodes_cleanly(target, clip.duration(), cancel, |_| {})?;
        if repaired {
            return Ok((check_part(target, clip)?, false));
        }
        log(format!(
            "repair of {} failed, black filler instead: {}",
            clip.name,
            out.stderr.lines().take(3).collect::<Vec<_>>().join(" | ")
        ));
        if !black_supported(clip) {
            bail!("cannot repair {} nor replace it by filler", clip.name);
        }
        if out.success {
            on_secs(-clip.duration());
        }
        return black(&mut on_secs);
    }
    if !out.success {
        bail!(
            "{} cannot encode {}: {}",
            av1.gpu.label(),
            clip.name,
            out.stderr.trim()
        );
    }
    Ok((check_part(target, clip)?, false))
}

/// Repair a damaged clip as a stream copy: its damaged packets left out.
/// The result has to decode cleanly.
fn repair_copy(clip: &Clip, target: &Path, cancel: &AtomicBool) -> Result<Probe> {
    let d = clip.repair.as_ref().context("nothing to repair")?;
    let mut args: Vec<OsString> = vec!["-y".into()];
    args.extend(repair::input_args(d, target)?);
    args.extend(["-i".into(), clip.path.clone().into()]);
    args.extend(["-map", "0", "-c", "copy", "-map_metadata", "0"].map(OsString::from));
    args.push(target.into());
    let out = run_ffmpeg(&args, cancel, |_| {})?;
    if !out.success {
        bail!("cannot repair {}: {}", clip.name, out.stderr.trim());
    }
    let got = probe(target).with_context(|| format!("repair of {} is unreadable", clip.name))?;
    if !decodes_cleanly(target, got.duration, cancel, |_| {})? {
        bail!("repair of {} still has decode errors", clip.name);
    }
    Ok(got)
}

/// Serialises the choice of output names between concurrent imports.
static NAME_LOCK: Mutex<()> = Mutex::new(());
static SCRATCH_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Pick a free output name and claim it with an empty placeholder file.
fn reserve_output(dir: &Path, name: &str) -> Result<PathBuf> {
    let _guard = NAME_LOCK.lock().unwrap();
    let path = unique_path(dir, name);
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    Ok(path)
}

fn link_or_copy(src: &Path, dir: &Path, name: &str) -> Result<PathBuf> {
    let _guard = NAME_LOCK.lock().unwrap();
    let target = unique_path(dir, name);
    if fs::hard_link(src, &target).is_err() {
        fs::copy(src, &target)
            .with_context(|| format!("cannot copy {} to {}", src.display(), target.display()))?;
    }
    Ok(target)
}

fn set_mtime_like(target: &Path, source: &Path) {
    if let Ok(t) = fs::metadata(source).and_then(|m| m.modified()) {
        if let Ok(f) = fs::OpenOptions::new().write(true).open(target) {
            let _ = f.set_modified(t);
        }
    }
}

/// Removes a scratch directory and partial output however we leave.
struct Cleanup(Vec<PathBuf>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for p in &self.0 {
            if p.is_dir() {
                let _ = fs::remove_dir_all(p);
            } else {
                let _ = fs::remove_file(p);
            }
        }
    }
}

/// One input of a concatenation: a file standing for `clip` in the
/// recording (the clip itself, its re-encode or black filler).
struct Piece<'a> {
    path: PathBuf,
    clip: &'a Clip,
    /// Video frames of `path`, if known.
    frames: Option<u64>,
}

/// A fresh scratch directory in `out_dir`.
fn scratch_dir(out_dir: &Path) -> Result<PathBuf> {
    let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let scratch = out_dir.join(format!(".stitch-{}-{seq}", std::process::id()));
    fs::create_dir_all(&scratch)?;
    Ok(scratch)
}

/// Join `pieces` with a stream copy into `target`. The result has to last as
/// long as the clips and, unless `verify` asks for a full decode instead,
/// hold exactly their frames.
fn concat(
    pieces: &[Piece],
    target: &Path,
    out_dir: &Path,
    verify: bool,
    cancel: &AtomicBool,
    progress: &dyn Progress,
) -> Result<()> {
    let scratch = scratch_dir(out_dir)?;
    let tmp = out_dir.join(format!(
        ".{}.partial.mp4",
        target.file_stem().unwrap_or_default().to_string_lossy()
    ));
    let _cleanup = Cleanup(vec![scratch.clone(), tmp.clone()]);

    let mut list = String::new();
    for piece in pieces {
        let escaped = piece.path.to_string_lossy().replace('\'', r"'\''");
        list += &format!("file '{escaped}'\n");
    }
    let list_file = scratch.join("list.txt");
    fs::write(&list_file, list)?;

    let first = &pieces[0].clip.name;
    let expected: f64 = pieces.iter().map(|p| p.clip.duration()).sum();
    let bytes: f64 = pieces.iter().map(|p| p.clip.size as f64).sum();
    progress.detail(format!("Joining {} files", pieces.len()));
    let args: Vec<OsString> = vec![
        "-y".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list_file.into(),
        "-map".into(),
        "0".into(),
        "-c".into(),
        "copy".into(),
        "-map_metadata".into(),
        "0".into(),
        tmp.clone().into(),
    ];
    let mut reported = 0.0;
    let out = run_ffmpeg(&args, cancel, |t| {
        let now = (t / expected.max(0.001)).clamp(0.0, 1.0) * bytes;
        progress.advance(StageKind::Join, now - reported);
        reported = now;
    })?;
    progress.advance(StageKind::Join, bytes - reported);
    if !out.success {
        bail!("ffmpeg could not join {first}: {}", out.stderr.trim());
    }

    // The stream copy must have kept every second and every frame.
    let result = probe(&tmp).context("joined file is unreadable")?;
    let tolerance = 1.0 + 0.02 * pieces.len() as f64;
    if (result.duration - expected).abs() > tolerance {
        bail!(
            "joined file lasts {:.2}s, expected {:.2}s",
            result.duration,
            expected
        );
    }
    let frames: Option<u64> = pieces.iter().map(|p| p.frames).sum();
    if verify {
        // Pieces bringing their own parameter sets (filler, or encodes from
        // different GPUs): decode the whole result once to be sure every
        // splice is clean.
        progress.detail("Verifying joined recording".into());
        let good: f64 = pieces
            .iter()
            .filter(|p| !p.clip.filler())
            .map(|p| p.clip.size as f64)
            .sum();
        let mut reported = 0.0;
        let ok = decodes_cleanly(&tmp, result.duration, cancel, |f| {
            progress.advance(StageKind::Verify, f * good - reported);
            reported = f * good;
        })?;
        progress.advance(StageKind::Verify, good - reported);
        if !ok {
            bail!("joined recording {first} has decode errors");
        }
    } else if let (Some(want), Some(got)) = (frames, result.frames) {
        if want != got {
            bail!("joined file has {got} frames, expected {want}");
        }
    }
    fs::rename(&tmp, target)?;
    Ok(())
}

/// Join one recording of camera segments as a stream copy: damaged ones
/// repaired (their damaged packets left out), or replaced by H.264 black
/// filler when they cannot be. Returns the names of the clips that got
/// filler.
fn join(
    clips: &[&Clip],
    target: &Path,
    out_dir: &Path,
    cancel: &AtomicBool,
    progress: &dyn Progress,
) -> Result<Vec<String>> {
    let scratch = scratch_dir(out_dir)?;
    let _cleanup = Cleanup(vec![scratch.clone()]);
    let mut pieces = Vec::new();
    let mut filled = Vec::new();
    for (i, &clip) in clips.iter().enumerate() {
        let mut repaired = None;
        if clip.repair.is_some() {
            progress.detail(format!("Repairing damaged {}", clip.name));
            let path = scratch.join(format!("repaired{i}.mp4"));
            match repair_copy(clip, &path, cancel) {
                Ok(p) => repaired = Some((path, p.frames)),
                Err(e) if e.is::<Cancelled>() => return Err(e),
                Err(e) if black_supported(clip) => log(format!("{e:#}; black filler instead")),
                Err(e) => return Err(e),
            }
        }
        let piece = if let Some((path, frames)) = repaired {
            Piece { path, clip, frames }
        } else if clip.bad {
            filled.push(clip.name.clone());
            progress.stage(Some(StageKind::Black));
            progress.detail(format!("Black filler for damaged {}", clip.name));
            let black = scratch.join(format!("black{i}.mp4"));
            make_black(clip, &black, &scratch, None, cancel, |s| {
                progress.advance(StageKind::Black, s)
            })?;
            Piece {
                path: black,
                clip,
                frames: None,
            }
        } else {
            Piece {
                path: clip.path.clone(),
                clip,
                frames: clip.probe.as_ref().and_then(|p| p.frames),
            }
        };
        pieces.push(piece);
    }
    let damaged = clips.iter().any(|c| c.bad);
    progress.stage(Some(StageKind::Join));
    if damaged {
        // The verify stage follows the join directly.
        let r = concat(&pieces, target, out_dir, true, cancel, &StageAs(progress));
        progress.stage(Some(StageKind::Join));
        return r.map(|()| filled);
    }
    concat(&pieces, target, out_dir, false, cancel, progress).map(|()| filled)
}

/// Progress that makes Verify the running stage once verification starts.
struct StageAs<'a>(&'a dyn Progress);

impl Progress for StageAs<'_> {
    fn stage(&self, kind: Option<StageKind>) {
        self.0.stage(kind)
    }
    fn set_total(&self, kind: StageKind, total: f64) {
        self.0.set_total(kind, total)
    }
    fn advance(&self, kind: StageKind, amount: f64) {
        if kind == StageKind::Verify {
            self.0.stage(Some(StageKind::Verify));
        }
        self.0.advance(kind, amount)
    }
    fn detail(&self, text: String) {
        self.0.detail(text)
    }
}

/// Probe each clip, and decode each once to find the damaged ones.
fn check_clips(clips: &mut [Clip], cancel: &AtomicBool, progress: &dyn Progress) -> Result<()> {
    progress.detail("Reading video headers".into());
    for clip in clips.iter_mut() {
        if cancel.load(Ordering::Relaxed) {
            return Err(Cancelled.into());
        }
        clip.probe = probe(&clip.path);
    }

    // Decode everything once, a few files at a time.
    progress.stage(Some(StageKind::Check));
    progress.detail(format!("Checking videos 0/{}", clips.len()));
    progress.set_total(StageKind::Check, clips.iter().map(|c| c.size as f64).sum());
    let next = AtomicUsize::new(0);
    let checked = AtomicUsize::new(0);
    let results: Mutex<Vec<(usize, Result<bool>)>> = Mutex::new(Vec::new());
    let shared: &[Clip] = clips;
    std::thread::scope(|s| {
        for _ in 0..CHECK_WORKERS.min(shared.len()) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(clip) = shared.get(i) else { break };
                let size = clip.size as f64;
                let result = match &clip.probe {
                    None => Ok(false),
                    Some(p) => {
                        let mut reported = 0.0;
                        let r = decodes_cleanly(&clip.path, p.duration, cancel, |f| {
                            progress.advance(StageKind::Check, f * size - reported);
                            reported = f * size;
                        });
                        progress.advance(StageKind::Check, -reported);
                        r
                    }
                };
                progress.advance(StageKind::Check, size);
                let n = checked.fetch_add(1, Ordering::Relaxed) + 1;
                progress.detail(format!("Checking videos {n}/{}", shared.len()));
                let failed = result.is_err();
                results.lock().unwrap().push((i, result));
                if failed {
                    break;
                }
            });
        }
    });
    for (i, result) in results.into_inner().unwrap() {
        clips[i].bad = !result?;
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(Cancelled.into());
    }

    // Find what to cut out of every damaged clip to repair it.
    let damaged: f64 = clips.iter().filter(|c| c.bad).map(|c| c.size as f64).sum();
    progress.set_total(
        StageKind::Check,
        clips.iter().map(|c| c.size as f64).sum::<f64>() + damaged,
    );
    for clip in clips.iter_mut().filter(|c| c.bad) {
        let Some(p) = &clip.probe else {
            progress.advance(StageKind::Check, clip.size as f64);
            continue;
        };
        progress.detail(format!("Analysing damaged {}", clip.name));
        clip.repair = match repair::analyse(&clip.path, p, cancel) {
            Ok(d) => d,
            Err(e) if e.is::<Cancelled>() => return Err(e),
            Err(e) => {
                log(format!("cannot analyse {}: {e:#}", clip.name));
                None
            }
        };
        match &clip.repair {
            Some(d) => log(format!("{}: {}", clip.name, d.describe())),
            None => log(format!(
                "{}: no intact frame, cannot be repaired",
                clip.name
            )),
        }
        progress.advance(StageKind::Check, clip.size as f64);
    }
    Ok(())
}

/// Stitch the given segment files (already copied off the card into
/// `originals`) into recordings in `out_dir`, as stream copies. The per-card
/// ledgers in `originals` are updated as recordings are completed.
pub fn stitch(
    files: &[PathBuf],
    originals: &Path,
    out_dir: &Path,
    cancel: &AtomicBool,
    progress: &dyn Progress,
) -> Result<Report> {
    stitch_with(files, originals, out_dir, &[], cancel, progress)
}

/// Like [`stitch`], re-encoding the recordings to AV1 on `gpus` (stream
/// copies when `gpus` is empty).
pub fn stitch_with(
    files: &[PathBuf],
    originals: &Path,
    out_dir: &Path,
    gpus: &[Gpu],
    cancel: &AtomicBool,
    progress: &dyn Progress,
) -> Result<Report> {
    let mut report = Report::default();
    let mut clips: Vec<Clip> = files.iter().cloned().map(Clip::new).collect();
    check_clips(&mut clips, cancel, progress)?;

    // Files that can neither be repaired nor replaced by filler are left
    // out of every recording; the counter gap they leave splits the
    // recording there.
    let ledgers = Ledgers {
        processed: originals.join(PROCESSED_LEDGER),
        damaged: originals.join(DAMAGED_LEDGER),
    };
    let mut usable = Vec::new();
    for clip in clips {
        if clip.probe.is_none() || (clip.filler() && !black_supported(&clip)) {
            log(format!("unusable video {}", clip.path.display()));
            fs::create_dir_all(out_dir)?;
            report
                .as_is
                .push(link_or_copy(&clip.path, out_dir, &clip.name)?);
            util::append_line(&ledgers.processed, &clip.name)?;
            util::append_line(&ledgers.damaged, &clip.name)?;
            report.unreadable.push(clip.name);
        } else {
            usable.push(clip);
        }
    }
    let mut clips = usable;
    let groups = group(&clips);
    borrow_params(&mut clips, &groups);
    let clips = clips;
    fs::create_dir_all(out_dir)?;

    // A damaged file beyond repair that is a recording on its own is not
    // replaced by black: the recording is the file itself, unchanged.
    let mut outputs: Vec<(usize, PathBuf)> = Vec::new();
    for (n, g) in groups.iter().enumerate() {
        if let [i] = g[..] {
            if clips[i].filler() {
                let clip = &clips[i];
                let target = link_or_copy(&clip.path, out_dir, &output_name(&[clip]))?;
                set_mtime_like(&target, &clip.path);
                log(format!(
                    "wrote damaged {} unchanged as {}",
                    clip.name,
                    target.display()
                ));
                util::append_line(&ledgers.processed, &clip.name)?;
                util::append_line(&ledgers.damaged, &clip.name)?;
                report.damaged.push(clip.name.clone());
                outputs.push((n, target));
            }
        }
    }
    let lone_bad = |g: &Vec<usize>| g.len() == 1 && clips[g[0]].filler();
    let groups: Vec<(usize, &Vec<usize>)> = groups
        .iter()
        .enumerate()
        .filter(|(_, g)| !lone_bad(g))
        .collect();

    if gpus.is_empty() {
        stream_copy(
            &clips,
            &groups,
            out_dir,
            &ledgers,
            &mut report,
            &mut outputs,
            cancel,
            progress,
        )?;
    } else {
        reencode(
            &clips,
            &groups,
            out_dir,
            gpus,
            &ledgers,
            &mut report,
            &mut outputs,
            cancel,
            progress,
        )?;
    }
    outputs.sort_by_key(|(n, _)| *n);
    report.outputs = outputs.into_iter().map(|(_, p)| p).collect();
    progress.stage(None);
    Ok(report)
}

struct Ledgers {
    processed: PathBuf,
    damaged: PathBuf,
}

/// Book a finished recording: ledgers, damaged files next to it, mtime.
fn finish_recording(
    members: &[&Clip],
    target: &Path,
    out_dir: &Path,
    ledgers: &Ledgers,
    report: &mut Report,
    filled: &[String],
) -> Result<()> {
    set_mtime_like(target, &members[members.len() - 1].path);
    log(format!(
        "wrote {} from {} file(s)",
        target.display(),
        members.len()
    ));
    for clip in members {
        util::append_line(&ledgers.processed, &clip.name)?;
        if clip.bad {
            // The recording has it repaired, or black in its place; the
            // damaged file itself goes next to it unchanged.
            report
                .as_is
                .push(link_or_copy(&clip.path, out_dir, &clip.name)?);
            util::append_line(&ledgers.damaged, &clip.name)?;
            report.damaged.push(clip.name.clone());
            if !filled.contains(&clip.name) {
                report.repaired.push(clip.name.clone());
            }
        }
    }
    Ok(())
}

/// The recordings as stream copies of the camera's packets.
#[allow(clippy::too_many_arguments)]
fn stream_copy(
    clips: &[Clip],
    groups: &[(usize, &Vec<usize>)],
    out_dir: &Path,
    ledgers: &Ledgers,
    report: &mut Report,
    outputs: &mut Vec<(usize, PathBuf)>,
    cancel: &AtomicBool,
    progress: &dyn Progress,
) -> Result<()> {
    // Joined: several clips, or one that needs repairing.
    let needs_join = |g: &Vec<usize>| g.len() > 1 || clips[g[0]].bad;
    let joined = || {
        groups
            .iter()
            .filter(|(_, g)| needs_join(g))
            .flat_map(|(_, g)| g.iter())
    };
    progress.set_total(
        StageKind::Join,
        joined().map(|&i| clips[i].size as f64).sum(),
    );
    progress.set_total(
        StageKind::Black,
        joined()
            .filter(|&&i| clips[i].filler())
            .map(|&i| clips[i].duration())
            .sum(),
    );
    progress.set_total(StageKind::Verify, verify_total(clips, groups));

    for (k, &(n, g)) in groups.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(Cancelled.into());
        }
        let members: Vec<&Clip> = g.iter().map(|&i| &clips[i]).collect();
        let name = output_name(&members);
        progress.detail(format!("Recording {}/{}: {name}", k + 1, groups.len()));
        let mut filled = Vec::new();
        let target = if needs_join(g) {
            let target = reserve_output(out_dir, &name)?;
            match join(&members, &target, out_dir, cancel, progress) {
                Ok(f) => filled = f,
                Err(e) => {
                    let _ = fs::remove_file(&target);
                    return Err(e);
                }
            }
            target
        } else {
            // Recordings of one file are hard links: no extra space.
            link_or_copy(&members[0].path, out_dir, &name)?
        };
        finish_recording(&members, &target, out_dir, ledgers, report, &filled)?;
        outputs.push((n, target));
    }
    Ok(())
}

/// Bytes decoded once more to verify recordings with a damaged clip in
/// them (repaired, or replaced by filler).
fn verify_total(clips: &[Clip], groups: &[(usize, &Vec<usize>)]) -> f64 {
    groups
        .iter()
        .filter(|(_, g)| g.iter().any(|&i| clips[i].bad))
        .flat_map(|(_, g)| g.iter())
        .filter(|&&i| !clips[i].filler())
        .map(|&i| clips[i].size as f64)
        .sum()
}

/// Pixels per second of a clip's video, relative to 4K60.
fn work_per_second(clip: &Clip) -> f64 {
    let Some(p) = &clip.probe else { return 1.0 };
    let v = &p.video;
    let pixels = v["width"].as_f64().unwrap_or(3840.0) * v["height"].as_f64().unwrap_or(2160.0);
    (pixels * fps_of(v) / (3840.0 * 2160.0 * 60.0)).clamp(0.01, 16.0)
}

/// Hands encode units to GPU slots; see [`crate::schedule`].
struct Scheduler {
    board: Mutex<Board>,
    wake: std::sync::Condvar,
}

impl Scheduler {
    /// Block until `slot` has a unit, or return `None` when it is done.
    fn next(&self, slot: usize, halt: &AtomicBool) -> Option<usize> {
        let mut b = self.board.lock().unwrap();
        loop {
            if halt.load(Ordering::Relaxed) {
                return None;
            }
            match b.pick(slot) {
                Pick::Unit(u) => {
                    b.start(slot, u);
                    return Some(u);
                }
                // A unit still running elsewhere may come back if its GPU
                // fails, so a healthy slot stays around until all is done.
                Pick::Stop
                    if b.gpus[b.slot_gpu[slot]].failed || b.running.iter().all(Option::is_none) =>
                {
                    return None
                }
                _ => {}
            }
            b = self
                .wake
                .wait_timeout(b, std::time::Duration::from_millis(250))
                .unwrap()
                .0;
        }
    }

    fn update(&self, slot: usize, done: f64, elapsed: std::time::Duration) {
        let mut b = self.board.lock().unwrap();
        if let Some(r) = b.running[slot].as_mut() {
            r.done = done;
            r.elapsed = elapsed;
        }
    }

    fn finish(&self, slot: usize, ok: bool) {
        self.board.lock().unwrap().finish(slot, ok);
        self.wake.notify_all();
    }
}

/// A finished encode unit: the clip it stands for, its part file, the
/// part's probe and whether the part is black filler.
type Done = (usize, Result<(PathBuf, Probe, bool)>);

/// The recordings re-encoded to AV1 on the GPUs. Every clip of every
/// recording (or the black filler for a damaged one) is one unit of work;
/// units are spread over the GPUs by measured speed and the parts of a
/// recording are joined as a stream copy as soon as its last part is done.
#[allow(clippy::too_many_arguments)]
fn reencode(
    clips: &[Clip],
    groups: &[(usize, &Vec<usize>)],
    out_dir: &Path,
    gpus: &[Gpu],
    ledgers: &Ledgers,
    report: &mut Report,
    outputs: &mut Vec<(usize, PathBuf)>,
    cancel: &AtomicBool,
    progress: &dyn Progress,
) -> Result<()> {
    if groups.is_empty() {
        return Ok(());
    }
    let quality = gpu::quality();
    // Units are the clips in the recordings, numbered as in `clips`.
    let units: Vec<usize> = groups.iter().flat_map(|(_, g)| g.iter().copied()).collect();
    let secs: Vec<f64> = units
        .iter()
        .map(|&i| clips[i].duration().max(0.01))
        .collect();
    // The scheduler measures work in seconds of 4K60 video, so a GPU's
    // speed does not depend on the resolution of what it happened to get.
    let weight: Vec<f64> = units.iter().map(|&i| work_per_second(&clips[i])).collect();
    let sizes: Vec<f64> = secs.iter().zip(&weight).map(|(s, w)| s * w).collect();
    // Repairs (frames repeated over gaps) and filler (one frame repeated)
    // encode much faster than footage: they do not teach the GPU's speed.
    let learn: Vec<bool> = units.iter().map(|&i| !clips[i].bad).collect();
    let group_of_clip: HashMap<usize, usize> = groups
        .iter()
        .enumerate()
        .flat_map(|(k, (_, g))| g.iter().map(move |&i| (i, k)))
        .collect();

    let default = StageKind::Transcode.default_rate() / gpu::STREAMS_PER_GPU as f64;
    let priors = gpu::remembered_speeds(gpus, default);
    let sched = Scheduler {
        board: Mutex::new(
            Board::new(sizes.clone(), &priors, gpu::STREAMS_PER_GPU).learning_from(learn),
        ),
        wake: std::sync::Condvar::new(),
    };
    let joined = || {
        groups
            .iter()
            .filter(|(_, g)| g.len() > 1)
            .flat_map(|(_, g)| g.iter())
    };
    progress.set_total(StageKind::Transcode, secs.iter().sum());
    progress.set_total(StageKind::Black, 0.0);
    progress.set_total(
        StageKind::Join,
        joined().map(|&i| clips[i].size as f64).sum(),
    );
    progress.set_total(StageKind::Verify, verify_total(clips, groups));
    progress.stage(Some(StageKind::Transcode));
    let names: Vec<String> = gpus.iter().map(|g| g.label()).collect();
    log(format!(
        "encoding {} clips ({}) to AV1 on {}",
        units.len(),
        util::duration(secs.iter().sum()),
        names.join(", ")
    ));

    let scratch = scratch_dir(out_dir)?;
    let _cleanup = Cleanup(vec![scratch.clone()]);
    let halt = AtomicBool::new(false);
    let (tx, rx) = std::sync::mpsc::channel::<Done>();

    std::thread::scope(|s| -> Result<()> {
        for slot in 0..gpus.len() * gpu::STREAMS_PER_GPU {
            let tx = tx.clone();
            let (sched, halt, scratch, units, weight) = (&sched, &halt, &scratch, &units, &weight);
            let gpu = &gpus[slot / gpu::STREAMS_PER_GPU];
            s.spawn(move || {
                while let Some(u) = sched.next(slot, halt) {
                    let clip = &clips[units[u]];
                    let part = scratch.join(format!("part{u}.mp4"));
                    let started = std::time::Instant::now();
                    let mut done = 0.0;
                    let result = encode_unit(
                        clip,
                        &part,
                        &scratch.join(format!("u{u}")),
                        Av1 { gpu, quality },
                        halt,
                        |secs| {
                            done += secs * weight[u];
                            progress.advance(StageKind::Transcode, secs);
                            sched.update(slot, done, started.elapsed());
                        },
                    );
                    let ok = result.is_ok();
                    if let Err(e) = &result {
                        if !e.is::<Cancelled>() {
                            log(format!("{}: {e:#}; not using it any more", gpu.label()));
                        }
                    }
                    sched.update(slot, done, started.elapsed());
                    sched.finish(slot, ok);
                    if ok {
                        log(format!(
                            "{}: encoded {} in {:.1}s ({:.2}x realtime)",
                            gpu.label(),
                            clip.name,
                            started.elapsed().as_secs_f64(),
                            clip.duration() / started.elapsed().as_secs_f64().max(1e-3)
                        ));
                        let _ = tx.send((units[u], result.map(|(p, filled)| (part, p, filled))));
                    } else if halt.load(Ordering::Relaxed) {
                        break;
                    }
                }
            });
        }
        drop(tx);

        let result = collect(
            clips,
            groups,
            &group_of_clip,
            &rx,
            &sched,
            gpus,
            out_dir,
            ledgers,
            report,
            outputs,
            &halt,
            cancel,
            progress,
        );
        halt.store(true, Ordering::Relaxed);
        sched.wake.notify_all();
        result
    })?;
    let board = sched.board.lock().unwrap();
    gpu::remember_speeds(gpus, &board.measured());
    let ranking: Vec<String> = board
        .ranking()
        .iter()
        .map(|&(g, r)| {
            format!(
                "{} {:.2}x",
                gpus[g].label(),
                r * gpu::STREAMS_PER_GPU as f64
            )
        })
        .collect();
    log(format!("GPU ranking: {}", ranking.join(", ")));
    Ok(())
}

/// The main thread's half of [`reencode`]: receive finished parts, show the
/// GPU ranking, and finish every recording as soon as all its parts are in.
#[allow(clippy::too_many_arguments)]
fn collect(
    clips: &[Clip],
    groups: &[(usize, &Vec<usize>)],
    group_of_clip: &HashMap<usize, usize>,
    rx: &std::sync::mpsc::Receiver<Done>,
    sched: &Scheduler,
    gpus: &[Gpu],
    out_dir: &Path,
    ledgers: &Ledgers,
    report: &mut Report,
    outputs: &mut Vec<(usize, PathBuf)>,
    halt: &AtomicBool,
    cancel: &AtomicBool,
    progress: &dyn Progress,
) -> Result<()> {
    use std::sync::mpsc::RecvTimeoutError;
    let mut parts: HashMap<usize, (PathBuf, Probe, bool)> = HashMap::new();
    let mut missing: Vec<usize> = groups.iter().map(|(_, g)| g.len()).collect();
    let mut finished = 0;
    let total_units: usize = missing.iter().sum();
    let mut encoded = 0;
    let show = |encoded: usize| {
        let b = sched.board.lock().unwrap();
        let rank: Vec<String> = b
            .ranking()
            .iter()
            .map(|&(g, r)| {
                format!(
                    "{} {:.1}×",
                    gpus[g].label(),
                    r * gpu::STREAMS_PER_GPU as f64
                )
            })
            .collect();
        progress.detail(format!(
            "AV1 on {} GPU{}: {encoded}/{total_units} clips   {}",
            rank.len(),
            if rank.len() == 1 { "" } else { "s" },
            rank.join("  ")
        ));
    };
    while finished < groups.len() {
        if cancel.load(Ordering::Relaxed) {
            halt.store(true, Ordering::Relaxed);
            return Err(Cancelled.into());
        }
        let (clip, result) = match rx.recv_timeout(std::time::Duration::from_millis(500)) {
            Ok(done) => done,
            Err(RecvTimeoutError::Timeout) => {
                show(encoded);
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => {
                bail!("no GPU could encode the videos (see the log)");
            }
        };
        let part = result?;
        encoded += 1;
        parts.insert(clip, part);
        let k = group_of_clip[&clip];
        missing[k] -= 1;
        show(encoded);
        if encoded == total_units {
            // Only joining (and verifying) is left.
            progress.stage(Some(StageKind::Join));
        }
        if missing[k] > 0 {
            continue;
        }
        // Every part of recording k is in: finish it.
        let (n, g) = groups[k];
        let members: Vec<&Clip> = g.iter().map(|&i| &clips[i]).collect();
        let name = output_name(&members);
        let target = reserve_output(out_dir, &name)?;
        let r = if let [i] = g[..] {
            fs::rename(&parts[&i].0, &target).map_err(anyhow::Error::from)
        } else {
            let pieces: Vec<Piece> = g
                .iter()
                .map(|&i| Piece {
                    path: parts[&i].0.clone(),
                    clip: &clips[i],
                    frames: parts[&i].1.frames,
                })
                .collect();
            let headers: Vec<Option<String>> = g.iter().map(|&i| extradata(&parts[&i].0)).collect();
            let verify = members.iter().any(|c| c.bad) || headers.windows(2).any(|w| w[0] != w[1]);
            concat(&pieces, &target, out_dir, verify, cancel, progress)
        };
        if let Err(e) = r {
            let _ = fs::remove_file(&target);
            return Err(e);
        }
        let filled: Vec<String> = g
            .iter()
            .filter(|&i| parts[i].2)
            .map(|&i| clips[i].name.clone())
            .collect();
        for &i in g {
            if let Some((p, _, _)) = parts.remove(&i) {
                let _ = fs::remove_file(p);
            }
        }
        finish_recording(&members, &target, out_dir, ledgers, report, &filled)?;
        outputs.push((n, target));
        finished += 1;
    }
    Ok(())
}

/// The codec configuration record of a file's video stream, as ffprobe
/// prints it; parts with different records are verified by a full decode
/// after joining.
fn extradata(path: &Path) -> Option<String> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .args(["stream=extradata", "-show_data", "-of", "default=nw=1"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_camera_names() {
        let c = parse_name("20281013021439_000003A.MP4").unwrap();
        assert_eq!(c.counter, 3);
        assert_eq!(c.channel, "A");
        assert_eq!(c.stamp, "20281013021439");
        let d = parse_name("20281013021539_000004a.mp4").unwrap();
        assert_eq!(d.start - c.start, 60);
        assert_eq!(d.channel, "A");
        assert!(parse_name("20281013021539_000004.mp4").is_some());
        assert!(parse_name("IMG_0001.MP4").is_none());
        assert!(parse_name("20281013021539_00004A.MP4").is_none());
        assert!(parse_name("20281313021539_000004A.MP4").is_none());
        assert!(parse_name("20281013021539_000004AB.MP4").is_none());
    }

    #[test]
    fn segment_lengths() {
        assert_eq!(segment_length(60.03), Some(60.0));
        assert_eq!(segment_length(1199.0), Some(1200.0));
        assert_eq!(segment_length(45.7), None);
        assert_eq!(segment_length(600.0), Some(600.0));
    }

    fn clip(name: &str, duration: f64) -> Clip {
        Clip {
            path: PathBuf::from(name),
            name: name.into(),
            size: 1,
            cam: parse_name(name),
            probe: Some(Probe {
                duration,
                signature: "h264".into(),
                video: Value::Null,
                audio: None,
                frames: None,
            }),
            bad: false,
            repair: None,
        }
    }

    fn names(clips: &[Clip], groups: &[Vec<usize>]) -> Vec<Vec<String>> {
        groups
            .iter()
            .map(|g| {
                g.iter()
                    .map(|&i| clips[i].name[15..21].to_owned())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn groups_like_the_prototype() {
        // From the real card: 3..8 is one recording (8 is the short tail),
        // 9 starts 22 s after 8 ends, 10-11 is a recording, 12 is alone.
        let clips = vec![
            clip("20281013021439_000003A.MP4", 60.0),
            clip("20281013021539_000004A.MP4", 60.0),
            clip("20281013021639_000005A.MP4", 60.03),
            clip("20281013021739_000006A.MP4", 60.0),
            clip("20281013021839_000007A.MP4", 60.03),
            clip("20281013021939_000008A.MP4", 25.7),
            clip("20281013022027_000009A.MP4", 2.33),
            clip("20281013022047_000010A.MP4", 60.0),
            clip("20281013022147_000011A.MP4", 45.7),
            clip("20281013022252_000012A.MP4", 25.68),
        ];
        let g = group(&clips);
        assert_eq!(
            names(&clips, &g),
            vec![
                vec!["000003", "000004", "000005", "000006", "000007", "000008"],
                vec!["000009"],
                vec!["000010", "000011"],
                vec!["000012"],
            ]
        );
    }

    #[test]
    fn handles_long_segments_and_one_second_jitter() {
        let clips = vec![
            clip("20260101100000_000001A.MP4", 1200.0),
            clip("20260101102001_000002A.MP4", 1200.0), // +1 s jitter
            clip("20260101104001_000003A.MP4", 300.0),
        ];
        assert_eq!(group(&clips).len(), 1);
    }

    #[test]
    fn does_not_join_across_counter_gaps_or_clock_resets() {
        let clips = vec![
            clip("20260101100000_000001A.MP4", 60.0),
            clip("20260101100100_000003A.MP4", 60.0), // 2 missing
            // Clock reset: same start time as file 1, next counter.
            clip("20260101100000_000004A.MP4", 60.0),
        ];
        assert_eq!(group(&clips).len(), 3);
    }

    #[test]
    fn does_not_mix_segment_lengths_or_formats() {
        let mut clips = vec![
            clip("20260101100000_000001A.MP4", 60.0),
            clip("20260101100100_000002A.MP4", 120.0),
            clip("20260101100300_000003A.MP4", 60.0),
        ];
        assert_eq!(group(&clips).len(), 2, "1-2 join, 3 starts a new one");
        clips[1].probe.as_mut().unwrap().signature = "hevc".into();
        assert_eq!(group(&clips).len(), 3);
    }

    #[test]
    fn unknown_stream_fields_match_anything() {
        let good = r#""video","h264","High",640,360,"yuvj420p";"audio","aac","LC""#;
        let dead = r#""video","h264","unknown",640,360,"unknown";"audio","aac","LC""#;
        let other = r#""video","h264","High",1920,1080,"yuvj420p";"audio","aac","LC""#;
        assert!(signatures_match(good, dead));
        assert!(!signatures_match(dead, other));
        assert!(!signatures_match(
            good,
            r#""video","h264","High",640,360,"yuvj420p""#
        ));
    }

    #[test]
    fn names_outputs() {
        let a = clip("20281013021439_000003A.MP4", 60.0);
        let b = clip("20281013021539_000004A.MP4", 60.0);
        assert_eq!(output_name(&[&a]), "2028-10-13_02-14-39_000003A.mp4");
        assert_eq!(
            output_name(&[&a, &b]),
            "2028-10-13_02-14-39_000003A-000004A.mp4"
        );
        let other = clip("holiday.MP4", 10.0);
        assert_eq!(output_name(&[&other]), "holiday.MP4");
    }
}
