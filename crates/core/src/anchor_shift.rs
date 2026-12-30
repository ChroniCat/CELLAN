//! One rule for how drawings follow inserted, deleted and moved rows or columns.
//!
//! A drawing keeps the behaviour its file asks for: it moves and stretches with the cells,
//! only moves, or stays where it is on the sheet. The far edge is half-open. A drawing that
//! ends exactly on a cell border does not occupy the cell behind that border, so inserting
//! there leaves it alone.

use crate::layout::Axis;
use crate::model::Sheet;
use crate::pic::{PicturePlacement, clamp_cell_offset_px, px_to_emu, visible_axis_cow};
use crate::textbox::AnchorEditAs;

/// Both edges of a drawing along one axis, each as (index, offset in EMU).
type Span = ((u32, i64), (u32, i64));
type Point = (u32, i64, u32, i64);

/// How indices of the edited axis move.
pub(crate) struct AnchorMap<'a> {
    pub rows: bool,
    /// New index of a surviving row or column.
    pub exact: &'a dyn Fn(u32) -> Option<u32>,
    /// New index of an edge inside a row or column, also when that one was removed.
    pub point: &'a dyn Fn(u32) -> u32,
    /// New index of a far edge that lies on the border in front of the given index.
    pub border: &'a dyn Fn(u32) -> u32,
    /// Closed ranges that a move keeps together. `None`: the move tears the range apart.
    pub range: Option<&'a dyn Fn(u32, u32) -> Option<(u32, u32)>>,
}

impl AnchorMap<'_> {
    fn limit(&self) -> u32 {
        if self.rows { crate::sync::MAX_ROWS - 1 } else { crate::sync::MAX_COLS - 1 }
    }

    /// Move and stretch with the cells.
    fn follow(&self, ((a, da), (b, db)): Span) -> Span {
        let border = db == 0 && b > a;
        let last = if border { b - 1 } else { b };
        let kept = self.range.and_then(|range| range(a, last));
        let (na, nb) = match kept {
            Some((lo, hi)) => (lo, if border { hi + 1 } else { hi }),
            None => ((self.point)(a), if border { (self.border)(b) } else { (self.point)(b) }),
        };
        let na = na.min(self.limit());
        let nb = nb.clamp(na, self.limit());
        ((na, da), (nb, if na == nb && a != b { db.max(da) } else { db }))
    }

    /// Move with the first cell and keep the size measured before the edit.
    fn carry(&self, span: Span, size: f32, axis: &Axis) -> Span {
        let ((a, da), (b, db)) = span;
        let last = if db == 0 && b > a { b - 1 } else { b };
        let kept = match self.range {
            Some(range) => range(a, last),
            None => (self.exact)(a).zip((self.exact)(last)),
        };
        if let Some((lo, hi)) = kept
            && hi >= lo
            && hi - lo == last - a
            && hi + (b - last) <= self.limit()
        {
            return ((lo, da), (hi + (b - last), db));
        }
        let na = (self.point)(a).min(self.limit());
        let from = axis.pos(na) + clamp_cell_offset_px(da, axis.size(na));
        ((na, da), locate(axis, from + size, na, self.limit()))
    }

    /// Stay at the place on the sheet measured before the edit.
    fn pin(&self, span: Span, (lo, hi): (f32, f32), axis: &Axis) -> Span {
        let (now_lo, now_hi) = measure(span, axis);
        if (now_lo - lo).abs() < 0.05 && (now_hi - hi).abs() < 0.05 {
            return span;
        }
        let from = locate(axis, lo, 0, self.limit());
        (from, locate(axis, hi, from.0, self.limit()))
    }

    fn place(&self, mode: AnchorEditAs, span: Span, before: Option<(f32, f32)>, axis: &Axis) -> Span {
        match (mode, before) {
            (AnchorEditAs::OneCell, Some((lo, hi))) => self.carry(span, (hi - lo).max(0.0), axis),
            (AnchorEditAs::Absolute, Some(bounds)) => self.pin(span, bounds, axis),
            (AnchorEditAs::Absolute, None) => span,
            _ => self.follow(span),
        }
    }

    /// Both corners of a drawing whose offsets are kept in the corner points.
    fn corners(
        &self,
        mode: AnchorEditAs,
        from: &mut Point,
        to: &mut Point,
        before: Option<(f32, f32)>,
        axis: &Axis,
    ) -> bool {
        let old = (*from, *to);
        let span = corner_span(self.rows, from, to);
        let (a, b) = self.place(mode, span, before, axis);
        if self.rows {
            (from.2, from.3, to.2, to.3) = (a.0, a.1, b.0, b.1);
        } else {
            (from.0, from.1, to.0, to.1) = (a.0, a.1, b.0, b.1);
        }
        old != (*from, *to)
    }
}

