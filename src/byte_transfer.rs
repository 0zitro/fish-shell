//! The byte-transfer machine shared by the write operation and the recorded-descriptor movement.
//!
//! A transfer has a source and a sink. A descriptor source is read only when it is ready, and a
//! descriptor-to-descriptor transfer is `splice`: the kernel pipe is then the transfer buffer, so
//! the machine keeps no user-space copy of the stream. A memory source is written with `write`, and
//! a buffer sink appends the chunk. A step moves at most `PIPE_BUF` bytes, the largest write a pipe
//! accepts atomically, so a sink that cannot take a whole chunk is resumed from the remainder the
//! machine retains. The remainder exists only where the kernel cannot splice the pair.

use crate::descriptor::OutputSink;
use crate::fd_ready_set::{Readiness, poll_fd_ready_or_hangup};
use crate::io::SeparationType;
use nix::unistd::{read, write};
use std::os::fd::{BorrowedFd, RawFd};
use std::sync::Arc;

/// The largest amount one step moves: a write of at most `PIPE_BUF` bytes to a pipe is atomic.
const TRANSFER_CHUNK: usize = libc::PIPE_BUF;

/// The bytes a transfer takes.
#[derive(Clone)]
pub(crate) enum TransferSource {
    /// A run of produced bytes; `offset` is the part already moved.
    Memory {
        /// The produced bytes.
        bytes: Arc<Vec<u8>>,
        /// The bytes already moved.
        offset: usize,
    },
    /// A descriptor, which the transfer reads when it is ready.
    Descriptor(RawFd),
}

/// The readiness that continues a transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TransferWait {
    /// The descriptor whose readiness continues the transfer.
    pub(crate) fd: RawFd,
    /// The readiness the transfer waits for.
    pub(crate) readiness: Readiness,
}

/// Why a transfer could not continue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TransferFailure {
    /// The descriptor reported this error.
    Descriptor(i32),
    /// The sink accepted none of the bytes it was offered.
    Refused,
}

/// How one step of a transfer ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TransferStep {
    /// The source has produced every byte.
    Complete,
    /// The transfer waits for `wait`.
    Wait(TransferWait),
    /// The transfer cannot take the bytes.
    Failed(TransferFailure),
}

/// One transfer's source and sink, with the bytes a sink has not taken.
#[derive(Clone)]
pub(crate) struct ByteTransfer {
    source: TransferSource,
    sink: OutputSink,
    /// The bytes read from a descriptor that the sink has not taken.
    carry: Vec<u8>,
    /// Whether the kernel cannot splice the pair, so the descriptor movement reads and writes.
    fallback: bool,
}

impl ByteTransfer {
    /// A transfer of produced bytes to `sink`.
    pub(crate) fn memory(bytes: Arc<Vec<u8>>, sink: OutputSink) -> ByteTransfer {
        ByteTransfer {
            source: TransferSource::Memory { bytes, offset: 0 },
            sink,
            carry: Vec::new(),
            fallback: false,
        }
    }

    /// A transfer of the bytes `source` produces to `sink`.
    pub(crate) fn descriptor(source: RawFd, sink: OutputSink) -> ByteTransfer {
        ByteTransfer {
            source: TransferSource::Descriptor(source),
            sink,
            carry: Vec::new(),
            fallback: false,
        }
    }

    /// Return whether the transfer still holds bytes it has not given its sink.
    pub(crate) fn has_pending_bytes(&self) -> bool {
        !self.carry.is_empty()
            || match &self.source {
                TransferSource::Memory { bytes, offset } => *offset < bytes.len(),
                TransferSource::Descriptor(_) => false,
            }
    }

    /// Move bytes until the source is spent, a sink refuses, or the transfer must wait.
    pub(crate) fn step(&mut self) -> TransferStep {
        loop {
            if let Some(step) = self.step_once() {
                return step;
            }
        }
    }

