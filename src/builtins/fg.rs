//! Implementation of the fg builtin.

use crate::builtins::Error;
use crate::fds::make_fd_blocking;
use crate::parser::ParserEnvSetMode;
use crate::reader::{reader_save_screen_state, reader_write_title};
use crate::tokenizer::tok_command;
use crate::{env::EnvMode, tty_handoff::TtyHandoff};
use crate::{err_fmt, err_str};
use fish_common::STDIN_FD;
use fish_util::perror;
use libc::STDIN_FILENO;
use nix::sys::termios::{self, tcsetattr};
use std::rc::Rc;

use super::prelude::*;
use crate::parser::{JobControlResolution, JobControlTarget};
use crate::proc::Job;

/// Return the job `operand` names when it can be brought to the foreground.
fn foreground_job(
    parser: &Parser,
    streams: &mut IoStreams,
    cmd: &wstr,
    operand: &wstr,
    job: Rc<Job>,
) -> (Option<usize>, Option<Rc<Job>>) {
    if !job.is_constructed() || job.is_completed() {
        err_fmt!("No suitable job: %s", operand)
            .cmd(cmd)
            .finish(streams);
        return (None, None);
    }
    let job_pos = parser
        .jobs()
        .iter()
        .position(|candidate| Rc::ptr_eq(candidate, &job));
    if !job.wants_job_control() {
        err_fmt!(
            "Can't put job %s, '%s' to foreground because it is not under job control",
            operand,
            job.command()
        )
        .cmd(cmd)
        .finish(streams);
        return (job_pos, None);
    }
    (job_pos, Some(job))
}

