use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

use crate::libcompression::{
    CompressionConfig, CompressionType, read_compression_config,
    write_compression_config,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
/// Names the built-in compression presets understood by SFASTA.
pub enum CompressionProfileKind
{
    Default = 0,
    DefaultDna = 1,
    Fast = 2,
    Fastest = 3,
    Small = 4,
    Smallest = 5,
    Archive = 6,
    ArchiveXz = 7,
    ArchiveDna = 8,
    ArchiveDnaRans = 9,
    Custom = 255,
}

impl CompressionProfileKind
{
    /// Returns the stable on-disk preset discriminator.
    pub const fn to_u8(self) -> u8
    {
        self as u8
    }

    /// Lossily classifies a preset discriminator.
    ///
    /// Unknown values are retained as [`Self::Custom`] for source
    /// compatibility with callers that used this method before
    /// checked on-disk parsing was introduced. Format readers
    /// should use [`Self::try_from_u8`] so future profile IDs are
    /// not mistaken for the explicitly assigned custom-profile ID
    /// (`255`).
    pub const fn from_u8(value: u8) -> Self
    {
        match value {
            0 => Self::Default,
            1 => Self::DefaultDna,
            2 => Self::Fast,
            3 => Self::Fastest,
            4 => Self::Small,
            5 => Self::Smallest,
            6 => Self::Archive,
            7 => Self::ArchiveXz,
            8 => Self::ArchiveDna,
            9 => Self::ArchiveDnaRans,
            _ => Self::Custom,
        }
    }

    /// Decodes a defined on-disk preset discriminator.
    ///
    /// `255` is the stable discriminator for a self-described custom
    /// profile. Values `10..=254` are unassigned and return `None`,
    /// allowing readers to reject future profile kinds they do
    /// not understand.
    pub const fn try_from_u8(value: u8) -> Option<Self>
    {
        match value {
            0 => Some(Self::Default),
            1 => Some(Self::DefaultDna),
            2 => Some(Self::Fast),
            3 => Some(Self::Fastest),
            4 => Some(Self::Small),
            5 => Some(Self::Smallest),
            6 => Some(Self::Archive),
            7 => Some(Self::ArchiveXz),
            8 => Some(Self::ArchiveDna),
            9 => Some(Self::ArchiveDnaRans),
            255 => Some(Self::Custom),
            _ => None,
        }
    }

    /// Describes which reader features are guaranteed for this preset
    /// kind.
    pub const fn compatibility_matrix(self) -> CompressionProfileCompatibility
    {
        match self {
            Self::Default
            | Self::DefaultDna
            | Self::Fast
            | Self::Fastest
            | Self::Small
            | Self::Smallest
            | Self::Archive
            | Self::ArchiveXz
            | Self::ArchiveDna => CompressionProfileCompatibility {
                decode_supported: true,
                id_index_lookup_supported: true,
                async_lookup_supported: true,
                custom_profile: false,
                description: "Built-in profile",
            },
            Self::ArchiveDnaRans => {
                let supported = CompressionType::rans_available();
                CompressionProfileCompatibility {
                    decode_supported: supported,
                    id_index_lookup_supported: supported,
                    async_lookup_supported: supported,
                    custom_profile: false,
                    description: "Built-in profile requiring rANS support",
                }
            }
            Self::Custom => CompressionProfileCompatibility {
                decode_supported: true,
                id_index_lookup_supported: true,
                async_lookup_supported: true,
                custom_profile: true,
                description: "Self-described custom profile",
            },
        }
    }

    /// Returns `true` when the reader can decode this defined profile
    /// kind.
    pub const fn is_supported(self) -> bool
    {
        self.compatibility_matrix().decode_supported
    }

    /// Returns the user-facing preset name used in CLI and docs.
    pub const fn short_name(self) -> &'static str
    {
        match self {
            Self::Default => "default",
            Self::DefaultDna => "default-dna",
            Self::Fast => "fast",
            Self::Fastest => "fastest",
            Self::Small => "small",
            Self::Smallest => "smallest",
            Self::Archive => "archive",
            Self::ArchiveXz => "archive-xz",
            Self::ArchiveDna => "archive-dna",
            Self::ArchiveDnaRans => "archive-dna-rans",
            Self::Custom => "custom",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Summarizes what runtime features remain valid for a stored profile
/// kind.
pub struct CompressionProfileCompatibility
{
    /// Whether blocks encoded with this profile can be decoded.
    pub decode_supported: bool,
    /// Whether the built-in ID index reader can be used.
    pub id_index_lookup_supported: bool,
    /// Whether async lookup paths are supported.
    pub async_lookup_supported: bool,
    /// Whether this profile came from a non-built-in custom
    /// definition.
    pub custom_profile: bool,
    /// Short human-readable explanation of the compatibility result.
    pub description: &'static str,
}

fn default_id_index_order() -> usize
{
    256
}

fn default_id_index_branch_factor() -> usize
{
    256
}

fn default_id_index_front_coded_restart() -> usize
{
    16
}

fn default_seqloc_page_target_records() -> usize
{
    256
}

fn default_seqloc_restart_interval() -> usize
{
    16
}

fn default_ordinal_id_page_target_records() -> usize
{
    256
}

fn default_ordinal_id_restart_interval() -> usize
{
    16
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
/// Compression settings specific to the string ID B+ tree.
pub struct IdIndexCompressionProfile
{
    /// Codec used for B+ tree pages.
    #[serde(flatten)]
    pub compression: CompressionConfig,
    /// Maximum records per leaf page during bulk construction.
    #[serde(default = "default_id_index_order")]
    pub order: usize,
    /// Maximum child pointers per internal page.
    #[serde(default = "default_id_index_branch_factor")]
    pub branch_factor: usize,
    /// Restart spacing for front-coded strings inside leaf pages.
    #[serde(default = "default_id_index_front_coded_restart")]
    pub front_coded_restart: usize,
}

impl Default for IdIndexCompressionProfile
{
    fn default() -> Self
    {
        Self {
            compression: CompressionConfig::new(),
            order: default_id_index_order(),
            branch_factor: default_id_index_branch_factor(),
            front_coded_restart: default_id_index_front_coded_restart(),
        }
    }
}

impl IdIndexCompressionProfile
{
    /// Builds an ID-index profile from a single page codec.
    pub const fn from_compression(compression: CompressionConfig) -> Self
    {
        Self {
            compression,
            order: 256,
            branch_factor: 256,
            front_coded_restart: 16,
        }
    }
}

impl CompressionProfile
{
    #[inline]
    fn profile_yaml(profile: &str) -> &'static str
    {
        match profile {
            "default" => include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/compression_profiles/default.yaml"
            )),
            "default_dna" => include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/compression_profiles/default_dna.yaml"
            )),
            "fast" => include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/compression_profiles/fast.yaml"
            )),
            "fastest" => include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/compression_profiles/fastest.yaml"
            )),
            "small" => include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/compression_profiles/small.yaml"
            )),
            "smallest" => include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/compression_profiles/smallest.yaml"
            )),
            "archive" => include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/compression_profiles/archive.yaml"
            )),
            "archive_xz" => include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/compression_profiles/archive_xz.yaml"
            )),
            "archive_dna" => include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/compression_profiles/archive_dna.yaml"
            )),
            _ => panic!("Unknown compression profile: {profile}"),
        }
    }

    /// Returns the built-in default preset.
    pub fn preset_default() -> Self
    {
        yaml_serde::from_str(Self::profile_yaml("default")).unwrap()
    }

    /// Returns the built-in DNA-oriented default preset.
    pub fn default_dna() -> Self
    {
        yaml_serde::from_str(Self::profile_yaml("default_dna")).unwrap()
    }

    /// Returns the low-latency preset.
    pub fn fast() -> Self
    {
        yaml_serde::from_str(Self::profile_yaml("fast")).unwrap()
    }

    /// Returns the minimum-compression, maximum-throughput preset.
    pub fn fastest() -> Self
    {
        yaml_serde::from_str(Self::profile_yaml("fastest")).unwrap()
    }

    /// Returns the smaller-on-disk preset.
    pub fn small() -> Self
    {
        yaml_serde::from_str(Self::profile_yaml("small")).unwrap()
    }

    /// Returns the size-first preset used before full archival mode.
    pub fn smallest() -> Self
    {
        yaml_serde::from_str(Self::profile_yaml("smallest")).unwrap()
    }

    /// Returns the general archival preset.
    pub fn archive() -> Self
    {
        yaml_serde::from_str(Self::profile_yaml("archive")).unwrap()
    }

    /// Returns the archival preset that prefers XZ in more places.
    pub fn archive_xz() -> Self
    {
        yaml_serde::from_str(Self::profile_yaml("archive_xz")).unwrap()
    }

    /// Returns the archival preset specialized for mostly-DNA
    /// sequence data.
    pub fn archive_dna() -> Self
    {
        yaml_serde::from_str(Self::profile_yaml("archive_dna")).unwrap()
    }

    /// DNA archival policy with first-order rANS and 8 KiB quality
    /// blocks for random FASTQ access.
    pub fn archive_dna_rans() -> Self
    {
        let mut profile = Self::archive_dna();
        profile.apply_record_group_layout(RecordGroupPreset::Random);
        profile.record_groups.qualities = CompressionConfig::new()
            .with_compression_type(CompressionType::Rans)
            .with_compression_level(1);
        profile.record_groups.quality_chunk_bytes = 8 * 1024;
        profile
    }

    /// Applies only the group/chunk/slab geometry from a record-group
    /// preset. Per-lane codecs, transforms, and dictionaries are
    /// preserved.
    pub fn apply_record_group_layout(&mut self, preset: RecordGroupPreset)
    {
        self.record_groups.apply_layout(preset);
    }

    /// Replaces the codec family and level across every store while
    /// retaining profile geometry and reversible pre-compression
    /// transforms.
    ///
    /// Codec dictionaries are cleared because they are
    /// codec-specific. A caller that wants dictionary compression
    /// should train/install a new dictionary after applying this
    /// override.
    pub fn override_codecs(&mut self, ct: CompressionType, level: i8)
    {
        fn replace_codec(
            config: &mut CompressionConfig,
            ct: CompressionType,
            level: i8,
        )
        {
            let transform = config.pre_compression_transform;
            *config = CompressionConfig::new()
                .with_compression_type(ct)
                .with_compression_level(level);
            config.pre_compression_transform = transform;
        }

        replace_codec(&mut self.data.ids, ct, level);
        replace_codec(&mut self.data.headers, ct, level);
        replace_codec(&mut self.data.sequence, ct, level);
        replace_codec(&mut self.data.masking, ct, level);
        replace_codec(&mut self.data.quality, ct, level);
        replace_codec(&mut self.data.signals, ct, level);
        replace_codec(&mut self.data.modifications, ct, level);

        replace_codec(&mut self.index.ids, ct, level);
        replace_codec(&mut self.index.headers, ct, level);
        replace_codec(&mut self.index.sequence, ct, level);
        replace_codec(&mut self.index.masking, ct, level);
        replace_codec(&mut self.index.quality, ct, level);
        replace_codec(&mut self.index.signals, ct, level);
        replace_codec(&mut self.index.modifications, ct, level);

        replace_codec(&mut self.seqlocs, ct, level);
        replace_codec(&mut self.id_index.compression, ct, level);
        replace_codec(&mut self.record_groups.ids, ct, level);
        replace_codec(&mut self.record_groups.headers, ct, level);
        replace_codec(&mut self.record_groups.sequences, ct, level);
        replace_codec(&mut self.record_groups.qualities, ct, level);
        replace_codec(&mut self.record_groups.metadata, ct, level);
    }

    /// Builds a profile that uses the same codec family across all
    /// stores.
    pub fn set_global(ct: CompressionType, level: i8) -> Self
    {
        let config = CompressionConfig::new()
            .with_compression_type(ct)
            .with_compression_level(level);
        Self {
            block_size: 512, // Not really read after this point...
            data: DataCompressionProfile::splat(config.clone()),
            index: IndexCompressionProfile::splat(config.clone()),
            seqlocs: config.clone(),
            seqloc_page_target_records: default_seqloc_page_target_records(),
            seqloc_restart_interval: default_seqloc_restart_interval(),
            ordinal_id_page_target_records:
                default_ordinal_id_page_target_records(),
            ordinal_id_restart_interval: default_ordinal_id_restart_interval(),
            id_index: IdIndexCompressionProfile::from_compression(
                config.clone(),
            ),
            record_groups: RecordGroupCompressionProfile::default()
                .with_all_codecs(config),
        }
    }

    /// Classifies this profile as one of the built-in kinds when
    /// possible.
    pub fn kind(&self) -> CompressionProfileKind
    {
        if self.matches_builtin_policy(Self::preset_default()) {
            return CompressionProfileKind::Default;
        }
        if self.matches_builtin_policy(Self::default_dna()) {
            return CompressionProfileKind::DefaultDna;
        }
        if self.matches_builtin_policy(Self::fast()) {
            return CompressionProfileKind::Fast;
        }
        if self.matches_builtin_policy(Self::fastest()) {
            return CompressionProfileKind::Fastest;
        }
        if self.matches_builtin_policy(Self::small()) {
            return CompressionProfileKind::Small;
        }
        if self.matches_builtin_policy(Self::smallest()) {
            return CompressionProfileKind::Smallest;
        }
        if self.matches_builtin_policy(Self::archive()) {
            return CompressionProfileKind::Archive;
        }
        if self.matches_builtin_policy(Self::archive_xz()) {
            return CompressionProfileKind::ArchiveXz;
        }
        if self.matches_builtin_policy(Self::archive_dna()) {
            return CompressionProfileKind::ArchiveDna;
        }
        if self.matches_builtin_policy(Self::archive_dna_rans()) {
            return CompressionProfileKind::ArchiveDnaRans;
        }
        CompressionProfileKind::Custom
    }

    fn matches_builtin_policy(&self, builtin: Self) -> bool
    {
        let mut normalized = self.clone();
        normalized
            .record_groups
            .copy_layout_from(&builtin.record_groups);
        normalized == builtin
    }
}

