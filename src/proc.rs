//! Utilities for keeping track of jobs, processes and subshells, as well as signal handling
//! functions for tracking children. These functions do not themselves launch new processes,
//! the exec library will call proc to create representations of the running jobs as needed.

use crate::task::TaskId;
use crate::{
    ast,
    common::{WSL, is_windows_subsystem_for_linux},
    descriptor::{DescriptorScope, FdReferent, FdResource},
    env::Statuses,
    event::{self, Event},
    flog::flogf,
    function::FunctionProperties,
    global_safety::RelaxedAtomicBool,
    io::CapturePipe,
    job_group::{JobGroup, MaybeJobId},
    parse_tree::NodeRef,
    parse_tree::ParsedSourceRef,
    parser::{Block, Parser},
    portable_atomic::AtomicU64,
    prelude::*,
    reader::{fish_is_unwinding_for_exit, reader_schedule_prompt_repaint},
    redirection::RedirectionSpecList,
    signal::{RawSignal, signal_set_handlers_once},
    topic_monitor::{self, GenerationsList, Topic},
    wait_handle::{TaskJobCompletion, WaitHandle, WaitHandleRef, WaitHandleStore},
    wutil::{fish_wcstoul, perror_nix, wbasename},
};
use fish_common::{Timepoint, escape, timef};
use fish_widestring::ToWString;
use libc::{
    _SC_CLK_TCK, EXIT_SUCCESS, SIG_IGN, SIGABRT, SIGBUS, SIGFPE, SIGILL, SIGINT, SIGPIPE, SIGQUIT,
    SIGSEGV, SIGSYS, SIGTTOU, STDERR_FILENO, STDOUT_FILENO, WCONTINUED, WEXITSTATUS, WIFCONTINUED,
    WIFEXITED, WIFSIGNALED, WIFSTOPPED, WNOHANG, WSTOPSIG, WTERMSIG, WUNTRACED,
};
use nix::{
    errno::Errno,
    sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, kill, killpg},
    unistd::{Pid as NullablePid, getpgrp},
};
use std::{
    cell::{Cell, Ref, RefCell, RefMut},
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write as _,
    num::NonZeroU32,
    os::fd::{AsRawFd as _, OwnedFd, RawFd},
    rc::Rc,
    sync::{
        Arc, LazyLock, Mutex, OnceLock,
        atomic::{AtomicU8, Ordering},
    },
};

/// Types of processes.
#[derive(Default, Clone)]
pub enum ProcessType {
    /// A regular external command.
    #[default]
    External,
    /// A builtin command. The builtin name is stored in `argv[0]`.
    Builtin,
    /// A shellscript function.
    /// The function name is stored in `argv[0]`.
    Function {
        /// Function properties, captured after argument expansion.
        props: Option<Arc<FunctionProperties>>,
    },
    /// A block of commands, represented as a node.
    /// This is always either block, ifs, or switchs, never boolean or decorated.
    BlockNode(NodeRef<ast::Statement>),
    /// The exec builtin.
    Exec,
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq)]
pub enum JobControl {
    All,
    Interactive,
    None,
}

impl TryFrom<&wstr> for JobControl {
    type Error = ();

    fn try_from(value: &wstr) -> Result<Self, Self::Error> {
        if value == "full" {
            Ok(JobControl::All)
        } else if value == "interactive" {
            Ok(JobControl::Interactive)
        } else if value == "none" {
            Ok(JobControl::None)
        } else {
            Err(())
        }
    }
}

/// A number of clock ticks.
pub type ClockTicks = u64;

/// Return clock ticks in seconds, or 0 on failure.
/// This uses sysconf(_SC_CLK_TCK) to convert to seconds.
pub fn clock_ticks_to_seconds(ticks: ClockTicks) -> f64 {
    let clock_ticks_per_sec = unsafe { libc::sysconf(_SC_CLK_TCK) };
    if clock_ticks_per_sec > 0 {
        return ticks as f64 / clock_ticks_per_sec as f64;
    }
    0.0
}

pub type JobGroupRef = Arc<JobGroup>;

/// A ProcStatus is a value type that encapsulates logic around exited vs stopped vs signaled,
/// etc. It contains an i32 status, or None if the status should be ignored (e.g. for builtin set).
#[derive(Default, Debug, Copy, Clone)]
pub struct ProcStatus(Option<i32>);

impl ProcStatus {
    fn new(status: Option<i32>) -> Self {
        ProcStatus(status)
    }

    /// Returns the raw `i32` status value, or 0 if empty.
    fn status(&self) -> i32 {
        self.0.unwrap_or(0)
    }

    /// Returns the `empty` field.
    ///
    /// If `empty` is `true` then there is no actual status to report (e.g. background or variable
    /// assignment).
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// Encode a return value `ret` and signal `sig` into a status value like waitpid() does.
    const fn w_exitcode(ret: i32, sig: i32) -> i32 {
        // This is W_EXITCODE(ret, sig), which libc does not expose on every target.
        // Either signal and then status, or status and then signal.
        if WEXITSTATUS(0x007f) == 0x007f {
            (sig << 8) | ret
        } else {
            (ret << 8) | sig
        }
    }

    /// Construct from a status returned from a waitpid call.
    pub fn from_waitpid(status: i32) -> ProcStatus {
        ProcStatus::new(Some(status))
    }

    /// Construct directly from an exit code.
    pub fn from_exit_code(ret: i32) -> ProcStatus {
        assert!(
            ret >= 0,
            "trying to create proc_status_t from failed waitid()/waitpid() call \
            or invalid builtin exit code!"
        );

        const {
            let _zerocode = ProcStatus::w_exitcode(0, 0);
            assert!(
                WIFEXITED(_zerocode),
                "Synthetic exit status not reported as exited"
            );
        }

        assert!(ret < 256);
        ProcStatus::new(Some(Self::w_exitcode(ret, 0 /* sig */)))
    }

    /// Construct directly from a signal.
    pub fn from_signal(signal: RawSignal) -> ProcStatus {
        ProcStatus::new(Some(Self::w_exitcode(0 /* ret */, signal.code())))
    }

    /// Construct an empty status_t (e.g. `set foo bar`).
    pub fn empty() -> ProcStatus {
        ProcStatus::new(None)
    }

    /// Return if we are stopped (as in SIGSTOP).
    pub fn stopped(&self) -> bool {
        WIFSTOPPED(self.status()) && (!cfg!(target_os = "netbsd") || !self.continued())
    }

    /// Return if we are continued (as in SIGCONT).
    pub fn continued(&self) -> bool {
        WIFCONTINUED(self.status())
    }

    /// Return if we exited normally (not a signal).
    pub fn normal_exited(&self) -> bool {
        WIFEXITED(self.status())
    }

    /// Return if we exited because of a signal.
    pub fn signal_exited(&self) -> bool {
        WIFSIGNALED(self.status())
    }

    pub fn stop_signal(&self) -> libc::c_int {
        assert!(self.stopped(), "Process is not signal stopped");
        WSTOPSIG(self.status())
    }

    /// Return the signal code, given that we signal exited.
    pub fn signal_code(&self) -> libc::c_int {
        assert!(self.signal_exited(), "Process is not signal exited");
        WTERMSIG(self.status())
    }

    /// Return the exit code, given that we normal exited.
    pub fn exit_code(&self) -> u8 {
        assert!(self.normal_exited(), "Process is not normal exited");
        u8::try_from(WEXITSTATUS(self.status())).unwrap()
    }

    /// Return if this status represents success.
    pub fn is_success(&self) -> bool {
        self.normal_exited() && i32::from(self.exit_code()) == EXIT_SUCCESS
    }

    /// Return the value appropriate to populate $status.
    pub fn status_value(&self) -> i32 {
        if self.signal_exited() {
            128 + self.signal_code()
        } else if self.normal_exited() {
            i32::from(self.exit_code())
        } else if self.stopped() {
            128 + self.stop_signal()
        } else {
            panic!("Unsupported status value")
        }
    }
}

/// A type-safe equivalent to [`libc::pid_t`].
#[derive(Clone, Copy, Debug, Eq, Ord, PartialOrd, PartialEq, Hash)]
pub struct Pid(NonZeroU32);

impl Pid {
    #[inline(always)]
    pub fn new(pid: i32) -> Self {
        Self(
            u32::try_from(pid)
                .ok()
                .and_then(NonZeroU32::new)
                .expect("PID must be greater than zero"),
        )
    }
    #[inline(always)]
    pub fn get(&self) -> i32 {
        self.0.get() as i32
    }
    #[inline(always)]
    pub fn as_pid_t(&self) -> libc::pid_t {
        #[allow(clippy::useless_conversion)]
        self.get().into()
    }

    #[inline(always)]
    pub fn as_nullable_pid(&self) -> NullablePid {
        NullablePid::from_raw(self.as_pid_t())
    }

    #[inline(always)]
    // The nix Pid type does not guarantee non-zero values.
    // It is safe to use this on the result of nix's getpid, since getpid does not fail, and the ID
    // of the calling process is never 0.
    pub fn from_nullable_pid_unchecked(pid: NullablePid) -> Self {
        Self::new(pid.as_raw())
    }
}

impl std::fmt::Display for Pid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.get(), f)
    }
}

impl ToWString for Pid {
    fn to_wstring(&self) -> WString {
        self.get().to_wstring()
    }
}

impl fish_printf::ToArg<'static> for Pid {
    fn to_arg(self) -> fish_printf::Arg<'static> {
        self.get().to_arg()
    }
}

/// A structure representing a single fish process. Contains variables for tracking process state
/// and the process argument list. Actually, a fish process can be either a regular external
/// process, an internal builtin which may or may not spawn a fake IO process during execution, a
/// shellscript function or a block of commands to be evaluated by calling eval. Lastly, this
/// process can be the result of an exec command. The role of this process_t is determined by the
/// type field, which can be one of process_type_t::external, process_type_t::builtin,
/// process_type_t::function, process_type_t::exec.
///
/// The process_t contains information on how the process should be started, such as command name
/// and arguments, as well as runtime information on the status of the actual physical process which
/// represents it. Shellscript functions, builtins and blocks of code may all need to spawn an
/// external process that handles the piping and redirecting of IO for them.
///
/// If the process is of type [`ProcessType::External`] or [`ProcessType::Exec`], `argv` is the argument
/// array and `actual_cmd` is the absolute path of the command to execute.
///
/// If the process is of type [`ProcessType::Builtin`], `argv` is the argument vector, and `argv[0]` is
/// the name of the builtin command.
///
/// If the process is of type [`ProcessType::Function`], `argv` is the argument vector, and `argv[0]` is
/// the name of the shellscript function.
#[derive(Default, Clone)]
pub struct Process {
    /// Note whether we are the first and/or last in the job
    pub is_first_in_job: bool,
    pub is_last_in_job: bool,

    /// Type of process.
    pub typ: ProcessType,

    /// Whether this shell-evaluated stage is a task rather than an enclosing-task stage.
    pub is_task_stage: bool,

    /// The expanded variable assignments for this process, as specified by the `a=b cmd` syntax.
    pub variable_assignments: Vec<ConcreteAssignment>,

    /// Actual command to pass to exec in case of ProcessType::External or ProcessType::Exec.
    pub actual_cmd: WString,

    /// Generation counts for reaping.
    pub gens: Cell<GenerationsList>,

    /// Process ID or `None` where not available.
    pub pid: OnceLock<Pid>,

    /// The task this stage evaluates, when it is a task stage.
    pub(crate) task_id: OnceLock<TaskId>,

