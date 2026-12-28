"""Offline checks for repository documentation and GC candidates."""
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

CHECK = Path(__file__).with_name("check_docs.py").resolve()


class DocumentationTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.git("init", "-q")

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.root, check=True)

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        return path

    def scan(self, *args, ok=True):
        result = subprocess.run(
            [sys.executable, str(CHECK), *args], cwd=self.root, text=True,
            capture_output=True, env={**os.environ, "GC_WAVE": "0"},
        )
        self.assertEqual(result.returncode, 0 if ok else 1, result.stderr + result.stdout)
        return result.stdout + result.stderr

    def test_move_one_of_five_then_move_whole_group(self):
        names = [f"{i}.svg" for i in range(5)]
        svg = "<svg>" + "".join(f'<a href="{n}"/>' for n in names) + "</svg>"
        for n in names:
            self.write("docs/diagrams/" + n, svg)
        self.git("add", "docs")
        self.assertEqual(self.scan("--review").count("未引用"), 5)
        archive = self.root / "docs/archive/diagrams"
        archive.mkdir(parents=True)
        for i, n in enumerate(names):
            self.git("mv", "docs/diagrams/" + n, "docs/archive/diagrams/" + n)
            if i == 0:
                self.assertEqual(self.scan(ok=False).count("目标不存在"), 8)
        self.assertNotIn("未引用", self.scan("--review"))

    def test_history_marker_and_unused_images_are_only_candidates(self):
        plan = self.write("docs/plans/old.md", "# old\n\n> **历史参考（K4）**。")
        self.write("docs/plans/current.md", "# 评审稿\n\n尚未生效。")
        self.write("docs/archive/old.md", "![old](../diagrams/old.png)")
        self.write("docs/diagrams/old.png", "")
        self.assertNotIn("old.md", self.scan())
        out = self.scan("--review")
        self.assertIn("docs/plans/old.md", out)
        self.assertIn("docs/diagrams/old.png", out)
        self.assertNotIn("current.md", out)
        self.assertTrue(plan.is_file())

    def test_linked_preview_and_transitive_xlink(self):
        self.write("README.md", "[![预览](docs/diagrams/a.png)](docs/diagrams/a.svg)")
        self.write("docs/diagrams/a.png", "")
        self.write("docs/diagrams/a.svg", '<svg xmlns:xlink="http://www.w3.org/1999/xlink"><a xlink:href="b.svg#ok"/></svg>')
        self.write("docs/diagrams/b.svg", '<svg><g id="ok"/></svg>')
        self.assertNotIn("未引用", self.scan("--review"))

    def test_deleted_target_breaks_untouched_source(self):
        self.write("README.md", "# title\n\n[go](docs/example.md)")
        target = self.write("docs/example.md", "# Example")
        self.git("add", ".")
        self.scan()
        target.unlink()
        self.assertIn("README.md:3", self.scan(ok=False))

    def test_local_anchors_code_and_unicode(self):
        self.write("docs/中文 A.md", "### 2.3 Agent · 入口\n### 2.3 Agent · 入口\n")
        self.write("docs/a.md", "[1](中文%20A.md#23-agent--入口-1)\n[2](<中文 A.md#23-agent--入口>)")
        self.scan()
        self.write("docs/a.md", "[bad](中文%20A.md#旧入口)")
        self.assertIn("旧入口", self.scan(ok=False))

    def test_code_in_headings_keeps_its_text(self):
        self.write("README.md", "## `SessionBrain` 与 API\n[go](#sessionbrain-与-api)")
        self.scan()

    def test_inline_examples_do_not_create_edges(self):
        self.write("README.md", "`![image](docs/sample.png)`")
        self.write("docs/sample.png", "")
        self.assertIn("未引用 docs/sample.png", self.scan("--review"))

    def test_wrapped_inline_and_reference_destinations(self):
        self.write("README.md", "[A](\n  docs/a.png)\n\n![B][ref]\n\n[ref]:\n  <docs/b b.png>\n")
        out = self.scan(ok=False)
        self.assertIn("README.md:1 目标不存在 docs/a.png", out)
        self.assertIn("README.md:6 目标不存在 docs/b b.png", out)
        self.write("docs/a.png", "")
        self.write("docs/b b.png", "")
        self.assertNotIn("未引用", self.scan("--review"))

    def test_indented_examples_and_quoted_fences(self):
        self.write("README.md", """
    ![example](gone.svg)
    [example](missing.md)

> ```md
> ![example](gone.svg)
> ```

> > ~~~
> > [example](missing.md)
> > ~~~
""")
        self.scan()

    def test_real_links_after_quoted_and_indented_code(self):
        self.write("README.md", "    [sample](skip)\n[real](one)\n> ```\n> [sample](skip)\n[real](two)\n")
        out = self.scan(ok=False)
        self.assertNotIn("skip", out)
        self.assertIn("README.md:2 目标不存在 one", out)
        self.assertIn("README.md:5 目标不存在 two", out)

    def test_quoted_content_inside_example_does_not_close_fence(self):
        self.write("README.md", "## Sample\n    [code](skip)\n\n~~~md\n> text\n[code](skip)\n~~~\n[real](missing)")
        out = self.scan(ok=False)
        self.assertNotIn("skip", out)
        self.assertIn("README.md:8 目标不存在 missing", out)

    def test_list_indentation_belongs_to_the_container(self):
        for body in ("10. ~~~md\n    [example](skip)\n    ~~~\n\n[real](gone.md)",
                     "- 资料\n\n    [doc](gone.md)", "> 10. item\n>\n>     [doc](gone.md)"):
            with self.subTest(body=body):
                self.write("README.md", body)
                out = self.scan(ok=False)
                self.assertIn("目标不存在 gone.md", out)
                self.assertNotIn("skip", out)

    def test_empty_or_external_targets_and_examples(self):
        self.write("README.md", """
```md
[missing](gone.md)
```
~~~
![missing](gone.png)
~~~
<!-- [not a link](gone.md) -->
`[example](gone.md)` [web](https://example.org/path) [mail](mailto:a@example.org)
[network](//example.org) [data](data:image/png;base64,AA==)
""")
        self.scan()

    def test_reference_definition_html_and_path_forms(self):
        self.write("README.md", '[photo][one]\n\n[one]: <docs/shot (1).png> "example"\n<img src="docs/second.png">')
        out = self.scan(ok=False)
        self.assertIn("shot (1).png", out)
        self.assertIn("second.png", out)
        self.write("docs/shot (1).png", "")
        self.write("docs/second.png", "")
        self.scan()

    def test_svg_ids_and_malformed_svg(self):
        self.write("docs/diagrams/a.svg", '<svg><use href="#missing"/></svg>')
        self.assertIn("missing", self.scan(ok=False))
        self.write("docs/diagrams/a.svg", "<svg>")
        self.assertIn("a.svg", self.scan(ok=False))

    def test_ignored_paths_and_outside_targets_do_not_satisfy_links(self):
        self.write(".gitignore", "local.png\n")
        self.write("docs/local.png", "")
        self.write("docs/a.md", "![local](local.png) [outside](../../oops)")
        out = self.scan(ok=False)
        self.assertIn("local.png", out)
        self.assertIn("oops", out)


if __name__ == "__main__":
    unittest.main()