impl Default for CompressionProfile
{
    fn default() -> Self
    {
        Self::preset_default()
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
/// Sequence-lane layout used by record-group files.
pub enum RecordGroupRandomAccessLayout
{
    /// One compressed sequence payload per group.
    WholeGroup,
    /// Split sequence payloads by byte targets.
    ByteChunks,
    /// Split long records by the configured byte target while
    /// coalescing short records into the next power-of-two target.
    /// This preserves fine-grained access to long sequences while
    /// recovering compression across short records.
    AdaptiveByteChunks,
    /// Group short records into slabs, byte-splitting oversized
    /// slabs.
    RecordSlabs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Built-in record-group layout presets.
pub enum RecordGroupPreset
{
    Compact,
    Balanced,
    Random,
    Adaptive,
    FastRandom,
}

fn default_record_group_group_target_bytes() -> usize
{
    512 * 1024
}

fn default_record_group_sequence_chunk_bytes() -> usize
{
    128 * 1024
}

fn default_record_group_quality_chunk_bytes() -> usize
{
    0
}

fn default_record_group_protein_sequence_chunk_bytes() -> usize
{
    0
}

fn default_record_group_protein_dict_sequence_chunk_bytes() -> usize
{
    256 * 1024
}

fn default_record_group_record_slab_records() -> usize
{
    64
}

fn default_record_group_random_access_layout() -> RecordGroupRandomAccessLayout
{
    RecordGroupRandomAccessLayout::ByteChunks
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
/// Compression and layout policy for record-group files.
pub struct RecordGroupCompressionProfile
{
    pub ids: CompressionConfig,
    pub headers: CompressionConfig,
    pub sequences: CompressionConfig,
    pub qualities: CompressionConfig,
    pub metadata: CompressionConfig,
    #[serde(default = "default_record_group_group_target_bytes")]
    pub group_target_bytes: usize,
    #[serde(default = "default_record_group_sequence_chunk_bytes")]
    pub sequence_chunk_bytes: usize,
    #[serde(default = "default_record_group_quality_chunk_bytes")]
    pub quality_chunk_bytes: usize,
    #[serde(default = "default_record_group_protein_sequence_chunk_bytes")]
    pub protein_sequence_chunk_bytes: usize,
    #[serde(
        default = "default_record_group_protein_dict_sequence_chunk_bytes"
    )]
    pub protein_dict_sequence_chunk_bytes: usize,
    #[serde(default = "default_record_group_record_slab_records")]
    pub record_slab_records: usize,
    #[serde(default = "default_record_group_random_access_layout")]
    pub random_access_layout: RecordGroupRandomAccessLayout,
}

impl Default for RecordGroupCompressionProfile
{
    fn default() -> Self
    {
        Self::balanced()
    }
}

impl RecordGroupCompressionProfile
{
    pub fn compact() -> Self
    {
        Self {
            ids: CompressionConfig::new().with_compression_level(6),
            headers: CompressionConfig::new().with_compression_level(6),
            sequences: CompressionConfig::new().with_compression_level(9),
            qualities: CompressionConfig::new().with_compression_level(9),
            metadata: CompressionConfig::new().with_compression_level(1),
            group_target_bytes: default_record_group_group_target_bytes(),
            sequence_chunk_bytes: default_record_group_sequence_chunk_bytes(),
            quality_chunk_bytes: default_record_group_quality_chunk_bytes(),
            protein_sequence_chunk_bytes:
                default_record_group_protein_sequence_chunk_bytes(),
            protein_dict_sequence_chunk_bytes:
                default_record_group_protein_dict_sequence_chunk_bytes(),
            record_slab_records: default_record_group_record_slab_records(),
            random_access_layout: default_record_group_random_access_layout(),
        }
    }

    pub fn balanced() -> Self
    {
        let zstd3 = CompressionConfig::new().with_compression_level(3);
        Self {
            ids: zstd3.clone(),
            headers: zstd3.clone(),
            sequences: zstd3.clone(),
            qualities: zstd3,
            metadata: CompressionConfig::new().with_compression_level(1),
            group_target_bytes: default_record_group_group_target_bytes(),
            sequence_chunk_bytes: 64 * 1024,
            quality_chunk_bytes: 64 * 1024,
            protein_sequence_chunk_bytes: 64 * 1024,
            protein_dict_sequence_chunk_bytes: 64 * 1024,
            record_slab_records: default_record_group_record_slab_records(),
            random_access_layout: RecordGroupRandomAccessLayout::ByteChunks,
        }
    }

    pub fn random() -> Self
    {
        let zstd6 = CompressionConfig::new().with_compression_level(6);
        Self {
            ids: zstd6.clone(),
            headers: zstd6.clone(),
            sequences: zstd6.clone(),
            qualities: zstd6,
            metadata: CompressionConfig::new().with_compression_level(1),
            group_target_bytes: default_record_group_group_target_bytes(),
            sequence_chunk_bytes: 32 * 1024,
            quality_chunk_bytes: 32 * 1024,
            protein_sequence_chunk_bytes: 32 * 1024,
            protein_dict_sequence_chunk_bytes: 32 * 1024,
            record_slab_records: default_record_group_record_slab_records(),
            random_access_layout: RecordGroupRandomAccessLayout::ByteChunks,
        }
    }

    pub fn adaptive() -> Self
    {
        let mut profile = Self::random();
        profile.sequence_chunk_bytes = 48 * 1024;
        profile.quality_chunk_bytes = 48 * 1024;
        profile.protein_sequence_chunk_bytes = 48 * 1024;
        profile.protein_dict_sequence_chunk_bytes = 48 * 1024;
        profile.random_access_layout =
            RecordGroupRandomAccessLayout::AdaptiveByteChunks;
        profile
    }

    pub fn fast_random() -> Self
    {
        let zstd6 = CompressionConfig::new().with_compression_level(6);
        let lz4 = CompressionConfig::new()
            .with_compression_type(CompressionType::LZ4)
            .with_compression_level(0);
        Self {
            ids: zstd6.clone(),
            headers: zstd6.clone(),
            sequences: lz4,
            qualities: zstd6,
            metadata: CompressionConfig::new().with_compression_level(1),
            group_target_bytes: default_record_group_group_target_bytes(),
            sequence_chunk_bytes: 32 * 1024,
            quality_chunk_bytes: default_record_group_sequence_chunk_bytes(),
            protein_sequence_chunk_bytes: 0,
            protein_dict_sequence_chunk_bytes:
                default_record_group_protein_dict_sequence_chunk_bytes(),
            record_slab_records: 64,
            random_access_layout: RecordGroupRandomAccessLayout::RecordSlabs,
        }
    }

    pub fn from_preset(preset: RecordGroupPreset) -> Self
    {
        match preset {
            RecordGroupPreset::Compact => Self::compact(),
            RecordGroupPreset::Balanced => Self::balanced(),
            RecordGroupPreset::Random => Self::random(),
            RecordGroupPreset::Adaptive => Self::adaptive(),
            RecordGroupPreset::FastRandom => Self::fast_random(),
        }
    }

    /// Applies only geometry from a built-in layout preset.
    pub fn apply_layout(&mut self, preset: RecordGroupPreset)
    {
        self.copy_layout_from(&Self::from_preset(preset));
    }

    fn copy_layout_from(&mut self, source: &Self)
    {
        self.group_target_bytes = source.group_target_bytes;
        self.sequence_chunk_bytes = source.sequence_chunk_bytes;
        self.quality_chunk_bytes = source.quality_chunk_bytes;
        self.protein_sequence_chunk_bytes = source.protein_sequence_chunk_bytes;
        self.protein_dict_sequence_chunk_bytes =
            source.protein_dict_sequence_chunk_bytes;
        self.record_slab_records = source.record_slab_records;
        self.random_access_layout = source.random_access_layout.clone();
    }

    pub fn with_all_codecs(mut self, config: CompressionConfig) -> Self
    {
        self.ids = config.clone();
        self.headers = config.clone();
        self.sequences = config.clone();
        self.qualities = config.clone();
        self.metadata = config;
        self
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
/// Complete compression policy for a single `.sfasta` file.
pub struct CompressionProfile
{
    /// Logical sequence block size in KiB.
    pub block_size: u32,
    /// Compression policy for payload-bearing data stores.
    pub data: DataCompressionProfile,
    /// Compression policy for index-like auxiliary stores.
    pub index: IndexCompressionProfile,
    /// Compression policy for paged `SeqLoc` records.
    pub seqlocs: CompressionConfig,
    /// Target record count per `SeqLoc` page.
    #[serde(default = "default_seqloc_page_target_records")]
    pub seqloc_page_target_records: usize,
    /// Restart spacing inside each `SeqLoc` page.
    #[serde(default = "default_seqloc_restart_interval")]
    pub seqloc_restart_interval: usize,
    /// Target record count per ordinal-ID page.
    #[serde(default = "default_ordinal_id_page_target_records")]
    pub ordinal_id_page_target_records: usize,
    /// Restart spacing inside each ordinal-ID page.
    #[serde(default = "default_ordinal_id_restart_interval")]
    pub ordinal_id_restart_interval: usize,
    /// Compression policy for the string ID B+ tree.
    pub id_index: IdIndexCompressionProfile,
    /// Compression and layout policy for record-group files.
    #[serde(default)]
    pub record_groups: RecordGroupCompressionProfile,
}

impl CompressionProfile
{
    #[inline]
    fn write_u64_le<W: Write>(out: &mut W, value: u64) -> io::Result<()>
    {
        out.write_all(&value.to_le_bytes())
    }

    #[inline]
    fn read_u64_le<R: Read>(input: &mut R) -> io::Result<u64>
    {
        let mut value = [0u8; 8];
        input.read_exact(&mut value)?;
        Ok(u64::from_le_bytes(value))
    }

    fn write_compression_profile<W: Write>(&self, out: &mut W)
    -> io::Result<()>
    {
        Self::write_u64_le(out, u64::from(self.block_size))?;
        Self::write_data_profile(out, &self.data)?;
        Self::write_index_profile(out, &self.index)?;
        write_compression_config(out, &self.seqlocs)?;
        write_compression_config(out, &self.id_index.compression)?;
        Self::write_u64_le(out, self.id_index.order as u64)?;
        Self::write_u64_le(out, self.id_index.branch_factor as u64)?;
        Self::write_u64_le(out, self.id_index.front_coded_restart as u64)?;
        Self::write_record_group_profile(out, &self.record_groups)?;
        Ok(())
    }

    fn write_data_profile<W: Write>(
        out: &mut W,
        profile: &DataCompressionProfile,
    ) -> io::Result<()>
    {
        write_compression_config(out, &profile.ids)?;
        write_compression_config(out, &profile.headers)?;
        write_compression_config(out, &profile.sequence)?;
        write_compression_config(out, &profile.masking)?;
        write_compression_config(out, &profile.quality)?;
        write_compression_config(out, &profile.signals)?;
        write_compression_config(out, &profile.modifications)
    }

    fn write_index_profile<W: Write>(
        out: &mut W,
        profile: &IndexCompressionProfile,
    ) -> io::Result<()>
    {
        write_compression_config(out, &profile.ids)?;
        write_compression_config(out, &profile.headers)?;
        write_compression_config(out, &profile.sequence)?;
        write_compression_config(out, &profile.masking)?;
        write_compression_config(out, &profile.quality)?;
        write_compression_config(out, &profile.signals)?;
        write_compression_config(out, &profile.modifications)
    }

    fn read_u32_as_usize(value: u64) -> io::Result<usize>
    {
        usize::try_from(value).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "compression profile field exceeds usize",
            )
        })
    }

    fn read_data_profile<R: Read>(
        input: &mut R,
    ) -> io::Result<DataCompressionProfile>
    {
        Ok(DataCompressionProfile {
            ids: read_compression_config(input)?,
            headers: read_compression_config(input)?,
            sequence: read_compression_config(input)?,
            masking: read_compression_config(input)?,
            quality: read_compression_config(input)?,
            signals: read_compression_config(input)?,
            modifications: read_compression_config(input)?,
        })
    }

    fn read_index_profile<R: Read>(
        input: &mut R,
    ) -> io::Result<IndexCompressionProfile>
    {
        Ok(IndexCompressionProfile {
            ids: read_compression_config(input)?,
            headers: read_compression_config(input)?,
            sequence: read_compression_config(input)?,
            masking: read_compression_config(input)?,
            quality: read_compression_config(input)?,
            signals: read_compression_config(input)?,
            modifications: read_compression_config(input)?,
        })
    }

    fn write_record_group_profile<W: Write>(
        out: &mut W,
        profile: &RecordGroupCompressionProfile,
    ) -> io::Result<()>
    {
        write_compression_config(out, &profile.ids)?;
        write_compression_config(out, &profile.headers)?;
        write_compression_config(out, &profile.sequences)?;
        write_compression_config(out, &profile.qualities)?;
        write_compression_config(out, &profile.metadata)?;
        Self::write_u64_le(out, profile.group_target_bytes as u64)?;
        Self::write_u64_le(out, profile.sequence_chunk_bytes as u64)?;
        Self::write_u64_le(out, profile.quality_chunk_bytes as u64)?;
        Self::write_u64_le(out, profile.protein_sequence_chunk_bytes as u64)?;
        Self::write_u64_le(
            out,
            profile.protein_dict_sequence_chunk_bytes as u64,
        )?;
        Self::write_u64_le(out, profile.record_slab_records as u64)?;
        out.write_all(&[match profile.random_access_layout {
            RecordGroupRandomAccessLayout::WholeGroup => 0,
            RecordGroupRandomAccessLayout::ByteChunks => 1,
            RecordGroupRandomAccessLayout::RecordSlabs => 2,
            RecordGroupRandomAccessLayout::AdaptiveByteChunks => 3,
        }])
    }

    fn read_record_group_profile<R: Read>(
        input: &mut R,
    ) -> io::Result<RecordGroupCompressionProfile>
    {
        let ids = read_compression_config(input)?;
        let headers = read_compression_config(input)?;
        let sequences = read_compression_config(input)?;
        let qualities = read_compression_config(input)?;
        let metadata = read_compression_config(input)?;
        let group_target_bytes =
            Self::read_u32_as_usize(Self::read_u64_le(input)?)?;
        let sequence_chunk_bytes =
            Self::read_u32_as_usize(Self::read_u64_le(input)?)?;
        let quality_chunk_bytes =
            Self::read_u32_as_usize(Self::read_u64_le(input)?)?;
        let protein_sequence_chunk_bytes =
            Self::read_u32_as_usize(Self::read_u64_le(input)?)?;
        let protein_dict_sequence_chunk_bytes =
            Self::read_u32_as_usize(Self::read_u64_le(input)?)?;
        let record_slab_records =
            Self::read_u32_as_usize(Self::read_u64_le(input)?)?;
        let mut layout = [0u8; 1];
        input.read_exact(&mut layout)?;
        let random_access_layout = match layout[0] {
            0 => RecordGroupRandomAccessLayout::WholeGroup,
            1 => RecordGroupRandomAccessLayout::ByteChunks,
            2 => RecordGroupRandomAccessLayout::RecordSlabs,
            3 => RecordGroupRandomAccessLayout::AdaptiveByteChunks,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unknown record-group random-access layout",
                ));
            }
        };
        Ok(RecordGroupCompressionProfile {
            ids,
            headers,
            sequences,
            qualities,
            metadata,
            group_target_bytes,
            sequence_chunk_bytes,
            quality_chunk_bytes,
            protein_sequence_chunk_bytes,
            protein_dict_sequence_chunk_bytes,
            record_slab_records,
            random_access_layout,
        })
    }

    pub(crate) fn write_to_writer<W: Write>(
        &self,
        out: &mut W,
    ) -> io::Result<()>
    {
        Self::write_u64_le(out, 2)?; // table version
        self.write_compression_profile(out)
    }

    pub(crate) fn read_from_reader<R: Read>(input: &mut R) -> io::Result<Self>
    {
        let version = Self::read_u64_le(input)?;
        let block_size =
            u32::try_from(Self::read_u64_le(input)?).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "block_size exceeds u32",
                )
            })?;
        let data = Self::read_data_profile(input)?;
        let index = Self::read_index_profile(input)?;
        let seqlocs = read_compression_config(input)?;
        let id_index_compression = read_compression_config(input)?;
        let order = Self::read_u64_le(input)?;
        let branch_factor = Self::read_u64_le(input)?;
        let front_coded_restart = Self::read_u64_le(input)?;
        let record_groups = if version >= 2 {
            Self::read_record_group_profile(input)?
        } else {
            RecordGroupCompressionProfile::default()
        };

        Ok(Self {
            block_size,
            data,
            index,
            seqlocs,
            seqloc_page_target_records: default_seqloc_page_target_records(),
            seqloc_restart_interval: default_seqloc_restart_interval(),
            ordinal_id_page_target_records:
                default_ordinal_id_page_target_records(),
            ordinal_id_restart_interval: default_ordinal_id_restart_interval(),
            id_index: IdIndexCompressionProfile {
                compression: id_index_compression,
                order: Self::read_u32_as_usize(order)?,
                branch_factor: Self::read_u32_as_usize(branch_factor)?,
                front_coded_restart: Self::read_u32_as_usize(
                    front_coded_restart,
                )?,
            },
            record_groups,
        })
    }
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq, Debug)]
/// Per-store codecs for data payloads.
pub struct DataCompressionProfile
{
    /// Record ID payload store.
    pub ids: CompressionConfig,
    /// Header/comment payload store.
    pub headers: CompressionConfig,
    /// Sequence base payload store.
    pub sequence: CompressionConfig,
    /// Masking payload store.
    pub masking: CompressionConfig,
    /// FASTQ quality payload store.
    pub quality: CompressionConfig,
    /// Optional signal payload store.
    pub signals: CompressionConfig,
    /// Optional modification payload store.
    pub modifications: CompressionConfig,
}

