//! Background jobs for scans, imports and exports.
//!
//! A job runs a producer on its own thread and reports to the thread that
//! owns the user interface over a channel. That thread is never blocked by
//! file system or input stream operations, so the interface stays
//! responsive, and the tree is only ever touched by it.

use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::cache::format::{self, Encoder, HeaderMeta};
use crate::cache::{self, Found};
use crate::cli::ExportFormat;
use crate::export::Exporter;
use crate::scan::{self, Cancel, Event, Item, Outcome, Output, ScanOptions, output_error};

/// How often progress is reported and pending items are passed on.
const REPORT_INTERVAL: Duration = Duration::from_millis(50);

/// Items are passed on in batches of at most this many events.
const BATCH_SIZE: usize = 4096;

/// Where the items come from.
pub enum Source {
    Scan {
        path: PathBuf,
        opts: ScanOptions,
    },
    Import {
        reader: Box<dyn Read + Send>,
        name: Vec<u8>,
    },
    /// Data remembered from an earlier run.
    Cache(Found),
}

impl Source {
    pub fn is_import(&self) -> bool {
        matches!(self, Source::Import { .. })
    }

    fn produce(self, cancel: &Cancel, out: &mut dyn Output) -> Outcome {
        match self {
            Source::Scan { path, opts } => scan::scan(&path, &opts, cancel, out),
            Source::Import { reader, name } => import(reader, &name, cancel, out),
            Source::Cache(found) => cache::load(&found, cancel, out),
        }
    }
}

/// Reads an export in either format, recognizing the binary one by its
/// magic.
fn import(
    reader: Box<dyn Read + Send>,
    name: &[u8],
    cancel: &Cancel,
    out: &mut dyn Output,
) -> Outcome {
    let mut reader = reader;
    let mut head = Vec::with_capacity(format::MAGIC.len());
    // A pipe may deliver the first bytes in several pieces.
    if let Err(e) = (&mut reader)
        .take(format::MAGIC.len() as u64)
        .read_to_end(&mut head)
    {
        return Outcome::Failed {
            path: name.to_vec(),
            message: format!("Read error: {}", crate::errors::strerror(&e)),
        };
    }
    let input = BufReader::with_capacity(256 * 1024, io::Cursor::new(head.clone()).chain(reader));
    if format::is_binary(&head) {
        format::import(input, name, cancel, out)
    } else {
        scan::import(input, name, cancel, out)
    }
}

/// Where the items go.
pub enum Destination {
    /// Back to the owner of the job, in [`ScanMsg::Batch`] messages.
    Tree,
    /// Into an export, written by the job itself.
    Export {
        out: Box<dyn Write + Send>,
        format: ExportFormat,
        extended: bool,
        /// Scan options fingerprint recorded in binary exports.
        fingerprint: u64,
    },
}

/// The position of a running job.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Full path of the most recent item.
    pub current: Vec<u8>,
    /// Full path of the most recent item that could not be read.
    pub last_error: Option<Vec<u8>>,
    /// Number of items delivered.
    pub items: u64,
}

#[derive(Debug)]
pub enum ScanMsg {
    Batch(Vec<Event>),
    Progress(Report),
    /// The last message of a job. All its items and a final report have
    /// been sent before it.
    Finished(Outcome),
}

/// Keeps track of the position and reports it at most every
/// [`REPORT_INTERVAL`].
struct Reporter {
    tx: Sender<ScanMsg>,
    report: Report,
    /// The last report sent.
    sent: Option<Report>,
    last_sent: Instant,
}

impl Reporter {
    fn new(tx: Sender<ScanMsg>) -> Reporter {
        Reporter {
            tx,
            report: Report::default(),
            sent: None,
            last_sent: Instant::now(),
        }
    }

    /// Sends a message. The receiver only goes away when the job was
    /// cancelled (see [`ScanJob`]'s `Drop`), and a cancelled producer stops
    /// on its own, so a failed send needs no further handling.
    fn send(&self, msg: ScanMsg) {
        let _ = self.tx.send(msg);
    }

    fn update(&mut self, current: &[u8], last_error: Option<&[u8]>) {
        self.report.current.clear();
        self.report.current.extend_from_slice(current);
        match (&mut self.report.last_error, last_error) {
            (Some(old), Some(new)) if old.as_slice() == new => {}
            (slot, new) => *slot = new.map(<[u8]>::to_vec),
        }
    }

    fn due(&self) -> bool {
        self.last_sent.elapsed() >= REPORT_INTERVAL
    }

    /// Sends the current report unless nothing changed since the last one.
    fn send_report(&mut self) {
        if self.sent.as_ref() != Some(&self.report) {
            self.sent = Some(self.report.clone());
            self.send(ScanMsg::Progress(self.report.clone()));
        }
        self.last_sent = Instant::now();
    }
}

/// Passes items back in batches.
struct Forward {
    batch: Vec<Event>,
    reporter: Reporter,
}

impl Forward {
    fn send_batch(&mut self) {
        if !self.batch.is_empty() {
            let batch = std::mem::replace(&mut self.batch, Vec::with_capacity(BATCH_SIZE));
            self.reporter.send(ScanMsg::Batch(batch));
        }
    }

    fn publish(&mut self) {
        self.send_batch();
        self.reporter.send_report();
    }
}

impl Output for Forward {
    fn item(&mut self, item: Item) -> io::Result<()> {
        self.batch.push(Event::Item(item));
        self.reporter.report.items += 1;
        if self.batch.len() >= BATCH_SIZE {
            self.send_batch();
        }
        Ok(())
    }

