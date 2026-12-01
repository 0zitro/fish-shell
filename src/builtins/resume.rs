//! Implementation of the `resume` builtin.

use super::prelude::*;
use crate::exec::{
    CaptureDestination, HandoffRelay, ResumeDestination, ResumeEndpoint, ResumeOperation,
    StageOperation, StdinFeed, captured_destinations, handoff_chain,
};
use crate::fd_ready_set::{Readiness, poll_fd_ready_or_hangup};
use crate::fds::make_fd_nonblocking;
use crate::io::{IoMode, SeparationType};
use crate::parse_execution::OperationStep;
use crate::proc::{
    InternalJobId, SuspensionDirection, SuspensionForm, SuspensionHandle, SuspensionRecord,
    SuspensionResolution,
};
use crate::task::{DescriptorWait, TaskId, TaskLifecycle, WaitReason};
use crate::wutil::perror_nix;
use fish_widestring::bytes2wcstring;
use libc::{SHUT_WR, STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO};
use nix::unistd::{read, write};
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, RawFd};

/// Consume a suspension and continue it with the command's descriptors.
///
/// A task suspension hands the resumed segment the command's descriptors and runs the task to its
/// next stop. A descriptor-only suspension moves the recorded bytes across the stage's blocking
/// operation, so the task blocks on the descriptors and the producing job while the scheduler runs
/// whatever the stream feeds.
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
            let handoff = pipeline_handoff(parser, streams, &suspension);
            let operation = descriptor_operation(parser, streams, &suspension, handoff);
            parser.set_task_operation(
                parser.current_task_id(),
                StageOperation::Resume(Box::new(operation)),
            );
            Ok(SUCCESS)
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

/// The pipeline input a resumed stream hands to the next stage of its job.
///
/// A shell-evaluated consumer stage runs only after the resuming task has stopped, so a relay from
/// the resuming command into the consumer's pipe could fill the pipe and wait for a stage that
/// cannot run yet. The recorded stream is handed to the consumer instead: the producer writes into
/// the recorded descriptor and the consumer reads it directly.
struct PipelineHandoff {
    /// The job whose next stage reads the recorded stream.
    job: InternalJobId,
    /// The index of that stage among the job's processes.
    stage: usize,
    /// The resuming command's descriptor that carries the pipeline edge.
    edge: RawFd,
}

/// Return the pipeline edge a resuming command hands to its next in-place stage, when there is one.
fn pipeline_handoff(
    parser: &Parser,
    streams: &IoStreams,
    suspension: &SuspensionRecord,
) -> Option<PipelineHandoff> {
    // A producing job whose stages are tasks needs the scheduler to run; the consumer's blocking
    // read holds the evaluating task, so the producer cannot be handed to it.
    let producer = suspension.job()?;
    let producing_job = parser.job_with_internal_id(producer)?;
    if parser.job_has_live_tasks(&producing_job) {
        return None;
    }
    let job_id = parser.current_stage_job()?;
    let job = parser.job_with_internal_id(job_id)?;
    let task_id = parser.current_task_id();
    let stage = job
        .processes()
        .iter()
        .position(|process| process.task_id.get() == Some(&task_id))?;
    let process = &job.processes()[stage];
    if !process.is_task_stage() || process.is_last_in_job {
        return None;
    }
    let next = job.processes().get(stage + 1)?;
    // Only the stage the job frame evaluates in place waits for this task to stop; a task stage or
    // a process stage consumes the pipe concurrently and needs no hand-off.
    if !next.is_internal() || next.is_task_stage() {
        return None;
    }
    // A consumer that redirects its standard input reads that redirection, not the pipeline edge.
    if next
        .redirection_specs()
        .iter()
        .any(|redirection| redirection.fd == STDIN_FILENO)
    {
        return None;
    }
    // The edge is the pipeline pipe the job frame created for this stage's standard output; a
    // user redirection of it uses another descriptor kind and is not a pipeline edge.
    let edge = streams.io_chain.io_for_fd(STDOUT_FILENO)?;
    if edge.io_mode() != IoMode::Pipe {
        return None;
    }
    Some(PipelineHandoff {
        job: job_id,
        stage: stage + 1,
        edge: edge.source_fd(),
    })
}

