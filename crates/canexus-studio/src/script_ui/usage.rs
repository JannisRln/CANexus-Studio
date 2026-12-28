//! CPU time and memory of running scripts for the Script Manager
//! (REQ-SCR-007, REQ-SCR-041).
//!
//! A script is its Python process and everything started from it: on Windows
//! the interpreter of a virtual environment is only a launcher whose child
//! does the work. The control thread reads the process list, never the UI.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

/// Time between two readings; also the span the CPU load is averaged over.
const INTERVAL: Duration = Duration::from_secs(2);

/// Resource use of one script at the last reading.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Usage {
    /// Percent of one logical processor, once two readings exist.
    pub cpu_percent: Option<u32>,
    pub memory_bytes: u64,
}

impl Usage {
    pub fn label(self) -> String {
        let cpu = self
            .cpu_percent
            .map_or_else(|| "CPU —".into(), |percent| format!("CPU {percent} %"));
        let tenths = self.memory_bytes / (1024 * 1024 / 10);
        format!("{cpu} · {}.{} MiB", tenths / 10, tenths % 10)
    }
}

/// What the process list says about one process.
#[derive(Clone, Copy, Debug)]
struct Sample {
    parent: Option<u32>,
    started: u64,
    cpu: f32,
    memory: u64,
    /// The process was there at the reading before, so `cpu` is meaningful.
    known: bool,
}

/// Reads the process list while scripts run and forgets it afterwards.
#[derive(Default)]
pub(super) struct UsageMonitor {
    system: Option<System>,
    last: Option<Instant>,
}

impl UsageMonitor {
    /// Whether a new reading is due. Without scripts there is none.
    pub fn is_due(&mut self, running: bool) -> bool {
        if !running {
            self.system = None;
            self.last = None;
            return false;
        }
        self.last.is_none_or(|last| last.elapsed() >= INTERVAL)
    }

    /// Resource use of the scripts with these process numbers.
    pub fn read(&mut self, scripts: &[u32]) -> BTreeMap<u32, Usage> {
        self.last = Some(Instant::now());
        let system = self.system.get_or_insert_with(System::new);
        let known: BTreeSet<u32> = system.processes().keys().map(|pid| pid.as_u32()).collect();
        system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_cpu()
                .with_memory()
                .without_tasks(),
        );
        let samples: BTreeMap<u32, Sample> = system
            .processes()
            .iter()
            .map(|(pid, process)| {
                let sample = Sample {
                    parent: process.parent().map(Pid::as_u32),
                    started: process.start_time(),
                    cpu: process.cpu_usage(),
                    memory: process.memory(),
                    known: known.contains(&pid.as_u32()),
                };
                (pid.as_u32(), sample)
            })
            .collect();
        scripts
            .iter()
            .filter_map(|&pid| Some((pid, total(&samples, pid)?)))
            .collect()
    }
}

/// Sums a process and its descendants.
fn total(samples: &BTreeMap<u32, Sample>, root: u32) -> Option<Usage> {
    let mut members = BTreeSet::from([root]);
    let mut open = vec![root];
    let mut memory = 0_u64;
    let mut cpu = 0.0_f32;
    while let Some(pid) = open.pop() {
        // The root may have ended since; then there is nothing to show.
        let sample = samples.get(&pid)?;
        memory = memory.saturating_add(sample.memory);
        if sample.known {
            cpu += sample.cpu;
        }
        for (&child, candidate) in samples {
            // A number is reused after its process ended, so an older process
            // is not a child even if it names this one as its parent.
            if candidate.parent == Some(pid)
                && candidate.started >= sample.started
                && members.insert(child)
            {
                open.push(child);
            }
        }
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let percent = cpu.round().clamp(0.0, 1e6) as u32;
    Some(Usage {
        cpu_percent: samples[&root].known.then_some(percent),
        memory_bytes: memory,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(parent: Option<u32>, started: u64, cpu: f32, memory: u64) -> Sample {
        Sample {
            parent,
            started,
            cpu,
            memory,
            known: true,
        }
    }

    #[test]
    fn a_script_counts_with_its_children_but_not_with_older_processes() {
        const MIB: u64 = 1024 * 1024;
        let mut samples = BTreeMap::from([
            (10, sample(Some(1), 100, 0.4, 2 * MIB)),
            (11, sample(Some(10), 101, 40.0, 20 * MIB)),
            (12, sample(Some(11), 102, 2.4, MIB / 2)),
            // Names the reused number 10 as its parent, but started before it.
            (13, sample(Some(10), 50, 90.0, 900 * MIB)),
            (14, sample(Some(1), 103, 90.0, 900 * MIB)),
        ]);
        let usage = total(&samples, 10).unwrap();
        assert_eq!(usage.cpu_percent, Some(43));
        assert_eq!(usage.memory_bytes, 22 * MIB + MIB / 2);
        assert_eq!(usage.label(), "CPU 43 % · 22.5 MiB");
        samples.get_mut(&10).unwrap().known = false;
        let first = total(&samples, 10).unwrap();
        assert_eq!(first.cpu_percent, None);
        assert!(first.label().starts_with("CPU — · "));
        assert!(total(&samples, 99).is_none());
        // Two processes that name each other do not loop.
        samples.insert(20, sample(Some(21), 7, 1.0, 1));
        samples.insert(21, sample(Some(20), 7, 1.0, 1));
        assert_eq!(total(&samples, 20).unwrap().memory_bytes, 2);
    }

    #[test]
    fn this_process_is_measured_and_nothing_is_kept_without_scripts() {
        let mut monitor = UsageMonitor::default();
        assert!(!monitor.is_due(false));
        assert!(monitor.is_due(true));
        let own = std::process::id();
        let first = monitor.read(&[own])[&own];
        assert!(first.memory_bytes > 1024 * 1024, "{first:?}");
        assert_eq!(first.cpu_percent, None);
        assert!(!monitor.is_due(true), "not again at once");
        assert!(monitor.read(&[own])[&own].cpu_percent.is_some());
        assert!(!monitor.is_due(false));
        assert!(monitor.system.is_none());
    }
}
