//! Implementation of the `suspend` builtin.

use super::prelude::*;
use crate::descriptor::{BindingOrigin, DescriptorScope, FdBinding, FdReferent, FdResource};
use crate::fds::{heightenize_fd, make_autoclose_pipes, wopen_cloexec};
use crate::io::CapturePipe;
use crate::parse_constants::{ParseErrorList, ParseTreeFlags};
use crate::parse_tree::parse_source;
use crate::proc::{
    SuspensionDirection, SuspensionForm, SuspensionHandle, SuspensionRecord, SuspensionResolution,
    get_login, is_interactive_session,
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
use std::collections::{BTreeMap, BTreeSet};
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
    Recorded {
        handle: SuspensionHandle,
        source_descriptor: RawFd,
    },
}

impl FdSpecBackend {
    /// The direction a binding of this backend takes when the specification omits one.
    fn default_direction(&self) -> Option<SuspensionDirection> {
        match self {
            FdSpecBackend::Pipe => Some(SuspensionDirection::Out),
            FdSpecBackend::Inherit { .. }
            | FdSpecBackend::Pty
            | FdSpecBackend::Socketpair
            | FdSpecBackend::Pair { .. } => Some(SuspensionDirection::InOut),
            FdSpecBackend::Recorded { .. } => None,
        }
    }
}

/// How a parsed `--fd` specification determines its target direction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FdSpecDirection {
    /// The direction is explicit or the backend's fixed default.
    Fixed(SuspensionDirection),
    /// The direction is the dual of the recorded source, checked at construction.
    RecordedDual,
}

/// One descriptor beyond the standard ones that the command form suspends.
struct FdSpec {
    /// The specification text, retained for a diagnosis made after parsing.
    specification: WString,
    /// The descriptor of the suspended pipeline.
    fd: RawFd,
    /// How the direction of that descriptor is determined.
    direction: FdSpecDirection,
    /// The backend that creates or opens the descriptor.
    backend: FdSpecBackend,
}

/// Why a `--fd` specification is not accepted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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
    /// The recorded backend's handle is not a suspension handle.
    InvalidRecordedHandle,
    /// The recorded backend's source descriptor is not a descriptor number.
    InvalidRecordedDescriptor,
    /// The recorded source handle denotes no suspension.
    UnknownRecordedSuspension,
    /// The recorded source suspension has been consumed.
    ConsumedRecordedSuspension,
    /// The recorded source suspension is not a command-form suspension.
    RecordedSuspensionNotCommand,
    /// The recorded source has no descriptor at the selected number.
    MissingRecordedDescriptor,
    /// The recorded source entry is a capture rather than a descriptor.
    RecordedDescriptorIsCapture,
    /// The explicit direction is not the dual of the recorded direction.
    RecordedDirectionMismatch,
    /// Two bindings select the same recorded descriptor.
    DuplicateRecordedDescriptor,
}

impl FdSpec {
    /// Return the direction fixed by the specification or the backend.
    fn fixed_direction(&self) -> SuspensionDirection {
        match self.direction {
            FdSpecDirection::Fixed(direction) => direction,
            FdSpecDirection::RecordedDual => {
                unreachable!("a non-recorded binding has a fixed direction")
            }
        }
    }
}

/// A recorded descriptor resolved for adoption by a constructed task.
struct RecordedDescriptor {
    record: Arc<SuspensionRecord>,
    source_descriptor: RawFd,
    source_direction: SuspensionDirection,
}

impl RecordedDescriptor {
    /// Take the validated descriptor from its source record.
    fn take(self) -> Arc<OwnedFd> {
        let (direction, resource) = self
            .record
            .take_descriptor(self.source_descriptor)
            .expect("a resolved recorded descriptor remains recorded");
        debug_assert_eq!(direction, self.source_direction);
        match resource {
            FdResource::Descriptor(descriptor) => descriptor,
            FdResource::CapturePipe(_) => {
                unreachable!("a resolved recorded descriptor is a descriptor")
            }
        }
    }
}

/// A `--fd` specification whose recorded source could not be resolved.
struct FdSpecRejection {
    specification: WString,
    error: FdSpecError,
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

    let Some(fd) = parse_descriptor_number(fd_text) else {
        return Err(FdSpecError::Malformed);
    };
    if fd <= STDERR_FILENO {
        return Err(FdSpecError::StandardDescriptor);
    }

