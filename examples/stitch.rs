//! Stitch (and re-encode) a folder of camera files without an SD card:
//!
//!     cargo run --release --example stitch -- <originals-dir> <out-dir>
//!
//! The files in `<originals-dir>` stand for a card's `.originalframes/<card>`
//! folder (its ledgers are written there). GPUs are chosen as in an import;
//! `MICROSCOPE_IMPORTER_REENCODE=0` gives stream copies.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::Instant;

use microscope_importer::estimate::StageKind;
use microscope_importer::stitch::{self, Progress};
use microscope_importer::{gpu, util};

struct Print {
    start: Instant,
    last: Mutex<(String, Instant)>,
}

impl Progress for Print {
    fn stage(&self, kind: Option<StageKind>) {
        eprintln!(
            "[{:7.1}s] stage {kind:?}",
            self.start.elapsed().as_secs_f64()
        );
    }
    fn set_total(&self, _: StageKind, _: f64) {}
    fn advance(&self, _: StageKind, _: f64) {}
    fn detail(&self, text: String) {
        let mut last = self.last.lock().unwrap();
        if text != last.0 && last.1.elapsed().as_secs_f64() > 2.0 {
            eprintln!("[{:7.1}s] {text}", self.start.elapsed().as_secs_f64());
            *last = (text, Instant::now());
        }
    }
}

fn main() -> anyhow::Result<()> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [originals, out] = &args[..] else {
        anyhow::bail!("usage: stitch <originals-dir> <out-dir>");
    };
    util::init_log(out.join("stitch.log"));
    let mut files: Vec<PathBuf> = std::fs::read_dir(originals)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("mp4")))
        .collect();
    files.sort();
    let start = Instant::now();
    let gpus = gpu::plan();
    eprintln!(
        "GPUs: {:?} ({:.1}s)",
        gpus.iter().map(|g| g.label()).collect::<Vec<_>>(),
        start.elapsed().as_secs_f64()
    );
    let progress = Print {
        start,
        last: Mutex::new((String::new(), Instant::now())),
    };
    let report = stitch::stitch_with(
        &files,
        originals,
        out,
        &gpus,
        &AtomicBool::new(false),
        &progress,
    )?;
    eprintln!("done in {:.1}s", start.elapsed().as_secs_f64());
    println!("{report:#?}");
    Ok(())
}
