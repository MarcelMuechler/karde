"""Regression tests for the streaming survey checker."""

import io
from pathlib import Path
import runpy
import unittest

check = runpy.run_path(str(Path(__file__).with_name("survey-private.py")))["check_stream"]


class SpanTests(unittest.TestCase):
    def test_utf16_crlf(self):
        rows = b'{"offset":0,"len":16}\n{"offset":20,"len":14}\n'
        self.assertEqual(check(io.BytesIO(rows), 2, 2, 38), "ok")
        self.assertNotEqual(check(io.BytesIO(rows), 1, 2, 38), "ok")

    def test_short_and_compressed_inputs(self):
        self.assertEqual(check([], 1, 0, 0), "ok")
        self.assertNotEqual(check([], 1, 0, 1), "ok")
        rows = [b'{"offset":0,"len":6}']
        self.assertEqual(check(rows, 1, 1, None), "ok")
        self.assertNotEqual(check(rows, 1, 1, 10), "ok")
        self.assertNotEqual(check(rows, 1, 2, None), "ok")

    def test_bad_record_stops_consumption(self):
        def stream():
            yield b'{"offset":0,"len":20}'
            yield b'{"offset":15,"len":7}'
            self.fail("read past the first invalid span")

        self.assertNotEqual(check(stream(), 1, 2, None), "ok")
        for bad in (b'{}', b'not-json', b'{"offset":false,"len":3}', b'{"offset":0,"len":-1}'):
            self.assertNotEqual(check([bad], 1, 1, None), "ok")


if __name__ == "__main__":
    unittest.main()
