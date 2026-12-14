use super::*;

fn reset_zstd_decompressor_state()
{
    ZSTD_DECOMPRESSOR.with_borrow_mut(|state| {
        state.dict = None;
        state.decompressor = zstd_decompressor(None);
        state.dictionary_loads = 0;
    });
}

fn zstd_dictionary_loads() -> usize
{
    ZSTD_DECOMPRESSOR.with_borrow(|state| state.dictionary_loads)
}

#[test]
fn legacy_zstd_switches_frame_formats_and_reuses_output()
{
    let data = b"ACGTN compressed legacy block".repeat(32);
    let dictionary = b"compressed legacy block ACGTN".repeat(16);
    let config = CompressionConfig::new()
        .with_compression_type(CompressionType::ZSTD)
        .with_compression_dict(Some(dictionary.clone()));
    let standard = zstd::bulk::Compressor::with_dictionary(3, &dictionary)
        .unwrap()
        .compress(&data)
        .unwrap();
    let magicless = config.compress(&data).unwrap();
    let plain = zstd::bulk::compress(&data, 3).unwrap();
    let mut output = Vec::with_capacity(data.len());
    let allocation = output.as_ptr();
    for frame in [&magicless, &standard, &magicless] {
        assert_eq!(legacy::decompress(&config, frame).unwrap(), data);
        legacy::decompress_into(&config, frame, &mut output).unwrap();
        assert_eq!(output, data);
        assert_eq!(output.as_ptr(), allocation);
    }
    let plain_config = CompressionConfig::new().with_compression_type(CompressionType::ZSTD);
    assert_eq!(legacy::decompress(&plain_config, &plain).unwrap(), data);
    assert!(legacy::decompress(&plain_config, &plain[..4]).is_err());
    assert_eq!(legacy::decompress(&config, &standard).unwrap(), data);
}

#[test]
pub fn test_out_of_range()
{
    let compression_config = CompressionConfig::new();
    let compression_config =
        compression_config.with_compression_type(CompressionType::ZSTD);
    let compression_config = compression_config.with_compression_level(23);
    assert_eq!(compression_config.compression_level, 22);

    // BROTLI
    let compression_config = CompressionConfig::new();
    let compression_config =
        compression_config.with_compression_type(CompressionType::BROTLI);
    let compression_config = compression_config.with_compression_level(12);
    assert_eq!(compression_config.compression_level, 11);
}

#[test]
pub fn roundtrip_rle()
{
    let config = CompressionConfig::new().with_compression_type(CompressionType::RLE);
    let input = vec![
        1u8, 1, 1, 2, 2, 2, 2, 3, 4, 4, 4, 4, 4, 5, 6, 7, 8, 8, 8, 8, 8, 8,
        9,
    ];
    let compressed = compress_rle(&input);
    let decoded = config.decompress(&compressed).expect("RLE decode failed");
    assert_eq!(decoded, input);

    let ascii_data =
        b"ACGTNACGTNACGTNACGTNACGTNACGTNACGTNACGTNACGTN".to_vec();
    let compressed = compress_rle(&ascii_data);
    let decoded = config.decompress(&compressed).expect("RLE decode failed");
    assert_eq!(decoded, ascii_data);
}

#[test]
pub fn roundtrip_delta_u32()
{
    let input: Vec<u8> =
        vec![10u32, 11, 15, 14, 22, 22, 19, 1000, 2_000_000]
            .into_iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();

    let compressed =
        compress_delta_u32(&input).expect("DeltaU32 compress failed");
    let config = CompressionConfig::new()
        .with_compression_type(CompressionType::DeltaU32);
    let decoded = config.decompress(&compressed).expect("DeltaU32 decode failed");
    assert_eq!(decoded, input);

    let roundtrip = config
        .decompress(&config.compress(&input).unwrap())
        .expect("DeltaU32 config roundtrip failed");
    assert_eq!(roundtrip, input);
}

#[cfg(feature = "openzl")]
#[test]
pub fn roundtrip_openzl()
{
    let input = b"OpenZL is useful for typed data compression experiments."
        .to_vec();

    let config = CompressionConfig::new()
        .with_compression_type(CompressionType::OpenZL);
    let roundtrip = config
        .decompress(&config.compress(&input).unwrap())
        .expect("OpenZL config roundtrip failed");
    assert_eq!(roundtrip, input);
}

