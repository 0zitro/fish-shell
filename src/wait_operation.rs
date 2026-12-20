//! The observation a `wait` operation performs while the waiting task is blocked.
//!
//! A `wait` does not run its observations to completion inside the builtin: it records what to
//! observe in the task's evaluation state and the evaluator steps the observation whenever the task
//! runs. Each observation is one event: a job completing or reaching a suspension point, a child
//! process completing, or a suspension's task reaching a suspension point, with the identity and
//! status the event writes under `--emit`.

use crate::builtins::{STATUS_CMD_ERROR, STATUS_CMD_OK};
use crate::byte_transfer::{
    ByteTransfer, TransferFailure, TransferSink, TransferStep, TransferWait,
};
use crate::descriptor::DescriptorScope;
use crate::exec::CaptureDestination;
use crate::exec::captured_destinations;
use crate::io::{BufferedOutputStream, OutputStream};
use crate::parser::Parser;
use crate::prelude::*;
use crate::proc::{Job, SuspensionHandle, SuspensionRecord};
use crate::task::{DescriptorWait, TaskId, TaskLifecycle, WaitCondition, WaitReason};
use crate::wait_handle::{TaskJobCompletion, WaitHandleRef};
use fish_widestring::wcs2bytes;
use libc::{SIGPIPE, c_int};
use std::os::fd::RawFd;
use std::rc::Rc;
use std::sync::Arc;

/// One event a `wait` observes.
pub(crate) enum WaitObservation {
    /// The job `%N` completes or reaches a task suspension point.
    Job(Rc<Job>),
    /// The child process a wait handle records completes.
    Process(WaitHandleRef),
    /// A completed task-only job whose entry was already collected.
    JobCompletion(TaskJobCompletion),
    /// The task a suspension retains reaches a suspension point or completes.
    Suspension {
        handle: SuspensionHandle,
        record: Arc<SuspensionRecord>,
    },
}

impl WaitObservation {
    /// Return the identity the event writes with `--emit`.
    fn identity(&self) -> WString {
        match self {
            WaitObservation::Job(job) => {
                let mut identity = WString::from(L!("%"));
                identity.push_utfstr(&job.job_id().as_num().to_wstring());
                identity
            }
            WaitObservation::Process(handle) => handle.pid.to_wstring(),
            WaitObservation::JobCompletion(completion) => {
                let mut identity = WString::from(L!("%"));
                identity.push_utfstr(&completion.job_id.to_wstring());
                identity
            }
            WaitObservation::Suspension { handle, .. } => handle.to_wstring(),
        }
    }

    /// Return the event's status when it has happened, or `None` while it has not.
    fn status(&self, parser: &Parser) -> Option<c_int> {
        match self {
            WaitObservation::Job(job) => {
                if parser.job_is_suspended(job) {
                    return parser.job_suspended_status(job);
                }
                job.is_completed()
                    .then(|| job.statuses().map_or(0, |statuses| statuses.status))
            }
            WaitObservation::Process(handle) => handle.status(),
            WaitObservation::JobCompletion(completion) => Some(completion.status),
            WaitObservation::Suspension { record, .. } => suspension_status(parser, record),
        }
    }

    /// Return the conditions on which the event happens.
    fn wait_conditions(&self, parser: &Parser) -> Vec<WaitCondition> {
        match self {
            WaitObservation::Job(job) => vec![WaitCondition::JobPoint(job.internal_job_id)],
            WaitObservation::Process(handle) => vec![WaitCondition::Child(handle.pid)],
            WaitObservation::JobCompletion(_) => Vec::new(),
            WaitObservation::Suspension { record, .. } => suspension_conditions(parser, record),
        }
    }

    /// Stop recording what the observed event consumes.
    fn forget_seen(&self, parser: &mut Parser) {
        match self {
            WaitObservation::Job(job) => {
                for process in job.external_procs() {
                    if let Some(pid) = process.pid() {
                        parser.mut_wait_handles().remove_by_pid(pid);
                    }
                }
                parser.remove_task_job_completion(job.internal_job_id);
                if job.is_completed() {
                    // A completion observed before the cleanup recorded it must not be recorded
                    // again; a suspension point leaves the eventual completion to a later wait.
                    parser.mark_job_status_collected(job.internal_job_id);
                }
            }
            WaitObservation::Process(handle) => {
                parser.mut_wait_handles().remove(handle);
            }
            WaitObservation::JobCompletion(completion) => {
                parser.remove_task_job_completion(completion.internal_job_id);
            }
            WaitObservation::Suspension { .. } => (),
        }
    }
}