    /// File descriptor that pipe output should bind to.
    pub pipe_write_fd: RawFd,

    /// True if process has completed.
    pub completed: RelaxedAtomicBool,

    /// True if process has stopped.
    pub stopped: RelaxedAtomicBool,

    /// Whether the parent process reaps this child and reports its status to this process.
    ///
    /// A detached process continues an evaluation whose in-flight children are the parent's: it
    /// cannot wait for them, so it observes their statuses on a channel instead.
    pub forwarded: RelaxedAtomicBool,

    /// If set, this process is (or will become) the pgroup leader.
    /// This is only meaningful for external processes.
    pub leads_pgrp: bool,

    /// Whether we have generated a proc_exit event.
    pub posted_proc_exit: RelaxedAtomicBool,

    /// Reported status value.
    pub status: Cell<ProcStatus>,

    pub last_times: Cell<ProcTimes>,

    argv: Vec<WString>,
    proc_redirection_specs: RedirectionSpecList,

    // The wait handle. This is constructed lazily, and cached.
    // This may be null.
    wait_handle: RefCell<Option<WaitHandleRef>>,
}

#[derive(Default, Clone, Copy)]
pub struct ProcTimes {
    /// Last time of cpu time check, in seconds (per timef).
    pub time: Timepoint,
    /// Number of jiffies spent in process at last cpu time check.
    pub jiffies: ClockTicks,
}

#[derive(Clone)]
pub struct ConcreteAssignment {
    pub variable_name: WString,
    pub values: Vec<WString>,
}

impl ConcreteAssignment {
    pub fn new(variable_name: WString, values: Vec<WString>) -> Self {
        Self {
            variable_name,
            values,
        }
    }
}

impl Process {
    pub fn new() -> Self {
        Default::default()
    }

    /// Retrieves the associated [`libc::pid_t`], `None` if unset.
    #[inline(always)]
    pub fn pid(&self) -> Option<Pid> {
        self.pid.get().copied()
    }

    #[inline(always)]
    pub fn has_pid(&self) -> bool {
        self.pid().is_some()
    }

    /// Sets the process' pid. Panics if a pid has already been set.
    pub fn set_pid(&self, pid: Pid) {
        self.pid
            .set(pid)
            .expect("Process::set_pid() called more than once!");
    }

    /// Sets `argv`.
    pub fn set_argv(&mut self, argv: Vec<WString>) {
        self.argv = argv;
    }

    /// Returns `argv`.
    pub fn argv(&self) -> &Vec<WString> {
        &self.argv
    }

    /// Returns `argv[0]`.
    pub fn argv0(&self) -> Option<&wstr> {
        self.argv.first().map(|s| s.as_utfstr())
    }

    /// Returns the status.
    #[inline]
    pub fn status(&self) -> ProcStatus {
        self.status.get()
    }

    /// Redirection list getter and setter.
    pub fn redirection_specs(&self) -> &RedirectionSpecList {
        &self.proc_redirection_specs
    }
    pub fn redirection_specs_mut(&mut self) -> &mut RedirectionSpecList {
        &mut self.proc_redirection_specs
    }
    pub fn set_redirection_specs(&mut self, specs: RedirectionSpecList) {
        self.proc_redirection_specs = specs;
    }

    /// Store the current topic generations. That is, right before the process is launched, record
    /// the generations of all topics; then we can tell which generation values have changed after
    /// launch. This helps us avoid spurious waitpid calls.
    pub fn check_generations_before_launch(&self) {
        self.gens
            .set(topic_monitor::principal().current_generations());
    }

    /// Mark that this process was part of a pipeline which was aborted.
    /// The process was never successfully launched; give it a status of EXIT_FAILURE.
    pub fn mark_aborted_before_launch(&self) {
        self.completed.store(true);
        // The status may have already been set to e.g. STATUS_NOT_EXECUTABLE.
        // Only stomp a successful status.
        if self.status().is_success() {
            self.status
                .set(ProcStatus::from_exit_code(libc::EXIT_FAILURE));
        }
    }

    /// Return whether this process type is internal (block, function, builtin or task).
    pub fn is_internal(&self) -> bool {
        match self.typ {
            ProcessType::Builtin | ProcessType::Function { .. } | ProcessType::BlockNode(_) => true,
            ProcessType::External | ProcessType::Exec => false,
        }
    }

    /// Return if we match various types.
    pub fn is_builtin(&self) -> bool {
        matches!(self.typ, ProcessType::Builtin)
    }
    pub fn is_function(&self) -> bool {
        matches!(self.typ, ProcessType::Function { .. })
    }
    pub fn is_block_node(&self) -> bool {
        matches!(self.typ, ProcessType::BlockNode(_))
    }
    pub fn is_task_stage(&self) -> bool {
        self.is_task_stage
    }
    /// Return whether this process evaluates a builtin command, directly or as a task stage.
    pub fn evaluates_builtin(&self) -> bool {
        matches!(self.typ, ProcessType::Builtin)
    }
    pub fn is_external(&self) -> bool {
        matches!(self.typ, ProcessType::External)
    }
    pub fn is_exec(&self) -> bool {
        matches!(self.typ, ProcessType::Exec)
    }

    /// Return whether this stage evaluates a block statement, directly or as a task.
    pub fn evaluates_block_statement(&self) -> bool {
        matches!(&self.typ, ProcessType::BlockNode(_))
    }

    /// Return the wait handle for the process, if it exists.
    pub fn wait_handle(&self) -> Option<WaitHandleRef> {
        self.wait_handle.borrow().clone()
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load()
    }

    /// Return whether another process reaps this child and reports its status.
    pub fn is_forwarded(&self) -> bool {
        self.forwarded.load()
    }

    /// Record that another process reaps this child and reports its status.
    pub fn mark_forwarded(&self) {
        self.forwarded.store(true);
    }

    pub fn is_completed(&self) -> bool {
        self.completed.load()
    }

    /// Create a wait handle for the process.
    /// As a process does not know its job ID, we pass it in.
    /// Note this will return null if the process is not waitable (has no pid).
    pub fn make_wait_handle(&self, jid: InternalJobId) -> Option<WaitHandleRef> {
        let pid = self.pid()?;
        if self.wait_handle.borrow().is_none() {
            self.wait_handle.replace(Some(WaitHandle::new(
                pid,
                jid,
                wbasename(&self.actual_cmd.clone()).to_owned(),
            )));
        }
        self.wait_handle()
    }
}

/// A set of jobs properties. These are immutable: they do not change for the lifetime of the
/// job.
#[derive(Default, Clone, Copy)]
pub struct JobProperties {
    /// Whether the specified job is a part of a subshell, event handler or some other form of
    /// special job that should not be reported.
    pub skip_notification: bool,

    /// Whether the job had the background ampersand when constructed, e.g. /bin/echo foo &
    /// Note that a job may move between foreground and background; this just describes what the
    /// initial state should be.
    pub initial_background: bool,

    /// Whether this job was created as part of an event handler.
    pub from_event_handler: bool,
}

/// Flags associated with the job.
#[derive(Default, Clone, Copy)]
pub struct JobFlags {
    /// Whether the specified job is completely constructed: every process in the job has been
    /// forked, etc.
    pub constructed: bool,

    /// Whether the user has been notified that this job is stopped (if it is).
    pub notified_of_stop: bool,

    /// Whether the exit status should be negated. This flag can only be set by the not builtin.
    /// Two "not" prefixes on a single job cancel each other out.
    pub negate: bool,

    /// This job is disowned, and should be removed from the active jobs list.
    pub disown_requested: bool,

    // Indicates that we are the "group root." Any other jobs using this tree are nested.
    pub is_group_root: bool,

    /// Whether the entry was carried across a detach.
    ///
    /// Such an entry evaluates the continuation's frames, but it has no job spec and is not listed:
    /// the process that could name it is the shell it left.
    pub carried: bool,
}

/// The non user-visible, never-recycled job ID.
/// Every job has a unique positive value for this.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct InternalJobId(u64);

#[cfg(test)]
impl InternalJobId {
    /// Return the identity of a job a test records without a job table.
    ///
    /// The table issues the same shape starting at one, so a test states a reachable identity.
    pub(crate) fn test_job(id: u64) -> InternalJobId {
        InternalJobId(id)
    }
}

/// A shell-local identifier for one suspension, written as `^N`. A value is never reused.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SuspensionHandle(u64);

impl SuspensionHandle {
    /// Return the handle this shell assigns next.
    pub(crate) fn allocate() -> Self {
        static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);
        SuspensionHandle(NEXT_HANDLE.fetch_add(1, Ordering::Relaxed))
    }

    /// Parse a word of the form `^N`; return `None` for any other word.
    pub fn parse(word: &wstr) -> Option<Self> {
        let digits = word.strip_prefix('^')?;
        if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        fish_wcstoul(digits).ok().map(SuspensionHandle)
    }
}

impl ToWString for SuspensionHandle {
    fn to_wstring(&self) -> WString {
        let mut result = L!("^").to_owned();
        result.push_utfstr(&self.0.to_wstring());
        result
    }
}

/// The descriptors a suspension records.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SuspensionForm {
    /// One pipeline stage's input stream, recorded as descriptor 0.
    Stream,
    /// A command pipeline's descriptors 0, 1 and 2.
    Command,
    /// A task's evaluation, recorded as its continuation.
    Task,
}

/// Which side of a recorded descriptor the suspended pipeline uses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SuspensionDirection {
    /// The suspended command reads the descriptor; the shell holds the write end.
    In,
    /// The suspended command writes the descriptor; the shell holds the read end.
    Out,
    /// The suspended command reads and writes the descriptor; the shell holds a
    /// duplex descriptor.
    InOut,
}

impl SuspensionDirection {
    /// Return the side of the channel opposite this one.
    pub(crate) fn dual(self) -> Self {
        match self {
            SuspensionDirection::In => SuspensionDirection::Out,
            SuspensionDirection::Out => SuspensionDirection::In,
            SuspensionDirection::InOut => SuspensionDirection::InOut,
        }
    }
}

/// Whether a consuming operation may still take a suspension.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SuspensionAvailability {
    /// No operation has consumed the suspension.
    Available,
    /// One operation has consumed the suspension.
    Consumed,
}

/// What a suspension handle denotes when it is resolved.
pub enum SuspensionResolution {
    /// No suspension in this shell has this handle.
    Unknown,
    /// An operation consumed the suspension; the record remains for observation.
    Consumed,
    /// The suspension is available to a consuming operation.
    Available(Arc<SuspensionRecord>),
}

/// The affine payload of a suspension: what every handle that denotes the continuation shares, and
/// what one consuming operation takes.
///
/// The recorded descriptors, the availability of a descriptor-only suspension and the job link are
/// one payload, so a copy of an evaluation state that shares a nested suspension observes the state
/// its other copies leave it in.
struct SuspensionPayload {
    /// The form the suspension records.
    form: SuspensionForm,
    /// The shell's end of the channel and the side the suspended command uses, for each suspended
    /// descriptor.
    descriptors: Mutex<BTreeMap<RawFd, (SuspensionDirection, FdResource)>>,
    /// Whether a consuming operation has taken a descriptor-only suspension.
    availability: Mutex<SuspensionAvailability>,
    /// The job entry the suspension names.
    job: Mutex<Option<InternalJobId>>,
}