#[cfg(feature = "openzl")]
#[test]
pub fn roundtrip_openzl_with_level()
{
    let input = b"Repeated repetitive sequence for OpenZL tuning tests. "
        .repeat(4096)
        .to_vec();

    let config = CompressionConfig::new()
        .with_compression_type(CompressionType::OpenZL)
        .with_compression_level(10);

    let roundtrip = config
        .decompress(&config.compress(&input).unwrap())
        .expect("OpenZL config roundtrip with level failed");
    assert_eq!(roundtrip, input);
}

#[test]
pub fn compression_type_code_roundtrip()
{
    let codecs = [
        CompressionType::NONE,
        CompressionType::ZSTD,
        CompressionType::LZ4,
        CompressionType::SNAPPY,
        CompressionType::GZIP,
        CompressionType::XZ,
        CompressionType::BROTLI,
        CompressionType::BZIP2,
        CompressionType::OpenZL,
        CompressionType::RLE,
        CompressionType::DeltaU32,
        CompressionType::Rans,
        CompressionType::RansOrder2,
    ];

    for codec in codecs {
        let code = codec.code();
        let roundtrip =
            CompressionType::from_code(code).expect("invalid codec code");
        assert_eq!(codec, roundtrip);
    }

    assert!(CompressionType::from_code(255).is_err());
}

#[test]
fn compression_transform_code_roundtrip()
{
    let transforms = [
        CompressionTransform::None,
        CompressionTransform::Pack2Bit,
        CompressionTransform::Pack2BitMasked,
        CompressionTransform::Pack2BitMaskedRna,
        CompressionTransform::Pack2BitNpos,
        CompressionTransform::Pack3Bit,
        CompressionTransform::Pack2BitRuns,
    ];

    for transform in transforms {
        let code = transform.code();
        let roundtrip = CompressionTransform::from_code(code)
            .expect("invalid transform code");
        assert_eq!(transform, roundtrip);
    }
}

#[test]
fn no_transform_reverse_owned_reuses_decoded_allocation()
{
    let decoded = b"decoded block contents".to_vec();
    let decoded_ptr = decoded.as_ptr();

    let output = CompressionTransform::None
        .reverse_owned(decoded)
        .expect("no-transform reverse");

    assert_eq!(output.as_ptr(), decoded_ptr);
    assert_eq!(output, b"decoded block contents");
}

#[test]
fn bounded_decode_matches_owned_decode_without_reallocating()
{
    let input = b"ACGTNacgtnACGTNacgtn";
    for kind in [CompressionType::NONE, CompressionType::LZ4, CompressionType::ZSTD] {
        let config = CompressionConfig::new().with_compression_type(kind);
        let frame = config.compress(input).unwrap();
        assert_eq!(config.decompress(&frame).unwrap(), input);
        let mut output = Vec::with_capacity(input.len());
        let original_allocation = output.as_ptr();
        config.decompress_known_len_into(&frame, input.len(), &mut output).unwrap();
        assert_eq!(output, input);
        assert_eq!(output.as_ptr(), original_allocation);
        assert!(config.decompress_known_len_into(&frame, input.len() - 1, &mut output).is_err());
    }
}

#[test]
fn lz4_decompress_into_reuses_caller_allocation()
{
    let input = b"ACGTN0123456789".repeat(4096);
    let config = CompressionConfig::new()
        .with_compression_type(CompressionType::LZ4)
        .with_compression_level(0);
    let compressed = config.compress(&input).expect("compress LZ4");
    let mut output = Vec::with_capacity(input.len());
    let output_ptr = output.as_ptr();

    config
        .decompress_into(&compressed, &mut output)
        .expect("decompress LZ4 into caller buffer");

    assert_eq!(output.as_ptr(), output_ptr);
    assert_eq!(output, input);
}