/// Return the status of a suspension's task at a suspension point, or at completion.
///
/// A task suspension names the retained evaluation directly. A descriptor-only record names the
/// job whose stages produce or consume its descriptors; its event is the first of those stages
/// reaching a point. A record with no live task or producing job reports 0.
fn suspension_status(parser: &Parser, record: &SuspensionRecord) -> Option<c_int> {
    if let Some(task_id) = record.identity_task().or(record.continuation_task()) {
        return match parser.task_lifecycle_of(task_id) {
            Some(TaskLifecycle::Blocked) | Some(TaskLifecycle::Suspended) => {
                Some(parser.task_point_status(task_id).unwrap_or(0))
            }
            Some(TaskLifecycle::Finished) | None => {
                Some(finished_task_status(parser, record, task_id))
            }
            Some(TaskLifecycle::Runnable) | Some(TaskLifecycle::Running) => None,
        };
    }
    let Some(job) = parser.job_of_suspension(record) else {
        return Some(completed_suspension_status(parser, record));
    };
    if parser.job_is_suspended(&job) {
        return parser.job_suspended_status(&job);
    }
    if job.is_completed() {
        return Some(job.statuses().map_or(0, |statuses| statuses.status));
    }
    for process in job.processes() {
        let Some(task_id) = process.task_id.get() else {
            continue;
        };
        match parser.task_lifecycle_of(*task_id) {
            Some(TaskLifecycle::Blocked) | Some(TaskLifecycle::Suspended) => {
                return Some(parser.task_point_status(*task_id).unwrap_or(0));
            }
            Some(TaskLifecycle::Finished) | None => return Some(process.status().status_value()),
            Some(TaskLifecycle::Runnable) | Some(TaskLifecycle::Running) => (),
        }
    }
    None
}

/// Return the status of a suspended task that finished.
fn finished_task_status(parser: &Parser, record: &SuspensionRecord, task_id: TaskId) -> c_int {
    if let Some(job) = record.job()
        && let Some(status) = parser.task_stage_status(job, task_id)
    {
        return status;
    }
    completed_suspension_status(parser, record)
}

/// Return the status a suspension reports when its task or producing job is gone.
fn completed_suspension_status(parser: &Parser, record: &SuspensionRecord) -> c_int {
    if let Some(job) = parser.job_of_suspension(record)
        && job.is_completed()
        && let Some(statuses) = job.statuses()
    {
        return statuses.status;
    }
    if let Some(job_id) = record.job()
        && let Some(completion) = parser
            .task_job_completions()
            .iter()
            .find(|completion| completion.internal_job_id == job_id)
    {
        return completion.status;
    }
    0
}

/// Return the conditions on which a suspension's event happens.
fn suspension_conditions(parser: &Parser, record: &SuspensionRecord) -> Vec<WaitCondition> {
    if record.identity_task().is_some() {
        return match record.job() {
            Some(job_id) => vec![WaitCondition::JobPoint(job_id)],
            None => Vec::new(),
        };
    }
    if let Some(task_id) = record.continuation_task() {
        return vec![WaitCondition::TaskPoint(task_id)];
    }
    let Some(job_id) = record.job() else {
        return Vec::new();
    };
    let mut conditions = vec![WaitCondition::JobPoint(job_id)];
    if let Some(job) = parser.job_with_internal_id(job_id) {
        for process in job.processes() {
            if let Some(task_id) = process.task_id.get() {
                conditions.push(WaitCondition::TaskPoint(*task_id));
            }
        }
    }
    conditions
}

/// Where a wait operation writes the records `--emit` produces.
pub(crate) enum WaitEmit {
    /// The command discards its output.
    Discard,
    /// An in-process destination, written as each event happens.
    Stream(OutputStream),
    /// A descriptor, written through a transfer so a full pipe blocks only the waiting task.
    Descriptor {
        fd: RawFd,
        pending: Vec<u8>,
        transfer: Option<ByteTransfer>,
    },
}

impl WaitEmit {
    /// Return the destination the stage's standard output has.
    pub(crate) fn new(descriptors: &DescriptorScope) -> WaitEmit {
        let [_, destination, _] = captured_destinations(descriptors);
        match destination {
            CaptureDestination::Descriptor(fd) => WaitEmit::Descriptor {
                fd,
                pending: Vec::new(),
                transfer: None,
            },
            CaptureDestination::Buffer(buffer) => {
                WaitEmit::Stream(OutputStream::Buffered(BufferedOutputStream::new(buffer)))
            }
            CaptureDestination::Discard => WaitEmit::Discard,
        }
    }
}

/// Why the wait's emission could not complete.
enum WaitFlush {
    /// The destination has no space; the task waits for it.
    Blocked(TransferWait),
    /// The destination reported a failure status.
    Failed(c_int),
}

