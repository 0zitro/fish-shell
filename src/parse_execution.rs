//! Provides the "linkage" between an ast and actual execution structures (job_t, etc.).

use crate::{
    ast::{
        self, BlockStatementHeader, Keyword as _, Leaf as _, Node as _, Statement, Token as _,
        unescape_keyword,
    },
    builtins::{
        self, BuiltinResultExt as _, Error, STATUS_CMD_ERROR, STATUS_CMD_OK, STATUS_CMD_UNKNOWN,
        STATUS_EXPAND_ERROR, STATUS_ILLEGAL_CMD, STATUS_INVALID_ARGS, STATUS_NOT_EXECUTABLE,
        STATUS_READ_TOO_MUCH, STATUS_UNMATCHED_WILDCARD, builtin_exists,
        read::{ReadRecordBoundary, ReadSessionStep},
    },
    byte_transfer::{ByteTransfer, TransferFailure, TransferStep},
    common::{get_program_name, valid_var_name},
    complete::CompletionReceiver,
    env::{
        EnvMode, EnvStackSetResult, EnvVar, Environment as _, READ_BYTE_LIMIT, Statuses,
        handle_env_return,
    },
    err_fmt,
    event::{self, Event},
    exec::{
        PartialPipes, PendingStage, StageOperation, TaskBuiltinOutput, TaskReadOperation,
        TaskWriteOperation, TerminalReadOperation, abort_pipeline_from,
        allow_exec_with_background_jobs, exec_builtin_process_for_task, exec_external_command,
        finish_subshell_capture, function_prepare_environment, function_restore_environment,
        get_deferred_process, internal_exec, launch_stage, pop_assignment_block,
        push_assignment_block, run_internal_process_or_short_circuit,
    },
    expand::{
        self, AwaitingSource, CommandSubstitutionHost, ExpandFlags, ExpandResultCode, Expansion,
        ExpansionStep, SourceFinish, SourceStart, SubstitutionCapture, expand_one,
    },
    fd_ready_set::{Readiness, poll_fd_ready_or_hangup},
    fds::{PIPE_ERROR, make_autoclose_pipes},
    flog::flog,
    flogf, function,
    input::{DecodeState, InvalidPolicy, decode_utf8},
    io::{
        FdOutputStream, IoBufferfill, IoChain, IoPipe, IoStreams, OutputStream, StringOutputStream,
    },
    job_group::JobGroup,
    operation_context::OperationContext,
    parse_constants::{
        CALL_STACK_LIMIT_EXCEEDED_ERR_MSG, ERROR_TIME_BACKGROUND,
        FAILED_EXPANSION_VARIABLE_NAME_ERR_MSG, ILLEGAL_FD_ERR_MSG,
        INFINITE_FUNC_RECURSION_ERR_MSG, ParseError, ParseErrorCode, ParseErrorList, ParseKeyword,
        ParseTokenType, ParseTreeFlags, StatementDecoration, parse_error_offset_source_start,
    },
    parse_tree::{NodeRef, ParsedSourceRef, parse_source},
    parse_util::{locate_cmdsubst_range, unescape_wildcards},
    parser::{
        Block, BlockData, BlockId, BlockType, LoopStatus, Parser, ParserEnvSetMode, ProfileItem,
        ScopedData, node_ref_of,
    },
    parser_keywords::parser_keywords_is_subcommand,
    path::{path_as_implicit_cd, path_try_get_path},
    prelude::*,
    proc::{
        ConcreteAssignment, InternalJobId, Job, JobControl, JobGroupRef, JobProperties, ProcStatus,
        Process, ProcessType, get_job_control_mode, job_reap, no_exec,
        process_mark_finished_children,
    },
    reader::fish_is_unwinding_for_exit,
    redirection::{RedirectionMode, RedirectionSpec, RedirectionSpecList},
    signal::RawSignal,
    task::{PipelineResultDestination, StageTask, Task, TaskId, TaskLifecycle, WaitReason},
    task_frame::{
        AndorJobListFrame, BeginFrame, ConjunctionFrame, EvalFrame, EvalKind, EventEvaluation,
        FileEvaluation, ForFrame, ForHeaderExpansion, ForHeaderPhase, Frame, FrameStack,
        FunctionCallFrame, FunctionResolution, IfFrame, IfStage, JobFrame, JobListFrame, JobPhase,
        NotFoundState, NotFoundStep, PopulateFrame, PopulateLevel, PopulatePhase,
        ProfileItemFinish, ResultFrame, SimpleBlockJobFrame, StageFrame, StatementFrame,
        SwitchFrame, WhileFrame, WhileStage,
    },
    timer::push_timer,
    tokenizer::{PipeOrRedir, TokenType, variable_assignment_equals_pos},
    trace::{trace_if_enabled, trace_if_enabled_with_args},
    wildcard::wildcard_match,
};
use fish_common::{escape, help_section, truncate_at_nul};
use fish_widestring::WExt as _;
use libc::{EXIT_SUCCESS, STDERR_FILENO, STDOUT_FILENO, c_int};
use nix::errno::Errno;
use std::collections::VecDeque;
use std::os::fd::RawFd;
use std::sync::atomic::Ordering;
use std::{io::ErrorKind, rc::Rc, sync::Arc};

/// An eval_result represents evaluation errors including wildcards which failed to match, syntax
/// errors, or other expansion errors. It also tracks when evaluation was skipped due to signal
/// cancellation. Note it does not track the exit status of commands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EndExecutionReason {
    /// Evaluation was successful.
    Ok,

    /// Evaluation was skipped due to control flow (break or return).
    ControlFlow,

    /// Evaluation was cancelled, e.g. because of a signal or exit.
    Cancelled,

    /// A parse error or failed expansion (but not an error exit status from a command).
    Error,
}

pub struct ExecutionContext {
    // The parsed source and its AST.
    pstree: ParsedSourceRef,

    // If set, one of our processes received a cancellation signal (INT or QUIT) so we are
    // unwinding.
    cancel_signal: Option<RawSignal>,

    /// The block IO chain.
    /// For example, in `begin; foo ; end < file.txt` this would have the 'file.txt' IO.
    block_io: IoChain,

    /// The job group nested jobs reuse.
    pub(crate) job_group: Option<crate::proc::JobGroupRef>,
}

// Report an error, setting $status to `status`. Always returns
// 'end_execution_reason_t::error'.
macro_rules! report_error {
    ( $self:ident, $ctx:expr, $status:expr, $node:expr, $fmt:expr $(, $arg:expr )* $(,)? ) => {
        report_error_formatted!($self, $ctx, $status, $node, wgettext_fmt!($fmt $(, $arg )*))
    };
}
macro_rules! report_error_formatted {
    ( $self:ident, $ctx:expr, $status:expr, $node:expr, $text:expr $(,)? ) => {{
        let r = $node.source_range();
        // Create an error.
        let mut error = ParseError::default();
        error.source_start = r.start();
        error.source_length = r.length();
        error.code = ParseErrorCode::Syntax; // hackish
        error.text = $text;
        $self.report_errors($ctx, $status, &vec![error])
    }};
}

pub fn varname_error<'a>(command: &'a wstr, bad_name: &'a wstr) -> Error<'a> {
    err_fmt!(
        Error::INVALID_VARNAME,
        bad_name,
        help_section!("language#shell-variable-and-function-names")
    )
    .cmd(command)
}

/// One step of the blocking operation the stage the evaluator runs is completing.
pub(crate) enum OperationStep {
    /// The operation completed, recording this status when it has one.
    Done(Option<c_int>),
    /// The operation continues with another operation.
    Next(StageOperation),
    /// The operation continues in the same evaluation step.
    Continue,
    /// The task waits for this event.
    Blocked(WaitReason),
}

/// The action one frame step takes.
enum FrameAction {
    /// Push a child frame; the frame waits for the child's outcome.
    Push(Box<Frame>),

    /// The frame is complete with this reason.
    Done(EndExecutionReason),

    /// The frame waits for an event before it can continue.
    Block(WaitReason),

    /// The running task suspends; the frame retains the position that continues it.
    Suspend,

    /// The frames above ended; the frame below continues where it stopped.
    Resume,

    /// The frame ends the task's current evaluation without stepping the retained frames.
    ///
    /// `resume --eval` uses this when the source ends before a suspension: the task returns to its
    /// suspended state with the continuation it had, which the frame stack below retains.
    Stop,
}

/// The outcome of evaluating one task's frames.
pub(crate) enum EvalOutcome {
    /// Every frame completed with this reason.
    Completed(EndExecutionReason),

    /// The evaluation waits for an event; its frame records where it continues.
    Blocked(WaitReason),

    /// The evaluation suspends; its frame stack records where a resume continues it.
    Suspended,

    /// The evaluation stopped at the source a `resume --eval` evaluated.
    Stopped,
}

/// Return a push action for `frame`.
fn push_frame(frame: Frame) -> FrameAction {
    FrameAction::Push(Box::new(frame))
}

/// Enter a file evaluation: its block, filename, non-interactive scope and arguments.
///
/// The entries are recorded in `FileEvaluation` because they are part of the evaluation, not of the
/// native call: a suspension inside the file continues with them in force.
fn enter_file_evaluation(
    parser: &mut Parser,
    filename: &Arc<WString>,
    argv: Option<Vec<WString>>,
    counts_as_file: bool,
) -> (BlockId, FileEvaluation) {
    let block = parser.push_block(Block::source_block(fish_common::FilenameRef::new(
        (**filename).clone(),
    )));
    let filename_before = parser.current_filename.replace(Some(Arc::clone(filename)));
    let scoped_before = parser.scope();
    parser.set_scope(ScopedData {
        is_interactive: false,
        ..scoped_before
    });
    if counts_as_file {
        parser.enter_file_evaluation();
    }
    if let Some(argv) = argv {
        parser.vars().set_argv(argv, parser.is_repainting());
    }
    (
        block,
        FileEvaluation {
            filename_before,
            scoped_before,
            counts_as_file,
        },
    )
}

/// Leave a file evaluation: the file ends, not the task that evaluates it.
fn leave_file_evaluation(parser: &mut Parser, file: FileEvaluation) {
    if file.counts_as_file {
        parser.leave_file_evaluation();
    }
    parser.current_filename.replace(file.filename_before);
    parser.set_scope(file.scoped_before);
    parser.libdata_mut().exit_current_script = false;
}

/// Enter an event handler's evaluation: its block, function store, scope and statuses.
///
/// The entries are recorded in `EventEvaluation` because they are part of the evaluation, not of the
/// native call: a suspension inside the handler continues with them in force.
fn enter_event_evaluation(parser: &mut Parser, event: &mut EventEvaluation) -> BlockId {
    if let Some(store) = &event.functions {
        let saved = std::mem::replace(parser.functions_mut(), store.copy_for_task());
        event.functions_before = Some(saved);
    }
    let scoped_before = parser.scope();
    parser.set_scope(ScopedData {
        is_event: true,
        suppress_fish_trace: true,
        is_interactive: false,
        ..scoped_before
    });
    event.scope_before = Some(scoped_before);
    event.statuses_before = Some(parser.last_statuses());
    parser.set_last_statuses(event.statuses.clone());
    parser.push_block(Block::event_block(event.event.clone()))
}

/// Leave an event handler's evaluation, restoring the store, scope and statuses it replaced.
fn leave_event_evaluation(parser: &mut Parser, event: &mut EventEvaluation) {
    if let Some(store) = event.functions_before.take() {
        *parser.functions_mut() = store;
    }
    if let Some(scope) = event.scope_before.take() {
        parser.set_scope(scope);
    }
    if let Some(statuses) = event.statuses_before.take() {
        parser.set_last_statuses(statuses);
    }
    // A one-shot handler answers one event, which this evaluation is.
    if event.handler.is_one_shot() {
        event::remove_handler(&event.handler);
    }
}

/// The outcome of running one job.
enum JobStep {
    /// The job completed with this reason.
    Completed(EndExecutionReason),

    /// The job is a simple block; this frame evaluates it.
    Frame(Box<Frame>),
}

impl ExecutionContext {
    /// Construct a context in preparation for evaluating a node in a tree, with the given block_io.
    /// The execution context may access the parser and parent job group (if any) through ctx.
    pub fn new(pstree: ParsedSourceRef, block_io: IoChain) -> Self {
        Self {
            pstree,
            cancel_signal: None,
            block_io,
            job_group: None,
        }
    }

    fn pstree(&self) -> &ParsedSourceRef {
        &self.pstree
    }

    pub fn cancel_signal(&self) -> Option<RawSignal> {
        self.cancel_signal
    }

    /// Evaluate frames until the stack empties or a frame blocks.
    pub(crate) fn evaluate_frames(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frames: &mut FrameStack,
        initial: Frame,
    ) -> EvalOutcome {
        let mut frame = initial;
        let mut child_result = None;
        loop {
            // An event handler the evaluation fired runs at the next frame boundary: the outcome
            // this boundary carries is recorded in a result frame and delivered once the handler
            // ends.
            if let Some(event) = self.take_event_frame(ctx) {
                let source = frame.parsed_source();
                frames.push(frame);
                frames.push(Frame::Result(ResultFrame {
                    result: child_result.take(),
                    source,
                }));
                frame = event;
                continue;
            }
            let source = frame.parsed_source();
            self.pstree = source;
            ctx.job_group = self.job_group.clone();
            match self.step_frame(ctx, &mut frame, child_result.take()) {
                FrameAction::Push(child) => {
                    frames.push(frame);
                    frame = *child;
                }
                FrameAction::Done(reason) => match frames.pop() {
                    Some(parent) => {
                        child_result = Some(reason);
                        frame = parent;
                    }
                    None => return EvalOutcome::Completed(reason),
                },
                FrameAction::Block(reason) => {
                    frames.push(frame);
                    return EvalOutcome::Blocked(reason);
                }
                FrameAction::Suspend => {
                    frames.push(frame);
                    return EvalOutcome::Suspended;
                }
                FrameAction::Stop => {
                    return EvalOutcome::Stopped;
                }
                FrameAction::Resume => match frames.pop() {
                    Some(parent) => {
                        child_result = None;
                        frame = parent;
                    }
                    None => unreachable!("a result frame follows the frame it continues"),
                },
            }
        }
    }

