/* crates/mc-ui/src/win10/memory.rs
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
//! Memory tab (own design, docs/win10-spec/spec.md, "Memory tab"): what RAM is taken by, how
//! fragmented the free part is, and whether programs wait for memory. The blocks are independent.

use std::collections::VecDeque;

use egui::{Align, Color32, Painter, Rect, Sense, Ui, pos2};
use mc_core::format::{DataType, to_human_readable_nice};
use mc_core::fragmentation::{
    self as frag, CLASS_BOUNDS, CLASSES, EventMeter, EventRates, FreeBlocks, Sample, format_share,
};
use mc_core::i18n::{i18n, i18n_f, n_};
use mc_core::memory::MemoryUsage;
use mc_graph::{DEFAULT_DATA_POINTS, Graph};
use mc_magpie::{Memory, Readings};

use super::blocks::{self, CachedMesh, frame, hover, rate_text, round_scale, time_share_text};
use super::paint::{self, Font};
use super::{listview, metrics as m, palette as pal, performance};
use crate::perf::UpdateEnv;

const HISTORY: usize = DEFAULT_DATA_POINTS as usize;
const KIB: u64 = 1024;
/// Request sizes of the zone table
const REQUESTS: [u64; 5] = [64 * KIB, 256 * KIB, 1024 * KIB, 2048 * KIB, 4096 * KIB];

struct ZoneRow {
    label: String,
    free: String,
    /// Share available for each request, with its text
    cells: Vec<(f64, String)>,
    tooltip: String,
}

struct Bar {
    size: String,
    value: String,
    bytes: u64,
    class: usize,
    tooltip: String,
}

struct Segment {
    bytes: u64,
    /// Free memory of this block size class
    class: Option<usize>,
    name: String,
    value: String,
    tooltip: String,
}

/// Texts and numbers of the last snapshot, rebuilt only with new data or another language.
#[derive(Default)]
struct Labels {
    total: String,
    stats: Vec<(String, String)>,
    segments: Vec<Segment>,
    legend: Vec<(usize, String)>,
    bars: Vec<Bar>,
    zones: Vec<ZoneRow>,
    facts: Vec<(String, String)>,
    graph_right: [String; 5],
    graph_tooltips: [String; 5],
    history_right: String,
    duration: String,
}

/// Free memory at one moment; `None` when the kernel's list was not available.
type FreeSample = Option<FreeBlocks>;

pub struct MemoryTab {
    scroll: listview::ListState,
    meter: EventMeter,
    rates: Option<EventRates>,
    /// Newest last
    history: VecDeque<FreeSample>,
    generation: u64,
    /// Compactions, reclaims, pressure, swap traffic
    graphs: [Graph; 5],
    labels: Labels,
    stack: CachedMesh,
    map: CachedMesh,
}

impl Default for MemoryTab {
    fn default() -> Self {
        let graph = |series| blocks::graph(series, pal::MEMORY);
        Self {
            scroll: Default::default(),
            meter: EventMeter::default(),
            rates: None,
            history: VecDeque::with_capacity(HISTORY),
            generation: 0,
            graphs: [graph(1), graph(1), graph(2), graph(2), graph(2)],
            labels: Labels::default(),
            stack: CachedMesh::default(),
            map: CachedMesh::default(),
        }
    }
}

fn size_text(bytes: u64) -> String {
    to_human_readable_nice(bytes as f32, &DataType::MemoryBytes)
}

/// Exact size of a block: "64 KiB", or "64K" on an axis.
fn block_text(bytes: u64, short: bool) -> String {
    let (value, unit) = if bytes >= 1 << 30 {
        (bytes >> 30, "G")
    } else if bytes >= 1 << 20 {
        (bytes >> 20, "M")
    } else {
        (bytes >> 10, "K")
    };
    if short {
        format!("{value}{unit}")
    } else {
        format!("{value} {unit}iB")
    }
}

fn class_text(class: usize) -> String {
    let bound = |i: usize| block_text(CLASS_BOUNDS[i], false);
    match class {
        0 => i18n_f(n_("below {}"), &[&bound(0)]),
        c if c == CLASSES - 1 => i18n_f(n_("{} and larger"), &[&bound(c - 1)]),
        c => i18n_f(n_("{} to {}"), &[&bound(c - 1), &bound(c)]),
    }
}

fn bytes_rate_text(rate: Option<f64>) -> String {
    rate.map_or_else(
        || i18n("Unknown"),
        |rate| to_human_readable_nice(rate as f32, &DataType::DriveBytesPerSecond),
    )
}

/// The less is available for a request, the warmer.
fn scarcity_heat(available: f64) -> Color32 {
    match available {
        s if s <= 0.2 => pal::HEAT_LEVELS[3],
        s if s <= 0.5 => pal::HEAT_LEVELS[2],
        s if s <= 0.8 => pal::HEAT_LEVELS[1],
        s if s <= 0.95 => pal::HEAT_LEVELS[0],
        s if s < 1. => pal::HEAT_LOW,
        _ => pal::HEAT_ZERO,
    }
}

impl MemoryTab {
    pub fn update(&mut self, readings: &Readings, env: &UpdateEnv) {
        let mem = &readings.mem_info;
        let free = frag::all_zones(mem);
        if !env.presentation_only {
            self.sample(mem, free.clone());
        }
        self.format(mem, free.as_ref(), env);
    }

    pub fn set_grid_offset(&mut self, offset: u32) {
        for graph in &mut self.graphs {
            graph.set_grid_offset(offset);
        }
    }

    fn sample(&mut self, mem: &Memory, free: FreeSample) {
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(free);
        self.generation = self.generation.wrapping_add(1);

        match self.meter.update(mem) {
            // The last rates still hold; the graphs move on with the other blocks
            Sample::Repeated => (),
            Sample::Unknown => self.rates = None,
            Sample::Rates(rates) => self.rates = Some(rates),
        }
        let r = self.rates.unwrap_or_default();
        let point = |value: Option<f64>, factor: f64| {
            vec![value.map_or(f32::NAN, |value| (value * factor) as f32)]
        };
        let [compactions, reclaims, pressure, swap, refaults] = &mut self.graphs;
        compactions.add_data_point(vec![point(r.compact_stall, 1.)]);
        reclaims.add_data_point(vec![point(r.allocstall, 1.)]);
        pressure.add_data_point(vec![
            point(r.pressure_some, 100.),
            point(r.pressure_full, 100.),
        ]);
        swap.add_data_point(vec![
            point(r.swap_in_bytes, 1.),
            point(r.swap_out_bytes, 1.),
        ]);
        refaults.add_data_point(vec![
            point(r.refault_bytes, 1.),
            point(r.refault_active_bytes, 1.),
        ]);
        for (graph, floor) in self.graphs.iter_mut().zip([10., 10., 10., 0., 0.]) {
            let max = blocks::graph_max(graph);
            let scale = if floor > 0. {
                round_scale(max, floor)
            } else {
                // Bytes: whole powers of two, at least 1 MiB/s
                (max.max(1.) as u64).next_power_of_two().max(1 << 20) as f64
            };
            graph.set_all_datasets_max_scale(scale as f32);
        }
        // The only percentage
        let scale = self.graphs[2].dataset_max_scale(0).min(100.);
        self.graphs[2].set_all_datasets_max_scale(scale);
    }

    fn format(&mut self, mem: &Memory, free: Option<&FreeBlocks>, env: &UpdateEnv) {
        let usage = MemoryUsage::from_memory(mem);
        let huge = frag::huge_page(mem);
        let huge_text = block_text(huge, false);
        let rates = self.rates.unwrap_or_default();
        let unknown = || i18n("Unknown");
        let history_right = size_text(self.history_scale());
        let l = &mut self.labels;
        l.history_right = history_right;
        l.duration.clone_from(&env.max_duration);
        l.total = size_text(usage.total);

        let available = free.and_then(|free| free.available_share(huge));
        l.stats = vec![
            (i18n("Free"), size_text(usage.free)),
            (
                i18n_f(n_("Free in blocks of {} or more"), &[&huge_text]),
                available.map_or_else(unknown, |share| {
                    size_text((usage.free as f64 * share).round() as u64)
                }),
            ),
            (
                i18n_f(n_("Available for a request of {}"), &[&huge_text]),
                available.map_or_else(unknown, format_share),
            ),
            (
                i18n("Time spent waiting for memory"),
                time_share_text(rates.pressure_some),
            ),
        ];

        // MemFree gives the size, the kernel's block list only the proportions: the two are
        // read at different moments and pages in per-CPU lists are in no block
        let classes =
            free.and_then(|free| frag::split_proportionally(usage.free, free.class_bytes()));
        l.segments = [
            (
                n_("Other"),
                usage.other,
                n_("Programs, the kernel and everything not listed separately."),
            ),
            (
                n_("Cache"),
                usage.cache,
                n_("Files kept in memory. The kernel can take most of it back at once."),
            ),
            (
                n_("Shared"),
                usage.shared,
                n_("Shared memory, including files in tmpfs."),
            ),
            (n_("Buff"), usage.buffers, n_("Buffers of block devices.")),
        ]
        .into_iter()
        .map(|(name, bytes, explanation)| {
            let (name, value) = (i18n(name), size_text(bytes));
            Segment {
                bytes,
                class: None,
                tooltip: format!("{name}: {value}\n\n{}", i18n(explanation)),
                name,
                value,
            }
        })
        .collect();
        l.legend.clear();
        match classes {
            Some(classes) => {
                for (class, bytes) in classes.into_iter().enumerate() {
                    let (name, value) = (class_text(class), size_text(bytes));
                    l.legend.push((class, format!("{name}: {value}")));
                    l.segments.push(Segment {
                        bytes,
                        class: Some(class),
                        tooltip: i18n_f(
                            n_("Free in blocks of {}: {}\n\nFree memory in total: {}"),
                            &[&name, &value, &l.stats[0].1],
                        ),
                        // Not "Free": that is all four classes together
                        name,
                        value,
                    });
                }
            }
            None => l.segments.push(Segment {
                bytes: usage.free,
                class: None,
                name: i18n("Free"),
                value: l.stats[0].1.clone(),
                tooltip: format!("{}: {}", i18n("Free"), l.stats[0].1),
            }),
        }

        l.bars = free.map_or_else(Vec::new, |free| {
            (0..free.counts.len())
                .map(|order| {
                    let (size, bytes) = (free.block_size(order), free.bytes(order));
                    Bar {
                        size: block_text(size, true),
                        value: if bytes == 0 {
                            "0".into()
                        } else {
                            short_size(bytes)
                        },
                        bytes,
                        class: frag::block_class(size),
                        tooltip: i18n_f(
                            n_("Free blocks of {}: {}\nTogether: {}"),
                            &[
                                &block_text(size, false),
                                &free.counts[order].to_string(),
                                &size_text(bytes),
                            ],
                        ),
                    }
                })
                .collect()
        });

        let zones = frag::zones(mem);
        let numa = mem.zones.iter().any(|zone| zone.node != mem.zones[0].node);
        l.zones = zones
            .iter()
            .map(|(zone, blocks)| {
                let label = if numa {
                    format!("{} · {}", zone.node, zone.name)
                } else {
                    zone.name.clone()
                };
                let cells: Vec<_> = REQUESTS
                    .iter()
                    .filter_map(|&request| {
                        let share = blocks.available_share(request)?;
                        Some((share, format_share(share)))
                    })
                    .collect();
                let mut tooltip = i18n_f(
                    n_("Zone {} of node {}. A request is served from one zone, so the zones do not add up."),
                    &[&zone.name, &zone.node.to_string()],
                );
                tooltip.push('\n');
                for (request, (_, share)) in REQUESTS.iter().zip(&cells) {
                    tooltip.push('\n');
                    tooltip.push_str(&i18n_f(
                        n_("{} of its free memory is in blocks of {} or more"),
                        &[share, &block_text(*request, false)],
                    ));
                }
                ZoneRow {
                    label,
                    free: size_text(blocks.free()),
                    cells,
                    tooltip,
                }
            })
            .collect();

        let events = mem.events.unwrap_or_default();
        let count = |value: Option<u64>| value.map_or_else(unknown, |value| value.to_string());
        l.facts = vec![
            (
                i18n("Compactions since start (succeeded / failed):"),
                format!(
                    "{} / {}",
                    count(events.compact_success),
                    count(events.compact_fail)
                ),
            ),
            (
                i18n("Huge pages replaced by small ones:"),
                rate_text(rates.thp_fault_fallback),
            ),
            (
                i18n("Background compaction (0 to 100):"),
                match mem.compaction_proactiveness {
                    Some(0) => i18n("Off"),
                    Some(level) => level.to_string(),
                    None => unknown(),
                },
            ),
        ];

        let scale = |graph: &Graph| graph.dataset_max_scale(0) as f64;
        let with_scale = |value: String, scale: String| format!("{value}  ·  {scale}");
        l.graph_right = [
            with_scale(
                rate_text(rates.compact_stall),
                rate_text(Some(scale(&self.graphs[0]))),
            ),
            with_scale(
                rate_text(rates.allocstall),
                rate_text(Some(scale(&self.graphs[1]))),
            ),
            with_scale(
                time_share_text(rates.pressure_some),
                format!("{:.0}%", scale(&self.graphs[2])),
            ),
            with_scale(
                format!(
                    "{} / {}",
                    bytes_rate_text(rates.swap_in_bytes),
                    bytes_rate_text(rates.swap_out_bytes)
                ),
                bytes_rate_text(Some(scale(&self.graphs[3]))),
            ),
            with_scale(
                format!(
                    "{} / {}",
                    bytes_rate_text(rates.refault_bytes),
                    bytes_rate_text(rates.refault_active_bytes)
                ),
                bytes_rate_text(Some(scale(&self.graphs[4]))),
            ),
        ];
        l.graph_tooltips = [
            i18n(n_(
                "How often a program had to wait while the kernel moved pages together to get a large block. This is the harm done by fragmentation.",
            )),
            i18n(n_(
                "How often a program had to wait while the kernel freed memory for it. This happens when memory is short, with or without fragmentation.",
            )),
            i18n(n_(
                "Share of the time in which programs waited for memory.\nSolid: at least one program waited. Dashed: all of them did.",
            )),
            i18n(n_("Solid: read from swap. Dashed: written to swap.")),
            i18n(n_(
                "Files the kernel dropped from memory and soon had to read again. Much of it for long: memory is too small for the files in use.\nSolid: all of them. Dashed: those in active use when dropped.",
            )),
        ];
    }

    /// Top of the history of free memory, in bytes.
    fn history_scale(&self) -> u64 {
        let max = self
            .history
            .iter()
            .flatten()
            .map(FreeBlocks::free)
            .max()
            .unwrap_or(0);
        const GIB: f64 = (1_u64 << 30) as f64;
        (round_scale(max as f64 / GIB, 1.) * GIB) as u64
    }

    pub fn ui(&mut self, ui: &mut Ui, page: Rect) {
        let table_h = m::MEMORY_TAB_AXIS_H
            + self.labels.zones.len() as f32 * m::MEMORY_TAB_ROW_H
            + 8.
            + self.labels.facts.len() as f32 * m::MEMORY_TAB_FACT_H;
        let blocks_h = table_h.max(m::MEMORY_TAB_BLOCKS_H);
        let caption = m::BLOCKS_CAPTION_H;
        let gap = m::BLOCKS_GAP;
        let total_h = m::BLOCKS_HEAD_H
            + (caption + m::MEMORY_COMPOSITION_H + m::MEMORY_TAB_LEGEND_H + gap)
            + (caption + blocks_h + gap)
            + (caption + m::MEMORY_TAB_HISTORY_H + gap)
            + 3. * (caption + m::BLOCKS_GRAPH_H + gap);
        let child = performance::scrolled_page(ui, page, "memory-tab", &mut self.scroll, total_h);
        let ui = &child;
        let painter = ui.painter().clone();
        let x0 = page.left() + m::BLOCKS_MARGIN;
        let x1 = page.right() - m::BLOCKS_MARGIN - 6.;
        let middle = ((x0 + x1) / 2.).round();
        let (left_x1, right_x0) = (middle - 12., middle + 12.);
        let mut y = page.top() - self.scroll.offset;
        let l = &self.labels;

        blocks::header(ui, pos2(x0, y), x1, &i18n("Memory"), &l.total, &l.stats);
        y += m::BLOCKS_HEAD_H;

        let heading = |x0: f32, x1: f32, y: f32, left: &str, right: &str| {
            blocks::heading(&painter, x0, x1, y, left, right);
        };

        // What RAM is taken by, the free part shaded by block size
        heading(x0, x1, y, &i18n("Physical memory composition"), "");
        y += caption;
        composition(
            ui,
            &painter,
            Rect::from_min_max(pos2(x0, y), pos2(x1, y + m::MEMORY_COMPOSITION_H)),
            l,
        );
        y += m::MEMORY_COMPOSITION_H;
        if !l.legend.is_empty() {
            let title = i18n("Free in blocks of:");
            let width = |text: &str| paint::text_width(&painter, text, Font::Caption);
            let entries_w: f32 = l.legend.iter().map(|(_, text)| 31. + width(text)).sum();
            let mut x = x0;
            // The entries explain themselves where the title does not fit
            if x + width(&title) + 12. + entries_w - 16. <= x1 {
                let (y, font) = (y + 9., Font::Caption);
                let title = paint::text(&painter, x, y, &title, font, pal::LABEL, Align::Min);
                x = title.right() + 12.;
            }
            for (class, text) in &l.legend {
                paint::fill(
                    &painter,
                    x,
                    y + 8.,
                    x + 9.,
                    y + 17.,
                    pal::FREE_BLOCKS[*class],
                );
                paint::outline(&painter, x, y + 8., x + 9., y + 17., pal::FREE_BLOCKS_LINE);
                x = paint::text(
                    &painter,
                    x + 15.,
                    y + 9.,
                    text,
                    Font::Caption,
                    pal::TEXT,
                    Align::Min,
                )
                .right()
                    + 16.;
            }
        }
        y += m::MEMORY_TAB_LEGEND_H + gap;

        heading(x0, left_x1, y, &i18n("Free memory by block size"), "");
        heading(
            right_x0,
            x1,
            y,
            &i18n("Free memory available for a request of"),
            "",
        );
        y += caption;
        histogram(
            ui,
            &painter,
            Rect::from_min_max(pos2(x0, y), pos2(left_x1, y + blocks_h)),
            &l.bars,
        );
        zone_table(
            ui,
            &painter,
            Rect::from_min_max(pos2(right_x0, y), pos2(x1, y + blocks_h)),
            l,
        );
        y += blocks_h + gap;

        heading(
            x0,
            left_x1,
            y,
            &i18n_f(n_("Free memory by block size over {}"), &[&l.duration]),
            &l.history_right,
        );
        let map_title = i18n_f(
            n_("Available for a request of this size over {}"),
            &[&l.duration],
        );
        // The note gives way to the title in a narrow window
        let mut map_note = i18n("Orange: little available");
        let width = |text: &str| paint::text_width(&painter, text, Font::Caption);
        if width(&map_title) + width(&map_note) + 8. > x1 - right_x0 {
            map_note.clear();
        }
        heading(right_x0, x1, y, &map_title, &map_note);
        y += caption;
        let bottom = y + m::MEMORY_TAB_HISTORY_H;
        self.stack_ui(
            &painter,
            Rect::from_min_max(pos2(x0, y), pos2(left_x1, bottom)),
        );
        self.map_ui(
            ui,
            &painter,
            Rect::from_min_max(pos2(right_x0, y), pos2(x1, bottom)),
        );
        y = bottom + gap;

        let l = &self.labels;
        let captions = [
            i18n("Waits for memory compaction"),
            i18n("Waits for memory to be freed"),
            i18n("Time spent waiting for memory"),
            i18n("Swap in / out"),
            i18n("Cache read from a disk again / in active use"),
        ];
        let last = self.graphs.len() - 1;
        for (i, graph) in self.graphs.iter_mut().enumerate() {
            let (gx0, gx1) = if i == last {
                (x0, x1)
            } else if i % 2 == 0 {
                (x0, left_x1)
            } else {
                (right_x0, x1)
            };
            let top = y + (i / 2) as f32 * (caption + m::BLOCKS_GRAPH_H + gap);
            heading(gx0, gx1, top, &captions[i], &l.graph_right[i]);
            let rect = Rect::from_min_max(
                pos2(gx0, top + caption),
                pos2(gx1, top + caption + m::BLOCKS_GRAPH_H),
            );
            if ui.is_rect_visible(rect) {
                graph.paint(ui, rect);
                hover(ui, rect, ("graph", i), &l.graph_tooltips[i]);
            }
        }
    }

    /// Free memory over time, stacked by block size with the largest blocks at the bottom.
    fn stack_ui(&mut self, painter: &Painter, rect: Rect) {
        let scale = self.history_scale() as f32;
        let history = &self.history;
        self.stack.paint(painter, self.generation, rect, |cells| {
            for (x0, x1, blocks) in columns(rect, history) {
                let mut bottom = rect.bottom();
                for (class, bytes) in blocks.class_bytes().into_iter().enumerate().rev() {
                    let top = (bottom - bytes as f32 / scale * rect.height()).max(rect.top());
                    cells.add(x0, top, x1, bottom, pal::FREE_BLOCKS[class]);
                    bottom = top;
                }
            }
        });
        frame(painter, rect, pal::FREE_BLOCKS_LINE);
    }

    /// Request size by time; the warmer a cell, the less of the free memory fits the request.
    fn map_ui(&mut self, ui: &Ui, painter: &Painter, rect: Rect) {
        let orders = self
            .history
            .iter()
            .flatten()
            .map(|blocks| blocks.counts.len())
            .max()
            .unwrap_or(0);
        // A single page always fits
        let rows = orders.saturating_sub(1);
        let map = Rect::from_min_max(pos2(rect.left() + 34., rect.top()), rect.max);
        let row_h = map.height() / rows.max(1) as f32;
        let history = &self.history;
        self.map.paint(painter, self.generation, map, |cells| {
            for (x0, x1, blocks) in columns(map, history) {
                for row in 0..rows {
                    let Some(share) = blocks.available_share(blocks.block_size(rows - row)) else {
                        continue;
                    };
                    let top = map.top() + row as f32 * row_h;
                    cells.add(x0, top, x1, top + row_h, scarcity_heat(share));
                }
            }
        });
        frame(painter, map, pal::HEAT_SEPARATOR);
        let Some(last) = history.iter().flatten().next_back() else {
            return;
        };
        for row in 0..rows {
            let size = last.block_size(rows - row);
            let center = map.top() + (row as f32 + 0.5) * row_h;
            paint::text(
                painter,
                map.left() - 6.,
                (center - 4.).round(),
                &block_text(size, true),
                Font::Caption,
                pal::LABEL,
                Align::Max,
            );
        }
        let area = map.intersect(ui.clip_rect());
        let response = ui.interact(area, ui.id().with("fragmentation-map"), Sense::hover());
        let Some(pos) = response.hover_pos() else {
            return;
        };
        let row = (((pos.y - map.top()) / row_h) as usize).min(rows.saturating_sub(1));
        let hovered = columns(map, history).find(|(x0, x1, _)| pos.x >= *x0 && pos.x < *x1);
        if let Some((_, _, blocks)) = hovered {
            let size = blocks.block_size(rows - row);
            if let Some(share) = blocks.available_share(size) {
                response.on_hover_text_at_pointer(i18n_f(
                    n_("{} of the free memory was in blocks of {} or more"),
                    &[&format_share(share), &block_text(size, false)],
                ));
            }
        }
    }
}

/// Three digits at most: "13.6G", "284M".
fn short_size(bytes: u64) -> String {
    let (value, unit) = if bytes >= 1 << 30 {
        (bytes as f64 / (1_u64 << 30) as f64, "G")
    } else if bytes >= 1 << 20 {
        (bytes as f64 / (1_u64 << 20) as f64, "M")
    } else {
        (bytes as f64 / KIB as f64, "K")
    };
    if value < 9.95 {
        format!("{value:.1}{unit}")
    } else {
        format!("{value:.0}{unit}")
    }
}

/// Columns of the known samples with the newest at the right edge.
fn columns(
    rect: Rect,
    history: &VecDeque<FreeSample>,
) -> impl Iterator<Item = (f32, f32, &FreeBlocks)> {
    let width = rect.width() / HISTORY as f32;
    history
        .iter()
        .rev()
        .enumerate()
        .filter_map(move |(age, blocks)| {
            let x1 = rect.right() - age as f32 * width;
            Some((x1 - width, x1, blocks.as_ref()?))
        })
}

fn composition(ui: &Ui, painter: &Painter, rect: Rect, l: &Labels) {
    let total: u64 = l.segments.iter().map(|segment| segment.bytes).sum();
    let mut before = 0_u64;
    let mut left = rect.left();
    for (i, segment) in l.segments.iter().enumerate() {
        before += segment.bytes;
        let right = if total == 0 {
            left
        } else {
            (rect.left() + (rect.width() as f64 * before as f64 / total as f64) as f32).round()
        };
        let area = Rect::from_min_max(pos2(left, rect.top()), pos2(right, rect.bottom()));
        left = right;
        if area.width() < 1. {
            continue;
        }
        let free = i >= 4;
        let color = match segment.class {
            Some(class) => pal::FREE_BLOCKS[class],
            None if free => pal::WHITE,
            None => pal::MEMORY.fill,
        };
        paint::fill(
            painter,
            area.left(),
            area.top(),
            area.right() - 1.,
            area.bottom() - 1.,
            color,
        );
        if area.left() > rect.left() {
            paint::vline(
                painter,
                area.left(),
                area.top(),
                area.bottom() - 1.,
                pal::MEMORY.line,
            );
        }
        // Dark ink on the darkest shade would not be readable
        let ink = if segment.class == Some(CLASSES - 1) {
            pal::FREE_BLOCKS_INK
        } else {
            pal::TEXT
        };
        let fits = |text: &str, font| paint::text_width(painter, text, font) + 12. <= area.width();
        if fits(&segment.name, Font::Caption) && fits(&segment.value, Font::Body) {
            paint::text(
                painter,
                area.left() + 7.,
                area.top() + 14.,
                &segment.name,
                Font::Caption,
                ink,
                Align::Min,
            );
            paint::text(
                painter,
                area.left() + 7.,
                area.top() + 30.,
                &segment.value,
                Font::Body,
                ink,
                Align::Min,
            );
        }
        hover(ui, area, ("segment", i), &segment.tooltip);
    }
    frame(painter, rect, pal::MEMORY.line);
}

fn histogram(ui: &Ui, painter: &Painter, rect: Rect, bars: &[Bar]) {
    let base = rect.bottom() - m::MEMORY_TAB_AXIS_H;
    if bars.is_empty() {
        let text = i18n("The kernel does not report free blocks");
        paint::text(
            painter,
            rect.left(),
            rect.top() + 8.,
            &text,
            Font::Body,
            pal::LABEL,
            Align::Min,
        );
        return;
    }
    // Room for the value above the tallest bar
    let room = base - rect.top() - 16.;
    let max = bars.iter().map(|bar| bar.bytes).max().unwrap_or(0).max(1);
    let pitch = rect.width() / bars.len() as f32;
    for (i, bar) in bars.iter().enumerate() {
        let x0 = (rect.left() + pitch * i as f32).round();
        let x1 = (rect.left() + pitch * (i + 1) as f32).round();
        let center = (x0 + x1) / 2.;
        let mut height = (bar.bytes as f32 / max as f32 * room).round();
        if bar.bytes > 0 {
            // A little is not nothing
            height = height.max(1.);
            let (bx0, bx1) = (x0 + 3., x1 - 4.);
            paint::fill(
                painter,
                bx0,
                base - height,
                bx1,
                base - 1.,
                pal::FREE_BLOCKS[bar.class],
            );
            paint::outline(
                painter,
                bx0,
                base - height,
                bx1,
                base - 1.,
                pal::FREE_BLOCKS_LINE,
            );
        }
        let ink = if bar.bytes == 0 {
            pal::LABEL
        } else {
            pal::TEXT
        };
        paint::text(
            painter,
            center,
            base - height - 12.,
            &bar.value,
            Font::Caption,
            ink,
            Align::Center,
        );
        paint::text(
            painter,
            center,
            base + 6.,
            &bar.size,
            Font::Caption,
            pal::LABEL,
            Align::Center,
        );
        let area = Rect::from_min_max(pos2(x0, rect.top()), pos2(x1, rect.bottom()));
        hover(ui, area, ("bar", i), &bar.tooltip);
    }
    paint::hline(
        painter,
        rect.left(),
        rect.right() - 1.,
        base,
        pal::LIST_FRAME,
    );
}

fn zone_table(ui: &Ui, painter: &Painter, rect: Rect, l: &Labels) {
    let mut y = rect.top();
    let cells_x = rect.left() + m::MEMORY_TAB_ZONE_W;
    let cell_w = (rect.right() - cells_x) / REQUESTS.len() as f32;
    let cell_x = |i: usize| (cells_x + cell_w * i as f32).round();
    if !l.zones.is_empty() {
        paint::text(
            painter,
            rect.left(),
            y + 2.,
            &i18n("Zone"),
            Font::Caption,
            pal::LABEL,
            Align::Min,
        );
        paint::text(
            painter,
            cells_x - 8.,
            y + 2.,
            &i18n("Free"),
            Font::Caption,
            pal::LABEL,
            Align::Max,
        );
        for (i, request) in REQUESTS.iter().enumerate() {
            let center = (cell_x(i) + cell_x(i + 1)) / 2.;
            paint::text(
                painter,
                center,
                y + 2.,
                &block_text(*request, true),
                Font::Caption,
                pal::LABEL,
                Align::Center,
            );
        }
        y += m::MEMORY_TAB_AXIS_H;
    }
    for (i, zone) in l.zones.iter().enumerate() {
        let bottom = y + m::MEMORY_TAB_ROW_H;
        let free = paint::text(
            painter,
            cells_x - 8.,
            y + 5.,
            &zone.free,
            Font::Body,
            pal::TEXT,
            Align::Max,
        );
        let label = paint::elide(
            painter,
            &zone.label,
            Font::Body,
            free.left() - rect.left() - 4.,
        );
        paint::text(
            painter,
            rect.left(),
            y + 5.,
            &label,
            Font::Body,
            pal::TEXT,
            Align::Min,
        );
        for (c, (share, text)) in zone.cells.iter().enumerate() {
            let (x0, x1) = (cell_x(c), cell_x(c + 1));
            paint::fill(painter, x0, y, x1 - 1., bottom - 1., scarcity_heat(*share));
            paint::outline(painter, x0, y, x1, bottom, pal::HEAT_SEPARATOR);
            paint::text(
                painter,
                (x0 + x1) / 2.,
                y + 5.,
                text,
                Font::Body,
                pal::TEXT,
                Align::Center,
            );
        }
        let area = Rect::from_min_max(pos2(rect.left(), y), pos2(rect.right(), bottom));
        hover(ui, area, ("zone", i), &zone.tooltip);
        y = bottom;
    }
    y += 8.;
    // The values stand in one column right after the longest label
    let widest = |texts: &mut dyn Iterator<Item = &String>| {
        texts
            .map(|text| paint::text_width(painter, text, Font::Body))
            .fold(0., f32::max)
    };
    let labels_w = widest(&mut l.facts.iter().map(|(label, _)| label));
    let values_w = widest(&mut l.facts.iter().map(|(_, value)| value));
    let values_x = (rect.left() + labels_w + m::METADATA_VALUE_GAP)
        .min(rect.right() - values_w)
        .round();
    for (label, value) in &l.facts {
        let label_w = values_x - rect.left() - 8.;
        let label = paint::elide(painter, label, Font::Body, label_w);
        for (x, text, color) in [
            (rect.left(), &label, pal::LABEL),
            (values_x, value, pal::TEXT),
        ] {
            paint::text(painter, x, y + 5., text, Font::Body, color, Align::Min);
        }
        y += m::MEMORY_TAB_FACT_H;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mc_core::config::Config;

    #[test]
    fn scales_are_round_and_never_zero() {
        for (value, scale) in [(0., 10.), (10., 10.), (11., 20.), (49., 50.), (700., 1000.)] {
            assert_eq!(round_scale(value, 10.), scale);
        }
    }

    #[test]
    fn another_language_adds_no_sample_and_a_missing_list_leaves_a_gap() {
        let config = Config::default();
        let env = UpdateEnv::new(&config);
        let mut tab = MemoryTab::default();
        tab.update(&mc_magpie::synthetic_readings(0, 1), &env);
        assert!(tab.rates.is_none(), "one sample has no rate");
        let second = mc_magpie::synthetic_readings(1, 1);
        tab.update(&second, &env);
        assert!(tab.rates.is_some());
        let env = UpdateEnv {
            presentation_only: true,
            ..env
        };
        tab.update(&second, &env);
        assert_eq!(tab.history.len(), 2);

        let env = UpdateEnv::new(&config);
        let mut old_backend = second;
        old_backend.mem_info.zones.clear();
        old_backend.mem_info.events = None;
        tab.update(&old_backend, &env);
        assert_eq!(tab.history.back(), Some(&None));
        assert!(tab.rates.is_none());
        assert!(tab.labels.bars.is_empty() && tab.labels.zones.is_empty());
        assert!(tab.graphs[0].groups()[0].datas[0].get_data()[0].is_nan());
        for _ in 0..2 * HISTORY {
            tab.update(&old_backend, &env);
        }
        assert_eq!(tab.history.len(), HISTORY);
    }

    #[test]
    fn free_segments_add_up_to_free_memory() {
        let config = Config::default();
        let mut tab = MemoryTab::default();
        let readings = mc_magpie::synthetic_readings(3, 1);
        tab.update(&readings, &UpdateEnv::new(&config));
        let free: u64 = tab.labels.segments[4..].iter().map(|s| s.bytes).sum();
        assert_eq!(free, readings.mem_info.mem_free);
        let total: u64 = tab.labels.segments.iter().map(|s| s.bytes).sum();
        assert_eq!(total, readings.mem_info.mem_total);
    }
}
