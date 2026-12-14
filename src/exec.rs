// Functions for executing a program.
//
// Some of the code in this file is based on code from the Glibc manual, though the changes
// performed have been massive.

use crate::builtins::{
    ErrorCode, STATUS_CMD_ERROR, STATUS_CMD_UNKNOWN, STATUS_NOT_EXECUTABLE, STATUS_READ_TOO_MUCH,
    builtin_run,
};
use crate::byte_transfer::{ByteTransfer, TransferSink, TransferStep, TransferWait};
use crate::env::{EnvMode, EnvSetMode, EnvStack, Environment as _, READ_BYTE_LIMIT};
#[cfg(have_posix_spawn)]
use crate::env_dispatch::use_posix_spawn;
use crate::fds::{BorrowedFdFile, make_fd_blocking, open_cloexec};
use crate::flog::flogf;
#[cfg(have_posix_spawn)]
use crate::fork_exec::spawn::PosixSpawner;
use crate::fork_exec::{
    PATH_BSHELL, blocked_signals_for_job,
    postfork::{
        child_setup_process, execute_fork, execute_setpgid, report_setpgid_error,
        signal_safe_report_exec_error,
    },
};
use crate::function::FunctionProperties;
use crate::io::IoBuffer;
use crate::io::{
    BufferedOutputStream, DeferredOutputStream, DirectOutputStream, IoBufferfill, IoChain, IoClose,
    IoDataRef, IoMode, IoPipe, IoStreams, OutputStream, SeparatedBuffer, SeparationType,
};
use crate::nix::isatty;
use crate::null_terminated_array::OwningNullTerminatedArray;
use crate::parse_tree::ParsedSourceRef;
use crate::parser::{Block, BlockId, BlockType, Parser, ParserEnvSetMode};
use crate::prelude::*;
use crate::proc::{
    InternalJobId, Job, JobGroupRef, JobProperties, Pid, ProcStatus, Process, ProcessType,
    SuspensionDirection, hup_jobs, is_interactive_session, jobs_requiring_warning_on_exit,
    print_exit_warning_for_jobs,
};
use crate::reader::{reader_run_count, restore_term_mode};
use crate::redirection::{Dup2List, dup2_list_resolve_chain};
use crate::task::{PipelineResultDestination, StageTask};
use crate::task_frame::{Frame, FrameStack, FunctionCallFrame, StatementFrame};
use crate::threads::is_forked_child;
use crate::trace::trace_if_enabled_with_args;
use crate::wait_operation::TaskWaitOperation;
use crate::wutil::fish_wcstol;
use fish_common::{ScopeGuard, exit_without_destructors, truncate_at_nul};
use fish_widestring::{ToWString as _, WString, bytes2wcstring, wcs2bytes, wcs2zstring};
use libc::{EXIT_FAILURE, STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO, c_int};
use nix::{
    errno::Errno,
    fcntl::OFlag,
    sys::stat,
    unistd::{getpgrp, getpid},
};
use std::{
    ffi::CStr,
    io::Read as _,
    mem::MaybeUninit,
    num::NonZeroU32,
    os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd},
    rc::Rc,
    slice,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

/// Evaluate a command.
///
/// \param cmd the command to execute
/// \param parser the parser with which to execute code
/// \param outputs if set, the list to insert output into.
/// \param apply_exit_status if set, update $status within the parser, otherwise do not.
///
/// Return a value appropriate for populating $status.
pub fn exec_subshell(
    cmd: &wstr,
    parser: &mut Parser,
    outputs: Option<&mut Vec<WString>>,
    apply_exit_status: bool,
) -> Result<(), ErrorCode> {
    let mut break_expand = false;
    exec_subshell_internal(
        cmd,
        parser,
        None,
        outputs,
        &mut break_expand,
        apply_exit_status,
        false,
    )
}

/// Like exec_subshell, but only returns expansion-breaking errors. That is, a zero return means
/// "success" (even though the command may have failed), a non-zero return means that we should
/// halt expansion. If the `pgid` is supplied, then any spawned external commands should join that
/// pgroup.
pub fn exec_subshell_for_expand(
    cmd: &wstr,
    parser: &mut Parser,
    job_group: Option<&JobGroupRef>,
    outputs: &mut Vec<WString>,
) -> Result<(), ErrorCode> {
    let mut break_expand = true;
    let ret = exec_subshell_internal(
        cmd,
        parser,
        job_group,
        Some(outputs),
        &mut break_expand,
        true,
        true,
    );
    // Only return an error code if we should break expansion.
    if break_expand { ret } else { Ok(()) }
}

/// Number of calls to fork() or posix_spawn().
static FORK_COUNT: AtomicUsize = AtomicUsize::new(0);

/// A launch_result_t indicates when a process failed to launch, and therefore the rest of the
/// pipeline should be aborted. This includes failed redirections, fd exhaustion, fork() failures,
/// etc.
type LaunchResult = Result<(), ()>;

/// Given an error `err` returned from either posix_spawn or exec, Return a process exit code.
fn exit_code_from_exec_error(err: Errno) -> libc::c_int {
    match err {
        Errno::ENOENT | Errno::ENOTDIR => {
            // This indicates either the command was not found, or a file redirection was not found.
            // We do not use posix_spawn file redirections so this is always command-not-found.
            STATUS_CMD_UNKNOWN
        }
        Errno::EACCES | Errno::ENOEXEC => {
            // The file is not executable for various reasons.
            STATUS_NOT_EXECUTABLE
        }
        #[cfg(apple)]
        Errno::EBADARCH | Errno::EBADMACHO => {
            // This is for e.g. running ARM app on Intel Mac or a bad Mach-O executable
            STATUS_NOT_EXECUTABLE
        }
        _ => {
            // Generic failure.
            EXIT_FAILURE
        }
    }
}

/// This is a 'looks like text' check.
/// Return true if either there is no NUL byte, or there is a line containing a lowercase letter
/// before the first NUL byte.
fn is_thompson_shell_payload(p: &[u8]) -> bool {
    if !p.contains(&b'\0') {
        return true;
    }
    let mut haslower = false;
    for c in p {
        if c.is_ascii_lowercase() || *c == b'$' || *c == b'`' {
            haslower = true;
        }
        if haslower && *c == b'\n' {
            return true;
        }
    }
    false
}

/// This function checks the beginning of a file to see if it's safe to
/// pass to the system interpreter when execve() returns ENOEXEC.
///
/// The motivation is to be able to run classic shell scripts which
/// didn't have shebang, while protecting the user from accidentally
/// running a binary file which may corrupt terminal driver state. We
/// check for lowercase letters because the ASCII magic of binary files
/// is usually uppercase, e.g. PNG, JFIF, MZ, etc. These rules are also
/// flexible enough to permit scripts with concatenated binary content,
/// such as Actually Portable Executable.
/// N.B.: this is called after fork, it must not allocate heap memory.
pub fn is_thompson_shell_script(path: &CStr) -> bool {
    // Paths ending in ".fish" are never considered Thompson shell scripts.
    if path.to_bytes().ends_with(".fish".as_bytes()) {
        return false;
    }
    let Ok(mut file) = open_cloexec(path, OFlag::O_RDONLY | OFlag::O_NOCTTY, stat::Mode::empty())
    else {
        return false;
    };
    let mut buf = [b'\0'; 256];
    let Ok(got) = file.read(&mut buf) else {
        return false;
    };
    is_thompson_shell_payload(&buf[..got])
}

