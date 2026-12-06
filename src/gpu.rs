//! Intel GPUs for the AV1 re-encode: finding them, checking that they can
//! encode AV1, measuring how busy they are, and the ffmpeg arguments that
//! drive them.
//!
//! Every Intel render node (`/dev/dri/renderD*`, driver `i915` or `xe`) is a
//! candidate, integrated or discrete. A candidate is used only after a short
//! test encode succeeded on it, through Quick Sync (`av1_qsv`) or, failing
//! that, VA-API (`av1_vaapi`). The test runs once per program start.
//!
//! How busy a GPU is comes from the kernel's DRM client statistics
//! (`/proc/<pid>/fdinfo`, the same source `gputop` and `nvtop` use): the
//! busiest engine class over a one-second window. Our own ffmpeg processes
//! are left out, so a second import running at the same time does not make
//! the first one's GPUs look taken. Processes of other users are only seen
//! when the importer runs as root.
//!
//! There is no software fallback: when no capable GPU exists the recordings
//! are stream copies, as without re-encoding; when every capable GPU is busy
//! the least busy one is used anyway.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::util::log;

/// A GPU at or above this load is busy with something else and skipped.
pub const BUSY_LOAD: f64 = 0.80;
/// Concurrent encodes per GPU. Intel media engines come in pairs (two VCS
/// on Arc and recent iGPUs); two streams give ~1.5x the throughput of one,
/// a third adds nothing.
pub const STREAMS_PER_GPU: usize = 2;
/// Default AV1 quality (`-global_quality`, lower is better). 26 keeps 4K
/// microscope footage at VMAF ~96 for about a third of the camera's bitrate.
pub const DEFAULT_QUALITY: u32 = 26;
/// How long the load is sampled.
const LOAD_WINDOW: Duration = Duration::from_millis(1000);
/// A test encode that takes longer than this counts as failed.
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Api {
    Qsv,
    Vaapi,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Gpu {
    /// `/dev/dri/renderD129`
    pub render: PathBuf,
    /// PCI address, `0000:04:00.0`; matches `drm-pdev` in fdinfo.
    pub pci: String,
    pub driver: String,
    /// On the CPU package (PCI bus 0) rather than a card.
    pub integrated: bool,
    pub api: Api,
}

impl Gpu {
    /// Short name for the UI and the log: `iGPU` or `GPU 04:00`.
    pub fn label(&self) -> String {
        if self.integrated {
            "iGPU".into()
        } else {
            let short = self.pci.split_once(':').map_or(&*self.pci, |(_, r)| r);
            format!("GPU {}", short.trim_end_matches(".0"))
        }
    }
}

/// An Intel render node, before we know whether it encodes AV1.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub render: PathBuf,
    pub pci: String,
    pub driver: String,
}

fn read_trim(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

/// Every Intel render node, in device order.
pub fn candidates() -> Vec<Candidate> {
    let Ok(dir) = fs::read_dir("/sys/class/drm") else {
        return Vec::new();
    };
    let mut out: Vec<Candidate> = dir
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("renderD"))
        .filter_map(|e| {
            let dev = e.path().join("device");
            if read_trim(&dev.join("vendor"))? != "0x8086" {
                return None;
            }
            let driver = fs::read_link(dev.join("driver")).ok()?;
            let driver = driver.file_name()?.to_string_lossy().into_owned();
            if driver != "i915" && driver != "xe" {
                return None;
            }
            let pci = fs::canonicalize(&dev).ok()?;
            Some(Candidate {
                render: Path::new("/dev/dri").join(e.file_name()),
                pci: pci.file_name()?.to_string_lossy().into_owned(),
                driver,
            })
        })
        .collect();
    out.sort_by(|a, b| a.render.cmp(&b.render));
    out
}

