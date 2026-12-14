//! Detachment by processification.
//!
//! `disown` gives up an evaluation. A process stage simply keeps running; a retained task
//! continuation cannot stay in the shell, because the shell would still own the execution state the
//! detachment gives up. It becomes a fish process of its own instead: the fork copies the address
//! space, so the child continues the very frames the parent retained, and neither side serialises
//! anything.
//!
//! The fork's child is a shell, not a program that only execs, so it must be able to run arbitrary
//! evaluator code. That requires a parent whose threads hold no lock the child reaches: a
//! `std::sync::Mutex` held by a thread the child does not inherit stays held forever, and a lock
//! inside the continuation's own state (a capture's buffer, say) cannot be named to a
//! `pthread_atfork` handler. The fork boundary therefore stops the fd monitor and the reader pool,
//! whose workers hold the capture, completion, abbreviation and term-size locks a detached
//! evaluation can take; the history pool needs no stop because the child owns fresh history state
//! and never touches the shell's history object. Reader work is abandoned first by advancing the
//! reader generation the performers cancel on. A worker that cannot stop within the bound makes the
//! boundary unavailable, and the continuation then continues in the shell as a runnable or blocked
//! one does.
//!
//! The child bootstraps the runtime it cannot inherit (the topic monitor, the universal notifier,
//! the thread pools), keeps only the evaluation closure it carries, drops every record that names
//! the parent's workloads, and evaluates the closure's tasks as its own. The parent keeps the
//! evaluation's in-flight children: it reaps them and reports each status on a channel, because a
//! forked process cannot wait for its siblings. The created process is the parent's join: it has a
//! wait handle from the fork, and the reaper completes it.

use crate::common::get_program_name;
use crate::env::EnvMode;
use crate::event::{self, Event};
use crate::fds::{make_autoclose_pipes, make_fd_nonblocking};
use crate::fork_exec::postfork::{execute_setpgid, try_execute_fork};
use crate::parse_execution::remove_job;
use crate::parser::{Parser, ParserEnvSetMode};
use crate::prelude::*;
use crate::proc::{
    DisownedOutcome, ForwardSink, Job, Pid, StatusForwarding, get_job_control_mode,
    register_disowned_process, register_disowned_processes, set_interactive_session,
    set_job_control_mode, unmark_login,
};
use crate::signal::{signal_clear_cancel, signal_set_handlers, signal_unblock_all};
use crate::task::{Task, TaskId, TaskLifecycle};
use crate::task_frame::Frame;
use crate::threads::{self, ThreadPool};
use crate::topic_monitor;
use crate::universal_notifier;
use crate::wait_handle::WaitHandle;
use crate::wutil::perror_nix;
use fish_common::exit_without_destructors;
use libc::c_int;
use nix::unistd::getpid;
use std::collections::BTreeSet;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// How long the safe fork boundary waits for the parent's background threads to stop.
///
/// The bound exists because a worker may be inside a long operation; a detachment that cannot reach
/// the boundary within it declines the fork rather than risk a deadlock in the child.
const QUIESCE_BOUND: Duration = Duration::from_secs(2);

/// How a detached evaluation continues.
pub(crate) enum Detachment {
    /// The evaluation continues as a process of its own, created by this shell.
    Process(Pid),
    /// The evaluation continues in this shell, without a job entry.
    ///
    /// This is what a runnable or blocked continuation does, and what a suspended one does when the
    /// safe fork boundary is unavailable.
    Continued,
}

/// The evaluation a disowned entry owns: its tasks and the jobs their frames evaluate, recursively.
///
/// The closure is the ownership boundary between the two processes the fork creates.
struct EvaluationClosure {
    /// Every job the entry's evaluation reaches, the entry itself first.
    jobs: Vec<Rc<Job>>,
    /// Every task the entry's evaluation reaches, live or not.
    tasks: BTreeSet<TaskId>,
}

