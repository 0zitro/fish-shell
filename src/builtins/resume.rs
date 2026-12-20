//! Implementation of the `resume` builtin.

use super::prelude::*;
use crate::byte_transfer::{
    ByteTransfer, TransferFailure, TransferSink, TransferStep, TransferWait,
};
use crate::descriptor::{BindingOrigin, DescriptorScope, FdReferent, FdResource};
use crate::exec::{
    CaptureDestination, ResumeDestination, ResumeEndpoint, ResumeOperation, StageOperation,
    StdinFeed, captured_destinations, resume_descriptors,
};
use crate::fd_ready_set::{Readiness, poll_fd_ready_or_hangup};
use crate::fds::make_fd_nonblocking;
use crate::io::CapturePipe;
use crate::parse_constants::{ParseErrorList, ParseTreeFlags};
use crate::parse_execution::OperationStep;
use crate::parse_tree::parse_source;
use crate::proc::{
    ConcreteAssignment, InternalJobId, RecordedChannel, SuspensionDirection, SuspensionForm,
    SuspensionHandle, SuspensionRecord, SuspensionResolution,
};
use crate::task::{DescriptorWait, TaskId, TaskLifecycle, WaitCondition, WaitReason};
use crate::task_frame::{EvalFrame, EvalKind, Frame};
use fish_wcstringutil::join_strings;
use fish_widestring::bytes2wcstring;
use libc::{SHUT_WR, STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO};
use nix::unistd::{read, write};
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, OwnedFd, RawFd};
use std::sync::Arc;

/// What a `resume` invocation does with the suspension.
#[derive(Clone, Copy, Eq, PartialEq)]
enum ResumeMode {
    /// Consume the continuation and run it to its next stop.
    Continue,
    /// Evaluate source at the cursor without consuming the continuation.
    Eval,
    /// Return a second handle for the same continuation without consuming it.
    Copy,
}

/// Parse the operands after the options a `WGetopter` consumed: the handle, then the words the
/// invocation delivers or the source it evaluates.
///
/// Options may follow the handle for `--eval` and `--copy`; `--` ends option parsing, so a delivered
/// value that spells an option needs it.
fn parse_resume_operands<'a>(
    operands: &'a [&'a wstr],
    mut mode: ResumeMode,
) -> (ResumeMode, bool, Option<&'a wstr>, Vec<&'a wstr>, bool) {
    let mut handle = None;
    let mut words = Vec::new();
    let mut options_ended = false;
    let mut print_help = false;
    let mut mixed = false;
    for arg in operands {
        if handle.is_none() {
            if !options_ended {
                if *arg == L!("--") {
                    options_ended = true;
                    continue;
                }
                if *arg == L!("--eval") {
                    mode = ResumeMode::Eval;
                    continue;
                }
                if *arg == L!("--copy") {
                    mode = ResumeMode::Copy;
                    continue;
                }
                if *arg == L!("-h") || *arg == L!("--help") {
                    print_help = true;
                    continue;
                }
            }
            handle = Some(*arg);
            continue;
        }
        if !options_ended {
            if *arg == L!("--") {
                options_ended = true;
                continue;
            }
            if *arg == L!("--eval") {
                mixed |= !words.is_empty();
                mode = ResumeMode::Eval;
                continue;
            }
            if *arg == L!("--copy") {
                mode = ResumeMode::Copy;
                continue;
            }
            if *arg == L!("-h") || *arg == L!("--help") {
                print_help = true;
                continue;
            }
        }
        words.push(*arg);
    }
    (mode, print_help, handle, words, mixed)
}