/// Run a short ffmpeg command, killing it after `PROBE_TIMEOUT`.
fn quick_ffmpeg(args: &[OsString]) -> bool {
    let Ok(mut child) = Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-v", "error"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if start.elapsed() < PROBE_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(50))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

/// Test whether `c` encodes AV1, and through which API.
pub fn probe_candidate(c: &Candidate) -> Option<Api> {
    for api in [Api::Qsv, Api::Vaapi] {
        let gpu = Gpu {
            render: c.render.clone(),
            pci: c.pci.clone(),
            driver: c.driver.clone(),
            integrated: false,
            api,
        };
        let mut args = device_args(&gpu);
        args.extend(os(&[
            "-f",
            "lavfi",
            "-i",
            "color=black:s=1280x720:r=30:d=0.5",
            "-vf",
        ]));
        args.push(upload_filter(&gpu).into());
        args.extend(os(&["-c:v", encoder_name(api), "-f", "null", "-"]));
        if quick_ffmpeg(&args) {
            return Some(api);
        }
    }
    None
}

/// The AV1-capable Intel GPUs of this machine, tested once per program
/// start (the test encodes run in parallel).
pub fn capable() -> &'static [Gpu] {
    static CAPABLE: OnceLock<Vec<Gpu>> = OnceLock::new();
    CAPABLE.get_or_init(|| {
        let only: Option<HashSet<String>> = std::env::var("MICROSCOPE_IMPORTER_GPUS")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.split(',').map(|p| p.trim().to_owned()).collect());
        let cands: Vec<Candidate> = candidates()
            .into_iter()
            .filter(|c| {
                only.as_ref().is_none_or(|o| {
                    o.contains(&c.pci)
                        || o.contains(&*c.render.to_string_lossy())
                        || c.render
                            .file_name()
                            .is_some_and(|n| o.contains(&*n.to_string_lossy()))
                })
            })
            .collect();
        let results: Vec<Option<Api>> = std::thread::scope(|s| {
            let handles: Vec<_> = cands
                .iter()
                .map(|c| s.spawn(move || probe_candidate(c)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().ok().flatten())
                .collect()
        });
        let mut gpus = Vec::new();
        for (c, api) in cands.into_iter().zip(results) {
            match api {
                Some(api) => {
                    let gpu = Gpu {
                        integrated: c.pci.starts_with("0000:00:"),
                        render: c.render,
                        pci: c.pci,
                        driver: c.driver,
                        api,
                    };
                    log(format!(
                        "{} ({}, {}, {}): AV1 encode via {:?}",
                        gpu.label(),
                        gpu.pci,
                        gpu.render.display(),
                        gpu.driver,
                        api
                    ));
                    gpus.push(gpu);
                }
                None => log(format!(
                    "{} ({}, {}): no AV1 encode, not used",
                    c.pci,
                    c.render.display(),
                    c.driver
                )),
            }
        }
        gpus
    })
}

// ---------------------------------------------------------------------------
// Load

/// PIDs of the ffmpeg processes this program runs; their GPU use is ours.
static OWN_PIDS: Mutex<Option<HashSet<u32>>> = Mutex::new(None);

/// Marks a child process as ours for as long as it lives.
pub struct OwnPid(u32);

impl OwnPid {
    pub fn new(pid: u32) -> Self {
        OWN_PIDS
            .lock()
            .unwrap()
            .get_or_insert_with(HashSet::new)
            .insert(pid);
        OwnPid(pid)
    }
}

impl Drop for OwnPid {
    fn drop(&mut self) {
        if let Some(set) = OWN_PIDS.lock().unwrap().as_mut() {
            set.remove(&self.0);
        }
    }
}

fn own_pids() -> HashSet<u32> {
    OWN_PIDS.lock().unwrap().clone().unwrap_or_default()
}

/// One engine class of one DRM client.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EngineCounter {
    /// i915: busy nanoseconds; xe: busy GPU cycles.
    pub busy: u64,
    /// xe only: GPU cycles elapsed (the denominator for `busy`).
    pub total: Option<u64>,
    pub capacity: u64,
}

/// A DRM client: its device and per-engine-class counters.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Client {
    pub pdev: String,
    pub id: String,
    pub engines: HashMap<String, EngineCounter>,
}

