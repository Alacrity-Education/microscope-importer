//! Handing out encode work to several GPUs of unequal speed.
//!
//! Every GPU runs a few encode streams ("slots"). A slot that is free asks
//! for its next unit of work. The GPUs are ranked by the speed they actually
//! achieve - seconds of video encoded per second, per stream, measured while
//! their streams run - starting from an equal guess. A free slot takes
//!
//! 1. the largest unit it can finish before the projected end of the whole
//!    job (all work left, spread over every slot at its GPU's speed, but no
//!    earlier than the longest unit already running, nor than the largest
//!    unit left could finish on the best slot - so a unit too big for the
//!    projected end goes first, to the fastest slot), else
//! 2. the smallest unit, if no other slot (counting the time until its
//!    current unit is done) would finish that unit sooner, else
//! 3. nothing for now: it waits and asks again as the picture changes.
//!
//! So large units go out first while there is plenty of work, and towards
//! the end a slow GPU no longer picks up a big unit that a fast GPU would
//! finish earlier even after finishing what it is doing - the job does not
//! end with one long encode on the slowest GPU. The fastest free slot always
//! qualifies under rule 2, so work never stalls.

use std::time::Duration;

/// Seconds of the initial guess a measurement has to outweigh.
const PRIOR_SECONDS: f64 = 4.0;
/// Slack on the projected end before a unit counts as too large.
const END_SLACK: f64 = 0.05;

/// Speed bookkeeping of one GPU.
#[derive(Clone, Debug)]
pub struct GpuSpeed {
    /// Initial guess, seconds of video per second per stream.
    pub prior: f64,
    /// Video seconds encoded by finished units.
    pub done: f64,
    /// Stream-seconds spent on finished units.
    pub busy: f64,
    /// Set when the GPU failed; its slots stop taking work.
    pub failed: bool,
}

impl GpuSpeed {
    pub fn new(prior: f64) -> Self {
        GpuSpeed {
            prior,
            done: 0.0,
            busy: 0.0,
            failed: false,
        }
    }
}

/// A unit being encoded.
#[derive(Clone, Debug)]
pub struct Running {
    pub unit: usize,
    /// Video seconds of the unit, and how many are encoded so far.
    pub total: f64,
    pub done: f64,
    /// How long it has been running.
    pub elapsed: Duration,
}

/// Everything the decision depends on.
#[derive(Clone, Debug)]
pub struct Board {
    /// Video seconds of every unit.
    pub sizes: Vec<f64>,
    /// Units not handed out yet.
    pub pending: Vec<usize>,
    /// GPU of every slot.
    pub slot_gpu: Vec<usize>,
    /// What every slot is doing.
    pub running: Vec<Option<Running>>,
    pub gpus: Vec<GpuSpeed>,
    /// Whether a unit's speed counts towards its GPU's measured speed.
    pub learn: Vec<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Unit(usize),
    Wait,
    /// No work left for this slot.
    Stop,
}

impl Board {
    /// `priors`: the guessed speed of every GPU, per stream.
    pub fn new(sizes: Vec<f64>, priors: &[f64], streams: usize) -> Self {
        let gpus = priors.len();
        let mut pending: Vec<usize> = (0..sizes.len()).collect();
        pending.sort_by(|&a, &b| sizes[b].total_cmp(&sizes[a]).then(a.cmp(&b)));
        let slot_gpu: Vec<usize> = (0..gpus * streams).map(|s| s / streams).collect();
        let units = sizes.len();
        Board {
            sizes,
            pending,
            running: vec![None; slot_gpu.len()],
            slot_gpu,
            gpus: priors.iter().map(|&p| GpuSpeed::new(p)).collect(),
            learn: vec![true; units],
        }
    }

    /// Units whose speed is not typical (`false`) leave the GPU speeds
    /// alone.
    pub fn learning_from(mut self, learn: Vec<bool>) -> Self {
        assert_eq!(learn.len(), self.sizes.len());
        self.learn = learn;
        self
    }

