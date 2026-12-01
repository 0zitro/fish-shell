//! The byte-transfer machine shared by the write operation and the recorded-descriptor movement.
//!
//! A transfer has a source and a sink. A descriptor source is read only when it is ready, and a
//! descriptor-to-descriptor transfer is `splice`: the kernel pipe is then the transfer buffer, so
//! the machine keeps no user-space copy of the stream. A memory source is written with `write`, and
//! a capture sink appends the chunk. A step moves at most `PIPE_BUF` bytes, the largest write a pipe
//! accepts atomically, so a sink that cannot take a whole chunk is resumed from the remainder the
//! machine retains. The remainder exists only where the kernel cannot splice the pair.

use crate::fd_ready_set::{Readiness, poll_fd_ready_or_hangup};
use crate::io::{IoBuffer, SeparationType};
use nix::unistd::{read, write};
use std::os::fd::{BorrowedFd, RawFd};
use std::sync::Arc;

/// The largest amount one step moves: a write of at most `PIPE_BUF` bytes to a pipe is atomic.
const TRANSFER_CHUNK: usize = libc::PIPE_BUF;

/// The bytes a transfer takes.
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

/// The bytes a transfer produces.
#[derive(Clone)]
pub(crate) enum TransferSink {
    /// A descriptor.
    Descriptor(RawFd),
    /// The command's output capture.
    Capture(IoBuffer),
    /// The bytes are dropped.
    Discard,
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
pub(crate) struct ByteTransfer {
    source: TransferSource,
    sink: TransferSink,
    /// The bytes read from a descriptor that the sink has not taken.
    carry: Vec<u8>,
    /// Whether the kernel cannot splice the pair, so the descriptor movement reads and writes.
    fallback: bool,
}

impl ByteTransfer {
    /// A transfer of produced bytes to `sink`.
    pub(crate) fn memory(bytes: Arc<Vec<u8>>, sink: TransferSink) -> ByteTransfer {
        ByteTransfer {
            source: TransferSource::Memory { bytes, offset: 0 },
            sink,
            carry: Vec::new(),
            fallback: false,
        }
    }

    /// A transfer of the bytes `source` produces to `sink`.
    pub(crate) fn descriptor(source: RawFd, sink: TransferSink) -> ByteTransfer {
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
            (TransferSource::Memory { bytes, offset }, TransferSink::Descriptor(fd)) => {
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
            (TransferSource::Memory { bytes, offset }, TransferSink::Capture(buffer)) => {
                if *offset == bytes.len() {
                    return Some(TransferStep::Complete);
                }
                if !buffer.append(&bytes[*offset..], SeparationType::Inferred) {
                    return Some(TransferStep::Failed(TransferFailure::Refused));
                }
                *offset = bytes.len();
                None
            }
            (TransferSource::Memory { bytes, offset }, TransferSink::Discard) => {
                *offset = bytes.len();
                None
            }
            (TransferSource::Descriptor(source_fd), TransferSink::Descriptor(sink_fd)) => {
                let (source_fd, sink_fd) = (*source_fd, *sink_fd);
                if *fallback {
                    read_into_carry(source_fd, carry)
                } else {
                    splice_step(source_fd, sink_fd, fallback, carry)
                }
            }
            (TransferSource::Descriptor(source_fd), TransferSink::Capture(buffer)) => {
                read_step(*source_fd, |bytes| {
                    buffer.append(bytes, SeparationType::Inferred)
                })
            }
            (TransferSource::Descriptor(source_fd), TransferSink::Discard) => {
                read_step(*source_fd, |_| true)
            }
        }
    }

    /// Give the sink the remainder it did not take.
    fn write_carry(&mut self) -> Option<TransferStep> {
        let TransferSink::Descriptor(fd) = self.sink else {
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