    /// Return the evaluation of the next event the current task queued, when it has one.
    fn take_event_frame(&mut self, ctx: &mut OperationContext<'_>) -> Option<Frame> {
        let task = ctx.parser().current_task_id();
        loop {
            let dispatch = ctx.parser().take_pending_event(task)?;
            // A handler an earlier handler erased does not run.
            if dispatch
                .handler
                .removed
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                continue;
            }
            let mut buffer = dispatch.handler.function_name.clone();
            for argument in dispatch.event.arguments() {
                buffer.push(' ');
                buffer.push_utfstr(&escape(argument));
            }
            let parsed = ctx.parser().parse_eval_source(&buffer)?;
            if std::env::var_os("FISH_TASK_DEBUG").is_some() {
                eprintln!("DBG event frame task={task:?} handler={:?}", buffer);
            }
            let functions = dispatch.handler.function_store.clone();
            return Some(Frame::Eval(EvalFrame {
                jobs: parsed.top_job_list(),
                kind: EvalKind::Event(EventEvaluation {
                    event: dispatch.event,
                    handler: dispatch.handler,
                    functions,
                    statuses: dispatch.statuses,
                    functions_before: None,
                    scope_before: None,
                    statuses_before: None,
                }),
                block_id: None,
            }));
        }
    }

    /// Evaluate a frame stack that already records its frames.
    pub(crate) fn evaluate_frame_stack(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frames: &mut FrameStack,
    ) -> EvalOutcome {
        match frames.pop() {
            Some(initial) => self.evaluate_frames(ctx, frames, initial),
            None => EvalOutcome::Completed(EndExecutionReason::Ok),
        }
    }

    /// Advance one frame by one step.
    fn step_frame(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut Frame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        match frame {
            Frame::JobList(frame) => self.step_job_list(ctx, frame, child_result),
            Frame::AndorJobList(frame) => self.step_andor_job_list(ctx, frame, child_result),
            Frame::Conjunction(frame) => self.step_conjunction(ctx, frame, child_result),
            Frame::Statement(frame) => self.step_statement(ctx, frame, child_result),
            Frame::Populate(frame) => self.step_populate_frame(ctx, frame, child_result),
            Frame::SimpleBlockJob(frame) => self.step_simple_block_job(ctx, frame, child_result),
            Frame::FunctionCall(frame) => self.step_function_call(ctx, frame, child_result),
            Frame::Job(frame) => self.step_job_frame(ctx, frame, child_result),
            Frame::Stage(frame) => self.step_stage_frame(ctx, frame, child_result),
            Frame::Begin(frame) => self.step_begin(ctx, frame, child_result),
            Frame::Result(frame) => self.step_result(frame),
            Frame::Eval(frame) => self.step_eval(ctx, frame, child_result),
            Frame::If(frame) => self.step_if(ctx, frame, child_result),
            Frame::While(frame) => self.step_while(ctx, frame, child_result),
            Frame::For(frame) => self.step_for(ctx, frame, child_result),
            Frame::Switch(frame) => self.step_switch(ctx, frame, child_result),
        }
    }

    /// Report the outcome a result frame carries to the frame below it.
    fn step_result(&mut self, frame: &ResultFrame) -> FrameAction {
        match frame.result {
            Some(reason) => FrameAction::Done(reason),
            None => FrameAction::Resume,
        }
    }

    /// Advance a job frame.
    fn step_job_frame(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut JobFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        if let Some(reason) = child_result {
            if reason != EndExecutionReason::Ok && frame.end_reason.is_none() {
                frame.end_reason = Some(reason);
            }

            let process_index = frame
                .active_process_index
                .take()
                .expect("a completed stage records its process");
            frame.processes_launched += 1;
            if frame.suspended_at.is_none()
                && !frame.suspension_present
                && ctx.parser().job_has_suspension(frame.job.internal_job_id)
            {
                frame.suspended_at = Some(process_index);
            }
            let process = &frame.job.processes()[process_index];
            if process.leads_pgrp && frame.job.group().wants_terminal() {
                frame
                    .handoff
                    .to_job_group(frame.job.group.as_ref().unwrap());
            }
            if frame.active_stage_is_deferred {
                frame.active_stage_is_deferred = false;
            } else {
                frame.stage_launch_index += 1;
            }
        }

        loop {
            match frame.phase {
                JobPhase::Launch => {
                    if !frame.started {
                        if frame.job.processes()[0].is_exec() {
                            if ctx.parser().current_task_is_evaluation_root() {
                                return self.launch_exec_job(ctx, frame);
                            }
                            // A task's exec starts the command as a process stage and discards the
                            // task's evaluation.
                            let process = &frame.job.processes()[0];
                            let chain = ctx.parser().evaluation_chain(&frame.block_io);
                            if exec_external_command(ctx.parser(), &frame.job, process, &chain)
                                .is_err()
                            {
                                process.mark_aborted_before_launch();
                                remove_job(ctx.parser(), &frame.job);
                                frame.end_reason.get_or_insert(EndExecutionReason::Error);
                                return self.finish_job_frame(ctx, frame);
                            }
                            let _ = process.pid().map(|pid| {
                                ctx.parser().mut_wait_handles().remove_by_pid(pid);
                            });
                            ctx.parser().finish_current_task();
                            frame.job.mark_constructed();
                            frame.started = true;
                            frame.phase = JobPhase::Wait;
                            continue;
                        }
                        frame.deferred_process = get_deferred_process(&frame.job);
                        frame.started = true;
                    }

                    if frame.stage_launch_index < frame.job.processes().len() {
                        let index = frame.stage_launch_index;
                        let process = &frame.job.processes()[index];
                        let mut proc_pipes = PartialPipes::default();
                        std::mem::swap(&mut proc_pipes.read, &mut frame.pipe_read_for_next_stage);
                        if !process.is_last_in_job {
                            let Ok(pipes) = make_autoclose_pipes() else {
                                flog!(warning, wgettext!(PIPE_ERROR));
                                abort_pipeline_from(&frame.job, index);
                                frame.pipeline_aborted = true;
                                frame.stage_launch_index = frame.job.processes().len();
                                frame.pipe_read_for_next_stage = None;
                                continue;
                            };
                            frame.pipe_read_for_next_stage = Some(Arc::new(pipes.read));
                            proc_pipes.write = Some(Arc::new(pipes.write));
                            if Some(index) == frame.deferred_process {
                                frame.deferred_pipes = proc_pipes;
                                frame.stage_launch_index += 1;
                                continue;
                            }
                        }

                        let deferred_pipes = &frame.deferred_pipes;
                        if std::env::var_os("FISH_TASK_DEBUG").is_some() {
                            eprintln!(
                                "DBG jobframe launch index={index} chain={:?} proc={:?}",
                                frame.block_io,
                                process.argv0()
                            );
                        }
                        match launch_stage(
                            ctx.parser(),
                            &frame.job,
                            process,
                            frame.block_io.clone(),
                            proc_pipes,
                            deferred_pipes,
                            false,
                        ) {
                            Ok(Some(mut stage)) => {
                                frame.active_process_index = Some(index);
                                frame.active_stage_is_deferred = false;
                                // Run the job's task stages to their first blocking point before a
                                // stage that the job frame evaluates in place reads their output.
                                ctx.parser()
                                    .run_runnable_tasks_of_job(frame.job.internal_job_id);
                                apply_stage_handoff(
                                    ctx.parser(),
                                    frame.job.internal_job_id,
                                    index,
                                    &mut stage,
                                );
                                frame.suspension_present =
                                    ctx.parser().job_has_suspension(frame.job.internal_job_id);
                                return Self::push_stage_frame(
                                    ctx.parser().current_task_operation_count(),
                                    frame,
                                    stage,
                                );
                            }
                            Ok(None) => {
                                frame.processes_launched += 1;
                                if process.leads_pgrp && frame.job.group().wants_terminal() {
                                    frame
                                        .handoff
                                        .to_job_group(frame.job.group.as_ref().unwrap());
                                }
                                frame.stage_launch_index += 1;
                                continue;
                            }
                            Err(()) => {
                                frame.pipeline_aborted = true;
                                abort_pipeline_from(&frame.job, index);
                                frame.stage_launch_index = frame.job.processes().len();
                                frame.pipe_read_for_next_stage = None;
                                continue;
                            }
                        }
                    }

                    if !frame.deferred_stage_launched {
                        frame.deferred_stage_launched = true;
                        if let Some(dp) = frame.deferred_process {
                            if frame.pipeline_aborted {
                                frame.job.processes()[dp].mark_aborted_before_launch();
                            } else {
                                let pipes = std::mem::take(&mut frame.deferred_pipes);
                                match launch_stage(
                                    ctx.parser(),
                                    &frame.job,
                                    &frame.job.processes()[dp],
                                    frame.block_io.clone(),
                                    pipes,
                                    &PartialPipes::default(),
                                    true,
                                ) {
                                    Ok(Some(mut stage)) => {
                                        frame.active_process_index = Some(dp);
                                        frame.active_stage_is_deferred = true;
                                        ctx.parser()
                                            .run_runnable_tasks_of_job(frame.job.internal_job_id);
                                        apply_stage_handoff(
                                            ctx.parser(),
                                            frame.job.internal_job_id,
                                            dp,
                                            &mut stage,
                                        );
                                        frame.suspension_present = ctx
                                            .parser()
                                            .job_has_suspension(frame.job.internal_job_id);
                                        return Self::push_stage_frame(
                                            ctx.parser().current_task_operation_count(),
                                            frame,
                                            stage,
                                        );
                                    }
                                    Ok(None) => {
                                        frame.processes_launched += 1;
                                    }
                                    Err(()) => {
                                        frame.job.processes()[dp].mark_aborted_before_launch();
                                    }
                                }
                            }
                        }
                        continue;
                    }

                    frame.pipe_read_for_next_stage = None;
                    if frame.pipeline_aborted && frame.processes_launched == 0 {
                        if let Some(statuses) = frame.job.statuses() {
                            ctx.parser().set_last_statuses(statuses);
                            ctx.parser().libdata_mut().status_count += 1;
                        }
                        remove_job(ctx.parser(), &frame.job);
                        return self.finish_job_frame(ctx, frame);
                    }

                    flogf!(
                        exec_job_exec,
                        "Executed job %d from command '%s'",
                        frame.job.job_id(),
                        frame.job.command()
                    );
                    frame.job.mark_constructed();
                    if !frame.job.is_foreground()
                        && let Some(last_pid) = frame.job.last_pid()
                    {
                        ctx.parser().vars().set_last_pid(last_pid.to_wstring());
                    }
                    frame.phase = JobPhase::Wait;
                }
                JobPhase::Wait => {
                    if frame.job.is_initially_background() {
                        return self.finish_job_frame(ctx, frame);
                    }

                    if let Some(suspend_index) = frame.suspended_at {
                        // The stages after the suspending stage are its consumers and run to
                        // completion; the stages before it produce the suspended stream.
                        while frame.job.processes()[suspend_index + 1..]
                            .iter()
                            .any(|process| !process.is_completed() && !process.is_stopped())
                        {
                            let _ = ctx.parser().run_scheduler(None);
                            process_mark_finished_children(
                                ctx.parser(),
                                true,
                                Some(&frame.block_io),
                            );
                        }
                        crate::proc::collect_finished_process_output(&frame.block_io);
                        if let Some(statuses) = frame.job.statuses() {
                            ctx.parser().set_last_statuses(statuses);
                            ctx.parser().libdata_mut().status_count += 1;
                        }
                        if !frame.job.is_completed() {
                            frame.job.group().set_is_foreground(false);
                        }
                        return self.finish_job_frame(ctx, frame);
                    }

                    if frame.job.is_completed() {
                        crate::proc::collect_finished_process_output(&frame.block_io);
                        let last_process = frame
                            .job
                            .processes()
                            .last()
                            .expect("the job records its last stage");
                        let last_process_status = last_process.status();
                        let last_process_exited = last_process_status.normal_exited()
                            || last_process_status.signal_exited();
                        if last_process_exited && let Some(statuses) = frame.job.statuses() {
                            ctx.parser().set_last_statuses(statuses);
                            ctx.parser().libdata_mut().status_count += 1;
                        }
                        return self.finish_job_frame(ctx, frame);
                    }

                    if ctx
                        .parser()
                        .job_with_internal_id(frame.job.internal_job_id)
                        .is_none()
                    {
                        // The job entry was removed while it ran, as a disowned job is.
                        return self.finish_job_frame(ctx, frame);
                    }

                    if ctx.parser().job_has_task_stages(&frame.job)
                        && ctx.parser().job_is_suspended(&frame.job)
                    {
                        // Every task of the job is suspended and every process stage is stopped, so
                        // no stage can progress without a job-control operation. The enclosing task
                        // stops waiting and the job stays in the table as a suspended job.
                        if let Some(statuses) = frame.job.statuses() {
                            ctx.parser().set_last_statuses(statuses);
                            ctx.parser().libdata_mut().status_count += 1;
                        }
                        if !frame.job.is_completed() {
                            frame.job.group().set_is_foreground(false);
                        }
                        return self.finish_job_frame(ctx, frame);
                    }

                    if frame.job.is_stopped() || fish_is_unwinding_for_exit() {
                        if frame.job.is_stopped() {
                            frame.handoff.save_tty_modes();
                        }
                        return self.finish_job_frame(ctx, frame);
                    }

                    return FrameAction::Block(WaitReason::job(frame.job.internal_job_id));
                }
            }
        }
    }

    fn push_stage_frame(
        operation_depth: usize,
        frame: &JobFrame,
        stage: PendingStage,
    ) -> FrameAction {
        let process = &frame.job.processes()[stage.process_index];
        let parsed_source = match &process.typ {
            ProcessType::Builtin => frame.parsed_source.clone(),
            ProcessType::Function { props: Some(props) } => props.func_node.parsed_source_ref(),
            ProcessType::BlockNode(statement) => statement.parsed_source_ref(),
            _ => unreachable!("a pending stage is a shell-evaluated stage"),
        };
        push_frame(Frame::Stage(Box::new(StageFrame {
            job: Rc::clone(&frame.job),
            node: frame.node.clone(),
            stage,
            assignment_block: None,
            stage_scope_block: None,
            started: false,
            stage_completed: false,
            delivery_write: None,
            block_io_before: None,
            node_before: None,
            scoped_data_before: None,
            job_group_before: None,
            output_bufferfill: None,
            parsed_source,
            operation_depth,
            eval_source_exec_count: None,
        })))
    }

    /// Launch an exec job: it replaces the shell process and returns only on failure.
    fn launch_exec_job(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut JobFrame,
    ) -> FrameAction {
        if allow_exec_with_background_jobs(ctx.parser()) {
            for assignment in &frame.job.processes()[0].variable_assignments {
                ctx.parser().set_var(
                    &assignment.variable_name,
                    ParserEnvSetMode::new(EnvMode::LOCAL_EXPORTED),
                    assignment.values.clone(),
                );
            }
            let parser = ctx.parser();
            let is_repainting = parser.is_repainting();
            let chain = parser.evaluation_chain(&frame.block_io);
            internal_exec(parser.vars(), is_repainting, &frame.job, chain);
            let status = if frame.job.flags().negate { 0 } else { 1 };
            ctx.parser().set_last_statuses(Statuses::just(status));
        }
        for process in frame.job.processes().iter() {
            process.mark_aborted_before_launch();
        }
        remove_job(ctx.parser(), &frame.job);
        frame.end_reason.get_or_insert(EndExecutionReason::Error);
        self.finish_job_frame(ctx, frame)
    }

    /// Finish a job frame: record its profile entry, its universal variables and its cancellation.
    fn finish_job_frame(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut JobFrame,
    ) -> FrameAction {
        let cancel_signal = finish_job_frame_record(ctx.parser(), frame, Some(&self.block_io));
        if self.cancel_signal.is_none() {
            self.cancel_signal = cancel_signal;
        }
        FrameAction::Done(frame.end_reason.unwrap_or(EndExecutionReason::Ok))
    }

    /// Advance a shell-evaluated job stage.
    /// Restore the scope a builtin stage replaced with its own.
    fn restore_builtin_stage_scope(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut StageFrame,
    ) {
        self.restore_stage_scope(ctx, frame);
        if let Some(saved) = frame.block_io_before.take() {
            self.set_block_io(ctx, saved);
        }
        pop_assignment_block(ctx.parser(), frame.assignment_block.take());
    }

    /// Record the block descriptors the execution writes through on the task that owns them.
    fn set_block_io(&mut self, ctx: &mut OperationContext<'_>, block_io: IoChain) {
        self.block_io = block_io;
        let job_group = self.job_group.clone();
        ctx.parser()
            .set_current_task_evaluation_context(self.block_io.clone(), job_group);
    }

    /// Record the job group the execution reuses on the task that owns it.
    fn set_job_group(
        &mut self,
        ctx: &mut OperationContext<'_>,
        job_group: Option<crate::proc::JobGroupRef>,
    ) {
        self.job_group = job_group;
        let block_io = self.block_io.clone();
        ctx.parser()
            .set_current_task_evaluation_context(block_io, self.job_group.clone());
    }

    /// Advance the blocking operation the stage's builtin left to complete.
    fn step_stage_frame_operation(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut StageFrame,
    ) -> FrameAction {
        match step_stage_operation(ctx.parser()) {
            OperationStep::Done(status) => {
                let process_index = frame.stage.process_index;
                let chain = frame.stage.chain.clone();
                complete_stage_process(ctx.parser(), &frame.job, process_index, &chain, status);
                if ctx.parser().current_task_requested_suspension() {
                    frame.stage_completed = true;
                    return FrameAction::Suspend;
                }
                FrameAction::Done(EndExecutionReason::Ok)
            }
            OperationStep::Blocked(reason) => FrameAction::Block(reason),
            OperationStep::Next(_) | OperationStep::Continue => {
                unreachable!("the operation dispatcher runs the operation to a step")
            }
        }
    }

    /// Complete a builtin stage, writing its captured output first when it has any.
    fn finish_stage_builtin_output(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut StageFrame,
        status: Option<c_int>,
        transfers: Vec<ByteTransfer>,
    ) -> FrameAction {
        if transfers.is_empty() {
            let process_index = frame.stage.process_index;
            let chain = frame.stage.chain.clone();
            complete_stage_process(ctx.parser(), &frame.job, process_index, &chain, status);
            if ctx.parser().current_task_requested_suspension() {
                frame.stage_completed = true;
                return FrameAction::Suspend;
            }
            return FrameAction::Done(EndExecutionReason::Ok);
        }
        let current = ctx.parser().current_task_id();
        ctx.parser().set_task_operation(
            current,
            StageOperation::Write(TaskWriteOperation {
                transfers,
                current: 0,
                status,
            }),
        );
        self.step_stage_frame_operation(ctx, frame)
    }

    fn step_stage_frame(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut StageFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        if frame.stage_completed {
            if std::env::var_os("FISH_TASK_DEBUG").is_some() {
                eprintln!(
                    "DBG stage-completed block_io={:?} before={:?}",
                    self.block_io, frame.block_io_before
                );
            }
            // The words a resume delivers are the resumed command's result: the stage's downstream
            // pipe when it feeds one, otherwise the enclosing evaluation's output. The stage's own
            // redirections select only its output, not its result.
            if let Some(values) = ctx.parser().take_delivered_values() {
                // The stage restored its enclosing descriptors when its builtin returned, so the
                // execution context's block IO is the enclosing output the result belongs to.
                let pipeline_result_destination = match &frame.stage.output_pipe {
                    Some(pipe) => PipelineResultDestination::Pipe(Arc::clone(pipe)),
                    None => {
                        let context = self.block_io.clone();
                        PipelineResultDestination::Enclosing(
                            ctx.parser().evaluation_chain(&context),
                        )
                    }
                };
                let transfers =
                    crate::exec::delivered_value_transfers(&values, &pipeline_result_destination);
                if !transfers.is_empty() {
                    frame.delivery_write = Some(TaskWriteOperation {
                        transfers,
                        current: 0,
                        status: None,
                    });
                }
            }
            if let Some(write) = &mut frame.delivery_write {
                match write_operation_step(write) {
                    WriteOperationStep::Finished => frame.delivery_write = None,
                    WriteOperationStep::Blocked(fd) => {
                        return FrameAction::Block(WaitReason::writable(fd));
                    }
                }
            }
            // The stage completed before the task suspended. Its expressions, assignment block and
            // descriptor chain are restored here, and its completion is reported to the parent.
            self.restore_stage_scope(ctx, frame);
            if let Some(stage_scope_block) = frame.stage_scope_block.take() {
                ctx.parser().pop_block(stage_scope_block);
            }
            pop_assignment_block(ctx.parser(), frame.assignment_block.take());
            if let Some(saved) = frame.block_io_before.take() {
                self.set_block_io(ctx, saved);
            }
            return FrameAction::Done(EndExecutionReason::Ok);
        }
        if ctx.parser().current_task_operation_count() > frame.operation_depth {
            return self.step_stage_frame_operation(ctx, frame);
        }
        if let Some(reason) = child_result {
            if reason == EndExecutionReason::Ok
                && let Some(prev_exec_count) = frame.eval_source_exec_count.take()
                && ctx.parser().libdata().exec_count == prev_exec_count
            {
                ctx.parser()
                    .set_last_statuses(Statuses::just(STATUS_CMD_OK));
            }
            let process_index = frame.stage.process_index;
            let chain = frame.stage.chain.clone();
            self.restore_stage_scope(ctx, frame);
            if let Some(stage_scope_block) = frame.stage_scope_block.take() {
                ctx.parser().pop_block(stage_scope_block);
            }
            pop_assignment_block(ctx.parser(), frame.assignment_block.take());
            if let Some(saved) = frame.block_io_before.take() {
                self.set_block_io(ctx, saved);
            }

            if let Some(bufferfill) = frame.output_bufferfill.take() {
                // Finish the bufferfills - exhaust and close our pipes.
                // Copy the output from the bufferfill back to the streams.
                // Note it is important that we hold no other references to the bufferfills here - they need to
                // deallocate to close.
                let contents = IoBufferfill::finish(bufferfill).newline_serialized();
                let process = &frame.job.processes()[process_index];
                process
                    .status
                    .set(ProcStatus::from_exit_code(ctx.parser().last_status()));
                run_internal_process_or_short_circuit(
                    ctx.parser(),
                    &frame.job,
                    process,
                    contents,
                    vec![],
                    &chain,
                );
                return FrameAction::Done(EndExecutionReason::Ok);
            }

            let status = ctx.parser().last_status();
            complete_stage_process(
                ctx.parser(),
                &frame.job,
                process_index,
                &chain,
                Some(status),
            );
            return FrameAction::Done(reason);
        }

        frame.started = true;
        let mut chain = frame.stage.chain.clone();
        let assignments = &frame.stage.variable_assignments;

        if frame.stage.piped_output_needs_buffering {
            // If stdout is piped, then its output must go to the streams, not to the io_chain in our
            // streams, because the pipe may be intended to be consumed by a process which
            // is not yet launched (#6806). If stdout is NOT redirected, it must see the tty (#6955). So
            // create a bufferfill for stdout if and only if stdout is piped.
            // Note do not do this if stdout is merely redirected (say, to a file); we don't want to
            // buffer in that case.
            match IoBufferfill::create() {
                Ok(bufferfill) => {
                    chain.push(bufferfill.clone());
                    frame.output_bufferfill = Some(bufferfill);
                }
                Err(_) => {
                    abort_pipeline_from(&frame.job, frame.stage.process_index);
                    return FrameAction::Done(EndExecutionReason::Error);
                }
            }
        }

        // The stage runs with its job's node and one more evaluation level, so a diagnostic the
        // stage reports carries the command line it came from.
        frame.node_before = Some(
            ctx.parser()
                .current_node()
                .replace(Some(frame.node.clone())),
        );
        let mut scope = ctx.parser().scope();
        frame.scoped_data_before = Some(scope);
        scope.eval_level += 1;
        ctx.parser().set_scope(scope);
        frame.job_group_before = Some(self.job_group.take());
        self.set_job_group(ctx, frame.job.group.clone());

        frame.assignment_block = push_assignment_block(ctx.parser(), assignments);
        let process_index = frame.stage.process_index;
        let process = &frame.job.processes()[process_index];
        if matches!(
            process.typ,
            ProcessType::Function { .. } | ProcessType::BlockNode(_)
        ) {
            frame.stage_scope_block =
                Some(ctx.parser().push_block(Block::scope_block(BlockType::Top)));
        }
        let mut evaluation_io = frame.stage.evaluation_io.clone();
        if let Some(bufferfill) = &frame.output_bufferfill {
            evaluation_io.push(bufferfill.clone());
        }
        frame.block_io_before = Some(std::mem::replace(&mut self.block_io, evaluation_io));
        let block_io = self.block_io.clone();
        let job_group = self.job_group.clone();
        ctx.parser()
            .set_current_task_evaluation_context(block_io, job_group);

        match &process.typ {
            ProcessType::Builtin => {
                let chain = frame.stage.chain.clone();
                let previous_pending_job = ctx.parser().current_stage_job();
                let previous_assignments = ctx.parser().pending_stage_assignments().to_vec();
                let operation_depth = ctx.parser().current_task_operation_count();
                ctx.parser().set_pending_stage(
                    Some(frame.job.internal_job_id),
                    frame.stage.variable_assignments.clone(),
                );
                let (status, segments) =
                    exec_builtin_process_for_task(ctx.parser(), &frame.job, process, &chain);
                ctx.parser()
                    .set_pending_stage(previous_pending_job, previous_assignments);
                if let Some(eval) = ctx.parser().take_pending_eval() {
                    if matches!(&eval.kind, EvalKind::Source { .. }) {
                        frame.eval_source_exec_count = Some(ctx.parser().libdata().exec_count);
                    }
                    return FrameAction::Push(Box::new(Frame::Eval(eval)));
                }
                let status = if status.is_empty() {
                    None
                } else {
                    Some(status.status_value())
                };
                self.restore_builtin_stage_scope(ctx, frame);
                if ctx.parser().current_task_operation_count() > operation_depth {
                    debug_assert!(
                        segments.is_empty(),
                        "a builtin that starts an operation writes no captured output"
                    );
                    return self.step_stage_frame_operation(ctx, frame);
                }
                self.finish_stage_builtin_output(ctx, frame, status, segments)
            }
            ProcessType::Function { props: Some(props) } => {
                push_frame(Frame::FunctionCall(Box::new(FunctionCallFrame {
                    props: Arc::clone(props),
                    argv: process.argv().clone(),
                    function_block: None,
                    scope_block: None,
                    prev_exec_count: 0,
                })))
            }
            ProcessType::BlockNode(statement) => push_frame(Frame::Statement(StatementFrame {
                statement: statement.clone(),
                associated_block: None,
                started: false,
                header_expansion: None,
            })),
            _ => unreachable!("a pending stage is a shell-evaluated stage"),
        }
    }

    /// Restore the node, evaluation level and job group a stage saved.
    fn restore_stage_scope(&mut self, ctx: &mut OperationContext<'_>, frame: &mut StageFrame) {
        if let Some(saved) = frame.scoped_data_before.take() {
            ctx.parser().set_scope(saved);
        }
        if let Some(saved) = frame.node_before.take() {
            ctx.parser().current_node().replace(saved);
        }
        if let Some(saved) = frame.job_group_before.take() {
            self.set_job_group(ctx, saved);
        }
    }

    /// Advance an `eval` source frame.
    fn step_eval(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut EvalFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        if let Some(reason) = child_result {
            let block = frame.block_id.take();
            match &mut frame.kind {
                EvalKind::Source { .. } => {
                    if let Some(block) = block {
                        ctx.parser().pop_block(block);
                    }
                    return FrameAction::Done(reason);
                }
                EvalKind::Cursor { resumed } => {
                    if let Some(block) = block {
                        ctx.parser().pop_block(block);
                    }
                    return if *resumed {
                        FrameAction::Done(reason)
                    } else {
                        FrameAction::Stop
                    };
                }
                EvalKind::NotFound {
                    io_before,
                    statuses,
                    ..
                } => {
                    if let Some(block) = block {
                        ctx.parser().pop_block(block);
                    }
                    if let Some(io) = io_before.take() {
                        self.block_io = io;
                        let block_io = self.block_io.clone();
                        let job_group = self.job_group.clone();
                        ctx.parser()
                            .set_current_task_evaluation_context(block_io, job_group);
                    }
                    ctx.parser().set_last_statuses(statuses.clone());
                    return FrameAction::Done(EndExecutionReason::Ok);
                }
                EvalKind::File { file, .. } => {
                    if let Some(block) = block {
                        ctx.parser().pop_block(block);
                    }
                    if let Some(file) = file.take() {
                        leave_file_evaluation(ctx.parser(), file);
                    }
                    return FrameAction::Done(EndExecutionReason::Ok);
                }
                EvalKind::Event(event) => {
                    if let Some(block) = block {
                        ctx.parser().pop_block(block);
                    }
                    leave_event_evaluation(ctx.parser(), event);
                    return FrameAction::Done(EndExecutionReason::Ok);
                }
                EvalKind::Autoload {
                    functions_before,
                    file,
                    ..
                } => {
                    if let Some(block) = block {
                        ctx.parser().pop_block(block);
                    }
                    if let Some(store) = functions_before.take() {
                        *ctx.parser().functions_mut() = store;
                    }
                    if let Some(file) = file.take() {
                        leave_file_evaluation(ctx.parser(), file);
                    }
                    let kind = std::mem::replace(
                        &mut frame.kind,
                        EvalKind::Source {
                            block_type: BlockType::Top,
                        },
                    );
                    let EvalKind::Autoload { autoload, .. } = kind else {
                        unreachable!("the kind is the autoload the frame started with")
                    };
                    autoload.finish(ctx.parser());
                    return FrameAction::Done(EndExecutionReason::Ok);
                }
            }
        }
        match &mut frame.kind {
            EvalKind::Source { block_type } => {
                let block = ctx.parser().push_block(Block::scope_block(*block_type));
                frame.block_id = Some(block);
            }
            EvalKind::Cursor { .. } => {
                let block = ctx.parser().push_block(Block::scope_block(BlockType::Top));
                frame.block_id = Some(block);
            }
            EvalKind::NotFound {
                event,
                io_before,
                statuses,
            } => {
                let io = self.not_found_io();
                let previous = std::mem::replace(&mut self.block_io, io);
                *io_before = Some(previous);
                let block_io = self.block_io.clone();
                let job_group = self.job_group.clone();
                ctx.parser()
                    .set_current_task_evaluation_context(block_io, job_group);
                let block = ctx.parser().push_block(Block::event_block(event.clone()));
                frame.block_id = Some(block);
                ctx.parser().set_last_statuses(statuses.clone());
            }
            EvalKind::File {
                filename,
                argv,
                file,
            } => {
                let (block, evaluation) = enter_file_evaluation(
                    ctx.parser(),
                    filename,
                    Some(std::mem::take(argv)),
                    false,
                );
                frame.block_id = Some(block);
                *file = Some(evaluation);
            }
            EvalKind::Event(event) => {
                let block = enter_event_evaluation(ctx.parser(), event);
                frame.block_id = Some(block);
            }
            EvalKind::Autoload {
                autoload,
                functions_before,
                file,
            } => {
                let saved = std::mem::replace(
                    ctx.parser().functions_mut(),
                    function::FunctionStore::shell(),
                );
                *functions_before = Some(saved);
                match &autoload.source {
                    function::AutoloadSource::Command(_) => {
                        let block = ctx.parser().push_block(Block::scope_block(BlockType::Top));
                        frame.block_id = Some(block);
                    }
                    function::AutoloadSource::File { filename, .. } => {
                        let filename = std::sync::Arc::clone(filename);
                        let (block, evaluation) =
                            enter_file_evaluation(ctx.parser(), &filename, None, true);
                        frame.block_id = Some(block);
                        *file = Some(evaluation);
                    }
                }
            }
        }
        let block = frame.block_id.expect("the eval source pushed its block");
        FrameAction::Push(Box::new(Frame::JobList(JobListFrame {
            jobs: frame.jobs.clone(),
            next_conjunction: 0,
            associated_block: Some(block),
            checked: false,
            result: EndExecutionReason::Ok,
        })))
    }

    /// Advance a command list frame.
    fn step_job_list(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut JobListFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        if let Some(reason) = child_result {
            frame.result = reason;
            frame.next_conjunction += 1;
        }
        if !frame.checked {
            frame.checked = true;
            // Check for infinite recursion: a function which immediately calls itself.
            let mut func_name = WString::new();
            if let Some(infinite_recursive_node) =
                self.infinite_recursive_statement_in_job_list(ctx, &frame.jobs, &mut func_name)
            {
                return FrameAction::Done(report_error!(
                    self,
                    ctx,
                    STATUS_CMD_ERROR,
                    infinite_recursive_node,
                    INFINITE_FUNC_RECURSION_ERR_MSG,
                    func_name
                ));
            }

            // Check for stack overflow in case of function calls (regular stack overflow) or
            // string substitution blocks, which can be recursively called with eval (issue #9302).
            let block_type = frame.associated_block.map_or(BlockType::Top, |block| {
                ctx.parser().block_with_id(block).typ()
            });
            if (block_type == BlockType::Top && ctx.parser().function_stack_is_overflowing())
                || (block_type == BlockType::Subst && ctx.parser().is_eval_depth_exceeded())
            {
                return FrameAction::Done(report_error!(
                    self,
                    ctx,
                    STATUS_CMD_ERROR,
                    &frame.jobs,
                    CALL_STACK_LIMIT_EXCEEDED_ERR_MSG
                ));
            }
        }
        if frame.next_conjunction >= frame.jobs.len() {
            return FrameAction::Done(frame.result);
        }
        let conjunction = node_ref_of(&frame.jobs, &frame.jobs[frame.next_conjunction]);
        push_frame(Frame::Conjunction(ConjunctionFrame {
            conjunction,
            associated_block: frame.associated_block,
            next_job: 0,
            tested_decorator: false,
            awaiting_child: false,
            result: EndExecutionReason::Ok,
        }))
    }

    /// Advance an and-or list frame.
    fn step_andor_job_list(
        &mut self,
        _ctx: &mut OperationContext<'_>,
        frame: &mut AndorJobListFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        if let Some(reason) = child_result {
            frame.result = reason;
            frame.next_job += 1;
        }
        if frame.next_job >= frame.jobs.len() {
            return FrameAction::Done(frame.result);
        }
        let conjunction = node_ref_of(&frame.jobs, &frame.jobs[frame.next_job].job);
        push_frame(Frame::Conjunction(ConjunctionFrame {
            conjunction,
            associated_block: frame.associated_block,
            next_job: 0,
            tested_decorator: false,
            awaiting_child: false,
            result: EndExecutionReason::Ok,
        }))
    }

    /// Advance a conjunction frame.
    fn step_conjunction(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut ConjunctionFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        if let Some(reason) = child_result {
            frame.result = reason;
            frame.next_job += 1;
            frame.awaiting_child = false;
        }
        if !frame.tested_decorator {
            frame.tested_decorator = true;
            if let Some(reason) = self.check_end_execution(ctx) {
                return FrameAction::Done(reason);
            }
            if let Some(decorator) = &frame.conjunction.decorator {
                let last_status = ctx.parser().last_status();
                let skip = match decorator.keyword() {
                    ParseKeyword::And => last_status != 0,
                    ParseKeyword::Or => last_status == 0,
                    _ => unreachable!(),
                };
                if skip {
                    return FrameAction::Done(EndExecutionReason::Ok);
                }
            }
        }
        loop {
            if frame.next_job == 0 {
                let job_node = node_ref_of(&frame.conjunction, &frame.conjunction.job);
                match self.run_job_step(ctx, &job_node, frame.associated_block) {
                    JobStep::Completed(reason) => {
                        frame.result = reason;
                        frame.next_job += 1;
                        continue;
                    }
                    JobStep::Frame(child) => {
                        frame.awaiting_child = true;
                        return FrameAction::Push(child);
                    }
                }
            }
            let index = frame.next_job - 1;
            if index >= frame.conjunction.continuations.len() {
                return FrameAction::Done(frame.result);
            }
            if let Some(reason) = self.check_end_execution(ctx) {
                return FrameAction::Done(reason);
            }
            let continuation = &frame.conjunction.continuations[index];
            let last_status = ctx.parser().last_status();
            let skip = match continuation.conjunction.token_type() {
                ParseTokenType::AndAnd => last_status != 0,
                ParseTokenType::OrOr => last_status == 0,
                _ => unreachable!(),
            };
            if skip {
                frame.next_job += 1;
                continue;
            }
            let job_node = node_ref_of(&frame.conjunction, &continuation.job);
            match self.run_job_step(ctx, &job_node, frame.associated_block) {
                JobStep::Completed(reason) => {
                    frame.result = reason;
                    frame.next_job += 1;
                }
                JobStep::Frame(child) => {
                    frame.awaiting_child = true;
                    return FrameAction::Push(child);
                }
            }
        }
    }

    /// Run one job, or return the frame that evaluates it when it is a simple block.
    fn run_job_step(
        &mut self,
        ctx: &mut OperationContext<'_>,
        job_node: &NodeRef<ast::JobPipeline>,
        associated_block: Option<BlockId>,
    ) -> JobStep {
        if let Some(reason) = self.check_end_execution(ctx) {
            return JobStep::Completed(reason);
        }
        if no_exec() {
            return JobStep::Completed(EndExecutionReason::Ok);
        }
        if self.job_is_simple_block(job_node) && job_node.bg.is_none() {
            let statement = node_ref_of(job_node, &job_node.statement);
            return JobStep::Frame(Box::new(Frame::SimpleBlockJob(Box::new(
                SimpleBlockJobFrame {
                    job_node: job_node.clone(),
                    statement,
                    associated_block,
                    started: false,
                    assignments: None,
                    assignment_block: None,
                    scoped_data_before: ScopedData::default(),
                    node_before: None,
                    timer: None,
                    profile_item: None,
                },
            ))));
        }
        self.run_job_leaf(ctx, job_node, associated_block)
    }

    /// Advance the frame that evaluates a simple block job.
    fn step_simple_block_job(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut SimpleBlockJobFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        if frame.assignments.is_none() {
            if let Some(reason) = child_result {
                return self.finish_simple_block_job(ctx, frame, reason);
            }
            if frame.started {
                return FrameAction::Done(EndExecutionReason::Ok);
            }
            frame.started = true;

            frame.scoped_data_before = ctx.parser().scope();
            let mut scope = frame.scoped_data_before;
            scope.eval_level += 1;
            ctx.parser().set_scope(scope);
            frame.node_before = ctx
                .parser()
                .current_node()
                .replace(Some(frame.job_node.clone()));

            if let Some(item_id) = ctx.parser().create_profile_item() {
                frame.profile_item = Some(ProfileItemFinish {
                    item_id,
                    start_time: ProfileItem::now(),
                    level: ctx.parser().scope().eval_level,
                    skipped: false,
                    command: profiling_cmd_name_for_redirectable_block(
                        &frame.statement,
                        self.pstree(),
                    ),
                });
            }
            if job_node_wants_timing(&frame.job_node) {
                frame.timer = Some(push_timer());
            }

            let assignments = self.owned_variable_assignments(&frame.job_node.variables);
            frame.assignments = Some(AssignmentExpansion::new(assignments, ctx.expansion_limit));
        }
        let step = {
            let assignments = frame
                .assignments
                .as_mut()
                .expect("the assignment expansion is recorded");
            self.step_assignment_expansion(ctx, assignments, None, child_result)
        };
        match step {
            AssignmentExpansionStep::Await(child) => FrameAction::Push(child),
            AssignmentExpansionStep::Completed(reason) => {
                let assignments = frame
                    .assignments
                    .take()
                    .expect("the assignment expansion is recorded");
                frame.assignment_block = assignments.block;
                if reason != EndExecutionReason::Ok {
                    return self.finish_simple_block_job(ctx, frame, reason);
                }
                push_frame(Frame::Statement(StatementFrame {
                    statement: frame.statement.clone(),
                    associated_block: frame.associated_block,
                    started: false,
                    header_expansion: None,
                }))
            }
        }
    }

    /// Finish a simple block job after its statement completes.
    fn finish_simple_block_job(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut SimpleBlockJobFrame,
        reason: EndExecutionReason,
    ) -> FrameAction {
        if let Some(profile_item) = frame.profile_item.take() {
            finish_profile_item(ctx.parser(), profile_item);
        }
        frame.timer.take().map(|timer| timer.take());
        let node_before = frame.node_before.take();
        let _ = ctx.parser().current_node().replace(node_before);
        ctx.parser().set_scope(frame.scoped_data_before);
        if let Some(block) = frame.assignment_block.take() {
            ctx.parser().pop_block(block);
        }
        FrameAction::Done(reason)
    }

    /// Advance a statement frame.
    fn step_statement(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut StatementFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        if let Statement::Block(block_statement) = &*frame.statement
            && let BlockStatementHeader::Function(header) = &block_statement.header
        {
            let block_statement = self.owned_node(block_statement.as_ref());
            let header = self.owned_node(header);
            return self.step_function_statement(
                ctx,
                frame,
                &block_statement,
                &header,
                child_result,
            );
        }
        if let Some(reason) = child_result {
            return FrameAction::Done(reason);
        }
        if frame.started {
            return FrameAction::Done(EndExecutionReason::Ok);
        }
        frame.started = true;

        let statement: &ast::Statement = &frame.statement;
        match statement {
            Statement::Brace(brace_statement) => {
                trace_if_enabled(ctx.parser(), L!("begin"));
                let block_id = ctx
                    .parser()
                    .push_block(Block::scope_block(BlockType::Begin));
                let contents = node_ref_of(&frame.statement, &brace_statement.jobs);
                push_frame(Frame::Begin(BeginFrame {
                    contents,
                    block_id,
                    started: false,
                }))
            }
            Statement::Block(block_statement) => match &block_statement.header {
                BlockStatementHeader::For(header) => {
                    let header = node_ref_of(&frame.statement, header);
                    let contents = node_ref_of(&frame.statement, &block_statement.jobs);
                    push_frame(Frame::For(ForFrame {
                        header,
                        contents,
                        header_expansion: None,
                        var_name: None,
                        arguments: Vec::new(),
                        event: None,
                        next_value: 0,
                        body_block: None,
                        started: false,
                        result: EndExecutionReason::Ok,
                    }))
                }
                BlockStatementHeader::While(header) => {
                    let header = node_ref_of(&frame.statement, header);
                    let contents = node_ref_of(&frame.statement, &block_statement.jobs);
                    push_frame(Frame::While(WhileFrame {
                        header,
                        contents,
                        associated_block: frame.associated_block,
                        started: false,
                        first_condition: true,
                        saved_status: Statuses::just(EXIT_SUCCESS),
                        condition_result: EndExecutionReason::Ok,
                        stage: WhileStage::Condition,
                        awaiting_child: false,
                        body_block: None,
                        result: EndExecutionReason::Ok,
                    }))
                }
                BlockStatementHeader::Function(_) => {
                    unreachable!("a function definition's header is expanded before the statement")
                }
                BlockStatementHeader::Begin(_) => {
                    trace_if_enabled(ctx.parser(), L!("begin"));
                    let block_id = ctx
                        .parser()
                        .push_block(Block::scope_block(BlockType::Begin));
                    let contents = node_ref_of(&frame.statement, &block_statement.jobs);
                    push_frame(Frame::Begin(BeginFrame {
                        contents,
                        block_id,
                        started: false,
                    }))
                }
            },
            Statement::If(if_statement) => {
                let statement = node_ref_of(&frame.statement, if_statement.as_ref());
                push_frame(Frame::If(IfFrame {
                    statement,
                    associated_block: frame.associated_block,
                    clause_index: 0,
                    stage: IfStage::Condition,
                    awaiting_child: false,
                    body_block: None,
                    result: EndExecutionReason::Ok,
                }))
            }
            Statement::Switch(switch_statement) => {
                let statement = node_ref_of(&frame.statement, switch_statement.as_ref());
                push_frame(Frame::Switch(SwitchFrame {
                    statement,
                    block_id: None,
                    value_expansion: None,
                    value: None,
                    case_expansion: None,
                    case_index: 0,
                    result: EndExecutionReason::Ok,
                    awaiting_child: false,
                }))
            }
            Statement::Decorated(_) | Statement::Not(_) => panic!(),
        }
    }

    /// Advance a function definition's header expansion.
    fn step_function_statement(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut StatementFrame,
        block_statement: &NodeRef<ast::BlockStatement>,
        header: &NodeRef<ast::FunctionHeader>,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        if frame.header_expansion.is_none() {
            let mut argument_nodes = vec![self.owned_node(&header.first_arg)];
            argument_nodes
                .extend(self.owned_argument_nodes(&Self::get_argument_nodes(&header.args)));
            frame.header_expansion = Some(ArgumentExpansion::new(
                argument_nodes,
                WildcardNoMatchBehavior::Fail,
                ctx.expansion_limit,
            ));
        }
        let step = {
            let expansion = frame
                .header_expansion
                .as_mut()
                .expect("the header expansion is recorded");
            self.step_argument_expansion(ctx, expansion, child_result)
        };
        match step {
            ArgumentExpansionStep::Await(child) => FrameAction::Push(child),
            ArgumentExpansionStep::Completed(reason) => {
                let mut expansion = frame
                    .header_expansion
                    .take()
                    .expect("the header expansion is recorded");
                if reason != EndExecutionReason::Ok {
                    return FrameAction::Done(reason);
                }
                let arguments = expansion.take_words();
                FrameAction::Done(self.define_function(ctx, block_statement, header, arguments))
            }
        }
    }

    /// Advance a begin or brace block frame.
    fn step_begin(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut BeginFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        if let Some(reason) = child_result {
            ctx.parser().pop_block(frame.block_id);
            trace_if_enabled(ctx.parser(), L!("end begin"));
            return FrameAction::Done(reason);
        }
        if !frame.started {
            frame.started = true;
            return push_frame(Frame::JobList(JobListFrame {
                jobs: frame.contents.clone(),
                next_conjunction: 0,
                associated_block: Some(frame.block_id),
                checked: false,
                result: EndExecutionReason::Ok,
            }));
        }
        FrameAction::Done(EndExecutionReason::Ok)
    }

    /// Advance a function call frame.
    fn step_function_call(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut FunctionCallFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        if let Some(reason) = child_result {
            if let Some(scope_block) = frame.scope_block.take() {
                ctx.parser().pop_block(scope_block);
            }
            if let Some(function_block) = frame.function_block.take() {
                function_restore_environment(ctx.parser(), function_block);
            }
            let libdata = ctx.parser().libdata();
            let was_empty =
                reason == EndExecutionReason::Ok && libdata.exec_count == frame.prev_exec_count;
            if was_empty {
                ctx.parser().set_last_statuses(Statuses::just(EXIT_SUCCESS));
            }
            return FrameAction::Done(reason);
        }

        frame.prev_exec_count = ctx.parser().libdata().exec_count;
        frame.function_block = Some(function_prepare_environment(
            ctx.parser(),
            frame.argv.clone(),
            &frame.props,
        ));
        let scope_block = ctx.parser().push_block(Block::scope_block(BlockType::Top));
        frame.scope_block = Some(scope_block);
        let body = frame.props.func_node.child_ref(|node| &node.jobs);
        push_frame(Frame::JobList(JobListFrame {
            jobs: body,
            next_conjunction: 0,
            associated_block: Some(scope_block),
            checked: false,
            result: EndExecutionReason::Ok,
        }))
    }

    /// Advance an if statement frame.
    fn step_if(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut IfFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        if let Some(reason) = child_result {
            match frame.stage {
                IfStage::Condition => {
                    if reason == EndExecutionReason::Ok {
                        let Some(clause) = if_clause_of(&frame.statement, frame.clause_index)
                        else {
                            return FrameAction::Done(EndExecutionReason::Ok);
                        };
                        let tail = node_ref_of(&frame.statement, &clause.andor_tail);
                        frame.stage = IfStage::Andor;
                        frame.awaiting_child = true;
                        return push_frame(Frame::AndorJobList(AndorJobListFrame {
                            jobs: tail,
                            next_job: 0,
                            associated_block: frame.associated_block,
                            result: EndExecutionReason::Ok,
                        }));
                    }
                    return self.advance_if_clause(ctx, frame);
                }
                IfStage::Andor => {
                    let take_branch = reason == EndExecutionReason::Ok
                        && ctx.parser().last_status() == EXIT_SUCCESS;
                    if take_branch {
                        return self.push_if_clause_body(ctx, frame);
                    }
                    return self.advance_if_clause(ctx, frame);
                }
                IfStage::Body | IfStage::Else => {
                    frame.result = reason;
                    if let Some(block) = frame.body_block.take() {
                        ctx.parser().pop_block(block);
                    }
                    if let Some(reason) = self.check_end_execution(ctx) {
                        frame.result = reason;
                    }
                    return self.finish_if(ctx, frame);
                }
            }
        }

        if frame.clause_index == 0 {
            trace_if_enabled(ctx.parser(), L!("if"));
        }
        if let Some(reason) = self.check_end_execution(ctx) {
            frame.result = reason;
            return self.advance_if_clause(ctx, frame);
        }
        let Some(clause) = if_clause_of(&frame.statement, frame.clause_index) else {
            frame.result = EndExecutionReason::Ok;
            return self.finish_if(ctx, frame);
        };
        let condition = node_ref_of(&frame.statement, &clause.condition);
        frame.stage = IfStage::Condition;
        frame.awaiting_child = true;
        push_frame(Frame::Conjunction(ConjunctionFrame {
            conjunction: condition,
            associated_block: frame.associated_block,
            next_job: 0,
            tested_decorator: false,
            awaiting_child: false,
            result: EndExecutionReason::Ok,
        }))
    }

    /// Move an if statement frame to its next clause, else clause, or completion.
    fn advance_if_clause(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut IfFrame,
    ) -> FrameAction {
        frame.clause_index += 1;
        if frame.clause_index < 1 + frame.statement.elseif_clauses.len() {
            trace_if_enabled(ctx.parser(), L!("else if"));
            let Some(clause) = if_clause_of(&frame.statement, frame.clause_index) else {
                return self.finish_if(ctx, frame);
            };
            let condition = node_ref_of(&frame.statement, &clause.condition);
            frame.stage = IfStage::Condition;
            frame.awaiting_child = true;
            return push_frame(Frame::Conjunction(ConjunctionFrame {
                conjunction: condition,
                associated_block: frame.associated_block,
                next_job: 0,
                tested_decorator: false,
                awaiting_child: false,
                result: EndExecutionReason::Ok,
            }));
        }
        let Some(else_clause) = frame.statement.else_clause.as_ref() else {
            ctx.parser()
                .set_last_statuses(Statuses::just(STATUS_CMD_OK));
            return self.finish_if(ctx, frame);
        };
        trace_if_enabled(ctx.parser(), L!("else"));
        let body = node_ref_of(&frame.statement, &else_clause.body);
        self.push_if_body(ctx, frame, body, IfStage::Else)
    }

    /// Push the body of the current if clause.
    fn push_if_clause_body(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut IfFrame,
    ) -> FrameAction {
        let Some(clause) = if_clause_of(&frame.statement, frame.clause_index) else {
            frame.result = EndExecutionReason::Ok;
            return self.finish_if(ctx, frame);
        };
        let body = node_ref_of(&frame.statement, &clause.body);
        self.push_if_body(ctx, frame, body, IfStage::Body)
    }

    /// Finish an if statement frame.
    fn finish_if(&mut self, ctx: &mut OperationContext<'_>, frame: &mut IfFrame) -> FrameAction {
        trace_if_enabled(ctx.parser(), L!("end if"));
        FrameAction::Done(frame.result)
    }

    /// Push an if body with its block.
    fn push_if_body(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut IfFrame,
        body: NodeRef<ast::JobList>,
        stage: IfStage,
    ) -> FrameAction {
        let block_id = ctx.parser().push_block(Block::if_block());
        frame.body_block = Some(block_id);
        frame.stage = stage;
        frame.awaiting_child = true;
        push_frame(Frame::JobList(JobListFrame {
            jobs: body,
            next_conjunction: 0,
            associated_block: Some(block_id),
            checked: false,
            result: EndExecutionReason::Ok,
        }))
    }

    /// Advance a while statement frame.
    fn step_while(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut WhileFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        if let Some(reason) = child_result {
            match frame.stage {
                WhileStage::Condition => {
                    frame.condition_result = reason;
                    if reason != EndExecutionReason::Ok {
                        return self.finish_while(ctx, frame);
                    }
                    let tail = node_ref_of(&frame.header, &frame.header.andor_tail);
                    frame.stage = WhileStage::Andor;
                    frame.awaiting_child = true;
                    return push_frame(Frame::AndorJobList(AndorJobListFrame {
                        jobs: tail,
                        next_job: 0,
                        associated_block: frame.associated_block,
                        result: EndExecutionReason::Ok,
                    }));
                }
                WhileStage::Andor => {
                    frame.condition_result = reason;
                    if frame.condition_result != EndExecutionReason::Ok {
                        return self.finish_while(ctx, frame);
                    }
                    if ctx.parser().last_status() != EXIT_SUCCESS {
                        ctx.parser().set_last_statuses(frame.saved_status.clone());
                        return self.finish_while(ctx, frame);
                    }
                    if let Some(reason) = self.check_end_execution(ctx) {
                        frame.result = reason;
                        return self.finish_while(ctx, frame);
                    }
                    ctx.parser().libdata_mut().loop_status = LoopStatus::Normals;
                    let block_id = ctx.parser().push_block(Block::while_block());
                    frame.body_block = Some(block_id);
                    frame.stage = WhileStage::Body;
                    return push_frame(Frame::JobList(JobListFrame {
                        jobs: frame.contents.clone(),
                        next_conjunction: 0,
                        associated_block: Some(block_id),
                        checked: false,
                        result: EndExecutionReason::Ok,
                    }));
                }
                WhileStage::Body => {
                    let cancel_reason = self.check_end_execution(ctx);
                    if let Some(block) = frame.body_block.take() {
                        ctx.parser().pop_block(block);
                    }
                    if cancel_reason == Some(EndExecutionReason::ControlFlow) {
                        let do_break = ctx.parser().libdata().loop_status == LoopStatus::Breaks;
                        ctx.parser().libdata_mut().loop_status = LoopStatus::Normals;
                        if do_break {
                            return self.finish_while(ctx, frame);
                        }
                    } else if no_exec() {
                        return self.finish_while(ctx, frame);
                    }
                    return self.start_while_condition(ctx, frame);
                }
            }
        }
        if !frame.started {
            frame.started = true;
            trace_if_enabled(ctx.parser(), L!("while"));
        }
        self.start_while_condition(ctx, frame)
    }

    /// Push the next while condition.
    fn start_while_condition(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut WhileFrame,
    ) -> FrameAction {
        frame.saved_status = if frame.first_condition {
            Statuses::just(EXIT_SUCCESS)
        } else {
            ctx.parser().last_statuses()
        };
        frame.first_condition = false;
        let condition = node_ref_of(&frame.header, &frame.header.condition);
        frame.stage = WhileStage::Condition;
        frame.awaiting_child = true;
        push_frame(Frame::Conjunction(ConjunctionFrame {
            conjunction: condition,
            associated_block: frame.associated_block,
            next_job: 0,
            tested_decorator: false,
            awaiting_child: false,
            result: EndExecutionReason::Ok,
        }))
    }

    /// Finish a while statement frame.
    fn finish_while(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut WhileFrame,
    ) -> FrameAction {
        trace_if_enabled(ctx.parser(), L!("end while"));
        FrameAction::Done(frame.result)
    }

    /// Advance a for statement frame.
    fn step_for(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut ForFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        if frame.header_expansion.is_some() {
            return self.step_for_header(ctx, frame, child_result);
        }
        if let Some(_reason) = child_result {
            if let Some(block) = frame.body_block.take() {
                ctx.parser().pop_block(block);
            }
            if self.check_end_execution(ctx) == Some(EndExecutionReason::ControlFlow) {
                let do_break = ctx.parser().libdata().loop_status == LoopStatus::Breaks;
                ctx.parser().libdata_mut().loop_status = LoopStatus::Normals;
                if do_break {
                    trace_if_enabled(ctx.parser(), L!("end for"));
                    return FrameAction::Done(frame.result);
                }
            }
            frame.next_value += 1;
            return self.start_for_iteration(ctx, frame);
        }
        if !frame.started {
            frame.started = true;
            frame.header_expansion = Some(ForHeaderExpansion {
                phase: ForHeaderPhase::VariableName,
                variable_name: None,
                arguments: None,
            });
            return self.step_for_header(ctx, frame, None);
        }
        self.start_for_iteration(ctx, frame)
    }

    /// Advance a for statement's header expansion.
    fn step_for_header(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut ForFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        let mut child_result = child_result;
        let variable_name_phase = frame
            .header_expansion
            .as_ref()
            .is_some_and(|state| state.phase == ForHeaderPhase::VariableName);
        if variable_name_phase {
            if frame
                .header_expansion
                .as_ref()
                .is_some_and(|state| state.variable_name.is_none())
            {
                let source = self.node_source_owned(&frame.header.var_name);
                let state = frame
                    .header_expansion
                    .as_mut()
                    .expect("the header expansion is recorded");
                state.variable_name = Some(Expansion::new(
                    source,
                    ExpandFlags::default(),
                    CompletionReceiver::new(ctx.expansion_limit),
                ));
            }
            let step = {
                let state = frame
                    .header_expansion
                    .as_mut()
                    .expect("the header expansion is recorded");
                let expansion = state
                    .variable_name
                    .as_mut()
                    .expect("the variable-name expansion is recorded");
                self.step_string_expansion(ctx, expansion, child_result.take())
            };
            if let StringExpansionStep::Await(child) = step {
                return FrameAction::Push(child);
            }
            let mut expansion = frame
                .header_expansion
                .as_mut()
                .expect("the header expansion is recorded")
                .variable_name
                .take()
                .expect("the variable-name expansion is recorded");
            let result = expansion.result();
            let mut completions = expansion.take_output();
            if result.result == ExpandResultCode::Ok && completions.len() == 1 {
                frame.var_name = Some(completions.remove(0).completion);
            } else {
                frame.header_expansion = None;
                return FrameAction::Done(report_error!(
                    self,
                    ctx,
                    STATUS_EXPAND_ERROR,
                    &frame.header.var_name,
                    FAILED_EXPANSION_VARIABLE_NAME_ERR_MSG,
                    // `expand_one` takes the source it expands, so the failed expansion reports
                    // an empty name.
                    WString::new()
                ));
            }
            frame
                .header_expansion
                .as_mut()
                .expect("the header expansion is recorded")
                .phase = ForHeaderPhase::Arguments;
        }
        if frame
            .header_expansion
            .as_ref()
            .is_some_and(|state| state.arguments.is_none())
        {
            let argument_nodes =
                self.owned_argument_nodes(&Self::get_argument_nodes(&frame.header.args));
            let state = frame
                .header_expansion
                .as_mut()
                .expect("the header expansion is recorded");
            state.arguments = Some(ArgumentExpansion::new(
                argument_nodes,
                WildcardNoMatchBehavior::Allow,
                ctx.expansion_limit,
            ));
        }
        let step = {
            let state = frame
                .header_expansion
                .as_mut()
                .expect("the header expansion is recorded");
            let expansion = state
                .arguments
                .as_mut()
                .expect("the argument expansion is recorded");
            self.step_argument_expansion(ctx, expansion, child_result)
        };
        match step {
            ArgumentExpansionStep::Await(child) => FrameAction::Push(child),
            ArgumentExpansionStep::Completed(reason) => {
                let state = frame
                    .header_expansion
                    .take()
                    .expect("the header expansion is recorded");
                let mut expansion = state.arguments.expect("the argument expansion is recorded");
                if reason != EndExecutionReason::Ok {
                    return FrameAction::Done(reason);
                }
                frame.arguments = expansion.take_words();
                self.finish_for_header(ctx, frame)
            }
        }
    }

    /// Validate a for statement's expanded header and start its first iteration.
    fn finish_for_header(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut ForFrame,
    ) -> FrameAction {
        let var_name = frame
            .var_name
            .as_ref()
            .expect("the header expands the loop variable");
        if !valid_var_name(var_name) {
            return FrameAction::Done(report_error!(
                self,
                ctx,
                STATUS_INVALID_ARGS,
                frame.header.var_name,
                "%s",
                &varname_error(L!("for"), var_name).to_string()
            ));
        }
        if EnvVar::flags_for(var_name).read_only {
            return FrameAction::Done(report_error!(
                self,
                ctx,
                STATUS_INVALID_ARGS,
                frame.header.var_name,
                "%s: %s: cannot overwrite read-only variable",
                "for",
                var_name
            ));
        }
        let existing = ctx.parser().vars().get(var_name);
        let set_result = ctx.parser().set_var(
            var_name,
            ParserEnvSetMode::user(EnvMode::LOCAL),
            existing.map_or(vec![], |var| var.as_list().to_owned()),
        );
        assert_eq!(set_result, EnvStackSetResult::Ok);
        trace_if_enabled_with_args(ctx.parser(), L!("for"), &frame.arguments);
        frame.event = Some(Event::variable_set(var_name.clone()));
        self.start_for_iteration(ctx, frame)
    }

    /// Start one for loop iteration.
    fn start_for_iteration(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut ForFrame,
    ) -> FrameAction {
        let Some(var_name) = frame.var_name.clone() else {
            return FrameAction::Done(EndExecutionReason::Ok);
        };
        if frame.next_value >= frame.arguments.len() {
            trace_if_enabled(ctx.parser(), L!("end for"));
            return FrameAction::Done(frame.result);
        }
        if let Some(reason) = self.check_end_execution(ctx) {
            return FrameAction::Done(reason);
        }
        let value = frame.arguments[frame.next_value].clone();
        let set_result = ctx.parser().set_var(
            &var_name,
            ParserEnvSetMode::user(EnvMode::default()),
            vec![value],
        );
        assert_eq!(set_result, EnvStackSetResult::Ok);
        if let Some(event) = frame.event.as_ref() {
            event::fire(ctx.parser(), event.clone());
        }
        ctx.parser().libdata_mut().loop_status = LoopStatus::Normals;
        let block_id = ctx.parser().push_block(Block::for_block());
        frame.body_block = Some(block_id);
        push_frame(Frame::JobList(JobListFrame {
            jobs: frame.contents.clone(),
            next_conjunction: 0,
            associated_block: Some(block_id),
            checked: false,
            result: EndExecutionReason::Ok,
        }))
    }

    /// Advance a switch statement frame.
    fn step_switch(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut SwitchFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        let mut child_result = child_result;
        if frame.awaiting_child {
            let Some(reason) = child_result else {
                return FrameAction::Done(frame.result);
            };
            if let Some(block) = frame.block_id.take() {
                ctx.parser().pop_block(block);
            }
            trace_if_enabled(ctx.parser(), L!("end switch"));
            return FrameAction::Done(reason);
        }
        if frame.value.is_none() {
            if frame.value_expansion.is_none() {
                let source = self.node_source_owned(&frame.statement.argument);
                frame.value_expansion = Some(Expansion::new(
                    source,
                    ExpandFlags::default(),
                    CompletionReceiver::new(ctx.expansion_limit),
                ));
            }
            let step = {
                let expansion = frame
                    .value_expansion
                    .as_mut()
                    .expect("the switch value expansion is recorded");
                self.step_string_expansion(ctx, expansion, child_result.take())
            };
            if let StringExpansionStep::Await(child) = step {
                return FrameAction::Push(child);
            }
            let mut expansion = frame
                .value_expansion
                .take()
                .expect("the switch value expansion is recorded");
            let result = expansion.result();
            let mut errors = expansion.take_errors();
            parse_error_offset_source_start(
                &mut errors,
                frame.statement.argument.range().unwrap().start(),
            );
            match result.result {
                ExpandResultCode::Error | ExpandResultCode::Overflow => {
                    return FrameAction::Done(self.report_errors(ctx, result.status, &errors));
                }
                ExpandResultCode::Cancel => {
                    return FrameAction::Done(EndExecutionReason::Cancelled);
                }
                ExpandResultCode::WildcardNoMatch => {
                    return FrameAction::Done(
                        self.report_wildcard_error(ctx, &frame.statement.argument),
                    );
                }
                ExpandResultCode::Ok => {
                    let mut values = expansion.take_output();
                    if values.len() > 1 {
                        let mut error = wgettext_fmt!(
                            "switch: Expected at most one argument, got %u",
                            values.len()
                        );
                        error.push('\n');
                        return FrameAction::Done(report_error_formatted!(
                            self,
                            ctx,
                            STATUS_INVALID_ARGS,
                            &frame.statement.argument,
                            error
                        ));
                    }
                    let value = if values.is_empty() {
                        WString::new()
                    } else {
                        values.remove(0).completion
                    };
                    frame.value = Some(value);
                }
            }
            let value = frame.value.as_ref().expect("the switch value is expanded");
            trace_if_enabled_with_args(ctx.parser(), L!("switch"), &[value]);
            frame.block_id = Some(ctx.parser().push_block(Block::switch_block()));
        }
        let value = frame
            .value
            .as_ref()
            .expect("the switch value is expanded")
            .clone();
        loop {
            if frame.case_index >= frame.statement.cases.len() {
                if let Some(block) = frame.block_id.take() {
                    ctx.parser().pop_block(block);
                }
                trace_if_enabled(ctx.parser(), L!("end switch"));
                return FrameAction::Done(EndExecutionReason::Ok);
            }
            if frame.case_expansion.is_none() {
                if let Some(reason) = self.check_end_execution(ctx) {
                    if let Some(block) = frame.block_id.take() {
                        ctx.parser().pop_block(block);
                    }
                    trace_if_enabled(ctx.parser(), L!("end switch"));
                    return FrameAction::Done(reason);
                }
                let case_item = &frame.statement.cases[frame.case_index];
                let argument_nodes =
                    self.owned_argument_nodes(&Self::get_argument_nodes(&case_item.arguments));
                frame.case_expansion = Some(ArgumentExpansion::new(
                    argument_nodes,
                    WildcardNoMatchBehavior::Fail,
                    ctx.expansion_limit,
                ));
            }
            let step = {
                let expansion = frame
                    .case_expansion
                    .as_mut()
                    .expect("the case expansion is recorded");
                self.step_argument_expansion(ctx, expansion, child_result.take())
            };
            match step {
                ArgumentExpansionStep::Await(child) => return FrameAction::Push(child),
                ArgumentExpansionStep::Completed(reason) => {
                    let mut expansion = frame
                        .case_expansion
                        .take()
                        .expect("the case expansion is recorded");
                    let matched = reason == EndExecutionReason::Ok && {
                        let case_args = expansion.take_words();
                        case_args.iter().any(|arg| {
                            let unescaped_arg = unescape_wildcards(arg);
                            wildcard_match(&value, &unescaped_arg, false)
                        })
                    };
                    if matched {
                        let case_item = &frame.statement.cases[frame.case_index];
                        let body = node_ref_of(&frame.statement, &case_item.body);
                        let block_id = frame.block_id.expect("the switch block is pushed");
                        frame.result = EndExecutionReason::Ok;
                        frame.awaiting_child = true;
                        return push_frame(Frame::JobList(JobListFrame {
                            jobs: body,
                            next_conjunction: 0,
                            associated_block: Some(block_id),
                            checked: false,
                            result: EndExecutionReason::Ok,
                        }));
                    }
                    frame.case_index += 1;
                }
            }
        }
    }

    // Check to see if we should end execution.
    // Return the eval result to end with, or none() to continue on.
    // This will never return end_execution_reason_t::ok.
    fn check_end_execution(&self, ctx: &mut OperationContext<'_>) -> Option<EndExecutionReason> {
        // If one of our jobs ended with SIGINT, we stop execution.
        // Likewise if fish itself got a SIGINT, or if something ran exit, etc.
        if self.cancel_signal.is_some() || ctx.check_cancel() || fish_is_unwinding_for_exit() {
            return Some(EndExecutionReason::Cancelled);
        }
        let parser = ctx.parser();
        if parser.current_task_lifecycle() == TaskLifecycle::Finished {
            return Some(EndExecutionReason::Cancelled);
        }
        let ld = &parser.libdata();
        if ld.exit_current_script {
            return Some(EndExecutionReason::Cancelled);
        }
        if ld.returning {
            return Some(EndExecutionReason::ControlFlow);
        }
        if ld.loop_status != LoopStatus::Normals {
            return Some(EndExecutionReason::ControlFlow);
        }
        None
    }

    fn report_errors(
        &self,
        ctx: &mut OperationContext<'_>,
        status: c_int,
        error_list: &ParseErrorList,
    ) -> EndExecutionReason {
        if !ctx.check_cancel() {
            if error_list.is_empty() {
                flog!(error, "Error reported but no error text found.");
            }

            // Get a backtrace.
            let backtrace_and_desc = ctx.parser().get_backtrace(&self.pstree().src, error_list);

            // Print it.
            if !ctx.parser().test_only_suppress_stderr() {
                eprintf!("%s", backtrace_and_desc);
            }

            // Mark status.
            ctx.parser().set_last_statuses(Statuses::just(status));
        }
        EndExecutionReason::Error
    }

    /// Command not found support.
    // Utilities.
    // Return the source for a node.
    fn node_source<'b>(&'b self, node: &dyn ast::Node) -> &'b wstr {
        node.source(&self.pstree().src)
    }

    // Return the source for a node as an owning WString.
    fn node_source_owned(&self, node: &dyn ast::Node) -> WString {
        self.node_source(node).to_owned()
    }

    fn infinite_recursive_statement_in_job_list<'a>(
        &self,
        ctx: &mut OperationContext<'_>,
        jobs: &'a ast::JobList,
        out_func_name: &mut WString,
    ) -> Option<&'a ast::DecoratedStatement> {
        // This is a bit fragile. It is a test to see if we are inside of function call, but
        // not inside a block in that function call. If, in the future, the rules for what
        // block scopes are pushed on function invocation changes, then this check will break.
        fn parent_fn_name<'a, 'ctx>(ctx: &'ctx mut OperationContext<'a>) -> Option<&'ctx wstr> {
            let parser = ctx.parser();
            match (parser.block_at_index(0), parser.block_at_index(1)) {
                (Some(current), Some(p)) if current.typ() == BlockType::Top => match p.data() {
                    Some(BlockData::Function { name, .. }) => Some(name),
                    _ => None,
                },
                _ => None, // Not within function call.
            }
        }

        // Get the function name of the immediate block.
        let forbidden_function_name = parent_fn_name;

        // Get the first job in the job list.
        let jc = &jobs.first()?;
        let job = &jc.job;

        // Helper to return if a statement is infinitely recursive in this function.
        let statement_recurses = |ctx: &mut OperationContext<'_>,
                                  stat: &'a ast::Statement|
         -> Option<Option<&'a ast::DecoratedStatement>> {
            // Ignore non-decorated statements like `if`, etc.
            let Statement::Decorated(dc) = &stat else {
                return Some(None);
            };

            // Ignore statements with decorations like 'builtin' or 'command', since those
            // are not infinite recursion. In particular that is what enables 'wrapper functions'.
            if dc.decoration() != StatementDecoration::None {
                return Some(None);
            }

            // Check the command.
            let mut cmd = self.node_source_owned(&dc.command);
            let forbidden = !cmd.is_empty()
                && expand_one(
                    &mut cmd,
                    ExpandFlags {
                        cmdsubst: expand::CmdsubstMode::Fail,
                        skip_variables: true,
                        ..Default::default()
                    },
                    ctx,
                    None,
                )
                && cmd == forbidden_function_name(ctx)?;
            if forbidden {
                Some(Some(dc))
            } else {
                Some(None)
            }
        };

        // Check main statement.
        let infinite_recursive_statement = statement_recurses(ctx, &jc.job.statement)?
            // Check piped remainder.
            .or_else(|| {
                for c in &job.continuation {
                    let s = statement_recurses(ctx, &c.statement)?;
                    if s.is_some() {
                        return s;
                    }
                }
                None
            });

        if infinite_recursive_statement.is_some() {
            forbidden_function_name(ctx)?.clone_into(out_func_name);
        }

        // may be none
        infinite_recursive_statement
    }

    fn report_wildcard_error(
        &self,
        ctx: &mut OperationContext<'_>,
        node: &dyn ast::Node,
    ) -> EndExecutionReason {
        report_error!(
            self,
            ctx,
            STATUS_UNMATCHED_WILDCARD,
            node,
            crate::parse_constants::WILDCARD_ERR_MSG,
            self.node_source(node),
            help_section!("language#wildcards-globbing")
        )
    }

    /// Indicates whether a job is a simple block (one block, no redirections).
    fn job_is_simple_block(&self, job: &ast::JobPipeline) -> bool {
        // Must be no pipes.
        if !job.continuation.is_empty() {
            return false;
        }

        // Helper to check if an argument_or_redirection_list_t has no redirections.
        let no_redirs =
            |list: &ast::ArgumentOrRedirectionList| !list.iter().any(|val| val.is_redirection());

        // Check if we're a block statement with redirections.
        match &job.statement {
            Statement::Block(stmt) => no_redirs(&stmt.args_or_redirs),
            Statement::Brace(stmt) => no_redirs(&stmt.args_or_redirs),
            Statement::Switch(stmt) => no_redirs(&stmt.args_or_redirs),
            Statement::If(stmt) => no_redirs(&stmt.args_or_redirs),
            Statement::Not(_) | Statement::Decorated(_) => {
                // not block statements
                false
            }
        }
    }

    fn process_type_for_command(
        &self,
        ctx: &mut OperationContext<'_>,
        statement: &ast::DecoratedStatement,
        cmd: &wstr,
    ) -> ProcessType {
        // Determine the process type, which depends on the statement decoration (command, builtin,
        // etc).
        match statement.decoration() {
            StatementDecoration::Exec => ProcessType::Exec,
            StatementDecoration::Command => ProcessType::External,
            StatementDecoration::Builtin => ProcessType::Builtin,
            StatementDecoration::None => {
                if ctx.parser().functions().get_props(cmd).is_some() {
                    ProcessType::Function { props: None }
                } else if builtin_exists(cmd) {
                    ProcessType::Builtin
                } else {
                    ProcessType::External
                }
            }
        }
    }

    /// Return owned references to the assignments of `variable_assignment_list`.
    fn owned_variable_assignments(
        &self,
        variable_assignment_list: &ast::VariableAssignmentList,
    ) -> Vec<NodeRef<ast::VariableAssignment>> {
        variable_assignment_list
            .iter()
            .map(|assignment| self.owned_node(assignment))
            .collect()
    }

    /// Return the assignments of a level as an expansion.
    fn level_assignments(
        &self,
        variable_assignment_list: &ast::VariableAssignmentList,
        limit: usize,
    ) -> AssignmentExpansion {
        AssignmentExpansion::new(
            self.owned_variable_assignments(variable_assignment_list),
            limit,
        )
    }

    // Define a function.
    fn define_function(
        &mut self,
        ctx: &mut OperationContext<'_>,
        statement: &NodeRef<ast::BlockStatement>,
        header: &NodeRef<ast::FunctionHeader>,
        arguments: Vec<WString>,
    ) -> EndExecutionReason {
        trace_if_enabled_with_args(ctx.parser(), L!("function"), &arguments);
        let mut outs = OutputStream::Null;
        let mut errs = OutputStream::String(StringOutputStream::new());
        let io_chain = IoChain::new();
        let mut streams = IoStreams::new(&mut outs, &mut errs, &io_chain);
        let mut shim_arguments: Vec<&wstr> = arguments
            .iter()
            .map(|s| truncate_at_nul(s.as_ref()))
            .collect();
        let err_code = builtins::function::function(
            ctx.parser(),
            &mut streams,
            &mut shim_arguments,
            statement.clone(),
        )
        .err()
        .unwrap_or(STATUS_CMD_OK);

        ctx.parser().libdata_mut().status_count += 1;
        ctx.parser().set_last_statuses(Statuses::just(err_code));

        let errtext = errs.contents();
        if !errtext.is_empty() {
            report_error!(self, ctx, err_code, header, "%s", errtext);
        }
        EndExecutionReason::Ok
    }

    fn get_argument_nodes(args: &ast::ArgumentList) -> AstArgsList<'_> {
        let mut result = AstArgsList::new();
        for arg in args {
            result.push(arg);
        }
        result
    }

    fn get_argument_nodes_no_redirs(args: &ast::ArgumentOrRedirectionList) -> AstArgsList<'_> {
        let mut result = AstArgsList::new();
        for arg in args {
            if arg.is_argument() {
                result.push(arg.argument());
            }
        }
        result
    }

    fn run_job_leaf(
        &mut self,
        ctx: &mut OperationContext<'_>,
        job_node: &ast::JobPipeline,
        _associated_block: Option<BlockId>,
    ) -> JobStep {
        if let Some(ret) = self.check_end_execution(ctx) {
            return JobStep::Completed(ret);
        }

        // We definitely do not want to execute anything if we're told we're --no-execute!
        if no_exec() {
            return JobStep::Completed(EndExecutionReason::Ok);
        }

        let job_is_background = job_node.bg.is_some();
        let wants_timing = job_node_wants_timing(job_node);
        // It's an error to have 'time' in a background job.
        if wants_timing && job_is_background {
            return JobStep::Completed(report_error!(
                self,
                ctx,
                STATUS_INVALID_ARGS,
                job_node,
                ERROR_TIME_BACKGROUND
            ));
        }

        let mut props = JobProperties {
            initial_background: job_is_background,
            ..Default::default()
        };
        {
            let parser = ctx.parser();
            let sc = parser.scope();
            props.skip_notification =
                sc.is_subshell || parser.is_block() || sc.is_event || !parser.is_interactive();
            props.from_event_handler = sc.is_event;
        }

        let mut job = Job::new(props, self.node_source_owned(job_node));
        job.set_parsed_source(self.pstree().clone());

        // Increment the eval_level for the duration of this command.
        let scope_before = ctx.parser().scope();
        let mut scope = scope_before;
        scope.eval_level += 1;
        ctx.parser().set_scope(scope);
        // Save the executing node.
        // SAFETY: `job_node` must be a descendant of the `eval_node()`'s node, which is owned by our parsed source.
        let executing_node = unsafe { NodeRef::new(Arc::clone(self.pstree()), job_node) };
        let node_before = ctx.parser().current_node().replace(Some(executing_node));

        // Profiling support.
        let profile_item = ctx
            .parser()
            .create_profile_item()
            .map(|item_id| ProfileItemFinish {
                item_id,
                start_time: ProfileItem::now(),
                level: ctx.parser().scope().eval_level,
                skipped: false,
                command: WString::new(),
            });
        let timer = wants_timing.then(push_timer);

        // We are about to populate a job. One possible argument to the job is a command substitution
        // which may be interested in the job that's populating it, via '--on-job-exit caller'. Record
        // the job ID here.
        let mut scope = ctx.parser().scope();
        scope.caller_id = job.internal_job_id;
        ctx.parser().set_scope(scope);

        // We are going to construct Process structures for every statement in the job.
        // Create processes. Each one may fail.
        if std::env::var_os("FISH_TASK_DEBUG").is_some() {
            eprintln!(
                "DBG populate '{}' block_io={:?}",
                self.node_source(job_node),
                self.block_io
            );
        }
        let mut frame = PopulateFrame {
            job,
            node: unsafe { NodeRef::new(Arc::clone(self.pstree()), job_node) },
            parsed_source: self.pstree().clone(),
            processes: vec![Process::new()],
            stage_index: 0,
            levels: Vec::new(),
            phase: PopulatePhase::Assignments,
            cmd: WString::new(),
            args_from_cmd_expansion: Vec::new(),
            cmd_args: Vec::new(),
            redirections: RedirectionSpecList::new(),
            process_type: ProcessType::External,
            actual_cmd: WString::new(),
            use_implicit_cd: false,
            command_expansion: None,
            argument_expansion: None,
            redirection_index: 0,
            redirection_expansion: None,
            redirection_node: None,
            not_found: None,
            function: None,
            function_probed: false,
            awaiting_job: false,
            profile_item,
            timer,
            scope_before,
            node_before,
            background: job_is_background,
            block_io: self.block_io.clone(),
        };
        let assignments = self.level_assignments(&job_node.variables, ctx.expansion_limit);
        frame.levels.push(PopulateLevel {
            statement: self.owned_node(&job_node.statement),
            assignments,
            block: None,
        });
        // Populate the job. This may fail for reasons like command_not_found. If this fails, an error
        // will have been printed.
        JobStep::Frame(Box::new(Frame::Populate(Box::new(frame))))
    }

    /// Advance a population frame by one step.
    fn step_populate_frame(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut PopulateFrame,
        child_result: Option<EndExecutionReason>,
    ) -> FrameAction {
        if frame.awaiting_job {
            // Return what happened.
            return FrameAction::Done(child_result.unwrap_or(EndExecutionReason::Ok));
        }
        let mut child_result = child_result;
        loop {
            match frame.phase {
                PopulatePhase::Assignments => {
                    let step = {
                        let PopulateFrame {
                            levels,
                            processes,
                            stage_index,
                            ..
                        } = &mut *frame;
                        let level = levels.last_mut().expect("a population level");
                        self.step_assignment_expansion(
                            ctx,
                            &mut level.assignments,
                            Some(&mut processes[*stage_index]),
                            child_result.take(),
                        )
                    };
                    match step {
                        AssignmentExpansionStep::Await(child) => return FrameAction::Push(child),
                        AssignmentExpansionStep::Completed(reason) => {
                            let level = frame.levels.last_mut().expect("a population level");
                            level.block = level.assignments.block;
                            if reason != EndExecutionReason::Ok {
                                return self.finish_populate_frame(ctx, frame, reason);
                            }
                            let statement = level.statement.clone();
                            if let Statement::Not(not_statement) = &*statement {
                                {
                                    let mut flags = frame.job.flags_mut();
                                    flags.negate = !flags.negate;
                                }
                                let assignments = self.level_assignments(
                                    &not_statement.variables,
                                    ctx.expansion_limit,
                                );
                                frame.levels.push(PopulateLevel {
                                    statement: self.owned_node(&not_statement.contents),
                                    assignments,
                                    block: None,
                                });
                                frame.phase = PopulatePhase::Assignments;
                                continue;
                            }
                            frame.phase = if Self::statement_is_block(&statement) {
                                PopulatePhase::Redirections
                            } else {
                                PopulatePhase::Command
                            };
                            continue;
                        }
                    }
                }
                PopulatePhase::Command => {
                    let statement = frame
                        .levels
                        .last()
                        .expect("a population level")
                        .statement
                        .clone();
                    let Statement::Decorated(decorated) = &*statement else {
                        unreachable!("a command-word expansion belongs to a decorated statement")
                    };
                    // Get the command and any arguments due to expanding the command.
                    // Here we're expanding a command, for example $HOME/bin/stuff or $randomthing. The first
                    // completion becomes the command itself, everything after becomes arguments. Command
                    // substitutions with the `$()` form can produce the command and its arguments.
                    if frame.command_expansion.is_none() {
                        // Get the unexpanded command string. We expect to always get it here.
                        let source = self.node_source_owned(&decorated.command);
                        // Expand the string to produce completions, and report errors.
                        frame.command_expansion = Some(Expansion::new(
                            source,
                            ExpandFlags {
                                cmdsubst: expand::CmdsubstMode::DollarOnly {
                                    skip_expansion: false,
                                },
                                ..Default::default()
                            },
                            CompletionReceiver::new(ctx.expansion_limit),
                        ));
                    }
                    let step = {
                        let expansion = frame
                            .command_expansion
                            .as_mut()
                            .expect("the command-word expansion is recorded");
                        self.step_string_expansion(ctx, expansion, child_result.take())
                    };
                    if let StringExpansionStep::Await(child) = step {
                        return FrameAction::Push(child);
                    }
                    let mut expansion = frame
                        .command_expansion
                        .take()
                        .expect("the command-word expansion is recorded");
                    let result = expansion.result();
                    let mut errors = expansion.take_errors();
                    // Issue #5812 - the expansions were done on the command token,
                    // excluding prefixes such as " " or "if ".
                    // This means that the error positions are relative to the beginning
                    // of the token; we need to make them relative to the original source.
                    let pos_of_command_token = decorated.command.range().unwrap().start();
                    parse_error_offset_source_start(&mut errors, pos_of_command_token);
                    match result.result {
                        ExpandResultCode::Error | ExpandResultCode::Overflow => {
                            let reason = self.report_errors(ctx, STATUS_ILLEGAL_CMD, &errors);
                            return self.finish_populate_frame(ctx, frame, reason);
                        }
                        ExpandResultCode::WildcardNoMatch => {
                            let reason = self.report_wildcard_error(ctx, decorated);
                            return self.finish_populate_frame(ctx, frame, reason);
                        }
                        ExpandResultCode::Cancel => {
                            return self.finish_populate_frame(
                                ctx,
                                frame,
                                EndExecutionReason::Cancelled,
                            );
                        }
                        ExpandResultCode::Ok => {}
                    }
                    let (cmd, args) = expand::command_and_args(expansion.take_output());
                    frame.cmd = cmd;
                    frame.args_from_cmd_expansion = args;
                    // For no-exec, having an empty command is okay. We can't do anything more with it tho.
                    if no_exec() {
                        frame.phase = PopulatePhase::Populated;
                        continue;
                    }

                    // Complain if the resulting expansion was empty, or expanded to an empty string.
                    // For no-exec it's okay, as we can't really perform the expansion.
                    if frame.cmd.is_empty() && !no_exec() {
                        let reason = report_error!(
                            self,
                            ctx,
                            STATUS_ILLEGAL_CMD,
                            &decorated.command,
                            "The expanded command was empty."
                        );
                        return self.finish_populate_frame(ctx, frame, reason);
                    }
                    assert!(
                        !frame.cmd.is_empty(),
                        "expand_command should not produce an empty command",
                    );
                    // Complain if we've expanded to a subcommand keyword like "command" or "if",
                    // because these will call the corresponding *builtin*,
                    // which won't be doing what the user asks for
                    //
                    // (skipping in no-exec because we don't have the actual variable value)
                    if !no_exec()
                        && unescape_keyword(TokenType::String, self.node_source(&decorated.command))
                            != frame.cmd
                        && parser_keywords_is_subcommand(&frame.cmd)
                    {
                        let reason = report_error!(
                            self,
                            ctx,
                            STATUS_ILLEGAL_CMD,
                            &decorated.command,
                            "The expanded command is a keyword."
                        );
                        return self.finish_populate_frame(ctx, frame, reason);
                    }
                    frame.phase = PopulatePhase::Resolve;
                    continue;
                }
                PopulatePhase::Resolve => {
                    let statement = frame
                        .levels
                        .last()
                        .expect("a population level")
                        .statement
                        .clone();
                    let Statement::Decorated(decorated) = &*statement else {
                        unreachable!("a command resolution belongs to a decorated statement")
                    };
                    if !frame.function_probed {
                        frame.function_probed = true;
                        if decorated.decoration() == StatementDecoration::None
                            && ctx.parser().functions().get_props(&frame.cmd).is_none()
                            && let Some(autoload) =
                                function::prepare_autoload(&frame.cmd, ctx.parser())
                            && let Some(action) = self.push_autoload_eval(ctx, autoload)
                        {
                            return action;
                        }
                    }
                    let _ = child_result.take();
                    // Determine the process type.
                    let process_type = self.process_type_for_command(ctx, decorated, &frame.cmd);
                    frame.process_type = process_type;
                    // We may decide that a command should be an implicit cd.
                    if matches!(
                        frame.process_type,
                        ProcessType::External | ProcessType::Exec
                    ) {
                        match self.resolve_external_command(ctx, decorated, &frame.cmd) {
                            CommandResolution::Found {
                                actual_cmd,
                                use_implicit_cd,
                            } => {
                                frame.actual_cmd = actual_cmd;
                                frame.use_implicit_cd = use_implicit_cd;
                            }
                            CommandResolution::NotFound {
                                path,
                                kind,
                                not_a_directory,
                            } => {
                                // We couldn't find the specified command. This is a non-fatal error. We want to set the exit
                                // status to 127, which is the standard number used by other shells like bash and zsh.
                                if kind != ErrorKind::NotFound {
                                    // TODO: We currently handle all errors here the same,
                                    // but this mainly applies to EACCES. We could also feasibly get:
                                    // ELOOP
                                    // ENAMETOOLONG
                                    let reason = if not_a_directory {
                                        // If the original command did not include a "/", assume we found it via $PATH.
                                        let src = self.node_source(&decorated.command);
                                        if !src.contains('/') {
                                            report_error!(
                                                self,
                                                ctx,
                                                STATUS_NOT_EXECUTABLE,
                                                &decorated.command,
                                                "Unknown command. A component of '%s' is not a directory. Check your $PATH.",
                                                path
                                            )
                                        } else {
                                            report_error!(
                                                self,
                                                ctx,
                                                STATUS_NOT_EXECUTABLE,
                                                &decorated.command,
                                                "Unknown command. A component of '%s' is not a directory.",
                                                path
                                            )
                                        }
                                    } else {
                                        report_error!(
                                            self,
                                            ctx,
                                            STATUS_NOT_EXECUTABLE,
                                            &decorated.command,
                                            "Unknown command. '%s' exists but is not an executable file.",
                                            path
                                        )
                                    };
                                    return self.finish_populate_frame(ctx, frame, reason);
                                }
                                frame.not_found = Some(NotFoundState {
                                    command: path,
                                    event_args: Vec::new(),
                                    step: NotFoundStep::Arguments,
                                    autoloaded: false,
                                    handler_ran: false,
                                });
                                frame.argument_expansion = None;
                                frame.phase = PopulatePhase::NotFound;
                                continue;
                            }
                        }
                    }
                    // Produce the full argument list.
                    if frame.use_implicit_cd {
                        // Implicit cd is simple.
                        frame.cmd_args = vec![
                            L!("cd").to_owned(),
                            L!("--").to_owned(),
                            std::mem::take(&mut frame.cmd),
                        ];
                        frame.function = Some(FunctionResolution {
                            name: L!("cd").to_owned(),
                            implicit_cd: true,
                            autoloaded: false,
                        });
                        frame.phase = PopulatePhase::FunctionProps;
                        continue;
                    }
                    // Not implicit cd.
                    let glob_behavior =
                        if [L!("set"), L!("count"), L!("path")].contains(&&frame.cmd[..]) {
                            WildcardNoMatchBehavior::Allow
                        } else {
                            WildcardNoMatchBehavior::Fail
                        };
                    // Form the list of arguments. The command is the first argument, followed by any arguments
                    // from expanding the command, followed by the argument nodes themselves. E.g. if the
                    // command is '$gco foo' and $gco is git checkout.
                    frame.cmd_args = vec![std::mem::take(&mut frame.cmd)];
                    frame
                        .cmd_args
                        .append(&mut std::mem::take(&mut frame.args_from_cmd_expansion));
                    // Get all argument nodes underneath the statement; the words they produce may be
                    // more or fewer, if there are wildcards involved.
                    let argument_nodes = self.owned_argument_nodes(
                        &Self::get_argument_nodes_no_redirs(&decorated.args_or_redirs),
                    );
                    frame.argument_expansion = Some(ArgumentExpansion::new(
                        argument_nodes,
                        glob_behavior,
                        ctx.expansion_limit,
                    ));
                    frame.phase = PopulatePhase::Arguments;
                    continue;
                }
                PopulatePhase::NotFound => {
                    let step = frame
                        .not_found
                        .as_ref()
                        .expect("the not-found effect is recorded")
                        .step;
                    match step {
                        NotFoundStep::Arguments => {
                            if frame.argument_expansion.is_none() {
                                let statement = frame
                                    .levels
                                    .last()
                                    .expect("a population level")
                                    .statement
                                    .clone();
                                let Statement::Decorated(decorated) = &*statement else {
                                    unreachable!(
                                        "a command-not-found effect belongs to a decorated statement"
                                    )
                                };
                                // Get all argument nodes underneath the statement; the words they
                                // produce may be more or fewer, if there are wildcards involved.
                                let argument_nodes = self.owned_argument_nodes(
                                    &Self::get_argument_nodes_no_redirs(&decorated.args_or_redirs),
                                );
                                frame.argument_expansion = Some(ArgumentExpansion::new(
                                    argument_nodes,
                                    WildcardNoMatchBehavior::Fail,
                                    ctx.expansion_limit,
                                ));
                            }
                            let step = {
                                let expansion = frame
                                    .argument_expansion
                                    .as_mut()
                                    .expect("the handler argument expansion is recorded");
                                self.step_argument_expansion(ctx, expansion, child_result.take())
                            };
                            match step {
                                ArgumentExpansionStep::Await(child) => {
                                    return FrameAction::Push(child);
                                }
                                ArgumentExpansionStep::Completed(reason) => {
                                    let mut expansion = frame
                                        .argument_expansion
                                        .take()
                                        .expect("the handler argument expansion is recorded");
                                    if reason != EndExecutionReason::Ok {
                                        return self.finish_populate_frame(ctx, frame, reason);
                                    }
                                    let mut event_args = expansion.take_words();
                                    let state = frame
                                        .not_found
                                        .as_mut()
                                        .expect("the not-found effect is recorded");
                                    event_args.insert(0, state.command.clone());
                                    state.event_args = event_args;
                                    state.step = NotFoundStep::Autoload;
                                    continue;
                                }
                            }
                        }
                        NotFoundStep::Autoload => {
                            let _ = child_result.take();
                            // Handle unrecognized commands with standard command not found handler that can make better
                            // error messages.
                            let function_name = L!("fish_command_not_found");
                            let handler = ctx.parser().functions().get_props(function_name);
                            let found = if handler.is_some() {
                                true
                            } else {
                                let state = frame
                                    .not_found
                                    .as_mut()
                                    .expect("the not-found effect is recorded");
                                if !state.autoloaded {
                                    state.autoloaded = true;
                                    if let Some(autoload) =
                                        function::prepare_autoload(function_name, ctx.parser())
                                        && let Some(action) = self.push_autoload_eval(ctx, autoload)
                                    {
                                        return action;
                                    }
                                }
                                ctx.parser().functions().get_props(function_name).is_some()
                            };
                            let state = frame
                                .not_found
                                .as_mut()
                                .expect("the not-found effect is recorded");
                            state.step = NotFoundStep::Handler;
                            if !found {
                                state.handler_ran = false;
                                continue;
                            }
                            let mut buffer = function_name.to_owned();
                            for arg in &state.event_args {
                                buffer.push(' ');
                                buffer.push_utfstr(&escape(arg));
                            }
                            state.handler_ran = true;
                            match ctx.parser().parse_eval_source(&buffer) {
                                Some(parsed) => {
                                    let statuses = ctx.parser().last_statuses();
                                    return FrameAction::Push(Box::new(Frame::Eval(EvalFrame {
                                        jobs: parsed.top_job_list(),
                                        kind: EvalKind::NotFound {
                                            event: Event::generic(function_name.to_owned()),
                                            io_before: None,
                                            statuses,
                                        },
                                        block_id: None,
                                    })));
                                }
                                None => {
                                    state.handler_ran = false;
                                    continue;
                                }
                            }
                        }
                        NotFoundStep::Handler => {
                            let state = frame
                                .not_found
                                .take()
                                .expect("the not-found effect is recorded");
                            let statement = frame
                                .levels
                                .last()
                                .expect("a population level")
                                .statement
                                .clone();
                            let Statement::Decorated(decorated) = &*statement else {
                                unreachable!(
                                    "a command-not-found effect belongs to a decorated statement"
                                )
                            };
                            let error = if state.handler_ran {
                                WString::new()
                            } else {
                                // If we have no handler, just print it as a normal error.
                                let mut error = wgettext!("Unknown command:").to_owned();
                                if let Some(arg) = state.event_args.first() {
                                    error.push(' ');
                                    error.push_utfstr(&escape(arg));
                                }
                                error
                            };
                            // Here we want to report an error (so it shows a backtrace).
                            // If the handler printed text, that's already shown, so error will be empty.
                            let reason = report_error_formatted!(
                                self,
                                ctx,
                                STATUS_CMD_UNKNOWN,
                                &decorated.command,
                                error
                            );
                            return self.finish_populate_frame(ctx, frame, reason);
                        }
                    }
                }
                PopulatePhase::Arguments => {
                    let step = {
                        let expansion = frame
                            .argument_expansion
                            .as_mut()
                            .expect("the argument expansion is recorded");
                        self.step_argument_expansion(ctx, expansion, child_result.take())
                    };
                    match step {
                        ArgumentExpansionStep::Await(child) => return FrameAction::Push(child),
                        ArgumentExpansionStep::Completed(reason) => {
                            let mut expansion = frame
                                .argument_expansion
                                .take()
                                .expect("the argument expansion is recorded");
                            if reason != EndExecutionReason::Ok {
                                return self.finish_populate_frame(ctx, frame, reason);
                            }
                            let words = expansion.take_words();
                            frame.cmd_args.extend(words);
                            frame.phase = PopulatePhase::Redirections;
                            continue;
                        }
                    }
                }
                PopulatePhase::Redirections => {
                    // The set of IO redirections that we construct for the process.
                    if frame.redirection_expansion.is_none() {
                        let statement = frame
                            .levels
                            .last()
                            .expect("a population level")
                            .statement
                            .clone();
                        let Some(list) = Self::statement_args_or_redirs(&statement) else {
                            frame.phase = PopulatePhase::Populated;
                            continue;
                        };
                        // Get all redirection nodes underneath the statement.
                        let mut next = None;
                        while frame.redirection_index < list.len() {
                            let item = &list[frame.redirection_index];
                            frame.redirection_index += 1;
                            if item.is_redirection() {
                                next = Some(self.owned_node(item.redirection()));
                                break;
                            }
                        }
                        let Some(node) = next else {
                            frame.phase = if matches!(
                                &frame.process_type,
                                ProcessType::Function { props: None }
                            ) {
                                frame.function = Some(FunctionResolution {
                                    name: frame.cmd_args.first().cloned().unwrap_or_default(),
                                    implicit_cd: false,
                                    autoloaded: false,
                                });
                                PopulatePhase::FunctionProps
                            } else {
                                PopulatePhase::Populated
                            };
                            continue;
                        };
                        let redir_node: &ast::Redirection = &node;
                        let oper = match PipeOrRedir::try_from(self.node_source(&redir_node.oper)) {
                            Ok(oper) if oper.is_valid() => oper,
                            _ => {
                                // TODO: figure out if this can ever happen. If so, improve this error message.
                                let reason = report_error!(
                                    self,
                                    ctx,
                                    STATUS_INVALID_ARGS,
                                    redir_node,
                                    "Invalid redirection: %s",
                                    self.node_source(redir_node)
                                );
                                return self.finish_populate_frame(ctx, frame, reason);
                            }
                        };
                        let _ = oper;
                        // PCA: I can't justify this skip_variables flag. It was like this when I got here.
                        let source = self.node_source_owned(&redir_node.target);
                        let flags = if no_exec() {
                            ExpandFlags {
                                skip_variables: true,
                                ..Default::default()
                            }
                        } else {
                            ExpandFlags::default()
                        };
                        frame.redirection_node = Some(node);
                        frame.redirection_expansion = Some(Expansion::new(
                            source,
                            flags,
                            CompletionReceiver::new(ctx.expansion_limit),
                        ));
                    }
                    let step = {
                        let expansion = frame
                            .redirection_expansion
                            .as_mut()
                            .expect("the redirection target expansion is recorded");
                        self.step_string_expansion(ctx, expansion, child_result.take())
                    };
                    if let StringExpansionStep::Await(child) = step {
                        return FrameAction::Push(child);
                    }
                    let mut expansion = frame
                        .redirection_expansion
                        .take()
                        .expect("the redirection target expansion is recorded");
                    let node = frame
                        .redirection_node
                        .take()
                        .expect("the redirection item is recorded");
                    let target = if expansion.result() == ExpandResultCode::Ok {
                        let mut completions = expansion.take_output();
                        if completions.len() == 1 {
                            completions.remove(0).completion
                        } else {
                            WString::new()
                        }
                    } else {
                        WString::new()
                    };
                    let redir_node: &ast::Redirection = &node;
                    match self.redirection_specs(ctx, redir_node, target) {
                        Ok(specs) => frame.redirections.extend(specs),
                        Err(reason) => return self.finish_populate_frame(ctx, frame, reason),
                    }
                    continue;
                }
                PopulatePhase::FunctionProps => {
                    let _ = child_result.take();
                    let resolution = frame
                        .function
                        .as_ref()
                        .expect("the function resolution is recorded");
                    if let Some(props) = ctx.parser().functions().get_props(&resolution.name) {
                        frame.process_type = ProcessType::Function { props: Some(props) };
                        frame.function = None;
                        frame.phase = PopulatePhase::Populated;
                        continue;
                    }
                    if !resolution.autoloaded {
                        let name = resolution.name.clone();
                        frame
                            .function
                            .as_mut()
                            .expect("the function resolution is recorded")
                            .autoloaded = true;
                        if let Some(autoload) = function::prepare_autoload(&name, ctx.parser())
                            && let Some(action) = self.push_autoload_eval(ctx, autoload)
                        {
                            return action;
                        }
                    }
                    let resolution = frame
                        .function
                        .take()
                        .expect("the function resolution is recorded");
                    if resolution.implicit_cd {
                        // If we have defined a wrapper around cd, use it, otherwise use the cd builtin.
                        frame.process_type = ProcessType::Builtin;
                        frame.phase = PopulatePhase::Populated;
                        continue;
                    }
                    let reason = self.report_unknown_function(ctx, &resolution.name);
                    return self.finish_populate_frame(ctx, frame, reason);
                }
                PopulatePhase::Populated => {
                    let statement = frame
                        .levels
                        .last()
                        .expect("a population level")
                        .statement
                        .clone();
                    let index = frame.stage_index;
                    // Populate the process.
                    {
                        let is_block = Self::statement_is_block(&statement);
                        let proc = &mut frame.processes[index];
                        if is_block {
                            // We handle block statements by creating ProcessType::block_node, that will bounce back to
                            // us when it's time to execute them.
                            proc.typ = ProcessType::BlockNode(statement.clone());
                            proc.set_redirection_specs(std::mem::take(&mut frame.redirections));
                        } else {
                            proc.typ =
                                std::mem::replace(&mut frame.process_type, ProcessType::External);
                            proc.set_argv(std::mem::take(&mut frame.cmd_args));
                            proc.set_redirection_specs(std::mem::take(&mut frame.redirections));
                            proc.actual_cmd = std::mem::take(&mut frame.actual_cmd);
                        }
                    }
                    self.end_population_levels(ctx, frame);
                    let stage_count = 1 + frame.node.continuation.len();
                    if index + 1 < stage_count {
                        // Handle the pipe, whose fd may not be the obvious stdout.
                        let jc = &frame.node.continuation[index];
                        let parsed_pipe = PipeOrRedir::try_from(self.node_source(&jc.pipe))
                            .expect("Failed to parse valid pipe");
                        if !parsed_pipe.is_valid() {
                            let reason = report_error!(
                                self,
                                ctx,
                                STATUS_INVALID_ARGS,
                                &jc.pipe,
                                ILLEGAL_FD_ERR_MSG,
                                self.node_source(&jc.pipe)
                            );
                            return self.finish_populate_frame(ctx, frame, reason);
                        }
                        // Construct Processes for job continuations (pipelines).
                        {
                            let proc = frame.processes.last_mut().expect("a process");
                            proc.pipe_write_fd = parsed_pipe.fd;
                            if parsed_pipe.stderr_merge {
                                // This was a pipe like &| which redirects both stdout and stderr.
                                // Also redirect stderr to stdout.
                                proc.redirection_specs_mut().push(get_stderr_merge());
                            }
                        }
                        // Store the new process (and maybe with an error).
                        frame.processes.push(Process::new());
                        frame.stage_index += 1;
                        let statement = self.owned_node(&jc.statement);
                        let assignments =
                            self.level_assignments(&jc.variables, ctx.expansion_limit);
                        frame.cmd.clear();
                        frame.args_from_cmd_expansion.clear();
                        frame.cmd_args.clear();
                        frame.redirections.clear();
                        frame.process_type = ProcessType::External;
                        frame.actual_cmd.clear();
                        frame.use_implicit_cd = false;
                        frame.command_expansion = None;
                        frame.argument_expansion = None;
                        frame.redirection_index = 0;
                        frame.redirection_expansion = None;
                        frame.redirection_node = None;
                        frame.not_found = None;
                        frame.function = None;
                        frame.function_probed = false;
                        frame.levels.push(PopulateLevel {
                            statement,
                            assignments,
                            block: None,
                        });
                        frame.phase = PopulatePhase::Assignments;
                        continue;
                    }
                    return self.launch_populated_job(ctx, frame);
                }
            }
        }
    }

    /// Return whether `statement` is a block-family statement.
    fn statement_is_block(statement: &ast::Statement) -> bool {
        matches!(
            statement,
            Statement::Block(_) | Statement::Brace(_) | Statement::If(_) | Statement::Switch(_)
        )
    }

    /// Return the argument-or-redirection list of a statement, if it has one.
    fn statement_args_or_redirs<'a>(
        statement: &'a ast::Statement,
    ) -> Option<&'a ast::ArgumentOrRedirectionList> {
        // TODO: args_or_redirs should be available without resolving the statement type.
        match statement {
            Statement::Block(block_statement) => Some(&block_statement.args_or_redirs),
            Statement::Brace(brace_statement) => Some(&brace_statement.args_or_redirs),
            Statement::If(if_statement) => Some(&if_statement.args_or_redirs),
            Statement::Switch(switch_statement) => Some(&switch_statement.args_or_redirs),
            Statement::Decorated(decorated_statement) => Some(&decorated_statement.args_or_redirs),
            Statement::Not(_) => None,
        }
    }

    /// Pop the assignment blocks of the frame's levels.
    fn end_population_levels(&self, ctx: &mut OperationContext<'_>, frame: &mut PopulateFrame) {
        for level in frame.levels.iter_mut().rev() {
            let block = level
                .block
                .take()
                .or_else(|| level.assignments.block.take());
            if let Some(block) = block {
                ctx.parser().pop_block(block);
            }
        }
        frame.levels.clear();
    }

    /// Return the io chain the command-not-found handler runs over: its output goes to stderr.
    fn not_found_io(&self) -> IoChain {
        // Redirect to stderr
        let mut io = IoChain::new();
        let mut list = RedirectionSpecList::new();
        list.push(RedirectionSpec::new(
            STDOUT_FILENO,
            RedirectionMode::Fd,
            L!("2").to_owned(),
        ));
        io.append_from_specs(&list, L!(""));
        io
    }

    /// Push the evaluation of the source an autoload names, or finish an autoload that cannot run.
    fn push_autoload_eval(
        &mut self,
        ctx: &mut OperationContext<'_>,
        autoload: function::PendingAutoload,
    ) -> Option<FrameAction> {
        let parsed = match &autoload.source {
            function::AutoloadSource::Command(command) => {
                match ctx.parser().parse_eval_source(command) {
                    Some(parsed) => parsed,
                    None => {
                        autoload.finish(ctx.parser());
                        return None;
                    }
                }
            }
            function::AutoloadSource::File { content, .. } => {
                match ctx.parser().parse_file_source(content) {
                    Ok(parsed) => parsed,
                    Err(msg) => {
                        eprintf!("%s", msg);
                        autoload.finish(ctx.parser());
                        return None;
                    }
                }
            }
        };
        Some(FrameAction::Push(Box::new(Frame::Eval(EvalFrame {
            jobs: parsed.top_job_list(),
            kind: EvalKind::Autoload {
                autoload,
                functions_before: None,
                file: None,
            },
            block_id: None,
        }))))
    }

    /// Report a function whose source did not define it.
    fn report_unknown_function(
        &self,
        _ctx: &mut OperationContext<'_>,
        name: &wstr,
    ) -> EndExecutionReason {
        flog!(error, wgettext_fmt!("Unknown function '%s'", name));
        EndExecutionReason::Error
    }

    /// Determines the list of redirections for a node, or the reason the node fails.
    fn redirection_specs(
        &self,
        ctx: &mut OperationContext<'_>,
        redir_node: &ast::Redirection,
        target: WString,
    ) -> Result<Vec<RedirectionSpec>, EndExecutionReason> {
        let oper = match PipeOrRedir::try_from(self.node_source(&redir_node.oper)) {
            Ok(oper) if oper.is_valid() => oper,
            _ => {
                // TODO: figure out if this can ever happen. If so, improve this error message.
                return Err(report_error!(
                    self,
                    ctx,
                    STATUS_INVALID_ARGS,
                    redir_node,
                    "Invalid redirection: %s",
                    self.node_source(redir_node)
                ));
            }
        };

        if target.is_empty() {
            // TODO: Improve this error message.
            let error_ret = report_error!(
                self,
                ctx,
                STATUS_INVALID_ARGS,
                redir_node,
                "Invalid redirection target: %s",
                target
            );
            if oper.mode == RedirectionMode::Input && {
                let redir_unexpanded = self.node_source(redir_node);
                redir_unexpanded.starts_with(L!("<("))
                    && match locate_cmdsubst_range(&redir_unexpanded[1..], &mut 0, false, None) {
                        Ok(Some(cmdsub)) => cmdsub.opening_paren_offset() == 0,
                        _ => false,
                    }
            } {
                eprintf!(
                    "If you wish to use process substitution, consider the psub command, see: `help %s`\n",
                    help_section!("cmds/psub")
                );
            }
            return Err(error_ret);
        }

        // Make a redirection spec from the redirect token.
        assert!(oper.is_valid(), "expected to have a valid redirection");
        let spec = RedirectionSpec::new(oper.fd, oper.mode, target);

        // Validate this spec.
        if spec.mode == RedirectionMode::Fd && !spec.is_close() && spec.get_target_as_fd().is_none()
        {
            return Err(report_error!(
                self,
                ctx,
                STATUS_INVALID_ARGS,
                redir_node,
                "Requested redirection to '%s', which is not a valid file descriptor",
                &spec.target
            ));
        }
        let mut specs = vec![spec];
        if oper.stderr_merge {
            // This was a redirect like &> which also modifies stderr.
            // Also redirect stderr to stdout.
            specs.push(get_stderr_merge());
        }
        Ok(specs)
    }

    /// Return the path an external command resolves to, or why it does not resolve.
    fn resolve_external_command(
        &self,
        ctx: &mut OperationContext<'_>,
        statement: &ast::DecoratedStatement,
        cmd: &wstr,
    ) -> CommandResolution {
        let parser = ctx.parser();
        // Determine the actual command. This may be an implicit cd.
        let external_cmd = path_try_get_path(cmd, parser.vars());
        if external_cmd.err.is_none() {
            return CommandResolution::Found {
                actual_cmd: external_cmd.path,
                use_implicit_cd: false,
            };
        }

        let mut use_implicit_cd = false;
        // If the specified command does not exist, and is undecorated, try using an implicit cd.
        if statement.decoration() == StatementDecoration::None {
            // Implicit cd requires an empty argument and redirection list.
            if statement.args_or_redirs.is_empty() {
                // Ok, no arguments or redirections; check to see if the command is a directory.
                use_implicit_cd =
                    path_as_implicit_cd(cmd, &parser.vars().get_pwd_slash(), parser.vars())
                        .is_some();
            }
        }
        if use_implicit_cd {
            return CommandResolution::Found {
                actual_cmd: WString::new(),
                use_implicit_cd: true,
            };
        }

        let err = std::io::Error::from(external_cmd.err.unwrap());
        let kind = err.kind();
        let not_a_directory = matches!(Errno::try_from(err), Ok(Errno::ENOTDIR));
        CommandResolution::NotFound {
            path: if external_cmd.path.is_empty() {
                cmd.to_owned()
            } else {
                external_cmd.path
            },
            kind,
            not_a_directory,
        }
    }

    /// Restore the context the population frame replaced and abandon its job.
    fn finish_populate_frame(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut PopulateFrame,
        reason: EndExecutionReason,
    ) -> FrameAction {
        // Clean up the job on failure or cancellation.
        self.end_population_levels(ctx, frame);
        ctx.parser().set_scope(frame.scope_before);
        if let Some(node) = frame.node_before.take() {
            ctx.parser().current_node().replace(Some(node));
        }
        frame.timer.take();
        if let Some(mut profile_item) = frame.profile_item.take() {
            profile_item.command = frame.job.command().to_owned();
            profile_item.skipped = true;
            finish_profile_item(ctx.parser(), profile_item);
        }
        FrameAction::Done(reason)
    }

    /// Complete the population, post the job, and push the frame that launches it.
    fn launch_populated_job(
        &mut self,
        ctx: &mut OperationContext<'_>,
        frame: &mut PopulateFrame,
    ) -> FrameAction {
        // Inform our processes of who is first and last
        if let Some(first) = frame.processes.first_mut() {
            first.is_first_in_job = true;
        }
        if let Some(last) = frame.processes.last_mut() {
            last.is_last_in_job = true;
        }
        // A function or block stage before the last stage of a pipeline records a task, as does
        // every shell-evaluated stage of a background job. The last stage and every builtin
        // stage of a foreground pipeline stay in the task that evaluates them, because their
        // variable and function writes belong to that task; a single-stage foreground job stays
        // there for the same reason.
        let job_is_background = frame.background;
        let pipeline_has_multiple_stages = frame.processes.len() > 1;
        let last_process_index = frame.processes.len() - 1;
        for (index, proc) in frame.processes.iter_mut().enumerate() {
            let before_last_stage = index < last_process_index;
            proc.is_task_stage = matches!(
                &proc.typ,
                ProcessType::Function { props: Some(_) }
                    | ProcessType::BlockNode(_)
                    | ProcessType::Builtin
                    if job_is_background
                        || (pipeline_has_multiple_stages && before_last_stage)
            );
        }
        // Link up the processes.
        *frame.job.processes_mut() = std::mem::take(&mut frame.processes).into_boxed_slice();

        // The population ends: the context the frame replaced is restored and the timer stops.
        ctx.parser().set_scope(frame.scope_before);
        if let Some(node) = frame.node_before.take() {
            ctx.parser().current_node().replace(Some(node));
        }
        frame.timer.take();

        let parent_group = ctx.job_group.clone();
        setup_job_group(ctx.parser(), parent_group.as_ref(), &mut frame.job);
        assert!(frame.job.group.is_some(), "Should have a group");

        // Now that we're done mutating the Job, we can stick it in an Arc
        frame.job.set_owner_task(ctx.parser().current_task_id());
        let job = Rc::new(std::mem::take(&mut frame.job));
        let job_block_io = if job_is_background {
            crate::exec::background_job_io(&frame.block_io)
        } else {
            frame.block_io.clone()
        };
        if std::env::var_os("FISH_TASK_DEBUG").is_some() {
            eprintln!(
                "DBG launch job evaluation={:?} table={:?}",
                job_block_io,
                ctx.parser().descriptor_table().to_io_chain(),
            );
        }
        let job_frame = JobFrame {
            job: Rc::clone(&job),
            node: frame.node.clone(),
            block_io: job_block_io,
            parsed_source: frame.parsed_source.clone(),
            profile_item: frame.profile_item.take(),
            suspended_at: None,
            handoff: crate::tty_handoff::TtyHandoff::new(|| {}),
            stage_launch_index: 0,
            processes_launched: 0,
            pipe_read_for_next_stage: None,
            deferred_pipes: PartialPipes::default(),
            deferred_process: None,
            deferred_stage_launched: false,
            active_stage_is_deferred: false,
            active_process_index: None,
            pipeline_aborted: false,
            suspension_present: false,
            end_reason: None,
            phase: JobPhase::Launch,
            started: false,
        };
        ctx.parser().job_add(Rc::clone(&job));
        frame.awaiting_job = true;
        FrameAction::Push(Box::new(Frame::Job(Box::new(job_frame))))
    }
}

