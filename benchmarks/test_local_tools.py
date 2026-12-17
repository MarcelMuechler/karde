"""Check the frozen annotation rules without needing Git or rsync in CI."""

from pathlib import Path
import runpy
import sys
import tempfile
import unittest
from unittest.mock import patch

directory = Path(__file__).parent / "experiments" / "304"
with patch.object(sys, "path", [str(directory), *sys.path]):
    tools = runpy.run_path(str(directory / "local_tools.py"))


class ToolAnnotations(unittest.TestCase):
    def test_trace_boundary_and_filename_bytes(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            trace = root / "git"
            lines = [
                f"12:34:56.123456 git.c:99    trace: built-in: git ls-files --stage -- sample-{i:02}.txt\n"
                for i in range(24)
            ]
            trace.write_bytes("".join(lines).encode())
            data, rows, _, names = tools["reference"](root, "git")
            self.assertEqual(data[slice(*names[24])], b"sample-23.txt")
            self.assertTrue(data[slice(*rows[24]["message"])].startswith(b"trace: built-in:"))
            trace.write_bytes("".join(lines[:-1] + lines[:1]).encode())
            with self.assertRaises(ValueError):
                tools["reference"](root, "git")

    def test_rsync_summaries_do_not_count_as_operations(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            path = root / "rsync"
            header = "2026/12/17 12:34:56 [91] "
            messages = ["building file list"]
            messages.extend(f">f+++++++++ sample-{i:02}.txt" for i in range(24))
            messages.append("sent 130 bytes  received 20 bytes  total size 192")
            path.write_bytes("".join(header + msg + "\n" for msg in messages).encode())
            data, rows, count, names = tools["reference"](root, "rsync")
            self.assertEqual(count, 26)
            self.assertEqual(data[slice(*rows[1]["pid"])], b"91")
            self.assertEqual(set(names), set(range(2, 26)))
            path.write_bytes(data.replace(messages[-1].encode(), messages[0].encode()))
            with self.assertRaises(ValueError):
                tools["reference"](root, "rsync")
