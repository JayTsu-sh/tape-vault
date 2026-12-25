#!/usr/bin/env python3
"""Render docs/testing/specs/functional-specification.md to standalone HTML.

Zero third-party dependencies. Re-run whenever functional-specification.md changes:
    python docs/testing/scripts/render_spec_html.py
"""

from __future__ import annotations

import html
import pathlib
import re

ROOT = pathlib.Path(__file__).resolve().parents[1]
SRC = ROOT / "specs" / "functional-specification.md"
DST = ROOT / "specs" / "functional-specification.html"

CSS = """
body { font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "Microsoft YaHei", sans-serif; line-height: 1.6; max-width: 1180px; margin: 0 auto; padding: 24px 32px; color: #1f2328; background: #fff; }
h1, h2, h3 { color: #0f172a; margin-top: 1.6em; border-bottom: 1px solid #e5e7eb; padding-bottom: 0.25em; }
h1 { font-size: 1.9em; }
table { border-collapse: collapse; width: 100%; margin: 12px 0 20px; font-size: 0.92em; }
th, td { border: 1px solid #d0d7de; padding: 8px 10px; text-align: left; vertical-align: top; }
th { background: #f6f8fa; font-weight: 600; }
tr:nth-child(even) td { background: #fcfcfd; }
code { background: #eff1f3; padding: 1px 5px; border-radius: 4px; font-family: Consolas, monospace; font-size: 0.9em; }
a { color: #0969da; text-decoration: none; }
a:hover { text-decoration: underline; }
ul { padding-left: 1.5em; }
blockquote { border-left: 4px solid #d0d7de; margin: 12px 0; padding: 4px 16px; color: #57606a; }
"""


def inline_md(text: str) -> str:
    # Preserve explicit <a id="..."></a> anchors and <br>
    placeholders: dict[str, str] = {}

    def stash(raw: str) -> str:
        key = f"@@PH{len(placeholders)}@@"
        placeholders[key] = raw
        return key

    text = re.sub(r'<a\s+id="[^"]+"></a>', lambda m: stash(m.group(0)), text)
    text = re.sub(r"<br\s*/?>", lambda m: stash("<br>"), text)

    # Escape remaining HTML
    text = html.escape(text)

    # Code spans
    text = re.sub(r"`([^`]+)`", lambda m: f"<code>{m.group(1)}</code>", text)
    # Links
    text = re.sub(r"\[([^\]]+)\]\(([^)]+)\)", lambda m: f'<a href="{m.group(2)}">{m.group(1)}</a>', text)
    # Bold
    text = re.sub(r"\*\*([^*]+)\*\*", r"<strong>\1</strong>", text)

    for key, raw in placeholders.items():
        text = text.replace(html.escape(key), raw).replace(key, raw)
    return text


def md_to_html(md: str) -> str:
    lines = md.splitlines()
    out: list[str] = []
    i = 0
    while i < len(lines):
        line = lines[i]
        stripped = line.strip()

        if not stripped:
            i += 1
            continue

        # Standalone anchor line
        if re.fullmatch(r'<a\s+id="[^"]+"></a>', stripped):
            out.append(stripped)
            i += 1
            continue

        # Headings
        hm = re.match(r"^(#{1,4})\s+(.*)$", line)
        if hm:
            lvl = len(hm.group(1))
            out.append(f"<h{lvl}>{inline_md(hm.group(2).strip())}</h{lvl}>")
            i += 1
            continue

        # Tables
        if stripped.startswith("|") and i + 1 < len(lines) and re.match(r"^\|[\s:|-]+\|?\s*$", lines[i + 1].strip()):
            header_cells = [c.strip() for c in stripped.strip("|").split("|")]
            out.append("<table><thead><tr>" + "".join(f"<th>{inline_md(c)}</th>" for c in header_cells) + "</tr></thead><tbody>")
            i += 2
            while i < len(lines) and lines[i].strip().startswith("|"):
                row_cells = [c.strip() for c in lines[i].strip().strip("|").split("|")]
                out.append("<tr>" + "".join(f"<td>{inline_md(c)}</td>" for c in row_cells) + "</tr>")
                i += 1
            out.append("</tbody></table>")
            continue

        # Unordered list
        if re.match(r"^[-*]\s+", stripped):
            out.append("<ul>")
            while i < len(lines) and re.match(r"^[-*]\s+", lines[i].strip()):
                item = re.sub(r"^[-*]\s+", "", lines[i].strip())
                out.append(f"<li>{inline_md(item)}</li>")
                i += 1
            out.append("</ul>")
            continue

        # Ordered list
        if re.match(r"^\d+\.\s+", stripped):
            out.append("<ol>")
            while i < len(lines) and re.match(r"^\d+\.\s+", lines[i].strip()):
                item = re.sub(r"^\d+\.\s+", "", lines[i].strip())
                out.append(f"<li>{inline_md(item)}</li>")
                i += 1
            out.append("</ol>")
            continue

        # Paragraph
        para = [stripped]
        i += 1
        while i < len(lines) and lines[i].strip() and not re.match(r"^(#{1,4}\s+|[-*]\s+|\d+\.\s+|\||<a\s+id=)", lines[i].strip()):
            para.append(lines[i].strip())
            i += 1
        out.append(f"<p>{inline_md(' '.join(para))}</p>")

    return "\n".join(out)


def render() -> str:
    md = SRC.read_text(encoding="utf-8")
    body = md_to_html(md)
    doc = (
        "<!doctype html>\n"
        '<html lang="zh-CN">\n<head>\n'
        '<meta charset="utf-8">\n'
        '<meta name="viewport" content="width=device-width, initial-scale=1">\n'
        "<title>Tape Vault 产品功能规格说明书</title>\n"
        f"<style>{CSS}</style>\n"
        "</head>\n<body>\n"
        f"{body}\n"
        "</body>\n</html>\n"
    )
    return doc


def main() -> None:
    doc = render()
    DST.write_text(doc, encoding="utf-8", newline="\n")
    print(f"Rendered {DST} ({len(doc)} bytes)")


if __name__ == "__main__":
    main()
