use std::{
    collections::VecDeque,
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
};

use clap::ValueEnum;
use libsfasta::prelude::{Sequence, SfastaParser, SfastaReadSession};

use crate::{CliResult, inspect_incompatible_sfasta_profile};

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
enum RandomIoBackend
{
    /// Choose buffered I/O for tiny one-shot queries and positional
    /// reads for parallel or streamed record-group queries.
    #[default]
    Auto,
    /// Ordinary buffered reads; portable, but streamed batches do not
    /// retain a shared record-group session.
    Buffered,
    /// Persistent positional reads over one opened file identity.
    Pread,
    /// Persistent read-only memory map with normal OS advice.
    Mmap,
    /// Persistent read-only memory map with random-access advice.
    MmapRandom,
}

#[derive(clap::Args)]
pub(crate) struct FaidxArgs
{
    input: String,
    /// IDs to query (space-separated). Omit to load from
    /// --ids-file or --stdin.
    ids: Vec<String>,
    #[clap(long = "async")]
    /// Use the legacy paged-index async path. Current
    /// record-group files already use grouped parallel
    /// reads.
    async_mode: bool,
    /// Read query IDs from a UTF-8 text file (one or more IDs per
    /// line).
    #[clap(long)]
    ids_file: Option<String>,
    /// Read query IDs from stdin (one or more IDs per line).
    #[clap(long)]
    stdin: bool,
    #[clap(short, long, default_value_t = 1)]
    threads: usize,
    /// Random-read backend for current record-group files.
    #[clap(long, value_enum, default_value_t = RandomIoBackend::Auto)]
    io_backend: RandomIoBackend,
    /// Wrap FASTA sequence output at this many bases per line.
    #[clap(long, default_value_t = 60)]
    line_length: usize,
    /// Emit sequence on a single line without wrapping.
    #[clap(long)]
    no_wrap: bool,
    /// Reject files using unknown compression profiles
    #[clap(long)]
    strict: bool,
}

const DEFAULT_FAIDX_QUERY_BATCH_SIZE: usize = 4096;

struct QueryBatchReader<R>
where
    R: Read,
{
    reader: BufReader<R>,
    pending: VecDeque<String>,
    line: String,
}

impl<R: Read> QueryBatchReader<R>
{
    fn new(reader: R) -> Self
    {
        Self {
            reader: BufReader::new(reader),
            pending: VecDeque::new(),
            line: String::new(),
        }
    }

    fn next_batch(
        &mut self,
        batch_size: usize,
    ) -> std::io::Result<Option<Vec<String>>>
    {
        let mut batch = Vec::with_capacity(batch_size);
        while batch.len() < batch_size {
            while let Some(item) = self.pending.pop_front() {
                batch.push(item);
                if batch.len() >= batch_size {
                    return Ok(Some(batch));
                }
            }

            self.line.clear();
            let bytes = self.reader.read_line(&mut self.line)?;
            if bytes == 0 {
                return if batch.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(batch))
                };
            }

            self.pending.extend(
                self.line
                    .split_whitespace()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToString::to_string),
            );
        }

        Ok(Some(batch))
    }
}

pub(crate) fn run(args: FaidxArgs) -> CliResult
{
    run_with_output(&args, &mut io::stdout().lock())
}

fn run_with_output(args: &FaidxArgs, output: &mut impl Write) -> CliResult
{
    inspect_incompatible_sfasta_profile(&args.input, args.strict)?;
    let mut queries = FaidxQueries::open(args)?;
    queries.write_batch(&args.ids, output)?;

    if let Some(path) = &args.ids_file {
        let file = File::open(path).map_err(|reason| {
            format!("Unable to open ID file {path}: {reason}")
        })?;
        queries.write_stream(file, output, &format!("ID file {path}"))?;
    }
    if args.stdin {
        queries.write_stream(io::stdin().lock(), output, "IDs from stdin")?;
    }

    queries.finish(output)
}

struct FaidxQueries<'a>
{
    args: &'a FaidxArgs,
    line_length: usize,
    session: Option<SfastaReadSession>,
    total: usize,
    missing: usize,
}

