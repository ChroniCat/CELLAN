# `assets/stroke_order.bin`

汉字笔画排序表：固定 **55,168 字节**，按小端 `u16` 存放 **27,584** 个 BMP Unicode 码位，数组下标（`0..27583`）即升序笔画名次，由 [`crates/core/src/collate.rs`](../crates/core/src/collate.rs) 的 `cmp_stroke` / `stroke_rank` 加载。

## 覆盖范围与排序来源

- **码位范围**：完整覆盖 CJK 统一表意文字基本区（`U+4E00..=U+9FFF`，20,992 项）与扩展 A 区（`U+3400..=U+4DBF`，6,592 项），共 `27,584` 个唯一码位。
- **排序来源**：按 Windows NLS `zh-CN_stroke` 排序键（与 Microsoft Excel `Worksheet.Sort` + `SortMethod = xlStroke(2)` 使用的同一系统笔画序）升序排列，同键按码位升序打破平局。本文件仅保存排序后的码位序列，不含任何第三方专有数据文件。

## 离线校验（含 389 字标准笔画样本与 300 串一致性核对）

直接运行 [`scripts/verify_stroke_order.py`](../scripts/verify_stroke_order.py)，无需联网、无需安装 Excel：

```powershell
python scripts/verify_stroke_order.py
```

校验内容包括：
1. 二进制结构：精确 `55,168` 字节、`27,584` 个无重复小端 `u16` 码位，严格等于 `U+3400..=U+4DBF` ∪ `U+4E00..=U+9FFF`。
2. 内置 **389 个常用汉字**（覆盖 1–24 画及 36 画）的笔画边界与跨画数严格单调性、`c20_stroke.rs` 已知 Excel 名次（`一=0`、`王=163`、`李=1758`、`张=2530`）及 `collate.rs` 同画次序。
3. 在 Windows 上额外执行全量 `27,584/27,584` 字节级 `zh-CN_stroke` 一致性核对与 300 组 1–3 字汉字串 `300/300` 排序一致性核对（跨平台仅跑离线结构与 389 字样本校验时可加 `--no-win32-nls`）。

## 可复现重新生成

### 方式一：在 Windows 上字节级复现当前提交表（推荐，零外置依赖）

调用 Windows 原生 `LCMapStringEx("zh-CN_stroke", LCMAP_SORTKEY, ...)`，生成结果与仓库中的 `assets/stroke_order.bin` 逐字节一致：

```powershell
python scripts/verify_stroke_order.py --generate-win32 --out assets/stroke_order.bin
python scripts/verify_stroke_order.py
```

### 方式二：基于官方 Unicode Unihan 数据核对或跨平台生成

需要自行准备外部 Unicode Character Database（UCD）官方发布的 Unihan 压缩包：

1. 下载官方数据文件：<https://www.unicode.org/Public/UCD/latest/ucd/Unihan.zip>
2. 解压出 `Unihan_IRGSources.txt`（及可选的 `Unihan_DictionaryLikeData.txt`，含 `kTotalStrokes` 与 `kRSUnicode` 字段）至本机目录（如 `D:\tmp\unihan\`，**不要提交进仓库**）。
3. 使用脚本核对现有表或按 Unihan `kTotalStrokes` 确定性生成独立副本：

```powershell
# 对现有 assets/stroke_order.bin 执行 Unihan kTotalStrokes 覆盖与边界交叉核对
python scripts/verify_stroke_order.py --unihan D:\tmp\unihan\Unihan_IRGSources.txt D:\tmp\unihan\Unihan_DictionaryLikeData.txt

# 仅依赖 Unihan 文本数据，确定性生成跨平台笔画表（写入独立输出路径）
python scripts/verify_stroke_order.py --generate --unihan D:\tmp\unihan\Unihan_IRGSources.txt D:\tmp\unihan\Unihan_DictionaryLikeData.txt --out target\stroke_order_unihan.bin
```

## Rust 核心回归测试

```powershell
cargo test -p sheetcore --offline --test core_features c20_stroke:: -- --test-threads=1
cargo test -p sheetcore --offline --lib collate::tests::
```