impl EvaluationClosure {
    /// Return the closure of the entry `entry`.
    fn of(parser: &Parser, entry: &Rc<Job>) -> EvaluationClosure {
        let mut jobs: Vec<Rc<Job>> = Vec::new();
        let mut tasks: BTreeSet<TaskId> = BTreeSet::new();
        let mut pending = vec![Rc::clone(entry)];
        while let Some(job) = pending.pop() {
            if jobs.iter().any(|seen| Rc::ptr_eq(seen, &job)) {
                continue;
            }
            for process in job.processes() {
                let Some(task_id) = process.task_id.get().copied() else {
                    continue;
                };
                if !tasks.insert(task_id) {
                    continue;
                }
                let Some(task) = parser.task(task_id) else {
                    continue;
                };
                for frame in task.frames().iter() {
                    if let Frame::Job(frame) = frame {
                        pending.push(Rc::clone(&frame.job));
                    }
                }
            }
            jobs.push(job);
        }
        EvaluationClosure { jobs, tasks }
    }

    /// Return the processes whose status has not been collected, which the parent reaps.
    fn in_flight_processes(&self) -> Vec<Pid> {
        self.jobs
            .iter()
            .flat_map(|job| job.external_procs())
            .filter(|process| !process.is_completed())
            .filter_map(|process| process.pid())
            .collect()
    }

    /// Return the closure's tasks that are still recorded; those are the carried evaluations.
    fn live_tasks(&self, parser: &Parser) -> BTreeSet<TaskId> {
        self.tasks
            .iter()
            .copied()
            .filter(|id| parser.task(*id).is_some())
            .collect()
    }
}

/// Detach the evaluation of `job`, returning how it continues.
///
/// The entry's evaluation closure is the subject: a closure that retains a task continuation is
/// processified if the safe fork boundary is reachable, and every other closure continues in this
/// shell after its entry leaves the table. The shell's copies of the closure then end before the
/// shell evaluates again, and the created process records the identity the shell hands over.
pub(crate) fn detach(parser: &mut Parser, job: &Rc<Job>) -> Detachment {
    let closure = EvaluationClosure::of(parser, job);
    let roots = closure.live_tasks(parser);
    let retains_continuation = roots.iter().any(|id| parser.task_is_suspended(*id));
    if !retains_continuation {
        register_disowned_processes(parser, job);
        return Detachment::Continued;
    }

    // Only exit statuses are forwarded, so every in-flight process still runs when the child
    // inherits it: a stopped one is continued here, before the fork.
    for carried in closure.in_flight_processes() {
        // SAFETY: `kill(2)` reads its two scalar arguments and reports failure through its result.
        unsafe { libc::kill(carried.get(), libc::SIGCONT) };
    }

    let Ok(ends) = make_autoclose_pipes() else {
        return continue_in_shell(parser, job);
    };
    if !quiesce_for_fork() {
        resume_runtime();
        return continue_in_shell(parser, job);
    }
    // The child allocates before it runs the evaluation, so the fork must run the C library's fork
    // handlers: `try_execute_fork` calls `fork`, not `_Fork`, which skips them.
    let child = match try_execute_fork() {
        Ok(child) => child,
        Err(_) => {
            resume_runtime();
            return continue_in_shell(parser, job);
        }
    };
    if child == 0 {
        run_detached_process(parser, &closure, roots, ends.read, ends.write);
    }

    // The child holds the read end and has closed the write end by now; the shell keeps the write
    // end for as long as a carried process remains to report.
    drop(ends.read);
    let carried = closure.in_flight_processes();
    let sink = ForwardSink::new(ends.write, carried.len());
    for pid in &carried {
        register_disowned_process(parser, *pid, DisownedOutcome::Forward(Rc::clone(&sink)));
    }
    let pid = Pid::new(child);
    let handle = WaitHandle::new_detached(pid, get_program_name().to_owned());
    parser.mut_wait_handles().add(Rc::clone(&handle));
    register_disowned_process(parser, pid, DisownedOutcome::Join(handle));

    // The entries leave the table before any reaping pass can collect their processes: from here the
    // shell reaps them itself and reports each status to the child.
    for closure_job in &closure.jobs {
        remove_job(parser, closure_job);
    }
    resume_runtime();
    parser.discard_evaluation_closure(&roots);
    Detachment::Process(pid)
}

/// Let a detached evaluation continue in this shell, without a job entry.
fn continue_in_shell(parser: &mut Parser, job: &Job) -> Detachment {
    // A suspended continuation resumes; a runnable or blocked one is already continuing.
    parser.resume_job_tasks(job);
    register_disowned_processes(parser, job);
    Detachment::Continued
}

