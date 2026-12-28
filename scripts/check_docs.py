#!/usr/bin/env python3
"""Check repository-local documentation links offline. --review adds read-only GC suggestions."""
from __future__ import annotations

import argparse
import html
import os
import posixpath
import re
import subprocess
import sys
import xml.etree.ElementTree as ET
from collections import defaultdict
from pathlib import Path
from urllib.parse import unquote, urlsplit

# Inline links (including linked previews), reference definitions and HTML embeds.
DEST = r'[ \t]*(?:\n[ \t]*)?(?:<([^>\n]+)>|((?:[^()\s\\]|\\.|\([^()\n]*\))+))'
LINK = re.compile(r'\]\(' + DEST + r'(?=\s|\))')
REFERENCE = re.compile(r'^ {0,3}\[(?!\^)[^\]\n]+\]:' + DEST, re.M)
HTML_LINK = re.compile(r"""<(?:a|img|source)\b[^>]*?\s(?:href|src)\s*=\s*["']([^"']+)["']""", re.I)
HISTORY = re.compile(r"(?m)^\s*(?:>\s*)?(?:\*\*)?(?:历史参考|历史记录（K4）|已归档|已废弃|已被取代)")
ARCHIVE = "docs/archive/"


def files_in_git() -> set[str]:
    result = subprocess.check_output(["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"])
    files = set()
    for name in os.fsdecode(result).split("\0"):
        path = Path(name)
        if name and path.is_file() and not path.is_symlink() and path.resolve().is_relative_to(Path.cwd()):
            files.add(name)
    return files


def prose(text):
    """Keep source positions while skipping examples and comments."""
    fence = ""
    depth = 0
    between_blocks = True
    comment = False
    lines = text.splitlines()
    for index, line in enumerate(lines):
        lines[index] = ""
        line = line.expandtabs(4)
        prefix = re.match(r"^(?: {0,3}> ?)*", line)[0]
        quotes = prefix.count(">")
        line = line[len(prefix):]
        if fence and quotes >= depth:
            closing = r" {0,3}" + fence[0] + "{%d,}" % len(fence) + r"\s*"
            if quotes == depth and re.fullmatch(closing, line):
                fence = ""
            continue
        if depth != quotes:
            # An unclosed fence cannot extend beyond its enclosing quote.
            fence = ""
            between_blocks = True
        depth = quotes
        if not comment and between_blocks and line.startswith("    "):
            continue
        if not comment and (match := re.match(r"^ {0,3}(?:[-+*] +|\d+[.)] +)?(`{3,}|~{3,})", line)):
            fence = match[1]
            between_blocks = True
            continue
        between_blocks = not line.strip() or bool(re.match(r"^ {0,3}#{1,6}(?:\s|$)", line))
        # Keep code words for heading IDs without interpreting code as markup.
        line = re.sub(r"(`+)(.*?)\1", lambda m: re.sub(r"[^\w -]", "", m[2]), line)
        if comment:
            _, end, line = line.partition("-->")
            if not end:
                continue
            comment = False
        line = re.sub(r"<!--.*?-->", "", line)
        line, start, _ = line.partition("<!--")
        comment = bool(start)
        lines[index] = line
    return lines


def markdown(text):
    anchors, links = set(), []
    lines = prose(text)
    for line in lines:
        if heading := re.match(r"^ {0,3}#{1,6}\s+(.+)", line):
            # GitHub-style heading IDs for the repository's ATX headings.
            label = re.sub(r"\[([^\]]+)\]\([^)]+\)", r"\1", heading[1].strip())
            label = re.sub(r"\s+#+$", "", label)
            slug = re.sub(r"[^\w -]", "", html.unescape(label).lower()).replace(" ", "-")
            name, suffix = slug, 0
            while name in anchors:
                suffix += 1
                name = f"{slug}-{suffix}"
            anchors.add(name)
        anchors.update(re.findall(r"""<\w+\b[^>]*?\s(?:id|name)=["']([^"']+)["']""", line))
    # A destination can start on the next line. Keep the opening line for diagnostics.
    body = "\n".join(lines)
    for pattern in (LINK, REFERENCE, HTML_LINK):
        start, number = 0, 1
        for match in pattern.finditer(body):
            number += body.count("\n", start, match.start())
            start = match.start()
            dest = match[1] or match[2]
            links.append((number, html.unescape(re.sub(r"\\([()])", r"\1", dest))))
    return anchors, links


