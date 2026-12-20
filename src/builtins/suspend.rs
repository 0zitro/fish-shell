//! Implementation of the `suspend` builtin.

use super::prelude::*;
use crate::descriptor::{BindingOrigin, DescriptorScope, FdBinding, FdReferent};
use crate::fds::{heightenize_fd, make_autoclose_pipes, wopen_cloexec};
use crate::io::CapturePipe;
use crate::parse_constants::{ParseErrorList, ParseTreeFlags};
use crate::parse_tree::parse_source;
use crate::proc::{
    SuspensionDirection, SuspensionForm, SuspensionRecord, get_login, is_interactive_session,
};
use crate::wutil::perror_nix;
use fish_wcstringutil::join_strings;
use fish_widestring::{WExt as _, WString};
use libc::{F_GETFD, STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO};
use nix::fcntl::OFlag;
use nix::pty::openpty;
use nix::sys::signal::{Signal, kill};
use nix::sys::stat::Mode;
use nix::unistd::{dup, getpid};
use std::os::fd::{AsFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;

/// The descriptor layout a `--fd` binding creates.
enum FdSpecBackend {
    Pipe,
    Inherit {
        path: WString,
    },
    Pty,
    Socketpair,
    Pair {
        source_descriptor: RawFd,
        destination_descriptor: RawFd,
    },
}

impl FdSpecBackend {
    /// The direction a binding of this backend takes when the specification omits one.
    fn default_direction(&self) -> SuspensionDirection {
        match self {
            FdSpecBackend::Pipe => SuspensionDirection::Out,
            FdSpecBackend::Inherit { .. }
            | FdSpecBackend::Pty
            | FdSpecBackend::Socketpair
            | FdSpecBackend::Pair { .. } => SuspensionDirection::InOut,
        }
    }
}

/// One descriptor beyond the standard ones that the command form suspends.
struct FdSpec {
    /// The descriptor of the suspended pipeline.
    fd: RawFd,
    /// The direction of that descriptor in the suspended pipeline.
    direction: SuspensionDirection,
    /// The backend that creates or opens the descriptor.
    backend: FdSpecBackend,
}

/// Why a `--fd` specification is not accepted.
pub enum FdSpecError {
    /// The specification does not match `FD[:DIRECTION][=BACKEND]`.
    Malformed,
    /// The descriptor is one of 0, 1 or 2, which the command form suspends already.
    StandardDescriptor,
    /// A pipe binding names `inout`.
    InoutWithoutBackend,
    /// The backend is not one this layer accepts.
    UnknownBackend,
    /// A pair descriptor is not a distinct open descriptor above 2.
    InvalidPairDescriptor,
    /// The backend does not accept the direction.
    DirectionUnsupported,
}

impl TryFrom<&wstr> for SuspensionDirection {
    type Error = FdSpecError;

    fn try_from(text: &wstr) -> Result<Self, Self::Error> {
        match text {
            text if text == L!("in") => Ok(SuspensionDirection::In),
            text if text == L!("out") => Ok(SuspensionDirection::Out),
            text if text == L!("inout") => Ok(SuspensionDirection::InOut),
            _ => Err(FdSpecError::Malformed),
        }
    }
}

/// Parse one `--fd` specification, `FD[:DIRECTION][=BACKEND]`.
fn parse_fd_binding(specification: &wstr) -> Result<FdSpec, FdSpecError> {
    let (descriptor_text, backend_text) = match specification.find_char('=') {
        Some(equals) => (
            specification.slice_to(equals),
            Some(specification.slice_from(equals + 1)),
        ),
        None => (specification, None),
    };

    let (fd_text, direction_text) = match descriptor_text.find_char(':') {
        Some(colon) => (
            descriptor_text.slice_to(colon),
            Some(descriptor_text.slice_from(colon + 1)),
        ),
        None => (descriptor_text, None),
    };

    let Ok(fd) = fish_wcstol(fd_text) else {
        return Err(FdSpecError::Malformed);
    };
    let Ok(fd) = RawFd::try_from(fd) else {
        return Err(FdSpecError::Malformed);
    };
    if fd <= STDERR_FILENO {
        return Err(FdSpecError::StandardDescriptor);
    }

    let backend = match backend_text {
        None => FdSpecBackend::Pipe,
        Some(backend_text) => parse_binding_backend(backend_text)?,
    };

    let direction = match direction_text {
        None => backend.default_direction(),
        Some(text) => SuspensionDirection::try_from(text)?,
    };

    match &backend {
        FdSpecBackend::Pipe => {
            if direction == SuspensionDirection::InOut {
                return Err(FdSpecError::InoutWithoutBackend);
            }
        }
        FdSpecBackend::Pty | FdSpecBackend::Socketpair => {
            if direction != SuspensionDirection::InOut {
                return Err(FdSpecError::DirectionUnsupported);
            }
        }
        FdSpecBackend::Inherit { .. } | FdSpecBackend::Pair { .. } => {}
    }

    Ok(FdSpec {
        fd,
        direction,
        backend,
    })
}

/// Parse the backend part of a `--fd` specification.
fn parse_binding_backend(text: &wstr) -> Result<FdSpecBackend, FdSpecError> {
    if text == L!("pty") {
        return Ok(FdSpecBackend::Pty);
    }
    if text == L!("socketpair") {
        return Ok(FdSpecBackend::Socketpair);
    }
    if let Some(descriptors) = text.strip_prefix(L!("pair:")) {
        return parse_pair_backend(descriptors);
    }
    let Some(path) = text.strip_prefix(L!("inherit:")) else {
        return Err(FdSpecError::UnknownBackend);
    };
    if path.is_empty() {
        return Err(FdSpecError::Malformed);
    }
    Ok(FdSpecBackend::Inherit {
        path: path.to_owned(),
    })
}

/// Return whether `fd` names an open descriptor.
///
/// A user-supplied raw descriptor may be closed, so it cannot be wrapped in a
/// `BorrowedFd`: that type asserts validity for its lifetime. `fcntl(F_GETFD)`
/// inspects the descriptor table without dereferencing memory and reports
/// `EBADF` for a closed descriptor, so it is the safe operation for this check.
fn descriptor_is_open(fd: RawFd) -> bool {
    // SAFETY: `fcntl(F_GETFD)` accepts any non-negative descriptor number and
    // only reads the descriptor table; it dereferences no Rust value.
    unsafe { libc::fcntl(fd, F_GETFD) >= 0 }
}

/// Parse the two descriptor numbers of a `pair:S:D` backend.
fn parse_pair_backend(text: &wstr) -> Result<FdSpecBackend, FdSpecError> {
    let Some(colon) = text.find_char(':') else {
        return Err(FdSpecError::InvalidPairDescriptor);
    };
    let Ok(source_descriptor) = fish_wcstol(text.slice_to(colon)) else {
        return Err(FdSpecError::InvalidPairDescriptor);
    };
    let Ok(destination_descriptor) = fish_wcstol(text.slice_from(colon + 1)) else {
        return Err(FdSpecError::InvalidPairDescriptor);
    };
    let (Ok(source_descriptor), Ok(destination_descriptor)) = (
        RawFd::try_from(source_descriptor),
        RawFd::try_from(destination_descriptor),
    ) else {
        return Err(FdSpecError::InvalidPairDescriptor);
    };
    if source_descriptor <= STDERR_FILENO
        || destination_descriptor <= STDERR_FILENO
        || source_descriptor == destination_descriptor
        || !descriptor_is_open(source_descriptor)
        || !descriptor_is_open(destination_descriptor)
    {
        return Err(FdSpecError::InvalidPairDescriptor);
    }
    Ok(FdSpecBackend::Pair {
        source_descriptor,
        destination_descriptor,
    })
}

/// Suspend the current shell, a stream on its standard input, or a command pipeline.
///
/// The shell stops itself with `SIGSTOP` rather than `SIGTSTP`: an interactive shell ignores
/// `SIGTSTP`, and the stop is what returns control to the controlling process. `SIGCONT` resumes
/// the shell.
///
/// When standard input is directly redirected, the command records the shell's own copy of the
/// input descriptor as a suspension and writes the handle that denotes it. The input is the stream
/// a pipe delivers, whatever stage follows.
///
/// When operands are present, the joined source is one evaluation: the command starts it as one
/// background task with descriptors 0, 1 and 2 replaced by pipes whose shell ends are recorded, and
/// writes the handle.
pub fn suspend(parser: &mut Parser, streams: &mut IoStreams, argv: &mut [&wstr]) -> BuiltinResult {
    let cmd = argv[0];

    let shortopts: &wstr = L!("+fh");
    let longopts: &[WOption] = &[
        wopt(L!("fd"), ArgType::RequiredArgument, 'd'),
        wopt(L!("force"), ArgType::NoArgument, 'f'),
        wopt(L!("help"), ArgType::NoArgument, 'h'),
    ];

    let mut force = false;
    let mut print_help = false;
    let mut bindings: Vec<FdSpec> = Vec::new();
    let mut w = WGetopter::new(shortopts, longopts, argv);
    while let Some(c) = w.next_opt() {
        match c {
            'd' => {
                let specification = w.woptarg.expect("WGetopter provides the argument of --fd");
                match parse_fd_binding(specification) {
                    Ok(binding) => {
                        if bindings.iter().any(|existing| existing.fd == binding.fd) {
                            streams.err.appendln(&wgettext_fmt!(
                                "suspend: %s: descriptor bound twice",
                                specification
                            ));
                            return Err(STATUS_INVALID_ARGS);
                        }
                        bindings.push(binding);
                    }
                    Err(FdSpecError::Malformed) => {
                        streams.err.appendln(&wgettext_fmt!(
                            "suspend: %s: expected FD[:in|out|inout][=BACKEND]",
                            specification
                        ));
                        return Err(STATUS_INVALID_ARGS);
                    }
                    Err(FdSpecError::StandardDescriptor) => {
                        streams.err.appendln(&wgettext_fmt!(
                            "suspend: %s: standard descriptors are suspended already",
                            specification
                        ));
                        return Err(STATUS_INVALID_ARGS);
                    }
                    Err(FdSpecError::InoutWithoutBackend) => {
                        streams.err.appendln(&wgettext_fmt!(
                            "suspend: %s: inout requires a backend",
                            specification
                        ));
                        return Err(STATUS_INVALID_ARGS);
                    }
                    Err(FdSpecError::UnknownBackend) => {
                        streams.err.appendln(&wgettext_fmt!(
                            "suspend: %s: unknown backend",
                            specification
                        ));
                        return Err(STATUS_INVALID_ARGS);
                    }
                    Err(FdSpecError::InvalidPairDescriptor) => {
                        streams.err.appendln(&wgettext_fmt!(
                            "suspend: %s: invalid pair descriptor",
                            specification
                        ));
                        return Err(STATUS_INVALID_ARGS);
                    }
                    Err(FdSpecError::DirectionUnsupported) => {
                        streams.err.appendln(&wgettext_fmt!(
                            "suspend: %s: direction unsupported by backend",
                            specification
                        ));
                        return Err(STATUS_INVALID_ARGS);
                    }
                }
            }
            'f' => {
                force = true;
            }
            'h' => {
                print_help = true;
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

    if print_help {
        builtin_print_help(parser, streams, cmd);
        return Ok(SUCCESS);
    }

    let source_words = &w.argv[w.wopt_index..];
    if !source_words.is_empty() {
        return suspend_command_pipeline(parser, streams, source_words, &bindings);
    }
    if !bindings.is_empty() {
        streams
            .err
            .appendln(wgettext!("suspend: --fd requires a source pipeline"));
        return Err(STATUS_INVALID_ARGS);
    }

    if streams.stdin_is_directly_redirected {
        let Some(stdin_file) = streams.stdin_file.as_ref() else {
            streams
                .err
                .appendln(wgettext!("Cannot suspend a closed standard input"));
            return Err(STATUS_CMD_ERROR);
        };
        let shell_end = match dup(stdin_file.as_fd()) {
            Ok(shell_end) => shell_end,
            Err(err) => {
                perror_nix("dup", err);
                return Err(STATUS_CMD_ERROR);
            }
        };
        let suspension = SuspensionRecord::new(SuspensionForm::Stream);
        suspension.record_descriptor(STDIN_FILENO, SuspensionDirection::Out, shell_end);
        let job = parser
            .pending_stage_job()
            .or_else(|| parser.current_stage_job());
        if std::env::var_os("FISH_TASK_DEBUG").is_some() {
            eprintln!(
                "DBG stream suspend: job={job:?} pending={:?} current={:?}",
                parser.pending_stage_job(),
                parser.current_stage_job()
            );
        }
        if let Some(job) = job {
            suspension.record_job(job);
        }
        let handle = parser.add_suspension(Arc::new(suspension));
        // The producing job is stopped for the record's whole life; the consumer that resumes the
        // record continues it. A process stage has no task state to stop here.
        if let Some(job) = job.and_then(|job| parser.job_with_internal_id(job)) {
            parser.suspend_job_tasks(&job);
        }
        streams.out.appendln(&handle.to_wstring());
        return Ok(SUCCESS);
    }

    if !parser.current_task_is_evaluation_root() {
        if std::env::var_os("FISH_TASK_DEBUG").is_some() {
            eprintln!(
                "DBG suspend task: native_held={} status={}",
                parser.current_task_frames_held_natively(),
                parser.last_status()
            );
        }
        // A task suspends its own evaluation: the suspension retains the frames that continue it,
        // and a resume writes the handle to the standard output of the `suspend` command.
        if parser.current_task_frames_held_natively() {
            streams.err.appendln(wgettext!(
                "suspend: a task cannot suspend inside a nested evaluation"
            ));
            return Err(STATUS_CMD_ERROR);
        }
        let (handle, suspension) = parser
            .transition_current_task_state()
            .expect("the current task has its identity");
        streams.out.appendln(&handle.to_wstring());
        parser.request_task_suspension(suspension);
        // The suspended command keeps the status it was given; the values a resume delivers are
        // data, not status.
        return BuiltinResult::from_dynamic(parser.last_status());
    }

    if !force && get_login() && is_interactive_session() {
        streams
            .err
            .appendln(wgettext!("Refusing to suspend interactive login shell."));
        streams.err.appendln(wgettext!(
            "Use --force to override. This might hang your terminal."
        ));
        return Err(STATUS_CMD_ERROR);
    }

    let shell_pid = getpid();
    if is_interactive_session() {
        streams.out.appendln(&wgettext_fmt!(
            "Suspending %d: run kill -CONT %d from another terminal to resume",
            shell_pid.as_raw(),
            shell_pid.as_raw()
        ));
    }

    match kill(shell_pid, Signal::SIGSTOP) {
        Ok(()) => Ok(SUCCESS),
        Err(err) => {
            perror_nix("kill", err);
            Err(STATUS_CMD_ERROR)
        }
    }
}

/// Start the joined source as one evaluation with descriptors 0, 1 and 2 suspended and every
/// `--fd` binding suspended besides.
///
/// The record describes the descriptors of the whole evaluation: every statement the source
/// evaluates writes its recorded descriptors into the shell ends of the pipes. The source is one
/// task: its background job's single stage is the `eval` builtin, which evaluates the joined source
/// in that stage's task, so every statement belongs to the same background task and a `suspend` in
/// any of them suspends that task rather than the shell. The command does not wait for the task; the
/// handle is written once the source job exists, and its suspensions are separate records minted
/// when the source reaches them.
fn suspend_command_pipeline(
    parser: &mut Parser,
    streams: &mut IoStreams,
    source_words: &[&wstr],
    bindings: &[FdSpec],
) -> BuiltinResult {
    let source = join_strings(source_words, ' ');

    let mut errors = ParseErrorList::new();
    let Some(parsed_source) =
        parse_source(source.clone(), ParseTreeFlags::default(), Some(&mut errors))
    else {
        eprintf!("%s", parser.get_backtrace(&source, &errors));
        return Err(STATUS_INVALID_ARGS);
    };

    let Ok(stdin_pipe) = make_autoclose_pipes() else {
        perror_nix("pipe", nix::Error::last());
        return Err(STATUS_CMD_ERROR);
    };
    let Ok(stdout_capture_pipe) = CapturePipe::create(0) else {
        perror_nix("pipe", nix::Error::last());
        return Err(STATUS_CMD_ERROR);
    };
    let Ok(stderr_capture_pipe) = CapturePipe::create(0) else {
        perror_nix("pipe", nix::Error::last());
        return Err(STATUS_CMD_ERROR);
    };

    let mut inherited = DescriptorScope::new();
    let mut overlay = DescriptorScope::new();
    inherited = inherited.push_binding(FdBinding::new(
        STDIN_FILENO,
        Some(FdReferent::descriptor(Arc::new(stdin_pipe.read))),
        BindingOrigin::Redirection,
    ));
    overlay = overlay.push_binding(FdBinding::new(
        STDOUT_FILENO,
        Some(FdReferent::capture_pipe(Arc::clone(&stdout_capture_pipe))),
        BindingOrigin::Redirection,
    ));
    overlay = overlay.push_binding(FdBinding::new(
        STDERR_FILENO,
        Some(FdReferent::capture_pipe(Arc::clone(&stderr_capture_pipe))),
        BindingOrigin::Redirection,
    ));

    // The source writes through the shell's streams when it is shell code, so its standard output
    // and standard error are recorded as captured elements, which keep the separation of each
    // element. An external process in the source writes through the capture pipe's descriptor and
    // its bytes are inferred elements, exactly as in a command substitution.
    let suspension = Arc::new(SuspensionRecord::new(SuspensionForm::Command));
    suspension.record_descriptor(STDIN_FILENO, SuspensionDirection::In, stdin_pipe.write);
    suspension.record_capture_pipe(STDOUT_FILENO, SuspensionDirection::Out, stdout_capture_pipe);
    suspension.record_capture_pipe(STDERR_FILENO, SuspensionDirection::Out, stderr_capture_pipe);

    for binding in bindings {
        match &binding.backend {
            FdSpecBackend::Pipe => {
                let Ok(pipes) = make_autoclose_pipes() else {
                    perror_nix("pipe", nix::Error::last());
                    return Err(STATUS_CMD_ERROR);
                };
                match binding.direction {
                    SuspensionDirection::Out => {
                        inherited = inherited.push_binding(FdBinding::new(
                            binding.fd,
                            Some(FdReferent::descriptor(Arc::new(pipes.write))),
                            BindingOrigin::Redirection,
                        ));
                        suspension.record_descriptor(
                            binding.fd,
                            SuspensionDirection::Out,
                            pipes.read,
                        );
                    }
                    SuspensionDirection::In => {
                        inherited = inherited.push_binding(FdBinding::new(
                            binding.fd,
                            Some(FdReferent::descriptor(Arc::new(pipes.read))),
                            BindingOrigin::Redirection,
                        ));
                        suspension.record_descriptor(
                            binding.fd,
                            SuspensionDirection::In,
                            pipes.write,
                        );
                    }
                    SuspensionDirection::InOut => panic!("pipe binding rejects inout"),
                }
            }
            FdSpecBackend::Inherit { path } => {
                let flags = match binding.direction {
                    SuspensionDirection::In => OFlag::O_RDONLY,
                    SuspensionDirection::Out => OFlag::O_WRONLY,
                    SuspensionDirection::InOut => OFlag::O_RDWR,
                };
                let Ok(file) = wopen_cloexec(path, flags, Mode::empty()) else {
                    streams
                        .err
                        .appendln(&wgettext_fmt!("suspend: %s: cannot open", &path));
                    return Err(STATUS_CMD_ERROR);
                };
                inherited = inherited.push_binding(FdBinding::new(
                    binding.fd,
                    Some(FdReferent::descriptor(Arc::new(OwnedFd::from(file)))),
                    BindingOrigin::Redirection,
                ));
            }
            FdSpecBackend::Pty => {
                let Ok(pty) = openpty(None, None) else {
                    perror_nix("openpty", nix::Error::last());
                    return Err(STATUS_CMD_ERROR);
                };
                let Ok(slave) = heightenize_fd(pty.slave, false) else {
                    return Err(STATUS_CMD_ERROR);
                };
                let Ok(master) = heightenize_fd(pty.master, false) else {
                    return Err(STATUS_CMD_ERROR);
                };
                inherited = inherited.push_binding(FdBinding::new(
                    binding.fd,
                    Some(FdReferent::descriptor(Arc::new(slave))),
                    BindingOrigin::Redirection,
                ));
                suspension.record_descriptor(binding.fd, SuspensionDirection::InOut, master);
            }
            FdSpecBackend::Socketpair => {
                let Ok((source_endpoint, record_endpoint)) = UnixStream::pair() else {
                    perror_nix("socketpair", nix::Error::last());
                    return Err(STATUS_CMD_ERROR);
                };
                let Ok(source_endpoint) = heightenize_fd(OwnedFd::from(source_endpoint), true)
                else {
                    return Err(STATUS_CMD_ERROR);
                };
                let Ok(record_endpoint) = heightenize_fd(OwnedFd::from(record_endpoint), true)
                else {
                    return Err(STATUS_CMD_ERROR);
                };
                inherited = inherited.push_binding(FdBinding::new(
                    binding.fd,
                    Some(FdReferent::descriptor(Arc::new(source_endpoint))),
                    BindingOrigin::Redirection,
                ));
                suspension.record_descriptor(
                    binding.fd,
                    SuspensionDirection::InOut,
                    record_endpoint,
                );
            }
            FdSpecBackend::Pair {
                source_descriptor,
                destination_descriptor,
            } => {
                // SAFETY: `parse_pair_backend` verified that the descriptor is
                // open; the binding takes ownership of it as the source endpoint
                // so the peer can observe end of file when the source exits.
                let Ok(source_endpoint) =
                    heightenize_fd(unsafe { OwnedFd::from_raw_fd(*source_descriptor) }, false)
                else {
                    return Err(STATUS_CMD_ERROR);
                };
                // SAFETY: `parse_pair_backend` verified that the descriptor is
                // open; the record takes ownership of it and closes it on drop.
                let Ok(destination_endpoint) = heightenize_fd(
                    unsafe { OwnedFd::from_raw_fd(*destination_descriptor) },
                    false,
                ) else {
                    return Err(STATUS_CMD_ERROR);
                };
                inherited = inherited.push_binding(FdBinding::new(
                    binding.fd,
                    Some(FdReferent::descriptor(Arc::new(source_endpoint))),
                    BindingOrigin::Redirection,
                ));
                suspension.record_descriptor(binding.fd, binding.direction, destination_endpoint);
            }
        }
    }

    // The source is one evaluation in one task: its job's single stage is the `eval` builtin, whose
    // task evaluates the joined source. The record names that job and its recorded descriptors; the
    // handle is written once the job exists. The source task keeps its own state handle, so a
    // `suspend` in the source publishes the identity of that later state rather than reusing the
    // command form's handle.
    let job = crate::exec::start_builtin_task_job(
        parser,
        parsed_source,
        source.clone(),
        vec![L!("eval").to_owned(), source],
        inherited,
        overlay,
    );
    suspension.record_job(job.internal_job_id);
    let handle = parser.add_suspension(Arc::clone(&suspension));
    streams.out.appendln(&handle.to_wstring());
    Ok(SUCCESS)
}