/// The shell's ends of the pipes whose other ends a suspended command has, for each descriptor the
/// command had there.
///
/// The record is shared by an `Arc`, and each descriptor entry by an `Arc` of its own, so sharing a
/// record does not duplicate kernel descriptors. One consuming operation takes the suspension; the
/// record then reports that it was consumed rather than disappearing. A task suspension names the
/// task whose retained frame stack is its continuation, and every form records the job entry the
/// suspension names for `fg`, `bg`, `kill` and `disown`.
///
/// The affine payload is separate from the continuation: a copy of a task continuation is a second
/// handle with its own continuation over the same payload, so each handle resumes independently
/// while the nested objects both sets of frames retain are consumed once.
pub struct SuspensionRecord {
    /// The affine payload every handle of this continuation shares.
    payload: Arc<SuspensionPayload>,
    /// The task whose retained evaluation is this handle's continuation.
    continuation: Mutex<Option<TaskId>>,
    /// Whether a resume or state transition consumed this handle.
    continuation_consumed: Mutex<bool>,
    /// The task this handle names.
    identity_task: Mutex<Option<TaskId>>,
}

impl SuspensionRecord {
    /// Record a new suspension of `form`, with no descriptor yet.
    pub fn new(form: SuspensionForm) -> Self {
        SuspensionRecord {
            payload: Arc::new(SuspensionPayload {
                form,
                descriptors: Mutex::new(BTreeMap::new()),
                availability: Mutex::new(SuspensionAvailability::Available),
                job: Mutex::new(None),
            }),
            continuation: Mutex::new(None),
            continuation_consumed: Mutex::new(false),
            identity_task: Mutex::new(None),
        }
    }

    /// Return the form the suspension records.
    pub fn form(&self) -> SuspensionForm {
        self.payload.form
    }

    /// Record the shell's end of the pipe for `descriptor_fd`.
    pub fn record_descriptor(
        &self,
        descriptor_fd: RawFd,
        direction: SuspensionDirection,
        shell_end: OwnedFd,
    ) {
        self.payload
            .descriptors
            .lock()
            .expect("the suspension descriptor lock is not poisoned")
            .insert(
                descriptor_fd,
                (direction, FdResource::Descriptor(Arc::new(shell_end))),
            );
    }

    /// Record the capture resource for `descriptor_fd`.
    pub fn record_capture(
        &self,
        descriptor_fd: RawFd,
        direction: SuspensionDirection,
        capture_pipe: Arc<CapturePipe>,
    ) {
        self.payload
            .descriptors
            .lock()
            .expect("the suspension descriptor lock is not poisoned")
            .insert(
                descriptor_fd,
                (direction, FdResource::CapturePipe(capture_pipe)),
            );
    }

    /// Return a snapshot of the recorded resource for `descriptor_fd`, leaving the entry in the
    /// record.
    pub(crate) fn recorded_entry(
        &self,
        descriptor_fd: RawFd,
    ) -> Option<(SuspensionDirection, FdResource)> {
        self.payload
            .descriptors
            .lock()
            .expect("the suspension descriptor lock is not poisoned")
            .get(&descriptor_fd)
            .cloned()
    }

    /// Take the recorded resource for `descriptor_fd` and the side the suspended command uses.
    pub(crate) fn take_descriptor(
        &self,
        descriptor_fd: RawFd,
    ) -> Option<(SuspensionDirection, FdResource)> {
        self.payload
            .descriptors
            .lock()
            .expect("the suspension descriptor lock is not poisoned")
            .remove(&descriptor_fd)
    }

    /// Take every recorded resource of this suspension.
    pub(crate) fn take_all_descriptors(
        &self,
    ) -> BTreeMap<RawFd, (SuspensionDirection, FdResource)> {
        std::mem::take(
            &mut *self
                .payload
                .descriptors
                .lock()
                .expect("the suspension descriptor lock is not poisoned"),
        )
    }

    /// Return whether a consuming operation may still take this suspension.
    pub(crate) fn availability(&self) -> SuspensionAvailability {
        *self
            .payload
            .availability
            .lock()
            .expect("the suspension availability lock is not poisoned")
    }

    /// Return a second record for the same affine payload with its own continuation and identity.
    ///
    /// A copied evaluation state's handle owns the continuation of the copied task; the descriptors,
    /// their availability and the job link are the payload both handles share.
    pub(crate) fn copy_for_continuation(&self) -> SuspensionRecord {
        SuspensionRecord {
            payload: Arc::clone(&self.payload),
            continuation: Mutex::new(None),
            continuation_consumed: Mutex::new(false),
            identity_task: Mutex::new(None),
        }
    }

    /// Return a record for the next state of the same task.
    ///
    /// The descriptor entries and the job link are the task's fixed transport and follow it from
    /// state to state; availability is per state, so consuming the previous state's handle does
    /// not consume the next state's.
    pub(crate) fn successor_for_state(&self) -> SuspensionRecord {
        let payload = self
            .payload
            .descriptors
            .lock()
            .expect("the suspension descriptor lock is not poisoned");
        let descriptors = payload
            .iter()
            .map(|(fd, (direction, end))| (*fd, (*direction, end.clone())))
            .collect();
        let form = self.payload.form;
        let job = *self
            .payload
            .job
            .lock()
            .expect("the suspension job lock is not poisoned");
        SuspensionRecord {
            payload: Arc::new(SuspensionPayload {
                form,
                descriptors: Mutex::new(descriptors),
                availability: Mutex::new(SuspensionAvailability::Available),
                job: Mutex::new(job),
            }),
            continuation: Mutex::new(None),
            continuation_consumed: Mutex::new(false),
            identity_task: Mutex::new(None),
        }
    }

    /// Record the task this handle names.
    pub(crate) fn record_identity_task(&self, task: TaskId) {
        let previous = self
            .identity_task
            .lock()
            .expect("the suspension identity lock is not poisoned")
            .replace(task);
        assert!(previous.is_none(), "the suspension names one identity task");
    }

    /// Return the task this handle names.
    pub(crate) fn identity_task(&self) -> Option<TaskId> {
        *self
            .identity_task
            .lock()
            .expect("the suspension identity lock is not poisoned")
    }

    /// Record the task whose retained evaluation this suspension continues.
    pub(crate) fn record_continuation(&self, task: TaskId) {
        let previous = self
            .continuation
            .lock()
            .expect("the suspension continuation lock is not poisoned")
            .replace(task);
        assert!(
            previous.is_none(),
            "the suspension records one continuation"
        );
        *self
            .continuation_consumed
            .lock()
            .expect("the suspension continuation lock is not poisoned") = false;
    }

    /// Take the task whose retained evaluation this suspension continues.
    pub(crate) fn take_continuation(&self) -> Option<TaskId> {
        let task = self
            .continuation
            .lock()
            .expect("the suspension continuation lock is not poisoned")
            .take();
        if task.is_some() {
            *self
                .continuation_consumed
                .lock()
                .expect("the suspension continuation lock is not poisoned") = true;
        }
        task
    }

    /// Return whether a resume took the continuation this suspension recorded.
    pub(crate) fn continuation_consumed(&self) -> bool {
        *self
            .continuation_consumed
            .lock()
            .expect("the suspension continuation lock is not poisoned")
    }

    /// Return the task whose retained evaluation this suspension continues.
    pub(crate) fn continuation_task(&self) -> Option<TaskId> {
        *self
            .continuation
            .lock()
            .expect("the suspension continuation lock is not poisoned")
    }

    /// Record the job entry this suspension names.
    pub(crate) fn record_job(&self, job: InternalJobId) {
        let previous = self
            .payload
            .job
            .lock()
            .expect("the suspension job lock is not poisoned")
            .replace(job);
        assert!(previous.is_none(), "the suspension names one job");
    }

    /// Return the job entry this suspension names.
    pub(crate) fn job(&self) -> Option<InternalJobId> {
        *self
            .payload
            .job
            .lock()
            .expect("the suspension job lock is not poisoned")
    }

    /// Consume the task state this handle names. Return `false` when the state was already left.
    pub(crate) fn consume_state(&self) -> bool {
        let mut consumed = self
            .continuation_consumed
            .lock()
            .expect("the suspension continuation lock is not poisoned");
        if *consumed {
            false
        } else {
            *consumed = true;
            true
        }
    }

    /// Consume this suspension. Return `false` when an operation already consumed it.
    pub(crate) fn consume(&self) -> bool {
        let mut availability = self
            .payload
            .availability
            .lock()
            .expect("the suspension availability lock is not poisoned");
        match *availability {
            SuspensionAvailability::Available => {
                *availability = SuspensionAvailability::Consumed;
                true
            }
            SuspensionAvailability::Consumed => false,
        }
    }
}

/// A struct representing a job. A job is a pipeline of one or more processes.
#[derive(Default)]
pub struct Job {
    /// Set of immutable job properties.
    properties: JobProperties,

    /// The original command which led to the creation of this job. It is used for displaying
    /// messages about job status on the terminal.
    command_str: WString,

    /// The parsed source the job's command was read from.
    parsed_source: Option<ParsedSourceRef>,

    /// All the processes in this job.
    pub processes: Box<[Process]>,

    // The group containing this job.
    // This is never cleared.
    pub group: Option<JobGroupRef>,

    /// A non-user-visible, never-recycled job ID.
    pub internal_job_id: InternalJobId,

    /// Flags associated with the job.
    pub job_flags: RefCell<JobFlags>,

    /// The task whose evaluation launched the job, which evaluates the job's exit handlers.
    owner_task: Option<crate::task::TaskId>,
}

impl Clone for Job {
    /// Return the job a copied evaluation posts: the same population state under its own identity.
    fn clone(&self) -> Self {
        Job {
            properties: self.properties,
            command_str: self.command_str.clone(),
            parsed_source: self.parsed_source.clone(),
            processes: self.processes.clone(),
            group: self.group.clone(),
            internal_job_id: Job::next_internal_job_id(),
            job_flags: RefCell::new(*self.job_flags.borrow()),
            owner_task: self.owner_task,
        }
    }
}

impl Job {
    /// Return the task whose evaluation launched this job.
    pub(crate) fn owner_task(&self) -> Option<crate::task::TaskId> {
        self.owner_task
    }

    /// Record the task whose evaluation launches this job.
    pub(crate) fn set_owner_task(&mut self, owner: crate::task::TaskId) {
        self.owner_task = Some(owner);
    }
    /// Return a job identity no earlier job used.
    fn next_internal_job_id() -> InternalJobId {
        static NEXT_INTERNAL_JOB_ID: AtomicU64 = AtomicU64::new(1);
        InternalJobId(NEXT_INTERNAL_JOB_ID.fetch_add(1, Ordering::Relaxed))
    }

    pub fn new(properties: JobProperties, command_str: WString) -> Self {
        Job {
            properties,
            command_str,
            internal_job_id: Job::next_internal_job_id(),
            ..Default::default()
        }
    }

    pub fn group(&self) -> &JobGroup {
        self.group.as_ref().unwrap()
    }

    /// Returns the command.
    pub fn command(&self) -> &wstr {
        &self.command_str
    }

    /// Return the parsed source the job was read from.
    pub fn parsed_source(&self) -> Option<&ParsedSourceRef> {
        self.parsed_source.as_ref()
    }

    /// Record the parsed source the job was read from.
    pub fn set_parsed_source(&mut self, parsed_source: ParsedSourceRef) {
        self.parsed_source = Some(parsed_source);
    }

    /// Borrow the job's process list.
    pub fn processes(&self) -> &[Process] {
        &self.processes
    }

    /// Get the mutable list of processes.
    pub fn processes_mut(&mut self) -> &mut Box<[Process]> {
        &mut self.processes
    }