// Assign a job group to the given job.
pub(crate) fn setup_job_group(
    parser: &mut Parser,
    parent_group: Option<&JobGroupRef>,
    j: &mut Job,
) {
    // We can use the parent group if it's compatible and we're not backgrounded.
    if parent_group.is_some_and(|job_group| job_group.has_job_id() || !j.wants_job_id())
        && !j.is_initially_background()
    {
        j.group = parent_group.cloned();
        return;
    }

    // A background job whose stages include a task has the job-control state without a process
    // group: `fg` and `bg` resume its tasks and the job has no pgroup to move the terminal to.
    if j.is_initially_background()
        && use_job_control(parser)
        && j.processes().iter().any(|process| process.is_task_stage())
    {
        j.group = Some(JobGroup::create_with_job_control(
            j.command().to_owned(),
            false,
        ));
        j.group().is_foreground.store(false);
        j.flags_mut().is_group_root = true;
        return;
    }

    if j.processes()[0].is_internal() || !use_job_control(parser) {
        // This job either doesn't have a pgroup (e.g. a simple block), or lives in fish's pgroup.
        j.group = Some(JobGroup::create(j.command().to_owned(), j.wants_job_id()));
    } else {
        // This is a "real job" that gets its own pgroup.
        j.processes_mut()[0].leads_pgrp = true;
        let wants_terminal = !parser.scope().is_event;
        j.group = Some(JobGroup::create_with_job_control(
            j.command().to_owned(),
            wants_terminal,
        ));
    }
    j.group().is_foreground.store(!j.is_initially_background());
    j.flags_mut().is_group_root = true;
}