/// This function is executed by the child process created by a call to fork(). It should be called
/// after \c child_setup_process. It calls execve to replace the fish process image with the command
/// specified in \c p. It never returns. Called in a forked child! Do not allocate memory, etc.
fn signal_safe_launch_process(
    _p: &Process,
    actual_cmd: &CStr,
    argv: &OwningNullTerminatedArray,
    envv: &OwningNullTerminatedArray,
) -> ! {
    // This function never returns, so we take certain liberties with constness.

    unsafe { libc::execve(actual_cmd.as_ptr(), argv.get(), envv.get()) };
    let err = Errno::last();

    // The shebang wasn't introduced until UNIX Seventh Edition, so if
    // the kernel won't run the binary we hand it off to the interpreter
    // after performing a binary safety check, recommended by POSIX: a
    // line needs to exist before the first \0 with a lowercase letter

    if err == Errno::ENOEXEC && is_thompson_shell_script(actual_cmd) {
        // Construct new argv.
        // We must not allocate memory, so only 128 args are supported.
        const MAXARGS: usize = 128;
        let nargs = argv.len();
        let argv = unsafe { slice::from_raw_parts(argv.get(), nargs) };
        if nargs <= MAXARGS {
            // +1 for /bin/sh, +1 for terminating nullptr
            let mut argv2 = [std::ptr::null(); 1 + MAXARGS + 1];
            let bshell = PATH_BSHELL.as_ptr().cast();
            argv2[0] = bshell;
            argv2[1..=argv.len()].copy_from_slice(argv);
            // The command to call should use the full path,
            // not what we would pass as argv0.
            argv2[1] = actual_cmd.as_ptr();
            unsafe {
                libc::execve(bshell, &argv2[0], envv.get());
            }
        }
    }

    signal_safe_report_exec_error(err, actual_cmd, argv, envv);
    exit_without_destructors(exit_code_from_exec_error(err));
}

/// This function is similar to launch_process, except it is not called after a fork (i.e. it only
/// calls exec) and therefore it can allocate memory.
fn launch_process_nofork(vars: &EnvStack, p: &Process) -> ! {
    assert!(!is_forked_child());

    // Construct argv. Ensure the strings stay alive for the duration of this function.
    let narrow_strings = p.argv().iter().map(|s| wcs2zstring(s)).collect();
    let argv = OwningNullTerminatedArray::new(narrow_strings);

    // Construct envp.
    let envp = vars.export_array();
    let actual_cmd = wcs2zstring(&p.actual_cmd);

    // Ensure the terminal modes are what they were before we changed them.
    restore_term_mode();
    // Bounce to launch_process. This never returns.
    signal_safe_launch_process(p, &actual_cmd, &argv, &envp);
}

// Returns whether we can use posix spawn for a given process in a given job.
//
// To avoid the race between the caller calling tcsetpgrp() and the client checking the
// foreground process group, we don't use posix_spawn if we're going to foreground the process. (If
// we use fork(), we can call tcsetpgrp after the fork, before the exec, and avoid the race).
#[cfg(have_posix_spawn)]
fn can_use_posix_spawn_for_job(job: &Job, dup2s: &Dup2List) -> bool {
    // Is it globally disabled?
    if !use_posix_spawn() {
        return false;
    }

    // Hack - do not use posix_spawn if there are self-fd redirections.
    // For example if you were to write:
    //   cmd 6< /dev/null
    // it is possible that the open() of /dev/null would result in fd 6. Here even if we attempted
    // to add a dup2 action, it would be ignored and the CLOEXEC bit would remain. So don't use
    // posix_spawn in this case; instead we'll call fork() and clear the CLOEXEC bit manually.
    for action in dup2s.get_actions() {
        if action.src == action.target {
            return false;
        }
    }
    // If this job will be foregrounded, we will call tcsetpgrp(), therefore do not use
    // posix_spawn.
    let wants_terminal = job.group().wants_terminal();
    !wants_terminal
}

pub(crate) fn internal_exec(vars: &EnvStack, is_repainting: bool, j: &Job, block_io: IoChain) {
    // Do a regular launch -  but without forking first...
    let mut all_ios = block_io;
    if !all_ios.append_from_specs(j.processes()[0].redirection_specs(), &vars.get_pwd_slash()) {
        return;
    }

    let mut blocked_signals = MaybeUninit::uninit();
    let mut blocked_signals = unsafe {
        libc::sigemptyset(blocked_signals.as_mut_ptr());
        blocked_signals.assume_init()
    };
    let blocked_signals = if blocked_signals_for_job(j, &mut blocked_signals) {
        Some(&blocked_signals)
    } else {
        None
    };

    // child_setup_process makes sure signals are properly set up.
    let redirs = dup2_list_resolve_chain(&all_ios);
    if child_setup_process(
        None, /* not claim_tty */
        blocked_signals,
        false, /* not is_forked */
        &redirs,
    ) == 0
    {
        // Decrement SHLVL as we're removing ourselves from the shell "stack".
        if is_interactive_session() {
            let shlvl_var = vars.getf(L!("SHLVL"), EnvMode::GLOBAL_EXPORTED);
            let mut shlvl_str = L!("0").to_owned();
            if let Some(shlvl_var) = shlvl_var {
                if let Ok(shlvl) = fish_wcstol(&shlvl_var.as_string()) {
                    if shlvl > 0 {
                        shlvl_str = (shlvl - 1).to_wstring();
                    }
                }
            }
            vars.set_one(
                L!("SHLVL"),
                EnvSetMode::new(EnvMode::GLOBAL_EXPORTED, is_repainting),
                shlvl_str,
            );
        }

        // launch_process _never_ returns.
        launch_process_nofork(vars, &j.processes()[0]);
    }
}

/// Record that a stage the shell evaluated itself completed.
///
/// Such a stage has no child to reap: its status is the one its evaluation recorded, and a last
/// stage's status becomes the job's.
pub(crate) fn complete_evaluated_process(parser: &mut Parser, j: &Job, p: &Process) {
    p.completed.store(true);
    if !p.is_last_in_job {
        return;
    }
    flogf!(
        exec_job_status,
        "Set status of job %d (%s) to %d",
        j.job_id(),
        j.preview(),
        p.status().status_value()
    );
    if let Some(statuses) = j.statuses() {
        parser.set_last_statuses(statuses);
        parser.libdata_mut().status_count += 1;
    } else if j.flags().negate {
        // Special handling for `not set var (substitution)`.
        // If there is no status, but negation was requested, take the last status and negate it.
        let mut last_statuses = parser.last_statuses();
        last_statuses.status = if last_statuses.status == 0 { 1 } else { 0 };
        parser.set_last_statuses(last_statuses);
    }
}

/// Different ways to assign a pgroup for a process.
#[derive(Copy, Clone)]
pub enum PgroupPolicy {
    Inherit,           // Inherit fish's pgroup.
    Join(libc::pid_t), // Join a specific pgroup.
    Lead,              // The new process is the leader of a new pgroup.
}