    /// Measured speed of a GPU, per stream, counting units still running.
    pub fn rate(&self, gpu: usize) -> f64 {
        let g = &self.gpus[gpu];
        let (mut done, mut busy) = (g.done, g.busy);
        for (s, r) in self.running.iter().enumerate() {
            if let (Some(r), true) = (r, self.slot_gpu[s] == gpu) {
                if !self.learn[r.unit] {
                    continue;
                }
                done += r.done;
                busy += r.elapsed.as_secs_f64();
            }
        }
        ((done + g.prior * PRIOR_SECONDS) / (busy + PRIOR_SECONDS)).max(1e-3)
    }

    /// GPUs fastest first, with their speed per stream.
    pub fn ranking(&self) -> Vec<(usize, f64)> {
        let mut r: Vec<(usize, f64)> = (0..self.gpus.len())
            .filter(|&g| !self.gpus[g].failed)
            .map(|g| (g, self.rate(g)))
            .collect();
        r.sort_by(|a, b| b.1.total_cmp(&a.1));
        r
    }

    /// Seconds until a slot is free.
    fn free_in(&self, slot: usize) -> f64 {
        match &self.running[slot] {
            Some(r) => (r.total - r.done).max(0.0) / self.rate(self.slot_gpu[slot]),
            None => 0.0,
        }
    }