#[test]
fn zstd_dictionary_decompressor_is_reused_by_dictionary_content()
{
    let dictionary_a = b"ACGTN reference dictionary alpha ".repeat(64);
    let dictionary_b = b"protein dictionary beta MTEYKLVVVG ".repeat(64);
    let payload_a =
        b"ACGTN reference dictionary alpha sequence payload ".repeat(512);
    let payload_b =
        b"protein dictionary beta MTEYKLVVVG payload ".repeat(512);
    let config_a = CompressionConfig::new()
        .with_compression_level(3)
        .with_compression_dict(Some(dictionary_a.clone()));
    let same_content_a = CompressionConfig::new()
        .with_compression_level(3)
        .with_compression_dict(Some(dictionary_a));
    let config_b = CompressionConfig::new()
        .with_compression_level(3)
        .with_compression_dict(Some(dictionary_b));
    let no_dictionary = CompressionConfig::new().with_compression_level(3);
    let compressed_a = config_a.compress(&payload_a).expect("compress A");
    let compressed_b = config_b.compress(&payload_b).expect("compress B");
    let compressed_plain =
        no_dictionary.compress(&payload_a).expect("compress plain");

    reset_zstd_decompressor_state();
    assert_eq!(zstd_dictionary_loads(), 0);

    assert_eq!(
        config_a.decompress(&compressed_a).expect("decode A"),
        payload_a
    );
    assert_eq!(zstd_dictionary_loads(), 1);

    let mut output = Vec::with_capacity(payload_a.len());
    same_content_a
        .decompress_into(&compressed_a, &mut output)
        .expect("decode same-content A");
    assert_eq!(output, payload_a);
    assert_eq!(zstd_dictionary_loads(), 1);

    output.clear();
    output.reserve(payload_b.len());
    config_b
        .decompress_into(&compressed_b, &mut output)
        .expect("decode B");
    assert_eq!(output, payload_b);
    assert_eq!(zstd_dictionary_loads(), 2);

    assert_eq!(
        config_a
            .decompress(&compressed_a)
            .expect("switch back to A"),
        payload_a
    );
    assert_eq!(zstd_dictionary_loads(), 3);

    assert_eq!(
        no_dictionary
            .decompress(&compressed_plain)
            .expect("decode without dictionary"),
        payload_a
    );
    assert_eq!(zstd_dictionary_loads(), 4);
    assert_eq!(
        no_dictionary
            .decompress(&compressed_plain)
            .expect("reuse no-dictionary decoder"),
        payload_a
    );
    assert_eq!(zstd_dictionary_loads(), 4);
}

#[test]
fn zstd_dictionary_decompressor_remains_usable_after_corrupt_input()
{
    let dictionary = b"dictionary recovery ACGTN ".repeat(64);
    let payload = b"dictionary recovery ACGTN payload ".repeat(256);
    let config = CompressionConfig::new()
        .with_compression_level(3)
        .with_compression_dict(Some(dictionary));
    let compressed = config.compress(&payload).expect("compress payload");
    reset_zstd_decompressor_state();

    assert_eq!(
        config.decompress(&compressed).expect("initial decode"),
        payload
    );
    assert_eq!(zstd_dictionary_loads(), 1);
    assert!(config.decompress(&[0xff, 0x00, 0x7f]).is_err());
    assert_eq!(zstd_dictionary_loads(), 1);
    assert_eq!(
        config.decompress(&compressed).expect("decode after error"),
        payload
    );
    assert_eq!(zstd_dictionary_loads(), 1);
}

#[test]
fn lz4_decompress_into_supports_dna_transforms()
{
    let input = b"ACGTNNRYMKSWBDHVacgtn".repeat(2048);
    let config = CompressionConfig::new()
        .with_compression_type(CompressionType::LZ4)
        .with_compression_level(0)
        .with_pre_compression_transform(
            CompressionTransform::Pack2BitMasked,
        );
    let compressed = config.compress(&input).expect("compress LZ4 DNA");
    let mut output = Vec::new();

    config
        .decompress_into(&compressed, &mut output)
        .expect("decompress transformed LZ4");

    assert_eq!(output, input);
}

#[test]
fn lz4_decompress_into_rejects_corrupt_frames_without_panicking()
{
    let config = CompressionConfig::new()
        .with_compression_type(CompressionType::LZ4)
        .with_compression_level(0);
    let mut output = b"stale output".to_vec();

    assert!(config.decompress_into(&[1, 2, 3], &mut output).is_err());
    assert!(
        config
            .decompress_into(&u32::MAX.to_le_bytes(), &mut output)
            .is_err()
    );
    assert!(
        config
            .decompress_into(&[4, 0, 0, 0, 0], &mut output)
            .is_err()
    );
    assert!(output.is_empty());
}