fn corner_span(rows: bool, from: &Point, to: &Point) -> Span {
    if rows { ((from.2, from.3), (to.2, to.3)) } else { ((from.0, from.1), (to.0, to.1)) }
}

fn measure(((a, da), (b, db)): Span, axis: &Axis) -> (f32, f32) {
    let edge = |i: u32, off: i64| axis.pos(i) + clamp_cell_offset_px(off, axis.size(i));
    (edge(a, da), edge(b, db))
}

fn locate(axis: &Axis, px: f32, min: u32, max: u32) -> (u32, i64) {
    let i = axis.index_at(px.max(0.0)).clamp(min, max);
    (i, px_to_emu((px - axis.pos(i)).clamp(0.0, axis.size(i).max(0.0))))
}

/// Bounds along the edited axis of the drawings whose size or place must survive the edit.
#[derive(Default)]
pub(crate) struct AnchorBounds {
    pictures: Vec<Option<(f32, f32)>>,
    textboxes: Vec<Option<(f32, f32)>>,
    foreign: Vec<Option<(f32, f32)>>,
    display: Vec<Option<(f32, f32)>>,
}

impl Sheet {
    fn drawing_axis(&self, rows: bool) -> std::borrow::Cow<'_, Axis> {
        if rows {
            visible_axis_cow(&self.rows, &self.hidden_rows, Some(&self.hidden_rows_user))
        } else {
            visible_axis_cow(&self.cols, &self.hidden_cols, None)
        }
    }

    /// Call before the row or column sizes change.
    pub(crate) fn drawing_bounds(&self, rows: bool) -> AnchorBounds {
        let sized = |mode: AnchorEditAs| mode != AnchorEditAs::TwoCell;
        let any = self.pictures.iter().any(|p| matches!(p.placement, PicturePlacement::TwoCell { edit_as } if sized(edit_as)))
            || self.textboxes.iter().any(|t| sized(t.edit_as))
            || self.foreign_anchors.iter().any(|f| f.to.is_some() && sized(f.edit_as))
            || self.display_shapes.iter().any(|d| sized(d.edit_as));
        if !any {
            return AnchorBounds::default();
        }
        let axis = self.drawing_axis(rows);
        let of = |mode: AnchorEditAs, from: &Point, to: &Point| {
            sized(mode).then(|| measure(corner_span(rows, from, to), &axis))
        };
        AnchorBounds {
            pictures: self
                .pictures
                .iter()
                .map(|p| match p.placement {
                    PicturePlacement::TwoCell { edit_as } if sized(edit_as) => {
                        Some(measure(picture_span(rows, p), &axis))
                    }
                    _ => None,
                })
                .collect(),
            textboxes: self.textboxes.iter().map(|t| of(t.edit_as, &t.from, &t.to)).collect(),
            foreign: self
                .foreign_anchors
                .iter()
                .map(|f| f.to.as_ref().and_then(|to| of(f.edit_as, &f.from, to)))
                .collect(),
            display: self.display_shapes.iter().map(|d| of(d.edit_as, &d.from, &d.to)).collect(),
        }
    }

    /// Call after sizes and hidden rows or columns have moved.
    pub(crate) fn move_drawings(&mut self, map: &AnchorMap, before: &AnchorBounds) {
        if self.pictures.is_empty()
            && self.textboxes.is_empty()
            && self.foreign_anchors.is_empty()
            && self.display_shapes.is_empty()
        {
            return;
        }
        let rows = map.rows;
        let bounds = |list: &[Option<(f32, f32)>], i: usize| list.get(i).copied().flatten();

        let mut pictures = std::mem::take(&mut self.pictures);
        let mut textboxes = std::mem::take(&mut self.textboxes);
        let mut foreign = std::mem::take(&mut self.foreign_anchors);
        let mut display = std::mem::take(&mut self.display_shapes);
        let (mut pics, mut boxes, mut others) = (false, false, false);
        {
            let axis = self.drawing_axis(rows);
            let cross = pictures
                .iter()
                .any(|p| !matches!(p.placement, PicturePlacement::TwoCell { .. }))
                .then(|| self.drawing_axis(!rows));
            for (i, pic) in pictures.iter_mut().enumerate() {
                let old = (pic.rect, pic.off);
                match pic.placement {
                    PicturePlacement::TwoCell { edit_as } => {
                        let (a, b) =
                            map.place(edit_as, picture_span(rows, pic), bounds(&before.pictures, i), &axis);
                        if rows {
                            (pic.rect.0, pic.off[1], pic.rect.2, pic.off[3]) = (a.0, a.1, b.0, b.1);
                        } else {
                            (pic.rect.1, pic.off[0], pic.rect.3, pic.off[2]) = (a.0, a.1, b.0, b.1);
                        }
                    }
                    PicturePlacement::OneCell { .. } | PicturePlacement::Absolute { .. } => {
                        if matches!(pic.placement, PicturePlacement::OneCell { .. }) {
                            let first = if rows { &mut pic.rect.0 } else { &mut pic.rect.1 };
                            *first = (map.point)(*first).min(map.limit());
                        }
                        if let Some(cross) = &cross {
                            let (cols, lines) = if rows { (cross, &axis) } else { (&axis, cross) };
                            pic.reconcile_rect(cols, lines);
                        }
                    }
                }
                pics |= old != (pic.rect, pic.off);
            }
            for (i, t) in textboxes.iter_mut().enumerate() {
                boxes |= map.corners(t.edit_as, &mut t.from, &mut t.to, bounds(&before.textboxes, i), &axis);
            }
            for (i, f) in foreign.iter_mut().enumerate() {
                if let Some(to) = &mut f.to {
                    others |= map.corners(f.edit_as, &mut f.from, to, bounds(&before.foreign, i), &axis);
                } else if f.edit_as != AnchorEditAs::Absolute {
                    let first = if rows { &mut f.from.2 } else { &mut f.from.0 };
                    let next = (map.point)(*first).min(map.limit());
                    others |= next != *first;
                    *first = next;
                }
            }
            for (i, d) in display.iter_mut().enumerate() {
                map.corners(d.edit_as, &mut d.from, &mut d.to, bounds(&before.display, i), &axis);
            }
        }
        self.pictures = pictures;
        self.textboxes = textboxes;
        self.foreign_anchors = foreign;
        self.display_shapes = display;
        self.pictures_dirty |= pics;
        self.textboxes_dirty |= boxes;
        self.foreign_anchors_dirty |= others;
    }
}

fn picture_span(rows: bool, pic: &crate::pic::Picture) -> Span {
    let (r1, c1, r2, c2) = pic.rect;
    let [x1, y1, x2, y2] = pic.off;
    if rows { ((r1, y1), (r2, y2)) } else { ((c1, x1), (c2, x2)) }
}
