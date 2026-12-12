//! 普通筛选和透视筛选共享的三态复选框。布局、命中区域和交互由所在行持有。

use crate::theme::ThemePalette;
use eframe::egui::{Painter, Rect, Stroke, StrokeKind, Vec2};

pub(crate) fn paint_tristate_check(
    p: &Painter,
    boxr: Rect,
    pal: ThemePalette,
    checked: bool,
    mixed: bool,
) {
    let active = checked || mixed;
    let fill = if active { pal.accent } else { pal.card_bg };
    let border = if active { pal.accent } else { pal.text_muted };
    p.rect(
        boxr,
        3.0,
        fill,
        Stroke::new(1.0_f32, border),
        StrokeKind::Inside,
    );
    let size = boxr.width().min(boxr.height());
    if mixed {
        let dash = Rect::from_center_size(boxr.center(), Vec2::new(size * 0.55, 1.6));
        p.rect_filled(dash, 0.0, pal.on_accent());
    } else if checked {
        super::paint_check(p, boxr.center(), size * 0.8, pal.on_accent());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{AppAccent, AppTheme, palette_for_accent};
    use eframe::egui::{Context, Shape, pos2};

    #[test]
    fn tristate_marks_use_the_active_theme_ink() {
        let _env = crate::test_env::TestEnv::new("tristate-marks");
        let ctx = Context::default();
        let boxr = Rect::from_center_size(pos2(16.0, 16.0), Vec2::splat(13.5));
        for theme in [
            AppTheme::Light,
            AppTheme::EyeCare,
            AppTheme::Dark,
            AppTheme::HighContrast,
        ] {
            for accent in AppAccent::ALL {
                let pal = palette_for_accent(theme, accent);
                for (checked, mixed) in [(false, false), (true, false), (false, true), (true, true)]
                {
                    let out = ctx.run(Default::default(), |ctx| {
                        paint_tristate_check(&ctx.debug_painter(), boxr, pal, checked, mixed);
                    });
                    let mut fill = None;
                    let mut strokes = 0;
                    let mut dash = false;
                    for shape in &out.shapes {
                        match &shape.shape {
                            Shape::Rect(r) if r.rect == boxr => fill = Some(r.fill),
                            Shape::Rect(r) if r.rect.contains(boxr.center()) => {
                                assert!(r.rect.width() > r.rect.height());
                                assert_eq!(r.fill, pal.on_accent());
                                dash = true;
                            }
                            Shape::LineSegment { points, stroke } => {
                                assert!(points.iter().all(|&p| boxr.contains(p)));
                                assert_eq!(stroke.color, pal.on_accent());
                                strokes += 1;
                            }
                            _ => {}
                        }
                    }
                    assert_eq!(
                        fill,
                        Some(if checked || mixed {
                            pal.accent
                        } else {
                            pal.card_bg
                        })
                    );
                    assert_eq!(dash, mixed);
                    assert_eq!(strokes, if checked && !mixed { 2 } else { 0 });
                }
            }
        }
    }
}