impl DataCompressionProfile
{
    fn splat(cc: CompressionConfig) -> Self
    {
        Self {
            ids: cc.clone(),
            headers: cc.clone(),
            sequence: cc.clone(),
            masking: cc.clone(),
            quality: cc.clone(),
            signals: cc.clone(),
            modifications: cc.clone(),
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq, Debug)]
/// Per-store codecs for secondary indexes and side structures.
pub struct IndexCompressionProfile
{
    /// Index structures associated with IDs.
    pub ids: CompressionConfig,
    /// Index structures associated with headers.
    pub headers: CompressionConfig,
    /// Index structures associated with sequences.
    pub sequence: CompressionConfig,
    /// Index structures associated with masking.
    pub masking: CompressionConfig,
    /// Index structures associated with qualities.
    pub quality: CompressionConfig,
    /// Index structures associated with signals.
    pub signals: CompressionConfig,
    /// Index structures associated with modifications.
    pub modifications: CompressionConfig,
}

impl IndexCompressionProfile
{
    fn splat(cc: CompressionConfig) -> Self
    {
        Self {
            ids: cc.clone(),
            headers: cc.clone(),
            sequence: cc.clone(),
            masking: cc.clone(),
            quality: cc.clone(),
            signals: cc.clone(),
            modifications: cc.clone(),
        }
    }
}

#[cfg(test)]
mod tests
{
    use super::*;
    use crate::libcompression::{CompressionTransform, CompressionType};

