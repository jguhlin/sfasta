import importlib.util
import pathlib
import sys
import unittest


def load_sfasta_module():
    """Load the compiled extension module from the workspace target path."""
    crate_root = pathlib.Path(__file__).resolve().parents[1]
    workspace_root = crate_root.parent
    assert workspace_root is not None
    candidates = [
        workspace_root / "target" / "debug" / "libsfasta.so",
        workspace_root / "target" / "release" / "libsfasta.so",
        workspace_root / "target" / "debug" / "libsfasta.abi3.so",
        workspace_root / "target" / "release" / "libsfasta.abi3.so",
        workspace_root / "target" / "debug" / "sfasta.so",
        workspace_root / "target" / "release" / "sfasta.so",
        workspace_root / "target" / "debug" / "sfasta.abi3.so",
        workspace_root / "target" / "release" / "sfasta.abi3.so",
    ]

    if sys.platform == "darwin":
        candidates = [
            workspace_root / "target" / "debug" / "libsfasta.dylib",
            workspace_root / "target" / "release" / "libsfasta.dylib",
            workspace_root / "target" / "debug" / "libsfasta.abi3.dylib",
            workspace_root / "target" / "release" / "libsfasta.abi3.dylib",
        ] + candidates
    elif sys.platform == "win32":
        candidates = [
            workspace_root / "target" / "debug" / "sfasta.pyd",
            workspace_root / "target" / "release" / "sfasta.pyd",
            workspace_root / "target" / "debug" / "sfasta.abi3.pyd",
            workspace_root / "target" / "release" / "sfasta.abi3.pyd",
        ] + candidates

    for path in candidates:
        if path.exists():
            spec = importlib.util.spec_from_file_location("sfasta", path)
            module = importlib.util.module_from_spec(spec)
            assert spec and spec.loader
            spec.loader.exec_module(module)
            return module

    raise FileNotFoundError(
        "Could not locate compiled sfasta module. Checked: "
        + ", ".join(str(path) for path in candidates)
    )


class TestSfastaBindings(unittest.TestCase):
    def setUp(self):
        mod = load_sfasta_module()
        self.mod = mod
        self.file = mod.Sfasta("libsfasta/test_data/test_sequence_conversion.sfasta")

    def test_loads_and_reads_sequence(self):
        self.assertEqual(len(self.file), 10)
        seq = self.file.get_sequence("test")
        self.assertIsNotNone(seq)
        self.assertIsInstance(seq, (bytes, bytearray))
        self.assertIsNone(self.file.get_sequence("definitely_missing"))

    def test_record_and_ids_shape(self):
        rec = self.file.get_sequence_record("test")
        self.assertIsNotNone(rec)
        self.assertEqual(len(rec), 4)
        self.assertEqual(rec[0], b"test")
        self.assertIsNotNone(rec[2])

        rec_by_index = self.file.get_sequence_record_by_index(0)
        self.assertIsNotNone(rec_by_index)
        self.assertEqual(len(rec_by_index), 4)
        self.assertIsNotNone(rec_by_index[2])

        ids = self.file.list_ids()
        self.assertEqual(ids[0], "test")
        self.assertEqual(len(ids), 10)

    def test_batch_sequence_and_slice_apis(self):
        seqs = self.file.get_sequences(["test", "test2", "definitely_missing"])
        self.assertEqual(seqs[0], self.file.get_sequence("test"))
        self.assertEqual(seqs[1], self.file.get_sequence("test2"))
        self.assertIsNone(seqs[2])
        self.assertEqual(
            seqs,
            self.file.get_sequences_parallel(
                ["test", "test2", "definitely_missing"], threads=2
            ),
        )

        seq = self.file.get_sequence("test")
        self.assertIsNotNone(seq)
        window = self.file.get_sequence_slice("test", 1, 5)
        self.assertEqual(window, seq[1:5])

        windows = self.file.get_sequence_slices(
            [("test", 0, 4), ("test2", 2, 6), ("definitely_missing", 0, 3)]
        )
        self.assertEqual(windows[0], self.file.get_sequence("test")[0:4])
        self.assertEqual(windows[1], self.file.get_sequence("test2")[2:6])
        self.assertIsNone(windows[2])
        self.assertEqual(
            windows,
            self.file.get_sequence_slices_parallel(
                [("test", 0, 4), ("test2", 2, 6), ("definitely_missing", 0, 3)],
                threads=2,
                async_mode=True,
            ),
        )

        idx_windows = self.file.get_sequence_slices_by_index(
            [(0, 0, 4), (1, 2, 6), (999, 0, 3)]
        )
        self.assertEqual(idx_windows[0], self.file.get_sequence("test")[0:4])
        self.assertEqual(idx_windows[1], self.file.get_sequence("test2")[2:6])
        self.assertIsNone(idx_windows[2])
        self.assertEqual(
            idx_windows,
            self.file.get_sequence_slices_by_index_parallel(
                [(0, 0, 4), (1, 2, 6), (999, 0, 3)], threads=2
            ),
        )

        seq0 = self.file.get_sequence_record_by_index(0)[2]
        kmers = self.file.get_kmers_by_index(0, [0, 1, 2], 3)
        self.assertEqual(kmers, [seq0[0:3], seq0[1:4], seq0[2:5]])
        self.assertEqual(
            self.file.get_kmers_by_index_parallel([(0, [0, 1, 2], 3)], threads=2),
            [kmers],
        )

    def test_multiple_list_ids_after_other_calls(self):
        # Ensure preloaded seqloc state is idempotent and repeated calls are safe.
        _ = self.file.get_sequence_record("test")
        self.assertEqual(len(self.file.list_ids()), 10)
        self.assertEqual(len(self.file.list_ids()), 10)


if __name__ == "__main__":
    unittest.main()
