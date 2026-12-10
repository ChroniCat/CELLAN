//! Typed business rules. Reusing a rule never reuses a source,
//! an output location, previous evidence, or permission to write.
use super::*;

#[derive(Clone, Copy, Default)]
pub(crate) struct Requirements {
    pub(super) flow: Option<&'static str>,
    tax: Option<&'static str>,
    mode: Option<&'static str>,
    pub(super) review_adjustments: bool,
    no_export: bool,
    require_direction: bool,
    pub(super) all_files: bool,
    conflicting: bool,
}

impl Requirements {
    pub(super) fn parse(text: &str, mode: &'static str, no_export: bool) -> Self {
        let has = |words: &str| words.split('|').any(|w| text.contains(w));
        let payable = has("应付|实付|待付|未付清");
        let receivable = has("应收|实收|待收");
        let require_direction = payable || receivable;
        let exclusive = has("未税|不含税|未含税|除税金额");
        let inclusive = text
            .replace("不含税", "")
            .replace("未含税", "")
            .contains("含税")
            || has("价税合计");
        Self {
            flow: match (payable, receivable) {
                (true, false) => Some("payable"),
                (false, true) => Some("receivable"),
                (false, false) if has("供应商付款") => Some("payable"),
                (false, false) if has("回款|收齐") => Some("receivable"),
                _ => None,
            },
            tax: match (exclusive, inclusive) {
                (true, false) => Some("exclusive"),
                (false, true) => Some("inclusive"),
                _ => None,
            },
            mode: (mode != "strict" || has("一对一|严格逐笔|严格匹配")).then_some(mode),
            review_adjustments: has("退款|冲销|红冲|退回款|退货金额"),
            no_export,
            require_direction,
            all_files: false,
            conflicting: (inclusive && exclusive) || (payable && receivable),
        }
    }
    pub(super) fn specific(self) -> bool {
        self.require_direction || self.tax.is_some() || self.review_adjustments || self.conflicting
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
    pub(super) fn matches(self, r: &Value) -> Result<(), &'static str> {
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

    pub(super) fn hint(self) -> String {
        let mut s = String::new();
        if let Some(f) = self.flow {
            s.push_str(if f == "payable" {
                "按应付、实付口径，区分未付清和未分配付款。"
            } else {
                "按应收、实收口径处理回款。"
            });
        }
        if let Some(t) = self.tax {
            s.push_str(if t == "inclusive" {
                "核实含税金额或价税合计列。"
            } else {
                "核实未税或不含税金额列。"
            });
        }
        if self.conflicting {
            s.push_str("多种收付或含税口径需分别确认，不可混为单笔核销。");
        }
        if self.review_adjustments {
            s.push_str("退款和冲销单独核查原单与符号，不自动冲减正常款项。");
        }
        s
    }
}

pub(crate) struct Rules {
    pub(super) task: Task,
    pub(super) mode: &'static str,
    pub(super) flow: Option<&'static str>,
    pub(super) tax: Option<&'static str>,
    pub(super) party: bool,
    pub(super) compare_parties: bool,
    pub(super) selectors: Option<Value>,
}

pub(super) fn reuse(text: &str) -> bool {
    let matches = |terms: &str| terms.split('|').any(|s| text.contains(s));
    !matches(
        "不要沿用|不用沿用|不沿用|不按|不要按|不用上次|取消沿用|忘掉|忘记|另起|重新制定|重新定义|不要套用|do not reuse",
    ) && matches(
        "按刚才|和刚才一样|像刚才一样|跟刚才一样|照刚才|沿用刚才|按上次|按之前|按上一轮|沿用上次|沿用之前|沿用上一轮|照上次|同样的规则|相同规则|同样的口径|same rules|same as before",
    )
}

impl Plan {
    pub(crate) fn forget_requested(prompt: &str) -> bool {
        [
            "忘记规则",
            "忘掉规则",
            "清除规则",
            "忘记上次",
            "忘掉上次",
            "重置业务规则",
            "不要记住",
            "forget the rules",
        ]
        .iter()
        .any(|w| prompt.contains(w))
    }
    pub(crate) fn with_rules(prompt: &str, previous: Option<&Rules>) -> Self {
        let mut p = Self::from_prompt(prompt);
        if !p.reuse_requested {
            return p;
        }
        let Some(r) = previous else {
            p.needs_rule = true;
            p.requirements.no_export = true;
            return p;
        };
        if p.task != Task::None && p.task != r.task {
            return p;
        }
        p.task = r.task;
        if p.needs_ledger() {
            p.mode = p.requirements.mode.unwrap_or(r.mode);
            p.requirements.mode = Some(p.mode);
            if p.requirements.flow.is_none() && r.flow.is_some() {
                p.requirements.require_direction = true;
            }
            p.requirements.flow = p.requirements.flow.or(r.flow);
            p.requirements.tax = p.requirements.tax.or(r.tax);
            if !["不看客户", "忽略客户", "只按订单号", "无需核对往来方"]
                .iter()
                .any(|v| prompt.contains(v))
            {
                p.party |= r.party;
                p.compare_parties |= r.compare_parties;
            } else {
                p.party = false;
                p.compare_parties = false;
            }
        }
        p.reused = true;
        p.no_export |= !p.export;
        p.requirements.no_export = p.no_export;
        if ![
            "改用",
            "改成",
            "不用原列",
            "重新映射",
            "更换列",
            "换成",
            "本次用",
            "这次用",
        ]
        .iter()
        .any(|v| prompt.contains(v))
        {
            p.prior_selectors = r.selectors.clone();
        }
        p
    }