impl WaitEmit {
    /// Append one event record, returning the failure status when the write cannot take it.
    fn append(&mut self, record: &wstr) -> Result<(), c_int> {
        match self {
            WaitEmit::Discard => Ok(()),
            WaitEmit::Stream(stream) => {
                if stream.append(record) {
                    Ok(())
                } else {
                    Err(STATUS_CMD_ERROR)
                }
            }
            WaitEmit::Descriptor { pending, .. } => {
                pending.extend(wcs2bytes(record));
                Ok(())
            }
        }
    }

    /// Write the records appended so far, returning a wait or a failure.
    fn flush(&mut self) -> Result<(), WaitFlush> {
        let WaitEmit::Descriptor {
            fd,
            pending,
            transfer,
        } = self
        else {
            if let WaitEmit::Stream(stream) = self {
                let status = stream.flush_and_check_error();
                if status != STATUS_CMD_OK {
                    return Err(WaitFlush::Failed(status));
                }
            }
            return Ok(());
        };
        if transfer.is_none() && !pending.is_empty() {
            let bytes = Arc::new(std::mem::take(pending));
            *transfer = Some(ByteTransfer::memory(bytes, TransferSink::Descriptor(*fd)));
        }
        let Some(current) = transfer else {
            return Ok(());
        };
        match current.step() {
            TransferStep::Complete => {
                *transfer = None;
                Ok(())
            }
            TransferStep::Wait(wait) => Err(WaitFlush::Blocked(wait)),
            TransferStep::Failed(failure) => {
                *transfer = None;
                Err(WaitFlush::Failed(write_failure_status(failure)))
            }
        }
    }
}

/// Return the status a failed record write ends the wait with.
fn write_failure_status(failure: TransferFailure) -> c_int {
    match failure {
        TransferFailure::Descriptor(errno) => {
            if errno == libc::EPIPE {
                128 + SIGPIPE
            } else {
                crate::wutil::perror_nix("write", nix::errno::Errno::from_raw(errno));
                1
            }
        }
        TransferFailure::Refused => 1,
    }
}

/// How one step of a wait operation ended.
pub(crate) enum WaitOperationStep {
    /// Every observed event happened; the value is the wait's status.
    Done(c_int),
    /// The task waits for one of the conditions.
    Blocked(WaitReason),
}

/// The events a `wait` observes and the records it writes.
pub(crate) struct TaskWaitOperation {
    observations: Vec<WaitObservation>,
    observed: Vec<bool>,
    /// The status of the last observed event.
    last_status: c_int,
    /// Whether the first observed event ends the wait.
    any: bool,
    emit: WaitEmit,
}

impl TaskWaitOperation {
    /// Record the observations a wait performs.
    pub(crate) fn new(observations: Vec<WaitObservation>, any: bool, emit: WaitEmit) -> Self {
        let observed = vec![false; observations.len()];
        TaskWaitOperation {
            observations,
            observed,
            last_status: 0,
            any,
            emit,
        }
    }

    /// Observe the events that have happened and wait for the others.
    pub(crate) fn step(&mut self, parser: &mut Parser) -> WaitOperationStep {
        if let Err(flush) = self.emit.flush() {
            return flush_outcome(flush);
        }

        for index in 0..self.observations.len() {
            if self.observed[index] {
                continue;
            }
            let Some(status) = self.observations[index].status(parser) else {
                continue;
            };
            self.observed[index] = true;
            self.last_status = status;
            let mut record = self.observations[index].identity();
            record.push('\n');
            record.push_utfstr(&status.to_wstring());
            record.push('\n');
            if let Err(status) = self.emit.append(&record) {
                return WaitOperationStep::Done(status);
            }
            self.observations[index].forget_seen(parser);
            if self.any {
                return self.finish();
            }
        }

        if self.observed.iter().all(|observed| *observed) {
            return self.finish();
        }

        let mut conditions = Vec::new();
        for (observation, observed) in self.observations.iter().zip(&self.observed) {
            if !observed {
                conditions.extend(observation.wait_conditions(parser));
            }
        }
        if conditions.is_empty() {
            unreachable!("an unobserved event records a condition or reports its status");
        }
        WaitOperationStep::Blocked(WaitReason::composed(conditions))
    }

    /// Write the records observed so far and end the wait.
    fn finish(&mut self) -> WaitOperationStep {
        if let Err(flush) = self.emit.flush() {
            return flush_outcome(flush);
        }
        WaitOperationStep::Done(self.last_status)
    }
}

/// Return the operation step a flush outcome forces.
fn flush_outcome(flush: WaitFlush) -> WaitOperationStep {
    match flush {
        WaitFlush::Blocked(wait) => {
            WaitOperationStep::Blocked(WaitReason::composed(vec![WaitCondition::Descriptor(
                DescriptorWait {
                    fd: wait.fd,
                    readiness: wait.readiness,
                },
            )]))
        }
        WaitFlush::Failed(status) => WaitOperationStep::Done(status),
    }
}
