# Windows 桌面 Excel 多选加载项

CELLAN 把多选区域保存为标准隐藏名称，已有选择保存在单元格文本中。安装本加载项后，在 Excel 原有验证下拉中选择另一项即可追加，再选同一项即可取消。也可以双击单元格或使用 Excel「数据 → CELLAN 多选 → 选择多项」一次勾选多个选项。

## 安装

关闭 Excel，在本目录打开 Windows PowerShell 并运行 `powershell.exe -File .\install.ps1`，然后重新打开 Excel。安装脚本使用本机 .NET Framework 和 Office 主互操作程序集编译加载项，只注册到当前 Windows 用户。若组织限制第三方 COM 加载项，请通过管理员安装已批准的版本。取消安装可关闭 Excel 并运行 `powershell.exe -File .\install.ps1 -Uninstall`。

## 使用

- 在 CELLAN 的数据验证中启用列表多选，再保存为 `.xlsx`。在 Excel 中可以继续编辑并保存这些多选值。
- 在有多选标记的单元格中，手输或单格粘贴一个合法列表项与点选该项行为相同。多格粘贴保持 Excel 原有行为。普通列表单元格仍使用原有验证。
- 使用「数据 → CELLAN 多选 → 撤销多选」恢复最近一次追加或移除前的值。候选来源变化时，双击单元格可重新确认有效选择。
- 此加载项在桌面 Excel 本地工作，无需把文件上传到服务，也不改变 Excel 的宏策略。未安装加载项的 Excel、Excel 网页版及移动版仍可读取已保存的选择，原有验证箭头在这些客户端执行普通单选。
