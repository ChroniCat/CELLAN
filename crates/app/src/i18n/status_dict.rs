//! 状态消息英文词典：优先覆盖「没有执行」类提示，它们会弹到表格上方。

/// 保护类提示的说法很多，还会带工作表名。逐条词典没有命中时，按被保护的对象给出英文说明。
pub(super) fn protected_text(raw: &str) -> Option<&'static str> {
    if !raw.contains("受保护") {
        return None;
    }
    if raw.starts_with("工作表") {
        Some("Sheet is protected — unprotect it to make this change")
    } else if raw.starts_with("工作簿") {
        Some("Workbook structure is protected — unprotect it to make this change")
    } else {
        None
    }
}

pub(super) const STATUS_TEXT_EN: &[(&str, &str)] = &[
    // 需要先选中或先完成某一步
    ("请先选中一个数据透视表", "Select a PivotTable first"),
    ("请先选中数据透视表", "Select a PivotTable first"),
    ("请先选中要操作的数据透视表", "Select a PivotTable first"),
    ("请先新建或选中一个数据透视表", "Create or select a PivotTable first"),
    ("请先选中透视表中的行或列字段", "Select a row or column field in the PivotTable first"),
    ("请先选中透视表中的一个行或列字段", "Select a row or column field in the PivotTable first"),
    ("请先选中透视表中的行或列项目", "Select a row or column item in the PivotTable first"),
    ("请先选中透视表中的行/列项目标签", "Select a row or column label in the PivotTable first"),
    ("请先选中透视表中的数值汇总单元格再查看明细", "Select a value cell in the PivotTable to see its details"),
    ("请先添加透视表字段", "Add PivotTable fields first"),
    ("请先选中一个形状或文本框", "Select a shape or text box first"),
    ("先选中一个文本框", "Select a text box first"),
    ("先选中一个带迷你图的单元格", "Select a cell with a sparkline first"),
    ("先选中带迷你图的单元格", "Select cells with sparklines first"),
    ("请先将光标放在表格内", "Select a cell inside a table first"),
    ("先把光标放在表格里", "Select a cell inside a table first"),
    ("请先选中包含数据的区域（或点击数据表内任意单元格）再插入图表", "Select a range with data before inserting a chart"),
    ("请先选定包含两行以上的连续数据区域", "Select a continuous range with at least two rows first"),
    ("请选择两个以上单元格再合并", "Select at least two cells to merge"),
    ("请选择两个以上单元格再合并内容", "Select at least two cells to merge their contents"),
    ("跨越合并至少需要选中两列", "Select at least two columns to merge across"),
    ("请选中两行以上再向上填充", "Select at least two rows to fill up"),
    ("请选中两列以上再向左填充", "Select at least two columns to fill left"),
    ("请选择需要清除筛选条件的区域", "Select the range whose filter you want to clear"),
    ("请选择需要关闭筛选的区域", "Select the range whose filter you want to turn off"),
    ("请先保存文件再插入图表", "Save the file before inserting a chart"),
    ("先保存文件", "Save the file first"),
    ("先保存文件，再运行宏", "Save the file before running a macro"),
    ("至少选一列排序", "Choose at least one column to sort by"),
    // 保护、筛选和透视表限制
    ("工作表保护未允许设置所选行或列的格式", "Sheet protection does not allow formatting the selected rows or columns"),
    ("工作表受保护，无法更改数据验证", "Sheet is protected — data validation cannot be changed"),
    ("工作表已受保护，无法移动行或列", "Sheet is protected — rows and columns cannot be moved"),
    ("工作表受保护：选中区域含锁定单元格，只能在未锁定区域编辑", "Sheet is protected — the selection contains locked cells"),
    ("工作表受保护：选区含锁定单元格，且未授予「设置单元格格式」权限", "Sheet is protected — formatting locked cells is not allowed"),
    ("工作表受保护：不允许隐藏或取消隐藏行", "Sheet is protected — rows cannot be hidden or unhidden"),
    ("这些行由筛选隐藏，请通过筛选按钮恢复", "These rows are hidden by a filter — clear the filter to show them"),
    ("分列目标区域包含筛选隐藏行，请先取消筛选或更换目标位置", "The destination contains filtered rows — clear the filter or choose another destination"),
    ("目标区域包含筛选隐藏行，请先取消筛选后再执行分列", "The destination contains filtered rows — clear the filter first"),
    ("不能粘贴覆盖数据透视表区域", "Cannot paste over a PivotTable"),
    ("不能在数据透视表区域内填充", "Cannot fill inside a PivotTable"),
    ("不能在数据透视表区域合并单元格", "Cannot merge cells inside a PivotTable"),
    ("不能直接修改数据透视表的局部内容", "Cannot change part of a PivotTable"),
    ("不能直接清除数据透视表的局部内容", "Cannot clear part of a PivotTable"),
    // 剪贴板和范围
    ("剪贴板是空的", "The clipboard is empty"),
    ("粘贴区域超出工作表行列边界", "The paste range goes beyond the edge of the sheet"),
    ("粘贴区域超过工作表边界", "The paste range goes beyond the edge of the sheet"),
    ("选择性粘贴超出工作表行列边界", "The paste range goes beyond the edge of the sheet"),
    ("复制目标超出工作表边界", "The destination goes beyond the edge of the sheet"),
    ("移动目标超出工作表边界", "The destination goes beyond the edge of the sheet"),
    ("粘贴区域中的合并单元格相互冲突", "Merged cells in the paste range conflict"),
    ("粘贴区域实际变更超过 50 万格，请分批粘贴", "More than 500,000 cells would change — paste in smaller batches"),
    ("移动选区过大（超过 20 万格），操作已取消", "The selection is over 200,000 cells — move cancelled"),
    ("填充区域超过 50 万格，请缩小拖拽范围", "The fill range is over 500,000 cells — choose a smaller range"),
    ("剪切源已更改，请重新剪切", "The cut range has changed — cut it again"),
    ("已到达工作表底部边界，无法在下方插入行", "Reached the bottom of the sheet — cannot insert rows below"),
    ("已到达工作表右侧边界，无法在右侧插入列", "Reached the last column — cannot insert columns to the right"),
    // 没有可处理的内容
    ("选区内没有可见单元格（筛选隐藏行已保留）", "No visible cells in the selection"),
    ("所选区域内没有可粘贴的可见单元格", "No visible cells to paste into"),
    ("选区内没有可排序的数据", "No data to sort in the selection"),
    ("选区内没有可分列的数据", "No data to split in the selection"),
    ("选区内没有包含公式的单元格", "No formulas in the selection"),
    ("选区内没有错误值单元格", "No error values in the selection"),
    ("选区内没有可清除的非公式数据", "No constants to clear in the selection"),
    ("选区中没有可合并的连续相同单元格", "No adjacent identical cells to merge"),
    ("所选范围内没有可删除的空行", "No blank rows to delete"),
    ("所选范围内没有可删除的空列", "No blank columns to delete"),
    ("所选区域没有批注", "No comments in the selection"),
    ("所选区域没有超链接", "No hyperlinks in the selection"),
    ("所选区域没有合并单元格", "No merged cells in the selection"),
    ("所选范围没有数据验证", "No data validation in the selection"),
    ("所选范围没有条件格式", "No conditional formatting in the selection"),
    ("当前表没有批注", "No comments on this sheet"),
    ("当前工作表没有筛选", "No filter on this sheet"),
    ("当前工作表没有条件格式", "No conditional formatting on this sheet"),
    ("当前工作表没有分级显示", "No outline on this sheet"),
    ("当前没有活动的筛选条件", "No active filter"),
    ("当前单元格不在筛选区域内", "The active cell is not in a filtered range"),
    ("当前列不在表格中", "The active column is not in a table"),
    ("没有重复行", "No duplicate rows found"),
    ("没找到", "Not found"),
    ("可见工作表中没找到", "Not found in visible sheets"),
    ("没有可重复的操作", "Nothing to repeat"),
    ("选中的单元格没有公式引用", "The selected cell has no formula references"),
    ("选中单元格没有公式", "The selected cell has no formula"),
    ("没有公式引用选中的单元格", "No formula refers to the selected cell"),
    ("这个文件里没有 VBA 宏", "This file has no VBA macros"),
    ("至少保留一张工作表", "A workbook must keep at least one sheet"),
    ("至少要留一张可见的工作表", "At least one sheet must stay visible"),
    ("区域太小，无法筛选", "The range is too small to filter"),
    ("撤销保护…", "Unprotect…"),
];