/// Return the operation that moves a descriptor-only suspension's recorded bytes.
fn descriptor_operation(
    parser: &mut Parser,
    streams: &IoStreams,
    suspension: &SuspensionRecord,
    handoff: Option<PipelineHandoff>,
) -> ResumeOperation {
    let descriptors = suspension.take_all_descriptors();
    let destinations = captured_destinations(streams.io_chain);
    let stdin_source = streams
        .stdin_file
        .as_ref()
        .map(|stdin| stdin.as_fd().as_raw_fd());
    let mut endpoints = Vec::with_capacity(descriptors.len());
    let mut feeds_stdin = false;
    for (fd, (direction, shell_end)) in descriptors {
        let destination = match direction {
            SuspensionDirection::Out => resume_destination(streams, &destinations, fd),
            SuspensionDirection::In => ResumeDestination::Discard,
            // A duplex endpoint takes the command's standard input and writes to its standard
            // output; the recorded descriptor carries both directions of the suspended stream.
            SuspensionDirection::InOut => stream_destination(&destinations, false),
        };
        // The recorded stream that would be written to the pipeline edge goes to the stage that
        // reads the edge instead, so the stream is not relayed through this command.
        if let Some(handoff) = &handoff
            && direction != SuspensionDirection::In
            && let ResumeDestination::Descriptor(edge) = &destination
            && *edge == handoff.edge
        {
            let Ok(stdin) = nix::unistd::dup(shell_end.as_fd()) else {
                continue;
            };
            parser.record_stage_handoff(handoff.job, handoff.stage, stdin);
            continue;
        }
        if make_fd_nonblocking(shell_end.as_raw_fd()).is_err() {
            continue;
        }
        // The command's standard input feeds the recorded standard input and every duplex
        // endpoint; a recorded input above 2 is fed from the command's same descriptor.
        let (source, fed_from_stdin) = match direction {
            SuspensionDirection::Out => (None, false),
            SuspensionDirection::In if fd == STDIN_FILENO => (
                None,
                streams.stdin_is_directly_redirected && stdin_source.is_some(),
            ),
            SuspensionDirection::In => (resume_source(streams, fd), false),
            SuspensionDirection::InOut => (None, stdin_source.is_some()),
        };
        let input_open = matches!(
            direction,
            SuspensionDirection::In | SuspensionDirection::InOut
        ) && (source.is_some() || fed_from_stdin);
        let output_open = matches!(
            direction,
            SuspensionDirection::Out | SuspensionDirection::InOut
        );
        // A duplex endpoint the command has no input for is half-closed at once: the suspended
        // evaluation reads its end of file.
        if direction == SuspensionDirection::InOut && !input_open {
            half_close(&shell_end);
        }
        // An input the command has no source for is closed, so the suspended evaluation reads end
        // of file.
        let shell_end = (input_open || output_open).then_some(shell_end);
        if fed_from_stdin {
            feeds_stdin = true;
        }
        endpoints.push(ResumeEndpoint {
            shell_end,
            direction,
            destination,
            source,
            stdin_fed: fed_from_stdin,
            pending_input: Vec::new(),
            pending_output: Vec::new(),
            output_open,
            input_open,
        });
    }
    let stdin = if feeds_stdin {
        stdin_source.map(|source| StdinFeed { source, open: true })
    } else {
        None
    };
    ResumeOperation {
        endpoints,
        stdin,
        job: suspension.job(),
        failed: false,
    }
}

/// Return where the resuming command sends its standard output or standard error.
fn stream_destination(destinations: &[CaptureDestination; 3], stderr: bool) -> ResumeDestination {
    let destination = &destinations[if stderr { STDERR_FILENO } else { STDOUT_FILENO } as usize];
    match destination {
        CaptureDestination::Descriptor(fd) => ResumeDestination::Descriptor(*fd),
        CaptureDestination::Capture(buffer) => ResumeDestination::Buffer(buffer.clone()),
        CaptureDestination::Discard => ResumeDestination::Discard,
    }
}