    #[test]
    fn test_parsing_compression_profile()
    {
        for name in [
            "default",
            "default_dna",
            "fast",
            "fastest",
            "small",
            "smallest",
            "archive",
            "archive_xz",
            "archive_dna",
        ] {
            let yaml = CompressionProfile::profile_yaml(name);
            assert!(
                yaml.lines().any(|line| line == "record_groups:"),
                "built-in profile {name} must declare record_groups explicitly"
            );
            yaml_serde::from_str::<CompressionProfile>(yaml).unwrap_or_else(
                |error| panic!("invalid {name} profile: {error}"),
            );
        }
    }

    #[test]
    fn test_splat()
    {
        let cc = CompressionConfig::new()
            .with_compression_type(CompressionType::BZIP2)
            .with_compression_level(9);
        let dcp = DataCompressionProfile::splat(cc.clone());
        assert_eq!(dcp.ids, cc);
        assert_eq!(dcp.headers, cc);
        assert_eq!(dcp.sequence, cc);
        assert_eq!(dcp.masking, cc);
        assert_eq!(dcp.quality, cc);
        assert_eq!(dcp.signals, cc);
        assert_eq!(dcp.modifications, cc);
    }

    #[test]
    fn test_profiles()
    {
        let default_profile = <CompressionProfile as Default>::default();
        // Should not equal default
        assert_ne!(default_profile, CompressionProfile::fast());
        assert_ne!(default_profile, CompressionProfile::fastest());
        assert_ne!(default_profile, CompressionProfile::small());
        assert_ne!(default_profile, CompressionProfile::smallest());
        assert_ne!(default_profile, CompressionProfile::default_dna());
        assert_ne!(default_profile, CompressionProfile::archive());
        assert_ne!(default_profile, CompressionProfile::archive_xz());
        assert_ne!(default_profile, CompressionProfile::archive_dna());
        assert!(CompressionProfileKind::Default.is_supported());
        assert!(CompressionProfileKind::DefaultDna.is_supported());
        assert!(CompressionProfileKind::ArchiveDna.is_supported());
        assert!(CompressionProfileKind::Custom.is_supported());
        assert_eq!(
            CompressionProfileKind::try_from_u8(255),
            Some(CompressionProfileKind::Custom)
        );
        assert_eq!(
            CompressionProfileKind::try_from_u8(9),
            Some(CompressionProfileKind::ArchiveDnaRans)
        );
        assert_eq!(CompressionProfileKind::try_from_u8(10), None);
        assert_eq!(CompressionProfileKind::try_from_u8(254), None);
        // Keep the pre-checked-parser, lossy helper source-compatible.
        assert_eq!(
            CompressionProfileKind::from_u8(10),
            CompressionProfileKind::Custom
        );
        assert_eq!(
            CompressionProfileKind::Default
                .compatibility_matrix()
                .description,
            "Built-in profile"
        );
        assert_eq!(
            CompressionProfileKind::Custom
                .compatibility_matrix()
                .description,
            "Self-described custom profile"
        );
    }

