"""PostgreSQL packages can install headers with old timestamps."""

import os
import tempfile
import unittest
from pathlib import Path

from pgrx_bindings_cache import record, restore


class BindingsCacheTest(unittest.TestCase):
    """Cargo checks every file in a watched directory."""

    def test_changed_header_with_an_older_timestamp(self):
        """The bindings depend on whether PostgreSQL enables assertions."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            include = root / "include"
            include.mkdir()
            header = include / "pg_config.h"
            header.write_text("#define USE_ASSERT_CHECKING 1\n")
            output = root / "stdout"
            output.write_text(f"cargo:rerun-if-changed={include}\n")
            manifest = root / "inputs.sha256"
            record(output, manifest, {})

            header.write_text("#undef USE_ASSERT_CHECKING\n")
            os.utime(header, (1, 1))
            restore(output, manifest, {})

            self.assertFalse(output.exists())
