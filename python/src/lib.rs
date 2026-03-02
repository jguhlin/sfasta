use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use libsfasta::prelude::{Sequence, Sfasta, SfastaParser};
use pyo3::prelude::*;

#[derive(Clone)]
struct PySfastaInner
{
    sfasta: Arc<Mutex<Sfasta<'static>>>,
    path: PathBuf,
}

#[pyclass(name = "Sfasta")]
pub struct PySfasta
{
    inner: PySfastaInner,
}

fn map_err(err: impl ToString) -> PyErr
{
    pyo3::exceptions::PyRuntimeError::new_err(err.to_string())
}

fn sequence_to_bytes(seq: Option<Sequence>) -> Option<Vec<u8>>
{
    seq.and_then(|s| s.sequence)
}

fn optional_bytes_to_vec(value: Option<Vec<u8>>) -> Option<Vec<u8>>
{
    value
}

#[pymethods]
impl PySfasta
{
    #[new]
    pub fn new(path: String) -> PyResult<Self>
    {
        let sfasta = SfastaParser::open(&path).map_err(map_err)?;
        Ok(Self {
            inner: PySfastaInner {
                sfasta: Arc::new(Mutex::new(sfasta)),
                path: PathBuf::from(path),
            },
        })
    }

    /// Number of sequence entries in the file.
    pub fn __len__(&self) -> PyResult<usize>
    {
        let mut sfasta = self.inner.sfasta.lock().unwrap();
        Ok(sfasta.len())
    }

    /// Return just the sequence bytes for an ID.
    pub fn get_sequence(&self, id: &str) -> PyResult<Option<Vec<u8>>>
    {
        let mut sfasta = self.inner.sfasta.lock().unwrap();
        Ok(optional_bytes_to_vec(sequence_to_bytes(
            sfasta.get_sequence_by_id(id).map_err(map_err)?,
        )))
    }

    /// Return sequence + metadata by ID:
    /// (id, header, sequence, scores)
    pub fn get_sequence_record(
        &self,
        id: &str,
    ) -> PyResult<
        Option<(
            Option<Vec<u8>>,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
        )>,
    >
    {
        let mut sfasta = self.inner.sfasta.lock().unwrap();
        let sequence = sfasta.get_sequence_by_id(id).map_err(map_err)?;
        Ok(sequence.map(|seq| {
            (
                optional_bytes_to_vec(seq.id),
                optional_bytes_to_vec(seq.header),
                optional_bytes_to_vec(seq.sequence),
                optional_bytes_to_vec(seq.scores),
            )
        }))
    }

    /// Return sequence + metadata by 0-based index.
    pub fn get_sequence_record_by_index(
        &self,
        idx: usize,
    ) -> PyResult<
        Option<(
            Option<Vec<u8>>,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
        )>,
    >
    {
        let mut sfasta = self.inner.sfasta.lock().unwrap();
        let sequence = sfasta.get_sequence_by_index(idx).map_err(map_err)?;
        Ok(sequence.map(|seq| {
            (
                optional_bytes_to_vec(seq.id),
                optional_bytes_to_vec(seq.header),
                optional_bytes_to_vec(seq.sequence),
                optional_bytes_to_vec(seq.scores),
            )
        }))
    }

    /// Return all IDs as UTF-8 strings.
    pub fn list_ids(&self) -> PyResult<Vec<String>>
    {
        let mut sfasta = self.inner.sfasta.lock().unwrap();
        sfasta.get_seqlocs().map_err(map_err)?;

        let total = sfasta.len();
        let mut ids = Vec::with_capacity(total);
        for i in 0..total {
            if let Some(loc) = sfasta.get_seqloc(i).map_err(map_err)? {
                if loc.ids > 0 {
                    let id = sfasta.get_id(loc.get_ids()).map_err(map_err)?;
                    ids.push(id);
                }
            }
        }
        Ok(ids)
    }

    /// Source file path for this Sfasta object.
    #[getter]
    pub fn path(&self) -> PyResult<String>
    {
        Ok(self.inner.path.to_string_lossy().into_owned())
    }
}

#[pymodule]
fn sfasta(py: Python<'_>, m: &Bound<'_, PyModule>) -> PyResult<()>
{
    let _ = py;
    m.add_class::<PySfasta>()?;
    Ok(())
}
