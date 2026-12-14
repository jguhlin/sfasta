use std::{
    collections::VecDeque,
    fs::File,
    io::{BufReader, Write},
};

use crossbeam::channel::{Receiver, Sender, bounded};
use libsfasta::{
    prelude::{Sfasta, SfastaParser},
    record_group::RecordGroupStore,
};

#[cfg(unix)]
use crate::advise_file;
use crate::{CliResult, inspect_incompatible_sfasta_profile};

#[derive(clap::Args)]
pub(crate) struct ViewArgs
{
    input: String,
    /// Wrap FASTA sequence output at this many bases per line.
    #[clap(long, default_value_t = 80)]
    line_length: usize,
    /// Emit sequence on a single line without wrapping.
    #[clap(long)]
    no_wrap: bool,
    /// Emit FASTQ instead of FASTA. Requires quality scores.
    #[clap(long)]
    fastq: bool,
    /// Worker threads for linear export.
    #[clap(short, long, default_value_t = 1)]
    threads: usize,
    /// Reject files using unknown compression profiles
    #[clap(long)]
    strict: bool,
}

const PARALLEL_VIEW_RECORDS_PER_JOB: usize = 8192;
const PARALLEL_VIEW_OUTPUT_CHUNK_BYTES: usize = 1 << 20;
const PARALLEL_VIEW_BUFFERED_CHUNKS_PER_JOB: usize = 4;

#[derive(Clone, Copy)]
enum ViewOutputFormat
{
    Fasta
    {
        line_length: usize,
    },
    Fastq,
}

enum ViewOutputPacket
{
    Data(Vec<u8>),
    Done(Result<(), String>),
}

#[derive(Clone)]
enum ViewRange
{
    Records
    {
        start: usize, end: usize
    },
    FastaBases
    {
        ordinal: u32,
        bases: std::ops::Range<u32>,
    },
}

struct ViewJob
{
    range: ViewRange,
    output: Sender<ViewOutputPacket>,
}

struct ChunkedViewWriter
{
    output: Sender<ViewOutputPacket>,
    pending: Vec<u8>,
}

impl ChunkedViewWriter
{
    fn new(output: Sender<ViewOutputPacket>) -> Self
    {
        Self {
            output,
            pending: Vec::with_capacity(PARALLEL_VIEW_OUTPUT_CHUNK_BYTES),
        }
    }

    fn send(&self, chunk: Vec<u8>) -> std::io::Result<()>
    {
        self.output
            .send(ViewOutputPacket::Data(chunk))
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "parallel view output receiver closed",
                )
            })
    }

    fn finish(mut self, result: Result<(), String>)
    {
        let result = match result {
            Ok(()) => self.flush().map_err(|reason| {
                format!("Unable to buffer view output: {reason}")
            }),
            Err(reason) => Err(reason),
        };
        let _ = self.output.send(ViewOutputPacket::Done(result));
    }
}

impl Write for ChunkedViewWriter
{
    fn write(&mut self, mut buf: &[u8]) -> std::io::Result<usize>
    {
        let input_len = buf.len();
        if !self.pending.is_empty() {
            let take = buf
                .len()
                .min(PARALLEL_VIEW_OUTPUT_CHUNK_BYTES - self.pending.len());
            self.pending.extend_from_slice(&buf[..take]);
            buf = &buf[take..];
            if self.pending.len() == PARALLEL_VIEW_OUTPUT_CHUNK_BYTES {
                let chunk = std::mem::replace(
                    &mut self.pending,
                    Vec::with_capacity(PARALLEL_VIEW_OUTPUT_CHUNK_BYTES),
                );
                self.send(chunk)?;
            }
        }

        while buf.len() >= PARALLEL_VIEW_OUTPUT_CHUNK_BYTES {
            self.send(buf[..PARALLEL_VIEW_OUTPUT_CHUNK_BYTES].to_vec())?;
            buf = &buf[PARALLEL_VIEW_OUTPUT_CHUNK_BYTES..];
        }
        self.pending.extend_from_slice(buf);
        Ok(input_len)
    }

    fn flush(&mut self) -> std::io::Result<()>
    {
        if !self.pending.is_empty() {
            let chunk = std::mem::replace(
                &mut self.pending,
                Vec::with_capacity(PARALLEL_VIEW_OUTPUT_CHUNK_BYTES),
            );
            self.send(chunk)?;
        }
        Ok(())
    }
}

