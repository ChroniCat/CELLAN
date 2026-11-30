//! Bidirectional cell/screen coordinates shared by painting, hit testing, and floating objects.
use super::{PAGE_GAP, PAGE_PAD, PageGeo};
use eframe::egui::{self, Pos2, Rect};
use sheetcore::layout::Axis;

struct PageAxis<'a> {
    breaks: &'a [f32],
    scale: f32,
    paper: f32,
    margin: f32,
    origin: f32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{pos2, vec2};

    #[test]
    fn frozen_and_split_panes_hit_the_cell_at_its_painted_position() {
        let mut cols = Axis::new(40.);
        cols.set(1, 65.);
        let rows = Axis::new(22.);
        let rect = Rect::from_min_size(pos2(100., 50.), vec2(380., 250.));
        let make = |split, secondary| {
            GridViewport::new(
                rect,
                vec2(35., 20.),
                pos2(175., 92.),
                (&cols, &rows),
                (1, 1),
                vec2(65., 44.),
                secondary,
                split,
                None,
                1.,
            )
        };
        let frozen = make(false, vec2(0., 0.));
        assert_eq!(frozen.x.index_at(frozen.x.position(0) + 1.), 0);
        assert_eq!(frozen.y.index_at(frozen.y.position(0) + 1.), 0);
        assert_eq!(frozen.x.index_at(frozen.x.position(2) + 1.), 2);
        assert_eq!(frozen.y.index_at(frozen.y.position(3) + 1.), 3);
        let split = make(true, vec2(40., 22.));
        assert_eq!(split.x.index_at(split.x.frozen(1) + 1.), 1);
        assert_eq!(split.y.index_at(split.y.frozen(1) + 1.), 1);
        assert_eq!(split.x.index_at(split.x.position(3) + 1.), 3);

        // Trailing edge of last frozen row/col must stay in the frozen pane when scrolled,
        // rather than jumping into the scrolled body like position(frozen_index).
        let scrolled = GridViewport::new(
            rect,
            vec2(35., 20.),
            pos2(175., 92.),
            (&cols, &rows),
            (1, 1),
            vec2(500., 400.),
            vec2(0., 0.),
            false,
            None,
            1.,
        );
        assert!(scrolled.x.end_position(0) > scrolled.x.position(0));
        assert_eq!(scrolled.x.end_position(0), scrolled.x.position(0) + cols.size(0));
        assert!(scrolled.y.end_position(0) > scrolled.y.position(0));
        assert_eq!(scrolled.y.end_position(0), scrolled.y.position(0) + rows.size(0));
    }
}

pub(super) struct PaneAxis<'a> {
    pub(super) axis: &'a Axis,
    pub(super) header_end: f32,
    pub(super) body_start: f32,
    pub(super) scroll: f32,
    pub(super) frozen_index: u32,
    split_scroll: f32,
    edge: f32,
    split: bool,
    limit: u32,
    frozen_extent: f32,
    page: Option<PageAxis<'a>>,
}

impl PaneAxis<'_> {
    pub(super) fn body(&self, index: u32) -> f32 {
        let pos = self.axis.pos(index);
        if let Some(page) = &self.page {
            let rel = (pos - page.origin) * page.scale;
            let n = page.breaks.partition_point(|&b| b <= rel);
            let start = n.checked_sub(1).map_or(0.0, |i| page.breaks[i]);
            self.body_start
                + PAGE_PAD
                + page.margin
                + ((rel - start) + n as f32 * (page.paper + PAGE_GAP))
                - self.scroll
        } else {
            self.body_start + pos - self.frozen_extent - self.scroll
        }
    }

    pub(super) fn frozen(&self, index: u32) -> f32 {
        self.header_end + self.axis.pos(index) - self.split_scroll
    }

    pub(super) fn position(&self, index: u32) -> f32 {
        if !self.split {
            return if index < self.frozen_index {
                self.frozen(index)
            } else {
                self.body(index)
            };
        }
        let body = self.body(index);
        if body >= self.body_start && body < self.edge {
            return body;
        }
        let secondary = self.frozen(index);
        if self.frozen_index > 0
            && secondary + self.axis.size(index) > self.header_end
            && secondary < self.body_start
        {
            secondary
        } else {
            body
        }
    }

    /// Trailing edge pixel of `index` (`position(index) + size(index)`), staying
    /// inside the frozen pane when `index == frozen_index - 1` instead of jumping
    /// into the scrolled body region like `position(index + 1)`.
    pub(super) fn end_position(&self, index: u32) -> f32 {
        self.position(index) + self.axis.size(index)
    }

    pub(super) fn index_at(&self, pixel: f32) -> u32 {
        if self.page.is_some() {
            let (mut lo, mut hi) = (0, self.limit);
            while lo < hi {
                let mid = (lo + hi + 1) / 2;
                if self.body(mid) <= pixel {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            lo
        } else if self.frozen_index > 0 && pixel < self.body_start {
            self.axis
                .index_at((self.split_scroll + pixel - self.header_end).max(0.0))
        } else {
            self.axis
                .index_at((self.frozen_extent + self.scroll + (pixel - self.body_start)).max(0.0))
        }
    }
}

pub(super) struct GridViewport<'a> {
    pub(super) x: PaneAxis<'a>,
    pub(super) y: PaneAxis<'a>,
    pub(super) rect: Rect,
    pub(super) header: egui::Vec2,
    pub(super) page: Option<&'a PageGeo>,
    pub(super) split: bool,
    pub(super) zoom: f32,
}