    fn leave(&mut self) -> io::Result<()> {
        self.batch.push(Event::Leave);
        Ok(())
    }

    fn progress(&mut self, current: &[u8], last_error: Option<&[u8]>) {
        if self.reporter.due() {
            self.reporter.update(current, last_error);
            self.publish();
        }
    }

    fn flush(&mut self, current: &[u8], last_error: Option<&[u8]>) {
        self.reporter.update(current, last_error);
        self.publish();
    }
}

type ExportWriter = BufWriter<Box<dyn Write + Send>>;

enum Writer {
    Json(Exporter<ExportWriter>),
    Binary {
        /// Boxed: the compressor's state is large.
        encoder: Box<Encoder<ExportWriter>>,
        extended: bool,
    },
}

/// Writes the export and reports progress.
struct Export {
    writer: Writer,
    reporter: Reporter,
}

impl Output for Export {
    fn item(&mut self, mut item: Item) -> io::Result<()> {
        match &mut self.writer {
            Writer::Json(e) => e.item(&item)?,
            Writer::Binary { encoder, extended } => {
                if !*extended {
                    item.ext = None;
                }
                encoder.item(&item)?;
            }
        }
        self.reporter.report.items += 1;
        Ok(())
    }

    fn leave(&mut self) -> io::Result<()> {
        match &mut self.writer {
            Writer::Json(e) => e.leave(),
            Writer::Binary { encoder, .. } => encoder.leave(),
        }
    }

    fn progress(&mut self, current: &[u8], last_error: Option<&[u8]>) {
        if self.reporter.due() {
            self.reporter.update(current, last_error);
            self.reporter.send_report();
        }
    }

    fn flush(&mut self, current: &[u8], last_error: Option<&[u8]>) {
        self.reporter.update(current, last_error);
        self.reporter.send_report();
    }
}

fn run(source: Source, destination: Destination, cancel: &Cancel, tx: Sender<ScanMsg>) {
    let outcome = match destination {
        Destination::Tree => {
            let mut out = Forward {
                batch: Vec::with_capacity(BATCH_SIZE),
                reporter: Reporter::new(tx.clone()),
            };
            let outcome = source.produce(cancel, &mut out);
            // A complete producer has flushed its final position; items of
            // a failed or aborted one are discarded by the receiver.
            out.send_batch();
            outcome
        }
        Destination::Export {
            out,
            format,
            extended,
            fingerprint,
        } => {
            let out = BufWriter::with_capacity(256 * 1024, out);
            let writer = match format {
                ExportFormat::Json => Writer::Json(Exporter::new(out, extended)),
                ExportFormat::Binary => Writer::Binary {
                    encoder: Box::new(Encoder::new(
                        out,
                        HeaderMeta {
                            fingerprint,
                            created: unix_now(),
                            history: None,
                        },
                    )),
                    extended,
                },
            };
            let mut out = Export {
                writer,
                reporter: Reporter::new(tx.clone()),
            };
            let outcome = source.produce(cancel, &mut out);
            let Export { writer, reporter } = out;
            match outcome {
                // Only complete data is finished; an aborted or failed
                // export stays as far as it got.
                Outcome::Complete => {
                    let finished = match writer {
                        Writer::Json(e) => e.into_inner().map(drop),
                        Writer::Binary { encoder, .. } => encoder.finish().map(drop),
                    };
                    match finished {
                        Ok(()) => Outcome::Complete,
                        Err(e) => Outcome::Failed {
                            path: reporter.report.current,
                            message: output_error(&e),
                        },
                    }
                }
                other => other,
            }
        }
    };
    // As in Reporter::send: only a cancelled job has no receiver.
    let _ = tx.send(ScanMsg::Finished(outcome));
}

/// The current time in seconds since the epoch.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs()
}

/// A running scan, import or export.
pub struct ScanJob {
    rx: Receiver<ScanMsg>,
    cancel: Cancel,
    thread: Option<JoinHandle<()>>,
}

impl ScanJob {
    pub fn spawn(source: Source, destination: Destination) -> io::Result<ScanJob> {
        let (tx, rx) = mpsc::channel();
        let cancel = Cancel::new();
        let job_cancel = cancel.clone();
        let thread = thread::Builder::new()
            .name("fastdu-scan".to_owned())
            .spawn(move || run(source, destination, &job_cancel, tx))?;
        Ok(ScanJob {
            rx,
            cancel,
            thread: Some(thread),
        })
    }

    /// The next message, waiting at most `timeout`.
    pub fn recv(&mut self, timeout: Duration) -> Option<ScanMsg> {
        match self.rx.recv_timeout(timeout) {
            Ok(msg) => Some(msg),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                // The thread ended without its final message: it panicked.
                let thread = self.thread.take().expect("job thread joined twice");
                match thread.join() {
                    Err(panic) => std::panic::resume_unwind(panic),
                    Ok(()) => unreachable!("scan job ended without reporting"),
                }
            }
        }
    }

    /// Waits for the thread after its [`ScanMsg::Finished`] message.
    pub fn finish(mut self) {
        let thread = self.thread.take().expect("job thread joined twice");
        if let Err(panic) = thread.join() {
            std::panic::resume_unwind(panic);
        }
    }
}

impl Drop for ScanJob {
    /// Abandons the job: it is cancelled and left to end on its own. Scans
    /// do not change anything, so there is no need to wait for a thread
    /// that may be blocked reading a slow file system or pipe.
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