impl<'a> FaidxQueries<'a>
{
    fn open(args: &'a FaidxArgs) -> CliResult<Self>
    {
        let line_length = if args.no_wrap {
            usize::MAX
        } else {
            args.line_length
        };
        if line_length == 0 {
            return Err("--line-length must be greater than 0".to_string());
        }

        let auto_session = args.threads > 1
            || args.ids_file.is_some()
            || args.stdin
            || args.ids.len() >= DEFAULT_FAIDX_QUERY_BATCH_SIZE;
        let session = match args.io_backend {
            RandomIoBackend::Auto if auto_session => {
                SfastaReadSession::try_open_pread(&args.input)?
            }
            RandomIoBackend::Auto | RandomIoBackend::Buffered => None,
            RandomIoBackend::Pread => {
                SfastaReadSession::try_open_pread(&args.input)?
            }
            RandomIoBackend::Mmap => {
                SfastaReadSession::try_open_mmap(&args.input)?
            }
            RandomIoBackend::MmapRandom => {
                SfastaReadSession::try_open_mmap_random(&args.input)?
            }
        };

        Ok(Self {
            args,
            line_length,
            session,
            total: 0,
            missing: 0,
        })
    }

    fn write_stream(
        &mut self,
        input: impl Read,
        output: &mut impl Write,
        source: &str,
    ) -> CliResult
    {
        let mut reader = QueryBatchReader::new(input);
        while let Some(batch) = reader
            .next_batch(DEFAULT_FAIDX_QUERY_BATCH_SIZE)
            .map_err(|reason| format!("Unable to read {source}: {reason}"))?
        {
            self.write_batch(&batch, output).map_err(|reason| {
                format!("Unable to process query batch: {reason}")
            })?;
        }
        Ok(())
    }

    fn write_batch(
        &mut self,
        ids: &[String],
        output: &mut impl Write,
    ) -> CliResult
    {
        if ids.is_empty() {
            return Ok(());
        }
        self.total += ids.len();
        let sequences = if let Some(session) = &mut self.session {
            session.get_sequence_by_ids_parallel(ids, self.args.threads)
        } else {
            SfastaParser::get_sequence_by_ids_parallel(
                &self.args.input,
                ids,
                self.args.threads,
                self.args.async_mode,
            )
        }
        .map_err(|why| format!("Unable to execute faidx: {why}"))?;

        for (id, sequence) in ids.iter().zip(&sequences) {
            let Some(sequence) = sequence else {
                eprintln!("warning: ID not found: {id}");
                self.missing += 1;
                continue;
            };
            let record = format_faidx_record(id, sequence, self.line_length);
            output.write_all(record.as_bytes()).map_err(|why| {
                format!("Unable to write FASTA output: {why}")
            })?;
        }
        Ok(())
    }

    fn finish(self, output: &mut impl Write) -> CliResult
    {
        if self.total == 0 {
            let message = if self.args.ids_file.is_none() && !self.args.stdin {
                "Unable to collect query IDs: No query IDs provided"
            } else {
                "No query IDs provided"
            };
            return Err(message.to_string());
        }
        if self.missing > 0 {
            eprintln!(
                "warning: {} / {} IDs not found",
                self.missing, self.total
            );
        }
        output
            .flush()
            .map_err(|why| format!("Unable to flush FASTA output: {why}"))
    }
}

fn format_faidx_record(
    query: &str,
    sequence: &Sequence,
    line_length: usize,
) -> String
{
    let mut out = String::new();
    let header = sequence.header.as_ref().map_or_else(String::new, |header| {
        format!(" {}", String::from_utf8_lossy(header))
    });

    out.push('>');
    out.push_str(query);
    out.push_str(&header);
    out.push('\n');
    if let Some(sequence) = &sequence.sequence {
        if line_length == usize::MAX {
            out.push_str(&String::from_utf8_lossy(sequence));
        } else {
            let iter = sequence.chunks_exact(line_length);
            let remainder = iter.remainder();
            iter.for_each(|chunk| {
                out.push_str(&String::from_utf8_lossy(chunk));
                out.push('\n');
            });
            out.push_str(&String::from_utf8_lossy(remainder));
        }
        out.push('\n');
    } else {
        out.push('\n');
    }

    out
}

#[cfg(test)]
mod tests
{
    use super::*;

    #[test]
    fn reports_final_stdout_flush_failure()
    {
        struct FlushFailure(Vec<u8>);

        impl Write for FlushFailure
        {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize>
            {
                self.0.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()>
            {
                Err(io::Error::other("failed flush"))
            }
        }

        let input = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../libsfasta/test_data/test_sequence_conversion.sfasta");
        let args = FaidxArgs {
            input: input.to_string_lossy().into_owned(),
            ids: vec!["test3".to_string()],
            async_mode: false,
            ids_file: None,
            stdin: false,
            threads: 1,
            io_backend: RandomIoBackend::Auto,
            line_length: 60,
            no_wrap: false,
            strict: false,
        };
        let mut output = FlushFailure(Vec::new());
        let error = run_with_output(&args, &mut output).unwrap_err();
        assert_eq!(error, "Unable to flush FASTA output: failed flush");
        assert!(output.0.starts_with(b">test3"));
    }
}