    /// A read-only view of external processes running in the job's process list.
    ///
    /// Equivalent to `processes().iter().filter(|p| p.pid.is_some())`.
    #[inline(always)]
    pub fn external_procs(&self) -> impl Iterator<Item = &Process> {
        self.processes.iter().filter(|p| p.has_pid())
    }

    /// Return whether it is OK to reap a given process. Sometimes we want to defer reaping a
    /// process if it is the group leader and the job is not yet constructed, because then we might
    /// also reap the process group and then we cannot add new processes to the group.
    pub fn can_reap(&self, p: &Process) -> bool {
        !(
            // Can't reap twice.
            p.is_completed() ||
            // A process another process reaps reports its status itself.
            p.is_forwarded() ||
            // Can't reap the group leader in an under-construction job.
            (!self.is_constructed() && self.pgid() == p.pid())
        )
    }

    /// Returns a truncated version of the job string. Used when a message has already been emitted
    /// containing the full job string and job ID, but using the job ID alone would be confusing
    /// due to reuse of freed job ids. Prevents overloading the debug comments with the full,
    /// untruncated job string when we don't care what the job is, only which of the currently
    /// running jobs it is.
    pub fn preview(&self) -> WString {
        if self.processes().is_empty() {
            return L!("").to_owned();
        }
        // Note argv0 may be empty in e.g. a block process.
        let procs = self.processes();
        let result = procs.first().unwrap().argv0().unwrap_or(L!("null"));
        result.to_owned() + L!("...")
    }

    /// Return our pgid, or none if we don't have one, or are internal to fish
    /// This never returns fish's own pgroup.
    pub fn pgid(&self) -> Option<Pid> {
        self.group().pgid()
    }

    /// Return the pid of the last external process in the job.
    /// This may be none if the job consists of just internal fish functions or builtins.
    /// This will never be fish's own pid.
    pub fn last_pid(&self) -> Option<Pid> {
        self.external_procs().last().and_then(|proc| proc.pid())
    }

    /// The id of this job.
    /// This is user-visible, is recycled, and may be -1.
    pub fn job_id(&self) -> MaybeJobId {
        self.group().job_id
    }

    /// Access the job flags.
    pub fn flags(&self) -> Ref<'_, JobFlags> {
        self.job_flags.borrow()
    }

    /// Access mutable job flags.
    pub fn flags_mut(&self) -> RefMut<'_, JobFlags> {
        self.job_flags.borrow_mut()
    }

    /// Return if we want job control.
    pub fn wants_job_control(&self) -> bool {
        self.group().wants_job_control()
    }

    pub fn entitled_to_terminal(&self) -> bool {
        self.group().is_foreground() && self.processes().iter().any(|p| !p.is_internal())
    }

    /// Return whether this job is initially going to run in the background, because & was
    /// specified.
    pub fn is_initially_background(&self) -> bool {
        self.properties.initial_background
    }

    /// Mark this job as constructed.
    ///
    /// Copies of one evaluation share the job, so more than one copy reaches the launch point of a
    /// job the suspension interrupted; construction is a property of the shared job.
    pub fn mark_constructed(&self) {
        self.flags_mut().constructed = true;
    }

    /// Return whether we have internal or external procs, respectively.
    /// Internal procs are builtins, blocks, and functions.
    /// External procs include exec and external.
    pub fn has_external_proc(&self) -> bool {
        self.processes().iter().any(|p| !p.is_internal())
    }

    /// Return whether this job, when run, will want a job ID.
    /// Jobs that are only a single internal block do not get a job ID.
    pub fn wants_job_id(&self) -> bool {
        self.processes().len() > 1
            || !self.processes()[0].is_internal()
            || self.is_initially_background()
    }

    // Helper functions to check presence of flags on instances of jobs
    /// The job has been fully constructed, i.e. all its member processes have been launched
    pub fn is_constructed(&self) -> bool {
        self.flags().constructed
    }
    /// The job is complete, i.e. all its member processes have been reaped
    /// Return true if all processes in the job have completed.
    pub fn is_completed(&self) -> bool {
        assert!(!self.processes().is_empty());
        self.processes().iter().all(|p| p.is_completed())
    }

    /// Return whether the job has no process stages and at least one task stage.
    ///
    /// Such a job has no child wait handle, so its completion status is held by the job entry
    /// until a wait observes it.
    pub fn is_task_only(&self) -> bool {
        !self.is_foreground()
            && self.external_procs().next().is_none()
            && self
                .processes()
                .iter()
                .any(|process| process.task_id.get().is_some())
    }
    /// The job is in a stopped state
    /// Return true if all processes in the job are stopped or completed, and there is at least one
    /// stopped process.
    pub fn is_stopped(&self) -> bool {
        let mut has_stopped = false;
        for p in self.processes().iter() {
            if !p.is_completed() && !p.is_stopped() {
                return false;
            }
            has_stopped |= p.is_stopped();
        }
        has_stopped
    }
    /// The job is OK to be externally visible, e.g. to the user via `jobs`
    ///
    /// A foreground job that is merely running is the shell's own synchronous work: the prompt has
    /// not returned, and the evaluator is inside it, so the user cannot name it. It becomes visible
    /// when it is stopped, and a background job is visible from its creation. Hiding the foreground
    /// running job also keeps the pipeline that runs `jobs` itself out of its own listing.
    pub fn is_visible(&self) -> bool {
        !self.is_completed()
            && self.is_constructed()
            && !self.flags().disown_requested
            && !self.flags().carried
            && (!self.is_foreground() || self.is_stopped())
    }
    pub fn skip_notification(&self) -> bool {
        self.properties.skip_notification
    }
    #[allow(clippy::wrong_self_convention)]
    pub fn from_event_handler(&self) -> bool {
        self.properties.from_event_handler
    }

    /// Return whether this job's group is in the foreground.
    pub fn is_foreground(&self) -> bool {
        self.group().is_foreground()
    }

    /// Return whether we should post job_exit events.
    pub fn posts_job_exit_events(&self) -> bool {
        // Only report root job exits.
        // For example in `ls | begin ; cat ; end` we don't need to report the cat sub-job.
        if !self.flags().is_group_root {
            return false;
        }

        // Only jobs with external processes post job_exit events.
        self.has_external_proc()
    }

    /// Run ourselves. Returning once we complete or stop.
    pub fn continue_job(&self, parser: &mut Parser, descriptors: Option<&DescriptorScope>) {
        flogf!(
            proc_job_run,
            "Run job %d (%s), %s, %s",
            self.job_id(),
            self.command(),
            if self.is_completed() {
                "COMPLETED"
            } else {
                "UNCOMPLETED"
            },
            if parser.scope().is_interactive {
                "INTERACTIVE"
            } else {
                "NON-INTERACTIVE"
            }
        );

        // Wait for the status of our own job to change.
        while !fish_is_unwinding_for_exit() && !self.is_stopped() && !self.is_completed() {
            // Run the tasks that can run before waiting for an event.
            let _ = parser.run_scheduler(None);
            if fish_is_unwinding_for_exit() || self.is_stopped() || self.is_completed() {
                break;
            }
            process_mark_finished_children(parser, /*block_ok=*/ true, descriptors);
        }
        if self.is_completed() {
            // Set $status only if we are in the foreground and the last process in the job has
            // finished.
            let procs = self.processes();
            let p = procs.last().unwrap();
            if p.status().normal_exited() || p.status().signal_exited() {
                if let Some(statuses) = self.statuses() {
                    parser.set_last_statuses(statuses);
                    parser.libdata_mut().status_count += 1;
                }
            }
        }
    }

    /// Prepare to resume a stopped job by sending SIGCONT and clearing the stopped flag.
    /// Return true on success, false if we failed to send the signal.
    pub fn resume(&self) -> bool {
        self.flags_mut().notified_of_stop = false;
        if !self.signal(Signal::SIGCONT) {
            flogf!(
                proc_pgroup,
                "Failed to send SIGCONT to procs in job %s",
                self.command()
            );
            return false;
        }

        // Reset the status of each process instance
        for p in self.processes.iter() {
            p.stopped.store(false);
        }
        true
    }

    /// Send the specified signal to all processes in this job.
    /// Return true on success, false on failure.
    pub fn signal(&self, signal: Signal) -> bool {
        if let Some(pgid) = self.group().pgid() {
            if let Err(err) = killpg(pgid.as_nullable_pid(), signal) {
                perror_nix(&format!("killpg({pgid}, {})", signal.as_str()), err);
                return false;
            }
        } else {
            // This job lives in fish's pgroup and we need to signal procs individually.
            for p in self.external_procs() {
                if !p.is_completed() && kill(p.pid().unwrap().as_nullable_pid(), signal).is_err() {
                    return false;
                }
            }
        }
        true
    }

    /// Returns the statuses for this job.
    pub fn statuses(&self) -> Option<Statuses> {
        let mut st = Statuses::default();
        let mut has_status = false;
        let mut laststatus = 0;
        st.pipestatus.resize(self.processes().len(), 0);
        for (i, p) in self.processes().iter().enumerate() {
            let status = p.status();
            if status.is_empty() {
                // Corner case for if a variable assignment is part of a pipeline.
                // e.g. `false | set foo bar | true` will push 1 in the second spot,
                // for a complete pipestatus of `1 1 0`.
                st.pipestatus[i] = laststatus;
                continue;
            }
            if status.signal_exited() {
                st.kill_signal = Some(RawSignal::new(status.signal_code()));
            }
            laststatus = status.status_value();
            has_status = true;
            st.pipestatus[i] = status.status_value();
        }
        if !has_status {
            return None;
        }
        st.status = if self.flags().negate {
            if laststatus == 0 { 1 } else { 0 }
        } else {
            laststatus
        };
        Some(st)
    }
}

/// Whether this shell is attached to a tty.
pub fn is_interactive_session() -> bool {
    IS_INTERACTIVE_SESSION.load()
}
pub fn set_interactive_session(flag: bool) {
    IS_INTERACTIVE_SESSION.store(flag);
}
static IS_INTERACTIVE_SESSION: RelaxedAtomicBool = RelaxedAtomicBool::new(false);

/// Whether we are a login shell.
pub fn get_login() -> bool {
    IS_LOGIN.load()
}
pub fn mark_login() {
    IS_LOGIN.store(true);
}
/// Record that this process is not a login shell.
pub fn unmark_login() {
    IS_LOGIN.store(false);
}
static IS_LOGIN: RelaxedAtomicBool = RelaxedAtomicBool::new(false);

/// If this flag is set, fish will never fork or run execve. It is used to put fish into a syntax
/// verifier mode where fish tries to validate the syntax of a file but doesn't actually do
/// anything.
pub fn no_exec() -> bool {
    IS_NO_EXEC.load()
}
pub fn mark_no_exec() {
    IS_NO_EXEC.store(true);
}
static IS_NO_EXEC: RelaxedAtomicBool = RelaxedAtomicBool::new(false);

/// The current job control mode.
///
/// Must be one of job_control_t::all, job_control_t::interactive and job_control_t::none.
pub fn get_job_control_mode() -> JobControl {
    unsafe { std::mem::transmute(JOB_CONTROL_MODE.load(Ordering::Relaxed)) }
}
pub fn set_job_control_mode(mode: JobControl) {
    JOB_CONTROL_MODE.store(mode as u8, Ordering::Relaxed);

    // HACK: when fish (or any shell) launches a job with job control, it will put the job into its
    // own pgroup and call tcsetpgrp() to allow that pgroup to own the terminal (making fish a
    // background process). When the job finishes, fish will try to reclaim the terminal via
    // tcsetpgrp(), but as fish is now a background process it will receive SIGTTOU and stop! Ensure
    // that doesn't happen by ignoring SIGTTOU.
    // Note that if we become interactive, we also ignore SIGTTOU.
    if mode == JobControl::All {
        unsafe {
            libc::signal(SIGTTOU, SIG_IGN);
        }
    }
}
static JOB_CONTROL_MODE: AtomicU8 = AtomicU8::new(JobControl::Interactive as u8);

