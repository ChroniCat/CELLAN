# CELLAN 3-Way Formula Differential Testing — Master Dashboard

- **Generated At**: `2026-12-06T13:19:09+0800`
- **Git HEAD**: `76a73beb`
- **Oracle Engine Mode**: `both`
- **Total Wall Time**: `128.4s`

## Pipeline Overview

| Pipeline | Scope | Key Result |
|---|---|---|
| **(a) Frozen Baseline (17,579)** | 14,737 core / 17579 total | Gate=`True`, Core PASS=`14737/14737`, All PASS=`16599`, FORMULA_CHANGED=`0`, NO_CACHE=`0` |
| **(b) Real Corpus (6 Workbooks)** | 317,849 formula cells | Internal diffs=`57`, Ext-link diffs=`63913`, COM verified=`23`, Confirmed CELLAN_BUG=`6` |
| **(c) Boundary Matrix (500 Fns)** | 14,101 cases (500/500 fns) | PASS=`13191`, CELLAN_BUG=`448` (non-locale=`423`), PREC_WARN=`1`, DIV=`322`, UNSUP=`125` |
| **(d) Grammar Fuzzer + Shrink** | 2,200 cases (seed=20261206) | PASS=`2166`, CELLAN_BUG=`6` (non-locale=`6`), DIV=`27`, Minimized=`5` |
| **(e) Stateful Edit Sequences** | 24 snapshots / 727 cells | Inc!=Full=`0`, CELLAN_BUG cells=`0`, DIV cells=`0` |

## Top CELLAN_BUG Root-Cause Buckets — Matrix (c)

| Priority | Function | Count | Signature | Sample Formula | CELLAN | Excel | WPS |
|---:|---|---:|---|---|---|---|---|
| 99 | `VLOOKUP` | 12 | `error:#VALUE!_vs_#N/A` | `=VLOOKUP("Missing",Data!$O$2:$R$11,-1,FALSE)` | `err:#VALUE!` | `err:#N/A` | `err:#N/A` |
| 99 | `VLOOKUP` | 9 | `error:#REF!_vs_#N/A` | `=VLOOKUP("Missing",Data!$O$2:$R$11,5,FALSE)` | `err:#REF!` | `err:#N/A` | `err:#N/A` |
| 99 | `VLOOKUP` | 1 | `number_diff` | `=VLOOKUP("IT",Data!$O$2:$R$11,3)` | `num:950.0` | `num:2100.0` | `num:2100.0` |
| 99 | `VLOOKUP` | 1 | `error:#VALUE!_vs_#REF!` | `=VLOOKUP("IT",Data!$O$2:$R$11,Data!$B$3)` | `err:#VALUE!` | `err:#REF!` | `err:#REF!` |
| 97 | `SUMPRODUCT` | 1 | `type:number_vs_error:#VALUE!` | `=SUMPRODUCT(Data!$B$2)` | `num:0.0` | `err:#VALUE!` | `err:#VALUE!` |
| 96 | `MATCH` | 1 | `number_diff` | `=MATCH(10,Data!$H$2:$H$11,-1)` | `num:10.0` | `num:1.0` | `num:1.0` |
| 96 | `MATCH` | 1 | `type:number_vs_error:#N/A` | `=MATCH(25,Data!$H$2:$H$11,-1)` | `num:10.0` | `err:#N/A` | `err:#N/A` |
| 93 | `IRR` | 2 | `error:#VALUE!_vs_#NUM!` | `=IRR(Data!$B$3)` | `err:#VALUE!` | `err:#NUM!` | `err:#NUM!` |
| 93 | `IRR` | 1 | `error:#DIV/0!_vs_#VALUE!` | `=IRR(Data!$B$35)` | `err:#DIV/0!` | `err:#VALUE!` | `err:#VALUE!` |
| 93 | `IRR` | 1 | `error:#N/A_vs_#VALUE!` | `=IRR(Data!$B$36)` | `err:#N/A` | `err:#VALUE!` | `err:#VALUE!` |
| 93 | `NPV` | 1 | `type:error:#VALUE!_vs_number` | `=NPV(0.05,Data!$B$3)` | `err:#VALUE!` | `num:0.0` | `num:0.0` |
| 93 | `NPV` | 1 | `number_diff` | `=NPV(0.05,Data!$B$18)` | `num:4.761904761904762` | `num:0.0` | `num:0.0` |
| 93 | `XNPV` | 1 | `type:number_vs_error:#VALUE!` | `=XNPV(Data!$B$33,Data!$D$22:$D$26,Data!$E$22:$E$26)` | `num:-2509.7736208122396` | `err:#VALUE!` | `err:#VALUE!` |
| 93 | `XNPV` | 1 | `error:#NUM!_vs_#VALUE!` | `=XNPV(Data!$B$34,Data!$D$22:$D$26,Data!$E$22:$E$26)` | `err:#NUM!` | `err:#VALUE!` | `err:#VALUE!` |
| 92 | `EOMONTH` | 2 | `type:number_vs_error:#NUM!` | `=EOMONTH(DATE(1900,1,31),-1)` | `num:0.0` | `err:#NUM!` | `err:#NUM!` |
| 92 | `FILTER` | 1 | `error:#DIV/0!_vs_#VALUE!` | `=FILTER(Data!$B$35,Data!$D$2:$D$6>15)` | `err:#DIV/0!` | `err:#VALUE!` | `err:#VALUE!` |
| 92 | `FILTER` | 1 | `error:#N/A_vs_#VALUE!` | `=FILTER(Data!$B$36,Data!$D$2:$D$6>15)` | `err:#N/A` | `err:#VALUE!` | `err:#VALUE!` |
| 92 | `PMT` | 1 | `type:number_vs_error:#NUM!` | `=PMT(Data!$B$7,12,10000)` | `num:0.0` | `err:#NUM!` | `err:#NUM!` |
| 90 | `HLOOKUP` | 6 | `error:#VALUE!_vs_#N/A` | `=HLOOKUP("Miss",Data!$O$20:$S$22,-1,FALSE)` | `err:#VALUE!` | `err:#N/A` | `err:#N/A` |
| 90 | `HLOOKUP` | 6 | `error:#REF!_vs_#N/A` | `=HLOOKUP("Miss",Data!$O$20:$S$22,4,FALSE)` | `err:#REF!` | `err:#N/A` | `err:#N/A` |

