import importlib.util
import pathlib
import subprocess
import sys
import tempfile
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
    @classmethod
    def setUpClass(cls):
        cls._tmpdir = tempfile.TemporaryDirectory()
        tmpdir = pathlib.Path(cls._tmpdir.name)
        cls.source_fasta = tmpdir / "test_sequences.fasta"
        cls.source_fasta.write_text(
            ">test alpha header\nACGTACGTACGT\n>test2 beta header\nGGGTTTAAACCC\n"
            ">test3 gamma header\nTTTTCCCCAAAA\n>test4 delta header\nAACCGGTTAACC\n"
            ">test5 epsilon header\nGATTACA\n>test6 zeta header\nCCCCGGGG\n"
            ">test7 eta header\nATATATATAT\n>test8 theta header\nGGGGAAAATTTT\n"
            ">test9 iota header\nACACACAC\n>test10 kappa header\nTGTGTGTG\n",
            encoding="utf-8",
        )
        cls.sfasta_path = tmpdir / "test_sequences.sfasta"
        crate_root = pathlib.Path(__file__).resolve().parents[2]
        sfa_bin = crate_root / "target" / "release" / "sfa"
        if not sfa_bin.exists():
            subprocess.run(
                ["cargo", "build", "-p", "sfasta", "--release"],
                cwd=crate_root,
                check=True,
            )
        subprocess.run(
            [str(sfa_bin), "convert", str(cls.source_fasta)],
            cwd=crate_root,
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

    @classmethod
    def tearDownClass(cls):
        cls._tmpdir.cleanup()

    def setUp(self):
        mod = load_sfasta_module()
        self.mod = mod
        self.file = mod.Sfasta(str(self.sfasta_path))

    def test_loads_and_reads_sequence(self):
        self.assertEqual(len(self.file), 10)
        self.assertEqual(self.file.sequence_count(), 10)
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

    def test_ordinal_metadata_apis(self):
        seq0 = self.file.get_sequence("test")
        seq1 = self.file.get_sequence("test2")
        self.assertEqual(self.file.sequence_len_by_index(0), len(seq0))
        self.assertEqual(self.file.sequence_len_by_index(1), len(seq1))
        self.assertIsNone(self.file.sequence_len_by_index(999))

        lens = self.file.sequence_lens_by_index([0, 1, 999])
        self.assertEqual(lens[0], len(seq0))
        self.assertEqual(lens[1], len(seq1))
        self.assertIsNone(lens[2])

        window = self.file.get_sequence_window_by_index(0, 1, 5)
        self.assertEqual(window, seq0[1:5])
        self.assertIsNone(self.file.get_sequence_window_by_index(999, 0, 3))

        ids = self.file.get_ids_by_index([0, 1, 999])
        self.assertEqual(ids[0], "test")
        self.assertEqual(ids[1], "test2")
        self.assertIsNone(ids[2])

        eligible = self.file.eligible_indices_by_min_len(12)
        self.assertEqual(eligible[:4], [0, 1, 2, 3])
        self.assertTrue(all(i >= 0 for i in eligible))
        eligible_with_len = self.file.eligible_index_lengths_by_min_len(12)
        self.assertEqual(
            eligible_with_len[:4],
            [
                (0, len(seq0)),
                (1, len(seq1)),
                (2, self.file.sequence_len_by_index(2)),
                (3, self.file.sequence_len_by_index(3)),
            ],
        )

        sampled = self.file.sample_windows_by_length(8, 4, min_len=8, seed=7)
        self.assertEqual(len(sampled), 8)
        for ordinal, start, end in sampled:
            seqlen = self.file.sequence_len_by_index(ordinal)
            self.assertIsNotNone(seqlen)
            self.assertLessEqual(end, seqlen)
            self.assertEqual(end - start, 4)

        sampled_parallel = self.file.sample_sequence_windows_by_length_parallel(
            8, 4, min_len=8, seed=7, threads=2
        )
        self.assertEqual(len(sampled_parallel), 8)
        sampled_parallel_meta = [(o, s, e) for (o, s, e, _seq) in sampled_parallel]
        self.assertEqual(sampled_parallel_meta, sampled)
        for ordinal, start, end, seq in sampled_parallel:
            self.assertIsNotNone(seq)
            self.assertEqual(len(seq), end - start)

        eligible_with_len_8 = self.file.eligible_index_lengths_by_min_len(8)
        sampled_from_pool = self.file.sample_sequence_windows_from_length_pool_parallel(
            eligible_with_len_8, 8, 4, seed=7, threads=2
        )
        self.assertEqual(len(sampled_from_pool), 8)
        sampled_from_pool_meta = [
            (o, s, e) for (o, s, e, _seq) in sampled_from_pool
        ]
        self.assertEqual(sampled_from_pool_meta, sampled)
        for ordinal, start, end, seq in sampled_from_pool:
            self.assertIsNotNone(seq)
            self.assertEqual(len(seq), end - start)

    def test_multiple_list_ids_after_other_calls(self):
        # Ensure preloaded seqloc state is idempotent and repeated calls are safe.
        _ = self.file.get_sequence_record("test")
        self.assertEqual(len(self.file.list_ids()), 10)
        self.assertEqual(len(self.file.list_ids()), 10)


if __name__ == "__main__":
    unittest.main()
