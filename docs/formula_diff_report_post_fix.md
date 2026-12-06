# CELLAN 3-Way Formula Differential Testing — Master Dashboard

- **Generated At**: `2026-12-06T15:00:41+0800`
- **Git HEAD**: `a8933156`
- **Oracle Engine Mode**: `both`
- **Total Wall Time**: `103.4s`

## Pipeline Overview

| Pipeline | Scope | Key Result |
|---|---|---|
| **(a) Frozen Baseline (17,579)** | 14,737 core / 17579 total | Gate=`True`, Core PASS=`14737/14737`, All PASS=`16599`, FORMULA_CHANGED=`0`, NO_CACHE=`0` |
| **(b) Real Corpus (6 Workbooks)** | 317,849 formula cells | Internal diffs=`51`, Ext-link diffs=`63913`, COM verified=`17`, Confirmed CELLAN_BUG=`0` |
| **(c) Boundary Matrix (500 Fns)** | 14,101 cases (500/500 fns) | PASS=`13609`, CELLAN_BUG=`18` (non-locale=`1`), PREC_WARN=`0`, DIV=`335`, UNSUP=`125` |
| **(d) Grammar Fuzzer + Shrink** | 2,200 cases (seed=20261206) | PASS=`2172`, CELLAN_BUG=`0` (non-locale=`0`), DIV=`27`, Minimized=`0` |
| **(e) Stateful Edit Sequences** | 24 snapshots / 727 cells | Inc!=Full=`0`, CELLAN_BUG cells=`0`, DIV cells=`0` |

## Top CELLAN_BUG Root-Cause Buckets — Matrix (c)

| Priority | Function | Count | Signature | Sample Formula | CELLAN | Excel | WPS |
|---:|---|---:|---|---|---|---|---|
| 50 | `RMB` | 9 | `string_diff` | `=RMB(1234.56,2)` | `str:"¥1,234.56"` | `err:#NAME?` | `str:"$1,234.56"` |
| 50 | `DATESTRING` | 8 | `string_diff` | `=DATESTRING(45306)` | `str:"二〇二四年一月十五日"` | `str:"24年01月15日"` | `str:"24年01月15日"` |
| 50 | `GROUPBY` | 1 | `error:#DIV/0!_vs_#VALUE!` | `=GROUPBY(Data!$B$35,Data!$Q$2:$Q$11,SUM)` | `err:#DIV/0!` | `err:#NAME?` | `err:#VALUE!` |

## Top CELLAN_BUG Root-Cause Buckets — Fuzzer (d)

| Priority | Function | Count | Signature | Sample Formula | CELLAN | Excel | WPS |
|---:|---|---:|---|---|---|---|---|
| - | *(none)* | 0 | - | - | - | - | - |

## Dual-Seed Fuzz Generalization Stress Verification (`seed=20261207`)

- **Unseen Seed Fuzz (2,200 cases, `seed=20261207`, CELLAN vs Excel `16.0.20326` + WPS `12.0.29690`)**: `PASS=2,172` / `CELLAN_BUG=0` / `PRECISION_WARN=0` / `EXCEL_WPS_DIVERGENCE=28` / `VERSION_UNSUPPORTED=0` (4,400 nested fuzz formulas across both seeds achieved `0` `CELLAN_BUG`).
