#!/usr/bin/env python3
"""Unit tests for scripts/render-tools.py including --check mode."""
import importlib.util
import json
import pathlib
import shutil
import subprocess
import sys
import tempfile
import unittest

SCRIPT_PATH = pathlib.Path(__file__).resolve().parent / "render-tools.py"


def _load_render_tools():
    spec = importlib.util.spec_from_file_location("render_tools", SCRIPT_PATH)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


render_tools = _load_render_tools()


def _sample_tool(repo="top/repo", stars=100, notes="ok"):
    return {
        "repo": repo,
        "url": f"https://github.com/{repo}",
        "integration_type": "cli",
        "stars": stars,
        "license": "MIT",
        "pushed_at": "2026-12-01",
        "health": "viable",
        "decision": "candidate",
        "inspection_level": "readme_read",
        "notes": notes,
    }


def _write_tools(root: pathlib.Path, tools: list[dict]) -> None:
    xk = root / "x-knowledge"
    xk.mkdir(parents=True, exist_ok=True)
    (xk / "tools.jsonl").write_text(
        "".join(json.dumps(t) + "\n" for t in tools),
        encoding="utf-8",
    )


class RenderToolsCheckTest(unittest.TestCase):
    def test_check_passes_on_fresh_file_ignoring_volatile_timestamp(self):
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            _write_tools(root, [_sample_tool("top/repo", 100, "ok"), _sample_tool("a/tie", 10, "note")])
            self.assertEqual(render_tools.main([], root=root), 0)

            out = root / "x-knowledge/tool-candidates.md"
            original = out.read_text(encoding="utf-8")
            modified_ts = "\n".join(
                '  at: "2020-01-01T00:00:00+09:00"'
                if line.startswith("  at:")
                else ("  by: scripts/render-tools.rs" if line == "  by: scripts/render-tools.py" else line)
                for line in original.split("\n")
            )
            out.write_text(modified_ts, encoding="utf-8")

            self.assertEqual(render_tools.main(["--check"], root=root), 0)
            self.assertEqual(render_tools.main(["--check"], root=root), 0)
            self.assertEqual(out.read_text(encoding="utf-8"), modified_ts)

    def test_check_fails_on_stale_file_without_overwriting(self):
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            _write_tools(root, [_sample_tool("top/repo", 100, "ok")])
            self.assertEqual(render_tools.main([], root=root), 0)

            out = root / "x-knowledge/tool-candidates.md"
            stale = out.read_text(encoding="utf-8").replace("| ok |", "| stale |")
            out.write_text(stale, encoding="utf-8")

            self.assertEqual(render_tools.main(["--check"], root=root), 1)
            self.assertEqual(out.read_text(encoding="utf-8"), stale)

    def test_check_fails_when_output_missing_without_creating_it(self):
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            _write_tools(root, [_sample_tool("top/repo", 100, "ok")])
            out = root / "x-knowledge/tool-candidates.md"

            self.assertEqual(render_tools.main(["--check"], root=root), 1)
            self.assertFalse(out.exists())

    def test_normalize_for_check_only_normalizes_frontmatter(self):
        doc = (
            "---\n"
            "generated:\n"
            "  by: scripts/render-tools.py\n"
            '  at: "2026-01-01T00:00:00+09:00"\n'
            "---\n\n"
            '  at: "body-value"\n'
        )
        normalized = render_tools.normalize_for_check(doc)
        self.assertIn("  by: scripts/render-tools\n", normalized)
        self.assertIn("  at: <volatile>\n", normalized)
        self.assertIn('\n  at: "body-value"\n', normalized)

    def test_cli_check_exit_codes_and_non_overwrite(self):
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            (root / "scripts").mkdir()
            script_copy = root / "scripts/render-tools.py"
            shutil.copy2(SCRIPT_PATH, script_copy)
            _write_tools(root, [_sample_tool("top/repo", 100, "ok")])

            gen = subprocess.run([sys.executable, str(script_copy)], capture_output=True, text=True)
            self.assertEqual(gen.returncode, 0, gen.stderr)

            fresh = subprocess.run([sys.executable, str(script_copy), "--check"], capture_output=True, text=True)
            self.assertEqual(fresh.returncode, 0, fresh.stderr)

            out = root / "x-knowledge/tool-candidates.md"
            stale_text = out.read_text(encoding="utf-8").replace("| ok |", "| modified |")
            out.write_text(stale_text, encoding="utf-8")

            stale = subprocess.run([sys.executable, str(script_copy), "--check"], capture_output=True, text=True)
            self.assertNotEqual(stale.returncode, 0)
            self.assertEqual(out.read_text(encoding="utf-8"), stale_text)


if __name__ == "__main__":
    unittest.main()