#[test]
fn streaming_codecs_decompress_into_reuse_caller_capacity()
{
    let input =
        b"ACGTN-quality-and-header-like-data-0123456789".repeat(512);
    for compression_type in [
        CompressionType::BROTLI,
        CompressionType::XZ,
        CompressionType::SNAPPY,
        CompressionType::GZIP,
        CompressionType::BZIP2,
    ] {
        let config = CompressionConfig::new()
            .with_compression_type(compression_type)
            .with_compression_level(
                compression_type.default_compression_level(),
            );
        let compressed = config.compress(&input).expect("compress block");
        let mut output = Vec::with_capacity(input.len() + 1024);
        let output_ptr = output.as_ptr();

        config
            .decompress_into(&compressed, &mut output)
            .expect("decompress block into caller buffer");

        assert_eq!(output.as_ptr(), output_ptr, "{compression_type:?}");
        assert_eq!(output, input, "{compression_type:?}");
    }
}

#[test]
fn known_length_streaming_decode_rejects_expansion_past_bound()
{
    let payload = vec![b'A'; 256 * 1024];
    let compression_types = vec![
        CompressionType::BROTLI,
        CompressionType::XZ,
        CompressionType::SNAPPY,
        CompressionType::GZIP,
        CompressionType::BZIP2,
        CompressionType::RLE,
        CompressionType::DeltaU32,
    ];
    #[cfg(feature = "openzl")]
    let compression_types = {
        let mut compression_types = compression_types;
        compression_types.push(CompressionType::OpenZL);
        compression_types
    };

    for compression_type in compression_types {
        let level = match compression_type {
            CompressionType::BROTLI
            | CompressionType::XZ
            | CompressionType::GZIP
            | CompressionType::BZIP2 => 1,
            _ => compression_type.default_compression_level(),
        };
        let config = CompressionConfig::new()
            .with_compression_type(compression_type)
            .with_compression_level(level);
        let compressed = config.compress(&payload).expect("compress bomb");
        let mut output = Vec::new();

        let error = config
            .decompress_pre_transform_into(&compressed, 1024, &mut output)
            .expect_err("known-length decode must reject expansion");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(output.is_empty(), "{compression_type:?}");
        assert!(output.capacity() < payload.len(), "{compression_type:?}");

        config
            .decompress_into(&compressed, &mut output)
            .expect("generic decode remains unbounded");
        assert_eq!(output, payload, "{compression_type:?}");
    }
}

#[test]
fn bounded_streaming_decode_clears_partial_output_after_corruption()
{
    struct PartialThenCorrupt
    {
        emitted_partial_output: bool,
    }

    impl Read for PartialThenCorrupt
    {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize>
        {
            if self.emitted_partial_output {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "corrupt compressed frame",
                ));
            }

            self.emitted_partial_output = true;
            let partial = b"partially decoded bytes";
            let copied = partial.len().min(buffer.len());
            buffer[..copied].copy_from_slice(&partial[..copied]);
            Ok(copied)
        }
    }

    let mut output = b"stale caller output".to_vec();
    let error = decoder::read_decompressor_into(
        PartialThenCorrupt {
            emitted_partial_output: false,
        },
        &mut output,
        Some(1024),
        "test codec",
    )
    .expect_err("corrupt decoder must fail");

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(output.is_empty());
}

#[test]
fn bounded_streaming_decode_reuses_capacity_for_valid_blocks()
{
    let payload = b"bounded streaming output payload ".repeat(256);
    for compression_type in [
        CompressionType::BROTLI,
        CompressionType::XZ,
        CompressionType::SNAPPY,
        CompressionType::GZIP,
        CompressionType::BZIP2,
    ] {
        let config = CompressionConfig::new()
            .with_compression_type(compression_type)
            .with_compression_level(match compression_type {
                CompressionType::BROTLI
                | CompressionType::XZ
                | CompressionType::GZIP
                | CompressionType::BZIP2 => 1,
                _ => compression_type.default_compression_level(),
            });
        let compressed = config.compress(&payload).expect("compress");
        let mut output = Vec::with_capacity(payload.len() + 64);
        let output_ptr = output.as_ptr();

        config
            .decompress_pre_transform_into(
                &compressed,
                payload.len(),
                &mut output,
            )
            .expect("bounded exact decode");

        assert_eq!(output.as_ptr(), output_ptr, "{compression_type:?}");
        assert_eq!(output, payload, "{compression_type:?}");
    }
}

