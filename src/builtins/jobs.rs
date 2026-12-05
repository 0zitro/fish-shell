// Functions for executing the jobs builtin.

use super::prelude::*;
use crate::{
    err_fmt,
    io::IoStreams,
    job_group::{JobId, MaybeJobId},
    localization::{wgettext, wgettext_fmt},
    parser::Parser,
    proc::{HAVE_PROC_STAT, Job, clock_ticks_to_seconds, proc_get_jiffies},
    wutil::fish_wcstoi,
};
use fish_common::{EscapeFlags, EscapeStringStyle, escape_string, timef};
use fish_wgetopt::{ArgType, WGetopter, WOption, wopt};
use fish_widestring::{L, WExt as _, WString, wstr};
use std::num::NonZeroU32;

/// Print modes for the jobs builtin.

#[derive(Clone, Copy, PartialEq)]
enum JobsPrintMode {
    Default,       // print lots of general info
    PrintPid,      // print pid of each process in job
    PrintIdentity, // print the identity of each stage
    PrintCommand,  // print command name of each process in job
    PrintGroup,    // print group ID of job
    PrintNothing,  // print nothing (exit status only)
}

/// Return the job identifier the job spec `%N` names.
///
/// `%0` names no job, which is the last job used, and a word that is not a job spec names none.
fn job_id_from_spec(spec: &wstr) -> Option<MaybeJobId> {
    let digits = spec.strip_prefix('%')?;
    let job_id = fish_wcstoi(digits).ok()?;
    if job_id == 0 {
        return Some(JobId::NONE);
    }
    let job_id = u32::try_from(job_id).ok()?;
    let job_id = NonZeroU32::try_from(job_id).ok()?;
    Some(MaybeJobId(Some(JobId::new(job_id))))
}

/// Calculates the cpu usage (as a fraction of 1) of the specified job.
/// This may exceed 1 if there are multiple CPUs!
fn cpu_use(j: &Job) -> f64 {
    let mut u = 0.0;
    for p in j.external_procs() {
        let now = timef();
        let jiffies = proc_get_jiffies(*p.pid.get().unwrap());
        let last_jiffies = p.last_times.get().jiffies;
        let since = now - last_jiffies as f64;
        if since > 0.0 && jiffies > last_jiffies {
            u += clock_ticks_to_seconds(jiffies - last_jiffies) / since;
        }
    }
    u
}

/// Print information about the specified job.
fn builtin_jobs_print(
    parser: &Parser,
    j: &Job,
    mode: JobsPrintMode,
    header: bool,
    streams: &mut IoStreams,
) {
    let pgid = match j.pgid() {
        Some(pgid) => pgid.to_string(),
        None => "-".to_owned(),
    };

    let mut out = WString::new();
    match mode {
        JobsPrintMode::PrintNothing => (),
        JobsPrintMode::Default => {
            if header {
                // Print table header before first job.
                out += wgettext!("Job");
                out.push('\t');
                out += wgettext!("Group");
                out.push('\t');
                if *HAVE_PROC_STAT {
                    out += wgettext!("CPU");
                    out.push('\t');
                }
                out += wgettext!("State");
                out.push('\t');
                out += wgettext!("Command");
                out.push('\n');
            }

            let job_column = if j.flags().is_group_root {
                j.job_id().to_wstring()
            } else {
                // A child job of a task shares its group's id and has no spec of its own.
                L!("-").to_owned()
            };
            sprintf!(=> &mut out, "%s\t%s\t", job_column, pgid);

            if *HAVE_PROC_STAT {
                sprintf!(=> &mut out, "%.0f%%\t", 100.0 * cpu_use(j));
            }

            out += if parser.job_has_task_stages(j) {
                if parser.job_is_suspended(j) {
                    wgettext!("suspended")
                } else {
                    wgettext!("running")
                }
            } else if j.is_stopped() {
                wgettext!("stopped")
            } else {
                wgettext!("running")
            };
            out += "\t";

            let cmd = escape_string(
                j.command(),
                EscapeStringStyle::Script(EscapeFlags {
                    no_printables: true,
                    ..Default::default()
                }),
            );
            out += &cmd[..];

            out += "\n";
            streams.out.append(&out);
        }
        JobsPrintMode::PrintGroup => {
            if header {
                // Print table header before first job.
                out += wgettext!("Group");
                out.push('\n');
            }
            out += &sprintf!("%s\n", pgid)[..];
            streams.out.append(&out);
        }
        JobsPrintMode::PrintPid => {
            if header {
                // Print table header before first job.
                out += wgettext!("Process");
                out.push('\n');
            }

            for p in j.external_procs() {
                out += &sprintf!("%d\n", *p.pid.get().unwrap())[..];
            }
            streams.out.append(&out);
        }
        JobsPrintMode::PrintIdentity => {
            if header {
                out += wgettext!("Identity");
                out.push('\n');
            }
            for process in j.processes() {
                if let Some(task_id) = process.task_id.get() {
                    if let Some(handle) = parser.task_identity_handle(*task_id) {
                        out += &sprintf!("%s\n", handle.to_wstring())[..];
                    }
                } else if let Some(pid) = process.pid() {
                    out += &sprintf!("%d\n", pid)[..];
                }
            }
            streams.out.append(&out);
        }
        JobsPrintMode::PrintCommand => {
            if header {
                // Print table header before first job.
                out += wgettext!("Command");
                out.push('\n');
            }

            for p in j.processes() {
                match p.argv0() {
                    Some(argv0) => out += &sprintf!("%s\n", argv0)[..],
                    None => out += &sprintf!("%s\n", j.command())[..],
                }
            }
            streams.out.append(&out);
        }
    }
}