/// Call fork() as part of executing a process in a job. Set up process groups.
/// Execute `child_action` in the context of the child.
fn fork_child_for_process(
    job: &Job,
    p: &Process,
    dup2s: &Dup2List,
    pgroup_policy: PgroupPolicy,
    child_action: impl FnOnce(&Process),
) -> LaunchResult {
    // Claim the tty from fish, if the job wants it and we are the pgroup leader.
    let claim_tty_from = if p.leads_pgrp && job.group().wants_terminal() {
        // getpgrp(2) cannot fail and always returns the (positive) caller's pgid
        Some(NonZeroU32::new(getpgrp().as_raw() as u32).unwrap())
    } else {
        None
    };

    // Decide if the job wants to set a custom sigmask.
    let mut blocked_signals = MaybeUninit::uninit();
    let mut blocked_signals = unsafe {
        libc::sigemptyset(blocked_signals.as_mut_ptr());
        blocked_signals.assume_init()
    };
    let blocked_signals = if blocked_signals_for_job(job, &mut blocked_signals) {
        Some(&blocked_signals)
    } else {
        None
    };

    // Narrow the command name for error reporting before fork,
    // to avoid allocations in the forked child.
    let narrow_cmd = wcs2zstring(job.command());
    let narrow_argv0 = wcs2zstring(p.argv0().unwrap_or_default());
    let job_id = job.job_id().as_num();

    // Time to fork.
    let fork_res = execute_fork();
    if fork_res < 0 {
        return Err(());
    }

    // Determine the child pid.
    let is_parent = fork_res > 0;
    let pid: libc::pid_t = if is_parent {
        fork_res
    } else {
        getpid().as_raw()
    };

    // Send the process to a new pgroup if requested.
    // Do this in BOTH the parent and child, to resolve the well-known race.
    if let Some(pgid) = match pgroup_policy {
        PgroupPolicy::Inherit => None,
        PgroupPolicy::Join(pgid) => Some(pgid),
        PgroupPolicy::Lead => Some(pid),
    } {
        if let Err(err) = execute_setpgid(pid, pgid, is_parent) {
            // Note this error is not fatal.
            report_setpgid_error(
                err,
                is_parent,
                pid,
                pgid,
                job_id,
                &narrow_cmd,
                &narrow_argv0,
            );
        }
    }

    if !is_parent {
        // Set up the child process and run its action.
        child_setup_process(claim_tty_from, blocked_signals, true, dup2s);
        child_action(p);
        panic!("Child process returned control to fork_child!");
    }

    // We are the parent. Record the pid and store the pgid for the job if it should lead the pgroup.
    let pid = Pid::new(pid);
    p.set_pid(pid);
    if matches!(pgroup_policy, PgroupPolicy::Lead) {
        job.group().set_pgid(pid);
    }

    let count = FORK_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    flogf!(
        exec_fork,
        "Fork #%d, pid %d fork external command for '%s'",
        count,
        pid,
        p.argv0().unwrap()
    );
    Ok(())
}

/// Executes an external command.
/// An error return here indicates that the process failed to launch, and the rest of
/// the pipeline should be cancelled.
pub(crate) fn exec_external_command(
    parser: &mut Parser,
    j: &Job,
    p: &Process,
    proc_io_chain: &IoChain,
) -> LaunchResult {
    assert!(
        p.is_external() || p.is_exec(),
        "Process is not an external command"
    );
    // Get argv and envv before we fork.
    let narrow_argv = p.argv().iter().map(|s| wcs2zstring(s)).collect();
    let argv = OwningNullTerminatedArray::new(narrow_argv);

    // Convert our IO chain to a dup2 sequence.
    let dup2s = dup2_list_resolve_chain(proc_io_chain);

    // Decide on pgroups - either we stay in fish's pgroup, or we set the pgroup from our leader,
    // or we become the leader.
    let pgroup_policy = if p.leads_pgrp {
        PgroupPolicy::Lead
    } else if let Some(pgid) = j.group().pgid() {
        PgroupPolicy::Join(pgid.as_pid_t())
    } else {
        PgroupPolicy::Inherit
    };

    // Ensure that stdin is blocking before we hand it off (see issue #176).
    // Note this will also affect stdout and stderr if they refer to the same tty.
    _ = make_fd_blocking(STDIN_FILENO);

    let envv = parser.vars().export_array();

    let actual_cmd = wcs2zstring(&p.actual_cmd);

    #[cfg(have_posix_spawn)]
    // Prefer to use posix_spawn, since it's faster on some systems like OS X.
    if can_use_posix_spawn_for_job(j, &dup2s) {
        let count = FORK_COUNT.fetch_add(1, Ordering::Relaxed) + 1; // spawn counts as a fork+exec

        let pid = PosixSpawner::new(j, pgroup_policy, &dup2s).and_then(|mut spawner| {
            spawner.spawn(actual_cmd.as_ptr(), argv.get_mut(), envv.get_mut())
        });
        let pid = match pid {
            Ok(pid) => pid,
            Err(err) => {
                signal_safe_report_exec_error(err, &actual_cmd, &argv, &envv);
                p.status
                    .set(ProcStatus::from_exit_code(exit_code_from_exec_error(err)));
                return Err(());
            }
        };
        flogf!(
            exec_fork,
            "Fork #%d, pid %d: spawn external command '%s' from '%s'",
            count,
            pid,
            p.actual_cmd,
            parser
                .current_filename()
                .as_ref()
                .map(|s| s.as_utfstr())
                .unwrap_or(L!("<no file>"))
        );

        // these are all things do_fork() takes care of normally (for forked processes):
        let pid = Pid::new(pid);
        p.set_pid(pid);
        if p.leads_pgrp {
            j.group().set_pgid(pid);
            // posix_spawn should in principle set the pgid before returning.
            // In glibc, posix_spawn uses fork() and the pgid group is set on the child side;
            // therefore the parent may not have seen it be set yet.
            // Ensure it gets set. See #4715, also https://github.com/Microsoft/WSL/issues/2997.
            _ = execute_setpgid(pid.as_pid_t(), pid.as_pid_t(), true /* is parent */);
        }
        return Ok(());
    }

    fork_child_for_process(j, p, &dup2s, pgroup_policy, |p| {
        signal_safe_launch_process(p, &actual_cmd, &argv, &envv)
    })
}

// Given that we are about to execute a function, push a function block and set up the
// variable environment.
pub(crate) fn function_prepare_environment(
    parser: &mut Parser,
    mut argv: Vec<WString>,
    props: &FunctionProperties,
) -> BlockId {
    // Extract the function name and remaining arguments.
    let mut func_name = WString::new();
    if !argv.is_empty() {
        // Extract and remove the function name from argv.
        func_name = argv.remove(0);
    }

    let fb = parser.push_block(Block::function_block(
        func_name,
        argv.clone(),
        props.shadow_scope,
    ));
    let vars = parser.vars();

    // Setup the environment for the function. There are three components of the environment:
    // 1. named arguments
    // 2. inherited variables
    // 3. argv

    let mode = parser.convert_env_set_mode(ParserEnvSetMode::user(EnvMode::LOCAL));

    let mut overwrite_argv = false;
    for (idx, named_arg) in props.named_arguments.iter().enumerate() {
        if named_arg == L!("argv") {
            overwrite_argv = true;
        }
        if idx < argv.len() {
            vars.set_one(named_arg, mode, argv[idx].clone());
        } else {
            vars.set_empty(named_arg, mode);
        }
    }

    for (key, value) in &*props.inherit_vars {
        if key == L!("argv") {
            overwrite_argv = true;
        }
        vars.set(key, mode, value.clone());
    }

    if !overwrite_argv {
        vars.set_argv(argv, mode.is_repainting);
    }
    fb
}

// Given that we are done executing a function, restore the environment.
pub(crate) fn function_restore_environment(parser: &mut Parser, block: BlockId) {
    parser.pop_block(block);

    // If we returned due to a return statement, then stop returning now.
    parser.libdata_mut().returning = false;
}

// The "performer" function of a block or function process.
// This accepts a place to execute as `parser` and then executes the result, returning a status.
// This is factored out in this funny way in preparation for concurrent execution.
type ProcPerformer =
    dyn FnOnce(&mut Parser, Option<&mut OutputStream>, Option<&mut OutputStream>) -> ProcStatus;