/// Parse one `/proc/<pid>/fdinfo/<fd>`; `None` if it is not a DRM client.
pub fn parse_fdinfo(text: &str) -> Option<Client> {
    let mut c = Client::default();
    let mut is_drm = false;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        let num = || value.split_whitespace().next()?.parse::<u64>().ok();
        match key {
            "drm-driver" => is_drm = true,
            "drm-pdev" => c.pdev = value.to_owned(),
            "drm-client-id" => c.id = value.to_owned(),
            _ => {
                if let Some(class) = key.strip_prefix("drm-engine-capacity-") {
                    c.engines.entry(class.into()).or_default().capacity = num()?;
                } else if let Some(class) = key.strip_prefix("drm-total-cycles-") {
                    c.engines.entry(class.into()).or_default().total = Some(num()?);
                } else if let Some(class) = key.strip_prefix("drm-cycles-") {
                    c.engines.entry(class.into()).or_default().busy = num()?;
                } else if let Some(class) = key.strip_prefix("drm-engine-") {
                    c.engines.entry(class.into()).or_default().busy = num()?;
                }
            }
        }
    }
    (is_drm && !c.pdev.is_empty()).then_some(c)
}

/// Every DRM client we can see, keyed by (device, client id), except ours.
fn sample_clients() -> HashMap<(String, String), Client> {
    let own = own_pids();
    let mut out = HashMap::new();
    let Ok(procs) = fs::read_dir("/proc") else {
        return out;
    };
    for p in procs.flatten() {
        let Some(pid) = p.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if own.contains(&pid) {
            continue;
        }
        let Ok(fds) = fs::read_dir(p.path().join("fdinfo")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(text) = fs::read_to_string(fd.path()) else {
                continue;
            };
            if !text.contains("drm-driver") {
                continue;
            }
            if let Some(c) = parse_fdinfo(&text) {
                out.insert((c.pdev.clone(), c.id.clone()), c);
            }
        }
    }
    out
}

/// Load per device (0..1, busiest engine class) between two samples taken
/// `wall` apart.
pub fn load_between(
    a: &HashMap<(String, String), Client>,
    b: &HashMap<(String, String), Client>,
    wall: Duration,
) -> HashMap<String, f64> {
    // device -> class -> (sum of busy fractions)
    let mut per: HashMap<String, HashMap<String, f64>> = HashMap::new();
    let wall_ns = wall.as_nanos().max(1) as f64;
    for (key, cb) in b {
        let Some(ca) = a.get(key) else { continue };
        for (class, eb) in &cb.engines {
            let Some(ea) = ca.engines.get(class) else {
                continue;
            };
            let busy = eb.busy.saturating_sub(ea.busy) as f64;
            let cap = eb.capacity.max(1) as f64;
            let frac = match (ea.total, eb.total) {
                (Some(ta), Some(tb)) if tb > ta => busy / ((tb - ta) as f64 * cap),
                (Some(_), Some(_)) => 0.0,
                _ => busy / (wall_ns * cap),
            };
            *per.entry(cb.pdev.clone())
                .or_default()
                .entry(class.clone())
                .or_default() += frac;
        }
    }
    per.into_iter()
        .map(|(dev, classes)| {
            let max = classes.values().copied().fold(0.0, f64::max);
            (dev, max.clamp(0.0, 1.0))
        })
        .collect()
}

/// Load of every given GPU, sampled over one second.
pub fn loads(gpus: &[Gpu]) -> Vec<f64> {
    let a = sample_clients();
    let t = Instant::now();
    std::thread::sleep(LOAD_WINDOW);
    let b = sample_clients();
    let per = load_between(&a, &b, t.elapsed());
    gpus.iter()
        .map(|g| per.get(&g.pci).copied().unwrap_or(0.0))
        .collect()
}