/// Notify the user about stopped or terminated jobs, and delete completed jobs from the job list.
/// If `interactive` is set, allow removing interactive jobs; otherwise skip them.
/// Return whether text was printed to stdout.
pub fn job_reap(
    parser: &mut Parser,
    interactive: bool,
    descriptors: Option<&DescriptorScope>,
) -> bool {
    // Early out for the common case that there are no jobs.
    if parser.jobs().is_empty() {
        return false;
    }

    process_mark_finished_children(parser, /*block_ok=*/ false, descriptors);
    process_clean_after_marking(parser, interactive)
}

/// Return the list of background jobs which we should warn the user about, if the user attempts to
/// exit. An empty result (common) means no such jobs.
pub fn jobs_requiring_warning_on_exit(parser: &Parser) -> Vec<Rc<Job>> {
    let mut result = vec![];
    for job in parser.jobs() {
        if !job.is_foreground() && job.is_constructed() && !job.is_completed() {
            result.push(job.clone());
        }
    }
    result
}

/// Print the exit warning for the given jobs, which should have been obtained via
/// jobs_requiring_warning_on_exit().
pub fn print_exit_warning_for_jobs(jobs: &[Rc<Job>]) {
    printf!("%s\n", wgettext!("There are still jobs active:"));
    printf!("\n   PID  %s\n", wgettext!("Command"));
    for j in jobs {
        match j.external_procs().next().and_then(|p| p.pid()) {
            Some(pid) => printf!("%6d  %s\n", pid, j.command()),
            None => printf!("%6s  %s\n", "-", j.command()),
        }
    }
    printf!(
        "\n%s\n",
        wgettext!("A second attempt to exit will terminate them."),
    );
    printf!(
        "%s\n",
        wgettext!("Use 'disown PID' to remove jobs from the list without terminating them."),
    );
    reader_schedule_prompt_repaint();
}

/// Use the procfs filesystem to look up how many jiffies of cpu time was used by a given pid. This
/// function is only available on systems with the procfs file entry 'stat', i.e. Linux.
pub fn proc_get_jiffies(inpid: Pid) -> ClockTicks {
    if !*HAVE_PROC_STAT {
        return 0;
    }

    let filename = format!("/proc/{}/stat", inpid);
    let Ok(buf) = fs::read(filename) else {
        return 0;
    };

    let mut timesstrs = buf.split(|c| *c == b' ').skip(13);
    let mut sum = 0;
    for _ in 0..4 {
        let Some(timestr) = timesstrs.next() else {
            return 0;
        };
        let Ok(timestr) = std::str::from_utf8(timestr) else {
            return 0;
        };
        let Ok(time) = str::parse::<u64>(timestr) else {
            return 0;
        };
        sum += time;
    }
    sum
}

/// Update process time usage for all processes by calling the proc_get_jiffies function for every
/// process of every job.
pub fn proc_update_jiffies(parser: &mut Parser) {
    for job in parser.jobs() {
        for p in job.external_procs() {
            p.last_times.replace(ProcTimes {
                time: timef(),
                jiffies: proc_get_jiffies(p.pid().unwrap()),
            });
        }
    }
}

/// Initializations.
pub fn proc_init() {
    signal_set_handlers_once(false);
}

/// Set the status of `proc` to `status`.
fn handle_child_status(job: &Job, proc: &Process, status: ProcStatus) {
    proc.status.set(status);
    if status.stopped() {
        proc.stopped.store(true);
    } else if status.continued() {
        proc.stopped.store(false);
    } else {
        proc.completed.store(true);
    }

    // If the child was killed by SIGINT or SIGQUIT, then cancel the entire group if interactive. If
    // not interactive, we have historically re-sent the signal to ourselves; however don't do that
    // if the signal is trapped (#6649).
    // Note the asymmetry: if the fish process gets SIGINT we will run SIGINT handlers. If a child
    // process gets SIGINT we do not run SIGINT handlers; we just don't exit. This should be
    // rationalized.
    if status.signal_exited() {
        let sig = status.signal_code();
        if [SIGINT, SIGQUIT].contains(&sig) {
            if is_interactive_session() {
                // Mark the job group as cancelled.
                job.group().cancel_with_signal(RawSignal::new(sig));
            } else if !event::is_signal_observed(sig) {
                // Deliver the SIGINT or SIGQUIT signal to ourself since we're not interactive.
                let act =
                    SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty()).into();

                unsafe {
                    libc::sigaction(sig, &act, std::ptr::null_mut());
                    libc::kill(libc::getpid(), sig);
                }
            }
        }
    }
}

/// Wait for any process finishing, or receipt of a signal.
pub fn proc_wait_any(parser: &mut Parser) {
    process_mark_finished_children(parser, /*block_ok=*/ true, /*descriptors=*/ None);
    let is_interactive = parser.scope().is_interactive;
    process_clean_after_marking(parser, is_interactive);
}

/// Reap finished children and collect completed jobs, without waiting for an event.
pub(crate) fn proc_clean_jobs(parser: &mut Parser) {
    process_mark_finished_children(parser, /*block_ok=*/ false, /*descriptors=*/ None);
    let is_interactive = parser.scope().is_interactive;
    process_clean_after_marking(parser, is_interactive);
}

/// Send SIGHUP to the list `jobs`, excepting those which are in fish's pgroup.
pub fn hup_jobs(jobs: &[Rc<Job>]) {
    let fish_pgrp = getpgrp();
    let mut kill_list = Vec::new();
    for j in jobs {
        let Some(pgid) = j.pgid() else { continue };
        if pgid.as_nullable_pid() != fish_pgrp && !j.is_completed() {
            j.signal(Signal::SIGHUP);
            if j.is_stopped() {
                j.signal(Signal::SIGCONT);
            }

            // For most applications, the above alone is sufficient for the suspended process to
            // exit. But for TUI applications attached to the tty, when we SIGCONT them they might
            // immediately try to re-attach to the tty and end up immediately back in a stopped
            // state! In this case, when the shell exits and gives up control of the tty, the kernel
            // tty driver typically sends SIGHUP + SIGCONT on its own, and with the shell no longer
            // in control of the tty, the child process won't receive SIGTTOU this time around and
            // can properly handle the SIGHUP and exit.
            // Anyway, the fun part of all this is that WSLv1 doesn't do any of this and stopped
            // backgrounded child processes that want tty access will remain stopped with SIGTTOU
            // indefinitely.
            if is_windows_subsystem_for_linux(WSL::V1) {
                kill_list.push(j);
            }
        }
    }

    if !kill_list.is_empty() {
        // Sleep once for all child processes to give them a chance to handle SIGHUP if they can
        // handle SIGHUP+SIGCONT without running into SIGTTOU.
        std::thread::sleep(std::time::Duration::from_millis(50));
        for j in kill_list.drain(..) {
            j.signal(Signal::SIGKILL);
        }
    }
}

/// Where the status of a process the shell has no job entry for goes.
///
/// A disowned job's processes leave the job table, and processification creates a process the shell
/// never lists; the registration says what the reaper does with the status it collects.
pub(crate) enum DisownedOutcome {
    /// The detached process that continues the evaluation receives the status.
    Forward(Rc<ForwardSink>),
    /// The wait handle is completed, so a wait naming the pid observes the status.
    Join(WaitHandleRef),
    /// The status is collected and discarded.
    Discard,
}

/// The channel that reports a detached process's carried processes' statuses to it.
///
/// A record is one process identifier and one wait status, written as one atomic pipe write. The
/// write end closes when the last registered process has been reported, so the detached process
/// observes end of file exactly when no status remains to arrive.
pub(crate) struct ForwardSink {
    /// The write end, while a process remains to report.
    write: RefCell<Option<OwnedFd>>,
    /// The number of processes whose status is still to be written.
    remaining: Cell<usize>,
}

impl ForwardSink {
    /// Return a sink for `count` processes, writing on `write`.
    pub(crate) fn new(write: OwnedFd, count: usize) -> Rc<ForwardSink> {
        let sink = Rc::new(ForwardSink {
            write: RefCell::new(Some(write)),
            remaining: Cell::new(count),
        });
        sink.close_if_complete();
        sink
    }

    /// Report the wait status of the process `pid`.
    fn report(&self, pid: Pid, status: libc::c_int) {
        let mut record = [0_u8; 2 * size_of::<libc::c_int>()];
        record[..4].copy_from_slice(&pid.get().to_ne_bytes());
        record[4..].copy_from_slice(&status.to_ne_bytes());
        let failed = match self.write.borrow().as_ref() {
            Some(write) => nix::unistd::write(write, &record).is_err(),
            None => false,
        };
        if failed {
            // The detached process is gone; nothing remains to report to it.
            self.write.borrow_mut().take();
        }
        self.finish_one();
    }

    /// Record that one registered process will not be reported.
    fn abandon(&self) {
        self.finish_one();
    }

    fn finish_one(&self) {
        self.remaining.set(self.remaining.get().saturating_sub(1));
        self.close_if_complete();
    }

    /// Close the write end once every registered process has been reported.
    fn close_if_complete(&self) {
        if self.remaining.get() == 0 {
            self.write.borrow_mut().take();
        }
    }
}

/// The channel a detached process receives its carried processes' statuses on.
pub(crate) struct StatusForwarding {
    /// The read end of the channel.
    read: OwnedFd,
    /// The processes whose status has not arrived.
    outstanding: BTreeSet<Pid>,
}

impl StatusForwarding {
    /// Return the forwarding state for the process `read` reports, owing `outstanding` statuses.
    pub(crate) fn new(read: OwnedFd, outstanding: BTreeSet<Pid>) -> StatusForwarding {
        StatusForwarding { read, outstanding }
    }

    /// Return the descriptor that becomes readable when a status arrives.
    pub(crate) fn read_fd(&self) -> RawFd {
        self.read.as_raw_fd()
    }
}

/// Record `outcome` as what the shell does with the status of the process `pid`.
pub(crate) fn register_disowned_process(parser: &mut Parser, pid: Pid, outcome: DisownedOutcome) {
    parser.disowned_processes().insert(pid, outcome);
}

/// Record every process of `job` as one the shell reaps without a job entry, discarding its status.
pub(crate) fn register_disowned_processes(parser: &mut Parser, job: &Job) {
    for process in job.external_procs() {
        if let Some(pid) = process.pid() {
            register_disowned_process(parser, pid, DisownedOutcome::Discard);
        }
    }
}

/// Return whether a job entry still names the process `pid`.
fn job_entry_names_process(parser: &Parser, pid: Pid) -> bool {
    parser.jobs().iter().any(|job| {
        job.processes()
            .iter()
            .any(|process| process.pid() == Some(pid) && !process.is_completed())
    })
}