    fn live_slots(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.slot_gpu.len()).filter(|&s| !self.gpus[self.slot_gpu[s]].failed)
    }

    /// What `slot` should do next.
    pub fn pick(&self, slot: usize) -> Pick {
        let gpu = self.slot_gpu[slot];
        if self.pending.is_empty() || self.gpus[gpu].failed {
            return Pick::Stop;
        }
        let me = self.rate(gpu);
        // Projected end: all work left spread over every slot at its speed,
        // and not before the longest running unit is done.
        let left: f64 = self.pending.iter().map(|&u| self.sizes[u]).sum::<f64>()
            + self
                .running
                .iter()
                .flatten()
                .map(|r| (r.total - r.done).max(0.0))
                .sum::<f64>();
        let capacity: f64 = self.live_slots().map(|s| self.rate(self.slot_gpu[s])).sum();
        let longest = self
            .live_slots()
            .map(|s| self.free_in(s))
            .fold(0.0, f64::max);
        // A unit larger than that cannot finish before it anywhere: it
        // sets the end itself, as early as the best slot could finish it.
        let largest = self.sizes[self.pending[0]];
        let fat = self
            .live_slots()
            .map(|s| self.free_in(s) + largest / self.rate(self.slot_gpu[s]))
            .fold(f64::INFINITY, f64::min);
        let end = (left / capacity).max(longest).max(fat);
        // `pending` is largest first.
        if let Some(&u) = self
            .pending
            .iter()
            .find(|&&u| self.sizes[u] / me <= end * (1.0 + END_SLACK))
        {
            return Pick::Unit(u);
        }
        let &u = self.pending.last().unwrap();
        let mine = self.sizes[u] / me;
        let best_other = self
            .live_slots()
            .filter(|&s| s != slot)
            .map(|s| self.free_in(s) + self.sizes[u] / self.rate(self.slot_gpu[s]))
            .fold(f64::INFINITY, f64::min);
        if mine <= best_other * (1.0 + 1e-9) {
            Pick::Unit(u)
        } else {
            Pick::Wait
        }
    }

    /// Hand `unit` to `slot`.
    pub fn start(&mut self, slot: usize, unit: usize) {
        self.pending.retain(|&u| u != unit);
        self.running[slot] = Some(Running {
            unit,
            total: self.sizes[unit],
            done: 0.0,
            elapsed: Duration::ZERO,
        });
    }

    /// The unit of `slot` finished (`ok`) or failed; a failed unit goes back
    /// to the queue and the GPU stops taking work.
    pub fn finish(&mut self, slot: usize, ok: bool) {
        let Some(r) = self.running[slot].take() else {
            return;
        };
        let g = &mut self.gpus[self.slot_gpu[slot]];
        if ok {
            if self.learn[r.unit] {
                g.done += r.total;
                g.busy += r.elapsed.as_secs_f64();
            }
        } else {
            g.failed = true;
            let pos = self
                .pending
                .iter()
                .position(|&u| self.sizes[u] < self.sizes[r.unit])
                .unwrap_or(self.pending.len());
            self.pending.insert(pos, r.unit);
        }
    }

    /// Measured speed of every GPU that did some work, per stream, from
    /// finished units only (to remember for the next import).
    pub fn measured(&self) -> Vec<Option<f64>> {
        self.gpus
            .iter()
            .map(|g| (g.busy > 2.0 && !g.failed).then(|| g.done / g.busy))
            .collect()
    }

    /// Every GPU failed while work is left.
    pub fn all_failed(&self) -> bool {
        self.gpus.iter().all(|g| g.failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run the board to the end in simulated time. `speeds` is the true
    /// per-stream speed of every GPU. Returns (makespan, units per GPU).
    fn simulate(
        sizes: Vec<f64>,
        speeds: &[f64],
        priors: &[f64],
        streams: usize,
    ) -> (f64, Vec<Vec<usize>>) {
        let mut b = Board::new(sizes, priors, streams);
        let dt = 0.05;
        let mut t = 0.0;
        let mut per_gpu = vec![Vec::new(); speeds.len()];
        loop {
            for s in 0..b.slot_gpu.len() {
                if b.running[s].is_none() {
                    if let Pick::Unit(u) = b.pick(s) {
                        b.start(s, u);
                        per_gpu[b.slot_gpu[s]].push(u);
                    }
                }
            }
            if b.pending.is_empty() && b.running.iter().all(Option::is_none) {
                return (t, per_gpu);
            }
            t += dt;
            for s in 0..b.slot_gpu.len() {
                let speed = speeds[b.slot_gpu[s]];
                if let Some(r) = &mut b.running[s] {
                    r.done = (r.done + speed * dt).min(r.total);
                    r.elapsed += Duration::from_secs_f64(dt);
                    if r.done >= r.total {
                        b.finish(s, true);
                    }
                }
            }
            assert!(t < 1e5, "stalled");
        }
    }

    #[test]
    fn large_units_go_first() {
        let b = Board::new(vec![10.0, 60.0, 30.0], &[1.0], 1);
        assert_eq!(b.pick(0), Pick::Unit(1));
    }

    #[test]
    fn learns_the_ranking_while_running() {
        let mut b = Board::new(vec![60.0; 4], &[1.0, 1.0], 1);
        b.start(0, 0);
        b.start(1, 1);
        for (s, done) in [(0, 30.0), (1, 6.0)] {
            let r = b.running[s].as_mut().unwrap();
            r.done = done;
            r.elapsed = Duration::from_secs(10);
        }
        let rank = b.ranking();
        assert_eq!(rank[0].0, 0);
        assert!(rank[0].1 > 2.0 && rank[1].1 < 1.0, "{rank:?}");
    }

    #[test]
    fn slow_gpu_does_not_get_the_last_fat_unit() {
        // Fast GPU 4x the slow one. The last unit is large: the slow GPU
        // must leave it to the fast one, which finishes it sooner even
        // after its current unit.
        let mut b = Board::new(vec![100.0, 100.0], &[1.0, 1.0], 1);
        b.gpus[0].done = 400.0;
        b.gpus[0].busy = 100.0;
        b.gpus[1].done = 100.0;
        b.gpus[1].busy = 100.0;
        b.start(0, 0);
        b.running[0].as_mut().unwrap().done = 80.0; // fast GPU nearly done
        assert_eq!(b.pick(1), Pick::Wait);
    }

    fn mixed_units() -> Vec<f64> {
        // Two big units and many small ones.
        let mut sizes = vec![120.0, 120.0];
        sizes.extend((0..20).map(|i| 10.0 + (i % 5) as f64 * 6.0));
        sizes
    }

    #[test]
    fn ranking_learned_on_the_fly_keeps_the_makespan_near_ideal() {
        // One GPU 4x faster than the other, unknown at the start.
        let sizes = mixed_units();
        let speeds = [4.0, 1.0];
        let ideal = sizes.iter().sum::<f64>() / speeds.iter().sum::<f64>();
        let (t, per_gpu) = simulate(sizes.clone(), &speeds, &[1.0, 1.0], 1);
        assert!(t < ideal * 1.25, "makespan {t:.1} vs ideal {ideal:.1}");
        // Every unit was encoded exactly once.
        let mut all: Vec<usize> = per_gpu.concat();
        all.sort();
        assert_eq!(all, (0..sizes.len()).collect::<Vec<_>>());
        // Fast GPU listed first.
        let (_, per_gpu2) = simulate(sizes, &speeds, &[1.0, 1.0], 2);
        assert!(per_gpu2[0].len() > per_gpu2[1].len(), "{per_gpu2:?}");
    }

    #[test]
    fn known_ranking_keeps_fat_units_off_the_slow_gpu() {
        // Speeds remembered from an earlier import. The 200 s unit would
        // take the slow GPU twice the whole job's ideal length.
        let mut sizes = vec![200.0];
        sizes.extend([30.0; 10]);
        let speeds = [4.0, 1.0];
        let ideal = sizes.iter().sum::<f64>() / speeds.iter().sum::<f64>();
        let (t, per_gpu) = simulate(sizes, &speeds, &speeds, 1);
        assert!(!per_gpu[1].contains(&0), "{per_gpu:?}");
        assert!(t < ideal * 1.15, "makespan {t:.1} vs ideal {ideal:.1}");
        // Plain largest-first onto whichever GPU is free gives the slow
        // one the fat unit: 200 s.
        assert!(t < 150.0, "{t}");
    }

    #[test]
    fn a_unit_bigger_than_the_rest_starts_first_on_the_fastest_gpu() {
        // The real case: one long repaired file among 4K segments.
        let mut sizes = vec![60.0; 6];
        sizes.push(124.0);
        sizes.extend([25.0, 20.0, 2.0]);
        let speeds = [1.9, 1.9, 1.8];
        let b = Board::new(sizes.clone(), &speeds, 2);
        // Slot 0 is on a fastest GPU: it takes the big unit straight away.
        assert_eq!(b.pick(0), Pick::Unit(6));
        let (t, per_gpu) = simulate(sizes.clone(), &speeds, &speeds, 2);
        assert!(
            per_gpu[0].contains(&6) || per_gpu[1].contains(&6),
            "{per_gpu:?}"
        );
        // It bounds the job: done when the big unit is.
        assert!(t < 124.0 / 1.9 + 1.0, "{t}");
    }

    #[test]
    fn equal_gpus_share_the_work() {
        let (t, per_gpu) = simulate(vec![30.0; 12], &[1.0, 1.0, 1.0], &[1.0, 1.0, 1.0], 2);
        assert!((t - 60.0).abs() < 1.0, "{t}");
        assert!(per_gpu.iter().all(|u| u.len() == 4), "{per_gpu:?}");
    }

    #[test]
    fn untypical_units_do_not_teach_the_speed() {
        let mut b = Board::new(vec![60.0, 60.0], &[1.0], 1).learning_from(vec![false, true]);
        b.start(0, 0);
        let r = b.running[0].as_mut().unwrap();
        r.done = 60.0;
        r.elapsed = Duration::from_secs(1); // 60x: a repair of mostly gaps
        assert_eq!(b.rate(0), 1.0);
        b.finish(0, true);
        assert_eq!(b.rate(0), 1.0);
        assert_eq!(b.measured(), vec![None]);
    }

    #[test]
    fn a_failed_gpu_hands_its_unit_back() {
        let mut b = Board::new(vec![10.0, 20.0], &[1.0, 1.0], 1);
        b.start(0, 1);
        b.finish(0, false);
        assert_eq!(b.pending, vec![1, 0]);
        assert_eq!(b.pick(0), Pick::Stop);
        assert_eq!(b.pick(1), Pick::Unit(1));
        b.gpus[1].failed = true;
        assert!(b.all_failed());
    }
}
