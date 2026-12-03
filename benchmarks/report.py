"""Render an offline CELLAN benchmark report. No external fonts, scripts or data."""

from collections import Counter
from html import escape


# The runner classifies metrics. Preserve its decisions, including incomparable rows.
_STATUS = {
    "severe": ("严重退化", "slower"),
    "warning": ("退化警告", "slower"),
    "notice": ("轻微退化", "slower"),
    "improved": ("改善", "improved"),
    "stable": ("稳定", "stable"),
    "noisy": ("需复测", "unrated"),
    "incomparable": ("不可比", "unrated"),
    "new": ("无基线", "unrated"),
}


def _text(value):
    return escape(str(value))


def _number(value):
    if value is None:
        return "—"
    if 0 < abs(value) < 0.001:
        return f"{value:.3g}"
    return f"{value:,.3f}".rstrip("0").rstrip(".")


def _revision(info):
    return f'{_text(info["version"])} · <code>{_text(info["commit"][:10])}</code>' + (
        "（含未提交改动）" if info.get("dirty") else ""
    )


def _row(m):
    status = m["status"]
    title, group = _STATUS[status]
    change = m["change_pct"]
    delta = "—" if change is None else f"{change:+.1f}%"
    samples = " · ".join(_text(value) for value in m["samples"])
    return f"""<tr class="{status}" data-group="{group}">
      <td><b>{_text(m["label"])}</b><code>{_text(m["scenario"])}</code></td>
      <td><code>{_text(m["metric"])}</code></td>
      <td><details><summary>{_number(m["median"])} <small>{_text(m["unit"])}</small></summary>
      <div class="samples">{samples}</div></details></td>
      <td>{_number(m["reference"])}</td><td class="delta">{delta}</td>
      <td><span class="badge">{title}</span></td></tr>"""


def _desktop_traces(result):
    """Each row is one real window. Keep measurements in chronological order."""
    if result["mode"] != "Desktop":
        return ""
    sections = []
    for case in result["cases"]:
        runs = [r[case] for r in result["rounds"]]
        limit = max(50, max(max(r["wheel_samples_ms"]) for r in runs))
        rows = []
        for index, r in enumerate(runs, 1):
            samples = r["wheel_samples_ms"]
            bars = []
            for i, ms in enumerate(samples):
                height = max(ms / limit * 64, 0.4)
                color = "#b93928" if ms > 50 else "#178774"
                bars.append(f'<rect x="{i * 6}" y="{64 - height:.2f}" width="5" height="{height:.2f}" '
                            f'fill="{color}"><title>第 {i + 1} 次 · {ms:.2f} ms</title></rect>')
            rows.append(f'<div class="trace"><span>第 {index} 轮</span>'
                        f'<svg viewBox="0 0 720 64" role="img" aria-label="120 次滚轮事件延迟">{"".join(bars)}</svg>'
                        f'<span>P95 <b>{r["wheel_p95_ms"]:.2f} ms</b><br>最大 {max(samples):.2f} ms</span></div>')
        stalls = [sum(r[f"wheel_over_{n}ms_count"] for r in runs) for n in (50, 100, 500)]
        first_text = " / ".join(f'{r["text_samples_ms"][0]:.2f}' for r in runs)
        max_text = max(max(r["text_samples_ms"]) for r in runs)
        max_commit = max(max(r["commit_samples_ms"]) for r in runs)
        sections.append(f'<section><h3>{runs[0]["rows"] * 20 // 10000} 万格 · 输入与滚动</h3>'
                        f'<p>各轮首次输入 <b>{first_text} ms</b>。全部交互中，文字输入最长 '
                        f'<b>{max_text:.2f} ms</b>，回车提交最长 <b>{max_commit:.2f} ms</b>。</p>'
                        f'<p>{120 * len(runs)} 次滚动中，超过 50 / 100 / 500 ms 的分别有 '
                        f'{stalls[0]} / {stalls[1]} / {stalls[2]} 次。纵轴上限 {limit:.1f} ms。</p>'
                        f'{"".join(rows)}</section>')
    return """<aside><h2>真实窗口的输入与滚动延迟</h2>
<p>从框架接收输入计至交换缓冲区后的下一帧入口，包含调度等待，不测物理屏幕呈现。
每根柱代表一次滚轮事件，红色表示超过 50 ms。悬停可查看单次读数。</p>""" + "".join(sections) + "</aside>"