/// The GPUs to use: those below `BUSY_LOAD`; if all are busy, the least
/// busy one (never none, never software).
pub fn choose(gpus: &[Gpu], loads: &[f64]) -> Vec<Gpu> {
    let free: Vec<Gpu> = gpus
        .iter()
        .zip(loads)
        .filter(|(_, &l)| l < BUSY_LOAD)
        .map(|(g, _)| g.clone())
        .collect();
    if !free.is_empty() || gpus.is_empty() {
        return free;
    }
    let (i, _) = loads
        .iter()
        .enumerate()
        .min_by(|a, b| a.1.total_cmp(b.1))
        .unwrap();
    vec![gpus[i].clone()]
}

/// Whether re-encoding is switched on (`MICROSCOPE_IMPORTER_REENCODE=0`
/// switches it off).
pub fn reencode_enabled() -> bool {
    !matches!(
        std::env::var("MICROSCOPE_IMPORTER_REENCODE").as_deref(),
        Ok("0" | "off" | "no" | "false")
    )
}

/// AV1 quality from `MICROSCOPE_IMPORTER_AV1_QUALITY`, else the default.
pub fn quality() -> u32 {
    std::env::var("MICROSCOPE_IMPORTER_AV1_QUALITY")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .filter(|q| (1..=255).contains(q))
        .unwrap_or(DEFAULT_QUALITY)
}

/// Find, test and load-check the GPUs for one import. Empty: do not
/// re-encode.
pub fn plan() -> Vec<Gpu> {
    if !reencode_enabled() {
        log("re-encoding switched off (MICROSCOPE_IMPORTER_REENCODE)");
        return Vec::new();
    }
    let gpus = capable();
    if gpus.is_empty() {
        log("no Intel GPU can encode AV1: recordings stay stream copies");
        return Vec::new();
    }
    let loads = loads(gpus);
    for (g, l) in gpus.iter().zip(&loads) {
        log(format!(
            "{} load {:.0}%{}",
            g.label(),
            l * 100.0,
            if *l >= BUSY_LOAD { " - busy" } else { "" }
        ));
    }
    let chosen = choose(gpus, &loads);
    if chosen.len() == 1 && loads.iter().all(|&l| l >= BUSY_LOAD) {
        log(format!(
            "every GPU is busy; encoding on the least busy, {}",
            chosen[0].label()
        ));
    }
    chosen
}

// ---------------------------------------------------------------------------
// Remembered speeds

/// Where the speed of every GPU (seconds of 4K60 video per second, per
/// stream) is kept between imports, so the next import ranks them from the
/// start.
fn speeds_file() -> Option<PathBuf> {
    crate::paths::Paths::from_env()
        .ok()
        .map(|p| p.state.join("gpu-speeds-4k60"))
}

static SPEEDS_LOCK: Mutex<()> = Mutex::new(());

fn read_speeds(path: &Path) -> HashMap<String, f64> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(' ')?;
            let v: f64 = v.trim().parse().ok()?;
            (v.is_finite() && v > 0.0).then(|| (k.to_owned(), v))
        })
        .collect()
}

/// The remembered speed of every GPU, or `default`.
pub fn remembered_speeds(gpus: &[Gpu], default: f64) -> Vec<f64> {
    let known = speeds_file().map(|p| read_speeds(&p)).unwrap_or_default();
    gpus.iter()
        .map(|g| known.get(&g.pci).copied().unwrap_or(default))
        .collect()
}

/// Blend freshly measured speeds into the remembered ones.
pub fn remember_speeds(gpus: &[Gpu], measured: &[Option<f64>]) {
    let Some(path) = speeds_file() else { return };
    let _guard = SPEEDS_LOCK.lock().unwrap();
    let mut known = read_speeds(&path);
    for (g, m) in gpus.iter().zip(measured) {
        if let Some(m) = m.filter(|m| m.is_finite() && *m > 0.0) {
            let v = known.get(&g.pci).map_or(m, |old| 0.5 * old + 0.5 * m);
            known.insert(g.pci.clone(), v);
        }
    }
    let mut lines: Vec<String> = known.iter().map(|(k, v)| format!("{k} {v:.3}\n")).collect();
    lines.sort();
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, lines.concat()).is_ok() {
        let _ = fs::rename(tmp, path);
    }
}