/// Reap the processes that have no job entry, and dispatch each status to its outcome.
///
/// This is the shell's only collector of such a process: the entry that named it is gone, so a
/// status that is not dispatched here is a zombie.
fn reap_disowned_processes(parser: &mut Parser) {
    let pids: Vec<Pid> = parser.disowned_processes().keys().copied().collect();
    for pid in pids {
        if job_entry_names_process(parser, pid) {
            // A process a live entry still names is that entry's to collect: taking the status here
            // would leave the entry's own `waitpid` with none to read. Only a disowned process that
            // its entry still names reaches this: a forwarded or joined one names no entry.
            debug_assert!(
                matches!(
                    parser.disowned_processes().get(&pid),
                    Some(DisownedOutcome::Discard)
                ),
                "a forwarded or joined process names no job entry"
            );
            continue;
        }
        let mut raw: libc::c_int = 0;
        // SAFETY: `waitpid` reads its two scalar arguments and writes the status it is given.
        let reaped = unsafe { libc::waitpid(pid.as_pid_t(), &mut raw, WNOHANG) };
        if reaped == 0 {
            // The process is still running.
            continue;
        }
        if reaped < 0 {
            let err = Errno::last();
            if err == Errno::EINTR {
                continue;
            }
            // The process is no longer this shell's child, so it has no status to report.
            if let Some(DisownedOutcome::Forward(sink)) = parser.disowned_processes().remove(&pid) {
                sink.abandon();
            }
            continue;
        }
        let Some(outcome) = parser.disowned_processes().remove(&pid) else {
            continue;
        };
        flogf!(proc_reap_external, "Reaped disowned PID %d", pid);
        match outcome {
            DisownedOutcome::Discard => {}
            DisownedOutcome::Join(handle) => {
                if !handle.is_completed() {
                    handle.set_status_and_complete(ProcStatus::from_waitpid(raw).status_value());
                }
            }
            DisownedOutcome::Forward(sink) => sink.report(pid, raw),
        }
    }
}

/// Apply the status the parent forwarded for the process `pid`.
fn apply_forwarded_status(parser: &mut Parser, pid: Pid, raw_status: libc::c_int) {
    let status = ProcStatus::from_waitpid(raw_status);
    let Some(job) = parser
        .jobs()
        .iter()
        .find(|job| {
            job.external_procs()
                .any(|process| process.pid() == Some(pid))
        })
        .cloned()
    else {
        return;
    };
    let Some(process) = job
        .processes()
        .iter()
        .find(|process| process.pid() == Some(pid))
    else {
        return;
    };
    process.status.set(status);
    process.stopped.store(false);
    process.completed.store(true);
    topic_monitor::principal().post(Topic::SigChld);
}

/// Abandon the process `pid`, whose status the parent did not report before the channel closed.
///
/// It cannot arrive any more, so the job that carries it leaves the table and the evaluation that
/// waits for it finishes through the missing-entry path, keeping the status it already had.
fn abandon_forwarded_process(parser: &mut Parser, pid: Pid) {
    let Some(job) = parser
        .jobs()
        .iter()
        .find(|job| {
            job.external_procs()
                .any(|process| process.pid() == Some(pid))
        })
        .cloned()
    else {
        return;
    };
    crate::parse_execution::remove_job(parser, &job);
}

/// Read every status the detached process's parent has forwarded, and apply it.
///
/// Return whether a status arrived. End of file is the parent's last word: a process whose status
/// has not arrived by then has none to report.
pub(crate) fn drain_forwarded_statuses(parser: &mut Parser) -> bool {
    if parser.status_forwarding().is_none() {
        return false;
    }
    let mut records: Vec<(Pid, libc::c_int)> = Vec::new();
    let mut at_end = false;
    {
        let forwarding = parser
            .status_forwarding()
            .as_ref()
            .expect("the channel is open");
        loop {
            let mut record = [0_u8; 2 * size_of::<libc::c_int>()];
            match nix::unistd::read(&forwarding.read, &mut record) {
                Ok(0) => {
                    at_end = true;
                    break;
                }
                Ok(n) if n == record.len() => {
                    let pid = i32::from_ne_bytes(record[..4].try_into().unwrap());
                    let status = i32::from_ne_bytes(record[4..].try_into().unwrap());
                    records.push((Pid::new(pid), status));
                }
                // A record is one atomic write, so a short read is the channel's end.
                Ok(_) => {
                    at_end = true;
                    break;
                }
                Err(Errno::EINTR) => continue,
                Err(err) if [Errno::EAGAIN, Errno::EWOULDBLOCK].contains(&err) => break,
                Err(_) => {
                    at_end = true;
                    break;
                }
            }
        }
    }

    let reported: BTreeSet<Pid> = records.iter().map(|(pid, _)| *pid).collect();
    if at_end {
        let outstanding = parser
            .status_forwarding()
            .take()
            .map_or_else(BTreeSet::new, |forwarding| forwarding.outstanding);
        for pid in outstanding {
            if !reported.contains(&pid) {
                abandon_forwarded_process(parser, pid);
            }
        }
    } else if let Some(forwarding) = parser.status_forwarding() {
        forwarding.outstanding.retain(|pid| !reported.contains(pid));
        if forwarding.outstanding.is_empty() {
            parser.status_forwarding().take();
        }
    }

    let applied = !records.is_empty();
    for (pid, status) in records {
        apply_forwarded_status(parser, pid, status);
    }
    applied
}

/// See if any reapable processes have exited, and mark them accordingly.
/// \param block_ok if no reapable processes have exited, block until one is (or until we receive a
/// signal).
pub(crate) fn process_mark_finished_children(
    parser: &mut Parser,
    block_ok: bool,
    descriptors: Option<&DescriptorScope>,
) {
    // A detached process's carried children are another process's; their statuses arrive on the
    // channel before the wait decision, so a status already reported is acted on.
    drain_forwarded_statuses(parser);
    // The processes that have no job entry are reaped on every pass, not only when a job's own
    // status changed: the shell's `wait` for the process a detachment created blocks on that
    // handle, and a process nothing else observes would otherwise wait for a job-status change that
    // never comes.
    reap_disowned_processes(parser);
    // Get the exit and signal generations of all reapable processes.
    // The exit generation tells us if we have an exit; the signal generation allows for detecting
    // SIGHUP and SIGINT.
    // Go through each process and figure out if and how it wants to be reaped.
    let mut reapgens = GenerationsList::invalid();
    for j in parser.jobs() {
        for proc in j.processes().iter() {
            if !j.can_reap(proc) {
                continue;
            }

            let procgens = proc.gens.get();
            if proc.has_pid() {
                // Reaps with a pid.
                reapgens.sigchld = reapgens.sigchld.min(procgens.sigchld);
                reapgens.sighupintterm = reapgens.sighupintterm.min(procgens.sighupintterm);
            }
        }
    }

    // Now check for changes, optionally waiting.
    if !topic_monitor::principal().check(&mut reapgens, /*wait=*/ false) {
        if !block_ok {
            return;
        }
        // Wait for a topic change, or for a status the detached process's parent forwards: the
        // channel is a readiness source beside the topic monitor, and the drain above is what acts
        // on a status that has already arrived.
        loop {
            parser.wait_for_status_sources();
            if topic_monitor::principal().check(&mut reapgens, /*wait=*/ false) {
                break;
            }
            if drain_forwarded_statuses(parser) {
                break;
            }
        }
    }

    // We got some changes. Since we last checked we received SIGCHLD, and or HUP/INT.
    // Update the hup/int generations and reap any reapable processes.
    // We structure this as two loops for some simplicity.
    // First reap all pids.
    for j in parser.jobs() {
        for proc in j.processes() {
            // Check if it is an external proc (has a pid) and is reapable.
            if !proc.has_pid() || !j.can_reap(proc) {
                continue;
            }
            // Always update the signal hup/int gen.
            // Check for a new sigchild - if we got one then waitpid().
            let mut procgens = proc.gens.get();
            procgens.sighupintterm = reapgens.sighupintterm;
            let got_new_sigchld = procgens.sigchld != reapgens.sigchld;
            if got_new_sigchld {
                procgens.sigchld = reapgens.sigchld;
            }
            proc.gens.set(procgens);

            // Nothing to do if we did not get a new sigchld.
            if !got_new_sigchld {
                continue;
            }

            // Ok, we are reapable. Run waitpid()!
            let mut statusv: libc::c_int = -1;
            let pid = unsafe {
                libc::waitpid(
                    proc.pid().unwrap().as_pid_t(),
                    &mut statusv,
                    WNOHANG | WUNTRACED | WCONTINUED,
                )
            };
            if pid == 0 {
                continue;
            }
            let pid = Pid::new(pid);
            assert_eq!(pid, proc.pid().unwrap(), "Unexpected waitpid() return");

            // The process has stopped or exited! Update its status.
            let status = ProcStatus::from_waitpid(statusv);
            handle_child_status(j, proc, status);
            if status.stopped() {
                j.group().set_is_foreground(false);
            }
            if status.continued() {
                j.flags_mut().notified_of_stop = false;
            }
            if status.normal_exited() || status.signal_exited() {
                flogf!(
                    proc_reap_external,
                    "Reaped external process '%s' (pid %d, status %d)",
                    proc.argv0().unwrap(),
                    pid,
                    proc.status().status_value()
                );

                descriptors.map(capture_pipe_read_finished_process_output);
            } else {
                assert!(status.stopped() || status.continued());
                flogf!(
                    proc_reap_external,
                    "External process '%s' (pid %d, %s)",
                    proc.argv0().unwrap(),
                    proc.pid().unwrap(),
                    if proc.status().stopped() {
                        "stopped"
                    } else {
                        "continued"
                    }
                );
            }
        }
    }
}

fn capture_pipe_read_finished_process_output(descriptors: &DescriptorScope) {
    if let Some(FdReferent::Resource(FdResource::CapturePipe(capture_pipe))) = descriptors
        .binding(STDOUT_FILENO)
        .and_then(|binding| binding.referent.as_ref())
    {
        capture_pipe.read_all_available();
    }
}

/// Collect the output completed external processes wrote into a capture pipe.
pub(crate) fn collect_finished_process_output(descriptors: &DescriptorScope) {
    capture_pipe_read_finished_process_output(descriptors);
    if let Some(FdReferent::Resource(FdResource::CapturePipe(stderr_capture_pipe))) = descriptors
        .binding(STDERR_FILENO)
        .and_then(|binding| binding.referent.as_ref())
    {
        stderr_capture_pipe.read_all_available();
    }
}

/// Generate process_exit events for any completed processes in `j`.
fn generate_process_exit_events(j: &Job, out_evts: &mut Vec<(Option<crate::task::TaskId>, Event)>) {
    // Historically we have avoided generating events for foreground jobs from event handlers, as an
    // event handler may itself produce a new event.
    if j.from_event_handler() && j.is_foreground() {
        return;
    }
    // A foreground job settles in stage order: a later stage's completion must not be reported
    // before an earlier stage's. Its events are generated once the job has completed or stopped,
    // and then for the completed prefix of its processes. The shell is waiting on the job, so no
    // observer sees the report earlier.
    let settle_in_stage_order = j.is_foreground();
    if settle_in_stage_order && !j.is_completed() && !j.is_stopped() {
        return;
    }
    for p in j.external_procs() {
        if !p.is_completed() {
            if settle_in_stage_order {
                break;
            }
            continue;
        }
        if p.posted_proc_exit.load() {
            continue;
        }
        p.posted_proc_exit.store(true);
        out_evts.push((
            j.owner_task(),
            Event::process_exit(p.pid().unwrap(), p.status().status_value()),
        ));
    }
}

/// Given a job that has completed, generate job_exit and caller_exit events.
fn generate_job_exit_events(j: &Job, out_evts: &mut Vec<(Option<crate::task::TaskId>, Event)>) {
    // Generate proc and job exit events, except for foreground jobs originating in event handlers.
    if !j.from_event_handler() || !j.is_foreground() {
        // job_exit events.
        if j.posts_job_exit_events() {
            if let Some(last_pid) = j.last_pid() {
                out_evts.push((j.owner_task(), Event::job_exit(last_pid, j.internal_job_id)));
            }
        }
    }
    // Generate caller_exit events.
    out_evts.push((
        j.owner_task(),
        Event::caller_exit(j.internal_job_id, j.job_id()),
    ));
}