def render(result: dict) -> str:
    """Return a self-contained report that can be opened from a local file."""
    env = result["environment"]
    metrics = sorted(result["metrics"], key=lambda m: (
        list(_STATUS).index(m["status"]), -(m["change_pct"] or 0)
    ))
    counts = Counter(_STATUS[m["status"]][1] for m in metrics)
    counts["all"] = len(metrics)
    groups = [("all", "全部指标"), ("slower", "退化"), ("improved", "改善"),
              ("stable", "稳定"), ("unrated", "未评级")]
    filters = "".join(
        f'<button data-group="{key}" aria-pressed="{str(key == "all").lower()}">'
        f'{label}<strong>{counts[key]}</strong></button>' for key, label in groups
    )
    baseline = result["baseline"]
    reference = _revision(baseline) if baseline else "未指定，当前结果仅作记录"
    warnings = "".join(f"<li>{_text(w)}</li>" for w in result["warnings"])
    settings = [
        ("处理器", f'{env["cpu"]} · {env["logical_cpus"]} 个逻辑核心'),
        ("系统", env["os"]), ("工具链", env["rustc"]),
        ("构建", f'{env["profile"]} · {env["backend"]}'),
    ]
    if result["mode"] == "Desktop":
        display, window = env["display"], env["window"]
        settings.extend([
            ("主显示器", f'{display["adapter"]} · {display["width_px"]} × {display["height_px"]} · '
                       f'{display["refresh_hz"] or "未知"} Hz · {display["dpi"]} DPI'),
            ("窗口", f'{window["width_points"]:g} × {window["height_points"]:g} 逻辑点 · '
                   f'{window["pixels_per_point"]:g}× · 滚轮 {window["wheel_lines"]} 行'),
        ])
    settings_html = "".join(f"<dt>{k}</dt><dd>{_text(v)}</dd>" for k, v in settings)
    return f"""<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>CELLAN 性能基准报告 · {_text(result["version"])} · {_text(result["mode"])}</title>
<style>{_STYLE}</style></head><body><main>
<header><div class="top"><b><i aria-hidden="true"></i>CELLAN <span>/ BENCHMARK 1.1</span></b>
<time>{_text(result["started"])}</time></div>
<h1>性能基准报告 <span>{_text(result["mode"])}</span></h1>
<div class="meta"><div>本次版本　{_revision(result)}</div><div>对照基线　{reference}</div></div>
<details class="env"><summary>测试环境　·　{len({m["scenario"] for m in metrics})} 个场景　
预热 {_text(result["warmups"])} 轮　采样 {_text(result["repeats"])} 轮</summary>
<dl>{settings_html}</dl></details></header>
{'<ul>' + warnings + '</ul>' if warnings else ''}
{_desktop_traces(result)}
<nav aria-label="按结果筛选">{filters}</nav>
<div class="tools"><div><h2>指标明细</h2><span id="count" aria-live="polite">共 {len(metrics)} 项</span></div>
<input type="search" aria-label="搜索场景或指标" placeholder="搜索场景或指标" id="search"></div>
<p>数值越低越好。变化按中位数计算，正值表示耗时或用量增加。展开本次中位数可查看各轮原始值。</p>
<div class="table"><table><thead><tr><th>测试场景</th><th>指标</th><th>本次中位数</th>
<th>基线中位数</th><th>变化</th><th>结果</th></tr></thead>
<tbody>{''.join(map(_row, metrics))}</tbody></table>
<div id="empty" hidden>没有匹配的指标，请切换筛选或清空搜索。</div></div>
</main><script>{_SCRIPT}</script></body></html>"""


_SCRIPT = """
const buttons = document.querySelectorAll('nav button');
const search = document.getElementById('search');
const rows = [...document.querySelectorAll('tbody tr')];
function update() {
  const active = document.querySelector('button[aria-pressed=true]').dataset.group;
  const query = search.value.trim().toLowerCase();
  let shown = 0;
  for (const row of rows) {
    row.hidden = (active !== 'all' && active !== row.dataset.group)
      || !row.textContent.toLowerCase().includes(query);
    if (!row.hidden) shown++;
  }
  document.getElementById('count').textContent = shown + ' / ' + rows.length + ' 项';
  document.getElementById('empty').hidden = shown !== 0;
}
for (const b of buttons) b.addEventListener('click', () => {
  for (const other of buttons) other.setAttribute('aria-pressed', other === b);
  update();
});
search.addEventListener('input', update);
update();
"""