#[test]
fn transformed_range_decode_matches_full_decode()
{
    let cases = [
        (
            CompressionTransform::None,
            b"arbitrary sequence bytes including Uu and symbols".repeat(17),
        ),
        (CompressionTransform::Pack2Bit, b"ACGT".repeat(193)),
        (
            CompressionTransform::Pack2BitMasked,
            b"ACGTUuacgtNRYMKSWBDHV".repeat(67),
        ),
        (
            CompressionTransform::Pack2BitMaskedRna,
            b"ACGUTtacguNRYMKSWBDHV".repeat(67),
        ),
        (
            CompressionTransform::Pack2BitNpos,
            b"ACGTNNACGTNACGT".repeat(73),
        ),
        (CompressionTransform::Pack3Bit, b"ACGTNU".repeat(131)),
    ];

    for (transform, input) in cases {
        let config = CompressionConfig::new()
            .with_compression_type(CompressionType::ZSTD)
            .with_compression_level(1)
            .with_pre_compression_transform(transform);
        let compressed = config.compress(&input).expect("compress range");
        let mut transformed = Vec::new();
        config
            .decompress_pre_transform_into(
                &compressed,
                input.len(),
                &mut transformed,
            )
            .expect("decompress pre-transform block");

        let mut full_output = Vec::new();
        config
            .decompress_known_len_into(
                &compressed,
                input.len(),
                &mut full_output,
            )
            .expect("decompress complete known-length block");
        assert_eq!(full_output, input, "{transform:?} full decode");

        let ranges = [
            (0, 0),
            (0, 1),
            (1, 31),
            (input.len() / 3, 257),
            (input.len() - 37, 37),
            (input.len(), 0),
        ];
        for (start, len) in ranges {
            let mut output = Vec::new();
            config
                .reverse_range_into(
                    &transformed,
                    input.len(),
                    start,
                    len,
                    &mut output,
                )
                .expect("reverse decoded range");
            assert_eq!(
                output,
                input[start..start + len],
                "{transform:?} range {start}..{}",
                start + len
            );
        }

        let mut one_shot_scratch = Vec::new();
        let mut one_shot_output = Vec::new();
        config
            .decompress_range_into(
                &compressed,
                input.len(),
                19,
                101,
                &mut one_shot_scratch,
                &mut one_shot_output,
            )
            .expect("one-shot range decode");
        assert_eq!(one_shot_output, input[19..120], "{transform:?}");
    }
}

#[test]
fn packed_dna_range_decode_materializes_only_the_requested_bases()
{
    let input = b"ACGT".repeat(32 * 1024);
    let config = CompressionConfig::new()
        .with_compression_type(CompressionType::LZ4)
        .with_compression_level(0)
        .with_pre_compression_transform(CompressionTransform::Pack2Bit);
    let compressed = config.compress(&input).expect("compress packed DNA");
    let mut transformed = Vec::new();
    let mut output = Vec::new();

    config
        .decompress_range_into(
            &compressed,
            input.len(),
            65_123,
            1_000,
            &mut transformed,
            &mut output,
        )
        .expect("decode 1kb packed-DNA window");

    assert_eq!(output, input[65_123..66_123]);
    assert_eq!(output.len(), 1_000);
    assert_eq!(transformed.len(), 4 + input.len().div_ceil(4));
    assert!(transformed.len() < input.len() / 3);
}

#[test]
fn two_bit_quad_range_decode_covers_every_edge_alignment()
{
    let input = b"ACGTTGCAACGTGATTACACCGGTACGTACGTTGCACAGTACGTACCA";
    let transformed = pack_nucleotides_2bit(input).expect("pack 2-bit");
    let packed = &transformed[4..];
    let mut quad_output = Vec::new();
    let mut scalar_output = Vec::new();

    for start in 0..=input.len() {
        for end in start..=input.len() {
            unpack_nucleotides_2bit_base_range_into(
                packed,
                start,
                end,
                &mut quad_output,
            );
            unpack_nucleotides_2bit_base_range_into_scalar(
                packed,
                start,
                end,
                &mut scalar_output,
            );
            assert_eq!(quad_output, input[start..end]);
            assert_eq!(quad_output, scalar_output);
        }
    }
}

#[test]
fn two_bit_quad_tables_match_scalar_for_every_packed_byte()
{
    let packed = (0..=u8::MAX).collect::<Vec<_>>();
    let len = packed.len() * 4;
    let mut output = Vec::with_capacity(len);
    let mut dna = Vec::new();
    unpack_nucleotides_2bit_base_range_into_scalar(&packed, 0, len, &mut dna);
    let rna = dna.iter().map(|&base| if base == b'T' { b'U' } else { base })
        .collect::<Vec<_>>();

    for (table, expected) in [(&UNPACK2_QUAD_TABLE, &dna), (&UNPACK2_RNA_QUAD_TABLE, &rna)] {
        for (start, end) in [
            (0, len), (1, len - 1), (2, len - 2), (3, len - 3),
            (len - 3, len - 2), (len - 3, len), (len - 1, len), (len, len),
        ] {
            unpack_nucleotides_2bit_base_range_into_with_table(
                &packed, start, end, &mut output, table,
            );
            assert_eq!(output, expected[start..end]);
        }
    }
}