fn parallel_view_worker(
    input: String,
    jobs: Receiver<ViewJob>,
    ready: Sender<Result<(), String>>,
    format: ViewOutputFormat,
    record_groups: Option<RecordGroupStore>,
)
{
    enum ViewReader
    {
        Parsed(Sfasta<'static>),
        RecordGroups
        {
            input: BufReader<File>,
            store: RecordGroupStore,
        },
    }

    let local = (|| -> Result<ViewReader, String> {
        let file = File::open(&input)
            .map_err(|reason| format!("Unable to open file: {reason}"))?;
        #[cfg(unix)]
        advise_file(
            &file,
            nix::fcntl::PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
            &input,
        );

        if let Some(store) = record_groups {
            Ok(ViewReader::RecordGroups {
                input: BufReader::new(file),
                store,
            })
        } else {
            SfastaParser::open_from_buffer(BufReader::new(file))
                .map(ViewReader::Parsed)
                .map_err(|reason| reason.to_string())
        }
    })();

    let mut local = match local {
        Ok(local) => {
            if ready.send(Ok(())).is_err() {
                return;
            }
            local
        }
        Err(reason) => {
            let _ = ready.send(Err(reason));
            return;
        }
    };

    drop(ready);
    for job in jobs {
        let mut writer = ChunkedViewWriter::new(job.output);
        let result = match (job.range, &mut local, format) {
            (
                ViewRange::Records { start, end },
                ViewReader::Parsed(local),
                ViewOutputFormat::Fasta { line_length },
            ) => local
                .write_fasta_range(&mut writer, start, end, line_length)
                .map_err(|reason| reason.to_string()),
            (
                ViewRange::Records { start, end },
                ViewReader::Parsed(local),
                ViewOutputFormat::Fastq,
            ) => local
                .write_fastq_range(&mut writer, start, end)
                .map_err(|reason| reason.to_string()),
            (
                ViewRange::Records { start, end },
                ViewReader::RecordGroups { input, store },
                ViewOutputFormat::Fasta { line_length },
            ) => store
                .write_fasta_range(input, &mut writer, start, end, line_length)
                .map_err(|reason| reason.to_string()),
            (
                ViewRange::Records { start, end },
                ViewReader::RecordGroups { input, store },
                ViewOutputFormat::Fastq,
            ) => store
                .write_fastq_range(input, &mut writer, start, end)
                .map_err(|reason| reason.to_string()),
            (
                ViewRange::FastaBases { ordinal, bases },
                ViewReader::RecordGroups { input, store },
                ViewOutputFormat::Fasta { line_length },
            ) => store
                .write_fasta_record_fragment(
                    input,
                    &mut writer,
                    ordinal,
                    bases,
                    line_length,
                )
                .map_err(|reason| reason.to_string()),
            (ViewRange::FastaBases { .. }, _, _) => {
                Err("FASTA fragments require a record-group FASTA export"
                    .to_owned())
            }
        };
        writer.finish(result);
    }
}

fn stream_view_job<W>(
    output: &Receiver<ViewOutputPacket>,
    writer: &mut W,
) -> Result<(), String>
where
    W: Write,
{
    loop {
        match output.recv() {
            Ok(ViewOutputPacket::Data(chunk)) => {
                writer.write_all(&chunk).map_err(|reason| {
                    format!("Unable to stream view output: {reason}")
                })?;
            }
            Ok(ViewOutputPacket::Done(result)) => return result,
            Err(_) => {
                return Err(
                    "Parallel view worker stopped before completing its job"
                        .to_string(),
                );
            }
        }
    }
}

fn write_view_parallel(
    input: &str,
    writer: &mut impl Write,
    ranges: Vec<ViewRange>,
    threads: usize,
    format: ViewOutputFormat,
    record_groups: Option<&RecordGroupStore>,
) -> CliResult
{
    if ranges.is_empty() {
        return Ok(());
    }

    let threads = threads.max(1).min(ranges.len());
    let (jobs_tx, jobs_rx) = bounded(threads);
    let (ready_tx, ready_rx) = bounded(threads);
    let mut handles = Vec::with_capacity(threads);
    let startup = (|| {
        for _ in 0..threads {
            let input = input.to_string();
            let jobs = jobs_rx.clone();
            let ready = ready_tx.clone();
            let record_groups =
                record_groups.map(RecordGroupStore::fresh_worker);
            let handle = std::thread::Builder::new()
                .spawn(move || {
                    parallel_view_worker(
                        input,
                        jobs,
                        ready,
                        format,
                        record_groups,
                    );
                })
                .map_err(|reason| {
                    format!("Unable to start view worker: {reason}")
                })?;
            handles.push(handle);
        }
        Ok(())
    })();
    drop(jobs_rx);
    drop(ready_tx);

    let mut result = startup
        .and_then(|()| wait_for_view_workers(&ready_rx, threads))
        .and_then(|()| stream_view_jobs(&jobs_tx, writer, ranges, threads));

    // Dropping the output receivers inside stream_view_jobs wakes
    // workers waiting on backpressure before we close the work queue.
    drop(jobs_tx);
    for handle in handles {
        if handle.join().is_err() && result.is_ok() {
            result = Err("Parallel view worker panicked".to_string());
        }
    }
    result
}

fn wait_for_view_workers(
    ready: &Receiver<CliResult>,
    threads: usize,
) -> CliResult
{
    for _ in 0..threads {
        let result = ready
            .recv()
            .map_err(|_| "View worker stopped during startup".to_string())?;
        result.map_err(|reason| {
            format!("Unable to start view worker: {reason}")
        })?;
    }
    Ok(())
}

fn queue_view_job(
    jobs: &Sender<ViewJob>,
    range: ViewRange,
) -> CliResult<Receiver<ViewOutputPacket>>
{
    let (output, receiver) = bounded(PARALLEL_VIEW_BUFFERED_CHUNKS_PER_JOB);
    jobs.send(ViewJob { range, output })
        .map_err(|_| "All parallel view workers stopped".to_string())?;
    Ok(receiver)
}

fn stream_view_jobs(
    jobs: &Sender<ViewJob>,
    writer: &mut impl Write,
    ranges: Vec<ViewRange>,
    threads: usize,
) -> CliResult
{
    let mut ranges = ranges.into_iter();
    let mut pending = VecDeque::with_capacity(threads);
    for range in ranges.by_ref().take(threads) {
        pending.push_back(queue_view_job(jobs, range)?);
    }

    while let Some(output) = pending.pop_front() {
        stream_view_job(&output, writer)?;
        if let Some(range) = ranges.next() {
            pending.push_back(queue_view_job(jobs, range)?);
        }
    }
    Ok(())
}

fn fixed_view_ordinal_ranges(total: usize) -> Vec<ViewRange>
{
    (0..total)
        .step_by(PARALLEL_VIEW_RECORDS_PER_JOB)
        .map(|start| ViewRange::Records {
            start,
            end: start
                .saturating_add(PARALLEL_VIEW_RECORDS_PER_JOB)
                .min(total),
        })
        .collect()
}

fn coalesce_view_group_ranges(
    groups: impl Iterator<Item = (std::ops::Range<usize>, u32)>,
    format: ViewOutputFormat,
) -> Vec<ViewRange>
{
    // Use approximately one worker queue of sequence data per job.
    const BASES_PER_JOB: u32 = 4 * 1024 * 1024;
    let mut jobs = Vec::new();
    let mut start = 0;
    let mut end = 0;
    let mut bases = 0u32;
    for (group, sequence_bytes) in groups {
        debug_assert_eq!(group.start, end);
        if matches!(format, ViewOutputFormat::Fasta { .. })
            && group.len() == 1
            && sequence_bytes > BASES_PER_JOB
        {
            if start < end {
                jobs.push(ViewRange::Records { start, end });
            }
            for offset in (0..sequence_bytes).step_by(BASES_PER_JOB as usize) {
                jobs.push(ViewRange::FastaBases {
                    ordinal: group.start as u32,
                    bases: offset
                        ..offset
                            .saturating_add(BASES_PER_JOB)
                            .min(sequence_bytes),
                });
            }
            end = group.end;
            start = end;
            bases = 0;
            continue;
        }
        end = group.end;
        bases = bases.saturating_add(sequence_bytes);
        if bases >= BASES_PER_JOB
            || end - start >= PARALLEL_VIEW_RECORDS_PER_JOB
        {
            jobs.push(ViewRange::Records { start, end });
            start = end;
            bases = 0;
        }
    }
    if start < end {
        jobs.push(ViewRange::Records { start, end });
    }
    jobs
}

pub(crate) fn run(args: ViewArgs) -> CliResult
{
    let ViewArgs {
        input,
        line_length,
        no_wrap,
        fastq,
        threads,
        strict,
    } = args;
    inspect_incompatible_sfasta_profile(&input, strict)?;
    let sfasta_filename = input.as_str();

    let in_buf = File::open(sfasta_filename)
        .map_err(|reason| format!("Unable to open file: {reason}"))?;

    #[cfg(unix)]
    advise_file(
        &in_buf,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
        sfasta_filename,
    );

    let mut sfasta = SfastaParser::open_from_buffer(BufReader::new(in_buf))
        .map_err(|reason| format!("Unable to open sfasta: {reason}"))?;

    if sfasta.seqlocs.is_none() && sfasta.record_groups.is_none() {
        return Err("File is empty or corrupt".to_string());
    }

    let line_length = if no_wrap { usize::MAX } else { line_length };
    if line_length == 0 {
        return Err("--line-length must be greater than 0".to_string());
    }

    let stdout = std::io::stdout().lock();
    let mut stdout = std::io::BufWriter::new(stdout);
    let total = sfasta.sequence_count();
    let format = if fastq {
        ViewOutputFormat::Fastq
    } else {
        ViewOutputFormat::Fasta { line_length }
    };
    let parallel_ranges = if threads > 1 {
        if let Some(record_groups) = sfasta.record_groups.as_ref() {
            coalesce_view_group_ranges(
                record_groups.group_ranges_with_sequence_bytes(),
                format,
            )
        } else {
            fixed_view_ordinal_ranges(total)
        }
    } else {
        Vec::new()
    };
    if parallel_ranges.len() > 1 {
        let record_groups = sfasta.record_groups.take();
        drop(sfasta);
        write_view_parallel(
            &input,
            &mut stdout,
            parallel_ranges,
            threads,
            format,
            record_groups.as_ref(),
        )?;
    } else {
        match format {
            ViewOutputFormat::Fastq => {
                sfasta.write_fastq(&mut stdout).map_err(|reason| {
                    format!("Unable to stream FASTQ output: {reason}")
                })?
            }
            ViewOutputFormat::Fasta { line_length } => {
                sfasta.write_fasta(&mut stdout, line_length).map_err(
                    |reason| format!("Unable to stream FASTA output: {reason}"),
                )?
            }
        }
    }

    stdout
        .flush()
        .map_err(|reason| format!("Unable to flush stdout buffer: {reason}"))?;
    Ok(())
}

#[cfg(test)]
mod tests
{
    use super::*;
    use std::{io, path::Path, time::Duration};

    const WORKER_TIMEOUT: Duration = Duration::from_secs(5);

    fn legacy_archive() -> String
    {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../libsfasta/test_data/test_sequence_conversion.sfasta")
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn idle_view_worker_releases_its_startup_sender()
    {
        let (jobs_tx, jobs_rx) = bounded(1);
        let (ready_tx, ready_rx) = bounded(1);
        let worker = std::thread::spawn(move || {
            parallel_view_worker(
                legacy_archive(),
                jobs_rx,
                ready_tx,
                ViewOutputFormat::Fasta { line_length: 80 },
                None,
            );
        });
        assert_eq!(ready_rx.recv_timeout(WORKER_TIMEOUT).unwrap(), Ok(()));
        let after_startup = ready_rx.recv_timeout(WORKER_TIMEOUT);
        drop(jobs_tx);
        worker.join().unwrap();
        assert_eq!(
            after_startup,
            Err(crossbeam::channel::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn parallel_view_joins_workers_after_startup_and_output_errors()
    {
        struct FailedOutput;

        impl Write for FailedOutput
        {
            fn write(&mut self, _: &[u8]) -> io::Result<usize>
            {
                Err(io::Error::other("injected write failure"))
            }

            fn flush(&mut self) -> io::Result<()>
            {
                Ok(())
            }
        }

        let (done_tx, done_rx) = bounded(1);
        let runner = std::thread::spawn(move || {
            let format = ViewOutputFormat::Fasta { line_length: 80 };
            let ranges = [(0, 3), (3, 6), (6, 10)].map(|(start, end)| ViewRange::Records { start, end }).to_vec();
            let missing = format!("{}/missing", legacy_archive());
            let startup = write_view_parallel(
                &missing,
                &mut Vec::new(),
                ranges.clone(),
                2,
                format,
                None,
            );
            let output = write_view_parallel(
                &legacy_archive(),
                &mut FailedOutput,
                ranges,
                2,
                format,
                None,
            );
            done_tx.send((startup, output)).unwrap();
        });
        let (startup, output) = done_rx
            .recv_timeout(WORKER_TIMEOUT)
            .expect("parallel view did not shut down");
        runner.join().unwrap();
        assert!(
            startup
                .unwrap_err()
                .starts_with("Unable to start view worker:")
        );
        assert_eq!(
            output.unwrap_err(),
            "Unable to stream view output: injected write failure"
        );
    }
}

#[test]
fn chromosome_jobs_cover_each_base_and_keep_fastq_records_whole()
{
    let block = 4 * 1024 * 1024;
    let groups = [(0..3, 27), (3..4, 2 * block + 1), (4..6, 80)];
    let jobs = coalesce_view_group_ranges(
        groups.clone().into_iter(),
        ViewOutputFormat::Fasta { line_length: 80 },
    );
    assert!(matches!(
        jobs.as_slice(),
        [
            ViewRange::Records { start: 0, end: 3 },
            ViewRange::FastaBases { ordinal: 3, bases: a },
            ViewRange::FastaBases { ordinal: 3, bases: b },
            ViewRange::FastaBases { ordinal: 3, bases: c },
            ViewRange::Records { start: 4, end: 6 },
        ] if a == &(0..block) && b == &(block..2 * block)
            && c == &(2 * block..2 * block + 1)
    ));
    assert!(matches!(
        coalesce_view_group_ranges(groups.into_iter(), ViewOutputFormat::Fastq).as_slice(),
        [ViewRange::Records { start: 0, end: 4 }, ViewRange::Records { start: 4, end: 6 }]
    ));
}