    /// Move bytes once; `None` means bytes moved and the transfer can continue now.
    fn step_once(&mut self) -> Option<TransferStep> {
        if !self.carry.is_empty() {
            return self.write_carry();
        }
        let ByteTransfer {
            source,
            sink,
            carry,
            fallback,
        } = self;
        match (source, &*sink) {
            (TransferSource::Memory { bytes, offset }, OutputSink::Descriptor(fd)) => {
                if *offset == bytes.len() {
                    return Some(TransferStep::Complete);
                }
                let fd = *fd;
                if !poll_fd_ready_or_hangup(fd, Readiness::Writable) {
                    return Some(wait_writable(fd));
                }
                let end = (*offset + TRANSFER_CHUNK).min(bytes.len());
                match write_descriptor(fd, &bytes[*offset..end]) {
                    Ok(0) => Some(TransferStep::Failed(TransferFailure::Refused)),
                    Ok(count) => {
                        *offset += count;
                        None
                    }
                    Err(nix::Error::EINTR) | Err(nix::Error::EAGAIN) => Some(wait_writable(fd)),
                    Err(error) => Some(failed(error)),
                }
            }
            (TransferSource::Memory { bytes, offset }, OutputSink::Buffer(buffer)) => {
                if *offset == bytes.len() {
                    return Some(TransferStep::Complete);
                }
                if !buffer.append(&bytes[*offset..], SeparationType::Inferred) {
                    return Some(TransferStep::Failed(TransferFailure::Refused));
                }
                *offset = bytes.len();
                None
            }
            (TransferSource::Memory { bytes, offset }, OutputSink::Discard) => {
                if *offset == bytes.len() {
                    return Some(TransferStep::Complete);
                }
                *offset = bytes.len();
                None
            }
            (TransferSource::Descriptor(source_fd), OutputSink::Descriptor(sink_fd)) => {
                let (source_fd, sink_fd) = (*source_fd, *sink_fd);
                if *fallback {
                    read_into_carry(source_fd, carry)
                } else {
                    splice_step(source_fd, sink_fd, fallback, carry)
                }
            }
            (TransferSource::Descriptor(source_fd), OutputSink::Buffer(buffer)) => {
                read_step(*source_fd, |bytes| {
                    buffer.append(bytes, SeparationType::Inferred)
                })
            }
            (TransferSource::Descriptor(source_fd), OutputSink::Discard) => {
                read_step(*source_fd, |_| true)
            }
        }
    }

    /// Give the sink the remainder it did not take.
    fn write_carry(&mut self) -> Option<TransferStep> {
        let OutputSink::Descriptor(fd) = self.sink else {
            unreachable!("only a descriptor transfer retains a remainder");
        };
        if !poll_fd_ready_or_hangup(fd, Readiness::Writable) {
            return Some(wait_writable(fd));
        }
        let chunk_len = self.carry.len().min(TRANSFER_CHUNK);
        match write_descriptor(fd, &self.carry[..chunk_len]) {
            Ok(0) => Some(TransferStep::Failed(TransferFailure::Refused)),
            Ok(count) => {
                self.carry.drain(..count);
                if self.carry.is_empty() {
                    None
                } else {
                    Some(wait_writable(fd))
                }
            }
            Err(nix::Error::EINTR) | Err(nix::Error::EAGAIN) => Some(wait_writable(fd)),
            Err(error) => Some(failed(error)),
        }
    }
}

/// Move one chunk between two descriptors with `splice`.
fn splice_step(
    source: RawFd,
    sink: RawFd,
    fallback: &mut bool,
    carry: &mut Vec<u8>,
) -> Option<TransferStep> {
    // SAFETY: both descriptors are open for this transfer and nonblocking; `splice` moves bytes
    // between them and reads no Rust memory.
    let count = unsafe {
        libc::splice(
            source,
            std::ptr::null_mut(),
            sink,
            std::ptr::null_mut(),
            TRANSFER_CHUNK,
            libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK,
        )
    };
    if count > 0 {
        return None;
    }
    if count == 0 {
        return Some(TransferStep::Complete);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EINTR) => Some(wait_readable(source)),
        Some(libc::EAGAIN) => {
            if !poll_fd_ready_or_hangup(source, Readiness::Readable) {
                Some(wait_readable(source))
            } else if !poll_fd_ready_or_hangup(sink, Readiness::Writable) {
                Some(wait_writable(sink))
            } else {
                // The kernel refused a pair both ends report ready for: move the chunk by reading
                // and writing it instead of asking again.
                *fallback = true;
                read_into_carry(source, carry)
            }
        }
        Some(libc::EINVAL) | Some(libc::ENOSYS) => {
            *fallback = true;
            read_into_carry(source, carry)
        }
        Some(errno) => Some(TransferStep::Failed(TransferFailure::Descriptor(errno))),
        None => Some(TransferStep::Failed(TransferFailure::Refused)),
    }
}

