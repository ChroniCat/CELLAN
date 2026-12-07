# 内嵌字体

全部为 SIL Open Font License 1.1，可随程序分发。

| 文件 | 用途 | 子集体积 |
|---|---|---:|
| subset/NotoSansSC-Regular.subset.ttf | 中文黑体（界面/标题） | 4.0 MB |
| subset/NotoSansSC-Medium.subset.ttf | 中文黑体 500（UI 中等字重） | 2.3 MB |
| subset/NotoSansSC-Bold.subset.ttf | 中文黑体 700（粗体） | 4.1 MB |
| subset/Inter-Regular.subset.ttf | 英文正文 | 66 KB |
| subset/Inter-Bold.subset.ttf | 英文正文 700（粗体） | 103 KB |
| subset/JetBrainsMono-Regular.subset.ttf | 等宽（公式栏/数字） | 66 KB |
| subset/JetBrainsMono-Bold.subset.ttf | 等宽 700（粗体） | 69 KB |
| subset/Carlito-Regular.subset.ttf | Calibri 度量兼容（列宽/排版计算） | 112 KB |

子集范围：GB2312 一级+二级全部汉字（7542 字符）+ ASCII + 常用符号。

## 重新生成

所有原始未裁剪字体（`assets/fonts/*.ttf`，已在 `.gitignore` 中忽略）均不入库；重建子集时按需从上游下载后运行：

```bash
# 1) 取可变字体（Regular / Bold；Inter 同时把 opsz 固定到 14）
curl -L -o assets/fonts/NotoSansSC-VF.ttf    "https://raw.githubusercontent.com/google/fonts/main/ofl/notosanssc/NotoSansSC%5Bwght%5D.ttf"
curl -L -o assets/fonts/Inter-VF.ttf         "https://raw.githubusercontent.com/google/fonts/main/ofl/inter/Inter%5Bopsz,wght%5D.ttf"
curl -L -o assets/fonts/JetBrainsMono-VF.ttf "https://raw.githubusercontent.com/google/fonts/main/ofl/jetbrainsmono/JetBrainsMono%5Bwght%5D.ttf"
curl -L -o assets/fonts/Carlito-Regular.ttf  "https://raw.githubusercontent.com/google/fonts/main/ofl/carlito/Carlito-Regular.ttf"

# 2) 按需实例化到 400/700（缺文件时脚本会打印「跳过（缺文件）」）
uv run --with fonttools python - <<'PY'
from fontTools.ttLib import TTFont
from fontTools.varLib.instancer import instantiateVariableFont
for src, dst, axes in [
    ("NotoSansSC-VF.ttf",    "NotoSansSC-Regular.ttf",    {"wght": 400}),
    ("NotoSansSC-VF.ttf",    "NotoSansSC-Bold.ttf",       {"wght": 700}),
    ("Inter-VF.ttf",         "Inter-Regular.ttf",         {"wght": 400, "opsz": 14}),
    ("Inter-VF.ttf",         "Inter-Bold.ttf",            {"wght": 700, "opsz": 14}),
    ("JetBrainsMono-VF.ttf", "JetBrainsMono-Regular.ttf", {"wght": 400}),
    ("JetBrainsMono-VF.ttf", "JetBrainsMono-Bold.ttf",    {"wght": 700}),
]:
    f = TTFont("assets/fonts/" + src)
    inst = instantiateVariableFont(f, axes, inplace=False, updateFontNames=True)
    inst.save("assets/fonts/" + dst)
PY

# 3) 裁子集
uv run --with fonttools python scripts/subset_fonts.py
```

## 用在哪

- 界面/网格：`*-Regular`、`NotoSansSC-Medium` 与 `*-Bold` 注册成 egui 字族；系统没有真粗体字面时一律用内嵌 700 字面，不再把常规字面放大冒充。
- 排版度量：`Carlito-Regular.subset.ttf` 内嵌在 `sheetcore` 中用于 Calibri 兼容列宽/折行计算。
- PDF 导出：常规 + 粗体两套都嵌进 PDF（`/F1`、`/F2`），粗体文字下发真 700 字形，
  不做描边模拟；字体流用 Flate 压缩，一页含两套字体的 PDF 约 5.7 MB。

许可证：OFL 1.1，见 https://scripts.sil.org/OFL
