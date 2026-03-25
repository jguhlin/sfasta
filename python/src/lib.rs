use std::{
    ops::Range,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

use libsfasta::prelude::{
    OrdinalKmerGroupRequest, OrdinalLength, OrdinalSequenceSliceRequest,
    Sequence, SequenceSliceRequest, Sfasta, SfastaParser,
};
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

fn lock_sfasta<'a>(
    mutex: &'a Arc<Mutex<Sfasta<'static>>>,
) -> PyResult<MutexGuard<'a, Sfasta<'static>>>
{
    mutex.lock().map_err(|_| {
        pyo3::exceptions::PyRuntimeError::new_err("sfasta reader lock poisoned")
    })
}

fn sequence_to_bytes(seq: Option<Sequence>) -> Option<Vec<u8>>
{
    seq.and_then(|s| s.sequence)
}

fn optional_bytes_to_vec(value: Option<Vec<u8>>) -> Option<Vec<u8>>
{
    value
}

fn normalize_range(start: usize, end: usize) -> PyResult<Range<u32>>
{
    let start = u32::try_from(start).map_err(|_| {
        pyo3::exceptions::PyValueError::new_err("start exceeds u32")
    })?;
    let end = u32::try_from(end).map_err(|_| {
        pyo3::exceptions::PyValueError::new_err("end exceeds u32")
    })?;
    if end < start {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "end must be >= start",
        ));
    }
    Ok(start..end)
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
        let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
        Ok(sfasta.len())
    }

    /// Number of sequence entries in the file.
    pub fn sequence_count(&self) -> PyResult<usize>
    {
        let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
        Ok(sfasta.sequence_count())
    }

    /// Return the sequence length for a 0-based ordinal without
    /// fetching IDs.
    pub fn sequence_len_by_index(
        &self,
        py: Python<'_>,
        idx: usize,
    ) -> PyResult<Option<usize>>
    {
        let ordinal = u32::try_from(idx).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("ordinal exceeds u32")
        })?;
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            sfasta.sequence_len_by_ordinal(ordinal).map_err(map_err)
        })
    }

    /// Return sequence lengths for many 0-based ordinals without
    /// fetching IDs.
    pub fn sequence_lens_by_index(
        &self,
        py: Python<'_>,
        indices: Vec<usize>,
    ) -> PyResult<Vec<Option<usize>>>
    {
        let ordinals = indices
            .into_iter()
            .map(|idx| {
                u32::try_from(idx).map_err(|_| {
                    pyo3::exceptions::PyValueError::new_err(
                        "ordinal exceeds u32",
                    )
                })
            })
            .collect::<PyResult<Vec<_>>>()?;
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            sfasta.sequence_lens_by_ordinals(&ordinals).map_err(map_err)
        })
    }

    /// Return ordinals whose sequence length is at least `min_len`.
    pub fn eligible_indices_by_min_len(
        &self,
        py: Python<'_>,
        min_len: usize,
    ) -> PyResult<Vec<usize>>
    {
        let min_len = u32::try_from(min_len).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("min_len exceeds u32")
        })?;
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            sfasta
                .eligible_ordinals_by_min_len(min_len)
                .map(|ordinals| {
                    ordinals.into_iter().map(|x| x as usize).collect()
                })
                .map_err(map_err)
        })
    }

    /// Return `(ordinal, len)` pairs whose sequence length is at
    /// least `min_len`.
    pub fn eligible_index_lengths_by_min_len(
        &self,
        py: Python<'_>,
        min_len: usize,
    ) -> PyResult<Vec<(usize, usize)>>
    {
        let min_len = u32::try_from(min_len).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("min_len exceeds u32")
        })?;
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            sfasta
                .eligible_ordinal_lengths_by_min_len(min_len)
                .map(|entries| {
                    entries
                        .into_iter()
                        .map(|entry| {
                            (entry.ordinal as usize, entry.len as usize)
                        })
                        .collect()
                })
                .map_err(map_err)
        })
    }

    /// Sample random `(ordinal, start, end)` windows using only
    /// length metadata.
    #[pyo3(signature = (count, window_len, min_len=0, seed=0))]
    pub fn sample_windows_by_length(
        &self,
        py: Python<'_>,
        count: usize,
        window_len: usize,
        min_len: usize,
        seed: u64,
    ) -> PyResult<Vec<(usize, usize, usize)>>
    {
        let window_len = u32::try_from(window_len).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("window_len exceeds u32")
        })?;
        let min_len = u32::try_from(min_len).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("min_len exceeds u32")
        })?;
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            sfasta
                .sample_windows_by_length(count, window_len, min_len, seed)
                .map(|requests| {
                    requests
                        .into_iter()
                        .map(|r| {
                            (
                                r.ordinal as usize,
                                r.start as usize,
                                r.end as usize,
                            )
                        })
                        .collect()
                })
                .map_err(map_err)
        })
    }

    /// Sample random windows and fetch them in parallel using
    /// worker-local readers.
    #[pyo3(signature = (count, window_len, min_len=0, seed=0, threads=4))]
    pub fn sample_sequence_windows_by_length_parallel(
        &self,
        py: Python<'_>,
        count: usize,
        window_len: usize,
        min_len: usize,
        seed: u64,
        threads: usize,
    ) -> PyResult<Vec<(usize, usize, usize, Option<Vec<u8>>)>>
    {
        let window_len = u32::try_from(window_len).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("window_len exceeds u32")
        })?;
        let min_len = u32::try_from(min_len).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("min_len exceeds u32")
        })?;
        let path = self.inner.path.clone();
        py.detach(|| {
            libsfasta::prelude::SfastaParser::sample_sequence_windows_by_length_parallel(
                path,
                count,
                window_len,
                min_len,
                seed,
                threads,
            )
            .map(|items| {
                items
                    .into_iter()
                    .map(|(r, seq)| {
                        (
                            r.ordinal as usize,
                            r.start as usize,
                            r.end as usize,
                            seq,
                        )
                    })
                    .collect()
            })
            .map_err(map_err)
        })
    }

    /// Sample windows from a precomputed `(ordinal, len)` pool and
    /// fetch in parallel.
    #[pyo3(signature = (eligible, count, window_len, seed=0, threads=4))]
    pub fn sample_sequence_windows_from_length_pool_parallel(
        &self,
        py: Python<'_>,
        eligible: Vec<(usize, usize)>,
        count: usize,
        window_len: usize,
        seed: u64,
        threads: usize,
    ) -> PyResult<Vec<(usize, usize, usize, Option<Vec<u8>>)>>
    {
        let window_len = u32::try_from(window_len).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("window_len exceeds u32")
        })?;
        let eligible = eligible
            .into_iter()
            .map(|(ordinal, len)| {
                Ok(OrdinalLength {
                    ordinal: u32::try_from(ordinal).map_err(|_| {
                        pyo3::exceptions::PyValueError::new_err(
                            "ordinal exceeds u32",
                        )
                    })?,
                    len: u32::try_from(len).map_err(|_| {
                        pyo3::exceptions::PyValueError::new_err(
                            "length exceeds u32",
                        )
                    })?,
                })
            })
            .collect::<PyResult<Vec<_>>>()?;
        let path = self.inner.path.clone();
        py.detach(|| {
            libsfasta::prelude::SfastaParser::sample_sequence_windows_from_eligible_lengths_parallel(
                path,
                &eligible,
                count,
                window_len,
                seed,
                threads,
            )
            .map(|items| {
                items
                    .into_iter()
                    .map(|(r, seq)| {
                        (
                            r.ordinal as usize,
                            r.start as usize,
                            r.end as usize,
                            seq,
                        )
                    })
                    .collect()
            })
            .map_err(map_err)
        })
    }

    /// Return just the sequence bytes for an ID.
    pub fn get_sequence(
        &self,
        py: Python<'_>,
        id: &str,
    ) -> PyResult<Option<Vec<u8>>>
    {
        let id = id.to_owned();
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            Ok(optional_bytes_to_vec(sequence_to_bytes(
                sfasta.get_sequence_by_id(&id).map_err(map_err)?,
            )))
        })
    }

    /// Return sequence bytes for a batch of IDs with one Rust-side
    /// lookup pass.
    pub fn get_sequences(
        &self,
        py: Python<'_>,
        ids: Vec<String>,
    ) -> PyResult<Vec<Option<Vec<u8>>>>
    {
        py.detach(|| {
            let borrowed = ids.iter().map(String::as_str).collect::<Vec<_>>();
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            sfasta.get_sequence_bytes_by_ids(&borrowed).map_err(map_err)
        })
    }

    /// Return sequence bytes for a batch of IDs using per-thread
    /// readers.
    #[pyo3(signature = (ids, threads=4, async_mode=false))]
    pub fn get_sequences_parallel(
        &self,
        py: Python<'_>,
        ids: Vec<String>,
        threads: usize,
        async_mode: bool,
    ) -> PyResult<Vec<Option<Vec<u8>>>>
    {
        let path = self.inner.path.clone();
        py.detach(|| {
            libsfasta::prelude::SfastaParser::get_sequence_bytes_by_ids_parallel(
                path,
                &ids,
                threads,
                async_mode,
            )
            .map_err(map_err)
        })
    }

    /// Return a sequence slice `[start:end]` by ID.
    pub fn get_sequence_slice(
        &self,
        py: Python<'_>,
        id: &str,
        start: usize,
        end: usize,
    ) -> PyResult<Option<Vec<u8>>>
    {
        let id = id.to_owned();
        let range = normalize_range(start, end)?;
        py.detach(|| {
            let request = [SequenceSliceRequest {
                id: id.as_str(),
                start: range.start,
                end: range.end,
            }];
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            Ok(sfasta
                .get_sequence_slices_by_ids(&request)
                .map_err(map_err)?
                .into_iter()
                .next()
                .flatten())
        })
    }

    /// Return many sequence slices `(id, start, end)` in one batch.
    pub fn get_sequence_slices(
        &self,
        py: Python<'_>,
        requests: Vec<(String, usize, usize)>,
    ) -> PyResult<Vec<Option<Vec<u8>>>>
    {
        let mut normalized = Vec::with_capacity(requests.len());
        for (id, start, end) in requests {
            let range = normalize_range(start, end)?;
            normalized.push((id, range.start, range.end));
        }
        py.detach(|| {
            let borrowed = normalized
                .iter()
                .map(|(id, start, end)| SequenceSliceRequest {
                    id: id.as_str(),
                    start: *start,
                    end: *end,
                })
                .collect::<Vec<_>>();
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            sfasta
                .get_sequence_slices_by_ids(&borrowed)
                .map_err(map_err)
        })
    }

    /// Return many sequence slices `(id, start, end)` using
    /// per-thread readers.
    #[pyo3(signature = (requests, threads=4, async_mode=false))]
    pub fn get_sequence_slices_parallel(
        &self,
        py: Python<'_>,
        requests: Vec<(String, usize, usize)>,
        threads: usize,
        async_mode: bool,
    ) -> PyResult<Vec<Option<Vec<u8>>>>
    {
        let mut normalized = Vec::with_capacity(requests.len());
        for (id, start, end) in requests {
            let range = normalize_range(start, end)?;
            normalized.push((id, range.start, range.end));
        }
        let path = self.inner.path.clone();
        py.detach(|| {
            let borrowed = normalized
                .iter()
                .map(|(id, start, end)| SequenceSliceRequest {
                    id: id.as_str(),
                    start: *start,
                    end: *end,
                })
                .collect::<Vec<_>>();
            libsfasta::prelude::SfastaParser::get_sequence_slices_by_ids_parallel(
                path,
                &borrowed,
                threads,
                async_mode,
            )
            .map_err(map_err)
        })
    }

    /// Return many sequence slices `(ordinal, start, end)` without ID
    /// lookups.
    pub fn get_sequence_slices_by_index(
        &self,
        py: Python<'_>,
        requests: Vec<(usize, usize, usize)>,
    ) -> PyResult<Vec<Option<Vec<u8>>>>
    {
        let mut normalized = Vec::with_capacity(requests.len());
        for (ordinal, start, end) in requests {
            let ordinal = u32::try_from(ordinal).map_err(|_| {
                pyo3::exceptions::PyValueError::new_err("ordinal exceeds u32")
            })?;
            let range = normalize_range(start, end)?;
            normalized.push(OrdinalSequenceSliceRequest {
                ordinal,
                start: range.start,
                end: range.end,
            });
        }
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            sfasta
                .get_sequence_slices_by_ordinals(&normalized)
                .map_err(map_err)
        })
    }

    /// Return one sequence window by 0-based ordinal without ID
    /// lookup.
    pub fn get_sequence_window_by_index(
        &self,
        py: Python<'_>,
        ordinal: usize,
        start: usize,
        end: usize,
    ) -> PyResult<Option<Vec<u8>>>
    {
        let ordinal = u32::try_from(ordinal).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("ordinal exceeds u32")
        })?;
        let range = normalize_range(start, end)?;
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            sfasta
                .get_sequence_window_by_ordinal(ordinal, range.start, range.end)
                .map_err(map_err)
        })
    }

    /// Return many sequence slices `(ordinal, start, end)` using
    /// per-thread readers.
    #[pyo3(signature = (requests, threads=4))]
    pub fn get_sequence_slices_by_index_parallel(
        &self,
        py: Python<'_>,
        requests: Vec<(usize, usize, usize)>,
        threads: usize,
    ) -> PyResult<Vec<Option<Vec<u8>>>>
    {
        let mut normalized = Vec::with_capacity(requests.len());
        for (ordinal, start, end) in requests {
            let ordinal = u32::try_from(ordinal).map_err(|_| {
                pyo3::exceptions::PyValueError::new_err("ordinal exceeds u32")
            })?;
            let range = normalize_range(start, end)?;
            normalized.push(OrdinalSequenceSliceRequest {
                ordinal,
                start: range.start,
                end: range.end,
            });
        }
        let path = self.inner.path.clone();
        py.detach(|| {
            libsfasta::prelude::SfastaParser::get_sequence_slices_by_ordinals_parallel(
                path,
                &normalized,
                threads,
            )
            .map_err(map_err)
        })
    }

    /// Return many fixed-width windows from one ordinal using one
    /// SeqLoc lookup.
    pub fn get_kmers_by_index(
        &self,
        py: Python<'_>,
        ordinal: usize,
        starts: Vec<usize>,
        k: usize,
    ) -> PyResult<Vec<Option<Vec<u8>>>>
    {
        let ordinal = u32::try_from(ordinal).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("ordinal exceeds u32")
        })?;
        let starts = starts
            .into_iter()
            .map(|start| {
                u32::try_from(start).map_err(|_| {
                    pyo3::exceptions::PyValueError::new_err("start exceeds u32")
                })
            })
            .collect::<PyResult<Vec<_>>>()?;
        let k = u32::try_from(k).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("k exceeds u32")
        })?;

        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            Ok(sfasta
                .get_kmers_by_ordinals_grouped(&[OrdinalKmerGroupRequest {
                    ordinal,
                    starts,
                    k,
                }])
                .map_err(map_err)?
                .into_iter()
                .next()
                .unwrap_or_default())
        })
    }

    /// Return grouped fixed-width windows using per-thread readers.
    #[pyo3(signature = (requests, threads=4))]
    pub fn get_kmers_by_index_parallel(
        &self,
        py: Python<'_>,
        requests: Vec<(usize, Vec<usize>, usize)>,
        threads: usize,
    ) -> PyResult<Vec<Vec<Option<Vec<u8>>>>>
    {
        let mut normalized = Vec::with_capacity(requests.len());
        for (ordinal, starts, k) in requests {
            let ordinal = u32::try_from(ordinal).map_err(|_| {
                pyo3::exceptions::PyValueError::new_err("ordinal exceeds u32")
            })?;
            let starts = starts
                .into_iter()
                .map(|start| {
                    u32::try_from(start).map_err(|_| {
                        pyo3::exceptions::PyValueError::new_err(
                            "start exceeds u32",
                        )
                    })
                })
                .collect::<PyResult<Vec<_>>>()?;
            let k = u32::try_from(k).map_err(|_| {
                pyo3::exceptions::PyValueError::new_err("k exceeds u32")
            })?;
            normalized.push(OrdinalKmerGroupRequest { ordinal, starts, k });
        }
        let path = self.inner.path.clone();
        py.detach(|| {
            libsfasta::prelude::SfastaParser::get_kmers_by_ordinals_grouped_parallel(
                path,
                &normalized,
                threads,
            )
            .map_err(map_err)
        })
    }

    /// Return sequence + metadata by ID:
    /// (id, header, sequence, scores)
    pub fn get_sequence_record(
        &self,
        py: Python<'_>,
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
        let id = id.to_owned();
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            let sequence = sfasta.get_sequence_by_id(&id).map_err(map_err)?;
            Ok(sequence.map(|seq| {
                (
                    optional_bytes_to_vec(seq.id),
                    optional_bytes_to_vec(seq.header),
                    optional_bytes_to_vec(seq.sequence),
                    optional_bytes_to_vec(seq.scores),
                )
            }))
        })
    }

    /// Return sequence + metadata by 0-based index.
    pub fn get_sequence_record_by_index(
        &self,
        py: Python<'_>,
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
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            let sequence =
                sfasta.get_sequence_by_index(idx).map_err(map_err)?;
            Ok(sequence.map(|seq| {
                (
                    optional_bytes_to_vec(seq.id),
                    optional_bytes_to_vec(seq.header),
                    optional_bytes_to_vec(seq.sequence),
                    optional_bytes_to_vec(seq.scores),
                )
            }))
        })
    }

    /// Return all IDs as UTF-8 strings.
    pub fn list_ids(&self, py: Python<'_>) -> PyResult<Vec<String>>
    {
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            sfasta.get_seqlocs().map_err(map_err)?;

            let total = sfasta.len();
            let mut ids = Vec::with_capacity(total);
            for i in 0..total {
                ids.push(sfasta.get_id_by_ordinal(i as u32).map_err(map_err)?);
            }
            Ok(ids)
        })
    }

    /// Return UTF-8 IDs for many 0-based ordinals.
    pub fn get_ids_by_index(
        &self,
        py: Python<'_>,
        indices: Vec<usize>,
    ) -> PyResult<Vec<Option<String>>>
    {
        let ordinals = indices
            .into_iter()
            .map(|idx| {
                u32::try_from(idx).map_err(|_| {
                    pyo3::exceptions::PyValueError::new_err(
                        "ordinal exceeds u32",
                    )
                })
            })
            .collect::<PyResult<Vec<_>>>()?;
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            sfasta.get_ids_by_ordinals(&ordinals).map_err(map_err)
        })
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