/// Return where the resuming command sends the recorded output of `fd`.
fn resume_destination(
    streams: &IoStreams,
    destinations: &[CaptureDestination; 3],
    fd: RawFd,
) -> ResumeDestination {
    match fd {
        // A stream suspension records the producer's standard input as descriptor 0 and the
        // command writes that stream to its standard output.
        STDIN_FILENO | STDOUT_FILENO => stream_destination(destinations, false),
        STDERR_FILENO => stream_destination(destinations, true),
        _ => match streams.io_chain.resolve_fd(fd) {
            Some(fd) => ResumeDestination::Descriptor(fd),
            None => ResumeDestination::Discard,
        },
    }
}

/// Return the resuming command's descriptor the recorded input of `fd` comes from.
fn resume_source(streams: &IoStreams, fd: RawFd) -> Option<RawFd> {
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

/// Advance the operation that moves a descriptor-only suspension's recorded bytes.
pub(crate) fn step_resume_operation(
    parser: &mut Parser,
    operation: &mut ResumeOperation,
) -> OperationStep {
    loop {
        let mut progressed = false;
        let mut failed = false;
        if let Some(mut feed) = operation.stdin.take() {
            progressed |= feed_stdin(&mut operation.endpoints, &mut feed);
            operation.stdin = Some(feed);
        }
        let stdin_open = operation.stdin.as_ref().is_some_and(|feed| feed.open);
        for endpoint in &mut operation.endpoints {
            progressed |= feed_endpoint(endpoint, stdin_open);
            let (moved, endpoint_failed) = drain_endpoint(endpoint);
            progressed |= moved;
            failed |= endpoint_failed;
        }
        operation.failed |= failed;
        if operation.failed {
            return OperationStep::Done(Some(STATUS_CMD_ERROR));
        }
        let pending = operation.endpoints.iter().any(|endpoint| {
            !endpoint.pending_input.is_empty() || !endpoint.pending_output.is_empty()
        });
        let producer_stopped = producer_stopped(parser, operation.job);
        let outputs_closed = !operation
            .endpoints
            .iter()
            .any(|endpoint| endpoint.output_open);
        let done = match operation.job {
            Some(_) => producer_stopped && !pending,
            None => outputs_closed && !pending,
        };
        if done {
            return OperationStep::Done(Some(producer_status(parser, operation.job)));
        }
        if progressed {
            continue;
        }
        let Some(reason) = operation_wait_reason(operation) else {
            return OperationStep::Done(Some(producer_status(parser, operation.job)));
        };
        return OperationStep::Blocked(reason);
    }
}

/// Return whether the producing job has stopped or completed.
fn producer_stopped(parser: &Parser, job: Option<InternalJobId>) -> bool {
    job.is_none_or(|job| {
        parser.job_with_internal_id(job).is_none_or(|job| {
            job.is_completed() || job.is_stopped() || parser.job_is_suspended(&job)
        })
    })
}

/// Return the status a descriptor-only suspension records at its point.
fn producer_status(parser: &Parser, job: Option<InternalJobId>) -> libc::c_int {
    let Some(job) = job.and_then(|job| parser.job_with_internal_id(job)) else {
        return 0;
    };
    if job.is_completed() {
        job.statuses().map_or(0, |statuses| statuses.status)
    } else {
        parser.job_suspended_status(&job).unwrap_or(0)
    }
}

/// Return the events that can make the operation progress.
fn operation_wait_reason(operation: &ResumeOperation) -> Option<WaitReason> {
    let mut waits: Vec<DescriptorWait> = Vec::new();
    let mut push = |fd: RawFd, readiness: Readiness| {
        waits.push(DescriptorWait { fd, readiness });
    };
    if let Some(feed) = &operation.stdin
        && feed.open
    {
        push(feed.source, Readiness::Readable);
    }
    for endpoint in &operation.endpoints {
        if endpoint.output_open && endpoint.pending_output.is_empty() {
            if let Some(shell_end) = &endpoint.shell_end {
                push(shell_end.as_raw_fd(), Readiness::Readable);
            }
        }
        if !endpoint.pending_output.is_empty() {
            if let ResumeDestination::Descriptor(fd) = endpoint.destination {
                push(fd, Readiness::Writable);
            }
        }
        if endpoint.input_open && endpoint.pending_input.is_empty() && !endpoint.stdin_fed {
            if let Some(source) = endpoint.source {
                push(source, Readiness::Readable);
            }
        }
        if !endpoint.pending_input.is_empty() {
            if let Some(shell_end) = &endpoint.shell_end {
                push(shell_end.as_raw_fd(), Readiness::Writable);
            }
        }
    }
    if waits.is_empty() {
        return operation.job.map(WaitReason::job);
    }
    Some(WaitReason::descriptors(waits).with_job(operation.job))
}

/// Feed the recorded inputs that take the command's standard input.
fn feed_stdin(endpoints: &mut [ResumeEndpoint], feed: &mut StdinFeed) -> bool {
    if !feed.open {
        return false;
    }
    let mut progressed = false;
    loop {
        if !poll_fd_ready_or_hangup(feed.source, Readiness::Readable) {
            return progressed;
        }
        let mut buffer = [0u8; 4096];
        // The command's standard input outlives the operation.
        let source = unsafe { BorrowedFd::borrow_raw(feed.source) };
        match read(source, &mut buffer) {
            Ok(0) => {
                feed.open = false;
                return true;
            }
            Ok(count) => {
                for endpoint in endpoints.iter_mut().filter(|endpoint| endpoint.stdin_fed) {
                    if endpoint.input_open {
                        endpoint.pending_input.extend_from_slice(&buffer[..count]);
                    }
                }
                progressed = true;
            }
            Err(nix::Error::EINTR) => continue,
            Err(nix::Error::EAGAIN) => return progressed,
            Err(_) => {
                feed.open = false;
                return true;
            }
        }
    }
}

/// Feed the recorded input from the resuming command's descriptor.
fn feed_endpoint(endpoint: &mut ResumeEndpoint, stdin_open: bool) -> bool {
    if !endpoint.input_open {
        return false;
    }
    let mut progressed = false;
    loop {
        if !endpoint.pending_input.is_empty() {
            let Some(shell_end) = endpoint.shell_end.clone() else {
                endpoint.input_open = false;
                return progressed;
            };
            if !poll_fd_ready_or_hangup(shell_end.as_raw_fd(), Readiness::Writable) {
                return progressed;
            }
            match write(shell_end.as_fd(), &endpoint.pending_input) {
                Ok(0) => {
                    endpoint.input_open = false;
                    return progressed;
                }
                Ok(count) => {
                    endpoint.pending_input.drain(..count);
                    progressed = true;
                    if !endpoint.pending_input.is_empty() {
                        return progressed;
                    }
                    continue;
                }
                Err(nix::Error::EINTR) => continue,
                Err(nix::Error::EAGAIN) => return progressed,
                Err(_) => {
                    endpoint.input_open = false;
                    return progressed;
                }
            }
        }
        if endpoint.stdin_fed {
            // The command's standard input feeds this input; it closes once that stream ends and
            // the bytes it gave have been written.
            if !stdin_open {
                close_input(endpoint);
            }
            return progressed;
        }
        let Some(source) = endpoint.source else {
            endpoint.input_open = false;
            return progressed;
        };
        if !poll_fd_ready_or_hangup(source, Readiness::Readable) {
            return progressed;
        }
        let mut buffer = [0u8; 4096];
        // The source descriptor belongs to the resuming command and outlives the operation.
        let source = unsafe { BorrowedFd::borrow_raw(source) };
        match read(source, &mut buffer) {
            Ok(0) => {
                close_input(endpoint);
                return progressed;
            }
            Ok(count) => {
                endpoint.pending_input.extend_from_slice(&buffer[..count]);
                progressed = true;
            }
            Err(nix::Error::EINTR) => continue,
            Err(nix::Error::EAGAIN) => return progressed,
            Err(_) => {
                close_input(endpoint);
                return progressed;
            }
        }
    }
}

/// Report the end of the resuming command's input to the suspended evaluation.
fn close_input(endpoint: &mut ResumeEndpoint) {
    endpoint.input_open = false;
    let Some(shell_end) = endpoint.shell_end.as_ref() else {
        return;
    };
    match endpoint.direction {
        // The suspended evaluation reads this descriptor: closing the recorded write end is its end
        // of file.
        SuspensionDirection::In => endpoint.shell_end = None,
        // A duplex endpoint has no end of file: half-close its write direction.
        SuspensionDirection::InOut => half_close(shell_end),
        SuspensionDirection::Out => (),
    }
}

/// Half-close the recorded end of a duplex endpoint, ending its write direction.
fn half_close(shell_end: &std::os::fd::OwnedFd) {
    let fd = shell_end.as_raw_fd();
    // SAFETY: `shutdown` only inspects the descriptor's socket state.
    let shutdown = unsafe { libc::shutdown(fd, SHUT_WR) };
    if shutdown != 0 {
        // A pty has no half-close. In canonical mode EOT ends the slave's input without closing
        // the master's output side.
        let _ = write(shell_end.as_fd(), &[0x04]);
    }
}

/// Write the recorded output the suspended evaluation produces to its destination.
///
/// Return whether the endpoint moved bytes and whether writing to its destination failed.
fn drain_endpoint(endpoint: &mut ResumeEndpoint) -> (bool, bool) {
    if !endpoint.output_open {
        return (false, false);
    }
    let mut progressed = false;
    loop {
        if !endpoint.pending_output.is_empty() {
            match endpoint.destination.clone() {
                ResumeDestination::Discard => endpoint.pending_output.clear(),
                ResumeDestination::Buffer(buffer) => {
                    if !buffer.append(&endpoint.pending_output, SeparationType::Inferred) {
                        endpoint.pending_output.clear();
                        endpoint.output_open = false;
                        return (progressed, true);
                    }
                    endpoint.pending_output.clear();
                }
                ResumeDestination::Descriptor(fd) => {
                    if !poll_fd_ready_or_hangup(fd, Readiness::Writable) {
                        return (progressed, false);
                    }
                    // The destination descriptor belongs to the resuming command and outlives the
                    // operation.
                    let destination = unsafe { BorrowedFd::borrow_raw(fd) };
                    match write(destination, &endpoint.pending_output) {
                        Ok(0) => {
                            endpoint.pending_output.clear();
                            endpoint.output_open = false;
                            return (progressed, false);
                        }
                        Ok(count) => {
                            endpoint.pending_output.drain(..count);
                            progressed = true;
                            if !endpoint.pending_output.is_empty() {
                                return (progressed, false);
                            }
                            continue;
                        }
                        Err(nix::Error::EINTR) => continue,
                        Err(nix::Error::EAGAIN) => return (progressed, false),
                        Err(_) => {
                            endpoint.pending_output.clear();
                            endpoint.output_open = false;
                            return (progressed, false);
                        }
                    }
                }
            }
            if !endpoint.output_open {
                return (progressed, false);
            }
        }
        let Some(shell_end) = endpoint.shell_end.clone() else {
            endpoint.output_open = false;
            return (progressed, false);
        };
        if !poll_fd_ready_or_hangup(shell_end.as_raw_fd(), Readiness::Readable) {
            return (progressed, false);
        }
        let mut buffer = [0u8; 4096];
        match read(shell_end.as_fd(), &mut buffer) {
            Ok(0) => {
                endpoint.output_open = false;
                return (progressed, false);
            }
            Ok(count) => {
                endpoint.pending_output.extend_from_slice(&buffer[..count]);
                progressed = true;
            }
            Err(nix::Error::EINTR) => continue,
            Err(_) => {
                endpoint.output_open = false;
                return (progressed, false);
            }
        }
    }
}
