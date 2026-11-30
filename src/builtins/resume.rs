//! Implementation of the `resume` builtin.

use super::prelude::*;
use crate::exec::{CaptureDestination, HandoffRelay, captured_destinations, handoff_chain};
use crate::fd_ready_set::{Readiness, poll_fd_ready_or_hangup};
use crate::fds::{make_autoclose_pipes, make_fd_nonblocking};
use crate::proc::{
    SuspensionDirection, SuspensionForm, SuspensionHandle, SuspensionRecord, SuspensionResolution,
};
use crate::task::{TaskId, TaskLifecycle, WaitReason};
use crate::wutil::perror_nix;
use fish_widestring::bytes2wcstring;
use libc::{POLLHUP, POLLIN, SHUT_WR, STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO};
use nix::unistd::{dup, read, write};
use std::collections::BTreeMap;
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::thread::{self, ScopedJoinHandle};

/// The role a stdin target plays in the suspended command.
#[derive(Clone, Copy, Eq, PartialEq)]
enum StdinTargetKind {
    /// Descriptor 0 of the command-form source.
    SourceStandardInput,
    /// A duplex descriptor recorded by `--fd`.
    DuplexEndpoint,
}

/// One suspension descriptor that receives the resuming command's standard input.
struct StdinTarget {
    descriptor: Arc<OwnedFd>,
    kind: StdinTargetKind,
}

/// The pipe the relay threads signal when a record was sent or a thread finished.
///
/// The resuming task waits on this pipe together with the scheduler's events, so the tasks a
/// relayed stream feeds keep running while the relay moves bytes.
struct RelayWakeup {
    /// The read end the resuming task waits on.
    read: OwnedFd,
    /// The write end every relay thread signals through.
    write: Arc<OwnedFd>,
    /// The number of relay threads that have not finished.
    remaining: Arc<AtomicUsize>,
}