// Return whether we should apply job control to our processes.
fn use_job_control(parser: &mut Parser) -> bool {
    if parser.is_command_substitution() {
        return false;
    }
    match get_job_control_mode() {
        JobControl::All => true,
        JobControl::Interactive => parser.is_interactive(),
        JobControl::None => false,
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum WildcardNoMatchBehavior {
    /// failglob
    Fail,
    /// nullglob
    Allow,
}

/// The path an external command resolves to, or why it does not resolve.
enum CommandResolution {
    /// The command resolves to this path, or to an implicit cd.
    Found {
        /// The actual path passed to `exec`, or empty for an implicit cd.
        actual_cmd: WString,
        /// Whether the command is an implicit cd.
        use_implicit_cd: bool,
    },

    /// The command does not resolve.
    NotFound {
        /// The path the command-not-found handler reports.
        path: WString,
        /// The kind of the lookup error.
        kind: ErrorKind,
        /// Whether a path component is not a directory.
        not_a_directory: bool,
    },
}
type AstArgsList<'a> = Vec<&'a ast::Argument>;

/// Return the clause at `index`: 0 is the `if` clause, and `i` is `elseif_clauses[i - 1]`.
fn if_clause_of(statement: &ast::IfStatement, index: usize) -> Option<&ast::IfClause> {
    if index == 0 {
        Some(&statement.if_clause)
    } else {
        statement
            .elseif_clauses
            .get(index - 1)
            .map(|clause| &clause.if_clause)
    }
}

/// Record the completion of one profile entry.
fn finish_profile_item(parser: &mut Parser, profile_item: ProfileItemFinish) {
    let item = &mut parser.profile_items_mut()[profile_item.item_id];
    item.duration = ProfileItem::now() - profile_item.start_time;
    item.level = profile_item.level;
    item.cmd = profile_item.command;
    item.skipped = profile_item.skipped;
}

/// Record a finished job's profile entry, universal variables and child reaping.
fn finish_job_frame_record(
    parser: &mut Parser,
    frame: &mut JobFrame,
    block_io: Option<&IoChain>,
) -> Option<RawSignal> {
    if let Some(mut profile_item) = frame.profile_item.take() {
        profile_item.command = frame.job.command().to_owned();
        finish_profile_item(parser, profile_item);
    }
    parser.sync_uvars_and_fire(frame.job.has_external_proc());
    job_reap(parser, false, block_io);
    frame.job.group().get_cancel_signal()
}

/// Finish a job frame whose evaluation a cancellation discarded.
pub(crate) fn finish_abandoned_job_frame(parser: &mut Parser, frame: &mut JobFrame) {
    let _ = finish_job_frame_record(parser, frame, None);
}

/// Finish a population frame whose evaluation a cancellation discarded.
///
/// The job was never posted, so it leaves no entry and no process to reap; the profile item is
/// finished as the failed population finishes it.
pub(crate) fn abandon_populate_frame(parser: &mut Parser, frame: &mut PopulateFrame) {
    for level in frame.levels.iter_mut().rev() {
        let block = level
            .block
            .take()
            .or_else(|| level.assignments.block.take());
        if let Some(block) = block {
            parser.pop_block(block);
        }
    }
    if let Some(mut profile_item) = frame.profile_item.take() {
        profile_item.command = frame.job.command().to_owned();
        profile_item.skipped = true;
        finish_profile_item(parser, profile_item);
    }
    frame.timer.take();
    parser.set_scope(frame.scope_before);
    if let Some(node) = frame.node_before.take() {
        parser.current_node().replace(Some(node));
    }
}

/// Complete the process of a shell-evaluated stage whose evaluation a cancellation discarded.
pub(crate) fn abandon_stage_frame(parser: &mut Parser, frame: &mut StageFrame, signal: RawSignal) {
    if !frame.started {
        return;
    }
    let process_index = frame.stage.process_index;
    let process = &frame.job.processes()[process_index];
    process.status.set(ProcStatus::from_signal(signal));
    run_internal_process_or_short_circuit(
        parser,
        &frame.job,
        process,
        vec![],
        vec![],
        &IoChain::new(),
    );
}

fn statement_is_redirectable_block(node: &ast::Statement) -> bool {
    match node {
        Statement::Decorated(_) | Statement::Not(_) => false,
        Statement::Block(_) | Statement::Brace(_) | Statement::If(_) | Statement::Switch(_) => true,
    }
}

/// Get the name of a redirectable block, for profiling purposes.
fn profiling_cmd_name_for_redirectable_block(
    node: &ast::Statement,
    pstree: &ParsedSourceRef,
) -> WString {
    assert!(statement_is_redirectable_block(node));

    let source_range = node.try_source_range().expect("No source range for block");

    let src_end = match node {
        Statement::Block(block_statement) => {
            let block_header = &block_statement.header;
            match block_header {
                BlockStatementHeader::For(node) => node.semi_nl.source_range().start(),
                BlockStatementHeader::While(node) => node.condition.source_range().start(),
                BlockStatementHeader::Function(node) => node.semi_nl.source_range().start(),
                BlockStatementHeader::Begin(node) => node.kw_begin.source_range().start(),
            }
        }
        Statement::Brace(brace_statement) => brace_statement.left_brace.source_range().start(),
        Statement::If(ifstmt) => ifstmt.if_clause.condition.job.source_range().end(),
        Statement::Switch(switchstmt) => switchstmt.semi_nl.source_range().start(),
        _ => {
            panic!("Not a redirectable block_type");
        }
    };

    assert!(src_end >= source_range.start(), "Invalid source end");

    // Get the source for the block, and cut it at the next statement terminator.
    let mut result = pstree.src[source_range.start()..src_end].to_owned();
    result.push_utfstr(L!("..."));
    result
}

/// Get a redirection from stderr to stdout (i.e. 2>&1).
fn get_stderr_merge() -> RedirectionSpec {
    let stdout_fileno_str = L!("1").to_owned();
    RedirectionSpec::new(STDERR_FILENO, RedirectionMode::Fd, stdout_fileno_str)
}

/// Decide if a job node should be 'time'd.
/// For historical reasons the 'not' and 'time' prefix are "inside out". That is, it's
/// 'not time cmd'. Note that a time appearing anywhere in the pipeline affects the whole job.
/// `sleep 1 | not time true` will time the whole job!
fn job_node_wants_timing(job_node: &ast::JobPipeline) -> bool {
    // Does our job have the job-level time prefix?
    if job_node.time.is_some() {
        return true;
    }

    // Helper to return true if a node is 'not time ...' or 'not not time...' or...
    fn is_timed_not_statement(mut stat: &ast::Statement) -> bool {
        loop {
            match &stat {
                Statement::Not(ns) => {
                    if ns.time.is_some() {
                        return true;
                    }
                    stat = &ns.contents;
                }
                _ => return false,
            }
        }
    }

    // Do we have a 'not time ...' anywhere in our pipeline?
    if is_timed_not_statement(&job_node.statement) {
        return true;
    }
    for jc in &job_node.continuation {
        if is_timed_not_statement(&jc.statement) {
            return true;
        }
    }

    false
}

/// What one step of a buffered write did.
enum WriteOperationStep {
    /// All segments are written.
    Finished,
    /// The descriptor has no space; the task waits for it to be writable.
    Blocked(RawFd),
}

/// Write as much of `operation` as the descriptors accept.
fn write_operation_step(operation: &mut TaskWriteOperation) -> WriteOperationStep {
    while operation.current < operation.transfers.len() {
        match operation.transfers[operation.current].step() {
            TransferStep::Complete => operation.current += 1,
            TransferStep::Wait(wait) => return WriteOperationStep::Blocked(wait.fd),
            TransferStep::Failed(TransferFailure::Refused) => operation.current += 1,
            TransferStep::Failed(TransferFailure::Descriptor(errno)) => {
                // A write that finds the consumer gone is a transport outcome, not the command's
                // result; the consumer may have finished by design, and the stage keeps the status
                // its evaluation recorded. A failed write to a direct descriptor is the command's
                // result.
                if errno != libc::EPIPE {
                    crate::wutil::perror_nix("write", nix::errno::Errno::from_raw(errno));
                    if operation.status.is_none_or(|status| status == 0) {
                        operation.status = Some(1);
                    }
                }
                operation.current = operation.transfers.len();
            }
        }
    }
    WriteOperationStep::Finished
}

/// Let the in-place stage `stage` read the recorded stream the job's previous stage handed it.
///
/// The hand-off is taken only after the job's task stages have run to their first blocking point:
/// the resuming stage records it when it stops, and the consumer's chain is built before that stop.
fn apply_stage_handoff(
    parser: &mut Parser,
    job: InternalJobId,
    stage_index: usize,
    stage: &mut PendingStage,
) {
    let Some(stdin) = parser.take_stage_handoff(job, stage_index) else {
        return;
    };
    stage.chain.0.retain(|io| io.fd() != libc::STDIN_FILENO);
    stage
        .chain
        .0
        .push(Arc::new(IoPipe::new(libc::STDIN_FILENO, true, stdin)));
}

/// Read one `read` record from the descriptor without blocking.
///
/// Returns the record's status, or the readiness the task must wait for when the descriptor has no
/// byte available.
fn read_record_from_descriptor(operation: &mut TaskReadOperation) -> Result<c_int, WaitReason> {
    let fd = operation.session.stdin_fd();
    let boundary = operation.session.record_boundary();
    loop {
        if !poll_fd_ready_or_hangup(fd, Readiness::Readable) {
            return Err(WaitReason::readable(fd));
        }
        let mut byte = [0_u8; 1];
        let read = unsafe { libc::read(fd, byte.as_mut_ptr().cast::<libc::c_void>(), 1) };
        if read == 1 {
            operation.nbytes += 1;
            operation.unconsumed.push(byte[0]);
            match decode_utf8(
                &mut operation.buffer,
                InvalidPolicy::Passthrough,
                &operation.unconsumed,
            ) {
                DecodeState::Incomplete => continue,
                DecodeState::Complete => {
                    operation.unconsumed.clear();
                    if operation.nbytes > READ_BYTE_LIMIT.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        // Historical behavior: do not include the codepoint that made us overflow.
                        let chars = operation.buffer.len();
                        operation.buffer.truncate(chars - 1);
                        return Ok(STATUS_READ_TOO_MUCH);
                    }
                    let ch = *operation.buffer.as_char_slice().last().unwrap();
                    match boundary {
                        ReadRecordBoundary::Line { split_null } => {
                            if ch == if split_null { '\0' } else { '\n' } {
                                operation.buffer.pop();
                                return Ok(0);
                            }
                        }
                        ReadRecordBoundary::Chars { nchars, split_null } => {
                            if ch == if split_null { '\0' } else { '\n' } {
                                operation.buffer.pop();
                                return Ok(0);
                            }
                            if nchars.get() <= operation.buffer.len() {
                                return Ok(0);
                            }
                        }
                    }
                }
                DecodeState::Error => unreachable!(),
            }
        } else if read == 0 {
            if operation.buffer.is_empty() {
                return Ok(STATUS_CMD_ERROR);
            }
            return Ok(0);
        } else {
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => return Err(WaitReason::readable(fd)),
                _ => return Ok(STATUS_CMD_ERROR),
            }
        }
    }
}

