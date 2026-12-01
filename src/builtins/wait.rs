//! Implementation of the `wait` builtin.
//!
//! `wait` records the events it observes in the task's evaluation state and lets the evaluator step
//! the observation, so only the waiting task blocks: a job completing or reaching a suspension
//! point, a child process completing, or the task a suspension retains reaching its next point.
//! The observation writes the identity/status pairs `--emit` produces and ends with the last
//! event's status.

use super::prelude::*;
use crate::err_fmt;
use crate::exec::StageOperation;
use crate::parser::{JobControlResolution, JobControlTarget, job_id_from_spec};
use crate::proc::{InternalJobId, Job, Pid, SuspensionHandle, proc_clean_jobs};
use crate::wait_handle::WaitHandleRef;
use crate::wait_operation::{TaskWaitOperation, WaitEmit, WaitObservation};
use std::rc::Rc;

/// Return true if `wait` observes a job without operands.
///
/// A stopped job and a job whose tasks are all suspended wait for a job-control operation rather
/// than for completion, so neither is awaited.
fn can_wait_on_job(parser: &Parser, j: &Job) -> bool {
    j.is_constructed() && !j.is_foreground() && !j.is_stopped() && !parser.job_is_suspended(j)
}

/// Return true if a wait handle matches a pid or a process name.
fn wait_handle_matches(query: WaitHandleQuery, wh: &WaitHandleRef) -> bool {
    match query {
        WaitHandleQuery::Pid(pid) => wh.pid == pid,
        WaitHandleQuery::ProcName(proc_name) => proc_name == wh.base_name,
    }
}

/// Return true if all chars are numeric.
fn iswnumeric(s: &wstr) -> bool {
    s.chars().all(|c| c.is_ascii_digit())
}

#[derive(Copy, Clone)]
enum WaitHandleQuery<'a> {
    Pid(Pid),
    ProcName(&'a wstr),
}

/// Walk the list of jobs, looking for a process with the given pid or proc name.
/// Append all matching wait handles to `handles`.
/// Return true if we found a matching job (even if not waitable), false if not.
fn find_wait_handles(
    query: WaitHandleQuery<'_>,
    parser: &mut Parser,
    handles: &mut Vec<WaitHandleRef>,
) -> bool {
    // Has a job already completed?
    let mut matched = false;
    let wait_handles: &mut crate::wait_handle::WaitHandleStore = parser.mut_wait_handles();
    match query {
        WaitHandleQuery::Pid(pid) => {
            if let Some(wh) = wait_handles.get_by_pid(pid) {
                handles.push(wh);
                matched = true;
            }
        }
        _ => {
            for wh in wait_handles.iter() {
                if wait_handle_matches(query, wh) {
                    handles.push(wh.clone());
                    matched = true;
                }
            }
        }
    }

    // Is there a running job match?
    for j in parser.jobs() {
        if parser.job_contains_calling_task(j) {
            continue;
        }
        // We want to set 'matched' to true if we could have matched, even if the job was stopped.
        let provide_handle = can_wait_on_job(parser, j);
        let internal_job_id = j.internal_job_id;
        for proc in j.processes().iter() {
            let Some(wh) = proc.make_wait_handle(internal_job_id) else {
                continue;
            };
            if wait_handle_matches(query, &wh) {
                matched = true;
                if provide_handle {
                    handles.push(wh);
                }
            }
        }
    }
    matched
}

/// Resolve one operand that names a single event, or diagnose why it names none.
fn operand_observation(
    parser: &Parser,
    streams: &mut IoStreams,
    cmd: &wstr,
    item: &wstr,
) -> Result<Option<WaitObservation>, ErrorCode> {
    if let Some(handle) = SuspensionHandle::parse(item) {
        return match parser.resolve_job_control_operand(item) {
            JobControlResolution::Target(JobControlTarget::Suspension(record)) => {
                if let Some(job) = parser.job_of_suspension(&record)
                    && parser.job_contains_calling_task(&job)
                {
                    err_fmt!("%s: the calling task's own job", item)
                        .cmd(cmd)
                        .finish(streams);
                    return Err(STATUS_INVALID_ARGS);
                }
                Ok(Some(WaitObservation::Suspension { handle, record }))
            }
            JobControlResolution::Consumed => {
                err_fmt!("%s: the suspension is consumed", item)
                    .cmd(cmd)
                    .finish(streams);
                Err(STATUS_CMD_ERROR)
            }
            JobControlResolution::UnknownHandle => {
                err_fmt!("%s denotes no suspension", item)
                    .cmd(cmd)
                    .finish(streams);
                Err(STATUS_INVALID_ARGS)
            }
            _ => unreachable!("a suspension handle is not a job spec"),
        };
    }
    if item.char_at(0) == '%' {
        if let Some(job) = parser.job_from_job_spec(item) {
            if parser.job_contains_calling_task(&job) {
                err_fmt!("%s: the calling task's own job", item)
                    .cmd(cmd)
                    .finish(streams);
                return Err(STATUS_INVALID_ARGS);
            }
            return Ok(Some(WaitObservation::Job(job)));
        }
        let completion = job_id_from_spec(item).and_then(|job_id| {
            parser
                .task_job_completions()
                .iter()
                .find(|completion| completion.job_id == job_id)
                .copied()
        });
        return match completion {
            Some(completion) => Ok(Some(WaitObservation::JobCompletion(completion))),
            None => {
                err_fmt!("No suitable job: %s", item)
                    .cmd(cmd)
                    .finish(streams);
                Err(STATUS_INVALID_ARGS)
            }
        };
    }
    Ok(None)
}