/// Consume a suspension and continue it with the command's descriptors.
///
/// A task suspension hands the continued task the command's descriptors and runs it to its next
/// stop. A descriptor-only suspension moves the recorded bytes across the stage's blocking
/// operation, so the task blocks on the descriptors and the producing job while the scheduler runs
/// whatever the stream feeds.
pub fn resume(parser: &mut Parser, streams: &mut IoStreams, argv: &mut [&wstr]) -> BuiltinResult {
    let cmd = argv[0];

    let shortopts: &wstr = L!("+h");
    let longopts: &[WOption] = &[
        wopt(L!("help"), ArgType::NoArgument, 'h'),
        wopt(L!("eval"), ArgType::NoArgument, 'e'),
        wopt(L!("copy"), ArgType::NoArgument, 'c'),
    ];

    let mut mode = ResumeMode::Continue;
    let mut print_help = false;
    let mut w = WGetopter::new(shortopts, longopts, argv);
    while let Some(c) = w.next_opt() {
        match c {
            'h' => {
                print_help = true;
            }
            'e' => {
                mode = ResumeMode::Eval;
            }
            'c' => {
                mode = ResumeMode::Copy;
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

    let (mode, operands_help, handle_operand, words, mixed) =
        parse_resume_operands(&w.argv[w.wopt_index..], mode);
    print_help |= operands_help;

    if print_help {
        builtin_print_help(parser, streams, cmd);
        return Ok(SUCCESS);
    }
    if mode == ResumeMode::Eval && mixed {
        streams.err.appendln(wgettext!(
            "resume: --eval and delivered values are mutually exclusive"
        ));
        return Err(STATUS_INVALID_ARGS);
    }

    let Some(handle_operand) = handle_operand else {
        streams
            .err
            .appendln(wgettext!("resume: expected one suspension handle"));
        return Err(STATUS_INVALID_ARGS);
    };
    let Some(handle) = SuspensionHandle::parse(handle_operand) else {
        streams.err.appendln(&wgettext_fmt!(
            "resume: %s is not a suspension handle",
            handle_operand
        ));
        return Err(STATUS_INVALID_ARGS);
    };
    let words: Vec<WString> = words.iter().map(|word| (*word).to_owned()).collect();
    if mode == ResumeMode::Copy && !words.is_empty() {
        streams
            .err
            .appendln(wgettext!("resume: --copy does not take values"));
        return Err(STATUS_INVALID_ARGS);
    }
    // The form decides whether the words have a receiver, so it is read before the suspension is
    // consumed: a resume that cannot deliver the words leaves the suspension as it is.
    let preview = match parser.find_suspension(handle) {
        SuspensionResolution::Unknown => {
            streams.err.appendln(&wgettext_fmt!(
                "resume: %s denotes no suspension",
                handle_operand
            ));
            return Err(STATUS_CMD_ERROR);
        }
        SuspensionResolution::Consumed => {
            streams.err.appendln(&wgettext_fmt!(
                "resume: %s: the suspension is consumed",
                handle_operand
            ));
            return Err(STATUS_CMD_ERROR);
        }
        SuspensionResolution::Available(record) => record,
    };

    match mode {
        ResumeMode::Copy => {
            if preview.continuation_task().is_none() {
                streams.err.appendln(wgettext!(
                    "resume: the suspension has no continuation to copy"
                ));
                return Err(STATUS_CMD_ERROR);
            }
            let Some(copy) = parser.copy_continuation(&preview) else {
                streams
                    .err
                    .appendln(wgettext!("resume: the suspended task is gone"));
                return Err(STATUS_CMD_ERROR);
            };
            streams.out.appendln(&copy.to_wstring());
            return Ok(SUCCESS);
        }
        ResumeMode::Eval => {
            if preview.continuation_task().is_none() {
                streams.err.appendln(wgettext!(
                    "resume --eval: the suspension has no continuation to evaluate in"
                ));
                return Err(STATUS_INVALID_ARGS);
            }
            let source = join_strings(&words, ' ');
            let mut errors = ParseErrorList::new();
            let Some(parsed) =
                parse_source(source.clone(), ParseTreeFlags::default(), Some(&mut errors))
            else {
                eprintf!("%s", parser.get_backtrace(&source, &errors));
                return Err(STATUS_ILLEGAL_CMD);
            };
            let task_id = preview
                .continuation_task()
                .expect("the eval suspension retains its continuation");
            let frame = Frame::Eval(EvalFrame {
                jobs: parsed.top_job_list(),
                kind: EvalKind::Cursor { resumed: false },
                block_id: None,
            });
            if !parser.start_cursor_eval(task_id, frame, Arc::clone(&preview)) {
                streams
                    .err
                    .appendln(wgettext!("resume: the suspended task is gone"));
                return Err(STATUS_CMD_ERROR);
            }
            if streams.out.flush_and_check_error() != STATUS_CMD_OK {
                return Err(STATUS_CMD_ERROR);
            }
            drive_resumed_task(parser, task_id);
            let status = parser.task_point_status(task_id).unwrap_or(0);
            finish_outputs(streams)?;
            return BuiltinResult::from_dynamic(status);
        }
        ResumeMode::Continue => {}
    }

    let delivered_values = words;
    if !delivered_values.is_empty() && preview.continuation_task().is_none() {
        streams.err.appendln(wgettext!(
            "resume: the suspension has no continuation to receive values"
        ));
        return Err(STATUS_INVALID_ARGS);
    }
    let suspension = match parser.consume_suspension(handle) {
        SuspensionResolution::Unknown => {
            streams.err.appendln(&wgettext_fmt!(
                "resume: %s denotes no suspension",
                handle_operand
            ));
            return Err(STATUS_CMD_ERROR);
        }
        SuspensionResolution::Consumed => {
            streams.err.appendln(&wgettext_fmt!(
                "resume: %s: the suspension is consumed",
                handle_operand
            ));
            return Err(STATUS_CMD_ERROR);
        }
        SuspensionResolution::Available(record) => record,
    };

    if suspension.form() == SuspensionForm::Task && suspension.continuation_task().is_none() {
        if suspension.continuation_consumed() {
            streams.err.appendln(&wgettext_fmt!(
                "resume: %s: the suspension is consumed",
                handle_operand
            ));
        }
        return Err(STATUS_CMD_ERROR);
    }

    if streams.out.flush_and_check_error() != STATUS_CMD_OK {
        return Err(STATUS_CMD_ERROR);
    }
    if suspension.continuation_task().is_some() {
        return resume_task(parser, streams, &suspension, delivered_values);
    }
    match suspension.form() {
        SuspensionForm::Task => Err(STATUS_CMD_ERROR),
        SuspensionForm::Stream | SuspensionForm::Command => {
            // A stream record stops its producing job for the record's whole life; the consumer
            // that resumes the record continues it. A command record's job is the source's own
            // evaluation, whose state handles are the source's and are not consumed here.
            if suspension.form() == SuspensionForm::Stream
                && let Some(job) = suspension
                    .job()
                    .and_then(|job| parser.job_with_internal_id(job))
            {
                parser.resume_job_tasks(&job);
            }
            // A hand-off gives the next stage the producer's own end, which works while this command
            // drives the producer to its finish. A command record's source may instead park at the
            // end of the delivery, and its end then outlives this command; its bytes are relayed
            // through this command's descriptors so the stage reads the end of the delivery.
            let handoff = (suspension.form() == SuspensionForm::Stream)
                .then(|| pipeline_handoff(parser, streams))
                .flatten();
            let operation = descriptor_operation(parser, streams, &suspension, handoff);
            if std::env::var_os("FISH_TASK_DEBUG").is_some() {
                eprintln!(
                    "DBG descriptor operation task={:?} endpoints={} job={:?}",
                    parser.current_task_id(),
                    operation.endpoints.len(),
                    operation.job
                );
            }
            parser.set_task_operation(
                parser.current_task_id(),
                StageOperation::Resume(Box::new(operation)),
            );
            Ok(SUCCESS)
        }
    }
}

/// Continue the task a suspension retains with the destinations of the resuming command.
///
/// The continued task writes through the destinations the `resume` command writes through, because
/// the task's evaluation context carries them: a descriptor stays a descriptor, and a destination the
/// shell holds in memory stays an in-memory destination, so its element separation survives. Return at
/// the point at which the task next stops, with that point's status.
fn resume_task(
    parser: &mut Parser,
    streams: &mut IoStreams,
    suspension: &SuspensionRecord,
    delivered_values: Vec<WString>,
) -> BuiltinResult {
    let Some(continuation) = suspension.take_continuation() else {
        return Err(STATUS_CMD_ERROR);
    };
    if parser
        .advance_task_state(continuation, suspension)
        .is_none()
    {
        streams
            .err
            .appendln(wgettext!("resume: the suspended task is gone"));
        return Err(STATUS_CMD_ERROR);
    }
    if streams.err.flush_and_check_error() != STATUS_CMD_OK {
        return Err(STATUS_CMD_ERROR);
    }
    let inherited = parser
        .task(continuation)
        .and_then(|task| task.stage())
        .map(|stage| capture_pipes_of(&stage.base_io))
        .unwrap_or_default();
    let resuming_descriptors = resume_descriptors(streams.descriptors);
    let Some((task_id, job_id)) = parser.start_resumed_task(continuation, &resuming_descriptors)
    else {
        streams
            .err
            .appendln(wgettext!("resume: the suspended task is gone"));
        return Err(STATUS_CMD_ERROR);
    };
    // The resumption records its words even when it delivers none: a suspended stage that
    // completed before stopping finishes on this resumption.
    parser.set_task_delivered_values(task_id, delivered_values);
    let use_site_assignments = resume_process_assignments(parser);
    let replacements = install_use_site_bindings(parser, task_id, &use_site_assignments);
    drive_resumed_task(parser, task_id);
    forward_inherited_capture_pipes(&inherited, streams);
    remove_use_site_bindings(parser, task_id, &replacements);
    let status = match parser.task_point_status(task_id) {
        Some(status) => status,
        None => job_id
            .and_then(|job| parser.task_stage_status(job, task_id))
            .unwrap_or(0),
    };
    finish_outputs(streams)?;
    BuiltinResult::from_dynamic(status)
}

/// Return the concrete assignments of the process that runs the `resume` command.
fn resume_process_assignments(parser: &Parser) -> Vec<ConcreteAssignment> {
    parser.pending_stage_assignments().to_vec()
}

/// Install each use-site assignment in the resumed task's store, in the scope the binding belongs
/// to, and return the records that restore the bindings the continuation replaced.
fn install_use_site_bindings(
    parser: &Parser,
    task_id: TaskId,
    assignments: &[ConcreteAssignment],
) -> Vec<crate::env::BindingReplacement> {
    let Some(task) = parser.task(task_id) else {
        return Vec::new();
    };
    let variables = task.store().variables();
    assignments
        .iter()
        .map(|assignment| {
            variables
                .install_binding_replacement(&assignment.variable_name, assignment.values.clone())
        })
        .collect()
}

/// Drop the use-site bindings, keeping a write the resumed code made to the same scope.
fn remove_use_site_bindings(
    parser: &Parser,
    task_id: TaskId,
    replacements: &[crate::env::BindingReplacement],
) {
    let Some(task) = parser.task(task_id) else {
        return;
    };
    let variables = task.store().variables();
    for replacement in replacements {
        variables.remove_binding_replacement(replacement);
    }
}

/// Run the resumed task `task_id` to its next suspension or completion.
fn drive_resumed_task(parser: &mut Parser, task_id: TaskId) {
    loop {
        let _ = parser.run_scheduler(None);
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

/// Return the capture pipes a descriptor scope inherits.
fn capture_pipes_of(descriptors: &DescriptorScope) -> Vec<(RawFd, Arc<CapturePipe>)> {
    descriptors
        .effective_capture_pipes()
        .into_iter()
        .filter_map(|binding| match binding.referent {
            Some(FdReferent::Resource(FdResource::CapturePipe(capture_pipe))) => {
                Some((binding.fd, capture_pipe))
            }
            _ => None,
        })
        .collect()
}

/// Append the elements the continued task wrote into the capture pipes it inherited.
///
/// A command-form source writes its standard output and standard error into those channels, so what
/// it appended while the resumption ran is the resuming command's output; forwarding the elements
/// keeps the separation the writer stated.
fn forward_inherited_capture_pipes(
    capture_pipes: &[(RawFd, Arc<CapturePipe>)],
    streams: &mut IoStreams,
) {
    for (fd, capture_pipe) in capture_pipes {
        capture_pipe.drain_available();
        let target = if *fd == STDERR_FILENO {
            &mut *streams.err
        } else {
            &mut *streams.out
        };
        for element in capture_pipe.buffer().take_elements() {
            target.append_with_separation(
                &bytes2wcstring(&element.contents),
                element.separation,
                false,
            );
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
fn pipeline_handoff(parser: &Parser, streams: &IoStreams) -> Option<PipelineHandoff> {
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
    let edge = streams.descriptors.binding(STDOUT_FILENO)?;
    if edge.origin != BindingOrigin::JobPipe {
        return None;
    }
    let Some(FdReferent::Resource(FdResource::Descriptor(descriptor))) = &edge.referent else {
        return None;
    };
    Some(PipelineHandoff {
        job: job_id,
        stage: stage + 1,
        edge: descriptor.as_raw_fd(),
    })
}

/// One recorded descriptor of a suspension, before it becomes an operation transfer.
struct RecordedEntry {
    /// The side the suspended evaluation uses.
    direction: SuspensionDirection,
    /// The shell's end of the recorded descriptor.
    shell_end: Arc<OwnedFd>,
    /// Where the recorded output goes.
    destination: ResumeDestination,
    /// The resuming command's descriptor the recorded input comes from, when it is not the
    /// command's standard input.
    source: Option<RawFd>,
    /// Whether the recorded input is fed from the command's standard input.
    fed_from_stdin: bool,
    /// Whether the recorded input accepts more bytes.
    input_open: bool,
    /// Whether the recorded output has more bytes to come.
    output_open: bool,
}

/// Return the operation that moves a descriptor-only suspension's recorded bytes.
fn descriptor_operation(
    parser: &mut Parser,
    streams: &IoStreams,
    suspension: &SuspensionRecord,
    handoff: Option<PipelineHandoff>,
) -> ResumeOperation {
    if std::env::var_os("FISH_TASK_DEBUG").is_some() {
        eprintln!(
            "DBG descriptor operation: form={:?} continuation={}",
            suspension.form(),
            suspension.continuation_task().is_some()
        );
    }
    let descriptors = suspension.take_all_descriptors();
    if std::env::var_os("FISH_TASK_DEBUG").is_some() {
        eprintln!("DBG descriptor operation: recorded={}", descriptors.len());
    }
    let destinations = captured_destinations(streams.descriptors);
    let stdin_source = streams
        .stdin_file
        .as_ref()
        .map(|stdin| stdin.as_fd().as_raw_fd());
    let mut entries = Vec::with_capacity(descriptors.len());
    let mut capture_pipes = Vec::new();
    for (fd, (direction, channel)) in descriptors {
        let destination = match direction {
            SuspensionDirection::Out => resume_destination(streams, &destinations, fd),
            SuspensionDirection::In => ResumeDestination::Discard,
            // A duplex endpoint takes the command's standard input and writes to its standard
            // output; the recorded descriptor carries both directions of the suspended stream.
            SuspensionDirection::InOut => stream_destination(&destinations, false),
        };
        let shell_end = match channel {
            RecordedChannel::CapturePipe(capture_pipe) => {
                capture_pipes.push((destination, capture_pipe));
                continue;
            }
            RecordedChannel::Descriptor(shell_end) => shell_end,
        };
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
        entries.push(RecordedEntry {
            direction,
            shell_end,
            destination,
            source,
            fed_from_stdin,
            input_open,
            output_open,
        });
    }

    // A hand-off gives the next stage one recorded descriptor, so a pipeline edge that several
    // recorded outputs feed keeps the relay: the edge carries every one of them. A duplex endpoint
    // also feeds its recorded output to the edge, but its input direction still needs feeding, so
    // only a recorded output is handed.
    let handoff_position = handoff.as_ref().and_then(|handoff| {
        let mut feeds_edge = entries.iter().enumerate().filter(|(_, entry)| {
            entry.direction != SuspensionDirection::In
                && matches!(&entry.destination, ResumeDestination::Descriptor(edge) if *edge == handoff.edge)
        });
        let first = feeds_edge.next();
        if feeds_edge.next().is_some() {
            return None;
        }
        let (position, entry) = first?;
        (entry.direction == SuspensionDirection::Out).then_some(position)
    });

    let mut endpoints = Vec::with_capacity(entries.len());
    let mut feeds_stdin = false;
    for (position, entry) in entries.into_iter().enumerate() {
        if Some(position) == handoff_position {
            let handoff = handoff
                .as_ref()
                .expect("a hand-off position names a hand-off");
            let Ok(stdin) = nix::unistd::dup(entry.shell_end.as_fd()) else {
                continue;
            };
            parser.record_stage_handoff(handoff.job, handoff.stage, stdin);
            continue;
        }
        if make_fd_nonblocking(entry.shell_end.as_raw_fd()).is_err() {
            continue;
        }
        // A duplex endpoint the command has no input for is half-closed at once: the suspended
        // evaluation reads its end of file.
        if entry.direction == SuspensionDirection::InOut && !entry.input_open {
            half_close(&entry.shell_end);
        }
        let shell_end_fd = entry.shell_end.as_raw_fd();
        let input = match (entry.input_open, entry.fed_from_stdin) {
            (false, _) => None,
            // A fed input takes the chunk the command's standard input produces.
            (true, true) => None,
            (true, false) => entry.source.map(|source| {
                ByteTransfer::descriptor(source, TransferSink::Descriptor(shell_end_fd))
            }),
        };
        let output = entry
            .output_open
            .then(|| ByteTransfer::descriptor(shell_end_fd, transfer_sink(&entry.destination)));
        // An input the command has no source for is closed, so the suspended evaluation reads end
        // of file.
        let shell_end = (entry.input_open || entry.output_open).then_some(entry.shell_end);
        if entry.fed_from_stdin {
            feeds_stdin = true;
        }
        endpoints.push(ResumeEndpoint {
            shell_end,
            direction: entry.direction,
            output,
            input,
            stdin_fed: entry.fed_from_stdin,
            output_open: entry.output_open,
            input_open: entry.input_open,
        });
    }
    let stdin = if feeds_stdin {
        stdin_source.map(|source| StdinFeed {
            source,
            chunk: None,
            open: true,
        })
    } else {
        None
    };
    ResumeOperation {
        endpoints,
        capture_pipes,
        transfers: Vec::new(),
        stdin,
        job: suspension.job(),
        failed: false,
    }
}

/// Return the machine sink the recorded output of an endpoint goes to.
fn transfer_sink(destination: &ResumeDestination) -> TransferSink {
    match destination {
        ResumeDestination::Descriptor(fd) => TransferSink::Descriptor(*fd),
        ResumeDestination::Buffer(buffer) => TransferSink::Buffer(buffer.clone()),
        ResumeDestination::Discard => TransferSink::Discard,
    }
}

/// Return where the resuming command sends its standard output or standard error.
fn stream_destination(destinations: &[CaptureDestination; 3], stderr: bool) -> ResumeDestination {
    let destination = &destinations[if stderr { STDERR_FILENO } else { STDOUT_FILENO } as usize];
    match destination {
        CaptureDestination::Descriptor(fd) => ResumeDestination::Descriptor(*fd),
        CaptureDestination::Buffer(buffer) => ResumeDestination::Buffer(buffer.clone()),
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
        _ => match streams.descriptors.resolve_fd(fd) {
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
    streams.descriptors.resolve_fd(fd)
}

/// Advance the operation that moves a descriptor-only suspension's recorded bytes.
pub(crate) fn step_resume_operation(
    parser: &mut Parser,
    operation: &mut ResumeOperation,
) -> OperationStep {
    loop {
        let mut progressed = false;
        let mut waits: Vec<TransferWait> = Vec::new();
        if let Some(feed) = &mut operation.stdin {
            let (moved, wait) = feed.command_stdin(&mut operation.endpoints);
            progressed |= moved;
            waits.extend(wait);
        }
        // A recorded capture's elements reach their destination before the recorded descriptors
        // move, and a capture's pipe is read here so the elements its producer already wrote are
        // ordered before them.
        for (destination, capture_pipe) in &operation.capture_pipes {
            capture_pipe.drain_available();
            let elements = capture_pipe.buffer().take_elements();
            if elements.is_empty() {
                continue;
            }
            progressed = true;
            match destination {
                ResumeDestination::Buffer(buffer) => {
                    for element in elements {
                        if !buffer.append(&element.contents, element.separation) {
                            break;
                        }
                    }
                }
                ResumeDestination::Descriptor(fd) => {
                    let mut bytes = Vec::new();
                    for element in elements {
                        bytes.extend_from_slice(&element.contents);
                    }
                    operation.transfers.push(ByteTransfer::memory(
                        Arc::new(bytes),
                        TransferSink::Descriptor(*fd),
                    ));
                }
                ResumeDestination::Discard => (),
            }
        }
        operation
            .transfers
            .retain_mut(|transfer| match transfer.step() {
                TransferStep::Complete | TransferStep::Failed(_) => false,
                TransferStep::Wait(wait) => {
                    waits.push(wait);
                    true
                }
            });
        for endpoint in &mut operation.endpoints {
            let (moved, refused, wait) = step_endpoint(endpoint);
            progressed |= moved;
            operation.failed |= refused;
            waits.extend(wait);
        }
        if operation.failed {
            return OperationStep::Done(Some(STATUS_CMD_ERROR));
        }
        let pending = operation.endpoints.iter().any(|endpoint| {
            endpoint
                .output
                .as_ref()
                .is_some_and(ByteTransfer::has_pending_bytes)
                || endpoint
                    .input
                    .as_ref()
                    .is_some_and(ByteTransfer::has_pending_bytes)
        }) || operation
            .transfers
            .iter()
            .any(ByteTransfer::has_pending_bytes);
        let outputs_closed = !operation
            .endpoints
            .iter()
            .any(|endpoint| endpoint.output_open);
        // A transfer with bytes for a full sink waits for the sink to drain; those bytes are in
        // flight, not finished, so the operation cannot complete while such a wait stands. A
        // transfer waiting for its source is dry for now, and a stopped producer makes that the end.
        let sink_blocked = waits
            .iter()
            .any(|wait| wait.readiness == Readiness::Writable);
        let producer_stopped = producer_stopped(parser, operation.job);
        // A stopped producer is one condition for completion, not the completion itself: a stream
        // suspension's producing job is suspended for as long as its record is being relayed. A
        // transfer waiting for a full sink has no pending bytes, so the sink's readiness decides
        // whether those bytes are still moving. The input direction of a duplex endpoint may still be
        // open when its producer is gone — nothing reads it any more — so it does not gate
        // completion.
        let done = !pending
            && !sink_blocked
            && match operation.job {
                Some(_) => producer_stopped,
                None => outputs_closed,
            };
        if done {
            return OperationStep::Done(Some(producer_status(parser, operation.job)));
        }
        if progressed {
            continue;
        }
        // A suspended producer is a condition of the shape, not an event: it makes a job wake
        // immediate and constant, so it is not part of the wait. A producer that can still end wakes
        // the operation when it does, even when no descriptor changes.
        // A producer that has already stopped cannot produce another event: completed, stopped and
        // suspended producers make the job condition permanently ready, which would wake the
        // operation in a loop while a descriptor is still blocked. Only a producer that can still
        // complete is a condition for the wait.
        let job_wake = operation.job.filter(|id| {
            parser.job_with_internal_id(*id).is_some_and(|job| {
                !job.is_completed() && !job.is_stopped() && !parser.job_is_suspended(&job)
            })
        });
        if std::env::var_os("FISH_TASK_DEBUG").is_some() {
            let state = operation.job.and_then(|id| {
                parser.job_with_internal_id(id).map(|job| {
                    (
                        job.is_completed(),
                        job.is_stopped(),
                        parser.job_is_suspended(&job),
                        job.processes().len(),
                    )
                })
            });
            eprintln!(
                "DBG resume-op pending={pending} sink_blocked={sink_blocked} \
                 producer_stopped={producer_stopped} outputs_closed={outputs_closed} \
                 job={:?} state={state:?} waits={} endpoints={}",
                operation.job,
                waits.len(),
                operation.endpoints.len()
            );
        }
        return match wait_reason(&waits, job_wake) {
            Some(reason) => OperationStep::Blocked(reason),
            None => OperationStep::Done(Some(producer_status(parser, operation.job))),
        };
    }
}

/// Return the wait the operation blocks on: the descriptors' readiness and, when it can still end,
/// the producing job.
///
/// The job condition makes the wait immediate and constant while that job is suspended, which is a
/// shape of a stream record rather than an event, so it is only a condition for a producer that can
/// still complete. The job alone is the wait when no descriptor can change.
fn wait_reason(waits: &[TransferWait], job: Option<InternalJobId>) -> Option<WaitReason> {
    if waits.is_empty() {
        return job.map(WaitReason::job);
    }
    let mut conditions: Vec<WaitCondition> = waits
        .iter()
        .map(|wait| {
            WaitCondition::Descriptor(DescriptorWait {
                fd: wait.fd,
                readiness: wait.readiness,
            })
        })
        .collect();
    if let Some(job) = job {
        conditions.push(WaitCondition::Job(job));
    }
    Some(WaitReason::composed(conditions))
}

/// Advance one endpoint; return whether it moved bytes, whether a capture refused the output, and
/// the readiness it waits for.
fn step_endpoint(endpoint: &mut ResumeEndpoint) -> (bool, bool, Option<TransferWait>) {
    let mut progressed = false;
    let mut refused = false;
    let mut wait = None;
    if let Some(output) = &mut endpoint.output {
        match output.step() {
            TransferStep::Complete => {
                endpoint.output = None;
                endpoint.output_open = false;
                if endpoint.direction == SuspensionDirection::Out {
                    // The recorded stream has no reader left, so its shell end closes and the
                    // producer observes the closed pipe.
                    endpoint.shell_end = None;
                }
                progressed = true;
            }
            TransferStep::Wait(blocked) => wait = Some(blocked),
            TransferStep::Failed(failure) => {
                endpoint.output = None;
                endpoint.output_open = false;
                if endpoint.direction == SuspensionDirection::Out {
                    endpoint.shell_end = None;
                }
                refused |= matches!(failure, TransferFailure::Refused);
                progressed = true;
            }
        }
    }
    if let Some(input) = &mut endpoint.input {
        match input.step() {
            TransferStep::Complete => {
                endpoint.input = None;
                progressed = true;
                if !endpoint.stdin_fed {
                    close_input(endpoint);
                }
            }
            TransferStep::Wait(blocked) => wait = Some(blocked),
            TransferStep::Failed(_) => {
                endpoint.input = None;
                progressed = true;
                close_input(endpoint);
            }
        }
    }
    (progressed, refused, wait)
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

impl StdinFeed {
    /// Copy the command's standard input to every recorded input that takes it.
    ///
    /// One read produces a chunk that every such input takes, so the recorded standard input and
    /// the duplex bindings receive the same bytes. Return whether the feed moved bytes and the
    /// readiness it waits for.
    fn command_stdin(&mut self, endpoints: &mut [ResumeEndpoint]) -> (bool, Option<TransferWait>) {
        let mut progressed = false;
        if !endpoints
            .iter()
            .any(|endpoint| endpoint.stdin_fed && endpoint.input_open)
        {
            self.open = false;
        }
        // A chunk every recorded input has taken is finished.
        if self.chunk.is_some()
            && !endpoints
                .iter()
                .any(|endpoint| endpoint.stdin_fed && endpoint.input.is_some())
        {
            self.chunk = None;
        }
        let mut wait = None;
        if self.open && self.chunk.is_none() {
            if !poll_fd_ready_or_hangup(self.source, Readiness::Readable) {
                wait = Some(TransferWait {
                    fd: self.source,
                    readiness: Readiness::Readable,
                });
            } else {
                let mut buffer = [0u8; libc::PIPE_BUF];
                // The command's standard input outlives the operation.
                let source = unsafe { BorrowedFd::borrow_raw(self.source) };
                match read(source, &mut buffer) {
                    Ok(0) => self.open = false,
                    Ok(count) => {
                        self.chunk = Some(Arc::new(buffer[..count].to_vec()));
                        progressed = true;
                    }
                    Err(nix::Error::EINTR) => {}
                    Err(nix::Error::EAGAIN) => {
                        wait = Some(TransferWait {
                            fd: self.source,
                            readiness: Readiness::Readable,
                        });
                    }
                    Err(_) => self.open = false,
                }
            }
        }
        if let Some(chunk) = &self.chunk {
            for endpoint in endpoints
                .iter_mut()
                .filter(|endpoint| endpoint.stdin_fed && endpoint.input_open)
            {
                if endpoint.input.is_some() {
                    continue;
                }
                let Some(shell_end) = &endpoint.shell_end else {
                    endpoint.input_open = false;
                    progressed = true;
                    continue;
                };
                endpoint.input = Some(ByteTransfer::memory(
                    chunk.clone(),
                    TransferSink::Descriptor(shell_end.as_raw_fd()),
                ));
                progressed = true;
            }
        }
        if !self.open {
            for endpoint in endpoints
                .iter_mut()
                .filter(|endpoint| endpoint.stdin_fed && endpoint.input_open)
            {
                if endpoint.input.is_none() {
                    close_input(endpoint);
                    progressed = true;
                }
            }
        }
        (progressed, wait)
    }
}