/// Advance the records the stage's read builtin receives.
fn step_read_operation(parser: &mut Parser, read: &mut TaskReadOperation) -> OperationStep {
    let status = match read_record_from_descriptor(read) {
        Ok(status) => status,
        Err(reason) => return OperationStep::Blocked(reason),
    };
    if status != 0 {
        let result = read
            .session
            .abort(parser, crate::builtins::read::record_status(status));
        return OperationStep::Done(Some(result.builtin_status_code()));
    }
    let mut output = TaskBuiltinOutput::new(&read.io_chain);
    let step = {
        let (out_stream, err_stream) = output.streams();
        let mut streams = IoStreams::new(out_stream, err_stream, &read.io_chain);
        read.session.accept_record(
            parser,
            &mut streams,
            read.buffer.clone(),
            crate::builtins::read::record_status(status),
        )
    };
    let transfers = output.into_transfers();
    match step {
        ReadSessionStep::ReadAnother => {
            read.buffer = WString::new();
            read.unconsumed.clear();
            read.nbytes = 0;
            OperationStep::Continue
        }
        ReadSessionStep::Done(result) => {
            let status = result.builtin_status_code();
            if transfers.is_empty() {
                OperationStep::Done(Some(status))
            } else {
                OperationStep::Next(StageOperation::Write(TaskWriteOperation {
                    transfers,
                    current: 0,
                    status: Some(status),
                }))
            }
        }
    }
}

