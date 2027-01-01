import contextlib
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import mock_open, patch

from e2e.pooled_probe import isolation, record


class Probe(unittest.TestCase):
    def test_requires_restricted_process_and_workspace(self):
        with (patch("os.geteuid", return_value=10001), patch("os.getegid", return_value=10001),
              patch.object(Path, "read_text", return_value="NoNewPrivs: 1\nCapEff: 0000") as status,
              patch("os.listdir", side_effect=PermissionError) as listing):
            isolation()
            listing.side_effect = None
            with self.assertRaisesRegex(RuntimeError, "workspace listing"):
                isolation()
            listing.side_effect = PermissionError
            for line in ("NoNewPrivs: 0\nCapEff: 0000", "NoNewPrivs: 1\nCapEff: 0001"):
                status.return_value = line
                with self.assertRaisesRegex(RuntimeError, "privileges"):
                    isolation()
            with patch("os.geteuid", return_value=0), self.assertRaisesRegex(RuntimeError, "identity"):
                isolation()

    def test_neighbor_and_restart(self):
        with tempfile.TemporaryDirectory() as tmp:
            paths = [Path(tmp) / name for name in ("a", "b")]
            for home in paths:
                home.mkdir()
                with self.assertRaisesRegex(RuntimeError, "read-only"):
                    record(home, home.name, "1")
            mountinfo = "".join(f"1 2 0:1 / {home}/memory ro - ext4 disk rw\n" for home in paths)
            out = io.StringIO()
            with patch("builtins.open", mock_open(read_data=mountinfo)), contextlib.redirect_stdout(out):
                for home in paths:
                    record(home, home.name, "1").close()
                with self.assertRaisesRegex(RuntimeError, "neighbor"):
                    record(paths[0], "b", "2")
                record(paths[0], "a", "2").close()
                record(paths[1], "b", "3").close()
            reports = [json.loads(line) for line in out.getvalue().splitlines()]
            self.assertEqual([r["starts"] for r in reports], [1, 1, 2, 2])
            self.assertTrue(all(r["wal_bytes"] > 0 for r in reports))
