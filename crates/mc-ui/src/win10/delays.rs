/* crates/mc-ui/src/win10/delays.rs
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
//! Delays tab (own design, docs/win10-spec/spec.md, "Delays tab"): when somebody had to wait for a
//! CPU, for memory or for a disk, and which programs did.

use std::collections::VecDeque;

use egui::{Align, Color32, Painter, Rect, Sense, Ui, pos2};
use mc_core::delays::{DELAY_HISTORY, DelayMeter, Delayed, Share, Shares, UnitName};
use mc_core::i18n::{i18n, i18n_f, n_};
use mc_graph::Graph;
use mc_magpie::Readings;

use super::blocks::{self, CachedMesh, hover, round_scale, time_share_text};
use super::paint::{self, Font};
use super::{listview, metrics as m, palette as pal, performance};
use crate::perf::UpdateEnv;

/// Least part of the time that is not shown as 0.0%
const LEAST: f64 = 0.0005;

struct Row {
    name: String,
    /// Last part of the control group's path
    unit: String,
    average: Shares,
    /// The newest last
    samples: VecDeque<Shares>,
}

pub struct DelaysTab {
    scroll: listview::ListState,
    meter: DelayMeter,
    /// Waits for a CPU, for memory, for a disk
    graphs: [Graph; 3],
    rows: Vec<Row>,
    /// Why there are no rows
    note: String,
    /// Time the averages cover
    period: String,
    graph_right: [String; 3],
    stats: Vec<(String, String)>,
    generation: u64,
    mesh: CachedMesh,
}

impl Default for DelaysTab {
    fn default() -> Self {
        let graph = |series, colors| blocks::graph(series, colors);
        Self {
            scroll: Default::default(),
            meter: DelayMeter::default(),
            // The whole system always has something to run while tasks wait for a CPU
            graphs: [
                graph(1, pal::CPU),
                graph(2, pal::MEMORY),
                graph(2, pal::DISK),
            ],
            rows: vec![],
            note: String::new(),
            period: String::new(),
            graph_right: Default::default(),
            stats: vec![],
            generation: 0,
            mesh: CachedMesh::default(),
        }
    }
}

/// The steps of the Processes tab
fn heat(share: f64) -> Color32 {
    match share {
        s if s >= 0.8 => pal::HEAT_LEVELS[3],
        s if s >= 0.5 => pal::HEAT_LEVELS[2],
        s if s >= 0.2 => pal::HEAT_LEVELS[1],
        s if s >= 0.05 => pal::HEAT_LEVELS[0],
        s if s >= LEAST => pal::HEAT_LOW,
        _ => pal::HEAT_ZERO,
    }
}

fn resources() -> [String; 3] {
    [i18n("CPU"), i18n("Memory"), i18n("Disk")]
}

fn explanations() -> [String; 3] {
    [
        i18n("Something was ready to run but all cores it could use were busy."),
        i18n("Something waited for memory to be freed or read back from a disk."),
        i18n("Something waited for a disk to read or write."),
    ]
}

fn full_text(share: &Share) -> Option<String> {
    let full = time_share_text(Some(share.full?));
    Some(i18n_f(n_("Nothing could go on: {}"), &[&full]))
}

impl Row {
    fn new(delayed: &Delayed) -> Self {
        Self {
            name: match delayed.name {
                UnitName::Known(name) => name.clone(),
                UnitName::Session => i18n("Programs of the session"),
            },
            unit: delayed.unit.rsplit('/').next().unwrap_or("").to_owned(),
            average: delayed.average,
            samples: delayed.samples.clone(),
        }
    }
}

impl DelaysTab {
    pub fn update(&mut self, readings: &Readings, env: &UpdateEnv) {
        if !env.presentation_only {
            self.meter.update(readings);
            self.sample();
        }
        self.format();
    }

    pub fn set_grid_offset(&mut self, offset: u32) {
        for graph in &mut self.graphs {
            graph.set_grid_offset(offset);
        }
    }

    fn sample(&mut self) {
        for (graph, share) in self.graphs.iter_mut().zip(self.meter.system()) {
            let point =
                |value: Option<f64>| vec![value.map_or(f32::NAN, |value| value as f32 * 100.)];
            let mut points = vec![point(share.map(|share| share.some))];
            if graph.groups().len() > 1 {
                points.push(point(share.and_then(|share| share.full)));
            }
            graph.add_data_point(points);
            let scale = round_scale(blocks::graph_max(graph), 10.).min(100.);
            graph.set_all_datasets_max_scale(scale as f32);
        }
    }

    fn format(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        let now = self.meter.system();
        let some = |i: usize| time_share_text(now[i].map(|share: Share| share.some));
        self.stats = [
            i18n("Waiting for a core"),
            i18n("Waiting for memory"),
            i18n("Waiting for a disk"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, label)| (label, some(i)))
        .collect();
        self.graph_right =
            std::array::from_fn(|i| format!("{:.0}%", self.graphs[i].dataset_max_scale(0)));
        let seconds = self.meter.seconds();
        self.period = if seconds > 0. {
            i18n_f(n_("Last {} s"), &[&format!("{seconds:.0}")])
        } else {
            String::new()
        };
        let worst = self.meter.worst(LEAST, m::DELAYS_TAB_ROWS);
        self.rows = worst.iter().map(Row::new).collect();
        self.note = if mc_magpie::is_flatpak() {
            i18n("Not available in Flatpak")
        } else if seconds <= 0. {
            i18n("Measuring…")
        } else if self.meter.units_known() {
            i18n("None")
        } else {
            i18n("Unknown")
        };
    }

    pub fn ui(&mut self, ui: &mut Ui, page: Rect) {
        let (caption, gap) = (m::BLOCKS_CAPTION_H, m::BLOCKS_GAP);
        let table_h = m::DELAYS_TAB_TITLE_H + self.rows.len().max(1) as f32 * m::DELAYS_TAB_ROW_H;
        let total_h =
            m::BLOCKS_HEAD_H + (caption + m::BLOCKS_GRAPH_H + gap) + (caption + table_h + gap);
        let child = performance::scrolled_page(ui, page, "delays-tab", &mut self.scroll, total_h);
        let ui = &child;
        let painter = &ui.painter().clone();
        let x0 = page.left() + m::BLOCKS_MARGIN;
        let x1 = page.right() - m::BLOCKS_MARGIN - 6.;
        let mut y = page.top() - self.scroll.offset;

        let subtitle = i18n("Part of the time in which something had to wait");
        blocks::header(ui, pos2(x0, y), x1, &i18n("Delays"), &subtitle, &self.stats);
        y += m::BLOCKS_HEAD_H;

        let (names, explanations) = (resources(), explanations());
        let graph_w = (x1 - x0 - 2. * 24.) / 3.;
        for (i, graph) in self.graphs.iter_mut().enumerate() {
            let gx0 = (x0 + i as f32 * (graph_w + 24.)).round();
            let gx1 = (gx0 + graph_w).round();
            blocks::heading(painter, gx0, gx1, y, &names[i], &self.graph_right[i]);
            let top = y + caption;
            let rect = Rect::from_min_max(pos2(gx0, top), pos2(gx1, top + m::BLOCKS_GRAPH_H));
            if ui.is_rect_visible(rect) {
                graph.paint(ui, rect);
                let mut text = explanations[i].clone();
                if graph.groups().len() > 1 {
                    text.push('\n');
                    text.push_str(&i18n(
                        "Dashed: nothing could go on, everything waited for it.",
                    ));
                }
                hover(ui, rect, ("graph", i), &text);
            }
        }
        y += caption + m::BLOCKS_GRAPH_H + gap;

        let title = i18n("Programs that had to wait");
        blocks::heading(painter, x0, x1, y, &title, &self.period);
        y += caption;
        let rect = Rect::from_min_max(pos2(x0, y), pos2(x1, y + table_h));
        self.table(ui, painter, rect, &names, &explanations);
    }

    fn table(
        &mut self,
        ui: &Ui,
        painter: &Painter,
        rect: Rect,
        names: &[String; 3],
        explanations: &[String; 3],
    ) {
        let (font, ink) = (Font::Body, pal::TEXT);
        if self.rows.is_empty() {
            let (x, y) = (rect.left(), rect.top() + 8.);
            paint::text(painter, x, y, &self.note, font, pal::LABEL, Align::Min);
            return;
        }
        let columns_x = rect.left() + m::DELAYS_TAB_NAME_W;
        let column_w = (rect.right() - columns_x) / 3.;
        let column_x = |i: usize| (columns_x + column_w * i as f32).round();
        // The last samples of a column, right of its number
        let strip = |i: usize| {
            (
                column_x(i) + m::DELAYS_TAB_VALUE_W + 6.,
                column_x(i + 1) - 10.,
            )
        };
        let sample_w = |i: usize| (strip(i).1 - strip(i).0) / DELAY_HISTORY as f32;

        for (i, name) in names.iter().enumerate() {
            let (x, y) = (strip(i).0, rect.top() + 4.);
            paint::text(painter, x, y, name, font, pal::GROUP_TEXT, Align::Min);
            let title = Rect::from_min_max(
                pos2(column_x(i), rect.top()),
                pos2(column_x(i + 1), rect.top() + m::DELAYS_TAB_TITLE_H),
            );
            hover(ui, title, ("resource", i), &explanations[i]);
        }

        let row_y = |r: usize| rect.top() + m::DELAYS_TAB_TITLE_H + r as f32 * m::DELAYS_TAB_ROW_H;
        let rows = &self.rows;
        self.mesh.paint(painter, self.generation, rect, |mesh| {
            for (r, row) in rows.iter().enumerate() {
                let (top, bottom) = (row_y(r) + 1., row_y(r + 1));
                for i in 0..3 {
                    let ((x0, x1), w) = (strip(i), sample_w(i));
                    mesh.add(x0, top, x1, bottom, pal::HEAT_ZERO);
                    for (age, shares) in row.samples.iter().rev().enumerate() {
                        let color = match shares[i] {
                            Some(share) => heat(share.some),
                            // Unknown is not zero
                            None => pal::HEAT_SEPARATOR,
                        };
                        if color != pal::HEAT_ZERO {
                            let right = x1 - age as f32 * w;
                            mesh.add(right - w, top, right, bottom, color);
                        }
                    }
                }
            }
        });

        for (r, row) in rows.iter().enumerate() {
            let line = Rect::from_min_max(
                pos2(rect.left(), row_y(r)),
                pos2(rect.right(), row_y(r + 1)),
            );
            if !ui.is_rect_visible(line) {
                continue;
            }
            let text_y = line.top() + 5.;
            let name = paint::elide(painter, &row.name, font, m::DELAYS_TAB_NAME_W - 6.);
            paint::text(painter, line.left(), text_y, &name, font, ink, Align::Min);
            for (i, share) in row.average.iter().enumerate() {
                let x = column_x(i) + m::DELAYS_TAB_VALUE_W;
                let (text, ink) = match share {
                    Some(share) if share.some >= LEAST => (time_share_text(Some(share.some)), ink),
                    Some(_) => ("0%".to_owned(), pal::LABEL),
                    None => ("—".to_owned(), pal::LABEL),
                };
                paint::text(painter, x, text_y, &text, font, ink, Align::Max);
            }

            let area = line.intersect(ui.clip_rect());
            if !area.is_positive() {
                continue;
            }
            let response = ui.interact(area, ui.id().with(("program", r)), Sense::hover());
            let Some(pos) = response.hover_pos() else {
                continue;
            };
            let mut text = format!("{}\n{}", row.name, row.unit);
            let column = (0..3).find(|&i| (column_x(i)..column_x(i + 1)).contains(&pos.x));
            if let Some((i, share)) = column.and_then(|i| Some((i, row.average[i]?))) {
                let average = time_share_text(Some(share.some));
                text.push_str(&format!("\n\n{}: {average}", names[i]));
                if let Some(full) = full_text(&share) {
                    text.push_str(&format!("\n{full}"));
                }
                let age = (strip(i).1 - pos.x) / sample_w(i);
                let sample = (age >= 0.)
                    .then(|| row.samples.iter().rev().nth(age as usize))
                    .flatten();
                if let Some(share) = sample.and_then(|shares| shares[i]) {
                    let now = time_share_text(Some(share.some));
                    text.push_str(&format!("\n{}", i18n_f(n_("At this moment: {}"), &[&now])));
                }
            }
            response.on_hover_text_at_pointer(text);
        }
    }
}
