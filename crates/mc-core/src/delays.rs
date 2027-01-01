/* Copyright 2026 Mission Center Developers
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

//! Delays: how much of the time the system and each program waited for a CPU, for memory and for
//! a disk, now and over the last samples.

use std::collections::{HashMap, VecDeque};

use mc_magpie::Readings;
use mc_magpie::delays::{DelaySample, Delays, Waited, unit_of};

/// Samples kept for each program
pub const DELAY_HISTORY: usize = 60;

/// Parts of the time, 0 to 1.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Share {
    /// Something waited
    pub some: f64,
    /// Nothing could run because everything waited
    pub full: Option<f64>,
}

impl Share {
    fn between(last: Option<Waited>, now: Option<Waited>, elapsed_us: f64) -> Option<Self> {
        let (last, now) = (last?, now?);
        let share = |last: u64, now: u64| {
            // A lower count is another group with the same name
            Some((now.checked_sub(last)? as f64 / elapsed_us).min(1.))
        };
        Some(Self {
            some: share(last.some_us, now.some_us)?,
            full: last
                .full_us
                .zip(now.full_us)
                .and_then(|(last, now)| share(last, now)),
        })
    }
}

/// For a CPU, for memory, for a disk; `None`: not known.
pub type Shares = [Option<Share>; 3];

fn shares(last: &Delays, now: &Delays, elapsed_us: f64) -> Shares {
    std::array::from_fn(|i| Share::between(last[i], now[i], elapsed_us))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnitName {
    Known(String),
    /// A desktop that starts its programs without units of their own: they all share this one
    Session,
}

#[derive(Debug)]
struct Unit {
    name: UnitName,
    /// The newest last, as many as `Delayed::seconds`
    samples: VecDeque<Shares>,
}

/// A program and its waits.
#[derive(Debug, Clone, PartialEq)]
pub struct Delayed<'a> {
    pub unit: &'a str,
    pub name: &'a UnitName,
    /// Over all the time that is kept: a program that ran for a part of it did not wait before
    pub average: Shares,
    pub samples: &'a VecDeque<Shares>,
}

#[derive(Debug, Default)]
pub struct DelayMeter {
    last: Option<DelaySample>,
    system: Shares,
    /// Length of each sample
    seconds: VecDeque<f64>,
    units: HashMap<String, Unit>,
}

impl DelayMeter {
    pub fn update(&mut self, readings: &Readings) {
        let Some(now) = &readings.delays else {
            *self = Self::default();
            return;
        };
        let last = self.last.replace(now.clone());
        let elapsed_us = last
            .as_ref()
            .map(|last| now.sampled_us.checked_sub(last.sampled_us));
        let elapsed_us = match elapsed_us {
            // The same reading again
            Some(Some(0)) => return,
            Some(Some(elapsed_us)) => elapsed_us as f64,
            // The first one, or of another reader
            None | Some(None) => {
                self.system = Shares::default();
                self.seconds.clear();
                self.units.clear();
                return;
            }
        };
        let Some(last) = last else { return };
        self.system = shares(&last.system, &now.system, elapsed_us);

        let (Some(before), Some(units)) = (&last.units, &now.units) else {
            // Programs are not read while the window is hidden; a minute with a hole in it would
            // mislead
            self.seconds.clear();
            self.units.clear();
            return;
        };
        self.seconds.push_back(elapsed_us / 1e6);
        if self.seconds.len() > DELAY_HISTORY {
            self.seconds.pop_front();
            for unit in self.units.values_mut() {
                unit.samples.pop_front();
            }
        }
        let length = self.seconds.len();
        for (path, name) in unit_names(readings) {
            let unit = self.units.entry(path.to_owned()).or_insert_with(|| Unit {
                name: UnitName::Session,
                samples: VecDeque::new(),
            });
            unit.name = name;
        }
        for (path, unit) in &mut self.units {
            let waits = before.get(path).zip(units.get(path));
            // Nothing is known from before a new one was there
            unit.samples.resize(length - 1, Shares::default());
            unit.samples.push_back(
                waits.map_or_else(Shares::default, |(last, now)| shares(last, now, elapsed_us)),
            );
        }
        // One that ended stays as long as its waits are shown
        self.units.retain(|path, unit| {
            units.contains_key(path) || unit.samples.iter().flatten().any(Option::is_some)
        });
    }

    /// The whole system in the last sample
    pub fn system(&self) -> &Shares {
        &self.system
    }

    /// Time that the averages cover, in seconds; 0 before the first one
    pub fn seconds(&self) -> f64 {
        self.seconds.iter().sum()
    }

    /// Whether the kernel reported waits of any program
    pub fn units_known(&self) -> bool {
        let mut samples = self.units.values().flat_map(|unit| &unit.samples);
        samples.any(|shares| shares.iter().any(Option::is_some))
    }

    /// Programs that waited for anything at least the `least` part of the time, the worst first.
    pub fn worst(&self, least: f64, count: usize) -> Vec<Delayed<'_>> {
        let highest = |average: &Shares| {
            let known = average.iter().flatten();
            known.fold(0_f64, |highest, share| highest.max(share.some))
        };
        let mut found: Vec<_> = self
            .units
            .iter()
            .map(|(path, unit)| Delayed {
                unit: path,
                name: &unit.name,
                average: self.average(&unit.samples),
                samples: &unit.samples,
            })
            .map(|delayed| (highest(&delayed.average), delayed))
            .filter(|(highest, _)| *highest >= least)
            .collect();
        found.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.unit.cmp(b.1.unit)));
        found.truncate(count);
        found.into_iter().map(|(_, delayed)| delayed).collect()
    }

    fn average(&self, samples: &VecDeque<Shares>) -> Shares {
        let seconds = self.seconds();
        std::array::from_fn(|i| {
            let known = || {
                let samples = samples.iter().zip(&self.seconds);
                samples.filter_map(|(shares, seconds)| Some((shares[i]?, seconds)))
            };
            known().next()?;
            let full = known().filter_map(|(share, seconds)| Some(share.full? * seconds));
            Some(Share {
                some: known().map(|(share, s)| share.some * s).sum::<f64>() / seconds,
                full: known()
                    .any(|(share, _)| share.full.is_some())
                    .then(|| full.sum::<f64>() / seconds),
            })
        })
    }
}

/// Names of all units with processes: the application, else the service, else the process that
/// started the others.
fn unit_names(readings: &Readings) -> HashMap<&str, UnitName> {
    let mut members: HashMap<&str, Vec<u32>> = HashMap::new();
    for (&pid, cgroup) in &readings.process_cgroups {
        if let Some(unit) = unit_of(cgroup) {
            members.entry(unit).or_default().push(pid);
        }
    }
    let mut apps: HashMap<u32, &str> = HashMap::new();
    for app in readings.running_apps.values() {
        apps.extend(app.pids.iter().map(|&pid| (pid, app.name.as_str())));
    }
    members
        .into_iter()
        .map(|(unit, pids)| (unit, unit_name(readings, &apps, unit, &pids)))
        .collect()
}

fn unit_name(readings: &Readings, apps: &HashMap<u32, &str>, unit: &str, pids: &[u32]) -> UnitName {
    let id = unit.rsplit('/').next().unwrap_or(unit);
    if id.starts_with("session-") && id.ends_with(".scope") {
        return UnitName::Session;
    }
    let mut names = pids.iter().filter_map(|pid| apps.get(pid));
    if let Some(name) = names.next()
        && names.all(|other| other == name)
    {
        return UnitName::Known((*name).to_owned());
    }
    // Desktops and D-Bus give units of programs long generated names
    let service = id
        .strip_suffix(".service")
        .filter(|id| !id.starts_with("app-") && !id.starts_with("dbus-:"))
        .map(|id| id.split('@').next().unwrap_or(id).to_owned());
    let first = || {
        let processes = pids.iter().filter_map(|pid| {
            let process = readings.running_processes.get(pid)?;
            let inside = pids.contains(&process.parent);
            Some((inside, process.start_time_ticks, *pid, &process.name))
        });
        processes.min().map(|(.., name)| name.clone())
    };
    UnitName::Known(service.or_else(first).unwrap_or_else(|| id.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mc_magpie::{App, Process};

    const A: &str = "/a.slice/app-a-1.scope";
    const B: &str = "/system.slice/b@1.service";

    /// Waits for a CPU and for a disk
    fn reading(seconds: u64, units: &[(&str, u64, u64)]) -> Readings {
        let waited = |some_us| {
            Some(Waited {
                some_us,
                full_us: Some(some_us / 2),
            })
        };
        let mut readings = Readings::new();
        readings.delays = Some(DelaySample {
            sampled_us: seconds * 1_000_000,
            system: [waited(seconds * 100_000), None, None],
            units: Some(
                units
                    .iter()
                    .map(|(unit, cpu, disk)| {
                        (unit.to_string(), [waited(*cpu), None, waited(*disk)])
                    })
                    .collect(),
            ),
        });
        for (pid, (unit, ..)) in units.iter().enumerate() {
            let pid = pid as u32 + 1;
            readings.process_cgroups.insert(pid, unit.to_string());
            let process = Process {
                pid,
                name: format!("process-{pid}"),
                ..Process::default()
            };
            readings.running_processes.insert(pid, process);
        }
        readings
    }

    #[test]
    fn waits_are_averaged_over_the_time_kept() {
        let mut meter = DelayMeter::default();
        meter.update(&reading(1, &[(A, 0, 0), (B, 0, 0)]));
        assert_eq!((meter.seconds(), meter.units_known()), (0., false));
        meter.update(&reading(2, &[(A, 500_000, 0), (B, 0, 100_000)]));
        assert_eq!(meter.system()[0].unwrap().some, 0.1);
        assert_eq!(meter.system()[1], None, "not reported is not zero");
        // Repeated: nothing is added
        meter.update(&reading(2, &[(A, 500_000, 0), (B, 0, 100_000)]));
        // `A` ended, its wait still counts; `B` waited twice as long in a sample of three seconds
        meter.update(&reading(5, &[(B, 0, 3_100_000)]));
        assert_eq!(meter.seconds(), 4.);
        let worst = meter.worst(0.01, 5);
        let found: Vec<_> = worst.iter().map(|d| (d.unit, d.average)).collect();
        let share = |some: f64| {
            Some(Share {
                some,
                full: Some(some / 2.),
            })
        };
        assert_eq!(found[0].0, B);
        assert_eq!(found[0].1[0], share(0.));
        assert_eq!(found[0].1[1], None);
        assert!((found[0].1[2].unwrap().some - 0.775).abs() < 1e-9);
        assert_eq!(found[1], (A, [share(0.125), None, share(0.)]));
        assert_eq!(meter.worst(0.01, 1).len(), 1);
        assert_eq!(meter.worst(0.5, 5).len(), 1);

        // Gone once its last wait is out of the history
        for second in 0..DELAY_HISTORY as u64 {
            meter.update(&reading(6 + second, &[(B, 0, 3_100_000)]));
        }
        assert_eq!(meter.seconds(), DELAY_HISTORY as f64);
        assert!(!meter.units.contains_key(A));
    }

    #[test]
    fn a_used_name_or_a_gap_starts_anew() {
        let mut meter = DelayMeter::default();
        meter.update(&reading(1, &[(A, 900_000, 0)]));
        meter.update(&reading(2, &[(A, 10, 0)]));
        assert_eq!(meter.units[A].samples[0][0], None, "another group");
        meter.update(&reading(3, &[(A, 20, 0)]));
        assert!(meter.units_known());

        let mut hidden = reading(4, &[]);
        hidden.delays.as_mut().unwrap().units = None;
        meter.update(&hidden);
        assert_eq!((meter.seconds(), meter.units.len()), (0., 0));
        assert!(meter.system()[0].is_some(), "the system goes on");
        meter.update(&reading(1, &[(A, 30, 0)]));
        assert_eq!(meter.system(), &Shares::default(), "another clock");
    }

    #[test]
    fn units_are_named_by_application_service_or_first_process() {
        let session = "/user.slice/user-1.slice/session-2.scope";
        let docker = "/system.slice/docker-0123.scope";
        let units = [A, B, session, docker].map(|unit| (unit, 0, 0));
        let mut readings = reading(1, &units);
        // A child in the same unit does not name it, even with a lower PID
        readings.running_processes.get_mut(&4).unwrap().parent = 9;
        readings.process_cgroups.insert(9, docker.into());
        let main = Process {
            pid: 9,
            name: "main".into(),
            ..Process::default()
        };
        readings.running_processes.insert(9, main);
        let app = |name: &str, pid| App {
            id: name.into(),
            name: name.into(),
            pids: vec![pid],
            ..Default::default()
        };
        readings
            .running_apps
            .insert("a".into(), app("Application", 1));
        readings
            .running_apps
            .insert("s".into(), app("In a session", 3));
        let names = unit_names(&readings);
        let known = |name: &str| UnitName::Known(name.into());
        assert_eq!(names[A], known("Application"));
        assert_eq!(names[B], known("b"));
        assert_eq!(names[session], UnitName::Session);
        assert_eq!(names[docker], known("main"));

        // Two applications in one unit: neither speaks for it
        readings.process_cgroups.insert(3, A.into());
        assert_eq!(unit_names(&readings)[A], known("process-1"));
    }
}