#[test]
fn transformed_range_decode_rejects_corrupt_layouts()
{
    let masked_config = CompressionConfig::new()
        .with_compression_type(CompressionType::NONE)
        .with_pre_compression_transform(
            CompressionTransform::Pack2BitMasked,
        );
    let input = b"ACGTUuacgtNRYMKSWBDHV";
    let mut masked = masked_config.compress(input).expect("pack masked");
    masked.push(0);
    assert!(
        masked_config
            .reverse_range_into(
                &masked,
                input.len(),
                0,
                input.len(),
                &mut Vec::new(),
            )
            .is_err()
    );

    let pack2_config = CompressionConfig::new()
        .with_compression_type(CompressionType::NONE)
        .with_pre_compression_transform(CompressionTransform::Pack2Bit);
    let mut pack2 = pack2_config.compress(b"ACGT").expect("pack 2-bit");
    pack2.push(0);
    assert!(
        pack2_config
            .reverse_range_into(&pack2, 4, 0, 4, &mut Vec::new())
            .is_err()
    );

    let pack3_config = CompressionConfig::new()
        .with_compression_type(CompressionType::NONE)
        .with_pre_compression_transform(CompressionTransform::Pack3Bit);
    let mut pack3 = pack3_config.compress(b"AAA").expect("pack 3-bit");
    pack3[4] = 0b1100_0000;
    assert!(
        pack3_config
            .reverse_range_into(&pack3, 3, 0, 3, &mut Vec::new())
            .is_err()
    );

    assert!(
        pack2_config
            .reverse_range_into(
                &pack2[..pack2.len() - 1],
                5,
                0,
                4,
                &mut Vec::new()
            )
            .is_err()
    );
    assert!(
        pack2_config
            .reverse_range_into(
                &pack2[..pack2.len() - 1],
                4,
                usize::MAX,
                2,
                &mut Vec::new(),
            )
            .is_err()
    );
}