    let backend = match backend_text {
        None => FdSpecBackend::Pipe,
        Some(backend_text) => parse_binding_backend(backend_text, fd)?,
    };

    let direction = match direction_text {
        None => match backend.default_direction() {
            Some(direction) => FdSpecDirection::Fixed(direction),
            None => FdSpecDirection::RecordedDual,
        },
        Some(text) => FdSpecDirection::Fixed(SuspensionDirection::try_from(text)?),
    };

    if let FdSpecDirection::Fixed(direction) = direction {
        validate_fixed_backend_direction(&backend, direction)?;
    }

    Ok(FdSpec {
        specification: specification.to_owned(),
        fd,
        direction,
        backend,
    })
}

/// Parse the backend part of a `--fd` specification.
fn parse_binding_backend(
    text: &wstr,
    target_descriptor: RawFd,
) -> Result<FdSpecBackend, FdSpecError> {
    if text == L!("pty") {
        return Ok(FdSpecBackend::Pty);
    }
    if text == L!("socketpair") {
        return Ok(FdSpecBackend::Socketpair);
    }
    if let Some(descriptors) = text.strip_prefix(L!("pair:")) {
        return parse_pair_backend(descriptors);
    }
    if let Some(recorded) = text.strip_prefix(L!("recorded:")) {
        return parse_recorded_backend(recorded, target_descriptor);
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

/// Refuse a fixed direction the backend does not accept.
fn validate_fixed_backend_direction(
    backend: &FdSpecBackend,
    direction: SuspensionDirection,
) -> Result<(), FdSpecError> {
    match backend {
        FdSpecBackend::Pipe if direction == SuspensionDirection::InOut => {
            Err(FdSpecError::InoutWithoutBackend)
        }
        FdSpecBackend::Pty | FdSpecBackend::Socketpair
            if direction != SuspensionDirection::InOut =>
        {
            Err(FdSpecError::DirectionUnsupported)
        }
        _ => Ok(()),
    }
}

/// Parse `HANDLE[:SOURCE_FD]` of a `recorded:` backend.
fn parse_recorded_backend(
    text: &wstr,
    target_descriptor: RawFd,
) -> Result<FdSpecBackend, FdSpecError> {
    let (handle_text, source_text) = match text.find_char(':') {
        Some(colon) => (text.slice_to(colon), Some(text.slice_from(colon + 1))),
        None => (text, None),
    };
    let Some(handle) = SuspensionHandle::parse(handle_text) else {
        return Err(FdSpecError::InvalidRecordedHandle);
    };
    let source_descriptor = match source_text {
        Some(text) => {
            parse_descriptor_number(text).ok_or(FdSpecError::InvalidRecordedDescriptor)?
        }
        None => target_descriptor,
    };
    Ok(FdSpecBackend::Recorded {
        handle,
        source_descriptor,
    })
}

/// Parse a non-negative descriptor number.
fn parse_descriptor_number(text: &wstr) -> Option<RawFd> {
    let value = fish_wcstol(text).ok()?;
    let descriptor = RawFd::try_from(value).ok()?;
    (descriptor >= 0).then_some(descriptor)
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
    let (Some(source_descriptor), Some(destination_descriptor)) = (
        parse_descriptor_number(text.slice_to(colon)),
        parse_descriptor_number(text.slice_from(colon + 1)),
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

/// Report why one `--fd` specification is refused.
fn report_fd_spec_error(
    streams: &mut IoStreams,
    specification: &wstr,
    error: FdSpecError,
) -> BuiltinResult {
    match error {
        FdSpecError::Malformed => streams.err.appendln(&wgettext_fmt!(
            "suspend: %s: expected FD[:in|out|inout][=BACKEND]",
            specification
        )),
        FdSpecError::StandardDescriptor => streams.err.appendln(&wgettext_fmt!(
            "suspend: %s: standard descriptors are suspended already",
            specification
        )),
        FdSpecError::InoutWithoutBackend => streams.err.appendln(&wgettext_fmt!(
            "suspend: %s: inout requires a backend",
            specification
        )),
        FdSpecError::UnknownBackend => streams.err.appendln(&wgettext_fmt!(
            "suspend: %s: unknown backend",
            specification
        )),
        FdSpecError::InvalidPairDescriptor => streams.err.appendln(&wgettext_fmt!(
            "suspend: %s: invalid pair descriptor",
            specification
        )),
        FdSpecError::DirectionUnsupported => streams.err.appendln(&wgettext_fmt!(
            "suspend: %s: direction unsupported by backend",
            specification
        )),
        FdSpecError::InvalidRecordedHandle => streams.err.appendln(&wgettext_fmt!(
            "suspend: %s: expected a suspension handle after recorded:",
            specification
        )),
        FdSpecError::InvalidRecordedDescriptor => streams.err.appendln(&wgettext_fmt!(
            "suspend: %s: invalid recorded descriptor",
            specification
        )),
        FdSpecError::UnknownRecordedSuspension => streams.err.appendln(&wgettext_fmt!(
            "suspend: %s: the recorded suspension is unknown",
            specification
        )),
        FdSpecError::ConsumedRecordedSuspension => streams.err.appendln(&wgettext_fmt!(
            "suspend: %s: the recorded suspension is consumed",
            specification
        )),
        FdSpecError::RecordedSuspensionNotCommand => streams.err.appendln(&wgettext_fmt!(
            "suspend: %s: the recorded suspension is not a command-form suspension",
            specification
        )),
        FdSpecError::MissingRecordedDescriptor => streams.err.appendln(&wgettext_fmt!(
            "suspend: %s: the recorded suspension has no such descriptor",
            specification
        )),
        FdSpecError::RecordedDescriptorIsCapture => streams.err.appendln(&wgettext_fmt!(
            "suspend: %s: the recorded descriptor is a capture",
            specification
        )),
        FdSpecError::RecordedDirectionMismatch => streams.err.appendln(&wgettext_fmt!(
            "suspend: %s: the direction is not the dual of the recorded direction",
            specification
        )),
        FdSpecError::DuplicateRecordedDescriptor => streams.err.appendln(&wgettext_fmt!(
            "suspend: %s: the recorded descriptor is taken twice",
            specification
        )),
    };
    Err(STATUS_INVALID_ARGS)
}

/// Resolve every recorded `--fd` source against the parser's suspension table.
///
/// Return the resolved descriptors by target descriptor. No source entry is taken.
fn resolve_recorded_descriptors(
    parser: &Parser,
    bindings: &[FdSpec],
) -> Result<BTreeMap<RawFd, RecordedDescriptor>, FdSpecRejection> {
    let mut resolved = BTreeMap::new();
    let mut sources = BTreeSet::new();

    for binding in bindings {
        let FdSpecBackend::Recorded {
            handle,
            source_descriptor,
        } = &binding.backend
        else {
            continue;
        };
        let reject = |error| FdSpecRejection {
            specification: binding.specification.clone(),
            error,
        };
        if !sources.insert((*handle, *source_descriptor)) {
            return Err(reject(FdSpecError::DuplicateRecordedDescriptor));
        }
        let record = match parser.find_suspension(*handle) {
            SuspensionResolution::Available(record) => record,
            SuspensionResolution::Unknown => {
                return Err(reject(FdSpecError::UnknownRecordedSuspension));
            }
            SuspensionResolution::Consumed => {
                return Err(reject(FdSpecError::ConsumedRecordedSuspension));
            }
        };
        if record.form() != SuspensionForm::Command {
            return Err(reject(FdSpecError::RecordedSuspensionNotCommand));
        }
        let Some((source_direction, resource)) = record.recorded_entry(*source_descriptor) else {
            return Err(reject(FdSpecError::MissingRecordedDescriptor));
        };
        let FdResource::Descriptor(_) = resource else {
            return Err(reject(FdSpecError::RecordedDescriptorIsCapture));
        };
        let target_direction = source_direction.dual();
        if let FdSpecDirection::Fixed(direction) = binding.direction
            && direction != target_direction
        {
            return Err(reject(FdSpecError::RecordedDirectionMismatch));
        }
        resolved.insert(
            binding.fd,
            RecordedDescriptor {
                record,
                source_descriptor: *source_descriptor,
                source_direction,
            },
        );
    }

    Ok(resolved)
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
                    Err(error) => return report_fd_spec_error(streams, specification, error),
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

    let mut recorded = match resolve_recorded_descriptors(parser, bindings) {
        Ok(recorded) => recorded,
        Err(rejection) => {
            return report_fd_spec_error(streams, &rejection.specification, rejection.error);
        }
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
    suspension.record_capture(STDOUT_FILENO, SuspensionDirection::Out, stdout_capture_pipe);
    suspension.record_capture(STDERR_FILENO, SuspensionDirection::Out, stderr_capture_pipe);

    for binding in bindings {
        match &binding.backend {
            FdSpecBackend::Pipe => {
                let Ok(pipes) = make_autoclose_pipes() else {
                    perror_nix("pipe", nix::Error::last());
                    return Err(STATUS_CMD_ERROR);
                };
                match binding.fixed_direction() {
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
                let flags = match binding.fixed_direction() {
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
                suspension.record_descriptor(
                    binding.fd,
                    binding.fixed_direction(),
                    destination_endpoint,
                );
            }
            FdSpecBackend::Recorded { .. } => {
                // The resolved source is taken after every allocation succeeds.
            }
        }
    }

    for binding in bindings {
        if !matches!(&binding.backend, FdSpecBackend::Recorded { .. }) {
            continue;
        }
        let resolved_source = recorded
            .remove(&binding.fd)
            .expect("every recorded binding was resolved");
        inherited = inherited.push_binding(FdBinding::new(
            binding.fd,
            Some(FdReferent::descriptor(resolved_source.take())),
            BindingOrigin::Handoff,
        ));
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

#[cfg(test)]
mod tests {
    use super::{
        FdSpec, FdSpecBackend, FdSpecDirection, FdSpecError, parse_fd_binding,
        resolve_recorded_descriptors,
    };
    use crate::descriptor::FdResource;
    use crate::io::CapturePipe;
    use crate::parser::Parser;
    use crate::prelude::*;
    use crate::proc::{
        InternalJobId, SuspensionAvailability, SuspensionDirection, SuspensionForm,
        SuspensionHandle, SuspensionRecord, SuspensionResolution,
    };
    use crate::tests::prelude::{TestParser, serial, test_init};
    use fish_widestring::L;
    use std::os::fd::{AsRawFd as _, RawFd};
    use std::sync::Arc;

    fn command_record() -> Arc<SuspensionRecord> {
        let record = SuspensionRecord::new(SuspensionForm::Command);
        record.record_job(InternalJobId::test_job(1));
        Arc::new(record)
    }

    fn record_descriptor(
        record: &SuspensionRecord,
        fd: RawFd,
        direction: SuspensionDirection,
    ) -> RawFd {
        let (_read_end, write_end) = nix::unistd::pipe().expect("a pipe");
        let raw = write_end.as_raw_fd();
        record.record_descriptor(fd, direction, write_end);
        raw
    }

    fn record_capture(record: &SuspensionRecord, fd: RawFd) {
        let capture = CapturePipe::create(0).expect("a capture pipe");
        record.record_capture(fd, SuspensionDirection::Out, capture);
    }

    fn recorded_binding(
        fd: RawFd,
        direction: FdSpecDirection,
        handle: SuspensionHandle,
        source_descriptor: RawFd,
    ) -> FdSpec {
        FdSpec {
            specification: L!("recorded").to_owned(),
            fd,
            direction,
            backend: FdSpecBackend::Recorded {
                handle,
                source_descriptor,
            },
        }
    }

    fn parse_error(specification: &wstr) -> FdSpecError {
        match parse_fd_binding(specification) {
            Ok(_) => panic!("the specification is refused"),
            Err(error) => error,
        }
    }

    fn resolution_error(parser: &Parser, bindings: &[FdSpec]) -> FdSpecError {
        match resolve_recorded_descriptors(parser, bindings) {
            Ok(_) => panic!("the recorded source is refused"),
            Err(rejection) => rejection.error,
        }
    }

    fn assert_available(parser: &Parser, handle: SuspensionHandle) {
        assert!(matches!(
            parser.find_suspension(handle),
            SuspensionResolution::Available(_)
        ));
    }

    fn assert_consumed(parser: &Parser, handle: SuspensionHandle) {
        assert!(matches!(
            parser.find_suspension(handle),
            SuspensionResolution::Consumed
        ));
    }

    fn assert_command_record(record: &SuspensionRecord, availability: SuspensionAvailability) {
        assert_eq!(record.availability(), availability);
        assert_eq!(record.job(), Some(InternalJobId::test_job(1)));
    }

    // The same descriptor number on both sides is the common channel shape, so an omitted source
    // names the target. The handle is still the only identification of the source record.
    #[test]
    fn recorded_backend_defaults_the_source_to_the_target() {
        let spec = parse_fd_binding(L!("4=recorded:^12")).expect("a recorded backend");
        assert_eq!(spec.fd, 4);
        assert_eq!(spec.direction, FdSpecDirection::RecordedDual);
        let FdSpecBackend::Recorded {
            handle,
            source_descriptor,
        } = spec.backend
        else {
            panic!("the binding is recorded");
        };
        assert_eq!(
            handle,
            SuspensionHandle::parse(L!("^12")).expect("a suspension handle")
        );
        assert_eq!(source_descriptor, 4);
    }

    // An explicit source selects a different entry of the same record; an explicit direction is a
    // declaration of the target's side rather than a property of the recorded backend.
    #[test]
    fn recorded_backend_parses_an_explicit_source_and_direction() {
        let spec = parse_fd_binding(L!("4:in=recorded:^12:3")).expect("a recorded backend");
        assert_eq!(
            spec.direction,
            FdSpecDirection::Fixed(SuspensionDirection::In)
        );
        let FdSpecBackend::Recorded {
            source_descriptor, ..
        } = spec.backend
        else {
            panic!("the binding is recorded");
        };
        assert_eq!(source_descriptor, 3);
    }

    // A source fd is a descriptor number in the source evaluation, not a slot in the new task.
    // Only the target side keeps the command form's standard-descriptor restriction.
    #[test]
    fn recorded_source_may_name_a_standard_descriptor() {
        for (specification, source_descriptor) in [
            (L!("4=recorded:^1:0"), 0),
            (L!("4=recorded:^1:1"), 1),
            (L!("4=recorded:^1:2"), 2),
        ] {
            let spec = parse_fd_binding(specification).expect("a recorded backend");
            let FdSpecBackend::Recorded {
                source_descriptor: source,
                ..
            } = spec.backend
            else {
                panic!("the binding is recorded");
            };
            assert_eq!(source, source_descriptor);
        }

        assert_eq!(
            parse_error(L!("1=recorded:^1")),
            FdSpecError::StandardDescriptor
        );
    }

    // A malformed handle or source descriptor is a syntax error at this layer; it must not depend
    // on the live suspension state.
    #[test]
    fn recorded_backend_rejects_malformed_handles_and_sources() {
        for (specification, error) in [
            (L!("4=recorded:"), FdSpecError::InvalidRecordedHandle),
            (L!("4=recorded:nope"), FdSpecError::InvalidRecordedHandle),
            (L!("4=recorded:^"), FdSpecError::InvalidRecordedHandle),
            (L!("4=recorded:^1:"), FdSpecError::InvalidRecordedDescriptor),
            (
                L!("4=recorded:^1:-1"),
                FdSpecError::InvalidRecordedDescriptor,
            ),
            (
                L!("4=recorded:^1:3:4"),
                FdSpecError::InvalidRecordedDescriptor,
            ),
        ] {
            assert_eq!(parse_error(specification), error);
        }
    }

    // The recorded backend defers its direction to its record. Every other backend keeps the
    // direction fixed by its own construction.
    #[test]
    fn recorded_backend_keeps_the_other_backend_rules() {
        assert_eq!(parse_error(L!("4:x=recorded:^1")), FdSpecError::Malformed);
        assert_eq!(parse_error(L!("4:inout")), FdSpecError::InoutWithoutBackend);
        assert_eq!(
            parse_error(L!("4:in=pty")),
            FdSpecError::DirectionUnsupported
        );
        assert_eq!(
            parse_fd_binding(L!("4")).expect("a pipe binding").direction,
            FdSpecDirection::Fixed(SuspensionDirection::Out)
        );
        assert_eq!(
            parse_fd_binding(L!("4=pty"))
                .expect("a pty binding")
                .direction,
            FdSpecDirection::Fixed(SuspensionDirection::InOut)
        );
    }

    // The record's entries are shared endpoints. Validation must leave them for later consumers;
    // only the task's final take moves one. The task must receive that exact resource, not a
    // duplicate, and the record must remain available for its other entries and its job.
    #[test]
    #[serial]
    fn recorded_source_resolves_without_taking_and_takes_once() {
        test_init();
        let record = command_record();
        let source_descriptor = 4;
        let raw = record_descriptor(&record, source_descriptor, SuspensionDirection::In);
        let _other = record_descriptor(&record, 5, SuspensionDirection::Out);
        let mut parser = TestParser::new();
        let handle = parser.parser.add_suspension(Arc::clone(&record));
        let mut resolved = match resolve_recorded_descriptors(
            &parser.parser,
            &[recorded_binding(
                6,
                FdSpecDirection::RecordedDual,
                handle,
                source_descriptor,
            )],
        ) {
            Ok(resolved) => resolved,
            Err(_) => panic!("the recorded source is resolved"),
        };

        assert!(record.recorded_entry(source_descriptor).is_some());
        assert_command_record(&record, SuspensionAvailability::Available);
        let snapshot = record
            .recorded_entry(source_descriptor)
            .expect("the source entry is still recorded");
        let FdResource::Descriptor(recorded_resource) = &snapshot.1 else {
            panic!("the source entry is a descriptor");
        };
        let recorded_resource = Arc::clone(recorded_resource);
        let source = resolved
            .remove(&6)
            .expect("the target has a recorded source");
        let descriptor = source.take();
        assert!(
            Arc::ptr_eq(&descriptor, &recorded_resource),
            "the task owns the recorded resource rather than a duplicate"
        );
        assert_eq!(descriptor.as_raw_fd(), raw);
        assert!(record.recorded_entry(source_descriptor).is_none());
        assert!(record.recorded_entry(5).is_some());
        assert_command_record(&record, SuspensionAvailability::Available);
        assert_available(&parser.parser, handle);
        assert_eq!(
            resolution_error(
                &parser.parser,
                &[recorded_binding(
                    7,
                    FdSpecDirection::RecordedDual,
                    handle,
                    source_descriptor
                )]
            ),
            FdSpecError::MissingRecordedDescriptor
        );
    }

    // Source descriptor zero is a key in the source evaluation's map, not a target standard slot.
    // The constructed task must be able to take it while its own standard slots remain untouched.
    #[test]
    #[serial]
    fn recorded_source_descriptor_zero_is_selectable() {
        test_init();
        let record = command_record();
        let raw = record_descriptor(&record, 0, SuspensionDirection::In);
        let mut parser = TestParser::new();
        let handle = parser.parser.add_suspension(Arc::clone(&record));
        let mut resolved = match resolve_recorded_descriptors(
            &parser.parser,
            &[recorded_binding(
                3,
                FdSpecDirection::RecordedDual,
                handle,
                0,
            )],
        ) {
            Ok(resolved) => resolved,
            Err(_) => panic!("the recorded source is resolved"),
        };
        let descriptor = resolved
            .remove(&3)
            .expect("the target has a recorded source")
            .take();
        assert_eq!(descriptor.as_raw_fd(), raw);
        assert!(record.recorded_entry(0).is_none());
        assert_command_record(&record, SuspensionAvailability::Available);
        assert_available(&parser.parser, handle);
    }

    // A handle that names no suspension cannot supply a resource. It is distinct from a consumed
    // record, which still exists for observation and job control but has yielded its consumer.
    #[test]
    #[serial]
    fn recorded_source_rejects_an_unknown_handle() {
        test_init();
        let parser = TestParser::new();
        let unknown = SuspensionHandle::parse(L!("^18446744073709551615")).expect("a handle");
        assert_eq!(
            resolution_error(
                &parser.parser,
                &[recorded_binding(
                    4,
                    FdSpecDirection::RecordedDual,
                    unknown,
                    3
                )]
            ),
            FdSpecError::UnknownRecordedSuspension
        );
    }

    // A consumed record has already yielded its one consumer. Its entries may remain visible, but
    // it cannot supply another task's descriptor without violating the affine record.
    #[test]
    #[serial]
    fn recorded_source_rejects_a_consumed_handle() {
        test_init();
        let record = command_record();
        record_descriptor(&record, 3, SuspensionDirection::Out);
        assert!(record.consume());
        let mut parser = TestParser::new();
        let handle = parser.parser.add_suspension(Arc::clone(&record));
        assert_eq!(
            resolution_error(
                &parser.parser,
                &[recorded_binding(
                    4,
                    FdSpecDirection::RecordedDual,
                    handle,
                    3
                )]
            ),
            FdSpecError::ConsumedRecordedSuspension
        );
        assert!(record.recorded_entry(3).is_some());
        assert_command_record(&record, SuspensionAvailability::Consumed);
        assert_consumed(&parser.parser, handle);
    }

    // A stream record owns a producer job and a task record owns its retained scopes. The command
    // form is the one record whose entries can be moved without transferring that ownership, so
    // only a command record supplies a recorded descriptor.
    #[test]
    #[serial]
    fn recorded_source_must_be_a_command_record() {
        test_init();
        let stream = Arc::new(SuspensionRecord::new(SuspensionForm::Stream));
        record_descriptor(&stream, 3, SuspensionDirection::Out);
        stream.record_job(InternalJobId::test_job(2));
        let mut parser = TestParser::new();
        let handle = parser.parser.add_suspension(Arc::clone(&stream));
        assert_eq!(
            resolution_error(
                &parser.parser,
                &[recorded_binding(
                    4,
                    FdSpecDirection::RecordedDual,
                    handle,
                    3
                )]
            ),
            FdSpecError::RecordedSuspensionNotCommand
        );
        assert!(stream.recorded_entry(3).is_some());
        assert_eq!(stream.job(), Some(InternalJobId::test_job(2)));
        assert_available(&parser.parser, handle);

        let task = Arc::new(SuspensionRecord::new(SuspensionForm::Task));
        task.record_job(InternalJobId::test_job(3));
        let mut parser = TestParser::new();
        let handle = parser.parser.add_suspension(Arc::clone(&task));
        assert_eq!(
            resolution_error(
                &parser.parser,
                &[recorded_binding(
                    4,
                    FdSpecDirection::RecordedDual,
                    handle,
                    3
                )]
            ),
            FdSpecError::RecordedSuspensionNotCommand
        );
        assert_eq!(task.job(), Some(InternalJobId::test_job(3)));
        assert_available(&parser.parser, handle);
    }

    // The binding names one recorded entry. A source fd with no entry has nothing to move, so the
    // refusal must happen before any allocation and leave the record's other entries in place.
    #[test]
    #[serial]
    fn recorded_source_rejects_a_missing_entry() {
        test_init();
        let record = command_record();
        record_capture(&record, 1);
        record_descriptor(&record, 4, SuspensionDirection::In);
        let mut parser = TestParser::new();
        let handle = parser.parser.add_suspension(Arc::clone(&record));
        assert_eq!(
            resolution_error(
                &parser.parser,
                &[recorded_binding(
                    3,
                    FdSpecDirection::RecordedDual,
                    handle,
                    3
                )]
            ),
            FdSpecError::MissingRecordedDescriptor
        );
        assert!(record.recorded_entry(4).is_some());
        assert!(record.recorded_entry(1).is_some());
        assert_command_record(&record, SuspensionAvailability::Available);
        assert_available(&parser.parser, handle);
    }

    // A capture is an element buffer whose forwarding belongs to the command record; its write fd
    // is not an endpoint of the source evaluation's channel. Adopting it would lose the element
    // separation and the capture's lifetime, so captures are refused.
    #[test]
    #[serial]
    fn recorded_source_rejects_a_captured_entry() {
        test_init();
        let record = command_record();
        record_capture(&record, 1);
        record_descriptor(&record, 4, SuspensionDirection::In);
        let mut parser = TestParser::new();
        let handle = parser.parser.add_suspension(Arc::clone(&record));
        assert_eq!(
            resolution_error(
                &parser.parser,
                &[recorded_binding(
                    5,
                    FdSpecDirection::RecordedDual,
                    handle,
                    1
                )]
            ),
            FdSpecError::RecordedDescriptorIsCapture
        );
        assert!(record.recorded_entry(4).is_some());
        assert!(record.recorded_entry(1).is_some());
        assert_command_record(&record, SuspensionAvailability::Available);
        assert_available(&parser.parser, handle);
    }

    // The recorded side belongs to the source evaluation; the task receives the opposite side.
    // The explicit direction is a declaration of that side, not a relay policy, so the closed
    // three-way direction family and every declaration is exhausted here.
    #[test]
    #[serial]
    fn recorded_source_requires_the_dual_direction() {
        test_init();
        for source_direction in [
            SuspensionDirection::In,
            SuspensionDirection::Out,
            SuspensionDirection::InOut,
        ] {
            let expected_target = match source_direction {
                SuspensionDirection::In => SuspensionDirection::Out,
                SuspensionDirection::Out => SuspensionDirection::In,
                SuspensionDirection::InOut => SuspensionDirection::InOut,
            };
            for (declared, explicit) in [
                (FdSpecDirection::RecordedDual, None),
                (
                    FdSpecDirection::Fixed(SuspensionDirection::In),
                    Some(SuspensionDirection::In),
                ),
                (
                    FdSpecDirection::Fixed(SuspensionDirection::Out),
                    Some(SuspensionDirection::Out),
                ),
                (
                    FdSpecDirection::Fixed(SuspensionDirection::InOut),
                    Some(SuspensionDirection::InOut),
                ),
            ] {
                let record = command_record();
                record_descriptor(&record, 3, source_direction);
                let mut parser = TestParser::new();
                let handle = parser.parser.add_suspension(Arc::clone(&record));
                let result = resolve_recorded_descriptors(
                    &parser.parser,
                    &[recorded_binding(4, declared, handle, 3)],
                );
                let accepted = match explicit {
                    None => true,
                    Some(direction) => direction == expected_target,
                };
                match result {
                    Ok(_) => assert!(
                        accepted,
                        "a non-dual direction of {source_direction:?} is refused"
                    ),
                    Err(rejection) => {
                        assert!(!accepted, "the dual of {source_direction:?} is accepted");
                        assert_eq!(
                            rejection.error,
                            FdSpecError::RecordedDirectionMismatch,
                            "a non-dual direction of {source_direction:?} is refused"
                        );
                    }
                }
                assert!(
                    record.recorded_entry(3).is_some(),
                    "a direction check never takes the entry"
                );
                assert_command_record(&record, SuspensionAvailability::Available);
                assert_available(&parser.parser, handle);
            }
        }
    }

    // One recorded entry can become one task's descriptor. Binding the same entry twice would let
    // two targets claim one resource and would take it only once; the duplicate is refused before
    // the first take leaves the record usable.
    #[test]
    #[serial]
    fn recorded_source_rejects_a_duplicate_take() {
        test_init();
        let record = command_record();
        record_descriptor(&record, 3, SuspensionDirection::Out);
        record_descriptor(&record, 4, SuspensionDirection::In);
        let mut parser = TestParser::new();
        let handle = parser.parser.add_suspension(Arc::clone(&record));
        assert_eq!(
            resolution_error(
                &parser.parser,
                &[
                    recorded_binding(5, FdSpecDirection::RecordedDual, handle, 3),
                    recorded_binding(6, FdSpecDirection::RecordedDual, handle, 3),
                ]
            ),
            FdSpecError::DuplicateRecordedDescriptor
        );
        assert!(record.recorded_entry(3).is_some());
        assert!(record.recorded_entry(4).is_some());
        assert_command_record(&record, SuspensionAvailability::Available);
        assert_available(&parser.parser, handle);
    }

    // A command record can hold several distinct channel endpoints. Each is its own entry, so one
    // construction may take several of them into different target descriptors.
    #[test]
    #[serial]
    fn recorded_source_may_supply_distinct_fds() {
        test_init();
        let record = command_record();
        record_descriptor(&record, 3, SuspensionDirection::Out);
        record_descriptor(&record, 4, SuspensionDirection::In);
        let mut parser = TestParser::new();
        let handle = parser.parser.add_suspension(Arc::clone(&record));
        let resolved = resolve_recorded_descriptors(
            &parser.parser,
            &[
                recorded_binding(5, FdSpecDirection::RecordedDual, handle, 3),
                recorded_binding(6, FdSpecDirection::RecordedDual, handle, 4),
            ],
        );
        let mut resolved = match resolved {
            Ok(resolved) => resolved,
            Err(_) => panic!("distinct recorded entries are resolved together"),
        };
        let _ = resolved
            .remove(&5)
            .expect("the first target has a recorded source")
            .take();
        let _ = resolved
            .remove(&6)
            .expect("the second target has a recorded source")
            .take();
        assert!(record.recorded_entry(3).is_none());
        assert!(record.recorded_entry(4).is_none());
        assert_command_record(&record, SuspensionAvailability::Available);
        assert_available(&parser.parser, handle);
    }
}