_STYLE = """
*{box-sizing:border-box}body{margin:0;color:#192f36;background:#f4f7f7;font:14px/1.55 "Segoe UI","Microsoft YaHei",sans-serif;font-variant-numeric:tabular-nums}
main{width:min(1240px,96%);margin:28px auto 60px}header{background:#12353c;color:white;padding:24px 32px;border-radius:16px}
.top,.meta,.tools,nav{display:flex;align-items:center;flex-wrap:wrap;gap:8px 28px}.top,.tools{justify-content:space-between}
.top{font:12px/1.6 Consolas,monospace;color:#c0d8da}.top b{letter-spacing:2px;color:white;font-size:15px}.top span{color:#7fe2c6;font-size:12px}
i{display:inline-block;width:6px;height:6px;background:#7fe2c6;box-shadow:8px 0 #7fe2c6,0 -8px #7fe2c6,8px -8px #398882;margin-right:18px}
h1{font-size:clamp(25px,4vw,34px);margin:19px 0 8px}h1 span{display:inline-block;color:#92edd0;vertical-align:middle;font:16px Consolas,monospace}
code{font:13px/1.5 Consolas,monospace;overflow-wrap:anywhere}.meta,.env{color:#e0eeef;font-size:13px;overflow-wrap:anywhere}
.env{border-top:1px solid #ffffff2e;margin-top:18px;padding-top:12px;color:#bbd5d7}summary,button{cursor:pointer}
dl{display:grid;grid-template-columns:auto 1fr;gap:6px 20px}dd{color:white;margin:0;min-width:0}
ul{background:#ffefcb;color:#784610;padding:14px 32px;border-radius:10px;overflow-wrap:anywhere}
nav{margin:18px 0 26px;gap:6px}button,input{background:white;color:inherit;font:inherit;border:1px solid #d5e0e1;border-radius:8px;padding:8px 14px}
button{flex:1;text-align:left;white-space:nowrap}button:hover{border-color:#3c777d}button strong{float:right;font-size:21px;line-height:1.1;margin-left:8px}
button[aria-pressed=true]{background:#12665b;color:white;border-color:#12665b}button:focus-visible,summary:focus-visible,input:focus-visible{outline:3px solid #4297dc}
h2{display:inline;font-size:20px}#count,p,small,td:first-child code{color:#577079}#count{font-size:13px;margin-left:12px}p{font-size:13px;margin:8px 0 14px}
aside{margin:22px 0}aside section{background:white;border:1px solid #dbe5e6;border-radius:12px;margin:10px 0;padding:15px 18px}
h3{font-size:16px;margin:0}.trace{display:grid;grid-template-columns:50px 1fr 124px;gap:16px;align-items:center;font-size:13px;color:#476169;margin:8px 0}
.trace svg{width:100%;max-height:76px;border-bottom:1px solid #ccdcdc;background:#f7fbfa}.trace b{color:#16373d}
@media(max-width:620px){.trace{grid-template-columns:1fr 1fr;gap:4px}.trace svg{grid-column:1/-1;grid-row:2}.trace span:last-child{text-align:right}}
.table{border-radius:12px;border:1px solid #dbe5e6;overflow:auto;background:white}table{width:100%;border-collapse:collapse;min-width:800px}
th,td{text-align:right;padding:12px 16px;white-space:nowrap}th{background:#e6efef;font-size:13px;color:#3d5c64}
:is(th,td):nth-child(-n+2){text-align:left;white-space:normal;max-width:280px}td{border-top:1px solid #e6ecee}
tbody tr:hover{background:#f7fbfa}td:first-child code{display:block;font-size:12px}td summary{font-weight:600}small{font-weight:400}
.samples{white-space:normal;max-width:170px;overflow-wrap:anywhere;color:#54686d;font-size:12px;margin-top:5px}
tr{--ink:#52677a;--bg:#edf2f6}.improved{--ink:#086148;--bg:#def5e9}.severe{--ink:#b12431;--bg:#ffe3e6}
.warning,.notice{--ink:#8e4c09;--bg:#fff0cf}.delta,.badge{color:var(--ink);font-weight:600}.badge{font-size:12px;padding:4px 8px;background:var(--bg);border-radius:5px}
#empty{text-align:center;padding:36px;color:#577079}@media(max-width:720px){main{margin:10px auto}header{padding:18px}input{width:100%}button{padding:8px}button strong{font-size:17px}}
@media print{body{background:white}header,button{print-color-adjust:exact}input{display:none}table{min-width:0;font-size:11px}td,th{padding:5px}code{font-size:10px}tr{break-inside:avoid}}
"""