## Top CELLAN_BUG Root-Cause Buckets — Fuzzer (d)

| Priority | Function | Count | Signature | Sample Formula | CELLAN | Excel | WPS |
|---:|---|---:|---|---|---|---|---|
| 98 | `IF` | 1 | `type:number_vs_error:#NUM!` | `=IF((LEN(Data!$B$24)=SIN(-0.5)),REDUCE(0,Data!$D$2:$D$6,LAMBDA(acc,v,acc+v*2)),WEEKDAY(DATE(1900,0,31)))` | `num:7.0` | `err:#NUM!` | `err:#NUM!` |
| 90 | `MONTH` | 1 | `type:number_vs_error:#NUM!` | `=MONTH(EOMONTH(EOMONTH(DATE(1900,0,31),0),-1))` | `num:1.0` | `err:#NUM!` | `err:#NUM!` |
| 86 | `DAYS` | 1 | `type:number_vs_error:#NUM!` | `=DAYS(WORKDAY(DATE(1900,0,31),0,Data!$G$22:$G$24),WORKDAY(Data!$B$43,5,Data!$G$22:$G$24))` | `num:-66.0` | `err:#NUM!` | `err:#NUM!` |
| 50 | `DAYS360` | 2 | `type:number_vs_error:#NUM!` | `=DAYS360(WORKDAY((DATE(1900,0,31)+1),10,Data!$G$22:$G$24),((DATE(2025,13,0)+1)+0),TRUE)` | `num:45348.0` | `err:#NUM!` | `err:#NUM!` |
| 50 | `ISOWEEKNUM` | 1 | `number_diff` | `=ISOWEEKNUM(Data!$B$42)` | `num:1.0` | `num:52.0` | `num:52.0` |

## Auto-Minimized Reproducers (from Shrinker)

| Orig ID | Function | Orig Len -> Min Len | Minimized Formula | CELLAN | Expected |
|---|---|---|---:|---|---|
| `FUZZ-00028` | `DATE` | 87 -> 16 | `=DATE(1900,0,31)` | `{'type': 'number', 'value': 0.0}` | `{'type': 'error', 'value': '#NUM!'}` |
| `FUZZ-00150` | `ISOWEEKNUM` | 23 -> 23 | `=ISOWEEKNUM(Data!$B$42)` | `{'type': 'number', 'value': 1.0}` | `{'type': 'number', 'value': 52.0}` |
| `FUZZ-00722` | `DATE` | 46 -> 16 | `=DATE(1900,0,31)` | `{'type': 'number', 'value': 0.0}` | `{'type': 'error', 'value': '#NUM!'}` |
| `FUZZ-01005` | `DATE` | 89 -> 16 | `=DATE(1900,0,31)` | `{'type': 'number', 'value': 0.0}` | `{'type': 'error', 'value': '#NUM!'}` |
| `FUZZ-01731` | `DATE` | 104 -> 16 | `=DATE(1900,0,31)` | `{'type': 'number', 'value': 0.0}` | `{'type': 'error', 'value': '#NUM!'}` |
