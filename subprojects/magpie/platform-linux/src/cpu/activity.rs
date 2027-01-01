/* src/cpu/activity.rs
 *
 * Copyright 2026 Mission Center Developers
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License
 * along with this program.  If not, see <http://www.gnu.org/licenses/>.
 *
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

//! Interrupts and scheduling, from files every user may read.

use std::collections::HashMap;
use std::path::Path;

use magpie_platform::cpu::{CpuActivity, CpuTicks, InterruptKind, InterruptSource};

use crate::counters::{monotonic_us, parse_pressure};

#[derive(Default)]
pub struct Reader {
    /// Class by PCI address; `None` when sysfs does not tell
    pci_classes: HashMap<String, Option<u32>>,
}

impl Reader {
    /// `proc_stat` was read just now.
    pub fn read(&mut self, proc_stat: &str) -> CpuActivity {
        let read = |path: &str| {
            std::fs::read_to_string(path)
                .inspect_err(|e| log::debug!("Failed to read `{path}`: {e}"))
                .unwrap_or_default()
        };
        let mut activity = CpuActivity {
            sampled_us: monotonic_us(),
            pressure_some_us: parse_pressure(&read("/proc/pressure/cpu")).0,
            ..Default::default()
        };
        parse_interrupts(&read("/proc/interrupts"), &mut activity);
        parse_stat(proc_stat, &mut activity);
        parse_schedstat(&read("/proc/schedstat"), &mut activity);
        parse_softirqs(&read("/proc/softirqs"), &mut activity);
        for source in &mut activity.sources {
            let Some(address) = &source.pci_address else {
                continue;
            };
            if !self.pci_classes.contains_key(address) {
                let device = Path::new("/sys/bus/pci/devices").join(address);
                self.pci_classes
                    .insert(address.clone(), read_class(&device.join("class")));
            }
            source.pci_class = self.pci_classes[address];
        }
        activity
    }
}

fn read_class(path: &Path) -> Option<u32> {
    let class = std::fs::read_to_string(path).ok()?;
    u32::from_str_radix(class.trim().strip_prefix("0x")?, 16).ok()
}

/// `activity.cpus` is known already.
fn parse_stat(stat: &str, activity: &mut CpuActivity) {
    let mut by_cpu = HashMap::new();
    for line in stat.lines() {
        let mut fields = line.split_whitespace();
        match fields.next() {
            // user nice system idle iowait irq softirq steal; guest is a part of user
            Some("cpu") => {
                let ticks: Vec<u64> = fields.take(8).map_while(|v| v.parse().ok()).collect();
                activity.irq_ticks = ticks.get(5).copied();
                activity.softirq_ticks = ticks.get(6).copied();
                activity.total_ticks = (ticks.len() >= 7).then(|| ticks.iter().sum());
            }
            Some("ctxt") => {
                activity.context_switches = fields.next().and_then(|v| v.parse().ok());
            }
            Some(name) => {
                let Some(id) = name
                    .strip_prefix("cpu")
                    .and_then(|id| id.parse::<u32>().ok())
                else {
                    continue;
                };
                let ticks: Vec<u64> = fields.take(8).map_while(|v| v.parse().ok()).collect();
                if let &[user, nice, system, _, io_wait, irq, softirq, ..] = ticks.as_slice() {
                    let ticks = CpuTicks {
                        programs: user + nice,
                        kernel: system,
                        interrupts: irq + softirq,
                        io_wait,
                        total: ticks.iter().sum(),
                    };
                    by_cpu.insert(id, ticks);
                }
            }
            None => (),
        }
    }
    let ticks: Option<Vec<_>> = activity.cpus.iter().map(|id| by_cpu.remove(id)).collect();
    activity.ticks = ticks.unwrap_or_default();
}

/// The last three of the nine numbers of a CPU: time tasks ran, time they waited while ready to
/// run (both in ns), number of timeslices. They are kept also with `kernel.sched_schedstats=0`.
fn parse_schedstat(schedstat: &str, activity: &mut CpuActivity) {
    for line in schedstat.lines().filter(|line| line.starts_with("cpu")) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let number = |i: usize| fields.get(i)?.parse::<u64>().ok();
        let (Some(run_delay), Some(timeslices)) = (number(8), number(9)) else {
            continue;
        };
        *activity.run_delay_ns.get_or_insert(0) += run_delay;
        *activity.timeslices.get_or_insert(0) += timeslices;
    }
}

/// Ids in the header of /proc/interrupts and /proc/softirqs: offline CPUs leave gaps.
fn parse_header(line: Option<&str>) -> Vec<u32> {
    line.unwrap_or_default()
        .split_whitespace()
        .filter_map(|cpu| cpu.strip_prefix("CPU")?.parse().ok())
        .collect()
}

/// `  85:   9568   0   IR-PCI-MSIX-0000:07:00.0   0-edge      nvme1q0` for a device,
/// ` LOC:   81345862   81345861   Local timer interrupts` for the kernel's own ones.
fn parse_interrupts(interrupts: &str, activity: &mut CpuActivity) {
    let mut lines = interrupts.lines();
    activity.cpus = parse_header(lines.next());
    let cpus = activity.cpus.len();
    // All interrupts of one PCI device together: disks and network cards have one per queue
    let mut devices: HashMap<String, usize> = HashMap::new();
    let mut names: Vec<Vec<String>> = vec![];
    for line in lines {
        let Some((id, rest)) = line.split_once(':') else {
            continue;
        };
        let id = id.trim();
        let mut per_cpu = Vec::with_capacity(cpus);
        let mut rest = rest.trim_start();
        while per_cpu.len() < cpus {
            let (field, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            let Ok(count) = field.parse::<u64>() else {
                break;
            };
            per_cpu.push(count);
            rest = after.trim_start();
        }
        // ERR and MIS have one number for the whole machine
        if cpus == 0 || per_cpu.len() < cpus || per_cpu.iter().all(|count| *count == 0) {
            continue;
        }
        let rest = rest.trim_end();
        let is_device = id.bytes().all(|b| b.is_ascii_digit());
        let (kind, name, pci_address) = if is_device {
            let (chip, name) = split_description(rest);
            let name = name.map_or_else(|| format!("IRQ {id}"), str::to_owned);
            (InterruptKind::Device, name, pci_address(chip))
        } else {
            let name = if rest.is_empty() { id } else { rest };
            (InterruptKind::Kernel, name.to_owned(), None)
        };
        if let Some(address) = &pci_address {
            if let Some(&index) = devices.get(address) {
                let source = &mut activity.sources[index];
                for (sum, count) in source.per_cpu.iter_mut().zip(per_cpu) {
                    *sum = sum.saturating_add(count);
                }
                names[index].push(name);
                continue;
            }
            devices.insert(address.clone(), activity.sources.len());
        }
        names.push(vec![name]);
        activity.sources.push(InterruptSource {
            kind: kind as i32,
            // The number of the first queue changes when an earlier one wakes up, the address stays
            id: pci_address.clone().unwrap_or_else(|| id.to_owned()),
            name: String::new(),
            pci_address,
            pci_class: None,
            per_cpu,
        });
    }
    for (source, names) in activity.sources.iter_mut().zip(&names) {
        source.name = common_name(names);
    }
}

/// Chip with the interrupt's number there, and the names of the drivers, if any. The columns are
/// at least two spaces apart; names have single spaces (`PCIe PME, PCIe bwctrl`).
fn split_description(description: &str) -> (&str, Option<&str>) {
    let Some((chip, name)) = description.rsplit_once("  ") else {
        return (description, None);
    };
    // `10-edge`, `27 Level`, `10`: the number in the chip, so there is no driver
    let mut words = name.split_whitespace();
    let number = words.next().is_none_or(|word| {
        let digits = word.trim_start_matches(|c: char| c.is_ascii_digit());
        digits.len() < word.len() && (digits.is_empty() || digits.starts_with('-'))
    });
    if number && words.all(|word| ["Level", "Edge"].contains(&word)) {
        (description, None)
    } else {
        (chip, Some(name))
    }
}

/// `0000:07:00.0` of `IR-PCI-MSIX-0000:07:00.0   10-edge`.
fn pci_address(chip: &str) -> Option<String> {
    let address = chip.split_whitespace().next()?.rsplit('-').next()?;
    let (bus, function) = address.rsplit_once('.')?;
    let hex = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_hexdigit());
    (bus.split(':').count() == 3 && bus.split(':').all(hex) && hex(function))
        .then(|| address.to_owned())
}

/// What the names of one device's interrupts share: `nvme1` of `nvme1q0`, `nvme1q1`, ...
fn common_name(names: &[String]) -> String {
    let Some((first, others)) = names.split_first() else {
        return String::new();
    };
    // `ahci[0000:11:00.0]`: the address is known apart
    let first = first.split('[').next().unwrap_or(first);
    if others.is_empty() {
        return first.to_owned();
    }
    let length = others.iter().fold(first.len(), |length, other| {
        let same = first
            .char_indices()
            .zip(other.chars())
            .take_while(|((at, a), b)| *at < length && a == b)
            .last();
        same.map_or(0, |((at, a), _)| at + a.len_utf8())
    });
    let shared = first[..length].trim_end_matches(['-', '_', ':', '.', '@', ' ']);
    // The `q` of a queue number
    let shared = shared
        .strip_suffix('q')
        .filter(|name| name.ends_with(|c: char| c.is_ascii_digit()))
        .unwrap_or(shared);
    if shared.is_empty() { first } else { shared }.to_owned()
}

/// `      NET_RX:   12   34`, with a column for every CPU that could be there.
fn parse_softirqs(softirqs: &str, activity: &mut CpuActivity) {
    let mut lines = softirqs.lines();
    let possible = parse_header(lines.next());
    let columns: Option<Vec<usize>> = activity
        .cpus
        .iter()
        .map(|cpu| possible.iter().position(|id| id == cpu))
        .collect();
    let Some(columns) = columns.filter(|columns| !columns.is_empty()) else {
        return;
    };
    for line in lines {
        let Some((name, counts)) = line.split_once(':') else {
            continue;
        };
        let counts: Vec<u64> = counts
            .split_whitespace()
            .map_while(|v| v.parse().ok())
            .collect();
        let per_cpu: Option<Vec<u64>> = columns.iter().map(|&i| counts.get(i).copied()).collect();
        let Some(per_cpu) = per_cpu.filter(|counts| counts.iter().any(|count| *count > 0)) else {
            continue;
        };
        activity.sources.push(InterruptSource {
            kind: InterruptKind::Deferred as i32,
            id: name.trim().to_owned(),
            name: name.trim().to_owned(),
            pci_address: None,
            pci_class: None,
            per_cpu,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources(interrupts: &str) -> Vec<(String, String, Vec<u64>)> {
        let mut activity = CpuActivity::default();
        parse_interrupts(interrupts, &mut activity);
        let source = |s: InterruptSource| (s.id, s.name, s.per_cpu);
        activity.sources.into_iter().map(source).collect()
    }

    fn row(id: &str, name: &str, per_cpu: &[u64]) -> (String, String, Vec<u64>) {
        (id.into(), name.into(), per_cpu.into())
    }

    #[test]
    fn interrupts_of_one_pci_device_are_one_source() {
        let found = sources(
            "            CPU0       CPU2       \n\
             \x20  1:          0          0  IR-IO-APIC                  1-edge      i8042\n\
             \x20 27:          0          3  amd_gpio                   10  ACPI:Event\n\
             \x20 30:         10          0  IR-PCI-MSI-0000:00:01.1     0-edge      PCIe PME, PCIe bwctrl\n\
             \x20 49:          7          0  IR-PCI-MSI-0000:11:00.0     0-edge      ahci[0000:11:00.0]\n\
             \x20 60:          5          0  IR-PCI-MSIX-0000:12:00.4    0-edge      xhci_hcd\n\
             \x20 76:          0          6  IR-PCI-MSIX-0000:10:00.0    0-edge      xhci_hcd\n\
             \x20 85:       9568          0  IR-PCI-MSIX-0000:07:00.0    0-edge      nvme1q0\n\
             \x20 86:          1          2  IR-PCI-MSIX-0000:07:00.0    1-edge      nvme1q1\n\
             \x20 87:          4          0  IR-PCI-MSIX-0000:07:00.0   10-edge      nvme1q10\n\
             \x20 90:          4          0  IR-PCI-MSIX-0000:08:00.0    0-edge\n\
             \x20NMI:          0          0  Non-maskable interrupts\n\
             \x20LOC:         20         30  Local timer interrupts\n\
             \x20ERR:          1\n",
        );
        assert_eq!(
            found,
            [
                row("27", "ACPI:Event", &[0, 3]),
                row("0000:00:01.1", "PCIe PME, PCIe bwctrl", &[10, 0]),
                row("0000:11:00.0", "ahci", &[7, 0]),
                row("0000:12:00.4", "xhci_hcd", &[5, 0]),
                row("0000:10:00.0", "xhci_hcd", &[0, 6]),
                row("0000:07:00.0", "nvme1", &[9573, 2]),
                row("0000:08:00.0", "IRQ 90", &[4, 0]),
                row("LOC", "Local timer interrupts", &[20, 30]),
            ]
        );
    }

    #[test]
    fn arm_rows_have_the_trigger_apart() {
        let found = sources(
            "           CPU0       CPU1\n\
             \x2011:     217416     190543     GICv3  27 Level     arch_timer\n\
             \x2013:          5          0     GICv3  28 Level\n\
             IPI0:       100        200       Rescheduling interrupts\n",
        );
        assert_eq!(
            found,
            [
                row("11", "arch_timer", &[217416, 190543]),
                row("13", "IRQ 13", &[5, 0]),
                row("IPI0", "Rescheduling interrupts", &[100, 200]),
            ]
        );
    }

    #[test]
    fn names_keep_what_the_queues_share() {
        let common =
            |names: &[&str]| common_name(&names.iter().map(|n| n.to_string()).collect::<Vec<_>>());
        assert_eq!(common(&["eth0-rx-0", "eth0-tx-0"]), "eth0");
        assert_eq!(common(&["eth0", "eth0-TxRx-0", "eth0-TxRx-1"]), "eth0");
        assert_eq!(
            common(&["iwlwifi:default_queue", "iwlwifi:queue_1"]),
            "iwlwifi"
        );
        assert_eq!(common(&["nvme0q0", "nvme0q1"]), "nvme0");
        assert_eq!(common(&["abc", "xyz"]), "abc");
        assert_eq!(common(&["snd_hda_intel:card1"]), "snd_hda_intel:card1");
    }

    #[test]
    fn softirqs_follow_the_online_cpus() {
        let mut activity = CpuActivity {
            cpus: vec![0, 2],
            ..Default::default()
        };
        let text = "                    CPU0       CPU1       CPU2       CPU3\n\
                    \x20         HI:          0          9          0          0\n\
                    \x20     NET_RX:          1          2          3          4\n";
        parse_softirqs(text, &mut activity);
        assert_eq!(activity.sources.len(), 1);
        assert_eq!(activity.sources[0].id, "NET_RX");
        assert_eq!(activity.sources[0].per_cpu, [1, 3]);
        // A CPU the file does not know: no column may be taken for another
        activity.cpus.push(7);
        activity.sources.clear();
        parse_softirqs(text, &mut activity);
        assert!(activity.sources.is_empty());
    }

    #[test]
    fn totals_are_unknown_until_the_kernel_reports_them() {
        let mut activity = CpuActivity::default();
        parse_stat("", &mut activity);
        parse_schedstat("", &mut activity);
        assert_eq!(activity, CpuActivity::default());
        parse_stat(
            "cpu  100 1 20 800 10 5 4 2 50 0\ncpu0 1 2 3 4 5 6 7 8 9 0\nintr 5 1\nctxt 77\n",
            &mut activity,
        );
        assert_eq!(activity.irq_ticks, Some(5));
        assert_eq!(activity.softirq_ticks, Some(4));
        assert_eq!(activity.total_ticks, Some(942));
        assert_eq!(activity.context_switches, Some(77));
        assert!(activity.ticks.is_empty(), "no CPUs to match with");
        activity.cpus = vec![2, 0];
        let stat = "cpu 9 9 9 9 9 9 9 9\ncpu0 1 2 3 4 5 6 7 8 9 0\ncpu2 10 0 5 85 0 0 0 0 0 0\n";
        parse_stat(stat, &mut activity);
        let ticks = |programs, kernel, interrupts, io_wait, total| CpuTicks {
            programs,
            kernel,
            interrupts,
            io_wait,
            total,
        };
        assert_eq!(
            activity.ticks,
            [ticks(10, 5, 0, 0, 100), ticks(3, 3, 13, 5, 36)]
        );
        activity.cpus.push(7);
        parse_stat(stat, &mut activity);
        assert!(activity.ticks.is_empty(), "a CPU without ticks");
        parse_schedstat(
            "version 17\ntimestamp 1\ncpu0 0 0 0 0 0 0 500 30 4\ndomain0 MC 1 2 3\n\
             cpu1 0 0 0 0 0 0 600 70 6\n",
            &mut activity,
        );
        assert_eq!(activity.run_delay_ns, Some(100));
        assert_eq!(activity.timeslices, Some(10));
    }
}