#[cfg(not(feature = "openzl"))]
#[test]
fn openzl_without_feature_returns_unsupported_errors()
{
    let config = CompressionConfig::new()
        .with_compression_type(CompressionType::OpenZL);
    let mut output = Vec::new();

    assert_eq!(
        config.compress(b"payload").unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(
        config.decompress(b"payload").unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(
        config
            .decompress_into(b"payload", &mut output)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
}

#[test]
fn compression_transform_yaml_name_parse()
{
    let parsed: CompressionConfig = yaml_serde::from_str(
        "compression_type: ZSTD\ncompression_level: 3\npre_compression_transform: pack2_bit_masked\n",
    )
    .expect("yaml parse");
    assert_eq!(
        parsed.pre_compression_transform,
        CompressionTransform::Pack2BitMasked
    );

    let parsed: CompressionConfig = yaml_serde::from_str(
        "compression_type: ZSTD\ncompression_level: 3\npre_compression_transform: pack2_bit_npos\n",
    )
    .expect("yaml parse");
    assert_eq!(
        parsed.pre_compression_transform,
        CompressionTransform::Pack2BitNpos
    );

    let parsed: CompressionConfig = yaml_serde::from_str(
        "compression_type: ZSTD\ncompression_level: 3\npre_compression_transform: pack2_bit_masked_rna\n",
    )
    .expect("RNA YAML parse");
    assert_eq!(
        parsed.pre_compression_transform,
        CompressionTransform::Pack2BitMaskedRna
    );
}

#[test]
fn roundtrip_pack2bit_masked_with_ambiguity()
{
    let input = b"ACGTUNRYMKSWBDHVacgtunrymkswbdhv".to_vec();
    let encoded =
        pack_nucleotides_2bit_masked(&input).expect("masked 2-bit encode");
    let decoded = unpack_nucleotides_2bit_masked(&encoded)
        .expect("masked 2-bit decode");
    assert_eq!(decoded, input);
}

#[test]
fn roundtrip_rna_masked_2bit_preserves_t_u_case_and_ambiguity()
{
    let input = b"ACGUTNRYMKSWBDHVacgutnrymkswbdhv".to_vec();
    let encoded = pack_nucleotides_2bit_masked_rna(&input)
        .expect("RNA masked 2-bit encode");
    let decoded = unpack_nucleotides_2bit_masked_rna(&encoded)
        .expect("RNA masked 2-bit decode");
    assert_eq!(decoded, input);
}

#[test]
fn rna_masked_2bit_avoids_u_escape_overhead()
{
    let input = b"ACGU".repeat(4096);
    let dna = pack_nucleotides_2bit_masked(&input)
        .expect("DNA masked transform accepts U as escapes");
    let rna = pack_nucleotides_2bit_masked_rna(&input)
        .expect("RNA masked transform");
    assert!(rna.len() * 2 < dna.len());
    assert_eq!(unpack_nucleotides_2bit_masked_rna(&rna).unwrap(), input);
}

#[test]
fn compression_dictionary_reads_exactly_its_declared_bytes() {
    let plain = CompressionConfig::new();
    let dictionary = plain
        .clone()
        .with_compression_dict(Some(b"dictionary".to_vec()));
    let mut encoded = Vec::new();
    write_compression_config(&mut encoded, &plain).unwrap();
    write_compression_config(&mut encoded, &dictionary).unwrap();
    write_compression_config(&mut encoded, &plain).unwrap();
    let mut source = encoded.as_slice();
    for config in [plain.clone(), dictionary, plain] {
        assert_eq!(read_compression_config(&mut source).unwrap(), config);
    }
    assert!(source.is_empty());
}

#[test]
fn truncated_compression_dictionary_returns_eof() {
    struct SmallReads<'a>(&'a [u8]);

    impl Read for SmallReads<'_> {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            assert!(
                output.len() <= 4096,
                "unexpected large read for a short input"
            );
            self.0.read(output)
        }
    }

    let mut encoded = Vec::new();
    write_compression_config(&mut encoded, &CompressionConfig::new())
        .unwrap();
    let dictionary_length = 1024u32 * 1024;
    encoded[3..7].copy_from_slice(&dictionary_length.to_le_bytes());
    encoded.extend_from_slice(b"short dictionary");
    let error =
        read_compression_config(&mut SmallReads(&encoded)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
}

#[test]
fn compression_config_roundtrip_pack2bit_masked()
{
    let input = b"ACGTNNNNACGTYRWSKMBDHV".to_vec();
    let config = CompressionConfig::new()
        .with_compression_type(CompressionType::ZSTD)
        .with_compression_level(3)
        .with_pre_compression_transform(
            CompressionTransform::Pack2BitMasked,
        );
    let roundtrip = config
        .decompress(&config.compress(&input).expect("compress"))
        .expect("decompress");
    assert_eq!(roundtrip, input);
}

#[test]
fn pack2bit_rejects_rna_and_softmasked_input()
{
    assert!(pack_nucleotides_2bit(b"ACGU").is_err());
    assert!(pack_nucleotides_2bit(b"acgt").is_err());
}

#[test]
fn roundtrip_pack3bit_preserves_rna_u()
{
    let input = b"ACGTNUNUT".to_vec();
    let encoded =
        pack_nucleotides_3bit(&input).expect("3-bit encode with RNA");
    let decoded =
        unpack_nucleotides_3bit(&encoded).expect("3-bit decode with RNA");
    assert_eq!(decoded, input);
    assert!(pack_nucleotides_3bit(b"acgt").is_err());
}

#[test]
fn roundtrip_pack2bit_npos_with_n_only()
{
    let input = b"ACGTNNNNACGTNNACGT".to_vec();
    let encoded =
        pack_nucleotides_2bit_npos(&input).expect("npos 2-bit encode");
    let decoded =
        unpack_nucleotides_2bit_npos(&encoded).expect("npos 2-bit decode");
    assert_eq!(decoded, input);
}

#[test]
fn pack2bit_npos_rejects_rna_u()
{
    let input = b"AUGC".to_vec();
    assert!(pack_nucleotides_2bit_npos(&input).is_err());
    assert!(pack_nucleotides_2bit_npos(b"acgtn").is_err());
}

