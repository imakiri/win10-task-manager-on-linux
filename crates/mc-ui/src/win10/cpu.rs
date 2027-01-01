/* crates/mc-ui/src/win10/cpu.rs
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
//! CPU tab (own design, docs/win10-spec/spec.md, "CPU tab"): what each core is busy with,
//! which device interrupts it, and which programs wait for a core.

use std::collections::{HashMap, HashSet};

use egui::{Align, Color32, Painter, Rect, Sense, Ui, pos2};
use mc_core::cpu_activity::{CoreTime, CpuMeter, CpuRates, CpuSample, format_rate};
use mc_core::i18n::{i18n, i18n_f, n_};
use mc_graph::{DEFAULT_DATA_POINTS, Graph};
use mc_magpie::magpie_types::cpu::{CpuActivity, InterruptSource, interrupt_source::Kind};
use mc_magpie::{Cpu, Readings};

use super::blocks::{self, CachedMesh, hover, round_scale, time_share_text};
use super::paint::{self, Font};
use super::{listview, metrics as m, palette as pal, performance};
use crate::perf::UpdateEnv;

const HISTORY: u64 = DEFAULT_DATA_POINTS as u64;

struct Row {
    label: String,
    /// Sum or average over the cores
    total: String,
    cells: Vec<Cell>,
    tooltip: String,
}

struct Cell {
    color: Color32,
    /// Empty for zero, which says it with less noise
    text: String,
    /// Value with its unit
    tooltip: String,
}

struct Group {
    title: String,
    tooltip: String,
    rows: Vec<Row>,
}

/// Rows with a cell for every core.
#[derive(Default)]
struct Table {
    groups: Vec<Group>,
    mesh: CachedMesh,
}

/// Programs with the highest values, from the top.
#[derive(Default)]
struct TopList {
    /// Name, value and its part of the highest one
    rows: Vec<(String, String, f32)>,
}

/// Texts and numbers of the last snapshot, rebuilt only with new data or another language.
#[derive(Default)]
struct Labels {
    model: String,
    stats: Vec<(String, String)>,
    cores: Vec<u32>,
    /// Programs that change tasks most often, and those that wait for a core most
    top: [TopList; 2],
    /// Why the lists are empty
    top_note: String,
    graph_right: [String; 4],
    graph_tooltips: [String; 4],
}

pub struct CpuTab {
    scroll: listview::ListState,
    meter: CpuMeter,
    rates: Option<CpuRates>,
    /// Number of the sample in which a source last fired: a row stays as long as the graphs
    /// show that time
    last_fired: HashMap<(i32, String), u64>,
    samples: u64,
    generation: u64,
    /// Interrupts, context switches, waiting tasks, pressure
    graphs: [Graph; 4],
    /// Runs per second and waiting threads of each process, averaged over the last seconds: the
    /// order of the lists would change all the time otherwise
    programs: HashMap<u32, Program>,
    labels: Labels,
    times: Table,
    interrupts: Table,
}

struct Program {
    name: String,
    runs: f64,
    waiting: f64,
}

impl Default for CpuTab {
    fn default() -> Self {
        let graph = |series| blocks::graph(series, pal::CPU);
        Self {
            scroll: Default::default(),
            meter: CpuMeter::default(),
            rates: None,
            last_fired: HashMap::new(),
            samples: 0,
            generation: 0,
            graphs: [graph(2), graph(1), graph(1), graph(1)],
            programs: HashMap::new(),
            labels: Labels::default(),
            times: Table::default(),
            interrupts: Table::default(),
        }
    }
}

/// Fixed steps, so that a quiet device is seen beside a busy one and nothing changes its colour
/// because of another row.
fn rate_heat(rate: f64) -> Color32 {
    match rate {
        r if r >= 10_000. => pal::HEAT_LEVELS[3],
        r if r >= 1_000. => pal::HEAT_LEVELS[2],
        r if r >= 100. => pal::HEAT_LEVELS[1],
        r if r >= 10. => pal::HEAT_LEVELS[0],
        r if r > 0. => pal::HEAT_LOW,
        _ => pal::HEAT_ZERO,
    }
}

/// The steps of the Processes tab
fn share_heat(share: f64) -> Color32 {
    match share {
        s if s >= 0.8 => pal::HEAT_LEVELS[3],
        s if s >= 0.5 => pal::HEAT_LEVELS[2],
        s if s >= 0.2 => pal::HEAT_LEVELS[1],
        s if s >= 0.05 => pal::HEAT_LEVELS[0],
        s if s > 0. => pal::HEAT_LOW,
        _ => pal::HEAT_ZERO,
    }
}

fn per_second_text(rate: Option<f64>) -> String {
    rate.map_or_else(
        || i18n("Unknown"),
        |rate| i18n_f(n_("{}/s"), &[&format_rate(rate)]),
    )
}

fn wait_text(seconds: Option<f64>) -> String {
    let Some(us) = seconds.map(|seconds| seconds * 1e6) else {
        return i18n("Unknown");
    };
    if us < 999.5 {
        i18n_f(n_("{} µs"), &[&format!("{us:.0}")])
    } else if us < 9_950. {
        i18n_f(n_("{} ms"), &[&format!("{:.1}", us / 1e3)])
    } else {
        i18n_f(n_("{} ms"), &[&format!("{:.0}", us / 1e3)])
    }
}

fn tasks_text(tasks: Option<f64>) -> String {
    tasks.map_or_else(|| i18n("Unknown"), |tasks| format!("{tasks:.2}"))
}

/// Plain name of a source and an explanation; the kernel's own name goes to the tooltip.
fn describe(source: &InterruptSource) -> (String, Option<String>) {
    let name = source.name.as_str();
    match source.kind() {
        Kind::Device => {
            let kind = match source
                .pci_class
                .map(|class| (class >> 16, class >> 8 & 0xff))
            {
                Some((0x01, _)) => n_("Disk ({})"),
                Some((0x02 | 0x0d, _)) => n_("Network ({})"),
                Some((0x03, _)) => n_("Graphics ({})"),
                Some((0x04, _)) => n_("Sound ({})"),
                Some((0x06, _)) => n_("PCIe bridge ({})"),
                Some((0x0c, 0x03)) => n_("USB ({})"),
                _ if name == "i8042" => n_("Keyboard and mouse ({})"),
                _ => return (name.to_owned(), None),
            };
            (i18n_f(kind, &[name]), None)
        }
        Kind::Kernel => {
            let (label, explanation) = match source.id.as_str() {
                "LOC" => (
                    n_("Timer"),
                    n_("The core's own clock: time slices of programs and timers."),
                ),
                "RES" => (
                    n_("Wake-ups by other cores"),
                    n_("Another core gave this one a task to run."),
                ),
                "CAL" => (
                    n_("Requests from other cores"),
                    n_("Another core asked this one to do something for the kernel."),
                ),
                "TLB" => (
                    n_("Memory map updates"),
                    n_(
                        "A program that runs on several cores released or moved memory, so each of them had to forget the old addresses.",
                    ),
                ),
                "IWI" => (
                    n_("Postponed kernel work"),
                    n_("Work the kernel could not do where it came up."),
                ),
                _ => return (name.to_owned(), None),
            };
            (i18n(label), Some(i18n(explanation)))
        }
        Kind::Deferred => {
            let label = match source.id.as_str() {
                "HI" => n_("Urgent driver work"),
                "TIMER" => n_("Expired timers"),
                "NET_TX" => n_("Network, sending"),
                "NET_RX" => n_("Network, receiving"),
                "BLOCK" => n_("Finished disk requests"),
                "IRQ_POLL" => n_("Disk polling"),
                "TASKLET" => n_("Driver work"),
                "SCHED" => n_("Spreading tasks over cores"),
                "HRTIMER" => n_("Precise timers"),
                "RCU" => n_("Cleanup in the kernel (RCU)"),
                _ => return (name.to_owned(), None),
            };
            (i18n(label), None)
        }
    }
}

/// `10:00.0` of `0000:10:00.0`
fn short_address(address: &str) -> &str {
    address.strip_prefix("0000:").unwrap_or(address)
}

impl CpuTab {
    pub fn update(&mut self, readings: &Readings, env: &UpdateEnv) {
        if !env.presentation_only {
            self.sample(&readings.cpu);
            self.sample_programs(readings);
        }
        self.format(&readings.cpu);
        self.format_programs();
    }

    pub fn set_grid_offset(&mut self, offset: u32) {
        for graph in &mut self.graphs {
            graph.set_grid_offset(offset);
        }
    }

    fn sample(&mut self, cpu: &Cpu) {
        self.samples += 1;
        match self.meter.update(cpu) {
            // The last rates still hold; the graphs move on
            CpuSample::Repeated => (),
            CpuSample::Unknown => self.rates = None,
            CpuSample::Rates(rates) => self.rates = Some(rates),
        }
        let activity = cpu.activity.as_ref();
        let sources = activity.map_or(&[][..], |activity| &activity.sources);
        let (mut interrupts, mut deferred) = (None, None);
        if let Some(rates) = &self.rates {
            for (source, rate) in sources.iter().zip(&rates.sources) {
                let Some(rate) = rate.as_ref().map(|cores| cores.iter().sum::<f64>()) else {
                    continue;
                };
                let sum = match source.kind() {
                    Kind::Deferred => &mut deferred,
                    Kind::Device | Kind::Kernel => &mut interrupts,
                };
                *sum.get_or_insert(0.) += rate;
                if rate > 0. {
                    self.last_fired
                        .insert((source.kind, source.id.clone()), self.samples);
                }
            }
        }
        let samples = self.samples;
        self.last_fired.retain(|_, last| *last + HISTORY > samples);

        let none = CpuRates::default();
        let r = self.rates.as_ref().unwrap_or(&none);
        let point = |value: Option<f64>| vec![value.map_or(f32::NAN, |value| value as f32)];
        let [total, switches, waiting, pressure] = &mut self.graphs;
        total.add_data_point(vec![point(interrupts), point(deferred)]);
        switches.add_data_point(vec![point(r.context_switches)]);
        waiting.add_data_point(vec![point(r.waiting_tasks)]);
        pressure.add_data_point(vec![point(r.pressure_some.map(|share| share * 100.))]);
        for (graph, floor) in self.graphs.iter_mut().zip([100., 100., 1., 10.]) {
            let scale = round_scale(blocks::graph_max(graph), floor);
            graph.set_all_datasets_max_scale(scale as f32);
        }
        // The only percentage
        let scale = self.graphs[3].dataset_max_scale(0).min(100.);
        self.graphs[3].set_all_datasets_max_scale(scale);
    }

    fn sample_programs(&mut self, readings: &Readings) {
        let Some(scheduling) = &readings.process_scheduling else {
            // The tab was not shown: old averages say nothing about now
            self.programs.clear();
            return;
        };
        // A new value counts for a third
        const WEIGHT: f64 = 0.3;
        self.programs.retain(|pid, _| scheduling.contains_key(pid));
        for (pid, now) in scheduling {
            let Some(process) = readings.running_processes.get(pid) else {
                continue;
            };
            let program = self.programs.entry(*pid).or_insert_with(|| Program {
                name: String::new(),
                runs: now.runs_per_second,
                waiting: now.waiting,
            });
            program.name.clone_from(&process.name);
            program.runs += (now.runs_per_second - program.runs) * WEIGHT;
            program.waiting += (now.waiting - program.waiting) * WEIGHT;
        }
    }

    fn format_programs(&mut self) {
        let top = |value: fn(&Program) -> f64, least: f64, text: fn(f64) -> String| {
            let mut programs: Vec<_> = self
                .programs
                .iter()
                .map(|(pid, program)| (value(program), *pid, program.name.as_str()))
                .filter(|(value, ..)| *value >= least)
                .collect();
            programs.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
            programs.truncate(m::CPU_TAB_TOP_ROWS);
            let highest = programs.first().map_or(1., |(value, ..)| *value);
            let row = |(value, _, name): (f64, u32, &str)| {
                (name.to_owned(), text(value), (value / highest) as f32)
            };
            TopList {
                rows: programs.into_iter().map(row).collect(),
            }
        };
        self.labels.top = [
            top(|p| p.runs, 1., |runs| per_second_text(Some(runs))),
            top(
                |p| p.waiting,
                0.0005,
                |waiting| i18n_f(n_("{} ms per second"), &[&format_rate(waiting * 1e3)]),
            ),
        ];
        self.labels.top_note = if mc_magpie::is_flatpak() {
            i18n("Not available in Flatpak")
        } else {
            i18n("Measuring…")
        };
    }

    fn format(&mut self, cpu: &Cpu) {
        self.generation = self.generation.wrapping_add(1);
        let none = CpuRates::default();
        let r = self.rates.as_ref().unwrap_or(&none);
        let empty = CpuActivity::default();
        let activity = cpu.activity.as_ref().unwrap_or(&empty);
        let sum_of = |kinds: &[Kind]| {
            let rates = activity.sources.iter().zip(&r.sources);
            rates
                .filter(|(source, _)| kinds.contains(&source.kind()))
                .filter_map(|(_, rate)| Some(rate.as_ref()?.iter().sum::<f64>()))
                .reduce(|a, b| a + b)
        };
        let interrupts = sum_of(&[Kind::Device, Kind::Kernel]);
        let deferred = sum_of(&[Kind::Deferred]);
        let interrupt_time = r.irq_time.zip(r.softirq_time).map(|(a, b)| a + b);

        let l = &mut self.labels;
        l.model = cpu.name.clone().unwrap_or_default();
        l.stats = vec![
            (i18n("Interrupts"), per_second_text(interrupts)),
            (
                i18n("CPU time spent on them"),
                time_share_text(interrupt_time),
            ),
            (
                i18n("Switches between tasks"),
                per_second_text(r.context_switches),
            ),
            (i18n("Average wait for a core"), wait_text(r.wait_per_run)),
        ];

        l.cores.clone_from(&activity.cpus);
        let shown: Vec<_> = activity
            .sources
            .iter()
            .zip(&r.sources)
            .filter(|(source, _)| {
                self.last_fired
                    .contains_key(&(source.kind, source.id.clone()))
            })
            .map(|(source, rate)| (source, rate, describe(source)))
            .collect();
        let mut seen = HashSet::new();
        let twins: HashSet<&str> = shown
            .iter()
            .filter(|(.., (label, _))| !seen.insert(label.as_str()))
            .map(|(.., (label, _))| label.as_str())
            .collect();
        self.interrupts.groups = [
            (
                Kind::Device,
                i18n("Devices"),
                i18n("Devices that called for a core: data arrived, a request finished."),
            ),
            (
                Kind::Kernel,
                i18n("Between cores"),
                i18n("The kernel's own interrupts: timers and messages from core to core."),
            ),
            (
                Kind::Deferred,
                i18n("Work left by interrupts"),
                i18n("An interrupt itself is kept short; the kernel does the rest right after it (softirq)."),
            ),
        ]
        .into_iter()
        .map(|(kind, title, tooltip)| {
            let rows = shown
                .iter()
                .filter(|(source, ..)| source.kind() == kind)
                .map(|(source, rate, (label, explanation))| {
                    row(source, rate.as_deref(), label, explanation.as_deref(), &twins)
                });
            Group {
                title,
                tooltip,
                rows: rows.collect(),
            }
        })
        .filter(|group| !group.rows.is_empty())
        .collect();

        self.times.groups = if r.cores.is_empty() {
            vec![]
        } else {
            let time = |label: String, tooltip: String, share: fn(&CoreTime) -> f64| {
                let text = |share: f64| match share * 100. {
                    percent if percent <= 0. => String::new(),
                    percent if percent < 1. => "<1".into(),
                    percent => format!("{percent:.0}"),
                };
                let average = r.cores.iter().map(share).sum::<f64>() / r.cores.len() as f64;
                let cells = r.cores.iter().map(share).map(|share| Cell {
                    color: share_heat(share),
                    text: text(share),
                    tooltip: time_share_text(Some(share)),
                });
                Row {
                    label,
                    total: time_share_text(Some(average)),
                    cells: cells.collect(),
                    tooltip,
                }
            };
            vec![Group {
                title: i18n("Core"),
                tooltip: i18n("What is left to 100% the core was idle."),
                rows: vec![
                    time(i18n("Programs"), i18n("Programs themselves."), |t| {
                        t.programs
                    }),
                    time(
                        i18n("Kernel"),
                        i18n("The kernel at the request of programs: files, memory, network."),
                        |t| t.kernel,
                    ),
                    time(
                        i18n("Interrupts"),
                        i18n("Interrupts and the work they leave for later."),
                        |t| t.interrupts,
                    ),
                    time(
                        i18n("Waiting for a disk"),
                        i18n(
                            "The core was idle because a program on it waited for a disk. It could do other work.",
                        ),
                        |t| t.io_wait,
                    ),
                ],
            }]
        };

        let scale = |graph: &Graph| graph.dataset_max_scale(0) as f64;
        let with_scale = |value: String, scale: String| format!("{value}  ·  {scale}");
        l.graph_right = [
            with_scale(
                format!(
                    "{} / {}",
                    per_second_text(interrupts),
                    per_second_text(deferred)
                ),
                per_second_text(Some(scale(&self.graphs[0]))),
            ),
            with_scale(
                per_second_text(r.context_switches),
                per_second_text(Some(scale(&self.graphs[1]))),
            ),
            with_scale(
                tasks_text(r.waiting_tasks),
                format!("{:.0}", scale(&self.graphs[2])),
            ),
            with_scale(
                time_share_text(r.pressure_some),
                format!("{:.0}%", scale(&self.graphs[3])),
            ),
        ];
        l.graph_tooltips = [
            i18n("Solid: interrupts. Dashed: work left by them."),
            i18n("How often the cores changed from one task to another."),
            i18n(
                "Tasks that were ready to run but had no core, on average over the last second. Above zero for long: there are more busy tasks than cores.",
            ),
            i18n("Share of the time in which at least one task was ready but waited for a core."),
        ];
    }

    pub fn ui(&mut self, ui: &mut Ui, page: Rect) {
        let (caption, gap) = (m::BLOCKS_CAPTION_H, m::BLOCKS_GAP);
        let (times_h, interrupts_h) = (self.times.height(), self.interrupts.height());
        let top_h = m::CPU_TAB_TOP_ROWS as f32 * m::CPU_TAB_ROW_H;
        let graph_h = caption + m::BLOCKS_GRAPH_H + gap;
        let total_h = m::BLOCKS_HEAD_H
            + 2. * graph_h
            + (caption + times_h + gap)
            + (caption + top_h + gap)
            + (caption + interrupts_h + gap);
        let child = performance::scrolled_page(ui, page, "cpu-tab", &mut self.scroll, total_h);
        let ui = &child;
        let painter = ui.painter().clone();
        let x0 = page.left() + m::BLOCKS_MARGIN;
        let x1 = page.right() - m::BLOCKS_MARGIN - 6.;
        let middle = ((x0 + x1) / 2.).round();
        let mut y = page.top() - self.scroll.offset;
        let l = &self.labels;

        blocks::header(ui, pos2(x0, y), x1, &i18n("CPU"), &l.model, &l.stats);
        y += m::BLOCKS_HEAD_H;

        let captions = [
            i18n("Interrupts / work left by them"),
            i18n("Switches between tasks"),
            i18n("Tasks waiting for a core"),
            i18n("Time with somebody waiting for a core"),
        ];
        for (i, graph) in self.graphs.iter_mut().enumerate() {
            let (gx0, gx1) = if i % 2 == 0 {
                (x0, middle - 12.)
            } else {
                (middle + 12., x1)
            };
            let top = y + (i / 2) as f32 * graph_h;
            blocks::heading(&painter, gx0, gx1, top, &captions[i], &l.graph_right[i]);
            let top = top + caption;
            let rect = Rect::from_min_max(pos2(gx0, top), pos2(gx1, top + m::BLOCKS_GRAPH_H));
            if ui.is_rect_visible(rect) {
                graph.paint(ui, rect);
                hover(ui, rect, ("graph", i), &l.graph_tooltips[i]);
            }
        }
        y += 2. * graph_h;

        let painter = &painter;
        blocks::heading(
            painter,
            x0,
            x1,
            y,
            &i18n("What each core does, % of its time"),
            "",
        );
        y += caption;
        let rect = Rect::from_min_max(pos2(x0, y), pos2(x1, y + times_h));
        self.times
            .ui(ui, painter, rect, "time", &l.cores, self.generation);
        y += times_h + gap;

        let captions = [
            i18n("Programs that change tasks most often"),
            i18n("Programs that wait for a core most"),
        ];
        let columns = [(x0, middle - 12.), (middle + 12., x1)];
        for ((list, title), (x0, x1)) in l.top.iter().zip(&captions).zip(columns) {
            blocks::heading(painter, x0, x1, y, title, "");
            let rect = Rect::from_min_max(pos2(x0, y + caption), pos2(x1, y + caption + top_h));
            top_list(painter, rect, list, &l.top_note, !self.programs.is_empty());
        }
        y += caption + top_h + gap;

        let title = i18n("Interrupts per second on each core");
        blocks::heading(painter, x0, x1, y, &title, &i18n("Orange: many"));
        y += caption;
        let rect = Rect::from_min_max(pos2(x0, y), pos2(x1, y + interrupts_h));
        let generation = self.generation;
        self.interrupts
            .ui(ui, painter, rect, "source", &l.cores, generation);
    }
}

impl Table {
    fn height(&self) -> f32 {
        let groups = &self.groups;
        let rows: usize = groups.iter().map(|group| group.rows.len()).sum();
        let titles = groups.len().max(1) as f32;
        titles * m::CPU_TAB_GROUP_H
            + (titles - 1.) * m::CPU_TAB_GROUP_GAP
            + rows as f32 * m::CPU_TAB_ROW_H
    }

    fn ui(
        &mut self,
        ui: &Ui,
        painter: &Painter,
        rect: Rect,
        id: &str,
        cores: &[u32],
        generation: u64,
    ) {
        if self.groups.is_empty() {
            let text = i18n("Measuring…");
            let (x, y) = (rect.left(), rect.top() + 8.);
            paint::text(painter, x, y, &text, Font::Body, pal::LABEL, Align::Min);
            return;
        }
        let total_x = rect.left() + m::CPU_TAB_LABEL_W + m::CPU_TAB_TOTAL_W;
        let cells = Rect::from_min_max(pos2(total_x + 8., rect.top()), rect.max);
        let cell_w = cells.width() / cores.len().max(1) as f32;
        let cell_x = |i: usize| cells.left() + cell_w * i as f32;
        let fits = |text: &str, font| paint::text_width(painter, text, font) + 4. <= cell_w;
        let has_values = fits("9.9k", Font::Body);

        // With many cores only every second, fourth, ... number has room
        let widest = cores.iter().max().map_or(0, |id| *id).to_string();
        let number_w = paint::text_width(painter, &widest, Font::Caption) + 6.;
        let step = ((number_w / cell_w).ceil() as usize)
            .max(1)
            .next_power_of_two();
        for (i, id) in cores.iter().enumerate().step_by(step) {
            let (x, y, text) = (cell_x(i) + cell_w / 2., rect.top() + 4., id.to_string());
            let (font, ink) = (Font::Caption, pal::LABEL);
            paint::text(painter, x, y, &text, font, ink, Align::Center);
        }

        // Group titles and rows from the top
        let mut lines = vec![];
        let mut y = rect.top();
        for (g, group) in self.groups.iter().enumerate() {
            if g > 0 {
                y += m::CPU_TAB_GROUP_GAP;
            }
            let (x, ink) = (rect.left(), pal::GROUP_TEXT);
            paint::text(
                painter,
                x,
                y + 4.,
                &group.title,
                Font::Body,
                ink,
                Align::Min,
            );
            let title = Rect::from_min_max(pos2(x, y), pos2(total_x, y + m::CPU_TAB_GROUP_H));
            let area = title.intersect(ui.clip_rect());
            if area.is_positive() {
                ui.interact(area, ui.id().with((id, "group", g)), Sense::hover())
                    .on_hover_text_at_pointer(&group.tooltip);
            }
            y += m::CPU_TAB_GROUP_H;
            for row in &group.rows {
                lines.push((y, row));
                y += m::CPU_TAB_ROW_H;
            }
        }

        let gap = if cell_w >= 8. { 1. } else { 0. };
        self.mesh.paint(painter, generation, cells, |mesh| {
            for (y, row) in &lines {
                let bottom = y + m::CPU_TAB_ROW_H;
                mesh.add(cells.left(), *y, cells.right(), bottom, pal::HEAT_SEPARATOR);
                for (i, cell) in row.cells.iter().enumerate() {
                    let (x0, x1) = (cell_x(i), cell_x(i + 1));
                    mesh.add(x0 + gap, y + 1., x1, bottom, cell.color);
                }
            }
        });

        for (i, (y, row)) in lines.iter().enumerate() {
            let line = Rect::from_min_max(
                pos2(rect.left(), *y),
                pos2(rect.right(), y + m::CPU_TAB_ROW_H),
            );
            if !ui.is_rect_visible(line) {
                continue;
            }
            let (font, ink) = (Font::Body, pal::TEXT);
            let text_y = y + 5.;
            let total = paint::text(painter, total_x, text_y, &row.total, font, ink, Align::Max);
            let label = paint::elide(painter, &row.label, font, total.left() - rect.left() - 6.);
            paint::text(painter, rect.left(), text_y, &label, font, ink, Align::Min);
            if has_values {
                for (c, cell) in row.cells.iter().enumerate() {
                    if !cell.text.is_empty() {
                        let x = cell_x(c) + cell_w / 2.;
                        paint::text(painter, x, text_y, &cell.text, font, ink, Align::Center);
                    }
                }
            }
            let area = line.intersect(ui.clip_rect());
            if !area.is_positive() {
                continue;
            }
            let response = ui.interact(area, ui.id().with((id, i)), Sense::hover());
            let Some(pos) = response.hover_pos() else {
                continue;
            };
            let core = ((pos.x - cells.left()) / cell_w).floor();
            let cell =
                (core >= 0.).then(|| (cores.get(core as usize), row.cells.get(core as usize)));
            response.on_hover_text_at_pointer(match cell {
                Some((Some(id), Some(cell))) => {
                    let core = i18n_f(n_("Core {}: {}"), &[&id.to_string(), &cell.tooltip]);
                    format!("{core}\n{}", row.tooltip)
                }
                _ => row.tooltip.clone(),
            });
        }
    }
}

/// Names with a bar behind them as long as their part of the highest value.
fn top_list(painter: &Painter, rect: Rect, list: &TopList, note: &str, measured: bool) {
    let (font, ink) = (Font::Body, pal::TEXT);
    if list.rows.is_empty() {
        let text = if measured {
            i18n("None")
        } else {
            note.to_owned()
        };
        let (x, y) = (rect.left(), rect.top() + 8.);
        paint::text(painter, x, y, &text, font, pal::LABEL, Align::Min);
        return;
    }
    for (i, (name, value, part)) in list.rows.iter().enumerate() {
        let y = rect.top() + i as f32 * m::CPU_TAB_ROW_H;
        let bottom = y + m::CPU_TAB_ROW_H - 1.;
        let right = (rect.left() + rect.width() * part).round();
        paint::fill(painter, rect.left(), y + 1., right, bottom, pal::SELECTION);
        let (x, text_y) = (rect.right() - 6., y + 5.);
        let value = paint::text(painter, x, text_y, value, font, ink, Align::Max);
        let x = rect.left() + 6.;
        let name = paint::elide(painter, name, font, value.left() - x - 8.);
        paint::text(painter, x, text_y, &name, font, ink, Align::Min);
    }
}

fn row(
    source: &InterruptSource,
    rate: Option<&[f64]>,
    label: &str,
    explanation: Option<&str>,
    twins: &HashSet<&str>,
) -> Row {
    let address = source.pci_address.as_deref();
    let mut tooltip = label.to_owned();
    if let Some(explanation) = explanation {
        tooltip.push('\n');
        tooltip.push_str(explanation);
    }
    tooltip.push_str("\n\n");
    tooltip.push_str(&match (source.kind(), address) {
        (Kind::Device, Some(address)) => i18n_f(n_("PCI device {}"), &[address]),
        (Kind::Device, None) => i18n_f(n_("Interrupt {}"), &[&source.id]),
        _ if source.id == source.name => i18n_f(n_("Name in the kernel: {}"), &[&source.id]),
        _ => i18n_f(
            n_("Name in the kernel: {}"),
            &[&format!("{}, {}", source.id, source.name)],
        ),
    });
    Row {
        // Two controllers of one kind are told apart by their address
        label: match address.filter(|_| twins.contains(label)) {
            Some(address) => format!("{label} {}", short_address(address)),
            None => label.to_owned(),
        },
        total: rate.map_or_else(|| "—".into(), |cores| format_rate(cores.iter().sum())),
        cells: rate.map_or_else(Vec::new, |cores| {
            let cell = |rate: &f64| Cell {
                color: rate_heat(*rate),
                text: if *rate > 0. {
                    format_rate(*rate)
                } else {
                    String::new()
                },
                tooltip: per_second_text(Some(*rate)),
            };
            cores.iter().map(cell).collect()
        }),
        tooltip,
    }
}