impl RelayWakeup {
    /// Create the wakeup pipe.
    fn new() -> Option<RelayWakeup> {
        let pipes = make_autoclose_pipes().ok()?;
        make_fd_nonblocking(pipes.read.as_raw_fd()).ok()?;
        Some(RelayWakeup {
            read: pipes.read,
            write: Arc::new(pipes.write),
            remaining: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// Return the handle one relay thread uses.
    fn thread_handle(&self) -> RelayThreadWakeup {
        RelayThreadWakeup {
            write: Arc::clone(&self.write),
            remaining: Arc::clone(&self.remaining),
        }
    }
}

/// The wakeup pipe and unfinished-thread count one relay thread signals through.
#[derive(Clone)]
struct RelayThreadWakeup {
    write: Arc<OwnedFd>,
    remaining: Arc<AtomicUsize>,
}

impl RelayThreadWakeup {
    /// Record the thread as running.
    fn started(&self) {
        self.remaining.fetch_add(1, Ordering::SeqCst);
    }

    /// Wake the resuming task.
    fn signal(&self) {
        let _ = write(self.write.as_fd(), &[1]);
    }

    /// Record the thread as finished and wake the resuming task.
    fn finished(&self) {
        self.remaining.fetch_sub(1, Ordering::SeqCst);
        self.signal();
    }
}

/// The channel one relay thread sends records through.
#[derive(Clone)]
struct RelaySender {
    sender: Sender<(bool, Vec<u8>)>,
    wakeup: RelayThreadWakeup,
}

impl RelaySender {
    /// Record a stream chunk and wake the resuming task.
    fn send(&self, is_stderr: bool, data: Vec<u8>) -> bool {
        if self.sender.send((is_stderr, data)).is_err() {
            return false;
        }
        self.wakeup.signal();
        true
    }
}

/// Return whether stdin is ready, or `false` when the completion pipe is ready.
///
/// SAFETY: `poll` only inspects the descriptor table and writes the `revents`
/// fields of a local `pollfd` array; no Rust value invariant is assumed.
fn stdin_or_completion_ready(stdin_fd: RawFd, completion_fd: RawFd) -> bool {
    let mut pollfds = [
        libc::pollfd {
            fd: stdin_fd,
            events: POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: completion_fd,
            events: POLLIN,
            revents: 0,
        },
    ];
    loop {
        let result = unsafe { libc::poll(pollfds.as_mut_ptr(), 2, -1) };
        if result < 0 {
            if nix::Error::last() == nix::Error::EINTR {
                continue;
            }
            return false;
        }
        return pollfds[0].revents & (POLLIN | POLLHUP) != 0;
    }
}

/// Consume a suspension and connect its descriptors to the command's own descriptors.
///
/// A recorded descriptor is a pipe end the suspended pipeline used. The command form recorded which
/// side the pipeline used: an `Out` descriptor is the shell's read end, relayed to the command's
/// descriptor of the same number; an `In` descriptor is the shell's write end, fed from the
/// command's descriptor of the same number. A stream suspension records only descriptor 0, whose
/// stream the command writes to its standard output.
pub fn resume(parser: &mut Parser, streams: &mut IoStreams, argv: &mut [&wstr]) -> BuiltinResult {
    let cmd = argv[0];

    let shortopts: &wstr = L!("h");
    let longopts: &[WOption] = &[wopt(L!("help"), ArgType::NoArgument, 'h')];

    let mut print_help = false;
    let mut w = WGetopter::new(shortopts, longopts, argv);
    while let Some(c) = w.next_opt() {
        match c {
            'h' => {
                print_help = true;
            }
            ':' => {
                builtin_missing_argument(parser, streams, cmd, None, argv[w.wopt_index - 1], true);
                return Err(STATUS_INVALID_ARGS);
            }
            ';' => {
                builtin_unexpected_argument(parser, streams, cmd, argv[w.wopt_index - 1], true);
                return Err(STATUS_INVALID_ARGS);
            }
            '?' => {
                builtin_unknown_option(parser, streams, cmd, argv[w.wopt_index - 1], true);
                return Err(STATUS_INVALID_ARGS);
            }
            _ => {
                panic!("unexpected retval from WGetopter");
            }
        }
    }

    if print_help {
        builtin_print_help(parser, streams, cmd);
        return Ok(SUCCESS);
    }

    let operands = &w.argv[w.wopt_index..];
    if operands.len() != 1 {
        streams
            .err
            .appendln(wgettext!("resume: expected one suspension handle"));
        return Err(STATUS_INVALID_ARGS);
    }
    let Some(handle) = SuspensionHandle::parse(operands[0]) else {
        streams.err.appendln(&wgettext_fmt!(
            "resume: %s is not a suspension handle",
            operands[0]
        ));
        return Err(STATUS_INVALID_ARGS);
    };
    let suspension = match parser.consume_suspension(handle) {
        SuspensionResolution::Unknown => {
            streams.err.appendln(&wgettext_fmt!(
                "resume: %s denotes no suspension",
                operands[0]
            ));
            return Err(STATUS_CMD_ERROR);
        }
        SuspensionResolution::Consumed => {
            streams.err.appendln(&wgettext_fmt!(
                "resume: %s: the suspension is consumed",
                operands[0]
            ));
            return Err(STATUS_CMD_ERROR);
        }
        SuspensionResolution::Available(record) => record,
    };

    if streams.out.flush_and_check_error() != STATUS_CMD_OK {
        return Err(STATUS_CMD_ERROR);
    }
    match suspension.form {
        SuspensionForm::Task => resume_task(parser, streams, &suspension),
        SuspensionForm::Stream | SuspensionForm::Command => {
            let produces_with_tasks = suspension
                .job()
                .and_then(|job| parser.job_with_internal_id(job))
                .is_some_and(|job| parser.job_has_live_tasks(&job));
            if produces_with_tasks {
                resume_record_with_tasks(parser, streams, &suspension)
            } else if suspension.form == SuspensionForm::Stream {
                resume_stream(parser, streams, &suspension)
            } else {
                resume_command(parser, streams, &suspension)
            }
        }
    }
}

/// Continue the task a suspension retains and hand it the descriptors of the resuming command.
///
/// The resumed segment writes through the descriptors the `resume` command would write through, so
/// its output reaches this command's output without a relay, except for a destination the shell
/// holds in memory, whose bytes this command drains from a pipe. Return at the point at which the
/// task next stops, with that point's status.
fn resume_task(
    parser: &mut Parser,
    streams: &mut IoStreams,
    suspension: &SuspensionRecord,
) -> BuiltinResult {
    let Some(continuation) = suspension.take_continuation() else {
        streams.err.appendln(wgettext!(
            "resume: the suspension retains no evaluation state"
        ));
        return Err(STATUS_CMD_ERROR);
    };
    if streams.err.flush_and_check_error() != STATUS_CMD_OK {
        return Err(STATUS_CMD_ERROR);
    }
    let Some((segment_chain, relays)) = handoff_chain(streams.io_chain) else {
        perror_nix("pipe", nix::Error::last());
        return Err(STATUS_CMD_ERROR);
    };
    let Some((task_id, job_id)) = parser.start_resumed_task(continuation, &segment_chain) else {
        streams
            .err
            .appendln(wgettext!("resume: the suspended task is gone"));
        return Err(STATUS_CMD_ERROR);
    };
    drive_resumed_task(parser, streams, task_id, &relays);
    let status = match parser.task_point_status(task_id) {
        Some(status) => status,
        None => job_id
            .and_then(|job| parser.task_stage_status(job, task_id))
            .unwrap_or(0),
    };
    finish_outputs(streams)?;
    BuiltinResult::from_dynamic(status)
}

/// Run the resumed task `task_id` to its next suspension or completion, draining `relays`.
fn drive_resumed_task(
    parser: &mut Parser,
    streams: &mut IoStreams,
    task_id: TaskId,
    relays: &[HandoffRelay],
) {
    loop {
        let _ = parser.run_scheduler(None);
        drain_handoff_relays(streams, relays);
        match parser.task_lifecycle_of(task_id) {
            None | Some(TaskLifecycle::Suspended) | Some(TaskLifecycle::Finished) => return,
            Some(TaskLifecycle::Blocked) => {
                if !parser.scheduler_has_runnable_tasks() && !parser.wait_for_task_event() {
                    return;
                }
            }
            Some(TaskLifecycle::Runnable) | Some(TaskLifecycle::Running) => (),
        }
    }
}

/// Append the bytes the resumed segment wrote into its in-memory destinations.
fn drain_handoff_relays(streams: &mut IoStreams, relays: &[HandoffRelay]) {
    let mut buffer = [0u8; 4096];
    for relay in relays {
        loop {
            match read(relay.read.as_fd(), &mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    let target = if relay.fd == STDERR_FILENO {
                        &mut *streams.err
                    } else {
                        &mut *streams.out
                    };
                    if !target.append(&bytes2wcstring(&buffer[..count])) {
                        break;
                    }
                }
                Err(nix::Error::EINTR) => continue,
                Err(_) => break,
            }
        }
    }
}

/// Where the resuming command sends a recorded output descriptor.
#[derive(Clone, Copy)]
enum RelayDestination {
    /// A descriptor of the resuming command.
    Descriptor(RawFd),
    /// The command's standard output or standard error.
    Stream { stderr: bool },
    /// The command discards the bytes.
    Discard,
}

/// One recorded descriptor the resuming command moves bytes across.
struct RelayEndpoint {
    /// The shell's end of the recorded descriptor, while either side is open.
    shell_end: Option<Arc<OwnedFd>>,
    /// The side the suspended evaluation uses.
    direction: SuspensionDirection,
    /// Where the recorded output goes.
    destination: RelayDestination,
    /// The resuming command's descriptor the recorded input comes from.
    source: Option<RawFd>,
    /// Bytes read from `source` and not yet written to the recorded input.
    pending_input: Vec<u8>,
    /// Bytes read from the recorded output and not yet written to its destination.
    pending_output: Vec<u8>,
    /// Whether the recorded output has more bytes to come.
    output_open: bool,
    /// Whether the recorded input accepts more bytes.
    input_open: bool,
}

/// Move a descriptor-only suspension whose producer is a task to the resuming command.
///
/// A task produces only while the scheduler runs it, so this relay drives the scheduler and waits
/// on the producer's events instead of blocking on the recorded descriptors alone. It returns when
/// the producing job is suspended or complete and every byte the recorded output held has reached
/// its destination.
fn resume_record_with_tasks(
    parser: &mut Parser,
    streams: &mut IoStreams,
    suspension: &SuspensionRecord,
) -> BuiltinResult {
    let mut endpoints = relay_endpoints(streams, suspension.take_all_descriptors());
    let job = suspension
        .job()
        .and_then(|job| parser.job_with_internal_id(job));
    loop {
        let _ = parser.run_scheduler(None);
        for endpoint in &mut endpoints {
            relay_drain(endpoint, streams);
            relay_feed(endpoint);
        }
        let producer_stopped = job.as_ref().is_none_or(|job| {
            parser.job_with_internal_id(job.internal_job_id).is_none()
                || job.is_completed()
                || parser.job_is_suspended(job)
        });
        let moving = endpoints.iter().any(|endpoint| {
            !endpoint.pending_input.is_empty() || !endpoint.pending_output.is_empty()
        });
        if producer_stopped && !moving {
            break;
        }
        match relay_wait_fd(&endpoints) {
            Some(fd) => {
                let _ = parser.wait_for_task_events_or_fd(fd);
            }
            None => {
                if !parser.scheduler_has_runnable_tasks() {
                    break;
                }
            }
        }
    }
    let status = match &job {
        Some(job) if job.is_completed() => job.statuses().map_or(0, |statuses| statuses.status),
        Some(job) => parser.job_suspended_status(job).unwrap_or(0),
        None => 0,
    };
    finish_outputs(streams)?;
    BuiltinResult::from_dynamic(status)
}

/// Return the endpoints of the recorded descriptors the suspension still holds.
fn relay_endpoints(
    streams: &IoStreams,
    descriptors: BTreeMap<RawFd, (SuspensionDirection, Arc<OwnedFd>)>,
) -> Vec<RelayEndpoint> {
    let destinations = captured_destinations(streams.io_chain);
    let mut endpoints = Vec::new();
    for (fd, (direction, shell_end)) in descriptors {
        if make_fd_nonblocking(shell_end.as_raw_fd()).is_err() {
            continue;
        }
        let destination = relay_destination(streams, &destinations, fd);
        let source = match direction {
            SuspensionDirection::Out => None,
            SuspensionDirection::In | SuspensionDirection::InOut => relay_source(streams, fd),
        };
        let input_open = matches!(
            direction,
            SuspensionDirection::In | SuspensionDirection::InOut
        ) && source.is_some();
        let output_open = matches!(
            direction,
            SuspensionDirection::Out | SuspensionDirection::InOut
        );
        // An input the command has no source for is closed, so the suspended evaluation reads end
        // of file.
        let shell_end = (input_open || output_open).then_some(shell_end);
        endpoints.push(RelayEndpoint {
            shell_end,
            direction,
            destination,
            source,
            pending_input: Vec::new(),
            pending_output: Vec::new(),
            output_open,
            input_open,
        });
    }
    endpoints
}

/// Return where the resuming command sends the recorded output of `fd`.
fn relay_destination(
    streams: &IoStreams,
    destinations: &[CaptureDestination; 3],
    fd: RawFd,
) -> RelayDestination {
    let stream_destination = |stderr: bool| {
        let destination =
            &destinations[if stderr { STDERR_FILENO } else { STDOUT_FILENO } as usize];
        match destination {
            CaptureDestination::Descriptor(fd) => RelayDestination::Descriptor(*fd),
            CaptureDestination::Capture(_) => RelayDestination::Stream { stderr },
            CaptureDestination::Discard => RelayDestination::Discard,
        }
    };
    match fd {
        STDOUT_FILENO => stream_destination(false),
        // A stream suspension records the producer's standard input as descriptor 0 and the
        // command writes that stream to its standard output.
        STDIN_FILENO => stream_destination(false),
        STDERR_FILENO => stream_destination(true),
        _ => match streams.io_chain.resolve_fd(fd) {
            Some(destination) => RelayDestination::Descriptor(destination),
            None => RelayDestination::Discard,
        },
    }
}

/// Return the resuming command's descriptor the recorded input of `fd` comes from.
fn relay_source(streams: &IoStreams, fd: RawFd) -> Option<RawFd> {
    if fd == STDIN_FILENO {
        if !streams.stdin_is_directly_redirected {
            return None;
        }
        return streams
            .stdin_file
            .as_ref()
            .map(|stdin| stdin.as_fd().as_raw_fd());
    }
    streams.io_chain.resolve_fd(fd)
}

/// Write the bytes the recorded input accepts, and read more from the command's descriptor.
fn relay_feed(endpoint: &mut RelayEndpoint) {
    if !endpoint.input_open {
        return;
    }
    let Some(source) = endpoint.source else {
        endpoint.input_open = false;
        return;
    };
    let Some(shell_end) = endpoint.shell_end.clone() else {
        endpoint.input_open = false;
        return;
    };
    loop {
        if !endpoint.pending_input.is_empty() {
            if !poll_fd_ready_or_hangup(shell_end.as_raw_fd(), Readiness::Writable) {
                return;
            }
            match write(shell_end.as_fd(), &endpoint.pending_input) {
                Ok(0) => endpoint.input_open = false,
                Ok(count) => {
                    endpoint.pending_input.drain(..count);
                    if !endpoint.pending_input.is_empty() {
                        return;
                    }
                    continue;
                }
                Err(nix::Error::EINTR) => continue,
                Err(nix::Error::EAGAIN) => return,
                Err(_) => endpoint.input_open = false,
            }
            if !endpoint.input_open {
                return;
            }
        }
        if !poll_fd_ready_or_hangup(source, Readiness::Readable) {
            return;
        }
        let mut buffer = [0u8; 4096];
        // The source descriptor belongs to the resuming command and outlives this call.
        let source = unsafe { BorrowedFd::borrow_raw(source) };
        match read(source, &mut buffer) {
            Ok(0) => {
                relay_close_input(endpoint);
                return;
            }
            Ok(count) => endpoint.pending_input.extend_from_slice(&buffer[..count]),
            Err(nix::Error::EINTR) => continue,
            Err(nix::Error::EAGAIN) => return,
            Err(_) => {
                relay_close_input(endpoint);
                return;
            }
        }
    }
}

/// Report the end of the resuming command's input to the suspended evaluation.
fn relay_close_input(endpoint: &mut RelayEndpoint) {
    endpoint.input_open = false;
    let Some(shell_end) = endpoint.shell_end.as_ref() else {
        return;
    };
    match endpoint.direction {
        // The suspended evaluation reads this descriptor: closing the recorded write end is its end
        // of file.
        SuspensionDirection::In => endpoint.shell_end = None,
        // A duplex endpoint has no end of file: half-close its write direction.
        SuspensionDirection::InOut => {
            // SAFETY: `shutdown` only inspects the recorded descriptor's socket state.
            let _ = unsafe { libc::shutdown(shell_end.as_raw_fd(), SHUT_WR) };
        }
        SuspensionDirection::Out => (),
    }
}

/// Write the bytes the recorded output produces to its destination.
fn relay_drain(endpoint: &mut RelayEndpoint, streams: &mut IoStreams) {
    let Some(shell_end) = endpoint.shell_end.clone() else {
        endpoint.output_open = false;
        return;
    };
    loop {
        if !endpoint.pending_output.is_empty() {
            match endpoint.destination {
                RelayDestination::Discard => endpoint.pending_output.clear(),
                RelayDestination::Stream { stderr } => {
                    let target = if stderr {
                        &mut *streams.err
                    } else {
                        &mut *streams.out
                    };
                    target.append(&bytes2wcstring(&endpoint.pending_output));
                    endpoint.pending_output.clear();
                }
                RelayDestination::Descriptor(fd) => {
                    if !poll_fd_ready_or_hangup(fd, Readiness::Writable) {
                        return;
                    }
                    // The destination descriptor belongs to the resuming command and outlives this
                    // call.
                    let destination = unsafe { BorrowedFd::borrow_raw(fd) };
                    match write(destination, &endpoint.pending_output) {
                        Ok(0) => endpoint.pending_output.clear(),
                        Ok(count) => {
                            endpoint.pending_output.drain(..count);
                            if !endpoint.pending_output.is_empty() {
                                return;
                            }
                            continue;
                        }
                        Err(nix::Error::EINTR) => continue,
                        Err(nix::Error::EAGAIN) => return,
                        Err(_) => {
                            endpoint.pending_output.clear();
                            endpoint.output_open = false;
                            return;
                        }
                    }
                }
            }
            if !endpoint.output_open {
                return;
            }
        }
        if !endpoint.output_open {
            return;
        }
        if !poll_fd_ready_or_hangup(shell_end.as_raw_fd(), Readiness::Readable) {
            return;
        }
        let mut buffer = [0u8; 4096];
        match read(shell_end.as_fd(), &mut buffer) {
            Ok(0) => {
                endpoint.output_open = false;
                return;
            }
            Ok(count) => endpoint.pending_output.extend_from_slice(&buffer[..count]),
            Err(nix::Error::EINTR) => continue,
            Err(_) => {
                endpoint.output_open = false;
                return;
            }
        }
    }
}

/// Return a descriptor the relay waits on for the next byte or byte of room.
fn relay_wait_fd(endpoints: &[RelayEndpoint]) -> Option<RawFd> {
    if let Some(shell_end) = endpoints
        .iter()
        .find(|endpoint| {
            endpoint.output_open
                && endpoint.pending_output.is_empty()
                && endpoint.shell_end.is_some()
        })
        .and_then(|endpoint| endpoint.shell_end.as_ref())
    {
        return Some(shell_end.as_raw_fd());
    }
    endpoints
        .iter()
        .find(|endpoint| endpoint.input_open && endpoint.pending_input.is_empty())
        .and_then(|endpoint| endpoint.source)
}

/// Link a stream suspension's descriptor to the command's standard output.
fn resume_stream(
    parser: &mut Parser,
    streams: &mut IoStreams,
    suspension: &SuspensionRecord,
) -> BuiltinResult {
    let Some((direction, suspended_stream)) = suspension.take_descriptor(STDIN_FILENO) else {
        streams
            .err
            .appendln(wgettext!("resume: the suspension records no stream"));
        return Err(STATUS_CMD_ERROR);
    };
    if direction != SuspensionDirection::Out {
        streams
            .err
            .appendln(wgettext!("resume: the suspension records no stream"));
        return Err(STATUS_CMD_ERROR);
    }
    let Some(wakeup) = RelayWakeup::new() else {
        perror_nix("pipe", nix::Error::last());
        return Err(STATUS_CMD_ERROR);
    };

    let (sender, receiver) = channel::<(bool, Vec<u8>)>();
    let result = thread::scope(|scope| {
        let thread_wakeup = wakeup.thread_handle();
        thread_wakeup.started();
        let sender = RelaySender {
            sender,
            wakeup: thread_wakeup.clone(),
        };
        let sink = stdout_sink(streams);
        let relay = scope.spawn(move || {
            let result = relay_to_sink(suspended_stream, sink, false, &sender);
            thread_wakeup.finished();
            result
        });
        let received = receive_output(parser, streams, &receiver, &wakeup);
        let joined = match relay.join() {
            Ok(result) => result,
            Err(_) => Err(nix::Error::EIO),
        };
        received.and(joined)
    });
    result.map_err(|err| {
        if err != nix::Error::EPIPE {
            perror_nix("resume", err);
        }
        STATUS_CMD_ERROR
    })?;
    finish_outputs(streams)
}

/// Link a command suspension's descriptors to the command's own descriptors.
fn resume_command(
    parser: &mut Parser,
    streams: &mut IoStreams,
    suspension: &SuspensionRecord,
) -> BuiltinResult {
    let descriptors = suspension.take_all_descriptors();
    let has_duplex = descriptors
        .values()
        .any(|(direction, _)| *direction == SuspensionDirection::InOut);
    let duplex_output_count = if streams.stdin_file.is_some() {
        descriptors
            .values()
            .filter(|(direction, _)| *direction == SuspensionDirection::InOut)
            .count()
    } else {
        0
    };
    let remaining_duplex_outputs = Arc::new(AtomicUsize::new(duplex_output_count));
    let completion_pipe = if has_duplex && streams.stdin_file.is_some() {
        let Ok(pipes) = make_autoclose_pipes() else {
            perror_nix("pipe", nix::Error::last());
            return Err(STATUS_CMD_ERROR);
        };
        Some(pipes)
    } else {
        None
    };
    let (completion_read, completion_write) = match completion_pipe {
        Some(pipes) => (Some(pipes.read), Some(pipes.write)),
        None => (None, None),
    };
    let Some(wakeup) = RelayWakeup::new() else {
        perror_nix("pipe", nix::Error::last());
        return Err(STATUS_CMD_ERROR);
    };
    let (sender, receiver) = channel::<(bool, Vec<u8>)>();
    let result = thread::scope(|scope| {
        let mut relays: Vec<ScopedJoinHandle<'_, Result<(), nix::Error>>> = Vec::new();
        let mut stdin_targets: Vec<StdinTarget> = Vec::new();
        let sender = RelaySender {
            sender,
            wakeup: wakeup.thread_handle(),
        };

        for (descriptor, (direction, stream)) in descriptors {
            match direction {
                SuspensionDirection::In => {
                    if descriptor == STDIN_FILENO {
                        if streams.stdin_is_directly_redirected {
                            let Some(stdin_file) = streams.stdin_file.as_ref() else {
                                continue;
                            };
                            if has_duplex {
                                stdin_targets.push(StdinTarget {
                                    descriptor: stream,
                                    kind: StdinTargetKind::SourceStandardInput,
                                });
                            } else {
                                match dup(stdin_file.as_fd()) {
                                    Ok(source) => {
                                        let thread_wakeup = wakeup.thread_handle();
                                        thread_wakeup.started();
                                        relays.push(scope.spawn(move || {
                                            let result = relay(source.as_fd(), stream.as_fd());
                                            thread_wakeup.finished();
                                            result
                                        }));
                                    }
                                    Err(err) => {
                                        perror_nix("dup", err);
                                        return Err(err);
                                    }
                                }
                            }
                        }
                        // Otherwise the feed end drops here and the pipeline reads end of file.
                    } else {
                        let Some(source_fd) = streams.io_chain.resolve_fd(descriptor) else {
                            continue;
                        };
                        let thread_wakeup = wakeup.thread_handle();
                        thread_wakeup.started();
                        relays.push(scope.spawn(move || {
                            // The source descriptor belongs to the command's io chain and outlives
                            // this call.
                            let source = unsafe { BorrowedFd::borrow_raw(source_fd) };
                            let result = relay(source, stream.as_fd());
                            thread_wakeup.finished();
                            result
                        }));
                    }
                }
                SuspensionDirection::Out => {
                    let sink = descriptor_sink(streams, descriptor);
                    let is_stderr = descriptor == STDERR_FILENO;
                    let sender = sender.clone();
                    let thread_wakeup = wakeup.thread_handle();
                    thread_wakeup.started();
                    relays.push(scope.spawn(move || {
                        let result = relay_to_sink(stream, sink, is_stderr, &sender);
                        thread_wakeup.finished();
                        result
                    }));
                }
                SuspensionDirection::InOut => {
                    let Some(stdin_file) = streams.stdin_file.as_ref() else {
                        // SAFETY: `shutdown` only inspects the descriptor table;
                        // the descriptor belongs to this record and is valid here.
                        let _ = unsafe { libc::shutdown(stream.as_raw_fd(), SHUT_WR) };
                        drop(stream);
                        continue;
                    };
                    let _ = stdin_file;
                    let Ok(recorded_output) = dup(stream.as_fd()) else {
                        perror_nix("dup", nix::Error::last());
                        return Err(nix::Error::last());
                    };

                    stdin_targets.push(StdinTarget {
                        descriptor: stream,
                        kind: StdinTargetKind::DuplexEndpoint,
                    });
                    let output_sender = sender.clone();
                    let sink = stdout_sink(streams);
                    let remaining_duplex_outputs = Arc::clone(&remaining_duplex_outputs);
                    let completion = match completion_write.as_ref() {
                        Some(completion_write) => match dup(completion_write.as_fd()) {
                            Ok(completion) => Some(completion),
                            Err(err) => {
                                perror_nix("dup", err);
                                return Err(err);
                            }
                        },
                        None => None,
                    };
                    let thread_wakeup = wakeup.thread_handle();
                    thread_wakeup.started();
                    relays.push(scope.spawn(move || {
                        let result = match relay_to_sink(
                            Arc::new(recorded_output),
                            sink,
                            false,
                            &output_sender,
                        ) {
                            Err(nix::Error::EIO) => Ok(()),
                            result => result,
                        };
                        if remaining_duplex_outputs.fetch_sub(1, Ordering::Relaxed) == 1 {
                            if let Some(completion) = completion {
                                let _ = write_all(completion.as_fd(), &[1]);
                            }
                        }
                        thread_wakeup.finished();
                        result
                    }));
                }
            }
        }
        drop(sender);

        let stdin_thread = if stdin_targets.is_empty() {
            None
        } else {
            let Some(stdin_file) = streams.stdin_file.as_ref() else {
                return Err(nix::Error::EBADF);
            };
            let Ok(stdin_descriptor) = dup(stdin_file.as_fd()) else {
                perror_nix("dup", nix::Error::last());
                return Err(nix::Error::last());
            };
            let Some(completion_read) = completion_read else {
                return Err(nix::Error::EBADF);
            };
            let thread_wakeup = wakeup.thread_handle();
            thread_wakeup.started();
            Some(scope.spawn(move || {
                let result = (|| -> Result<(), nix::Error> {
                    let mut buffer = [0u8; 4096];
                    loop {
                        if !stdin_or_completion_ready(
                            stdin_descriptor.as_raw_fd(),
                            completion_read.as_raw_fd(),
                        ) {
                            break;
                        }
                        match read(stdin_descriptor.as_fd(), &mut buffer) {
                            Ok(0) => break,
                            Ok(count) => {
                                for target in &stdin_targets {
                                    write_all(target.descriptor.as_fd(), &buffer[..count])?;
                                }
                            }
                            Err(nix::Error::EINTR) => continue,
                            Err(err) => return Err(err),
                        }
                    }
                    for target in &stdin_targets {
                        if target.kind == StdinTargetKind::SourceStandardInput {
                            continue;
                        }
                        // SAFETY: each target is a live recorded descriptor; shutdown
                        // only changes a socket's write direction and reports ENOTSOCK
                        // for the other descriptor kinds.
                        let shutdown =
                            unsafe { libc::shutdown(target.descriptor.as_raw_fd(), SHUT_WR) };
                        if shutdown != 0 {
                            // A pty has no half-close. In canonical mode EOT ends the
                            // slave's input without closing the master's output side.
                            let _ = write_all(target.descriptor.as_fd(), &[0x04]);
                        }
                    }
                    Ok(())
                })();
                thread_wakeup.finished();
                result
            }))
        };

        let mut first_error = None;
        if let Err(err) = receive_output(parser, streams, &receiver, &wakeup) {
            first_error = Some(err);
        }
        for relay in relays {
            match relay.join() {
                Ok(Ok(())) => {}
                Ok(Err(err)) if err != nix::Error::EPIPE => {
                    first_error = first_error.or(Some(err));
                }
                Ok(Err(_)) => {}
                Err(_) => {
                    first_error = first_error.or(Some(nix::Error::EIO));
                }
            }
        }
        if let Some(stdin_thread) = stdin_thread {
            match stdin_thread.join() {
                Ok(Ok(())) => {}
                Ok(Err(err)) if err != nix::Error::EPIPE => {
                    first_error = first_error.or(Some(err));
                }
                Ok(Err(_)) => {}
                Err(_) => {
                    first_error = first_error.or(Some(nix::Error::EIO));
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    });
    result.map_err(|err| {
        if err != nix::Error::EPIPE {
            perror_nix("resume", err);
        }
        STATUS_CMD_ERROR
    })?;
    finish_outputs(streams)
}

/// Append every channel record to the command's output streams.
///
/// The resuming task runs the scheduler while the relay threads work, so the tasks a relayed
/// stream feeds keep running; the relay threads wake it through `wakeup`.
fn receive_output(
    parser: &mut Parser,
    streams: &mut IoStreams,
    receiver: &std::sync::mpsc::Receiver<(bool, Vec<u8>)>,
    wakeup: &RelayWakeup,
) -> Result<(), nix::Error> {
    loop {
        drain_output_records(streams, receiver)?;
        if wakeup.remaining.load(Ordering::SeqCst) == 0 {
            return drain_output_records(streams, receiver);
        }
        pump_tasks_until_wakeup(parser, wakeup.read.as_raw_fd());
    }
}

/// Append the records the relay has sent so far.
fn drain_output_records(
    streams: &mut IoStreams,
    receiver: &std::sync::mpsc::Receiver<(bool, Vec<u8>)>,
) -> Result<(), nix::Error> {
    while let Ok((is_stderr, data)) = receiver.try_recv() {
        let target = if is_stderr {
            &mut *streams.err
        } else {
            &mut *streams.out
        };
        if !target.append(&bytes2wcstring(&data)) {
            return Err(nix::Error::EIO);
        }
    }
    Ok(())
}

/// Run the tasks that can run until a relay thread wakes the resuming task.
///
/// The resuming task records `fd` as the event it waits for, so the scheduler's wait covers the
/// relay's wakeup pipe as well as the events of the tasks it runs.
fn pump_tasks_until_wakeup(parser: &mut Parser, fd: RawFd) {
    let current = parser.current_task_id();
    parser.register_blocked(current, WaitReason::Readable(fd));
    parser.run_scheduler_until(current);
    parser.forget_blocked(current);
}

/// Flush the command's output streams and report a write failure.
fn finish_outputs(streams: &mut IoStreams) -> BuiltinResult {
    let out = streams.out.flush_and_check_error();
    let err = streams.err.flush_and_check_error();
    if out == STATUS_CMD_OK && err == STATUS_CMD_OK {
        Ok(SUCCESS)
    } else {
        Err(STATUS_CMD_ERROR)
    }
}

/// Where a relayed stream is written.
#[derive(Clone, Copy)]
enum Sink {
    /// A descriptor of the shell.
    Fd(RawFd),
    /// A channel to the builtin, which appends the bytes to its output stream.
    Channel,
    /// The stream has no destination here.
    Closed,
}

/// Return the sink of the command's standard output.
fn stdout_sink(streams: &IoStreams) -> Sink {
    streams.out.fd().map_or(Sink::Channel, Sink::Fd)
}

/// Return the sink of the command's standard error.
fn stderr_sink(streams: &IoStreams) -> Sink {
    streams.err.fd().map_or(Sink::Channel, Sink::Fd)
}

/// Return the sink of the command's descriptor `descriptor`.
fn descriptor_sink(streams: &IoStreams, descriptor: RawFd) -> Sink {
    if descriptor == STDOUT_FILENO {
        stdout_sink(streams)
    } else if descriptor == STDERR_FILENO {
        stderr_sink(streams)
    } else {
        streams
            .io_chain
            .resolve_fd(descriptor)
            .map_or(Sink::Closed, Sink::Fd)
    }
}

/// Relay `stream` to `sink`, tagging channel records with `is_stderr`.
fn relay_to_sink(
    stream: Arc<OwnedFd>,
    sink: Sink,
    is_stderr: bool,
    sender: &RelaySender,
) -> Result<(), nix::Error> {
    match sink {
        Sink::Fd(target_fd) => {
            // The target descriptor belongs to the shell and outlives this call.
            let target = unsafe { BorrowedFd::borrow_raw(target_fd) };
            relay(stream.as_fd(), target)
        }
        Sink::Channel => relay_to_channel(stream, is_stderr, sender),
        Sink::Closed => Ok(()),
    }
}

/// Move everything `source` produces into `target`. A closed reader ends the relay.
fn relay(source: BorrowedFd<'_>, target: BorrowedFd<'_>) -> Result<(), nix::Error> {
    use nix::fcntl::{SpliceFFlags, splice};

    loop {
        match splice(
            source,
            None,
            target,
            None,
            128 * 1024,
            SpliceFFlags::empty(),
        ) {
            Ok(0) => return Ok(()),
            Ok(_) => continue,
            Err(nix::Error::EINTR) => continue,
            Err(nix::Error::EPIPE | nix::Error::EBADF) => return Ok(()),
            Err(nix::Error::EINVAL | nix::Error::ENOSYS | nix::Error::ENOTSUP) => {
                return copy(source, target);
            }
            Err(err) => return Err(err),
        }
    }
}

/// Copy everything `source` produces to `target`.
fn copy(source: BorrowedFd<'_>, target: BorrowedFd<'_>) -> Result<(), nix::Error> {
    let mut buffer = [0u8; 4096];
    loop {
        match read(source, &mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => write_all(target, &buffer[..count])?,
            Err(nix::Error::EINTR) => continue,
            Err(nix::Error::EBADF) => return Ok(()),
            Err(err) => return Err(err),
        }
    }
}

/// Write `data` to `target`, treating a closed reader as the end of the relay.
fn write_all(target: BorrowedFd<'_>, mut data: &[u8]) -> Result<(), nix::Error> {
    while !data.is_empty() {
        match nix::unistd::write(target, data) {
            Ok(0) => return Ok(()),
            Ok(count) => data = &data[count..],
            Err(nix::Error::EINTR) => continue,
            Err(nix::Error::EPIPE | nix::Error::EBADF) => return Ok(()),
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Send everything `stream` produces to `sender` in chunks.
fn relay_to_channel(
    stream: Arc<OwnedFd>,
    is_stderr: bool,
    sender: &RelaySender,
) -> Result<(), nix::Error> {
    let mut buffer = [0u8; 4096];
    loop {
        match read(stream.as_fd(), &mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => {
                if !sender.send(is_stderr, buffer[..count].to_vec()) {
                    return Ok(());
                }
            }
            Err(nix::Error::EINTR) => continue,
            Err(nix::Error::EBADF) => return Ok(()),
            Err(err) => return Err(err),
        }
    }
}