#[test]
fn two_bit_blocks_preserve_all_codes_and_partial_quads_for_both_alphabets()
{
    let packed: Vec<_> = (0..=255u8).cycle().take(512).collect();
    for (table, fourth) in
        [(&UNPACK2_QUAD_TABLE, b'T'), (&UNPACK2_RNA_QUAD_TABLE, b'U')]
    {
        let alphabet = [b'A', b'C', b'G', fourth];
        let expected: Vec<_> = packed
            .iter()
            .flat_map(|byte| {
                [6, 4, 2, 0]
                    .map(|shift| alphabet[((byte >> shift) & 3) as usize])
            })
            .collect();
        let mut output = Vec::new();
        for start in 0..4 {
            for len in
                [0, 1, 63, 64, 127, 128, 129, 193, expected.len() - start]
            {
                unpack_nucleotides_2bit_base_range_into_with_table(
                    &packed,
                    start,
                    start + len,
                    &mut output,
                    table,
                );
                assert_eq!(output, expected[start..start + len]);
            }
        }
    }
}

#[test]
fn masked_escape_delta_widths_preserve_the_literal_and_cursor()
{
    for delta in [0, 1, 127, 128, 16_383, 16_384, 1 << 21, u32::MAX] {
        let mut input = vec![0xff];
        encode_varint_u64(u64::from(delta), &mut input);
        let literal = input.len();
        input.extend_from_slice(&[0xfa, 0x00]);
        let mut cursor = 1;
        assert_eq!(
            read_masked_escape(&input, &mut cursor).unwrap(),
            (delta, 0xfa)
        );
        assert_eq!(cursor, literal + 1);
        let mut truncated_cursor = 1;
        assert!(
            read_masked_escape(&input[..literal], &mut truncated_cursor)
                .is_err()
        );
    }
}

#[test]
fn masked_escape_runs_restore_only_the_requested_interval()
{
    for transform in [
        CompressionTransform::Pack2BitMasked,
        CompressionTransform::Pack2BitMaskedRna,
    ] {
        let config = CompressionConfig::new()
            .with_compression_type(CompressionType::NONE)
            .with_pre_compression_transform(transform);
        for run_len in [0, 1, 15, 16, 17, 31, 32, 33] {
            // Escape at zero, a multibyte delta, then consecutive literals.
            let mut source = vec![b'A'; 180];
            source[0] = b'N';
            for (i, base) in
                source[130..130 + run_len].iter_mut().enumerate()
            {
                *base = b"acu?ng"[i % 6];
            }
            let encoded = config.compress(&source).unwrap();
            let mut out = Vec::new();
            for start in [0, 1, 127, 130, 131, 145, 146, 162, 179, 180] {
                for end in start..=source.len() {
                    config
                        .reverse_range_into(
                            &encoded,
                            source.len(),
                            start,
                            end - start,
                            &mut out,
                        )
                        .unwrap();
                    assert_eq!(out, source[start..end]);
                }
            }
        }
    }
}

#[test]
fn masked_escape_runs_validate_positions_outside_the_requested_interval()
{
    let config = CompressionConfig::new()
        .with_compression_type(CompressionType::NONE)
        .with_pre_compression_transform(
            CompressionTransform::Pack2BitMasked,
        );
    let source = [b'n'; 33];
    let encoded = config.compress(&source).unwrap();
    let payload = 4 + source.len().div_ceil(4) + 4;
    let reject = |input: &[u8]| {
        let err = config
            .reverse_range_into(input, source.len(), 0, 1, &mut Vec::new())
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    };

    let mut past_end = encoded.clone();
    past_end[payload] = 1; // The final run ends one past the last valid index.
    reject(&past_end);
    for i in 1..source.len() {
        let mut duplicate = encoded.clone();
        duplicate[payload + 2 * i] = 0;
        reject(&duplicate);
    }
    reject(&encoded[..encoded.len() - 1]);
    let mut trailing = encoded;
    trailing.push(1);
    reject(&trailing);
}

#[test]
fn masked_pack_preserves_payload_padding_and_escape_deltas()
{
    let input = b"AcgUTn";
    let prefix = [6, 0, 0, 0, 0x1b, 0xc0, 4, 0, 0, 0];
    let dna = [1, b'c', 1, b'g', 1, b'U', 2, b'n'];
    let rna = [1, b'c', 1, b'g', 2, b'T', 1, b'n'];
    assert_eq!(
        pack_nucleotides_2bit_masked(input).unwrap(),
        [prefix.as_slice(), &dna].concat()
    );
    assert_eq!(
        pack_nucleotides_2bit_masked_rna(input).unwrap(),
        [prefix.as_slice(), &rna].concat()
    );
}
