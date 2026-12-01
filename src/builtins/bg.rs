// Implementation of the bg builtin.

use std::collections::HashSet;
use std::rc::Rc;

use crate::parser::{JobControlResolution, JobControlTarget};
use crate::{builtins::Error, err_fmt, err_str};

use super::prelude::*;

/// Helper function for builtin_bg().
fn send_to_bg(
    parser: &mut Parser,
    streams: &mut IoStreams,
    cmd: &wstr,
    job_pos: usize,
) -> BuiltinResult {
    {
        let job = Rc::clone(&parser.jobs()[job_pos]);
        if !job.wants_job_control() {
            err_fmt!(
                "Can't put job %s, '%s' to background because it is not under job control",
                job.job_id().to_wstring(),
                job.command()
            )
            .cmd(cmd)
            .finish(streams);
            return Err(STATUS_CMD_ERROR);
        }

        streams.err.appendln(&wgettext_fmt!(
            "Send job %s '%s' to background",
            job.job_id().to_wstring(),
            job.command()
        ));

        job.group().set_is_foreground(false);

        if !job.resume() {
            return Err(STATUS_CMD_ERROR);
        }
        // A task job has no process group to continue; its suspended tasks make it runnable.
        parser.resume_job_tasks(&job);
    }
    parser.job_promote_at(job_pos);

    Ok(SUCCESS)
}

/// Builtin for putting a job in the background.
pub fn bg(parser: &mut Parser, streams: &mut IoStreams, args: &mut [&wstr]) -> BuiltinResult {
    let opts = HelpOnlyCmdOpts::parse(args, parser, streams)?;

    let Some(&cmd) = args.first() else {
        return Err(STATUS_INVALID_ARGS);
    };

    if opts.print_help {
        builtin_print_help(parser, streams, cmd);
        return Ok(SUCCESS);
    }

    if opts.optind == args.len() {
        // No jobs were specified so use the most recent (i.e., last) job.
        let job_pos = {
            let jobs = parser.jobs();
            jobs.iter().position(|job| {
                (job.is_stopped() || parser.job_is_suspended(job))
                    && job.wants_job_control()
                    && !job.is_completed()
            })
        };

        let Some(job_pos) = job_pos else {
            err_str!(Error::NO_SUITABLE_JOBS).cmd(cmd).finish(streams);
            return Err(STATUS_CMD_ERROR);
        };

        return send_to_bg(parser, streams, cmd, job_pos);
    }

    // The user specified at least one job to be backgrounded.
    // If one argument is not a valid pid (i.e. integer >= 0), fail without backgrounding anything,
    // but still print errors for all of them.
    let mut retval: BuiltinResult = Ok(SUCCESS);
    let mut job_positions: Vec<usize> = Vec::new();
    let mut seen = HashSet::new();
    for arg in &args[opts.optind..] {
        let job = match parser.resolve_job_control_operand(arg) {
            JobControlResolution::Target(JobControlTarget::Job(job)) => job,
            JobControlResolution::Target(JobControlTarget::Suspension(record)) => {
                match parser.live_job_of_suspension(&record) {
                    Some(job) => job,
                    None => {
                        err_fmt!("No live target for %s", arg)
                            .cmd(cmd)
                            .finish(streams);
                        retval = Err(STATUS_CMD_ERROR);
                        continue;
                    }
                }
            }
            JobControlResolution::Consumed => {
                err_fmt!("Suspension %s is consumed", arg)
                    .cmd(cmd)
                    .finish(streams);
                retval = Err(STATUS_CMD_ERROR);
                continue;
            }
            JobControlResolution::UnknownHandle => {
                err_fmt!("%s denotes no suspension", arg)
                    .cmd(cmd)
                    .finish(streams);
                retval = Err(STATUS_CMD_ERROR);
                continue;
            }
            JobControlResolution::UnknownJob => {
                err_fmt!("No suitable job: %s", arg)
                    .cmd(cmd)
                    .finish(streams);
                retval = Err(STATUS_CMD_ERROR);
                continue;
            }
            JobControlResolution::NotJobControl => {
                let pid = match parse_pid(streams, cmd, arg) {
                    Ok(pid) => pid,
                    Err(code) => {
                        retval = Err(code);
                        continue;
                    }
                };
                match parser.job_get_with_index_from_pid(pid) {
                    Some((_pos, job)) => job,
                    None => {
                        err_fmt!(Error::COULD_NOT_FIND_JOB, pid)
                            .cmd(cmd)
                            .finish(streams);
                        continue;
                    }
                }
            }
        };
        if seen.insert(Rc::as_ptr(&job))
            && let Some(job_pos) = parser
                .jobs()
                .iter()
                .position(|candidate| Rc::ptr_eq(candidate, &job))
        {
            job_positions.push(job_pos);
        }
    }

    retval?;

    for job_pos in job_positions {
        send_to_bg(parser, streams, cmd, job_pos)?;
    }

    Ok(SUCCESS)
}