/// Stop every worker a fork boundary covers.
///
/// Return whether the bound was met. A worker inside a long operation can delay the stop, which is
/// why the boundary has a bound and a stated failure.
fn quiesce_for_fork() -> bool {
    threads::assert_is_main_thread();
    // Background reader work must not hold its locks past a check: advance the reader generation the
    // performers cancel on, so an unfinished highlight, autosuggestion or completion aborts at its
    // next checkpoint and the pool exits promptly.
    crate::reader::abandon_background_work();
    let deadline = Instant::now() + QUIESCE_BOUND;
    if !crate::io::fd_monitor().stop_and_wait(deadline) {
        return false;
    }
    ThreadPool::stop_fork_boundary(deadline)
}

/// Let the background workers run again.
fn resume_runtime() {
    ThreadPool::restart_all();
    crate::io::fd_monitor().restart();
}

/// Run the carried evaluation in the forked child, then leave the process.
///
/// This never returns: the child does not run the parent's native evaluator stack, and it must not
/// run the parent's `AT_EXIT` hook.
fn run_detached_process(
    parser: &mut Parser,
    closure: &EvaluationClosure,
    roots: BTreeSet<TaskId>,
    read: OwnedFd,
    write: OwnedFd,
) -> ! {
    // The child reports nothing on the channel; only the parent does.
    drop(write);

    // Leave the shell's process group before anything else: it severs the terminal's signal domain,
    // so the terminal's SIGINT, SIGQUIT and SIGTSTP never reach this process.
    if let Err(err) = execute_setpgid(0, 0, /*is_parent=*/ false) {
        perror_nix("setpgid", err);
        exit_without_destructors(1);
    }

    // The shell's own handlers, with this process as the shell. `signal_set_handlers_once` must not
    // be used: its `Once` is already spent in the copied memory.
    signal_unblock_all();
    signal_set_handlers(/*interactive=*/ false);
    threads::reset_after_fork();
    signal_clear_cancel();

    // The inherited monitors and notifiers duplicate the parent's kernel objects, so a post from
    // either process would reach the other's waiter or consume the other's notifications.
    topic_monitor::replace_principal();
    universal_notifier::replace_default_notifier();

    // The session facts: this is a foreground fish evaluation, not the session it came from. The
    // job-control mode is the user's policy and is copied verbatim, and the evaluation's scoped
    // interactivity is untouched.
    set_interactive_session(false);
    unmark_login();
    set_job_control_mode(get_job_control_mode());
    // A non-interactive fish has the terminal-stop signals at their defaults; this process must
    // not inherit the session's ignores, which exist so that the session may reclaim the terminal,
    // nor its SIGTTIN handler. The kernel decides what a background process group may do.
    for signal in [libc::SIGTTIN, libc::SIGTTOU, libc::SIGTSTP] {
        // SAFETY: `signal(2)` changes one disposition and reads scalar arguments.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
    }

    // The carried jobs are this process's foreground evaluation, and the entry's own spec belonged
    // to the shell. Foreground is the evaluation's standing within the process; the process group is
    // a background group as far as the terminal's ownership rules are concerned.
    for carried_job in &closure.jobs {
        carried_job.flags_mut().carried = true;
        carried_job.group().set_is_foreground(true);
        for process in carried_job.external_procs() {
            // The parent reaps these and reports their statuses; a stopped one was continued at the
            // detach, so from here it runs.
            process.mark_forwarded();
            process.stopped.store(false);
        }
    }

    // Drop everything the closure does not own before the fd monitor runs again: the captures those
    // evaluation states registered release their read ends with them.
    parser.retain_tasks(&roots);
    parser.jobs_mut().retain(|candidate| {
        closure
            .jobs
            .iter()
            .any(|carried| Rc::ptr_eq(carried, candidate))
    });
    // The inherited wake-up names the shell's signal, which this process duplicated at the fork: both
    // would consume each other's posts. The monitor keeps the retained captures and gets its own.
    crate::io::fd_monitor().replace_wakeup();

    // The pools this process inherited have no workers, and the history state a retiring worker of
    // the shell held must not be reached or destroyed: the reader contexts and the histories are
    // leaked rather than dropped, their registries are cleared, and the history this process uses is
    // the non-interactive default it creates for itself.
    crate::reader::forget_inherited_state();
    crate::history::History::forget_inherited_histories();

    parser.reset_process_namespaces();

    // The completion events read the store the evaluation wrote, so the session task shares it.
    let source = *roots
        .iter()
        .next()
        .expect("a processified evaluation has a root");
    let session = Task::completion_session(parser.task(source).expect("the root is recorded"));
    let session = parser.insert_task(session);
    parser.install_evaluation_roots(session, roots);

    // Every terminal handoff the closure retained names the shell's terminal ownership, which this
    // process does not hold.
    let root_ids: Vec<TaskId> = parser.evaluation_roots().collect();
    for id in root_ids {
        let Some(task) = parser.task_mut(id) else {
            continue;
        };
        for frame in task.frames_mut().iter_mut() {
            if let Frame::Job(frame) = frame {
                frame.handoff.sanitize_for_detached_process();
            }
        }
    }

    let pid = getpid().as_raw().to_wstring();
    parser.set_one(L!("fish_pid"), ParserEnvSetMode::new(EnvMode::GLOBAL), pid);

    // The carried children are the parent's children; their statuses arrive on the channel.
    let carried = closure.in_flight_processes();
    if carried.is_empty() {
        drop(read);
    } else {
        let _ = make_fd_nonblocking(read.as_raw_fd());
        *parser.status_forwarding() =
            Some(StatusForwarding::new(read, carried.into_iter().collect()));
    }

    let status = run_evaluation(parser);

    // A foreground fish process's completion, minus what belongs to the shell: no history save, no
    // profiling, no `AT_EXIT`, and no hang-up for the process's own jobs.
    parser.run_scheduler_to_quiescence();
    event::fire(
        parser,
        Event::process_exit(Pid::from_nullable_pid_unchecked(getpid()), status),
    );
    event::fire_generic(
        parser,
        L!("fish_exit").to_owned(),
        vec![status.to_wstring()],
    );
    exit_without_destructors(status);
}