/// Schedule a task stage: build its frames and make its task runnable.
///
/// `base_io` is the context the stage was launched in, which the task's recorded descriptors come
/// from; `evaluation_io` is the stage's own redirections, which the body evaluates under.
fn exec_task_process(
    parser: &mut Parser,
    j: &Job,
    p: &Process,
    base_io: IoChain,
    evaluation_io: IoChain,
    result_destination: PipelineResultDestination,
) -> LaunchResult {
    let (frames, source) = match &p.typ {
        ProcessType::Function { props: Some(props) } => {
            let mut frames = FrameStack::new();
            frames.push(Frame::FunctionCall(Box::new(FunctionCallFrame {
                props: Arc::clone(props),
                argv: p.argv().clone(),
                function_block: None,
                scope_block: None,
                prev_exec_count: 0,
            })));
            (frames, props.func_node.parsed_source_ref())
        }
        ProcessType::BlockNode(statement) => {
            let mut frames = FrameStack::new();
            frames.push(Frame::Statement(StatementFrame {
                statement: statement.clone(),
                associated_block: None,
                started: false,
                header_expansion: None,
            }));
            (frames, statement.parsed_source_ref())
        }
        ProcessType::Builtin => (
            FrameStack::new(),
            j.parsed_source()
                .cloned()
                .expect("a job read from source records its parsed source"),
        ),
        _ => panic!("a task stage is a shell-evaluated stage"),
    };

    let task_id = parser.create_stage_task(
        frames,
        StageTask {
            base_io,
            evaluation_io,
            job: j.internal_job_id,
            job_group: j.group.clone(),
            pipeline_result_destination: result_destination,
            variable_assignments: p.variable_assignments.clone(),
            parsed_source: source,
            shares_variables: !j.is_initially_background(),
        },
    );
    let _ = p.task_id.set(task_id);
    parser.schedule_runnable_task(task_id);
    Ok(())
}

/// Start a background job whose single stage is the builtin `argv` over `io_chain` and return it.
///
/// The source of a command form is one evaluation with its own task, but it is not a pipeline read
/// from a job node. Its job is one builtin process; the builtin-stage path creates the task, and a
/// builtin that queues an eval source (`eval`) evaluates that source in the same task.
pub(crate) fn start_builtin_task_job(
    parser: &mut Parser,
    parsed_source: ParsedSourceRef,
    command: WString,
    argv: Vec<WString>,
    io_chain: IoChain,
) -> Rc<Job> {
    let mut properties = JobProperties {
        initial_background: true,
        ..Default::default()
    };
    {
        let scope = parser.scope();
        properties.skip_notification =
            scope.is_subshell || parser.is_block() || scope.is_event || !parser.is_interactive();
        properties.from_event_handler = scope.is_event;
    }
    let mut job = Job::new(properties, command);
    job.set_parsed_source(parsed_source);
    let mut process = Process::new();
    process.typ = ProcessType::Builtin;
    process.is_task_stage = true;
    process.is_first_in_job = true;
    process.is_last_in_job = true;
    process.set_argv(argv);
    job.processes = vec![process].into_boxed_slice();
    job.set_owner_task(parser.current_task_id());
    crate::parse_execution::setup_job_group(parser, None, &mut job);
    let job = Rc::new(job);
    parser.job_add(Rc::clone(&job));
    job.mark_constructed();
    let pipeline_result_destination = PipelineResultDestination::Enclosing(io_chain.clone());
    let _ = exec_task_process(
        parser,
        &job,
        &job.processes()[0],
        io_chain,
        IoChain::new(),
        pipeline_result_destination,
    );
    job
}

fn get_performer_for_builtin(p: &Process, j: &Job, io_chain: &IoChain) -> Box<ProcPerformer> {
    assert!(p.evaluates_builtin(), "Process must be a builtin");

    // Determine if we have a "direct" redirection for stdin.
    let mut stdin_is_directly_redirected = false;
    if !p.is_first_in_job {
        // We must have a pipe
        stdin_is_directly_redirected = true;
    } else {
        // We are not a pipe. Check if there is a redirection local to the process
        // that's not io_mode_t::close.
        for redir in p.redirection_specs() {
            if redir.fd == STDIN_FILENO && !redir.is_close() {
                stdin_is_directly_redirected = true;
                break;
            }
        }
    }

    // Pull out some fields which we want to copy. We don't want to store the process or job in the
    // returned closure.
    let job_group = j.group.clone();
    let io_chain = io_chain.clone();

    // Be careful to not capture p or j by value, as the intent is that this may be run on another
    // thread.
    let argv = p.argv().clone();
    Box::new(
        move |parser: &mut Parser,
              output_stream: Option<&mut OutputStream>,
              errput_stream: Option<&mut OutputStream>| {
            let output_stream = output_stream.unwrap();
            let errput_stream = errput_stream.unwrap();
            let out_io = io_chain.io_for_fd(STDOUT_FILENO);
            let err_io = io_chain.io_for_fd(STDERR_FILENO);

            // Figure out what fd to use for the builtin's stdin.
            let mut local_builtin_stdin = Some(BorrowedFdFile::stdin());
            if let Some(inp) = io_chain.io_for_fd(STDIN_FILENO) {
                // An fd of -1 is treated as closing stdin.
                // Ignore fd redirections from an fd other than the
                // standard ones. e.g. in source <&3 don't actually read from fd 3,
                // which is internal to fish. We still respect this redirection in
                // that we pass it on as a block IO to the code that source runs,
                // and therefore this is not an error.
                let fd = inp.source_fd();
                let ignore_redirect = fd >= 3 && inp.io_mode() == IoMode::Fd;
                if fd == -1 {
                    local_builtin_stdin = None;
                } else if !ignore_redirect {
                    // Safety: the fd may in principal be closed, but this only panics on negative values.
                    local_builtin_stdin = Some(unsafe { BorrowedFdFile::from_raw_fd(fd) });
                }
            }

            // Populate our IoStreams. This is a bag of information for the builtin.
            let mut streams = IoStreams::new(output_stream, errput_stream, &io_chain);
            streams.job_group = job_group;
            streams.stdin_file = local_builtin_stdin;
            streams.stdin_is_directly_redirected = stdin_is_directly_redirected;
            streams.out_is_redirected = out_io.is_some();
            streams.err_is_redirected = err_io.is_some();
            streams.out_is_piped = out_io.is_some_and(|io| io.io_mode() == IoMode::Pipe);
            streams.err_is_piped = err_io.is_some_and(|io| io.io_mode() == IoMode::Pipe);

            // Disallow nul bytes in the arguments, as they are not allowed in builtins.
            let mut shim_argv: Vec<&wstr> =
                argv.iter().map(|s| truncate_at_nul(s.as_ref())).collect();
            // Execute the builtin.
            builtin_run(parser, &mut shim_argv, &mut streams)
        },
    )
}

/// The destination of one captured builtin stream.
#[derive(Clone)]
pub(crate) enum CaptureDestination {
    Descriptor(RawFd),
    Capture(IoBuffer),
    Discard,
}

/// Resolve the destinations the redirects in `io_chain` give descriptors 0 through 2.
///
/// A chain entry applies in order, and an `Fd` entry names the destination the source descriptor
/// has at that point, so a cycle such as `2>&1 1>&2` resolves without following itself forever.
pub(crate) fn captured_destinations(io_chain: &IoChain) -> [CaptureDestination; 3] {
    let mut targets: Vec<(RawFd, CaptureDestination)> = Vec::new();
    let lookup = |targets: &[(RawFd, CaptureDestination)], fd: RawFd| {
        targets
            .iter()
            .rev()
            .find(|(recorded_fd, _)| *recorded_fd == fd)
            .map(|(_, destination)| destination.clone())
            .unwrap_or(CaptureDestination::Descriptor(fd))
    };
    for io in &io_chain.0 {
        let destination = match io.io_mode() {
            IoMode::Close => CaptureDestination::Discard,
            IoMode::BufferFill => {
                CaptureDestination::Capture(io.as_bufferfill().unwrap().buffer().clone())
            }
            IoMode::Pipe | IoMode::File => CaptureDestination::Descriptor(io.source_fd()),
            IoMode::Fd => lookup(&targets, io.source_fd()),
        };
        targets.push((io.fd(), destination));
    }
    [
        lookup(&targets, STDIN_FILENO),
        lookup(&targets, STDOUT_FILENO),
        lookup(&targets, STDERR_FILENO),
    ]
}