const SHORT_OPTIONS: &wstr = L!("cghilpq");
const LONG_OPTIONS: &[WOption] = &[
    wopt(L!("command"), ArgType::NoArgument, 'c'),
    wopt(L!("group"), ArgType::NoArgument, 'g'),
    wopt(L!("help"), ArgType::NoArgument, 'h'),
    wopt(L!("identity"), ArgType::NoArgument, 'i'),
    wopt(L!("last"), ArgType::NoArgument, 'l'),
    wopt(L!("pid"), ArgType::NoArgument, 'p'),
    wopt(L!("quiet"), ArgType::NoArgument, 'q'),
    wopt(L!("query"), ArgType::NoArgument, 'q'),
];

/// The jobs builtin. Used for printing running jobs. Defined in builtin_jobs.c.
pub fn jobs(parser: &mut Parser, streams: &mut IoStreams, argv: &mut [&wstr]) -> BuiltinResult {
    let cmd = match argv.first() {
        Some(cmd) => *cmd,
        None => return Err(STATUS_INVALID_ARGS),
    };

    let argc = argv.len();
    let mut found = false;
    let mut mode = JobsPrintMode::Default;
    let mut print_last = false;

    let mut w = WGetopter::new(SHORT_OPTIONS, LONG_OPTIONS, argv);
    while let Some(c) = w.next_opt() {
        match c {
            'p' => {
                mode = JobsPrintMode::PrintPid;
            }
            'i' => {
                mode = JobsPrintMode::PrintIdentity;
            }
            'q' => {
                mode = JobsPrintMode::PrintNothing;
            }
            'c' => {
                mode = JobsPrintMode::PrintCommand;
            }
            'g' => {
                mode = JobsPrintMode::PrintGroup;
            }
            'l' => {
                print_last = true;
            }
            'h' => {
                builtin_print_help(parser, streams, cmd);
                return Ok(SUCCESS);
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
            _ => panic!("unexpected retval from WGetopter"),
        }
    }

    if print_last {
        // Ignore unconstructed jobs, i.e. ourself. A child job shares its group's id, so the last
        // job is the group root.
        for j in parser.jobs() {
            if j.is_visible() && j.flags().is_group_root {
                builtin_jobs_print(parser, j, mode, !streams.out_is_redirected, streams);
                return Ok(SUCCESS);
            }
        }
        return Err(STATUS_CMD_ERROR);
    }

    if w.wopt_index < argc {
        for arg in &w.argv[w.wopt_index..] {
            let job = if arg.char_at(0) == '%' {
                let Some(job_id) = job_id_from_spec(arg) else {
                    err_fmt!("'%s' is not a valid job ID", arg)
                        .cmd(cmd)
                        .finish(streams);
                    return Err(STATUS_INVALID_ARGS);
                };
                parser.job_with_id(job_id)
            } else {
                let pid = parse_pid(streams, cmd, arg)?;
                parser.job_get_from_pid(pid)
            };

            if let Some(j) = job.filter(|j| !j.is_completed() && j.is_constructed()) {
                builtin_jobs_print(parser, &j, mode, false, streams);
                found = true;
            } else {
                if mode != JobsPrintMode::PrintNothing {
                    err_fmt!("No suitable job: %s", arg)
                        .cmd(cmd)
                        .finish(streams);
                }
                return Err(STATUS_CMD_ERROR);
            }
        }
    } else {
        for j in parser.jobs() {
            // Ignore unconstructed jobs, i.e. ourself.
            if j.is_visible() {
                builtin_jobs_print(
                    parser,
                    j,
                    mode,
                    !found && !streams.out_is_redirected,
                    streams,
                );
                found = true;
            }
        }
    }

    if !found {
        // Do not babble if not interactive.
        if !streams.out_is_redirected && mode != JobsPrintMode::PrintNothing {
            streams
                .out
                .appendln(&wgettext_fmt!("%s: There are no jobs", argv[0]));
        }
        return Err(STATUS_CMD_ERROR);
    }

    Ok(SUCCESS)
}
