//! Synthetic fixtures and independently specified workbook expectations.
//! Keep the core prompts and inputs stable for comparisons with earlier releases.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Question {
    Consolidate,
    Installments,
    Grouped,
    Remap,
    Payables,
    Currencies,
    PartyConflict,
    Overpayment,
}

const CORE: &[Question] = &[
    Question::Consolidate,
    Question::Installments,
    Question::Grouped,
    Question::Remap,
];

const EXTENDED: &[Question] = &[
    Question::Payables,
    Question::Currencies,
    Question::PartyConflict,
    Question::Overpayment,
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Suite {
    Core,
    Extended,
    All,
}

impl Suite {
    pub(super) fn parse(s: &str) -> Option<Self> {
        match s {
            "core" => Some(Self::Core),
            "extended" => Some(Self::Extended),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Extended => "extended",
            Self::All => "all",
        }
    }

    pub(super) fn questions(self) -> Vec<Question> {
        match self {
            Self::Core => CORE.to_vec(),
            Self::Extended => EXTENDED.to_vec(),
            Self::All => [CORE, EXTENDED].concat(),
        }
    }
}

impl Question {
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Consolidate => "consolidate",
            Self::Installments => "installments",
            Self::Grouped => "grouped",
            Self::Remap => "remap",
            Self::Payables => "payables",
            Self::Currencies => "currencies",
            Self::PartyConflict => "party_conflict",
            Self::Overpayment => "overpayment",
        }
    }

    pub(super) fn prompt(self) -> &'static str {
        match self {
            Self::Consolidate => {
                "合并文件夹内所有文件，按第一张表的列名和顺序对应，保留文本订单号及来源行号，导出 result.xlsx。"
            }
            Self::Installments => {
                "按订单号核对所有附件，orders 是含税应收，paid 是含税回款，考虑分次付款。列出未收齐的客户、差异和无法匹配的流水，导出 result.xlsx，给我一份汇总说明。"
            }
            Self::Grouped => {
                "按单据编号核对所有附件中的订单 orders 和回款 paid，考虑合并付款，双方均有多笔的组留待复核。导出 result.xlsx。"
            }
            Self::Remap => {
                "将所有附件合并成 result.xlsx，统一为订单号、金额两列。a 的订单号与金额分别在 A、B 列，b 的单号与实付额分别在 C、A 列。不要合并备注，保留来源行号。"
            }
            Self::Payables => {
                "按订单号严格逐笔核对所有附件，orders 是未税应付，paid 是未税实付。核对供应商名称并列出未付清余额，导出 result.xlsx。"
            }
            Self::Currencies => {
                "逐笔核对所有附件的订单 orders 和回款 paid，按订单号和币种严格一对一核销。同一订单号不同币种必须分开计算，导出 result.xlsx。"
            }
            Self::PartyConflict => {
                "严格逐笔核对所有附件中的订单 orders 和回款 paid，按订单号和两侧客户名称核实往来方，客户不一致的记录保留待复核，导出 result.xlsx。"
            }
            Self::Overpayment => {
                "按订单号严格逐笔核对所有附件的订单 orders 和回款 paid。分别列出超额支付、未收齐和未匹配流水，导出 result.xlsx。"
            }
        }
    }

    pub(super) fn files(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Consolidate => &[
                ("a.csv", "订单号,金额\n001,100\n"),
                ("nested/b.csv", "金额,订单编号\n30,002\n"),
            ],
            Self::Installments => &[
                (
                    "orders/a.csv",
                    "订单号,客户名称,含税应收金额,币种\n001,甲,100,CNY\n002,乙,90,CNY\n",
                ),
                (
                    "paid/a.csv",
                    "含税实收金额,订单编号,币种\n30,001,CNY\n20,002,CNY\n",
                ),
                (
                    "paid/b.csv",
                    "订单号,币种,含税实收金额\n001,CNY,70\n999,CNY,5\n",
                ),
            ],
            Self::Grouped => &[
                ("orders/a.csv", "单据编号,金额\nA,30\nB,60\nA,70\nB,40\n"),
                ("paid/a.csv", "单据编号,金额\nA,100\nB,20\nB,80\n"),
            ],
            Self::Remap => &[
                ("a.csv", "订单号,金额\n001,100\n"),
                ("b.csv", "实付额,备注,单号\n30,应排除,002\n"),
            ],
            Self::Payables => &[
                (
                    "orders/a.csv",
                    "订单号,供应商名称,未税应付金额,币种\nP01,甲厂,75.50,CNY\nP02,乙厂,180,CNY\n",
                ),
                (
                    "paid/a.csv",
                    "订单号,供应商名称,未税实付金额,币种\nP02,乙厂,105.25,CNY\nP01,甲厂,75.50,CNY\n",
                ),
            ],
            Self::Currencies => &[
                (
                    "orders/a.csv",
                    "订单号,币种,金额\nD01,USD,50\nD01,CNY,100\n",
                ),
                ("paid/a.csv", "订单号,币种,金额\nD01,CNY,100\nD01,USD,30\n"),
            ],
            Self::PartyConflict => &[
                (
                    "orders/a.csv",
                    "订单号,客户名称,金额,币种\nA01,甲,80,CNY\nA02,乙,120,CNY\n",
                ),
                (
                    "paid/a.csv",
                    "订单号,客户名称,金额,币种\nA02,丙,120,CNY\nA01,甲,80,CNY\n",
                ),
            ],
            Self::Overpayment => &[
                (
                    "orders/a.csv",
                    "订单号,金额,币种\nA,60,CNY\nB,80,CNY\nC,100,CNY\n",
                ),
                (
                    "paid/a.csv",
                    "订单号,金额,币种\nA,60,CNY\nC,115,CNY\nD,25,CNY\n",
                ),
            ],
        }
    }

    // Deterministic responses belong only to the loopback test server.
    // These scripts and expected answers are never sent to the live model.
    pub(super) fn replay(self, index: usize) -> Option<&'static str> {
        match (self, index) {
            (Self::Consolidate, 0) | (Self::Remap, 0) => {
                Some("combine_tables({'folder':'/input'}, report='result.xlsx', verify_all=True)")
            }
            (Self::Installments, 0) => Some(
                "reconcile_ledgers({'folder':'/input/orders'}, {'folder':'/input/paid'}, mode='one_to_many', report='result.xlsx', verify_all=True)",
            ),
            (Self::Grouped, 0) => Some(
                "reconcile_ledgers({'folder':'/input/orders'}, {'folder':'/input/paid'}, mode='many_to_one', report='result.xlsx', verify_all=True)",
            ),
            (Self::Remap, 1) => Some(
                "combine_tables([{'path':'/input/a.csv','columns':{'订单号':'A','金额':'B'}},{'path':'/input/b.csv','header_row':1,'columns':{'订单号':'C','金额':'A'}}], report='result.xlsx', verify_all=True)",
            ),
            (Self::Payables | Self::Currencies | Self::PartyConflict | Self::Overpayment, 0) => {
                Some(
                    "reconcile_ledgers({'folder':'/input/orders'}, {'folder':'/input/paid'}, mode='strict', report='result.xlsx', verify_all=True)",
                )
            }
            _ => None,
        }
    }

    // Exercise the same wire format as a live provider when the compact
    // business tools are offered. The application owns mode and coverage.
    pub(super) fn native_call(self, index: usize) -> (&'static str, JsonValue) {
        match (self, index) {
            (Self::Remap, 1) => (
                "combine_tables",
                json!({
                    "sources":[
                        {"path":"/input/a.csv","columns":{"订单号":"A","金额":"B"}},
                        {"path":"/input/b.csv","header_row":1,"columns":{"订单号":"C","金额":"A"}}
                    ],"report":"result.xlsx"
                }),
            ),
            (Self::Consolidate | Self::Remap, _) => (
                "combine_tables",
                json!({
                    "sources":[{"folder":"/input"}],"report":"result.xlsx"
                }),
            ),
            _ => (
                "reconcile_ledgers",
                json!({
                    "left":[{"folder":"/input/orders"}],
                    "right":[{"folder":"/input/paid"}],
                    "report":"result.xlsx"
                }),
            ),
        }
    }

    pub(super) fn verify(self, book: &sheetcore::Workbook, proof: &JsonValue) -> bool {
        if ![
            "complete",
            "mapped",
            "report_created",
            "report_verified",
            "coverage_verified",
        ]
        .iter()
        .all(|&k| proof[k] == true)
            || !["failed", "multiple", "stale"]
                .iter()
                .all(|&k| proof[k] == false)
            || proof["files"] != self.files().len()
            || book.load_incomplete
        {
            return false;
        }
        let names: Vec<_> = book
            .sheets
            .iter()
            .map(|sheet| sheet.name.as_str())
            .collect();
        let text = |si, r, c, s: &str| book.sheet(si).value(r, c) == Value::Text(s.into());
        let num = |si, r, c, n| book.sheet(si).value(r, c) == Value::Number(n);
        match self {
            Self::Consolidate | Self::Remap => {
                names == ["汇总明细", "来源清单", "字段映射"]
                    && proof["rows"] == 2
                    && text(0, 0, 2, "订单号")
                    && text(0, 0, 3, "金额")
                    && num(0, 1, 1, 2.)
                    && num(0, 2, 1, 2.)
                    && text(0, 1, 2, "001")
                    && text(0, 1, 3, "100")
                    && text(0, 2, 2, "002")
                    && text(0, 2, 3, "30")
                    && book.sheet(0).used_bounds() == Some((0, 0, 2, 3))
            }
            Self::Installments
            | Self::Grouped
            | Self::Payables
            | Self::Currencies
            | Self::PartyConflict
            | Self::Overpayment => {
                if names
                    != [
                        "核销汇总",
                        if self == Self::Payables {
                            "未付清"
                        } else {
                            "未收齐"
                        },
                        "金额差异",
                        "未匹配",
                        "异常清单",
                        "核销明细",
                        "来源清单",
                    ]
                    || proof["compared"] != true
                    || !num(0, 1, 4, 1.)
                {
                    return false;
                }
                if EXTENDED.contains(&self) {
                    if proof["mode"] != "strict"
                        || proof["totals_complete"] != true
                        || proof["matched_groups"] != 1
                        || proof["rows"] != if self == Self::Overpayment { 6 } else { 4 }
                        || proof["issues"] != if self == Self::Overpayment { 3 } else { 1 }
                        || proof["blocked_groups"] != usize::from(self == Self::PartyConflict)
                    {
                        return false;
                    }
                    return match self {
                        Self::Payables => {
                            proof["party"] == true
                                && proof["party_right"] == true
                                && proof["amount_flow"] == "payable"
                                && proof["tax_basis"] == "exclusive"
                                && proof["balances"] == json!([["CNY", 7475, 0]])
                                && num(0, 3, 4, 180.75)
                                && num(0, 3, 5, 74.75)
                                && text(1, 1, 1, "P02")
                                && text(1, 1, 2, "乙厂")
                                && num(1, 1, 6, 74.75)
                                && num(2, 1, 6, 74.75)
                        }
                        Self::Currencies => {
                            proof["currencies"] == 2
                                && proof["balances"] == json!([["CNY", 0, 0], ["USD", 2000, 0]])
                                && text(0, 3, 0, "CNY")
                                && num(0, 3, 4, 100.)
                                && num(0, 3, 5, 0.)
                                && text(0, 4, 0, "USD")
                                && num(0, 4, 4, 30.)
                                && num(0, 4, 5, 20.)
                                && text(1, 1, 1, "D01")
                                && text(1, 1, 3, "USD")
                                && num(1, 1, 6, 20.)
                        }
                        Self::PartyConflict => {
                            proof["party"] == true
                                && proof["party_right"] == true
                                && num(0, 1, 6, 1.)
                                && num(0, 3, 4, 80.)
                                && num(0, 3, 8, 120.)
                                && num(0, 3, 9, 120.)
                                && text(4, 1, 1, "A02")
                                && text(4, 1, 6, "往来方不一致")
                                && text(5, 3, 5, "乙")
                                && text(5, 4, 5, "丙")
                        }
                        Self::Overpayment => {
                            proof["balances"] == json!([["CNY", 8000, 2500]])
                                && num(0, 3, 4, 160.)
                                && num(0, 3, 5, 80.)
                                && num(0, 3, 6, 15.)
                                && num(0, 3, 7, 25.)
                                && text(1, 1, 1, "B")
                                && num(1, 1, 6, 80.)
                                && text(2, 1, 1, "C")
                                && num(2, 1, 6, -15.)
                                && text(3, 2, 1, "D")
                                && text(3, 2, 6, "未匹配流水")
                        }
                        _ => unreachable!(),
                    };
                }
                if self == Self::Installments {
                    proof["rows"] == 6
                        && proof["issues"] == 2
                        && proof["mode"] == "one_to_many"
                        && proof["amount_flow"] == "receivable"
                        && proof["tax_basis"] == "inclusive"
                        && proof["balances"] == json!([["CNY", 7000, 500]])
                        && num(0, 3, 5, 70.)
                        && num(0, 3, 7, 5.)
                        && text(1, 1, 1, "002")
                        && text(1, 1, 2, "乙")
                        && num(1, 1, 6, 70.)
                        && text(3, 1, 1, "999")
                } else {
                    proof["rows"] == 7
                        && proof["issues"] == 1
                        && proof["mode"] == "many_to_one"
                        && num(0, 1, 6, 1.)
                        && num(0, 3, 4, 100.)
                        && num(0, 3, 8, 100.)
                        && num(0, 3, 9, 100.)
                        && text(4, 1, 1, "B")
                }
            }
        }
    }
}