// ---------------------------------------------------------------------------
// ffmpeg arguments

pub fn encoder_name(api: Api) -> &'static str {
    match api {
        Api::Qsv => "av1_qsv",
        Api::Vaapi => "av1_vaapi",
    }
}

/// `-init_hw_device` arguments: a VA-API device on the render node (`va`),
/// and for Quick Sync a QSV device derived from it (`qs`), which filters
/// upload to.
pub fn device_args(gpu: &Gpu) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("-init_hw_device"),
        format!("vaapi=va:{}", gpu.render.display()).into(),
    ];
    match gpu.api {
        Api::Qsv => args.extend(os(&[
            "-init_hw_device",
            "qsv=qs@va",
            "-filter_hw_device",
            "qs",
        ])),
        Api::Vaapi => args.extend(os(&["-filter_hw_device", "va"])),
    }
    args
}

/// Filter that takes software frames to the encoder's device.
pub fn upload_filter(_gpu: &Gpu) -> String {
    "format=nv12,hwupload=extra_hw_frames=64".into()
}

/// Decoding on the GPU: VA-API decode, mapped to QSV for Quick Sync.
pub fn hw_decode_args() -> Vec<OsString> {
    os(&[
        "-hwaccel",
        "vaapi",
        "-hwaccel_device",
        "va",
        "-hwaccel_output_format",
        "vaapi",
    ])
}

/// Filter after GPU decoding, before the encoder.
pub fn hw_frames_filter(gpu: &Gpu) -> Option<&'static str> {
    match gpu.api {
        Api::Qsv => Some("hwmap=derive_device=qsv,format=qsv"),
        Api::Vaapi => None,
    }
}

/// `setparams` tagging frames with the source's colour description, so
/// every part of a recording (and its filler) carries the same AV1
/// sequence header.
pub fn color_filter(video: &Value) -> Option<String> {
    let mut parts = Vec::new();
    let range = match video["color_range"].as_str() {
        Some("pc") => Some("pc"),
        Some("tv") => Some("tv"),
        _ if video["pix_fmt"]
            .as_str()
            .is_some_and(|p| p.starts_with("yuvj")) =>
        {
            Some("pc")
        }
        _ => None,
    };
    if let Some(r) = range {
        parts.push(format!("range={r}"));
    }
    for (opt, key) in [
        ("color_primaries", "color_primaries"),
        ("color_trc", "color_transfer"),
        ("colorspace", "color_space"),
    ] {
        if let Some(v) = video[key]
            .as_str()
            .filter(|s| !s.is_empty() && *s != "unknown")
        {
            parts.push(format!("{opt}={v}"));
        }
    }
    (!parts.is_empty()).then(|| format!("setparams={}", parts.join(":")))
}

