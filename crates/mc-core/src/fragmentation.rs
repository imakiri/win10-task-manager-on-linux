/* Copyright 2026 Mission Center Developers
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

//! Free memory by the size of its contiguous blocks, and how often programs waited for memory.
//!
//! The kernel hands out memory in blocks of `page_size << order` bytes. A request is served from
//! one zone, so availability is computed per zone; sums over zones are for display only.
use mc_magpie::Memory;
use mc_magpie::magpie_types::memory::{MemoryEvents, MemoryZone};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

/// Lower bounds of the block size classes, in bytes; the first class takes everything smaller.
pub const CLASS_BOUNDS: [u64; 3] = [64 * KIB, MIB, 2 * MIB];
pub const CLASSES: usize = CLASS_BOUNDS.len() + 1;

/// Size class of a block, 0 (smallest) to `CLASSES - 1`.
pub fn block_class(block_bytes: u64) -> usize {
    CLASS_BOUNDS
        .iter()
        .take_while(|bound| block_bytes >= **bound)
        .count()
}

/// Free blocks of one zone or of a sum of zones; `[i]` counts blocks of `page_size << i` bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreeBlocks {
    pub page_size: u64,
    pub counts: Vec<u64>,
}

impl FreeBlocks {
    pub fn block_size(&self, order: usize) -> u64 {
        self.page_size.checked_shl(order as u32).unwrap_or(u64::MAX)
    }

    /// Bytes in free blocks of this order.
    pub fn bytes(&self, order: usize) -> u64 {
        self.counts
            .get(order)
            .map_or(0, |count| count.saturating_mul(self.block_size(order)))
    }

    pub fn free(&self) -> u64 {
        (0..self.counts.len()).fold(0, |sum, order| sum.saturating_add(self.bytes(order)))
    }

    /// Share of the free memory in blocks large enough for a request of `request` bytes, 0 to 1.
    /// `None` without free memory: there is nothing to take a share of.
    pub fn available_share(&self, request: u64) -> Option<f64> {
        let free = self.free();
        let large_enough = (0..self.counts.len())
            .filter(|&order| self.block_size(order) >= request)
            .fold(0_u64, |sum, order| sum.saturating_add(self.bytes(order)));
        (free > 0).then(|| large_enough as f64 / free as f64)
    }

    /// Bytes by [`block_class`].
    pub fn class_bytes(&self) -> [u64; CLASSES] {
        let mut classes = [0_u64; CLASSES];
        for order in 0..self.counts.len() {
            let class = &mut classes[block_class(self.block_size(order))];
            *class = class.saturating_add(self.bytes(order));
        }
        classes
    }
}

/// Splits `total` in the proportions of `parts`; the pieces add up to exactly `total`. `None`
/// when the proportions are unknown: all parts are zero, or their sum is beyond any real memory.
pub fn split_proportionally<const N: usize>(total: u64, parts: [u64; N]) -> Option<[u64; N]> {
    let sum: u128 = parts.iter().map(|&part| u128::from(part)).sum();
    if sum == 0 || sum > u64::MAX.into() {
        return None;
    }
    let mut before = 0_u128;
    let mut placed = 0_u64;
    Some(parts.map(|part| {
        before += u128::from(part);
        // At most `total`, as `before` is at most `sum`
        let end = (u128::from(total) * before / sum) as u64;
        let piece = end - placed;
        placed = end;
        piece
    }))
}

/// Page size of the snapshot; zones without one cannot be measured in bytes.
fn page_size(mem: &Memory) -> Option<u64> {
    mem.page_size.filter(|size| *size > 0)
}

/// The zones with memory in them now, in kernel order.
pub fn zones(mem: &Memory) -> Vec<(&MemoryZone, FreeBlocks)> {
    let Some(page_size) = page_size(mem) else {
        return vec![];
    };
    mem.zones
        .iter()
        .map(|zone| {
            let counts = zone.free_blocks.clone();
            (zone, FreeBlocks { page_size, counts })
        })
        .filter(|(_, blocks)| blocks.free() > 0)
        .collect()
}

/// Free blocks of all zones together. `None` when the kernel's list is not available.
pub fn all_zones(mem: &Memory) -> Option<FreeBlocks> {
    let page_size = page_size(mem)?;
    let orders = mem.zones.iter().map(|zone| zone.free_blocks.len()).max()?;
    let mut counts = vec![0_u64; orders];
    for zone in &mem.zones {
        for (sum, count) in counts.iter_mut().zip(&zone.free_blocks) {
            *sum = sum.saturating_add(*count);
        }
    }
    (orders > 0).then_some(FreeBlocks { page_size, counts })
}

/// Size of the huge page programs get from the kernel, 2 MiB if it does not say.
pub fn huge_page(mem: &Memory) -> u64 {
    Some(mem.hugepagesize)
        .filter(|size| *size > 0)
        .unwrap_or(2 * MIB)
}

/// "2%", but never "0%" while a part is available, nor "100%" while a part is not.
pub fn format_share(share: f64) -> String {
    let percent = share * 100.;
    if percent > 0. && percent < 1. {
        "<1%".into()
    } else if percent < 100. && percent > 99. {
        ">99%".into()
    } else {
        format!("{percent:.0}%")
    }
}

/// Changes per second between two samples. `None`: not reported, or the counter restarted.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EventRates {
    pub compact_stall: Option<f64>,
    pub allocstall: Option<f64>,
    pub thp_fault_fallback: Option<f64>,
    pub swap_in_bytes: Option<f64>,
    pub swap_out_bytes: Option<f64>,
    /// Files read again after they were dropped from the cache
    pub refault_bytes: Option<f64>,
    /// The part of them that was in active use when dropped
    pub refault_active_bytes: Option<f64>,
    /// Share of the time in which some / all runnable tasks waited for memory, 0 to 1
    pub pressure_some: Option<f64>,
    pub pressure_full: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sample {
    /// First sample, or no counters: nothing to compare with
    Unknown,
    /// The same reading again
    Repeated,
    Rates(EventRates),
}

/// Turns the counters since boot into rates over the time that really passed between snapshots.
#[derive(Debug, Default)]
pub struct EventMeter {
    last: Option<MemoryEvents>,
}

impl EventMeter {
    pub fn update(&mut self, mem: &Memory) -> Sample {
        let Some(now) = mem.events else {
            self.last = None;
            return Sample::Unknown;
        };
        let Some(last) = self.last.replace(now) else {
            return Sample::Unknown;
        };
        if now.sampled_us == last.sampled_us {
            return Sample::Repeated;
        }
        // The backend was restarted: its clock began anew
        let Some(elapsed_us) = now.sampled_us.checked_sub(last.sampled_us) else {
            return Sample::Unknown;
        };
        let per_us = |now: Option<u64>, last: Option<u64>| {
            Some(now?.checked_sub(last?)? as f64 / elapsed_us as f64)
        };
        let per_second = |now, last| Some(per_us(now, last)? * 1e6);
        let bytes = |now, last| Some(per_second(now, last)? * page_size(mem)? as f64);
        let share = |now, last| Some(per_us(now, last)?.min(1.));
        Sample::Rates(EventRates {
            compact_stall: per_second(now.compact_stall, last.compact_stall),
            allocstall: per_second(now.allocstall, last.allocstall),
            thp_fault_fallback: per_second(now.thp_fault_fallback, last.thp_fault_fallback),
            swap_in_bytes: bytes(now.pswpin, last.pswpin),
            swap_out_bytes: bytes(now.pswpout, last.pswpout),
            refault_bytes: bytes(now.refault_file, last.refault_file),
            refault_active_bytes: bytes(now.refault_file_active, last.refault_file_active),
            pressure_some: share(now.pressure_some_us, last.pressure_some_us),
            pressure_full: share(now.pressure_full_us, last.pressure_full_us),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normal() -> FreeBlocks {
        FreeBlocks {
            page_size: 4096,
            // Zone Normal of a real machine
            counts: vec![
                14155, 20073, 37244, 37605, 28790, 18367, 9282, 2917, 136, 0, 0,
            ],
        }
    }

    #[test]
    fn available_share_counts_only_large_enough_blocks() {
        let blocks = normal();
        assert_eq!(blocks.available_share(4096), Some(1.));
        assert_eq!(blocks.available_share(2 * MIB), Some(0.));
        let one_mib = blocks.available_share(MIB).unwrap();
        let expected = (136. * MIB as f64) / blocks.free() as f64;
        assert!((one_mib - expected).abs() < 1e-12);
        // A request between two orders needs the larger block
        assert_eq!(blocks.available_share(MIB - 1), blocks.available_share(MIB));
        let empty = FreeBlocks {
            page_size: 4096,
            counts: vec![0; 11],
        };
        assert_eq!(empty.available_share(4096), None);
    }

    #[test]
    fn classes_follow_bytes_not_orders() {
        for page_size in [4 * KIB, 16 * KIB, 64 * KIB] {
            let blocks = FreeBlocks {
                page_size,
                counts: vec![1; 12],
            };
            let classes = blocks.class_bytes();
            assert_eq!(classes.iter().sum::<u64>(), blocks.free());
            assert_eq!(classes[2], MIB, "one block of 1 MiB, page {page_size}");
            let below_64k = blocks.free() as f64 * (1. - blocks.available_share(64 * KIB).unwrap());
            assert_eq!(classes[0], below_64k.round() as u64);
        }
    }

    #[test]
    fn split_adds_up_and_needs_proportions() {
        assert_eq!(split_proportionally(100, [1, 1, 1]), Some([33, 33, 34]));
        assert_eq!(split_proportionally(100, [0, 5, 0]), Some([0, 100, 0]));
        assert_eq!(split_proportionally(100, [0, 0]), None);
        assert_eq!(split_proportionally(1, [u64::MAX; 2]), None);
        let huge = split_proportionally(u64::MAX, [u64::MAX / 4; 4]).unwrap();
        assert_eq!(
            huge.iter().map(|v| u128::from(*v)).sum::<u128>(),
            u64::MAX.into()
        );
    }

    #[test]
    fn zones_are_summed_for_display_and_empty_ones_left_out() {
        let zone = |name: &str, free_blocks: &[u64]| MemoryZone {
            node: 0,
            name: name.into(),
            free_blocks: free_blocks.to_vec(),
        };
        let mut mem = Memory {
            zones: vec![
                zone("DMA", &[0, 0]),
                zone("DMA32", &[1, 2]),
                zone("Normal", &[3, 4, 5]),
            ],
            ..Default::default()
        };
        assert_eq!(all_zones(&mem), None, "no page size");
        mem.page_size = Some(4096);
        assert_eq!(all_zones(&mem).unwrap().counts, [4, 6, 5]);
        let names: Vec<_> = zones(&mem).iter().map(|(z, _)| z.name.clone()).collect();
        assert_eq!(names, ["DMA32", "Normal"]);
        mem.zones.clear();
        assert_eq!(all_zones(&mem), None);
    }

    #[test]
    fn shares_near_the_ends_are_not_rounded_away() {
        for (share, text) in [
            (0., "0%"),
            (0.004, "<1%"),
            (0.237, "24%"),
            (0.982, "98%"),
            (0.996, ">99%"),
            (1., "100%"),
        ] {
            assert_eq!(format_share(share), text);
        }
    }

    #[test]
    fn rates_use_the_time_between_samples_and_never_invent_zeros() {
        let mem = |sampled_us, stalls: Option<u64>, swapped, waited| Memory {
            page_size: Some(4096),
            events: Some(MemoryEvents {
                sampled_us,
                compact_stall: stalls,
                pswpout: Some(swapped),
                refault_file: Some(swapped * 2),
                pressure_some_us: Some(waited),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut meter = EventMeter::default();
        assert_eq!(meter.update(&mem(0, Some(10), 0, 0)), Sample::Unknown);
        // Two seconds, whatever the update speed is
        let Sample::Rates(rates) = meter.update(&mem(2_000_000, Some(30), 512, 500_000)) else {
            panic!("rates expected");
        };
        assert_eq!(rates.compact_stall, Some(10.));
        assert_eq!(rates.swap_out_bytes, Some(MIB as f64));
        assert_eq!(rates.refault_bytes, Some(2. * MIB as f64));
        assert_eq!(rates.refault_active_bytes, None, "not reported");
        assert_eq!(rates.pressure_some, Some(0.25));
        assert_eq!(rates.allocstall, None, "not reported");
        assert_eq!(
            meter.update(&mem(2_000_000, Some(30), 512, 500_000)),
            Sample::Repeated
        );
        let Sample::Rates(rates) = meter.update(&mem(3_000_000, Some(5), 512, 500_000)) else {
            panic!("rates expected");
        };
        assert_eq!(rates.compact_stall, None, "the counter went back");
        assert_eq!(rates.swap_out_bytes, Some(0.));
        assert_eq!(meter.update(&mem(1, Some(6), 512, 0)), Sample::Unknown);
        assert_eq!(meter.update(&Memory::default()), Sample::Unknown);
    }
}