/// Advance a terminal read a background job holds until the job is foregrounded.
fn step_terminal_read_operation(
    parser: &mut Parser,
    terminal: &mut TerminalReadOperation,
) -> OperationStep {
    // A shell stops the task at the read because a task has no process group to receive SIGTTIN. A
    // detached process is its own: the read reaches the kernel, which stops the process.
    let background_job = parser
        .current_stage_job()
        .and_then(|job| parser.job_with_internal_id(job))
        .filter(|job| !crate::proc::is_detached_process() && !job.is_foreground());
    if let Some(job) = background_job {
        return OperationStep::Blocked(WaitReason::terminal_read(job.internal_job_id));
    }
    let mut output = TaskBuiltinOutput::new(&terminal.io_chain);
    let status = {
        let (out_stream, err_stream) = output.streams();
        let mut streams = IoStreams::new(out_stream, err_stream, &terminal.io_chain);
        crate::builtins::read::run_session(parser, &mut streams, &mut terminal.session)
    };
    let status = status.builtin_status_code();
    let transfers = output.into_transfers();
    if transfers.is_empty() {
        OperationStep::Done(Some(status))
    } else {
        OperationStep::Next(StageOperation::Write(TaskWriteOperation {
            transfers,
            current: 0,
            status: Some(status),
        }))
    }
}