    #[test]
    fn record_group_presets_are_distinct()
    {
        let compact = RecordGroupCompressionProfile::compact();
        let balanced = RecordGroupCompressionProfile::balanced();
        let random = RecordGroupCompressionProfile::random();
        let adaptive = RecordGroupCompressionProfile::adaptive();
        let fast_random = RecordGroupCompressionProfile::fast_random();

        assert_eq!(
            CompressionProfile::preset_default().record_groups,
            balanced
        );
        assert_eq!(RecordGroupCompressionProfile::default(), balanced);
        assert_ne!(compact, balanced);
        assert_ne!(balanced, random);
        assert_ne!(random, adaptive);
        assert_eq!(balanced.sequence_chunk_bytes, 64 * 1024);
        assert_eq!(balanced.quality_chunk_bytes, 64 * 1024);
        assert_eq!(balanced.protein_sequence_chunk_bytes, 64 * 1024);
        assert_eq!(random.sequence_chunk_bytes, 32 * 1024);
        assert_eq!(random.quality_chunk_bytes, 32 * 1024);
        assert_eq!(adaptive.sequence_chunk_bytes, 48 * 1024);
        assert_eq!(adaptive.quality_chunk_bytes, 48 * 1024);
        assert_eq!(
            adaptive.random_access_layout,
            RecordGroupRandomAccessLayout::AdaptiveByteChunks
        );
        assert_eq!(fast_random.sequence_chunk_bytes, 32 * 1024);
        assert_eq!(fast_random.quality_chunk_bytes, 128 * 1024);
        assert_eq!(
            fast_random.random_access_layout,
            RecordGroupRandomAccessLayout::RecordSlabs
        );
        assert_eq!(
            fast_random.sequences.compression_type,
            CompressionType::LZ4
        );

        let archive = CompressionProfile::archive().record_groups;
        assert_eq!(archive.sequences.compression_type, CompressionType::ZSTD);
        assert_eq!(archive.sequences.compression_level, 22);
        assert_eq!(archive.group_target_bytes, 4 * 1024 * 1024);
        assert_eq!(
            archive.random_access_layout,
            RecordGroupRandomAccessLayout::WholeGroup
        );
        let archive_xz = CompressionProfile::archive_xz().record_groups;
        assert_eq!(archive_xz.sequences.compression_type, CompressionType::XZ);
        assert_eq!(archive_xz.sequences.compression_level, 9);
        let archive_dna = CompressionProfile::archive_dna().record_groups;
        assert_eq!(
            archive_dna.sequences.pre_compression_transform,
            CompressionTransform::Pack2BitMasked,
        );
    }

