//! Typed business rules for sandbox job export/basis validation.
//! Reusing a rule never reuses a source, output location, evidence, or write authority.
use serde_json::Value;

#[derive(Clone, Copy, Default)]
pub(crate) struct Requirements {
    flow: Option<&'static str>,
    tax: Option<&'static str>,
    mode: Option<&'static str>,
    no_export: bool,
    require_direction: bool,
    all_files: bool,
    conflicting: bool,
}

impl Requirements {
    #[cfg(test)]
    pub(crate) fn preview_only() -> Self {
        Self {
            no_export: true,
            ..Self::default()
        }
    }

    pub(crate) fn allow_export(self) -> Result<(), &'static str> {
        if self.no_export {
            return Err("当前仅要求预览或明确禁止导出，不能创建报告");
        }
        Ok(())
    }

    pub(crate) fn validate(self, job: &str, r: &Value) -> Result<(), &'static str> {
        self.allow_export()?;
        if self.all_files && r["coverage_verified"] != true {
            return Err("需核实全部来源清单，请指定 verify_all=True 后再导出");
        }
        if job != "reconcile_ledgers" {
            return Ok(());
        }
        self.matches(r)
    }

    fn matches(self, r: &Value) -> Result<(), &'static str> {
        if self.conflicting {
            return Err("需求涉及多种金额口径，请分别明确每组业务的收付方向与税额口径");
        }
        if self.mode.is_some_and(|m| r["mode"] != m) {
            return Err("核销模式与当前要求不同，请核对 mode 后再交付");
        }
        if self.tax.is_some_and(|t| r["tax_basis"] != t) {
            return Err("未验证用户要求的税额口径，请明确选择含税或未税金额列");
        }
        if self.flow.is_some_and(|f| {
            r["amount_flow"] != f
                && (self.require_direction
                    || (r["amount_flow"] != "unspecified" && !r["amount_flow"].is_null()))
        }) {
            return Err("应收或应付方向与用户要求不符，请核实金额口径");
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) struct Rules;

#[cfg(test)]
pub(crate) struct Plan {
    requirements: Requirements,
}

#[cfg(test)]
impl Plan {
    pub(crate) fn with_rules(prompt: &str, previous: Option<&Rules>) -> Self {
        let reuse_requested = [
            "按刚才",
            "和刚才一样",
            "按上次",
            "沿用上次",
            "同样的规则",
            "same rules",
        ]
        .iter()
        .any(|term| prompt.contains(term));
        let requirements = if reuse_requested && previous.is_none() {
            Requirements::preview_only()
        } else {
            Requirements::default()
        };
        Self { requirements }
    }

    pub(crate) fn requirements(&self) -> Requirements {
        self.requirements
    }
}
