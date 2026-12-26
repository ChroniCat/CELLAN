//! How a picture looks, in the workbook and in the file.
//!
//! In the workbook the crop, flips and rotation apply to the picture as it is shown, which for a
//! phone photo is upright: the EXIF orientation has been followed already. WPS and Excel ignore
//! that tag. Their files give the crop, flips and rotation of the stored pixels, and the anchor is
//! the box around the upright photo. The two only differ for photos that have the tag.

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PicLook {
    /// Clockwise, 0 to 360 degrees, applied after the flips.
    pub(crate) rot_deg: f32,
    pub(crate) flip_h: bool,
    pub(crate) flip_v: bool,
    /// Left, top, right, bottom of the pixels before the flips.
    pub(crate) crop: [f32; 4],
}

/// What turns stored pixels upright: a mirroring of left and right, then clockwise quarter turns.
fn upright(orientation: u8) -> (bool, u8) {
    match orientation {
        2 => (true, 0),
        3 => (false, 2),
        4 => (true, 2),
        5 => (true, 3),
        6 => (false, 1),
        7 => (true, 1),
        8 => (false, 3),
        _ => (false, 0),
    }
}

/// Whether the orientation turns the photo, rather than only mirroring it or leaving it alone.
pub(crate) fn is_turned(orientation: u8) -> bool {
    upright(orientation).1 != 0
}

/// Whether a picture turned this far lies across its frame. WPS and Excel then give the anchor the
/// box of the frame turned by a quarter: as wide as the frame is high, around the same middle.
pub(crate) fn lies_across(rot_deg: f32) -> bool {
    // As precise as the angles in a file.
    let rot = (f64::from(rot_deg) * 60_000.0).round().rem_euclid(180.0 * 60_000.0) / 60_000.0;
    (45.0..135.0).contains(&rot)
}

/// The sides of a picture after clockwise quarter turns.
fn turn_sides([l, t, r, b]: [f32; 4], quarters: u8) -> [f32; 4] {
    match quarters % 4 {
        1 => [b, l, t, r],
        2 => [r, b, l, t],
        3 => [t, r, b, l],
        _ => [l, t, r, b],
    }
}

fn mirror_sides([l, t, r, b]: [f32; 4], mirror: bool) -> [f32; 4] {
    if mirror { [r, t, l, b] } else { [l, t, r, b] }
}

fn degrees(rot: f32) -> f32 {
    let rot = if rot.is_finite() { rot.rem_euclid(360.0) } else { 0.0 };
    if rot >= 360.0 { 0.0 } else { rot }
}

impl PicLook {
    pub(crate) fn of(pic: &crate::pic::Picture) -> Self {
        Self { rot_deg: pic.rot_deg, flip_h: pic.flip_h, flip_v: pic.flip_v, crop: pic.crop }
    }

    /// From the stored pixels, as in the file, to the upright photo.
    pub(crate) fn of_upright(self, orientation: u8) -> Self {
        let (mirror, quarters) = upright(orientation);
        if (mirror, quarters) == (false, 0) {
            return self;
        }
        let (h, v) = (self.flip_h != mirror, self.flip_v);
        let (flip_h, flip_v) = if quarters % 2 == 1 { (v, h) } else { (h, v) };
        Self {
            rot_deg: degrees(self.rot_deg - 90.0 * f32::from(quarters)),
            flip_h,
            flip_v,
            crop: turn_sides(mirror_sides(self.crop, mirror), quarters),
        }
    }

    /// From the upright photo to the stored pixels. Undoes [`Self::of_upright`].
    pub(crate) fn of_stored(self, orientation: u8) -> Self {
        let (mirror, quarters) = upright(orientation);
        if (mirror, quarters) == (false, 0) {
            return self;
        }
        let (h, v) =
            if quarters % 2 == 1 { (self.flip_v, self.flip_h) } else { (self.flip_h, self.flip_v) };
        Self {
            rot_deg: degrees(degrees(self.rot_deg) + 90.0 * f32::from(quarters)),
            flip_h: h != mirror,
            flip_v: v,
            crop: mirror_sides(turn_sides(self.crop, 4 - quarters), mirror),
        }
    }

    /// Whether both look the same, give or take what a file rounds.
    pub(crate) fn same(self, other: Self) -> bool {
        let apart = (self.rot_deg - other.rot_deg).rem_euclid(360.0);
        apart.min(360.0 - apart) < 0.05
            && self.flip_h == other.flip_h
            && self.flip_v == other.flip_v
            && self.crop.iter().zip(&other.crop).all(|(a, b)| (a - b).abs() < 1e-3)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where a point of the pixels, from -1 to 1 around the middle, is shown.
    fn show(look: PicLook, (x, y): (f32, f32)) -> (f32, f32) {
        let x = if look.flip_h { -x } else { x };
        let y = if look.flip_v { -y } else { y };
        let (sin, cos) = look.rot_deg.to_radians().sin_cos();
        (x * cos - y * sin, x * sin + y * cos)
    }

    /// Where following the EXIF orientation puts a point of the stored pixels.
    fn stand_up(orientation: u8, (x, y): (f32, f32)) -> (f32, f32) {
        match orientation {
            2 => (-x, y),
            3 => (-x, -y),
            4 => (x, -y),
            5 => (y, x),
            6 => (-y, x),
            7 => (-y, -x),
            8 => (y, -x),
            _ => (x, y),
        }
    }

    #[test]
    fn stored_and_upright_looks_show_every_photo_the_same() {
        let close = |a: (f32, f32), b: (f32, f32)| (a.0 - b.0).abs() < 1e-4 && (a.1 - b.1).abs() < 1e-4;
        let [l, t, r, b] = [0.1, 0.2, 0.3, 0.4f32];
        for orientation in 1..=8u8 {
            for (flip_h, flip_v) in [(false, false), (true, false), (false, true), (true, true)] {
                for rot_deg in [0.0, 30.0, 90.0, 180.0, 270.0] {
                    let file = PicLook { rot_deg, flip_h, flip_v, crop: [l, t, r, b] };
                    let shown = file.of_upright(orientation);
                    let at = (0.3, -0.8);
                    assert!(
                        close(show(file, at), show(shown, stand_up(orientation, at))),
                        "orientation {orientation}, {file:?} became {shown:?}"
                    );
                    // The corners of the crop, from the same places in the pixels.
                    let corner = |[l, t, r, b]: [f32; 4]| [(2.0 * l - 1.0, 2.0 * t - 1.0), (1.0 - 2.0 * r, 1.0 - 2.0 * b)];
                    let kept = corner(file.crop).map(|p| stand_up(orientation, p));
                    let want = corner(shown.crop);
                    let span = |a: f32, b: f32| (a.min(b), a.max(b));
                    assert!(close(span(kept[0].0, kept[1].0), span(want[0].0, want[1].0)));
                    assert!(close(span(kept[0].1, kept[1].1), span(want[0].1, want[1].1)));

                    assert!(shown.of_stored(orientation).same(file), "orientation {orientation}, {file:?}");
                }
            }
        }
    }
}