/// Step the blocking operation the stage the evaluator runs left to complete.
///
/// The operation is part of the task's retained evaluation state, so a blocked operation continues
/// from the same position when the task runs again.
fn step_stage_operation(parser: &mut Parser) -> OperationStep {
    let current = parser.current_task_id();
    let Some(mut operation) = parser.take_task_operation(current) else {
        return OperationStep::Done(None);
    };
    loop {
        let step = match &mut operation {
            StageOperation::Write(write) => match write_operation_step(write) {
                WriteOperationStep::Finished => OperationStep::Done(write.status),
                WriteOperationStep::Blocked(fd) => OperationStep::Blocked(WaitReason::writable(fd)),
            },
            StageOperation::Read(read) => step_read_operation(parser, read),
            StageOperation::Resume(resume) => {
                crate::builtins::resume::step_resume_operation(parser, resume)
            }
            StageOperation::Wait(wait) => match wait.step(parser) {
                crate::wait_operation::WaitOperationStep::Done(status) => {
                    OperationStep::Done(Some(status))
                }
                crate::wait_operation::WaitOperationStep::Blocked(reason) => {
                    OperationStep::Blocked(reason)
                }
            },
            StageOperation::TerminalRead(terminal) => {
                step_terminal_read_operation(parser, terminal)
            }
        };
        match step {
            OperationStep::Continue => (),
            OperationStep::Next(next) => operation = next,
            OperationStep::Blocked(reason) => {
                parser.set_task_operation(current, operation);
                return OperationStep::Blocked(reason);
            }
            OperationStep::Done(status) => return OperationStep::Done(status),
        }
    }
}

/// Record that a shell-evaluated stage completed with `status`.
fn complete_stage_process(
    parser: &mut Parser,
    job: &Job,
    process_index: usize,
    chain: &IoChain,
    status: Option<c_int>,
) {
    let process = &job.processes()[process_index];
    if let Some(status) = status {
        process.status.set(ProcStatus::from_exit_code(status));
    }
    run_internal_process_or_short_circuit(parser, job, process, vec![], vec![], chain);
}

pub(crate) fn remove_job(parser: &mut Parser, job: &Rc<Job>) -> bool {
    let jobs = parser.jobs_mut();
    let num_jobs = jobs.len();
    for i in 0..num_jobs {
        if Rc::ptr_eq(&jobs[i], job) {
            jobs.remove(i);
            return true;
        }
    }
    false
}

/// The host of a substitution traversal whose sources the task's frames evaluate.
///
/// The task's frames evaluate a source the expansion awaits.
struct FrameSubstitutionHost<'a> {
    execution_ctx: &'a mut ExecutionContext,
}

impl CommandSubstitutionHost for FrameSubstitutionHost<'_> {
    fn begin_source(&mut self, ctx: &mut OperationContext<'_>, source: WString) -> SourceStart {
        // The source is a subshell with the read limit a command substitution applies.
        let scoped_data_before = ctx.parser().scope();
        let mut scope = scoped_data_before;
        scope.is_subshell = true;
        scope.read_limit = READ_BYTE_LIMIT.load(Ordering::Relaxed);
        ctx.parser().set_scope(scope);
        let split = ctx.parser().vars().get_unless_empty(L!("IFS")).is_some();
        let Ok(capture) = IoBufferfill::create_opts(scope.read_limit, STDOUT_FILENO) else {
            ctx.parser().set_scope(scoped_data_before);
            return SourceStart::Break(STATUS_CMD_ERROR);
        };
        let block_io_before = self.execution_ctx.block_io.clone();
        // The substitution replaces its standard output with the capture and inherits the rest of
        // the enclosing evaluation's descriptors.
        let mut io_chain = block_io_before.clone();
        io_chain.push(capture.clone());
        if std::env::var_os("FISH_TASK_DEBUG").is_some() {
            eprintln!("DBG subst begin before={block_io_before:?} capture={io_chain:?}");
        }
        self.execution_ctx.set_block_io(ctx, io_chain);

        // The source is parsed where the native path parses it: before its evaluation starts.
        let mut parse_errors = ParseErrorList::new();
        let parsed = parse_source(
            source.clone(),
            ParseTreeFlags::default(),
            Some(&mut parse_errors),
        );
        let Some(parsed) = parsed else {
            self.execution_ctx.set_block_io(ctx, block_io_before);
            ctx.parser().set_scope(scoped_data_before);
            if !ctx.parser().test_only_suppress_stderr() {
                eprintf!("%s\n", ctx.parser().get_backtrace(&source, &parse_errors));
            }
            ctx.parser()
                .set_last_statuses(Statuses::just(STATUS_ILLEGAL_CMD));
            _ = IoBufferfill::finish(capture);
            return SourceStart::Break(STATUS_ILLEGAL_CMD);
        };
        SourceStart::Deferred {
            awaiting: Box::new(AwaitingSource {
                capture: SubstitutionCapture::new(capture),
                block_io_before,
                scoped_data_before,
                split,
            }),
            frame: Box::new(Frame::Eval(EvalFrame {
                jobs: parsed.top_job_list(),
                kind: EvalKind::Source {
                    block_type: BlockType::Subst,
                },
                block_id: None,
            })),
        }
    }

    fn finish_source(
        &mut self,
        ctx: &mut OperationContext<'_>,
        awaiting: AwaitingSource,
        reason: EndExecutionReason,
    ) -> SourceFinish {
        let AwaitingSource {
            capture,
            block_io_before,
            scoped_data_before,
            split,
        } = awaiting;
        if std::env::var_os("FISH_TASK_DEBUG").is_some() {
            eprintln!(
                "DBG subst finish current={:?} restore={:?}",
                self.execution_ctx.block_io, block_io_before
            );
        }
        self.execution_ctx.set_block_io(ctx, block_io_before);
        ctx.parser().set_scope(scoped_data_before);
        let status = ctx.parser().last_status();
        let break_expand = reason == EndExecutionReason::Error;
        let Some(capture) = capture.take() else {
            // Another copy of this evaluation state finished the capture, so this expansion
            // contributes no words.
            return SourceFinish::Words(Vec::new());
        };
        match finish_subshell_capture(capture, split, break_expand, status) {
            Err(status) => SourceFinish::Break(status),
            Ok(evaluation) => {
                if evaluation.break_expand {
                    return match evaluation.status {
                        0 => SourceFinish::Words(Vec::new()),
                        status => SourceFinish::Break(status),
                    };
                }
                SourceFinish::Words(evaluation.words)
            }
        }
    }
}

impl ExecutionContext {
    /// Advance the expansion `expansion` by one step.
    fn step_expansion(
        &mut self,
        ctx: &mut OperationContext<'_>,
        expansion: &mut Expansion,
        child_result: Option<EndExecutionReason>,
    ) -> ExpansionStep {
        let mut host = FrameSubstitutionHost {
            execution_ctx: self,
        };
        expansion.step(ctx, &mut host, child_result)
    }
}

/// The step one string expansion takes.
enum StringExpansionStep {
    /// Push this child frame, then step again with its outcome.
    Await(Box<Frame>),
    /// The expansion completed.
    Completed,
}

/// The frame-held expansion of one argument list.
#[derive(Clone)]
pub(crate) struct ArgumentExpansion {
    /// The argument nodes left to expand.
    pub(crate) pending: VecDeque<NodeRef<ast::Argument>>,
    /// The argument being expanded, with its node.
    pub(crate) active: Option<ActiveArgumentExpansion>,
    /// The words the arguments produced.
    pub(crate) words: Vec<WString>,
    /// The wildcard behavior the site asks for.
    pub(crate) glob_behavior: WildcardNoMatchBehavior,
    /// The completions limit each argument expands under.
    pub(crate) limit: usize,
}

/// One argument whose expansion is in progress.
#[derive(Clone)]
pub(crate) struct ActiveArgumentExpansion {
    /// The argument node being expanded.
    pub(crate) node: NodeRef<ast::Argument>,
    /// The expansion of the node's source.
    pub(crate) expansion: Expansion,
}

impl ArgumentExpansion {
    /// Return an expansion of `argument_nodes` under `glob_behavior`.
    pub(crate) fn new(
        argument_nodes: Vec<NodeRef<ast::Argument>>,
        glob_behavior: WildcardNoMatchBehavior,
        limit: usize,
    ) -> Self {
        ArgumentExpansion {
            pending: argument_nodes.into(),
            active: None,
            words: Vec::new(),
            glob_behavior,
            limit,
        }
    }

    /// Take the words the arguments produced.
    pub(crate) fn take_words(&mut self) -> Vec<WString> {
        std::mem::take(&mut self.words)
    }
}

/// The step one argument-list expansion takes.
enum ArgumentExpansionStep {
    /// Push this child frame, then step again with its outcome.
    Await(Box<Frame>),
    /// The expansion completed with this outcome.
    Completed(EndExecutionReason),
}

/// The frame-held expansion of one variable-assignment list.
#[derive(Clone)]
pub(crate) struct AssignmentExpansion {
    /// The assignments left to apply.
    pub(crate) pending: VecDeque<NodeRef<ast::VariableAssignment>>,
    /// The assignment being expanded, with its node.
    pub(crate) active: Option<ActiveAssignmentExpansion>,
    /// The block the assignments are set in.
    pub(crate) block: Option<BlockId>,
    /// The completions limit each expression expands under.
    pub(crate) limit: usize,
}

/// One variable assignment whose expression expansion is in progress.
#[derive(Clone)]
pub(crate) struct ActiveAssignmentExpansion {
    /// The assignment node being expanded.
    pub(crate) node: NodeRef<ast::VariableAssignment>,
    /// The offset of the expression within the assignment's source.
    pub(crate) expression_start: usize,
    /// The expansion of the expression.
    pub(crate) expansion: Expansion,
}

impl AssignmentExpansion {
    /// Return an expansion of `assignments`.
    pub(crate) fn new(assignments: Vec<NodeRef<ast::VariableAssignment>>, limit: usize) -> Self {
        AssignmentExpansion {
            pending: assignments.into(),
            active: None,
            block: None,
            limit,
        }
    }
}

/// The step one variable-assignment expansion takes.
enum AssignmentExpansionStep {
    /// Push this child frame, then step again with its outcome.
    Await(Box<Frame>),
    /// The expansion completed with this outcome.
    Completed(EndExecutionReason),
}

impl ExecutionContext {
    /// Return owned references to the argument nodes of `argument_nodes`.
    fn owned_argument_nodes(
        &self,
        argument_nodes: &AstArgsList<'_>,
    ) -> Vec<NodeRef<ast::Argument>> {
        argument_nodes
            .iter()
            .map(|argument| {
                // SAFETY: the argument is part of the parsed source the execution context holds.
                unsafe { NodeRef::new(Arc::clone(self.pstree()), *argument) }
            })
            .collect()
    }