/// Read one chunk from `source` into the remainder of a transfer the kernel cannot splice.
fn read_into_carry(source: RawFd, carry: &mut Vec<u8>) -> Option<TransferStep> {
    if !poll_fd_ready_or_hangup(source, Readiness::Readable) {
        return Some(wait_readable(source));
    }
    let mut buffer = [0u8; TRANSFER_CHUNK];
    match read_descriptor(source, &mut buffer) {
        Ok(0) => Some(TransferStep::Complete),
        Ok(count) => {
            carry.extend_from_slice(&buffer[..count]);
            None
        }
        Err(nix::Error::EINTR) | Err(nix::Error::EAGAIN) => Some(wait_readable(source)),
        Err(error) => Some(failed(error)),
    }
}

/// Read one chunk from `source` and give it to `accept`.
fn read_step(source: RawFd, accept: impl FnOnce(&[u8]) -> bool) -> Option<TransferStep> {
    if !poll_fd_ready_or_hangup(source, Readiness::Readable) {
        return Some(wait_readable(source));
    }
    let mut buffer = [0u8; TRANSFER_CHUNK];
    match read_descriptor(source, &mut buffer) {
        Ok(0) => Some(TransferStep::Complete),
        Ok(count) => {
            if accept(&buffer[..count]) {
                None
            } else {
                Some(TransferStep::Failed(TransferFailure::Refused))
            }
        }
        Err(nix::Error::EINTR) | Err(nix::Error::EAGAIN) => Some(wait_readable(source)),
        Err(error) => Some(failed(error)),
    }
}

/// Return the step that waits for `fd` to be readable.
fn wait_readable(fd: RawFd) -> TransferStep {
    TransferStep::Wait(TransferWait {
        fd,
        readiness: Readiness::Readable,
    })
}

/// Return the step that waits for `fd` to be writable.
fn wait_writable(fd: RawFd) -> TransferStep {
    TransferStep::Wait(TransferWait {
        fd,
        readiness: Readiness::Writable,
    })
}

/// Return the step of a descriptor error.
fn failed(error: nix::Error) -> TransferStep {
    TransferStep::Failed(TransferFailure::Descriptor(error as i32))
}

/// Write `bytes` to `fd`.
fn write_descriptor(fd: RawFd, bytes: &[u8]) -> Result<usize, nix::Error> {
    // SAFETY: the descriptor belongs to the operation and outlives this call.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    write(fd, bytes)
}

