#!/usr/bin/env python3
"""Check repository-local documentation links offline. --review adds read-only GC suggestions."""
from __future__ import annotations

import argparse
import os
import posixpath
import re
import subprocess
import sys
import xml.etree.ElementTree as ET
from collections import defaultdict
from functools import cache
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import unquote, urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "target" / "doc-check"))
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


@cache
def markdown_parser():
    try:
        from markdown_it import MarkdownIt
    except ImportError as exc:
        raise SystemExit("缺少文档检查依赖，请运行 python3 -m pip install --require-hashes "
                         "--only-binary=:all: --target target/doc-check -r scripts/requirements-docs.txt") from exc
    return MarkdownIt("commonmark", {"store_labels": True}).enable(["table", "strikethrough"])


class Embeds(HTMLParser):
    """Read explicit HTML links and anchors only from Markdown's HTML tokens."""

    def __init__(self, line, anchors, links):
        super().__init__()
        self.line, self.anchors, self.links = line, anchors, links

    def handle_starttag(self, tag, attrs):
        for key, value in attrs:
            if key == "id" or (tag == "a" and key == "name"):
                self.anchors.add(value)
            if value and ((tag == "a" and key == "href") or (tag in {"img", "source"} and key == "src")):
                self.links.append((self.line + self.getpos()[0] - 1, value))


def markdown(text):
    """CommonMark handles containers, references and code. Only inspect rendered tokens."""
    anchors, links, env = set(), [], {}
    tokens = markdown_parser().parse(text, env)
    for index, block in enumerate(tokens):
        if block.type not in ("inline", "html_block"):
            continue
        line = block.map[0] + 1
        children = block.children or []
        if index and tokens[index - 1].type == "heading_open":
            label = "".join(t.content for t in children if t.type in ("text", "code_inline"))
            slug = re.sub(r"[^\w -]", "", label.lower()).replace(" ", "-")
            name, suffix = slug, 0
            while name in anchors:
                suffix += 1
                name = f"{slug}-{suffix}"
            anchors.add(name)
        for token in children if block.type == "inline" else [block]:
            if token.type in ("softbreak", "hardbreak"):
                line += 1
            elif token.type in ("html_inline", "html_block"):
                Embeds(line, anchors, links).feed(token.content)
            elif token.type in ("link_open", "image"):
                target = token.attrGet("href" if token.type == "link_open" else "src")
                definition = env.get("references", {}).get(token.meta.get("label"))
                links.append((definition["map"][0] + 1 if definition else line, target))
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
            errors.append(f"{location} 目标不存在 {unquote(dest)}")
            continue
        edges[name].add(target)
        if fragment and target in anchors and fragment not in anchors[target]:
            if target.lower().endswith(".md") and re.fullmatch(r"L\d+(?:-L\d+)?", fragment):
                continue
            errors.append(f"{location} 锚点不存在 {unquote(dest)}")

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
