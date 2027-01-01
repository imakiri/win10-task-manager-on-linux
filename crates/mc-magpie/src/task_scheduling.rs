/* Copyright 2026 Mission Center Developers
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

//! How often the threads of each process get a CPU and how long they wait for one, from
//! `/proc/<pid>/task/<tid>/schedstat`. Runs on the gatherer thread, and only while the CPU tab is
//! shown: there is a file for every thread, which takes about 20 ms for 4000 of them.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

use magpie_types::processes::Process;
use serde::{Deserialize, Serialize};

/// Sums over the threads of one process since the previous sample.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskScheduling {
    /// How often one of them got a CPU
    pub runs_per_second: f64,
    /// Threads that were ready and waited for a CPU, on average
    pub waiting: f64,
}

/// Counters of a thread since its start: time waited (ns), times it got a CPU.
type Counters = (u64, u64);
/// PIDs are used again, the start time tells the processes apart
type ProcessKey = (u32, u64);
/// Of every thread, by process and thread id
type Sample = HashMap<ProcessKey, HashMap<u32, Counters>>;

pub struct SchedulingReader {
    root: PathBuf,
    last: Option<(Instant, Sample)>,
}

impl Default for SchedulingReader {
    fn default() -> Self {
        Self::with_root("/")
    }
}

/// `<time on a CPU> <time waited> <timeslices>`
fn parse_schedstat(text: &str) -> Option<Counters> {
    let mut fields = text.split_whitespace().skip(1);
    Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
}

impl SchedulingReader {
    /// `root` replaces `/` (tests).
    pub fn with_root(root: impl AsRef<Path>) -> Self {
        Self {
            root: root.as_ref().to_owned(),
            last: None,
        }
    }

    /// Forgets the previous sample: the next one would cover the whole pause.
    pub fn reset(&mut self) {
        self.last = None;
    }

    /// `None` for the first sample, which has nothing to compare with.
    pub fn sample(
        &mut self,
        processes: &HashMap<u32, Process>,
        now: Instant,
    ) -> Option<HashMap<u32, TaskScheduling>> {
        let mut text = String::new();
        let mut counters = HashMap::with_capacity(processes.len());
        for (&pid, process) in processes {
            let Some(start) = process.start_time_ticks else {
                continue;
            };
            let threads = self.threads(pid, &mut text);
            if !threads.is_empty() {
                counters.insert((pid, start), threads);
            }
        }
        let (then, before) = self.last.replace((now, counters))?;
        let (_, counters) = self.last.as_ref()?;
        let elapsed = now.saturating_duration_since(then).as_secs_f64();
        if elapsed <= 0. {
            return None;
        }
        let rates = counters.iter().filter_map(|(key, threads)| {
            let before = before.get(key)?;
            let (mut waited, mut runs) = (0, 0);
            for (tid, now) in threads {
                // A thread that was not there has all its counts from this interval
                let then = before.get(tid).copied().unwrap_or_default();
                // A lower count is another thread with a used id
                let then = if now.1 < then.1 { (0, 0) } else { then };
                waited += now.0.saturating_sub(then.0);
                runs += now.1 - then.1;
            }
            let rates = TaskScheduling {
                runs_per_second: runs as f64 / elapsed,
                waiting: waited as f64 / 1e9 / elapsed,
            };
            Some((key.0, rates))
        });
        Some(rates.collect())
    }

    fn threads(&self, pid: u32, text: &mut String) -> HashMap<u32, Counters> {
        let Ok(tasks) = std::fs::read_dir(self.root.join(format!("proc/{pid}/task"))) else {
            return HashMap::new();
        };
        let counters = tasks.flatten().filter_map(|task| {
            let tid = task.file_name().to_str()?.parse().ok()?;
            text.clear();
            std::fs::File::open(task.path().join("schedstat"))
                .and_then(|mut file| file.read_to_string(text))
                .ok()?;
            Some((tid, parse_schedstat(text)?))
        });
        counters.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn threads_are_summed_and_used_ids_start_anew() {
        let root = std::env::temp_dir().join(format!("mc-schedstat-{}", std::process::id()));
        let write = |tid: u32, text: &str| {
            let dir = root.join(format!("proc/7/task/{tid}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("schedstat"), text).unwrap();
        };
        let process = |start| Process {
            start_time_ticks: Some(start),
            ..Process::default()
        };
        let mut processes = HashMap::from([(7, process(1)), (8, process(1))]);
        let mut reader = SchedulingReader::with_root(&root);
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);

        write(7, "5 1000000000 100\n");
        write(9, "5 9000000000 900\n");
        assert_eq!(reader.sample(&processes, at(0)), None);
        // 7 went on, 9 is another thread now, 10 is new
        write(7, "9 2000000000 300\n");
        write(9, "1 500000000 40\n");
        write(10, "1 500000000 60\n");
        let found = reader.sample(&processes, at(2)).unwrap();
        let expected = TaskScheduling {
            runs_per_second: 150.,
            waiting: 1.,
        };
        assert_eq!(found, HashMap::from([(7, expected)]));

        // Another process with the same PID has no previous sample
        processes.insert(7, process(2));
        assert_eq!(reader.sample(&processes, at(3)), Some(HashMap::new()));
        reader.reset();
        assert_eq!(reader.sample(&processes, at(4)), None);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