    #[test]
    fn adaptive_record_group_layout_roundtrips_in_profile_table()
    {
        let mut profile = CompressionProfile::preset_default();
        profile.apply_record_group_layout(RecordGroupPreset::Adaptive);
        let mut encoded = Vec::new();
        profile.write_to_writer(&mut encoded).unwrap();
        let decoded = CompressionProfile::read_from_reader(&mut &encoded[..])
            .expect("read adaptive profile");
        assert_eq!(decoded, profile);
        assert_eq!(
            decoded.record_groups.random_access_layout,
            RecordGroupRandomAccessLayout::AdaptiveByteChunks
        );
    }

    #[test]
    fn built_in_v4_profiles_have_truthful_record_group_policies()
    {
        let default = CompressionProfile::preset_default().record_groups;
        let default_dna = CompressionProfile::default_dna().record_groups;
        assert_eq!(default, RecordGroupCompressionProfile::balanced());
        assert_eq!(
            default_dna.sequences.pre_compression_transform,
            CompressionTransform::Pack2BitMasked
        );
        let mut default_dna_without_transform = default_dna.clone();
        default_dna_without_transform
            .sequences
            .pre_compression_transform = CompressionTransform::None;
        assert_eq!(default_dna_without_transform, default);

        let fast = CompressionProfile::fast().record_groups;
        assert_eq!(fast.sequences.compression_type, CompressionType::ZSTD);
        assert_eq!(fast.sequences.compression_level, 1);
        assert_eq!(fast.sequence_chunk_bytes, 128 * 1024);
        assert_eq!(fast.quality_chunk_bytes, 128 * 1024);

        let fastest = CompressionProfile::fastest().record_groups;
        assert_eq!(fastest.sequences.compression_type, CompressionType::ZSTD);
        assert_eq!(fastest.sequences.compression_level, -3);
        assert_eq!(fastest.sequence_chunk_bytes, 256 * 1024);
        assert_eq!(fastest.quality_chunk_bytes, 256 * 1024);
        assert_eq!(fastest.protein_sequence_chunk_bytes, 0);

        let small = CompressionProfile::small().record_groups;
        assert_eq!(small.sequences.compression_type, CompressionType::ZSTD);
        assert_eq!(small.sequences.compression_level, 9);
        assert_eq!(small.group_target_bytes, 1024 * 1024);
        assert_eq!(small.quality_chunk_bytes, 128 * 1024);
        assert_eq!(small.protein_sequence_chunk_bytes, 256 * 1024);

        let smallest = CompressionProfile::smallest().record_groups;
        assert_eq!(smallest.sequences.compression_type, CompressionType::XZ);
        assert_eq!(smallest.sequences.compression_level, 9);
        assert_eq!(smallest.group_target_bytes, 2 * 1024 * 1024);
        assert_eq!(smallest.quality_chunk_bytes, 512 * 1024);
        assert_eq!(smallest.protein_sequence_chunk_bytes, 0);

        let archive = CompressionProfile::archive().record_groups;
        let archive_xz = CompressionProfile::archive_xz().record_groups;
        let archive_dna = CompressionProfile::archive_dna().record_groups;
        let profiles = [
            default,
            default_dna,
            fast,
            fastest,
            small,
            smallest,
            archive,
            archive_xz,
            archive_dna,
        ];
        for left in 0..profiles.len() {
            for right in (left + 1)..profiles.len() {
                assert_ne!(profiles[left], profiles[right]);
            }
        }
    }

