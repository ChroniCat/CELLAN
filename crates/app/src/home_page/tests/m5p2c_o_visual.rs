#![cfg(test)]

use super::*;
use crate::i18n::{self, AppLang};
use crate::test_env::TestEnv;
use egui::epaint::Shape;

fn climates() -> [(AppLang, theme::AppTheme, f32, f32); 4] {
    use theme::AppTheme::*;
    [
        (AppLang::ZhCn, Light, 1280., 1.0),
        (AppLang::EnUs, Dark, 470., 1.25),
        (AppLang::ZhCn, HighContrast, 376., 1.5),
        (AppLang::EnUs, Light, 320., 1.0),
    ]
}

fn probe(lang: AppLang, style: theme::AppTheme, width: f32, scale: f32) -> HomeProbe {
    i18n::set_current_lang(lang);
    let p = HomeProbe::new(width, 620., scale);
    theme::apply_app_theme(&p.ctx, style);
    p
}

// 核对页面实际提交给 egui 的绘制图元，避免只有可点击区域、没有按钮。
fn button_paint(output: &egui::FullOutput, area: Rect) -> (Color32, Stroke) {
    fn find(shape: &Shape, area: Rect) -> Option<(Color32, Stroke)> {
        match shape {
            Shape::Rect(r)
                if r.rect.center().distance(area.center()) < 1.5
                    && (r.rect.width() - area.width()).abs() < 5.
                    && (r.rect.height() - area.height()).abs() < 5.
                    && r.fill != Color32::TRANSPARENT =>
            {
                Some((r.fill, r.stroke))
            }
            Shape::Vec(inner) => inner.iter().find_map(|s| find(s, area)),
            _ => None,
        }
    }
    output
        .shapes
        .iter()
        .filter(|item| item.clip_rect.contains(area.center()))
        .find_map(|item| find(&item.shape, area))
        .unwrap_or_else(|| panic!("no filled button at {area:?}"))
}

fn has_top_glint(shape: &Shape, button: Rect) -> bool {
    match shape {
        Shape::LineSegment {
            points: [a, b],
            stroke,
        } => {
            (a.y - b.y).abs() <= 0.5
                && (a.x - b.x).abs() > button.width() * 0.7
                && (a.y - button.top()).abs() < 3.
                && button.contains(a.lerp(*b, 0.5))
                && stroke.color.a() > 0
        }
        Shape::Vec(v) => v.iter().any(|s| has_top_glint(s, button)),
        _ => false,
    }
}

#[test]
fn prune_missing_is_an_outlined_button_with_hover_and_one_action() {
    let env = TestEnv::new("home-prune-button");
    let _controls = env.chinese_controls();
    for (lang, style, width, scale) in climates() {
        let mut p = probe(lang, style, width, scale);
        p.entries.push(HomeRecentEntry {
            lower_haystack: "book.csv".into(),
            path: env.path("book.csv"),
            name: "book.csv".into(),
            short_dir: "docs".into(),
            pinned: false,
            size_txt: "—".into(),
            modified_ms: None,
        });
        let name = pick("清理失效", "Clean Missing");
        let rect = p.button(name);
        let search = p.ctx.read_response(egui::Id::new("home_search")).unwrap();
        assert!(
            rect.left() > search.rect.right(),
            "{rect:?} overlaps {:?}",
            search.rect
        );
        let idle = button_paint(&p.frame(vec![]).0, rect);
        assert!(idle.1.width > 0. && idle.1.color.a() > 0);
        assert_ne!(idle.0, idle.1.color);
        let over = button_paint(
            &p.frame(vec![egui::Event::PointerMoved(rect.center())]).0,
            rect,
        );
        assert_ne!(over.0, idle.0);
        assert_eq!(over.1.color, theme::palette().accent);
        assert!(matches!(
            p.click_at(rect.center()).as_slice(),
            [HomePageAction::PruneMissingRecent]
        ));
        p.query = "book".into();
        assert!(p.buttons(name).is_empty(), "搜索中不允许清理整个列表");
    }
}

#[test]
fn gallery_add_is_flat_compact_aligned_and_clickable_at_each_scale() {
    let env = TestEnv::new("home-gallery-add");
    let _controls = env.chinese_controls();
    for (lang, style, width, scale) in climates() {
        let mut p = probe(lang, style, width, scale);
        assert!(p.click(pick("模板库", "Templates")).is_empty());
        let label = pick("添加文件…", "Add File…");
        let add = p.button(label);
        let back = p.button(pick("返回主页", "Back to Home"));
        assert!(add.right() < back.left(), "{add:?}, {back:?}");
        assert!((add.height() - 28.).abs() <= 1. && (add.height() - back.height()).abs() <= 1.);
        assert!((add.center().y - back.center().y).abs() <= 1.);
        let idle = p.frame(vec![]).0;
        assert!(!idle.shapes.iter().any(|s| has_top_glint(&s.shape, add)));
        let (face, stroke) = button_paint(&idle, add);
        assert_eq!(face, theme::palette().accent);
        assert!(stroke.width == 0. || stroke.color.a() == 0);
        let hover = p.frame(vec![egui::Event::PointerMoved(add.center())]).0;
        assert_eq!(button_paint(&hover, add).0, theme::palette().accent_hover);
        assert!(!hover.shapes.iter().any(|s| has_top_glint(&s.shape, add)));
        assert!(matches!(
            p.click_at(add.center()).as_slice(),
            [HomePageAction::AddTemplateFiles]
        ));
        assert!(p.click_at(back.center()).is_empty());
        assert!(p.buttons(label).is_empty());
    }
}