def svg(text):
    anchors, links = set(), []
    for element in ET.fromstring(text).iter():
        if "id" in element.attrib:
            anchors.add(element.attrib["id"])
        for key, value in element.attrib.items():
            if key.rsplit("}", 1)[-1] == "href":
                links.append((None, value))
    return anchors, links


def local_target(source, dest):
    url = urlsplit(dest)
    if url.scheme or url.netloc or dest.startswith("//"):
        return None
    path = unquote(url.path)
    if not path:
        target = source
    else:
        target = posixpath.normpath(posixpath.join(posixpath.dirname(source), path)).lstrip("/")
    return target, unquote(url.fragment)


def candidates(files, edges, historical):
    # Follow links from active prose. A self-contained cycle of SVGs has no entry point.
    reached = {f for f in files if f.lower().endswith(".md") and not f.startswith(ARCHIVE)}
    pending = list(reached)
    while pending:
        for dest in edges.get(pending.pop(), ()):
            if dest not in reached and not dest.startswith(ARCHIVE):
                reached.add(dest)
                pending.append(dest)
    for name in sorted(historical):
        yield f"历史材料仍在计划目录 {name}"
    for name in sorted(files - reached):
        if name.startswith("docs/") and not name.startswith(ARCHIVE) and Path(name).suffix.lower() in {
            ".svg", ".png", ".jpg", ".jpeg", ".webp", ".gif", ".avif",
        }:
            yield f"现行文档未引用 {name}"


def check(review):
    files = files_in_git()
    known = files | {parent.as_posix() for name in files for parent in Path(name).parents}
    anchors, links, errors, historical = {}, [], [], set()
    edges = defaultdict(set)
    for name in sorted(files):
        is_md = name.lower().endswith(".md")
        if not is_md and not (name.startswith("docs/") and name.lower().endswith(".svg")):
            continue
        try:
            text = Path(name).read_text(encoding="utf-8-sig")
            if is_md and name.startswith("docs/plans/") and HISTORY.search("\n".join(text.splitlines()[:12])):
                historical.add(name)
            anchors[name], refs = markdown(text) if is_md else svg(text)
            links.extend((name, line, dest) for line, dest in refs)
        except (UnicodeError, ET.ParseError) as exc:
            errors.append(f"{name} 无法解析 {exc}")

    count = 0
    for name, line, dest in links:
        location = f"{name}:{line}" if line else name
        try:
            resolved = local_target(name, dest)
        except ValueError:
            errors.append(f"{location} 链接格式无效 {dest}")
            continue
        if resolved is None:
            continue
        count += 1
        target, fragment = resolved
        if target not in known:
            errors.append(f"{location} 目标不存在 {dest}")
            continue
        edges[name].add(target)
        if fragment and target in anchors and fragment not in anchors[target]:
            if target.lower().endswith(".md") and re.fullmatch(r"L\d+(?:-L\d+)?", fragment):
                continue
            errors.append(f"{location} 锚点不存在 {dest}")

    if review:
        suggestions = list(candidates(files, edges, historical))
        for item in suggestions:
            print(f"[DOCS REVIEW] {item}")
        print(f"[DOCS GC] {len(suggestions)} 项待复核，未改动文件。请核对版本、实现引用、图文一致性和重复内容。")
    for error in errors:
        print(f"[DOCS FAIL] {error}", file=sys.stderr)
    print(f"[DOCS] {len(anchors)} 个文档和图示，{count} 处本地引用，{len(errors)} 个错误")
    return int(bool(errors))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--review", action="store_true", help="List historical plans and unreachable images")
    args = parser.parse_args()
    os.chdir(subprocess.check_output(["git", "rev-parse", "--show-toplevel"], text=True).strip())
    sys.exit(check(args.review or os.getenv("GC_WAVE") == "1"))
