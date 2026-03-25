//! # I/O Worker
//!
//! This holds the output buffer, must finish and destroy to have
//! access to it again.

use std::{
    io::{Seek, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    thread::JoinHandle,
};

use flume::{Receiver, Sender};

use crate::libcompression::*;

pub struct Worker<W: Write + Seek + Send + Seek + 'static>
{
    queue: Option<Arc<Sender<OutputBlock>>>,
    receiver_queue: Option<Receiver<OutputBlock>>,
    handle: Option<JoinHandle<()>>,
    shutdown_flag: Arc<AtomicBool>,
    buffer_size: usize,

    // Where to write
    output_buffer: Arc<Mutex<Box<W>>>,
}

impl<W: Write + Seek + Send + Sync + Seek> Worker<W>
{
    pub fn into_inner(self) -> Box<W>
    {
        let mut this = self;
        this.shutdown_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = this.handle.take() {
            handle.join().unwrap_or_else(|_| {
                panic!("Failed to join output worker thread");
            });
        }

        match Arc::try_unwrap(this.output_buffer) {
            Ok(output_buffer) => output_buffer.into_inner().unwrap(),
            Err(_) => panic!("Could not unwrap output buffer"),
        }
    }

    pub fn new(output_buffer: Arc<Mutex<Box<W>>>) -> Self
    {
        Self {
            queue: None,
            receiver_queue: None,
            handle: None,
            output_buffer,
            buffer_size: 1024,
            shutdown_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_buffer_size(mut self, buffer_size: usize) -> Self
    {
        self.buffer_size = buffer_size;
        self
    }

    pub fn buffer_size(&self) -> usize
    {
        self.buffer_size
    }

    /// Starts the worker thread.
    pub fn start(&mut self)
    {
        let (tx, rx) = flume::bounded(self.buffer_size);
        let queue = Arc::new(tx);
        self.queue = Some(queue);
        self.receiver_queue = Some(rx.clone());

        let shutdown = Arc::clone(&self.shutdown_flag);

        let output_buffer = Arc::clone(&self.output_buffer);
        let handle = thread::spawn(|| worker(rx, shutdown, output_buffer));
        self.handle = Some(handle);
    }

    /// Manually shutdown the worker
    pub fn shutdown(&mut self)
    {
        self.shutdown_flag.store(true, Ordering::Relaxed);
    }

    pub fn len(&self) -> usize
    {
        self.receiver_queue.as_ref().unwrap().len()
    }

    pub fn is_empty(&self) -> bool
    {
        self.len() == 0
    }

    pub fn get_queue(&self) -> Arc<Sender<OutputBlock>>
    {
        Arc::clone(self.queue.as_ref().unwrap())
    }
}

fn worker<W>(
    queue: Receiver<OutputBlock>,
    shutdown_flag: Arc<AtomicBool>,
    output_buffer: Arc<Mutex<W>>,
) where
    W: Write + Seek + Send + Sync + Seek,
{
    // Hold the mutex for the entire duration
    let output = Arc::clone(&output_buffer);
    let mut output = output.lock().unwrap();

    let mut output_locs: Vec<Arc<AtomicU64>> = Vec::new();
    let mut output_buffer = Vec::new();

    loop {
        let iter = queue.drain();
        iter.for_each(|block| {
            output_locs.push(block.location);
            output_buffer.push(block.data);
        });

        if !output_buffer.is_empty() {
            // Get current location
            output_buffer.iter().enumerate().for_each(
                |(i, x): (usize, &Vec<u8>)| {
                    let loc: &Arc<AtomicU64> = &output_locs[i];
                    loc.store(
                        output.stream_position().unwrap(),
                        Ordering::Relaxed,
                    );
                    let x_len = x.len() as u32;
                    output
                        .write_all(&x_len.to_le_bytes())
                        .expect("Unable to write compressed block length");
                    output.write_all(x).expect("Unable to write block bytes");
                },
            );

            output_buffer.clear();
            output_locs.clear();
        }

        if shutdown_flag.load(Ordering::Relaxed) {
            break;
        }
    }
}

#[cfg(test)]
mod tests
{
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_worker()
    {
        let output_buffer =
            Arc::new(Mutex::new(Box::new(Cursor::new(Vec::new()))));
        let worker = Worker::new(output_buffer);
        let mut worker = worker.with_buffer_size(8192);
        assert!(worker.buffer_size() == 8192);

        worker.start();

        let queue = worker.get_queue();
        let location = Arc::new(AtomicU64::new(0));
        queue
            .send(OutputBlock {
                data: vec![1, 2, 3],
                location: Arc::clone(&location),
            })
            .unwrap();

        worker.shutdown();

        let output_buffer = worker.into_inner();
        let output_buffer = output_buffer.into_inner();

        println!("Location: {}", location.load(Ordering::Relaxed));
        assert_eq!(output_buffer, vec![3, 0, 0, 0, 1, 2, 3]);
    }
}