/// Return whether to emit a fish_job_summary call for a process.
fn proc_wants_summary(j: &Job, p: &Process) -> bool {
    // Are we completed with a pid?
    if !p.is_completed() || !p.has_pid() {
        return false;
    }

    // Did we die due to a signal other than SIGPIPE?
    let s = p.status();
    if !s.signal_exited() || s.signal_code() == SIGPIPE {
        return false;
    }

    // Does the job want to suppress notifications?
    // Note we always report crashes.
    if j.skip_notification() && !CRASHSIGNALS.contains(&s.signal_code()) {
        return false;
    }

    true
}

/// Return whether to emit a fish_job_summary call for a job as a whole. We may also emit this for
/// its individual processes.
fn job_wants_summary(j: &Job) -> bool {
    // Do we just skip notifications?
    if j.skip_notification() {
        return false;
    }

    // Do we have a single process which will also report? If so then that suffices for us.
    if j.processes().len() == 1 && proc_wants_summary(j, &j.processes()[0]) {
        return false;
    }

    // Are we foreground?
    // The idea here is to not print status messages for jobs that execute in the foreground (i.e.
    // without & and without being `bg`).
    if j.is_foreground() {
        return false;
    }

    true
}

/// Return whether we want to emit a fish_job_summary call for a job or any of its processes.
fn job_or_proc_wants_summary(j: &Job) -> bool {
    job_wants_summary(j) || j.processes().iter().any(|p| proc_wants_summary(j, p))
}

/// Invoke the fish_job_summary function by executing the given command.
fn call_job_summary(parser: &mut Parser, cmd: &wstr) {
    let event = Event::generic(L!("fish_job_summary").to_owned());
    let b = parser.push_block(Block::event_block(event));
    let saved_status = parser.last_statuses();
    let descriptors = parser.current_task_effective_scope().with_shell_standard();
    parser.eval(cmd, &descriptors);
    parser.set_last_statuses(saved_status);
    parser.pop_block(b);
}

// Return a command which invokes fish_job_summary.
// The process pointer may be null, in which case it represents the entire job.
// Note this implements the arguments which fish_job_summary expects.
fn summary_command(j: &Job, p: Option<&Process>) -> WString {
    let mut buffer = L!("fish_job_summary").to_owned();

    // Job id.
    buffer += &sprintf!(" %s", j.job_id().to_wstring())[..];

    // 1 if foreground, 0 if background.
    buffer += &sprintf!(" %d", if j.is_foreground() { 1 } else { 0 })[..];

    // Command.
    buffer.push(' ');
    buffer += &escape(j.command())[..];

    match p {
        None => {
            // No process, we are summarizing the whole job.
            buffer += if j.is_stopped() {
                L!(" STOPPED")
            } else {
                L!(" ENDED")
            };
        }
        Some(p) => {
            // We are summarizing a process which exited with a signal.
            // Arguments are the signal name and description.
            let sig = RawSignal::new(p.status().signal_code());
            buffer.push(' ');
            buffer += &escape(sig.name())[..];

            buffer.push(' ');
            buffer += &escape(sig.desc())[..];

            // If we have multiple processes, we also append the pid and argv.
            if j.external_procs().count() > 1 {
                // I don't think it's safe to blindly unwrap here because even though we exited with
                // a signal, the job could have contained a fish function?
                let pid = p.pid().map_or("-".to_owned(), |p| p.to_string());
                buffer += &sprintf!(" %s", pid)[..];

                buffer.push(' ');
                buffer += &escape(p.argv0().unwrap())[..];
            }
        }
    }
    buffer
}

// Summarize a list of jobs, by emitting calls to fish_job_summary.
// Note the given list must NOT be the parser's own job list, since the call to fish_job_summary
// could modify it.
fn summarize_jobs(parser: &mut Parser, jobs: &[Rc<Job>]) -> bool {
    if jobs.is_empty() {
        return false;
    }

    for j in jobs {
        if j.is_stopped() {
            call_job_summary(parser, &summary_command(j, None));
        } else {
            // Completed job.
            for p in j.processes().iter() {
                if proc_wants_summary(j, p) {
                    call_job_summary(parser, &summary_command(j, Some(p)));
                }
            }

            // Overall status for the job.
            if job_wants_summary(j) {
                call_job_summary(parser, &summary_command(j, None));
            }
        }
    }
    true
}

/// Remove all disowned jobs whose job chain is fully constructed (that is, do not erase disowned
/// jobs that still have an in-flight parent job). Note we never print statuses for such jobs.
fn remove_disowned_jobs(jobs: &mut Vec<Rc<Job>>) {
    jobs.retain(|j| !j.flags().disown_requested || !j.is_constructed());
}

/// Given that a job has completed, check if it may be wait'ed on; if so add it to the wait handle
/// store. Then mark all wait handles as complete.
fn save_wait_handle_for_completed_job(job: &Job, store: &mut WaitHandleStore) {
    assert!(job.is_completed(), "Job not completed");
    // Are we a background job?
    if !job.is_foreground() {
        for proc in job.processes().iter() {
            if let Some(wh) = proc.make_wait_handle(job.internal_job_id) {
                store.add(wh);
            }
        }
    }

    // Mark all wait handles as complete (but don't create just for this).
    for proc in job.processes().iter() {
        if let Some(wh) = proc.wait_handle() {
            wh.set_status_and_complete(proc.status().status_value());
        }
    }
}

/// Remove completed jobs from the job list, printing status messages as appropriate.
/// Return whether something was printed.
fn process_clean_after_marking(parser: &mut Parser, interactive: bool) -> bool {
    // This function may fire an event handler, we do not want to call ourselves recursively (to
    // avoid infinite recursion).
    if parser.scope().is_cleaning_procs {
        return false;
    }

    let _cleaning = parser.push_scope(|s| s.is_cleaning_procs = true);

    // Remove all disowned jobs.
    remove_disowned_jobs(parser.jobs_mut());

    // Accumulate exit events into a new list, which we fire after the list manipulation is
    // complete. An event names the task that launched the job, which evaluates its handlers.
    let mut exit_events: Vec<(Option<crate::task::TaskId>, Event)> = vec![];

    // Defer processing under-construction jobs or jobs that want a message when we are not
    // interactive.
    let should_process_job = |j: &Job| {
        // Do not attempt to process jobs which are not yet constructed.
        // Do not attempt to process jobs that need to print a status message,
        // unless we are interactive, in which case printing is OK.
        j.is_constructed() && (interactive || !job_or_proc_wants_summary(j))
    };

    // The list of jobs to summarize. Some of these jobs are completed and are removed from the
    // parser's job list, others are stopped and remain in the list.
    let mut jobs_to_summarize = vec![];

    // Handle stopped jobs. These stay in our list.
    for j in parser.jobs() {
        if j.is_stopped()
            && !j.flags().notified_of_stop
            && should_process_job(j)
            && job_wants_summary(j)
        {
            j.flags_mut().notified_of_stop = true;
            jobs_to_summarize.push(j.clone());
        }
    }

    // Generate process_exit events for finished processes.
    for j in parser.jobs() {
        generate_process_exit_events(j, &mut exit_events);
    }

    // A completed background job whose stages are all tasks has no child wait handle; record its
    // status for a later wait before the job entry is removed.
    let task_completions: Vec<TaskJobCompletion> = parser
        .jobs()
        .iter()
        .filter(|job| job.is_completed() && should_process_job(job) && job.is_task_only())
        .map(|job| TaskJobCompletion {
            internal_job_id: job.internal_job_id,
            job_id: job.job_id(),
            status: job.statuses().map_or(0, |statuses| statuses.status),
        })
        .collect();
    for completion in task_completions {
        parser.record_task_job_completion(completion);
    }

    // A job whose stage task is still evaluating is not complete even when its processes report
    // completion; keep its entry so a wait on it can wake the task.
    let live_job_ids: Vec<InternalJobId> = parser
        .jobs()
        .iter()
        .filter(|job| parser.job_has_live_tasks(job))
        .map(|job| job.internal_job_id)
        .collect();

    // Remove completed, processable jobs from our job list.
    let mut completed_jobs = vec![];
    parser.jobs_mut().retain(|j| {
        if !should_process_job(j) || !j.is_completed() || live_job_ids.contains(&j.internal_job_id)
        {
            return true;
        }
        // We are committed to removing this job.
        // Remember it for summary later, generate exit events, maybe save its wait handle if it
        // finished in the background.
        if job_or_proc_wants_summary(j) {
            jobs_to_summarize.push(j.clone());
        }
        generate_job_exit_events(j, &mut exit_events);
        completed_jobs.push(j.clone());
        false
    });
    for j in completed_jobs {
        save_wait_handle_for_completed_job(&j, parser.mut_wait_handles());
        parser.forget_collected_job_status(j.internal_job_id);
    }

    // Emit calls to fish_job_summary.
    let printed = summarize_jobs(parser, &jobs_to_summarize);

    // Post pending exit events.
    for (owner, evt) in exit_events {
        event::fire_for_task(parser, evt, owner);
    }

    if printed {
        _ = std::io::stdout().flush();
    }

    printed
}

/// Check for /proc/self/stat to see if we are running with Linux-style procfs.
pub static HAVE_PROC_STAT: LazyLock<bool> =
    LazyLock::new(|| fs::metadata("/proc/self/stat").is_ok());

/// The signals that signify crashes to us.
const CRASHSIGNALS: [libc::c_int; 6] = [SIGABRT, SIGBUS, SIGFPE, SIGILL, SIGSEGV, SIGSYS];

#[cfg(test)]
mod tests {
    use super::{
        ForwardSink, InternalJobId, Job, JobProperties, Pid, Process, ProcessType,
        StatusForwarding, SuspensionAvailability, SuspensionDirection, SuspensionForm,
        SuspensionHandle, SuspensionRecord, drain_forwarded_statuses,
    };
    use crate::descriptor::FdResource;
    use crate::env::EnvStack;
    use crate::fds::{make_autoclose_pipes, make_fd_nonblocking};
    use crate::io::CapturePipe;
    use crate::parser::{CancelBehavior, Parser};
    use crate::task::TaskId;
    use crate::tests::prelude::*;
    use fish_widestring::{L, ToWString as _};
    use std::collections::BTreeSet;
    use std::os::fd::{AsRawFd as _, OwnedFd};
    use std::rc::Rc;
    use std::sync::Arc;

    #[test]
    fn test_suspension_handle_parse_and_render() {
        let handle = SuspensionHandle::parse(L!("^12")).expect("a handle word");
        assert_eq!(handle.to_wstring(), L!("^12"));
        assert_eq!(SuspensionHandle::parse(L!("12")), None);
        assert_eq!(SuspensionHandle::parse(L!("^")), None);
        assert_eq!(SuspensionHandle::parse(L!("^1x")), None);
    }

    // The suspended command's side is the side the record names. A consumer uses the opposite
    // side, and a duplex channel is its own dual.
    #[test]
    fn suspension_direction_dual_is_an_involution() {
        for direction in [
            SuspensionDirection::In,
            SuspensionDirection::Out,
            SuspensionDirection::InOut,
        ] {
            assert_eq!(direction.dual().dual(), direction);
        }
        assert_eq!(SuspensionDirection::In.dual(), SuspensionDirection::Out);
        assert_eq!(SuspensionDirection::Out.dual(), SuspensionDirection::In);
        assert_eq!(
            SuspensionDirection::InOut.dual(),
            SuspensionDirection::InOut
        );
    }

