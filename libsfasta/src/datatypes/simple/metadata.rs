use serde::{Deserialize, Serialize};

#[derive(
    Debug,
    Clone,
    bincode::Encode,
    bincode::Decode,
    Default,
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
)]
/// Optional descriptive metadata stored once per `.sfasta` file.
pub struct Metadata
{
    /// Tool or user that produced the file.
    pub created_by: Option<String>,
    /// DOI for the source dataset or publication.
    pub citation_doi: Option<String>,
    /// Citation landing page or canonical URL.
    pub citation_url: Option<String>,
    /// Free-form author list.
    pub citation_authors: Option<String>,
    /// Creation timestamp as seconds since the Unix epoch.
    pub date_created: u64,
    /// Human-readable title.
    pub title: Option<String>,
    /// Longer description of the dataset.
    pub description: Option<String>,
    /// Additional notes not covered by other fields.
    pub notes: Option<String>,
    /// Download URL for the original source data.
    pub download_url: Option<String>,
    /// Project or dataset homepage.
    pub homepage_url: Option<String>,
    /// Optional source dataset version.
    pub version: Option<usize>,
}

#[cfg(test)]
mod tests
{
    use super::*;

    #[test]
    pub fn bincode_size_struct()
    {
        let bincode_config =
            bincode::config::standard().with_fixed_int_encoding();

        let mut metadata = Metadata::default();

        let encoded_0: Vec<u8> =
            bincode::encode_to_vec(&metadata, bincode_config).unwrap();
        metadata.created_by = Some("CrateTest".to_string());

        let encoded_1: Vec<u8> =
            bincode::encode_to_vec(&metadata, bincode_config).unwrap();
        assert!(encoded_0.len() != encoded_1.len());
    }
}