/// Encoder arguments: AV1 at constant quality.
pub fn encoder_args(gpu: &Gpu, quality: u32) -> Vec<OsString> {
    let q = quality.to_string();
    match gpu.api {
        Api::Qsv => os(&["-c:v", "av1_qsv", "-preset", "slow", "-global_quality", &q]),
        Api::Vaapi => os(&[
            "-c:v",
            "av1_vaapi",
            "-rc_mode",
            "ICQ",
            "-global_quality",
            &q,
        ]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const I915: &str = "pos:\t0\nflags:\t02100002\nmnt_id:\t26\nino:\t1\n\
drm-driver:\ti915\ndrm-client-id:\t7\ndrm-pdev:\t0000:00:02.0\n\
drm-engine-render:\t1000000 ns\ndrm-engine-copy:\t0 ns\n\
drm-engine-video:\t500000000 ns\ndrm-engine-capacity-video:\t2\n\
drm-engine-video-enhance:\t0 ns\n";

    const XE: &str = "drm-driver:\txe\ndrm-client-id:\t1949\ndrm-pdev:\t0000:04:00.0\n\
drm-total-gtt:\t276 MiB\ndrm-cycles-rcs:\t0\ndrm-total-cycles-rcs:\t1000\n\
drm-cycles-vcs:\t100\ndrm-total-cycles-vcs:\t1000\ndrm-engine-capacity-vcs:\t2\n";

    #[test]
    fn parses_fdinfo_of_both_drivers() {
        let c = parse_fdinfo(I915).unwrap();
        assert_eq!(c.pdev, "0000:00:02.0");
        assert_eq!(c.engines["video"].busy, 500_000_000);
        assert_eq!(c.engines["video"].capacity, 2);
        assert_eq!(c.engines["render"].total, None);
        let x = parse_fdinfo(XE).unwrap();
        assert_eq!(
            x.engines["vcs"],
            EngineCounter {
                busy: 100,
                total: Some(1000),
                capacity: 2
            }
        );
        assert!(parse_fdinfo("pos:\t0\nflags:\t0\n").is_none());
    }

    fn key(c: &Client) -> (String, String) {
        (c.pdev.clone(), c.id.clone())
    }

    #[test]
    fn load_is_the_busiest_engine_class() {
        // i915: 0.5 s of video engine time in 1 s on 2 engines = 25%; plus a
        // second client with another 0.9 s = 70% in all.
        let a1 = parse_fdinfo(I915).unwrap();
        let mut b1 = a1.clone();
        b1.engines.get_mut("video").unwrap().busy += 500_000_000;
        let mut a2 = a1.clone();
        a2.id = "8".into();
        let mut b2 = a2.clone();
        b2.engines.get_mut("video").unwrap().busy += 900_000_000;
        // xe: 1800 of 1000 cycles on 2 engines = 90%.
        let xa = parse_fdinfo(XE).unwrap();
        let mut xb = xa.clone();
        let e = xb.engines.get_mut("vcs").unwrap();
        e.busy += 1800;
        e.total = Some(2000);
        let a: HashMap<_, _> = [&a1, &a2, &xa]
            .iter()
            .map(|c| (key(c), (*c).clone()))
            .collect();
        let b: HashMap<_, _> = [&b1, &b2, &xb]
            .iter()
            .map(|c| (key(c), (*c).clone()))
            .collect();
        let l = load_between(&a, &b, Duration::from_secs(1));
        assert!((l["0000:00:02.0"] - 0.7).abs() < 1e-9, "{l:?}");
        assert!((l["0000:04:00.0"] - 0.9).abs() < 1e-9, "{l:?}");
    }

    fn gpu(pci: &str) -> Gpu {
        Gpu {
            render: "/dev/dri/renderD128".into(),
            pci: pci.into(),
            driver: "xe".into(),
            integrated: false,
            api: Api::Qsv,
        }
    }

    #[test]
    fn busy_gpus_are_skipped_but_one_is_always_chosen() {
        let gpus = vec![gpu("a"), gpu("b"), gpu("c")];
        let pcis = |v: Vec<Gpu>| v.into_iter().map(|g| g.pci).collect::<Vec<_>>();
        assert_eq!(pcis(choose(&gpus, &[0.1, 0.95, 0.3])), ["a", "c"]);
        assert_eq!(pcis(choose(&gpus, &[0.9, 0.85, 0.99])), ["b"]);
        assert!(choose(&[], &[]).is_empty());
    }

    #[test]
    fn labels_and_colour_tags() {
        let mut g = gpu("0000:04:00.0");
        assert_eq!(g.label(), "GPU 04:00");
        g.integrated = true;
        assert_eq!(g.label(), "iGPU");
        let v: Value = serde_json::json!({
            "pix_fmt": "yuvj420p", "color_space": "bt709",
            "color_transfer": "bt709", "color_primaries": "unknown"
        });
        assert_eq!(
            color_filter(&v).unwrap(),
            "setparams=range=pc:color_trc=bt709:colorspace=bt709"
        );
    }
}
