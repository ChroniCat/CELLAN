//! Application preferences for cell error checking, stored in errorcheck.ini.

use std::fmt::Write;

use crate::{i18n::pick, ui_kit};
use eframe::egui;
use sheetcore::errors::ErrorCheckRules;

#[derive(Clone, Debug, PartialEq)]
pub struct ErrorCheckOptions {
    pub background: bool,
    pub rules: ErrorCheckRules,
    pub color: [u8; 3],
}

impl Default for ErrorCheckOptions {
    fn default() -> Self {
        Self {
            background: true,
            rules: ErrorCheckRules::default(),
            color: [40, 160, 40],
        }
    }
}

fn path() -> Option<std::path::PathBuf> {
    Some(crate::update::app_dir_opt()?.join("errorcheck.ini"))
}

struct RuleOption {
    key: &'static str,
    zh: &'static str,
    en: &'static str,
    value: fn(&mut ErrorCheckRules) -> &mut bool,
}

impl RuleOption {
    const fn new(
        key: &'static str,
        zh: &'static str,
        en: &'static str,
        value: fn(&mut ErrorCheckRules) -> &mut bool,
    ) -> Self {
        Self { key, zh, en, value }
    }
}

const RULE_OPTIONS: &[RuleOption] = &[
    RuleOption::new(
        "check_errors",
        "公式计算出错误值",
        "Formulas that return an error",
        |r| &mut r.formula_errors,
    ),
    RuleOption::new(
        "check_text",
        "数字以文本形式存储",
        "Numbers stored as text",
        |r| &mut r.number_as_text,
    ),
    RuleOption::new(
        "inconsistent_formula",
        "与相邻公式不一致的公式",
        "Formulas inconsistent with neighboring formulas",
        |r| &mut r.inconsistent_formula,
    ),
    RuleOption::new(
        "whitespace",
        "单元格内容前后有空字符串（空格等空白字符）",
        "Text with leading or trailing whitespace",
        |r| &mut r.whitespace,
    ),
];

impl ErrorCheckOptions {
    pub fn rules(&self) -> ErrorCheckRules {
        self.rules
    }

    pub fn rule_checkboxes(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;
        for option in RULE_OPTIONS {
            let enabled = (option.value)(&mut self.rules);
            changed |= ui.checkbox(enabled, pick(option.zh, option.en)).changed();
        }
        changed
    }

    pub fn background_controls(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = ui
            .checkbox(
                &mut self.background,
                pick("启用后台错误检查", "Enable background error checking"),
            )
            .changed();
        ui.horizontal(|ui| {
            ui.label(pick("错误标记颜色", "Indicator color"));
            changed |= ui_kit::color_swatch_picker(
                ui,
                "error_check_indicator",
                &mut self.color,
                pick("选择错误标记颜色", "Choose an indicator color"),
            );
        });
        changed
    }

    pub fn load() -> Self {
        let mut me = Self::default();
        let Some(p) = path() else { return me };
        let Ok(text) = std::fs::read_to_string(&p) else {
            return me;
        };
        let mut has_inconsistent_formula = false;
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "background" => me.background = value == "1",
                "color" => {
                    let parts: Vec<u8> = value
                        .split(',')
                        .filter_map(|x| x.trim().parse::<u8>().ok())
                        .collect();
                    if parts.len() == 3 {
                        me.color = [parts[0], parts[1], parts[2]];
                    }
                }
                key => {
                    if let Some(option) = RULE_OPTIONS.iter().find(|o| o.key == key) {
                        *(option.value)(&mut me.rules) = value == "1";
                        has_inconsistent_formula |= key == "inconsistent_formula";
                    }
                }
            }
        }
        // Older profiles controlled inconsistent formulas with the formula-error switch.
        if !has_inconsistent_formula {
            me.rules.inconsistent_formula = me.rules.formula_errors;
        }
        me
    }

    pub fn save(&self) {
        let Some(p) = path() else { return };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut text = format!(
            "background={}\ncolor={},{},{}\n",
            self.background as u8, self.color[0], self.color[1], self.color[2]
        );
        let mut rules = self.rules;
        for option in RULE_OPTIONS {
            let value = *(option.value)(&mut rules);
            let _ = writeln!(text, "{}={}", option.key, value as u8);
        }
        let _ = std::fs::write(&p, text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    #[test]
    fn roundtrip_through_file() {
        let env = TestEnv::new("error-opts");
        let file = env.profile().join("CELLAN").join("errorcheck.ini");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            "background=0\ncheck_text=0\ncheck_errors=0\ncolor=200,0,0\n",
        )
        .unwrap();
        let mut opts = ErrorCheckOptions::load();
        assert!(!opts.background);
        assert_eq!(opts.color, [200, 0, 0]);
        assert_eq!(
            opts.rules(),
            ErrorCheckRules {
                formula_errors: false,
                number_as_text: false,
                inconsistent_formula: false,
                ..Default::default()
            }
        );

        assert_eq!(RULE_OPTIONS.len(), 4);
        assert!(opts.rules.whitespace);
        for option in RULE_OPTIONS {
            let enabled = (option.value)(&mut opts.rules);
            *enabled = !*enabled;
        }
        opts.rules.inconsistent_formula = false;
        opts.save();
        assert_eq!(ErrorCheckOptions::load(), opts);
    }
}
