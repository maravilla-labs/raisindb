// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database

//! Log writing OFF the request threads.
//!
//! `tracing_subscriber::fmt` writes each event synchronously to its writer, on whatever thread logged it: a
//! tokio worker in the middle of a request. Every log line was a file (or stdout pipe) write on the request
//! path, behind the rotating file's mutex, and at INFO a busy server writes a lot of them (one sample: 35,246
//! lines in a few minutes, 12,960 of them one repeated "No embedding config found" line).
//!
//! [`non_blocking`] puts a bounded queue in front of the real writer and ONE dedicated thread drains it. A
//! request thread only formats and enqueues. The queue is bounded and `send` waits when it is full, so under
//! a log flood nothing is dropped (the old behaviour then, and only then). [`FlushGuard`] drains the queue when
//! dropped at the end of `main`; [`Flusher::flush`] does the same on demand (the panic hook uses it).
//!
//! No dependency: `tracing-appender`'s `non_blocking` is the same idea, if the team prefers the crate.

use std::io::{self, Write};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::time::Duration;

/// Lines that may wait in the queue before a logging thread has to wait for the writer thread.
const QUEUE: usize = 65_536;
/// How long a flush waits for the writer thread before giving up (a stuck disk must not hang shutdown).
const FLUSH_WAIT: Duration = Duration::from_secs(2);

enum Msg {
    Line(Vec<u8>),
    Flush(SyncSender<()>),
}

/// The `MakeWriter` to hand to `fmt::layer().with_writer(..)`.
#[derive(Clone)]
pub struct NonBlocking {
    tx: SyncSender<Msg>,
}

/// One event's writer: `fmt` formats the whole event into a buffer and writes it in one `write_all`.
pub struct QueuedWriter {
    tx: SyncSender<Msg>,
}

/// Drains the queue when dropped.
pub struct FlushGuard {
    flusher: Flusher,
}

/// A handle that can drain the queue (cheap to clone).
#[derive(Clone)]
pub struct Flusher {
    tx: SyncSender<Msg>,
}

/// Start the writer thread for `inner` (any `Write`, e.g. stdout or a rotating file's writer).
pub fn non_blocking<W: Write + Send + 'static>(mut inner: W) -> (NonBlocking, FlushGuard) {
    let (tx, rx) = sync_channel::<Msg>(QUEUE);
    std::thread::Builder::new()
        .name("log-writer".into())
        .spawn(move || drain(&mut inner, rx))
        .expect("cannot start the log writer thread");
    (
        NonBlocking { tx: tx.clone() },
        FlushGuard {
            flusher: Flusher { tx },
        },
    )
}

fn drain<W: Write>(inner: &mut W, rx: Receiver<Msg>) {
    while let Ok(msg) = rx.recv() {
        match msg {
            // A failed write cannot be logged (it would come back here); stderr is the last resort.
            Msg::Line(buf) => {
                if let Err(e) = inner.write_all(&buf) {
                    let _ = writeln!(io::stderr(), "log write failed: {e}");
                }
            }
            Msg::Flush(ack) => {
                let _ = inner.flush();
                let _ = ack.send(());
            }
        }
    }
    let _ = inner.flush();
}

impl Flusher {
    /// Wait (at most [`FLUSH_WAIT`]) until every line queued before this call is written.
    pub fn flush(&self) {
        let (ack_tx, ack_rx) = sync_channel(1);
        if self.tx.send(Msg::Flush(ack_tx)).is_ok() {
            // A timeout or a gone thread: give up, never hang the caller.
            let _ = ack_rx.recv_timeout(FLUSH_WAIT);
        }
    }
}

impl FlushGuard {
    pub fn flusher(&self) -> Flusher {
        self.flusher.clone()
    }
}

impl Drop for FlushGuard {
    fn drop(&mut self) {
        self.flusher.flush();
    }
}

impl Write for QueuedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tx
            .send(Msg::Line(buf.to_vec()))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "log writer thread is gone"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // Flushing per event would put the disk back on the request path; the writer thread flushes.
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for NonBlocking {
    type Writer = QueuedWriter;

    fn make_writer(&'a self) -> Self::Writer {
        QueuedWriter {
            tx: self.tx.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;

    /// A writer that is slow (as a full disk or a blocked stdout pipe is) and records what it got.
    #[derive(Clone, Default)]
    struct Slow(Arc<Mutex<Vec<u8>>>);
    impl Write for Slow {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            std::thread::sleep(Duration::from_millis(20));
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_slow_writer_does_not_slow_the_logging_thread_and_the_guard_drains_everything() {
        let sink = Slow::default();
        let (writer, guard) = non_blocking(sink.clone());
        let started = std::time::Instant::now();
        for i in 0..20 {
            writer
                .make_writer()
                .write_all(format!("line {i}\n").as_bytes())
                .unwrap();
        }
        // 20 lines x 20 ms = 400 ms inline; queued, the logging thread is back at once.
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "{:?}",
            started.elapsed()
        );
        drop(guard);
        let got = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert_eq!(got.lines().count(), 20);
        assert!(
            got.starts_with("line 0\n") && got.ends_with("line 19\n"),
            "order kept"
        );
    }
}
