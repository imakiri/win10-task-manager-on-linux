/* Copyright 2026 Mission Center Developers
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

//! Time that programs spend waiting for a CPU, for memory and for a disk: pressure counters (PSI)
//! of the whole system and of the control group of each systemd unit. No privileges needed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// Files of the resources, in the order of `Delays`
const RESOURCES: [&str; 3] = ["cpu", "memory", "io"];

/// Time since boot, or since the group was made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Waited {
    /// At least one task waited
    pub some_us: u64,
    /// No task could run because all of them waited; older kernels do not report it for the CPU
    pub full_us: Option<u64>,
}

/// For a CPU, for memory, for a disk; `None`: not reported.
pub type Delays = [Option<Waited>; 3];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DelaySample {
    /// Clock of the reader
    pub sampled_us: u64,
    pub system: Delays,
    /// By the path of the unit's control group; `None` while processes are not collected and in
    /// Flatpak
    pub units: Option<HashMap<String, Delays>>,
}

/// The unit that `cgroup` belongs to: its first part that is not a slice or the manager of a
/// user's units. Groups that a program made for itself stay inside it.
pub fn unit_of(cgroup: &str) -> Option<&str> {
    if !cgroup.starts_with('/') || cgroup.split('/').any(|part| part == "..") {
        return None;
    }
    let mut end = 0;
    for part in cgroup[1..].split('/') {
        end += 1 + part.len();
        let manager = part.starts_with("user@") && part.ends_with(".service");
        if !part.is_empty() && !part.ends_with(".slice") && !manager {
            return Some(&cgroup[..end]);
        }
    }
    None
}

/// The averages in the same lines are not used: they can stay at 0.00 for a group that waits
/// briefly every second.
fn parse_pressure(text: &str) -> Option<Waited> {
    let total = |kind: &str| {
        let line = text.lines().find(|line| line.starts_with(kind))?;
        line.rsplit_once("total=")?.1.trim().parse().ok()
    };
    Some(Waited {
        some_us: total("some ")?,
        full_us: total("full "),
    })
}

pub struct DelayReader {
    root: PathBuf,
    start: Instant,
}

impl Default for DelayReader {
    fn default() -> Self {
        Self::with_root("/")
    }
}

impl DelayReader {
    /// `root` replaces `/` (tests).
    pub fn with_root(root: impl AsRef<Path>) -> Self {
        Self {
            root: root.as_ref().to_owned(),
            start: Instant::now(),
        }
    }

    /// `cgroups` of the processes, `None` if they are not known.
    pub fn sample(&self, cgroups: Option<&HashMap<u32, String>>) -> DelaySample {
        let read = |path: PathBuf| parse_pressure(&std::fs::read_to_string(path).ok()?);
        let units = cgroups.map(|cgroups| {
            let units: HashSet<&str> = cgroups.values().filter_map(|path| unit_of(path)).collect();
            let delays = |unit: &str| {
                let dir = self.root.join("sys/fs/cgroup").join(&unit[1..]);
                RESOURCES.map(|name| read(dir.join(format!("{name}.pressure"))))
            };
            units
                .into_iter()
                .map(|unit| (unit.to_owned(), delays(unit)))
                .collect()
        });
        DelaySample {
            sampled_us: self.start.elapsed().as_micros() as u64,
            system: RESOURCES.map(|name| read(self.root.join("proc/pressure").join(name))),
            units,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_unit_is_found_below_slices_and_user_managers() {
        let user = "/user.slice/user-1000.slice/user@1000.service";
        for (cgroup, unit) in [
            (
                format!("{user}/app.slice/a.slice/a-1.scope/tab(2).scope"),
                Some(format!("{user}/app.slice/a.slice/a-1.scope")),
            ),
            (
                format!("{user}/init.scope"),
                Some(format!("{user}/init.scope")),
            ),
            (
                "/system.slice/a.service/sub".into(),
                Some("/system.slice/a.service".into()),
            ),
            (
                "/user.slice/user-1000.slice/session-3.scope".into(),
                Some("/user.slice/user-1000.slice/session-3.scope".into()),
            ),
            // Tasks of the kernel, and a group outside the visible hierarchy
            ("/".into(), None),
            ("/system.slice".into(), None),
            ("/../../a.service".into(), None),
        ] {
            assert_eq!(unit_of(&cgroup).map(str::to_owned), unit, "{cgroup}");
        }
    }

    #[test]
    fn reads_the_system_and_each_unit_once() {
        let root = std::env::temp_dir().join(format!("mc-delays-{}", std::process::id()));
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let line =
            |kind, total| format!("{kind} avg10=0.00 avg60=0.10 avg300=0.00 total={total}\n");
        write("proc/pressure/cpu", &line("some", 7));
        write("proc/pressure/io", &(line("some", 9) + &line("full", 8)));
        write(
            "sys/fs/cgroup/a.slice/a.service/memory.pressure",
            &(line("some", 5) + &line("full", 4)),
        );
        write("sys/fs/cgroup/a.slice/a.service/cpu.pressure", "broken");

        let waited = |some_us, full_us| Some(Waited { some_us, full_us });
        let cgroups = HashMap::from([
            (1, "/a.slice/a.service".to_owned()),
            (2, "/a.slice/a.service/sub".to_owned()),
            (3, "/".to_owned()),
            // Ended since its processes were listed
            (4, "/b.service".to_owned()),
        ]);
        let reader = DelayReader::with_root(&root);
        let sample = reader.sample(Some(&cgroups));
        // Not reported is not zero
        assert_eq!(sample.system, [waited(7, None), None, waited(9, Some(8))]);
        let units = HashMap::from([
            (
                "/a.slice/a.service".to_owned(),
                [None, waited(5, Some(4)), None],
            ),
            ("/b.service".to_owned(), [None; 3]),
        ]);
        assert_eq!(sample.units, Some(units));
        assert_eq!(reader.sample(None).units, None);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