/// Read into `buffer` from `fd`.
fn read_descriptor(fd: RawFd, buffer: &mut [u8]) -> Result<usize, nix::Error> {
    // SAFETY: the descriptor belongs to the operation and outlives this call.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    read(fd, buffer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fds::make_fd_nonblocking;
    use crate::io::CapturePipe;
    use crate::tests::prelude::*;
    use nix::unistd::pipe;
    use std::os::fd::{AsFd as _, AsRawFd as _, OwnedFd};

    /// Create a pipe with `capacity` bytes of capacity, when given, and nonblocking ends.
    fn pipe_with(capacity: Option<libc::c_int>) -> (OwnedFd, OwnedFd) {
        let (read, write) = pipe().expect("a pipe");
        for fd in [&read, &write] {
            make_fd_nonblocking(fd.as_raw_fd()).expect("a nonblocking end");
        }
        if let Some(capacity) = capacity {
            // SAFETY: the descriptor is an open pipe; F_SETPIPE_SZ only sets its capacity.
            let result = unsafe { libc::fcntl(read.as_raw_fd(), libc::F_SETPIPE_SZ, capacity) };
            assert!(
                result >= 0,
                "the pipe capacity {capacity} is set: {}",
                std::io::Error::last_os_error()
            );
        }
        (read, write)
    }

    /// A run fed into a transfer's source pipe as the transfer drains it.
    ///
    /// A pipe holds only its capacity, so a run longer than the capacity cannot be placed in it at
    /// once; the feeder writes the next part whenever the transfer waits for the source, and closes
    /// the write end once the whole run is fed.
    struct SourceFeed {
        write: Option<OwnedFd>,
        data: Vec<u8>,
        fed: usize,
    }

    impl SourceFeed {
        fn new(data: Vec<u8>, write: OwnedFd) -> SourceFeed {
            SourceFeed {
                write: Some(write),
                data,
                fed: 0,
            }
        }

        /// Write the next part of the run, or close the write end once the run is fed.
        fn feed(&mut self) {
            let Some(write) = self.write.as_ref() else {
                panic!("the transfer waits for a source whose run is fed");
            };
            if self.fed == self.data.len() {
                self.write = None;
                return;
            }
            let end = (self.fed + TRANSFER_CHUNK).min(self.data.len());
            let count = nix::unistd::write(write, &self.data[self.fed..end])
                .expect("the source pipe takes the next part");
            assert!(count > 0, "the source pipe takes the next part");
            self.fed += count;
            if self.fed == self.data.len() {
                self.write = None;
            }
        }
    }

    /// Read the bytes the pipe holds now, without waiting.
    fn drain(read: &OwnedFd) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            match nix::unistd::read(read.as_fd(), &mut buffer) {
                Ok(0) | Err(nix::Error::EAGAIN) => return bytes,
                Ok(count) => bytes.extend_from_slice(&buffer[..count]),
                Err(error) => panic!("a pipe read failed: {error}"),
            }
        }
    }

    /// Read at most `limit` bytes the pipe holds now, without waiting.
    fn drain_at_most(read: &OwnedFd, limit: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 8192];
        while bytes.len() < limit {
            let want = (limit - bytes.len()).min(buffer.len());
            match nix::unistd::read(read.as_fd(), &mut buffer[..want]) {
                Ok(0) | Err(nix::Error::EAGAIN) => return bytes,
                Ok(count) => bytes.extend_from_slice(&buffer[..count]),
                Err(error) => panic!("a pipe read failed: {error}"),
            }
        }
        bytes
    }

    /// The deterministic drain schedule of one transfer: the next amount the sink is allowed to
    /// take when the transfer waits.
    struct DrainSchedule(u64);

    impl DrainSchedule {
        /// Return the first schedule at `seed`.
        fn new(seed: u64) -> DrainSchedule {
            DrainSchedule(seed)
        }

        /// Return the next drain amount for a sink of `capacity` bytes.
        fn next(&mut self, capacity: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let choices = [
                1,
                TRANSFER_CHUNK - 1,
                TRANSFER_CHUNK,
                TRANSFER_CHUNK + 1,
                capacity,
            ];
            choices[(self.0 >> 33) as usize % choices.len()]
        }
    }

    /// Move every byte of `transfer` into the pipe whose read end is `read`, draining on `seed`'s
    /// schedule, and return the byte sequence the sink received.
    ///
    /// `feed` supplies a source whose pipe cannot hold the whole run; it writes the next part when
    /// the transfer waits for the source. `expected` is the source's sequence: after every drain the
    /// sink's bytes are a prefix of it, so a byte that arrives early, late or twice fails at the
    /// step that produced it, not only at the end.
    fn move_all(
        mut transfer: ByteTransfer,
        read: &OwnedFd,
        capacity: usize,
        seed: u64,
        expected: &[u8],
        mut feed: Option<&mut SourceFeed>,
    ) -> Vec<u8> {
        let mut schedule = DrainSchedule::new(seed);
        let mut moved = Vec::new();
        let mut steps = 0;
        loop {
            steps += 1;
            assert!(steps <= 100_000, "the transfer terminates");
            match transfer.step() {
                TransferStep::Complete => {
                    moved.extend(drain(read));
                    assert!(!transfer.has_pending_bytes());
                    assert!(
                        expected.starts_with(&moved),
                        "the sink has the source's bytes"
                    );
                    return moved;
                }
                TransferStep::Wait(wait) => match wait.readiness {
                    Readiness::Writable => {
                        let limit = schedule.next(capacity);
                        moved.extend(drain_at_most(read, limit));
                        assert!(
                            expected.starts_with(&moved),
                            "the sink receives the source's sequence in order and once"
                        );
                    }
                    Readiness::Readable => {
                        let feed = feed
                            .as_mut()
                            .expect("only a fed source waits for its source");
                        feed.feed();
                    }
                },
                TransferStep::Failed(failure) => panic!("the transfer failed: {failure:?}"),
            }
        }
    }

    /// A run of bytes with a non-repeating content pattern.
    fn bytes(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    /// Assert the sink delivered `expected`, reporting the first difference rather than the bytes.
    fn assert_delivered(delivered: &[u8], expected: &[u8], message: &str) {
        if delivered == expected {
            return;
        }
        let first = delivered
            .iter()
            .zip(expected)
            .position(|(delivered, expected)| delivered != expected)
            .unwrap_or_else(|| delivered.len().min(expected.len()));
        panic!(
            "{message}: delivered {} bytes, expected {}; the first difference is at {first}",
            delivered.len(),
            expected.len(),
        );
    }

    #[test]
    fn test_transfer_is_chunking_invariant() {
        // The sink's byte sequence is the source's for every run length, pipe capacity and drain
        // schedule: the kernel's chunking and the caller's drain granularity are not observable.
        let capacities = [TRANSFER_CHUNK, 2 * TRANSFER_CHUNK];
        let lengths = [
            0,
            1,
            TRANSFER_CHUNK - 1,
            TRANSFER_CHUNK,
            TRANSFER_CHUNK + 1,
            2 * TRANSFER_CHUNK,
            10 * TRANSFER_CHUNK,
        ];
        let seeds = [1_u64, 2, 3];

        for capacity in capacities {
            let capacity_fd = capacity as libc::c_int;
            for seed in seeds {
                for &length in &lengths {
                    let data = bytes(length);

                    let (read, write) = pipe_with(Some(capacity_fd));
                    let moved = move_all(
                        ByteTransfer::memory(
                            Arc::new(data.clone()),
                            OutputSink::Descriptor(write.as_raw_fd()),
                        ),
                        &read,
                        capacity,
                        seed,
                        &data,
                        None,
                    );
                    assert_delivered(&moved, &data, "a memory source keeps every byte in order");

                    // The source pipe is fed as the transfer drains it, so the run may be longer
                    // than the pipe's capacity and the varied capacity is the sink's.
                    let (source_read, source_write) = pipe_with(None);
                    let mut feed = SourceFeed::new(data.clone(), source_write);
                    let (read, write) = pipe_with(Some(capacity_fd));
                    let moved = move_all(
                        ByteTransfer::descriptor(
                            source_read.as_raw_fd(),
                            OutputSink::Descriptor(write.as_raw_fd()),
                        ),
                        &read,
                        capacity,
                        seed,
                        &data,
                        Some(&mut feed),
                    );
                    assert_delivered(
                        &moved,
                        &data,
                        "a descriptor source keeps every byte in order",
                    );
                }
            }
        }

        // The prefix at every boundary is the source's prefix: a cut does not change the bytes
        // that precede it.
        let long = bytes(4 * TRANSFER_CHUNK);
        for cut in [
            0,
            1,
            TRANSFER_CHUNK - 1,
            TRANSFER_CHUNK,
            TRANSFER_CHUNK + 1,
            2 * TRANSFER_CHUNK,
        ] {
            let (read, write) = pipe_with(Some(TRANSFER_CHUNK as libc::c_int));
            let moved = move_all(
                ByteTransfer::memory(
                    Arc::new(long[..cut].to_vec()),
                    OutputSink::Descriptor(write.as_raw_fd()),
                ),
                &read,
                TRANSFER_CHUNK,
                7,
                &long[..cut],
                None,
            );
            assert_delivered(&moved, &long[..cut], "the transfer's prefix at the cut");
        }
    }

    #[test]
    fn test_memory_transfer_reports_a_closed_sink() {
        // The shell ignores SIGPIPE; the test process would otherwise be terminated by the write.
        // SAFETY: setting the disposition of SIGPIPE is process-wide and idempotent.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        let (read, write) = pipe_with(None);
        drop(read);
        let mut transfer = ByteTransfer::memory(
            Arc::new(bytes(2 * TRANSFER_CHUNK)),
            OutputSink::Descriptor(write.as_raw_fd()),
        );
        assert_eq!(
            transfer.step(),
            TransferStep::Failed(TransferFailure::Descriptor(libc::EPIPE))
        );
        assert!(
            transfer.has_pending_bytes(),
            "a sink that took no bytes leaves the whole run pending"
        );
    }

    #[test]
    fn test_descriptor_transfer_discards_every_byte() {
        let data = bytes(10_000);
        let expected = data.len();
        let (read, write) = pipe_with(None);
        let mut feed = SourceFeed::new(data, write);
        let mut transfer = ByteTransfer::descriptor(read.as_raw_fd(), OutputSink::Discard);
        let mut completed = false;
        for _ in 0..1000 {
            match transfer.step() {
                TransferStep::Complete => {
                    completed = true;
                    break;
                }
                TransferStep::Wait(wait) => match wait.readiness {
                    Readiness::Readable => feed.feed(),
                    Readiness::Writable => panic!("a discard sink is always writable"),
                },
                other => panic!("a discard transfer failed: {other:?}"),
            }
        }
        assert!(completed, "the transfer reaches the source's end of file");
        assert_eq!(feed.fed, expected, "the transfer consumes the whole run");
        assert!(drain(&read).is_empty(), "the transfer drains the source");
    }

    #[test]
    fn test_memory_transfer_discards_every_byte() {
        let mut discard = ByteTransfer::memory(Arc::new(bytes(10_000)), OutputSink::Discard);
        assert_eq!(discard.step(), TransferStep::Complete);
        assert!(!discard.has_pending_bytes());
        assert_eq!(
            discard.step(),
            TransferStep::Complete,
            "a completed transfer reports completion again"
        );
    }

    #[test]
    fn test_memory_transfer_fills_a_buffer() {
        test_init();
        let capture = CapturePipe::create(1024).expect("a capture pipe");
        let buffer = capture.buffer().clone();
        let data = bytes(512);
        let mut transfer = ByteTransfer::memory(
            Arc::new(data.clone()),
            OutputSink::Buffer(buffer.clone()),
        );
        assert_eq!(transfer.step(), TransferStep::Complete);
        assert!(!transfer.has_pending_bytes());
        let delivered: Vec<u8> = buffer
            .take_elements()
            .into_iter()
            .flat_map(|element| element.contents)
            .collect();
        assert_delivered(
            &delivered,
            &data,
            "a memory source fills the capture buffer with every byte",
        );
    }

    #[test]
    fn test_descriptor_transfer_fills_a_buffer() {
        test_init();
        let capture = CapturePipe::create(1024).expect("a capture pipe");
        let buffer = capture.buffer().clone();
        let data = bytes(512);
        let (read, write) = pipe_with(None);
        let written = nix::unistd::write(&write, &data).expect("the source pipe takes the run");
        assert_eq!(written, data.len());
        drop(write);
        let mut transfer =
            ByteTransfer::descriptor(read.as_raw_fd(), OutputSink::Buffer(buffer.clone()));
        assert_eq!(transfer.step(), TransferStep::Complete);
        assert!(!transfer.has_pending_bytes());
        let delivered: Vec<u8> = buffer
            .take_elements()
            .into_iter()
            .flat_map(|element| element.contents)
            .collect();
        assert_delivered(
            &delivered,
            &data,
            "a descriptor source fills the capture buffer with every byte",
        );
    }

    #[test]
    fn test_memory_transfer_reports_a_refused_buffer() {
        test_init();
        let capture = CapturePipe::create(1).expect("a capture pipe");
        let buffer = capture.buffer().clone();
        let mut transfer =
            ByteTransfer::memory(Arc::new(bytes(4)), OutputSink::Buffer(buffer));
        assert_eq!(
            transfer.step(),
            TransferStep::Failed(TransferFailure::Refused)
        );
        assert!(
            transfer.has_pending_bytes(),
            "a refused buffer leaves the run pending"
        );
    }
}