    /// Return an owned reference to `node`, which is part of this context's parsed source.
    fn owned_node<T: ast::Node>(&self, node: &T) -> NodeRef<T> {
        // SAFETY: the caller states the node is part of the parsed source the context holds.
        unsafe { NodeRef::new(Arc::clone(self.pstree()), node) }
    }

    /// Advance `expansion` by one step.
    fn step_string_expansion(
        &mut self,
        ctx: &mut OperationContext<'_>,
        expansion: &mut Expansion,
        child_result: Option<EndExecutionReason>,
    ) -> StringExpansionStep {
        match self.step_expansion(ctx, expansion, child_result) {
            ExpansionStep::Await(frame) => StringExpansionStep::Await(frame),
            ExpansionStep::Completed => StringExpansionStep::Completed,
        }
    }

    /// Advance the argument-list expansion `state` by one step.
    fn step_argument_expansion(
        &mut self,
        ctx: &mut OperationContext<'_>,
        state: &mut ArgumentExpansion,
        child_result: Option<EndExecutionReason>,
    ) -> ArgumentExpansionStep {
        let mut child_result = child_result;
        loop {
            if state.active.is_some() {
                let step = {
                    let active = state
                        .active
                        .as_mut()
                        .expect("the argument expansion is recorded");
                    self.step_string_expansion(ctx, &mut active.expansion, child_result.take())
                };
                if let StringExpansionStep::Await(frame) = step {
                    return ArgumentExpansionStep::Await(frame);
                }
                let mut active = state
                    .active
                    .take()
                    .expect("the argument expansion is recorded");
                let result = active.expansion.result();
                let completions = active.expansion.take_output();
                let mut errors = active.expansion.take_errors();
                parse_error_offset_source_start(&mut errors, active.node.range().unwrap().start());
                match result.result {
                    ExpandResultCode::Error | ExpandResultCode::Overflow => {
                        return ArgumentExpansionStep::Completed(self.report_errors(
                            ctx,
                            result.status,
                            &errors,
                        ));
                    }
                    ExpandResultCode::Cancel => {
                        return ArgumentExpansionStep::Completed(EndExecutionReason::Cancelled);
                    }
                    ExpandResultCode::WildcardNoMatch => {
                        if state.glob_behavior == WildcardNoMatchBehavior::Fail {
                            // For no_exec, ignore the error - this might work at runtime.
                            if no_exec() {
                                return ArgumentExpansionStep::Completed(EndExecutionReason::Ok);
                            }
                            return ArgumentExpansionStep::Completed(
                                self.report_wildcard_error(ctx, &*active.node),
                            );
                        }
                    }
                    ExpandResultCode::Ok => {}
                }
                state.words.extend(
                    completions
                        .into_iter()
                        .map(|completion| completion.completion),
                );
            }
            let Some(node) = state.pending.pop_front() else {
                if let Some(reason) = self.check_end_execution(ctx) {
                    return ArgumentExpansionStep::Completed(reason);
                }
                return ArgumentExpansionStep::Completed(EndExecutionReason::Ok);
            };
            let source = self.node_source_owned(&*node);
            state.active = Some(ActiveArgumentExpansion {
                node,
                expansion: Expansion::new(
                    source,
                    ExpandFlags::default(),
                    CompletionReceiver::new(state.limit),
                ),
            });
        }
    }

    /// Advance the variable-assignment expansion `state` by one step.
    fn step_assignment_expansion(
        &mut self,
        ctx: &mut OperationContext<'_>,
        state: &mut AssignmentExpansion,
        mut proc: Option<&mut Process>,
        child_result: Option<EndExecutionReason>,
    ) -> AssignmentExpansionStep {
        let mut child_result = child_result;
        loop {
            if state.pending.is_empty() && state.active.is_none() {
                return AssignmentExpansionStep::Completed(EndExecutionReason::Ok);
            }
            if state.block.is_none() {
                state.block = Some(ctx.parser().push_block(Block::variable_assignment_block()));
            }
            if state.active.is_some() {
                let step = {
                    let active = state
                        .active
                        .as_mut()
                        .expect("the assignment expansion is recorded");
                    self.step_string_expansion(ctx, &mut active.expansion, child_result.take())
                };
                if let StringExpansionStep::Await(frame) = step {
                    return AssignmentExpansionStep::Await(frame);
                }
                let mut active = state
                    .active
                    .take()
                    .expect("the assignment expansion is recorded");
                let result = active.expansion.result();
                let mut errors = active.expansion.take_errors();
                let source = self.node_source(&*active.node).to_owned();
                let equals_pos = variable_assignment_equals_pos(&source).unwrap();
                parse_error_offset_source_start(
                    &mut errors,
                    active.node.range().unwrap().start() + active.expression_start,
                );
                match result.result {
                    ExpandResultCode::Error | ExpandResultCode::Overflow => {
                        return AssignmentExpansionStep::Completed(self.report_errors(
                            ctx,
                            result.status,
                            &errors,
                        ));
                    }
                    ExpandResultCode::Cancel => {
                        return AssignmentExpansionStep::Completed(EndExecutionReason::Cancelled);
                    }
                    ExpandResultCode::WildcardNoMatch // nullglob (equivalent to set)
                    | ExpandResultCode::Ok => {}
                }
                let variable_name = &source[..equals_pos];
                let vals: Vec<WString> = active
                    .expansion
                    .take_output()
                    .into_iter()
                    .map(|completion| completion.completion)
                    .collect();
                if let Some(proc) = proc.as_mut() {
                    proc.variable_assignments.push(ConcreteAssignment::new(
                        variable_name.to_owned(),
                        vals.clone(),
                    ));
                }
                let set_result = ctx.parser().set_var_and_fire(
                    variable_name,
                    ParserEnvSetMode::new(EnvMode::LOCAL_EXPORTED),
                    vals,
                );
                let mut outs = OutputStream::Fd(FdOutputStream::new(STDOUT_FILENO));
                let mut errs = OutputStream::Fd(FdOutputStream::new(STDERR_FILENO));
                let chain = ctx.parser().evaluation_chain(&self.block_io);
                let mut streams = IoStreams::new(&mut outs, &mut errs, &chain);
                handle_env_return(set_result, get_program_name(), variable_name, &mut streams);
                if set_result != EnvStackSetResult::Ok {
                    return AssignmentExpansionStep::Completed(EndExecutionReason::Error);
                }
            }
            let Some(node) = state.pending.pop_front() else {
                return AssignmentExpansionStep::Completed(EndExecutionReason::Ok);
            };
            let source = self.node_source(&*node);
            let equals_pos = variable_assignment_equals_pos(source).unwrap();
            let expression_start = equals_pos + 1;
            state.active = Some(ActiveAssignmentExpansion {
                expansion: Expansion::new(
                    source[expression_start..].to_owned(),
                    ExpandFlags::default(),
                    CompletionReceiver::new(state.limit),
                ),
                node,
                expression_start,
            });
        }
    }
}

impl Parser {
    /// Record the evaluation context the evaluator of the task `id` writes through.
    fn record_task_evaluation_context(&mut self, id: TaskId, execution_ctx: &ExecutionContext) {
        if std::env::var_os("FISH_TASK_DEBUG").is_some() {
            eprintln!(
                "DBG record context task={id:?} block_io={:?}",
                execution_ctx.block_io
            );
        }
        if let Some(task) = self.task_mut(id) {
            task.set_evaluation_context(
                execution_ctx.block_io.clone(),
                execution_ctx.job_group.clone(),
            );
        }
    }

    /// Run every runnable task of the job `job_id`; return whether one was run.
    pub(crate) fn run_runnable_tasks_of_job(&mut self, job_id: InternalJobId) -> bool {
        let mut ran = false;
        loop {
            let mut matching = Vec::new();
            let mut others = Vec::new();
            while let Some(id) = self.take_runnable_task() {
                let belongs = self
                    .task(id)
                    .and_then(|task| task.stage())
                    .is_some_and(|stage| stage.job == job_id);
                if belongs {
                    matching.push(id);
                } else {
                    others.push(id);
                }
            }
            for id in others.into_iter().rev() {
                self.push_runnable_task_front(id);
            }
            if matching.is_empty() {
                return ran;
            }
            ran = true;
            for id in matching {
                self.step_stage_task(id);
            }
        }
    }

    /// Run the ordered scheduler while a task waits on a descriptor; return whether a task ran.
    pub(crate) fn pump_runnable_tasks(&mut self) -> bool {
        self.run_scheduler(None)
    }

    /// Advance one stage task by one step; return whether the task finished.
    pub(crate) fn step_stage_task(&mut self, task_id: TaskId) -> bool {
        if self
            .task(task_id)
            .is_some_and(|task| task.lifecycle() == TaskLifecycle::Finished)
        {
            // `exec`, `exit` or `return` in the task finished its evaluation; complete the stage
            // with the status that evaluation recorded.
            let status = self
                .task(task_id)
                .and_then(|task| task.completion_status())
                .unwrap_or_else(|| self.last_status());
            let previous_task = self.current_task_id();
            self.finish_stage_task(task_id, Some(status), previous_task);
            return true;
        }
        let Some(stage_task) = self.task(task_id).and_then(|task| task.stage()) else {
            return false;
        };
        let source = stage_task.parsed_source.clone();
        let job_id = stage_task.job;
        let variable_assignments = stage_task.variable_assignments.clone();
        let builtin_stage = self
            .job_with_internal_id(job_id)
            .and_then(|job| {
                job.processes()
                    .iter()
                    .find(|process| process.task_id.get() == Some(&task_id))
                    .map(|process| process.evaluates_builtin())
            })
            .unwrap_or(false);
        let Some(mut frames) = self.take_task_frames(task_id) else {
            return false;
        };
        let frames_empty = frames.is_empty();

        let previous_task = self.current_task_id();
        let operation_depth = self.task(task_id).map_or(0, |task| task.operation_count());
        self.set_current_task(task_id);
        if let Some(task) = self.task_mut(task_id) {
            let _ = task.transition_lifecycle_to(TaskLifecycle::Running);
        }
        if self
            .task(task_id)
            .is_some_and(|task| task.assignment_block().is_none())
            && !variable_assignments.is_empty()
        {
            let assignment_block = push_assignment_block(self, &variable_assignments);
            if let Some(block) = assignment_block
                && let Some(task) = self.task_mut(task_id)
            {
                task.set_assignment_block(block);
            }
        }

        if frames.is_empty() && self.has_pending_event(task_id) {
            // A task with no frame to step evaluates a queued event in a native call: its stage's
            // own work happens next, and no frame boundary runs the handler.
            event::fire_pending_events(self);
        }

        if frames_empty && let Some(finished) = self.deliver_pending_stage(task_id, previous_task) {
            // The stage completed before the task stopped; this resumption is its remainder.
            return finished;
        }

        if frames_empty && self.task(task_id).is_some_and(|task| task.has_operation()) {
            // The operation belongs to the task's own stage, not to a nested stage frame.
            return self.step_task_operation(task_id, previous_task);
        }

        if builtin_stage && frames.is_empty() {
            let job = self
                .job_with_internal_id(job_id)
                .expect("the job of a builtin stage task is recorded");
            let process = job
                .processes()
                .iter()
                .find(|process| process.task_id.get() == Some(&task_id))
                .expect("the builtin stage records its process");
            let (context, _) = self.current_task_evaluation_context();
            let io_chain = self.evaluation_chain(&context);
            let (status, transfers) = exec_builtin_process_for_task(self, &job, process, &io_chain);
            let status = if status.is_empty() {
                None
            } else {
                Some(status.status_value())
            };
            if self.has_pending_event(task_id) {
                // The builtin's events have no frame boundary to run at: the stage completes next.
                event::fire_pending_events(self);
            }
            if let Some(eval) = self.take_pending_eval() {
                debug_assert!(
                    transfers.is_empty(),
                    "a builtin that starts an eval source writes no captured output"
                );
                if matches!(&eval.kind, EvalKind::Source { .. }) {
                    let exec_count = self.libdata().exec_count;
                    if let Some(task) = self.task_mut(task_id) {
                        task.set_eval_source_exec_count(exec_count);
                    }
                }
                frames.push(Frame::Eval(eval));
            } else {
                if self
                    .task(task_id)
                    .is_some_and(|task| task.operation_count() > operation_depth)
                {
                    debug_assert!(
                        transfers.is_empty(),
                        "a builtin that starts an operation writes no captured output"
                    );
                    return self.step_task_operation(task_id, previous_task);
                }
                if transfers.is_empty() {
                    if self
                        .task(task_id)
                        .is_some_and(|task| task.has_suspension_request())
                    {
                        return self.suspend_stage_task(task_id, previous_task);
                    }
                    self.finish_stage_task(task_id, status, previous_task);
                    return true;
                }
                if let Some(task) = self.task_mut(task_id) {
                    task.set_operation(StageOperation::Write(TaskWriteOperation {
                        transfers,
                        current: 0,
                        status,
                    }));
                }
                return self.step_task_operation(task_id, previous_task);
            }
        }

        let (task_block_io, task_job_group) = self
            .task(task_id)
            .map(|task| (task.block_io().clone(), task.job_group().cloned()))
            .expect("the stepped task is recorded");
        if std::env::var_os("FISH_TASK_DEBUG").is_some() {
            eprintln!(
                "DBG step task={task_id:?} block_io={task_block_io:?} frames={}",
                frames.iter().count()
            );
            for frame in frames.iter() {
                match frame {
                    Frame::Job(job) => eprintln!("DBG   job frame block_io={:?}", job.block_io),
                    Frame::Populate(populate) => {
                        eprintln!("DBG   populate frame block_io={:?}", populate.block_io);
                    }
                    Frame::Stage(stage) => eprintln!(
                        "DBG   stage frame block_io_before={:?} chain={:?}",
                        stage.block_io_before, stage.stage.chain
                    ),
                    Frame::Eval(eval) => {
                        if let EvalKind::NotFound { io_before, .. } = &eval.kind {
                            eprintln!("DBG   eval frame io_before={:?}", io_before);
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut execution_ctx = ExecutionContext::new(source, task_block_io);
        execution_ctx.job_group = task_job_group;
        let outcome = {
            let mut op_ctx = self.context();
            execution_ctx.evaluate_frame_stack(&mut op_ctx, &mut frames)
        };

        match outcome {
            EvalOutcome::Blocked(reason) => {
                self.record_task_evaluation_context(task_id, &execution_ctx);
                if let Some(task) = self.task_mut(task_id) {
                    *task.frames_mut() = frames;
                    let _ = task.transition_lifecycle_to(TaskLifecycle::Blocked);
                }
                self.set_current_task(previous_task);
                self.register_blocked(task_id, reason);
                false
            }
            EvalOutcome::Suspended => {
                self.record_task_evaluation_context(task_id, &execution_ctx);
                if let Some(cursor) = self.task_mut(task_id).and_then(Task::take_cursor_eval) {
                    // The source's suspension is the task's next continuation; the continuation the
                    // cursor peeked is consumed, and the source continues into the retained frames
                    // when it next completes.
                    let _ = cursor.take_continuation();
                    for frame in frames.iter_mut().rev() {
                        if let Frame::Eval(eval_frame) = frame
                            && let EvalKind::Cursor { resumed } = &mut eval_frame.kind
                        {
                            *resumed = true;
                            break;
                        }
                    }
                }
                let suspension = self
                    .task_mut(task_id)
                    .and_then(|task| task.take_suspension_request())
                    .expect("a suspended task records the suspension it requested");
                self.suspend_task(task_id, &suspension, frames);
                self.set_current_task(previous_task);
                false
            }
            EvalOutcome::Stopped => {
                self.record_task_evaluation_context(task_id, &execution_ctx);
                if let Some(task) = self.task_mut(task_id) {
                    task.take_cursor_eval();
                    *task.frames_mut() = frames;
                    let _ = task.transition_lifecycle_to(TaskLifecycle::Suspended);
                }
                self.set_current_task(previous_task);
                false
            }
            EvalOutcome::Completed(reason) => {
                if reason == EndExecutionReason::Ok
                    && let Some(prev_exec_count) = self
                        .task_mut(task_id)
                        .and_then(Task::take_eval_source_exec_count)
                    && self.libdata().exec_count == prev_exec_count
                {
                    self.set_last_statuses(Statuses::just(STATUS_CMD_OK));
                }
                let status = self
                    .task(task_id)
                    .and_then(|task| task.completion_status())
                    .unwrap_or_else(|| self.last_status());
                // Control flow ends the task, not the tasks that run after it.
                {
                    let libdata = self.libdata_mut();
                    libdata.returning = false;
                    libdata.loop_status = LoopStatus::Normals;
                }
                if let Some(finished) = self.deliver_pending_stage(task_id, previous_task) {
                    // The stage completed before the task stopped; the evaluation this resumption
                    // inserted ran first, and this step is the delivery and completion.
                    return finished;
                }
                self.set_current_task(previous_task);
                self.finish_stage_task(task_id, Some(status), previous_task);
                true
            }
        }
    }

    /// Advance the blocking operation of the stage task `task_id`; return whether it finished.
    fn step_task_operation(&mut self, task_id: TaskId, previous_task: TaskId) -> bool {
        if std::env::var_os("FISH_TASK_DEBUG").is_some() {
            eprintln!(
                "DBG step operation task={task_id:?} operations={:?}",
                self.task(task_id).map(|task| task.operation_count())
            );
        }
        match step_stage_operation(self) {
            OperationStep::Done(status) => {
                if self
                    .task(task_id)
                    .is_some_and(|task| task.has_suspension_request())
                {
                    return self.suspend_stage_task(task_id, previous_task);
                }
                self.finish_stage_task(task_id, status, previous_task);
                true
            }
            OperationStep::Blocked(reason) => {
                if let Some(task) = self.task_mut(task_id) {
                    let _ = task.transition_lifecycle_to(TaskLifecycle::Blocked);
                }
                self.set_current_task(previous_task);
                self.register_blocked(task_id, reason);
                false
            }
            OperationStep::Next(_) | OperationStep::Continue => {
                unreachable!("the operation dispatcher runs the operation to a step")
            }
        }
    }

    /// Advance a resumed stage's value delivery; the words are a result, not a status.
    fn step_delivery_operation(&mut self, task_id: TaskId, previous_task: TaskId) -> bool {
        match step_stage_operation(self) {
            OperationStep::Done(_) => {
                self.finish_stage_task(task_id, None, previous_task);
                true
            }
            OperationStep::Blocked(reason) => {
                if let Some(task) = self.task_mut(task_id) {
                    let _ = task.transition_lifecycle_to(TaskLifecycle::Blocked);
                }
                self.set_current_task(previous_task);
                self.register_blocked(task_id, reason);
                false
            }
            OperationStep::Next(_) | OperationStep::Continue => {
                unreachable!("the operation dispatcher runs the operation to a step")
            }
        }
    }

    /// Deliver the result of a stage that completed before the task stopped, and finish the stage.
    ///
    /// The words are those the continuing resumption recorded, after any evaluation the resumption
    /// inserted before them; the stage keeps the status it recorded at suspension.
    fn deliver_pending_stage(&mut self, task_id: TaskId, previous_task: TaskId) -> Option<bool> {
        let pipeline_result_destination = self
            .task_mut(task_id)
            .and_then(Task::take_pending_stage_delivery)?;
        let values = self
            .task_mut(task_id)
            .and_then(|task| task.take_delivered_values())
            .unwrap_or_default();
        let transfers =
            crate::exec::delivered_value_transfers(&values, &pipeline_result_destination);
        if transfers.is_empty() {
            self.finish_stage_task(task_id, None, previous_task);
            return Some(true);
        }
        if let Some(task) = self.task_mut(task_id) {
            task.set_operation(StageOperation::Write(TaskWriteOperation {
                transfers,
                current: 0,
                status: None,
            }));
        }
        self.set_current_task(task_id);
        Some(self.step_delivery_operation(task_id, previous_task))
    }

    /// Suspend the stage task `task_id`, retaining the continuation of its evaluation.
    fn suspend_stage_task(&mut self, task_id: TaskId, previous_task: TaskId) -> bool {
        if std::env::var_os("FISH_TASK_DEBUG").is_some() {
            eprintln!(
                "DBG suspend stage task={task_id:?} block_io={:?} frames={}",
                self.task(task_id).map(|task| task.block_io()),
                self.task(task_id)
                    .map_or(0, |task| task.frames().iter().count())
            );
        }
        let suspension = self
            .task_mut(task_id)
            .and_then(|task| task.take_suspension_request())
            .expect("a suspended task records the suspension it requested");
        let frames = self
            .take_task_frames(task_id)
            .expect("the suspended task records its frames");
        let pipeline_result_destination = self
            .task(task_id)
            .and_then(|task| task.stage())
            .map(|stage| stage.pipeline_result_destination.clone());
        if let Some(pipeline_result_destination) = pipeline_result_destination
            && let Some(task) = self.task_mut(task_id)
        {
            // The builtin stage ran to its suspension point: the resumption's remainder is the
            // delivery of its result, after any evaluation the resumption inserts, and the stage's
            // completion.
            task.set_pending_stage_delivery(pipeline_result_destination);
        }
        self.suspend_task(task_id, &suspension, frames);
        self.set_current_task(previous_task);
        false
    }

    /// Finish a stage task, recording the status of `stage` when it has one.
    fn finish_stage_task(&mut self, task_id: TaskId, status: Option<c_int>, previous_task: TaskId) {
        if let Some(task) = self.task_mut(task_id) {
            let _ = task.transition_lifecycle_to(TaskLifecycle::Finished);
        }
        self.set_current_task(task_id);
        let assignment_block = self
            .task_mut(task_id)
            .and_then(|task| task.take_assignment_block());
        pop_assignment_block(self, assignment_block);
        self.set_current_task(previous_task);
        let Some(stage) = self.task_mut(task_id).and_then(|task| task.take_stage()) else {
            return;
        };
        self.complete_stage(task_id, stage, status);
        let _ = self.remove_task(task_id);
    }

    /// Record the completion of the stage `stage` with `status`.
    fn complete_stage(&mut self, task_id: TaskId, stage: StageTask, status: Option<c_int>) {
        let Some(job) = self.job_with_internal_id(stage.job) else {
            return;
        };
        let Some(process) = job
            .processes()
            .iter()
            .find(|process| process.task_id.get() == Some(&task_id))
        else {
            return;
        };

        if let Some(status) = status {
            process.status.set(ProcStatus::from_exit_code(status));
        }

        // A task stage produces no buffered output, so its completion only records the status.
        run_internal_process_or_short_circuit(self, &job, process, vec![], vec![], &IoChain::new());
    }
}