    #[test]
    fn record_group_layout_override_preserves_lane_policies()
    {
        let mut profile = CompressionProfile::archive_dna();
        profile.record_groups.sequences.compression_dict =
            Some(vec![1, 2, 3, 4]);
        let ids = profile.record_groups.ids.clone();
        let headers = profile.record_groups.headers.clone();
        let sequences = profile.record_groups.sequences.clone();
        let qualities = profile.record_groups.qualities.clone();
        let metadata = profile.record_groups.metadata.clone();

        profile.apply_record_group_layout(RecordGroupPreset::Random);

        assert_eq!(profile.record_groups.ids, ids);
        assert_eq!(profile.record_groups.headers, headers);
        assert_eq!(profile.record_groups.sequences, sequences);
        assert_eq!(profile.record_groups.qualities, qualities);
        assert_eq!(profile.record_groups.metadata, metadata);
        assert_eq!(profile.record_groups.sequence_chunk_bytes, 32 * 1024);
        assert_eq!(profile.record_groups.quality_chunk_bytes, 32 * 1024);
        assert_eq!(
            profile.record_groups.random_access_layout,
            RecordGroupRandomAccessLayout::ByteChunks
        );
    }

    #[test]
    fn layout_overrides_retain_the_base_profile_kind()
    {
        let mut profile = CompressionProfile::archive_dna();
        profile.apply_record_group_layout(RecordGroupPreset::FastRandom);
        assert_eq!(profile.kind(), CompressionProfileKind::ArchiveDna);
        assert_eq!(
            profile.record_groups.sequences.pre_compression_transform,
            CompressionTransform::Pack2BitMasked
        );
    }

