//! A second action is required to replace formulas not preserved by the output.
use crate::{confirmation::PendingConfirmation, i18n::pick, ui_kit};
use eframe::egui;
use sheetcore::formula::SnapshotExample;

type Owner = (u64, u64);

pub(super) struct SnapshotQuestion<K> {
    pending: PendingConfirmation<Box<(Owner, K, SnapshotExample)>>,
    accepted: bool,
}

impl<K: PartialEq> SnapshotQuestion<K> {
    pub(super) fn new() -> Self {
        Self { pending: PendingConfirmation::default(), accepted: false }
    }

    pub(super) fn clear(&mut self) {
        self.pending.clear();
        self.accepted = false;
    }

    pub(super) fn check(
        &mut self, owner: Owner, example: Option<SnapshotExample>, key: impl FnOnce() -> K,
    ) -> Result<(), String> {
        let accepting = std::mem::take(&mut self.accepted);
        if let Some(example) = example {
            let exact = Box::new((owner, key(), example));
            if accepting {
                if self.pending.take_matching(&exact) {
                    return Ok(());
                }
            } else {
                self.pending.request(exact);
                return Err(pick("请确认公式的处理方式", "Review the affected formulas").into());
            }
        } else if !accepting && self.pending.requested().is_none() {
            return Ok(());
        }
        self.clear();
        Err(pick(
            "工作簿、源数据或输出范围已更改，请重新检查预览。",
            "The workbook, input or output changed. Check the preview again.",
        ).into())
    }

    pub(super) fn render(&mut self, ui: &mut egui::Ui) -> Option<bool> {
        let example = &self.pending.requested()?.2;
        ui.label(pick(
            "部分公式所需的引用无法随结果保留。继续后，受影响的单元格只保留源表计算值，今后不会随引用变化。示例",
            "Some references cannot follow the output. Affected formulas will become fixed source values. Example",
        ));
        egui::ScrollArea::vertical().max_height(140.0).auto_shrink([false, true]).show(ui, |ui| {
            ui.label(&example.address);
            ui.label(&example.expression);
            if let Some(object) = &example.missing {
                ui.label(format!("{} {object}", pick("无法保留的引用", "Unavailable reference")));
            }
        });
        let (yes, back) = ui_kit::footer_ok_cancel(
            ui, pick("按值继续", "Continue with values"), true, pick("返回设置", "Back"),
        );
        if back {
            self.clear();
            return Some(false);
        }
        self.accepted = yes;
        Some(yes)
    }
}
