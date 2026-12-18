#!/usr/bin/env python3
"""从共享 I/E 设计生成独立 HTML。文档构建使用 mistune==3.1.4。"""

import argparse
from pathlib import Path
import re

import mistune


TOOLS = Path(__file__).resolve().parent
SOURCE = TOOLS.parent / "docs/shared-ie-media-move.md"
# 保留已有深链接，桌面目录和移动端选择器共用短标题。
NAV = [
    ("decision", "决策与示例"),
    ("allocation", "选槽、事务与启用"),
    ("s0", "术语速查"),
    ("s1", "路径总览"),
    ("s2", "业务装带"),
    ("s3", "存储槽出库"),
    ("s4", "收回与重新入库"),
    ("s5", "驱动器归槽"),
    ("s6", "禁止驱动器直出"),
    ("pool-cases", "池归属与权限"),
    ("s8", "命令与重试"),
    ("s9", "资源边界"),
    ("s10", "任务与槽位生命周期"),
    ("s11", "历史归属核对"),
    ("s12", "故障与恢复"),
    ("s13", "CLI、SDK 与 HTTP"),
    ("s14", "实现边界"),
    ("s15", "验收标准"),
]


def render():
    markdown = mistune.create_markdown(plugins=["table"])
    content = SOURCE.read_text(encoding="utf-8").split("\n", 1)[1]
    content = re.sub(r"^\[图文版\].*$", "[查看 Markdown 原文](shared-ie-media-move.md)", content, flags=re.M)
    intro, *sections = markdown(content).split("<h2>")
    if len(sections) != len(NAV):
        raise ValueError("二级标题数量已变化，请同步检查 NAV 的顺序和短标题")
    body = [intro.strip()]
    links, options = [], []
    for i, ((anchor, label), section) in enumerate(zip(NAV, sections), 1):
        links.append(f'<a href="#{anchor}"><span>{i:02}</span>{label}</a>')
        options.append(f'<option value="{anchor}">{i} · {label}</option>')
        body.append(f'<section id="{anchor}"><h2>{section.strip()}\n</section>')
    article = "\n".join(body).replace("<table>", '<div class="table" tabindex="0"><table>')
    article = article.replace("</table>", "</table></div>")
    article = re.sub(r"^  (<t[hd]>)", r"\1", article, flags=re.M)
    template = (TOOLS / "shared-ie.html.in").read_text(encoding="utf-8")
    return (template.replace("{{links}}", "\n".join(links))
            .replace("{{options}}", "".join(options))
            .replace("{{body}}", article))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="仅检查 HTML 是否与原文一致")
    output = SOURCE.with_suffix(".html")
    if parser.parse_args().check:
        if output.read_text(encoding="utf-8") != render():
            parser.error("请运行 python3 tools/generate-shared-ie.py 同步图文版")
    else:
        output.write_text(render(), encoding="utf-8")
