use super::{
    OrdinalSequenceSliceRequest, Sequence, SequenceSliceRequest, Sfasta,
    SfastaParser, deduplicate_id_inputs, id_batch_threads,
    scatter_cloned_results,
};
use futures::executor::block_on;
use std::{
    collections::HashMap,
    fs::File,
    future::ready,
    io::{self, BufReader, Read, Seek, SeekFrom},
};

pub(super) fn read_records<I: AsRef<str>>(
    filename: &str,
    ids: &[I],
    threads: usize,
    async_mode: bool,
) -> Result<Vec<Option<Sequence>>, String>
{
    with_unique_ids(ids, |ids| {
        let threads = id_batch_threads(ids.len(), threads);
        if threads == 1 {
            return LegacyReader::open(filename)?.records(ids, async_mode);
        }
        std::thread::scope(|scope| {
            let workers = ids
                .chunks(ids.len().div_ceil(threads))
                .map(|chunk| {
                    scope.spawn(move || {
                        LegacyReader::open(filename)?.records(chunk, async_mode)
                    })
                })
                .collect::<Vec<_>>();
            let mut output = Vec::with_capacity(ids.len());
            let mut failure = None;
            for worker in workers {
                match worker.join() {
                    Ok(Ok(records)) => output.extend(records),
                    Ok(Err(error)) => {
                        failure.get_or_insert(error);
                    }
                    Err(_) => {
                        failure.get_or_insert_with(|| {
                            "faidx worker panicked".to_string()
                        });
                    }
                }
            }
            failure.map_or(Ok(output), Err)
        })
    })
}

pub(super) fn read_bytes<I: AsRef<str>>(
    filename: &str,
    ids: &[I],
    threads: usize,
    async_mode: bool,
) -> Result<Vec<Option<Vec<u8>>>, String>
{
    with_unique_ids(ids, |ids| {
        let threads = id_batch_threads(ids.len(), threads);
        if threads == 1 {
            return LegacyReader::open(filename)?.bytes(ids, async_mode);
        }
        let requests = ids
            .iter()
            .map(|id| SequenceSliceRequest {
                id,
                start: 0,
                end: u32::MAX,
            })
            .collect::<Vec<_>>();
        read_windows(filename, &requests, threads, async_mode)
    })
}

pub(super) fn read_windows(
    filename: &str,
    requests: &[SequenceSliceRequest<'_>],
    threads: usize,
    async_mode: bool,
) -> Result<Vec<Option<Vec<u8>>>, String>
{
    let threads = id_batch_threads(requests.len(), threads);
    let mut reader = LegacyReader::open(filename)?;
    let ids = requests
        .iter()
        .map(|request| request.id)
        .collect::<Vec<_>>();
    let ordinals = if threads == 1 {
        reader.ordinals(&ids, async_mode)?
    } else {
        with_unique_ids(&ids, |ids| reader.ordinals(ids, async_mode))?
    };

    let mut indices = Vec::new();
    let mut windows = Vec::new();
    for (index, (request, ordinal)) in requests.iter().zip(ordinals).enumerate()
    {
        if let Some(ordinal) = ordinal {
            indices.push(index);
            windows.push(OrdinalSequenceSliceRequest {
                ordinal,
                start: request.start,
                end: request.end,
            });
        }
    }
    let results = if threads == 1 {
        reader
            .archive
            .get_sequence_slices_by_ordinals(&windows)
            .map_err(|why| why.to_string())?
    } else {
        drop(reader);
        SfastaParser::get_sequence_slices_by_ordinals_parallel(
            filename, &windows, threads,
        )?
    };

    let mut output = vec![None; requests.len()];
    for (index, sequence) in indices.into_iter().zip(results) {
        output[index] = sequence;
    }
    Ok(output)
}

fn with_unique_ids<I: AsRef<str>, T: Clone>(
    ids: &[I],
    fetch: impl FnOnce(&[&str]) -> Result<Vec<Option<T>>, String>,
) -> Result<Vec<Option<T>>, String>
{
    if let Some((unique, scatter)) = deduplicate_id_inputs(ids) {
        return fetch(&unique)
            .map(|rows| scatter_cloned_results(&rows, &scatter));
    }
    let ids = ids.iter().map(AsRef::as_ref).collect::<Vec<_>>();
    fetch(&ids)
}

struct LegacyReader
{
    archive: Sfasta<'static>,
    file: File,
}

impl LegacyReader
{
    fn open(filename: &str) -> Result<Self, String>
    {
        let file = File::open(filename)
            .map_err(|why| format!("Unable to open file {filename}: {why}"))?;
        #[cfg(unix)]
        super::advise_file(
            &file,
            nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
            filename,
        );
        let input = BufReader::new(file.try_clone().map_err(|why| {
            format!("Unable to duplicate file descriptor for {filename}: {why}")
        })?);
        let archive = SfastaParser::open_from_buffer(input)?;
        if archive.record_groups.is_some() {
            return Err(
                "legacy ID coordinator opened a record-group file".to_string()
            );
        }
        Ok(Self { archive, file })
    }

    fn page_reader(&self) -> Result<IndexPages, String>
    {
        let page_ranges = self
            .archive
            .id_index_pages()
            .ok_or_else(|| {
                "ID index pages unavailable for async mode".to_string()
            })?
            .into_iter()
            .map(|(page, offset, size)| (page, (offset, size)))
            .collect();
        let file = self.file.try_clone().map_err(|why| {
            format!(
                "Unable to duplicate file descriptor for async lookup: {why}"
            )
        })?;
        Ok(IndexPages { file, page_ranges })
    }

    fn ordinals(
        &mut self,
        ids: &[&str],
        async_mode: bool,
    ) -> Result<Vec<Option<u32>>, String>
    {
        if async_mode {
            let mut pages = self.page_reader()?;
            block_on(
                self.archive.lookup_ordinals_async(ids, &mut |id| {
                    ready(pages.fetch(id))
                }),
            )
        } else {
            self.archive.lookup_ordinals(ids)
        }
        .map_err(|why| why.to_string())
    }

    fn records(
        &mut self,
        ids: &[&str],
        async_mode: bool,
    ) -> Result<Vec<Option<Sequence>>, String>
    {
        if async_mode {
            let mut pages = self.page_reader()?;
            block_on(self.archive.get_sequence_by_ids_async(ids, &mut |id| {
                ready(pages.fetch(id))
            }))
        } else {
            self.archive.get_sequence_by_ids(ids)
        }
        .map_err(|why| why.to_string())
    }

    fn bytes(
        &mut self,
        ids: &[&str],
        async_mode: bool,
    ) -> Result<Vec<Option<Vec<u8>>>, String>
    {
        if async_mode {
            let mut pages = self.page_reader()?;
            block_on(
                self.archive
                    .get_sequence_bytes_by_ids_async(ids, &mut |id| {
                        ready(pages.fetch(id))
                    }),
            )
        } else {
            self.archive.get_sequence_bytes_by_ids(ids)
        }
        .map_err(|why| why.to_string())
    }
}

struct IndexPages
{
    file: File,
    page_ranges: HashMap<u64, (u64, usize)>,
}

impl IndexPages
{
    fn fetch(&mut self, id: u64) -> io::Result<Vec<u8>>
    {
        let &(offset, len) = self.page_ranges.get(&id).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Unknown index page")
        })?;
        let mut bytes = vec![0u8; len];
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read_exact(&mut bytes)?;
        Ok(bytes)
    }
}