    // The record owns the shell ends; a snapshot for validation must not take one, and a later take
    // must still find the same entries.
    #[test]
    fn suspension_record_stores_resources() {
        test_init();
        let (_read_end, write_end) = nix::unistd::pipe().expect("a pipe");
        let write_fd = write_end.as_raw_fd();
        let capture = CapturePipe::create(1024).expect("a capture pipe");
        let capture_identity = Arc::clone(&capture);
        let record = SuspensionRecord::new(SuspensionForm::Task);
        record.record_descriptor(0, SuspensionDirection::In, write_end);
        record.record_capture(1, SuspensionDirection::Out, Arc::clone(&capture));
        record.record_capture(5, SuspensionDirection::Out, capture);

        let snapshot = record
            .recorded_entry(0)
            .expect("the descriptor is recorded");
        assert_eq!(snapshot.0, SuspensionDirection::In);
        assert!(matches!(snapshot.1, FdResource::Descriptor(_)));
        assert!(record.recorded_entry(2).is_none());

        let taken = record.take_all_descriptors();
        match taken.get(&0).expect("the descriptor is recorded") {
            (SuspensionDirection::In, FdResource::Descriptor(descriptor)) => {
                assert_eq!(descriptor.as_raw_fd(), write_fd);
            }
            _ => panic!("a recorded descriptor is an owned descriptor resource"),
        }
        for fd in [1, 5] {
            match taken.get(&fd).expect("the capture is recorded") {
                (SuspensionDirection::Out, FdResource::CapturePipe(recorded)) => {
                    assert!(
                        Arc::ptr_eq(recorded, &capture_identity),
                        "the record keeps the capture resource, not a target"
                    );
                }
                _ => panic!("a recorded capture is a capture resource"),
            }
        }
        assert!(record.take_all_descriptors().is_empty());
        assert!(record.take_descriptor(0).is_none());
    }

    /// One operation a suspension consumer can apply; two aliases apply it to one record.
    #[derive(Clone, Copy, Debug)]
    enum ConsumerOp {
        Consume,
        Find,
        TakeDescriptor,
        TakeAllDescriptors,
        TakeContinuation,
    }

    const CONSUMER_OPS: [ConsumerOp; 5] = [
        ConsumerOp::Consume,
        ConsumerOp::Find,
        ConsumerOp::TakeDescriptor,
        ConsumerOp::TakeAllDescriptors,
        ConsumerOp::TakeContinuation,
    ];

    /// The affine-cell reference: one availability flip, one take per datum.
    #[derive(Clone, Copy, Debug)]
    struct AffineCell {
        available: bool,
        descriptor: bool,
        continuation: bool,
    }

    /// Return a record with one descriptor, one continuation and one job link, shared by two aliases.
    fn shared_record() -> [Arc<SuspensionRecord>; 2] {
        let (_read_end, write_end) = nix::unistd::pipe().expect("a pipe");
        let record = SuspensionRecord::new(SuspensionForm::Task);
        record.record_descriptor(0, SuspensionDirection::In, write_end);
        record.record_continuation(TaskId::test_identity(1, 1));
        record.record_job(InternalJobId::test_job(1));
        let shared = Arc::new(record);
        [Arc::clone(&shared), shared]
    }

    /// Apply `operation` through `alias` and compare the result with the model.
    fn apply(
        aliases: &[Arc<SuspensionRecord>; 2],
        alias: usize,
        operation: ConsumerOp,
        cell: &mut AffineCell,
    ) {
        let record = &aliases[alias];
        match operation {
            ConsumerOp::Consume => {
                assert_eq!(record.consume(), cell.available);
                cell.available = false;
            }
            ConsumerOp::Find => {
                assert_eq!(
                    record.availability() == SuspensionAvailability::Available,
                    cell.available
                );
            }
            ConsumerOp::TakeDescriptor => {
                match record.take_descriptor(0) {
                    Some((direction, _)) => {
                        assert!(
                            cell.descriptor,
                            "the descriptor is recorded until it is taken"
                        );
                        assert_eq!(
                            direction,
                            SuspensionDirection::In,
                            "the take reports the recorded direction"
                        );
                    }
                    None => assert!(!cell.descriptor, "a taken descriptor is reported once"),
                }
                cell.descriptor = false;
            }
            ConsumerOp::TakeAllDescriptors => {
                let taken = record.take_all_descriptors();
                assert_eq!(!taken.is_empty(), cell.descriptor);
                if let Some((direction, _)) = taken.get(&0) {
                    assert_eq!(direction, &SuspensionDirection::In);
                }
                cell.descriptor = false;
            }
            ConsumerOp::TakeContinuation => {
                match record.take_continuation() {
                    Some(taken) => {
                        assert!(cell.continuation);
                        assert_eq!(
                            taken,
                            TaskId::test_identity(1, 1),
                            "the take returns the recorded continuation"
                        );
                    }
                    None => assert!(!cell.continuation, "a taken continuation is reported once"),
                }
                cell.continuation = false;
            }
        }
        assert!(
            record.job().is_some(),
            "the job link is recorded for the record's life"
        );
        assert_eq!(
            record.continuation_task().is_some(),
            cell.continuation,
            "the continuation is recorded until it is taken"
        );
    }

    #[test]
    fn test_suspension_record_is_affine_over_every_consumer_order() {
        // Every operation through either alias, in every order up to length three.
        let symbols: Vec<(ConsumerOp, usize)> = CONSUMER_OPS
            .iter()
            .flat_map(|operation| [(*operation, 0), (*operation, 1)])
            .collect();
        for length in 0..=3 {
            let cases = symbols.len().pow(length as u32);
            for case in 0..cases {
                let aliases = shared_record();
                assert!(Arc::ptr_eq(&aliases[0], &aliases[1]));
                let mut cell = AffineCell {
                    available: true,
                    descriptor: true,
                    continuation: true,
                };
                let mut digits = case;
                for _ in 0..length {
                    let (operation, alias) = symbols[digits % symbols.len()];
                    digits /= symbols.len();
                    apply(&aliases, alias, operation, &mut cell);
                }
                assert_eq!(
                    aliases[0].availability() == SuspensionAvailability::Available,
                    cell.available,
                    "the record's availability follows the model"
                );
                assert_eq!(
                    aliases[0].take_descriptor(0).is_some(),
                    cell.descriptor,
                    "the descriptor is taken at most once"
                );
                assert_eq!(
                    aliases[0].take_continuation().is_some(),
                    cell.continuation,
                    "the continuation is taken at most once"
                );
            }
        }
    }

    /// Return the wait(2) status of a process that exited with `code`.
    ///
    /// This is re-derived from the ABI in the test: the exit code occupies the byte that
    /// `WEXITSTATUS` reads, so the status is encoded one way on platforms where the code is the high
    /// byte and the other where it is the low one.
    fn raw_exit_status(code: libc::c_int) -> libc::c_int {
        if libc::WEXITSTATUS(0x007f) == 0x007f {
            code
        } else {
            code << 8
        }
    }

    /// Write the forwarding record for the process `pid`.
    fn write_forwarded_record(write: &OwnedFd, pid: Pid, raw_status: libc::c_int) {
        let mut record = [0_u8; 8];
        record[..4].copy_from_slice(&pid.get().to_ne_bytes());
        record[4..].copy_from_slice(&raw_status.to_ne_bytes());
        nix::unistd::write(write, &record).expect("the record is written");
    }

    /// Return a job whose only stage is the external process `pid`.
    fn external_job(pid: Pid) -> Rc<Job> {
        let mut process = Process::new();
        process.typ = ProcessType::External;
        process.set_argv(vec![L!("probe").to_owned()]);
        process.set_pid(pid);
        process.is_first_in_job = true;
        process.is_last_in_job = true;
        let mut job = Job::new(JobProperties::default(), L!("probe").to_owned());
        job.processes = vec![process].into_boxed_slice();
        job.mark_constructed();
        Rc::new(job)
    }

    /// Read one forwarding record, returning its length.
    fn read_record(read: &OwnedFd, record: &mut [u8; 8]) -> usize {
        nix::unistd::read(read, record).expect("a record read")
    }

    #[test]
    fn test_forward_sink_writes_one_record_per_process_and_closes() {
        let pipes = make_autoclose_pipes().expect("a pipe");
        let sink = ForwardSink::new(pipes.write, 2);
        let code = 3;
        sink.report(Pid::new(11), raw_exit_status(code));
        sink.report(Pid::new(12), raw_exit_status(code + 1));

        let mut record = [0_u8; 8];
        assert_eq!(read_record(&pipes.read, &mut record), 8);
        assert_eq!(i32::from_ne_bytes(record[..4].try_into().unwrap()), 11);
        assert_eq!(
            i32::from_ne_bytes(record[4..].try_into().unwrap()),
            raw_exit_status(code)
        );
        assert_eq!(read_record(&pipes.read, &mut record), 8);
        assert_eq!(i32::from_ne_bytes(record[..4].try_into().unwrap()), 12);

        // The channel closes after the last registered process.
        assert_eq!(read_record(&pipes.read, &mut record), 0);

        // A report after the channel closed is not an error: the reader is gone.
        sink.report(Pid::new(13), raw_exit_status(0));
    }

    #[test]
    #[serial]
    fn test_drain_forwarded_statuses_completes_the_carried_process() {
        test_init();
        let mut parser = Parser::new(EnvStack::new(), CancelBehavior::Return);
        let pipes = make_autoclose_pipes().expect("a pipe");
        make_fd_nonblocking(pipes.read.as_raw_fd()).expect("a nonblocking read end");
        let pid = Pid::new(4242);
        parser.jobs_mut().push(external_job(pid));
        *parser.status_forwarding() =
            Some(StatusForwarding::new(pipes.read, BTreeSet::from([pid])));

        let code = 7;
        write_forwarded_record(&pipes.write, pid, raw_exit_status(code));
        drop(pipes.write);
        assert!(
            drain_forwarded_statuses(&mut parser),
            "the status is reported"
        );

        let process = &parser.jobs()[0].processes()[0];
        assert!(process.is_completed(), "the carried process completes");
        assert_eq!(
            process.status().status_value(),
            code,
            "the status is the carried process's own"
        );
        assert!(
            parser.status_forwarding().is_none(),
            "the channel is released when every status has arrived"
        );
    }

    #[test]
    #[serial]
    fn test_drain_abandons_a_status_that_never_arrives() {
        test_init();
        let mut parser = Parser::new(EnvStack::new(), CancelBehavior::Return);
        let pipes = make_autoclose_pipes().expect("a pipe");
        make_fd_nonblocking(pipes.read.as_raw_fd()).expect("a nonblocking read end");
        let pid = Pid::new(4343);
        let job = external_job(pid);
        parser.jobs_mut().push(Rc::clone(&job));
        *parser.status_forwarding() =
            Some(StatusForwarding::new(pipes.read, BTreeSet::from([pid])));

        // The channel ends without the record: the status cannot arrive.
        drop(pipes.write);
        assert!(!drain_forwarded_statuses(&mut parser));
        assert!(
            parser.jobs().is_empty(),
            "the job leaves the table so its wait finishes through the missing-entry path"
        );
        assert!(
            !job.processes()[0].is_completed(),
            "no status is fabricated for the abandoned process"
        );
        assert!(
            parser.status_forwarding().is_none(),
            "the channel is released at its end"
        );
    }
}
