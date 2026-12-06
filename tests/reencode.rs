//! End-to-end test of the AV1 re-encode on the machine's Intel GPUs.
//! Skips itself without ffmpeg or without an AV1-capable Intel GPU.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;

use microscope_importer::estimate::StageKind;
use microscope_importer::gpu;
use microscope_importer::stitch::{self, Progress};

/// A camera-like segment: H.264 full range + AAC mono, `secs` long.
fn segment(dir: &Path, name: &str, secs: u32) -> PathBuf {
    let path = dir.join(name);
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!("testsrc2=s=640x360:r=30:d={secs}"))
        .args(["-f", "lavfi", "-i"])
        .arg(format!("sine=f=440:r=16000:d={secs}"))
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-profile:v",
            "high",
            "-pix_fmt",
            "yuvj420p",
            "-color_range",
            "pc",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-g",
            "30",
            "-bf",
            "0",
            "-c:a",
            "aac",
            "-ac",
            "1",
            "-shortest",
        ])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    path
}

/// Byte range of the payload of the top-level `mdat` box.
fn mdat(data: &[u8]) -> std::ops::Range<usize> {
    let mut at = 0;
    while at + 8 <= data.len() {
        let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        if &data[at + 4..at + 8] == b"mdat" {
            return at + 8..at + size;
        }
        at += size;
    }
    panic!("no mdat");
}

/// The usual card damage: two 4 KiB blocks in the middle of the media data
/// that were never written (zeros). Repairable.
fn hole(path: &Path) {
    let mut data = fs::read(path).unwrap();
    let m = mdat(&data);
    let at = (m.start + m.len() / 2) & !4095;
    data[at..at + 8192].fill(0);
    fs::write(path, data).unwrap();
}

/// No intact frame left: all media data zeroed. Beyond repair.
fn destroy(path: &Path) {
    let mut data = fs::read(path).unwrap();
    let m = mdat(&data);
    data[m].fill(0);
    fs::write(path, data).unwrap();
}

#[derive(Default)]
struct Recorder {
    advanced: Mutex<Vec<(StageKind, f64)>>,
}

impl Progress for Recorder {
    fn stage(&self, _: Option<StageKind>) {}
    fn set_total(&self, _: StageKind, _: f64) {}
    fn advance(&self, kind: StageKind, amount: f64) {
        self.advanced.lock().unwrap().push((kind, amount));
    }
    fn detail(&self, _: String) {}
}

fn ffprobe(path: &Path, entries: &str) -> String {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            entries,
        ])
        .args(["-of", "default=nw=1:nk=1"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn decode_errors(path: &Path) -> String {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0", "-f", "null", "-"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn reencodes_to_av1_on_every_capable_gpu() {
    let have_ffmpeg = Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !have_ffmpeg || gpu::capable().is_empty() {
        eprintln!("no ffmpeg or no AV1-capable Intel GPU - skipping");
        return;
    }
    let gpus = gpu::capable().to_vec();
    let tmp = tempfile::tempdir().unwrap();
    // Remembered GPU speeds go here, not into the user's state.
    std::env::set_var("XDG_STATE_HOME", tmp.path().join("state"));
    let originals = tmp.path().join("orig");
    let out = tmp.path().join("videos");
    fs::create_dir_all(&originals).unwrap();

    // Recording 1: 60 + 60 (with a hole: repaired) + 60 + 10 s. Recording
    // 2: a lone 5 s clip. Recording 3: a lone clip beyond repair.
    let files = vec![
        segment(&originals, "20260101100000_000001A.MP4", 60),
        segment(&originals, "20260101100100_000002A.MP4", 60),
        segment(&originals, "20260101100200_000003A.MP4", 60),
        segment(&originals, "20260101100300_000004A.MP4", 10),
        segment(&originals, "20260101100400_000005A.MP4", 5),
        segment(&originals, "20260101100500_000006A.MP4", 8),
    ];
    hole(&files[1]);
    destroy(&files[5]);

    let progress = Recorder::default();
    let report = stitch::stitch_with(
        &files,
        &originals,
        &out,
        &gpus,
        &AtomicBool::new(false),
        &progress,
    )
    .unwrap();

    let names: Vec<String> = report
        .outputs
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec![
            "2026-01-01_10-00-00_000001A-000004A.mp4",
            "2026-01-01_10-04-00_000005A.mp4",
            "2026-01-01_10-05-00_000006A.mp4",
        ]
    );
    let mut damaged = report.damaged.clone();
    damaged.sort();
    assert_eq!(
        damaged,
        ["20260101100100_000002A.MP4", "20260101100500_000006A.MP4"]
    );
    assert_eq!(report.repaired, ["20260101100100_000002A.MP4"]);

    // Recordings 1 and 2 are AV1, last the right time, decode cleanly.
    for (out, secs, frames) in [
        (&report.outputs[0], 190.0, 190 * 30),
        (&report.outputs[1], 5.0, 150),
    ] {
        assert_eq!(
            ffprobe(out, "stream=codec_name"),
            "av1",
            "{}",
            out.display()
        );
        let d = stitch::probe(out).unwrap();
        assert!(
            (d.duration - secs).abs() < 0.5,
            "{} lasts {}",
            out.display(),
            d.duration
        );
        assert_eq!(d.frames, Some(frames), "{}", out.display());
        assert_eq!(
            decode_errors(out),
            "",
            "{} must decode cleanly",
            out.display()
        );
        assert_eq!(ffprobe(out, "stream=color_range"), "pc");
    }
    // The lone damaged clip is the original, unchanged.
    assert_eq!(
        fs::read(&report.outputs[2]).unwrap(),
        fs::read(&files[5]).unwrap()
    );
    // The damaged clip inside recording 1 sits next to it unchanged.
    assert_eq!(report.as_is, vec![out.join("20260101100100_000002A.MP4")]);

    // Progress: encoding counted in seconds of video, all of it.
    let advanced = progress.advanced.lock().unwrap();
    let encoded: f64 = advanced
        .iter()
        .filter(|(k, _)| *k == StageKind::Transcode)
        .map(|(_, a)| a)
        .sum();
    assert!((encoded - 195.0).abs() < 1.0, "{encoded}");

    // No scratch files left behind.
    let leftovers: Vec<_> = fs::read_dir(&out)
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .filter(|n| n.to_string_lossy().starts_with('.'))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}
