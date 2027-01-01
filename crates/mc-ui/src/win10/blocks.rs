/* crates/mc-ui/src/win10/blocks.rs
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
//! Parts shared by the tabs of our own design that are a scrolled column of blocks: header with
//! statistics, captions, graphs and cached cells. Sizes: `metrics::BLOCKS_*`.

use std::sync::Arc;

use egui::{Align, Color32, Mesh, Painter, Pos2, Rect, Sense, Shape, Ui, pos2};
use mc_core::i18n::{i18n, i18n_f, n_};
use mc_graph::{Dataset, DatasetGroup, FillingSettings, Graph};

use super::paint::{self, Font};
use super::{palette as pal, performance};

/// A mesh kept while the data, the place, the scale and the theme stay the same.
#[derive(Default)]
pub struct CachedMesh {
    key: Option<(u64, Rect, f32, bool)>,
    mesh: Arc<Mesh>,
}

impl CachedMesh {
    pub fn paint(
        &mut self,
        painter: &Painter,
        generation: u64,
        rect: Rect,
        build: impl FnOnce(&mut Cells),
    ) {
        let ctx = painter.ctx();
        let ppp = ctx.pixels_per_point();
        let key = (generation, rect, ppp, ctx.theme() == egui::Theme::Dark);
        if self.key != Some(key) {
            let mut cells = Cells {
                mesh: Mesh::default(),
                ctx,
                ppp,
            };
            build(&mut cells);
            self.mesh = Arc::new(cells.mesh);
            self.key = Some(key);
        }
        painter.add(Shape::Mesh(self.mesh.clone()));
    }
}

/// Rectangles with edges on whole physical pixels: neighbours share an edge.
pub struct Cells<'a> {
    mesh: Mesh,
    ctx: &'a egui::Context,
    ppp: f32,
}

impl Cells<'_> {
    pub fn add(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: Color32) {
        let snap = |v: f32| (v * self.ppp).round() / self.ppp;
        let rect = Rect::from_min_max(pos2(snap(x0), snap(y0)), pos2(snap(x1), snap(y1)));
        if rect.is_positive() {
            self.mesh
                .add_colored_rect(rect, pal::resolve(self.ctx, color));
        }
    }
}

/// Smallest of 1, 2, 5, 10, 20, ... that is not below `value`.
pub fn round_scale(value: f64, floor: f64) -> f64 {
    let value = value.max(floor);
    let magnitude = 10_f64.powf(value.log10().floor());
    [1., 2., 5., 10.]
        .into_iter()
        .map(|step| step * magnitude)
        .find(|scale| *scale >= value * (1. - 1e-9))
        .unwrap_or(value)
}

pub fn rate_text(rate: Option<f64>) -> String {
    match rate {
        None => i18n("Unknown"),
        Some(rate) if rate > 0. && rate < 10. => i18n_f(n_("{}/s"), &[&format!("{rate:.1}")]),
        Some(rate) => i18n_f(n_("{}/s"), &[&format!("{rate:.0}")]),
    }
}

/// Share of time; small waits keep a digit, they are what the graph is for.
pub fn time_share_text(share: Option<f64>) -> String {
    share.map_or_else(|| i18n("Unknown"), |share| format!("{:.1}%", share * 100.))
}

pub fn frame(painter: &Painter, rect: Rect, color: Color32) {
    paint::outline(
        painter,
        rect.left(),
        rect.top(),
        rect.right() - 1.,
        rect.bottom() - 1.,
        color,
    );
}

pub fn hover(ui: &Ui, rect: Rect, key: (&str, usize), text: &str) {
    let area = rect.intersect(ui.clip_rect());
    if area.is_positive() {
        ui.interact(area, ui.id().with(key), Sense::hover())
            .on_hover_text_at_pointer(text);
    }
}

/// Title with a note at the right, and below them a row of statistics: (label, value).
pub fn header(ui: &Ui, at: Pos2, x1: f32, title: &str, note: &str, stats: &[(String, String)]) {
    let painter = ui.painter();
    let Pos2 { x: x0, y } = at;
    let (ink, label_ink) = (pal::TEXT, pal::LABEL);
    let title = paint::text(painter, x0, y + 16., title, Font::Title, ink, Align::Min);
    let note = paint::elide(painter, note, Font::Model, x1 - title.right() - 16.);
    paint::text(painter, x1, y + 24., &note, Font::Model, ink, Align::Max);
    let column = (x1 - x0) / stats.len().max(1) as f32;
    for (i, (label, value)) in stats.iter().enumerate() {
        let x = (x0 + column * i as f32).round();
        let text = paint::elide(painter, label, Font::Body, column - 10.);
        paint::text(
            painter,
            x,
            y + 60.,
            &text,
            Font::Body,
            label_ink,
            Align::Min,
        );
        paint::text(painter, x, y + 77., value, Font::StatValue, ink, Align::Min);
        let area = Rect::from_min_max(pos2(x, y + 54.), pos2(x + column - 10., y + 94.));
        if text != *label {
            hover(ui, area, ("stat", i), label);
        }
    }
}

/// Caption of a block; `left` is shortened to keep `right` whole.
pub fn heading(painter: &Painter, x0: f32, x1: f32, y: f32, left: &str, right: &str) {
    let (font, ink) = (Font::Caption, pal::LABEL);
    let right_w = if right.is_empty() {
        0.
    } else {
        paint::text(painter, x1, y, right, font, ink, Align::Max).width() + 8.
    };
    let left = paint::elide(painter, left, font, x1 - x0 - right_w);
    paint::text(painter, x0, y, &left, font, ink, Align::Min);
}

/// Graph of `series` values over time: the first one solid and filled, the others dashed.
pub fn graph(series: usize, colors: pal::DeviceColors) -> Graph {
    let mut graph = Graph::new();
    for index in 0..series {
        let mut group = DatasetGroup::new();
        if index > 0 {
            group.dataset_settings.fill = FillingSettings::None;
            group.dataset_settings.dashed = true;
        }
        // Unknown is not zero: nothing is drawn until the first rate
        group.datas = vec![Dataset::new_with_fill(f32::NAN)];
        graph.add_dataset(group);
    }
    performance::style_graph(&mut graph, colors);
    graph
}

/// Largest known value in the graph, 0 if there is none.
pub fn graph_max(graph: &Graph) -> f64 {
    graph
        .groups()
        .iter()
        .flat_map(|group| &group.datas)
        .flat_map(|set| set.get_data())
        .filter(|value| value.is_finite())
        .fold(0_f32, f32::max) as f64
}
