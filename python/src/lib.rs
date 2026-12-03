use std::{
    ops::Range,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

use libsfasta::{
    io::{MmapReader, PreadReader},
    prelude::{
        OrdinalKmerGroupRequest, OrdinalLength, OrdinalSequenceSliceRequest,
        Sequence, SequenceSliceRequest, Sfasta, SfastaParser,
        SfastaReadSession,
    },
};
use pyo3::prelude::*;
use rand::prelude::*;
use rand_chacha::ChaCha20Rng;

#[derive(Clone)]
struct PySfastaInner
{
    sfasta: Arc<Mutex<Sfasta<'static>>>,
    read_session: Option<Arc<Mutex<SfastaReadSession>>>,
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

fn lock_read_session<'a>(
    mutex: &'a Arc<Mutex<SfastaReadSession>>,
) -> PyResult<MutexGuard<'a, SfastaReadSession>>
{
    mutex.lock().map_err(|_| {
        pyo3::exceptions::PyRuntimeError::new_err(
            "sfasta read-session lock poisoned",
        )
    })
}

fn open_pread_reader_pair(
    path: &str,
) -> Result<(Sfasta<'static>, Option<SfastaReadSession>), String>
{
    let reader = PreadReader::open(path)
        .map_err(|error| format!("Unable to open file {path}: {error}"))?;
    let sfasta = SfastaParser::open_from_buffer(reader.clone())?;
    let session =
        SfastaReadSession::try_from_pread_reader_and_sfasta(reader, &sfasta);
    Ok((sfasta, session))
}

fn open_mmap_reader_pair(
    path: &str,
    random: bool,
) -> Result<(Sfasta<'static>, Option<SfastaReadSession>), String>
{
    let reader = if random {
        MmapReader::open_random(path)
    } else {
        MmapReader::open(path)
    };
    match reader {
        Ok(reader) => {
            let sfasta = SfastaParser::open_from_buffer(reader.clone())?;
            let session = SfastaReadSession::try_from_mmap_reader_and_sfasta(
                reader, &sfasta,
            );
            Ok((sfasta, session))
        }
        // Preserve SfastaParser's mmap fallback contract while making the
        // fallback parser and session share one positional reader.
        Err(_) => open_pread_reader_pair(path),
    }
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

fn normalize_fixed_window_requests(
    requests: Vec<(usize, usize)>,
) -> PyResult<Vec<(u32, u32)>>
{
    requests
        .into_iter()
        .map(|(ordinal, start)| {
            let ordinal = u32::try_from(ordinal).map_err(|_| {
                pyo3::exceptions::PyValueError::new_err("ordinal exceeds u32")
            })?;
            let start = u32::try_from(start).map_err(|_| {
                pyo3::exceptions::PyValueError::new_err("start exceeds u32")
            })?;
            Ok((ordinal, start))
        })
        .collect()
}

fn validate_reverse_complement_flags(
    reverse_complement: Option<&[bool]>,
    request_count: usize,
) -> PyResult<()>
{
    if reverse_complement.is_some_and(|flags| flags.len() != request_count) {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "reverse_complement must contain one flag per request",
        ));
    }
    Ok(())
}

fn bools_as_bytes(values: Vec<bool>) -> Vec<u8>
{
    values.into_iter().map(u8::from).collect()
}

fn permutation_as_bytes(values: Vec<usize>) -> Vec<u8>
{
    let mut bytes = Vec::with_capacity(values.len() * size_of::<u64>());
    for value in values {
        bytes.extend_from_slice(&(value as u64).to_le_bytes());
    }
    bytes
}

fn sample_windows_from_length_pool(
    eligible: &[OrdinalLength],
    count: usize,
    window_len: u32,
    seed: u64,
) -> Vec<OrdinalSequenceSliceRequest>
{
    if eligible.is_empty() || count == 0 {
        return Vec::new();
    }

    let mut rng = ChaCha20Rng::seed_from_u64(seed);
    let mut requests = Vec::with_capacity(count);
    for _ in 0..count {
        let entry = eligible[rng.random_range(..eligible.len())];
        let max_start = entry.len.saturating_sub(window_len);
        let start = if max_start == 0 {
            0
        } else {
            rng.random_range(0..=max_start)
        };
        requests.push(OrdinalSequenceSliceRequest {
            ordinal: entry.ordinal,
            start,
            end: start.saturating_add(window_len),
        });
    }
    requests
}

#[pymethods]
impl PySfasta
{
    /// Open an sfasta file with a persistent I/O backend.
    ///
    /// `buffered` is the portable default. `mmap` retains the
    /// operating system's normal access policy, while `mmap_random`
    /// requests random-access advice on Unix. Both mapping backends
    /// require a local, immutable file and fall back to positional
    /// reads if mapping is unavailable. `pread` uses persistent
    /// positional reads. A mapped file must not be modified in place
    /// or truncated while open; truncation can terminate a Unix
    /// process with SIGBUS. Atomic pathname replacement leaves an
    /// already-open reader on the original file.
    #[new]
    #[pyo3(signature = (path, io_backend="buffered"))]
    pub fn new(path: String, io_backend: &str) -> PyResult<Self>
    {
        let (sfasta, read_session) = match io_backend {
            "buffered" => (SfastaParser::open(&path), None),
            "mmap" => {
                let (sfasta, session) =
                    open_mmap_reader_pair(&path, false).map_err(map_err)?;
                (Ok(sfasta), session)
            }
            "mmap_random" => {
                let (sfasta, session) =
                    open_mmap_reader_pair(&path, true).map_err(map_err)?;
                (Ok(sfasta), session)
            }
            "pread" => {
                let (sfasta, session) =
                    open_pread_reader_pair(&path).map_err(map_err)?;
                (Ok(sfasta), session)
            }
            unknown => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "unknown io_backend {unknown:?}; expected 'buffered', 'mmap', 'mmap_random', or 'pread'",
                )));
            }
        };
        let sfasta = sfasta.map_err(map_err)?;
        Ok(Self {
            inner: PySfastaInner {
                sfasta: Arc::new(Mutex::new(sfasta)),
                read_session: read_session
                    .map(|session| Arc::new(Mutex::new(session))),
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

    /// Set the per-lane decoded record-group cache budget in bytes.
    ///
    /// This is a no-op for legacy block-layout files.
    pub fn set_decoded_lane_cache_max_bytes(
        &self,
        max_bytes: usize,
    ) -> PyResult<()>
    {
        {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            sfasta.set_decoded_lane_cache_max_bytes(max_bytes);
        }
        if let Some(session) = &self.inner.read_session {
            lock_read_session(session)?
                .set_decoded_lane_cache_max_bytes(max_bytes);
        }
        Ok(())
    }

    /// Return the per-lane decoded record-group cache budget in
    /// bytes.
    ///
    /// Legacy block-layout files return `None`.
    pub fn decoded_lane_cache_max_bytes(&self) -> PyResult<Option<usize>>
    {
        let sfasta_budget = {
            let sfasta = lock_sfasta(&self.inner.sfasta)?;
            sfasta.decoded_lane_cache_max_bytes()
        };
        if let Some(session) = &self.inner.read_session {
            let session_budget =
                lock_read_session(session)?.decoded_lane_cache_max_bytes();
            if sfasta_budget != Some(session_budget) {
                return Err(pyo3::exceptions::PyRuntimeError::new_err(
                    "sfasta parser and read-session cache budgets diverged",
                ));
            }
        }
        Ok(sfasta_budget)
    }

    /// Set the decoded ordinal-length page-cache budget in bytes.
    ///
    /// This is a no-op for legacy files and current archives which
    /// automatically omitted the optional length sidecar.
    pub fn set_ordinal_length_cache_max_bytes(
        &self,
        max_bytes: usize,
    ) -> PyResult<()>
    {
        {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            sfasta.set_ordinal_length_cache_max_bytes(max_bytes);
        }
        if let Some(session) = &self.inner.read_session {
            lock_read_session(session)?
                .set_ordinal_length_cache_max_bytes(max_bytes);
        }
        Ok(())
    }

    /// Return the ordinal-length page-cache budget in bytes, or
    /// `None` when no ordinal-length sidecar is present.
    pub fn ordinal_length_cache_max_bytes(&self) -> PyResult<Option<usize>>
    {
        let sfasta_budget = {
            let sfasta = lock_sfasta(&self.inner.sfasta)?;
            sfasta.ordinal_length_cache_max_bytes()
        };
        if let Some(session) = &self.inner.read_session {
            let session_budget =
                lock_read_session(session)?.ordinal_length_cache_max_bytes();
            if sfasta_budget != session_budget {
                return Err(pyo3::exceptions::PyRuntimeError::new_err(
                    "sfasta parser and read-session ordinal-length cache budgets diverged",
                ));
            }
        }
        Ok(sfasta_budget)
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

    /// Sample random windows and fetch them through the persistent
    /// parallel session when the selected backend supports the
    /// current format.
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
        let read_session = self.inner.read_session.clone();
        let sfasta = Arc::clone(&self.inner.sfasta);
        py.detach(|| {
            if let Some(read_session) = read_session {
                let requests = {
                    let mut sfasta = lock_sfasta(&sfasta)?;
                    sfasta
                        .sample_windows_by_length(
                            count,
                            window_len,
                            min_len,
                            seed,
                        )
                        .map_err(map_err)?
                };
                let sequences = lock_read_session(&read_session)?
                    .get_sequence_slices_by_ordinals_parallel(
                        &requests,
                        threads,
                    )
                    .map_err(map_err)?;
                return Ok(requests
                    .into_iter()
                    .zip(sequences)
                    .map(|(r, seq)| {
                        (
                            r.ordinal as usize,
                            r.start as usize,
                            r.end as usize,
                            seq,
                        )
                    })
                    .collect());
            }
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
        let read_session = self.inner.read_session.clone();
        py.detach(|| {
            if let Some(read_session) = read_session {
                let requests = sample_windows_from_length_pool(
                    &eligible,
                    count,
                    window_len,
                    seed,
                );
                let sequences = lock_read_session(&read_session)?
                    .get_sequence_slices_by_ordinals_parallel(
                        &requests,
                        threads,
                    )
                    .map_err(map_err)?;
                return Ok(requests
                    .into_iter()
                    .zip(sequences)
                    .map(|(r, seq)| {
                        (
                            r.ordinal as usize,
                            r.start as usize,
                            r.end as usize,
                            seq,
                        )
                    })
                    .collect());
            }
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

    /// Return sequence bytes for a batch of IDs using the reusable
    /// parallel session for current-format files.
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
        let read_session = self.inner.read_session.clone();
        py.detach(|| {
            if let Some(read_session) = read_session {
                return lock_read_session(&read_session)?
                    .get_sequence_bytes_by_ids_parallel(&ids, threads)
                    .map_err(map_err);
            }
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

    /// Return many sequence slices `(id, start, end)` using the
    /// reusable parallel session for current-format files.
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
        let read_session = self.inner.read_session.clone();
        py.detach(|| {
            let borrowed = normalized
                .iter()
                .map(|(id, start, end)| SequenceSliceRequest {
                    id: id.as_str(),
                    start: *start,
                    end: *end,
                })
                .collect::<Vec<_>>();
            if let Some(read_session) = read_session {
                return lock_read_session(&read_session)?
                    .get_sequence_slices_by_ids_parallel(&borrowed, threads)
                    .map_err(map_err);
            }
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

    /// Return exact-width ordinal windows as one row-major byte
    /// buffer plus one byte of validity per row.
    ///
    /// Invalid ordinals and rows extending past a sequence remain
    /// filled with `padding` (ASCII `N` by default). The flat byte
    /// buffer can be reshaped without copying with NumPy.
    #[pyo3(signature = (requests, window_len, padding=78))]
    pub fn get_fixed_sequence_windows_by_index(
        &self,
        py: Python<'_>,
        requests: Vec<(usize, usize)>,
        window_len: usize,
        padding: u8,
    ) -> PyResult<(Vec<u8>, Vec<u8>)>
    {
        let window_len = u32::try_from(window_len).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("window length exceeds u32")
        })?;
        let mut normalized = Vec::with_capacity(requests.len());
        for (ordinal, start) in requests {
            let ordinal = u32::try_from(ordinal).map_err(|_| {
                pyo3::exceptions::PyValueError::new_err("ordinal exceeds u32")
            })?;
            let start = u32::try_from(start).map_err(|_| {
                pyo3::exceptions::PyValueError::new_err("start exceeds u32")
            })?;
            normalized.push((ordinal, start));
        }
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            let batch = sfasta
                .get_fixed_sequence_windows_by_ordinals(
                    &normalized,
                    window_len,
                    padding,
                )
                .map_err(map_err)?;
            let valid = batch.valid.into_iter().map(u8::from).collect();
            Ok((batch.bytes, valid))
        })
    }

    /// Return exact-width ordinal windows in sequence-lane physical
    /// order.
    ///
    /// The first two byte buffers contain row-major windows and
    /// one-byte validity flags. The third buffer contains
    /// little-endian unsigned 64-bit input-row indices: physical
    /// row `i` came from the request row at `permutation[i]`.
    /// NumPy can consume all three buffers without creating
    /// per-row Python objects.
    #[pyo3(signature = (requests, window_len, padding=78))]
    pub fn get_fixed_sequence_windows_by_index_physical(
        &self,
        py: Python<'_>,
        requests: Vec<(usize, usize)>,
        window_len: usize,
        padding: u8,
    ) -> PyResult<(Vec<u8>, Vec<u8>, Vec<u8>)>
    {
        let window_len = u32::try_from(window_len).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("window length exceeds u32")
        })?;
        let mut normalized = Vec::with_capacity(requests.len());
        for (ordinal, start) in requests {
            let ordinal = u32::try_from(ordinal).map_err(|_| {
                pyo3::exceptions::PyValueError::new_err("ordinal exceeds u32")
            })?;
            let start = u32::try_from(start).map_err(|_| {
                pyo3::exceptions::PyValueError::new_err("start exceeds u32")
            })?;
            normalized.push((ordinal, start));
        }
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            let batch = sfasta
                .get_fixed_sequence_windows_by_ordinals_physical(
                    &normalized,
                    window_len,
                    padding,
                )
                .map_err(map_err)?;
            let valid = batch.valid.into_iter().map(u8::from).collect();
            let mut permutation = Vec::with_capacity(
                batch.physical_to_input.len() * size_of::<u64>(),
            );
            for input_row in batch.physical_to_input {
                permutation
                    .extend_from_slice(&(input_row as u64).to_le_bytes());
            }
            Ok((batch.bytes, valid, permutation))
        })
    }

    /// Return row-major canonical DNA5 tokens plus row validity.
    ///
    /// A/a, C/c, G/g, and T/t map to 0, 1, 2, and 3. U/u, N/n,
    /// IUPAC symbols, gaps, and every other byte map to 4. Optional
    /// `reverse_complement` flags are indexed by request; true rows
    /// use 0<->3, 1<->2, and leave 4 unchanged.
    #[pyo3(signature = (requests, window_len, reverse_complement=None))]
    pub fn get_dna5_sequence_windows_by_index(
        &self,
        py: Python<'_>,
        requests: Vec<(usize, usize)>,
        window_len: usize,
        reverse_complement: Option<Vec<bool>>,
    ) -> PyResult<(Vec<u8>, Vec<u8>)>
    {
        let window_len = u32::try_from(window_len).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("window length exceeds u32")
        })?;
        let normalized = normalize_fixed_window_requests(requests)?;
        validate_reverse_complement_flags(
            reverse_complement.as_deref(),
            normalized.len(),
        )?;
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            let batch = sfasta
                .get_dna5_sequence_windows_by_ordinals(
                    &normalized,
                    window_len,
                    reverse_complement.as_deref(),
                )
                .map_err(map_err)?;
            Ok((batch.tokens, bools_as_bytes(batch.valid)))
        })
    }

    /// Return canonical DNA5 tokens in sequence-lane physical order.
    ///
    /// The third byte buffer stores little-endian u64 input-row
    /// indices. Reverse-complement flags use input request order.
    #[pyo3(signature = (requests, window_len, reverse_complement=None))]
    pub fn get_dna5_sequence_windows_by_index_physical(
        &self,
        py: Python<'_>,
        requests: Vec<(usize, usize)>,
        window_len: usize,
        reverse_complement: Option<Vec<bool>>,
    ) -> PyResult<(Vec<u8>, Vec<u8>, Vec<u8>)>
    {
        let window_len = u32::try_from(window_len).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("window length exceeds u32")
        })?;
        let normalized = normalize_fixed_window_requests(requests)?;
        validate_reverse_complement_flags(
            reverse_complement.as_deref(),
            normalized.len(),
        )?;
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            let batch = sfasta
                .get_dna5_sequence_windows_by_ordinals_physical(
                    &normalized,
                    window_len,
                    reverse_complement.as_deref(),
                )
                .map_err(map_err)?;
            Ok((
                batch.tokens,
                bools_as_bytes(batch.valid),
                permutation_as_bytes(batch.physical_to_input),
            ))
        })
    }

    /// Return semantic packed DNA plus ambiguity and row-validity
    /// buffers.
    ///
    /// The first buffer stores four case-insensitive A/C/G/T bases
    /// per byte, MSB first. Its row stride is `(window_len + 3)
    /// // 4`. The second stores one MSB-first ambiguity bit per
    /// base with row stride `(window_len + 7) // 8`. U, N, IUPAC
    /// symbols, gaps, and other non-ACGT bytes set that bit and
    /// have zero base bits. Rows are byte-aligned independently
    /// and unused tail bits are zero.
    #[pyo3(signature = (requests, window_len, reverse_complement=None))]
    pub fn get_packed_dna_sequence_windows_by_index(
        &self,
        py: Python<'_>,
        requests: Vec<(usize, usize)>,
        window_len: usize,
        reverse_complement: Option<Vec<bool>>,
    ) -> PyResult<(Vec<u8>, Vec<u8>, Vec<u8>)>
    {
        let window_len = u32::try_from(window_len).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("window length exceeds u32")
        })?;
        let normalized = normalize_fixed_window_requests(requests)?;
        validate_reverse_complement_flags(
            reverse_complement.as_deref(),
            normalized.len(),
        )?;
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            let batch = sfasta
                .get_packed_dna_sequence_windows_by_ordinals(
                    &normalized,
                    window_len,
                    reverse_complement.as_deref(),
                )
                .map_err(map_err)?;
            Ok((
                batch.packed_bases,
                batch.ambiguity,
                bools_as_bytes(batch.valid),
            ))
        })
    }

    /// Return semantic packed DNA in sequence-lane physical order.
    ///
    /// The first three buffers are packed bases, ambiguity bits, and
    /// validity. The fourth stores little-endian u64 input-row
    /// indices.
    #[pyo3(signature = (requests, window_len, reverse_complement=None))]
    pub fn get_packed_dna_sequence_windows_by_index_physical(
        &self,
        py: Python<'_>,
        requests: Vec<(usize, usize)>,
        window_len: usize,
        reverse_complement: Option<Vec<bool>>,
    ) -> PyResult<(Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>)>
    {
        let window_len = u32::try_from(window_len).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("window length exceeds u32")
        })?;
        let normalized = normalize_fixed_window_requests(requests)?;
        validate_reverse_complement_flags(
            reverse_complement.as_deref(),
            normalized.len(),
        )?;
        py.detach(|| {
            let mut sfasta = lock_sfasta(&self.inner.sfasta)?;
            let batch = sfasta
                .get_packed_dna_sequence_windows_by_ordinals_physical(
                    &normalized,
                    window_len,
                    reverse_complement.as_deref(),
                )
                .map_err(map_err)?;
            Ok((
                batch.packed_bases,
                batch.ambiguity,
                bools_as_bytes(batch.valid),
                permutation_as_bytes(batch.physical_to_input),
            ))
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

    /// Return many sequence slices `(ordinal, start, end)` using the
    /// reusable parallel session for current-format files.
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
        let read_session = self.inner.read_session.clone();
        py.detach(|| {
            if let Some(read_session) = read_session {
                return lock_read_session(&read_session)?
                    .get_sequence_slices_by_ordinals_parallel(
                        &normalized,
                        threads,
                    )
                    .map_err(map_err);
            }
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

    /// Return grouped fixed-width windows using the reusable parallel
    /// session for current-format files.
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
        let read_session = self.inner.read_session.clone();
        py.detach(|| {
            if let Some(read_session) = read_session {
                let mut windows = Vec::new();
                let mut mappings = Vec::with_capacity(normalized.len());
                for request in &normalized {
                    let mut request_mappings =
                        Vec::with_capacity(request.starts.len());
                    for &start in &request.starts {
                        let Some(end) = start.checked_add(request.k) else {
                            request_mappings.push(None);
                            continue;
                        };
                        request_mappings.push(Some(windows.len()));
                        windows.push(OrdinalSequenceSliceRequest {
                            ordinal: request.ordinal,
                            start,
                            end,
                        });
                    }
                    mappings.push(request_mappings);
                }

                let mut decoded = lock_read_session(&read_session)?
                    .get_sequence_slices_by_ordinals_parallel(
                        &windows,
                        threads,
                    )
                    .map_err(map_err)?;
                let mut output = Vec::with_capacity(normalized.len());
                for (request, request_mappings) in
                    normalized.iter().zip(mappings)
                {
                    let mut kmers = Vec::with_capacity(request.starts.len());
                    for maybe_window in request_mappings {
                        let Some(window) = maybe_window else {
                            kmers.push(None);
                            continue;
                        };
                        kmers.push(decoded[window].take().filter(|bytes| {
                            bytes.len() == request.k as usize
                        }));
                    }
                    output.push(kmers);
                }
                return Ok(output);
            }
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

    /// Return sequence + metadata for many 0-based indices.
    ///
    /// Results preserve the order of `indices` and include `None` for
    /// indices that are out of range.
    pub fn get_sequence_records_by_index(
        &self,
        py: Python<'_>,
        indices: Vec<usize>,
    ) -> PyResult<
        Vec<
            Option<(
                Option<Vec<u8>>,
                Option<Vec<u8>>,
                Option<Vec<u8>>,
                Option<Vec<u8>>,
            )>,
        >,
    >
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
            sfasta
                .get_sequence_by_ordinals(&ordinals)
                .map(|sequences| {
                    sequences
                        .into_iter()
                        .map(|sequence| {
                            sequence.map(|seq| {
                                (
                                    optional_bytes_to_vec(seq.id),
                                    optional_bytes_to_vec(seq.header),
                                    optional_bytes_to_vec(seq.sequence),
                                    optional_bytes_to_vec(seq.scores),
                                )
                            })
                        })
                        .collect()
                })
                .map_err(map_err)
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
