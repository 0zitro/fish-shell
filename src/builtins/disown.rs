// Implementation of the disown builtin.

use super::prelude::*;
use crate::builtins::Error;
use crate::builtins::HelpOnlyCmdOpts;
use crate::io::IoStreams;
use crate::parser::{JobControlResolution, JobControlTarget, Parser};
use crate::proc::{Job, SuspensionHandle, add_disowned_job};
use crate::{err_fmt, err_str};
use fish_widestring::wstr;
use nix::sys::signal::{Signal, killpg};
use std::rc::Rc;

/// Helper for builtin_disown.
fn disown_job(cmd: &wstr, streams: &mut IoStreams, parser: &mut Parser, j: &Job) {
    // Nothing to do if already disowned.
    if j.flags().disown_requested {
        return;
    }

    // Stopped disowned jobs must be manually signaled; explain how to do so.
    let pgid = j.pgid();
    if j.is_stopped() {
        if let Some(pgid) = pgid {
            _ = killpg(pgid.as_nullable_pid(), Some(Signal::SIGCONT));
        }
        err_fmt!(
            "job %d ('%s') was stopped and has been signalled to continue.",
            j.job_id(),
            j.command()
        )
        .cmd(cmd)
        .finish(streams);
    }

    // We cannot directly remove the job from the jobs() list as `disown` might be called
    // within the context of a subjob which will cause the parent job to crash in exec_job().
    // Instead, we set a flag and the parser removes the job from the jobs list later.
    j.flags_mut().disown_requested = true;
    add_disowned_job(j);

    // Disowning the entry discards the suspensions that name it; their handles then denote no
    // suspension.
    parser.forget_job_suspensions(j.internal_job_id);
}

/// Builtin for removing jobs from the job list.
pub fn disown(parser: &mut Parser, streams: &mut IoStreams, args: &mut [&wstr]) -> BuiltinResult {
    let opts = HelpOnlyCmdOpts::parse(args, parser, streams)?;

    let cmd = args[0];
    if opts.print_help {
        builtin_print_help(parser, streams, cmd);
        return Ok(SUCCESS);
    }

    let mut retval: BuiltinResult;
    if opts.optind == args.len() {
        // Select last constructed job (ie first job in the job queue) that is possible to disown.
        // Stopped jobs can be disowned (they will be continued).
        // Foreground jobs can be disowned.
        // Even jobs that aren't under job control can be disowned!
        let mut job = None;
        for j in parser.jobs() {
            if j.is_constructed() && !j.is_completed() {
                job = Some(j.clone());
                break;
            }
        }

        if let Some(job) = job {
            parser.discard_job_tasks(&job);
            disown_job(cmd, streams, parser, &job);
            retval = Ok(SUCCESS);
        } else {
            err_str!(Error::NO_SUITABLE_JOBS).cmd(cmd).finish(streams);
            retval = Err(STATUS_CMD_ERROR);
        }
    } else {
        retval = Ok(SUCCESS);

        // If one argument is not a valid pid (i.e. integer >= 0), fail without disowning anything,
        // but still print errors for all of them.
        // Non-existent jobs aren't an error, but information about them is useful.
        let mut jobs: Vec<Rc<Job>> = Vec::new();
        let mut handles: Vec<SuspensionHandle> = Vec::new();
        for arg in &args[opts.optind..] {
            match parser.resolve_job_control_operand(arg) {
                JobControlResolution::Target(JobControlTarget::Job(job)) => jobs.push(job),
                JobControlResolution::Target(JobControlTarget::Suspension(record)) => {
                    if let Some(job) = parser.job_of_suspension(&record) {
                        jobs.push(job);
                    }
                    handles.push(
                        SuspensionHandle::parse(arg)
                            .expect("a suspension operand parses as a handle"),
                    );
                }
                JobControlResolution::Consumed => {
                    err_fmt!("Suspension %s is consumed", arg)
                        .cmd(cmd)
                        .finish(streams);
                    retval = Err(STATUS_CMD_ERROR);
                }
                JobControlResolution::UnknownHandle => {
                    err_fmt!("%s denotes no suspension", arg)
                        .cmd(cmd)
                        .finish(streams);
                    retval = Err(STATUS_CMD_ERROR);
                }
                JobControlResolution::UnknownJob => {
                    err_fmt!("No suitable job: %s", arg)
                        .cmd(cmd)
                        .finish(streams);
                    retval = Err(STATUS_CMD_ERROR);
                }
                JobControlResolution::NotJobControl => {
                    let pid = match parse_pid(streams, cmd, arg) {
                        Ok(pid) => pid,
                        Err(code) => {
                            retval = Err(code);
                            continue;
                        }
                    };
                    match parser.job_get_from_pid(pid) {
                        Some(job) => jobs.push(job),
                        None => {
                            err_fmt!(Error::COULD_NOT_FIND_JOB, pid)
                                .cmd(cmd)
                                .finish(streams);
                        }
                    }
                }
            }
        }

        retval?;

        // One PID/JID may be repeated or multiple PIDs may refer to the same job;
        // include the job only once.
        jobs.sort_unstable_by_key(|job| job.job_id());
        jobs.dedup_by_key(|job| job.job_id());

        // Disown all target jobs, then discard the suspensions whose handle names no entry.
        for j in jobs {
            parser.discard_job_tasks(&j);
            disown_job(cmd, streams, parser, &j);
        }
        for handle in handles {
            parser.forget_suspension(handle);
        }
    }

    retval
}
