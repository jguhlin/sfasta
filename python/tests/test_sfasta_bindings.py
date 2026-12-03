import importlib
import importlib.util
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import unittest


def load_sfasta_module():
    """Load the extension under test from the wheel or the workspace."""
    if os.environ.get("SFASTA_TEST_INSTALLED") == "1":
        return importlib.import_module("sfasta")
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
            ">test9 iota header\nACACACAC\n>test10 kappa header\nAaCcGgTtUuNRysX-A\n",
            encoding="utf-8",
        )
        cls.sfasta_path = tmpdir / "test_sequences.sfasta"
        crate_root = pathlib.Path(__file__).resolve().parents[2]
        sfa_bin = crate_root / "target" / "release" / "sfa"
        if not sfa_bin.exists():
            sfa_bin = crate_root / "target" / "debug" / "sfa"
        if not sfa_bin.exists():
            subprocess.run(
                ["cargo", "build", "--locked", "-p", "sfasta"],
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
        cls.replacement_source_fasta = tmpdir / "replacement_sequences.fasta"
        cls.replacement_source_fasta.write_text(
            ">replacement new header\nTGCATGCATGCA\n",
            encoding="utf-8",
        )
        cls.replacement_sfasta_path = tmpdir / "replacement_sequences.sfasta"
        subprocess.run(
            [str(sfa_bin), "convert", str(cls.replacement_source_fasta)],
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

    def test_persistent_io_backends_match_buffered_random_access(self):
        sampled = self.file.sample_windows_by_length(
            32, 5, min_len=5, seed=0x5FA57A
        )
        requests = [(ordinal, start) for ordinal, start, _ in sampled]
        strands = [bool(index & 1) for index in range(len(requests))]
        expected_sequences = [
            self.file.get_sequence("test"),
            self.file.get_sequence("test10"),
            self.file.get_sequence("definitely_missing"),
        ]
        expected_windows = self.file.get_fixed_sequence_windows_by_index(
            requests, 5
        )
        expected_dna5 = self.file.get_dna5_sequence_windows_by_index(
            requests, 5, reverse_complement=strands
        )
        expected_packed = self.file.get_packed_dna_sequence_windows_by_index(
            requests, 5, reverse_complement=strands
        )

        for backend in ("buffered", "mmap", "mmap_random", "pread"):
            with self.subTest(io_backend=backend):
                reader = self.mod.Sfasta(
                    str(self.sfasta_path), io_backend=backend
                )
                self.assertEqual(reader.sequence_count(), 10)
                self.assertEqual(
                    reader.sample_windows_by_length(
                        32, 5, min_len=5, seed=0x5FA57A
                    ),
                    sampled,
                )
                self.assertEqual(
                    [
                        reader.get_sequence("test"),
                        reader.get_sequence("test10"),
                        reader.get_sequence("definitely_missing"),
                    ],
                    expected_sequences,
                )
                self.assertEqual(
                    reader.get_fixed_sequence_windows_by_index(requests, 5),
                    expected_windows,
                )
                self.assertEqual(
                    reader.get_dna5_sequence_windows_by_index(
                        requests, 5, reverse_complement=strands
                    ),
                    expected_dna5,
                )
                self.assertEqual(
                    reader.get_packed_dna_sequence_windows_by_index(
                        requests, 5, reverse_complement=strands
                    ),
                    expected_packed,
                )

        with self.assertRaisesRegex(ValueError, "mmap_random"):
            self.mod.Sfasta(str(self.sfasta_path), io_backend="not-a-backend")

    def test_reusable_parallel_sessions_match_across_repeated_calls(self):
        record_ids = self.file.list_ids()
        ids = [
            (
                "definitely_missing"
                if index % 17 == 0
                else record_ids[(index * 7) % len(record_ids)]
            )
            for index in range(96)
        ]
        id_slices = [
            (record_id, index % 3, index % 3 + 4)
            for index, record_id in enumerate(ids)
        ]
        ordinal_slices = [
            ((index * 7) % len(record_ids), index % 3, index % 3 + 5)
            for index in range(96)
        ] + [(999, 0, 5)]
        expected_sequences = self.file.get_sequences(ids)
        expected_id_slices = self.file.get_sequence_slices(id_slices)
        expected_ordinal_slices = self.file.get_sequence_slices_by_index(
            ordinal_slices
        )
        eligible = self.file.eligible_index_lengths_by_min_len(5)
        expected_sampled = self.file.sample_sequence_windows_by_length_parallel(
            80, 5, min_len=5, seed=0x51A57A, threads=4
        )
        expected_pool_sampled = (
            self.file.sample_sequence_windows_from_length_pool_parallel(
                eligible, 80, 5, seed=0x51A57A, threads=4
            )
        )

        for backend in ("pread", "mmap", "mmap_random"):
            with self.subTest(io_backend=backend):
                reader = self.mod.Sfasta(
                    str(self.sfasta_path), io_backend=backend
                )
                reader.set_decoded_lane_cache_max_bytes(3072)
                self.assertEqual(reader.decoded_lane_cache_max_bytes(), 3072)

                for _pass in range(2):
                    self.assertEqual(
                        reader.get_sequences_parallel(ids, threads=4),
                        expected_sequences,
                    )
                    self.assertEqual(
                        reader.get_sequence_slices_parallel(
                            id_slices, threads=4, async_mode=True
                        ),
                        expected_id_slices,
                    )
                    self.assertEqual(
                        reader.get_sequence_slices_by_index_parallel(
                            ordinal_slices, threads=4
                        ),
                        expected_ordinal_slices,
                    )
                    self.assertEqual(
                        reader.sample_sequence_windows_by_length_parallel(
                            80,
                            5,
                            min_len=5,
                            seed=0x51A57A,
                            threads=4,
                        ),
                        expected_sampled,
                    )
                    self.assertEqual(
                        reader.sample_sequence_windows_from_length_pool_parallel(
                            eligible,
                            80,
                            5,
                            seed=0x51A57A,
                            threads=4,
                        ),
                        expected_pool_sampled,
                    )

                # Sequential calls still use the parser built from a clone of
                # the same selected backend and remain usable after the
                # session's repeated parallel batches.
                self.assertEqual(reader.get_sequences(ids), expected_sequences)

    @unittest.skipUnless(os.name == "posix", "atomic replacement semantics")
    def test_selected_backends_retain_open_file_after_atomic_replacement(self):
        active = pathlib.Path(self._tmpdir.name) / "atomic_active.sfasta"
        replacement = pathlib.Path(self._tmpdir.name) / "atomic_new.sfasta"
        shutil.copy2(self.sfasta_path, active)
        shutil.copy2(self.replacement_sfasta_path, replacement)

        readers = [
            self.mod.Sfasta(str(active), io_backend=backend)
            for backend in ("pread", "mmap", "mmap_random")
        ]
        ids = ["test", "replacement"] * 48
        expected_old = self.file.get_sequences(ids)
        os.replace(replacement, active)

        for reader in readers:
            self.assertEqual(reader.get_sequences(ids), expected_old)
            self.assertEqual(
                reader.get_sequences_parallel(ids, threads=4), expected_old
            )

        replacement_reader = self.mod.Sfasta(
            str(active), io_backend="pread"
        )
        expected_new = [None, b"TGCATGCATGCA"] * 48
        self.assertEqual(
            replacement_reader.get_sequences_parallel(ids, threads=4),
            expected_new,
        )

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

    def test_batch_records_by_index_preserve_order_duplicates_and_missing(self):
        record_7 = self.file.get_sequence_record_by_index(7)
        record_0 = self.file.get_sequence_record_by_index(0)
        records = self.file.get_sequence_records_by_index([7, 0, 7, 999])

        self.assertEqual(records, [record_7, record_0, record_7, None])
        self.assertEqual(self.file.get_sequence_records_by_index([]), [])
        with self.assertRaises(ValueError):
            self.file.get_sequence_records_by_index([1 << 32])

    def test_decoded_lane_cache_budget(self):
        expected_sequence = self.file.get_sequence("test")
        initial_cache_bytes = self.file.decoded_lane_cache_max_bytes()

        self.assertIsInstance(initial_cache_bytes, int)
        self.assertGreater(initial_cache_bytes, 0)
        self.file.set_decoded_lane_cache_max_bytes(4096)
        self.assertEqual(self.file.decoded_lane_cache_max_bytes(), 4096)
        # This small fixture intentionally omits the optional large-file
        # ordinal-length sidecar; tuning it remains a safe no-op.
        self.assertIsNone(self.file.ordinal_length_cache_max_bytes())
        self.file.set_ordinal_length_cache_max_bytes(4096)
        self.assertIsNone(self.file.ordinal_length_cache_max_bytes())
        self.assertEqual(self.file.get_sequence("test"), expected_sequence)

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

        fixed_requests = [
            (0, 1),
            (1, 2),
            (0, 1),
            (999, 0),
            (0, len(self.file.get_sequence("test")) - 3),
        ]
        packed, valid = self.file.get_fixed_sequence_windows_by_index(
            fixed_requests, 4
        )
        self.assertIsInstance(packed, bytes)
        self.assertIsInstance(valid, bytes)
        self.assertEqual(valid, b"\x01\x01\x01\x00\x00")
        self.assertEqual(len(packed), len(fixed_requests) * 4)
        self.assertEqual(packed[0:4], self.file.get_sequence("test")[1:5])
        self.assertEqual(packed[4:8], self.file.get_sequence("test2")[2:6])
        self.assertEqual(packed[8:12], packed[0:4])
        self.assertEqual(packed[12:20], b"N" * 8)

        physical_packed, physical_valid, physical_to_input_bytes = (
            self.file.get_fixed_sequence_windows_by_index_physical(
                fixed_requests, 4
            )
        )
        self.assertIsInstance(physical_packed, bytes)
        self.assertIsInstance(physical_valid, bytes)
        self.assertIsInstance(physical_to_input_bytes, bytes)
        self.assertEqual(len(physical_to_input_bytes), len(fixed_requests) * 8)
        physical_to_input = [
            int.from_bytes(
                physical_to_input_bytes[offset : offset + 8], "little"
            )
            for offset in range(0, len(physical_to_input_bytes), 8)
        ]
        self.assertEqual(
            physical_to_input,
            sorted(
                range(len(fixed_requests)),
                key=lambda input_row: (*fixed_requests[input_row], input_row),
            ),
        )

        reconstructed_packed = bytearray(len(physical_packed))
        reconstructed_valid = bytearray(len(physical_valid))
        for physical_row, input_row in enumerate(physical_to_input):
            reconstructed_packed[input_row * 4 : (input_row + 1) * 4] = (
                physical_packed[physical_row * 4 : (physical_row + 1) * 4]
            )
            reconstructed_valid[input_row] = physical_valid[physical_row]
        self.assertEqual(bytes(reconstructed_packed), packed)
        self.assertEqual(bytes(reconstructed_valid), valid)

        custom_padded, custom_valid = (
            self.file.get_fixed_sequence_windows_by_index(
                [(999, 0)], 3, padding=ord("?")
            )
        )
        self.assertEqual(custom_padded, b"???")
        self.assertEqual(custom_valid, b"\x00")

        seq0 = self.file.get_sequence_record_by_index(0)[2]
        kmers = self.file.get_kmers_by_index(0, [0, 1, 2], 3)
        self.assertEqual(kmers, [seq0[0:3], seq0[1:4], seq0[2:5]])
        self.assertEqual(
            self.file.get_kmers_by_index_parallel([(0, [0, 1, 2], 3)], threads=2),
            [kmers],
        )

    def test_semantic_ml_window_apis(self):
        sequence = self.file.get_sequence("test10")
        window_len = len(sequence)
        requests = [(9, 0), (9, 0), (999, 0), (9, 1)]
        reverse_complement = [False, True, False, False]

        def dna5(data, reverse=False):
            mapping = {
                ord("A"): 0,
                ord("a"): 0,
                ord("C"): 1,
                ord("c"): 1,
                ord("G"): 2,
                ord("g"): 2,
                ord("T"): 3,
                ord("t"): 3,
            }
            tokens = [mapping.get(byte, 4) for byte in data]
            if reverse:
                tokens = [3 - value if value < 4 else 4 for value in tokens[::-1]]
            return bytes(tokens)

        expected_forward = dna5(sequence)
        expected_reverse = dna5(sequence, reverse=True)
        self.assertEqual(
            expected_forward,
            bytes([0, 0, 1, 1, 2, 2, 3, 3] + [4] * 8 + [0]),
        )

        tokens, valid = self.file.get_dna5_sequence_windows_by_index(
            requests,
            window_len,
            reverse_complement=reverse_complement,
        )
        self.assertIsInstance(tokens, bytes)
        self.assertEqual(valid, b"\x01\x01\x00\x00")
        self.assertEqual(tokens[:window_len], expected_forward)
        self.assertEqual(tokens[window_len : 2 * window_len], expected_reverse)
        self.assertEqual(tokens[2 * window_len :], bytes([4]) * (2 * window_len))

        physical_tokens, physical_valid, physical_permutation_bytes = (
            self.file.get_dna5_sequence_windows_by_index_physical(
                requests,
                window_len,
                reverse_complement=reverse_complement,
            )
        )
        physical_permutation = [
            int.from_bytes(physical_permutation_bytes[offset : offset + 8], "little")
            for offset in range(0, len(physical_permutation_bytes), 8)
        ]
        reconstructed_tokens = bytearray(len(tokens))
        reconstructed_valid = bytearray(len(valid))
        for physical_row, input_row in enumerate(physical_permutation):
            reconstructed_tokens[
                input_row * window_len : (input_row + 1) * window_len
            ] = physical_tokens[
                physical_row * window_len : (physical_row + 1) * window_len
            ]
            reconstructed_valid[input_row] = physical_valid[physical_row]
        self.assertEqual(bytes(reconstructed_tokens), tokens)
        self.assertEqual(bytes(reconstructed_valid), valid)

        packed_bases, ambiguity, packed_valid = (
            self.file.get_packed_dna_sequence_windows_by_index(
                requests,
                window_len,
                reverse_complement=reverse_complement,
            )
        )
        packed_stride = (window_len + 3) // 4
        ambiguity_stride = (window_len + 7) // 8
        self.assertEqual(len(packed_bases), len(requests) * packed_stride)
        self.assertEqual(len(ambiguity), len(requests) * ambiguity_stride)
        self.assertEqual(packed_valid, valid)

        unpacked = bytearray()
        for row in range(len(requests)):
            bases_row = packed_bases[
                row * packed_stride : (row + 1) * packed_stride
            ]
            ambiguity_row = ambiguity[
                row * ambiguity_stride : (row + 1) * ambiguity_stride
            ]
            for position in range(window_len):
                is_ambiguous = (
                    ambiguity_row[position // 8] >> (7 - position % 8)
                ) & 1
                code = (bases_row[position // 4] >> (6 - 2 * (position % 4))) & 3
                unpacked.append(4 if is_ambiguous else code)
            if window_len % 4:
                unused = 2 * (4 - window_len % 4)
                self.assertEqual(bases_row[-1] & ((1 << unused) - 1), 0)
            if window_len % 8:
                unused = 8 - window_len % 8
                self.assertEqual(ambiguity_row[-1] & ((1 << unused) - 1), 0)
        self.assertEqual(bytes(unpacked), tokens)

        (
            physical_bases,
            physical_ambiguity,
            physical_packed_valid,
            packed_permutation_bytes,
        ) = self.file.get_packed_dna_sequence_windows_by_index_physical(
            requests,
            window_len,
            reverse_complement=reverse_complement,
        )
        self.assertEqual(packed_permutation_bytes, physical_permutation_bytes)
        reconstructed_bases = bytearray(len(packed_bases))
        reconstructed_ambiguity = bytearray(len(ambiguity))
        reconstructed_packed_valid = bytearray(len(packed_valid))
        for physical_row, input_row in enumerate(physical_permutation):
            reconstructed_bases[
                input_row * packed_stride : (input_row + 1) * packed_stride
            ] = physical_bases[
                physical_row * packed_stride : (physical_row + 1) * packed_stride
            ]
            reconstructed_ambiguity[
                input_row * ambiguity_stride : (input_row + 1) * ambiguity_stride
            ] = physical_ambiguity[
                physical_row * ambiguity_stride : (physical_row + 1) * ambiguity_stride
            ]
            reconstructed_packed_valid[input_row] = physical_packed_valid[physical_row]
        self.assertEqual(bytes(reconstructed_bases), packed_bases)
        self.assertEqual(bytes(reconstructed_ambiguity), ambiguity)
        self.assertEqual(bytes(reconstructed_packed_valid), packed_valid)

        with self.assertRaises(ValueError):
            self.file.get_dna5_sequence_windows_by_index(
                requests, window_len, reverse_complement=[True]
            )
        with self.assertRaises(ValueError):
            self.file.get_packed_dna_sequence_windows_by_index(
                requests, window_len, reverse_complement=[True]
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