pub fn wait(parser: &mut Parser, streams: &mut IoStreams, argv: &mut [&wstr]) -> BuiltinResult {
    let cmd = argv[0];
    let argc = argv.len();
    let mut any_flag = false;
    let mut emit = false;
    let mut print_help = false;
    let print_hints = false;

    let shortopts: &wstr = L!("nh");
    let longopts: &[WOption] = &[
        wopt(L!("any"), ArgType::NoArgument, 'n'),
        wopt(L!("emit"), ArgType::NoArgument, NON_OPTION_CHAR),
        wopt(L!("help"), ArgType::NoArgument, 'h'),
    ];

    // The single-dash form is not an option of this command: the short-option space carries no
    // meaning, so a cluster that names the long option is unknown.
    for arg in &argv[1..] {
        if &**arg == "--" {
            break;
        }
        if arg.char_at(0) == '-' && arg.char_at(1) != '-' && arg.chars().any(|c| c == 'e') {
            builtin_unknown_option(parser, streams, cmd, arg, print_hints);
            return Err(STATUS_INVALID_ARGS);
        }
    }

    let mut w = WGetopter::new(shortopts, longopts, argv);
    while let Some(c) = w.next_opt() {
        match c {
            'n' => {
                any_flag = true;
            }
            NON_OPTION_CHAR => {
                emit = true;
            }
            'h' => {
                print_help = true;
            }
            ':' => {
                builtin_missing_argument(
                    parser,
                    streams,
                    cmd,
                    None,
                    argv[w.wopt_index - 1],
                    print_hints,
                );
                return Err(STATUS_INVALID_ARGS);
            }
            ';' => {
                builtin_unexpected_argument(
                    parser,
                    streams,
                    cmd,
                    argv[w.wopt_index - 1],
                    print_hints,
                );
                return Err(STATUS_INVALID_ARGS);
            }
            '?' => {
                builtin_unknown_option(parser, streams, cmd, argv[w.wopt_index - 1], print_hints);
                return Err(STATUS_INVALID_ARGS);
            }
            _ => {
                panic!("unexpected retval from wgeopter.next()");
            }
        }
    }

    if print_help {
        builtin_print_help(parser, streams, cmd);
        return Ok(SUCCESS);
    }

    let mut observations: Vec<WaitObservation> = Vec::new();

    // Collect the jobs and processes that already completed, so their events are recorded before
    // the operation begins observing.
    proc_clean_jobs(parser);

    if w.wopt_index == argc {
        // Completed task-only jobs were recorded before their entries were removed; a wait
        // observes them in completion order, then the still-running jobs.
        for completion in parser.task_job_completions() {
            observations.push(WaitObservation::JobCompletion(*completion));
        }
        // No operands: observe every waitable background job other than the job of the calling
        // task. A job whose task stage is the calling task cannot complete while that task waits.
        for job in parser.jobs() {
            if !job.flags().is_group_root
                || !can_wait_on_job(parser, job)
                || parser.job_contains_calling_task(job)
            {
                continue;
            }
            observations.push(WaitObservation::Job(Rc::clone(job)));
        }
        // A child whose job entry is already collected is not observed again by a wait without
        // operands; its status was collected with the job.
        let target_jobs: Vec<InternalJobId> = observations
            .iter()
            .filter_map(|observation| match observation {
                WaitObservation::Job(job) => Some(job.internal_job_id),
                WaitObservation::Process(_)
                | WaitObservation::JobCompletion(_)
                | WaitObservation::Suspension { .. } => None,
            })
            .collect();
        for handle in parser.wait_handles().get_list() {
            if !target_jobs.contains(&handle.internal_job_id) {
                parser.mut_wait_handles().remove(&handle);
            }
        }
        if observations.is_empty() {
            return Ok(SUCCESS);
        }
        return start_wait(parser, streams, observations, any_flag, emit);
    }

    let optind = w.wopt_index;
    for item in &argv[optind..argc] {
        match operand_observation(parser, streams, cmd, item) {
            Ok(Some(observation)) => {
                observations.push(observation);
                continue;
            }
            Ok(None) => (),
            Err(code) => return Err(code),
        }
        if iswnumeric(item) {
            let Ok(pid) = parse_pid(streams, cmd, item) else {
                continue;
            };
            let mut handles = Vec::new();
            if !find_wait_handles(WaitHandleQuery::Pid(pid), parser, &mut handles) {
                err_fmt!("Could not find a job with process ID '%d'", pid)
                    .cmd(cmd)
                    .finish(streams);
                return Err(STATUS_INVALID_ARGS);
            }
            observations.extend(handles.into_iter().map(WaitObservation::Process));
        } else {
            // Argument is a process name.
            let mut handles = Vec::new();
            if !find_wait_handles(WaitHandleQuery::ProcName(item), parser, &mut handles) {
                err_fmt!("Could not find child processes with the name '%s'", item)
                    .cmd(cmd)
                    .finish(streams);
                return Err(STATUS_INVALID_ARGS);
            }
            observations.extend(handles.into_iter().map(WaitObservation::Process));
        }
    }
    if observations.is_empty() {
        return Err(STATUS_INVALID_ARGS);
    }
    start_wait(parser, streams, observations, any_flag, emit)
}

/// Record the observation in the task and let the evaluator step it.
fn start_wait(
    parser: &mut Parser,
    streams: &mut IoStreams,
    observations: Vec<WaitObservation>,
    any_flag: bool,
    emit: bool,
) -> BuiltinResult {
    let emit = if emit {
        WaitEmit::new(streams.io_chain)
    } else {
        WaitEmit::Discard
    };
    let operation = TaskWaitOperation::new(observations, any_flag, emit);
    parser.set_task_operation(
        parser.current_task_id(),
        StageOperation::Wait(Box::new(operation)),
    );
    Ok(SUCCESS)
}