/// Run the carried evaluations until they finish, and return the evaluation's status.
///
/// A root is stepped by the evaluator itself, which is what makes its `suspend` the process's; the
/// scheduler runs the tasks it starts, and the loop waits when a root blocks. The process ends when
/// every carried evaluation has finished, stage completion included.
fn run_evaluation(parser: &mut Parser) -> c_int {
    loop {
        step_ready_roots(parser);
        let _ = parser.run_scheduler(None);
        if evaluation_is_complete(parser) {
            break;
        }
        // The scheduler pass may have woken a root, and roots are not queued for it: a woken root is
        // advanced by the next pass rather than slept through.
        if parser
            .evaluation_roots()
            .any(|root| root_is_ready(parser, root))
        {
            continue;
        }
        if !parser.wait_for_events(None) {
            break;
        }
    }
    parser.last_status()
}

/// Step every carried evaluation the evaluator can advance now.
fn step_ready_roots(parser: &mut Parser) {
    for root in parser.evaluation_roots().collect::<Vec<_>>() {
        if root_is_ready(parser, root) {
            parser.step_stage_task(root);
        }
    }
}

/// Return whether the root can be advanced now.
fn root_is_ready(parser: &Parser, root: TaskId) -> bool {
    match parser.task_lifecycle_of(root) {
        Some(TaskLifecycle::Runnable) => true,
        // A task that `exec`, `exit` or `return` finished still records its stage's completion
        // until it is stepped once more.
        Some(TaskLifecycle::Finished) => root_records_stage(parser, root),
        _ => false,
    }
}

/// Return whether the root still records the stage it evaluates.
fn root_records_stage(parser: &Parser, root: TaskId) -> bool {
    parser.task(root).and_then(|task| task.stage()).is_some()
}

/// Return whether every carried evaluation has finished, stage completion included.
///
/// A blocked root is live work, not completion: the process waits for the event that continues it.
fn evaluation_is_complete(parser: &Parser) -> bool {
    parser
        .evaluation_roots()
        .all(|root| match parser.task_lifecycle_of(root) {
            None => true,
            Some(TaskLifecycle::Finished) => !root_records_stage(parser, root),
            Some(_) => false,
        })
}