/// How a builtin stage writes one of its descriptors.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WritePolicy {
    /// The builtin writes each chunk through the descriptor as it produces it.
    Direct,
    /// The stage's write operation writes the bytes after the builtin returns.
    Deferred,
}

/// How a builtin stage writes its standard output and standard error.
#[derive(Clone, Copy)]
pub(crate) struct StageOutputPolicy {
    /// The policy of the stage's standard output.
    pub(crate) out: WritePolicy,
    /// The policy of the stage's standard error.
    pub(crate) err: WritePolicy,
}

impl StageOutputPolicy {
    /// The policy of a stage whose output its write operation writes.
    pub(crate) fn deferred() -> Self {
        StageOutputPolicy {
            out: WritePolicy::Deferred,
            err: WritePolicy::Deferred,
        }
    }
}

/// The kind of destination a descriptor names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DescriptorKind {
    /// A regular file or a device, which has no reader that can wait for the writer.
    File,
    /// A pipe, whose reader may be a task of this shell or another process.
    Pipe,
    /// A destination this shell does not write through: a socket, a directory, or none.
    Other,
}

/// Return the kind of destination `fd` names.
fn descriptor_kind(fd: RawFd) -> DescriptorKind {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fstat(2)` reads only the descriptor number and writes the structure it is given.
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
        return DescriptorKind::Other;
    }
    // SAFETY: `fstat` succeeded, so it initialised the structure.
    let stat = unsafe { stat.assume_init() };
    match stat.st_mode & libc::S_IFMT {
        libc::S_IFREG | libc::S_IFCHR | libc::S_IFBLK => DescriptorKind::File,
        libc::S_IFIFO => DescriptorKind::Pipe,
        _ => DescriptorKind::Other,
    }
}

/// Decide how a builtin stage's descriptors are written.
///
/// A write through a descriptor whose consumer does not wait for the writing task to yield blocks
/// only that task, so the descriptor's own buffer is the only buffer and the stage's output is not
/// materialised. A pipe whose reader the shell evaluates would deadlock a blocking write, and a
/// background job's pipe must not block the shell, so those are written by the stage's write
/// operation instead.
pub(crate) fn stage_output_policy(
    job: &Job,
    process: &Process,
    io_chain: &IoChain,
) -> StageOutputPolicy {
    let [_, out, err] = captured_destinations(io_chain);
    StageOutputPolicy {
        out: write_policy(job, process, io_chain, &out),
        err: write_policy(job, process, io_chain, &err),
    }
}

/// Decide how the stage writes `destination`.
fn write_policy(
    job: &Job,
    process: &Process,
    io_chain: &IoChain,
    destination: &CaptureDestination,
) -> WritePolicy {
    let CaptureDestination::Descriptor(fd) = destination else {
        return WritePolicy::Deferred;
    };
    match descriptor_kind(*fd) {
        DescriptorKind::File => WritePolicy::Direct,
        DescriptorKind::Pipe
            if job.is_foreground() && pipe_reader_is_process(job, process, io_chain, *fd) =>
        {
            WritePolicy::Direct
        }
        DescriptorKind::Pipe | DescriptorKind::Other => WritePolicy::Deferred,
    }
}

/// Return whether the pipe `fd` reads into a process the stage feeds, rather than into a task.
fn pipe_reader_is_process(job: &Job, process: &Process, io_chain: &IoChain, fd: RawFd) -> bool {
    if process.is_last_in_job {
        // The reader is outside this job; the stage's write operation writes the bytes with the
        // scheduler stepping it, so an unknown reader never blocks the shell.
        return false;
    }
    let Some(output) = io_chain.io_for_fd(process.pipe_write_fd) else {
        return false;
    };
    if output.io_mode() != IoMode::Pipe || output.source_fd() != fd {
        return false;
    }
    let Some(index) = job
        .processes()
        .iter()
        .position(|candidate| std::ptr::eq(candidate, process))
    else {
        return false;
    };
    // A shell-evaluated reader is advanced by the task the writer would block, so only an external
    // process reads the pipe without waiting for the writer to yield.
    job.processes()
        .get(index + 1)
        .is_some_and(|next| matches!(next.typ, ProcessType::External))
}

/// Decide how the stage the current task evaluates writes its descriptors.
pub(crate) fn current_stage_output_policy(
    parser: &Parser,
    io_chain: &IoChain,
) -> StageOutputPolicy {
    let Some((job, process_index)) = parser.current_stage_process() else {
        return StageOutputPolicy::deferred();
    };
    let Some(process) = job.processes().get(process_index) else {
        return StageOutputPolicy::deferred();
    };
    stage_output_policy(&job, process, io_chain)
}

/// Return the destinations the resuming command writes through, as a context for a resumed task.
///
/// The last chain entry of each descriptor number is kept, so the segment resolves a destination
/// exactly as the resuming command does. Descriptor 0 is left out: a resume does not replace a task's
/// input. The entry itself is kept, so a destination the shell holds in memory stays an in-memory
/// destination and keeps its element separation. Standard output and standard error are recorded as
/// the descriptor itself when the chain does not redirect them.
pub(crate) fn destination_context(io_chain: &IoChain) -> IoChain {
    let mut entries: Vec<IoDataRef> = Vec::new();
    for io in &io_chain.0 {
        let fd = io.fd();
        if fd == STDIN_FILENO {
            continue;
        }
        entries.retain(|entry| entry.fd() != fd);
        entries.push(Arc::clone(io));
    }
    IoChain(entries)
}

/// The output of a builtin stage of a task, with the write segments it produces.
pub(crate) struct TaskBuiltinOutput {
    out: OutputStream,
    err: OutputStream,
    out_destination: CaptureDestination,
    err_destination: CaptureDestination,
}

impl TaskBuiltinOutput {
    /// Capture the output of a builtin stage whose descriptors are `io_chain`, written as `policy`
    /// decides.
    pub(crate) fn new(io_chain: &IoChain, policy: StageOutputPolicy) -> TaskBuiltinOutput {
        fn output_stream(destination: &CaptureDestination, policy: WritePolicy) -> OutputStream {
            match destination {
                CaptureDestination::Discard => OutputStream::Null,
                CaptureDestination::Capture(buffer) => {
                    OutputStream::Buffered(BufferedOutputStream::new(buffer.clone()))
                }
                CaptureDestination::Descriptor(fd) => match policy {
                    WritePolicy::Direct => OutputStream::Direct(DirectOutputStream::new(
                        *fd,
                        descriptor_kind(*fd) == DescriptorKind::Pipe,
                    )),
                    WritePolicy::Deferred => OutputStream::Deferred(DeferredOutputStream::new()),
                },
            }
        }

        let [_, out_destination, err_destination] = captured_destinations(io_chain);
        TaskBuiltinOutput {
            out: output_stream(&out_destination, policy.out),
            err: output_stream(&err_destination, policy.err),
            out_destination,
            err_destination,
        }
    }

    /// Return the streams the builtin writes to.
    pub(crate) fn streams(&mut self) -> (&mut OutputStream, &mut OutputStream) {
        (&mut self.out, &mut self.err)
    }

    /// Return the transfers a write operation must complete.
    pub(crate) fn into_transfers(self) -> Vec<ByteTransfer> {
        let mut transfers = Vec::new();
        for (destination, stream) in [
            (self.out_destination, self.out),
            (self.err_destination, self.err),
        ] {
            let (CaptureDestination::Descriptor(fd), OutputStream::Deferred(capture)) =
                (&destination, stream)
            else {
                continue;
            };
            let bytes = capture.into_bytes();
            if !bytes.is_empty() {
                transfers.push(ByteTransfer::memory(
                    Arc::new(bytes),
                    TransferSink::Descriptor(*fd),
                ));
            }
        }
        transfers
    }
}

/// Run a builtin stage of a task, returning the status and the transfers a later write operation
/// must complete.
pub(crate) fn exec_builtin_process_for_task(
    parser: &mut Parser,
    j: &Job,
    p: &Process,
    io_chain: &IoChain,
) -> (ProcStatus, Vec<ByteTransfer>) {
    let policy = stage_output_policy(j, p, io_chain);
    let mut output = TaskBuiltinOutput::new(io_chain, policy);
    let performer = get_performer_for_builtin(p, j, io_chain);
    let (out_stream, err_stream) = output.streams();
    let status = performer(parser, Some(out_stream), Some(err_stream));
    p.status.set(status);
    (status, output.into_transfers())
}

/// The transfers that write the words a resume delivers, and nothing when there are none.
///
/// The words are the command's result. A stage that feeds a downstream pipe writes them to that
/// pipe as one record per line; otherwise they are the enclosing evaluation's output, and a
/// capture there keeps their explicit-element structure.
pub(crate) fn delivered_value_transfers(
    values: &[WString],
    destination: &PipelineResultDestination,
) -> Vec<ByteTransfer> {
    if values.is_empty() {
        return Vec::new();
    }
    match destination {
        PipelineResultDestination::Pipe(pipe) => {
            let mut bytes = Vec::new();
            for value in values {
                bytes.extend_from_slice(&wcs2bytes(value.as_utfstr()));
                bytes.push(b'\n');
            }
            vec![ByteTransfer::memory(
                Arc::new(bytes),
                TransferSink::Descriptor(pipe.as_raw_fd()),
            )]
        }
        PipelineResultDestination::Enclosing(enclosing_chain) => {
            let mut output = TaskBuiltinOutput::new(enclosing_chain, StageOutputPolicy::deferred());
            {
                let (out_stream, _) = output.streams();
                for value in values {
                    out_stream.append_with_separation(value, SeparationType::Explicitly, true);
                }
            }
            output.into_transfers()
        }
    }
}

/// The output a builtin stage writes after its operation returns.
#[derive(Clone)]
pub(crate) struct TaskWriteOperation {
    /// The transfers in the order the builtin produced them.
    pub(crate) transfers: Vec<ByteTransfer>,
    /// The transfer the write has reached.
    pub(crate) current: usize,
    /// The status the stage records, or `None` when the builtin leaves the previous status.
    pub(crate) status: Option<c_int>,
}

/// One blocking operation the stage the evaluator runs is completing.
///
/// The operation is part of the task's retained evaluation state: it is what the stage has left to
/// do when it waits, and the evaluator steps it whenever the task runs. A builtin that starts an
/// operation writes no captured output of its own; the operation produces the output.
pub(crate) enum StageOperation {
    /// The bytes the stage's builtin produced, written through the stage's descriptors.
    Write(TaskWriteOperation),
    /// The records the stage's read builtin receives.
    Read(Box<TaskReadOperation>),
    /// The recorded descriptors the stage's resume builtin moves.
    Resume(Box<ResumeOperation>),
    /// The events the stage's wait builtin observes.
    Wait(Box<TaskWaitOperation>),
    /// A terminal read the stage's read builtin waits to consume while its job is background.
    TerminalRead(Box<TerminalReadOperation>),
}

/// One `read` record a task is receiving from a descriptor.
pub(crate) struct TaskReadOperation {
    /// The read invocation whose records the task supplies.
    pub(crate) session: crate::builtins::read::ReadSession,
    /// The stage's descriptors.
    pub(crate) io_chain: IoChain,
    /// The record read so far.
    pub(crate) buffer: WString,
    /// The bytes of an incomplete UTF-8 character.
    pub(crate) unconsumed: Vec<u8>,
    /// The bytes of the record read so far.
    pub(crate) nbytes: usize,
}

/// A terminal read a background task holds until its job is foregrounded.
pub(crate) struct TerminalReadOperation {
    /// The read invocation the task resumes when the job is foregrounded.
    pub(crate) session: crate::builtins::read::ReadSession,
    /// The stage's descriptors.
    pub(crate) io_chain: IoChain,
}

/// Where a resumed segment's recorded output goes.
#[derive(Clone)]
pub(crate) enum ResumeDestination {
    /// A descriptor of the resuming command.
    Descriptor(RawFd),
    /// The command's output capture.
    Buffer(IoBuffer),
    /// The command discards the bytes.
    Discard,
}

/// One recorded descriptor the resuming command moves bytes across.
pub(crate) struct ResumeEndpoint {
    /// The shell's end of the recorded descriptor, while either side is open.
    pub(crate) shell_end: Option<Arc<OwnedFd>>,
    /// The side the suspended evaluation uses.
    pub(crate) direction: SuspensionDirection,
    /// The transfer of the recorded output to its destination, while more bytes may come.
    pub(crate) output: Option<ByteTransfer>,
    /// The transfer of the recorded input from its source, while the source has more to give.
    pub(crate) input: Option<ByteTransfer>,
    /// Whether the recorded input is fed from the command's standard input.
    pub(crate) stdin_fed: bool,
    /// Whether the recorded output has more bytes to come.
    pub(crate) output_open: bool,
    /// Whether the recorded input accepts more bytes.
    pub(crate) input_open: bool,
}

/// The command's standard input, copied to every recorded input that takes it.
///
/// The command form records its own standard input as descriptor 0 and each duplex binding as
/// another recorded input, and the resuming command feeds them all with one stream.
pub(crate) struct StdinFeed {
    /// The resuming command's standard input.
    pub(crate) source: RawFd,
    /// The chunk every recorded input that takes the command's standard input still has to take.
    pub(crate) chunk: Option<Arc<Vec<u8>>>,
    /// Whether the command's standard input has more bytes to give.
    pub(crate) open: bool,
}

/// The elements a resumed segment appends to a captured channel, and where they go.
pub(crate) struct CaptureForward {
    /// The captured elements, which the resuming destination takes as they are appended.
    pub(crate) buffer: Arc<IoBufferfill>,
    /// Where the elements go.
    pub(crate) destination: ResumeDestination,
    /// The bytes a descriptor destination has not taken yet.
    pub(crate) pending: Option<ByteTransfer>,
}

impl CaptureForward {
    /// Forward the elements appended since the last step, and the bytes still in flight.
    ///
    /// Return whether anything moved and the descriptor readiness the destination waits for.
    pub(crate) fn step(&mut self) -> (bool, Option<TransferWait>) {
        // The capture's pipe is normally read by the fd monitor. Read it here, so the elements a
        // producer has already written are ordered before the descriptor channels moved afterwards.
        self.buffer.drain_available();
        let mut moved = false;
        if let Some(transfer) = &mut self.pending {
            match transfer.step() {
                TransferStep::Wait(wait) => return (false, Some(wait)),
                TransferStep::Complete | TransferStep::Failed(_) => {
                    self.pending = None;
                    moved = true;
                }
            }
        }
        let elements = self.buffer.buffer().take_elements();
        if elements.is_empty() {
            return (moved, None);
        }
        match &self.destination {
            ResumeDestination::Buffer(buffer) => {
                for element in elements {
                    if !buffer.append(&element.contents, element.separation) {
                        break;
                    }
                }
                (true, None)
            }
            ResumeDestination::Descriptor(fd) => {
                let mut bytes = Vec::new();
                for element in elements {
                    bytes.extend_from_slice(&element.contents);
                }
                let mut transfer =
                    ByteTransfer::memory(Arc::new(bytes), TransferSink::Descriptor(*fd));
                match transfer.step() {
                    TransferStep::Wait(wait) => {
                        self.pending = Some(transfer);
                        (true, Some(wait))
                    }
                    TransferStep::Complete | TransferStep::Failed(_) => (true, None),
                }
            }
            ResumeDestination::Discard => (true, None),
        }
    }

    /// Return whether the destination still has bytes in flight.
    pub(crate) fn has_pending_bytes(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(ByteTransfer::has_pending_bytes)
    }
}

/// The descriptors a descriptor-only suspension moves while the scheduler runs.
pub(crate) struct ResumeOperation {
    /// The recorded descriptors and their destinations.
    pub(crate) endpoints: Vec<ResumeEndpoint>,
    /// The captured channels and their destinations.
    pub(crate) captures: Vec<CaptureForward>,
    /// The command's standard input when a recorded input takes it.
    pub(crate) stdin: Option<StdinFeed>,
    /// The job entry the suspension names, whose stop ends the move.
    pub(crate) job: Option<InternalJobId>,
    /// Whether writing the recorded output to its destination failed.
    pub(crate) failed: bool,
}

#[derive(Default, Clone)]
pub(crate) struct PartialPipes {
    /// Read end of the pipe.
    pub(crate) read: Option<Arc<OwnedFd>>,
    /// Write end of the pipe.
    pub(crate) write: Option<Arc<OwnedFd>>,
}

/// One shell-evaluated stage that its job's frames evaluate instead of a separate task.
#[derive(Clone)]
pub(crate) struct PendingStage {
    pub process_index: usize,
    /// The descriptors the stage's command writes through.
    pub chain: IoChain,
    /// The descriptors the stage's body evaluates under: the enclosing evaluation's redirections
    /// over the stage's own.
    pub(crate) evaluation_io: IoChain,
    /// Where the stage's result goes, recorded when the stage was launched.
    pub(crate) pipeline_result_destination: PipelineResultDestination,
    pub variable_assignments: Vec<crate::proc::ConcreteAssignment>,
}

/// Return the descriptors a background job inherits from `block_io`.
///
/// A background job does not write into the capture of the evaluation that started it, so the
/// capture's bufferfill is not inherited.
pub(crate) fn background_job_io(block_io: &IoChain) -> IoChain {
    let mut inherited = IoChain::new();
    for io in &block_io.0 {
        if io.io_mode() != IoMode::BufferFill {
            inherited.push(Arc::clone(io));
        }
    }
    inherited
}

/// Build the descriptors of one stage.
fn process_io_chain(
    parser: &mut Parser,
    p: &Process,
    mut chain: IoChain,
    pipes: PartialPipes,
    deferred_pipes: &PartialPipes,
) -> Option<IoChain> {
    if let Some(fd) = pipes.write {
        chain.push(Arc::new(IoPipe::new_shared(p.pipe_write_fd, false, fd)));
    }
    if !chain.append_from_specs(p.redirection_specs(), &parser.vars().get_pwd_slash()) {
        return None;
    }
    if let Some(fd) = pipes.read {
        chain.push(Arc::new(IoPipe::new_shared(STDIN_FILENO, true, fd)));
    }
    for afd in [&deferred_pipes.read, &deferred_pipes.write]
        .into_iter()
        .flatten()
    {
        chain.push(Arc::new(IoClose::new(afd.as_raw_fd())));
    }
    Some(chain)
}

/// Launch one stage, recording a shell-evaluated stage instead of running it.
///
/// `block_io` is the context the stage is launched in. The task's recorded descriptors are
/// composed beneath it, and the stage's own redirections are the evaluation context the stage's
/// body runs under; a task the stage starts inherits the former and evaluates under the latter.
pub(crate) fn launch_stage(
    parser: &mut Parser,
    j: &Job,
    p: &Process,
    block_io: IoChain,
    pipes: PartialPipes,
    deferred_pipes: &PartialPipes,
) -> Result<Option<PendingStage>, ()> {
    trace_if_enabled_with_args(parser, L!(""), p.argv());
    let output_pipe = if p.is_last_in_job {
        None
    } else {
        pipes.write.clone()
    };
    // The descriptors the stage inherits are the task's recorded descriptors beneath the context
    // it is launched in; the stage's own redirections are appended over both.
    let table_io = parser.descriptor_table().to_io_chain();
    let table_len = table_io.0.len();
    let mut inherited = table_io;
    inherited.append(&block_io);
    let inherited_len = inherited.0.len();
    let pipeline_result_destination = match &output_pipe {
        Some(pipe) => PipelineResultDestination::Pipe(Arc::clone(pipe)),
        None => PipelineResultDestination::Enclosing(inherited.clone()),
    };
    let chain = process_io_chain(parser, p, inherited, pipes, deferred_pipes).ok_or(())?;
    if std::env::var_os("FISH_TASK_DEBUG").is_some() {
        eprintln!(
            "DBG launch_stage '{}' chain={chain:?} task={}",
            p.argv0().unwrap_or_default(),
            p.is_task_stage()
        );
    }
    let stage_redirections = IoChain(chain.0[inherited_len..].to_vec());
    let evaluation_io = IoChain(chain.0[table_len..].to_vec());

    if !p.evaluates_block_statement() {
        parser.libdata_mut().exec_count += 1;
    }

    p.check_generations_before_launch();

    let assignments = p.variable_assignments.clone();
    let process_index = j
        .processes()
        .iter()
        .position(|candidate| std::ptr::eq(candidate, p))
        .expect("the stage belongs to the job");

    if p.is_task_stage() {
        exec_task_process(
            parser,
            j,
            p,
            block_io,
            stage_redirections,
            pipeline_result_destination,
        )?;
        return Ok(None);
    }

    match &p.typ {
        ProcessType::External => {
            let block_id = push_assignment_block(parser, &assignments);
            let result = exec_external_command(parser, j, p, &chain);
            pop_assignment_block(parser, block_id);
            result?;
            parser.mut_wait_handles().remove_by_pid(p.pid().unwrap());
            Ok(None)
        }
        ProcessType::Exec => panic!("an exec process appeared in a pipeline"),
        ProcessType::Builtin => Ok(Some(PendingStage {
            process_index,
            chain,
            evaluation_io,
            pipeline_result_destination,
            variable_assignments: assignments,
        })),
        ProcessType::Function { props } => {
            props
                .as_ref()
                .expect("a function stage records its properties");
            Ok(Some(PendingStage {
                process_index,
                chain,
                evaluation_io,
                pipeline_result_destination,
                variable_assignments: assignments,
            }))
        }
        ProcessType::BlockNode(_) => Ok(Some(PendingStage {
            process_index,
            chain,
            evaluation_io,
            pipeline_result_destination,
            variable_assignments: assignments,
        })),
    }
}

/// Push a block that holds a stage's variable assignments and set them.
pub(crate) fn push_assignment_block(
    parser: &mut Parser,
    assignments: &[crate::proc::ConcreteAssignment],
) -> Option<BlockId> {
    if assignments.is_empty() {
        return None;
    }
    let block_id = parser.push_block(Block::variable_assignment_block());
    for assignment in assignments {
        parser.set_var(
            &assignment.variable_name,
            ParserEnvSetMode::new(EnvMode::LOCAL_EXPORTED),
            assignment.values.clone(),
        );
    }
    Some(block_id)
}

/// Pop the block that holds a stage's variable assignments.
pub(crate) fn pop_assignment_block(parser: &mut Parser, block_id: Option<BlockId>) {
    if let Some(block_id) = block_id {
        parser.pop_block(block_id);
    }
}

// Do we have a fish internal process that pipes into a real process? If so, we are going to
// launch it last (if there's more than one, just the last one). That is to prevent buffering
// from blocking further processes. See #1396.
// Example:
//   for i in (seq 1 5); sleep 1; echo $i; end | cat
// This should show the output as it comes, not buffer until the end.
// Any such process (only one per job) will be called the "deferred" process.
pub(crate) fn get_deferred_process(j: &Job) -> Option<usize> {
    // Common case is no deferred proc.
    if j.processes().len() <= 1 {
        return None;
    }

    // Skip execs, which can only appear at the front.
    if matches!(j.processes()[0].typ, ProcessType::Exec) {
        return None;
    }

    // Find the last non-external process, and return it if it pipes into an external process.
    for (i, p) in j.processes().iter().enumerate().rev() {
        if !p.is_external() {
            return if p.is_last_in_job { None } else { Some(i) };
        }
    }
    None
}

/// Given that we failed to execute process `failed_proc` in job `job`, mark that process and
/// every subsequent process in the pipeline as aborted before launch.
pub(crate) fn abort_pipeline_from(job: &Job, offset: usize) {
    for p in job.processes().iter().skip(offset) {
        p.mark_aborted_before_launch();
    }
}

// Given that we are about to execute an exec() call, check if the parser is interactive and there
// are extant background jobs. If so, warn the user and do not exec().
// Return true if we should allow exec, false to disallow it.
pub(crate) fn allow_exec_with_background_jobs(parser: &mut Parser) -> bool {
    // If we're not interactive, we cannot warn.
    if !parser.is_interactive() {
        return true;
    }

    // Construct the list of running background jobs.
    let bgs = jobs_requiring_warning_on_exit(parser);
    if bgs.is_empty() {
        return true;
    }

    // Compare run counts, so we only warn once.
    let current_run_count = reader_run_count();
    let last_exec_run_count = &mut parser.libdata_mut().last_exec_run_counter;
    if isatty(STDIN_FILENO) && current_run_count - 1 != *last_exec_run_count {
        print_exit_warning_for_jobs(&bgs);
        *last_exec_run_count = current_run_count;
        false
    } else {
        hup_jobs(parser.jobs());
        true
    }
}

/// Populate `lst` with the output of `buffer`, perhaps splitting lines according to `split`.
fn populate_subshell_output(lst: &mut Vec<WString>, buffer: &SeparatedBuffer, split: bool) {
    // Walk over all the elements.
    for elem in buffer.elements() {
        let data = &elem.contents;
        if elem.is_explicitly_separated() {
            // Just append this one.
            lst.push(bytes2wcstring(data));
            continue;
        }

        // Not explicitly separated. We have to split it explicitly.
        assert!(
            !elem.is_explicitly_separated(),
            "should not be explicitly separated"
        );
        if split {
            let mut cursor = 0;
            while cursor < data.len() {
                // Look for the next separator.
                let stop = data[cursor..].iter().position(|c| *c == b'\n');
                let hit_separator = stop.is_some();
                // If it's not found, just use the end.
                let stop = stop.map_or(data.len(), |rel| cursor + rel);
                // Stop now points at the first character we do not want to copy.
                lst.push(bytes2wcstring(&data[cursor..stop]));

                // If we hit a separator, skip over it; otherwise we're at the end.
                cursor = stop + if hit_separator { 1 } else { 0 };
            }
        } else {
            // We're not splitting output, but we still want to trim off a trailing newline.
            let trailing_newline = if data.last() == Some(&b'\n') { 1 } else { 0 };
            lst.push(bytes2wcstring(&data[..data.len() - trailing_newline]));
        }
    }
}

/// What finishing one command substitution's capture produced.
pub(crate) struct SubshellEvaluation {
    /// The words the source's output produced, when the evaluation did not break expansion.
    pub(crate) words: Vec<WString>,
    /// Whether the evaluation breaks expansion.
    pub(crate) break_expand: bool,
    /// The status the evaluation reports.
    pub(crate) status: c_int,
}

/// Finish a command substitution's capture, applying the discard and split policy.
///
/// Return `Err` when the substitution breaks expansion with that status: its output exceeded the
/// read limit, or its capture could not be taken.
pub(crate) fn finish_subshell_capture(
    capture: Arc<IoBufferfill>,
    split_output: bool,
    break_expand: bool,
    status: c_int,
) -> Result<SubshellEvaluation, c_int> {
    let buffer = IoBufferfill::finish(capture);
    if buffer.discarded() {
        return Err(STATUS_READ_TOO_MUCH);
    }
    let mut words = vec![];
    if !break_expand {
        populate_subshell_output(&mut words, &buffer, split_output);
    }
    Ok(SubshellEvaluation {
        words,
        break_expand,
        status,
    })
}

/// Execute `cmd` in a subshell in `parser`. If `lst` is not null, populate it with the output.
/// Return $status in `out_status`.
/// If `job_group` is set, any spawned commands should join that job group.
/// If `apply_exit_status` is false, then reset $status back to its original value.
/// `is_subcmd` controls whether we apply a read limit.
/// `break_expand` is used to propagate whether the result should be "expansion breaking" in the
/// sense that subshells used during string expansion should halt that expansion. Return the value
/// of $status.
fn exec_subshell_internal(
    cmd: &wstr,
    parser: &mut Parser,
    job_group: Option<&JobGroupRef>,
    lst: Option<&mut Vec<WString>>,
    break_expand: &mut bool,
    apply_exit_status: bool,
    is_subcmd: bool,
) -> Result<(), ErrorCode> {
    let _scoped = parser.push_scope(move |s| {
        s.is_subshell = true;
        s.read_limit = if is_subcmd {
            READ_BYTE_LIMIT.load(Ordering::Relaxed)
        } else {
            0
        };
    });

    let prev_statuses = parser.last_statuses();
    let parser = &mut **ScopeGuard::new(parser, |parser| {
        if !apply_exit_status {
            parser.set_last_statuses(prev_statuses);
        }
    });

    let split_output = parser.vars().get_unless_empty(L!("IFS")).is_some();

    // IO buffer creation may fail (e.g. if we have too many open files to make a pipe), so this may
    // be null.
    let Ok(bufferfill) = IoBufferfill::create_opts(parser.scope().read_limit, STDOUT_FILENO) else {
        *break_expand = true;
        return Err(STATUS_CMD_ERROR);
    };

    // The substitution replaces its standard output with the capture and inherits the rest of the
    // enclosing evaluation's descriptors.
    let (context, _) = parser.current_task_evaluation_context();
    let mut io_chain = context;
    io_chain.push(bufferfill.clone());
    let eval_res = parser.eval_with(cmd, &io_chain, job_group, BlockType::Subst);
    let evaluation = match finish_subshell_capture(
        bufferfill,
        split_output,
        eval_res.break_expand,
        eval_res.status.status_value(),
    ) {
        Err(status) => {
            *break_expand = true;
            return Err(status);
        }
        Ok(evaluation) => evaluation,
    };

    if evaluation.break_expand {
        *break_expand = true;
        match evaluation.status {
            0 => return Ok(()),
            code => return Err(code),
        }
    }

    if let Some(lst) = lst {
        *lst = evaluation.words;
    }
    *break_expand = false;
    match evaluation.status {
        0 => Ok(()),
        code => Err(code),
    }
}