/// Builtin for putting a job in the foreground.
pub fn fg(parser: &mut Parser, streams: &mut IoStreams, argv: &mut [&wstr]) -> BuiltinResult {
    let opts = HelpOnlyCmdOpts::parse(argv, parser, streams)?;

    let Some(&cmd) = argv.first() else {
        return Err(STATUS_INVALID_ARGS);
    };

    if opts.print_help {
        builtin_print_help(parser, streams, cmd);
        return Ok(SUCCESS);
    }

    let job;
    let job_pos;
    let optind = opts.optind;
    if optind == argv.len() {
        // Select last constructed job (i.e. first job in the job queue) that can be brought
        // to the foreground.
        let jobs = parser.jobs();
        match jobs.iter().enumerate().find(|(_pos, job)| {
            job.is_constructed()
                && !job.is_completed()
                && ((job.is_stopped() || parser.job_is_suspended(job) || !job.is_foreground())
                    && job.wants_job_control())
        }) {
            None => {
                err_str!(Error::NO_SUITABLE_JOBS).cmd(cmd).finish(streams);
                return Err(STATUS_INVALID_ARGS);
            }
            Some((pos, j)) => {
                job_pos = Some(pos);
                job = Some(j.clone());
            }
        }
    } else if optind + 1 < argv.len() {
        // Specifying more than one job to put to the foreground is a syntax error, we still
        // try to locate the job $argv[1], since we need to determine which error message to
        // emit (ambiguous job specification vs malformed job ID).
        let mut found_job = false;
        match parser.resolve_job_control_operand(argv[optind]) {
            JobControlResolution::Target(_) => found_job = true,
            JobControlResolution::NotJobControl => {
                if let Ok(pid) = parse_pid(streams, cmd, argv[optind]) {
                    found_job = parser.job_get_from_pid(pid).is_some();
                }
            }
            JobControlResolution::Consumed
            | JobControlResolution::UnknownHandle
            | JobControlResolution::UnknownJob => (),
        }

        let err = if found_job {
            err_str!("Ambiguous job")
        } else {
            err_fmt!("'%s' is not a job", argv[optind])
        };
        err.cmd(cmd).full_trailer(parser).finish(streams);

        job_pos = None;
        job = None;
    } else {
        let operand = argv[optind];
        match parser.resolve_job_control_operand(operand) {
            JobControlResolution::Target(JobControlTarget::Job(selected)) => {
                let (selected_pos, selected_job) =
                    foreground_job(parser, streams, cmd, operand, selected);
                job_pos = selected_pos;
                job = selected_job;
            }
            JobControlResolution::Target(JobControlTarget::Suspension(record)) => {
                match parser.live_job_of_suspension(&record) {
                    Some(selected) => {
                        let (selected_pos, selected_job) =
                            foreground_job(parser, streams, cmd, operand, selected);
                        job_pos = selected_pos;
                        job = selected_job;
                    }
                    None => {
                        err_fmt!("No live target for %s", operand)
                            .cmd(cmd)
                            .finish(streams);
                        job_pos = None;
                        job = None;
                    }
                }
            }
            JobControlResolution::Consumed => {
                err_fmt!("Suspension %s is consumed", operand)
                    .cmd(cmd)
                    .finish(streams);
                job_pos = None;
                job = None;
            }
            JobControlResolution::UnknownHandle => {
                err_fmt!("%s denotes no suspension", operand)
                    .cmd(cmd)
                    .finish(streams);
                job_pos = None;
                job = None;
            }
            JobControlResolution::UnknownJob => {
                err_fmt!("No suitable job: %s", operand)
                    .cmd(cmd)
                    .finish(streams);
                job_pos = None;
                job = None;
            }
            JobControlResolution::NotJobControl => match parse_pid(streams, cmd, argv[optind]) {
                Ok(pid) => {
                    let j = parser.job_get_with_index_from_pid(pid);
                    if j.as_ref()
                        .is_none_or(|(_pos, j)| !j.is_constructed() || j.is_completed())
                    {
                        err_fmt!("No suitable job: %d", pid)
                            .cmd(cmd)
                            .finish(streams);
                        job_pos = None;
                        job = None;
                    } else {
                        let (pos, j) = j.unwrap();
                        job_pos = Some(pos);
                        job = if !j.wants_job_control() {
                            err_fmt!("Can't put job %d, '%s' to foreground because it is not under job control",
                                            pid,
                                            j.command()
                                        )
                            .cmd(cmd)
                            .finish(streams);
                            None
                        } else {
                            Some(j)
                        };
                    }
                }
                Err(_err) => {
                    job_pos = None;
                    job = None;
                    builtin_print_error_trailer(parser, streams.err, cmd);
                }
            },
        }
    }

    let Some(job) = job else {
        return Err(STATUS_INVALID_ARGS);
    };
    let job_pos = job_pos.unwrap();

    if streams.err_is_redirected {
        streams
            .err
            .appendln(&wgettext_fmt!(FG_MSG, job.job_id(), job.command()));
    } else {
        // If we aren't redirecting, send output to real stderr, since stuff in sb_err won't get
        // printed until the command finishes.
        eprintf!("%s\n", wgettext_fmt!(FG_MSG, job.job_id(), job.command()));
    }

    let ft = tok_command(job.command());
    if !ft.is_empty() {
        // Provide value for `status current-command`
        parser.libdata_mut().status_vars.command = ft.clone();
        // Also provide a value for the deprecated fish 2.0 $_ variable
        parser.set_var_and_fire(L!("_"), ParserEnvSetMode::new(EnvMode::EXPORTED), vec![ft]);
        // Provide value for `status current-commandline`
        parser.libdata_mut().status_vars.commandline = job.command().to_owned();
    }
    reader_write_title(job.command(), parser, true);

    // Note if tty transfer fails, we still try running the job.
    parser.job_promote_at(job_pos);

    if parser.job_has_task_stages(&job) {
        // A task job has no process group to hand the terminal to: foregrounding it resumes its
        // tasks and waits for the job's completion, whose status is this command's status.
        job.group().set_is_foreground(true);
        if !job.resume() {
            return Err(STATUS_CMD_ERROR);
        }
        parser.resume_job_tasks(&job);
        return match parser.run_until_job_completes(&job) {
            Some(status) => BuiltinResult::from_dynamic(status),
            None => Ok(SUCCESS),
        };
    }

    let mut handoff = TtyHandoff::new(reader_save_screen_state);
    _ = make_fd_blocking(STDIN_FILENO);
    {
        let job_group = job.group();
        job_group.set_is_foreground(true);
        if job.entitled_to_terminal() {
            handoff.disable_tty_protocols();
        }
        let tmodes = job_group.tmodes.lock().unwrap();
        if job_group.wants_terminal() && tmodes.is_some() {
            let tmodes = tmodes.as_ref().unwrap();
            if tcsetattr(STDIN_FD, termios::SetArg::TCSADRAIN, tmodes).is_err() {
                perror("tcsetattr");
            }
        }
    }
    handoff.to_job_group(job.group.as_ref().unwrap());
    let resumed = job.resume();
    if resumed {
        job.continue_job(parser, /*block_io=*/ None);
    }
    if job.is_stopped() {
        handoff.save_tty_modes();
    }
    if resumed {
        Ok(SUCCESS)
    } else {
        Err(STATUS_CMD_ERROR)
    }
}