impl<'a> GridViewport<'a> {
    pub(super) fn new(
        rect: Rect,
        header: egui::Vec2,
        body: Pos2,
        axes: (&'a Axis, &'a Axis),
        frozen: (u32, u32),
        scroll: egui::Vec2,
        split_scroll: egui::Vec2,
        split: bool,
        page: Option<&'a PageGeo>,
        zoom: f32,
    ) -> Self {
        let x = PaneAxis {
            axis: axes.0,
            header_end: rect.left() + header.x,
            body_start: body.x,
            scroll: scroll.x,
            frozen_index: frozen.1,
            split_scroll: split_scroll.x,
            edge: rect.right(),
            split,
            limit: 16_383,
            frozen_extent: axes.0.pos(frozen.1),
            page: page.map(|g| PageAxis {
                breaks: &g.bx,
                scale: g.scale,
                paper: g.paper_w,
                margin: g.ml,
                origin: g.origin_x,
            }),
        };
        let y = PaneAxis {
            axis: axes.1,
            header_end: rect.top() + header.y,
            body_start: body.y,
            scroll: scroll.y,
            frozen_index: frozen.0,
            split_scroll: split_scroll.y,
            edge: rect.bottom(),
            split,
            limit: 1_048_575,
            frozen_extent: axes.1.pos(frozen.0),
            page: page.map(|g| PageAxis {
                breaks: &g.by,
                scale: g.scale,
                paper: g.paper_h,
                margin: g.mt,
                origin: g.origin_y,
            }),
        };
        Self {
            x,
            y,
            rect,
            header,
            page,
            split,
            zoom: zoom.clamp(0.1, 4.0),
        }
    }

    pub(super) fn picture_rect(&self, p: &sheetcore::pic::Picture) -> Rect {
        let (r1, c1, r2, c2) = p.rect;
        let offset = |emu: i64| emu as f32 / 9525.0 * self.zoom;
        Rect::from_min_max(
            egui::pos2(
                self.x.position(c1) + offset(p.off[0]),
                self.y.position(r1) + offset(p.off[1]),
            ),
            egui::pos2(
                self.x.position(c2) + offset(p.off[2]),
                self.y.position(r2) + offset(p.off[3]),
            ),
        )
    }

    pub(super) fn chart_rect(&self, ch: &sheetcore::charts::Chart) -> Rect {
        let (r1, c1, r2, c2) = ch.anchor;
        Rect::from_min_max(
            egui::pos2(self.x.position(c1), self.y.position(r1)),
            egui::pos2(self.x.position(c2), self.y.position(r2)),
        )
    }

    /// A chart is behind the picture at its stored depth.
    pub(super) fn top_object(&self, sh: &sheetcore::Sheet, pos: Pos2) -> Option<(bool, usize)> {
        let cp = sh
            .charts
            .iter()
            .enumerate()
            .filter(|(_, ch)| self.chart_rect(ch).contains(pos))
            .map(|(i, ch)| ((ch.picture_depth.min(sh.pictures.len()), 0, i), (true, i)));
        let pp = sh
            .pictures
            .iter()
            .enumerate()
            .filter(|(_, p)| self.picture_rect(p).contains(pos))
            .map(|(i, _)| ((i, 1, i), (false, i)));
        cp.chain(pp).max_by_key(|o| o.0).map(|o| o.1)
    }
}
