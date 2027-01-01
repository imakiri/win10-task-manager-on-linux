/* Copyright 2026 Mission Center Developers
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

//! Interrupts and scheduling per second, from the counters since boot.
use std::collections::HashMap;

use mc_magpie::Cpu;
use mc_magpie::magpie_types::cpu::{CpuActivity, CpuTicks};

/// What a CPU spent its time on, shares from 0 to 1; the rest it was idle.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CoreTime {
    pub programs: f64,
    pub kernel: f64,
    pub interrupts: f64,
    pub io_wait: f64,
}

impl CoreTime {
    /// `None` when the clock did not move. Counters that went back (the kernel corrects `io_wait`)
    /// count as unchanged.
    fn between(last: &CpuTicks, now: &CpuTicks) -> Option<Self> {
        let total = now
            .total
            .checked_sub(last.total)
            .filter(|total| *total > 0)?;
        let share = |now: u64, last: u64| (now.saturating_sub(last) as f64 / total as f64).min(1.);
        Some(Self {
            programs: share(now.programs, last.programs),
            kernel: share(now.kernel, last.kernel),
            interrupts: share(now.interrupts, last.interrupts),
            io_wait: share(now.io_wait, last.io_wait),
        })
    }
}

/// Changes between two samples. `None`: not reported, or the counter restarted.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CpuRates {
    /// Interrupts per second of each source on each CPU, in the order of `CpuActivity::sources`
    pub sources: Vec<Option<Vec<f64>>>,
    /// In the order of `CpuActivity::cpus`; empty when not reported
    pub cores: Vec<CoreTime>,
    pub context_switches: Option<f64>,
    /// Tasks that were ready and waited for a CPU, on average over the interval
    pub waiting_tasks: Option<f64>,
    /// How long a task waited before it got a CPU, on average, in seconds
    pub wait_per_run: Option<f64>,
    /// Share of the CPU time spent on interrupts and on the work they leave for later, 0 to 1
    pub irq_time: Option<f64>,
    pub softirq_time: Option<f64>,
    /// Share of the time in which at least one task waited for a CPU, 0 to 1
    pub pressure_some: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CpuSample {
    /// First sample, no counters or other CPUs than before: nothing to compare with
    Unknown,
    /// The same reading again
    Repeated,
    Rates(CpuRates),
}

/// Turns the counters into rates over the time that really passed between snapshots.
#[derive(Debug, Default)]
pub struct CpuMeter {
    last: Option<CpuActivity>,
}

impl CpuMeter {
    pub fn update(&mut self, cpu: &Cpu) -> CpuSample {
        let Some(now) = &cpu.activity else {
            self.last = None;
            return CpuSample::Unknown;
        };
        let Some(last) = self.last.replace(now.clone()) else {
            return CpuSample::Unknown;
        };
        if now.sampled_us == last.sampled_us {
            return CpuSample::Repeated;
        }
        // The backend was restarted, or a CPU went on- or offline and took its counters along
        let elapsed_us = now.sampled_us.checked_sub(last.sampled_us);
        let Some(elapsed_us) = elapsed_us.filter(|_| now.cpus == last.cpus) else {
            return CpuSample::Unknown;
        };
        let elapsed_us = elapsed_us as f64;
        let change = |now: Option<u64>, last: Option<u64>| Some(now?.checked_sub(last?)? as f64);
        let ratio = |part: Option<f64>, whole: Option<f64>| {
            let whole = whole.filter(|whole| *whole > 0.)?;
            Some(part? / whole)
        };

        let before: HashMap<_, _> = last
            .sources
            .iter()
            .map(|source| ((source.kind, source.id.as_str()), &source.per_cpu))
            .collect();
        let sources = now.sources.iter().map(|source| {
            // A source that was not there had not fired yet
            let before = before.get(&(source.kind, source.id.as_str()));
            let rate = |(cpu, count): (usize, &u64)| {
                let before = before.map_or(0, |counts| counts.get(cpu).copied().unwrap_or(0));
                Some(count.checked_sub(before)? as f64 * 1e6 / elapsed_us)
            };
            source.per_cpu.iter().enumerate().map(rate).collect()
        });

        let cores: Option<Vec<_>> = if now.ticks.len() == last.ticks.len() {
            let pairs = last.ticks.iter().zip(&now.ticks);
            pairs
                .map(|(last, now)| CoreTime::between(last, now))
                .collect()
        } else {
            None
        };

        let run_delay_ns = change(now.run_delay_ns, last.run_delay_ns);
        let ticks = change(now.total_ticks, last.total_ticks);
        CpuSample::Rates(CpuRates {
            sources: sources.collect(),
            cores: cores.unwrap_or_default(),
            context_switches: change(now.context_switches, last.context_switches)
                .map(|switches| switches * 1e6 / elapsed_us),
            waiting_tasks: run_delay_ns.map(|delay| delay / 1e3 / elapsed_us),
            wait_per_run: ratio(run_delay_ns, change(now.timeslices, last.timeslices))
                .map(|delay| delay / 1e9),
            irq_time: ratio(change(now.irq_ticks, last.irq_ticks), ticks),
            softirq_time: ratio(change(now.softirq_ticks, last.softirq_ticks), ticks),
            pressure_some: change(now.pressure_some_us, last.pressure_some_us)
                .map(|waited| (waited / elapsed_us).min(1.)),
        })
    }
}

/// "0.4", "15", "1.1k", "26k", "1.2M": short enough for a cell. "0" only for nothing at all.
pub fn format_rate(rate: f64) -> String {
    match rate {
        r if r <= 0. => "0".into(),
        r if r < 0.1 => "<0.1".into(),
        r if r < 0.95 => format!("{r:.1}"),
        r if r < 999.5 => format!("{r:.0}"),
        r if r < 9_950. => format!("{:.1}k", r / 1e3),
        r if r < 999_500. => format!("{:.0}k", r / 1e3),
        r => format!("{:.1}M", r / 1e6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mc_magpie::magpie_types::cpu::InterruptSource;

    fn cpu(sampled_us: u64, cpus: &[u32], sources: &[(&str, &[u64])]) -> Cpu {
        let sources = sources.iter().map(|(id, per_cpu)| InterruptSource {
            id: id.to_string(),
            per_cpu: per_cpu.to_vec(),
            ..Default::default()
        });
        Cpu {
            activity: Some(CpuActivity {
                sampled_us,
                cpus: cpus.to_vec(),
                sources: sources.collect(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn rates(meter: &mut CpuMeter, cpu: &Cpu) -> CpuRates {
        match meter.update(cpu) {
            CpuSample::Rates(rates) => rates,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn sources_are_matched_by_id_and_restarted_ones_are_unknown() {
        let mut meter = CpuMeter::default();
        let first = cpu(0, &[0, 1], &[("a", &[10, 0]), ("b", &[5, 5])]);
        assert_eq!(meter.update(&first), CpuSample::Unknown);
        assert_eq!(meter.update(&first), CpuSample::Repeated);
        // Two seconds later "b" has restarted and "c" has fired for the first time
        let second = cpu(
            2_000_000,
            &[0, 1],
            &[("c", &[0, 4]), ("a", &[30, 1]), ("b", &[1, 5])],
        );
        let found = rates(&mut meter, &second);
        assert_eq!(
            found.sources,
            [Some(vec![0., 2.]), Some(vec![10., 0.5]), None]
        );
        assert_eq!(found.context_switches, None, "not reported is not zero");
    }

    #[test]
    fn other_cpus_or_an_earlier_clock_start_anew() {
        let mut meter = CpuMeter::default();
        meter.update(&cpu(5, &[0, 1], &[("a", &[1, 1])]));
        assert_eq!(
            meter.update(&cpu(9, &[0, 2], &[("a", &[2, 2])])),
            CpuSample::Unknown
        );
        assert_eq!(
            meter.update(&cpu(3, &[0, 2], &[("a", &[3, 3])])),
            CpuSample::Unknown
        );
        assert_eq!(meter.update(&Cpu::default()), CpuSample::Unknown);
    }

    #[test]
    fn waits_are_averages_over_the_interval() {
        let sample = |sampled_us, run_delay_ns, timeslices, irq, total| {
            let mut cpu = cpu(sampled_us, &[0], &[]);
            let activity = cpu.activity.as_mut().unwrap();
            activity.run_delay_ns = Some(run_delay_ns);
            activity.timeslices = Some(timeslices);
            activity.irq_ticks = Some(irq);
            activity.total_ticks = Some(total);
            cpu
        };
        let mut meter = CpuMeter::default();
        meter.update(&sample(0, 0, 0, 0, 0));
        // 3 s of waiting within 2 s: more than one task waited, in 1000 waits of 3 ms
        let found = rates(&mut meter, &sample(2_000_000, 3_000_000_000, 1000, 4, 200));
        assert_eq!(found.waiting_tasks, Some(1.5));
        assert_eq!(found.wait_per_run, Some(0.003));
        assert_eq!(found.irq_time, Some(0.02));
        // Nothing ran: there is no average
        let found = rates(&mut meter, &sample(4_000_000, 3_000_000_000, 1000, 4, 200));
        assert_eq!(found.waiting_tasks, Some(0.));
        assert_eq!((found.wait_per_run, found.irq_time), (None, None));
    }

    #[test]
    fn core_times_are_shares_of_the_interval() {
        let sample = |sampled_us, ticks: [u64; 5]| {
            let [programs, kernel, interrupts, io_wait, total] = ticks;
            let mut cpu = cpu(sampled_us, &[0], &[]);
            cpu.activity.as_mut().unwrap().ticks = vec![CpuTicks {
                programs,
                kernel,
                interrupts,
                io_wait,
                total,
            }];
            cpu
        };
        let mut meter = CpuMeter::default();
        meter.update(&sample(0, [100, 10, 1, 50, 1000]));
        // The kernel took back a part of the wait for the disk
        let found = rates(&mut meter, &sample(1_000_000, [150, 30, 2, 45, 1100]));
        let expected = CoreTime {
            programs: 0.5,
            kernel: 0.2,
            interrupts: 0.01,
            io_wait: 0.,
        };
        assert_eq!(found.cores, [expected]);
        let found = rates(&mut meter, &sample(1_000_001, [150, 30, 2, 45, 1100]));
        assert!(found.cores.is_empty(), "no tick in between");
    }

    #[test]
    fn rates_stay_short() {
        for (rate, text) in [
            (0., "0"),
            (0.01, "<0.1"),
            (0.4, "0.4"),
            (0.97, "1"),
            (775., "775"),
            (999.9, "1.0k"),
            (1100., "1.1k"),
            (26_400., "26k"),
            (1_240_000., "1.2M"),
        ] {
            assert_eq!(format_rate(rate), text);
        }
    }
}
