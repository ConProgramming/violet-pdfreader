"""Synthetic import ordering and content-address verification."""
import contextlib
import hashlib
import importlib.util
import io
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("pdf_import", ROOT / "import.py")
IMPORTER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(IMPORTER)


class ImportTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="pdf-import-test-")
        self.addCleanup(self.temporary.cleanup)
        self.directory = Path(self.temporary.name)
        self.source = self.directory / "source.pdf"
        self.data = (ROOT / "fixtures" / "quarterly-brief.pdf").read_bytes()
        self.source.write_bytes(self.data)
        self.profile = self.directory / "profile"
        self.profile.mkdir()
        self.validator = self.directory / "validator"
        self.cli = self.directory / "violet_emu.py"
        self.argv = ["import.py", str(self.source), "--support-dir", str(self.profile),
                     "--violet-cli", str(self.cli), "--validator", str(self.validator)]

    def test_validated_bytes_precede_document_marker(self):
        calls = []
        token = hashlib.sha256(self.data).hexdigest()[:16]

        def call(args, check):
            self.assertTrue(check)
            calls.append(args)
            if args[0] == str(self.validator):
                self.assertEqual(args[1], "--validate")
                self.assertEqual(Path(args[2]).read_bytes(), self.data)
            elif args[-4:-2] == ["data", "push"]:
                path, file = args[-2:]
                if path == "pdfreader." + token:
                    self.assertEqual(Path(file).read_bytes(), self.data)
                elif path == "pdfreader.doc":
                    self.assertEqual(Path(file).read_text(), token)
                else:
                    self.fail("Unexpected guest data destination")

        with mock.patch.object(sys, "argv", self.argv), mock.patch.object(IMPORTER.subprocess, "run", side_effect=call):
            with contextlib.redirect_stdout(io.StringIO()):
                IMPORTER.main()
        self.assertEqual(len(calls), 4)
        self.assertEqual(calls[0][0], str(self.validator))
        self.assertEqual(calls[1][-2], "pdfreader." + token)
        self.assertEqual(calls[2][-2], "pdfreader.doc")
        self.assertEqual(calls[3][-3:], ["apps", "launch", "pdfreader"])

    def test_invalid_document_never_updates_guest(self):
        calls = []

        def call(args, check):
            calls.append(args)
            raise subprocess.CalledProcessError(1, args)

        with mock.patch.object(sys, "argv", self.argv), mock.patch.object(IMPORTER.subprocess, "run", side_effect=call):
            with self.assertRaises(subprocess.CalledProcessError):
                IMPORTER.main()
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0][0], str(self.validator))


if __name__ == "__main__":
    unittest.main()