    pub(crate) fn requirements(&self) -> Requirements {
        Requirements {
            all_files: self.all,
            ..self.requirements
        }
    }

    pub(crate) fn confirmed_rules(&self) -> Option<Rules> {
        if !(self.needs_ledger() || self.needs_combine())
            || self.proof.stale
            || self.context()?["complete"] != true
            || !self.proof.native_job
        {
            return None;
        }
        Some(Rules {
            task: self.task,
            mode: self.mode,
            flow: self.proof.flow,
            tax: self.proof.tax.or(self.requirements.tax),
            party: self.party,
            compare_parties: self.compare_parties,
            selectors: self.proof.selectors.clone(),
        })
    }

    pub(crate) fn prior_guidance(&self) -> Option<String> {
        let mut text = self.rule_hint()?;
        if !self.needs_rule {
            text.push_str(&self.guidance()?);
        }
        Some(text)
    }

    pub(crate) fn attachment_guidance(&self) -> String {
        let mut text = self.rule_hint().unwrap_or_default();
        text.push_str(&self.requirements.hint());
        if self.party {
            text.push_str(if self.compare_parties {
                "须核对双方往来方，必要时提供双方的 party_col。"
            } else {
                "须识别单据上的往来方，缺少该字段的流水不指定 party_col。"
            });
        }
        text
    }

    fn rule_hint(&self) -> Option<String> {
        if self.needs_rule {
            return Some("当前对话没有可复用的已核实规则。请先确认处理口径和来源，不得根据历史回答猜测或自动导出。".into());
        }
        if !self.reused {
            return None;
        }
        let mut text = String::from(
            "沿用已核实的业务规则。请重新核对当前附件及表头，原列号仅作参考，不沿用旧路径、导出授权或已完成状态。",
        );
        if let Some(cols) = &self.prior_selectors {
            if let Some(fields) = cols.get("template_fields") {
                text.push_str(&format!("模板的目标字段为 {fields}。根据当前表头重新匹配各列，无法唯一确定时先询问用户。"));
            } else {
                text.push_str(&format!("上次列映射 {cols}。"));
            }
        }
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_require_proof_of_basis_and_never_transfer_export_authority() {
        let direction = Plan::from_prompt("按应付核对，不要按回款核对").requirements();
        assert!(
            direction
                .matches(&json!({"amount_flow":"receivable"}))
                .is_err()
        );
        assert!(direction.matches(&json!({"amount_flow":"payable"})).is_ok());
        let mut plan = Plan::from_prompt("核对未含税的应付和实付，按一对多核销");
        let mut r = json!({"ok":true,"ledger_check":{"complete":true,"failed":false,"multiple":false,"stale":false,"mapped":true,
            "sources":2,"rows":9,"left_sources":1,"right_sources":1,"mode":"one_to_many","tax_basis":"exclusive",
            "amount_flow":"unspecified","compared":true,"matched":true,"issues":0}});
        plan.observe("run_python", &r);
        assert!(plan.confirmed_rules().is_none());
        r["ledger_check"]["amount_flow"] = json!("payable");
        plan.observe("run_python", &r);
        let rules = plan.confirmed_rules().unwrap();
        let apply = |prompt: &str| Plan::with_rules(prompt, Some(&rules));
        let follow = apply("和刚才一样再做一次");
        assert!(
            follow
                .requirements()
                .validate("reconcile_ledgers", &r["ledger_check"])
                .is_err()
        );
        let exported = apply("按上次规则处理并导出 Excel");
        assert!(
            exported
                .requirements()
                .validate("reconcile_ledgers", &r["ledger_check"])
                .is_ok()
        );
        assert!(
            apply("按上次规则，改成含税一对一并导出")
                .requirements()
                .validate("reconcile_ledgers", &r["ledger_check"])
                .is_err()
        );
        assert!(!apply("不要按刚才的规则处理").reused);
        assert!(
            Plan::with_rules("按上次规则导出", None)
                .requirements()
                .validate("combine_tables", &json!({}))
                .is_err()
        );
        let mut refund = Plan::from_prompt("核对退款与原单，一对多核销");
        refund.observe("run_python", &r);
        assert!(!refund.context().unwrap()["complete"].as_bool().unwrap());
        assert!(refund.completion_note().unwrap().contains("退款"));
    }
}
