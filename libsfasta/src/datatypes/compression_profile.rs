use serde::{Deserialize, Serialize};

use crate::libcompression::{CompressionConfig, CompressionType};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CompressionProfileKind
{
    Default = 0,
    Fast = 1,
    Fastest = 2,
    Small = 3,
    Smallest = 4,
    Archive = 5,
    ArchiveXz = 6,
    Custom = 255,
}

impl CompressionProfileKind
{
    pub const fn to_u8(self) -> u8
    {
        self as u8
    }

    pub const fn from_u8(value: u8) -> Self
    {
        match value {
            0 => Self::Default,
            1 => Self::Fast,
            2 => Self::Fastest,
            3 => Self::Small,
            4 => Self::Smallest,
            5 => Self::Archive,
            6 => Self::ArchiveXz,
            _ => Self::Custom,
        }
    }

    pub const fn compatibility_matrix(self) -> CompressionProfileCompatibility
    {
        match self {
            Self::Default
            | Self::Fast
            | Self::Fastest
            | Self::Small
            | Self::Smallest
            | Self::Archive
            | Self::ArchiveXz => CompressionProfileCompatibility {
                decode_supported: true,
                id_index_lookup_supported: true,
                async_lookup_supported: true,
                custom_profile: false,
                description: "Built-in profile",
            },
            Self::Custom => CompressionProfileCompatibility {
                decode_supported: false,
                id_index_lookup_supported: false,
                async_lookup_supported: false,
                custom_profile: true,
                description: "Custom/unknown profile",
            },
        }
    }

    pub const fn is_supported(self) -> bool
    {
        self.compatibility_matrix().decode_supported
    }

    pub const fn short_name(self) -> &'static str
    {
        match self {
            Self::Default => "default",
            Self::Fast => "fast",
            Self::Fastest => "fastest",
            Self::Small => "small",
            Self::Smallest => "smallest",
            Self::Archive => "archive",
            Self::ArchiveXz => "archive-xz",
            Self::Custom => "custom",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompressionProfileCompatibility
{
    pub decode_supported: bool,
    pub id_index_lookup_supported: bool,
    pub async_lookup_supported: bool,
    pub custom_profile: bool,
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
    2
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct IdIndexCompressionProfile
{
    #[serde(flatten)]
    pub compression: CompressionConfig,
    #[serde(default = "default_id_index_order")]
    pub order: usize,
    #[serde(default = "default_id_index_branch_factor")]
    pub branch_factor: usize,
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
    pub const fn from_compression(compression: CompressionConfig) -> Self
    {
        Self {
            compression,
            order: 256,
            branch_factor: 256,
            front_coded_restart: 2,
        }
    }
}

impl CompressionProfile
{
    pub fn preset_default() -> Self
    {
        serde_yml::from_str(include_str!(
            "../../../compression_profiles/default.yaml"
        ))
        .unwrap()
    }

    pub fn fast() -> Self
    {
        serde_yml::from_str(include_str!(
            "../../../compression_profiles/fast.yaml"
        ))
        .unwrap()
    }

    pub fn fastest() -> Self
    {
        serde_yml::from_str(include_str!(
            "../../../compression_profiles/fastest.yaml"
        ))
        .unwrap()
    }

    pub fn small() -> Self
    {
        serde_yml::from_str(include_str!(
            "../../../compression_profiles/small.yaml"
        ))
        .unwrap()
    }

    pub fn smallest() -> Self
    {
        serde_yml::from_str(include_str!(
            "../../../compression_profiles/smallest.yaml"
        ))
        .unwrap()
    }

    pub fn archive() -> Self
    {
        serde_yml::from_str(include_str!(
            "../../../compression_profiles/archive.yaml"
        ))
        .unwrap()
    }

    pub fn archive_xz() -> Self
    {
        serde_yml::from_str(include_str!(
            "../../../compression_profiles/archive_xz.yaml"
        ))
        .unwrap()
    }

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
            id_index: IdIndexCompressionProfile::from_compression(config),
        }
    }

    pub fn kind(&self) -> CompressionProfileKind
    {
        if *self == Self::preset_default() {
            return CompressionProfileKind::Default;
        }
        if *self == Self::fast() {
            return CompressionProfileKind::Fast;
        }
        if *self == Self::fastest() {
            return CompressionProfileKind::Fastest;
        }
        if *self == Self::small() {
            return CompressionProfileKind::Small;
        }
        if *self == Self::smallest() {
            return CompressionProfileKind::Smallest;
        }
        if *self == Self::archive() {
            return CompressionProfileKind::Archive;
        }
        if *self == Self::archive_xz() {
            return CompressionProfileKind::ArchiveXz;
        }
        CompressionProfileKind::Custom
    }
}

impl Default for CompressionProfile
{
    fn default() -> Self
    {
        Self::preset_default()
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct CompressionProfile
{
    pub block_size: u32,
    pub data: DataCompressionProfile,
    pub index: IndexCompressionProfile,
    pub seqlocs: CompressionConfig,
    pub id_index: IdIndexCompressionProfile,
}

#[derive(Default, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct DataCompressionProfile
{
    pub ids: CompressionConfig,
    pub headers: CompressionConfig,
    pub sequence: CompressionConfig,
    pub masking: CompressionConfig,
    pub quality: CompressionConfig,
    pub signals: CompressionConfig,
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

#[derive(Default, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct IndexCompressionProfile
{
    pub ids: CompressionConfig,
    pub headers: CompressionConfig,
    pub sequence: CompressionConfig,
    pub masking: CompressionConfig,
    pub quality: CompressionConfig,
    pub signals: CompressionConfig,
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
    use crate::libcompression::CompressionType;

    #[test]
    fn test_parsing_compression_profile()
    {
        // Load up compression_profiles/default.yaml
        let _default_profile = serde_yml::from_str::<CompressionProfile>(
            include_str!("../../../compression_profiles/default.yaml"),
        )
        .unwrap();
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
        assert_ne!(default_profile, CompressionProfile::archive());
        assert_ne!(default_profile, CompressionProfile::archive_xz());
        assert!(CompressionProfileKind::Default.is_supported());
        assert!(!CompressionProfileKind::Custom.is_supported());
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
            "Custom/unknown profile"
        );
    }
}