    #[test]
    fn global_codec_override_preserves_geometry_and_transforms()
    {
        let mut profile = CompressionProfile::archive_dna();
        let geometry = (
            profile.record_groups.group_target_bytes,
            profile.record_groups.sequence_chunk_bytes,
            profile.record_groups.quality_chunk_bytes,
            profile.record_groups.protein_sequence_chunk_bytes,
            profile.record_groups.protein_dict_sequence_chunk_bytes,
            profile.record_groups.record_slab_records,
            profile.record_groups.random_access_layout.clone(),
            profile.id_index.order,
            profile.id_index.branch_factor,
            profile.id_index.front_coded_restart,
        );
        profile.record_groups.sequences.compression_dict =
            Some(vec![1, 2, 3, 4]);

        profile.override_codecs(CompressionType::XZ, 6);

        assert_eq!(
            profile.record_groups.ids.compression_type,
            CompressionType::XZ
        );
        assert_eq!(profile.record_groups.sequences.compression_level, 6);
        assert_eq!(profile.data.sequence.compression_type, CompressionType::XZ);
        assert_eq!(
            profile.id_index.compression.compression_type,
            CompressionType::XZ
        );
        assert_eq!(
            profile.record_groups.sequences.pre_compression_transform,
            CompressionTransform::Pack2BitMasked
        );
        assert!(profile.record_groups.sequences.compression_dict.is_none());
        assert_eq!(
            geometry,
            (
                profile.record_groups.group_target_bytes,
                profile.record_groups.sequence_chunk_bytes,
                profile.record_groups.quality_chunk_bytes,
                profile.record_groups.protein_sequence_chunk_bytes,
                profile.record_groups.protein_dict_sequence_chunk_bytes,
                profile.record_groups.record_slab_records,
                profile.record_groups.random_access_layout.clone(),
                profile.id_index.order,
                profile.id_index.branch_factor,
                profile.id_index.front_coded_restart,
            )
        );
    }
}
